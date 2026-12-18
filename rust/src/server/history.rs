//! 删除历史：`deleted_items` 表 + 分组批提交（对应 Go 的 `main/file_history.go`）。
//!
//! 复刻的语义（都来自 Go，不一致就是 bug）：
//! - **三态 reason**：`deleted`（真删了）/ `moved_out`（搬出监控区）/ `reconcile`
//!   （对账时发现磁盘上已经没了）。
//! - **按「root 之后第一层」分组**，一组静默 `3s` 后落库；一组最多压 `30s`；
//!   全局待落库超过 `200000` 条立刻落库。分组的意义是：`rm -rf a/b/c` 的成千
//!   上万条记录待在同一个组里等整棵树删完，而不是边删边写。
//! - **只记最外层**：一批里已经收录了某个目录，它下面的条目全部丢掉；父目录已经
//!   不在索引里的条目也丢掉（那是「整棵树被删」的中间产物）。
//! - 表结构与 Go 完全一致，同一个 `.db` 两边都能读。
//!
//! 与 Go 的差别：Go 每条记录一个 `time.Timer`，这里一个后台线程每 `200ms` 扫一遍
//! 分组。落库时机同样是「静默 3s」，只多最多 200ms 的扫描延迟。

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rusqlite::{params, Connection};

use super::tree::QueryError;

const FLUSH_SILENCE: Duration = Duration::from_secs(3);
const FLUSH_MAX_DELAY: Duration = Duration::from_secs(30);
const MAX_PENDING: usize = 200_000;
const TICK: Duration = Duration::from_millis(200);

pub const DEFAULT_LIMIT: i64 = 200;
pub const MAX_LIMIT: i64 = 2000;

/// 落库节奏与查询上限（都来自配置；默认值保持历史常量）。
#[derive(Clone, Copy, Debug)]
pub struct Timing {
    pub silence: Duration,
    pub max_delay: Duration,
    pub max_pending: usize,
    pub tick: Duration,
    /// SQLite busy_timeout（默认 5s）
    pub busy_timeout: Duration,
    /// `limit<=0` 时返回多少条（默认 200）
    pub default_limit: i64,
    /// 单次最多返回多少条（默认 2000）
    pub max_limit: i64,
}

impl Default for Timing {
    fn default() -> Self {
        Self {
            silence: FLUSH_SILENCE,
            max_delay: FLUSH_MAX_DELAY,
            max_pending: MAX_PENDING,
            tick: TICK,
            busy_timeout: Duration::from_millis(5000),
            default_limit: DEFAULT_LIMIT,
            max_limit: MAX_LIMIT,
        }
    }
}

/// 一条待落库的删除记录（字段与表列一一对应）。
#[derive(Clone)]
pub struct Row {
    pub path: String,
    pub name: String,
    pub parent: String,
    pub is_dir: bool,
    pub size: i64,
    pub mod_time: i64,
    pub mod_time_ns: i64,
    pub deleted_at: i64,
    pub reason: &'static str,
}

struct Group {
    rows: Vec<Row>,
    first_seen: Instant,
    last_push: Instant,
}

/// 父目录是否还在索引里（Go 侧是 `GetIdByPath(dir) != 0`）。
pub type ParentLookup = Arc<dyn Fn(&str) -> bool + Send + Sync>;

pub struct History {
    roots: Vec<String>,
    db: Mutex<Option<Connection>>,
    groups: Mutex<HashMap<String, Group>>,
    pending: AtomicUsize,
    on: AtomicBool,
    parent_exists: ParentLookup,
    timing: Timing,
}

impl History {
    /// 打开（必要时创建）历史库并起后台落库线程。
    ///
    /// `path` 为空返回 `None`（等价 Go 的 `historyPath` 未配置 → 功能关闭）。
    pub fn open(
        path: &str,
        roots: Vec<String>,
        parent_exists: ParentLookup,
    ) -> Result<Option<Arc<Self>>, String> {
        Self::open_with(path, roots, parent_exists, Timing::default())
    }

    /// 同 `open`，但落库节奏由配置给（`historyFlushSilenceMs` 等）。
    pub fn open_with(
        path: &str,
        roots: Vec<String>,
        parent_exists: ParentLookup,
        timing: Timing,
    ) -> Result<Option<Arc<Self>>, String> {
        if path.trim().is_empty() {
            return Ok(None);
        }
        if let Some(dir) = std::path::Path::new(path).parent() {
            if !dir.as_os_str().is_empty() {
                std::fs::create_dir_all(dir).map_err(|e| format!("创建历史库目录失败: {e}"))?;
            }
        }
        let conn = Connection::open(path).map_err(|e| format!("打开历史库失败: {e}"))?;
        conn.busy_timeout(timing.busy_timeout.max(Duration::from_millis(1)))
            .map_err(|e| format!("设置 busy_timeout 失败: {e}"))?;
        conn.pragma_update(None, "journal_mode", "WAL")
            .map_err(|e| format!("设置 WAL 失败: {e}"))?;
        conn.pragma_update(None, "synchronous", "NORMAL")
            .map_err(|e| format!("设置 synchronous 失败: {e}"))?;
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS deleted_items (
                id           INTEGER PRIMARY KEY AUTOINCREMENT,
                path         TEXT    NOT NULL,
                name         TEXT    NOT NULL,
                parent_path  TEXT    NOT NULL,
                is_dir       INTEGER NOT NULL,
                size         INTEGER NOT NULL,
                mod_time     INTEGER NOT NULL,
                mod_time_ns  INTEGER NOT NULL,
                deleted_at   INTEGER NOT NULL,
                reason       TEXT    NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_deleted_items_at ON deleted_items(deleted_at);
            CREATE INDEX IF NOT EXISTS idx_deleted_items_path ON deleted_items(path);",
        )
        .map_err(|e| format!("初始化历史表失败: {e}"))?;

        let h = Arc::new(Self {
            roots,
            db: Mutex::new(Some(conn)),
            groups: Mutex::new(HashMap::new()),
            pending: AtomicUsize::new(0),
            on: AtomicBool::new(true),
            parent_exists,
            timing,
        });
        Self::spawn_flusher(Arc::clone(&h));
        Ok(Some(h))
    }

    fn spawn_flusher(h: Arc<Self>) {
        std::thread::Builder::new()
            .name("sfsd-history".into())
            .spawn(move || loop {
                std::thread::sleep(h.timing.tick);
                if !h.on.load(Ordering::Relaxed) {
                    return;
                }
                let overloaded = h.pending.load(Ordering::Relaxed) >= h.timing.max_pending;
                let due: Vec<String> = {
                    let g = match h.groups.lock() {
                        Ok(g) => g,
                        Err(p) => p.into_inner(),
                    };
                    g.iter()
                        .filter(|(_, grp)| {
                            overloaded
                                || grp.first_seen.elapsed() >= h.timing.max_delay
                                || grp.last_push.elapsed() >= h.timing.silence
                        })
                        .map(|(k, _)| k.clone())
                        .collect()
                };
                for k in due {
                    h.flush_group(&k);
                }
            })
            .ok();
    }

    /// 分组键：root 之后的第一层（`main/file_history.go:133 historyGroupKey`）。
    fn group_key(&self, path: &str) -> String {
        for root in &self.roots {
            let root = root.trim_end_matches('/');
            if path == root {
                return root.to_string();
            }
            if let Some(rest) = path.strip_prefix(root).and_then(|r| r.strip_prefix('/')) {
                return match rest.find('/') {
                    Some(i) if i > 0 => format!("{}/{}", root, &rest[..i]),
                    _ => path.to_string(),
                };
            }
        }
        parent_of(path)
    }

    /// 记一条删除。调用方可能正持着引擎写锁，这里只做内存 append、不碰磁盘。
    pub fn record(&self, row: Row) {
        if !self.on.load(Ordering::Relaxed) {
            return;
        }
        let key = self.group_key(&row.path);
        let mut g = match self.groups.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        let now = Instant::now();
        let entry = g.entry(key).or_insert_with(|| Group {
            rows: Vec::new(),
            first_seen: now,
            last_push: now,
        });
        entry.rows.push(row);
        entry.last_push = now;
        let _ = self.pending.fetch_add(1, Ordering::Relaxed);
    }

    fn flush_group(&self, key: &str) {
        let rows = {
            let mut g = match self.groups.lock() {
                Ok(g) => g,
                Err(p) => p.into_inner(),
            };
            match g.remove(key) {
                Some(grp) => grp.rows,
                None => return,
            }
        };
        let _ = self.pending.fetch_sub(rows.len(), Ordering::Relaxed);

        let kept = self.filter_rows(rows);
        if kept.is_empty() {
            return;
        }
        if let Err(e) = self.insert_rows(&kept) {
            eprintln!("[sfsd] 删除历史写入失败 {} 条: {e}", kept.len());
        }
    }

    /// 丢掉「父目录已经不在索引里」和「同一批里已有祖先目录」的条目。
    fn filter_rows(&self, mut rows: Vec<Row>) -> Vec<Row> {
        rows.sort_by_key(|r| path_depth(&r.path));
        let mut drop_dirs: Vec<String> = Vec::new();
        let mut out: Vec<Row> = Vec::with_capacity(rows.len());
        for row in rows {
            if drop_dirs.iter().any(|d| is_under(&row.path, d)) {
                continue;
            }
            if !(self.parent_exists)(&row.parent) {
                continue;
            }
            if row.is_dir {
                drop_dirs.push(row.path.clone());
            }
            out.push(row);
        }
        out
    }

    fn insert_rows(&self, rows: &[Row]) -> Result<(), String> {
        let mut guard = match self.db.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        let conn = match guard.as_mut() {
            Some(c) => c,
            None => return Ok(()),
        };
        let tx = conn.transaction().map_err(|e| e.to_string())?;
        {
            let mut stmt = tx
                .prepare(
                    "INSERT INTO deleted_items
                     (path, name, parent_path, is_dir, size, mod_time, mod_time_ns, deleted_at, reason)
                     VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
                )
                .map_err(|e| e.to_string())?;
            for r in rows {
                stmt.execute(params![
                    r.path,
                    r.name,
                    r.parent,
                    r.is_dir as i64,
                    r.size,
                    r.mod_time,
                    r.mod_time_ns,
                    r.deleted_at,
                    r.reason
                ])
                .map_err(|e| e.to_string())?;
            }
        }
        tx.commit().map_err(|e| e.to_string())
    }

    /// 清理超过保留天数的记录（Go 的 `cleanupHistory`，每日 03:00 跑）。
    pub fn cleanup(&self, days: i64) -> i64 {
        let days = if days > 0 { days } else { 30 };
        let cutoff = now_secs() - days * 86_400;
        let guard = match self.db.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        match guard.as_ref() {
            Some(c) => c
                .execute("DELETE FROM deleted_items WHERE deleted_at < ?", params![cutoff])
                .map(|n| n as i64)
                .unwrap_or(0),
            None => 0,
        }
    }

    /// 退出前把所有分组写完。
    pub fn close(&self) {
        self.on.store(false, Ordering::Relaxed);
        let keys: Vec<String> = {
            let g = match self.groups.lock() {
                Ok(g) => g,
                Err(p) => p.into_inner(),
            };
            g.keys().cloned().collect()
        };
        for k in keys {
            self.flush_group(&k);
        }
        let mut guard = match self.db.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        if let Some(c) = guard.take() {
            let _ = c.close();
        }
    }

    pub fn pending_in_memory(&self) -> usize {
        self.pending.load(Ordering::Relaxed)
    }

    /// `/filess/history`：按 path / 时间窗 / reason 过滤 + 游标分页。
    pub fn query(
        &self,
        req: &serde_json::Value,
        retention_days: i64,
    ) -> Result<serde_json::Value, QueryError> {
        let begin = Instant::now();
        let path = req.get("path").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
        let reason = req.get("reason").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
        let (start, start_set) = parse_flex_time(req.get("start"), "start")?;
        let (end, end_set) = parse_flex_time(req.get("end"), "end")?;
        let max_limit = self.timing.max_limit.max(1);
        let default_limit = self.timing.default_limit.clamp(1, max_limit);
        let limit = match req.get("limit").and_then(|v| v.as_i64()) {
            Some(n) if n > 0 => n.min(max_limit),
            _ => default_limit,
        };
        let before_at = req.get("beforeDeletedAt").and_then(|v| v.as_i64()).unwrap_or(0);
        let before_id = req.get("beforeId").and_then(|v| v.as_i64()).unwrap_or(0);

        let mut where_: Vec<&str> = vec!["1=1"];
        let mut args: Vec<rusqlite::types::Value> = Vec::new();
        if !path.is_empty() {
            if !path.starts_with('/') {
                return Err(QueryError { status: 400, msg: "path 必须是绝对路径".into() });
            }
            let clean = clean_path(&path);
            where_.push("(path = ? OR path LIKE ?)");
            args.push(clean.clone().into());
            args.push(format!("{clean}/%").into());
        }
        if start_set {
            where_.push("deleted_at >= ?");
            args.push(start.into());
        }
        if end_set {
            where_.push("deleted_at <= ?");
            args.push(end.into());
        }
        if !reason.is_empty() {
            where_.push("reason = ?");
            args.push(reason.clone().into());
        }

        let guard = match self.db.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        let conn = match guard.as_ref() {
            Some(c) => c,
            None => {
                return Err(QueryError {
                    status: 503,
                    msg: "删除历史功能未启用（historyEnabled=false 或 historyPath 为空）".into(),
                })
            }
        };

        let count_sql =
            format!("SELECT COUNT(*) FROM deleted_items WHERE {}", where_.join(" AND "));
        let count: i64 = conn
            .query_row(&count_sql, rusqlite::params_from_iter(args.iter()), |r| r.get(0))
            .map_err(db_err)?;

        let mut page_where = where_.clone();
        let mut page_args = args.clone();
        if before_at > 0 || before_id > 0 {
            page_where.push("(deleted_at < ? OR (deleted_at = ? AND id < ?))");
            page_args.push(before_at.into());
            page_args.push(before_at.into());
            page_args.push(before_id.into());
        }
        let page_sql = format!(
            "SELECT id, path, name, parent_path, is_dir, size, mod_time, deleted_at, reason
             FROM deleted_items WHERE {} ORDER BY deleted_at DESC, id DESC LIMIT ?",
            page_where.join(" AND ")
        );
        page_args.push((limit + 1).into());

        let mut stmt = conn.prepare(&page_sql).map_err(db_err)?;
        let mut items: Vec<serde_json::Value> = Vec::with_capacity(limit as usize);
        let mut rows = stmt
            .query(rusqlite::params_from_iter(page_args.iter()))
            .map_err(db_err)?;
        while let Some(r) = rows.next().map_err(db_err)? {
            let id: i64 = r.get(0).map_err(db_err)?;
            let p: String = r.get(1).map_err(db_err)?;
            let name: String = r.get(2).map_err(db_err)?;
            let parent: String = r.get(3).map_err(db_err)?;
            let is_dir: i64 = r.get(4).map_err(db_err)?;
            let size: i64 = r.get(5).map_err(db_err)?;
            let mod_time: i64 = r.get(6).map_err(db_err)?;
            let deleted_at: i64 = r.get(7).map_err(db_err)?;
            let rs: String = r.get(8).map_err(db_err)?;
            items.push(serde_json::json!({
                "id": id,
                "path": p,
                "name": name,
                "parentPath": parent,
                "isDir": is_dir != 0,
                "size": size,
                "modTime": mod_time,
                "modTimeText": format_unix_text(mod_time),
                "deletedAt": deleted_at,
                "deletedAtText": format_unix_text(deleted_at),
                "reason": rs,
            }));
        }

        let has_more = items.len() > limit as usize;
        if has_more {
            items.truncate(limit as usize);
        }
        let (next_at, next_id) = match items.last() {
            Some(l) => (
                l.get("deletedAt").and_then(|v| v.as_i64()).unwrap_or(0),
                l.get("id").and_then(|v| v.as_i64()).unwrap_or(0),
            ),
            None => (0, 0),
        };

        Ok(serde_json::json!({
            "path": req.get("path").cloned().unwrap_or_else(|| serde_json::json!("")),
            "start": start,
            "startSet": start_set,
            "startText": if start_set { format_unix_text(start) } else { String::new() },
            "end": end,
            "endSet": end_set,
            "endText": if end_set { format_unix_text(end) } else { String::new() },
            "reason": req.get("reason").cloned().unwrap_or_else(|| serde_json::json!("")),
            "count": count,
            "returned": items.len(),
            "hasMore": has_more,
            "nextDeletedAt": next_at,
            "nextId": next_id,
            "items": items,
            "elapsedMs": begin.elapsed().as_secs_f64() * 1000.0,
            "retentionDays": if retention_days > 0 { retention_days } else { 30 },
            "pendingInMemory": self.pending_in_memory(),
        }))
    }
}

fn db_err(e: rusqlite::Error) -> QueryError {
    QueryError { status: 500, msg: e.to_string() }
}

pub fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn parent_of(path: &str) -> String {
    match path.rfind('/') {
        Some(0) => "/".to_string(),
        Some(i) => path[..i].to_string(),
        None => ".".to_string(),
    }
}

fn path_depth(p: &str) -> usize {
    p.bytes().filter(|b| *b == b'/').count()
}

fn is_under(path: &str, dir: &str) -> bool {
    path.len() > dir.len() && path.starts_with(dir) && path.as_bytes()[dir.len()] == b'/'
}

/// 去掉重复分隔符与 `.`/`..`（不需要存在性检查）。
fn clean_path(p: &str) -> String {
    let mut out: Vec<&str> = Vec::new();
    for seg in p.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                out.pop();
            }
            s => out.push(s),
        }
    }
    format!("/{}", out.join("/"))
}

/// `time.Unix(sec,0).Format("2006-01-02 15:04:05")`，按**本地时区**。
pub fn format_unix_text(sec: i64) -> String {
    unsafe {
        let t = sec as libc::time_t;
        let mut tm: libc::tm = std::mem::zeroed();
        if libc::localtime_r(&t, &mut tm).is_null() {
            return String::new();
        }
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
}

/// 宽松时间解析，对齐 Go 的 `parseFlexTime`：unix 秒 / 毫秒 / 常见字符串。
pub fn parse_flex_time(
    raw: Option<&serde_json::Value>,
    field: &str,
) -> Result<(i64, bool), QueryError> {
    let bad = |m: String| QueryError { status: 400, msg: m };
    let raw = match raw {
        None | Some(serde_json::Value::Null) => return Ok((0, false)),
        Some(v) => v,
    };
    match raw {
        serde_json::Value::String(s) => {
            let s = s.trim();
            if s.is_empty() {
                return Ok((0, false));
            }
            if let Ok(n) = s.parse::<i64>() {
                return Ok((normalize_unix(n), true));
            }
            match parse_local_time(s) {
                Some(sec) => Ok((sec, true)),
                None => Err(bad(format!(
                    "{field} 时间格式无法识别: {s:?}，可用 unix 秒/毫秒 或 \"2006-01-02 15:04:05\""
                ))),
            }
        }
        serde_json::Value::Number(n) => {
            let v = n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)).unwrap_or(0);
            Ok((normalize_unix(v), true))
        }
        _ => Err(bad(format!("{field} 必须是 unix 时间戳（秒/毫秒）或时间字符串"))),
    }
}

/// 超过 1e12 的时间戳按毫秒处理（1e12 秒约等于公元 33658 年）。
fn normalize_unix(n: i64) -> i64 {
    if n > 1_000_000_000_000 || n < -1_000_000_000_000 {
        n / 1000
    } else {
        n
    }
}

/// 常见时间字符串 → unix 秒。本地时区的写法用 `mktime`，带 `Z`/偏移的按 UTC 算。
fn parse_local_time(s: &str) -> Option<i64> {
    let (body, tz_off) = split_tz(s);
    let (date, time) = match body.split_once(['T', ' ']) {
        Some((d, t)) => (d, t),
        None => (body, ""),
    };
    let mut it = date.split(['-', '/']);
    let y: i32 = it.next()?.parse().ok()?;
    let mo: i32 = it.next()?.parse().ok()?;
    let d: i32 = it.next()?.parse().ok()?;
    let (mut hh, mut mm, mut ss) = (0i32, 0i32, 0i32);
    if !time.is_empty() {
        let t = time.trim_end_matches('Z');
        let mut it2 = t.split(':');
        hh = it2.next()?.parse().ok()?;
        if let Some(v) = it2.next() {
            mm = v.parse().ok()?;
        }
        if let Some(v) = it2.next() {
            // 秒可能带小数
            ss = v.split('.').next()?.parse().ok()?;
        }
    }
    let secs = if let Some(off) = tz_off {
        timegm(y, mo, d, hh, mm, ss)? - off
    } else {
        unsafe {
            let mut tm: libc::tm = std::mem::zeroed();
            tm.tm_year = y - 1900;
            tm.tm_mon = mo - 1;
            tm.tm_mday = d;
            tm.tm_hour = hh;
            tm.tm_min = mm;
            tm.tm_sec = ss;
            tm.tm_isdst = -1;
            let t = libc::mktime(&mut tm);
            if t == -1 {
                return None;
            }
            t as i64
        }
    };
    Some(secs)
}

/// 拆出尾部的时区标记：`Z` → 0，`+08:00` → +8h 秒数。没有则 `None`（按本地时区）。
fn split_tz(s: &str) -> (&str, Option<i64>) {
    if let Some(b) = s.strip_suffix('Z') {
        return (b, Some(0));
    }
    // 只有时间部分才可能有 +hh:mm（日期里的 '-' 不算）
    if let Some(pos) = s.rfind(['+', '-']) {
        if pos > 10 && s.len() - pos >= 5 && s[pos + 1..].contains(':') {
            let sign = if s.as_bytes()[pos] == b'+' { 1 } else { -1 };
            let rest = &s[pos + 1..];
            let mut it = rest.split(':');
            if let (Some(h), Some(m)) = (it.next(), it.next()) {
                if let (Ok(h), Ok(m)) = (h.parse::<i64>(), m.parse::<i64>()) {
                    return (&s[..pos], Some(sign * (h * 3600 + m * 60)));
                }
            }
        }
    }
    (s, None)
}

fn timegm(y: i32, mo: i32, d: i32, hh: i32, mm: i32, ss: i32) -> Option<i64> {
    unsafe {
        let mut tm: libc::tm = std::mem::zeroed();
        tm.tm_year = y - 1900;
        tm.tm_mon = mo - 1;
        tm.tm_mday = d;
        tm.tm_hour = hh;
        tm.tm_min = mm;
        tm.tm_sec = ss;
        let t = libc::timegm(&mut tm);
        if t == -1 {
            None
        } else {
            Some(t as i64)
        }
    }
}
