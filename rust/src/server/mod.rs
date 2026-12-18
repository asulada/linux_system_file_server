//! 服务层 `sfsd`：配置、路由、连接处理、静态文件。
//!
//! 路由与鉴权对齐 Go 的 `main/main.go:490-540`：
//! - `POST /filess/login` 免 token；
//! - 其余 `/filess/*` 要求头 `token` 且 HS256 验签通过，失败是**裸 401**；
//! - `/static/*` 与 `/` 免 token。
//!
//! 阶段 1 只挂 `login` / `search` / `static` / `/`，其余路由返回 404（阶段 2、3 补）。

pub mod api;
pub mod api_write;
pub mod auth;
pub mod cache;
pub mod history;
pub mod http;
pub mod index;
pub mod log;
pub mod mount;
pub mod rootcfg;
pub mod tree;
pub mod watch;

use std::collections::HashMap;
use std::io::BufReader;
use std::net::{TcpListener, TcpStream};
use std::path::{Component, Path, PathBuf};
use std::sync::mpsc::{self, Sender};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use serde::Deserialize;
use serde_json::Value;

use index::Service;

/// Go 的 `SkipConfig`：`/filess/openUrl` 原样回这一段。
#[derive(Debug, Clone, Deserialize, Default, serde::Serialize)]
pub struct SkipConfig {
    #[serde(default)]
    pub replace: String,
    #[serde(default)]
    pub urls: HashMap<String, String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct Config {
    #[serde(default)]
    pub roots: Vec<String>,
    /// 每个监控根的路径类型配置文件（`mount` / `normal`）；空 = 与 go.yaml 同目录的
    /// `root-types.yaml`（由 sfsd 启动时反推并填入）。
    #[serde(default, rename = "rootConfigPath")]
    pub root_config_path: String,
    #[serde(default, rename = "excludeSuffix")]
    pub exclude_suffix: Vec<String>,
    #[serde(default)]
    pub account: String,
    #[serde(default)]
    pub password: String,
    #[serde(default, rename = "jwtSecret")]
    pub jwt_secret: String,
    #[serde(default, rename = "innerAddr")]
    pub inner_addr: String,
    #[serde(default, rename = "historyEnabled")]
    pub history_enabled: bool,
    /// 删除历史库路径（Go 的 `historyPath`，默认 `./deleted.db`）
    #[serde(default = "default_history_path", rename = "historyPath")]
    pub history_path: String,
    /// 删除历史保留天数（Go 的 `historyRetentionDays`，默认 30）
    #[serde(default = "default_retention", rename = "historyRetentionDays")]
    pub history_retention_days: i64,
    /// `/filess/openUrl` 原样返回的内容
    #[serde(default)]
    pub skip: SkipConfig,
    /// sfsd 自己的监听地址（go.yaml 里没有这一项，默认 0.0.0.0:19102）
    #[serde(default = "default_listen")]
    pub listen: String,
    /// 静态文件目录，默认 `main/static`
    #[serde(default = "default_static")]
    pub static_dir: String,
    #[serde(default = "default_threads")]
    pub threads: usize,
    /// 关键词严格模式：true 时复刻 Go 的「整词单 gram」语义（大写/含符号/超 10 字 → 0 结果），
    /// false 时用「小写 + 子串」的宽松语义（命中更多）。
    #[serde(default = "default_strict")]
    pub strict_keywords: bool,
    /// 是否开 inotify 增量监听（默认开；只读场景或文件系统不支持时可关）
    #[serde(default = "default_true")]
    pub watch: bool,
    /// 保留的防抖配置（毫秒，默认 500）。当前实现按一次 read(2) 的事件批内即时归并，
    /// 不额外等待；字段保留以兼容旧配置和启动日志展示。
    #[serde(default = "default_debounce")]
    pub watch_debounce_ms: u64,
    /// inotify 单次 read(2) 缓冲区大小（字节，默认 65536，最小 1024）
    #[serde(default = "default_watch_read_buf_bytes", rename = "watchReadBufBytes")]
    pub watch_read_buf_bytes: usize,
    /// 单次事件批最多合并多少条文件 upsert 后放一次锁（默认 200，最小 1）
    #[serde(default = "default_watch_upsert_batch", rename = "watchUpsertBatch")]
    pub watch_upsert_batch: usize,
    /// MOVED_FROM 等待配对 MOVED_TO 的超时（毫秒，默认 100，最小 1）；
    /// 超时没配对按「搬出监控区」处理
    #[serde(default = "default_watch_moved_pair_ms", rename = "watchMovedPairMs")]
    pub watch_moved_pair_ms: u64,
    /// inotify 事件循环每轮末尾的休眠间隔（毫秒，默认 20，最小 1）
    #[serde(default = "default_watch_poll_ms", rename = "watchPollMs")]
    pub watch_poll_ms: u64,
    /// 是否监听 `IN_MODIFY`（默认关）。普通文件写完必有 `IN_CLOSE_WRITE`，开着就是
    /// 每个文件多一个事件；只有「长开文件边写边读」的部署需要它。
    #[serde(default, rename = "watchModify")]
    pub watch_modify: bool,
    /// 是否监听 `IN_ATTRIB`（默认关）。`rsync --perms -t`、`tar` 回写时间才需要；
    /// 开着会对每次 chmod 产生一个事件，而绝大多数 chmod 并不改内容。
    #[serde(default, rename = "watchAttrib")]
    pub watch_attrib: bool,
    /// 挂载状态采样周期（秒），默认 60。对齐 Go 的 `mountCheckInterval`：
    /// 未挂载的根不会进索引，挂上后再自动接上。
    #[serde(default = "default_mount_check", rename = "mountCheckInterval")]
    pub mount_check_interval: u64,
    /// 墓碑回收阈值：墓碑数 / 存活数 超过它才回收一次（默认 0.2）。
    /// 设 0 表示每次删除后都回收（压测/对拍用，正常部署别开）。
    #[serde(default = "default_compact_ratio", rename = "compactDeadRatio")]
    pub compact_dead_ratio: f64,
    /// 索引快照路径（对齐 Go 的 `index.db`）。**空 = 不快照**（默认，行为与之前一致）。
    /// 设了之后：启动先试加载（命中就不扫盘），扫盘完立刻写一份，之后每
    /// `snapshotInterval` 秒覆盖一次。
    #[serde(default, rename = "snapshotPath")]
    pub snapshot_path: String,
    /// 快照自动落盘周期（秒）。默认 0 = 不定时，只靠「每天 `checkpointAt` 一次 +
    /// WAL 超 `walMaxBytes`」触发（对齐 Go，见 `main/file_task.go:33`）；
    /// 设成正数 = 额外每隔这么多秒检查一次（老行为，用于想更频繁落盘的场景）。
    #[serde(default = "default_snapshot_interval", rename = "snapshotInterval")]
    pub snapshot_interval: u64,
    /// 每天固定时刻做一次落盘检查（本地时区，`HH:MM`，默认 `03:00`；空 = 不定时）。
    /// 对齐 Go 的 `StartPersistenceTask`：到点先清过期删除历史，再
    /// `CheckAndCheckpoint` —— **WAL 没超 `walMaxBytes` 就一个字节都不写**。
    #[serde(default = "default_checkpoint_at", rename = "checkpointAt")]
    pub checkpoint_at: String,
    /// checkpoint 线程的巡检周期（毫秒，默认 5000，最小 1）；退出信号也由它轮询
    #[serde(default = "default_checkpoint_poll_ms", rename = "checkpointPollMs")]
    pub checkpoint_poll_ms: u64,
    /// 变更日志路径（对齐 Go 的 `walPath`，默认 `index.db.wal`）。**空 = 不记日志**，
    /// 只在配了 `snapshotPath` 时有意义：崩溃最多丢「上次落盘 → 崩溃」这一窗。
    #[serde(default, rename = "walPath")]
    pub wal_path: String,
    /// 人工重扫开关（只来自命令行 `--rescan`，配置文件里不接受）。
    /// 置位时启动阶段删掉快照与增量段，走一次冷启动全量扫盘。
    #[serde(skip)]
    pub rescan: bool,
    /// WAL 超过这么多字节就强制 checkpoint（默认 16MB，对齐 Go 的 walSize 思路）。
    #[serde(default = "default_wal_max", rename = "walMaxBytes")]
    pub wal_max_bytes: u64,
    /// 增量段总量超过基线的 1/N 就合并成新基线（对齐 Go 的 `deltaMergeRatio`，默认 4）。
    /// 调大 = 容忍更长的增量链（合并更少）；调小 = 合并更频繁。
    #[serde(default = "default_delta_ratio", rename = "deltaMergeRatio")]
    pub delta_merge_ratio: u32,
    /// 增量段份数安全阀（对齐 Go 的 `maxDeltaFiles`，默认 256）。
    /// 它不参与「何时合并」的主判据，只在体积判据一直不触发时兜底。
    #[serde(default = "default_delta_max", rename = "maxDeltaFiles")]
    pub max_delta_files: usize,
    /// 倒排增量自动合并的下限（新增文件数，默认 50 万；0 = 不自动合并）。
    /// 实际阈值 = `max(存活节点数 × 2, 这个值)`：小库靠这个下限兜住，
    /// 大库按 2 倍基线增长（1M 语料 ≈ 200 万次插入合并一次）。
    #[serde(default = "default_ngram_compact_min", rename = "ngramCompactMin")]
    pub ngram_compact_min: u32,
    /// 批量删/插子树时每多少节点放一次写锁（默认 2000，最小 1）；
    /// 调小查询更平滑但锁切换开销更大
    #[serde(default = "default_walk_batch", rename = "walkBatch")]
    pub walk_batch: usize,
    /// WAL 定时落盘间隔（毫秒，默认 100，对齐 Go 的 `time.NewTicker(100ms)`）。
    /// **0 = 关闭定时落盘**，只靠「攒满 / 事件批结尾 / checkpoint / 退出」触发。
    #[serde(default = "default_wal_flush_ms", rename = "walFlushIntervalMs")]
    pub wal_flush_interval_ms: u64,
    /// WAL 攒批缓冲字节（默认 32KB，对齐 Go 的 `bufio.NewWriterSize(w, 32*1024)`）。
    #[serde(default = "default_wal_buf", rename = "walBufBytes")]
    pub wal_buf_bytes: usize,
    /// 定时落盘是否 `fdatasync`（默认 true，对齐 Go 的 `file.Sync()`）。
    /// 关掉只写内核页缓存：快很多，但掉电会丢「上次 sync 之后」的记录。
    #[serde(default = "default_true", rename = "walSync")]
    pub wal_sync: bool,
    /// 墓碑回收巡检周期（毫秒，默认 60000）。
    #[serde(default = "default_compact_check_ms", rename = "compactCheckMs")]
    pub compact_check_ms: u64,
    /// 回收前要求的写空窗（毫秒，默认 10000）：这么久没人写才动手，免得和 churn 抢锁。
    #[serde(default = "default_compact_idle_ms", rename = "compactIdleMs")]
    pub compact_idle_ms: u64,
    /// 两次回收之间的冷却（毫秒，默认 300000），防止反复回收把查询拖慢。
    #[serde(default = "default_compact_cooldown_ms", rename = "compactCooldownMs")]
    pub compact_cooldown_ms: u64,
    /// 墓碑占存活比例超过它就不再等写空窗，直接回收（默认 0.5）。
    /// 持续 churn 的目录永远等不到空窗，不兜底就是内存只涨不落。
    #[serde(default = "default_compact_force", rename = "compactForceRatio")]
    pub compact_force_ratio: f64,
    /// 墓碑回收完成后是否调用 glibc `malloc_trim(0)` 归还空闲堆页（默认 false）。
    /// 实测单次 2.9–23.7ms，按部署场景权衡后再开。
    #[serde(default, rename = "trimHeap")]
    pub trim_heap: bool,
    /// 查询缓存 TTL（秒，默认 300，对齐 Go 的 `CacheTTL`）。**0 = 不缓存**。
    #[serde(default = "default_cache_ttl", rename = "cacheTtlSecs")]
    pub cache_ttl_secs: u64,
    /// `/filess/list`：limit<=0 时的默认条数（默认 200）
    #[serde(default = "default_list_default_limit", rename = "listDefaultLimit")]
    pub list_default_limit: usize,
    /// `/filess/list`：单次请求 limit 上限（默认 2000）
    #[serde(default = "default_list_max_limit", rename = "listMaxLimit")]
    pub list_max_limit: usize,
    /// `/filess/list`：单次请求最多收集多少项再分页（默认 200000，防超大目录 OOM）
    #[serde(default = "default_list_max_collect", rename = "listMaxCollect")]
    pub list_max_collect: usize,
    /// `/filess/changed`：limit<=0 时的默认条数（默认 100）
    #[serde(default = "default_change_default_limit", rename = "changeDefaultLimit")]
    pub change_default_limit: usize,
    /// `/filess/changed`：单次请求 limit 上限（默认 1000）
    #[serde(default = "default_change_max_limit", rename = "changeMaxLimit")]
    pub change_max_limit: usize,
    /// 删除历史：静默这么久就落库（毫秒，默认 3000，对齐 Go 的 `histFlushSilence`）。
    #[serde(default = "default_hist_silence_ms", rename = "historyFlushSilenceMs")]
    pub history_flush_silence_ms: u64,
    /// 删除历史：最长攒多久必须落库（毫秒，默认 30000，对齐 Go 的 `histFlushMaxDelay`）。
    #[serde(default = "default_hist_max_delay_ms", rename = "historyFlushMaxDelayMs")]
    pub history_flush_max_delay_ms: u64,
    /// 删除历史：内存挂起上限（默认 200000，对齐 Go 的 `histMaxPending`），超了就立刻落库。
    #[serde(default = "default_hist_max_pending", rename = "historyMaxPending")]
    pub history_max_pending: usize,
    /// 删除历史：落库线程巡检间隔（毫秒，默认 200）。
    #[serde(default = "default_hist_tick_ms", rename = "historyTickMs")]
    pub history_tick_ms: u64,
    /// 历史库 SQLite busy_timeout（毫秒，默认 5000，最小 1）
    #[serde(default = "default_history_busy_timeout_ms", rename = "historySqliteBusyTimeoutMs")]
    pub history_sqlite_busy_timeout_ms: u64,
    /// `/filess/history`：limit<=0 时的默认条数（默认 200）
    #[serde(default = "default_history_default_limit", rename = "historyDefaultLimit")]
    pub history_default_limit: i64,
    /// `/filess/history`：单次请求 limit 上限（默认 2000）
    #[serde(default = "default_history_max_limit", rename = "historyMaxLimit")]
    pub history_max_limit: i64,
    /// 请求体上限（字节，默认 8MB），超了直接 400。
    #[serde(default = "default_http_max_body", rename = "httpMaxBodyBytes")]
    pub http_max_body_bytes: usize,
    /// 登录 token 有效期（秒，默认 86400 = 24 小时）。
    #[serde(default = "default_token_ttl", rename = "tokenTtlSecs")]
    pub token_ttl_secs: u64,
}

fn default_wal_flush_ms() -> u64 {
    100
}
fn default_wal_buf() -> usize {
    // 32KB：与 Go 的 bufio 默认 size 一致，一批 syscall 覆盖几百条记录
    32 * 1024
}
fn default_compact_check_ms() -> u64 {
    60_000
}
fn default_compact_idle_ms() -> u64 {
    10_000
}
fn default_compact_cooldown_ms() -> u64 {
    300_000
}
fn default_compact_force() -> f64 {
    0.5
}
fn default_cache_ttl() -> u64 {
    300
}
fn default_hist_silence_ms() -> u64 {
    3_000
}
fn default_hist_max_delay_ms() -> u64 {
    30_000
}
fn default_hist_max_pending() -> usize {
    200_000
}
fn default_hist_tick_ms() -> u64 {
    200
}
fn default_history_busy_timeout_ms() -> u64 {
    5_000
}
fn default_history_default_limit() -> i64 {
    200
}
fn default_history_max_limit() -> i64 {
    2_000
}
fn default_checkpoint_poll_ms() -> u64 {
    5_000
}
fn default_watch_read_buf_bytes() -> usize {
    64 * 1024
}
fn default_watch_upsert_batch() -> usize {
    200
}
fn default_watch_moved_pair_ms() -> u64 {
    100
}
fn default_watch_poll_ms() -> u64 {
    20
}
fn default_walk_batch() -> usize {
    2_000
}
fn default_list_default_limit() -> usize {
    200
}
fn default_list_max_limit() -> usize {
    2_000
}
fn default_list_max_collect() -> usize {
    200_000
}
fn default_change_default_limit() -> usize {
    100
}
fn default_change_max_limit() -> usize {
    1_000
}
fn default_http_max_body() -> usize {
    8 * 1024 * 1024
}
fn default_token_ttl() -> u64 {
    24 * 3600
}

fn default_ngram_compact_min() -> u32 {
    // 50 万：200k 语料下等价于「新增两轮多文件」才合并，避免 churn 时反复全量重写；
    // 设 0 会关掉自动合并，增量层（每文件约 60 条 posting）会一直涨，只能靠回收/换盘/手动重建兜。
    500_000
}

fn default_delta_ratio() -> u32 {
    4
}

fn default_delta_max() -> usize {
    // 256：份数只是「体积判据长期不达标」时的安全阀，合并一次要重写整份基线
    // （1M 约 352MB），代价与 delta 体积挂钩而和份数无关，所以宁可多留几份。
    256
}

fn default_snapshot_interval() -> u64 {
    // 0：有 WAL 兜着，定时快照没有收益（Go 也只按天检查），真正该触发的是
    // 「每天 03:00」和「WAL 攒到 walMaxBytes」。
    0
}

fn default_checkpoint_at() -> String {
    "03:00".to_string()
}

fn default_wal_max() -> u64 {
    16 << 20
}

fn default_compact_ratio() -> f64 {
    0.2
}

fn default_mount_check() -> u64 {
    60
}

fn default_true() -> bool {
    true
}
fn default_debounce() -> u64 {
    500
}

fn default_strict() -> bool {
    true
}

fn default_listen() -> String {
    "0.0.0.0:19102".to_string()
}
fn default_history_path() -> String {
    "./deleted.db".to_string()
}
fn default_retention() -> i64 {
    30
}
fn default_static() -> String {
    "main/static".to_string()
}
fn default_threads() -> usize {
    8
}

impl Default for Config {
    fn default() -> Self {
        Self {
            roots: Vec::new(),
            root_config_path: String::new(),
            exclude_suffix: Vec::new(),
            account: String::new(),
            password: String::new(),
            jwt_secret: String::new(),
            inner_addr: String::new(),
            history_enabled: false,
            history_path: default_history_path(),
            history_retention_days: default_retention(),
            skip: SkipConfig::default(),
            listen: default_listen(),
            static_dir: default_static(),
            threads: default_threads(),
            strict_keywords: default_strict(),
            watch: default_true(),
            watch_debounce_ms: default_debounce(),
            watch_read_buf_bytes: default_watch_read_buf_bytes(),
            watch_upsert_batch: default_watch_upsert_batch(),
            watch_moved_pair_ms: default_watch_moved_pair_ms(),
            watch_poll_ms: default_watch_poll_ms(),
            watch_modify: false,
            watch_attrib: false,
            mount_check_interval: default_mount_check(),
            compact_dead_ratio: default_compact_ratio(),
            snapshot_path: String::new(),
            snapshot_interval: default_snapshot_interval(),
            checkpoint_at: default_checkpoint_at(),
            checkpoint_poll_ms: default_checkpoint_poll_ms(),
            wal_path: String::new(),
            rescan: false,
            wal_max_bytes: default_wal_max(),
            delta_merge_ratio: default_delta_ratio(),
            max_delta_files: default_delta_max(),
            ngram_compact_min: default_ngram_compact_min(),
            walk_batch: default_walk_batch(),
            wal_flush_interval_ms: default_wal_flush_ms(),
            wal_buf_bytes: default_wal_buf(),
            wal_sync: default_true(),
            compact_check_ms: default_compact_check_ms(),
            compact_idle_ms: default_compact_idle_ms(),
            compact_cooldown_ms: default_compact_cooldown_ms(),
            compact_force_ratio: default_compact_force(),
            trim_heap: false,
            cache_ttl_secs: default_cache_ttl(),
            list_default_limit: default_list_default_limit(),
            list_max_limit: default_list_max_limit(),
            list_max_collect: default_list_max_collect(),
            change_default_limit: default_change_default_limit(),
            change_max_limit: default_change_max_limit(),
            history_flush_silence_ms: default_hist_silence_ms(),
            history_flush_max_delay_ms: default_hist_max_delay_ms(),
            history_max_pending: default_hist_max_pending(),
            history_tick_ms: default_hist_tick_ms(),
            history_sqlite_busy_timeout_ms: default_history_busy_timeout_ms(),
            history_default_limit: default_history_default_limit(),
            history_max_limit: default_history_max_limit(),
            http_max_body_bytes: default_http_max_body(),
            token_ttl_secs: default_token_ttl(),
        }
    }
}

impl Config {
    pub fn load(path: &str) -> Result<Self, String> {
        let text = std::fs::read_to_string(path).map_err(|e| format!("读配置 {path} 失败: {e}"))?;
        serde_yaml::from_str(&text).map_err(|e| format!("解析配置 {path} 失败: {e}"))
    }
}

pub struct App {
    pub cfg: Config,
    pub svc: Arc<Service>,
}

/// 读 `/proc/mounts`，返回所有挂载点（解码 `\040` 空格转义）。
fn mounted_points() -> std::collections::HashSet<String> {
    let mut set = std::collections::HashSet::new();
    let Ok(text) = std::fs::read_to_string("/proc/mounts") else {
        return set;
    };
    for line in text.lines() {
        let mut it = line.split_whitespace();
        let _dev = it.next();
        if let Some(mp) = it.next() {
            set.insert(mp.replace("\\040", " "));
        }
    }
    set
}

/// 根目录对应的盘是否已挂上（对齐 Go `main/file_watcher.go:41` 的 `isMountReady`）：
/// 从 path 向上找最近的挂载点，退到 `/` 才算命中 → 说明这块盘根本没挂。
/// 用于 systemd automount 场景：目录存在但内容不可见，此时索引它就是索引空目录。
pub fn is_mount_ready(path: &str) -> bool {
    let mounted = mounted_points();
    let mut cur = clean(path);
    loop {
        if mounted.contains(&cur) {
            return cur != "/";
        }
        if cur == "/" || cur == "." || cur.is_empty() {
            return false;
        }
        match cur.rfind('/') {
            Some(0) => cur = "/".to_string(),
            Some(i) => cur.truncate(i),
            None => return false,
        }
    }
}

/// 统一的路径清理（去掉重复 `/`、末尾 `/`，相对路径转绝对）。
fn clean(p: &str) -> String {
    tree::clean_path(p)
}

/// 挂载状态巡检（常驻，覆盖**所有**根，对齐 Go 的 `main/file_watcher.go:340-404`）。
///
/// 每轮对每个根采两样东西：`is_mount_ready`（挂没挂上）和 `probe_root`（盘的身份）。
/// 状态翻转后按三条分支处理：
/// 1. 挂回来且**同一块盘** → 只重挂 watch，不读盘（卸载时内核摘掉了所有 wd，
///    重挂不会自动恢复；索引内存里的目录还在，按索引重挂即可）；
/// 2. 挂回来但身份不符 / 无历史记录 → `purge_root` 清掉这个根的节点再重扫
///    （宁可多扫一次，也不能让索引描述另一块盘上并不存在的文件）；
/// 3. 掉了 → 只打日志、冻结索引（不清节点，等挂回来）。
fn spawn_mount_sampler(
    svc: Arc<Service>,
    roots: Vec<String>,
    root_cfg_path: PathBuf,
    interval: Duration,
) {
    if roots.is_empty() {
        return;
    }
    std::thread::Builder::new()
        .name("sfsd-mount".into())
        .spawn(move || {
            loop {
                std::thread::sleep(interval);
                for root in &roots {
                    let ok = is_mount_ready(root);
                    let cur = if ok { mount::probe_root(root) } else { None };
                    let (prev, old) = {
                        let mut g = match svc.mount.lock() {
                            Ok(g) => g,
                            Err(p) => p.into_inner(),
                        };
                        g.observe(root, ok, cur.as_ref())
                    };
                    match (ok, prev) {
                        (true, false) => {
                            // 运行中检测到挂载：把配置文件里这个根同步改为 mount，
                            // 下次启动按 mount 判断（未挂载时等待，不再当普通目录扫）。
                            match rootcfg::set_mode(&root_cfg_path, root, rootcfg::RootMode::Mount) {
                                Ok(true) => eprintln!(
                                    "[sfsd] 运行中检测到挂载，已把根路径配置改为 mount：{root}（{}）",
                                    root_cfg_path.display()
                                ),
                                Ok(false) => {}
                                Err(e) => eprintln!(
                                    "[sfsd] 警告：运行中检测到挂载，但更新根路径配置失败（继续按当前状态处理）：{e}"
                                ),
                            }
                            // 索引里有没有这个根的节点，决定「只重挂监听」还是「清空重扫」。
                            // 启动时根没挂上、又没快照时，内存里本来就没有节点，这时只重挂
                            // watch 会得到一个空索引；普通路径首次挂上盘时旧身份已被清掉，
                            // 也会走清空重扫。
                            let has_nodes = !svc.dir_paths_of(root).is_empty();
                            let restored = cur.is_some()
                                && old.dev != 0
                                && mount::same_disk(&old, cur.as_ref().unwrap())
                                && has_nodes;
                            if restored {
                                svc.resync_watches(root);
                                eprintln!("[sfsd] 挂载点恢复，仅重挂监听（未读盘）：{root}");
                            } else {
                                let why = if old.dev == 0 && old.source.is_empty() {
                                    "无历史记录"
                                } else {
                                    "换盘"
                                };
                                let st = svc.adopt_root(root);
                                svc.resync_watches(root);
                                eprintln!(
                                    "[sfsd] 挂载点恢复但身份不符（{why}），清空重扫：{root}（清理 {} 节点、重扫 {} 目录、{:.2}s）",
                                    st.removed,
                                    st.added,
                                    st.elapsed_ms / 1000.0
                                );
                            }
                        }
                        (true, true) => {
                            let Some(cur) = cur else { continue };
                            if old.dev == 0 || mount::same_disk(&old, &cur) {
                                continue;
                            }
                            let st = svc.adopt_root(root);
                            svc.resync_watches(root);
                            eprintln!(
                                "[sfsd] 设备身份变化（换盘），清空重扫：{root}（清理 {} 节点、重扫 {} 目录、{:.2}s）",
                                st.removed,
                                st.added,
                                st.elapsed_ms / 1000.0
                            );
                        }
                        (false, true) => {
                            // 挂载盘消失：冻结索引，保留节点等挂回来，不能把底层普通
                            // 目录扫进来顶掉已经挂载过的盘。挂回同一块盘只重挂监听，
                            // 换盘才会清空重扫（在 true,false / true,true 分支处理）。
                            eprintln!("[sfsd] 挂载点消失，索引冻结（不清节点，等恢复）：{root}");
                        }
                        (false, false) => {}
                    }
                }
            }
        })
        .ok();
}


/// 起服务：建索引 → 监听 → 固定数量工作线程。
pub fn serve(cfg: Config) -> std::io::Result<()> {
    let t0 = std::time::Instant::now();

    // 每个监控根的类型来自 root-types.yaml（rootConfigPath 可改位置）：首次启动
    // 自动为每个 root 生成一条记录，按当前是否挂载识别成 mount / normal；之后可
    // 手动修改，重启生效。mount 模式未挂载时保持原行为暂不索引；normal 模式直接索引。
    let root_cfg_path: PathBuf = {
        let p = cfg.root_config_path.trim();
        if p.is_empty() {
            PathBuf::from(rootcfg::DEFAULT_FILE_NAME)
        } else {
            PathBuf::from(p)
        }
    };
    let ensured = rootcfg::ensure(&root_cfg_path, &cfg.roots)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    if ensured.created {
        eprintln!(
            "[sfsd] 首次启动：已生成根路径配置文件 {}（每个监控路径一条记录）",
            root_cfg_path.display()
        );
    }
    if let Some(e) = &ensured.write_error {
        eprintln!(
            "[sfsd] 警告：写根路径配置文件 {} 失败（本次按识别结果继续）：{e}",
            root_cfg_path.display()
        );
    }
    if !ensured.created && ensured.write_error.is_none() {
        for (r, m) in &ensured.added {
            eprintln!(
                "[sfsd] 根路径类型配置缺少新根，已追加：{r} -> {}（{}）",
                m.as_str(),
                root_cfg_path.display()
            );
        }
    }
    let modes = ensured.modes;
    let mode_list: Vec<String> = cfg
        .roots
        .iter()
        .map(|r| format!("{r}={}", modes.get(r).as_str()))
        .collect();
    eprintln!(
        "[sfsd] 根路径模式（{}）：{}",
        root_cfg_path.display(),
        mode_list.join(", ")
    );
    let (ready_roots, pending_roots) = rootcfg::partition(&cfg.roots, &modes, is_mount_ready);

    // 生效的可调项打一行，免得「写了配置但被静默忽略」（配置项多、默认值都在代码里）。
    eprintln!(
        "[sfsd] 生效参数：walFlushIntervalMs={} walBufBytes={} walSync={} walMaxBytes={} \
         compactCheckMs={} compactIdleMs={} compactCooldownMs={} compactForceRatio={} trimHeap={} \
         cacheTtlSecs={} history(flushSilence={}ms maxDelay={}ms maxPending={} tick={}ms busyTimeout={}ms defaultLimit={} maxLimit={}) \
         httpMaxBodyBytes={} tokenTtlSecs={} ngramCompactMin={} walkBatch={} checkpointPollMs={} \
         list(defaultLimit={} maxLimit={} maxCollect={}) change(defaultLimit={} maxLimit={}) \
         watch(debounceMs={} readBufBytes={} upsertBatch={} movedPairMs={} pollMs={} modify={} attrib={} mountCheckSecs={})",
        cfg.wal_flush_interval_ms,
        cfg.wal_buf_bytes,
        cfg.wal_sync,
        cfg.wal_max_bytes,
        cfg.compact_check_ms,
        cfg.compact_idle_ms,
        cfg.compact_cooldown_ms,
        cfg.compact_force_ratio,
        cfg.trim_heap,
        cfg.cache_ttl_secs,
        cfg.history_flush_silence_ms,
        cfg.history_flush_max_delay_ms,
        cfg.history_max_pending,
        cfg.history_tick_ms,
        cfg.history_sqlite_busy_timeout_ms,
        cfg.history_default_limit,
        cfg.history_max_limit,
        cfg.http_max_body_bytes,
        cfg.token_ttl_secs,
        cfg.ngram_compact_min,
        cfg.walk_batch,
        cfg.checkpoint_poll_ms,
        cfg.list_default_limit,
        cfg.list_max_limit,
        cfg.list_max_collect,
        cfg.change_default_limit,
        cfg.change_max_limit,
        cfg.watch_debounce_ms,
        cfg.watch_read_buf_bytes,
        cfg.watch_upsert_batch,
        cfg.watch_moved_pair_ms,
        cfg.watch_poll_ms,
        cfg.watch_modify,
        cfg.watch_attrib,
        cfg.mount_check_interval
    );

    let snapshot: Option<PathBuf> = {
        let p = cfg.snapshot_path.trim();
        if p.is_empty() {
            None
        } else {
            Some(PathBuf::from(p))
        }
    };
    let wal: Option<PathBuf> = {
        let p = cfg.wal_path.trim();
        if p.is_empty() {
            None
        } else {
            Some(PathBuf::from(p))
        }
    };
    // 人工重扫（唯一的全盘重扫入口）：删掉快照与增量段，本次启动就是冷启动扫盘。
    // 程序自己从不走这条路——事件丢失只落标记，由人决定什么时候付这次代价。
    if cfg.rescan {
        if let Some(p) = snapshot.as_deref() {
            let mut freed: u64 = 0;
            if let Ok(m) = std::fs::metadata(p) {
                freed += m.len();
            }
            let _ = std::fs::remove_file(p);
            for d in crate::persist::delta::paths(p) {
                if let Ok(m) = std::fs::metadata(&d) {
                    freed += m.len();
                }
                let _ = std::fs::remove_file(&d);
            }
            let _ = std::fs::remove_file(p.with_extension("needs-rescan"));
            eprintln!(
                "[sfsd] --rescan：已删除快照与增量段（{:.1}MB），本次全量扫盘",
                freed as f64 / 1048576.0
            );
        } else {
            eprintln!("[sfsd] --rescan：未配置 snapshotPath，冷启动本来就会全量扫盘");
        }
    }
    let applied_path = snapshot
        .as_ref()
        .map(|p| p.with_file_name("rootmode.applied.json"));
    // 用户改了 root-types.yaml 的某条类型：快照还是按旧类型扫出来的，重启后
    // 只把这个根清空重扫（先确认本次真的会加载快照；冷启动首次扫盘不需要重扫）。
    let applied_modes = if !cfg.rescan
        && snapshot.as_ref().map(|p| p.exists()).unwrap_or(false)
    {
        applied_path.as_deref().and_then(rootcfg::load_applied)
    } else {
        None
    };
    let mode_changed = |r: &String| {
        applied_modes
            .as_ref()
            .and_then(|prev| prev.roots.get(r))
            .map(|old| *old != modes.get(r.as_str()))
            .unwrap_or(false)
    };
    let changed_roots: Vec<String> = ready_roots
        .iter()
        .filter(|r| mode_changed(r))
        .cloned()
        .collect();
    // 待挂载的根如果这次也改了模式（normal -> mount），快照里的旧节点是按普通目录
    // 扫出来的，不能当作这块盘的快照保留；打开后清空，挂上时走一次重扫。
    let pending_changed_roots: Vec<String> = pending_roots
        .iter()
        .filter(|r| mode_changed(r))
        .cloned()
        .collect();
    let persist = index::Persist {
        snapshot: snapshot.clone(),
        wal: wal.clone(),
        interval: Duration::from_secs(cfg.snapshot_interval.max(1)),
        wal_max: cfg.wal_max_bytes,
        wal_buf: cfg.wal_buf_bytes.max(1),
        delta_ratio: cfg.delta_merge_ratio,
        delta_max: cfg.max_delta_files,
        ngram_compact_min: cfg.ngram_compact_min,
        wal_ns: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
        wal_count: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
        wal_max_ns: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
    };
    let mut svc = Service::open(
        &cfg.roots,
        &ready_roots,
        &cfg.exclude_suffix,
        Duration::from_secs(cfg.cache_ttl_secs), // 对齐 Go 的 CacheTTL（默认 5min，0 = 不缓存）
        &persist,
    )?;
    svc.strict = cfg.strict_keywords;
    svc.retention_days = cfg.history_retention_days;
    svc.compact_ratio = cfg.compact_dead_ratio;
    svc.compact_check_ms = cfg.compact_check_ms.max(1);
    svc.compact_idle_ms = cfg.compact_idle_ms;
    svc.compact_cooldown_ms = cfg.compact_cooldown_ms;
    svc.compact_force = cfg.compact_force_ratio;
    svc.trim_heap = cfg.trim_heap;
    svc.walk_batch = cfg.walk_batch.max(1);
    svc.list_limits = tree::ListLimits {
        default_limit: cfg.list_default_limit.max(1),
        max_limit: cfg.list_max_limit.max(1),
        max_collect: cfg.list_max_collect.max(1),
    };
    svc.change_limits = tree::ChangeLimits {
        default_limit: cfg.change_default_limit.max(1),
        max_limit: cfg.change_max_limit.max(1),
    };
    let svc = Arc::new(svc);

    for r in &pending_roots {
        if pending_changed_roots.iter().any(|x| x == r) {
            let removed = svc.purge_root(r);
            eprintln!(
                "[sfsd] 根路径类型配置已变更且当前未挂载：已清空旧快照节点（{} 个），等挂上后重扫：{r}",
                removed
            );
            continue;
        }
        let dirs = svc.dir_paths_of(r).len();
        if dirs > 0 {
            eprintln!(
                "[sfsd] 挂载盘模式暂未挂载：沿用快照节点（{dirs} 个目录，暂不监听；挂上后同盘只重挂、换盘重扫）：{r}"
            );
        } else {
            eprintln!("[sfsd] 根目录配置为挂载盘模式但未挂载，暂不索引（等挂上后自动接上）：{r}");
        }
    }
    if ready_roots.is_empty() {
        if svc.node_count() > 0 {
            eprintln!("[sfsd] 没有已挂载的根目录：先按快照提供服务，挂载盘模式的盘挂上后自动接上");
        } else {
            eprintln!("[sfsd] 没有可索引的根目录：先起服务、空索引，挂载盘模式的盘挂上后自动接上");
        }
    }

    for r in &changed_roots {
        let st = svc.adopt_root(r);
        svc.resync_watches(r);
        eprintln!(
            "[sfsd] 根路径类型配置已变更，按新模式清空重扫：{r}（清理 {} 节点、重扫 {} 目录、{:.2}s）",
            st.removed,
            st.added,
            st.elapsed_ms / 1000.0
        );
    }
    if let Some(p) = applied_path.as_deref() {
        if let Err(e) = rootcfg::save_applied(p, &modes) {
            eprintln!("[sfsd] 写根路径类型运行状态失败（不影响服务）：{e}");
        }
    }

    // 落盘调度：对齐 Go 的 `StartPersistenceTask`（`main/file_task.go:33-72`）。
    //   ① 每天 `checkpointAt`（默认 03:00）到点：清过期删除历史 → 看 WAL 大小，
    //      没超 `walMaxBytes` 就什么都不写（Go 的 `CheckAndCheckpoint`，
    //      `main/file_save.go:17-42`）；
    //   ② 收到 SIGINT/SIGTERM：先落盘再退（Go 的 `CheckpointNow("收到退出信号")`）；
    //   ③ 保底：每个 `checkpointPollMs`（默认 5 秒）巡检一次，WAL 超限当轮就落。
    //      Go 只在每日那次查 WAL 大小，这里多一层，兜住「一天写到几个 GB」的极端。
    if let Some(p) = snapshot.clone() {
        install_exit_signals();
        let weak = Arc::downgrade(&svc);
        let wal_max = cfg.wal_max_bytes;
        let secs = cfg.snapshot_interval;
        let has_wal = wal.is_some();
        let at = cfg.checkpoint_at.trim().to_string();
        let retention = cfg.history_retention_days;
        let poll_ms = cfg.checkpoint_poll_ms.max(1);
        let spawned = std::thread::Builder::new()
            .name("checkpoint".to_string())
            .spawn(move || {
                let mut last = std::time::Instant::now();
                let (hh, mm) = parse_hhmm(&at).unwrap_or((3, 0));
                let mut next_daily =
                    std::time::Instant::now() + Duration::from_secs(secs_until_daily(hh, mm));
                loop {
                    std::thread::sleep(Duration::from_millis(poll_ms));
                    // ② 退出信号
                    if exit_requested() {
                        if let Some(s) = weak.upgrade() {
                            let roots = s.roots_snapshot();
                            do_checkpoint(&s, &roots, &p, "退出信号");
                        }
                        eprintln!("[sfsd] 收到退出信号，已落盘，退出");
                        std::process::exit(0);
                    }
                    let s = match weak.upgrade() {
                        Some(s) => s,
                        None => return,
                    };

                    // ① 每天到点（用绝对时刻比较，巡检周期改了也不会错点或重复触发）
                    let now = std::time::Instant::now();
                    if now >= next_daily {
                        daily_tick(&s, &p, wal_max, has_wal, retention);
                        let now = std::time::Instant::now();
                        next_daily = now + Duration::from_secs(secs_until_daily(hh, mm));
                        last = now;
                        continue;
                    }

                    // ③ WAL 超限 / 可选定时
                    let wal_full = wal_max > 0 && s.wal_bytes() > wal_max;
                    let due = secs > 0 && last.elapsed() >= Duration::from_secs(secs);
                    if !due && !wal_full {
                        continue;
                    }
                    let reason = if wal_full { "WAL 超限" } else { "定时" };
                    let roots = s.roots_snapshot();
                    do_checkpoint(&s, &roots, &p, reason);
                    last = std::time::Instant::now();
                }
            });
        if spawned.is_err() {
            eprintln!("[sfsd] checkpoint 线程启动失败，快照只在启动时写一次");
        }
    }

    // 墓碑回收线程：**不挂在删除路径上**。每 `compactCheckMs` 醒一次，只有
    // 「墓碑超阈值 + 写空窗（compactIdleMs 内没人写）+ 冷却过期（compactCooldownMs）」
    // 三条同时满足才动手；墓碑涨到存活的 `compactForceRatio` 以上时不等空窗——持续
    // churn 的目录永远等不到空窗，不兜底就是内存只涨不落。回收只重排内存，不重扫盘。
    {
        let check_ms = svc.compact_check_ms;
        let weak = Arc::downgrade(&svc);
        let spawned = std::thread::Builder::new()
            .name("compact".to_string())
            .spawn(move || loop {
                std::thread::sleep(Duration::from_millis(check_ms));
                let s = match weak.upgrade() {
                    Some(s) => s,
                    None => return,
                };
                if let Some((before, after)) = s.recycle_tombstones() {
                    eprintln!(
                        "[sfsd] 墓碑回收：{} → {} 个节点（释放 {} 个槽位）",
                        before,
                        after,
                        before - after
                    );
                }
            });
        if spawned.is_err() {
            eprintln!("[sfsd] 墓碑回收线程启动失败，墓碑只在进程重启时回收");
        }
    }

    // 没有「溢出后自动重建」的线程了：硬规定是全盘重扫只能由人触发。
    // `.needs-rescan` 只提醒，普通重启仍按快照加载；只有 `--rescan` 才重扫。
    if let Some(p) = snapshot.as_deref() {
        let marker = p.with_extension("needs-rescan");
        if marker.exists() {
            eprintln!(
                "[sfsd] 注意：上次运行发生过事件丢失（{}），本次仍按快照加载，**没有**重扫（标记保留）。",
                marker.display()
            );
            eprintln!("[sfsd] 要与磁盘完全一致请人工执行一次：sfsd --rescan -c <配置>（删除快照后全量扫盘）");
        }
    }

    // 删除历史：只有 historyEnabled=true 且 historyPath 非空才开（与 Go 一致）
    if cfg.history_enabled && !cfg.history_path.trim().is_empty() {
        let weak = Arc::downgrade(&svc);
        let lookup: history::ParentLookup =
            Arc::new(move |p: &str| weak.upgrade().map(|s| s.has_path(p)).unwrap_or(false));
        let timing = history::Timing {
            silence: Duration::from_millis(cfg.history_flush_silence_ms),
            max_delay: Duration::from_millis(cfg.history_flush_max_delay_ms),
            max_pending: cfg.history_max_pending,
            tick: Duration::from_millis(cfg.history_tick_ms.max(1)),
            busy_timeout: Duration::from_millis(cfg.history_sqlite_busy_timeout_ms.max(1)),
            default_limit: cfg.history_default_limit.max(1),
            max_limit: cfg.history_max_limit.max(1),
        };
        match history::History::open_with(&cfg.history_path, ready_roots.clone(), lookup, timing) {
            Ok(Some(h)) => {
                svc.attach_history(Arc::clone(&h));
                eprintln!("[sfsd] 删除历史已启用：{}", cfg.history_path);
                // 过期清理不再单独起线程：并进每日 `checkpointAt` 那次（Go 的
                // `StartPersistenceTask` 也是「到点先 cleanupHistory 再 checkpoint」）。
            }
            Ok(None) => {}
            Err(e) => eprintln!("[sfsd] 删除历史初始化失败（该功能关闭）：{e}"),
        }
    }
    eprintln!(
        "[sfsd] 索引就绪：{} 节点、{} 个根目录、耗时 {:.2}s、约 {}MB",
        svc.node_count(),
        svc.roots_snapshot().len(),
        t0.elapsed().as_secs_f64(),
        svc.mem_mb()
    );

    let listener = TcpListener::bind(&cfg.listen)?;
    eprintln!("[sfsd] 监听 {}", cfg.listen);
    // 静态目录找不到时不会报错、只会 404（Go 用 embed.FS 编译进去，没这个问题），
    // 所以启动时显式提示一次，省得前端排查「为什么页面空白」。
    if !Path::new(&cfg.static_dir).join("index.html").is_file() {
        eprintln!(
            "[sfsd] 警告：静态目录 {} 里没有 index.html，/ 与 /static/* 会 404；请改 yaml 的 static_dir",
            cfg.static_dir
        );
    }

    // 挂载身份表：身份落盘在快照旁边（`rootdev.json`），重启后才能判断
    // 「挂回来的是不是同一块盘」。启动时先采一遍所有根，把初始状态记下来。
    {
        let file = snapshot
            .as_ref()
            .map(|p| p.with_file_name("rootdev.json"));
        let mut g = match svc.mount.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        *g = mount::MountTracker::new(file);
        for r in &cfg.roots {
            let ok = is_mount_ready(r);
            let id = if ok { mount::probe_root(r) } else { None };
            g.observe(r, ok, id.as_ref());
            if (modes.get(r) == rootcfg::RootMode::Normal && !ok)
                || pending_changed_roots.iter().any(|x| x == r)
            {
                // 普通路径当前没挂载，索引的是底层目录；清掉旧盘身份，将来第一次
                // 挂上盘不能按「同一块盘恢复」只重挂监听，必须清空重扫。
                // 待挂载根这次改了模式：旧快照已清空但根锚点仍在，同样不能算恢复。
                g.forget_id(r);
            }
        }
    }
    let all_roots: Vec<String> = cfg.roots.clone();
    let mount_interval = Duration::from_secs(cfg.mount_check_interval.max(1));

    if cfg.watch {
        let opts = watch::WatchOptions {
            mask: watch::watch_mask(cfg.watch_attrib, cfg.watch_modify),
            read_buf_bytes: cfg.watch_read_buf_bytes.max(1024),
            upsert_batch: cfg.watch_upsert_batch.max(1),
            moved_pair_timeout: Duration::from_millis(cfg.watch_moved_pair_ms.max(1)),
            poll_interval: Duration::from_millis(cfg.watch_poll_ms.max(1)),
        };
        // 启动时只监听已挂载的根：未挂载的 mount 根即使有快照节点，也不能去监听
        // 挂载点底下的普通目录；挂上后的重挂/重扫由巡检线程经 resync_watches 触发。
        if let Err(e) = watch::spawn_for(Arc::clone(&svc), opts, Some(ready_roots.clone())) {
            eprintln!("[sfsd] inotify 启动失败（改为只读索引，不做增量）：{e}");
        }
    }
    // 巡检不依赖监听：盘挂上时至少能把索引接起来（重挂 watch 只在监听线程里做）
    spawn_mount_sampler(
        Arc::clone(&svc),
        all_roots,
        root_cfg_path.clone(),
        mount_interval,
    );

    // WAL 定时落盘：对齐 Go 的 100ms ticker + `Sync`（`main/file_save.go:735-766`）。
    // 光靠「事件批结尾 flush」有个洞：一批事件落完盘之后再无事件，靠攒满缓冲等不到；
    // `watch: false` 或纯 HTTP 写的场景更是完全没有批边界。有了它，掉电最多丢一个 tick。
    // `walFlushIntervalMs: 0` 关掉它。
    if cfg.wal_flush_interval_ms > 0 {
        let tick_ms = cfg.wal_flush_interval_ms;
        let sync = cfg.wal_sync;
        let weak = Arc::downgrade(&svc);
        let spawned = std::thread::Builder::new()
            .name("wal-tick".to_string())
            .spawn(move || loop {
                std::thread::sleep(Duration::from_millis(tick_ms));
                let s = match weak.upgrade() {
                    Some(s) => s,
                    None => return,
                };
                // 先无锁看一眼：缓冲空就什么都不做，别每个 tick 去抢一次写锁
                if s.wal_pending() {
                    if sync {
                        s.flush_wal_sync();
                    } else {
                        s.flush_wal();
                    }
                }
            });
        if spawned.is_err() {
            eprintln!("[sfsd] WAL 定时线程启动失败，崩溃最多丢最后一批 32KB");
        }
    }

    let app = Arc::new(App { cfg, svc });
    let (tx, rx) = mpsc::channel::<(TcpStream, std::time::Instant)>();
    let rx = Arc::new(std::sync::Mutex::new(rx));
    for _ in 0..app.cfg.threads.max(1) {
        let app = Arc::clone(&app);
        let rx = Arc::clone(&rx);
        thread::spawn(move || loop {
            let stream = {
                let guard = match rx.lock() {
                    Ok(g) => g,
                    Err(p) => p.into_inner(),
                };
                match guard.recv() {
                    Ok(s) => s,
                    Err(_) => return,
                }
            };
            if let Err(e) = handle_conn(&app, stream.0, stream.1) {
                log::warn(&format!("连接结束: {e}"));
            }
        });
    }

    for stream in listener.incoming() {
        match stream {
            Ok(s) => {
                let _ = s.set_nodelay(true);
                if send(&tx, (s, std::time::Instant::now())).is_err() {
                    break;
                }
            }
            Err(e) => log::warn(&format!("accept 失败: {e}")),
        }
    }
    Ok(())
}

fn send(
    tx: &Sender<(TcpStream, std::time::Instant)>,
    s: (TcpStream, std::time::Instant),
) -> Result<(), mpsc::SendError<(TcpStream, std::time::Instant)>> {
    tx.send(s)
}

/// SIGINT/SIGTERM 只置一个原子标志，真正的落盘在调度线程里做
/// （信号处理函数里不能加锁、不能分配内存）。
static EXIT_REQ: AtomicBool = AtomicBool::new(false);

extern "C" fn on_exit_signal(_sig: libc::c_int) {
    EXIT_REQ.store(true, Ordering::SeqCst);
}

fn install_exit_signals() {
    unsafe {
        libc::signal(libc::SIGTERM, on_exit_signal as *const () as libc::sighandler_t);
        libc::signal(libc::SIGINT, on_exit_signal as *const () as libc::sighandler_t);
    }
}

fn exit_requested() -> bool {
    EXIT_REQ.load(Ordering::SeqCst)
}

/// 把 `"03:00"` / `"3:0"` 解成 (时, 分)；解析失败返回 None（调用方退回 03:00）。
fn parse_hhmm(s: &str) -> Option<(i64, i64)> {
    let (a, b) = s.split_once(':')?;
    let hh: i64 = a.trim().parse().ok()?;
    let mm: i64 = b.trim().parse().ok()?;
    if (0..24).contains(&hh) && (0..60).contains(&mm) {
        Some((hh, mm))
    } else {
        None
    }
}

/// 距下一个本地 `hh:mm` 还有多少秒。时区沿用 `history::format_unix_text`
/// （它按本地时区出文本），和删除历史的日期折算同一个来源。
fn secs_until_daily(hh: i64, mm: i64) -> u64 {
    let text = history::format_unix_text(history::now_secs());
    let part = |from: usize| -> i64 {
        text.get(from..from + 2)
            .and_then(|s| s.parse().ok())
            .unwrap_or(0)
    };
    let (cur_h, cur_m, cur_s) = (part(11), part(14), part(17));
    let now = cur_h * 3600 + cur_m * 60 + cur_s;
    let target = hh * 3600 + mm * 60;
    if target > now {
        (target - now) as u64
    } else {
        (86_400 - now + target) as u64
    }
}

/// 每日到点那一趟，对齐 Go `StartPersistenceTask` 的三步：
/// `Store.Compact()`（本实现没有字节池压缩，跳过）→ `cleanupHistory()` →
/// `CheckAndCheckpoint()`（WAL 没超阈值就整趟不写盘）。
fn daily_tick(s: &Service, base: &Path, wal_max: u64, has_wal: bool, retention: i64) {
    if let Some(h) = s.history() {
        let n = h.cleanup(retention);
        if n > 0 {
            eprintln!("[sfsd] 已清理 {n} 条超过 {retention} 天的删除历史");
        }
    }
    if has_wal && wal_max > 0 {
        let wal = s.wal_bytes();
        if wal < wal_max {
            eprintln!(
                "[sfsd] 每日落盘检查：WAL {:.1}KB < 阈值 {:.1}MB，无需 checkpoint",
                wal as f64 / 1024.0,
                wal_max as f64 / 1048576.0
            );
            return;
        }
    }
    let roots = s.roots_snapshot();
    do_checkpoint(s, &roots, base, "每日定时");
}

fn do_checkpoint(s: &Service, roots: &[String], base: &Path, reason: &str) {
    match s.checkpoint(roots, base) {
        Ok(index::Checkpoint::Full(n)) => eprintln!(
            "[sfsd] checkpoint（{reason}）：重写基线 {:.1}MB（增量链到量，旧增量已清）",
            n as f64 / 1048576.0
        ),
        Ok(index::Checkpoint::Delta { seq, bytes }) => eprintln!(
            "[sfsd] checkpoint（{reason}）：增量段 index.db.{seq}.delta 封存 {:.1}KB",
            bytes as f64 / 1024.0
        ),
        Ok(index::Checkpoint::Skipped) => {}
        Err(e) => eprintln!("[sfsd] checkpoint（{reason}）失败: {e}"),
    }
}

fn handle_conn(app: &App, stream: TcpStream, t_accept: std::time::Instant) -> std::io::Result<()> {
    let mut w = stream.try_clone()?;
    let mut reader = BufReader::new(stream);
    // 这条连接第一次拿到线程之前的等待（accept → 线程池取到）也要记，否则「等线程」
    // 的排队时间会算到客户端头上，看不出是服务端排队。
    let mut queued = Some(t_accept);
    loop {
        let req = match http::read_request(&mut reader, app.cfg.http_max_body_bytes) {
            Ok(Some(r)) => r,
            Ok(None) => return Ok(()),
            Err(e) => {
                log::access("-", "-", 0.0, None, Some(&format!("读请求失败: {e}")));
                return Ok(());
            }
        };
        let keep = req.wants_keep_alive();
        let t_handle = std::time::Instant::now();
        log::reset();
        let res = route(app, &req, &mut w, keep);
        let elapsed_ms = t_handle.elapsed().as_secs_f64() * 1000.0;
        let err_text = res.as_ref().err().map(|e| format!("连接异常: {e}"));
        log::access(
            &req.method,
            &req.path,
            elapsed_ms,
            log::take_response(),
            err_text.as_deref(),
        );
        let queue = queued.take().map(|t| t.elapsed()).unwrap_or_default();
        app.svc.note_http(queue, t_handle.elapsed());
        if res.is_err() {
            return Ok(());
        }
        if !keep {
            return Ok(());
        }
    }
}

fn route(app: &App, req: &http::Request, w: &mut TcpStream, keep: bool) -> std::io::Result<()> {
    let path = req.path.as_str();
    let method = req.method.as_str();

    // 1) login：免 token
    if method == "POST" && path == "/filess/login" {
        let body = match req.json() {
            Some(v) => v,
            None => {
                return http::write_response(w, 400, "application/json",
                    api::bad_request("invalid json").to_string().as_bytes(), keep)
            }
        };
        let out = api::login(
            &body,
            &app.cfg.account,
            &app.cfg.password,
            app.cfg.jwt_secret.as_bytes(),
            app.cfg.token_ttl_secs,
        );
        return write_json(w, &out, keep);
    }

    // 2) search：要 token
    if method == "POST" && path == "/filess/search" {
        if !authorized(app, req) {
            return http::write_unauthorized(w, keep);
        }
        let body = match req.json() {
            Some(v) => v,
            None => {
                return http::write_response(w, 400, "application/json",
                    api::bad_request("invalid json").to_string().as_bytes(), keep)
            }
        };
        let out = api::search(&app.svc, &body);
        return write_json(w, &out, keep);
    }

    // 2.5) 运维指标：GET /filess/stats（索引规模 / 缓存规模 / WAL 落盘耗时）
    if method == "GET" && path == "/filess/stats" {
        if !authorized(app, req) {
            return http::write_unauthorized(w, keep);
        }
        return write_json(w, &api::stats(&app.svc), keep);
    }

    // 3) 目录查询：list / digest / changed（阶段 2）
    for (route_path, handler) in [
        ("/filess/list", api::list as fn(&Service, &Value) -> Result<Value, tree::QueryError>),
        ("/filess/digest", api::digest),
        ("/filess/changed", api::changed),
    ] {
        if method == "POST" && path == route_path {
            if !authorized(app, req) {
                return http::write_unauthorized(w, keep);
            }
            let body = match req.json() {
                Some(v) => v,
                None => return write_bad_request(w, keep),
            };
            return match handler(&app.svc, &body) {
                Ok(v) => write_json(w, &v, keep),
                Err(e) => write_json_status(w, e.status, &api::envelope(e.status as i64, &e.msg, None), keep),
            };
        }
    }

    // 4) 写路径（阶段 3）：create / delete / deleteInvalid / history
    if method == "POST"
        && matches!(
            path,
            "/filess/create" | "/filess/delete" | "/filess/deleteInvalid" | "/filess/history"
        )
    {
        if !authorized(app, req) {
            return http::write_unauthorized(w, keep);
        }
        let body = match req.json() {
            Some(v) => v,
            None => return write_bad_request(w, keep),
        };
        match path {
            "/filess/history" => {
                return match api_write::history_query(&app.svc, &body) {
                    Ok(v) => write_json(w, &v, keep),
                    Err(e) => write_json_status(
                        w,
                        e.status,
                        &api::envelope(e.status as i64, &e.msg, None),
                        keep,
                    ),
                }
            }
            _ => {
                let (status, v) = match path {
                    "/filess/create" => api_write::create(&app.svc, &body),
                    "/filess/delete" => api_write::delete(&app.svc, &body),
                    _ => api_write::delete_invalid(&app.svc, &body),
                };
                return write_json_status(w, status, &v, keep);
            }
        }
    }

    // 5) 导出无效名字：附件下载
    if method == "POST" && path == "/filess/exportInvalid" {
        if !authorized(app, req) {
            return http::write_unauthorized(w, keep);
        }
        let (filename, bytes) = api_write::export_invalid(&app.svc);
        log::note_http(200, b"");
        return api_write::write_attachment(w, &filename, &bytes);
    }

    // 6) openUrl：原样回 `skip` 配置
    if method == "GET" && path == "/filess/openUrl" {
        if !authorized(app, req) {
            return http::write_unauthorized(w, keep);
        }
        let skip = serde_json::to_value(&app.cfg.skip).unwrap_or(Value::Null);
        return write_json(w, &api::envelope(200, "", Some(skip)), keep);
    }

    // 7) 静态文件
    if method == "GET" && path.starts_with("/static/") {
        return serve_static(app, &path["/static/".len()..], w, keep);
    }

    // 5) 首页：Go 返回 `static/index-go.html`（`main/main.go:509`）
    if method == "GET" && (path == "/" || path == "/index.html") {
        let dir = Path::new(&app.cfg.static_dir);
        let rel = if dir.join("index-go.html").is_file() {
            "index-go.html"
        } else {
            "index.html"
        };
        return serve_static(app, rel, w, keep);
    }

    // 5) 其他路由统一 404，Go 的形状是 `{"message":"Page not found"}`（`main/main.go:521`）
    let body = r#"{"message":"Page not found"}"#;
    http::write_response(w, 404, "application/json; charset=utf-8", body.as_bytes(), keep)
}

fn authorized(app: &App, req: &http::Request) -> bool {
    match req.header("token") {
        Some(t) => auth::verify(t, app.cfg.jwt_secret.as_bytes()).is_ok(),
        None => false,
    }
}

fn write_json(w: &mut TcpStream, v: &serde_json::Value, keep: bool) -> std::io::Result<()> {
    let body = serde_json::to_vec(v).unwrap_or_else(|_| b"{}".to_vec());
    http::write_response(w, 200, "application/json; charset=utf-8", &body, keep)
}

fn write_json_status(
    w: &mut TcpStream,
    status: u16,
    v: &serde_json::Value,
    keep: bool,
) -> std::io::Result<()> {
    let body = serde_json::to_vec(v).unwrap_or_else(|_| b"{}".to_vec());
    http::write_response(w, status, "application/json; charset=utf-8", &body, keep)
}

fn write_bad_request(w: &mut TcpStream, keep: bool) -> std::io::Result<()> {
    http::write_response(
        w,
        400,
        "application/json",
        api::bad_request("invalid json").to_string().as_bytes(),
        keep,
    )
}

/// 静态文件：拒绝 `..`，只允许配置目录下的普通文件。
fn serve_static(app: &App, rel: &str, w: &mut TcpStream, keep: bool) -> std::io::Result<()> {
    let rel = rel.split('?').next().unwrap_or("");
    let mut p: PathBuf = PathBuf::from(&app.cfg.static_dir);
    for c in Path::new(rel).components() {
        match c {
            Component::Normal(s) => p.push(s),
            _ => {
                return http::write_response(w, 400, "text/plain", b"bad path", keep);
            }
        }
    }
    match std::fs::read(&p) {
        Ok(bytes) => {
            let ct = mime_of(&p);
            http::write_response(w, 200, ct, &bytes, keep)
        }
        Err(_) => http::write_response(w, 404, "text/plain", b"not found", keep),
    }
}

fn mime_of(p: &Path) -> &'static str {
    match p.extension().and_then(|e| e.to_str()) {
        Some("html") => "text/html; charset=utf-8",
        Some("js") => "application/javascript; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("json") => "application/json; charset=utf-8",
        Some("png") => "image/png",
        Some("jpg") | Some("jpeg") => "image/jpeg",
        Some("svg") => "image/svg+xml",
        Some("ico") => "image/x-icon",
        _ => "application/octet-stream",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `checkpointAt` 的两种写法都要能解析，越界要拒绝（退回默认 03:00）。
    #[test]
    fn parse_checkpoint_at() {
        assert_eq!(parse_hhmm("03:00"), Some((3, 0)));
        assert_eq!(parse_hhmm(" 3:0 "), Some((3, 0)));
        assert_eq!(parse_hhmm("23:59"), Some((23, 59)));
        assert_eq!(parse_hhmm("24:00"), None);
        assert_eq!(parse_hhmm("03:60"), None);
        assert_eq!(parse_hhmm("3"), None);
        assert_eq!(parse_hhmm(""), None);
    }

    /// 每日倒计时落在 (0, 86400] 内：到点那一刻算「一整天后」，不会算成 0 秒。
    #[test]
    fn daily_countdown_range() {
        for (h, m) in [(0i64, 0i64), (3, 0), (12, 30), (23, 59)] {
            let s = secs_until_daily(h, m);
            assert!(s > 0 && s <= 86_400, "{h}:{m} -> {s}");
        }
    }
}
