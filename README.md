# System File Server

一个基于 Go 语言开发的Linux高性能文件系统索引和搜索服务器，支持实时文件监控、全文搜索和 Web 界面管理（web访问 http://localhost:9102/）。

## 功能特性

- 🚀 **高性能索引**: 使用内存映射和优化的数据结构实现快速文件索引
- 🔍 **智能搜索**: 支持关键词分词搜索、高亮显示和模糊匹配
- 👁️ **实时监控**: 基于 inotify 的文件系统实时监控，自动更新索引
- 💾 **持久化存储**: 支持索引数据持久化和 WAL（Write-Ahead Logging）日志
- 🔐 **JWT 认证**: 基于 JWT 的用户认证机制
- 🌐 **Web 界面**: 提供美观的 Vue + Element UI 前端界面
- 📊 **文件管理**: 支持文件删除、无效文件导出等功能
- 🕒 **变更检测**: 按目录 + 时间范围查询变更、列目录子项、目录指纹对比（可检出删除）
- 🗑️ **删除历史**: 删除/移出记录落 SQLite（默认关闭，`historyEnabled: true` 开启），可跨重启按时间窗、子树、类型查询
- ⚡ **并发处理**: 支持并行扫描和多线程索引构建

## 技术栈

### 后端
- **Go 1.25.7** - 编程语言
- **Gin** - Web 框架
- **Viper** - 配置管理
- **Zap** - 高性能日志库
- **JWT** - 身份认证
- **Roaring Bitmap** - 高效的位图索引
- **inotify** - Linux 文件系统监控

### 前端
- **Vue 2.7.10** - 前端框架
- **Element UI 2.15.10** - UI 组件库
- **Axios** - HTTP 客户端

## 项目结构

```
system_file_server/
├── auth/                    # 认证模块
│   └── jwt_util.go         # JWT 工具类
├── logger/                  # 日志模块（可独立复用）
│   ├── log_config.go       # 日志初始化与按天滚动
│   ├── log_config_test.go  # 单元测试与基准
│   └── README.md           # 本包的独立文档（随包复用）
├── main/                    # 主程序
│   ├── main.go             # 入口文件和路由配置
│   ├── file_entity.go      # 文件实体定义
│   ├── file_index.go       # 索引管理
│   ├── file_search.go      # 搜索逻辑
│   ├── file_sort.go        # 排序算法
│   ├── file_save.go        # 数据持久化
│   ├── file_string_store.go # 字符串存储
│   ├── file_task.go        # 任务处理
│   ├── file_watcher.go     # 文件监控
│   └── api_util.go         # API 工具函数
├── static/                  # 静态资源
│   └── index-go.html       # 前端页面
├── target/                  # 编译输出目录
├── go.yaml                  # 配置文件
├── go.mod                   # Go 模块依赖
└── go.sum                   # 依赖校验文件
```

## 快速开始

### 环境要求

- Go 1.25.7 或更高版本
- Linux 系统（使用 inotify 进行文件监控）
- 足够的内存用于索引存储

### 安装步骤

1. **克隆项目**
```bash
git clone <repository-url>
cd system_file_server
```

2. **安装依赖**
```bash
go mod download
```

3. **配置参数**

编辑 `go.yaml` 文件：

```yaml
# 日志配置
log:
  level: info                    # 日志级别: debug, info, warn, error
  filename: ./logs/default.log   # 日志文件路径
  maxsize: 100                   # 单个日志文件最大大小 (MB)
  maxbackups: 3                  # 日文件保留份数（与 maxage 同时生效，谁更严听谁）
  maxage: 30                     # 日文件保留天数
  isstacktrace: true             # 是否记录堆栈信息
  isstdout: true                 # 是否输出到控制台

# 需要索引的根目录列表
roots:
  - /root/go/2
  - /root/go/5

# 排除的文件后缀
excludeSuffix:
  - .log
  - .torrent
  - .llc
  - .swp
  - .swx
  - "4913"
  - "~"

# 索引数据库路径
dumpPath: ./index.db

# 管理员账号
account: admin
password: admin

# JWT 密钥（生产环境请修改）
jwtSecret: your-super-secret-key-here-2024

# WAL 日志配置
walPath: ./index.wal
wALThreshold: 100  # WAL 文件大小阈值 (MB)

# 内部接口（免 token）监听地址，默认只监听本机；置空则不启动
# 需要被容器/其他机器调用时改成 0.0.0.0:9103 并限制来源 IP
innerAddr: 127.0.0.1:9103

# 是否监听 IN_ATTRIB（chmod / chown / utimensat），默认 false
# 打开后能感知"只改时间戳不改内容"的操作（rsync -t、tar 解包回写时间），
# 代价是 chmod -R / rsync --perms 会成倍放大事件量，详见下文"事件量"说明
watchAttrib: false

# 增量快照合并：delta 总量超过基线的 1/N 就合并（默认 4，即 1/4）——这是主判据
deltaMergeRatio: 4
# 增量文件数硬上限，安全阀（默认 64）：只在体积判据一直没触发时兜底
maxDeltaFiles: 64

# 挂载状态采样周期（秒），默认 60
# 只影响"盘挂回来之后最多多久把监听接上"；卸载瞬间的索引冻结是事件驱动的，不受它影响
# 挂网络盘、要求恢复更快时可调小到 10；本地盘用 60 就够
mountCheckInterval: 60

# 倒排索引后端：memory（默认，内存位图）| sqlite（落到磁盘，重启免重建）
ngramBackend: memory
ngramPath: ./ngram.db
```

4. **运行服务**
```bash
go run main/main.go
```

5. **访问应用**

打开浏览器访问: `http://localhost:9102/`

默认登录账号:
- 用户名: `admin`
- 密码: `admin`

### 编译部署

**Linux 编译:**
```bash
GOOS=linux GOARCH=amd64 go build -o target/system_file_server_linux main/main.go
```

## API 接口

### 认证接口

#### 登录
- **URL**: `/filess/login`
- **方法**: `POST`
- **请求体**:
```json
{
  "name": "admin",
  "pwd": "admin"
}
```
- **响应**: 返回 JWT Token

### 文件搜索接口

#### 搜索文件
- **URL**: `/filess/search`
- **方法**: `POST`
- **认证**: 需要 JWT Token
- **请求体**:
```json
{
  "offset": 0,
  "limit": 10,
  "key": ["keyword1", "keyword2"],
  "sortBy": "time"
}
```
- **响应**: 返回搜索结果列表

### 文件管理接口

#### 创建虚拟文件
- **URL**: `/filess/create`
- **方法**: `POST`
- **认证**: 需要 JWT Token
- **请求体**:
```json
{
  "names": ["filename1", "filename2"]
}
```

#### 删除文件
- **URL**: `/filess/delete`
- **方法**: `POST`
- **认证**: 需要 JWT Token
- **请求体**:
```json
{
  "path": "/path/to/file"
}
```

#### 删除无效节点
- **URL**: `/filess/deleteInvalid`
- **方法**: `POST`
- **认证**: 需要 JWT Token
- **请求体**:
```json
{
  "id": 12345
}
```

#### 导出无效文件
- **URL**: `/filess/exportInvalid`
- **方法**: `POST`
- **认证**: 需要 JWT Token
- **响应**: 下载 JSON 文件

### 目录变更检测接口

#### 查询目录在指定时间范围内是否有文件变更
- **URL**: `/filess/changed`
- **方法**: `POST`
- **认证**: 需要 JWT Token（请求头 `token`）；内部服务可走免鉴权的另一个端口，见文末「内部端口」
- **请求体**（`start`/`end` 可省略：省略 `start` 表示不设下限，省略 `end` 表示到当前时间）:
```json
{
  "path": "/root/go/2",
  "start": "2026-12-01 00:00:00",
  "end": "2026-12-02 12:00:00",
  "recursive": true,
  "includeDirs": false,
  "limit": 100
}
```
- **时间格式**：数字按 unix 时间戳（秒；大于 1e12 视为毫秒），字符串支持
  `2006-01-02 15:04:05`、`2006-01-02 15:04`、`2006-01-02`、`2006/01/02 15:04:05`、RFC3339，
  字符串按服务端本地时区解析，时间范围两端都包含。
- **参数说明**：
  - `path`：必填，必须是被索引的绝对路径（`go.yaml` 的 `roots` 之下的目录，也可以传单个文件）
  - `recursive`：是否递归子目录，默认 `true`
  - `includeDirs`：目录自身的修改时间命中时是否也计入，默认 `false`（只统计文件）
  - `limit`：`files` 明细返回条数上限，默认 100，最大 1000；`count` 始终是完整命中数
  - `beforeModTime` / `beforeId`：游标翻页，只返回严格早于该游标的命中项。首次请求都不传；`hasMore: true` 时把上一页的 `nextModTime` / `nextId` 原样带回来即可取下一页。游标是 `(mtime, id)` 复合键，同一秒内多个文件也不会漏或重；`beforeModTime` 传负数返回 400
- **响应**:
```json
{
  "status": 200,
  "message": "",
  "data": {
    "path": "/root/go/2",
    "start": 1764518400,
    "startSet": true,
    "startText": "2026-12-01 00:00:00",
    "end": 1764648000,
    "endSet": true,
    "endText": "2026-12-02 12:00:00",
    "changed": true,
    "count": 12,
    "returned": 12,
    "truncated": false,
    "hasMore": false,
    "nextModTime": 0,
    "nextId": 0,
    "latestModTime": 1764647000,
    "latestText": "2026-12-02 11:43:20",
    "scanned": 358,
    "elapsedMs": 1.284,
    "files": [
      {
        "id": 12345,
        "name": "a.txt",
        "path": "/root/go/2/a.txt",
        "size": 1024,
        "modTime": 1764647000,
        "modTimeText": "2026-12-02 11:43:20",
        "isDir": false
      }
    ]
  }
}
```
- **响应参数说明**：

  外层是统一的响应包装：

  | 字段 | 类型 | 说明 |
  | --- | --- | --- |
  | `status` | int | HTTP 状态码，200 表示成功；400/401/404/500 见「错误返回」 |
  | `message` | string | 失败原因，成功时为空字符串 |
  | `data` | object | 查询结果，失败时为 `null` |

  `data` 字段：

  | 字段 | 类型 | 说明 |
  | --- | --- | --- |
  | `path` | string | 实际查询的路径（已 `filepath.Clean` 归一化） |
  | `start` | int | 生效的起始时间（unix 秒）。未传 `start` 时为 `0` |
  | `startSet` | bool | 请求里是否显式传了 `start`；`false` 表示没有下限（从 1970 年起） |
  | `startText` | string | `start` 的本地时间文本，`startSet=false` 时为空串 |
  | `end` | int | 生效的结束时间（unix 秒）。未传 `end` 时取服务端当前时间 |
  | `endSet` | bool | 请求里是否显式传了 `end` |
  | `endText` | string | `end` 的本地时间文本，格式 `2006-01-02 15:04:05` |
  | `changed` | bool | **本接口的核心答案**：时间范围内是否有命中项，等价于 `count > 0` |
  | `count` | int | 命中的变更项总数（完整数量，不受 `limit` 截断） |
  | `returned` | int | `files` 数组里实际返回的条数，等于 `min(count, limit)` |
  | `truncated` | bool | `count > returned` 时为 `true`，表示明细被 `limit` 截断（`count` 仍然准确） |
  | `hasMore` | bool | 本页之后还有更早的命中项，可带游标继续翻页 |
  | `nextModTime` / `nextId` | int64 / uint64 | 下一页游标（等于本页最后一条的 `modTime` / `id`）；`hasMore: false` 时都为 `0` |
  | `latestModTime` | int64 | 命中项中最新的 `mtime`（unix 秒），无命中时为 `0`；可当作下一次增量查询的 `start` |
  | `latestText` | string | `latestModTime` 的本地时间文本，无命中时为空串 |
  | `scanned` | int | 本次实际遍历的索引节点数（含未命中的节点和目录），用于判断查询范围有多大 |
  | `elapsedMs` | float | 服务端耗时（毫秒），只含查询本身，不含网络 |
  | `files` | array | 明细列表，按 `modTime` 倒序（最新的在前），最多 `limit` 条；无命中时是空数组 `[]`，不是 `null` |

  `files[]` 单项：

  | 字段 | 类型 | 说明 |
  | --- | --- | --- |
  | `id` | uint64 | 索引内节点 ID（已去掉目录标志位，即真实 ID） |
  | `name` | string | 文件名（不含目录） |
  | `path` | string | 绝对路径 |
  | `size` | int64 | 文件大小（字节）；目录通常为 0 |
  | `modTime` | int64 | 修改时间（unix 秒），命中判定就是拿它和 `[start, end]` 比对 |
  | `modTimeText` | string | `modTime` 的本地时间文本 |
  | `isDir` | bool | 是否为目录；只有 `includeDirs: true` 时才可能为 `true` |

- **错误返回**（`data` 为 `null`，`message` 给出原因）：

  | status | message 示例 | 触发条件 |
  | --- | --- | --- |
  | 400 | `path 不能为空` | 请求体没有 `path` 或为空串 |
  | 400 | `path 必须是绝对路径，例如 /root/go/2` | `path` 不是绝对路径 |
  | 400 | `start(…) 不能晚于 end(…)` | 时间范围反了 |
  | 400 | `start 时间格式无法识别: "…"` | 时间字符串不匹配任何支持格式 |
  | 400 | `参数错误：…` | 请求体不是合法 JSON 或类型不符 |
  | 401 | （空响应体，不是统一 JSON 包装） | 主端口未带或带了无效的 `token` 头（内部端口不会有这个错） |
  | 404 | `路径未被索引：…` | 路径不在 `go.yaml` 的 `roots` 下，或首次扫描还没走完 |
  | 500 | — | 服务端内部错误，详情见日志 |

- **判定依据与盲区**（重要）：
  - 命中条件是索引节点里记录的 `mtime`（来自 `os.Stat` 的修改时间，单位秒）落在 `[start, end]` 内，
    查询只读内存索引，不扫描磁盘，因此结果取决于索引的实时状态。
  - **删除**不会被检出：文件在窗口内新增又删除、或在窗口内被删除，索引里已经没有该节点。
    要判断"是否发生过删除"，配合 `/filess/digest` 对比前后两次指纹，见下文「目录指纹接口」。
  - **移动/重命名**移入的文件保留原 `mtime`，若原 `mtime` 早于窗口起点则不会命中（只能看到它出现在新路径）。
  - 后缀被 `excludeSuffix` 排除的文件从未进入索引，因此永远不会命中。
  - 路径不在索引内时返回 404，需要等首次扫描完成或把该目录加进 `roots`。
  - 增量场景可以把本次响应的 `latestModTime` 作为下一次查询的 `start`（同一秒内的变更会被重复命中，更安全）。

- **翻页**：`limit` 上限 1000，超过就得翻页。`offset` 式分页在这里不安全（结果按 `mtime` 出堆，同一秒内多条顺序不定），所以用 `(mtime, id)` 游标：

```bash
before_mt=0; before_id=0; page=1
while :; do
  resp=$(curl -s -X POST 127.0.0.1:9102/filess/changed \
    -H "token: $TOKEN" -H 'Content-Type: application/json' \
    -d "{\"path\":\"/root/go/2\",\"limit\":500,\"beforeModTime\":$before_mt,\"beforeId\":$before_id}")
  echo "$resp" | jq -r '.data.files[].path'       # 这一页
  [ "$(echo "$resp" | jq -r '.data.hasMore')" = "true" ] || break
  before_mt=$(echo "$resp" | jq -r '.data.nextModTime')
  before_id=$(echo "$resp" | jq -r '.data.nextId')
done
```

  - 游标取「严格早于」的语义：翻页过程中即使有新文件写入（`mtime` 更新），也不会插到后面几页里造成重复。
  - `count` 始终是时间窗内的完整命中数，不随游标和 `limit` 变化；翻完的总条数应当等于首页的 `count`。

### 目录列表接口

#### 列出目录下的子文件与子目录
- **URL**: `/filess/list`
- **方法**: `POST`
- **认证**: 需要 JWT Token；内部服务可走免鉴权的内部端口，见文末「内部端口」
- **请求体**:
```json
{
  "path": "/root/go/2",
  "recursive": false,
  "onlyDirs": false,
  "onlyFiles": false,
  "sortBy": 1,
  "sortOrder": 1,
  "offset": 0,
  "limit": 200
}
```
- **参数说明**：
  - `path`：必填，必须是绝对路径（`go.yaml` 的 `roots` 之下）；也可以直接传一个文件，此时 `items` 里就这一个文件
  - `recursive`：是否递归子目录，默认 `false`（只列直系子项）。递归列举超过 20 万条会截断并置 `truncated: true`，不要拿它去铺平百万级目录
  - `onlyDirs` / `onlyFiles`：二选一过滤，两个都传 `true` 返回 400
  - `sortBy`：`0` 时间（默认）、`1` 名称、`2` 大小；`sortOrder`：`0` 降序（默认）、`1` 升序。约定与 `/filess/search` 一致
  - `offset` / `limit`：分页，`limit` 默认 200、最大 2000
- **响应**（`data` 部分）:
```json
{
  "path": "/root/go/2",
  "isDir": true,
  "recursive": false,
  "count": 358,
  "offset": 0,
  "limit": 200,
  "returned": 200,
  "hasMore": true,
  "truncated": false,
  "scanned": 358,
  "elapsedMs": 0.412,
  "items": [
    {
      "id": 12345,
      "name": "a.txt",
      "path": "/root/go/2/a.txt",
      "size": 1024,
      "modTime": 1764647000,
      "modTimeText": "2026-12-02 11:43:20",
      "isDir": false,
      "invalid": false
    }
  ]
}
```
- **响应参数说明**：

  | 字段 | 类型 | 说明 |
  | --- | --- | --- |
  | `path` | string | 归一化后的查询路径 |
  | `isDir` | bool | 传入的 `path` 本身是不是目录；`false` 时 `items` 只有它自己 |
  | `recursive` | bool | 本次是否递归 |
  | `count` | int | 过滤后的完整条数（分页前），不是本页条数 |
  | `offset` / `limit` | int | 回显的实际分页参数 |
  | `returned` | int | `items` 的实际条数 |
  | `hasMore` | bool | 还有没有下一页（`offset + returned < count`） |
  | `truncated` | bool | 递归收集达到 20 万条上限被截断，此时 `count` 也只是已收集到的数量 |
  | `scanned` | int | 实际遍历的索引节点数 |
  | `elapsedMs` | float | 服务端耗时（毫秒） |
  | `items` | array | 条目列表，无内容时是 `[]` 不是 `null` |

  `items[]` 单项：

  | 字段 | 类型 | 说明 |
  | --- | --- | --- |
  | `id` | uint64 | 索引节点 ID（已去掉目录标志位） |
  | `name` | string | 文件名（不含目录） |
  | `path` | string | 绝对路径 |
  | `size` | int64 | 大小（字节），目录为 0 |
  | `modTime` | int64 | 修改时间（unix 秒） |
  | `modTimeText` | string | `modTime` 的本地时间文本 |
  | `isDir` | bool | 是否目录 |
  | `invalid` | bool | 是否为虚拟节点（通过 `/filess/create` 造出来的名字） |

- **分页是稳定的**：`sortBy` 相同时按名称、再按 ID 兜底排序，翻页不会漏条或重复（底层 `TreeMap` 的遍历顺序是随机的，没有这层兜底分页一定出错）。

### 目录指纹接口

#### 计算目录子树的指纹
- **URL**: `/filess/digest`
- **方法**: `POST`
- **认证**: 需要 JWT Token；内部服务可走免鉴权的内部端口
- **请求体**:
```json
{
  "path": "/root/go/2",
  "recursive": true,
  "includeDirs": true
}
```
- **参数说明**：
  - `path`：必填，绝对路径
  - `recursive`：是否包含子目录内容，默认 `true`
  - `includeDirs`：目录自身是否计入指纹，默认 `true`（目录被删时两路指纹都会变）；设为 `false` 后新增/删除空目录不会改变 `structHash`
- **响应**（`data` 部分）:
```json
{
  "path": "/root/go/2",
  "hash": "8f3c1a02d5e94b77a6c1f0e2b93d4a58",
  "structHash": "1b77ce30a9d248f60e5c1a7b93d0f2e4",
  "recursive": true,
  "includeDirs": true,
  "count": 358,
  "fileCount": 342,
  "dirCount": 16,
  "totalSize": 88473600,
  "latestModTime": 1764647000,
  "latestText": "2026-12-02 11:43:20",
  "scanned": 374,
  "elapsedMs": 0.233
}
```
- **响应参数说明**：

  | 字段 | 类型 | 说明 |
  | --- | --- | --- |
  | `hash` | string | 32 位十六进制的**内容指纹**：含 `路径 + mtime + size + 类型`，增/删/改都会变。目录的 `size` 不计入（目录 Size 是子树字节累计值，重放/重建后可能合法变化），目录自身的 `mtime` 仍然计入 |
  | `structHash` | string | 32 位十六进制的**结构指纹**：只含 `路径 + 类型`，mtime/size 变了它不动 |
  | `count` | int | 参与指纹的条目数（不含 `path` 自身）；`includeDirs=false` 时不含目录 |
  | `fileCount` / `dirCount` | int | 文件数 / 目录数，`dirCount` 始终是实际数量，不受 `includeDirs` 影响 |
  | `totalSize` | int64 | 所有条目 `size` 之和（目录记为 0） |
  | `latestModTime` / `latestText` | int64 / string | 最新修改时间，无条目时为 `0` / 空串 |
  | `scanned` | int | 实际遍历的索引节点数 |
  | `elapsedMs` | float | 服务端耗时（毫秒），通常与同等规模的 `/filess/changed` 接近 |

- **指纹是怎么算的**：对每个条目算一个 64 位哈希，再把所有条目的哈希累加成一个 128 位摘要。因为是**累加**而不是顺序拼接，结果与遍历顺序无关，不需要排序、不需要缓存上一次的完整列表，存 32 个字符就够。它不是密码学哈希，用途是"有没有变"，不是防篡改。
- **两路指纹的分工**：一次遍历同时累加两路——
  - `hash` 混 `(绝对路径, mtime, size, 类型)`，**增、删、改都会让它变**，是"有没有动过"的主口径。新增和修改都由它发现，不需要第二路。
  - `structHash` 只混 `(绝对路径, 是否目录)`，**纯修改不会让它变**。它唯一的用途是当**删除探针**：删除不会留下任何痕迹，而"删 1 个又新增 1 个"时 `count` 会抵消，只有它能单独暴露"路径集合变了"这件事。
  - 客户端只要存上一次的这两个值和 `count`，就能判断：

    | structHash | hash | count | 结论 |
    | --- | --- | --- | --- |
    | — | 相同 | — | 没变（不必再看 structHash） |
    | **相同** | **不同** | 不变 | **纯修改**，没有任何增删改名 |
    | 不同 | 不同 | 变少 | **有删除** |
    | 不同 | 不同 | 变多 | 有新增 |
    | 不同 | 不同 | 不变 | 改名/移动，或删增数量正好抵消（分不出是哪种） |

  - 只关心删除的话，实际用到的是这一条：**`structHash` 变了 + `count` 减少 ⇒ 有删除**。
  - 验证结果（10 万次"只改 mtime"里 `structHash` 误变 0 次；1 万次删除里 `structHash` 漏报 0 次）：纯修改、删 1 个、增 1 个、改名、删 1 增 1 五种场景全部按上表判定正确。
- **方向不在指纹里**：同一个摘要对"多一项"和"少一项"的反应完全一样，方向是 `count` 的增减给出的。也正因为如此，"删了几个"这种数量无法从指纹得到——指纹守恒的是"变没变"，不是"变了多少"。
- **还是要说清楚的边界**：
  - 它回答的是"这一批变化**属于哪一类**"，不是"**具体哪个**文件"。想拿到删除/修改的具体路径清单，只能用 `/filess/list` 拉两次全量清单自己 diff，或者上事件流水。
  - `count` 相同但 `structHash` 变了，无法区分"改名"和"删了 2 个又加了 2 个"——两者在聚合层面等价。
  - 「`hash` 变了 + `/filess/changed` 返回 `changed: false`」**不等于**只发生了删除：移动/重命名时移入的文件保留原 `mtime`，若原 `mtime` 早于查询窗口，`/changed` 同样看不见。判断删除请用上表的 `structHash` 规则，别用这个推断。
  - 「`hash` 和 `structHash` 都没变」是可靠的：期间什么都没发生（被 `excludeSuffix` 排除的文件不参与指纹，那些本来就没进索引）。

### 删除历史接口

- **URL**: `POST /filess/history`
- **说明**: 分页查询被删除/移出的文件与目录。索引里删掉的东西不留痕迹，唯一能追的就是这个库——它由 inotify 事件写进 `deleted.db`（SQLite），因此**服务停过、机器重启过都还在**，对接端什么时候来拉都行。
- **默认关闭**：需要在 `go.yaml` 里设 `historyEnabled: true` 才会建库并记录。关闭状态下不产生任何写入，本接口返回 `503 删除历史功能未启用`；库文件若已存在会原样保留，重新打开即可查到旧数据。
- **请求参数**:

  | 参数 | 类型 | 必填 | 说明 |
  | --- | --- | --- | --- |
  | `path` | string | 否 | 限定子树，绝对路径；不传查全部 |
  | `start` / `end` | number \| string | 否 | **删除时间**范围，`start` 缺省不限，`end` 缺省不限 |
  | `reason` | string | 否 | `deleted` / `moved_out` / `reconcile`，不传则全部 |
  | `limit` | int | 否 | 返回条数，缺省 200，最大 2000 |
  | `beforeDeletedAt` | int64 | 否 | 游标翻页：上一页的 `nextDeletedAt` |
  | `beforeId` | int64 | 否 | 游标翻页：上一页的 `nextId` |

- **响应示例**:

```json
{
  "status": 200,
  "message": "查询成功",
  "data": {
    "path": "/root/go/2",
    "count": 37,
    "returned": 2,
    "hasMore": true,
    "nextDeletedAt": 1764764812,
    "nextId": 91,
    "retentionDays": 30,
    "pendingInMemory": 0,
    "elapsedMs": 0.412,
    "items": [
      {
        "id": 91,
        "path": "/root/go/2/pkg/old",
        "name": "old",
        "parentPath": "/root/go/2/pkg",
        "isDir": true,
        "size": 211000,
        "modTime": 1764500000,
        "modTimeText": "2026-11-30 14:13:20",
        "deletedAt": 1764764812,
        "deletedAtText": "2026-12-03 17:06:52",
        "reason": "deleted"
      }
    ]
  }
}
```

- **`reason` 的三种取值**：
  - `deleted` —— 真的被删了（`rm`、`rm -rf`，或跨文件系统 `mv` 出去）
  - `moved_out` —— 被 `rename` 移出监控范围，文件在别处还活着
  - `reconcile` —— 事件队列溢出后对账时发现磁盘上已经没了
- **`pendingInMemory`**：已经在内存里、还没落库的条数。正常应为 0，持续不为 0 说明删除很密集或在等静默窗口。

- **为什么会有延迟**：写入按“`roots` 下第一层目录”分组做 debounce，同一组连续 3 秒没有新删除才落库（一组最长压制 30 秒）。所以 `rm` 完立刻查可能看不到，**最多等 3 秒**。这么做是为了让 `rm -rf` 一棵树只留一条目录记录——内核是“子先父后”派发的，不延迟就只能先写十万条再删掉。
- **一条目录记录代表整棵树**：`rm -rf dirA` 只写 `dirA` 一条，`size` 是删除前那棵子树的字节数，`items` 里不会有它的子文件。要具体清单，删除前先 `/filess/list` 存一份。
- **跨文件系统 `mv` 会记成 `deleted`**：内核在这种场景下做的是“复制 + 删除”，本来就没有 MOVED 事件。只有同文件系统内的 `rename` 才产生 `moved_out`。
- **和 `/filess/changed` 的分工**：`/changed` 能看新增、修改、以及**时间窗内**的移动（以“新路径出现”的形式），看不见删除；`/history` 只覆盖删除和移出。两个都不覆盖“时间窗外的移动”——那需要完整事件流水。

```bash
# 查某个目录下的删除记录
curl -X POST http://127.0.0.1:9102/filess/history \
  -H "token: $TOKEN" -H 'Content-Type: application/json' \
  -d '{"path":"/root/go/2","start":"2026-12-01 00:00:00","limit":50}'

# 只要真删除，翻页
curl -X POST http://127.0.0.1:9102/filess/history \
  -H "token: $TOKEN" -H 'Content-Type: application/json' \
  -d '{"reason":"deleted","limit":200,"beforeDeletedAt":1764764812,"beforeId":91}'
```

### 内部端口（免 token）

`/filess/changed`、`/filess/list`、`/filess/digest`、`/filess/history` 这四个只读查询接口还挂在另一个端口上：路径不变、不校验 `token`，供同机或内网的其他服务调用。

- 默认地址 `http://127.0.0.1:9103`，只监听回环地址，本机之外的请求连不上
- 由 `go.yaml` 的 `innerAddr` 控制，默认 `127.0.0.1:9103`；配成空串则不启动这个端口
- 该端口只注册了这四个路由，其余路径一律 404，`create`/`delete`/`deleteInvalid`/`exportInvalid` 等写操作一个都不暴露
- 调用方不在本机（容器网络、另一台机器）时，把 `innerAddr` 改成 `0.0.0.0:9103`，并用防火墙/安全组限制来源
- 这个端口没有鉴权，等价于"谁连上谁就能读到索引里的路径信息"，不要暴露到公网

```bash
# 内部服务调用示例（无需 token）
curl -X POST http://127.0.0.1:9103/filess/changed \
  -H 'Content-Type: application/json' \
  -d '{"path":"/root/go/2","start":"2026-12-02 00:00:00"}'

curl -X POST http://127.0.0.1:9103/filess/list \
  -H 'Content-Type: application/json' \
  -d '{"path":"/root/go/2","limit":50}'

curl -X POST http://127.0.0.1:9103/filess/digest \
  -H 'Content-Type: application/json' \
  -d '{"path":"/root/go/2"}'
```

## 核心架构

### 索引系统

系统采用多级索引结构：

1. **FileNode**: 文件节点，存储文件元数据
2. **StringStore**: 字符串存储，统一管理文件名和路径
3. **IndexManager**: 倒排索引管理器，支持快速关键词搜索

### 持久化机制

- **全量快照**（`index.db`）：完整索引的二进制基线
- **增量快照**（`index.db.N.delta`）：WAL 超过阈值时只落盘"脏节点"，不必重写整份索引
- **WAL 日志**：Write-Ahead Logging，保证崩溃时未落盘的变更不丢
- **重放即固化**：启动重放完 WAL 立刻写增量并清空 WAL，避免每次重启重放同一批累积记录

三个文件的配合方式：

| 环节 | 写什么 | 说明 |
|------|--------|------|
| 启动 | 全量基线 → 增量链 → WAL | 依次加载，后者覆盖前者 |
| 运行中 | WAL（每 100ms 批量 fsync） | 崩溃只丢 ≤100ms |
| WAL 超阈值 / 收到 SIGTERM | 增量快照 + 清空 WAL | 只写脏节点，通常几十 KB |
| 增量链过长或过大 | 新全量基线，清掉增量链 | 见下面"合并" |

**增量链什么时候合并成全量**：判据是**体积**——增量总量超过基线的 `1/deltaMergeRatio`（默认 1/4）；另外单次脏节点超过总节点数的一半时直接写全量（增量不比全量小，还多一份合并成本）。`maxDeltaFiles`（默认 64）只是**硬上限**，防止"体积一直很小但份数无限增长"（反复重启、每次只改几个文件）导致启动时要打开上千个小文件。

> 为什么份数不能当主判据：合并要重写整份索引（百万节点约 130MB、数秒），成本与 delta 里有多少内容无关；而不合并的代价只是启动时多 open/read 几个文件（每份几 KB，微秒级）。所以几份小补丁触发一次全量写是纯亏。节点越多、单次全量重写越贵，就把 `deltaMergeRatio` 调大，让合并更少发生；`maxDeltaFiles` 只在极端场景才需要调。

**冷启动**扫描结束后会主动写一份全量基线并清空 WAL——扫描出来的节点没进过"脏集合"，不落盘的话下次启动就白扫了。

> 升级提示：`index.db` / WAL 格式带 magic 与版本号，格式变更后旧文件会被自动丢弃并全量重扫，不需要手工删除。
>
> 手工重置索引时，删 `index.db` 就够了——启动时会检测到"基线不存在但残留 delta"，自动丢弃增量并全量重扫（日志：`基线不存在但存在残留增量文件，已丢弃并全量重扫`）。要连增量一起清也可以：`rm -f index.db index.db.*.delta index.wal`。

### 搜索索引的构建时机

N-gram 倒排索引（约 20 μs/节点，100 万节点约 20 秒）**不在启动时同步构建**：

1. 启动只加载内存节点，`/changed`、`/list`、`/digest` 立刻可用；
2. N-gram 索引在后台协程分批构建，期间不长时间持有全局读锁，不阻塞 inotify 事件循环；
3. 构建完成前的 `/search` 返回 **503**「搜索索引正在构建中，请稍后重试」——比返回假空集更安全；
4. 构建期间发生的删除会记入待补删队列，构建结束后统一补掉，不会留下幽灵条目。

启动日志里对应两行：`搜索索引构建完成 节点数=N 补删=K 耗时=…`。

### 倒排索引后端（`ngramBackend`）

两种后端，查询语义一致，`/search` 的入参与返回不变：

| | `memory`（默认） | `sqlite` |
| --- | --- | --- |
| gram 范围 | 1–10 | 1–10（与内存后端一致） |
| 存储 | 每分片 `map[gram]*roaring64.Bitmap` | 磁盘 `postings(gram,id)` + `gram_df(gram,df)` |
| 常驻内存 | 与 gram 数成正比（主要是索引本身） | 只有 SQLite 页缓存 |
| 重启 | 每次重建 | **复用已有库，秒级**（节点集合没变时） |
| 关键词切分 | 整词哈希 | 先按分隔符切块，再块内查表 |
| 建库耗时（10 万节点实测） | 3.2 s | 1 m 24 s |
| 运行期增量写入 | 立即生效 | 攒批，最多滞后 1 s |
| 库体积（10 万节点实测） | — | 107 MB（534 万行 postings、82 万 gram） |

`sqlite` 后端的查询路径：关键词按 `[^\p{L}\p{Nd}]+` 切块 → 块内取材（≤10 字整块查表，>10 字切 10 字窗口求交）→ 取 gram 交集（按 `df` 升序，最小集当驱动集 + `EXISTS` 探测）→ 候选 ID 回原名 `strings.Contains` 验证。

比内存后端多做了一步切块，所以 `.docx`、`合同_2026` 这类带分隔符的关键词在 `sqlite` 上能查到；内存后端是整词哈希，查不到（同一份数据：`.docx` 内存 0 条、sqlite 12444 条）。

**复用判定**：`meta` 表里存 `version`、`nodes`（节点数）、`fingerprint`（全量 `mix64(id ^ fnv(name))` 的累加和）。三项全等才复用；否则清空重建。只比节点数是不够的——切到 `memory` 跑过一段之后库里的 gram 已经过期，节点数却一样，会静默复用错的库。

**切换后端时**：`memory` 模式下的增删不写 `ngram.db`，所以切回 `sqlite` 时指纹必然不符，会全量重建一次（日志 `倒排库构建完成`）；之后正常复用（日志 `倒排库复用已有索引`）。

`ngramPath` 与 `index.db` 同目录更省事（一起备份、一起删）。删掉 `ngram.db*` 不影响索引正确性，只是下次启动重建一次倒排。

### 文件监控

使用 Linux inotify 机制实时监控文件系统变化：
- 文件创建
- 文件修改
- 文件删除
- 文件移动/重命名

### 挂载消失与恢复

监控目录所在的文件系统被卸载（拔盘、automount 超时、`umount && mount` 重挂）时，内核会把该盘上所有 watch 摘掉，重新挂载**不会**自动恢复。处理分三类：

| 情况 | 判定 | 动作 | 成本 |
| --- | --- | --- | --- |
| 盘暂时不在 | `isMountReady` 为假，或收到 `IN_UNMOUNT` | 索引**冻结**，节点保留，等恢复 | 0 |
| 同一块盘挂回来 | 挂载点 `st_dev` 不变 | 只重建 watch，不读盘 | O(目录数) |
| 换了一块盘 | `st_dev` 变了 | 清空该 root 的旧节点 + 全量重扫 | O(文件数) |

两个实现要点：

- **收到 `IN_UNMOUNT` 就标记不可用**，不判断当前是否已重新挂载。`umount && mount` 若在几十毫秒内跑完，处理事件时盘已经回来了，按当前状态判断会得出「一切正常」，而 watch 其实已经没了。
- **重建 watch 前必须清掉旧 wd 映射**（`DeleteWd`）。内核已作废的 wd 留在 `PathToWd` 里，`addWatch` 会直接 `return`，watch 永远补不回来。

「盘暂时不在」「同一块盘挂回来」这两类的判定靠轮询，周期由 `mountCheckInterval` 控制（秒，默认 60）：稳态下每轮只是每个 root 一次 `isMountReady` 加一次 `stat`，不读盘、不遍历索引。它只影响上表第二行的恢复延迟——卸载瞬间的冻结由 `IN_UNMOUNT` 事件驱动，与该值无关。挂的是网络盘、要求恢复更快时调到 10 即可。

**只有一个状态机。** 启动时未挂载的 root 不再单独起一个等待协程，而是由采样器统一接管：启动时它把「未就绪」写进状态表，之后盘挂上来的那一刻走的就是同一个「未就绪 → 就绪」分支。

为此，每个 root 索引所描述的**文件系统身份**会落盘到 `roots.dev`（与 `index.db` 同目录的小 JSON）：

```json
{"/mnt/sfs/root1":{"dev":1792,"fstype":"ext4","source":"/dev/loop0","blocks":57381888},
 "/mnt/sfs/root2":{"dev":1792,"fstype":"ext4","source":"/dev/loop0","blocks":57381888}}
```

它只回答一个问题：重启后盘挂回来时，是同一块盘还是换了一块？

**为什么不是一个设备号了事**：`st_dev` 稳定是有前提的——同一个设备节点、同一次开机。破掉前提的情况不少：loop/dm 设备重新枚举会换号，跨重启换了一块盘也可能恰好占到同一个设备节点，而 **NFS/CIFS 每次重新挂载都会重新分配匿名设备号**。只看 `st_dev` 的话，网络盘每次重挂都会被判成「换盘」，白扫一遍全量。

所以判定用一组证据：

| 判据 | 说明 |
| --- | --- |
| `source` 不同 | 直接判为不同（换盘）。跨重启换了同容量盘、设备号撞上时靠这条挡住 |
| `dev` 相同 | 判为同一块盘（本地盘的常见路径，零成本） |
| `fstype` + `source` 都相同，且 `blocks` 相同或任一方拿不到 | 判为同一块盘。网络盘重挂只有这条能认出来 |
| 以上都不成立 | 判为换盘，清空重扫 |

| 挂回来时的情况 | 动作 |
| --- | --- |
| 判定为同一块盘 | 只重建 watch |
| 判定为不同的盘 | 清空该 root 的旧节点 + 全量重扫 |
| 没有记录（首次运行、文件被删、旧格式） | 保守清空重扫 |

判定偏向「不同」是有意的：误判成换盘只多扫一次，误判成同盘会让索引描述另一块盘上并不存在的文件。`roots.dev` 损坏或读不到按「首次运行」处理，不阻断启动；旧格式（纯设备号）会自动迁移。

不在恢复路径上清空索引是有意的：卸载不等于删除，清空会让按 `/list` 做删除同步的对端把备份一起删掉。

### 日志子包（`logger/`）

`logger/` 是不依赖本项目任何业务代码的独立包，只依赖 `go.uber.org/zap` 与 `github.com/natefinch/lumberjack`，把整个目录复制到别的项目即可复用。

配置字段、两种用法、文件命名、跨天滚动与写入缓冲的约定，全部写在 [logger/README.md](logger/README.md)，随包一起走。

本项目用的是第二种用法（替换 zap 全局），配置文件里对应 `log.level` / `log.filename` / `log.maxsize` / `log.maxage` / `log.maxbackups` / `log.isstdout` / `log.isstacktrace`。

注意 `maxbackups` 与 `maxage` **同时对日文件生效**：超过份数或超过天数就删。当前默认值 `maxbackups: 3` + `maxage: 30` 意味着**实际只保留最近 3 天**（每天一个文件）；想按 30 天留，把 `maxbackups` 调大或设为 0。

## 性能优化

### GC（垃圾回收）优化策略

本项目针对大规模文件索引场景，实施了多项 Go GC 优化措施，显著降低了内存分配压力和 GC 停顿时间：

#### 1. **纯数值 Map 设计** 🎯
- **PathHashIdMap**: 使用 `map[uint64]uint64` 替代 `map[string]uint64`
  - Key 和 Value 都是纯数字类型
  - Go GC 会直接跳过扫描纯数值对象，大幅减少 GC 标记时间
  - 避免了字符串对象的堆分配和指针追踪开销

```go
// 优化前: map[string]uint64 - GC 需要扫描字符串指针
// 优化后: map[uint64]uint64 - GC 直接跳过，零扫描成本
PathHashIdMap = make(map[uint64]uint64, 200000)
```

#### 2. **按需生成临时字符串** ⚡
- 路径查询时采用延迟加载策略
- 只在真正需要时才从字节数组转换为字符串
- 临时字符串不会常驻堆区，不增加 GC 常驻压力

```go
func GetPathUint64(key uint64) string {
    offset := (key >> 16)
    length := uint16(key & 0xFFFF)
    // 按需产生临时 string，不会常驻堆区，不增加 GC 常驻压力
    return Store.Get(offset, length)
}
```

#### 4. **Roaring Bitmap 压缩索引** 🔥
- 使用 `github.com/RoaringBitmap/roaring` 库
- 位图压缩技术将文件 ID 集合压缩到极小空间
- 相比传统 map/set，内存占用降低 10-100 倍
- 减少 GC 需要管理的对象数量

#### 5. **StringStore 统一存储** 💾
- 所有文件名和路径集中存储在连续的字节数组中
- 通过偏移量 + 长度引用，避免重复字符串分配
- 支持 Compact 压缩机制，定期清理碎片
- 减少堆内存碎片化，提升 GC 效率

#### 6. **预分配容量** 🚀
- Map 初始化时指定合理容量：`make(map[uint64]FileNode, 200000)`
- 避免频繁扩容导致的内存重新分配
- 减少 GC 需要处理的旧对象

#### 7. **并行排序与索引构建** ⚙️
- 使用 `sync.WaitGroup` 并行执行多个排序任务
- 充分利用多核 CPU，缩短 STW（Stop-The-World）时间窗口
- 减少单次操作持续时间，间接降低 GC 压力

### 其他性能优化

- ✅ 内存映射文件减少 I/O
- ✅ 并发扫描加速索引构建
- ✅ 搜索缓存减少重复计算
- ✅ 延迟加载优化内存使用
- ✅ WAL 日志批量写入减少系统调用

### 监听事件量（`watchAttrib`）

内核给每个 inotify 实例的事件队列上限是 16384（`/proc/sys/fs/inotify/max_queued_events`）。队列满了内核会丢事件，服务侧会打 `inotify 事件队列溢出，部分事件已丢失，开始全量对账` 然后重建索引 —— 代价是一次全树扫描，所以要尽量避免主动制造事件洪峰。

`IN_ATTRIB`（chmod / chown / utimensat）默认**不监听**，因为它是纯放大器：每次 `chmod` 都会产生事件，而处理时只能落到「`stat` 一次 + 比对 size/mtime」上，绝大多数结果是"什么都没变"。实测（Debian 13 / kernel 6.12 / ext4，500 个文件）：

| 操作 | 产生的 IN_ATTRIB | 真实内容变更 |
| --- | --- | --- |
| `chmod 500 个文件` | 500 | 0 |
| `utimensat 500 个文件` | 500 | 500（这类只能靠它发现） |
| `touch 500 个文件` | 500 | 0（`touch` 会 open，另有 `IN_CLOSE_WRITE` 兜住） |
| `rm 500 个文件` | 0 | —（`unlink` 不产生 `IN_ATTRIB`，只有 `IN_DELETE`） |

- 默认（`watchAttrib: false`）：`chmod -R` / `rsync --perms` 完全不产生事件；只有"仅改时间戳"这类工具会漏（`rsync -t`、`tar` 解包回写时间、`python os.utime`）。文件内容被改写的常规场景不受影响。
- 打开（`watchAttrib: true`）：能感知上述工具，但对 10 万文件的 `chmod -R` 会产生 10 万事件，必然冲爆队列并触发一次全量对账。
- 启动日志会打印实际生效的掩码：`inotify 监听掩码 watchAttrib=false mask=1992`（打开时为 `1996`，差值 4 就是 `IN_ATTRIB`）。

## 注意事项

⚠️ **重要提示**:

1. **首次启动**: 首次启动时会扫描所有配置的根目录，可能需要较长时间
2. **内存占用**: 索引会占用一定内存，建议为大量文件预留足够内存
3. **平台限制**: 文件监控功能仅支持 Linux 系统
4. **生产环境**: 请务必修改默认的 `jwtSecret` 和管理员密码
5. **权限要求**: 确保程序有权限读取配置的根目录

## 常见问题

### Q: 如何添加新的监控目录？
A: 在 `go.yaml` 的 `roots` 配置中添加新路径，重启服务即可。

### Q: 索引文件太大怎么办？
A: 可以通过调整 `excludeSuffix` 排除不必要的文件类型，或者定期清理无效节点。

### Q: 如何查看日志？
A: 日志文件位于 `./logs/default.log`，也可以通过控制台实时查看。

### Q: 忘记管理员密码怎么办？
A: 直接修改 `go.yaml` 中的 `account` 和 `password` 字段，然后重启服务。

## 许可证

本项目仅供学习和内部使用。

## 联系方式

如有问题或建议，请联系项目维护者。
