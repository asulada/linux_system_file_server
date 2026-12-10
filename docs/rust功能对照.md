# Rust 版与 Go 版功能对照（2026-12-10）

Go 侧 `main/*.go` 共 8,902 行（不含测试），Rust 侧 `rust/src` 共 6,189 行。本文逐项列出「Go 有什么、Rust 做到哪、差在哪、为什么差」，用来回答「为什么没有完全按 `docs/rust重写设计.md` 实现」。

## 0. 先给结论

**没按文档实现的是三块：持久化（§5）、id 稳定性（§7.3）、以及三个可选/开发期模块。原因不是"做不到"，而是它们互为前提、且从未进入任何阶段的验收项——设计文档写的是目标态，没有"实现状态"列，而阶段验收只覆盖在线索引、接口契约、写路径与历史。**

## 1. 功能点对照

| 功能点 | Go 实现 | 行数 | Rust 实现 | 状态 |
|---|---|---|---|---|
| 全量扫盘建索引 | `main/file_watcher.go` | 1,816 | `rust/src/server/index.rs`（`walk`）、`rust/src/engine.rs` | 已实现 |
| inotify 监听（逐路径） | `main/file_watcher.go` | — | `rust/src/server/watch.rs`（275 行，裸 `libc::inotify`） | 已实现 |
| 挂载点巡检（三分支） | `main/file_watcher.go` `isMountReady`/`sameDisk` | — | `rust/src/server/mount.rs` + `mod.rs` 常驻巡检 + `watch.rs` `IN_UNMOUNT` | 已实现 |
| 内存倒排 + 搜索 | `main/file_index.go` | 765 | `rust/src/ngram.rs`（609）、`rust/src/engine.rs` | 已实现（算法不同，见 §2） |
| CSR 倒排后端 | `main/file_index_csr.go` | 647 | `rust/src/ngram.rs`（同一份实现，无后端切换） | 部分（无 PFor 位宽压缩） |
| SQLite 倒排后端 | `main/ngram_sqlite.go` | 1,152 | 无 | **未做**（主动不搬） |
| 快照落盘/加载 | `main/file_save.go` | 877 | 无 | **未做** |
| WAL 与 checkpoint | `main/file_save.go` | — | 无 | **未做** |
| 增量快照（脏/删集合） | `main/file_delta.go` | 442 | 无 | **未做** |
| 定时持久化任务 | `main/file_task.go` | 87 | 无（只有 `mod.rs:364` 的历史清理） | **未做** |
| 删除历史库 | `main/file_history.go` | 574 | `rust/src/server/history.rs`（637，`rusqlite`） | 已实现 |
| 配置/路由/中间件 | `main/main.go` | 549 | `rust/src/server/mod.rs`（605）、`http.rs`、`auth.rs` | 已实现（自写 HTTP/1.1，无 gin） |
| 列表/摘要/变更查询 | `main/file_tree.go`、`main/file_change.go` | 473、372 | `rust/src/server/tree.rs`（802） | 已实现 |
| 节点模型与全局状态 | `main/file_entity.go` | 217 | `rust/src/node.rs`（153）、`engine.rs` | 已实现（id 语义不同，见 §2） |
| 字符串池 | `main/file_string_store.go` | 210 | `rust/src/pool.rs`（41） | 已实现 |
| 预排序数组 | `main/file_sort.go` | 193 | `rust/src/sortidx.rs`（109） | 已实现（Go 侧该文件无人调用，Rust 侧实际启用） |
| 请求/响应结构 | `main/file_search.go`、`api_util.go` | 123、94 | `rust/src/server/api.rs`（274）、`http.rs` | 已实现 |
| pprof 调试接口 | `main/pprof_debug.go` | 39 | 无 | **未做**（开发期工具） |
| 搜索缓存 | `main/file_index.go` `searchCache` | — | `rust/src/server/cache.rs`（164） | 已实现 |
| 写路径（建/删/删无效/导出/打开） | `main/main.go` 处理器 | — | `rust/src/server/api_write.rs`（241） | 已实现 |
| 墓碑回收（compact） | `main/file_string_store.go` `Compact` | — | `rust/src/engine.rs` `compact()` + `ngram.rs` `remap()` | 已实现（Go 只压字符串池，Rust 连节点/倒排一起回收） |

## 2. 有意的语义差异（不是遗漏）

| 差异 | Go | Rust | 理由 | 影响 |
|---|---|---|---|---|
| 倒排数据结构 | `RoaringBitmap`（v1.9.4）+ CSR/PFor | 稠密 u32 + 有序数组 + `FxMap` delta 层（阈值 4M 条合并） | 位图在 1M 规模下 RSS 撑到 2.15GB，且查询路径 1 亿次迭代 | 查询 8ms / 7206 次每秒；建库 27.6s @1M；不兼容 Go 快照 |
| id 语义 | 持久 id：`u64` + `IsDirMask` 高位标目录（`main/file_entity.go:70`） | `u32` 数组下标 + `is_dir` 位数组 | 下标直接做倒排与排序数组的索引，省一层查表 | **id 跨重启/compact 不稳定**，`invalid` 集合与前端翻页受影响（违反 §7.3） |
| 目录 Size | 预先累计存在节点字段 | 现算（子树求和 / 建树时上卷） | 免去维护累计值 | 语义一致，已对拍 |
| 排序同值时 | `sort.Slice` 不稳定，同值顺序不确定 | 同值按 id 兜底 | 结果可复现 | 对拍时出现过 1 处顺序差异，属可接受 |
| 事件监听 | `fsnotify` | 裸 `libc::inotify` + 自管 `wd ↔ 路径` 表 | 少一层依赖，能自己处理 `IN_Q_OVERFLOW` | 需自行维护 rename cookie 与 watch 补挂 |
| HTTP 栈 | gin | 自写 HTTP/1.1（`http.rs`），固定线程池 + 队列 | 免拉依赖、免反射路由 | 不支持 chunked/HTTP2，仅服务自身前端 |
| 搜索缓存键 | 关键词+排序+分页拼接 | 同（`cache.rs`），带 TTL 与总量上限 | 一致 | 已对拍 |

## 3. 未实现的项与理由

**A. 从未排期（真正的问题）**

- **快照 / WAL / delta（`main/file_save.go` 877 行 + `main/file_delta.go` 442 行）**：Rust 版重启走全量扫盘，202 万文件约 8.8s，1M 节点建库 27.6s（含倒排）。文档 §5 写了完整设计（mmap 零拷贝、crc32c、坏尾截断、delta 链），§7.3 还要求对外 id 用 `stable_id`。
- **为什么没做**：① 快照要存 id，而 Rust 内部 id 是数组下标、跨重启会重排——§7.3 的 `stable_id` 不落地，快照写出来就是错的，两者互为前提；② 格式与 Go 不兼容（§5 明说），迁移需要 `sfs-migrate`，工作量大；③ 阶段验收只要求"能对拍在线接口"，持久化要靠"重启/崩溃"验证，脚本成本高，自然被一直推后。
- **影响**：重启不可用窗口 = 全量扫盘时间；`invalid` 集合、前端分页在重启或 `compact()` 后指向别的文件。

**B. 主动不搬**

- **`main/ngram_sqlite.go`（1,152 行）SQLite 倒排后端**：Go 侧是可选后端（内存版是主路径），性能低于内存版；Rust 只保留内存实现。
- **`main/pprof_debug.go`（39 行）**：开发期工具，生产不暴露；Rust 侧改由外部 `perf`/`flamegraph` 与 `sfs-index` 基准子命令覆盖。
- **`main/file_task.go`（87 行）定时持久化**：没有落盘对象，无从定时。历史清理的定时任务已由 `mod.rs:364` `spawn_history_cleanup` 承担。
- **gin / fsnotify / zap / viper**：分别由自写 HTTP、`libc::inotify`、`eprintln!` + 自写日志、`serde_yaml` 取代，属实现选择。

**C. 因取舍简化**

- **PFor 位宽压缩**：Go 的 CSR 后端按块选位宽（PFor）压 posting；Rust 用定长 u32 + 尾部压槽，倒排 240MB @1M。省下的是解码复杂度，付出的是内存。
- **无 WAL 崩溃恢复**：内存索引不持久，崩溃后从头再来，磁盘是唯一真值源。

## 4. 为什么"文档写了"不等于"做了"

1. `docs/rust重写设计.md` 是**目标态**设计，没有"实现状态"列；读者（包括我自己）容易把 §5 当成已完成。
2. 阶段拆分为「阶段 1 在线索引 → 阶段 2 对外接口/tree → 阶段 3 写路径与历史」，持久化被排在 M2，但每阶段的验收清单里都没出现"持久化暂不做"这句显式豁免。
3. 结论：这是**排期遗漏 + 文档缺少状态标注**，不是设计变更。需要在设计文档里补状态列，或在本文件里维护。

## 5. 补做顺序

| 优先级 | 事项 | 前置 | 验收 |
|---|---|---|---|
| P0 | 对外 id 稳定（§7.3 `stable_id`，或对外改用路径哈希） | 无 | 重启前后同一文件的 id 不变；前端翻页不错位 |
| P1 | 快照落盘 + 加载（`persist/snapshot.rs`） | P0 | 1M 节点冷启动 < 2s；与扫盘结果 diff 为空 |
| P2 | WAL + delta（`persist/wal.rs`、`persist/delta.rs`） | P1 | kill -9 后重启，索引与磁盘差异仅限崩溃瞬间的变更 |
| P3 | 定时任务、pprof 替代、SQLite 倒排后端 | — | 按需 |

## 6. 进度

| 事项 | 状态 | 说明 |
|---|---|---|
| P0 对外 id 稳定 | **完成（2026-12-10）** | `NodeStore` 加 `stable`/`by_stable`：对外 id 是 u64 自增 + 目录高位，与 Go 的 `Nodes` 键同语义；`compact()` 重排下标不动 id；HTTP 层 `id`/`nextId`/无效集合全部改用 stable id。快照载入后 id 与落盘时逐位相同（1M 首屏 50 条 id/size/path 一致）。 |
| P1 快照落盘 | **完成（2026-12-10）** | `rust/src/persist/snapshot.rs`：列式二进制 + FNV-1a 校验 + `.tmp`/`rename`；`snapshotPath`/`snapshotInterval` 配置，启动先试加载、扫盘完即落盘、之后定时覆盖。1M 冷启动 14.6s → 热启动 1.28s（快照 351.9MB，加载 1.13s），七关键词与首屏 50 条逐行一致；损坏 / 根目录不一致 / 未挂载时自动退回扫盘且不覆盖旧快照。**未完成**：无 WAL，崩溃窗口最多丢一个 `snapshotInterval`；落盘期间持写锁（1M 约 0.7s）。 |
| P2 WAL + delta | 未开始 | 键必须用 stable id，否则切树回放会错位。 |
