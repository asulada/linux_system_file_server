//! 目录查询：`list` / `digest` / `changed`，以及时间字段的宽松解析。
//!
//! 契约逐条对齐 Go：
//! - `main/file_tree.go`：`ListDir` / `DigestDir` / `sortListItems` / 指纹函数；
//! - `main/file_change.go`：`QueryChange` / `parseFlexTime` / `formatUnixText` /
//!   `changeTimeLayouts` / `normalizeUnixSeconds`。
//!
//! 全部只读内存索引，不碰磁盘；`scanned` 与 `elapsedMs` 按 Go 的口径回填。

use std::time::Instant;

use serde_json::Value;

use super::index::Service;
use crate::engine::Engine;
use crate::node::NO_NODE;

pub const DEFAULT_LIST_LIMIT: usize = 200;
pub const MAX_LIST_LIMIT: usize = 2000;
pub const MAX_LIST_COLLECT: usize = 200_000;
pub const DEFAULT_CHANGE_LIMIT: usize = 100;
pub const MAX_CHANGE_LIMIT: usize = 1000;

/// `/filess/list` 的返回与收集上限（可由配置覆盖）。
#[derive(Clone, Copy, Debug)]
pub struct ListLimits {
    pub default_limit: usize,
    pub max_limit: usize,
    pub max_collect: usize,
}

impl Default for ListLimits {
    fn default() -> Self {
        Self {
            default_limit: DEFAULT_LIST_LIMIT,
            max_limit: MAX_LIST_LIMIT,
            max_collect: MAX_LIST_COLLECT,
        }
    }
}

/// `/filess/changed` 的返回上限（可由配置覆盖）。
#[derive(Clone, Copy, Debug)]
pub struct ChangeLimits {
    pub default_limit: usize,
    pub max_limit: usize,
}

impl Default for ChangeLimits {
    fn default() -> Self {
        Self {
            default_limit: DEFAULT_CHANGE_LIMIT,
            max_limit: MAX_CHANGE_LIMIT,
        }
    }
}

/// `limit<=0` 用默认值；否则卡在 `max_limit`；`default_limit` 也先钳到 `[1, max_limit]`。
fn resolve_limit(limit: i64, default_limit: usize, max_limit: usize) -> usize {
    let max_limit = max_limit.max(1);
    let default_limit = default_limit.clamp(1, max_limit);
    if limit <= 0 {
        default_limit
    } else {
        (limit as usize).min(max_limit)
    }
}

/// 查询错误：带 HTTP 状态码（对应 Go 的 `changeQueryError`）。
pub struct QueryError {
    pub status: u16,
    pub msg: String,
}

impl QueryError {
    pub fn new(status: u16, msg: impl Into<String>) -> Self {
        Self {
            status,
            msg: msg.into(),
        }
    }
}

type QResult<T> = Result<T, QueryError>;

// ---------------------------------------------------------------- 时间

fn local_tm(sec: i64) -> libc::tm {
    unsafe {
        let t = sec as libc::time_t;
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&t, &mut tm);
        tm
    }
}

/// 与 Go `formatUnixText` 一致：`2006-01-02 15:04:05`，服务端本地时区。
pub fn format_unix_text(sec: i64) -> String {
    let tm = local_tm(sec);
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
        tm.tm_year + 1900,
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_hour,
        tm.tm_min,
        tm.tm_sec
    )
}

/// 超过 1e12 的时间戳按毫秒处理（与 Go `normalizeUnixSeconds` 一致）。
fn normalize_unix_seconds(n: i64) -> i64 {
    if n > 1_000_000_000_000 || n < -1_000_000_000_000 {
        n / 1000
    } else {
        n
    }
}

/// 公历日期 → 1970-01-01 起的天数（Howard Hinnant 算法）。
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = if m > 2 { m - 3 } else { m + 9 };
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn two(s: &str) -> Option<i64> {
    if s.len() == 2 && s.bytes().all(|b| b.is_ascii_digit()) {
        s.parse::<i64>().ok()
    } else {
        None
    }
}

/// 解析 `YYYY-MM-DD` / `YYYY/MM/DD` 前缀，返回 (年, 月, 日, 剩余)。
fn split_date(s: &str) -> Option<(i64, i64, i64, &str)> {
    let b = s.as_bytes();
    if b.len() < 10 {
        return None;
    }
    let sep = b[4] as char;
    if (sep != '-' && sep != '/') || b[7] as char != sep {
        return None;
    }
    let y = s.get(0..4)?.parse::<i64>().ok()?;
    let m = two(s.get(5..7)?)?;
    let d = two(s.get(8..10)?)?;
    if !(1..=12).contains(&m) || !(1..=31).contains(&d) {
        return None;
    }
    Some((y, m, d, &s[10..]))
}

/// 用 mktime 把「本地墙钟时间」转成 unix 秒（DST 由 glibc 决定，和 Go 的
/// `time.ParseInLocation(..., time.Local)` 同源）。
fn local_wallclock_to_unix(y: i64, mo: i64, d: i64, h: i64, mi: i64, s: i64) -> i64 {
    unsafe {
        let mut tm: libc::tm = std::mem::zeroed();
        tm.tm_year = (y - 1900) as libc::c_int;
        tm.tm_mon = (mo - 1) as libc::c_int;
        tm.tm_mday = d as libc::c_int;
        tm.tm_hour = h as libc::c_int;
        tm.tm_min = mi as libc::c_int;
        tm.tm_sec = s as libc::c_int;
        tm.tm_isdst = -1;
        libc::mktime(&mut tm) as i64
    }
}

/// RFC3339（`2006-01-02T15:04:05Z07:00`，允许小数秒）。
fn parse_rfc3339(s: &str) -> Option<i64> {
    let (y, mo, d, rest) = split_date(s)?;
    let mut rest = rest;
    if !rest.starts_with('T') && !rest.starts_with('t') {
        return None;
    }
    rest = &rest[1..];
    if rest.len() < 8 {
        return None;
    }
    let h = two(rest.get(0..2)?)?;
    let mi = two(rest.get(3..5)?)?;
    let se = two(rest.get(6..8)?)?;
    if rest.as_bytes()[2] != b':' || rest.as_bytes()[5] != b':' {
        return None;
    }
    let mut tail = &rest[8..];
    // 小数秒：解析时忽略（Go 的 Parse 也允许）
    if let Some(stripped) = tail.strip_prefix('.') {
        let keep = stripped
            .find(|c: char| !c.is_ascii_digit())
            .unwrap_or(stripped.len());
        tail = &stripped[keep..];
    }
    let base = days_from_civil(y, mo, d) * 86_400 + h * 3600 + mi * 60 + se;
    if tail.is_empty() {
        // 无时区信息：按本地时间解释（Go 的 RFC3339 布局要求有时区，
        // 这里宽松处理，避免直接报错）
        return Some(local_wallclock_to_unix(y, mo, d, h, mi, se));
    }
    if tail == "Z" || tail == "z" {
        return Some(base);
    }
    let sign = match tail.as_bytes()[0] {
        b'+' => 1,
        b'-' => -1,
        _ => return None,
    };
    let zone = &tail[1..];
    let (zh, zm) = if zone.len() == 5 && zone.as_bytes()[2] == b':' {
        (two(&zone[0..2])?, two(&zone[3..5])?)
    } else if zone.len() == 4 {
        (two(&zone[0..2])?, two(&zone[2..4])?)
    } else {
        return None;
    };
    Some(base - sign * (zh * 3600 + zm * 60))
}

/// 除 RFC3339 之外的布局（顺序与 Go `changeTimeLayouts` 一致）。
fn parse_fixed_layout(s: &str) -> Option<i64> {
    let (y, mo, d, rest) = split_date(s)?;
    let (h, mi, se) = match rest {
        "" => (0, 0, 0),
        _ => {
            let t = rest.strip_prefix(' ').or_else(|| rest.strip_prefix('T'))?;
            let h = two(t.get(0..2)?)?;
            if t.as_bytes().get(2) != Some(&b':') {
                return None;
            }
            let mi = two(t.get(3..5)?)?;
            match t.len() {
                5 => (h, mi, 0),
                8 => {
                    if t.as_bytes().get(5) != Some(&b':') {
                        return None;
                    }
                    (h, mi, two(t.get(6..8)?)?)
                }
                _ => return None,
            }
        }
    };
    Some(local_wallclock_to_unix(y, mo, d, h, mi, se))
}

/// 宽松时间解析：返回 (unix 秒, 是否显式传入)。
///
/// 支持 unix 秒 / 毫秒（数字或数字字符串）、`2006-01-02 15:04:05`、
/// `2006-01-02T15:04:05`、`2006-01-02 15:04`、`2006-01-02`、
/// `2006/01/02 15:04:05`、`2006/01/02`、RFC3339。
pub fn parse_flex_time(v: Option<&Value>, field: &str) -> Result<(i64, bool), String> {
    match v {
        None | Some(Value::Null) => return Ok((0, false)),
        Some(Value::String(s)) => {
            let t = s.trim();
            if t.is_empty() {
                return Ok((0, false));
            }
            if let Ok(n) = t.parse::<i64>() {
                return Ok((normalize_unix_seconds(n), true));
            }
            if let Some(sec) = parse_rfc3339(t).or_else(|| parse_fixed_layout(t)) {
                return Ok((sec, true));
            }
            return Err(format!(
                "{field} 时间格式无法识别: {t:?}，可用 unix 秒/毫秒 或 \"2006-01-02 15:04:05\""
            ));
        }
        Some(Value::Number(n)) => {
            if let Some(i) = n.as_i64() {
                return Ok((normalize_unix_seconds(i), true));
            }
            if let Some(f) = n.as_f64() {
                return Ok((normalize_unix_seconds(f as i64), true));
            }
            return Err(format!("{field} 必须是 unix 时间戳（秒/毫秒）或时间字符串"));
        }
        Some(_) => return Err(format!("{field} 必须是 unix 时间戳（秒/毫秒）或时间字符串")),
    };
}

// ---------------------------------------------------------------- 路径

/// `filepath.Clean` 的等价实现（只处理 `/` 分隔符）。
pub fn clean_path(p: &str) -> String {
    let mut out: Vec<&str> = Vec::new();
    for part in p.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    let mut s = String::with_capacity(p.len());
    for part in &out {
        s.push('/');
        s.push_str(part);
    }
    if s.is_empty() {
        s.push('/');
    }
    s
}

/// 绝对路径 → 索引节点 id。走「根节点前缀 + 逐级按名字找子节点」，
/// 不额外维护 path→id 的哈希表（Go 侧正是那张表吃掉了大量内存）。
pub fn resolve(e: &Engine, p: &str) -> Option<u32> {
    let mut cur = e.store.first_child[0];
    while cur != NO_NODE {
        if !e.store.alive[cur as usize] {
            cur = e.store.next_sibling[cur as usize];
            continue;
        }
        let name = e.name_of(cur);
        if name == p {
            return Some(cur);
        }
        if let Some(rest) = p.strip_prefix(name) {
            if let Some(rest) = rest.strip_prefix('/') {
                if let Some(id) = walk(e, cur, rest) {
                    return Some(id);
                }
            }
        }
        cur = e.store.next_sibling[cur as usize];
    }
    None
}

fn walk(e: &Engine, mut parent: u32, rest: &str) -> Option<u32> {
    for comp in rest.split('/') {
        if comp.is_empty() {
            continue;
        }
        if !e.store.is_dir[parent as usize] {
            return None;
        }
        let mut c = e.store.first_child[parent as usize];
        let mut found = None;
        while c != NO_NODE {
            if e.store.alive[c as usize] && e.name_of(c) == comp {
                found = Some(c);
                break;
            }
            c = e.store.next_sibling[c as usize];
        }
        parent = found?;
    }
    Some(parent)
}

/// 子树的深度优先遍历（前序，不含 root 自身）。
///
/// - `descend=false` 时只看 root 的直系子项（对应 `recursive:false`）；
/// - `f` 返回 false 时整趟提前收手（对应 Go 的 `break scan`）；
/// - 返回实际访问的子节点数，用于回填 `scanned`。
fn walk_subtree<F: FnMut(u32) -> bool>(e: &Engine, root: u32, descend: bool, mut f: F) -> usize {
    let mut scanned = 0usize;
    let mut stack = vec![root];
    while let Some(cur) = stack.pop() {
        let mut c = e.store.first_child[cur as usize];
        while c != NO_NODE {
            // 先计数、后过滤：Go 删节点时不会把它从父的 `TreeMap[parent]` 里摘掉，
            // 所以父目录的 `list` 仍会「数到」这个已删子项（随后 `Nodes` 里查不到而跳过）。
            // 我们的墓碑正好等价于那条残留条目，照 Go 一起数进去才能对上 `scanned`。
            scanned += 1;
            if !e.store.alive[c as usize] {
                c = e.store.next_sibling[c as usize];
                continue;
            }
            if !f(c) {
                return scanned;
            }
            if descend && e.store.is_dir[c as usize] {
                stack.push(c);
            }
            c = e.store.next_sibling[c as usize];
        }
        if !descend {
            break;
        }
    }
    scanned
}

fn not_indexed(p: &str, hint: &str) -> QueryError {
    QueryError::new(
        404,
        format!("路径未被索引：{p}（只支持 go.yaml 中 roots 覆盖的路径，且需等{hint}完成）"),
    )
}

fn check_path(req_path: &str) -> QResult<String> {
    let p = req_path.trim();
    if p.is_empty() {
        return Err(QueryError::new(400, "path 不能为空"));
    }
    if !p.starts_with('/') {
        return Err(QueryError::new(
            400,
            "path 必须是绝对路径，例如 /root/go/2",
        ));
    }
    Ok(clean_path(p))
}

// ---------------------------------------------------------------- list

pub struct ListItem {
    /// 对外 stable id（u64），不是内部下标
    pub id: u64,
    pub name: String,
    pub path: String,
    pub size: u64,
    pub mtime: i64,
    pub is_dir: bool,
}

/// 排序键：与 Go `sortListItems` 完全一致（主键 → 名称 → id，保证全序）。
fn cmp_items(e: &Engine, sort_by: i64, sort_order: i64, a: u32, b: u32) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    let ia = a as usize;
    let ib = b as usize;
    let (la, lb) = match sort_by {
        2 => (e.store.size[ia], e.store.size[ib]),
        1 => (0, 0),
        _ => (e.store.mtime[ia] as u64, e.store.mtime[ib] as u64),
    };
    let (less, equal) = if sort_by == 1 {
        let (na, nb) = (e.name_of(a), e.name_of(b));
        (na < nb, na == nb)
    } else {
        (la < lb, la == lb)
    };
    if equal {
        let (na, nb) = (e.name_of(a), e.name_of(b));
        return match na.cmp(nb) {
            Ordering::Equal => a.cmp(&b),
            o => o,
        };
    }
    let desc = sort_order == 0;
    if desc {
        if less {
            Ordering::Greater
        } else {
            Ordering::Less
        }
    } else if less {
        Ordering::Less
    } else {
        Ordering::Greater
    }
}

pub struct ListOut {
    pub path: String,
    pub is_dir: bool,
    pub recursive: bool,
    pub count: usize,
    pub offset: usize,
    pub limit: usize,
    pub truncated: bool,
    pub scanned: usize,
    pub elapsed_ms: f64,
    pub items: Vec<ListItem>,
}

pub fn list_dir(
    e: &Engine,
    path: &str,
    recursive: Option<bool>,
    only_dirs: bool,
    only_files: bool,
    sort_by: i64,
    sort_order: i64,
    offset: i64,
    limit: i64,
    limits: &ListLimits,
) -> QResult<ListOut> {
    let begin = Instant::now();
    let p = check_path(path)?;
    if only_dirs && only_files {
        return Err(QueryError::new(
            400,
            "onlyDirs 与 onlyFiles 不能同时为 true",
        ));
    }
    let recursive = recursive.unwrap_or(false);
    let limit = resolve_limit(limit, limits.default_limit, limits.max_limit);
    let max_collect = limits.max_collect.max(1);
    let offset = offset.max(0) as usize;

    let root_id = resolve(e, &p).ok_or_else(|| not_indexed(&p, "首批扫描"))?;
    let is_dir = e.store.is_dir[root_id as usize];

    let mut items: Vec<u32> = Vec::with_capacity(limit.min(256));
    let mut truncated = false;
    let scanned;
    if is_dir {
        scanned = walk_subtree(e, root_id, recursive, |id| {
            if only_dirs && !e.store.is_dir[id as usize] {
                return true;
            }
            if only_files && e.store.is_dir[id as usize] {
                return true;
            }
            if items.len() >= max_collect {
                truncated = true;
                return false;
            }
            items.push(id);
            true
        });
    } else {
        scanned = 1;
        items.push(root_id);
    }

    items.sort_by(|&a, &b| cmp_items(e, sort_by, sort_order, a, b));

    let count = items.len();
    let start = offset.min(count);
    let end = (start + limit).min(count);
    let page = &items[start..end];

    Ok(ListOut {
        path: p,
        is_dir,
        recursive,
        count,
        offset: start,
        limit,
        truncated,
        scanned,
        elapsed_ms: begin.elapsed().as_secs_f64() * 1000.0,
        items: page
            .iter()
            .map(|&id| ListItem {
                id: e.public_id(id),
                name: e.name_of(id).to_string(),
                path: Service::path_of(e, id),
                size: e.store.size[id as usize],
                mtime: e.store.mtime[id as usize],
                is_dir: e.store.is_dir[id as usize],
            })
            .collect(),
    })
}

// ---------------------------------------------------------------- digest

const FNV_OFFSET64: u64 = 14_695_981_039_346_656_037;
const FNV_PRIME64: u64 = 1_099_511_628_211;

fn hash_path(path: &str) -> u64 {
    let mut h = FNV_OFFSET64;
    for b in path.as_bytes() {
        h ^= *b as u64;
        h = h.wrapping_mul(FNV_PRIME64);
    }
    h
}

fn hash_flags(is_dir: bool, invalid: bool) -> u64 {
    let mut f = 0u64;
    if is_dir {
        f |= 1;
    }
    if invalid {
        f |= 2;
    }
    f
}

fn hash_digest_from(path_hash: u64, mtime_ns: i64, size: i64, is_dir: bool) -> u64 {
    let h = path_hash ^ (mtime_ns as u64);
    let h = h.wrapping_mul(FNV_PRIME64);
    let h = h ^ (size as u64);
    let h = h.wrapping_mul(FNV_PRIME64);
    let h = h ^ hash_flags(is_dir, false);
    h.wrapping_mul(FNV_PRIME64)
}

fn hash_struct_from(path_hash: u64, is_dir: bool) -> u64 {
    let mut h = path_hash ^ hash_flags(is_dir, false);
    h = h.wrapping_mul(FNV_PRIME64);
    h
}

pub struct DigestOut {
    pub path: String,
    pub hash: String,
    pub struct_hash: String,
    pub recursive: bool,
    pub include_dirs: bool,
    pub count: usize,
    pub file_count: usize,
    pub dir_count: usize,
    pub total_size: i64,
    pub latest_mod_time: i64,
    pub scanned: usize,
    pub elapsed_ms: f64,
}

pub fn digest_dir(
    e: &Engine,
    path: &str,
    recursive: Option<bool>,
    include_dirs: Option<bool>,
) -> QResult<DigestOut> {
    let begin = Instant::now();
    let p = check_path(path)?;
    let recursive = recursive.unwrap_or(true);
    let include_dirs = include_dirs.unwrap_or(true);

    let root_id = resolve(e, &p).ok_or_else(|| not_indexed(&p, "首批扫描"))?;

    let (mut sum_a, mut sum_b, mut struct_a, mut struct_b) = (0u64, 0u64, 0u64, 0u64);
    let mut count = 0usize;
    let mut file_count = 0usize;
    let mut dir_count = 0usize;
    let mut total_size = 0i64;
    let mut latest = 0i64;

    let mut collect = |id: u32| {
        let is_dir = e.store.is_dir[id as usize];
        let size = e.store.size[id as usize] as i64;
        if is_dir {
            dir_count += 1;
        } else {
            file_count += 1;
        }
        if is_dir && !include_dirs {
            return;
        }
        count += 1;
        total_size += size;
        let mt = e.store.mtime[id as usize];
        if mt > latest {
            latest = mt;
        }
        let ph = hash_path(&Service::path_of(e, id));
        // 指纹吃纳秒级 mtime：秒级精度下「同一秒内同大小的二次改写」看起来没变。
        // 我们的存储只保留秒（与 Go 的 ModTime 同源），缺 ModTimeNs 的那一段精度，
        // 属已知二阶差异。
        let mt_ns = mt.saturating_mul(1_000_000_000);
        let digest_size = if is_dir { 0 } else { size };
        let h = hash_digest_from(ph, mt_ns, digest_size, is_dir);
        sum_a = sum_a.wrapping_add(h);
        sum_b = sum_b.wrapping_add(h.rotate_left(29));
        let s = hash_struct_from(ph, is_dir);
        struct_a = struct_a.wrapping_add(s);
        struct_b = struct_b.wrapping_add(s.rotate_left(37));
    };

    let scanned = if e.store.is_dir[root_id as usize] {
        walk_subtree(e, root_id, recursive, |id| {
            collect(id);
            true
        })
    } else {
        collect(root_id);
        1
    };

    Ok(DigestOut {
        path: p,
        hash: format!("{sum_a:016x}{sum_b:016x}"),
        struct_hash: format!("{struct_a:016x}{struct_b:016x}"),
        recursive,
        include_dirs,
        count,
        file_count,
        dir_count,
        total_size,
        latest_mod_time: latest,
        scanned,
        elapsed_ms: begin.elapsed().as_secs_f64() * 1000.0,
    })
}

// ---------------------------------------------------------------- changed

pub struct ChangeOut {
    pub path: String,
    pub start: i64,
    pub start_set: bool,
    pub end: i64,
    pub end_set: bool,
    pub changed: bool,
    pub count: usize,
    pub truncated: bool,
    pub has_more: bool,
    pub next_mod_time: i64,
    pub next_id: u64,
    pub latest_mod_time: i64,
    pub scanned: usize,
    pub elapsed_ms: f64,
    pub files: Vec<(u64, String, String, u64, i64, bool)>, // (stable id, name, path, size, mtime, is_dir)
}

#[allow(clippy::too_many_arguments)]
pub fn query_change(
    e: &Engine,
    path: &str,
    start: Option<&Value>,
    end: Option<&Value>,
    recursive: Option<bool>,
    include_dirs: bool,
    limit: i64,
    before_mod_time: i64,
    before_id: u64,
    limits: &ChangeLimits,
) -> QResult<ChangeOut> {
    let begin = Instant::now();
    let p = check_path(path)?;

    let (start_sec, start_set) = parse_flex_time(start, "start")
        .map_err(|m| QueryError::new(400, m))?;
    let (end_sec, end_set) = parse_flex_time(end, "end").map_err(|m| QueryError::new(400, m))?;
    let end_sec = if end_set {
        end_sec
    } else {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0)
    };
    if start_set && start_sec > end_sec {
        return Err(QueryError::new(
            400,
            format!(
                "start({}) 不能晚于 end({})",
                format_unix_text(start_sec),
                format_unix_text(end_sec)
            ),
        ));
    }
    if before_mod_time < 0 {
        return Err(QueryError::new(400, "beforeModTime 不能为负数"));
    }
    let limit = resolve_limit(limit, limits.default_limit, limits.max_limit);
    let recursive = recursive.unwrap_or(true);
    let cursor_set = before_mod_time > 0 || before_id > 0;
    let after_cursor = |mt: i64, id: u32| -> bool {
        if !cursor_set {
            return true;
        }
        if mt != before_mod_time {
            return mt < before_mod_time;
        }
        // 游标里存的是对外 stable id；内部下标顺序与它一致，比较等价
        e.public_id(id) < before_id
    };

    let root_id = resolve(e, &p).ok_or_else(|| not_indexed(&p, "首次扫描"))?;

    let mut count = 0usize;
    let mut latest = 0i64;
    // 只收 (mtime, id) 对，16 字节一条；命中上百万时也不会把明细撑成几十 MB
    let mut hits: Vec<(i64, u32)> = Vec::new();

    let mut collect = |id: u32| {
        let mt = e.store.mtime[id as usize];
        if mt < start_sec || mt > end_sec {
            return;
        }
        count += 1;
        if mt > latest {
            latest = mt;
        }
        if after_cursor(mt, id) {
            hits.push((mt, id));
        }
    };

    let scanned = if e.store.is_dir[root_id as usize] {
        walk_subtree(e, root_id, recursive, |id| {
            // 目录自身是否算变更项由 includeDirs 控制；两种情况下都要继续往下钻（recursive 时）
            if e.store.is_dir[id as usize] && !include_dirs {
                return true;
            }
            collect(id);
            true
        })
    } else {
        collect(root_id);
        1
    };

    // 最新在前：(mtime, id) 降序，保证游标翻页不漏不重
    hits.sort_unstable_by(|a, b| b.0.cmp(&a.0).then(b.1.cmp(&a.1)));

    let mut has_more = false;
    if hits.len() > limit {
        has_more = true;
        hits.truncate(limit);
    }
    let returned = hits.len();
    let truncated = count > returned;
    let (next_mod_time, next_id) = if has_more && returned > 0 {
        let last = hits[returned - 1];
        (last.0, e.public_id(last.1))
    } else {
        (0, 0)
    };

    let files = hits
        .iter()
        .map(|&(mt, id)| {
            (
                e.public_id(id),
                e.name_of(id).to_string(),
                Service::path_of(e, id),
                e.store.size[id as usize],
                mt,
                e.store.is_dir[id as usize],
            )
        })
        .collect();

    Ok(ChangeOut {
        path: p,
        start: start_sec,
        start_set,
        end: end_sec,
        end_set,
        changed: count > 0,
        count,
        truncated,
        has_more,
        next_mod_time,
        next_id,
        latest_mod_time: latest,
        scanned,
        elapsed_ms: begin.elapsed().as_secs_f64() * 1000.0,
        files,
    })
}

#[cfg(test)]
mod tests {
    use super::resolve_limit;

    #[test]
    fn limits_are_clamped_by_config() {
        assert_eq!(resolve_limit(0, 5, 10), 5);
        assert_eq!(resolve_limit(-1, 5, 10), 5);
        assert_eq!(resolve_limit(3, 5, 10), 3);
        assert_eq!(resolve_limit(100, 5, 10), 10);
        // 配置把默认值写得比上限大时，默认值也不能越过上限
        assert_eq!(resolve_limit(0, 50, 10), 10);
        // 0 上限兜底为 1，避免返回 0 条导致分页死循环
        assert_eq!(resolve_limit(0, 0, 0), 1);
    }
}
