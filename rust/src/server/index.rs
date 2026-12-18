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
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Mutex, RwLock};
use std::time::UNIX_EPOCH;

use crate::engine::{Engine, Query, SORT_BY_NAME, SORT_BY_SIZE, SORT_BY_TIME};
use crate::node::NO_NODE;
use crate::persist::snapshot::LoadError;

use super::cache::SearchCache;
use super::history::{self, History, Row};
use super::tree;

/// 回收线程多久醒一次看一眼（`mod.rs` 的后台线程用它）。
pub const COMPACT_CHECK_MS: u64 = 60_000;
/// WAL 定时落盘间隔，对齐 Go 的 `time.NewTicker(100 * time.Millisecond)`。
pub const WAL_TICK_MS: u64 = 100;
/// 距上一次写操作超过这么久，才算「写空窗」，可以动手回收。
const COMPACT_IDLE_MS: u64 = 10_000;
/// 两次回收之间的最小间隔（冷却）。churn 场景下墓碑占比会在阈值上下反复越线，
/// 没有冷却就是周期性卡一次。
const COMPACT_COOLDOWN_MS: u64 = 300_000;

/// glibc 堆整理：把已释放的空闲堆页还给操作系统（0 = 尽量多还）。
/// 只在 Linux glibc 存在；musl/非 Linux 退化为 no-op。
#[cfg(all(target_os = "linux", target_env = "gnu"))]
fn malloc_trim_heap() -> bool {
    unsafe { libc::malloc_trim(0) != 0 }
}

#[cfg(not(all(target_os = "linux", target_env = "gnu")))]
fn malloc_trim_heap() -> bool {
    false
}
/// 墓碑超过存活数的这个比例时，不等空窗、不等冷却，强制回收一次（兜底）。
const COMPACT_FORCE_RATIO: f64 = 0.5;

/// 当前毫秒时间戳（单调性够用：只做差值比较，不落盘）。
fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// 一个事件处理的计时记录器：出作用域时把「等锁 / stat / 锁内干活」分开记到 `Service::ev`。
/// 用 Drop 而不是在每个 `return` 前手写，避免早返回的路径漏记（`event_upsert` 有 5 条早返回）。
struct EvGuard<'a> {
    ev: &'a EvTiming,
    t0: std::time::Instant,
    wait_ns: u64,
    stat_ns: u64,
    resolve_ns: u64,
    touch_ns: u64,
    anc_ns: u64,
    tail_ns: u64,
    rec_ns: u64,
    rmv_ns: u64,
}

impl<'a> EvGuard<'a> {
    fn new(ev: &'a EvTiming) -> Self {
        EvGuard {
            ev,
            t0: std::time::Instant::now(),
            wait_ns: 0,
            stat_ns: 0,
            resolve_ns: 0,
            touch_ns: 0,
            anc_ns: 0,
            tail_ns: 0,
            rec_ns: 0,
            rmv_ns: 0,
        }
    }
    /// 刚测完一次 `metadata`
    fn add_stat(&mut self, d: std::time::Duration) {
        self.stat_ns += d.as_nanos() as u64;
    }
    /// 刚做完一次路径解析（`tree::resolve`）
    fn add_resolve(&mut self, d: std::time::Duration) {
        self.resolve_ns += d.as_nanos() as u64;
    }
    /// 刚拿到写锁
    fn add_wait(&mut self, d: std::time::Duration) {
        self.wait_ns += d.as_nanos() as u64;
    }
    fn add_touch(&mut self, d: std::time::Duration) {
        self.touch_ns += d.as_nanos() as u64;
    }
    fn add_anc(&mut self, d: std::time::Duration) {
        self.anc_ns += d.as_nanos() as u64;
    }
    fn add_tail(&mut self, d: std::time::Duration) {
        self.tail_ns += d.as_nanos() as u64;
    }
    fn add_rec(&mut self, d: std::time::Duration) {
        self.rec_ns += d.as_nanos() as u64;
    }
    fn add_rmv(&mut self, d: std::time::Duration) {
        self.rmv_ns += d.as_nanos() as u64;
    }
}

impl Drop for EvGuard<'_> {
    fn drop(&mut self) {
        let total = self.t0.elapsed().as_nanos() as u64;
        let work = total.saturating_sub(self.wait_ns + self.stat_ns);
        let r = std::sync::atomic::Ordering::Relaxed;
        self.ev.resolve_ns.fetch_add(self.resolve_ns, r);
        self.ev.touch_ns.fetch_add(self.touch_ns, r);
        self.ev.anc_ns.fetch_add(self.anc_ns, r);
        self.ev.tail_ns.fetch_add(self.tail_ns, r);
        self.ev.rec_ns.fetch_add(self.rec_ns, r);
        self.ev.rmv_ns.fetch_add(self.rmv_ns, r);
        self.ev.count.fetch_add(1, r);
        self.ev.wait_ns.fetch_add(self.wait_ns, r);
        self.ev.stat_ns.fetch_add(self.stat_ns, r);
        self.ev.work_ns.fetch_add(work, r);
        if work > self.ev.max_ns.load(r) {
            self.ev.max_ns.store(work, r);
        }
    }
}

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
    /// 查询侧拆解（churn 档 p50 定位用）：次数 / 等读锁 / 取候选 / 排序 / 候选总数
    pub q_count: AtomicU64,
    pub q_wait_ns: AtomicU64,
    pub q_cand_ns: AtomicU64,
    pub q_sort_ns: AtomicU64,
    pub q_cand: AtomicU64,
    /// `search` 整体耗时（含缓存取/存 + 分页），用来和 `collect` 内部耗时对差
    pub q_total_ns: AtomicU64,
    /// 不限流会让每个查询都白跑一趟 60–90ms 的全量排序（207k 档实测 p90 172ms）。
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
    /// 回收巡检周期（毫秒）
    pub compact_check_ms: u64,
    /// 回收前的写空窗（毫秒）
    pub compact_idle_ms: u64,
    /// 两次回收之间的冷却（毫秒）
    pub compact_cooldown_ms: u64,
    /// 墓碑占存活比例超过它就不等空窗、直接回收
    pub compact_force: f64,
    /// 回收完成后是否调用 glibc `malloc_trim(0)` 把空闲堆页还给系统（默认关；
    /// 实测单次耗时 2.9–23.7ms，默认开前需按部署场景评估）。
    pub trim_heap: bool,
    /// 批量删/插子树时每多少节点放一次写锁（默认 2000；`walkBatch`）。
    pub walk_batch: usize,
    /// `/filess/list` 的 limit 默认值/上限/单次最大收集数（`list*` 配置）。
    pub list_limits: tree::ListLimits,
    /// `/filess/changed` 的 limit 默认值/上限（`change*` 配置）。
    pub change_limits: tree::ChangeLimits,
    /// 最近一次写操作（建/删/改、对账）的毫秒时间戳；回收线程据此避开写高峰
    pub last_write_ms: AtomicU64,
    /// 最近一次真正回收的毫秒时间戳（冷却用）
    pub last_compact_ms: AtomicU64,
    /// 对账次数 / 累计耗时 / 最长一次（churn 档里它周期性长持写锁，是查询被堵的嫌疑之一）
    pub rc_count: AtomicU64,
    pub rc_ns: AtomicU64,
    pub rc_max_ns: AtomicU64,
    /// HTTP 层自测：请求数 / 等空闲线程累计纳秒 / 处理累计纳秒 / 各自最长
    pub http_count: AtomicU64,
    pub http_queue_ns: AtomicU64,
    pub http_queue_max_ns: AtomicU64,
    pub http_handle_ns: AtomicU64,
    pub http_handle_max_ns: AtomicU64,
    /// 索引可能需要人工重扫（事件丢失）：已落标记文件并在日志里报过一次。
    /// **硬规定：程序自己不做全盘重扫**，这里只负责把「重扫」这件事交给人。
    pub rescan_flagged: std::sync::atomic::AtomicBool,
    /// 正在分批插/删的线程数：大于 0 时**禁止墓碑回收**（回收会重排 id，批间持有的 id 就废了）
    pub walking: AtomicUsize,
    /// 持久化配置（快照 + WAL），定时线程靠它判断要不要 checkpoint
    pub persist: Persist,
    /// 根的挂载状态与「是不是同一块盘」：巡检线程（`mod.rs`）与事件线程
    /// （`watch.rs` 的 `IN_UNMOUNT`）共用一张表
    pub mount: Mutex<super::mount::MountTracker>,
    /// 待重挂监听的根（挂载恢复、确认同一块盘时用；监听线程每轮取一次）
    pub watch_resync: Mutex<Vec<String>>,
    /// 事件路径计时（回答「churn 期的 p50 花在等锁、stat 还是插入」）
    pub ev: EvTiming,
}

/// 单个 inotify 事件的耗时拆解，只在 `event_upsert`/`event_remove` 里累加，读侧无锁。
#[derive(Default)]
pub struct EvTiming {
    /// 处理过的事件数
    pub count: AtomicU64,
    /// 等 `engine` 写锁累计纳秒
    pub wait_ns: AtomicU64,
    /// `std::fs::metadata` 累计纳秒
    pub stat_ns: AtomicU64,
    /// 锁内实际干活（插入/刷元数据/上卷字节）累计纳秒
    pub work_ns: AtomicU64,
    /// 单事件最长耗时（不含等锁之外的开销，用来发现长尾）
    pub max_ns: AtomicU64,
    /// `tree::resolve`（沿父链按名字找 id）累计纳秒
    pub resolve_ns: AtomicU64,
    /// `Engine::touch`（刷元数据 + WAL 记录）累计纳秒
    pub touch_ns: AtomicU64,
    /// `Engine::ancestors_add`（沿父链上卷字节）累计纳秒
    pub anc_ns: AtomicU64,
    /// 收尾（`sort_dirty` + 缓存失效）累计纳秒
    pub tail_ns: AtomicU64,
    /// 删除历史入队累计纳秒
    pub rec_ns: AtomicU64,
    /// `remove_subtree_batched` 累计纳秒
    pub rmv_ns: AtomicU64,
}

/// 持久化配置。两件事分开：快照是「基线」，WAL 是「基线上的增量」。
#[derive(Clone, Debug, Default)]
pub struct Persist {
    /// 快照文件路径（空 = 不快照，每次都全量扫盘）
    pub snapshot: Option<PathBuf>,
    /// WAL 路径（空 = 不记日志，崩溃会丢两次 checkpoint 之间的变更）
    pub wal: Option<PathBuf>,
    /// 定时 checkpoint 间隔
    pub interval: std::time::Duration,
    /// WAL 超过这么多字节就强制 checkpoint（不等定时）
    pub wal_max: u64,
    /// 增量段总量超过基线的 1/ratio 就合并成新基线（对齐 Go 的 `deltaMergeRatio`）
    pub delta_ratio: u32,
    /// 增量段份数安全阀（对齐 Go 的 `maxDeltaFiles`）
    pub delta_max: usize,
    /// 倒排增量自动合并的下限（新增文件数，0 = 不自动合并）；
    /// 实际阈值 = `max(存活节点数 × 2, 这个值)`
    pub ngram_compact_min: u32,
    /// WAL 攒批缓冲字节（配置 `walBufBytes`，默认 32KB）
    pub wal_buf: usize,
    /// WAL 落盘累计耗时（纳秒）、次数、单次最长（纳秒）——回答「churn 期的 p99 里
    /// 有多少是等磁盘」，只在 `flush`/`flush_sync` 里累加，读侧无锁。
    pub wal_ns: std::sync::Arc<AtomicU64>,
    pub wal_count: std::sync::Arc<AtomicU64>,
    pub wal_max_ns: std::sync::Arc<AtomicU64>,
}

/// `/filess/stats` 的指标快照（只读一次，不含锁）。
pub struct Stats {
    pub nodes: usize,
    pub grams: usize,
    pub cache_entries: usize,
    pub cache_bytes: usize,
    pub wal_count: u64,
    pub wal_ns: u64,
    pub wal_max_ns: u64,
    pub wal_pending: bool,
    pub history_pending: usize,
    pub invalid: usize,
    /// 事件路径：处理过的事件数
    pub ev_count: u64,
    /// 事件路径：等写锁累计纳秒
    pub ev_wait_ns: u64,
    /// 事件路径：`metadata` 累计纳秒
    pub ev_stat_ns: u64,
    /// 事件路径：锁内干活累计纳秒
    pub ev_work_ns: u64,
    /// 事件路径：单事件锁内最长耗时（纳秒）
    pub ev_max_ns: u64,
    /// 事件路径：路径解析累计纳秒
    pub ev_resolve_ns: u64,
    /// 查询路径：次数 / 等读锁 / 取候选 / 排序累计纳秒 / 候选总数
    pub q_count: u64,
    /// 对账次数 / 累计纳秒 / 最长一次纳秒
    pub rc_count: u64,
    /// HTTP 层：请求数 / 等线程 / 处理 的累计与最长纳秒
    pub http_count: u64,
    pub http_queue_ns: u64,
    pub http_queue_max_ns: u64,
    pub http_handle_ns: u64,
    pub http_handle_max_ns: u64,
    pub rc_ns: u64,
    pub rc_max_ns: u64,
    pub q_wait_ns: u64,
    pub q_cand_ns: u64,
    pub q_sort_ns: u64,
    pub q_cand: u64,
    /// `search` 整体累计纳秒（含缓存取/存与分页）
    pub q_total_ns: u64,
    /// 插入路径：`push_node` 累计纳秒
    pub push_ns: u64,
    /// 插入路径：`ngram.add` 累计纳秒
    pub gram_ns: u64,
    /// 事件路径：`touch` / `ancestors_add` / 收尾 / 历史入队 / 子树删除累计纳秒
    pub touch_ns: u64,
    pub anc_ns: u64,
    pub tail_ns: u64,
    pub rec_ns: u64,
    pub rmv_ns: u64,
}

/// 一次 checkpoint 的结果（只用来打日志）。
pub enum Checkpoint {
    /// 没挂载根目录 / 没有新变更，什么都没做
    Skipped,
    /// 封了一份增量段（毫秒级）
    Delta { seq: u32, bytes: u64 },
    /// 重写整份基线（1M 约 1–2s），并删掉全部增量段
    Full(u64),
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
    /// 启动入口：快照命中就直接加载（跳过扫盘），然后重放 WAL；没命中就扫盘、
    /// 写一份新基线并清空 WAL。
    ///
    /// `roots` 是配置里的全部根（用于快照文件头与 `Service.roots`，包含当前未挂载、
    /// 靠快照保留节点的 `mount` 根）；`scan_roots` 是当前真正允许扫盘的根（冷启动
    /// 只扫这些，全部不可扫时不写基线，避免空索引覆盖快照）。
    pub fn open(
        roots: &[String],
        scan_roots: &[String],
        exclude_suffix: &[String],
        cache_ttl: std::time::Duration,
        persist: &Persist,
    ) -> io::Result<Self> {
        // 「上次运行内核丢了事件」的 `<快照>.needs-rescan` 只是留给人的提示标记：
        // 普通重启仍加载快照、保留标记，不在这里重扫。全盘重扫唯一入口是
        // `sfsd --rescan`（`mod.rs` 启动阶段删快照、增量段与标记后再冷启动）。
        if let Some(p) = persist.snapshot.as_deref() {
            let t0 = std::time::Instant::now();
            match crate::persist::snapshot::load(p, roots) {
                Ok(mut engine) => {
                    eprintln!(
                        "[sfsd] 快照加载成功: {} 节点 / {} gram，{}ms（跳过扫盘；停机期间磁盘上的变更不会自动补，改过盘请 --rescan）",
                        engine.store.len(),
                        engine.ngram.gram_count(),
                        t0.elapsed().as_millis()
                    );
                    // 快照 = 基线；增量段 = 基线之后几次 checkpoint 的封存；WAL = 最后一次之后
                    // 顺序必须是「增量段升序 → 活动日志」，否则旧变更会盖掉新的
                    let mut logs: Vec<PathBuf> = crate::persist::delta::paths(p);
                    if let Some(w) = persist.wal.as_deref() {
                        match engine.attach_wal_sized(w, persist.wal_buf) {
                            Ok(()) => logs.push(w.to_path_buf()),
                            Err(err) => {
                                eprintln!("[sfsd] WAL 打开失败（崩溃会丢未落盘的变更）: {err}");
                            }
                        }
                    }
                    if !logs.is_empty() {
                        let t1 = std::time::Instant::now();
                        match engine.replay_logs(&logs) {
                            Ok((up, del)) if up + del > 0 => eprintln!(
                                "[sfsd] 重放 {} 份增量 + WAL: {up} upsert / {del} delete，{}ms",
                                logs.len(),
                                t1.elapsed().as_millis()
                            ),
                            Ok(_) => {}
                            Err(err) => eprintln!("[sfsd] 重放失败（索引可能落后）: {err}"),
                        }
                    }
                    engine.ngram_compact_min = persist.ngram_compact_min;
                    // 快照 = 基线：把合并基准对齐到加载后的存活数，否则阈值会按 0 算
                    engine.ngram.set_files_at_merge(engine.store.live() as u32);
                    let mut me = Self::with_engine(engine, roots, exclude_suffix, cache_ttl);
                    me.persist = persist.clone();
                    return Ok(me);
                }
                Err(LoadError::Missing) => {
                    // 文件不存在：首次部署。这是唯一「不需要人点头」的冷启动扫盘，
                    // 因为不扫就一个节点都没有，服务也就没有任何内容可提供。
                    eprintln!("[sfsd] 没有快照文件，首次建库：全量扫盘");
                }
                Err(LoadError::RootsChanged { message }) => {
                    // 配置里的 roots 变了：这是用户改的配置，可以跟着重建
                    eprintln!("[sfsd] 配置的根目录变了（{message}）：按新配置全量扫盘");
                }
                Err(LoadError::Corrupt(why)) => {
                    // 索引坏了（magic/版本/校验和/过短）：不自动重扫，交给人
                    eprintln!("[sfsd] 快照不可用：{why}");
                    eprintln!(
                        "[sfsd] 硬规定：索引本身坏了不自动重扫。确认后执行 `sfsd --rescan`（删快照 + 全量扫盘）"
                    );
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("快照不可用，需人工 --rescan：{why}"),
                    ));
                }
            }
        }
        let mut me = Self::build(scan_roots, exclude_suffix, cache_ttl)?;
        me.persist = persist.clone();
        // 冷启动扫的是当前可扫根，但服务根列表与快照头仍记全部配置根，
        // 这样下次启动即使某个 mount 根仍未挂载，也能命中快照并保留其余根节点。
        match me.roots.lock() {
            Ok(mut g) => *g = roots.to_vec(),
            Err(p) => *p.into_inner() = roots.to_vec(),
        }
        if let Ok(mut e) = me.engine.write() {
            e.ngram_compact_min = persist.ngram_compact_min;
            let live = e.store.live() as u32;
            e.ngram.set_files_at_merge(live);
        }
        // 一个根都没挂上时写快照等于把「空索引」盖到好快照上（下次启动就读到 119 字节的
        // 空文件，白丢一次全量扫盘），所以这种情况直接不写。
        if scan_roots.is_empty() {
            eprintln!("[sfsd] 没有已挂载的可扫描根目录，跳过快照落盘（不覆盖已有快照）");
            return Ok(me);
        }
        let mut e = me.engine.write().unwrap_or_else(|x| x.into_inner());
        // 扫盘期间没开日志（新引擎 wal 为空），写完基线再挂上
        if let Some(w) = persist.wal.as_deref() {
            if let Err(err) = e.attach_wal_sized(w, persist.wal_buf) {
                eprintln!("[sfsd] WAL 打开失败（崩溃会丢未落盘的变更）: {err}");
            }
        }
        if let Some(p) = persist.snapshot.as_deref() {
            let t0 = std::time::Instant::now();
            match crate::persist::snapshot::save(&mut e, roots, p) {
                Ok(n) => {
                    eprintln!(
                        "[sfsd] 快照已写 {}（{:.1}MB），{}ms（WAL 清空）",
                        p.display(),
                        n as f64 / 1048576.0,
                        t0.elapsed().as_millis()
                    );
                    if let Some(mut w) = e.wal_lock() {
                        if let Err(err) = w.truncate() {
                            eprintln!("[sfsd] WAL 清空失败: {err}");
                        }
                    }
                }
                Err(err) => eprintln!("[sfsd] 快照写盘失败（不影响服务）: {err}"),
            }
        }
        drop(e);
        Ok(me)
    }

    /// 当前 WAL 字节数（0 = 没挂日志或已清空）。
    pub fn wal_bytes(&self) -> u64 {
        let e = self.engine.read().unwrap_or_else(|p| p.into_inner());
        e.wal_bytes()
    }

    /// 把当前索引写成**全量快照**并清空日志与所有增量段（冷启动、合并、手动 force）。
    ///
    /// 拆成四步，把最贵的「写 350MB」挪出锁：① 短写锁并倒排增量 + 记 WAL 边界；
    /// ② 读锁里拷一份副本（1M 约几十毫秒，这是唯一挡住写操作的窗口）；
    /// ③ 锁外写盘 + rename；④ 写锁里只丢掉快照已覆盖的 WAL 前缀（拷贝之后的新记录必须留下）。
    pub fn save_snapshot(&self, roots: &[String], path: &Path) -> io::Result<u64> {
        if roots.is_empty() {
            return Ok(0);
        }
        let (wal_offset, merge_ms) = {
            let t = std::time::Instant::now();
            let mut e = self.engine.write().unwrap_or_else(|p| p.into_inner());
            e.ngram.merge_delta();
            (e.wal_bytes(), t.elapsed().as_millis())
        };
        let t_copy = std::time::Instant::now();
        let snap = {
            let e = self.engine.read().unwrap_or_else(|p| p.into_inner());
            crate::persist::snapshot::Snapshot::capture(&e, roots)
        };
        let copy_ms = t_copy.elapsed().as_millis();
        let t_write = std::time::Instant::now();
        let n = crate::persist::snapshot::write(&snap, path)?;
        let write_ms = t_write.elapsed().as_millis();
        drop(snap);
        // 只锁 WAL，不锁引擎：截断/回收是纯 IO，引擎写锁此刻该放给查询
        if let Some(wh) = self.wal_handle() {
            let mut w = wh.lock().unwrap_or_else(|p| p.into_inner());
            let now = w.bytes();
            // 快照只覆盖到 `wal_offset`；之后追加的记录（拷贝/写盘期间的新变更）
            // 必须先于清空判断，直接 truncate 会把它们丢掉。
            if now > wal_offset {
                if let Err(err) = w.discard_prefix(wal_offset) {
                    eprintln!(
                        "[sfsd] WAL 前缀回收失败（下次启动会多重放 {wal_offset}B，结果不变）: {err}"
                    );
                }
            } else if let Err(err) = w.truncate() {
                eprintln!("[sfsd] WAL 清空失败（下次启动会重放旧记录，结果不变）: {err}");
            }
        }
        // 新基线已经包含全部节点，旧增量段必须扔掉，否则会被重复重放（幂等，但白读）
        if let Err(err) = crate::persist::delta::remove_all(path) {
            eprintln!("[sfsd] 清理旧增量段失败: {err}");
        }
        self.cache.clear_all();
        eprintln!(
            "[sfsd] 快照落盘 {:.1}MB：并倒排 {}ms、拷副本 {}ms（唯一持锁窗口）、写盘 {}ms（锁外）",
            n as f64 / 1048576.0,
            merge_ms,
            copy_ms,
            write_ms
        );
        Ok(n)
    }

    /// 定时 checkpoint：**优先封增量段**，到量才重写全量基线（对齐 Go 的 `CheckpointNow`）。
    ///
    /// 返回 (模式, 字节/份数)：「delta」= 封了一份增量段（开销毫秒级），
    /// 「full」= 重写整份基线（1M 约 0.7–1.4s）并清掉全部增量段。
    pub fn checkpoint(&self, roots: &[String], base: &Path) -> io::Result<Checkpoint> {
        if roots.is_empty() {
            return Ok(Checkpoint::Skipped);
        }
        let ratio = self.persist.delta_ratio.max(1);
        let max_files = self.persist.delta_max.max(1);
        if crate::persist::delta::should_merge(base, ratio, max_files) {
            let n = self.save_snapshot(roots, base)?;
            return Ok(Checkpoint::Full(n));
        }
        // 脏节点过半时增量并不比全量小，还多一份合并成本（Go 的 needFull 判据）
        let wal = self.wal_bytes();
        if wal > 0 {
            if let Ok(m) = std::fs::metadata(base) {
                if m.len() > 0 && wal.saturating_mul(2) > m.len() {
                    let n = self.save_snapshot(roots, base)?;
                    return Ok(Checkpoint::Full(n));
                }
            }
        }
        let mut e = self.engine.write().unwrap_or_else(|p| p.into_inner());
        let seq = crate::persist::delta::next_seq(base);
        let target = crate::persist::delta::delta_path(base, seq);
        let size_before = e.wal_bytes();
        let sealed = e.seal_wal_to(&target)?;
        drop(e);
        if !sealed {
            return Ok(Checkpoint::Skipped);
        }
        Ok(Checkpoint::Delta { seq, bytes: size_before })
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
            q_count: AtomicU64::new(0),
            q_wait_ns: AtomicU64::new(0),
            q_cand_ns: AtomicU64::new(0),
            q_sort_ns: AtomicU64::new(0),
            q_cand: AtomicU64::new(0),
            q_total_ns: AtomicU64::new(0),
            strict: true,
            history: Mutex::new(None),
            invalid: Mutex::new(HashSet::new()),
            retention_days: 30,
            compact_ratio: 0.2,
            compact_check_ms: COMPACT_CHECK_MS,
            compact_idle_ms: COMPACT_IDLE_MS,
            compact_cooldown_ms: COMPACT_COOLDOWN_MS,
            compact_force: COMPACT_FORCE_RATIO,
            trim_heap: false,
            walk_batch: DEFAULT_WALK_BATCH,
            list_limits: tree::ListLimits::default(),
            change_limits: tree::ChangeLimits::default(),
            last_write_ms: AtomicU64::new(0),
            last_compact_ms: AtomicU64::new(0),
            rc_count: AtomicU64::new(0),
            rc_ns: AtomicU64::new(0),
            rc_max_ns: AtomicU64::new(0),
            http_count: AtomicU64::new(0),
            http_queue_ns: AtomicU64::new(0),
            http_queue_max_ns: AtomicU64::new(0),
            http_handle_ns: AtomicU64::new(0),
            http_handle_max_ns: AtomicU64::new(0),
            rescan_flagged: std::sync::atomic::AtomicBool::new(false),
            walking: AtomicUsize::new(0),
            persist: Persist::default(),
            mount: Mutex::new(super::mount::MountTracker::new(None)),
            watch_resync: Mutex::new(Vec::new()),
            ev: EvTiming::default(),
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
    pub fn record_removal(&self, e: &mut Engine, id: u32, reason: &'static str) {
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
        let is_dir = e.store.is_dir[id as usize];
        // 目录的 `size` 记「当前累计值 + 已被删掉的子孙字节数」。
        // 后者是必须补的：`rm -rf dir` 的 inotify 顺序是子先父后，每删一个子项都会把
        // 目录的 size 扣到 0，等到目录自己被删时直接记当前值就成了 0（Go 用
        // `noteDirShrink`/`takeDirShrink` 把这笔账补回来，这里对齐它）。
        let mut size = e.store.size[id as usize] as i64;
        if is_dir {
            size += e.take_dir_shrink(id);
        }
        h.record(Row {
            path,
            name: e.name_of(id).to_string(),
            parent,
            is_dir,
            size,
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
    /// `search` 的总耗时（含缓存取/存与分页），与 `collect` 的内部耗时对比可判断
    /// 剩余时间是否在缓存或分页上。
    pub fn search_total_ns(&self) -> u64 {
        self.q_total_ns.load(std::sync::atomic::Ordering::Relaxed)
    }

    pub fn search(
        &self,
        keywords: &[String],
        sort_by: u8,
        sort_order: u8,
        file_type: u8,
        offset: usize,
        limit: usize,
    ) -> SearchPage {
        let t_total = std::time::Instant::now();
        let r = self.search_inner(keywords, sort_by, sort_order, file_type, offset, limit);
        self.q_total_ns.fetch_add(
            t_total.elapsed().as_nanos() as u64,
            std::sync::atomic::Ordering::Relaxed,
        );
        r
    }

    fn search_inner(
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
        if let Some(c) = self.cache.get(&key) {
            let (total, page) = paginate(&c.dirs, &c.files, file_type, offset, limit);
            return SearchPage { ids: page, total };
        }
        // 未命中：**先取代际号**（必须在读索引之前），算完再尝试回填。号在算的过程中
        // 变了说明索引被改过，`put` 会把这份结果丢掉——否则「计算 < 清空 < 回填」的
        // 交错会让旧结果活满整个 TTL（见 cache.rs 的 `gen` 注释）。
        let gen = self.cache.generation();
        let (d, f) = self.collect(keywords, sort_by, sort_order);
        let (total, page) = paginate(&d, &f, file_type, offset, limit);
        self.cache.put(key, d, f, gen);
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
        // 对账就是写路径：记一笔，回收线程看到「刚有人写过」就不会在这个窗口动手
        self.touch_write();

        // 阶段 1（**不持锁**）：把所有脏目录的 readdir + stat 先全做完。
        // churn 负载下这一步每个文件一次 stat，是整个对账里最贵的部分；
        // 拿着写锁做就等于让所有查询陪它等 I/O（2026-12-13 压测：churn 期 p50 66.6ms vs Go 27.9ms）。
        let mut scans: Vec<(String, Option<Vec<(String, u64, i64, bool)>>)> =
            Vec::with_capacity(dirs.len());
        for d in dirs {
            let p = tree::clean_path(d);
            let rd = std::fs::read_dir(&p);
            let mut entries: Vec<(String, u64, i64, bool)> = Vec::new();
            let mut scanned = false;
            if let Ok(rd) = rd {
                scanned = true;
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
                    entries.push((name, size, mtime, is_dir));
                }
            }
            scans.push((p, if scanned { Some(entries) } else { None }));
        }

        // 阶段 2（短写锁）：只做内存比对与插入/删除，这一段里不再有 syscall。
        let mut e = match self.engine.write() {
            Ok(e) => e,
            Err(p) => p.into_inner(),
        };
        // 整棵子树消失（`rm -rf` 大目录、目录被删）不在这里当场删：删除要 O(子树)，
        // 会把写锁攥住整段时间。先记下来，等这一批对账的锁放掉后按批删（`remove_subtree_batched`）。
        let mut deferred_removals: Vec<u32> = Vec::new();
        for (p, maybe_entries) in scans {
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

            let entries = match maybe_entries {
                // 目录已经消失（或无权读）：整棵当删除
                None => {
                    self.record_removal(&mut e, dir_id, reason_for(&p));
                    deferred_removals.push(dir_id);
                    st.removed += 1;
                    st.changed += 1;
                    continue;
                }
                Some(v) => v,
            };
            let mut seen: std::collections::HashSet<String> =
                std::collections::HashSet::with_capacity(entries.len());
            for (name, size, mtime, is_dir) in entries {
                let full = if p.ends_with('/') {
                    format!("{p}{name}")
                } else {
                    format!("{p}/{name}")
                };
                seen.insert(name.clone());

                        match e.find_child(dir_id, &name) {
                            None => {
                                let id = e.insert(&name, dir_id, size, mtime, is_dir);
                                if is_dir {
                                    // 搬进来/新建的目录可能自带内容，立刻补扫
                                    let _ = walk_insert(&mut e, Path::new(&full), id, &self.exclude);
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
                                        let _ = walk_insert(&mut e, Path::new(&full), id, &self.exclude);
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
                self.record_removal(&mut e, id, reason_for(&full));
                deferred_removals.push(id);
                st.removed += 1;
                st.changed += 1;
            }
        }

        // 一轮对账（一个防抖窗口的批量变更）到此结束：把 WAL 缓冲一次性落盘。
        // 窗口内上百个文件变更 = 一次 `write_all`，而不是上百次 syscall。
        if let Err(err) = e.flush_wal() {
            eprintln!("[sfsd] WAL 落盘失败（下次 checkpoint 会再试）: {err}");
        }

        if st.changed > 0 {
            // 任何结构/属性变化都会让缓存的 id 列表过期：直接清空最省事（重建很便宜）
            self.cache.clear_all();
        }
        drop(e);
        // 锁放掉之后再删整棵子树：每个删除内部按 `WALK_BATCH` 个节点一批放锁，
        // 所以 `rm -rf` 一个 10 万节点的目录最多让查询等一批（2–4ms），而不是全程。
        if !deferred_removals.is_empty() {
            for id in deferred_removals {
                self.remove_subtree_batched(id);
            }
        }
        // 排序数组（3 趟 O(n log n)，20 万节点约 60–90ms）**不在写锁里建**：
        // 拿读锁建（查询照跑、只有写者让路），再短暂拿写锁换指针。
        // 之前写在写锁里，churn 时每批都卡一下，压测 churn 段 p50 67ms 的主因就是它。
        if st.changed > 0 {
            self.ensure_sorted();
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

    // ---------- 逐路径事件处理（对齐 Go 的 Upsert / Remove / RenameNode） ----------

    /// 单个路径「新建 / 写完 / 移动到位」：存在就更新元数据，不存在就插一个。
    ///
    /// 返回**新发现的目录全路径**（调用方要给它们挂 inotify）。目录只在
    /// 「新建」时才递归扫一遍——和 Go 的 `scanDirectory` 一致，改名/复制过来的
    /// 由各自的 CREATE 事件补。
    /// 一批「文件新增/刷新」事件共用**一把**写锁（改法 A）。
    ///
    /// 为什么单开一个入口而不复用 `event_upsert`：churn 档实测 1378 事件/s、每事件
    /// 76µs 锁内工作，逐条拿锁让 8 个查询读者排队到 p50 73ms（关掉 watch 后同负载
    /// p50 0.94ms）。这里只批「文件」类事件——目录要立刻挂监听、MOVE 要配 cookie、
    /// DELETE 要保历史顺序，仍走单条路径。
    ///
    /// 锁外只做 `stat`（失败即丢：CREATE 后立刻 DELETE 的文件当没发生），锁内逐条
    /// resolve + touch/insert；父目录还没索引的跳过（父那一轮对账会连带扫到）。
    pub fn event_upsert_batch(&self, paths: &[String]) -> usize {
        if paths.is_empty() {
            return 0;
        }
        struct Item {
            path: String,
            parent: String,
            name: String,
            size: u64,
            mtime: i64,
        }
        let mut ev = EvGuard::new(&self.ev);
        let mut items: Vec<Item> = Vec::with_capacity(paths.len());
        for path in paths {
            let p = tree::clean_path(path);
            let (parent_path, name) = match p.rsplit_once('/') {
                Some((pp, n)) if !n.is_empty() => {
                    let pp = if pp.is_empty() { "/".to_string() } else { pp.to_string() };
                    (pp, n.to_string())
                }
                _ => continue,
            };
            if self.exclude.iter().any(|s| name.ends_with(s.as_str())) {
                continue;
            }
            let t_stat = std::time::Instant::now();
            let meta = std::fs::metadata(&p);
            ev.add_stat(t_stat.elapsed());
            let meta = match meta {
                Ok(m) => m,
                Err(_) => continue,
            };
            if meta.is_dir() {
                continue;
            }
            let mtime = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|x| x.as_secs() as i64)
                .unwrap_or(0);
            items.push(Item {
                path: p,
                parent: parent_path,
                name,
                size: meta.len(),
                mtime,
            });
        }
        if items.is_empty() {
            return 0;
        }
        self.touch_write();
        let t_lock = std::time::Instant::now();
        let mut e = match self.engine.write() {
            Ok(e) => e,
            Err(p) => p.into_inner(),
        };
        ev.add_wait(t_lock.elapsed());
        let mut inserted = 0usize;
        for it in &items {
            let t_res = std::time::Instant::now();
            let found = tree::resolve(&e, &it.path);
            ev.add_resolve(t_res.elapsed());
            if let Some(id) = found {
                // 已索引：只刷元数据（与单条路径的 `touch` 分支一致，不动目录大小）
                if !e.store.is_dir[id as usize] {
                    let t = std::time::Instant::now();
                    e.touch(id, it.size, it.mtime);
                    ev.add_touch(t.elapsed());
                }
                continue;
            }
            let t_res2 = std::time::Instant::now();
            let parent = tree::resolve(&e, &it.parent);
            ev.add_resolve(t_res2.elapsed());
            let pid = match parent {
                Some(id) => id,
                None => continue,
            };
            e.insert(&it.name, pid, it.size, it.mtime, false);
            inserted += 1;
        }
        drop(e);
        let t_tail = std::time::Instant::now();
        for it in &items {
            self.touch_cache(&it.name);
        }
        ev.add_tail(t_tail.elapsed());
        inserted
    }

    pub fn event_upsert(&self, path: &str) -> Vec<String> {
        let mut ev = EvGuard::new(&self.ev);
        let p = tree::clean_path(path);
        let (parent_path, name) = match p.rsplit_once('/') {
            Some((pp, n)) if !n.is_empty() => {
                let pp = if pp.is_empty() { "/".to_string() } else { pp.to_string() };
                (pp, n.to_string())
            }
            _ => return Vec::new(),
        };
        if self.exclude.iter().any(|s| name.ends_with(s.as_str())) {
            return Vec::new();
        }
        // stat 一次拿全部元数据；文件已经没了（CREATE 后立刻 DELETE）就当没发生
        let t_stat = std::time::Instant::now();
        let meta = std::fs::metadata(&p);
        ev.add_stat(t_stat.elapsed());
        let meta = match meta {
            Ok(m) => m,
            Err(_) => return Vec::new(),
        };
        let is_dir = meta.is_dir();
        let size = if is_dir { 0 } else { meta.len() };
        let mtime = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|x| x.as_secs() as i64)
            .unwrap_or(0);
        self.touch_write();
        let t_lock = std::time::Instant::now();
        let mut e = match self.engine.write() {
            Ok(e) => e,
            Err(p) => p.into_inner(),
        };
        ev.add_wait(t_lock.elapsed());
        let t_res = std::time::Instant::now();
        let found = tree::resolve(&e, &p);
        ev.add_resolve(t_res.elapsed());
        if let Some(id) = found {
            // 已索引：只刷元数据（目录大小是累计值，`touch` 不动它）
            if e.store.is_dir[id as usize] == is_dir {
                let t = std::time::Instant::now();
                e.touch(id, size, mtime);
                ev.add_touch(t.elapsed());
            }
            drop(e);
            let t = std::time::Instant::now();
            self.touch_cache(&name);
            ev.add_tail(t.elapsed());
            return Vec::new();
        }
        // 父目录还没索引（父的 CREATE 还没处理到）：跳过，父那一轮会连带扫到
        let t_res2 = std::time::Instant::now();
        let parent = tree::resolve(&e, &parent_path);
        ev.add_resolve(t_res2.elapsed());
        let parent = match parent {
            Some(x) => x,
            None => return Vec::new(),
        };
        let id = e.insert(&name, parent, size, mtime, is_dir);
        let mut dirs = Vec::new();
        if is_dir {
            // 子树可能很大（解压、rsync 落整个目录）：插入按批放锁，见 `insert_subtree_batched`。
            drop(e);
            let nested = self.insert_subtree_batched(&p);
            let mut e = match self.engine.write() {
                Ok(e) => e,
                Err(x) => x.into_inner(),
            };
            // 重新按路径取 id：批间可能被别的线程重排过（`walking` 只挡回收，不挡插入）
            if let Some(id) = tree::resolve(&e, &p) {
                e.roll_subtree_sizes(id);
                let bytes = e.store.size[id as usize] as i64;
                if bytes > 0 {
                    e.ancestors_add(id, bytes);
                }
            }
            drop(e);
            dirs.push(p.clone());
            dirs.extend(nested);
            self.sort_dirty
                .store(true, std::sync::atomic::Ordering::Relaxed);
            self.touch_cache(&name);
            return dirs;
        }
        if size > 0 {
            let t = std::time::Instant::now();
            e.ancestors_add(id, size as i64);
            ev.add_anc(t.elapsed());
        }
        drop(e);
        let t = std::time::Instant::now();
        self.sort_dirty
            .store(true, std::sync::atomic::Ordering::Relaxed);
        self.touch_cache(&name);
        ev.add_tail(t.elapsed());
        dirs
    }

    /// 写路径的缓存失效：新名字/被删名字会让含它的关键词缓存作废（对齐 Go 的
    /// `InvalidateByNewFile`）。整表 `clear_all` 一次约 90µs，单文件改动不用整表清。
    fn touch_cache(&self, name: &str) {
        self.cache.invalidate_by_new_file(name);
    }

    /// 单个路径消失（`IN_DELETE`，或搬出监控区）。返回是否真的删了东西。
    pub fn event_remove(&self, path: &str, reason: &'static str) -> bool {
        let mut ev = EvGuard::new(&self.ev);
        let p = tree::clean_path(path);
        self.touch_write();
        let t_lock = std::time::Instant::now();
        let mut e = match self.engine.write() {
            Ok(e) => e,
            Err(p) => p.into_inner(),
        };
        ev.add_wait(t_lock.elapsed());
        let id = match tree::resolve(&e, &p) {
            Some(x) => x,
            None => return false,
        };
        if !e.store.alive[id as usize] {
            return false;
        }
        // 删除历史要在摘链接之前记（`path_of` 走父指针，删完就拼不出来了）
        let t_rec = std::time::Instant::now();
        self.record_removal(&mut e, id, reason);
        ev.add_rec(t_rec.elapsed());
        // 叶子节点（没有存活的子节点）：就在这把锁里删掉，不再拿第二次写锁。
        // `IN_DELETE` 子先父后，删文件全走这条；`rm -rf` 目录时子项自己的事件
        // 已先到，走到这通常也只剩叶子。真正的「顺带摘子树」才落到下面的分批路径。
        let mut leaf = true;
        let mut c = e.store.first_child[id as usize];
        while c != NO_NODE {
            if e.store.alive.get(c as usize).copied().unwrap_or(false) {
                leaf = false;
                break;
            }
            c = e.store.next_sibling[c as usize];
        }
        if leaf {
            e.remove(id);
            drop(e);
            let t = std::time::Instant::now();
            self.sort_dirty.store(true, std::sync::atomic::Ordering::Relaxed);
            // 只失效「名字里含这个文件」的缓存条目：整表 `clear_all` 一次约 90µs，
            // 单删一个文件就清全部等于把批内其余查询的复用全扔掉。
            if let Some(name) = p.rsplit('/').next() {
                self.touch_cache(name);
            }
            ev.add_tail(t.elapsed());
            return true;
        }
        drop(e);
        // 子树删除按批放锁（`rm -rf` 大目录时查询不再停 1.4 秒）
        let t_rmv = std::time::Instant::now();
        let n = self.remove_subtree_batched(id);
        ev.add_rmv(t_rmv.elapsed());
        n > 0
    }

    /// 改名 / 移动（`MOVED_FROM` 配上了 `MOVED_TO`）。子树不重写，只改父指针。
    pub fn event_rename(&self, old: &str, new: &str) -> bool {
        let op = tree::clean_path(old);
        let np = tree::clean_path(new);
        let (parent_path, name) = match np.rsplit_once('/') {
            Some((pp, n)) if !n.is_empty() => {
                let pp = if pp.is_empty() { "/".to_string() } else { pp.to_string() };
                (pp, n.to_string())
            }
            _ => return false,
        };
        self.touch_write();
        let mut e = match self.engine.write() {
            Ok(e) => e,
            Err(p) => p.into_inner(),
        };
        let id = match tree::resolve(&e, &op) {
            Some(x) => x,
            None => return false,
        };
        let parent = match tree::resolve(&e, &parent_path) {
            Some(x) => x,
            None => return false,
        };
        let moved = e.move_node(id, parent, &name);
        drop(e);
        if moved {
            self.sort_dirty
                .store(true, std::sync::atomic::Ordering::Relaxed);
            self.cache.clear_all();
        }
        moved
    }

    /// 当前根目录列表的快照。
    pub fn roots_snapshot(&self) -> Vec<String> {
        match self.roots.lock() {
            Ok(g) => g.clone(),
            Err(p) => p.into_inner().clone(),
        }
    }

    /// 新挂上来的根目录：**只扫这一个根**，其余根一个字节都不碰。
    ///
    /// 不能调 `rebuild_all(&all)`：那会把每个根都从头扫一遍（1M 14.6s），既违反
    /// 「程序自己不触发全盘重扫」，又让没换盘的根白扫。这里等价于 Go 的
    /// 「盘挂回来后接上索引」：摘掉这个根的旧子树 → 把这一个根重新扫进来。
    pub fn adopt_root(&self, root: &str) -> ReconcileStats {
        let begin = std::time::Instant::now();
        let p_clean = tree::clean_path(root);
        {
            let mut all = self.roots_snapshot();
            if !all.iter().any(|r| r == root) {
                all.push(root.to_string());
            }
            if let Ok(mut g) = self.roots.lock() {
                *g = all;
            }
        }
        let mut st = ReconcileStats {
            dirs: 1,
            ..Default::default()
        };
        if !Path::new(root).is_dir() {
            st.elapsed_ms = begin.elapsed().as_secs_f64() * 1000.0;
            return st;
        }
        let known = {
            let e = match self.engine.read() {
                Ok(e) => e,
                Err(po) => po.into_inner(),
            };
            tree::resolve(&e, &p_clean).is_some()
        };
        if known {
            // 换盘/重挂：旧子树已经不代表磁盘，先摘掉（只动索引），再从根节点往下扫回来
            st.removed = self.purge_root(root);
            let r = self.rescan_root(root);
            st.added = r.added;
            st.changed = r.changed;
        } else {
            // 第一次接入这个根：建根节点（与 `build()` 同形状，id 0 是虚拟根 "/"），
            // 再按增量插入的方式走一遍——这样每插一个就带倒排，不用重建整个引擎。
            // 子树插入按批放锁（`insert_subtree_batched`），所以根节点先单独建好。
            {
                let mut e = match self.engine.write() {
                    Ok(e) => e,
                    Err(po) => po.into_inner(),
                };
                self.touch_write();
                e.push_node(root, 0, 0, 0, true);
            }
            let new_dirs = self.insert_subtree_batched(root);
            {
                let mut e = match self.engine.write() {
                    Ok(e) => e,
                    Err(po) => po.into_inner(),
                };
                if let Some(root_id) = tree::resolve(&e, root) {
                    e.roll_subtree_sizes(root_id);
                }
            }
            st.added = new_dirs.len();
            st.changed = 1;
            if !new_dirs.is_empty() {
                if let Ok(mut g) = self.watch_resync.lock() {
                    g.extend(new_dirs);
                }
            }
            self.sort_dirty
                .store(true, std::sync::atomic::Ordering::Relaxed);
            self.cache.clear_all();
        }
        st.elapsed_ms = begin.elapsed().as_secs_f64() * 1000.0;
        st
    }

    /// 换盘时把这个根下的节点整棵清掉（对齐 Go 的 `purgeRoot`）：清的是
    /// **索引**，不是盘上的文件。之后由调用方重扫这个根。
    ///
    /// 不用 `rebuild_all`：那会连没换的根一起重扫。这里只摘一个根的子树——
    /// 节点标死、倒排里的旧 posting 靠 `alive` 过滤，墓碑随后被回收线程搬掉。
    pub fn purge_root(&self, root: &str) -> usize {
        let p = tree::clean_path(root);
        let e = match self.engine.write() {
            Ok(e) => e,
            Err(x) => x.into_inner(),
        };
        let id = match tree::resolve(&e, &p) {
            Some(x) => x,
            None => return 0,
        };
        // **保留根节点自己**，只删它的子树：根节点在快照/索引里是锚点，
        // 删掉之后重扫连挂载点都找不到（`rescan_root` 的 resolve 会返回 None）。
        let mut kids = Vec::new();
        let mut c = e.store.first_child[id as usize];
        while c != NO_NODE {
            kids.push(c);
            c = e.store.next_sibling[c as usize];
        }
        drop(e);
        // 子树按批删（每 `walkBatch` 个节点放一次写锁）：去掉根的子节点不会一次停 1.4 秒
        let n: usize = kids.into_iter().map(|k| self.remove_subtree_batched(k)).sum();
        if n > 0 {
            self.sort_dirty
                .store(true, std::sync::atomic::Ordering::Relaxed);
            self.cache.clear_all();
        }
        n
    }

    /// 删整棵子树，**每 `walkBatch` 个节点放一次写锁**（`rm -rf` 大目录时查询不再是"停 1.4 秒"）。
    ///
    /// 与 `Engine::remove_subtree` 的语义完全一致：逐节点打墓碑、跳过已删、
    /// 整棵子树只写一条 delete 记录、字节数从祖先扣一次。差别只是锁的粒度。
    /// 批间缓存的是 id，靠 `walking` 挡住墓碑回收（回收会重排 id）。
    pub fn remove_subtree_batched(&self, id: u32) -> usize {
        let (root_alive, root_stable, live) = {
            let e = match self.engine.read() {
                Ok(e) => e,
                Err(p) => p.into_inner(),
            };
            (
                e.store.alive.get(id as usize).copied().unwrap_or(false),
                e.store.stable_of(id),
                e.store.live(),
            )
        };
        if !root_alive || live == 0 {
            return 0;
        }
        let mut stack = vec![id];
        let mut total = 0usize;
        let mut bytes = 0i64;
        self.walking.fetch_add(1, Ordering::Relaxed);
        loop {
            let mut e = match self.engine.write() {
                Ok(e) => e,
                Err(p) => p.into_inner(),
            };
            // 块内关日志：整棵子树只要一条 delete，逐节点记会写出十万条
            e.suspend_log();
            let (n, b) = e.remove_subtree_chunk(&mut stack, self.walk_batch.max(1));
            e.resume_log();
            total += n;
            bytes += b;
            if stack.is_empty() {
                // 收尾也在这把锁里：祖先字节扣减 + 一条 delete 记录
                e.finish_remove_subtree(id, root_stable, root_alive, bytes);
                break;
            }
            drop(e);
            self.touch_write();
        }
        self.walking.fetch_sub(1, Ordering::Relaxed);
        if total > 0 {
            self.sort_dirty
                .store(true, std::sync::atomic::Ordering::Relaxed);
            self.cache.clear_all();
        }
        total
    }

    /// 只重扫**一个**根，把节点接回已有的根节点下（对齐 Go 的 `scanAndWatchRoot`）。
    ///
    /// 不能用 `rebuild_all(&[root])`：那是「按给定的根从头建一个新引擎」，
    /// 只传一个根会把其余根的节点全丢掉。
    pub fn rescan_root(&self, root: &str) -> ReconcileStats {
        let begin = std::time::Instant::now();
        let p = tree::clean_path(root);
        let mut st = ReconcileStats::default();
        {
            // 根不在索引里就什么都不用扫（对账的上游已经处理过“还没接入”的情况）
            let e = match self.engine.read() {
                Ok(e) => e,
                Err(x) => x.into_inner(),
            };
            if tree::resolve(&e, &p).is_none() {
                return st;
            }
        }
        // 子树插入按批放锁：一个大根（100 万节点）最坏也只是每批 2–4ms 的停顿
        self.touch_write();
        let new_dirs = self.insert_subtree_batched(&p);
        {
            let mut e = match self.engine.write() {
                Ok(e) => e,
                Err(x) => x.into_inner(),
            };
            if let Some(id) = tree::resolve(&e, &p) {
                e.roll_subtree_sizes(id);
                let bytes = e.store.size[id as usize] as i64;
                if bytes > 0 {
                    e.ancestors_add(id, bytes);
                }
                // `dirs` 报「这次新扫出来的目录数」，不是全库节点数——日志里要能看出做了什么
                st.dirs = new_dirs.len();
                st.added = new_dirs.len();
                st.changed = 1;
            }
        }
        self.sort_dirty
            .store(true, std::sync::atomic::Ordering::Relaxed);
        self.cache.clear_all();
        st.elapsed_ms = begin.elapsed().as_millis() as f64;
        st
    }


    ///
    /// 卸载时内核会摘掉这块盘上所有 wd 并发 `IN_IGNORED`，重新挂载**不会**自动恢复；
    /// 索引里的目录还在，所以按索引重挂即可，不必重扫。
    pub fn resync_watches(&self, root: &str) {
        let mut g = match self.watch_resync.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        if !g.iter().any(|r| r == root) {
            g.push(root.to_string());
        }
    }

    /// 拿 WAL 句柄：只取一次 `engine` **读锁**克隆 `Arc`，不参与写锁排队。
    fn wal_handle(
        &self,
    ) -> Option<std::sync::Arc<std::sync::Mutex<crate::persist::wal::Wal>>> {
        match self.engine.read() {
            Ok(e) => e.wal_handle(),
            Err(p) => p.into_inner().wal_handle(),
        }
    }

    /// 把 WAL 缓冲区里攒的记录落盘。调用时机 = 一次写 burst 结束：
    /// 监听线程每读完一批 inotify 事件调一次，把「一批变更」合并成一次 `write_all`。
    /// 失败只打日志，不回滚——checkpoint 时还会再写一遍整份索引。
    ///
    /// **不占 `engine` 写锁**：写锁可能在 28ms 的子树插入里，落盘没必要排在它后面；
    /// 锁的是 WAL 自己的 Mutex（见 `Engine.wal` 的说明）。
    pub fn flush_wal(&self) {
        let Some(h) = self.wal_handle() else { return };
        let mut w = match h.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        if !w.pending() {
            return;
        }
        let t0 = std::time::Instant::now();
        let r = w.flush();
        self.record_wal_flush(t0.elapsed().as_nanos() as u64);
        if let Err(err) = r {
            eprintln!("[sfsd] WAL 落盘失败（checkpoint 时会整体重写）：{err}");
        }
    }

    /// 记一次 WAL 落盘耗时（累计 / 次数 / 单次最长）。
    fn record_wal_flush(&self, ns: u64) {
        self.persist.wal_ns.fetch_add(ns, Ordering::Relaxed);
        self.persist.wal_count.fetch_add(1, Ordering::Relaxed);
        let mut cur = self.persist.wal_max_ns.load(Ordering::Relaxed);
        while ns > cur {
            match self.persist.wal_max_ns.compare_exchange_weak(
                cur,
                ns,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => break,
                Err(v) => cur = v,
            }
        }
    }

    /// 缓冲里有未落盘的记录？同样只碰 WAL 自己的锁。
    pub fn wal_pending(&self) -> bool {
        let Some(h) = self.wal_handle() else { return false };
        let pending = match h.lock() {
            Ok(g) => g.pending(),
            Err(p) => p.into_inner().pending(),
        };
        pending
    }

    /// 定时落盘：`flush` + `fdatasync`，对齐 Go 的 100ms ticker（`main/file_save.go:735`）。
    pub fn flush_wal_sync(&self) {
        let Some(h) = self.wal_handle() else { return };
        let mut w = match h.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        if !w.pending() {
            return;
        }
        let t0 = std::time::Instant::now();
        let r = w.flush_sync();
        self.record_wal_flush(t0.elapsed().as_nanos() as u64);
        if let Err(err) = r {
            eprintln!("[sfsd] WAL 定时落盘失败（checkpoint 时会整体重写）：{err}");
        }
    }

    /// 运维指标快照（`/filess/stats`）：索引规模、缓存规模、WAL 落盘耗时分布。
    ///
    /// 缓存那两项是为了回答「内存低」这个结论在大语料上还成不成立——
    /// 缓存不设上限时，最坏情况是「关键词条数 × 命中集大小 × 4 字节」。
    /// 记一次 HTTP：`queue` = accept 到拿到空闲线程的等待，`handle` = 读到请求到响应写完
    /// （不含 keep-alive 下等客户端下一条请求的空闲），用来判断端到端延迟是排队还是干活。
    pub fn note_http(&self, queue: std::time::Duration, handle: std::time::Duration) {
        use std::sync::atomic::Ordering::Relaxed;
        let q = queue.as_nanos() as u64;
        let h = handle.as_nanos() as u64;
        self.http_count.fetch_add(1, Relaxed);
        self.http_queue_ns.fetch_add(q, Relaxed);
        self.http_queue_max_ns.fetch_max(q, Relaxed);
        self.http_handle_ns.fetch_add(h, Relaxed);
        self.http_handle_max_ns.fetch_max(h, Relaxed);
    }

    /// 记一次对账（`reconcile`）的墙钟耗时，供 `/filess/stats` 判断它是否长持写锁。
    pub fn note_reconcile(&self, d: std::time::Duration) {
        use std::sync::atomic::Ordering::Relaxed;
        let ns = d.as_nanos() as u64;
        self.rc_count.fetch_add(1, Relaxed);
        self.rc_ns.fetch_add(ns, Relaxed);
        self.rc_max_ns.fetch_max(ns, Relaxed);
    }

    pub fn stats(&self) -> Stats {
        let (cache_entries, cache_bytes) = self.cache.stats();
        let (nodes, grams, push_ns, gram_ns) = match self.engine.read() {
            Ok(e) => (
                e.store.len(),
                e.ngram.gram_count(),
                e.push_ns.load(Ordering::Relaxed),
                e.gram_ns.load(Ordering::Relaxed),
            ),
            Err(p) => {
                let e = p.into_inner();
                (
                    e.store.len(),
                    e.ngram.gram_count(),
                    e.push_ns.load(Ordering::Relaxed),
                    e.gram_ns.load(Ordering::Relaxed),
                )
            }
        };
        Stats {
            nodes,
            grams,
            cache_entries,
            cache_bytes,
            wal_count: self.persist.wal_count.load(Ordering::Relaxed),
            wal_ns: self.persist.wal_ns.load(Ordering::Relaxed),
            wal_max_ns: self.persist.wal_max_ns.load(Ordering::Relaxed),
            wal_pending: self.wal_pending(),
            history_pending: {
                let g = match self.history.lock() {
                    Ok(g) => g,
                    Err(p) => p.into_inner(),
                };
                g.as_ref().map(|h| h.pending_in_memory()).unwrap_or(0)
            },
            invalid: self.invalid.lock().map(|g| g.len()).unwrap_or(0),
            ev_count: self.ev.count.load(Ordering::Relaxed),
            ev_wait_ns: self.ev.wait_ns.load(Ordering::Relaxed),
            ev_stat_ns: self.ev.stat_ns.load(Ordering::Relaxed),
            ev_work_ns: self.ev.work_ns.load(Ordering::Relaxed),
            ev_max_ns: self.ev.max_ns.load(Ordering::Relaxed),
            ev_resolve_ns: self.ev.resolve_ns.load(Ordering::Relaxed),
            q_count: self.q_count.load(Ordering::Relaxed),
            q_wait_ns: self.q_wait_ns.load(Ordering::Relaxed),
            q_cand_ns: self.q_cand_ns.load(Ordering::Relaxed),
            q_sort_ns: self.q_sort_ns.load(Ordering::Relaxed),
            q_cand: self.q_cand.load(Ordering::Relaxed),
            q_total_ns: self.q_total_ns.load(Ordering::Relaxed),
            rc_count: self.rc_count.load(Ordering::Relaxed),
            http_count: self.http_count.load(Ordering::Relaxed),
            http_queue_ns: self.http_queue_ns.load(Ordering::Relaxed),
            http_queue_max_ns: self.http_queue_max_ns.load(Ordering::Relaxed),
            http_handle_ns: self.http_handle_ns.load(Ordering::Relaxed),
            http_handle_max_ns: self.http_handle_max_ns.load(Ordering::Relaxed),
            rc_ns: self.rc_ns.load(Ordering::Relaxed),
            rc_max_ns: self.rc_max_ns.load(Ordering::Relaxed),
            push_ns,
            gram_ns,
            touch_ns: self.ev.touch_ns.load(Ordering::Relaxed),
            anc_ns: self.ev.anc_ns.load(Ordering::Relaxed),
            tail_ns: self.ev.tail_ns.load(Ordering::Relaxed),
            rec_ns: self.ev.rec_ns.load(Ordering::Relaxed),
            rmv_ns: self.ev.rmv_ns.load(Ordering::Relaxed),
        }
    }

    pub fn take_resync(&self) -> Vec<String> {        let mut g = match self.watch_resync.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        std::mem::take(&mut *g)
    }

    /// 内核发来 `IN_UNMOUNT`：立刻把这个根记成不可用（采样器下一轮会看到翻转）。
    /// 返回命中的根，供调用方打日志。
    pub fn mark_unmounted(&self, path: &str) -> Option<String> {
        let roots = self.roots_snapshot();
        let root = super::mount::MountTracker::root_of(&roots, &tree::clean_path(path))?.clone();
        let mut g = match self.mount.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        g.mark_down(&root);
        Some(root)
    }

    /// 索引里某个根下所有目录的路径（重挂 watch 用；顺序按 id，父在子前）。
    pub fn dir_paths_of(&self, root: &str) -> Vec<String> {
        let p = tree::clean_path(root);
        let e = match self.engine.read() {
            Ok(e) => e,
            Err(x) => x.into_inner(),
        };
        let Some(id) = tree::resolve(&e, &p) else {
            return Vec::new();
        };
        let mut out = Vec::with_capacity(256);
        let mut stack = vec![id];
        while let Some(cur) = stack.pop() {
            if !e.store.alive[cur as usize] || !e.store.is_dir[cur as usize] {
                continue;
            }
            out.push(Service::path_of(&e, cur));
            let mut c = e.store.first_child[cur as usize];
            while c != NO_NODE {
                stack.push(c);
                c = e.store.next_sibling[c as usize];
            }
        }
        out
    }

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
        let (rss_before_kb, _) = crate::bench::rss_kb();
        // 锁外准备：这 496ms@1M 只持**读**锁，查询照常跑（代价是内存峰值翻倍）
        let t_plan = std::time::Instant::now();
        let plan = {
            let e = match self.engine.read() {
                Ok(e) => e,
                Err(p) => p.into_inner(),
            };
            e.compact_plan()
        };
        if plan.dead == 0 {
            return None;
        }
        let plan_gen = plan.gen;
        let t_apply = std::time::Instant::now();
        let plan_ms = t_plan.elapsed().as_millis();
        let mut fell_back = false;
        {
            let mut e = match self.engine.write() {
                Ok(e) => e,
                Err(p) => p.into_inner(),
            };
            // 计划生成后有写入 → 计划过期，非它不可地退回原地回收（这一次会卡）
            if e.gen == plan_gen {
                e.compact_apply(plan);
            } else {
                fell_back = true;
                eprintln!("[sfsd] 回收计划作废（期间有写入），退回锁内回收");
                e.compact();
            }
        }
        // 锁外准备是「查询不阻塞」的那一段，锁内只换指针；两个数分开记，
        // 免得把锁外的时间也算成停顿。
        eprintln!(
            "[sfsd] 回收分段：锁外准备 {}ms、锁内应用 {}ms{}",
            plan_ms,
            t_apply.elapsed().as_millis(),
            if fell_back { "（退回锁内）" } else { "" }
        );
        // 无效集合存的是 stable id，重排下标不影响它——不需要重映射。
        self.cache.clear_all();
        self.sort_dirty
            .store(false, std::sync::atomic::Ordering::Relaxed);
        self.last_compact_ms.store(now_ms(), Ordering::Relaxed);
        // 可选：回收完成后把 glibc 留着的空闲堆页还给系统（默认关）。
        // malloc_trim 会遍历空闲区并锁分配器 arena，所以不能放在写锁里做。
        if self.trim_heap {
            let (rss_pre_trim_kb, _) = crate::bench::rss_kb();
            let t_trim = std::time::Instant::now();
            let trimmed = malloc_trim_heap();
            let trim_ms = t_trim.elapsed().as_secs_f64() * 1000.0;
            let (rss_after_kb, hwm_kb) = crate::bench::rss_kb();
            eprintln!(
                "[sfsd] 回收内存：回收前 {}MB、trim 前 {}MB（峰值 {}MB）、trim 后 {}MB；malloc_trim {:.1}ms{}",
                rss_before_kb / 1024,
                rss_pre_trim_kb / 1024,
                hwm_kb / 1024,
                rss_after_kb / 1024,
                trim_ms,
                if trimmed { "" } else { "（未释放页）" }
            );
        }
        Some((old, live))
    }

    /// 记一次写操作（建/删/改、对账）。回收线程靠它判断「现在是不是写高峰」。
    pub fn touch_write(&self) {
        self.last_write_ms.store(now_ms(), Ordering::Relaxed);
    }

    /// 标记「索引可能缺变更，需要人工重扫」。**只落标记 + 报一次日志**，
    /// 程序绝不自己去扫盘（硬规定：全盘重扫只能由人执行 `sfsd --rescan`，
    /// 普通重启也不触发）。
    ///
    /// 调用点只有一个：`watch.rs` 收到 `IN_Q_OVERFLOW`——那批事件被内核丢了，
    /// 丢掉的路径我们永远不知道，除了人重新扫一遍没有别的办法。
    pub fn mark_rescan_needed(&self, why: &str) {
        if self.rescan_flagged.swap(true, Ordering::Relaxed) {
            return; // 只报一次，避免溢出时刷屏
        }
        let marker = self.rescan_marker();
        if let Some(p) = marker.as_deref() {
            // 写标记不校验结果：写不进去也只影响「重启时还记不记得这件事」
            let _ = std::fs::write(
                p,
                format!(
                    "{why}\n时间：{}\n处理：人工执行 `sfsd --rescan -c <配置>`（普通重启仍按快照加载，不会重扫）\n",
                    std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_secs())
                        .unwrap_or(0)
                ),
            );
        }
        eprintln!("[sfsd] 索引可能不完整：{why}");
        eprintln!(
            "[sfsd] 程序不会自己去重扫，普通重启也不会（全盘重扫只能人工触发）"
        );
        eprintln!(
            "[sfsd] 人工处理：{}",
            match marker {
                Some(p) => format!(
                    "执行 `sfsd --rescan -c <配置>`（删除 {} 及快照后全量扫盘）",
                    p.display()
                ),
                None => "未配置快照文件，重启会冷启动全量扫盘".to_string(),
            }
        );
    }

    /// 「需要人工重扫」标记文件：与快照同目录（无快照时退回 WAL 旁）。
    fn rescan_marker(&self) -> Option<PathBuf> {
        let base = self
            .persist
            .snapshot
            .as_ref()
            .or(self.persist.wal.as_ref())?;
        Some(base.with_extension("needs-rescan"))
    }

    /// 运维手动入口：全量重建。**没有任何自动调用点**，只能由人或外部工具调。
    #[allow(dead_code)]
    pub fn rebuild_blocking(&self) -> Option<f64> {
        let roots = self.roots_snapshot();
        let st = self.rebuild_all(&roots);
        self.touch_write();
        Some(st.elapsed_ms)
    }

    /// 后台线程用的回收判据：**只在写空窗里动手**。
    ///
    /// 1. 墓碑 > 存活 × `compact_ratio`；
    /// 2. 距上次写 ≥ `COMPACT_IDLE_MS`（写空窗）；
    /// 3. 距上次回收 ≥ `COMPACT_COOLDOWN_MS`（冷却，防止 churn 下反复触发）。
    ///
    /// 例外：墓碑想到存活 × `COMPACT_FORCE_RATIO`（50%）时不等上面两条——持续高频写的目录
    /// 永远等不到空窗，不兜底就是内存只涨不落。回收要拿写锁 200–400ms@1M，这一次停顿值得。
    pub fn recycle_tombstones(&self) -> Option<(usize, usize)> {
        let (live, dead) = self.size_counts();
        if dead == 0 {
            return None;
        }
        // 有线程正在分批插/删（`insert_subtree_batched` / `remove_subtree_batched`），
        // 它们的批间缓存着 id；回收会重排 id 把这些缓存变成野指针，所以让它先跑完。
        if self.walking.load(Ordering::Relaxed) != 0 {
            return None;
        }
        let dead_ratio = if live == 0 {
            f64::INFINITY
        } else {
            dead as f64 / live as f64
        };
        if dead_ratio <= self.compact_ratio {
            return None;
        }
        let now = now_ms();
        let idle = now.saturating_sub(self.last_write_ms.load(Ordering::Relaxed)) >= self.compact_idle_ms;
        let cooled =
            now.saturating_sub(self.last_compact_ms.load(Ordering::Relaxed)) >= self.compact_cooldown_ms;
        let hard = dead_ratio > self.compact_force;
        if !hard && !(idle && cooled) {
            return None;
        }
        self.compact(true)
    }

    /// 删除路径的统一收口：墓碑占比超阈值才回收，平时是一次读锁 + 两个整数比较。
    pub fn maybe_compact(&self) -> Option<(usize, usize)> {
        self.compact(false)
    }

    /// 全盘重扫：把所有根从头建一个新的引擎（1M 约 14.6s）。
    ///
    /// **唯一的合法调用点是人**：`sfsd --rescan` 走的是"删快照 + 冷启动"，不经过这里；
    /// 这里只留给运维工具/测试（`#[allow(dead_code)]` 的 `rebuild_blocking` 包装）。
    /// 事件丢失、队列溢出、挂载恢复都**不**调它——挂载恢复走 `adopt_root`，只扫一个根。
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
            e.ngram_compact_min = self.persist.ngram_compact_min;
            // 全量重建 = 换了一个新引擎：WAL 要重挂，基线要重写（旧快照与新索引不一致，
            // 留着的话下次启动会拿旧基线覆盖重建结果）
            if let Some(w) = self.persist.wal.as_deref() {
                if let Err(err) = e.attach_wal_sized(w, self.persist.wal_buf) {
                    eprintln!("[sfsd] 重建后 WAL 打开失败: {err}");
                }
            }
            if let Some(p) = self.persist.snapshot.as_deref() {
                let t0 = std::time::Instant::now();
                match crate::persist::snapshot::save(&mut e, roots, p) {
                    Ok(n) => {
                        eprintln!(
                            "[sfsd] 重建后基线已写（{:.1}MB），{}ms",
                            n as f64 / 1048576.0,
                            t0.elapsed().as_millis()
                        );
                        if let Some(mut w) = e.wal_lock() {
                            let _ = w.truncate();
                        }
                    }
                    Err(err) => eprintln!("[sfsd] 重建后基线写盘失败: {err}"),
                }
            }
        }
        match self.roots.lock() {
            Ok(mut g) => *g = roots.to_vec(),
            Err(p) => *p.into_inner() = roots.to_vec(),
        }
        self.cache.clear_all();
        st.elapsed_ms = begin.elapsed().as_secs_f64() * 1000.0;
        st
    }

    /// 排序数组已不再维护：`search` 改成只排候选集（`Engine::sort_cmp`）。
    /// 保留本函数与 `sort_dirty` 的置位只是过渡（置位是纯原子写，不再触发任何重排）。
    fn ensure_sorted(&self) {}

    fn collect(&self, keywords: &[String], sort_by: u8, sort_order: u8) -> (Vec<u32>, Vec<u32>) {
        use std::sync::atomic::Ordering::Relaxed;
        // 查询侧拆解：等读锁 / 取候选 / 排序。churn 档 p50 到底花在哪，靠这三项分开。
        let t_wait = std::time::Instant::now();
        let e = match self.engine.read() {
            Ok(e) => e,
            Err(p) => p.into_inner(),
        };
        self.q_wait_ns
            .fetch_add(t_wait.elapsed().as_nanos() as u64, Relaxed);
        let t_cand = std::time::Instant::now();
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
        self.q_cand.fetch_add(cand.len() as u64, Relaxed);
        self.q_cand_ns
            .fetch_add(t_cand.elapsed().as_nanos() as u64, Relaxed);
        let t_sort = std::time::Instant::now();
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
        self.q_sort_ns
            .fetch_add(t_sort.elapsed().as_nanos() as u64, Relaxed);
        self.q_count.fetch_add(1, Relaxed);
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

/// 一批插入/删除多少个节点后放一次写锁（默认值；运行期由 `Service.walk_batch` 决定）。
///
/// 2000 是折中：一批在 1M 语料上约 2–4ms（`stat` 已经在锁外做完），查询最多等这么久
/// 就能插队；再小的话锁切换本身（重新排队、缓存失效）会变成新的开销。
pub(crate) const DEFAULT_WALK_BATCH: usize = 2000;

/// 扁平化后的一个待插入条目（`insert_subtree_batched` 用）。
struct NewEntry {
    name: String,
    /// 父目录的**绝对路径**：批间靠它重解析父 id，这样即使 id 重排也不会错位
    parent: String,
    abs: String,
    size: u64,
    mtime: i64,
    is_dir: bool,
}

/// 读一个目录、按名字排序、剔掉排除后缀。**不碰索引**，所以可以在锁外调用。
fn list_sorted(dir: &Path, exclude: &[String]) -> Vec<(String, PathBuf)> {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut ents: Vec<(Vec<u8>, String, PathBuf)> = rd
        .flatten()
        .filter_map(|ent| {
            let name = ent.file_name().to_string_lossy().into_owned();
            if exclude.iter().any(|s| name.ends_with(s.as_str())) {
                return None;
            }
            Some((name.as_bytes().to_vec(), name, ent.path()))
        })
        .collect();
    ents.sort_by(|a, b| a.0.cmp(&b.0));
    ents.into_iter().map(|(_, n, p)| (n, p)).collect()
}

impl Service {
    /// 锁外把 `root` 的整棵子树读成扁平列表（DFS 先序，与 `walk_insert_out` 的插入顺序一致）。
    fn scan_tree_flat(&self, root: &str) -> Vec<NewEntry> {
        struct Frame {
            dir: PathBuf,
            kids: Vec<(String, PathBuf)>,
            idx: usize,
        }
        let mut flat: Vec<NewEntry> = Vec::new();
        let mut frames: Vec<Frame> = vec![Frame {
            dir: PathBuf::from(root),
            kids: list_sorted(Path::new(root), &self.exclude),
            idx: 0,
        }];
        loop {
            // 先算出「这一步做什么」再动 `frames`：`last_mut` 的借用不能跨到 `pop`
            let step = match frames.last_mut() {
                None => None,
                Some(f) => {
                    if f.idx >= f.kids.len() {
                        Some(None)
                    } else {
                        let (name, path) = f.kids[f.idx].clone();
                        f.idx += 1;
                        Some(Some((name, path, f.dir.clone())))
                    }
                }
            };
            let (name, path, parent_dir) = match step {
                None => break,
                Some(None) => {
                    frames.pop();
                    continue;
                }
                Some(Some(t)) => t,
            };
            let Ok(meta) = std::fs::metadata(&path) else {
                continue;
            };
            let mtime = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_secs() as i64)
                .unwrap_or(0);
            let is_dir = meta.is_dir();
            flat.push(NewEntry {
                name,
                parent: parent_dir.to_string_lossy().into_owned(),
                abs: path.to_string_lossy().into_owned(),
                size: if is_dir { 0 } else { meta.len() },
                mtime,
                is_dir,
            });
            if is_dir {
                frames.push(Frame {
                    kids: list_sorted(&path, &self.exclude),
                    dir: path,
                    idx: 0,
                });
            }
        }
        flat
    }

    /// 把磁盘上有、索引里还没有的条目插进索引，**每 `walkBatch` 个节点放一次写锁**。
    ///
    /// 与 `walk_insert_out` 的差别只有两点：① 目录读取与 `stat` 全在锁外做完；
    /// ② 每 2000 个节点丢一次锁让查询插队。插入顺序完全一致（DFS 先序、同层按名字），
    /// 父节点按「父路径 → id」在**本批的锁内**解析，所以批间有别的写入也不会错位。
    ///
    /// 返回这次新插进来的目录（调用方要给它们挂 inotify）。
    fn insert_subtree_batched(&self, root: &str) -> Vec<String> {
        let flat = self.scan_tree_flat(root);
        if flat.is_empty() {
            return Vec::new();
        }
        let mut out: Vec<String> = Vec::new();
        self.walking.fetch_add(1, Ordering::Relaxed);
        self.touch_write();
        let mut guard = match self.engine.write() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        let mut since = 0usize;
        for ent in &flat {
            if since >= self.walk_batch.max(1) {
                drop(guard);
                guard = match self.engine.write() {
                    Ok(g) => g,
                    Err(p) => p.into_inner(),
                };
                since = 0;
            }
            let Some(parent) = tree::resolve(&guard, &ent.parent) else {
                continue;
            };
            guard.insert(&ent.name, parent, ent.size, ent.mtime, ent.is_dir);
            if ent.is_dir {
                out.push(ent.abs.clone());
            }
            since += 1;
        }
        drop(guard);
        self.walking.fetch_sub(1, Ordering::Relaxed);
        self.sort_dirty.store(true, Ordering::Relaxed);
        out
    }
}

/// 增量场景专用补扫：和 `walk` 一样按字典序插入，但走 **`Engine::insert`**
/// （会把名字写进倒排）。建库路径不能用它——建库要的是 `push_node` 攒结构，
/// 最后 `finish_build` 一次性建 CSR。
fn walk_insert(engine: &mut Engine, dir: &Path, parent: u32, exclude_suffix: &[String]) -> io::Result<()> {
    walk_insert_out(engine, dir, parent, exclude_suffix, &mut Vec::new())
}

/// 同 `walk_insert`，顺手把「新插进来的目录」记进 `out`（调用方要给它们挂 inotify）。
fn walk_insert_out(
    engine: &mut Engine,
    dir: &Path,
    parent: u32,
    exclude_suffix: &[String],
    out: &mut Vec<String>,
) -> io::Result<()> {
    let rd = match std::fs::read_dir(dir) {
        Ok(rd) => rd,
        Err(_) => return Ok(()),
    };
    let mut ents: Vec<(Vec<u8>, std::path::PathBuf)> = rd
        .flatten()
        .map(|ent| (ent.file_name().to_string_lossy().as_bytes().to_vec(), ent.path()))
        .collect();
    ents.sort();
    for (name_bytes, path) in ents {
        let name = match std::str::from_utf8(&name_bytes) {
            Ok(n) => n,
            Err(_) => continue,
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
        let id = engine.insert(name, parent, size, mtime, is_dir);
        if is_dir {
            out.push(path.to_string_lossy().into_owned());
            walk_insert_out(engine, &path, id, exclude_suffix, out)?;
        }
    }
    Ok(())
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_base(tag: &str) -> PathBuf {
        let n = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!(
            "sfs_rescan_{tag}_{}_{}",
            std::process::id(),
            n
        ))
    }

    #[test]
    fn needs_rescan_marker_does_not_trigger_startup_rescan() {
        let base = temp_base("marker");
        let root = base.join("root");
        std::fs::create_dir_all(&root).unwrap();
        for i in 0..5 {
            std::fs::write(root.join(format!("disk{i}.txt")), b"disk").unwrap();
        }
        let roots = vec![root.to_string_lossy().to_string()];
        let snap = base.join("index.db");
        let marker = snap.with_extension("needs-rescan");

        let mut engine = Engine::new(16);
        let dir = engine.push_node("saved-dir", 0, 0, 1_700_000_000, true);
        engine.push_node("saved.txt", dir, 5, 1_700_000_100, false);
        engine.push_node("saved2.txt", dir, 7, 1_700_000_200, false);
        engine.finish_build();
        crate::persist::snapshot::save(&mut engine, &roots, &snap).unwrap();
        std::fs::write(&marker, "test marker").unwrap();

        let persist = Persist {
            snapshot: Some(snap.clone()),
            wal: None,
            interval: std::time::Duration::from_secs(60),
            wal_max: 0,
            delta_ratio: 4,
            delta_max: 256,
            ngram_compact_min: 0,
            wal_buf: 1,
            wal_ns: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
            wal_count: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
            wal_max_ns: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
        };
        let svc = Service::open(
            &roots,
            &roots,
            &[],
            std::time::Duration::from_secs(0),
            &persist,
        )
        .unwrap();
        assert_eq!(svc.node_count(), 4, "有标记时普通启动应加载快照，不能扫盘");
        assert!(marker.exists(), "普通启动必须保留 .needs-rescan 标记");
        let _ = std::fs::remove_dir_all(&base);
    }
}

