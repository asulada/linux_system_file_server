# Rust 版与 Go 版功能对照（2026-12-11）

Go 侧 `main/*.go` 共 8,902 行（不含测试），Rust 侧 `rust/src` 共 9,238 行（含 `bench.rs` 与 `sfsd`/`sfs_migrate`/`sfs_compactbench` 三个入口）。本文逐项列出「Go 有什么、Rust 做到哪、差在哪、为什么差」，用来回答「为什么没有完全按 `docs/rust重写设计.md` 实现」。

## 0. 先给结论

**上次写这份对照时缺失的三块（持久化、id 稳定性、定时落盘）已经全部补上，现在两边是同一套能力，差异只剩四个「主动不搬」的实现选择：SQLite 倒排后端、pprof、PFor 位宽压缩、gin/fsnotify/zap 这层依赖。** 设计文档当初写的是目标态、没有实现状态列，所以「文档写了 ≠ 做了」这件事靠本文件维护；补做的顺序、验收数字与代价都记在 §6。

## 1. 功能点对照

| 功能点 | Go 实现 | 行数 | Rust 实现 | 状态 |
|---|---|---|---|---|
| 全量扫盘建索引 | `main/file_watcher.go` | 1,816 | `rust/src/server/index.rs`（1,313，`walk`/`walk_insert_out`）、`engine.rs` | 已实现 |
| inotify 监听（逐路径） | `main/file_watcher.go` | — | `rust/src/server/watch.rs`（320，裸 `libc::inotify`） | 已实现（溢出只报警，不自愈） |
| 挂载点巡检（三分支） | `main/file_watcher.go` `isMountReady`/`sameDisk` | — | `rust/src/server/mount.rs`（165）+ `mod.rs:266` 常驻巡检 + `watch.rs` `IN_UNMOUNT` | 已实现 |
| 内存倒排 + 搜索 | `main/file_index.go` | 765 | `rust/src/ngram.rs`（697）、`engine.rs`（1,074） | 已实现（算法不同，见 §2） |
| CSR 倒排后端 | `main/file_index_csr.go` | 647 | `rust/src/ngram.rs`（同一份实现，无后端切换） | 部分（无 PFor 位宽压缩） |
| SQLite 倒排后端 | `main/ngram_sqlite.go` | 1,152 | 无 | **未做**（主动不搬） |
| 快照落盘/加载 | `main/file_save.go` | 877 | `rust/src/persist/snapshot.rs`（389） | 已实现（自有 `SFSIDX01` 格式；Go 的 `IDXGO126` 由 `sfs_migrate` 转换） |
| WAL 与 checkpoint | `main/file_save.go`（`SubmitWAL`/`ReplayWAL`/`CheckpointNow`）、`main/file_task.go`（凌晨 3 点定时） | 877+87 | `rust/src/persist/wal.rs`（310）+ `mod.rs` checkpoint 调度（每天 `checkpointAt` 03:00 / WAL 超 `walMaxBytes` / 退出信号） | 已实现（**两边都有**；记录粒度与触发时点不同，见 §2） |
| 增量快照（脏/删集合） | `main/file_delta.go` | 442 | `rust/src/persist/delta.rs`（100） | 已实现（`SFSDLT01`，与 WAL 同一套帧格式；Go 的 `DLTGO001` 只在迁移时读） |
| 定时持久化任务 | `main/file_task.go` | 87 | `mod.rs` checkpoint 调度（每日定点 / WAL 超限 / 退出信号三条判据） | 已实现 |
| 删除历史库 | `main/file_history.go` | 574 | `rust/src/server/history.rs`（637，`rusqlite`） | 已实现 |
| 配置/路由/中间件 | `main/main.go` | 549 | `rust/src/server/mod.rs`（847）、`http.rs`、`auth.rs` | 已实现（自写 HTTP/1.1，无 gin） |
| 列表/摘要/变更查询 | `main/file_tree.go`、`main/file_change.go` | 473、372 | `rust/src/server/tree.rs`（807） | 已实现 |
| 节点模型与全局状态 | `main/file_entity.go` | 217 | `rust/src/node.rs`（382）、`engine.rs` | 已实现（对外 id 用 stable id，见 §2） |
| 字符串池 | `main/file_string_store.go` | 210 | `rust/src/pool.rs`（53） | 已实现 |
| 预排序数组 | `main/file_sort.go` | 193 | `rust/src/sortidx.rs`（109） | 已实现（Go 侧该文件无人调用，Rust 侧实际启用） |
| 请求/响应结构 | `main/file_search.go`、`api_util.go` | 123、94 | `rust/src/server/api.rs`（275）、`http.rs`（143） | 已实现 |
| pprof 调试接口 | `main/pprof_debug.go` | 39 | 无 | **未做**（开发期工具） |
| 搜索缓存 | `main/file_index.go` `searchCache` | — | `rust/src/server/cache.rs`（164） | 已实现 |
| 写路径（建/删/删无效/导出/打开） | `main/main.go` 处理器 | — | `rust/src/server/api_write.rs`（246） | 已实现 |
| 墓碑回收（compact） | `main/file_string_store.go` `Compact`（只压字符串池） | — | `rust/src/engine.rs` `compact_plan`/`compact_apply` + `ngram.rs` `remap` + `mod.rs:439` 回收线程 | 已实现（Rust 连节点/倒排一起回收，且挪出写锁） |
| Go 快照迁移 | — | — | `rust/src/bin/sfs_migrate.rs`（310） | 已实现（读 `index.db` + `index.delta.*`，1M 逐条一致） |
| 基准/压测入口 | 临时脚本 | — | `rust/src/bench.rs`（311）、`bin/sfs_compactbench.rs`（98） | 已实现 |

## 2. 有意的语义差异（不是遗漏）

| 差异 | Go | Rust | 理由 | 影响 |
|---|---|---|---|---|
| 倒排数据结构 | `RoaringBitmap`（v1.9.4）+ CSR/PFor | 稠密 u32 + 有序数组 + `FxMap` delta 层（4M 条合并） | 位图在 1M 规模下 RSS 撑到 2.15GB，且查询路径 1 亿次迭代 | 查询 8ms / 7206 次每秒；建库 27.6s @1M；倒排 240MB |
| 内部 id vs 对外 id | 一套：`u64` 持久 id + `IsDirMask` 高位标目录（`main/file_entity.go:70`） | 内部是 `u32` 下标（倒排/排序数组直接索引），对外是 `u64` stable id + `by_stable` 反查表 | 下标让热路径少一层查表；同时满足「对外 id 跨重启/回收不变」 | 对外 `id`/`nextId`/`invalid` 集合全部用 stable id，`compact()` 重排下标不动 id |
| 目录 Size | 预先累计存在节点字段 | 同样维护累计值（`roll_subtree_sizes`/`ancestors_add`），建树时上卷 | 对齐 Go，避免查询时求和 | 语义一致，已对拍 |
| 排序同值时 | `sort.Slice` 不稳定，同值顺序不确定 | 同值按 id 兜底 | 结果可复现 | 对拍时出现过 1 处顺序差异，属可接受 |
| 事件监听 | `fsnotify` | 裸 `libc::inotify` + 自管 `wd ↔ 路径` 表 | 少一层依赖，能自己处理 `IN_Q_OVERFLOW` / `IN_UNMOUNT` | 溢出只打一行日志、不自动重建（按用户要求不兜底），重启或手动重建才修 |
| 崩溃恢复 | WAL 记 6 种 op（upsert/update/delete/rename/invalid），异步通道 + 32KB bufio 批量落盘；checkpoint 用 `SaveDelta` **重写**增量文件 | WAL 只有 upsert/delete 两种、全按 stable id（改名=换 parent 的 upsert），每行同步 `write_all`；checkpoint 把 WAL 字节**封存**成 `index.db.N.delta` | stable id 下改名只是一次父指针变更，不需要独立 op；封存省一次序列化 | 恢复顺序相同（快照 → 增量段升序 → WAL）；崩溃窗口同为「上次 checkpoint 之后」 |
| HTTP 栈 | gin | 自写 HTTP/1.1（`http.rs`），固定线程池 + 队列 | 免拉依赖、免反射路由 | 不支持 chunked/HTTP2，仅服务自身前端 |
| 搜索缓存键 | 关键词+排序+分页拼接 | 同（`cache.rs`），带 TTL 与总量上限 | 一致 | 已对拍 |

## 3. 未实现的项与理由

**只剩「主动不搬」，没有排期遗漏了。**

- **`main/ngram_sqlite.go`（1,152 行）SQLite 倒排后端**：Go 侧是可选后端（内存版是主路径），性能低于内存版；Rust 只保留内存实现。
- **`main/pprof_debug.go`（39 行）**：开发期工具，生产不暴露；Rust 侧由外部 `perf`/`flamegraph` 与 `sfs-index` 基准子命令覆盖。
- **PFor 位宽压缩**：Go 的 CSR 后端按块选位宽压 posting；Rust 用定长 u32 + 尾部压槽 + 增量层，省解码复杂度、付出内存（倒排 240MB @1M）。
- **gin / fsnotify / zap / viper**：分别由自写 HTTP、`libc::inotify`、`eprintln!` + 自写日志、`serde_yaml` 取代，属实现选择。

## 4. 为什么"文档写了"不等于"做了"

1. `docs/rust重写设计.md` 是**目标态**设计，没有"实现状态"列；读者（包括我自己）容易把 §5 当成已完成。
2. 阶段拆分为「阶段 1 在线索引 → 阶段 2 对外接口/tree → 阶段 3 写路径与历史」，持久化被排在 M2，但每阶段的验收清单里都没出现"持久化暂不做"这句显式豁免。
3. 结论：这是**排期遗漏 + 文档缺少状态标注**，不是设计变更。补做记录见 §6；判「做完」一律以实测量为准，不以文档为准。

## 5. 补做顺序（已全部完成）

| 优先级 | 事项 | 前置 | 验收 | 结果 |
|---|---|---|---|---|
| P0 | 对外 id 稳定（§7.3 `stable_id`） | 无 | 重启前后同一文件的 id 不变 | 完成 2026-12-10 |
| P1 | 快照落盘 + 加载 | P0 | 1M 冷启动 < 2s；与扫盘结果 diff 为空 | 完成 1.28s |
| P2 | WAL + 增量段 | P1 | kill -9 后重启，只丢崩溃瞬间的变更 | 完成，0 丢失 |
| P3 | SQLite 倒排、pprof 替代 | — | 按需 | 不打算做（§3） |

## 6. 进度

| 事项 | 状态 | 说明 |
|---|---|---|
| P0 对外 id 稳定 | **完成（2026-12-10）** | `NodeStore` 加 `stable`/`by_stable`：对外 id 是 u64 自增 + 目录高位，与 Go 的 `Nodes` 键同语义；`compact()` 重排下标不动 id；HTTP 层 `id`/`nextId`/无效集合全部改用 stable id。快照载入后 id 与落盘时逐位相同（1M 首屏 50 条 id/size/path 一致）。 |
| P1 快照落盘 | **完成（2026-12-10）** | `rust/src/persist/snapshot.rs`：列式二进制 `SFSIDX01`（不接受 Go 的 `IDXGO126`，Go 索引走 `sfs_migrate` 转换）+ FNV-1a 校验 + `.tmp`/`rename`；`snapshotPath`/`checkpointAt`/`walMaxBytes` 配置（2026-12-11 起落盘调度对齐 Go：每日定点 + WAL 超限，`snapshotInterval` 默认 0）。1M 冷启动 14.6s → 热启动 **1.28s**（快照 351.9MB，加载 1.13s），七关键词与首屏 50 条逐行一致；损坏/根不一致/未挂载时退回扫盘且不覆盖旧快照。 |
| P2 WAL | **完成（2026-12-10）** | Go 侧本来就有 WAL（`main/file_save.go` 的 `SubmitWAL`/`ReplayWAL`/`CheckpointNow` + `main/file_task.go` 凌晨 3 点），Rust 侧是补上同一层并换格式：`rust/src/persist/wal.rs` 用 `SFSWAL01` + 12B 文件头（magic+version）；upsert 帧 = 类型 1B + stable/parent/size/mtime 各 8B + is_dir 1B + 名字长度 4B + 名字，delete 帧 = 类型 1B + stable 8B；两种都按 stable id。写失败只忽略该条（内存已生效、最坏丢这段重放），不阻断业务。kill -9 实测：重放 1,732 个节点/1,559B、与盘上逐条对齐、0 丢失不回来；空转 1 小时 WAL 33B。 |
| P2 增量段 | **完成（2026-12-10）** | `rust/src/persist/delta.rs`：checkpoint 把 WAL 内容封存成 `index.db.<seq>.delta`（`SFSDLT01`，与 WAL 同一套帧格式，只是不再追加），合并判据 `总量 > 基线/4` 或 `份数 ≥ maxDeltaFiles`；多轮实测增量 2,312B/次、合并 3,473B、迁移 202k 带增量 570ms。 |
| Go 快照迁移 | **完成（2026-12-10）** | `sfs_migrate --go-snapshot … [--with-delta …] --out …`：读 Go `index.db` + 增量链，重建父路径（修掉 basename 拼接 bug 后逐条一致）。202k 530ms、1M 662ms；1M 抽查七关键词与 138 条记录全部对齐。 |
| 墓碑回收（挪出写锁） | **完成（2026-12-10）** | `compact_plan`（读锁，构造新数组）+ `compact_apply`（写锁只换指针，比对 `gen` 防丢写）：1M 删 30% 后锁外 337ms / 锁内 3ms（原 496ms 全在锁内），代价峰值 RSS 294→509MB；由回收线程按「墓碑 > 存活×0.2 + 写空窗 10s + 冷却 5min」触发。 |
| 监听改逐路径 | **完成（2026-12-10）** | 新建文件插节点、新目录递归补扫、`IN_DELETE` 删子树、`MOVED_FROM` 100ms 未配对按 `moved_out` 删、配对的 `MOVED_TO` 只改父指针；溢出只报警。8 万条目灌入后首查 **65ms**（原 16,296ms），删除 15ms/次（原 114ms）。 |
| 挂载三分支 | **完成（2026-12-11）** | 巡检常驻覆盖全部根，按落盘的盘身份（`rootdev.json`）判「同盘只重挂监听 / 换盘清空重扫 / 卸载冻结」；`IN_UNMOUNT` 立刻置不可用。两块 loop ext4 实测 501→501→502→0+301，冒烟 30/30。 |
| 剩余未验证 | — | ① 1M 规模的长跑（soak）只在 202k 跑过 2 小时；② `kill9.py`/`conc_rw.py` 未跑；③ 1M 语料上的挂载切盘未验；④ Go「删未索引路径」的语义未对拍；⑤ 并发读写下的 checkpoint 停顿未测。 |
