# 服务层（sfsd）

## 现在的形态

- `sfsd` 是 Rust 版完整服务（分支 `feature/rust-index`），用手写 HTTP/1.1 + 固定线程池（`threads`），不引 async 运行时。
- 路由与 Go 版逐条对齐：`/filess/login`、`search`、`list`、`digest`、`changed`、`history`、`create`、`delete`、`deleteInvalid`、`exportInvalid`、`openUrl`，加 `/`、`/static/*`、其余 404 `{"message":"Page not found"}`。
- **路由范围已核对**：旧 Go 服务层只注册 `login/search/list/digest/changed/history/create/delete/deleteInvalid/exportInvalid/openUrl` 共 11 条（Go 源码已于 2026-12-19 移除，原核对位置 `main/main.go:530-540`），Rust 逐条一致；`/filess/upload`、`mkdir`、`rename`、`recycle` 两侧都未注册、同回 404，不是切换到 `sfsd` 的功能缺口。
- **`/filess/log` 不是缺口**：旧 Go 服务与前端静态包都没有这个路由/调用（原核对位置 `main/main.go:528-541`，Go 源码已删除），Go 与 Rust 对它同回 404。
- 认证：除 `login` 外全部要求头 `token`，HS256 验签；失败回**裸 401**（无 body）。
- 日志：每个 HTTP 请求向 stderr 输出一行带本地时间、级别、方法、路径、HTTP 状态、耗时和错误原因的访问日志（业务非 200 带 `biz`）；不写文件、不轮转，交给 systemd/journald。格式见 `docs/current/日志.md`。
- 透明大页：Linux 上 `sfsd` 启动第一行调用 `prctl(PR_SET_THP_DISABLE, 1)` 禁用本进程 THP（失败只警告，不改宿主机设置）；避免 `malloc_trim` 后 khugepaged 重折叠导致 RSS 回升。
- **全盘重扫只能人工触发**：`sfsd --rescan`（启动时删快照 + 增量段 + `.needs-rescan` 标记，走冷启动扫盘）。程序自己不扫盘（改 `root-types.yaml` 中某根类型只清空重扫该根）——inotify 事件丢失只落 `<快照>.needs-rescan` 标记并报一次日志；普通重启仍加载快照、保留标记，只有 `sfsd --rescan` 才删除快照/增量段/标记并全量扫盘。

## 与 Go 的响应差异（对拍已确认的）

| 场景 | Go | sfsd |
|---|---|---|
| 业务失败（如路径不存在） | HTTP 200 + body 里 `status` | 同 |
| 未认证 | HTTP 401 裸响应 | 同 |
| 静态目录缺失 | 内嵌前端，永远有 | 从磁盘读，缺失则 404 并打警告 |

## 回归入口（四段）

- `rust/s3.sh` + `rust/s3cmp.py`：写路径语义对拍（建目录/改名/删除/回收站理由）。
- `rust/gen_corpus.py` + `rust/cmp_api.py`：读路径集合对拍（list/digest/changed/search 逐字段）。
- `rust/smoke.py <base> <root>`：端到端冒烟（登录→搜索→列表→历史→删除→导出，30 条断言）。
- `rust/soak.py`：长稳压测，见「测试与证据」。

## 上线前检查（切换前必须过）

- 跑 `python3 rust/preflight.py <实际部署的 go.yaml>`：按 `root-types.yaml`（默认与 `go.yaml` 同目录，可用 `rootConfigPath` 指定）逐根检查——`normal` 只要求目录存在且不是 `/`，`mount` 必须是独立挂载点；`static_dir` 下必须有 `index-go.html` 或 `index.html`。任一失败返回 2。首次启动前缺失的条目按当前是否挂载模拟（挂载点为 `mount`，否则 `normal`）。
- 2026-12-15 VM `/opt/sfs-run/go.yaml`：真实前端已同步到 `/opt/sfs-run/main/static/index-go.html`，root1/root2 自动判为 `normal`，预检输出 `PREFLIGHT-PASS`。
- 切换前同时确认：`kill9.py`、`conc_rw.py` 已跑（2026-12-15 均已 PASS，见 `docs/测试存档文件/2026-12-15-上线前验收/说明.md`）。

## 回退到 Go 版的方式

Go 源码、bench 与旧二进制已于 2026-12-19 从仓库/工作区移除，不能再在本仓库重新编译 Go 版；如需回退，只能从历史标签或旧发布包恢复 Go 可执行文件。Rust 版配置沿用 `go.yaml`，`sfsd` 的 `listen` 可用 `-l` 指定端口。
