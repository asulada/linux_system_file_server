# Rust 服务层设计（sfsd）

> 目标：把 Go 的 Gin 服务层整体换成 Rust 进程 `sfsd`，对外契约（端口、路由、JSON、token）与现有 Go 服务逐字段一致，切换时前端零改动。
> 索引核心复用 `rust/src/engine.rs`（已实测：1M 节点建库 9.9s、稳态 382MB、8 并发 7206 次/秒）。
> 索引层设计见 `docs/rust重写设计.md`，决策记录见 `docs/DECISIONS.md`。

## 1. 目标与非目标

**目标**
- 同一个 `go.yaml` 配置可直接驱动 `sfsd`；根路径的 `mount`/`normal` 模式放在首次启动自动生成的 `root-types.yaml`（`rootConfigPath` 可改），不需要手写第二份业务配置。
- `/filess/*` 12 条路由 + `/static/*` + `/` 的行为与 Go 版逐字段一致（含怪癖，例如无结果时 `offset=0,total=0`）。
- 与 Go 版 JWT 互通：两边签发的 token 互认可验。
- 查询带 5 分钟结果缓存与写时失效，等价于 `main/file_index.go:490 searchCache` + `CacheTTL = 5 * time.Minute`。

**非目标**
- 不保留 Go 版 `ngramBackend: sqlite` 与 `SFS_NGRAM_STORE=csr` 两套倒排后端，`sfsd` 只保留内存倒排（配置项存在但忽略，启动时 Warning）。
- 不重做快照格式：`index.db` / `index.wal` 仍按 Go 现有格式读写（阶段 2 用 Go 已导出的树文件对拍）。
- 不在阶段 1/2 引入异步运行时；HTTP 用 std `TcpListener` + 固定线程池（复用 `rust/src/pool.rs`）。

## 2. 契约（必须逐条复刻）

### 2.1 响应封套
所有业务响应 **HTTP 200**，体为：

```json
{"status": 200, "message": "登录成功", "data": "..."}
```

- `data` 为空时省略（`okRes` 用 `omitempty`）。
- 业务错误用 `status: 199` + HTTP 200（`ErrRes`，`main/api_util.go:39`）。
- 鉴权失败是**裸 401**，无 JSON body（`main/main.go:137 BasicAuthMiddleware`）。

### 2.2 鉴权
- 请求头 `token`（不是 `Authorization`），缺失或验签失败 → 401。
- HS256，claims：`{"user_id":1,"iss":"swagger.vip","exp":<iat+24h>,"iat":<now>}`。
- 密钥 = `go.yaml` 的 `jwtSecret`（`auth/jwt_util.go`）。
- 内部免 token 接口：`innerAddr`（默认 `127.0.0.1:9103`）只挂 `POST /filess/changed`。

### 2.3 路由表

| 方法 | 路径 | 鉴权 | 阶段 |
|---|---|---|---|
| POST | `/filess/login` | 否 | 1 |
| POST | `/filess/search` | 是 | 1 |
| GET | `/static/*filepath` | 否 | 1 |
| GET | `/` | 否 | 1 |
| POST | `/filess/list` | 是 | 2 |
| POST | `/filess/digest` | 是 | 2 |
| POST | `/filess/changed` | 是（内网免） | 2 |
| POST | `/filess/history` | 是 | 2（读）/ 3（写） |
| POST | `/filess/create` | 是 | 3 |
| POST | `/filess/delete` | 是 | 3 |
| POST | `/filess/deleteInvalid` | 是 | 3 |
| POST | `/filess/exportInvalid` | 是 | 3 |
| GET | `/filess/openUrl` | 是 | 3 |

> 范围说明：Go 服务层（`main/main.go:530-540`）同样没有注册 `/filess/upload`、`mkdir`、`rename`、`recycle`，两侧都返回 404；这不是切换缺口，不在本表内。

### 2.4 login
请求 `{"name":"admin","pwd":"admin"}`；三种结果：

| 条件 | status | message |
|---|---|---|
| 账号密码正确 | 200 | `登录成功`，data=token 字符串 |
| 密码错 | 401 | `用户名或者密码错误` |
| name 不是字符串 | 400 | `无效的用户名` |

### 2.5 search
请求：`{"key":["合同"],"sortBy":0,"sortOrder":0,"offset":0,"limit":20,"fileType":0}`

```go
SortBy    int // 0:时间 1:名称 2:大小
SortOrder int // 0:降序 1:升序
FileType  int // 0:全部 1:仅文件夹 2:仅文件
```

响应 `data`：

```json
{"results":[{"id":1,"name":"a.txt","size":10,"path":"/root/go/2/a.txt","modTime":1700000000,"isDir":false,"invalid":false}],"offset":0,"total":70451}
```

必须复刻的行为：
1. **分页跨两段**：结果按「目录段 + 文件段」拼接，`offset` 在两段之间连续编号（`main/file_index.go:590 paginate`）。
2. **无结果怪癖**：`results` 为空时返回 `offset=pageResult.Total, total=0`（`main/file_search.go:52`），即 `{"results":[],"offset":0,"total":0}`。
3. `offset >= total` 或 `limit <= 0` → 空数组 + 真实 `total`。
4. `id == 0`（root）不出现在结果里。
5. `modTime` 是 unix 秒。

### 2.6 结果缓存
- key：`kw1|kw2|…|sortBy|sortOrder`（`searchCacheKey`，`main/file_index.go:101`），**不含** offset/limit/fileType。
- 值：`{dirIDs, fileIDs, timestamp}`，TTL 5 分钟。
- 失效：写路径按 `id` 反查受影响 key 全部删除（`idToKeys`，`main/file_index.go:411-417`）。
- 后台清理：过期项随手清（Go 是 `lastClean` 节流）。

## 3. 阶段 1：HTTP 骨架 + login + search + 静态文件

**交付**：`sfsd` 二进制，监听 `19102`，与 Go 的 `9102` 并排；`/filess/login`、`/filess/search`、`/static/*`、`/` 可用。

**模块**

| 文件 | 职责 |
|---|---|
| `rust/src/bin/sfsd.rs` | 进程入口：读配置 → 走 `server::serve`；`-c/-l/-r/-t/--loose` |
| `rust/src/server/mod.rs` | `Config`、`serve()`（建索引 → 监听 → N 工作线程）、`route()` 分发、静态文件 |
| `rust/src/server/http.rs` | 最小 HTTP/1.1：请求行/头/体解析、`Content-Length`、`keep-alive`、8MB 体上限、裸 401 |
| `rust/src/server/auth.rs` | HS256 签发/校验（`sha2` + `hmac` + `base64`），与 Go 共用 `jwtSecret` |
| `rust/src/server/cache.rs` | `SearchCache`（`RwLock<HashMap<key, Arc<Cached>>>` + `by_id` 反查），key 与 Go 逐字节一致 |
| `rust/src/server/index.rs` | `Service`：建树、`path_of`、候选集 → 目录/文件两段排序 → Go 同构分页 |
| `rust/src/server/api.rs` | `login` / `search` 的请求解析与响应组装（含 Go 的两个怪癖） |

（原计划的 `router.rs`、`api_search.rs` 合并进了 `mod.rs`、`api.rs`；`index.rs` 是计划外新增的，
因为 Go 的「目录段在前、文件段在后」分页必须单独实现，`Engine::search` 的混合排序搬不过来。）

**要点**
- 索引是 `Arc<RwLock<Engine>>`：读路径拿读锁 + 线程本地 `Scratch`（`engine.rs` 已有）；写路径（阶段 2 的 watcher）拿写锁并 `cache.clear_for(id)`。
- `serde` 字段名严格按下表：`key/sortBy/sortOrder/offset/limit/fileType`；响应 `id/name/size/path/modTime/isDir/invalid/offset/total`。
- 路径穿越：`/static/*` 必须拒绝 `..`，只允许 `main/static` 下文件。
- 日志：沿用 `RUST_LOG` 风格自写分级输出，不引 `tracing`（少依赖）。

**新增依赖**：`serde`、`serde_json`、`sha2`、`hmac`、`base64`（阶段 1 全部，编译增量约 15 个 crate）。
**配置解析**：`serde_yaml` 读 `go.yaml`（字段用 `serde(rename_all = "camelCase")` 覆盖 `jwtSecret`/`innerAddr`/`historyEnabled` 等）。

**验收**
1. Go 签发的 token 能被 Rust 接受（`/filess/search` 200），Rust 签发的 token 能被 Go 接受。
2. 固定 200 条请求（40 关键词 × 5 组 offset/limit/fileType）两边响应 JSON 逐字段相等。
3. 缓存：同一请求连发 2 次，第 2 次 P99 < 1ms；改一个文件名后同请求结果变化（证明失效生效）。
4. 单查询延迟不高于 Go 版同口径。

### 3.1 对拍结果（2026-12-09，2 万节点样本）

样本：`/tmp/cmp/root`，40 个目录 × 2 层、20 000 个文件（中文名 + `Q20xx_` 前缀 + 6 种后缀），
Go 与 Rust 各起一份、同一 `go.yaml`，跑 13 组关键词 × 3 种 `fileType` × 3 组排序/分页 = 117 组请求：

- **结果集合（按 path 排序后比较）：117 组全部一致，total 全部一致。**
- 交叉验签：Go 签的 token 在 Rust 返回 200，Rust 签的在 Go 返回 200。
- 分页拼接：`limit=7` 逐页取到底，拼出的 784 条与一次性全量取回完全一致、无重复。
- 空页怪癖：`offset=999999` 两边都是 `total=0, offset=4757`（= 真实总数）。
- 无 token：两边都是裸 `401`。
- 延迟（20 000 节点，HTTP 往返含在内）：冷查询 200 次 Go 均值 1.33ms / Rust 0.96ms；
  热查询（命中缓存）Go 1.16ms / Rust 0.93ms；深翻页 `offset=4000` 两边都 < 2.3ms。

### 3.2 契约偏差（已实现或已知）

对拍前先读了 Go 的查询路径，发现三条**只有读了源码才知道**的规则，全部实现在 `keyword_is_strict`：

1. **关键词当成「一个 gram」整词查**。`main/file_index_csr.go:481` 是 `h := hashGram(kw)` 直接二分，
   不切块、不做子串校验；建库时却按 `splitRegexp = [^\p{L}\p{Nd}]+` 切块后取 1..10 字 gram。
   后果：跨切块的关键词（如 `Q2023`、`2023_`）在 Go 侧**永远 0 结果**，>10 字的关键词也是 0。
2. **查询不转小写**（建库转）。所以 `XLSX`/`D35` 在 Go 侧 0 结果，`xlsx`/`d35` 正常。
3. 多关键词里任何一个是「查不到的整词」，整次查询返回空（`main/file_index_csr.go:500` 直接 `return nil`）。

`strict_keywords`（默认 `true`）复刻上述行为；`sfsd --loose` 换成「小写 + 子串」语义，
能多命中（`Q2023`、`XLSX`、长关键词），代价是与 Go 的输出不再逐字节相同——**只在确定不切回 Go 时开**。

另外两处 Stage 1 无法闭合、需等阶段 2/3：

- 响应里的 `invalid` 恒为 `false`：Go 的 `Invalid` 标记由删除审计维护（阶段 3）。
- 根目录多一个节点：Rust 给每个 `roots` 建 1 个根节点（Go 直接以扫描起点为根），
  所以 `node_count` 比 Go 多 `len(roots)`；搜索结果里不会出现该节点（它的名字是绝对路径，不会命中关键词）。

## 4. 阶段 2：list / digest / changed / history(读) + watcher

**新增模块**

| 文件 | 职责 |
|---|---|
| `rust/src/server/api_tree.rs` | `list`（直系/递归、onlyDirs/onlyFiles、排序、分页）、`digest`（递归指纹，含目录自身） |
| `rust/src/server/api_change.rs` | `changed`（时间范围 + 子树过滤，时间参数宽容解析：unix 秒/毫秒/`2006-01-02 15:04:05`） |
| `rust/src/server/api_history.rs` | 只读查询 `deleted_items`（`rusqlite`，只读连接） |
| `rust/src/watcher.rs` | inotify（`libc` 直接调 `inotify_init1/add_watch`），事件 → `Engine::insert/remove` |
| `rust/src/snapshot.rs` | 读写 `index.db` / `index.wal`，格式与 Go `file_save.go` 一致 |
| `rust/src/delta.rs` | 增量快照链：`maxDeltaFiles`、`deltaMergeRatio` 合并策略 |

**要点**
- watcher 事件在**写线程**串行消费（单写者），批量 `Engine` 变更后统一 `cache.clear_for(受影响 id)`，避免每事件一次锁。
- 溢出对账：inotify 队列溢出（`IN_Q_OVERFLOW`）→ 触发全量对账（对应 Go `recoverIndexAfterOverflow`），期间索引标记为「对账中」，查询照常但缓存全清。
- 挂载状态采样：`mountCheckInterval` 秒一次 `statfs`，掉盘冻结索引、回盘重扫该根（对应 `isMountReady`）。
- `historyEnabled: false` 时 `/filess/history` 返回 503（与 Go 一致）。

**验收**
1. `list` / `digest` / `changed` 各 100 组请求两边逐字段相等。
2. watcher：脚本制造 1000 次 create/rename/delete，静置 5s 后两边「节点数、`total` for 10 个关键词、`index.db` 大小」一致。
3. 重启：`sfsd` 重启后 `index.db` 能被 Go 版加载，反之亦然（格式双向兼容）。
4. `historyEnabled:false` 时 history 返回 503。

## 5. 阶段 3：写操作 + 历史库写路径

**新增模块**

| 文件 | 职责 |
|---|---|
| `rust/src/server/api_write.rs` | `create`（目录/文件）、`delete`、`deleteInvalid`、`exportInvalid`（流式导出） |
| `rust/src/server/api_open.rs` | `openUrl`：按 `skip.replace`/`skip.urls` 拼 openlist 跳转链接 |
| `rust/src/history.rs` | `deleted_items` 写入：分组 + 3 秒静默批提交 + 进程退出 flush |

**必须复刻的语义**（这是本阶段全部风险所在）
1. `reason` 三态：`deleted`（真删）、`moved_out`（移走，不是真删）、`reconcile`（溢出对账发现磁盘已无）。同一操作在 inotify 里是 move 还是 remove+create 决定写哪条，写错会让下游误判。
2. 批提交：按 key 分组，静默 `3s` 落库（`main/file_history.go:41 histFlushSilence`），退出/根目录移除时强制 flush（`:369`）。
3. 时间参数：`start`/`end` 接受 unix 秒、毫秒、常见字符串，`RawMessage` 宽容解析。
4. 保留期：`historyRetentionDays`，每日 03:00 清理。
5. 表结构**完全复用** Go 的 schema（`main/file_history.go:102` `deleted_items`：`id,path,name,parent_path,is_dir,size,mod_time,mod_time_ns,deleted_at,reason` + 两个索引），保证外部查询工具不改。

**验收**
1. 对拍夹具先立起来：同一操作序列（create 20 → rename 5 → delete 5 → 触发溢出 → 重启 → 再删 3）分别喂 Go 与 Rust，`deleted_items` 按 `(path,reason)` 逐行 diff，`deleted_at` 容差 ±1s。
2. 批提交：删 100 个文件后立刻 `kill -9`，重启后已落库条数与「3s 静默后落库」口径一致（不丢已确认记录、不重复）。
3. `exportInvalid` 大文件（10 万条）流式输出不 OOM（峰值 RSS < 稳态 + 50MB）。

## 6. 对拍与切换

```
阶段 1: Go :9102  ← 反向代理/前端双发 →  Rust :19102   （只 diff，不切流量）
阶段 2: 同上 + 索引一致性断言（节点数、total、index.db 哈希）
阶段 3: 全链路 diff 通过后，nginx 把 /filess/* 切到 19102，Go 保留 2 周做回滚点
```

- 对拍脚本：`rust/tools/cmp_api.py`（同一请求体打两个端口，按 path 排序后比集合与 total，
  顺带跑分页拼接、空页怪癖、无 token 三条边界；造数脚本见同目录 `mkdata.py`）。
- 每阶段结束把结论追加到 `docs/DECISIONS.md`（含实测数字）。

## 7. 风险与回退

| 风险 | 影响 | 处置 |
|---|---|---|
| 阶段 3 语义对齐（reason/批提交/时间解析） | 历史记录错行，下游误判「真删」 | 先写对拍夹具，夹具不绿不开工 |
| inotify 事件洪峰（批量 rsync） | 索引漂移、对账耗时长 | 沿用 Go 的溢出阈值 + 全量对账；压测 100 万事件 |
| 快照格式双向兼容 | 回滚后 Go 读不了新库 | 阶段 2 起双写校验；格式变更即视为破坏性 |
| `keep-alive`/HTTP 细节与 Gin 不一致 | 前端连接复用行为变化 | 阶段 1 用 `wrk`/`hey` 做长连接压测，对比 Go |
| 依赖增长（`rusqlite` + `libc` + `serde_yaml`） | 编译时间、交叉编译复杂度 | 阶段 2/3 才引入；不接受动态链接 sqlite，用 `bundled` |

**回退**：`sfsd` 全程只监听 19102，Go 服务入口不动；任一阶段不达标即停在该阶段，不切流量。

## 8. 工作量估计

| 阶段 | 代码量 | 主要时间花在 |
|---|---|---|
| 阶段 1 | ~1500 行 | HTTP 细节、JWT 互通、缓存失效、JSON 逐字段对齐 |
| 阶段 2 | ~1700 行 | watcher 状态机（溢出/挂载/对账）、快照格式兼容 |
| 阶段 3 | ~1500 行 | 历史批提交语义、导出流式、写路径并发 |
| 对拍夹具 | ~400 行 | 三套 diff 脚本 + 造数脚本 |
