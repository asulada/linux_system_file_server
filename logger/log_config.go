// Package logger 提供可直接复用的 zap 日志初始化。
//
// 两种用法：
//
//	// 1) 独立实例，不碰任何全局状态，适合一个进程里多套日志
//	zl, cleanup, err := logger.New(cfg)
//	defer cleanup()
//	zl.Info("hello")
//
//	// 2) 替换 zap 全局，适合已有代码里到处写 zap.L() 的老项目
//	cleanup, err := logger.InitLogger(cfg)   // 内部会 zap.ReplaceGlobals
//	defer cleanup()
//
// 本包不依赖任何业务配置结构，只要给出 LogConfig 即可。
package logger

import (
	"bufio"
	"fmt"
	"os"
	"path/filepath"
	"strings"
	"sync"
	"time"

	"github.com/natefinch/lumberjack"
	"go.uber.org/zap"
	"go.uber.org/zap/zapcore"
)

const (
	// defaultBufferSize 是每个日志文件写入缓冲的默认大小。
	// 256KB ≈ 7000 条 35 字节的日志，攒满一次才发生一次 write 系统调用。
	defaultBufferSize = 256 * 1024
	// idleFlushInterval 是"没有攒满也必须落盘"的最长间隔。
	// 崩溃时最多丢这个时间窗内的日志；1 秒是排障可接受的代价，
	// 30 秒（zap BufferedWriteSyncer 的默认值）不可接受。
	idleFlushInterval = time.Second
)

// LogConfig 日志配置
type LogConfig struct {
	Level        string `json:"level"`          // 最低日志等级：debug/info/warn/error
	FileName     string `json:"file_name"`      // 日志文件位置，如 ./logs/default.log
	MaxSize      int    `json:"max_size"`       // 单个日志文件的最大大小（MB），默认 100
	MaxAge       int    `json:"max_age"`        // 旧日志文件保留天数
	MaxBackups   int    `json:"max_backups"`    // 旧日志文件最大数量
	IsStdout     bool   `json:"is_stdout"`      // 是否同时输出到控制台
	IsStackTrace bool   `json:"is_stack_trace"` // 是否在 error 及以上级别附带堆栈
}

// New 创建一个日志实例，不修改任何全局状态。
//
// 返回的 cleanup 是幂等的，重复调用安全，且永远非 nil——调用方可以直接 defer。
// 关闭后该 logger 不再写入文件，但已创建的 logger 对象本身仍可使用（写入会报错），
// 需要长时间运行又频繁重建 logger 的调用方请注意生命周期。
func New(lCfg LogConfig) (*zap.Logger, func(), error) {
	if lCfg.FileName == "" {
		lCfg.FileName = "./logs/default.log"
	}
	if lCfg.Level == "" {
		lCfg.Level = "info"
	}

	var lvl zapcore.Level
	if err := lvl.UnmarshalText([]byte(strings.ToLower(lCfg.Level))); err != nil {
		return nil, func() {}, fmt.Errorf("日志等级不合法 %q: %w", lCfg.Level, err)
	}

	encoder := getEncoder()

	// 全量日志文件：info 及以上，是否同时写 stdout 由 IsStdout 决定
	infoWriter, infoRotate := getLogWriter(lCfg.FileName, lCfg.MaxSize, lCfg.MaxBackups, lCfg.MaxAge, lCfg.IsStdout)

	// 错误日志文件：只收 error 及以上，且不再挂 stdout。
	// 否则一条 error 会被 Tee 写进两个 core，而两个 core 都挂了 os.Stdout，
	// 控制台上就会看到同一条日志出现两遍。
	ext := filepath.Ext(lCfg.FileName)
	errorFile := strings.TrimSuffix(lCfg.FileName, ext) + "-error" + ext
	errorWriter, errorRotate := getLogWriter(errorFile, lCfg.MaxSize, lCfg.MaxBackups, lCfg.MaxAge, false)

	core := zapcore.NewTee(
		zapcore.NewCore(encoder, infoWriter, zap.NewAtomicLevelAt(lvl)),
		zapcore.NewCore(encoder, errorWriter, zap.ErrorLevel),
	)

	opts := []zap.Option{zap.AddCaller()}
	if lCfg.IsStackTrace {
		opts = append(opts, zap.AddStacktrace(zap.ErrorLevel))
	}
	zl := zap.New(core, opts...)

	var once sync.Once
	cleanup := func() {
		once.Do(func() {
			// 先刷新写缓冲（Sync 现在是真刷盘），再关文件。
			_ = zl.Sync()
			infoRotate.Close()
			errorRotate.Close()
		})
	}
	return zl, cleanup, nil
}

// InitLogger 创建日志实例并替换 zap 全局 logger，兼容老代码里的 zap.L()。
// 返回的 cleanup 幂等且非 nil，可直接 defer。
func InitLogger(lCfg LogConfig) (func(), error) {
	zl, cleanup, err := New(lCfg)
	if err != nil {
		return func() {}, err
	}
	zap.ReplaceGlobals(zl)
	return cleanup, nil
}

// dailyRotateWriter 按天切分文件名的日志写入器。
// 滚动在写入时惰性判断：跨天后的第一条日志就落进新文件，不需要定时任务，
// 也不会在没有任何写入的日期凭空创建空文件。
//
// 写入先经过 bufio 缓冲再落到 lumberjack，攒满 bufferSize 才发生一次 write 系统调用；
// 缓冲区里有内容时挂一个 idleFlushInterval 后触发的定时器兜底落盘，
// 所以低写入量下日志最多延迟一个间隔就能在文件里看到，崩溃最多丢这个间隔内的日志。
type dailyRotateWriter struct {
	baseFilename string // 基础文件名（不含日期与扩展名）
	ext          string // 文件扩展名
	currentDate  string // 当前文件名里的日期
	nextMidnight int64  // 下一个零点的 unix 秒；写入时只需和它比大小，不必每条都做日期分解
	currentFile  *lumberjack.Logger
	buffer       *bufio.Writer // 包住 currentFile 的写缓冲
	bufferSize   int
	flushTimer   *time.Timer // 缓冲区非空时挂的一次性落盘定时器，nil 表示没有待落盘内容
	maxSize      int
	maxBackups   int
	maxAge       int
	mu           sync.Mutex
}

// Write 实现 io.Writer 接口
func (w *dailyRotateWriter) Write(p []byte) (n int, err error) {
	w.mu.Lock()
	defer w.mu.Unlock()

	// 热路径：一次 time.Now（zap 编码时本来就要取时间，成本已在内）+ 一次整数比较。
	// 日期分解（time.Date / YearDay）只在真正跨天的那一刻发生一次。
	now := time.Now()
	if now.Unix() >= w.nextMidnight {
		w.rotateLocked(now)
	}

	n, err = w.buffer.Write(p)
	if err != nil {
		return n, err
	}
	// 攒满时 bufio 已经在 Write 内部落盘；这里负责"只写了几条就没人再写"的场景：
	// 挂一个一次性定时器，到点把缓冲区刷下去，不必等下一次写入发生。
	if w.buffer.Buffered() > 0 && w.flushTimer == nil {
		w.flushTimer = time.AfterFunc(idleFlushInterval, w.flushIdle)
	}
	return n, nil
}

// flushIdle 是空闲兜底：定时器到点后把缓冲区刷进文件。
// 不常驻 goroutine，只在真的有内容待落盘时才存在这么一次。
func (w *dailyRotateWriter) flushIdle() {
	w.mu.Lock()
	defer w.mu.Unlock()

	w.flushTimer = nil
	if w.buffer == nil || w.currentFile == nil {
		return
	}
	if err := w.buffer.Flush(); err != nil {
		fmt.Fprintf(os.Stderr, "logger: 定时刷盘失败: %v\n", err)
	}
}

// stopFlushTimerLocked 取消尚未触发的定时器。调用方必须持有 w.mu。
func (w *dailyRotateWriter) stopFlushTimerLocked() {
	if w.flushTimer != nil {
		w.flushTimer.Stop()
		w.flushTimer = nil
	}
}

// Sync 实现 zapcore.WriteSyncer 接口：把缓冲区里剩下的内容立即落盘。
func (w *dailyRotateWriter) Sync() error {
	w.mu.Lock()
	defer w.mu.Unlock()

	if w.buffer == nil {
		return nil
	}
	w.stopFlushTimerLocked()
	return w.buffer.Flush()
}

// Close 刷干净缓冲后关闭当前文件，可重复调用。
func (w *dailyRotateWriter) Close() error {
	w.mu.Lock()
	defer w.mu.Unlock()

	if w.currentFile == nil {
		return nil
	}
	w.stopFlushTimerLocked()
	var err error
	if w.buffer != nil {
		err = w.buffer.Flush()
	}
	if cerr := w.currentFile.Close(); err == nil {
		err = cerr
	}
	w.currentFile = nil
	w.buffer = nil
	return err
}

// rotateLocked 切换到按 now 所在日期的文件，并算出下一个零点。调用方必须持有 w.mu。
// 日期分解（time.Date）只在这里发生，一天一次。
// 切文件前先取消定时器、把缓冲刷进旧文件，否则前一天最后几条会落进新一天的文件里。
func (w *dailyRotateWriter) rotateLocked(now time.Time) {
	w.stopFlushTimerLocked()
	if w.buffer != nil {
		if err := w.buffer.Flush(); err != nil {
			// 刷不进去只能记一笔，但仍然要切文件，否则会一直往旧文件写
			fmt.Fprintf(os.Stderr, "logger: 切换日志文件前刷盘失败: %v\n", err)
		}
	}
	if w.currentFile != nil {
		w.currentFile.Close()
	}
	w.currentDate = now.Format("2006-01-02")
	w.nextMidnight = nextMidnightUnix(now)
	w.currentFile = w.createLogger()
	w.buffer = bufio.NewWriterSize(w.currentFile, w.bufferSize)
}

// nextMidnightUnix 返回 t 所在时区下一个零点的 unix 秒。
// 用 time.Date 构造而不是简单加 24h，夏令时切换当天也能落在正确的零点。
func nextMidnightUnix(t time.Time) int64 {
	y, m, d := t.Date()
	return time.Date(y, m, d+1, 0, 0, 0, 0, t.Location()).Unix()
}

// createLogger 创建新的 lumberjack.Logger 实例
func (w *dailyRotateWriter) createLogger() *lumberjack.Logger {
	dailyFilename := fmt.Sprintf("%s.%s%s", w.baseFilename, w.currentDate, w.ext)

	return &lumberjack.Logger{
		Filename:   dailyFilename,
		MaxSize:    w.maxSize,
		MaxAge:     w.maxAge,
		MaxBackups: w.maxBackups,
		Compress:   false,
	}
}

// getEncoder 日志格式：JSON，时间精确到毫秒，级别大写，caller 只留文件名:行号
func getEncoder() zapcore.Encoder {
	encodeConfig := zap.NewProductionEncoderConfig()
	encodeConfig.EncodeTime = TimeEncoder
	encodeConfig.TimeKey = "time"
	encodeConfig.EncodeLevel = zapcore.CapitalLevelEncoder
	encodeConfig.EncodeCaller = zapcore.ShortCallerEncoder
	return zapcore.NewJSONEncoder(encodeConfig)
}

// TimeEncoder 时间编码，格式 2006-01-02 15:04:05.000
func TimeEncoder(t time.Time, enc zapcore.PrimitiveArrayEncoder) {
	enc.AppendString(t.Format("2006-01-02 15:04:05.000"))
}

// getLogWriter 组装写入器；withStdout 为真时同时写控制台。
func getLogWriter(filename string, maxsize, maxBackup, maxAge int, withStdout bool) (zapcore.WriteSyncer, *dailyRotateWriter) {
	ext := filepath.Ext(filename)
	nameWithoutExt := strings.TrimSuffix(filename, ext)

	now := time.Now()
	rotateWriter := &dailyRotateWriter{
		baseFilename: nameWithoutExt,
		ext:          ext,
		currentDate:  now.Format("2006-01-02"),
		nextMidnight: nextMidnightUnix(now),
		bufferSize:   defaultBufferSize,
		maxSize:      maxsize,
		maxBackups:   maxBackup,
		maxAge:       maxAge,
	}
	rotateWriter.currentFile = rotateWriter.createLogger()
	rotateWriter.buffer = bufio.NewWriterSize(rotateWriter.currentFile, rotateWriter.bufferSize)

	if withStdout {
		return zapcore.NewMultiWriteSyncer(rotateWriter, zapcore.AddSync(os.Stdout)), rotateWriter
	}
	return rotateWriter, rotateWriter
}
