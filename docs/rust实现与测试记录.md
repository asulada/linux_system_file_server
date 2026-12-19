# Rust 实现与测试记录

> 历史说明：Go 源码、基准程序和旧二进制已于 2026-12-19 移除；下文出现的 `main/...`、`bench_master/...`、`rust/loadgen` 等旧 Go 路径仅用于记录对拍与测试依据，仓库中已不存在。唯一 README 见根目录 `README.md`，配置见根目录 `go.yaml`。

`system_file_server` 的 Rust 实现（分支 `feature/rust-index`，仓库默认分支）：已覆盖 Go 版已注册的全部服务能力——建库与搜索、HTTP 与 JWT 认证、`list`/`digest`/`changed`、写路径与删除历史（SQLite）、inotify 实时监听与挂载处理、快照/增量段/WAL 持久化。

本目录产出四个二进制：`sfsd`（HTTP 服务）、`sfs-index`（索引 CLI/压测自检）、`sfs_migrate`（Go 索引迁移）与 `sfs_compactbench`（回收分段计时）。下文保留阶段 1–3 的演进记录、与 Go 的对拍数据和压测基线；部署与运行参数看「构建与运行」，上线检查与测试入口看「测试脚本」。

## 与 Go 侧的对应

| Rust | Go | 说明 |
|---|---|---|
| `src/node.rs` `NodeStore` | `main/file_entity.go` `map[uint64]*FileNode` + `TreeMap` | SoA 并行数组，id = u32 下标 |
| `src/pool.rs` `NamePool` | `NameBytes`（nameIdx 偏移表） | 名字连续存放，节点只存 (off,len) |
| `src/ngram.rs` `NgramIndex` | `main/ngram_sqlite.go` 的倒排 | 64 位哈希键 + 8B 表项 `{start,count}` + 倒排 id 池；建库走两遍扫描（计数 → 前缀和 → 游标回填），运行期用只追加增量层 + 双指针求交；查询复用线程本地 `Scratch`，不产生中间 `Vec` |
| `src/sortidx.rs` `SortIndexes` | `TimeIdx` / `NameIdx` / `SizeIdx` | 已废弃占位：全库预排数组不再构建，仅保留空结构 |
| `src/engine.rs` `Engine::search` | `main/file_index.go` `Search` + `sortResults` | 位图算总数 + 候选集选择/排序取页 |
| `src/gen.rs` | `/opt/sfs-run/gen_tree.go` | 同分布合成树，固定种子可复现 |
| `src/bench.rs` | `/opt/sfs-run/bench_go.go` | 同口径：32 次冷查询 + 8 并发 |

## 与 Go 实现的已知差异（对拍时要记住）

1. **roaring 用纯 Rust 的 `roaring` crate，不是 `croaring`**。两者都是 roaring 格式，容器策略接近但不完全一致（`croaring` 默认更激进地用 run 容器）。要精确对齐设计文档的选型，后续把 `Cargo.toml` 换成 `croaring` 重跑一遍即可（API 差异很小）。
2. **gram 切分已对齐 Go**（2026-12-09 改）：`main/file_index.go:20-21` 是 `MinGram=1`、`MaxGram=10`，先 `ToLower`、按 `[^\p{L}\p{Nd}]+` 分块、块内按 **rune** 取 1..=10 字符窗口。`rust/src/ngram.rs` 的 `gram_ranges()` + 栈上 `fold_ascii` 与之一一对应；`rust/src/gen.rs` 的词表（48 词）、扩展名（7 种）、命名（`%s_%05d%s`）也照搬 `bench_master/main.go:91-108`。剩余差异只有 RNG 抽样（分布相同、个体不同）。
3. **root `/` 不进 n-gram**（`Engine::new` 里 root 只进 store 与 dirs），Go 侧根目录是否入倒排未验证，搜索「/」无意义，不影响对拍。
4. **窗口单位是字符，不会撕开 UTF-8 字符**：切分按 `char_indices()` 走 rune 边界，一条 gram 最长 `MaxGram × 3` 字节（中文一字 3 字节）。1-gram（`MinGram=1`）会让 gram 表里出现大量单字条目，`postings` 相应变长——这是 Go 侧同样的行为。
5. **查询缓存**：Go 侧有 `searchCache`（压测前会清）；`sfsd` 服务层已实现同口径的查询结果缓存（`cacheTtlSecs` 默认 300 秒，0 关闭），写路径/结构变更会使其失效。下面的冷查询压测由 `sfs-index` CLI 采集，不带服务端缓存。
6. **有 `compact()` 重编号，但对外的 id 不变**（2026-12-10）：结构层按存活节点压紧下标（`rust/src/engine.rs:458`），同时维护一张「stable id ↔ 内部下标」映射（`rust/src/node.rs` 的 `stable`），所以删除、失效、重排之后前端拿到的 id、删除历史、无效集合都不用改。**回收不在删除路径上做**：后台线程每 60 秒看一次，只有「墓碑 > 存活 × `compactDeadRatio`(0.2) + 距上次写 ≥ 10s + 距上次回收 ≥ 5min」三条都满足才动手，墓碑涨到存活 50% 以上时不等空窗强制执行（`rust/src/server/index.rs` 的 `recycle_tombstones`）。**回收本身也分两段**（同日）：`compact_plan()` 只持读锁造新结构数组与倒排副本，`compact_apply()` 在写锁内只换指针（1M 删 30%：337ms / 3ms，原先是 496ms 全在锁内；代价是峰值内存翻倍）。
7. **`Total` 走位图基数**，`file_type` 用 `hit ∩ dirs` 算，与 Go 现状里「遍历 100 万次 `Nodes[id].IsDir`」不同——这是本实现有意做的优化，也是要对拍验证的收益点之一。
8. **服务层 `sfsd` 的关键词严格模式**（阶段 1，2026-12-09）：Go 的 CSR 查询把关键词当**一个整 gram** 去 hash 二分，不切块、不做子串校验、也不转小写（`main/file_index_csr.go:481`），所以 `Q2023`、`XLSX`、任何 >10 字的词在 Go 侧恒为 0 结果。`sfsd` 默认（`strict_keywords=true`）复刻这条以获得逐字节一致；`--loose` 关掉它，换成「小写 + 子串」，能多命中但与 Go 不再一致。索引侧 `sfs-index bench/check` 一直是宽松语义，不受影响。

## 构建与运行

```bash
cd rust
cargo build --release   # 产出四个二进制：sfs-index、sfsd、sfs_migrate、sfs_compactbench

# 建库 + 32 冷查询 + 8 并发（与 Go 压测脚本同口径）
./target/release/sfs-index bench --nodes 1000000 --conc 8 --rounds 25

# 单查询，手工核对
./target/release/sfs-index query --nodes 1000000 --kw 合同 --sort 0 --order 0 --limit 20

# 对齐 Go 的 gram 长度
./target/release/sfs-index bench --nodes 1000000 --gram-max 10
```

服务启动第一行会打印「生效参数」，把所有可调项的实际取值列一遍（默认值见下方配置表）。配置里写错层级（例如把 `walMaxBytes` 塞进 `persist:`）不会报错、只会取默认，**改完配置先看这行**。

参数：`--nodes`（默认 1,000,000）、`--conc`（8）、`--rounds`（25）、`--gram-min/--gram-max`（1/10，已对齐 Go）、`--sort 0|1|2`（时间/名称/大小）、`--order 0|1`（降/升）、`--ft 0|1|2`（全部/仅文件夹/仅文件）。

```bash
# 总量正确性自检：暴力扫描 vs 索引
./target/release/sfs-index check --nodes 1000000 --kw 部
```

### HTTP 服务 `sfsd`（阶段 1：login / search / 静态文件）

```bash
# 与 Go 版并存：Go 占 9102，sfsd 默认 19102，同一份 go.yaml
./target/release/sfsd -c go.yaml -l 0.0.0.0:19102 -r /data/A -r /data/B

# 关键词改成「小写 + 子串」的宽松语义（能多命中，但与 Go 输出不再逐字节一致）
./target/release/sfsd -c go.yaml --loose
```

参数：`-c/--config`（默认 `go.yaml`，读取完整配置）、
`-l/--listen`（默认 `0.0.0.0:19102`）、`-r/--root`（可重复，覆盖配置里的 roots）、
`-t/--threads`（默认 8）、`--loose`（关掉严格关键词模式）、`--rescan`（删快照/增量段/标记后冷启动全量重扫）、`-h/--help`。
关闭 inotify 监听用配置 `watch: false`，没有 `--no-watch` 参数。

对拍工具（硬编码 `127.0.0.1:9102` / `19102` 与 `/tmp/cmp`，按需改）：

```bash
python3 tools/mkdata.py     # 造 2 万节点样本到 /tmp/cmp/root
python3 tools/cmp_api.py    # 117 组请求比集合与 total + 分页拼接 + 空页 + 无 token
python3 tools/lat.py        # 冷/热查询与深翻页延迟对比
```

### HTTP 服务 `sfsd`（阶段 2：list / digest / changed / 增量监听）

```bash
# 默认就带 inotify 增量（500ms 防抖）；关闭在 yaml 里设 watch: false
./target/release/sfsd -c go.yaml -l 0.0.0.0:19102
```

新增路由 `/filess/list`、`/filess/digest`、`/filess/changed`，请求体与响应字段逐一对齐 Go（`main/file_tree.go` 的 `ListDir`/`DigestDir`、`main/file_change.go` 的 `QueryChange`）。游标字段 Go 侧是 `offset + 末条下标` 的裸整数，这里照样透传，不做游标化改造。

增量是**逐路径**处理的，和 Go 一致：`IN_CREATE` 建节点（0 字节，`IN_CLOSE_WRITE` 再刷大小），新建目录才递归补扫子树，`IN_DELETE` 删子树（历史 reason `deleted`），`MOVED_FROM`+`MOVED_TO` 配对后只改父指针和名字（子树不重写，子项路径由父指针拼出），配不上的 `MOVED_FROM`（100ms 超时）按 `moved_out` 删。

早期的版本是「脏目录整体对账」：inotify 只标脏目录、防抖到期后 `read_dir` 整个目录比一遍。它对「删整棵树」「目录搬家」不用猜，但代价是 O(目录条目数)——4000 条要 80–114ms、8 万条要 20s，跑在读事件同一条线程上会让内核队列（16384）溢出。换成逐路径后，8 万文件涌入的第一次查询从 16.3s 降到 **65ms**（见下面「回收与重建的停顿」）。事件语义与 Go 的对照见 `docs/decisions/2026-12.md` 的「2026-12-10 · 监视改为逐路径处理」。

事件掩码与 Go 默认一致（`buildWatchMask(false)`，`main/file_entity.go:35`）：`IN_CREATE`/`IN_DELETE`/`IN_MOVED_FROM`/`IN_MOVED_TO`/`IN_CLOSE_WRITE`/`IN_DELETE_SELF`/`IN_MOVE_SELF`。`IN_MODIFY`、`IN_ATTRIB` 默认不订（各由 `watchModify`/`watchAttrib` 打开）——普通文件写完必有 `IN_CLOSE_WRITE`，多订一位就是每文件多一个事件。另外每次 `read` 回来后**在本批内按路径归并**：同一路径的 create/close-write 只处理最后一个（实测 2.86 → 1.0 事件/文件），含 `DELETE` 的路径不归并（删与建的先后要保留），目录 `IN_CREATE` 与 `MOVED_*` 一律不归并。

对拍工具（硬编码 `127.0.0.1:9102` / `19102` 与 `/tmp/cmp`）：

```bash
python3 gen_corpus.py       # 重建确定性语料（10883 节点，mtime 逐条唯一）
python3 cmp2.py             # list/digest/changed 全矩阵 + 游标翻页（与 Go 比）
python3 watch_test.py       # 10 步真实文件操作后比 list 集合
bash restart_sfsd.sh        # 远端重启 sfsd（避免 ssh 挂住）
```

契约细节、当前行为与切换说明见 `docs/current/服务层-sfsd.md`；历史设计见 `docs/rust服务层设计.md`。

### HTTP 服务 `sfsd`（阶段 3：写路径 + 删除历史）

```yaml
listen: 0.0.0.0:19102    # HTTP 主监听地址（端口）；可被命令行 -l/--listen 覆盖
static_dir: main/static  # 前端静态文件目录
historyEnabled: true
historyPath: ./deleted.db
watchModify: false       # 是否订 IN_MODIFY（默认关：写完必有 CLOSE_WRITE）
watchAttrib: false       # 是否订 IN_ATTRIB（默认关：chmod 常产生大量事件而内容不变）
watchReadBufBytes: 65536 # inotify read(2) 缓冲字节数（最小 1024；一次 read 可带多事件）
watchUpsertBatch: 200    # inotify 批量 upsert 缓冲的分块大小（条，最小 1）
watchMovedPairMs: 100    # MOVED_FROM/MOVED_TO 配对等待上限（毫秒，最小 1）
watchPollMs: 20          # inotify 读取线程 poll 周期（毫秒，最小 1）
watch_debounce_ms: 500    # 兼容保留：当前按 read(2) 批内即时归并，不再额外等待防抖
historyRetentionDays: 30
mountCheckInterval: 60   # 挂载状态采样周期（秒）
checkpointPollMs: 5000   # checkpoint 线程检查周期（毫秒，最小 1；checkpointAt 仍每天只触发一次）
walkBatch: 2000          # 子树扫描/删除分批阈值（节点数，最小 1）
listDefaultLimit: 200    # /filess/list 未传 limit 时的默认返回数
listMaxLimit: 2000       # /filess/list 单页最大返回数
listMaxCollect: 200000   # /filess/list 单次扫描最多收集条目数（超出截断）
changeDefaultLimit: 100  # /filess/changed 未传 limit 时的默认返回数
changeMaxLimit: 1000     # /filess/changed 单页最大返回数
historyDefaultLimit: 200 # /filess/history 未传 limit 时的默认返回数
historyMaxLimit: 2000    # /filess/history 单页最大返回数
historySqliteBusyTimeoutMs: 5000 # 删除历史 SQLite busy_timeout（毫秒，最小 1）
rootConfigPath: ./root-types.yaml # 每条根路径的类型（mount/normal；空=与配置文件同目录）；首次启动自动生成
snapshotPath: ./index.db # 索引快照（空=关）：启动先加载，跳过全量扫盘
snapshotInterval: 0      # 额外定时落盘（秒）。0 = 只靠 checkpointAt + walMaxBytes（默认，对齐 Go）
checkpointAt: "03:00"    # 每天本地这个时刻检查一次：WAL 没超 walMaxBytes 就一个字节都不写
walMaxBytes: 16777216    # WAL 超这个字节数就立刻 checkpoint 落盘
walFlushIntervalMs: 100  # WAL 缓冲定时落盘周期（毫秒，对齐 Go 的 100ms ticker）；0 = 关掉定时落盘
walBufBytes: 32768       # WAL 攒批缓冲字节（对齐 Go 的 bufio 32KB）
walSync: true            # 定时落盘时是否 fdatasync（对齐 Go 的 file.Sync()）
compactCheckMs: 60000    # 墓碑回收线程巡检周期（毫秒）
compactIdleMs: 10000     # 巡检要求「距上次写」至少这么久才回收（毫秒）
compactCooldownMs: 300000 # 两次回收的最小间隔（毫秒）
compactForceRatio: 0.5   # 墓碑超存活这个比例就不等空窗强制回收
trimHeap: false          # 墓碑回收后调用 glibc malloc_trim(0) 归还空闲堆页（默认关；实测单次 2.9–23.7ms；进程启动时已禁用 THP）
cacheTtlSecs: 300        # 查询结果缓存有效期（秒，对齐 Go 的 CacheTTL）；0 = 不缓存
historyFlushSilenceMs: 3000   # 删除历史攒批：安静这么久就落库
historyFlushMaxDelayMs: 30000 # 删除历史攒批：最多等这么久
historyMaxPending: 200000     # 删除历史攒批：内存里最多积压多少条
historyTickMs: 200            # 删除历史落库线程的轮询周期
httpMaxBodyBytes: 8388608     # HTTP 请求体上限（字节）
tokenTtlSecs: 86400           # 登录 token 有效期（秒）
ngramCompactMin: 500000  # 倒排增量自动合并的下限（新增文件数）；实际阈值 = max(上次合并时存活数×2, 这个值)，0 = 不自动合并
```

**日志（`server/log.rs`）**：全部写 stderr，不写文件、不轮转（交给 systemd/journald 或 logrotate）。每个 HTTP 请求一行：
`[2026-12-17T15:56:15.306+0800] WARN  http method=POST path="/filess/login" status=200 ms=0.03 biz=401 error="用户名或者密码错误"`。
5xx、业务状态 ≥500 或连接失败为 `ERROR`；4xx、业务状态非 200 或连接异常为 `WARN`；其余 `INFO`。`biz` 只在业务状态非 200 时出现，`error` 取自响应 `message`/`msg`（裸响应按状态码给原因）；不记录请求体和 token，路径不含 query。旧的运维日志仍是原有的 `[sfsd] ...` 行。

**透明大页（THP）**：`sfsd` 启动第一行调用 Linux `prctl(PR_SET_THP_DISABLE, 1)` 禁用本进程 THP，不改宿主机 `/sys/kernel/mm/transparent_hugepage` 设置；调用失败只打警告继续启动。宿主机 THP=`[always]` 时实测：208k 节点 + `trimHeap=true` 删 1 个文件触发回收，`malloc_trim 0.6ms` 后 RSS 102MB，随后 4 分钟 VmRSS 105,448→105,464kB、`AnonHugePages=0`，不再回升。

**索引快照（`persist/snapshot.rs`）**：列式二进制（magic `SFSIDX01`，当前版本 2；不含已废弃的全库排序数组）+ 尾部 FNV-1a 校验，写 `.tmp` 再 `rename`。启动时若 `snapshotPath` 存在且根目录一致就**加载快照、不扫盘**，否则全量扫盘并在扫完立刻落盘；之后按 Go 的节奏落盘：**每天 `checkpointAt`（默认 03:00）检查一次 + WAL 超 `walMaxBytes` 立刻落**，收到 `SIGINT`/`SIGTERM` 也先落盘再退（对齐 `main/file_task.go:33-72` 的 `StartPersistenceTask`）。根目录变化会自动重扫；版本 1 旧快照仍可读（自动忽略旧排序数组），新写为版本 2；校验失败或不支持的版本不自动重扫，需人工 `sfsd --rescan`；存在 `needs-rescan` 标记（与快照同路径、扩展名替换为 `.needs-rescan`，如 `index.needs-rescan`）时普通重启仍加载快照、保留标记，同样不重扫；**没有已挂载的根时不落盘**，免得用空索引盖掉好快照（仅冷启动；加载已有快照不受影响）。快照头记录配置里的全部根：启动时未挂载的 `mount` 根若命中快照会保留节点继续服务、但不监听底层目录，挂上后走同盘只重挂/换盘重扫。

1M 语料实测：冷启动 14.6s（扫盘 14.55s + 落盘 714ms，快照 351.9MB）→ 热启动 **1.28s**（加载 1.13s），七关键词 total 与首屏 50 条（id/size/path）逐行一致。脚本见 `snap.sh`（202k 冷/热/损坏/根不符）、`snap1m.sh`（1M）、`snap_watch.sh`（watch + 定时落盘）。

**变更日志（`persist/wal.rs`）**：`SFSWAL01` 头 + 只两种记录（upsert / delete），全部按 stable id 记；删子树只记根一条，改名天然是「删旧 + 建新」两条。记录先追加进 `buf: Vec<u8>`（`walBufBytes`，默认 32KB），攒满、`truncate`、`seal`、`discard_prefix`、`Drop` 五处才 `write_all`；**另有独立 `wal-tick` 线程每 `walFlushIntervalMs`（默认 100ms，对齐 Go）醒一次**，缓冲非空就 `flush` 并按 `walSync`（默认 true）补一次 `fdatasync`——掉电丢失窗口与 Go 相同，都是 100ms。批边界还额外挂了**事件批**——`watch.rs` 每读完一批 inotify 事件调一次 `Service::flush_wal()`，`api_write::delete`/`delete_invalid` 末尾各补一次（watch 关闭时没有事件批）。攒批结构与 Go 的 `bufio.NewWriterSize(w, 32*1024)` 等价，但不另起写协程（省掉通道与「排队中的记录算不算丢」这个问题）。`walMaxBytes`（默认 16MB）或每天 `checkpointAt` 到点由 checkpoint 线程把当前 WAL **原地封存**成 `index.db.N.delta`（达到合并条件时才写 `.tmp` → rename 新全量基线并清掉增量段）；重放**幂等**（upsert 命中已存在只更新 size/mtime，delete 命中已删节点空操作），所以「快照新、WAL 旧」不会把已删的东西复活。

实测（202k 语料，`wal.sh`）：WAL 12→158→167→271 字节，`kill -9` 后重启打印 `WAL 重放: 5 upsert / 2 delete，68ms`，改名后的目录和新文件都还在、删掉的文件没回来；`snapshotInterval: 2` 时 9 秒后 WAL 清回 12 字节。**注意 `walPath` 留空就没有崩溃保护**（默认是 `./index.db.wal`）。

攒批实测（`wal_test.sh` / `churn_wal_test.py`，6 万文件）：一批 5 个文件的事件读完立刻落 747B；`kill -9` 后重放 180888 upsert → 60353 节点（盘上 60350 文件）；churn 20s 的 CPU/文件 0.220→0.210ms（约 5%，syscall 不是瓶颈，收益在缩短写锁临界区）。崩溃最多丢「最后一次 flush 之后」的记录，上限 32KB。

**定时落盘（`wal-tick` 线程）**：光靠事件批还不够——批落完之后再无事件，缓冲就永远等不到下一次触发（`watch: false` 或纯 HTTP 写根本没有批边界）。这里对齐 Go 的 `time.NewTicker(100 * time.Millisecond)`（`main/file_save.go:735-766`）：`server/mod.rs` 起 `wal-tick` 线程，每 `walFlushIntervalMs`（默认 100 毫秒，可配）先无锁读 `Wal.dirty`（`Arc<AtomicBool>`，append 置位、flush/truncate 清零），非空才抢写锁 `flush_wal_sync()`（`flush` + `fdatasync`）。缓冲空时零代价，所以 10Hz 检查不会跟查询抢锁。实测：建 1 个文件后**只等 0.3 秒、不产生任何后续事件**，WAL 从 12 字节变 150 字节，`kill -9` 后重放 3 upsert 恢复出该文件；churn 6 万文件 CPU/文件 0.210→0.218ms（10 次 fsync/s 约 4%）。

**增量段（`persist/delta.rs`）**：checkpoint 不再每次重写基线，而是把当前 WAL **原地封存**成 `index.db.N.delta`（头部 magic 改成 `SFSDLT01`，内容格式不变），新 WAL 从 12 字节重新开始。启动顺序变成「基线 → 按序号重放所有增量 → 重放 WAL」，一次性应用、派生字段只重建一次。合并判据照抄 Go（`main/file_delta.go:409 shouldMergeDeltas`）：主判据是**体积**「增量总字节 × `deltaMergeRatio`(4) > 基线」，`maxDeltaFiles`(默认 256) 只当安全阀——份数不能当主判据，合并成本是重写整份索引。

实测（`dltest.sh` / `mgtest.sh`）：202k 语料改 3 个文件只写 2312B 增量，日志「checkpoint：增量段 index.db.0.delta 封存 0.2KB」；`maxDeltaFiles: 3` 时第 3 段后「重写基线 3473B（增量链到量，旧增量已清）」；重启「重放 2 份增量 + WAL: 3 upsert / 0 delete」，新文件可搜到。

**迁移工具 `sfs_migrate`（`src/bin/`）**：直接读 Go 的 `IDXGO126` 基线 + `DLTGO001` 增量，按下标 DFS 先序把 Go 的稀疏 id 重映射成紧凑 id，`push_node` 建结构后 `finish_build` 一次直构 CSR + 目录大小，落一份 Rust 快照（当前 v2 格式）——切生产不用重扫盘。

```bash
sfs_migrate --go /opt/sfs/index.db --root /mnt/data --out /opt/sfs/index.rust.db
sfs_migrate --go ./index.db --root /mnt/data --out /tmp/x.db --dump   # 调试：只打印读到的节点
```

两个坑：① Go 快照里节点的名字是**完整路径**，而 Rust 结构层存 basename——照抄全路径会让「部」这类出现在目录名里的关键词命中整棵子树（同一语料 202080 vs 40）；② **不解析 Go 的 `index.wal`**，Go 非正常退出那一窗变更要等上线后对账/watch 补。实测 202k：读 102ms + 重建 229ms + 写 59ms = **530ms**（冷扫盘 1.6s+），五个关键词 total 与 Go 逐项一致；带增量时「应用 1 份增量，当前 202092 条」，两个探针文件迁移后可搜到（`migdelta202k.sh`）。


新增 `/filess/create`、`/filess/delete`、`/filess/deleteInvalid`、`/filess/exportInvalid`、`/filess/history` 与 `GET /filess/openUrl`。删除历史走 SQLite（`rusqlite` + `bundled`，无需系统 libsqlite3）：删除事件先进内存待提交区，**3 秒静默、最长 30 秒或待提交达到 20 万条**就落盘，对齐 Go 的 `histFlushSilence = 3s` / `histMaxPending = 200000` 口径（另设 `historyFlushMaxDelayMs: 30000`、`historyTickMs: 200`）。

**挂载门禁（按 `root-types.yaml` 的根类型判定，`rootcfg.rs`）**：首次启动会在配置文件同目录生成 `root-types.yaml`（可用 `rootConfigPath` 改位置），每个 root 默认按当前是否挂载写 `mount` 或 `normal`；之后可直接改文件。`mount` 根必须挂在真实挂载点上才会扫描底层目录（对齐 Go `isMountReady`）：未挂载且没有快照节点时日志「根目录配置为挂载盘模式但未挂载」，该根不索引（查询不到其节点）；若已有快照（此前挂载时索引过）则保留快照节点继续服务、暂不监听，日志「挂载盘模式暂未挂载：沿用快照节点…」。`normal` 根不要求挂载点，启动直接索引。启动时严格按文件判断，不改已有条目；只有运行中 `normal` 根首次检测到挂载点时，才把该条回写为 `mount`（并清空重扫该根）。`mount` 根挂载点消失只冻结索引、不清节点、不回写成 `normal`。改了某根类型重启后，仅该根清空重扫。

**挂载巡检（常驻、覆盖全部根，`mount.rs` + `mod.rs`）**：每 `mountCheckInterval` 秒给每个根采两样东西——挂没挂上、盘的**身份**（设备号 / 文件系统类型 / 挂载源 / `statfs` 总块数，身份落在快照旁的 `rootdev.json`）。状态翻转后分三支：
- 挂回来且**同一块盘**（判序照 Go：挂载源优先 → 设备号 → 类型+源+块数）→ 只按索引重挂 inotify，**不读盘**（卸载时内核把这块盘上的 wd 全摘了，重挂不会自动恢复）；
- 挂回来但身份不符 / 无历史记录 → `purge_root` 清掉这个根的节点（**保留根节点自身**）后只重扫这一个根，不碰其它根；
- 掉了 → 只打日志、冻结索引，节点全留等恢复。

补一个采样间隔的盲区：监听线程收到 `IN_UNMOUNT` 会**立刻**把根记成不可用，所以「umount→mount 在 60 秒内跑完」也能从状态翻转里看出来（只靠采样会两次都看到「挂上」，什么都发现不了）。实测见 `docs/测试存档文件/2026-12-11-挂载三分支/`：卸载后查询照旧、同盘重挂后新文件被收进来、换盘后旧盘关键字 0 条。

对拍（Go 9102 与 Rust 9102 串行、各自独立 tmpfs 根、18 个用例）：

```bash
bash /opt/sfs-run/s3.sh          # 跑两边全部用例，落 go/ 与 rs/ 两套输出
python3 /opt/sfs-run/s3cmp.py    # 语义归一后比对（忽略 elapsedMs/时间戳/根路径前缀）
```

结果：**17/18 语义一致**，唯一差异是 `list` 的 `scanned`（Go 把「已删除但仍残留在父节点子表里的幽灵项」也算一次，Rust 只数存活项）。夹具覆盖删单文件、`rm -rf`、`mv` 出区、非法名 create、exportInvalid、deleteInvalid 存在/不存在、相对路径、时间窗过滤、`reason=bogus`、`limit=1` 游标翻页。

**端到端冒烟**（真实数据把所有路由走一遍，30 条断言）：

```bash
python3 smoke.py http://127.0.0.1:19105 /opt/sfs-run/smoke/root
```

它自己起不了服务，需要先准备好一份根目录和 `go.yaml`（`roots` 指到根、`static_dir` 指到真实前端目录——Go 用 `embed.FS` 把前端编进二进制，Rust 从磁盘读，指错就会 `/` 与 `/static/*` 全 404，启动日志会警告）。VM 上 30/30 PASS。三个容易踩的契约：`/filess/search` 的 data 字段是 `results`、`/filess/history` 是 `items`（两个入口不同名）；`search` 不传 `limit` 时返回 `total=0, offset=真实总数, results=[]`（Go 的 `limit<=0` 分支，已逐字复刻）；`create` 只登记无效名，不落盘。

## 回收与重建的停顿（2026-12-10）

回收（`compact`）原先在写锁里跑，1M 规模约 496ms，期间所有查询排队。现在回收拆成两段；全量重建（`rebuild_all`）只保留给离线工具/测试，运行时全盘重扫唯一入口是人工 `sfsd --rescan`：

- **回收分两段**：`compact_plan()` 只持读锁造新结构数组和倒排副本（`sfs_compactbench` 可复测），`compact_apply()` 在写锁内只换指针。代价是构造期间新旧两份同时在内存里。
- **溢出不重建**：`IN_Q_OVERFLOW` 只打日志并落 `needs-rescan` 标记（与快照同名、扩展名改为 `.needs-rescan`，如 `index.needs-rescan`），不自动重建；普通重启仍按快照加载、保留标记，只有人工执行 `sfsd --rescan` 才会删快照/增量段/标记并全量重扫。

| 场景 | 结果 |
|---|---|
| 1M 删 30% 后回收 | 锁外准备 337ms、锁内应用 3ms（原 496ms 全在锁内）；RSS 294 → 509MB（峰值），回收后 707002 节点、墓碑 0 |
| 202k 删 30% 后回收 | 锁外 43ms、锁内 1ms；RSS 67 → 105MB |
| 8 万文件涌入（溢出） | 灌完第一次查询 **65ms**（改逐路径前是 16296ms）；索引停在 60372 / 盘上 80100（丢事件不兜底，需人工 `--rescan` 修） |
| churn（4000 文件、删 2040） | HTTP 删除 **15ms/次**（改前 87–114ms，差在对账整个父目录）；t≈60s 回收，RSS 稳定 5.3MB；`txt` 总数 2360 自洽 |

**还卡在哪**：删除 15ms/次里绝大部分是同步写删除历史（`deleted.db` 的 sqlite 落盘），与索引无关；要更快只能改异步落库，但那样「删完立刻查历史」就不再保证了。溢出后的丢事件现在不自愈——这是选定的语义（不兜底），上线后靠人工 `sfsd --rescan` 补。

## 稳定性测试（soak，2026-12-10 首轮基线）

```bash
python3 soak.py --minutes 120 --reads 4 --churn 1000 --out soak.csv
```

2 小时连续读写（1 写 4 读 + inotify churn，202k 语料）：请求 828184、**错误 0**、线程恒 12、fd 8–18 摆动、p95 52ms→92ms；**RSS 153MB → 255MB**：

| 窗口 | 斜率 |
|---|---|
| 0–60min | 46 MB/小时 |
| 60–120min | 12.6 MB/小时 |
| 105–120min | 4.3 MB/小时 |

斜率在减速（逼近平台，`VmData 267MB > VmRSS 240MB` 指向分配器碎片）。当时「墓碑槽位永不回收」是结构性的（`src/node.rs:71 remove` 只翻 `alive`、`push` 永远追加），2026-12-10 已由后台回收线程补上，churn 实测见下。

**墓碑回收实测**（`churn.sh`：4000 个文件，删 2040 个让墓碑占存活 86%）：40 次 HTTP 删除平均 **15ms/次**（改逐路径前是 114ms/次，那段耗时全在同步对账父目录，与回收无关），回收发生在**写空窗后的独立线程**（t≈60s），日志「墓碑回收：4402 → 2362 个节点（释放 2040 个槽位）」，RSS 11944kB → 9960kB（2026-12-10 逐路径版实测 5088 → 5312kB），收完 `txt` 总数 2360 = 4000−2040+400，计数自洽。
同一轮 soak 暴露的部署约束：`mount` 根必须是挂载点（Go `isMountReady` 与 `src/server/mount.rs` 同语义，`/` 不算挂载），落在系统盘上会静默不索引；`normal` 根不要求挂载点（见上面的 `root-types.yaml`）。`static_dir` 必须指到真实前端目录。

**后续 2 小时 soak（2026-12-17，208k 语料，实验版 `trimHeap=true`，最终默认关闭）**：1,111,309 请求、错误 0、写后未索引即删 0，线程 15→15、fd 14→14；RSS 176MB → 258MB（峰值 266MB），p95 最大 80.6ms，线性斜率 15.0MB/h；回收后 `malloc_trim` 到 193MB，但主机 THP=always 时 khugepaged 约 8 分钟后又把 VmRSS 折叠回 ~253MB，故 `trimHeap` 最终默认 false。证据见 `docs/测试存档文件/2026-12-17-malloc_trim验证/说明.md`。

## 实测（2026-12-09，1M 节点 = 11111 目录 + 988889 文件，Debian 13 VM 4 核 7.9G）

| 指标 | 现在（两遍扫描 + 零分配 + 标记数组） | Go CSR | Go roaring |
|---|---|---|---|
| 建库 | **9.9s** | 13.2s | 22.6s |
| 建库后 RSS | **382MB** | 1454MB | 2150MB |
| 峰值 RSS | 555MB | – | – |
| 32 次冷查询 | **8ms**（均值 0ms，最慢 4ms） | 9463ms | 24703ms |
| 8 并发吞吐 | **7206/s** | 9600/s | 打死整机 |

内存组成：结构层约 67MB + 倒排 315MB（哈希键 42MB + 表项 42MB + 倒排 231MB）+ 每线程 4MB 候选标记数组（8 线程实测查询后 421MB）；gram 5,300,545，倒排条目 57,774,273。

查询路径不建任何中间位图：关键词本身是 gram 时直接取该 gram 倒排（免求交），否则用线程本地缓冲求交；取页对候选集做选择/排序后截断（`select_nth_unstable_by` + `sort_unstable_by`），不再扫描全库预排数组。

**总量正确性**：`sfs-index check` 用暴力 `to_lowercase().contains()` 扫全部名字与索引 `total` 逐项相等（部 70451、合同 70097、xlsx 141677、2021 299）。

## 读数字的方法

- **建库后 RSS**：对照 Go CSR 的 1,454MB 与 roaring 的 2,150MB。目标线 ≤750MB。
- **建库用时**：Go `IndexAll` = CSR 13,185ms / roaring 26,904ms（含 191MB 倒排构建）。目标线 ≤10s。
- **32 次冷查询**：Go CSR 9,463ms、roaring 24,703ms。目标线 ≤3,000ms。
- **最慢单次**：Go CSR 853ms（14.3 万命中的 `xlsx` 排序查询）。目标线 ≤300ms。
- **8 并发吞吐**：Go CSR 36.0 次/秒、roaring 直接打死整机。目标线 ≥60 次/秒。
- **峰值 RSS**：注意本实现的峰值包含「生成阶段」的临时对象；对拍时以「建库后 RSS」为准，峰值另记。

## 尚未实现

- 非缺口：`/filess/upload`、`mkdir`、`rename`、`recycle` 在 Go 服务层路由表（`main/main.go:530-540`）里也没有注册，Rust 与 Go 对这 4 个路径同回 404；它们不属于切换缺口，需要上传/回收站是另一个功能需求
- 迁移时解析 Go 的 `index.wal`（`sfs_migrate` 只读基线与增量段，非正常退出那一窗靠上线后对账补）
- 子树用「DFS 先序 id + 区间」替代链表遍历（`Engine::candidates` 里现在是真遍历子树）
- 时间窗按天分桶位图、`fileType` 以外的筛选维度位图化
- `Total` 在长关键词（>gram_max）时的 `contains` 复核

## 测试脚本

| 脚本 | 用途 | 状态 |
|---|---|---|
| `s3.sh` + `s3cmp.py` | 写路径语义对拍（18 用例，17/18 语义一致；唯一差异 `list.scanned`：Go 会计入未清理的幽灵子项，Rust 只数存活项） | 已跑 |
| `snap.sh` / `snap1m.sh` / `snap_watch.sh` | 快照冷/热/损坏/根不符、1M 热启动、watch+定时落盘 | 已跑 |
| `wal.sh` | WAL 崩溃恢复：建/删/改名 → `kill -9` → 重启重放 | 全绿 |
| `wal_test.sh` / `wal_tick_test.sh` + `churn_wal_test.py` | WAL 攒批与 100ms 定时落盘：事件批落盘、无事件时 0.3s 内落盘、churn CPU/文件、`kill -9` 后重放完整性 | 全绿 |
| `gramparity.sh` | 分词口径对拍：同一 tmpfs 语料、同一批关键词，Go 与 Rust 的 `total` 逐项比对（含跨 CJK/ASCII 的关键词） | 逐项一致 |
| `dltest.sh` / `mgtest.sh` | 增量段封存、到量合并成新基线 | 全绿 |
| `migdelta.sh` / `migdelta202k.sh` | `sfs_migrate` 读 Go 基线 + 增量段 | 全绿（202k：530ms，探针命中） |
| `s3diff.py` | 字段级 diff（`s3.sh` 两套输出对不上时用） | 已跑 |
| `gen_corpus.py` + `cmp_api.py` | 读路径集合对拍 | 已跑 |
| `smoke.py` | 端到端冒烟（30 断言） | 30/30 PASS |
| `churn.sh` | 4000 文件删 2040，看回收触发与 RSS | 全绿 |
| `overflow3.sh` | 8 万文件涌入逼出 inotify 溢出，确认「只报警不重建」 | 全绿（灌完查询 65ms；索引停在 60372/80100 属预期） |
| `mounttest.sh` | 两块 loop ext4 镜像，验挂载三分支（同盘重挂/换盘/卸载冻结） | 四段全过 |
| `mountsnap_test.py` | 启动时未挂载 `mount` 根保留快照节点（不扫底层目录/不监听），同盘挂回只重挂监听、换盘清空重扫，并验证重挂后新文件可搜 | VM 四阶段全过 |
| `sfs_compactbench 1000000 0.3` | 回收分段计时（锁外/锁内），纯内存不上盘 | 已跑 |
| `soak.py` | 长跑采样 + 斜率结论 | 2 小时跑完 |
| `kill9.py` | `kill -9` 打在 3s 刷盘窗口，查 integrity_check/重复行/重启可读（表名 `deleted_items`） | 3 轮 PASS（行数 0 属未提交窗口预期；已提交行另验：25 行保留、0 重复、重启可读） |
| `conc_rw.py` | 6 读 2 写，断言「删后 200ms 内必须搜不到」（抓缓存脏读） | PASS（60s，122917 请求，0 错，删后可见 0 超时） |
| `rescan_policy_test.py` | `.needs-rescan` 标记只保留不自愈：普通重启加载快照并保留标记，人工 `--rescan` 才删快照/增量段/标记并冷扫 | VM PASS |
| `preflight.py` | 上线前配置核对：按 `root-types.yaml` 检查（`mount` 根须挂载点、`normal` 根须目录存在）、`static_dir` 须含 `index-go.html` 或 `index.html` | 已通过（VM `PREFLIGHT-PASS`，2026-12-15） |
| `pstress.py` | 同口径压测：按 250ms 采样 `/proc/<pid>` 的 CPU 与 RSS/HWM，分 idle/query/churn 三段出 p50/p95/p99 | 已跑（见下「压测基线」） |
| ~~`loadgen/main.go`~~ | Go 压测客户端（keep-alive 连接池 + 8 协程 + 自带 churn），**已随 2026-12-19 Go 代码清理删除**；结果保留作历史记录 | 已跑（见下「换客户端重测」） |
| ~~`loadgen` 用法~~ | 原 `./loadgen -base <url> -workers 8 -secs 20 [-churn <dir> -rate 1000]`，输出 qps/p50/p90/p95/p99/max JSON；工具已删除 | — |
| `pstress.py` 对应脚本 | `pstress.py <base> <pid> <out_prefix> [idle query churn workers rate]`，`churn` 段在 `root/churnbench` 以 `rate` 文件/s 建空文件、满 500 删最老 | — |

## 待办（按优先级）

1. 隔离实验定性那 102MB：4 组 × 1000 次「建→可见→删」对照（新名字 / 同名复用 / 关历史 / 关 watch）。
2. ~~墓碑回收~~（已完成：stable id + 后台 `recycle_tombstones`）→ ~~回收 496ms 停顿~~（改为锁外 337ms/锁内 3ms）→ ~~删除 114ms 同步对账父目录~~（改为逐路径 O(1)，实测 15ms/次，余量在删除历史的 sqlite 落盘）。
3. 对拍 Go「删未索引路径」的语义（Rust 现在回 200 且不记历史）。
4. ~~跑 `kill9.py`、`conc_rw.py`~~（已完成：kill9 3 轮 PASS + 已提交行跨 kill -9 验证 PASS；conc_rw 60s 122917 请求 0 错）。

## 压测基线（207105 节点，4 核 VM，同语料同负载）

> ⚠️ 本表由 `pstress.py` 采集，**延迟列（query p50/p99、churn 期 p50/p99、churn 期吞吐）已作废**：它的读者是 8 个 Python 线程 + `urllib`，GIL 把请求串行化，p50 被钉在约 11ms（单线程 `curl` 命中缓存实测 0.25ms）。CPU/RSS 两列仍然有效（读的是 `/proc/<pid>`）。延迟请用下面的「换客户端重测」。

| 指标 | Rust | Go(CSR) |
|---|---|---|
| 稳态 RSS（idle） | 70MB | 301–342MB |
| 查询后 RSS | 130MB | 422MB |
| churn 峰值 RSS | 209MB | 444MB |
| 查询 CPU | 37% 单核 | 85% 单核 |
| query p50 / p99 | 6.7 / 16.9ms | 7.4 / 18.5ms |
| **churn 期 p50 / p99** | **52.7 / 156ms** | **27.9 / 118ms** |
| churn 期查询吞吐 | 145 次/s（8691/60s） | 259 次/s |

churn 段仍劣于 Go：写路径的锁粒度还没拆到 `event_upsert`（每个文件事件各拿一次写锁）。`GET /filess/stats` 可看 `wal{flushes,avgMs,maxMs}`、`cache{entries,bytes}`、`historyPending`。

### 事件路径 A/B（21000 节点 / 8 读者 / 1000 写每秒 / 各 20s）

**只在这条语料档位内比较**：churnbench 里 3353 个文件没进索引时 p50 是 7.6ms，进索引后同代码是 10.2ms，差 34% 全是语料差。**p50/p95/p99 三列由 `pstress.py` 采集，已被客户端钉平（见上一节警告），只能横向比版本，不能当服务端延迟。**

| 变体 | work/事件 | wait/事件 | p50 | p95 | p99 |
|---|---|---|---|---|---|
| 基线（两次写锁 + 整表清缓存） | 161 / 168µs | 143 / 136µs | 10.2 / 10.2ms | 20.8 / 21.1 | 27.6 / 28.4 |
| 只叶子快路径（按文件名失效） | 94 / 96µs | 205 / 201µs | 11.1 / 12.4 | 23.3 / 26.4 | 30.5 / 36.2 |
| 叶子 + 批尾缓存失效 | 68 / 65µs | 229 / 230µs | 10.1 / 10.8 | 21.0 / 22.2 | 28.0 / 29.3 |

结论：`workMs` 从 160µs 降到 95µs，但 `waitMs` 从 140µs 涨到 205µs（持锁变短后写者被 8 个读者反复插队）。批尾缓存失效没有额外收益，已删除。

### 换客户端重测（22.5k 节点，`loadgen` 8 协程 × 20s）

服务端真实延迟（两侧同一份语料、同一关键词集 `txt/xlsx/pdf/doc/合同/截图/日志`、limit=20）：

| 场景 | 服务 | qps | p50 | p95 | p99 | max |
|---|---|---|---|---|---|---|
| 纯查询 | Rust | 5003.6 | 1.135 | 4.075 | 6.740 | 30.35 |
| 纯查询 | Go(CSR) | 3636.3 | 1.744 | 5.138 | 8.042 | 28.91 |
| churn+查询 | Rust | 1119.5 | 5.643 | 15.237 | 22.219 | 71.20 |
| churn+查询 | Go(CSR) | 1186.1 | 5.245 | 16.849 | 25.179 | 72.38 |

纯查询 Rust 吞吐高 38%、p50 低 35%；**churn 期两者持平**——此前「churn 期 Rust 差 2.4×」是客户端瓶颈造成的假象，已撤回。churn 由客户端自己按 1000 文件/s 建文件（窗口 500 删最老），两侧完全同口径。
