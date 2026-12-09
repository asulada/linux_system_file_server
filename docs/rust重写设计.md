# Rust 重写设计

> 状态：设计稿（2026-12-08）
> 前置阅读：`docs/DECISIONS.md`（1M 节点实测：CSR 2.15GB / 18s 建库 / 32 次冷查询 9,463ms / 8 并发 36 次每秒）
> 本文回答一个问题：**如果要用 Rust 重写，怎么设计才不至于白干。**

## 0. 结论先说

1. **重写的理由不能是「快 2 倍」**。实测已经证明：最贵的路径（`sortResults` 100 万命中的 2.6s）是**数据结构选错**造成的 4000 万次 `map` 查找，跟 GC 无关；换语言顺手能修掉，但留在 Go 里也能修掉（见 `docs/内存优化计划.md`）。
2. **能作为理由的是三条**，按可信度排序：
   - **部署形态**：要跑在 512MB–1GB 的容器里。Go 的 CSR 稳态已经 1.45GB（RSS 2.15GB），要压到 600MB 只能靠 `GOMEMLIMIT` 换来 43 次 GC、+52% 单请求 CPU（实测），Rust 不需要付这笔税。
   - **治理强制**：不想再靠 code review 拦住「顺手写个 map」的回归。Rust 的借用检查让 SoA/arena 成为自然写法。
   - **单机内存密度**：一台机器要装 500 万–1000 万节点而不是 100 万。
3. **如果这三条都不成立，默认选择是不重写**，继续把 `sortResults` / `Nodes` 布局按计划优化。本文档的价值在于：真要做的时候，不用从零开始论证。

## 1. 现状盘点

`main/*.go` 共 8,902 行，单 package，全局变量承载状态（`Nodes`、`PathHashIdMap`、`TreeMap`、`Store`、`TimeIdx` 等）。

| Go 文件 | 行数 | 职责 | Rust 归属 |
|---|---|---|---|
| `main/file_watcher.go` | 1,816 | 全量扫描、inotify 监听、事件合并、对账、`UpsertDir` | `watch/` |
| `main/ngram_sqlite.go` | 1,152 | SQLite 版 n-gram 倒排（可选后端） | `index/sqlite.rs` |
| `main/file_save.go` | 877 | 快照落盘/加载、WAL、checkpoint | `persist/snapshot.rs`、`persist/wal.rs` |
| `main/file_index.go` | 765 | 内存 roaring 倒排、`Search`、`sortResults` | `index/mem.rs`、`query/` |
| `main/file_index_csr.go` | 647 | CSR + PFor 倒排后端（新） | `index/csr.rs` |
| `main/file_history.go` | 574 | 删除历史库（SQLite）、`historyRow/Group` | `history/` |
| `main/main.go` | 549 | 配置、路由、中间件、启动流程 | `main.rs`、`server/` |
| `main/file_tree.go` | 473 | `ListDir`、`DigestDir` | `query/list.rs` |
| `main/file_delta.go` | 442 | 增量快照（脏集合/删除集合） | `persist/delta.rs` |
| `main/file_change.go` | 372 | 目录时间范围变更查询 | `query/change.rs` |
| `main/file_entity.go` | 217 | `FileNode`、`IsDirMask`、全局状态 | `model/node.rs` |
| `main/file_string_store.go` | 210 | 字符串池（`Vec<u8>` + `(off,len)`） | `model/store.rs` |
| `main/file_sort.go` | 193 | `TimeIdx/SizeIdx/NameIdx` 预排数组（**当前无人调用**） | `index/order.rs` |
| `main/file_search.go` | 123 | 搜索请求/响应结构体 | `api/search.rs` |
| 其他 | 276 | `api_util`、`file_task`（定时持久化）、`pprof_debug` | 分散 |

依赖：gin、roaring v1.9.4、ncruces/go-sqlite3(wasm，因为纯 Go 无 cgo)、zap、viper、fsnotify（间接）、golang-jwt、lumberjack。

## 2. 目标与非目标

### 2.1 目标（1,000,000 节点、4 核/8GB 为验收基座）

| 指标 | 现状 | Rust 目标 | 依据 |
|---|---|---|---|
| 稳态 RSS | 2,150MB | **≤ 750MB** | 倒排 252MB + SoA 节点 40MB + 字符串池 80MB + 余量 |
| 建库（全量扫描+建倒排） | 18s | ≤ 10s | rayon 并行建倒排；无 GC 辅助开销 |
| 32 次冷查询合计 | 9,463ms | **≤ 3,000ms** | 修掉 `sortResults`（top-K / 预排数组）+ 无 map 查 |
| 最慢单次 | 853ms | ≤ 300ms | 同上 |
| 8 并发吞吐 | 36.0 次/秒 | ≥ 60 次/秒 | 4 核打满（现状只用 2.83 核） |
| p95（8 并发） | 1,300ms | ≤ 700ms | |
| 空闲 CPU/GC | 0% / 0 次 | 0% / 不适用 | 纯内存、无后台任务 |
| 内存确定性 | 受 GC 目标影响，OOM 曾把整机打死（anon-rss 3,889,808kB） | 硬上限，不抖 | arena 预分配 + 显式回收 |

### 2.2 非目标

- 不改 API 契约。12 个端点（`/filess/search|list|digest|changed|history|create|delete|deleteInvalid|exportInvalid|openUrl|login` + `/static`、`/`）的路径、字段名、错误码保持兼容。
- 不做分布式。单进程单机，节点上限 500 万。
- 不改 `go.yaml` 配置键名（Rust 侧按同名键读，`serde` 用 `alias`）。
- 不追求「Rust 全生态」：能沿用 SQLite 就沿用，不为了纯 Rust 去换存储引擎。

## 3. 总体架构

```
                 ┌──────────────────────────────────────────────┐
   HTTP (axum)   │  api/  路由 + 鉴权 + 请求校验 + 序列化        │
                 └───────────────┬──────────────────────────────┘
                                 │ 只读 Arc<IndexSnapshot>
                 ┌───────────────▼──────────────────────────────┐
                 │  query/   search · list · digest · change    │
                 │           top-K / 预排数组 / 位图求交         │
                 └───────────────┬──────────────────────────────┘
                                 │
        ┌────────────────────────▼─────────────────────────┐
        │  index/   倒排（1..10 gram）+ 目录树 CSR + 排序数组 │
        └───────┬────────────────────────────┬─────────────┘
                │                            │
      ┌─────────▼─────────┐        ┌─────────▼──────────┐
      │ model/  SoA 节点   │        │ persist/  快照+WAL  │
      │ 字符串池 arena     │        │ mmap 直读 / CRC32C │
      └─────────▲─────────┘        └─────────▲──────────┘
                │                            │
      ┌─────────┴────────────────────────────┴─────────┐
      │  watch/  inotify 事件 → 批量 apply → 版本号+1   │
      └────────────────────────────────────────────────┘
```

**进程模型**：单进程。tokio 多线程 runtime 跑 HTTP；写路径（扫描/事件）在独立 `std::thread` 上，通过 channel 提交变更批；倒排重建用 rayon 线程池。三者共享 `ArcSwap<IndexSnapshot>`。

**关键决策：读路径不持锁。** 写者构建新快照（或就地改 + 版本号），读者 `load()` 拿一个 `Arc`，全程无锁、无阻塞。代价是写者需要「改副本」或「分片锁」——见 §4.6。

## 4. 核心数据结构

### 4.1 节点：SoA + 数组下标即 id

Go 现状：`map[uint64]FileNode`（1M 条目，map 开销 + value 拷贝，估上百 MB），`FileNode` 里 8 个字段。Rust：

```rust
pub struct NodeStore {
    // 所有字段按列存，遍历一个字段时不把整条 96 字节拖进 cache
    parent:   Vec<u32>,   // 0 = 根
    size:     Vec<i64>,
    mtime:    Vec<i64>,   // 秒
    mtime_ns: Vec<i64>,
    name:     Vec<(u32, u16)>, // (offset, len) 指向字符串池
    path:     Vec<(u32, u16)>,
    flags:    Vec<u8>,    // bit0 = is_dir, bit1 = invalid
    // 空槽回收
    free:     Vec<u32>,
    len:      usize,
}
```

- **id 就是下标**（`u32`，上限 42 亿），`IsDirMask` 那套 `1<<63` 位技巧取消——目录标志独立成 `flags` 位，避免每个读取点都要 `&^ IsDirMask`。
- **路径去重**：现状每个节点都存完整路径字符串（1M 节点平均 60B ≈ 60MB）。Rust 侧改成「父 id + 名字」重建路径（`list`/`search` 输出时按需拼），只在 `PathHashIdMap` 里保留全路径哈希。省 60MB，代价是输出时做一次拼接（每个结果 <1µs）。
- 删除用 free list，`compact()` 在空闲率 >30% 时重建（重建是 O(n) 且会移动 id——所以 id 对外的 `SearchResult.ID` 要换成稳定代号，见 §7.3）。

### 4.2 目录树：CSR 替代 `map[uint64]map[uint64]struct{}`

现状 `TreeMap = make(map[uint64]map[uint64]struct{}, 50000)`：每个「父子关系」约 48B 开销，100 万节点 ≈ 48MB，且每次 `ListDir` 要 map 迭代 + 排序。

Rust：

```rust
pub struct ChildIndex {
    offsets: Vec<u32>,  // len = 节点数 + 1
    children: Vec<u32>, // 按 parent 分组、组内按 (mtime_desc, id) 预先排好
}
```

- `children(parent)` = `&children[offsets[p]..offsets[p+1]]`，零分配、天然有序 → `ListDir` 免排序。
- 缺点：增删要移动数组。对策：**不即时维护**，改为 `dirty_dirs: HashSet<u32>` + 查询时对脏目录二分插入/标记删除，后台每 30s 或脏目录超 1 万个时重建一次 CSR（1M 节点重建约 40ms）。

### 4.3 倒排：1..10 gram → 位图

现状 CSR 后端 252MB / 1M 节点，是内存大头。Rust 有三个选项：

| 方案 | 体积（估） | 查询 | 结论 |
|---|---|---|---|
| A. `croaring`（CRoaring C 绑定） | ≈ Go roaring 的 0.7–0.9 | 链式 AND，与现状同构 | **推荐起步**，行为最接近已验证实现 |
| B. `fastbit` / 自研 roaring | 同量级 | 纯 Rust，无 C 依赖，SIMD 求交好写 | 次选，编译简单 |
| C. 全套 tantivy（FST + bitpacked postings + TopDocs collector） | 可能更小（低 df gram 用 bitpack 而非容器） | 需要 `NgramTokenizer`，substring 语义要自己兜 `strings.Contains` 验证 | **方案 B 级备选**，一次性拿到成熟 top-K 与 mmap |

起步选 A，理由：现有 CSR 后端的行为边界（32 位 id、PFor overlay、`csrCompactionThreshold=100000`）已经实测过了，换实现只换库不换语义，回归面最小。若后续要做 1000 万节点，再评估 C。

id 用 `u32`（CRoaring 原生 32 位）：1M 节点从 `u64` 减半，位图体积同比降。

### 4.4 排序：预排数组 + 位图过滤，而不是 `sortResults`

这是性能最大的一笔，且**与语言无关**，但 Rust 里更该顺手做掉：

```rust
pub struct OrderIndex {
    by_mtime: Vec<u32>,  // 降序：(mtime, mtime_ns, id) 三级键
    by_size:  Vec<u32>,
    by_name:  Vec<u32>,
}
```

`search` 流程：取命中位图 → 按 `sortBy` 选一个预排数组 → 从头扫，`bitmap.contains(id)` 为真就收，凑够 `offset+limit` 停。

- 全命中取第一页：**扫 20 个元素**（现状是 100 万条全排序 2.6s）。
- 命中率 p 时扫描长度 ≈ `(offset+limit)/p`。
- 深分页（offset=10 万）退化 → 用「预排数组 + 秩表」或直接接受（现状全排序 2.6s，退化也远快于此）。
- 维护：写路径更新 mtime 时要动数组。对策同 §4.2——脏标记 + 后台重建，或对 mtime 变化的节点单独维护一个小的「新近变更环」，查询时先并这个小环（1000 条以内，排序成本可忽略），再扫主数组并跳过已并入的 id。

#### 4.4.1 `Total` 与「目录/文件」拆分不能靠遍历

现状 `main/file_index.go:554-583` 的三步都是无用功：`:554-562` 把位图展开成 100 万个 `uint64`；`:566` 全排序（比较函数每次 2 次 `Nodes[]` map 查 ≈ 4000 万次 = 2.6s）；`:574-583` 再遍历 100 万条分 `dirIDs`/`fileIDs`（又 100 万次 map 查）；而 `:578 paginate` 只取 20 条。

改成「扫+停」后 `len(out)` 只有 20 条，**`Total` 不能再从它数出来**，必须：

- 命中总数 = `hit.GetCardinality()`。严格说这是 **O(容器数)** 而非 O(1)：`roaring.go:1010-1016` 是 `for _, c := range containers { sum += c.getCardinality() }`；容器内部成本分三种——`arrayContainer` 是 `len(content)`（真 O(1)）、`bitmapContainer` 是维护好的 `cardinality` 字段（O(1)）、`runContainer16` 源码注释写着 `// have to compute it`，现场求和各连续段长度（O(run 数)）。对本文的 1M 位图，容器数最多 2 个（见下条），故实测等价于常数。
- 目录数：**不要试图按 key 取单个容器**（roaring64 无此公开 API）。做法是维护一张全局目录位图 `dirs`，用 `hit.AndCardinality(dirs)`（`roaring64.go:551`，无分配、容器级求交 + popcount）拿目录数，文件数 = 总基数 − 目录数。结构上确实有个巧合可依赖（目录 id 带 `IsDirMask = 1 << 63`，`roaring64` 按高 32 位分容器，故目录 id 的高 32 位恒为 `0x80000000`、文件恒为 `0`，整个索引进 2 个容器），但 `AndCardinality` 不依赖这个巧合，将来换 id 编码也不会失效。
- 该"常数"会失效的场景：id 若是哈希值（如 `PathHashIdMap`），会散布在大量高 32 位桶里，容器数可达上万，此时基数求和不再廉价。
- 过滤叠加会放大扫描长度：`fileType=仅文件夹` 且目录占比 1% 时，凑 20 条要扫 2000 个元素，最坏 O(N)。解法是**给目录单独一份预排数组**（只含目录 id），使「仅文件夹 + 最新在前」的密度回到 100%。

### 4.5 字符串池

```rust
pub struct StrArena { data: Vec<u8>, /* 只追加 */ }
```
与现状 `StringStore` 同构（`(u32 off, u16 len)`）。`compact()` 语义保留。注意 1M 节点名字+路径 ≈ 80MB，Rust 侧因为路径改为按需拼接，实际只存名字 ≈ 25MB。

### 4.6 并发：读无锁、写分片

三种候选：

| 方案 | 读 | 写 | 内存 | 选择 |
|---|---|---|---|---|
| `RwLock<Index>` | 有锁，8 并发下读者互相排队 | 简单 | 1× | 够用但不理想 |
| `ArcSwap<Snapshot>` 全量双写 | 无锁 | 每次写要深拷贝整份索引 | 2×（2.15GB → 不可接受） | 否 |
| **分片 + 只读视图** | 只读引用 | 写者持分片锁 | 1× | **推荐** |

推荐做法：节点/字符串池/倒排各自 `RwLock`，但**查询只取一次读锁**（在请求入口统一 `read()`，全程持有，因为查询是纯读且耗时 <1s）。真正的并发瓶颈在「8 并发 + 长读锁 vs 监听写」——对策：写路径把变更攒成批（现状已有批量 apply），每批只持锁 1–5ms；若出现写饥饿，改用 `left-right`（读者永远无锁，写者发布新版本，内存 1.05×）。

### 4.7 内存预算（1M 节点）

| 项 | 估算 |
|---|---|
| 倒排（croaring，32 位 id） | 180–230MB |
| NodeStore SoA（7 列 × 1M × 4–8B） | 40MB |
| 字符串池（仅名字） | 25MB |
| 目录树 CSR | 8MB |
| 三个预排数组（u32） | 12MB |
| 索引结构本身（gram 表等） | 20MB |
| 运行时 + HTTP + 缓冲 | 30MB |
| **合计** | **≈ 320–370MB 常驻；峰值含查询瞬时 ≤ 500MB** |

这是「≤750MB」目标的依据，也是 §0 说「600MB 不是抖出来的」的来源。

## 5. 持久化

### 5.1 格式

现状：`IndexMagic = "IDXGO126"`、`IndexVersion = 2`、快照头 50B（含 `ModTimeNs`）、WAL 记录 42B、1M 节点全量约 130MB、增量 delta + 定期 merge（`maxDeltaFiles`、`deltaMergeRatio=4`）。

Rust 侧：

- **快照**：`mmap2` 直读，零拷贝反序列化（`rkyv` 或手写 header + 定长数组）。段布局：`header | nodes(SoA 列) | strings | gram 表 | postings`。每段带 `offset/len/crc32c`，坏段可单独拒绝。
- **WAL**：append-only + 每条 `crc32c` + `len` 前缀，重放时遇到坏尾就截断（现状 Go 侧同样思路）。`fsync` 策略：默认每批一次（可配 `walSyncMode: batch|never`）。
- **不兼容 Go 格式**：`IDXGO126` 与 Rust 格式互不识别。提供 `sfs-migrate` 单向读取 Go 快照 + WAL，输出 Rust 格式；迁移后 Go 版本启动会视为 magic 不匹配自动冷启动——不会静默读错。

### 5.2 崩溃一致性

Go 侧靠「WAL 追加 + checkpoint 重写全量」。Rust 侧相同，但加两条：
- 快照写入到 `xxx.tmp` 再 `rename`（`file_save.go` 现状是否已这样做需在实现时确认），避免半截文件。
- 启动时若检测到 `snapshot.crc` 与文件不符，降级到「快照 + delta 链 + WAL」逐个重放，全部失败才冷启动全量扫——现状是 magic 不匹配直接全量重扫，1M 节点要 18s，值得做得更细。

## 6. 监听与增量

- `notify` crate（inotify 后端）替代 `fsnotify`；事件集对齐 `watchMask`：`IN_CLOSE_WRITE | IN_CREATE | IN_DELETE | IN_MOVE | IN_DELETE_SELF`，`IN_ATTRIB` 仍可配（默认关，理由见 `main/file_entity.go:38-46` 的实测：500 次 chmod 产生 500 个事件、真实变更 0）。
- **事件合并**：rename 会产生 `MOVED_FROM/MOVED_TO` 对，现状靠 `MoveEvent` + 过期时间配。Rust 用一个 `HashMap<(cookie), PendingMove>` + 100ms 超时冲刷，性能与现状同构。
- **批量 apply**：读事件 → 组批（上限 5000 或 20ms）→ 一次持写锁应用 → 版本号 +1。
- **对账**：保留现状定时全量对账（`mountCheckInterval` 与挂载点就绪检查 `isMountReady` 不能丢——挂载未 ready 时全量扫会把整棵树当删除）。

## 7. HTTP / API

- **axum 0.8** + `tokio`；比 actix-web 编译快、与 `tower` 中间件生态好接。
- 中间件：请求耗时日志（对齐 `TimingMiddleware`）、JWT/BasicAuth（`jsonwebtoken`）、panic 捕获（`CatchPanicLayer`）。
- 序列化：`serde_json`；`SearchResult` 字段名与 Go 的 json tag 逐一对齐（`id/name/size/path/...`）。
- **7.3 id 稳定性**：Go 的 `id` 是持久 id（`IsDirMask` 高位区分目录）。Rust 若用数组下标当 id，`compact()` 后会变——对策：对外 id 保留一份 `stable_id: Vec<u64>` 映射（或者干脆沿用 Go 的 id 分配器语义，用 `u64` 但把目录位搬到 `flags`），保证前端拿到的 id 跨重启有效。**这一条必须在 M1 定下来，晚了要改前端。**
- JSON 生成：1M 命中的响应不做（现状 `maxListCollect` / `maxListLimit` 已限流）；搜索结果 `limit` 上限沿用。

## 8. 可观测性

现状缺口（已确认）：**没有任何进程级 CPU 监控**，只有接口耗时日志 + 可选 pprof。
Rust 侧一次性补齐：
- `tracing` + `tracing-subscriber`（JSON 输出，字段对齐 zap）；
- `metrics` + `metrics-exporter-prometheus`，暴露 `/metrics`：RSS、倒排构建进度、索引版本、各端点 QPS/p50/p95、写锁等待时间；
- 结构化慢查询日志（>500ms 打 `sortBy/命中数/扫描长度`）。

## 9. 迁移路线（四阶段，可回退）

| 阶段 | 内容 | 出口条件 | 估时 |
|---|---|---|---|
| **M0 地基** | Cargo workspace、`sfs-migrate`（读 Go 快照）、基准脚本移植（`/opt/sfs-run/cpu2.sh`、`conc.sh` 原样可用） | 能加载 Go 产出的 1M 快照，节点数一致 | 1 周 |
| **M1 只读** | `model` + `index/csr` + `query/{search,list,digest,change}` + axum 路由（只读端点） | 影子对比：同一查询集结果与 Go **逐字节一致**；32 次冷查询 ≤3s | 2–3 周 |
| **M2 写入与持久化** | `watch` + `persist`（快照/WAL/delta）+ 增量 apply | 1M 树随机 1 万次增删改后，与 Go 侧索引 diff 为空 | 2–3 周 |
| **M3 写端点与历史** | `create/delete/deleteInvalid/exportInvalid/openUrl` + `history`（`rusqlite` bundled） | 端点回归全绿 | 1–2 周 |
| **M4 灰度** | 双进程并存：Go 在前面收请求，按比例镜像到 Rust，对比延迟与结果；稳定后切流 | 7×24 跑一周无差异；回退 = 改 nginx 上游 | 1 周 |

**并行验证手段**：M1 起就做「双跑对比」——同一棵 1M 测试树，Go 与 Rust 各起一个实例，用同一批请求打，比较 `(命中 id 集合, 排序, 分页)`。任何不一致都当 bug，不解释为「实现自由」。

## 10. 风险清单

| 风险 | 说明 | 缓解 |
|---|---|---|
| **Rust 版可能更慢** | 借用检查逼迫的拷贝、`Arc` 原子引用计数、mmap page fault 都可能吃掉收益。位图求交若用 `croaring` 的 C ABI，跨语言调用开销在 32 位小位图上反而明显 | M1 出口就是硬基准，达不到 ≤3s 就停下来重新评估，不进入 M2 |
| **倒排体积不如预期** | Go 的 CSR+PFor 已做过压缩，CRoaring 未必更小；gram 表本身（1..10 gram，中文单字组合爆炸）可能才是大头 | M0 用 Go 快照量出「gram 表 vs postings」各占多少，再定 §4.3 选型 |
| **写路径复杂度爆炸** | 预排数组 + CSR 目录树 + 位图三者都要在写路径维护，一致性问题比 Go 的 map 版多 | 统一「脏集合 + 后台重建」，禁止在写路径做 O(n) 操作；用 proptest 做随机增删后的一致性校验 |
| **id 稳定性** | §7.3 | M1 前定案 |
| **人力** | 8,902 行 Go → 估 10k–13k 行 Rust（含测试 1.5×）。熟悉 Rust 的 1 人 7–10 周；不熟悉 3–4 人月 | 先做 M0/M1 探路，用实测决定是否投 M2 |
| **生态缺口** | ncruces/go-sqlite3 是 wasm 版（为避开 cgo）；Rust 用 `rusqlite` + `bundled` 直接上 SQLite C，反而更简单，但二进制变大 | 可接受 |

## 11. 工作量汇总

- M0–M1（能跑、能对比）：**3–4 周**，产出一个可判断「值不值得继续」的结论。
- M0–M4（能替代）：**7–10 周**（1 人全职、熟悉 Rust）。
- 之后 6 个月：内存/延迟调优、500 万节点验证。

**建议**：只批准 M0–M1。用 3–4 周换一个「Rust 到底能不能到 3000ms / 600MB」的确定答案，比直接投 2 人月赌一个语言要好。

## 12. 附：与 Go 侧并行要做的事

无论是否重写，下面两条在 Go 侧都该做，且做完会让重写的收益上限从 2× 掉到 1.2×——这不是阻止重写，而是让「重写的理由」只剩部署形态和治理：

1. `sortResults`（`main/file_index.go:666`）改成预排数组扫 + top-K。
2. `Nodes` map 换 SoA 数组（id 当索引），`TreeMap` 换 CSR。

做完再看：如果 1M 节点到 3s/32 次、RSS 仍 2.1GB 且必须跑进 1GB 容器，那重写的理由就干净了。
