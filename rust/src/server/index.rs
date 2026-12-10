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

use std::collections::{HashMap, HashSet};
use std::io;
use std::path::Path;
use std::sync::{Mutex, RwLock};
use std::time::UNIX_EPOCH;

use crate::engine::{Engine, Query, SORT_BY_NAME, SORT_BY_SIZE, SORT_BY_TIME};
use crate::node::NO_NODE;

use super::cache::SearchCache;
use super::history::{self, History, Row};
use super::tree;

pub struct Service {
    pub engine: RwLock<Engine>,
    pub cache: SearchCache,
    /// 当前已挂上来的根目录（磁盘后挂载时会追加，所以是 `Mutex`）
    pub roots: Mutex<Vec<String>>,
    /// 排除后缀（建库与增量对账共用，例如 `.sfs-tmp`）
    pub exclude: Vec<String>,
    /// 搜索结果缓存 TTL（`rebuild_all` 重建 Service 时要带上）
    pub ttl: std::time::Duration,
    /// 结构变过、排序数组待重排（下次 `search` 前补；`list` 走即时比较器，不受影响）
    pub sort_dirty: std::sync::atomic::AtomicBool,
    /// 严格对齐 Go 的关键词规则（见 `keyword_is_strict`）
    pub strict: bool,
    /// 删除历史（`historyPath` 为空时是 `None`，对应 Go 的「功能关闭」）
    pub history: Mutex<Option<std::sync::Arc<History>>>,
    /// 运行时注入的无效名字节点（Go 的 `FileNode.Invalid`），只活在内存里。
    /// 键是**对外 stable id（u64）**，下标重排（`compact`）后依然有效。
    pub invalid: Mutex<HashSet<u64>>,
    /// 删除历史保留天数（`historyRetentionDays`，默认 30）
    pub retention_days: i64,
    /// 墓碑回收阈值：墓碑数超过「存活数 × 该比例」才回收（默认 0.2，即 20%）
    pub compact_ratio: f64,
}

/// 一次增量对账的结果（打日志用）
#[derive(Default)]
pub struct ReconcileStats {
    pub dirs: usize,
    pub added: usize,
    pub removed: usize,
    pub touched: usize,
    pub changed: usize,
    pub elapsed_ms: f64,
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
    /// 启动入口：`snapshot` 非空时先试加载快照（命中就不再扫盘），扫盘完立刻写一份。
    pub fn open(
        roots: &[String],
        exclude_suffix: &[String],
        cache_ttl: std::time::Duration,
        snapshot: Option<&Path>,
    ) -> io::Result<Self> {
        if let Some(p) = snapshot {
            if p.exists() {
                let t0 = std::time::Instant::now();
                match crate::persist::snapshot::load(p, roots) {
                    Ok(Some(engine)) => {
                        eprintln!(
                            "[sfsd] 快照加载成功: {} 节点 / {} gram，{}ms（跳过扫盘）",
                            engine.store.len(),
                            engine.ngram.parts().0.len(),
                            t0.elapsed().as_millis()
                        );
                        return Ok(Self::with_engine(engine, roots, exclude_suffix, cache_ttl));
                    }
                    Ok(None) => {}
                    Err(why) => eprintln!("[sfsd] 快照不可用，改为扫盘: {why}"),
                }
            }
        }
        let me = Self::build(roots, exclude_suffix, cache_ttl)?;
        if let Some(p) = snapshot {
            // 一个根都没挂上时写快照等于把「空索引」盖到好快照上（下次启动就读到 119 字节的
            // 空文件，白丢一次全量扫盘），所以这种情况直接不写。
            if roots.is_empty() {
                eprintln!("[sfsd] 没有已挂载的根目录，跳过快照落盘（不覆盖已有快照）");
                return Ok(me);
            }
            let t0 = std::time::Instant::now();
            let mut e = me.engine.write().unwrap_or_else(|x| x.into_inner());
            match crate::persist::snapshot::save(&mut e, roots, p) {
                Ok(n) => eprintln!(
                    "[sfsd] 快照已写 {}（{:.1}MB），{}ms",
                    p.display(),
                    n as f64 / 1048576.0,
                    t0.elapsed().as_millis()
                ),
                Err(err) => eprintln!("[sfsd] 快照写盘失败（不影响服务）: {err}"),
            }
        }
        Ok(me)
    }

    /// 把当前索引写成快照（定时落盘 / 手动触发）。
    ///
    /// 写盘期间持写锁（1M 规模约 1–2 秒），期间查询会排队；这是「定时 checkpoint」
    /// 的固有代价，Go 侧同样要拿写锁落盘。
    pub fn save_snapshot(&self, roots: &[String], path: &Path) -> io::Result<u64> {
        if roots.is_empty() {
            return Ok(0);
        }
        let mut e = self.engine.write().unwrap_or_else(|p| p.into_inner());
        let n = crate::persist::snapshot::save(&mut e, roots, path)?;
        drop(e);
        self.cache.clear_all();
        Ok(n)
    }

    /// 纯扫盘建库（`rebuild_all` 用：重建就是要重扫，不看快照）。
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
        Ok(Self::with_engine(engine, roots, exclude_suffix, cache_ttl))
    }

    fn with_engine(
        engine: Engine,
        roots: &[String],
        exclude_suffix: &[String],
        cache_ttl: std::time::Duration,
    ) -> Self {
        Self {
            engine: RwLock::new(engine),
            cache: SearchCache::new(cache_ttl),
            roots: Mutex::new(roots.to_vec()),
            exclude: exclude_suffix.to_vec(),
            ttl: cache_ttl,
            sort_dirty: std::sync::atomic::AtomicBool::new(false),
            strict: true,
            history: Mutex::new(None),
            invalid: Mutex::new(HashSet::new()),
            retention_days: 30,
            compact_ratio: 0.2,
        }
    }

    /// 挂上删除历史（`serve` 在 `Service` 变成 `Arc` 之后调，因为过滤需要回查父目录）。
    pub fn attach_history(&self, h: std::sync::Arc<History>) {
        let mut g = match self.history.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        *g = Some(h);
    }

    pub fn history(&self) -> Option<std::sync::Arc<History>> {
        let g = match self.history.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        g.clone()
    }

    /// 路径是否还在索引里（删除历史 flush 时过滤用，等价 Go 的 `GetIdByPath(dir) != 0`）。
    pub fn has_path(&self, path: &str) -> bool {
        let e = match self.engine.read() {
            Ok(e) => e,
            Err(p) => p.into_inner(),
        };
        tree::resolve(&e, &tree::clean_path(path)).is_some()
    }

    /// 记一条删除历史（调用方已释放/不必持有写锁语义，这里只取需要的字段）。
    pub fn record_removal(&self, e: &Engine, id: u32, reason: &'static str) {
        let h = match self.history() {
            Some(h) => h,
            None => return,
        };
        let path = Service::path_of(e, id);
        let parent = match path.rfind('/') {
            Some(0) => "/".to_string(),
            Some(i) => path[..i].to_string(),
            None => ".".to_string(),
        };
        let mtime = e.store.mtime[id as usize];
        h.record(Row {
            path,
            name: e.name_of(id).to_string(),
            parent,
            is_dir: e.store.is_dir[id as usize],
            size: e.store.size[id as usize] as i64,
            mod_time: mtime,
            mod_time_ns: mtime.saturating_mul(1_000_000_000),
            deleted_at: history::now_secs(),
            reason,
        });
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
        // 结构变过（增量建/删）→ 先把排序数组重排一遍，否则按名称/大小/时间键会读到旧序
        self.ensure_sorted();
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

    /// 增量对账：把 `dirs` 里的每个目录，与磁盘上的直系子项比一遍——缺的补、多的删、
    /// size/mtime 变了的改。见 `watch.rs` 顶部的设计说明。
    ///
    /// 只在监听线程里调用（同一时刻只有一个写者），不阻塞读查询以外的操作。
    pub fn reconcile(&self, dirs: &[String]) -> ReconcileStats {
        self.reconcile_reasoned(dirs, &HashMap::new())
    }

    /// 带「删除原因」的增量对账。`reasons` 的键是**被删节点的全路径**，值取
    /// `deleted` / `moved_out`；没登记的按 `reconcile` 记（对账发现磁盘上没了）。
    pub fn reconcile_reasoned(
        &self,
        dirs: &[String],
        reasons: &HashMap<String, &'static str>,
    ) -> ReconcileStats {
        let begin = std::time::Instant::now();
        let mut st = ReconcileStats {
            dirs: dirs.len(),
            ..Default::default()
        };
        let mut e = match self.engine.write() {
            Ok(e) => e,
            Err(p) => p.into_inner(),
        };
        for d in dirs {
            let p = tree::clean_path(d);
            let dir_id = match tree::resolve(&e, &p) {
                Some(id) => id,
                // 目录本身不在索引里：它的父目录也在脏列表里，会在那一轮补上
                None => continue,
            };
            if !e.store.is_dir[dir_id as usize] {
                continue;
            }

            let reason_for = |full: &str| -> &'static str {
                reasons.get(full).copied().unwrap_or("reconcile")
            };

            let rd = std::fs::read_dir(&p);
            let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
            match rd {
                Ok(rd) => {
                    for ent in rd.flatten() {
                        let name = ent.file_name().to_string_lossy().to_string();
                        if self.exclude.iter().any(|s| name.ends_with(s.as_str())) {
                            continue;
                        }
                        let full = if p.ends_with('/') {
                            format!("{p}{name}")
                        } else {
                            format!("{p}/{name}")
                        };
                        let meta = match std::fs::metadata(&full) {
                            Ok(m) => m,
                            Err(_) => continue,
                        };
                        let is_dir = meta.is_dir();
                        let size = if is_dir { 0 } else { meta.len() };
                        let mtime = meta
                            .modified()
                            .ok()
                            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                            .map(|x| x.as_secs() as i64)
                            .unwrap_or(0);
                        seen.insert(name.clone());

                        match e.find_child(dir_id, &name) {
                            None => {
                                let id = e.insert(&name, dir_id, size, mtime, is_dir);
                                if is_dir {
                                    // 搬进来/新建的目录可能自带内容，立刻补扫
                                    let _ = walk(&mut e, Path::new(&full), id, &self.exclude);
                                    e.roll_subtree_sizes(id);
                                    let bytes = e.store.size[id as usize] as i64;
                                    if bytes > 0 {
                                        e.ancestors_add(id, bytes);
                                    }
                                } else if size > 0 {
                                    e.ancestors_add(id, size as i64);
                                }
                                st.added += 1;
                                st.changed += 1;
                            }
                            Some(c) => {
                                if e.store.is_dir[c as usize] != is_dir {
                                    // 文件↔目录互换：整棵删掉再按新的插
                                    e.remove_subtree(c);
                                    let id = e.insert(&name, dir_id, size, mtime, is_dir);
                                    if is_dir {
                                        let _ = walk(&mut e, Path::new(&full), id, &self.exclude);
                                        e.roll_subtree_sizes(id);
                                        let bytes = e.store.size[id as usize] as i64;
                                        if bytes > 0 {
                                            e.ancestors_add(id, bytes);
                                        }
                                    } else if size > 0 {
                                        e.ancestors_add(id, size as i64);
                                    }
                                    st.added += 1;
                                    st.removed += 1;
                                    st.changed += 1;
                                } else {
                                    let changed = e.store.mtime[c as usize] != mtime
                                        || (!is_dir && e.store.size[c as usize] != size);
                                    if changed {
                                        e.touch(c, size, mtime);
                                        st.touched += 1;
                                        st.changed += 1;
                                    }
                                }
                            }
                        }
                    }
                }
                Err(_) => {
                    // 目录已经消失（或无权读）：整棵当删除
                    self.record_removal(&e, dir_id, reason_for(&p));
                    e.remove_subtree(dir_id);
                    st.removed += 1;
                    st.changed += 1;
                    continue;
                }
            }

            // 索引里有、磁盘上没有的 → 整棵删
            let mut stale: Vec<u32> = Vec::new();
            let mut gone_names: Vec<String> = Vec::new();
            {
                let mut c = e.store.first_child[dir_id as usize];
                while c != NO_NODE {
                    let n = e.name_of(c);
                    // 已经删掉的节点还挂在链表上（只是 alive=false），别重复当「消失了」记历史
                    if e.store.alive[c as usize] && !seen.contains(n) {
                        gone_names.push(n.to_string());
                        stale.push(c);
                    }
                    c = e.store.next_sibling[c as usize];
                }
            }
            let _ = gone_names;
            for id in stale {
                let full = Service::path_of(&e, id);
                self.record_removal(&e, id, reason_for(&full));
                e.remove_subtree(id);
                st.removed += 1;
                st.changed += 1;
            }
        }

        if st.changed > 0 {
            e.rebuild_sort_arrays();
            drop(e);
            // 任何结构/属性变化都会让缓存的 id 列表过期：直接清空最省事（重建很便宜）
            self.cache.clear_all();
            self.sort_dirty
                .store(false, std::sync::atomic::Ordering::Relaxed);
        }
        st.elapsed_ms = begin.elapsed().as_secs_f64() * 1000.0;
        st
    }

    /// 当前「无效名称」节点集合的快照（`list`/`search` 回 `invalid` 标记用）。
    pub fn invalid_snapshot(&self) -> HashSet<u64> {
        match self.invalid.lock() {
            Ok(g) => g.clone(),
            Err(p) => p.into_inner().clone(),
        }
    }

    /// 当前根目录列表的快照。
    pub fn roots_snapshot(&self) -> Vec<String> {
        match self.roots.lock() {
            Ok(g) => g.clone(),
            Err(p) => p.into_inner().clone(),
        }
    }

    /// 新挂上来的根目录：拼进根列表后全量重建，语义等同 Go 的「盘挂回来后接上索引」。
    pub fn adopt_root(&self, root: &str) -> ReconcileStats {
        let mut all = self.roots_snapshot();
        if !all.iter().any(|r| r == root) {
            all.push(root.to_string());
        }
        self.rebuild_all(&all)
    }

    /// 全量重建（内核事件队列溢出时用），语义等同 Go 的 rescan。
    /// (存活, 墓碑) 节点数。
    pub fn size_counts(&self) -> (usize, usize) {
        let e = self.engine.read().unwrap_or_else(|p| p.into_inner());
        (e.live_len(), e.dead_len())
    }

    /// 回收墓碑：只搬内存，不重扫盘。
    ///
    /// `force = false` 时按 `compact_ratio` 判阈值（墓碑 > 存活 × 0.2）。
    /// 返回 (回收前节点数, 回收后节点数)；没触发或没有墓碑返回 `None`。
    pub fn compact(&self, force: bool) -> Option<(usize, usize)> {
        let (live, dead) = self.size_counts();
        if dead == 0 {
            return None;
        }
        if !force && (dead as f64) <= (live as f64) * self.compact_ratio {
            return None;
        }
        let old = live + dead;
        let _map = {
            let mut e = self.engine.write().unwrap_or_else(|p| p.into_inner());
            e.compact()
        };
        // 无效集合存的是 stable id，重排下标不影响它——不需要重映射。
        self.cache.clear_all();
        self.sort_dirty
            .store(false, std::sync::atomic::Ordering::Relaxed);
        Some((old, live))
    }

    /// 删除路径的统一收口：墓碑占比超阈值才回收，平时是一次读锁 + 两个整数比较。
    pub fn maybe_compact(&self) -> Option<(usize, usize)> {
        self.compact(false)
    }

    pub fn rebuild_all(&self, roots: &[String]) -> ReconcileStats {
        let begin = std::time::Instant::now();
        let mut st = ReconcileStats::default();
        let fresh = match Service::build(roots, &self.exclude, self.ttl) {
            Ok(s) => s,
            Err(_) => return st,
        };
        let new_engine = match fresh.engine.into_inner() {
            Ok(e) => e,
            Err(p) => p.into_inner(),
        };
        st.dirs = new_engine.store.len();
        st.changed = 1;
        {
            let mut e = match self.engine.write() {
                Ok(e) => e,
                Err(p) => p.into_inner(),
            };
            *e = new_engine;
        }
        match self.roots.lock() {
            Ok(mut g) => *g = roots.to_vec(),
            Err(p) => *p.into_inner() = roots.to_vec(),
        }
        self.cache.clear_all();
        st.elapsed_ms = begin.elapsed().as_secs_f64() * 1000.0;
        st
    }

    /// 结构变过就把三份排序数组重排；没变就什么都不做（`swap` 保证只干一次）。
    fn ensure_sorted(&self) {
        if !self
            .sort_dirty
            .swap(false, std::sync::atomic::Ordering::Relaxed)
        {
            return;
        }
        let mut e = match self.engine.write() {
            Ok(e) => e,
            Err(p) => p.into_inner(),
        };
        e.rebuild_sort_arrays();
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
            // 增量删除只打墓碑，倒排里还留着死 id：查询入口统一按 alive 过滤
            if !e.store.alive[id as usize] {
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
    // 按名字字节序排序后再插入：Go 的 `filepath.Walk` 就是字典序遍历，
    // id 顺序一致了，`sort.Slice` 里「同名同键按 id 兜底」的平局顺序才会一致。
    let mut ents: Vec<(Vec<u8>, std::path::PathBuf)> = rd
        .flatten()
        .map(|ent| (ent.file_name().to_string_lossy().as_bytes().to_vec(), ent.path()))
        .collect();
    ents.sort();
    for (name_bytes, path) in ents {
        let name = match std::str::from_utf8(&name_bytes) {
            Ok(n) => n,
            Err(_) => continue, // 非 UTF-8 文件名：Go 那边也是逐字节处理，这里跳过
        };
        if exclude_suffix.iter().any(|s| name.ends_with(s.as_str())) {
            continue;
        }
        let meta = match std::fs::metadata(&path) {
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
            walk(engine, &path, id, exclude_suffix)?;
        }
    }
    Ok(())
}

/// 子树里所有**文件**字节之和（目录节点的 size 是累计值，不重复计）。
#[allow(dead_code)]
fn subtree_bytes(e: &Engine, id: u32) -> i64 {
    let mut stack = vec![id];
    let mut n = 0i64;
    while let Some(cur) = stack.pop() {
        if !e.store.is_dir[cur as usize] {
            n += e.store.size[cur as usize] as i64;
        }
        let mut c = e.store.first_child[cur as usize];
        while c != NO_NODE {
            stack.push(c);
            c = e.store.next_sibling[c as usize];
        }
    }
    n
}
