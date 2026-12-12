# 服务层（sfsd）

## 现在的形态

- `sfsd` 是 Rust 版完整服务（分支 `feature/rust-index`），用手写 HTTP/1.1 + 固定线程池（`threads`），不引 async 运行时。
- 路由与 Go 版逐条对齐：`/filess/login`、`search`、`list`、`digest`、`changed`、`history`、`create`、`delete`、`deleteInvalid`、`exportInvalid`、`openUrl`，加 `/`、`/static/*`、其余 404 `{"message":"Page not found"}`。
- **Go 的 `/filess/log`（前端日志上报）未实现**，前端调用会拿到 404；Go 版部署时可切回。
- 认证：除 `login` 外全部要求头 `token`，HS256 验签；失败回**裸 401**（无 body）。
- **全盘重扫只能人工触发**：`sfsd --rescan`（启动时删快照 + 增量段 + `.needs-rescan` 标记，走冷启动扫盘）。程序自己不扫盘——inotify 事件丢失只落 `<快照>.needs-rescan` 标记并报一次日志，启动时若看到标记会提示人工执行 `--rescan`。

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

## 切回 Go 的方式

两版吃同一份 `go.yaml` 语义（键名见各页），把端口 9102 指回去即可；`sfsd` 的 `listen` 默认 `19102`，可并存跑对拍。
