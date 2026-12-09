//! 服务层的索引持有者：建库、查询、路径拼装、分页。
//!
//! **与 `Engine::search` 的分工**：`engine` 内部那套「扫预排数组 + epoch 标记」
//! 是为吞吐优化的，但它的取页顺序是「按排序键混排」，而 Go 的 `paginate`
//! 是「目录段在前、文件段在后」（`main/file_index.go:590`）。服务层要对齐
//! 前端可见的顺序，所以这里走「候选集 → 分段排序 → 按段分页」这条与 Go 同构的路。
//!
//! 排序的不确定性：Go 用 `sort.Slice`（不稳定），同键元素的相对顺序未定义，
//! 所以这里显式以 `id` 作为二级键，保证我们自己的输出可复现；跨实现对拍
//! 只能比「同键集合」，不能比逐条顺序。

use std::io;
use std::path::Path;
use std::sync::RwLock;
use std::time::UNIX_EPOCH;

use crate::engine::{Engine, Query, SORT_BY_NAME, SORT_BY_SIZE, SORT_BY_TIME};
use crate::node::NO_NODE;

use super::cache::SearchCache;

pub struct Service {
    pub engine: RwLock<Engine>,
    pub cache: SearchCache,
    pub roots: Vec<String>,
    /// 严格对齐 Go 的关键词规则（见 `keyword_is_strict`）
    pub strict: bool,
}

/// Go 侧能命中的关键词形态：非空、1..=10 个字符、全部是字母或十进制数字、
/// 且不含大写 ASCII（Go 建库时 `strings.ToLower`，查询时不转小写）。
pub fn keyword_is_strict(k: &str) -> bool {
    let n = k.chars().count();
    if n == 0 || n > 10 {
        return false;
    }
    if k.chars().any(|c| c.is_ascii_uppercase()) {
        return false;
    }
    k.chars().all(|c| c.is_alphanumeric())
}

/// 一页结果（字段与 Go 的 `SearchRes` 对齐）。
pub struct SearchPage {
    pub ids: Vec<u32>,
    /// 满足 file_type 的真实总数（本页可能为空，总数仍可能大于 0）
    pub total: usize,
}

impl Service {
    pub fn build(roots: &[String], exclude_suffix: &[String], cache_ttl: std::time::Duration) -> io::Result<Self> {
        let mut engine = Engine::new(1 << 16);
        for root in roots {
            let p = Path::new(root);
            if !p.is_dir() {
                eprintln!("[sfsd] 跳过不存在的根目录: {root}");
                continue;
            }
            // 根节点名用绝对路径，便于拼出完整路径（id 0 是虚拟根 "/"）
            let root_id = engine.push_node(root, 0, 0, 0, true);
            walk(&mut engine, p, root_id, exclude_suffix)?;
        }
        engine.finish_build();
        Ok(Self {
            engine: RwLock::new(engine),
            cache: SearchCache::new(cache_ttl),
            roots: roots.to_vec(),
            strict: true,
        })
    }

    pub fn node_count(&self) -> usize {
        self.engine.read().map(|e| e.store.len()).unwrap_or(0)
    }

    /// 节点表内存占用（MB），只算 `NodeStore` 的列，不含倒排
    pub fn mem_mb(&self) -> u64 {
        let e = match self.engine.read() {
            Ok(e) => e,
            Err(p) => p.into_inner(),
        };
        e.store.bytes() / (1024 * 1024)
    }

    /// 节点绝对路径（沿父链拼名字）。id 0 返回 `/`。
    pub fn path_of(e: &Engine, id: u32) -> String {
        if id == 0 {
            return "/".to_string();
        }
        let mut names: Vec<&str> = Vec::new();
        let mut cur = id;
        while cur != NO_NODE && cur != 0 {
            names.push(e.name_of(cur));
            cur = e.store.parent[cur as usize];
        }
        names.reverse();
        let mut s = String::with_capacity(names.iter().map(|n| n.len() + 1).sum::<usize>() + 1);
        for n in names {
            if s.is_empty() {
                s.push_str(n);
            } else {
                if !s.ends_with('/') && !n.starts_with('/') {
                    s.push('/');
                }
                s.push_str(n);
            }
        }
        if s.is_empty() {
            "/".to_string()
        } else {
            s
        }
    }

    /// 搜索 + 分页。`keywords` 必须已小写（与 Go 侧调用方一致）。
    pub fn search(
        &self,
        keywords: &[String],
        sort_by: u8,
        sort_order: u8,
        file_type: u8,
        offset: usize,
        limit: usize,
    ) -> SearchPage {
        // Go 的 CSR 查询把整个关键词当成**一个 gram** 去 hash 二分（`main/file_index_csr.go:481`），
        // 所以：含非字母数字、含大写 ASCII、超过 10 个字的关键词在 Go 侧必然 0 结果。
        // 严格模式下复刻这个行为，保证同输入同输出；`--loose` 关掉它换「子串+小写」语义。
        if self.strict && !keywords.iter().all(|k| keyword_is_strict(k)) {
            return SearchPage {
                ids: Vec::new(),
                total: 0,
            };
        }
        let key = SearchCache::key(keywords, sort_by, sort_order);
        let cached = match self.cache.get(&key) {
            Some(c) => c,
            None => {
                let (d, f) = self.collect(keywords, sort_by, sort_order);
                self.cache.put(key, d, f)
            }
        };
        let (total, page) = paginate(&cached.dirs, &cached.files, file_type, offset, limit);
        SearchPage { ids: page, total }
    }

    /// 未命中缓存：取候选集 → 分目录/文件两段 → 各自按排序键排（二级键 id）。
    fn collect(&self, keywords: &[String], sort_by: u8, sort_order: u8) -> (Vec<u32>, Vec<u32>) {
        let e = match self.engine.read() {
            Ok(e) => e,
            Err(p) => p.into_inner(),
        };
        let q = Query {
            keywords: keywords.to_vec(),
            sort_by,
            sort_order,
            file_type: 0, // 候选集不受 file_type 影响
            offset: 0,
            limit: 0,
            root: None,
        };
        let cand = e.debug_candidates(&q);
        let mut dirs = Vec::new();
        let mut files = Vec::new();
        for &id in &cand {
            if id == 0 {
                continue;
            }
            if e.store.is_dir[id as usize] {
                dirs.push(id);
            } else {
                files.push(id);
            }
        }
        let cmp = |a: &u32, b: &u32| -> std::cmp::Ordering {
            let (ia, ib) = (*a as usize, *b as usize);
            let ord = match sort_by {
                SORT_BY_SIZE => e.store.size[ia].cmp(&e.store.size[ib]),
                SORT_BY_TIME => e.store.mtime[ia].cmp(&e.store.mtime[ib]),
                SORT_BY_NAME => e.name_of(*a).cmp(e.name_of(*b)),
                _ => e.name_of(*a).cmp(e.name_of(*b)),
            };
            let ord = if sort_order == 0 { ord.reverse() } else { ord };
            ord.then_with(|| a.cmp(b))
        };
        dirs.sort_by(cmp);
        files.sort_by(cmp);
        (dirs, files)
    }
}

fn total_under(dirs: &[u32], files: &[u32], file_type: u8) -> usize {
    match file_type {
        crate::engine::FT_DIR => dirs.len(),
        crate::engine::FT_FILE => files.len(),
        _ => dirs.len() + files.len(),
    }
}

/// 对齐 Go `paginate`（`main/file_index.go:590`）：目录段在前、文件段在后，
/// offset 跨段连续编号。
fn paginate(dirs: &[u32], files: &[u32], file_type: u8, offset: usize, limit: usize) -> (usize, Vec<u32>) {
    use crate::engine::{FT_ALL, FT_DIR, FT_FILE};
    let total = total_under(dirs, files, file_type);
    if offset >= total || limit == 0 {
        return (total, Vec::new());
    }
    let end = (offset + limit).min(total);
    let mut page = Vec::with_capacity(end - offset);
    if file_type == FT_ALL || file_type == FT_DIR {
        if offset < dirs.len() {
            let de = end.min(dirs.len());
            page.extend_from_slice(&dirs[offset..de]);
        }
    }
    if file_type == FT_ALL || file_type == FT_FILE {
        if page.len() < end - offset {
            let start = if file_type == FT_ALL && offset >= dirs.len() {
                offset - dirs.len()
            } else {
                0
            };
            let need = (end - offset) - page.len();
            let fe = (start + need).min(files.len());
            page.extend_from_slice(&files[start..fe]);
        }
    }
    (total, page)
}

fn walk(engine: &mut Engine, dir: &Path, parent: u32, exclude_suffix: &[String]) -> io::Result<()> {
    let rd = match std::fs::read_dir(dir) {
        Ok(rd) => rd,
        Err(_) => return Ok(()), // 权限不足 / 竞态删除：跳过，不影响建库
    };
    for ent in rd.flatten() {
        let name = ent.file_name();
        let name = match name.to_str() {
            Some(n) => n,
            None => continue,
        };
        if exclude_suffix.iter().any(|s| name.ends_with(s.as_str())) {
            continue;
        }
        let meta = match ent.metadata() {
            Ok(m) => m,
            Err(_) => continue,
        };
        let mtime = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        let is_dir = meta.is_dir();
        let size = if is_dir { 0 } else { meta.len() };
        let id = engine.push_node(name, parent, size, mtime, is_dir);
        if is_dir {
            walk(engine, &ent.path(), id, exclude_suffix)?;
        }
    }
    Ok(())
}
