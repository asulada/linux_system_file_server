package main

// ngram_sqlite.go —— SQLite 版的 N-gram 倒排索引（不使用 FTS5）。
//
// 为什么另做一套：内存 roaring 位图版（file_index.go）在 1..10 的 gram 范围下
// 每名字要占十几 KB，600 万文件就是几 GB 常驻堆，而且每次启动都要从零重建
// （600 万 x 80us 约 8 分钟）。这里把倒排直接落到 SQLite：
//
//   - postings(gram, id) 复合主键 + WITHOUT ROWID，主键即覆盖索引，查询不回表
//   - gram_df(gram, df) 存文档频率，查询时用来挑最小的 gram 当驱动集
//   - meta(key, value) 存格式版本、节点数与节点指纹，用于判断能否复用
//
// 索引里存的是 1..10 长度的 gram（ngramSQLiteMax），与内存后端一致：长度
// 不超过 10 的关键词整词查一次表即可命中；超过 10 的由查询侧切成 10 字窗口
// 求交，再回到原名做一次 strings.Contains 验证 —— 求交只保证"这些窗口都
// 出现过"，不保证连续和顺序，验证那一步不能省。

import (
	"cmp"
	"database/sql"
	"fmt"
	"hash/fnv"
	"os"
	"slices"
	"sort"
	"strings"
	"sync"
	"sync/atomic"
	"time"

	_ "github.com/ncruces/go-sqlite3/driver"
)

const (
	// ngramSQLiteVersion 索引格式版本。改了 gram 规则或表结构就 +1，
	// 旧库会在启动时被判定为不兼容而整体重建。
	ngramSQLiteVersion = 2

	// ngramSQLiteMax 建索引时 gram 的最大长度，1..10 全部长度。
	// 与内存后端一致，长关键词能整词命中，不用求交。
	ngramSQLiteMax = 10

	// ngramSQLiteBatch 单个事务里写入的节点数。太大提交时抖动明显，
	// 太小 WAL 与 fsync 次数过多。
	ngramSQLiteBatch = 500

	// ngramFlushInterval 运行期增量写入的攒批窗口：同一个窗口内的变更合成
	// 一个事务提交，把「每个文件一次提交」摊薄成「每秒一次提交」。
	// 代价是新增/改名最多晚这么久才能在 /search 里查到；删除不受影响，
	// 因为候选集回来时还会在内存索引里二次校验，已删节点会被过滤掉。
	ngramFlushInterval = time.Second

	// ngramFlushMax 攒批队列的容量。队列满了丢的是"索引更新"而不是主索引，
	// 下次重建会自动修好，所以宁可丢也不阻塞事件循环。
	ngramFlushMax = 300000
)

// ngramItem 一次索引写入的最小单位：索引对象是节点 ID + 它的完整路径。
type ngramItem struct {
	id   uint64
	name string
}

var (
	ngramDB   *sql.DB
	ngramDBMu sync.Mutex
	// ngramDBPath 当前库文件路径。重建时整份删掉重开，所以要记着它。
	ngramDBPath string

	// ngramQueue 运行期增量操作的攒批队列，由 ngramWriterLoop 单独消费。
	ngramQueue     chan ngramOp
	ngramFlushDone chan struct{}

	// ngramRebuilding 全量重建期间置位：此时不能让攒批线程往正在重建的表里写，
	// 否则会和新写入的行交错，df 也会重复计数。重建结束后队列里的操作原样补上。
	ngramRebuilding atomic.Bool
)

// ngramOp 队列里的一条增量操作。
type ngramOp struct {
	remove bool
	item   ngramItem
}

// ngramHash 与内存版共用同一套 FNV-1a，保证两套后端算出的 gram 键一致，
// 便于互相校验，也避免将来切换后端时语义漂移。
func ngramHash(s string) uint64 {
	h := fnv.New64a()
	h.Write([]byte(s))
	return h.Sum64()
}

// ngramGrams 把路径切成去重后的 gram 哈希列表。
//
// 切块规则必须与 file_index.go 的 splitRegexp 完全一致：关键词查询时要用
// 同一条规则切，否则 "_"、"+" 之类的分隔符会让两边对不上。
func ngramGrams(name string) []uint64 {
	chunks := splitRegexp.Split(strings.ToLower(name), -1)
	seen := make(map[uint64]struct{}, 64)
	out := make([]uint64, 0, 64)
	for _, chunk := range chunks {
		runes := []rune(chunk)
		n := len(runes)
		for i := 0; i < n; i++ {
			for length := 1; length <= ngramSQLiteMax && i+length <= n; length++ {
				h := ngramHash(string(runes[i : i+length]))
				if _, ok := seen[h]; ok {
					continue
				}
				seen[h] = struct{}{}
				out = append(out, h)
			}
		}
	}
	return out
}

// ngramDBOpen 打开（或创建）倒排库。
//
// 用单连接：SQLite 同一时刻只允许一个写者，多连接只会把竞争从应用层挪到
// busy_timeout 上。读也多不到哪去 —— 求交是短查询，串行足够。
func ngramDBOpen(path string) error {
	if err := ngramDBOpenRaw(path, false); err != nil {
		// 库文件是可重建产物：格式坏了就直接删掉重来，不让服务起不来。
		logger.Warnw("倒排库打开失败，删除后重建", "路径", path, "error", err)
		if err := ngramDBRemoveFiles(path); err != nil {
			return err
		}
		if err := ngramDBOpenRaw(path, false); err != nil {
			return err
		}
	}
	// 运行期的增删改走攒批线程，「一个文件一次提交」会拖死事件循环。
	startNgramWriter()
	return nil
}

// ngramDBRemoveFiles 删除库文件及 WAL/SHM 附属文件。
func ngramDBRemoveFiles(path string) error {
	for _, p := range []string{path, path + "-wal", path + "-shm"} {
		if err := os.Remove(p); err != nil && !os.IsNotExist(err) {
			return fmt.Errorf("删除倒排库文件失败: %w", err)
		}
	}
	return nil
}

// ngramDBOpenRaw 建立连接并建表。buildMode 为真时把同步关掉（synchronous=OFF），
// 页缓存放大到 128MB。日志模式仍用 WAL：实测在 VM 的虚拟磁盘上，
// journal_mode=OFF 会让页写入变成对主库的随机写，100 万节点建库从 31 分钟
// 涨到 48 分钟；WAL 的顺序追加反而更快。
func ngramDBOpenRaw(path string, buildMode bool) error {
	sync := "NORMAL"
	cache := -65536
	if buildMode {
		sync = "OFF"
		cache = -131072
	}
	dsn := "file:" + path + "?_pragma=busy_timeout(5000)&_pragma=journal_mode(WAL)" +
		"&_pragma=synchronous(" + sync + ")&_pragma=cache_size(" + fmt.Sprint(cache) + ")"
	db, err := sql.Open("sqlite3", dsn)
	if err != nil {
		return fmt.Errorf("打开倒排库失败: %w", err)
	}
	db.SetMaxOpenConns(1)

	schema := []string{
		`CREATE TABLE IF NOT EXISTS postings (
			gram INTEGER NOT NULL,
			id   INTEGER NOT NULL,
			PRIMARY KEY (gram, id)
		) WITHOUT ROWID`,
		`CREATE TABLE IF NOT EXISTS gram_df (
			gram INTEGER PRIMARY KEY,
			df   INTEGER NOT NULL
		) WITHOUT ROWID`,
		`CREATE TABLE IF NOT EXISTS meta (
			key   TEXT PRIMARY KEY,
			value TEXT NOT NULL
		)`,
	}
	for _, q := range schema {
		if _, err := db.Exec(q); err != nil {
			db.Close()
			return fmt.Errorf("建表失败: %w", err)
		}
	}

	if err := db.Ping(); err != nil {
		db.Close()
		return fmt.Errorf("倒排库不可用: %w", err)
	}

	if buildMode {
		// 建库期间独占文件，省掉每批提交的共享锁协商。
		if _, err := db.Exec(`PRAGMA locking_mode = EXCLUSIVE`); err != nil {
			db.Close()
			return fmt.Errorf("设置独占模式失败: %w", err)
		}
	}
	ngramDB = db
	ngramDBPath = path
	return nil
}

// ngramDBCreateFresh 关掉当前连接、整份删掉库文件，再以建库模式重新打开。
//
// 不用 DELETE 清表：5240 万行清了文件还是 1 GB，中途被打断还留一个空壳；
// 直接换文件是 O(1)，磁盘当场回收。库是纯派生数据，删了没有任何损失。
func ngramDBCreateFresh() error {
	stopNgramWriter()

	ngramDBMu.Lock()
	if ngramDB != nil {
		_, _ = ngramDB.Exec(`PRAGMA wal_checkpoint(TRUNCATE)`)
		_ = ngramDB.Close()
		ngramDB = nil
	}
	ngramDBMu.Unlock()

	path := ngramDBPath
	if path == "" {
		return fmt.Errorf("倒排库路径为空")
	}
	if err := ngramDBRemoveFiles(path); err != nil {
		return err
	}
	return ngramDBOpenRaw(path, true)
}

// ngramDBFinishBuild 建库收尾：解除独占并把日志模式切回 WAL。
func ngramDBFinishBuild() error {
	ngramDBMu.Lock()
	defer ngramDBMu.Unlock()
	if ngramDB == nil {
		return nil
	}
	if _, err := ngramDB.Exec(`PRAGMA locking_mode = NORMAL`); err != nil {
		return err
	}
	if _, err := ngramDB.Exec(`PRAGMA journal_mode = WAL`); err != nil {
		return err
	}
	return nil
}

// ngramDBClose 关闭倒排库。关闭前把 WAL 合并回主库，避免残留 -wal 文件。
func ngramDBClose() {
	// 先把攒批队列里还没落库的变更刷完，否则它们会随着进程退出一起丢掉。
	stopNgramWriter()

	// 关库前把当前节点集合的指纹写回 meta。
	// 建库时的指纹是按当时的内存索引算的，运行期只要增删改过节点就对不上了；
	// 不刷新的话，每次优雅重启都会白重建一遍（100 万节点要半小时）。
	// 这里从 Nodes 现算，跟建库用的是同一个函数，不会漂移；
	// 进程被 kill -9 时走不到这行，指纹仍旧过期，下次启动照样重建——这是有意的保守。
	ngramDBSyncMeta()

	ngramDBMu.Lock()
	defer ngramDBMu.Unlock()
	if ngramDB == nil {
		return
	}
	_, _ = ngramDB.Exec(`PRAGMA wal_checkpoint(TRUNCATE)`)
	_ = ngramDB.Close()
	ngramDB = nil
}

// ngramDBSyncMeta 用当前内存索引重算节点数与指纹并写回 meta。
func ngramDBSyncMeta() {
	if ngramDB == nil {
		return
	}
	mu.RLock()
	nodeCount := len(Nodes)
	mu.RUnlock()
	fingerprint := ngramIndexFingerprint()
	if err := ngramDBWriteMeta(nodeCount, fingerprint); err != nil {
		logger.Errorw("更新倒排库指纹失败", "error", err)
		return
	}
	logger.Infow("已写回倒排库指纹", "节点数", nodeCount)
}

// startNgramWriter 启动攒批写入线程。由 ngramDBOpen 调用，可重复调用。
func startNgramWriter() {
	if ngramQueue != nil {
		return
	}
	ngramQueue = make(chan ngramOp, ngramFlushMax)
	ngramFlushDone = make(chan struct{})
	go ngramWriterLoop(ngramQueue, ngramFlushDone)
}

// stopNgramWriter 关闭队列并等待最后一批落库，幂等。
func stopNgramWriter() {
	q, done := ngramQueue, ngramFlushDone
	if q == nil {
		return
	}
	ngramQueue, ngramFlushDone = nil, nil
	close(q)
	<-done
}

// ngramWriterLoop 消费增量队列：攒满 ngramSQLiteBatch 条或等满一个
// ngramFlushInterval 就提交一次。全量重建期间不写库，只在队列里排队。
func ngramWriterLoop(q chan ngramOp, done chan struct{}) {
	defer close(done)

	pending := make([]ngramOp, 0, ngramSQLiteBatch)
	ticker := time.NewTicker(ngramFlushInterval)
	defer ticker.Stop()

	for {
		select {
		case op, ok := <-q:
			if !ok {
				flushNgramOps(pending)
				return
			}
			pending = append(pending, op)
			if len(pending) >= ngramSQLiteBatch && !ngramRebuilding.Load() {
				flushNgramOps(pending)
				pending = pending[:0]
			}
		case <-ticker.C:
			if len(pending) == 0 || ngramRebuilding.Load() {
				continue
			}
			flushNgramOps(pending)
			pending = pending[:0]
		}
	}
}

// flushNgramOps 把攒下的一批操作写库。
//
// 同一个 id 在一次 flush 里只认最后一次操作：改名的典型序列是
// remove(旧名) -> add(新名)，两次都做等于白删白插；重建期间攒下来的
// 重复操作也会被压成一次。
func flushNgramOps(ops []ngramOp) {
	if len(ops) == 0 {
		return
	}
	last := make(map[uint64]int, len(ops))
	for i, op := range ops {
		last[op.item.id] = i
	}
	adds := make([]ngramItem, 0, len(ops))
	dels := make([]ngramItem, 0, 8)
	for i, op := range ops {
		if last[op.item.id] != i {
			continue
		}
		if op.remove {
			dels = append(dels, op.item)
			continue
		}
		adds = append(adds, op.item)
	}
	if len(dels) > 0 {
		if err := ngramDBRemoveItems(dels); err != nil {
			logger.Errorw("倒排库增量删除失败", "条数", len(dels), "error", err)
		}
	}
	if len(adds) > 0 {
		if err := ngramDBAddBatch(adds, true); err != nil {
			logger.Errorw("倒排库增量写入失败", "条数", len(adds), "error", err)
		}
	}
}

// enqueueNgramOp 把一条增量操作放进队列；队列不可用时退化成同步写入。
func enqueueNgramOp(op ngramOp) bool {
	q := ngramQueue
	if q == nil {
		return false
	}
	select {
	case q <- op:
		return true
	default:
		logger.Warnw("倒排库增量队列已满，本次变更放弃入库（重建后会修正）",
			"id", op.item.id, "删除", op.remove)
		return true
	}
}

// ngramDBMeta 读 meta 表的一个键，缺省返回空串。
func ngramDBMeta(key string) string {
	var v string
	if err := ngramDB.QueryRow(`SELECT value FROM meta WHERE key = ?`, key).Scan(&v); err != nil {
		return ""
	}
	return v
}

// ngramMix64 是 splitmix64 的终混函数，用来把 (id, name) 摊平再累加。
func ngramMix64(x uint64) uint64 {
	x ^= x >> 30
	x *= 0xbf58476d1ce4e5b9
	x ^= x >> 27
	x *= 0x94d049bb133111eb
	x ^= x >> 31
	return x
}

// ngramIndexFingerprint 计算当前节点集合的指纹，用来判断倒排库是否还对得上。
//
// 累加和满足交换律，与 map 遍历顺序无关。只比节点数是不够的：切到内存后端
// 跑过一段（或换了快照但数量恰好相同）之后，库里的 gram 与索引已经不一致，
// 节点数却一样，会静默复用一个错的库。
func ngramIndexFingerprint() uint64 {
	mu.RLock()
	defer mu.RUnlock()

	var sum uint64
	for id, node := range Nodes {
		name := Store.Get(node.NameOff, node.NameLen)
		sum += ngramMix64(id ^ ngramHash(name))
	}
	return sum
}

// ngramDBCheckReusable 判断现有库能否直接复用。
//
// 校验三项：格式版本、上次建好时的节点数、节点集合指纹。任何一项不符
// 说明索引与库已经错位（换过快照、手工删过库、或曾在内存后端跑过），
// 返回 false 走全量重建。不做逐条校验：增量写入是跟随 Upsert/Remove 的。
func ngramDBCheckReusable(nodeCount int, fingerprint uint64) bool {
	if v := ngramDBMeta("version"); v != fmt.Sprint(ngramSQLiteVersion) {
		logger.Warnw("倒排库格式版本不符，需要重建", "库内", v, "期望", ngramSQLiteVersion)
		return false
	}
	if v := ngramDBMeta("nodes"); v != fmt.Sprint(nodeCount) {
		logger.Warnw("倒排库节点数不符，需要重建", "库内", v, "当前", nodeCount)
		return false
	}
	if v := ngramDBMeta("fingerprint"); v != fmt.Sprint(fingerprint) {
		logger.Warnw("倒排库指纹不符，需要重建", "库内", v, "当前", fingerprint)
		return false
	}
	var rows int64
	if err := ngramDB.QueryRow(`SELECT COUNT(*) FROM postings`).Scan(&rows); err != nil {
		return false
	}
	return rows > 0
}

// ngramDBWriteMeta 在建库完全结束后写入版本号、节点数与指纹。
func ngramDBWriteMeta(nodeCount int, fingerprint uint64) error {
	if ngramDB == nil {
		return nil
	}
	tx, err := ngramDB.Begin()
	if err != nil {
		return err
	}
	pairs := [][2]string{
		{"version", fmt.Sprint(ngramSQLiteVersion)},
		{"nodes", fmt.Sprint(nodeCount)},
		{"fingerprint", fmt.Sprint(fingerprint)},
	}
	for _, kv := range pairs {
		if _, err := tx.Exec(`INSERT OR REPLACE INTO meta(key, value) VALUES(?, ?)`, kv[0], kv[1]); err != nil {
			tx.Rollback()
			return err
		}
	}
	return tx.Commit()
}

// ngramDBAddBatch 批量写入一批节点的 gram。
//
// 整批走同一个事务：63 个 gram x 500 个文件 = 3 万多次 Exec 只提交一次。
// 分开提交会把写入速度打到原来的几十分之一。
func ngramDBAddBatch(items []ngramItem, maintainDF bool) error {
	if ngramDB == nil || len(items) == 0 {
		return nil
	}
	// 建库路径换成"摊平 + 排序 + 多行 VALUES"：B 树按 gram 顺序追加，
	// 页填满即分裂，不用反复插入随机位置。
	if !maintainDF {
		return ngramDBAddBatchBuild(items)
	}
	ngramDBMu.Lock()
	defer ngramDBMu.Unlock()

	tx, err := ngramDB.Begin()
	if err != nil {
		return err
	}
	insPost, err := tx.Prepare(`INSERT OR IGNORE INTO postings(gram, id) VALUES(?, ?)`)
	if err != nil {
		tx.Rollback()
		return err
	}
	defer insPost.Close()

	var updDF *sql.Stmt
	if maintainDF {
		updDF, err = tx.Prepare(`INSERT INTO gram_df(gram, df) VALUES(?, 1)
		ON CONFLICT(gram) DO UPDATE SET df = df + 1`)
		if err != nil {
			tx.Rollback()
			return err
		}
		defer updDF.Close()
	}

	for _, it := range items {
		for _, g := range ngramGrams(it.name) {
			res, err := insPost.Exec(int64(g), int64(it.id))
			if err != nil {
				tx.Rollback()
				return err
			}
			// 行已存在说明这条 gram 早就计过数，再自增 df 会让频率虚高、
			// 驱动集选错，最后连 df<=0 的清理都会算错。
			if n, _ := res.RowsAffected(); n == 0 {
				continue
			}
			if updDF != nil {
				if _, err := updDF.Exec(int64(g)); err != nil {
					tx.Rollback()
					return err
				}
			}
		}
	}
	return tx.Commit()
}

// ngramDBAddBatchBuild 建库专用写入：先摊平全部 (gram,id)，按主键排序，
// 再用多行 VALUES 一口气写。每个事务仍是 ngramSQLiteBatch 个节点。
func ngramDBAddBatchBuild(items []ngramItem) error {
	type pair struct{ gram, id int64 }
	pairs := make([]pair, 0, len(items)*16)
	for _, it := range items {
		for _, g := range ngramGrams(it.name) {
			pairs = append(pairs, pair{int64(g), int64(it.id)})
		}
	}
	if len(pairs) == 0 {
		return nil
	}
	sort.Slice(pairs, func(i, j int) bool {
		if pairs[i].gram != pairs[j].gram {
			return pairs[i].gram < pairs[j].gram
		}
		return pairs[i].id < pairs[j].id
	})

	ngramDBMu.Lock()
	defer ngramDBMu.Unlock()

	tx, err := ngramDB.Begin()
	if err != nil {
		return err
	}
	const perStmt = 200
	var sb strings.Builder
	args := make([]any, 0, perStmt*2)
	for i := 0; i < len(pairs); i += perStmt {
		end := i + perStmt
		if end > len(pairs) {
			end = len(pairs)
		}
		sb.Reset()
		sb.WriteString(`INSERT OR IGNORE INTO postings(gram, id) VALUES`)
		args = args[:0]
		for k := i; k < end; k++ {
			if k > i {
				sb.WriteByte(',')
			}
			sb.WriteString("(?,?)")
			args = append(args, pairs[k].gram, pairs[k].id)
		}
		if _, err := tx.Exec(sb.String(), args...); err != nil {
			tx.Rollback()
			return err
		}
	}
	return tx.Commit()
}

// ngramDBBuildDF 用一条 GROUP BY 重建整张 gram_df。
//
// 建库时逐行维护 df 要额外跑 53 次 upsert/节点，实测占整个建库时间的一半
// （100 万行 12.5s vs 0.59s）。全量构建时 postings 才是唯一真值，直接数出来更快。
func ngramDBBuildDF() error {
	if ngramDB == nil {
		return nil
	}
	ngramDBMu.Lock()
	defer ngramDBMu.Unlock()

	tx, err := ngramDB.Begin()
	if err != nil {
		return err
	}
	if _, err := tx.Exec(`DELETE FROM gram_df`); err != nil {
		tx.Rollback()
		return err
	}
	if _, err := tx.Exec(`INSERT INTO gram_df(gram, df)
		SELECT gram, count(*) FROM postings GROUP BY gram`); err != nil {
		tx.Rollback()
		return err
	}
	return tx.Commit()
}

// ngramDBRemoveItems 批量删除一批节点的 gram。
//
// df 减到 <=0 时直接删行：留着 df=0 的行会让驱动集排序把它排到最前面，
// 每次查询都白扫一次空表。
func ngramDBRemoveItems(items []ngramItem) error {
	if ngramDB == nil || len(items) == 0 {
		return nil
	}
	ngramDBMu.Lock()
	defer ngramDBMu.Unlock()

	tx, err := ngramDB.Begin()
	if err != nil {
		return err
	}
	delPost, err := tx.Prepare(`DELETE FROM postings WHERE gram = ? AND id = ?`)
	if err != nil {
		tx.Rollback()
		return err
	}
	defer delPost.Close()
	decDF, err := tx.Prepare(`UPDATE gram_df SET df = df - 1 WHERE gram = ?`)
	if err != nil {
		tx.Rollback()
		return err
	}
	defer decDF.Close()
	dropDF, err := tx.Prepare(`DELETE FROM gram_df WHERE gram = ? AND df <= 0`)
	if err != nil {
		tx.Rollback()
		return err
	}
	defer dropDF.Close()

	for _, it := range items {
		for _, g := range ngramGrams(it.name) {
			res, err := delPost.Exec(int64(g), int64(it.id))
			if err != nil {
				tx.Rollback()
				return err
			}
			// 行不存在说明这条 gram 从来没计过数（重复删除、或建库时被
			// OR IGNORE 挡掉），此时再减 df 会把频率减成负数。
			if n, _ := res.RowsAffected(); n == 0 {
				continue
			}
			if _, err := decDF.Exec(int64(g)); err != nil {
				tx.Rollback()
				return err
			}
			if _, err := dropDF.Exec(int64(g)); err != nil {
				tx.Rollback()
				return err
			}
		}
	}
	return tx.Commit()
}

// ngramDBGramDFs 返回每个 gram 的文档频率；有任何一个 gram 不存在时返回
// ok=false —— 那说明这个三元组根本没进过索引，候选集必然为空，可以直接短路。
func ngramDBGramDFs(grams []uint64) ([]int64, bool, error) {
	dfs := make([]int64, len(grams))
	for i, g := range grams {
		var df int64
		err := ngramDB.QueryRow(`SELECT df FROM gram_df WHERE gram = ?`, int64(g)).Scan(&df)
		if err == sql.ErrNoRows {
			return nil, false, nil
		}
		if err != nil {
			return nil, false, err
		}
		dfs[i] = df
	}
	return dfs, true, nil
}

// ngramDBIntersect 求多个 gram 的交集，返回节点 ID。
//
// 两种情形：
//   - 只有一个 gram：直接扫它的 posting
//   - 多个 gram：按 df 升序，最小那个当驱动集，其余用 EXISTS 精确探测。
//     等价于内存版"按 cardinality 升序求交"，但不用把中间集合物化成临时表。
func ngramDBIntersect(grams []uint64) ([]uint64, bool, error) {
	if ngramDB == nil || len(grams) == 0 {
		return nil, false, nil
	}
	dfs, ok, err := ngramDBGramDFs(grams)
	if err != nil {
		return nil, false, err
	}
	if !ok {
		return nil, false, nil
	}

	order := make([]int, len(grams))
	for i := range order {
		order[i] = i
	}
	sort.Slice(order, func(a, b int) bool { return dfs[order[a]] < dfs[order[b]] })

	if len(grams) == 1 {
		ids, err := ngramDBScanGram(grams[order[0]])
		return ids, true, err
	}

	var sb strings.Builder
	sb.WriteString("SELECT p0.id FROM postings p0 WHERE p0.gram = ?")
	args := make([]any, 0, len(grams))
	args = append(args, int64(grams[order[0]]))
	for i := 1; i < len(order); i++ {
		fmt.Fprintf(&sb, " AND EXISTS (SELECT 1 FROM postings p%d WHERE p%d.gram = ? AND p%d.id = p0.id)",
			i, i, i)
		args = append(args, int64(grams[order[i]]))
	}
	ids, err := ngramDBCollect(sb.String(), args...)
	return ids, true, err
}

// ngramDBScanGram 取单个 gram 的全部节点 ID。
func ngramDBScanGram(gram uint64) ([]uint64, error) {
	return ngramDBCollect(`SELECT id FROM postings WHERE gram = ?`, int64(gram))
}

func ngramDBCollect(query string, args ...any) ([]uint64, error) {
	rows, err := ngramDB.Query(query, args...)
	if err != nil {
		return nil, err
	}
	defer rows.Close()

	out := make([]uint64, 0, 1024)
	for rows.Next() {
		var id int64
		if err := rows.Scan(&id); err != nil {
			return nil, err
		}
		out = append(out, uint64(id))
	}
	return out, rows.Err()
}

// ngramDBStats 返回 posting 行数与唯一 gram 数，用于日志与运维排查。
func ngramDBStats() (int64, int64) {
	if ngramDB == nil {
		return 0, 0
	}
	var rows, grams int64
	_ = ngramDB.QueryRow(`SELECT COUNT(*) FROM postings`).Scan(&rows)
	_ = ngramDB.QueryRow(`SELECT COUNT(*) FROM gram_df`).Scan(&grams)
	return rows, grams
}

// ---------------------------------------------------------------------------
// 查询侧
// ---------------------------------------------------------------------------

// intersectIDs 求两个升序 ID 切片的交集，返回新切片。
func intersectIDs(a, b []uint64) []uint64 {
	if len(a) == 0 || len(b) == 0 {
		return nil
	}
	out := make([]uint64, 0, min(len(a), len(b)))
	i, j := 0, 0
	for i < len(a) && j < len(b) {
		switch {
		case a[i] < b[j]:
			i++
		case a[i] > b[j]:
			j++
		default:
			out = append(out, a[i])
			i++
			j++
		}
	}
	return out
}

// ensureSorted 只在确实无序时才排序。SQLite 走 (gram,id) 主键扫描时天然有序，
// 这一遍 O(n) 检查比无脑 sort.Slice 便宜。
func ensureSorted(ids []uint64) []uint64 {
	for i := 1; i < len(ids); i++ {
		if ids[i] < ids[i-1] {
			sort.Slice(ids, func(a, b int) bool { return ids[a] < ids[b] })
			return ids
		}
	}
	return ids
}

// ngramSQLiteBlockSet 把一个"块"（不含分隔符的连续串）变成候选 ID 集合。
//
// 返回 ok=false 表示这个块里至少有一个 gram 不在索引中 —— 那这个块不可能
// 出现在任何文件名里，整条查询可以直接短路，不用再去验证。
func ngramSQLiteBlockSet(blk string) ([]uint64, bool) {
	rs := []rune(blk)
	grams := make([]uint64, 0, 8)
	if len(rs) <= ngramSQLiteMax {
		grams = append(grams, ngramHash(blk))
	} else {
		seen := make(map[uint64]struct{}, len(rs))
		for i := 0; i+ngramSQLiteMax <= len(rs); i++ {
			h := ngramHash(string(rs[i : i+ngramSQLiteMax]))
			if _, dup := seen[h]; dup {
				continue
			}
			seen[h] = struct{}{}
			grams = append(grams, h)
		}
	}
	ids, ok, err := ngramDBIntersect(grams)
	if err != nil {
		logger.Errorw("倒排库查询失败", "块", blk, "error", err)
		return nil, false
	}
	if !ok {
		return nil, false
	}
	return ensureSorted(ids), true
}

// ngramSQLiteSearch 用倒排库完成一次关键词查询。
//
// 流程：关键词 -> 按 splitRegexp 切块 -> 块内取材（<=10 字整块查表，>10 字
// 切 10 字窗口求交）-> 块与块 AND -> 回到原名 strings.Contains 精确验证。
//
// 验证不可省：窗口求交只保证"这些片段都出现过"，顺序和连续性都没有约束，
// "季度财务" 的候选集里会混进 "财度季务"。
func ngramSQLiteSearch(keywords []string) []uint64 {
	var acc []uint64
	started := false
	valid := make([]string, 0, len(keywords))

	for _, raw := range keywords {
		kw := strings.ToLower(strings.TrimSpace(raw))
		if kw == "" {
			continue
		}
		valid = append(valid, kw)
		for _, blk := range splitRegexp.Split(kw, -1) {
			if blk == "" {
				continue
			}
			ids, ok := ngramSQLiteBlockSet(blk)
			if !ok {
				return nil
			}
			if !started {
				acc, started = ids, true
			} else {
				acc = intersectIDs(acc, ids)
			}
			if len(acc) == 0 {
				return nil
			}
		}
	}
	if len(valid) == 0 || len(acc) == 0 {
		return nil
	}

	// 精确验证：候选集通常已经很小，逐条取路径判断是否真的包含关键词。
	mu.RLock()
	defer mu.RUnlock()
	out := make([]uint64, 0, len(acc))
	for _, id := range acc {
		node, exists := Nodes[id]
		if !exists {
			continue
		}
		p := strings.ToLower(Store.Get(node.PathOff, node.PathLen))
		hit := true
		for _, kw := range valid {
			if !strings.Contains(p, kw) {
				hit = false
				break
			}
		}
		if hit {
			out = append(out, id)
		}
	}
	return out
}

// ---------------------------------------------------------------------------
// 构建与全量重建
// ---------------------------------------------------------------------------

// ngramSQLiteMode 是否使用 SQLite 倒排后端。由配置项 ngramBackend 决定，
// 默认仍是内存位图；切换后端只影响 /search 的取候选方式，接口与分页不变。
func ngramSQLiteMode() bool {
	return ngramBackend == "sqlite"
}

// buildNgramSQLiteIndex 为当前全部节点建立或复用倒排库。
//
// 复用条件（版本一致 + 节点数一致 + 有数据）满足时直接跳过，这是相对内存版
// 最大的好处：600 万节点重启不必再花几分钟重建。
// gramPair 是建库期待写入 postings 的一行。
// gram 用有符号 int64 存：SQLite 的 INTEGER 就是有符号 64 位，排序比较
// 必须和 B 树的键比较顺序一致，才能得到"顺着主键往后追加"的效果。
type gramPair struct {
	gram int64
	id   int64
}

// ngramBuildSorted 全局排序后一次性写入。
//
// 批内排序只能把随机写压缩在一个批次里（500 个节点约 2.6 万行），跨批次依旧
// 是乱序，B 树每插一行都要跳到另一个页。实测 5.24M 行：乱序 11.9s、全局有序
// 4.1s。代价是整份 (gram,id) 要摊在内存里，100 万节点约 0.8GB。
func ngramBuildSorted(items []ngramItem) int {
	pairs := make([]gramPair, 0, len(items)*52)
	for _, it := range items {
		for _, g := range ngramGrams(it.name) {
			pairs = append(pairs, gramPair{gram: int64(g), id: int64(it.id)})
		}
	}

	sortStart := time.Now()
	slices.SortFunc(pairs, func(a, b gramPair) int {
		if c := cmp.Compare(a.gram, b.gram); c != 0 {
			return c
		}
		return cmp.Compare(a.id, b.id)
	})
	logger.Infow("倒排库排序完成", "行数", len(pairs), "耗时", time.Since(sortStart).String())

	if err := ngramDBInsertSorted(pairs); err != nil {
		logger.Errorw("写入倒排库失败", "error", err)
		return -1
	}
	return len(items)
}

// ngramBuildBatched 是节点过多时的退路：按批生成、批内排序、逐批写入。
// 慢，但内存占用恒定，不会因为一次摊平整份倒排把进程撑死。
func ngramBuildBatched(items []ngramItem) int {
	indexed := 0
	for i := 0; i < len(items); i += ngramSQLiteBatch {
		end := i + ngramSQLiteBatch
		if end > len(items) {
			end = len(items)
		}
		if err := ngramDBAddBatch(items[i:end], false); err != nil {
			logger.Errorw("写入倒排库失败", "已写入", indexed, "error", err)
			return -1
		}
		indexed += end - i
	}
	return indexed
}

// ngramDBInsertSorted 在一个事务里把已排好序的 (gram,id) 写进 postings。
func ngramDBInsertSorted(pairs []gramPair) error {
	if len(pairs) == 0 {
		return nil
	}
	ngramDBMu.Lock()
	defer ngramDBMu.Unlock()

	tx, err := ngramDB.Begin()
	if err != nil {
		return err
	}
	const perStmt = 200
	var sb strings.Builder
	args := make([]any, 0, perStmt*2)
	start := time.Now()
	for i := 0; i < len(pairs); i += perStmt {
		end := i + perStmt
		if end > len(pairs) {
			end = len(pairs)
		}
		sb.Reset()
		sb.WriteString(`INSERT OR IGNORE INTO postings(gram, id) VALUES`)
		args = args[:0]
		for k := i; k < end; k++ {
			if k > i {
				sb.WriteByte(',')
			}
			sb.WriteString("(?,?)")
			args = append(args, pairs[k].gram, pairs[k].id)
		}
		if _, err := tx.Exec(sb.String(), args...); err != nil {
			tx.Rollback()
			return err
		}
	}
	if err := tx.Commit(); err != nil {
		return err
	}
	logger.Infow("倒排库写入完成", "行数", len(pairs), "耗时", time.Since(start).String())
	return nil
}

func buildNgramSQLiteIndex() {
	if ngramDB == nil {
		logger.Errorw("倒排库未初始化，/search 将返回空结果")
		return
	}

	mu.RLock()
	nodeCount := len(Nodes)
	mu.RUnlock()

	fingerprint := ngramIndexFingerprint()

	if ngramDBCheckReusable(nodeCount, fingerprint) {
		rows, grams := ngramDBStats()
		// 防御：指纹对得上但表是空的（老版本在建库中途被 kill -9 会留下这种库），
		// 直接重建，不要"复用"一份空倒排。
		if nodeCount > 0 && (rows == 0 || grams == 0) {
			logger.Warnw("倒排库元数据完整但表为空，改为重建",
				"节点数", nodeCount, "倒排行数", rows, "唯一gram", grams)
		} else {
			searchReady.Store(true)
			logger.Infow("倒排库复用已有索引",
				"节点数", nodeCount, "倒排行数", rows, "唯一gram", grams)
			return
		}
	}

	// 重建期间必须让 /search 返回"构建中"，否则查询会读到只写了一半的库。
	searchReady.Store(false)

	// 攒批线程同时也要停写，否则它和重建的写入交错，df 会算重。
	ngramRebuilding.Store(true)
	defer ngramRebuilding.Store(false)

	start := time.Now()
	// 整份删库重开：比 DELETE 干净（磁盘当场回收），也顺带把上次半途而废的
	// 残库清掉。打开时按建库场景关掉 WAL 与共享锁，写完由 ngramDBFinishBuild 恢复。
	if err := ngramDBCreateFresh(); err != nil {
		logger.Errorw("重建倒排库失败", "error", err)
		return
	}

	// 分批持读锁取名字、锁外写库：写库是 fsync 密集的，不能卡住事件循环。
	mu.RLock()
	ids := make([]uint64, 0, len(Nodes))
	for id := range Nodes {
		ids = append(ids, id)
	}
	mu.RUnlock()

	// 先只把名字取出来（持锁时间短），gram 生成放到锁外做。
	items := make([]ngramItem, 0, len(ids))
	for i := 0; i < len(ids); i += ngramSQLiteBatch {
		end := i + ngramSQLiteBatch
		if end > len(ids) {
			end = len(ids)
		}
		mu.RLock()
		for _, id := range ids[i:end] {
			if node, ok := Nodes[id]; ok {
				items = append(items, ngramItem{
					id:   id,
					name: Store.Get(node.NameOff, node.NameLen),
				})
			}
		}
		mu.RUnlock()
	}

	// 全局排序后再写：批内排序只能把随机写压缩在一个批次之内，跨批次依旧是
	// 乱序，B 树每插一行都要跳到另一个页。实测 5.24M 行乱序 11.9s、全局有序
	// 4.1s，差 2.9 倍。代价是要一次把整份 (gram,id) 摊在内存里：每个节点
	// 约 52 行、每行 16 字节，100 万节点约 0.8GB。节点再多就退回分批模式，
	// 宁可慢一点也不要 OOM。
	const buildSortMaxNodes = 2000000

	var indexed int
	if len(items) <= buildSortMaxNodes {
		indexed = ngramBuildSorted(items)
	} else {
		indexed = ngramBuildBatched(items)
	}
	if indexed < 0 {
		return
	}

	// postings 写完后一次性数出 df：建库时逐行维护要额外跑 53 次 upsert/节点，
	// 实测占了整个建库时间的一半。
	dfStart := time.Now()
	if err := ngramDBBuildDF(); err != nil {
		logger.Errorw("重建文档频率失败", "error", err)
		return
	}
	logger.Infow("倒排库文档频率重建完成", "耗时", time.Since(dfStart).String())

	// 建库结束，把日志模式与锁模式恢复成运行期配置。
	if err := ngramDBFinishBuild(); err != nil {
		logger.Errorw("恢复倒排库日志模式失败", "error", err)
		return
	}

	// 元数据最后写：中途被 kill -9 的库没有指纹，下次启动必然重建，
	// 不会出现"复用半成品倒排"的情况。
	if err := ngramDBWriteMeta(indexed, fingerprint); err != nil {
		logger.Errorw("写入倒排库元数据失败", "error", err)
		return
	}

	searchReady.Store(true)
	rows, grams := ngramDBStats()
	logger.Infow("倒排库构建完成",
		"节点数", indexed, "倒排行数", rows, "唯一gram", grams,
		"耗时", time.Since(start).String())

	// 重建期间攒批线程是停着的，这里要把它接回来，否则运行期的增删不再入库。
	ngramRebuilding.Store(false)
	startNgramWriter()
}

// ngramSQLiteIndexOne 单条增量写入，供 AddToIndex 分派。
func ngramSQLiteIndexOne(name string, id uint64) {
	op := ngramOp{item: ngramItem{id: id, name: name}}
	if enqueueNgramOp(op) {
		return
	}
	if err := ngramDBAddBatch([]ngramItem{op.item}, true); err != nil {
		logger.Errorw("倒排库增量写入失败", "id", id, "error", err)
	}
}

// ngramSQLiteRemoveOne 单条增量删除，供 RemoveFromIndex 分派。
func ngramSQLiteRemoveOne(name string, id uint64) {
	op := ngramOp{remove: true, item: ngramItem{id: id, name: name}}
	if enqueueNgramOp(op) {
		return
	}
	if err := ngramDBRemoveItems([]ngramItem{op.item}); err != nil {
		logger.Errorw("倒排库增量删除失败", "id", id, "error", err)
	}
}
