//! 查询引擎：倒排归并出候选集 → 候选集长度就是总数 → 预排数组扫出「第几页」。
//!
//! 与 Go 侧的对应关系：
//! - `Search`（`main/file_index.go:540` 附近）的 allIDs + sortResults → 这里保留
//!   升序候选切片 `Scratch::buf` + `SortIndexes` 扫描取页；
//! - 候选集**不物化成位图**：`Total` 就是 `buf.len()`；`file_type` 过滤时遍历
//!   `dirs`（约 1 万条）在 `buf` 里二分；取页时把 `buf` 灌进带 epoch 的 `mark`
//!   数组（每线程 4MB，不清零），扫预排数组时一次数组读判定。
//!   （2026-12-09 实测：141k 命中时把 id 推进 RoaringBitmap 要 12.7ms，比求交还贵。）
//!
//! 内存归属（M3）：查询路径上的所有中间缓冲都放在**线程本地** `Scratch` 里，
//! `clear()` 保留容量，稳态下每次查询零分配。这是并发吞吐的关键：8 线程每秒
//! 上千次查询，每次 500KB 级的 malloc/free 会把 glibc 的 mmap 阈值（128KB）
//! 反复触发，munmap 又要做 TLB shootdown。

use std::cell::RefCell;
use std::sync::{Arc, Mutex, MutexGuard};

use crate::ngram::{gram_hash, intersect_sorted, GramScratch, NgramIndex};
use crate::node::{NodeStore, NO_NODE};
use crate::pool::NamePool;
use crate::sortidx::SortIndexes;
use roaring::RoaringBitmap;

/// 分阶段计时探针（临时用，编译期常量开关，release 下开销可忽略）。
pub mod timing {
    use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
    use std::time::Instant;

    pub static LOOKUP: AtomicU64 = AtomicU64::new(0); // gram 键查找 + 驱动集拷贝 + 求交
    pub static VERIFY: AtomicU64 = AtomicU64::new(0); // contains 精确校验
    pub static BITMAP: AtomicU64 = AtomicU64::new(0); // 候选 id → RoaringBitmap
    pub static TOTAL: AtomicU64 = AtomicU64::new(0); // 总数（含 dirs 位图求交）
    pub static PAGE: AtomicU64 = AtomicU64::new(0); // 扫预排序数组取本页
    pub static QUERIES: AtomicU64 = AtomicU64::new(0);

    pub struct Span(&'static AtomicU64, Option<Instant>);

    #[inline]
    pub fn span(c: &'static AtomicU64) -> Span {
        Span(c, Some(Instant::now()))
    }

    impl Drop for Span {
        fn drop(&mut self) {
            if let Some(t) = self.1 {
                self.0.fetch_add(t.elapsed().as_nanos() as u64, Relaxed);
            }
        }
    }

    pub fn reset() {
        for c in [&LOOKUP, &VERIFY, &BITMAP, &TOTAL, &PAGE, &QUERIES] {
            c.store(0, Relaxed);
        }
    }

    /// 每个阶段的总微秒
    pub fn report() -> String {
        let r = |c: &AtomicU64| c.load(Relaxed) / 1000;
        let q = QUERIES.load(Relaxed).max(1);
        format!(
            "查表 {}µs  校验 {}µs  建位图 {}µs  总数 {}µs  取页 {}µs  （每次查询：查表 {:.0} 校验 {:.0} 建位图 {:.0} 总数 {:.0} 取页 {:.0}，共 {} 次）",
            r(&LOOKUP),
            r(&VERIFY),
            r(&BITMAP),
            r(&TOTAL),
            r(&PAGE),
            r(&LOOKUP) as f64 / q as f64,
            r(&VERIFY) as f64 / q as f64,
            r(&BITMAP) as f64 / q as f64,
            r(&TOTAL) as f64 / q as f64,
            r(&PAGE) as f64 / q as f64,
            QUERIES.load(Relaxed)
        )
    }
}

pub const SORT_BY_TIME: u8 = 0;
pub const SORT_BY_NAME: u8 = 1;
pub const SORT_BY_SIZE: u8 = 2;

pub const ORDER_DESC: u8 = 0;
pub const ORDER_ASC: u8 = 1;

pub const FT_ALL: u8 = 0;
pub const FT_DIR: u8 = 1;
pub const FT_FILE: u8 = 2;

#[derive(Clone, Debug)]
pub struct Query {
    pub keywords: Vec<String>,
    pub sort_by: u8,
    pub sort_order: u8,
    pub file_type: u8,
    pub offset: usize,
    pub limit: usize,
    pub root: Option<u32>,
}

impl Default for Query {
    fn default() -> Self {
        Self {
            keywords: Vec::new(),
            sort_by: SORT_BY_TIME,
            sort_order: ORDER_DESC,
            file_type: FT_ALL,
            offset: 0,
            limit: 20,
            root: None,
        }
    }
}

pub struct Outcome {
    /// 满足筛选条件的总数（不是返回条数）
    pub total: u64,
    /// 本页的节点 id
    pub ids: Vec<u32>,
}

/// 查询期复用缓冲（每线程一份）。
pub struct Scratch {
    gram: GramScratch,
    /// 当前关键词的 gram 哈希
    hs: Vec<u64>,
    /// 第一个关键词的候选集（升序）
    buf: Vec<u32>,
    /// 后续关键词的候选集（升序），与 `buf` 求交
    buf2: Vec<u32>,
    /// 子树 id 收集缓冲
    ids: Vec<u32>,
    /// 子树位图（只有带 root 的查询才用）
    sub: RoaringBitmap,
    /// 候选集成员标记：`mark[id] == epoch` 即命中（epoch 自增，不清零）
    mark: Vec<u32>,
    epoch: u32,
}

impl Scratch {
    fn new() -> Self {
        Scratch {
            gram: GramScratch::new(),
            hs: Vec::with_capacity(16),
            buf: Vec::new(),
            buf2: Vec::new(),
            ids: Vec::new(),
            sub: RoaringBitmap::new(),
            mark: Vec::new(),
            epoch: 0,
        }
    }
}

thread_local! {
    static SCRATCH: RefCell<Scratch> = RefCell::new(Scratch::new());
}

pub struct Engine {
    pub store: NodeStore,
    pub pool: NamePool,
    pub ngram: NgramIndex,
    /// 倒排增量自动合并的**下限**（新增文件数）。实际阈值 = `max(存活节点数 × 2, 这个值)`，
    /// 0 表示关掉自动合并（只能靠回收/换盘/手动重建来并增量）。见 `docs/current/索引与搜索.md`。
    pub ngram_compact_min: u32,
    pub sort: SortIndexes,
    /// 所有目录 id 的位图（约 1M 节点的 1% 时 ~2KB）
    pub dirs: RoaringBitmap,
    /// 每个目录「已被删掉的子孙字节数」，按 id 索引（对齐 Go 的 `dirShrink`）。
    ///
    /// 为什么需要：子文件先被删会把目录自己的 `size` 扣到 0，等目录本身被删时再记历史，
    /// 记下来的就是 0 —— 而 Go 会在记录时把扣掉的量加回来（`takeDirShrink`）。
    /// 删除按「子先父后」到达是常态（`rm -rf` 的 inotify 顺序），所以这一本账不能省。
    pub dir_shrink: Vec<i64>,
    /// 目录累计大小是否已经卷算过（`finish_build` 幂等用）
    pub sizes_rolled: bool,
    /// 变更日志（`persist::wal`）；`None` = 不落盘（单机 bench、只读副本）。
    ///
    /// 放在**自己的 `Arc<Mutex<_>>` 里而不是裸结构体**：落盘（`flush`/`flush_sync`）
    /// 只碰 WAL 的文件缓冲、不动索引，让它们去拿 `engine` 写锁等于把一个几十微秒的
    /// `write_all` 摊到所有查询和插入头上。现在 `Service::flush_wal` 只需读锁克隆
    /// 这个 `Arc`（或直接用缓存的句柄），真正的锁是 WAL 自己的。
    pub wal: Option<Arc<Mutex<crate::persist::wal::Wal>>>,
    /// 重放/建库期间关日志：否则会把「加载」当成「变更」，日志自我繁殖
    /// （对应 Go 的 `dirtyEnabled` / `replaying` 两个开关）。
    log_suspended: bool,
    /// 结构层改动计数：`compact_plan` 记下它，`compact_apply` 前比对，
    /// 期间有人写过就说明计划已过期（否则会把新写入静默丢掉）。
    pub gen: u64,
    /// 插入路径计时：`push_node`（名字池 + 结构列 + WAL 编码）累计纳秒
    pub push_ns: std::sync::atomic::AtomicU64,
    /// 插入路径计时：`ngram.add` 累计纳秒
    pub gram_ns: std::sync::atomic::AtomicU64,
}

/// 墓碑回收的「锁外产物」：新结构 + 新倒排 + `map[旧id] = 新id`（墓碑为 `NO_NODE`）。
///
/// 拆成 `compact_plan`（只读借用，锁外跑 496ms@1M）+ `compact_apply`（写锁内只换指针）
/// 两步，是为了让回收不再把查询堵半秒；代价是准备期间新旧两份同时在内存里。
pub struct CompactPlan {
    pub map: Vec<u32>,
    pub store: NodeStore,
    pub pool: NamePool,
    pub sort: SortIndexes,
    pub dirs: RoaringBitmap,
    pub ngram: NgramIndex,
    /// 墓碑数量（0 表示没有可回收的，调用方直接丢弃 plan）
    pub dead: usize,
    /// 造这份计划时的 `Engine::gen`；应用前比对，不一致说明期间写过，计划作废
    pub gen: u64,
}

impl Engine {
    pub fn new(cap: usize) -> Self {
        let mut store = NodeStore::with_capacity(cap);
        let mut pool = NamePool::with_capacity(cap * 24);
        // 0 号节点固定为根目录 "/"
        let (off, len) = pool.intern("/");
        store.push(off, len, NO_NODE, 0, 0, true);
        let mut dirs = RoaringBitmap::new();
        dirs.insert(0);
        Self {
            store,
            pool,
            ngram: NgramIndex::new(1, 10),
            ngram_compact_min: 500_000,
            sort: SortIndexes {
                by_time: vec![0],
                by_name: vec![0],
                by_size: vec![0],
            },
            dirs,
            dir_shrink: vec![0],
            sizes_rolled: false,
            wal: None,
            log_suspended: false,
            gen: 0,
            push_ns: std::sync::atomic::AtomicU64::new(0),
            gram_ns: std::sync::atomic::AtomicU64::new(0),
        }
    }

    /// 插入一个节点，**只维护结构层**（名字池/父指针/普通字段）。
    ///
    /// 建库走两遍扫描（`finish_build`），不需要在线维护倒排；运行期插入请用
    /// `insert`（它会同时更新倒排增量层）。
    pub fn push_node(&mut self, name: &str, parent: u32, size: u64, mtime: i64, is_dir: bool) -> u32 {
        self.gen = self.gen.wrapping_add(1);
        let (off, len) = self.pool.intern(name);
        let id = self.store.push(off, len, parent, size, mtime, is_dir);
        if self.dir_shrink.len() <= id as usize {
            self.dir_shrink.resize(id as usize + 1, 0);
        }
        if is_dir {
            self.dirs.insert(id);
        }
        self.log_upsert(id, name, size, mtime, is_dir);
        id
    }

    /// 运行期插入：结构层 + 倒排增量层。
    pub fn insert(&mut self, name: &str, parent: u32, size: u64, mtime: i64, is_dir: bool) -> u32 {
        let t0 = std::time::Instant::now();
        let id = self.push_node(name, parent, size, mtime, is_dir);
        let t1 = std::time::Instant::now();
        self.ngram.add(name, id);
        let t2 = std::time::Instant::now();
        let r = std::sync::atomic::Ordering::Relaxed;
        self.push_ns
            .fetch_add((t1 - t0).as_nanos() as u64, r);
        self.gram_ns
            .fetch_add((t2 - t1).as_nanos() as u64, r);
        // 增量超过阈值就整体重建一次。阈值 = max(存活数 × 2, 配置下限)：
        // 乘以 2 让重建次数是 O(log N)、摊到每次插入是 O(1)；下限护住小库，
        // 免得 churn 起来几百次全量重写（历史上写死 400 万，小库永不合并、大库堆到 1GB）。
        if self.ngram_compact_min > 0 {
            let at = self
                .ngram
                .files_at_merge()
                .saturating_mul(2)
                .max(self.ngram_compact_min);
            if self.ngram.needs_compact(at) {
                let t0 = std::time::Instant::now();
                self.ngram.compact();
                let live = self.store.live() as u32;
                self.ngram.set_files_at_merge(live);
                // 合并要重写整份倒排（1M 约几百毫秒起），线上看到这行就知道查询会抖一下
                eprintln!(
                    "[sfsd] 倒排增量合并: 基线 {} 条 / 存活 {} 文件 / {}ms（阈值 {}）",
                    self.ngram.posting_len(),
                    live,
                    t0.elapsed().as_millis(),
                    at
                );
            }
        }
        id
    }

    /// 全量重建：倒排两遍扫描直构 CSR + 排序数组重建（等价 Go 的 `RebuildAllIndexes`）。
    pub fn finish_build(&mut self) {
        // 目录大小 = 子树累计字节（Go 侧由 `UpsertParentSize` 增量维护）。
        // 倒序一遍即可：子节点 id 一定大于父节点 id，轮到某个目录时它已经吸收完子孙。
        if !self.sizes_rolled {
            let NodeStore {
                size,
                parent,
                ..
            } = &mut self.store;
            for id in (1..size.len()).rev() {
                let p = parent[id];
                if p != NO_NODE {
                    let v = size[id];
                    size[p as usize] += v;
                }
            }
            self.sizes_rolled = true;
        }

        let Engine {
            store,
            pool,
            ngram,
            ..
        } = self;
        ngram.build_bulk(store.len() as u32, |id| {
            pool.get(
                store.name_off[id as usize],
                store.name_len[id as usize],
            )
        });
        self.sort = SortIndexes::build(&self.store, &self.pool);
        // 建库收尾：基线就是全部语料，下一次自动合并要等到「再插两倍」
        self.ngram.set_files_at_merge(self.store.live() as u32);
    }

    /// 逻辑删除：打墓碑即可，倒排与排序数组都不动（查询时按 `alive` 过滤）。
    pub fn remove(&mut self, id: u32) {
        self.gen = self.gen.wrapping_add(1);
        let was_alive = self.store.alive.get(id as usize).copied().unwrap_or(false);
        let sid = self.store.stable_of(id);
        // 删一个节点＝父目录少掉这么多字节：记进 `dir_shrink`，等父目录自己被删时
        // 再「加回来」写进删除历史（Go 的 noteDirShrink/takeDirShrink）。
        if was_alive {
            let p = self.store.parent[id as usize];
            let bytes = self.store.size[id as usize] as i64;
            if p != NO_NODE && self.dir_shrink.len() > p as usize {
                self.dir_shrink[p as usize] += bytes;
            }
            // 父目录的累计大小也要跟着减：Go 删节点时会 `UpdSize` 把父链扣掉。
            // 不扣的话目录 size 会一直停在删除前的值，删除历史里再叠加 `dir_shrink`
            // 就成了双份（对拍 c2/c15 会看到 12 而 Go 是 6）。
            self.ancestors_add(id, -bytes);
        }
        if self.dir_shrink.len() > id as usize {
            self.dir_shrink[id as usize] = 0;
        }
        self.dirs.remove(id);
        self.store.remove(id);
        if was_alive {
            self.log_delete(sid);
        }
    }

    /// 取走并清零某个目录累计的「被删子孙字节数」（`record_removal` 记目录大小时用）。
    pub fn take_dir_shrink(&mut self, id: u32) -> i64 {
        match self.dir_shrink.get_mut(id as usize) {
            Some(v) if *v != 0 => std::mem::replace(v, 0),
            _ => 0,
        }
    }

    /// 结构变过（增量增删）后重排三份排序数组。1M 条约 140ms，只在需要时调。
    pub fn rebuild_sort_arrays(&mut self) {
        self.sort = SortIndexes::build(&self.store, &self.pool);
    }

    // ---------- 变更日志（WAL） ----------

    /// 挂上变更日志：之后的 `push_node`/`touch`/`remove*` 都追加写盘。
    pub fn attach_wal(&mut self, path: &std::path::Path) -> std::io::Result<()> {
        self.attach_wal_sized(path, crate::persist::wal::DEFAULT_BUF_CAP)
    }

    /// 同 `attach_wal`，攒批缓冲大小由配置给（`walBufBytes`）。
    pub fn attach_wal_sized(&mut self, path: &std::path::Path, buf_cap: usize) -> std::io::Result<()> {
        // 父目录不存在就先建：冷启动时快照目录可能还没被创建，WAL 打不开就
        // 等于「崩溃丢变更」，而用户没理由为此手工 mkdir。
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        self.wal = Some(Arc::new(Mutex::new(crate::persist::wal::Wal::open_with(
            path, buf_cap,
        )?)));
        Ok(())
    }

    /// 取 WAL 的锁。中毒（别的线程在持锁期间 panic）也照用里面的数据：
    /// 日志丢了等于丢变更，不能因为一次 panic 就再也不落盘。
    pub(crate) fn wal_lock(&self) -> Option<MutexGuard<'_, crate::persist::wal::Wal>> {
        self.wal
            .as_ref()
            .map(|w| w.lock().unwrap_or_else(|p| p.into_inner()))
    }

    /// WAL 句柄的克隆（给 `Service` 缓存，避免每次落盘都抢一次 `engine` 读锁）。
    pub fn wal_handle(&self) -> Option<Arc<Mutex<crate::persist::wal::Wal>>> {
        self.wal.clone()
    }

    /// 当前日志字节数（定时 checkpoint 的判据）。
    pub fn wal_bytes(&self) -> u64 {
        self.wal_lock().map(|w| w.bytes()).unwrap_or(0)
    }

    /// 日志是否只有文件头（没东西可封存）。
    pub fn wal_is_empty(&self) -> bool {
        self.wal_lock().map(|w| w.is_empty()).unwrap_or(true)
    }

    /// 把 WAL 的攒批缓冲落到文件。
    ///
    /// 调用时机是「一次写 bursts 结束」——目前是对账（`reconcile_reasoned`）收尾：
    /// 一个 500ms 防抖窗口里可能有上百个文件变更，攒成一次 `write_all` 落盘，
    /// 既有 Go 的批写效果，又不会像 32KB 缓冲那样在 kill -9 时丢掉「一整批零散改动」。
    pub fn flush_wal(&mut self) -> std::io::Result<()> {
        match self.wal_lock() {
            Some(mut w) => w.flush(),
            None => Ok(()),
        }
    }

    /// WAL 缓冲里有没落盘的记录（给 100ms 定时线程用，不拿任何锁）。
    pub fn wal_pending(&self) -> bool {
        self.wal_lock().map(|w| w.pending()).unwrap_or(false)
    }

    /// 落盘并 `fdatasync`，对齐 Go 的 100ms ticker。
    pub fn flush_wal_sync(&mut self) -> std::io::Result<()> {
        match self.wal_lock() {
            Some(mut w) => w.flush_sync(),
            None => Ok(()),
        }
    }

    /// 把活动日志封存成增量段（checkpoint 的非合并路径）。返回是否真的封了一份。
    pub fn seal_wal_to(&mut self, target: &std::path::Path) -> std::io::Result<bool> {
        if self.wal_is_empty() {
            return Ok(false);
        }
        if let Some(parent) = target.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        match self.wal_lock() {
            Some(mut w) => w.seal(target).map(|_| true),
            None => Ok(false),
        }
    }

    /// 建库/重建期间关日志（否则扫盘会把整个磁盘记成「变更」）。
    pub fn suspend_log(&mut self) {
        self.log_suspended = true;
    }

    pub fn resume_log(&mut self) {
        self.log_suspended = false;
    }

    /// 记一条 upsert。字段由调用方传入（`push_node` 有现成的，`touch` 回查名字池）。
    fn log_upsert(&mut self, id: u32, name: &str, size: u64, mtime: i64, is_dir: bool) {
        if self.log_suspended || id == 0 || self.wal.is_none() {
            return;
        }
        let parent = self.store.parent[id as usize];
        let parent_stable = if parent == NO_NODE { 0 } else { self.store.stable_of(parent) };
        let stable = self.store.stable_of(id);
        if let Some(mut w) = self.wal_lock() {
            // 日志写失败不阻断业务：内存索引已经生效，最坏丢这一段重放
            let _ = w.append_upsert(stable, parent_stable, name, size, mtime, is_dir);
        }
    }

    fn log_delete(&mut self, stable: u64) {
        if self.log_suspended || self.wal.is_none() {
            return;
        }
        if let Some(mut w) = self.wal_lock() {
            let _ = w.append_delete(stable);
        }
    }

    /// 重放单个日志/增量段（启动时在「快照加载完成」之后调用）。返回 (upsert 条数, delete 条数)。
    ///
    /// 幂等：upsert 命中已存在的 stable 只更新元数据，delete 命中已删节点是空操作，
    /// 所以「快照已落盘、WAL 还没清空」时重复重放不会出错。
    pub fn replay_wal(&mut self, path: &std::path::Path) -> Result<(usize, usize), String> {
        self.replay_logs(&[path.to_path_buf()])
    }

    /// 按顺序重放多个日志/增量段，**只重算一次**目录大小与排序数组。
    ///
    /// 顺序必须是「增量段按序号升序，最后才是活动日志」，否则新的变更会被旧的覆盖。
    pub fn replay_logs(&mut self, paths: &[std::path::PathBuf]) -> Result<(usize, usize), String> {
        let mut all = Vec::new();
        for p in paths {
            all.extend(crate::persist::wal::read(p)?);
        }
        if all.is_empty() {
            return Ok((0, 0));
        }
        let recs = all;
        let was = self.log_suspended;
        self.log_suspended = true;
        let (mut upserts, mut deletes) = (0usize, 0usize);
        for r in recs {
            match r {
                crate::persist::wal::Record::Upsert {
                    stable,
                    parent_stable,
                    name,
                    size,
                    mtime,
                    is_dir,
                } => {
                    let np = self.store.index_of(parent_stable);
                    if let Some(d) = self.store.index_of(stable) {
                        if !self.store.alive[d as usize] {
                            continue;
                        }
                        self.store.size[d as usize] = size;
                        self.store.mtime[d as usize] = mtime;
                        // 改名/移动也走 upsert：父或名字变了要把链接改过去
                        let (off, len) = (self.store.name_off[d as usize], self.store.name_len[d as usize]);
                        let renamed = self.pool.get(off, len) != name;
                        let moved = np.is_some_and(|p| self.store.parent[d as usize] != p);
                        if (renamed || moved) && np.is_some() {
                            let p = np.unwrap();
                            self.store.detach(d);
                            let (noff, nlen) = self.pool.intern(&name);
                            self.store.attach(d, p, noff, nlen);
                        }
                        upserts += 1;
                    } else if let Some(p) = np {
                        let (off, len) = self.pool.intern(&name);
                        let id = self.store.push_stable(stable, off, len, p, size, mtime, is_dir);
                        if is_dir {
                            self.dirs.insert(id);
                        }
                        // 新节点的名字要进倒排，否则重启后搜不到它
                        self.ngram.add(&name, id);
                        upserts += 1;
                    }
                    // 父节点不存在（父的记录被 checkpoint 吃掉了）：丢掉这条，父靠扫盘补
                }
                crate::persist::wal::Record::Delete { stable } => {
                    if let Some(d) = self.store.index_of(stable) {
                        self.remove_subtree(d);
                        deletes += 1;
                    }
                }
            }
        }
        self.log_suspended = was;
        if upserts > 0 || deletes > 0 {
            // 重放里没有走 `ancestors_add`，目录大小要整体重算；排序数组同理
            self.rebuild_dir_sizes();
            self.rebuild_sort_arrays();
        }
        Ok((upserts, deletes))
    }

    /// 自底向上重算所有目录的累计字节（等价 Go 的 `rebuildDirSizes`）。
    pub fn rebuild_dir_sizes(&mut self) {
        let NodeStore {
            size,
            parent,
            is_dir,
            alive,
            ..
        } = &mut self.store;
        for i in 0..size.len() {
            if is_dir[i] {
                size[i] = 0;
            }
        }
        for id in (1..size.len()).rev() {
            if !alive[id] {
                continue;
            }
            let p = parent[id];
            if p != NO_NODE && alive[p as usize] {
                let v = size[id];
                size[p as usize] += v;
            }
        }
        self.sizes_rolled = true;
    }

    /// 存活节点数。
    pub fn live_len(&self) -> usize {
        self.store.live()
    }

    /// 墓碑数（删了但槽位还占着）。
    pub fn dead_len(&self) -> usize {
        self.store.dead()
    }

    /// 回收墓碑：**只重排内存，不重扫盘**。
    ///
    /// 把存活节点按旧 id 顺序压成 `0..存活数` 的连续区间，跟着搬的有：结构数组、
    /// 名字池、倒排（含增量段）、三份排序数组、目录位图。返回 `map[旧id] = 新id`
    /// （墓碑项是 `NO_NODE`），调用方据此改写自己手里存着的 id 集合。
    ///
    /// 1M 节点约 200–400ms，大头是 6000 万条 posting 的重写；比 `rebuild_all`
    /// 的重新建库（8.8s，要 readdir + stat 整个盘）便宜一个量级。
    /// 回收墓碑的「锁外产物」：新结构 + 新倒排 + 旧 id → 新 id 映射。
    ///
    /// 把 496ms（1M）从写锁内挪到写锁外：`compact_plan()` 只借 `&self`，查询照常跑；
    /// `compact_apply()` 才拿写锁，只做指针替换（微秒级）。代价是准备期间新旧两份
    /// 同时在内存里（1M 约 +415MB）。
    pub fn compact_plan(&self) -> CompactPlan {
        let n_old = self.store.len();
        let mut map = vec![NO_NODE; n_old];
        let mut next = 0u32;
        for id in 0..n_old {
            if self.store.alive[id] {
                map[id] = next;
                next += 1;
            }
        }
        let dead = n_old - next as usize;

        // 1) 结构数组 + 名字池：按旧 id 升序推入新 store。
        //    父 id 一定小于子 id，所以推入时父一定已就位；`push` 是头插，
        //    升序推入刚好还原原来的「新的在前」子节点顺序。
        let mut pool = NamePool::with_capacity(self.pool.bytes() as usize);
        let mut ns = NodeStore::with_capacity(next as usize);
        {
            let store = &self.store;
            for id in 0..n_old {
                if !store.alive[id] {
                    continue;
                }
                let name = self.pool.get(store.name_off[id], store.name_len[id]);
                let (off, len) = pool.intern(name);
                let p = store.parent[id];
                let np = if p == NO_NODE || !store.alive[p as usize] {
                    NO_NODE
                } else {
                    map[p as usize]
                };
                // 对外 id 原样搬过去：前端分页、历史、无效集合都不受回收影响
                ns.push_stable(
                    store.stable[id],
                    off,
                    len,
                    np,
                    store.size[id],
                    store.mtime[id],
                    store.is_dir[id],
                );
            }
        }

        // 2) 三份排序数组：滤掉墓碑、换新 id（映射单调，顺序不变）
        let remap_arr = |v: &[u32]| -> Vec<u32> {
            let mut out = Vec::with_capacity(v.len());
            for &id in v {
                let nid = map.get(id as usize).copied().unwrap_or(NO_NODE);
                if nid != NO_NODE {
                    out.push(nid);
                }
            }
            out
        };
        let sort = SortIndexes {
            by_time: remap_arr(&self.sort.by_time),
            by_name: remap_arr(&self.sort.by_name),
            by_size: remap_arr(&self.sort.by_size),
        };

        // 3) 目录位图重建
        let mut dirs = RoaringBitmap::new();
        for id in 0..ns.len() {
            if ns.is_dir[id] {
                dirs.insert(id as u32);
            }
        }

        // 4) 倒排：**构造副本**而不是原地改（原地改就得在写锁内跑这 500ms）
        let ngram = self.ngram.remapped(&map);

        CompactPlan {
            map,
            store: ns,
            pool,
            sort,
            dirs,
            ngram,
            dead,
            gen: self.gen,
        }
    }

    /// 锁内应用：只换指针，不做任何 O(倒排) 的活。
    pub fn compact_apply(&mut self, plan: CompactPlan) -> Vec<u32> {
        self.store = plan.store;
        self.pool = plan.pool;
        self.sort = plan.sort;
        self.dirs = plan.dirs;
        self.ngram = plan.ngram;
        // 回收换了 id 空间，这本账跟着作废（与 Go 重启后丢失 shrink 代价相同）
        self.dir_shrink = vec![0; self.store.len()];
        // 回收后基线缩了，阈值按新的存活数重算
        self.ngram.set_files_at_merge(self.store.live() as u32);
        plan.map
    }

    pub fn compact(&mut self) -> Vec<u32> {
        let plan = self.compact_plan();
        if plan.dead == 0 {
            return plan.map; // 没有墓碑
        }
        self.compact_apply(plan)
    }

    /// 把 `start` 之后新插入的那棵子树的目录大小卷算出来（子节点 id 一定大于父节点）。
    /// 增量插入时用：`push_node` 只看单个节点，目录的累计字节得事后补。
    pub fn roll_subtree_sizes(&mut self, start: u32) {
        let n = self.store.len();
        for id in (start as usize..n).rev() {
            let p = self.store.parent[id];
            if p != NO_NODE && p >= start {
                let v = self.store.size[id];
                self.store.size[p as usize] += v;
            }
        }
    }

    /// 按名字找直系子节点（走 `first_child`/`next_sibling` 链表，不建 path→id 表）。
    pub fn find_child(&self, parent: u32, name: &str) -> Option<u32> {
        let mut c = self.store.first_child[parent as usize];
        while c != NO_NODE {
            if self.store.alive[c as usize] && self.name_of(c) == name {
                return Some(c);
            }
            c = self.store.next_sibling[c as usize];
        }
        None
    }

    /// 把字节增量加到 `id` 的所有祖先目录上（目录大小 = 子树累计）。
    pub fn ancestors_add(&mut self, id: u32, delta: i64) {
        let mut cur = self.store.parent[id as usize];
        while cur != NO_NODE {
            let v = self.store.size[cur as usize] as i64 + delta;
            self.store.size[cur as usize] = v.max(0) as u64;
            cur = self.store.parent[cur as usize];
        }
    }

    /// 更新一个已存在节点的 size/mtime（结构不变）。目录的 size 是累计值，
    /// 只由子孙的变化带着走，这里不直接改写。
    pub fn touch(&mut self, id: u32, size: u64, mtime: i64) {
        if !self.store.is_dir[id as usize] {
            let old = self.store.size[id as usize];
            self.store.size[id as usize] = size;
            if size != old {
                self.ancestors_add(id, size as i64 - old as i64);
            }
        }
        self.store.mtime[id as usize] = mtime;
        let off = self.store.name_off[id as usize];
        let len = self.store.name_len[id as usize];
        let name = self.pool.get(off, len).to_string();
        let (now_size, now_mtime, is_dir) = (
            self.store.size[id as usize],
            self.store.mtime[id as usize],
            self.store.is_dir[id as usize],
        );
        self.log_upsert(id, &name, now_size, now_mtime, is_dir);
    }

    /// 改名 / 移动：改父指针和名字，**子树不用动**（子项的路径是父指针拼出来的）。
    ///
    /// 新名字的 gram 追加进倒排；旧名字的留在里面（倒排追加式，删不掉），
    /// 查询时靠严格模式的子串校验把它滤掉，只是多算几个桶。
    pub fn move_node(&mut self, id: u32, new_parent: u32, new_name: &str) -> bool {
        let i = id as usize;
        if i >= self.store.len() || !self.store.alive[i] {
            return false;
        }
        let old_parent = self.store.parent[i];
        let (off, len) = (self.store.name_off[i], self.store.name_len[i]);
        let old_name = self.pool.get(off, len);
        if old_parent == new_parent && old_name == new_name {
            return false; // 原地改名（大小写敏感文件系统上可能同名），结构不动
        }
        self.gen = self.gen.wrapping_add(1);
        let bytes = self.store.size[i] as i64;
        if old_parent != new_parent {
            // 先按「父还是老的」扣，再挂到新父上加回来，目录累计字节才不串
            self.ancestors_add(id, -bytes);
        }
        self.store.detach(id);
        let (noff, nlen) = self.pool.intern(new_name);
        self.store.attach(id, new_parent, noff, nlen);
        if old_parent != new_parent {
            self.ancestors_add(id, bytes);
        }
        self.ngram.add(new_name, id);
        let (sz, mt, is_dir) = (
            self.store.size[i],
            self.store.mtime[i],
            self.store.is_dir[i],
        );
        self.log_upsert(id, new_name, sz, mt, is_dir);
        true
    }

    /// 删除整棵子树：逐个打墓碑，并把子树字节数从祖先里扣掉。返回删掉的节点数。
    pub fn remove_subtree(&mut self, id: u32) -> usize {
        let root_alive = self.store.alive.get(id as usize).copied().unwrap_or(false);
        let root_stable = self.store.stable_of(id);
        // 整棵子树只写**一条** delete 记录（重放时按 stable 找到根再展开删），
        // 否则删掉一个 10 万节点的目录就是 10 万条日志。
        let was = self.log_suspended;
        self.log_suspended = true;
        let mut stack = vec![id];
        let mut total_bytes = 0i64;
        let mut n = 0usize;
        while let Some(cur) = stack.pop() {
            // 已经被删过的（同一批里父目录先被删、子项又被单独对账到）不再重复扣字节
            if !self.store.alive[cur as usize] {
                continue;
            }
            n += 1;
            if !self.store.is_dir[cur as usize] {
                total_bytes += self.store.size[cur as usize] as i64;
            }
            let mut c = self.store.first_child[cur as usize];
            while c != NO_NODE {
                stack.push(c);
                c = self.store.next_sibling[c as usize];
            }
            self.remove(cur);
        }
        if total_bytes != 0 {
            self.ancestors_add(id, -total_bytes);
        }
        self.log_suspended = was;
        if root_alive {
            self.log_delete(root_stable);
        }
        n
    }

    /// 分批删除的一「块」：从 `stack` 弹出最多 `budget` 个节点删掉，子节点压回 `stack`。
    /// 返回 (删掉的节点数, 这一块里文件的字节数)。
    ///
    /// 语义与 `remove_subtree` 的单块一致（逐个打墓碑、跳过已删），差别只有
    /// **不在这里上卷祖先字节、也不写 delete 记录**——那两件事留给
    /// `finish_remove_subtree` 在所有块跑完后一次做完，否则删 10 万节点的目录
    /// 会写出 10 万条日志。
    pub fn remove_subtree_chunk(&mut self, stack: &mut Vec<u32>, budget: usize) -> (usize, i64) {
        let mut n = 0usize;
        let mut bytes = 0i64;
        while n < budget {
            let Some(cur) = stack.pop() else { break };
            if !self.store.alive[cur as usize] {
                continue;
            }
            n += 1;
            if !self.store.is_dir[cur as usize] {
                bytes += self.store.size[cur as usize] as i64;
            }
            let mut c = self.store.first_child[cur as usize];
            while c != NO_NODE {
                stack.push(c);
                c = self.store.next_sibling[c as usize];
            }
            self.remove(cur);
        }
        (n, bytes)
    }

    /// 分批删除的收尾：把子树字节数从祖先扣掉，并为整棵子树写**一条** delete 记录。
    pub fn finish_remove_subtree(&mut self, root: u32, root_stable: u64, root_alive: bool, bytes: i64) {
        if bytes != 0 {
            self.ancestors_add(root, -bytes);
        }
        if root_alive {
            self.log_delete(root_stable);
        }
    }

    /// 一条关键词的候选 id（升序）写入 `out`，返回是否非空。
    ///
    /// 全流程零分配：关键词哈希用调用方缓冲，倒排求交就地写回。
    fn keyword_into(
        &self,
        kw: &str,
        gram: &mut GramScratch,
        hs: &mut Vec<u64>,
        out: &mut Vec<u32>,
    ) -> bool {
        self.ngram.keyword_hashes(kw, gram, hs);
        if hs.is_empty() {
            // 比最短 gram 还短的关键词：倒排用不上，退化成全量（由 contains 过滤）
            out.clear();
            for id in 0..self.store.len() as u32 {
                if self.store.alive[id as usize] {
                    out.push(id);
                }
            }
            return !out.is_empty();
        }

        // 用最少的那条倒排当驱动集
        // 关键词本身就是一条 gram（无分隔符、长度 ≤ MaxGram）时，它的倒排**就是精确集**，
        // 不必再跟 `2`/`0`/`1` 这些 df 上十万的子 gram 求交（那要扫几十万条无关 id）。
        let t_lookup = timing::span(&timing::LOOKUP);
        let lowered = std::str::from_utf8(gram.lowered()).unwrap_or("");
        if self.ngram.keyword_is_gram(lowered) {
            let h = gram_hash(gram.lowered());
            if self.ngram.count_hash(h) == 0 {
                out.clear();
                return false;
            }
            self.ngram.fill_hash(out, h);
            out.retain(|&id| self.store.alive[id as usize]);
            return !out.is_empty();
        }

        let mut best = 0usize;
        let mut best_n = u32::MAX;
        for (i, &h) in hs.iter().enumerate() {
            let n = self.ngram.count_hash(h);
            if n < best_n {
                best_n = n;
                best = i;
            }
        }
        self.ngram.fill_hash(out, hs[best]);
        for (i, &h) in hs.iter().enumerate() {
            if i == best {
                continue;
            }
            self.ngram.intersect_hash(out, h);
            if out.is_empty() {
                return false;
            }
        }
        drop(t_lookup);
        let _t_verify = timing::span(&timing::VERIFY);
        // 走到这里的都是「不是单条 gram」的长关键词，只能求交后再校验。
        // 不逐条 `to_lowercase()`（141k 次分配 + Unicode 大小写映射，实测占了大头），
        // 改成按字节扫、只折叠 ASCII，零分配。
        let needle = gram.lowered();
        out.retain(|&id| {
            self.store.alive[id as usize] && contains_ci(self.name_of(id).as_bytes(), needle)
        });
        !out.is_empty()
    }

    /// 候选集写进 `sc.buf`（升序 id）：关键词求交（空关键词 = 全部存活节点）∩ 子树（若指定）。
    fn candidates_into(&self, q: &Query, sc: &mut Scratch) {
        let Scratch {
            gram,
            hs,
            buf,
            buf2,
            ids,
            sub,
            ..
        } = sc;

        if q.keywords.is_empty() {
            buf.clear();
            for id in 0..self.store.len() as u32 {
                if self.store.alive[id as usize] {
                    buf.push(id);
                }
            }
        } else {
            buf.clear();
            for (i, kw) in q.keywords.iter().enumerate() {
                if i == 0 {
                    if !self.keyword_into(kw, gram, hs, buf) {
                        buf.clear();
                        return;
                    }
                } else {
                    buf2.clear();
                    if !self.keyword_into(kw, gram, hs, buf2) {
                        buf.clear();
                        return;
                    }
                    intersect_sorted(buf, buf2);
                    if buf.is_empty() {
                        buf.clear();
                        return;
                    }
                }
            }
        }
        if let Some(root) = q.root {
            ids.clear();
            self.store.subtree(root, ids);
            sub.clear();
            for &id in ids.iter() {
                if self.store.alive[id as usize] {
                    sub.push(id);
                }
            }
            // 子树位图只在这个分支才建（基准测试走不到），过滤后 buf 仍升序
            buf.retain(|&id| sub.contains(id));
        }
    }

    /// 总数：候选集已升序，`dirs` 只有节点数的百分之几，逐条二分比建位图便宜且零分配。
    fn count_by_file_type(&self, buf: &[u32], file_type: u8) -> u64 {
        match file_type {
            FT_DIR => {
                let mut n = 0u64;
                for id in self.dirs.iter() {
                    if buf.binary_search(&id).is_ok() {
                        n += 1;
                    }
                }
                n
            }
            FT_FILE => {
                let mut n = 0u64;
                for id in self.dirs.iter() {
                    if buf.binary_search(&id).is_ok() {
                        n += 1;
                    }
                }
                buf.len() as u64 - n
            }
            _ => buf.len() as u64,
        }
    }

    fn needs_reverse(&self, q: &Query) -> bool {
        // by_time 存的是「新的在前」，其余两份是升序
        match q.sort_by {
            SORT_BY_TIME => q.sort_order == ORDER_ASC,
            _ => q.sort_order == ORDER_DESC,
        }
    }

    /// 候选集排序键（与 Go `sortResults` 同口径：时间倒序、名字升序、大小升序，同键用 id）。
    #[inline]
    fn sort_cmp(&self, q: &Query, a: u32, b: u32) -> std::cmp::Ordering {
        let (ia, ib) = (a as usize, b as usize);
        match q.sort_by {
            SORT_BY_NAME => {
                let na = self
                    .pool
                    .get(self.store.name_off[ia], self.store.name_len[ia]);
                let nb = self
                    .pool
                    .get(self.store.name_off[ib], self.store.name_len[ib]);
                na.as_bytes().cmp(nb.as_bytes()).then(a.cmp(&b))
            }
            SORT_BY_SIZE => self.store.size[ia].cmp(&self.store.size[ib]).then(a.cmp(&b)),
            _ => self.store.mtime[ib].cmp(&self.store.mtime[ia]).then(a.cmp(&b)),
        }
    }

    pub fn search(&self, q: &Query) -> Outcome {
        SCRATCH.with(|s| {
            let mut sc = s.borrow_mut();
            self.search_with(q, &mut sc)
        })
    }

    fn search_with(&self, q: &Query, sc: &mut Scratch) -> Outcome {
        self.candidates_into(q, sc);
        if sc.buf.is_empty() {
            // 没有候选：不必扫 100 万条预排序数组
            timing::QUERIES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            return Outcome { total: 0, ids: Vec::new() };
        }
        let total = {
            let _t = timing::span(&timing::TOTAL);
            self.count_by_file_type(&sc.buf, q.file_type)
        };
        let t_page = timing::span(&timing::PAGE);

        // 只对候选集排序（对齐 Go 的 `sortResults`）：原先沿三份全库预排数组扫描，
        // 代价是每次结构变动都要 3 趟 O(n log n) 重排（207k 档 178ms）。
        // 大候选集（宽关键词，20 万条）先用 `select_nth_unstable_by` 选出前
        // `offset+limit` 个再精排，避免全排 40ms；命中稀疏时退化成一次全排（几万条 ~2ms）。
        let rev = self.needs_reverse(q);
        let want = q.offset.saturating_add(q.limit);
        let mut cand: Vec<u32> = sc
            .buf
            .iter()
            .copied()
            .filter(|&id| {
                let i = id as usize;
                if !self.store.alive[i] {
                    return false;
                }
                match q.file_type {
                    FT_DIR => self.store.is_dir[i],
                    FT_FILE => !self.store.is_dir[i],
                    _ => true,
                }
            })
            .collect();
        let mut ids: Vec<u32> = Vec::new();
        if want > 0 && !cand.is_empty() {
            let cmp = |&a: &u32, &b: &u32| {
                let o = self.sort_cmp(q, a, b);
                if rev {
                    o.reverse()
                } else {
                    o
                }
            };
            if want < cand.len() {
                cand.select_nth_unstable_by(want - 1, cmp);
                cand.truncate(want);
            }
            cand.sort_unstable_by(cmp);
            ids = cand.into_iter().skip(q.offset as usize).collect();
        }
        let out = Outcome { total, ids };
        drop(t_page);
        timing::QUERIES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        out
    }

    /// 自检用：返回候选集（升序全部 id），不排序不分页。
    pub fn debug_candidates(&self, q: &Query) -> Vec<u32> {
        SCRATCH.with(|s| {
            let mut sc = s.borrow_mut();
            self.candidates_into(q, &mut sc);
            sc.buf.clone()
        })
    }

    pub fn name_of(&self, id: u32) -> &str {
        let off = self.store.name_off[id as usize];
        let len = self.store.name_len[id as usize];
        self.pool.get(off, len)
    }

    /// 内部下标 → 对外 id（u64，目录带高位；删了的节点仍返回原值）。
    #[inline]
    pub fn stable_of(&self, id: u32) -> u64 {
        self.store.stable_of(id)
    }

    /// 发给前端的 id（目录不带高位，与 Go 一致）。
    pub fn public_id(&self, id: u32) -> u64 {
        self.store.public_id(id)
    }

    /// 从快照还原引擎（目录位图按 `is_dir` 重建）。
    pub fn from_parts(
        store: NodeStore,
        pool: NamePool,
        ngram: NgramIndex,
        sort: SortIndexes,
    ) -> Self {
        let mut dirs = RoaringBitmap::new();
        for id in 0..store.len() {
            if store.is_dir[id] {
                dirs.insert(id as u32);
            }
        }
        let n = store.len();
        Self {
            store,
            pool,
            ngram,
            ngram_compact_min: 500_000,
            sort,
            dirs,
            dir_shrink: vec![0; n],
            sizes_rolled: true,
            wal: None,
            log_suspended: false,
            gen: 0,
            push_ns: std::sync::atomic::AtomicU64::new(0),
            gram_ns: std::sync::atomic::AtomicU64::new(0),
        }
    }

    /// 对外 id → 内部下标（已删/不存在返回 `None`）。跨 `compact()` 稳定。
    #[inline]
    pub fn index_of(&self, sid: u64) -> Option<u32> {
        self.store.index_of(sid)
    }

    /// 把一组对外 id 过滤成存活下标（无效集合、缓存 key 用）。
    pub fn resolve(&self, sids: impl IntoIterator<Item = u64>) -> Vec<u32> {
        sids.into_iter()
            .filter_map(|s| self.index_of(s))
            .collect()
    }

    /// 结构占用字节（不含 roaring 位图内部与分配器碎片，仅估算用）。
    pub fn approx_bytes(&self) -> u64 {
        self.store.bytes()
            + self.pool.bytes()
            + self.sort.bytes()
            + (self.dirs.len() / 8 + 64)
            + self.ngram.footprint() as u64
    }
}

/// 忽略 ASCII 大小写的子串查找（零分配）。
///
/// `needle` 必须已经是小写（`lower_of(kw)` 的结果）；`hay` 原样传入，比较时
/// 把 hay 的字节按 ASCII 折叠。先比首字节做粗筛，命中率低时几乎不进入内层循环。
fn contains_ci(hay: &[u8], needle: &[u8]) -> bool {
    if needle.is_empty() {
        return true;
    }
    if needle.len() > hay.len() {
        return false;
    }
    let first = needle[0];
    let last_start = hay.len() - needle.len();
    let mut i = 0usize;
    while i <= last_start {
        let b = hay[i];
        let fb = if b.is_ascii_uppercase() { b + 32 } else { b };
        if fb == first {
            let mut ok = true;
            for (k, &n) in needle.iter().enumerate().skip(1) {
                let hb = hay[i + k];
                let hb = if hb.is_ascii_uppercase() { hb + 32 } else { hb };
                if hb != n {
                    ok = false;
                    break;
                }
            }
            if ok {
                return true;
            }
        }
        i += 1;
    }
    false
}

#[cfg(test)]
mod compact_threshold_tests {
    use super::*;
    use crate::ngram::GramScratch;

    /// 20 个文件都叫「文件N.txt」：小库先靠下限护住增量层，压低下限后才合并；
    /// 合并后倒排仍要能数出全部文件——这是「阈值从写死常量改成自适应」的回归点。
    #[test]
    fn adaptive_threshold_merges_and_keeps_postings() {
        let mut e = Engine::new(64);
        e.ngram_compact_min = 500_000;
        for i in 0..20 {
            e.insert(&format!("文件{i}.txt"), 0, 1, 0, false);
        }
        assert_eq!(e.ngram.delta_ids(), 20, "下限 50 万时不该合并");
        assert_eq!(e.ngram.gram_count(), 0);

        e.ngram_compact_min = 1;
        let mut i = 20u32;
        while e.ngram.delta_ids() > 0 {
            e.insert(&format!("文件{i}.txt"), 0, 1, 0, false);
            i += 1;
            assert!(i < 500, "阈值到了却没合并");
        }
        assert!(e.ngram.gram_count() > 0, "合并后基线里应该有 gram");

        let mut hs = Vec::new();
        let mut sc = GramScratch::new();
        e.ngram.keyword_hashes("文", &mut sc, &mut hs);
        let total: u32 = hs.iter().map(|&h| e.ngram.count_hash(h)).sum();
        assert_eq!(total, i, "合并后倒排应能列出全部 {i} 个文件");
    }
}
