# logger

可独立复用的 zap 日志初始化包。不依赖任何业务代码，复制 `logger/` 下三个文件到别的项目即可使用：

```
log_config.go        配置结构、New / InitLogger、按天滚动的写入器
log_config_test.go   7 个测试 + 5 个基准（可选）
README.md            本文件
```

依赖只有两个：

```
go.uber.org/zap
github.com/natefinch/lumberjack
```

## 快速开始

两种用法，按项目现状选：

```go
// 1) 独立实例：不碰全局状态，同一进程里可以创建多套互不干扰的日志
zl, cleanup, err := logger.New(cfg)
if err != nil { return err }
defer cleanup()
zl.Info("hello", zap.String("k", "v"))

// 2) 替换 zap 全局：兼容到处写 zap.L() 的老代码
cleanup, err := logger.InitLogger(cfg)   // 内部会 zap.ReplaceGlobals
if err != nil { return err }
defer cleanup()
```

`cleanup` **永远幂等、永远非 nil**，重复调用或 `defer` 兜底都不会 panic。它做的事是：`Sync()` 刷干净写缓冲 → 关闭文件。

## 配置

```go
type LogConfig struct {
	Level        string // debug / info / warn / error，非法值返回错误而不是静默降级
	FileName     string // 如 ./logs/default.log，空则 ./logs/default.log
	MaxSize      int    // 单文件上限（MB），默认 100
	MaxAge       int    // 旧文件保留天数
	MaxBackups   int    // 旧文件保留个数
	IsStdout     bool   // 是否同时输出到控制台
	IsStackTrace bool   // error 及以上是否附带堆栈
}
```

对应本项目 `go.yaml` 的 `log.level` / `log.filename` / `log.maxsize` / `log.maxage` / `log.maxbackups` / `log.isstdout` / `log.isstacktrace`。

## 行为约定

**文件命名**：按天滚动，`app.2026-12-07.log` 与 `app-error.2026-12-07.log`。

**错误文件只收 `error` 及以上，且不再往控制台写。** 历史版本里两个 core 都挂了 `os.Stdout`，同一条 error 会在控制台出现两遍。

**跨天滚动在写入时惰性判断**：跨天后的第一条日志直接落进新文件，没有定时任务，也不会给没有写入的日期创建空文件。判断方式是预计算 `nextMidnight`（unix 秒），写入时只做一次整数比较，日期分解（`time.Date`）一天只发生一次。

**写入缓冲**：每条日志先经 `bufio`（256KB）缓冲，攒满才发生一次 `write` 系统调用。实测单条写入 2700ns → 82ns。

缓冲区里有内容时会挂一个 1 秒后触发的一次性定时器兜底落盘，所以：

- 高频写入：攒满即刻落盘，几乎不经过定时器；
- **低频写入**（写完几条就没人再写了，比如服务启动后只剩心跳）：1 秒后定时器把内容刷下去，文件里不会一直空着；
- 代价：进程被 `kill -9` 或断电时，**最多丢 1 秒内的日志**；
- 优雅退出走 `cleanup()`，先 `Sync()` 刷干净再关，不丢；
- `zl.Sync()` 是真实刷盘，手工排障时可以先 `Sync` 再去看文件。

> 这一条是实测出来的：最初只做了"下一次写入时顺便判断要不要刷"，结果服务启动后不再产生日志，缓冲区就一直不刷，`logs/` 目录是空的。定时器钩子必须挂在"—写入后缓冲区非空"这个点上，不能只靠后续写入触发。

**为什么缓冲放在 `dailyRotateWriter` 内部，而不是用 `zapcore.BufferedWriteSyncer`**：后者在 WriteSyncer 层，缓冲里的字节要到 flush 时才决定写进哪个文件。跨零点那一刻，前一天最后几条会被刷进新一天的文件，日期就错了。放在写入器内部，`rotateLocked` 切文件前先 `Flush()`，日期归属永远正确。

**切文件前先刷缓冲**，所以前一天 23:59:59 的内容不会跑到 `app.2026-12-08.log` 里。

## 测试与基准

```bash
go test ./logger                              # 7 个测试
go test ./logger -bench . -benchtime 400000x  # 5 个基准
```

基准在本机（Windows，16 线程）的代表性结果：

| 基准 | 结果 |
| --- | --- |
| `BenchmarkWriteWithCheck`（带缓冲的写入） | 81–84 ns/op，1100+ MB/s |
| 同上，去掉缓冲（对照） | 5000+ ns/op，16 MB/s |
| `BenchmarkZapInfo`（编码 + core + 落盘） | 3.2–5.8 µs/op |
| `BenchmarkRotateCheckUnix`（跨天判断） | 6–12 ns/op |

结论：编码和 I/O 是大头，跨天判断占整条路径不到 0.5%。
