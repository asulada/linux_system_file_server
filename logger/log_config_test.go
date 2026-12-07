package logger

import (
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"

	"go.uber.org/zap"
)

func testConfig(dir string) LogConfig {
	return LogConfig{
		Level:        "info",
		FileName:     filepath.Join(dir, "app.log"),
		MaxSize:      10,
		MaxAge:       1,
		MaxBackups:   1,
		IsStdout:     false,
		IsStackTrace: false,
	}
}

func readFirst(t *testing.T, path string) string {
	t.Helper()
	b, err := os.ReadFile(path)
	if err != nil {
		t.Fatalf("读取日志文件失败 %s: %v", path, err)
	}
	return string(b)
}

// 写入的文件名带当天日期
func dailyName(base, ext string) string {
	return base + "." + time.Now().Format("2006-01-02") + ext
}

// 一次写入应同时落到全量文件与错误文件，且等级过滤正确
func TestNewWritesBothFiles(t *testing.T) {
	dir := t.TempDir()
	zl, cleanup, err := New(testConfig(dir))
	if err != nil {
		t.Fatalf("New 失败: %v", err)
	}
	defer cleanup()

	zl.Info("info-line")
	zl.Warn("warn-line")
	zl.Error("error-line")
	cleanup()

	all := readFirst(t, filepath.Join(dir, dailyName("app", ".log")))
	if !strings.Contains(all, "info-line") || !strings.Contains(all, "warn-line") || !strings.Contains(all, "error-line") {
		t.Fatalf("全量日志缺少内容:\n%s", all)
	}
	errOnly := readFirst(t, filepath.Join(dir, dailyName("app-error", ".log")))
	if !strings.Contains(errOnly, "error-line") {
		t.Fatalf("错误日志缺少 error 级别内容:\n%s", errOnly)
	}
	if strings.Contains(errOnly, "info-line") {
		t.Fatalf("错误日志混入了 info 级别内容:\n%s", errOnly)
	}
}

// cleanup 必须幂等，否则 main 里 defer + 显式调用会 panic: close of closed channel
func TestCleanupIdempotent(t *testing.T) {
	dir := t.TempDir()
	_, cleanup, err := New(testConfig(dir))
	if err != nil {
		t.Fatalf("New 失败: %v", err)
	}
	cleanup()
	cleanup()
	cleanup()
}

// 一条 error 在 stdout 上只能出现一次（Tee 两个 core 都挂 stdout 的旧 bug）
func TestErrorNotDuplicatedOnStdout(t *testing.T) {
	dir := t.TempDir()
	cfg := testConfig(dir)
	cfg.IsStdout = true

	// 用一个真实文件冒充 stdout：管道在 Windows 上 Sync 会阻塞
	fakeOut, err := os.Create(filepath.Join(dir, "stdout.txt"))
	if err != nil {
		t.Fatalf("创建伪造 stdout 失败: %v", err)
	}
	oldStdout := os.Stdout
	os.Stdout = fakeOut

	zl, cleanup, err := New(cfg)
	if err != nil {
		os.Stdout = oldStdout
		t.Fatalf("New 失败: %v", err)
	}
	zl.Error("dup-marker")
	cleanup()
	os.Stdout = oldStdout
	fakeOut.Close()

	out := readFirst(t, filepath.Join(dir, "stdout.txt"))
	if got := strings.Count(out, "dup-marker"); got != 1 {
		t.Fatalf("error 日志在 stdout 出现 %d 次，期望 1 次:\n%s", got, out)
	}
}

// 等级配置生效
func TestLevelFilter(t *testing.T) {
	dir := t.TempDir()
	cfg := testConfig(dir)
	cfg.Level = "error"
	zl, cleanup, err := New(cfg)
	if err != nil {
		t.Fatalf("New 失败: %v", err)
	}
	zl.Info("should-drop")
	zl.Error("should-keep")
	cleanup()

	all := readFirst(t, filepath.Join(dir, dailyName("app", ".log")))
	if strings.Contains(all, "should-drop") {
		t.Fatalf("debug/info 日志未被 level=error 过滤:\n%s", all)
	}
	if !strings.Contains(all, "should-keep") {
		t.Fatalf("error 日志被丢弃:\n%s", all)
	}
}

// 非法等级要返回错误而不是静默降级
func TestInvalidLevel(t *testing.T) {
	dir := t.TempDir()
	cfg := testConfig(dir)
	cfg.Level = "verbose"
	if _, _, err := New(cfg); err == nil {
		t.Fatal("非法等级应返回错误")
	}
}

// 写入先进缓冲：未 Sync 前不应立刻出现在文件里（这样才省得掉 write 系统调用），
// 但 Sync 之后必须一字不差地落盘
func TestBufferedWriteNeedsSync(t *testing.T) {
	dir := t.TempDir()
	path := filepath.Join(dir, "app.log")
	_, rw := getLogWriter(path, 10, 1, 1, false)
	defer rw.Close()

	if _, err := rw.Write([]byte("buffered-line\n")); err != nil {
		t.Fatalf("写入失败: %v", err)
	}

	todayPath := filepath.Join(dir, dailyName("app", ".log"))
	if b, err := os.ReadFile(todayPath); err == nil && strings.Contains(string(b), "buffered-line") {
		t.Fatalf("未 Sync 前内容不该已经落盘:\n%s", string(b))
	}

	if err := rw.Sync(); err != nil {
		t.Fatalf("Sync 失败: %v", err)
	}
	if got := readFirst(t, todayPath); !strings.Contains(got, "buffered-line") {
		t.Fatalf("Sync 之后内容应已落盘:\n%s", got)
	}
}

// 只写一条就没人再写了，定时器必须把它刷下去——否则低频服务（比如一天只有启动那几条日志）
// 的文件会一直是空的，线上排障时看 logs/ 什么都没有
func TestIdleFlushWithoutFurtherWrites(t *testing.T) {
	dir := t.TempDir()
	_, rw := getLogWriter(filepath.Join(dir, "app.log"), 10, 1, 1, false)
	defer rw.Close()

	if _, err := rw.Write([]byte("only-line\n")); err != nil {
		t.Fatalf("写入失败: %v", err)
	}

	todayPath := filepath.Join(dir, dailyName("app", ".log"))
	deadline := time.Now().Add(3 * time.Second)
	for time.Now().Before(deadline) {
		if b, err := os.ReadFile(todayPath); err == nil && strings.Contains(string(b), "only-line") {
			return // 定时器如期刷下去了
		}
		time.Sleep(100 * time.Millisecond)
	}
	t.Fatalf("等了 3 秒，日志仍未落盘——空闲兜底定时器没生效")
}

// 跨天滚动在写入时惰性发生：把 nextMidnight 拨到过去，下一次写入必须换到今天的文件，
// 且没有写入的日期不会凭空产生空文件
func TestLazyRotateOnWrite(t *testing.T) {
	dir := t.TempDir()
	_, rw := getLogWriter(filepath.Join(dir, "app.log"), 10, 1, 1, false)
	defer rw.Close()

	// 模拟「已经过了零点」：把下次零点时间设成过去
	rw.mu.Lock()
	rw.nextMidnight = time.Now().Add(-time.Second).Unix()
	rw.mu.Unlock()

	if _, err := rw.Write([]byte("after-midnight\n")); err != nil {
		t.Fatalf("写入失败: %v", err)
	}
	rw.Close()

	today := readFirst(t, filepath.Join(dir, dailyName("app", ".log")))
	if !strings.Contains(today, "after-midnight") {
		t.Fatalf("跨天后日志没有写进今天的文件:\n%s", today)
	}
	yesterdayFile := filepath.Join(dir, "app."+time.Now().AddDate(0, 0, -1).Format("2006-01-02")+".log")
	if _, err := os.Stat(yesterdayFile); err == nil {
		t.Fatalf("没有任何写入的日期不应该生成文件: %s", yesterdayFile)
	}
}

// 下一个零点的计算：必须是次日 00:00，而不是加 24 小时（夏令时当天会错）
func TestNextMidnightUnix(t *testing.T) {
	loc, err := time.LoadLocation("Asia/Shanghai")
	if err != nil {
		t.Skip("没有时区数据")
	}
	cases := []time.Time{
		time.Date(2026, 12, 7, 0, 0, 0, 0, loc),
		time.Date(2026, 12, 7, 23, 59, 59, 0, loc),
		time.Date(2026, 12, 31, 23, 59, 59, 0, loc),
	}
	for _, c := range cases {
		got := time.Unix(nextMidnightUnix(c), 0).In(loc)
		y, m, d := c.Date()
		want := time.Date(y, m, d+1, 0, 0, 0, 0, loc)
		if !got.Equal(want) {
			t.Fatalf("%s 的下一个零点应为 %s，实际 %s", c, want, got)
		}
	}
}

// 跨天判断的两种写法成本对比：Unix() 比较 vs YearDay() 分解
var benchSink bool

func BenchmarkRotateCheckUnix(b *testing.B) {
	next := time.Now().Add(time.Hour).Unix()
	for i := 0; i < b.N; i++ {
		benchSink = time.Now().Unix() >= next
	}
}

func BenchmarkRotateCheckYearDay(b *testing.B) {
	now := time.Now()
	y, d := now.Year(), now.YearDay()
	for i := 0; i < b.N; i++ {
		t := time.Now()
		benchSink = t.Year() == y && t.YearDay() == d
	}
}

// 整条写入路径的成本：用于判断 5.6ns 的跨天判断占比
var benchLine = []byte(`{"level":"INFO","time":"2026-12-07 11:00:00.000","msg":"benchmark line","caller":"bench.go:1"}` + "\n")

// 带跨天判断的原始写入（本次实现的 Write）
func BenchmarkWriteWithCheck(b *testing.B) {
	dir := b.TempDir()
	_, rw := getLogWriter(filepath.Join(dir, "bench.log"), 1000, 1, 1, false)
	defer rw.Close()

	b.SetBytes(int64(len(benchLine)))
	b.ResetTimer()
	for i := 0; i < b.N; i++ {
		rw.Write(benchLine)
	}
}

// 去掉跨天判断的原始写入，差值即判断成本在全路径中的占比
func BenchmarkWriteNoCheck(b *testing.B) {
	dir := b.TempDir()
	_, rw := getLogWriter(filepath.Join(dir, "bench.log"), 1000, 1, 1, false)
	defer rw.Close()

	b.SetBytes(int64(len(benchLine)))
	b.ResetTimer()
	for i := 0; i < b.N; i++ {
		rw.mu.Lock()
		rw.currentFile.Write(benchLine)
		rw.mu.Unlock()
	}
}

// 完整 zap 路径：编码 + core 分发 + 写入
func BenchmarkZapInfo(b *testing.B) {
	dir := b.TempDir()
	cfg := testConfig(dir)
	cfg.MaxSize = 1000
	zl, cleanup, err := New(cfg)
	if err != nil {
		b.Fatalf("New 失败: %v", err)
	}
	defer cleanup()

	b.ResetTimer()
	for i := 0; i < b.N; i++ {
		zl.Info("benchmark line", zap.String("k", "v"))
	}
}

// historyFile 在 dir 下造一个指定日期、指定名字的空日志文件
func historyFile(t *testing.T, dir, name string) string {
	t.Helper()
	path := filepath.Join(dir, name)
	if err := os.WriteFile(path, []byte("x\n"), 0o644); err != nil {
		t.Fatalf("造历史文件失败 %s: %v", path, err)
	}
	return path
}

func datedName(base string, daysAgo int, ext string) string {
	return base + "." + time.Now().AddDate(0, 0, -daysAgo).Format(dateLayout) + ext
}

func exists(path string) bool {
	_, err := os.Stat(path)
	return err == nil
}

func cleanupConfig(dir string, maxAge, maxBackups int) LogConfig {
	return LogConfig{
		Level:        "info",
		FileName:     filepath.Join(dir, "app.log"),
		MaxSize:      1000,
		MaxAge:       maxAge,
		MaxBackups:   maxBackups,
		IsStdout:     false,
		IsStackTrace: false,
	}
}

// 只设 maxAge：超过保留天数的日文件被删，保留期内的不动
func TestCleanupDeletesByMaxAge(t *testing.T) {
	dir := t.TempDir()
	f40 := historyFile(t, dir, datedName("app", 40, ".log"))
	f31 := historyFile(t, dir, datedName("app", 31, ".log"))
	f29 := historyFile(t, dir, datedName("app", 29, ".log"))
	f1 := historyFile(t, dir, datedName("app", 1, ".log"))

	_, cleanup, err := New(cleanupConfig(dir, 30, 0))
	if err != nil {
		t.Fatalf("New 失败: %v", err)
	}
	defer cleanup()

	if exists(f40) || exists(f31) {
		t.Fatalf("超过 30 天的日文件应被删除：40天=%v 31天=%v", exists(f40), exists(f31))
	}
	if !exists(f29) || !exists(f1) {
		t.Fatalf("保留期内的日文件不应被删除：29天=%v 1天=%v", exists(f29), exists(f1))
	}
}

// 只设 maxBackups：按日期倒序最多留 N 份，多出来的删掉
func TestCleanupDeletesByMaxBackups(t *testing.T) {
	dir := t.TempDir()
	paths := make(map[int]string)
	for _, d := range []int{1, 2, 3, 4, 5} {
		paths[d] = historyFile(t, dir, datedName("app", d, ".log"))
	}

	_, cleanup, err := New(cleanupConfig(dir, 0, 3))
	if err != nil {
		t.Fatalf("New 失败: %v", err)
	}
	defer cleanup()

	for _, d := range []int{1, 2, 3} {
		if !exists(paths[d]) {
			t.Fatalf("%d 天前的文件应保留（maxBackups=3）", d)
		}
	}
	for _, d := range []int{4, 5} {
		if exists(paths[d]) {
			t.Fatalf("%d 天前的文件应被删除（maxBackups=3，只留最新 3 份）", d)
		}
	}
}

// 两个都设：满足任一条就删（超份数 或 超天数），取更严的那个
func TestCleanupBothTakeStricter(t *testing.T) {
	dir := t.TempDir()
	paths := make(map[int]string)
	for _, d := range []int{40, 35, 10, 5, 1} {
		paths[d] = historyFile(t, dir, datedName("app", d, ".log"))
	}

	_, cleanup, err := New(cleanupConfig(dir, 30, 2))
	if err != nil {
		t.Fatalf("New 失败: %v", err)
	}
	defer cleanup()

	// 按份数：倒序 [1, 5, 10, 35, 40]，第 3 名之后全删 → 10/35/40
	// 按天数：40 和 35 也超 30 天 → 同一条结论
	for _, d := range []int{1, 5} {
		if !exists(paths[d]) {
			t.Fatalf("%d 天前的文件应保留（份数与天数都满足）", d)
		}
	}
	for _, d := range []int{10, 35, 40} {
		if exists(paths[d]) {
			t.Fatalf("%d 天前的文件应被删除（超份数或超天数）", d)
		}
	}
}

// 不误删：别的前缀、别的扩展名、当天正在写的文件
func TestCleanupLeavesForeignAndCurrentFiles(t *testing.T) {
	dir := t.TempDir()
	foreign1 := historyFile(t, dir, "app-old.log")
	foreign2 := historyFile(t, dir, "other."+time.Now().AddDate(0, 0, -40).Format(dateLayout)+".log")
	foreign3 := historyFile(t, dir, datedName("app", 40, ".log.bak"))
	victim := historyFile(t, dir, datedName("app", 40, ".log"))

	cfg := cleanupConfig(dir, 30, 0)
	_, cleanup, err := New(cfg)
	if err != nil {
		t.Fatalf("New 失败: %v", err)
	}
	defer cleanup()

	for _, p := range []string{foreign1, foreign2, foreign3} {
		if !exists(p) {
			t.Fatalf("不属于本写入器的文件被误删: %s", p)
		}
	}
	if exists(victim) {
		t.Fatalf("同前缀同扩展名的过期日文件应被删除: %s", victim)
	}
}
