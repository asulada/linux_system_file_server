package main

import (
	"database/sql"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net/http"
	"os"
	"path/filepath"
	"sort"
	"strings"
	"sync"
	"sync/atomic"
	"time"

	"github.com/gin-gonic/gin"
	_ "github.com/ncruces/go-sqlite3/driver"
)

// 删除历史的三种来源。内核事件里「删除」和「移出监控区」最终都落到 Remove，
// 用 reason 区分，免得对接端把移走当成真删。
const (
	deleteReasonDeleted = "deleted" // IN_DELETE / IN_DELETE_SELF
	deleteReasonMoved   = "moved_out"
	deleteReasonRecon   = "reconcile" // 溢出对账时发现磁盘上已经没了
)

// 落库节流参数。
//
// 为什么不是「每条事件立刻写库」：rm -rf 一个十万文件的目录会产生十万条
// IN_DELETE 事件，而内核是「子先父后」派发的——收到文件删除的那一刻，
// 还不知道它的父目录马上也要被删。逐条写库等于先写十万条再删掉，
// 磁盘写入量省不下来。
//
// 所以按「roots 下第一层目录」分组做 debounce：同一组内持续有事件就不断
// 往后推，静默 3 秒才落库。此时 rm -rf 已经删完，父目录全都不在内存索引里，
// 子项会在 flushHistoryGroup 里被第一道过滤挡掉，最终只剩目录那一条。
const (
	histFlushSilence  = 3 * time.Second  // 静默多久后落库
	histFlushMaxDelay = 30 * time.Second // 一组最长压制时间，防止删除不停时一直不落库
	histMaxPending    = 200000           // 全局待落库上限，防内存膨胀（约 40MB）

	defaultHistoryLimit = 200
	maxHistoryLimit     = 2000
)

// historyRow 是一条待写入的删除记录。
type historyRow struct {
	Path      string
	Name      string
	Parent    string
	IsDir     bool
	Size      int64
	ModTime   int64
	ModTimeNs int64
	DeletedAt int64
	Reason    string
}

type historyGroup struct {
	rows      []historyRow
	timer     *time.Timer
	firstSeen time.Time
}

var (
	historyDB      *sql.DB
	historyOn      atomic.Bool // 库是否可用；关闭后 recordDelete 直接短路
	historyMu      sync.Mutex
	historyGroups  = make(map[string]*historyGroup)
	historyPending int
	historyClosing bool
)

// initHistoryDB 打开（必要时创建）删除历史库。
//
// 用独立的库文件而不是塞进 index.db：index.db 是定长快照格式，加表就得升
// 索引版本、触发全量重扫；删除历史是只增不改的日志，放 SQLite 里才有
// 「按时间窗查询 + 分页 + 过期清理」的能力。
func initHistoryDB(path string) error {
	if strings.TrimSpace(path) == "" {
		logger.Warn("historyPath 未配置，删除历史功能关闭")
		return nil
	}
	if dir := filepath.Dir(path); dir != "" && dir != "." {
		if err := os.MkdirAll(dir, 0o755); err != nil {
			return fmt.Errorf("创建历史库目录失败: %w", err)
		}
	}

	dsn := "file:" + path + "?_pragma=busy_timeout(5000)&_pragma=journal_mode(WAL)&_pragma=synchronous(NORMAL)"
	db, err := sql.Open("sqlite3", dsn)
	if err != nil {
		return fmt.Errorf("打开历史库失败: %w", err)
	}
	// 单连接：写路径简单，也避免 SQLite 的多写者竞争。
	db.SetMaxOpenConns(1)

	schema := []string{
		`CREATE TABLE IF NOT EXISTS deleted_items (
			id           INTEGER PRIMARY KEY AUTOINCREMENT,
			path         TEXT    NOT NULL,
			name         TEXT    NOT NULL,
			parent_path  TEXT    NOT NULL,
			is_dir       INTEGER NOT NULL,
			size         INTEGER NOT NULL,
			mod_time     INTEGER NOT NULL,
			mod_time_ns  INTEGER NOT NULL,
			deleted_at   INTEGER NOT NULL,
			reason       TEXT    NOT NULL
		)`,
		`CREATE INDEX IF NOT EXISTS idx_deleted_items_at ON deleted_items(deleted_at)`,
		`CREATE INDEX IF NOT EXISTS idx_deleted_items_path ON deleted_items(path)`,
	}
	for _, q := range schema {
		if _, err := db.Exec(q); err != nil {
			db.Close()
			return fmt.Errorf("初始化历史表失败: %w", err)
		}
	}

	historyDB = db
	historyOn.Store(true)
	return nil
}

// historyGroupKey 取「所属 root 之后的第一层」作为分组键。
//
// 取第一层而不是每个父目录：rm -rf 会跨越 a/b/c 很多层，按父目录分组会把
// 一棵树切成几十组、各自提前落库，子项记录又会冒出来。取第一层能让整棵树
// 待在同一个组里等它删完；粒度又足够细，dirA 的删除不会拖住 dirB 的落库。
func historyGroupKey(path string) string {
	for _, root := range selfConfig.Roots {
		root = strings.TrimRight(root, "/")
		if path == root {
			return root
		}
		if strings.HasPrefix(path, root+"/") {
			rest := path[len(root)+1:]
			if i := strings.IndexByte(rest, '/'); i > 0 {
				return root + "/" + rest[:i]
			}
			return path
		}
	}
	// 不在任何 root 下：退化成自己的父目录，至少不让无关路径互相拖累
	return filepath.Dir(path)
}

// recordDelete 把一条删除记录塞进对应分组，并重置该组的静默计时。
//
// 注意调用方可能持有全局索引锁 mu，这里只做内存 append，绝不碰磁盘。
func recordDelete(row historyRow) {
	if !historyOn.Load() || historyDB == nil {
		return
	}
	key := historyGroupKey(row.Path)

	historyMu.Lock()
	if historyClosing {
		historyMu.Unlock()
		return
	}
	g := historyGroups[key]
	if g == nil {
		g = &historyGroup{firstSeen: time.Now()}
		historyGroups[key] = g
	}
	g.rows = append(g.rows, row)
	historyPending++

	overloaded := historyPending >= histMaxPending || time.Since(g.firstSeen) >= histFlushMaxDelay
	if g.timer != nil {
		g.timer.Stop()
	}
	if !overloaded {
		g.timer = time.AfterFunc(histFlushSilence, func() { flushHistoryGroup(key) })
	}
	historyMu.Unlock()

	if overloaded {
		// 达到上限：不等静默，立刻异步落库（不在调用方 goroutine 里写盘）
		go flushHistoryGroup(key)
	}
}

// flushHistoryGroup 取走一个分组的记录并落库。
func flushHistoryGroup(key string) {
	historyMu.Lock()
	g := historyGroups[key]
	if g == nil || len(g.rows) == 0 {
		historyMu.Unlock()
		return
	}
	rows := g.rows
	delete(historyGroups, key)
	historyPending -= len(rows)
	historyMu.Unlock()

	kept := filterHistoryRows(rows)
	if len(kept) == 0 {
		return
	}
	if err := insertHistoryRows(kept); err != nil {
		logger.Errorw("删除历史写入失败", "条数", len(kept), "错误", err)
	}
}

// filterHistoryRows 丢掉「父目录已经不在索引里」的条目。
//
// rm -rf dirA 时子项记录先落到分组里，等这一组静默落库时 dirA 已经被删掉，
// 父目录从 PathMap 消失——这些子项就是「整棵树被删」的中间产物，不该单独
// 留一条记录。同一批里已经收录了某个目录时，它下面的条目也一并丢掉。
func filterHistoryRows(rows []historyRow) []historyRow {
	sort.SliceStable(rows, func(i, j int) bool {
		return pathDepth(rows[i].Path) < pathDepth(rows[j].Path)
	})

	mu.RLock()
	defer mu.RUnlock()

	dropDirs := make(map[string]struct{}, 8)
	out := rows[:0]
	for _, row := range rows {
		if underAnyDir(row.Path, dropDirs) {
			continue
		}
		parentOff, _ := GetPathOff(filepath.Dir(row.Path))
		if _, ok := PathMap[parentOff]; !ok {
			continue
		}
		out = append(out, row)
		if row.IsDir {
			dropDirs[row.Path] = struct{}{}
		}
	}
	return out
}

func pathDepth(p string) int {
	return strings.Count(p, "/")
}

func underAnyDir(path string, dirs map[string]struct{}) bool {
	if len(dirs) == 0 {
		return false
	}
	dir := filepath.Dir(path)
	for {
		if _, ok := dirs[dir]; ok {
			return true
		}
		parent := filepath.Dir(dir)
		if parent == dir || len(parent) < 2 {
			return false
		}
		dir = parent
	}
}

// dirShrink 记住「目录在被删之前有多大」。
//
// 目录的 Size 是子树字节累计值。rm -rf dirB 时子文件先被逐个删掉，每删一个
// 就从 dirB 的 Size 里扣掉，等到 dirB 自己被删，它的 Size 已经是 0。这里在
// 每次扣减之前把扣掉的量记下来，目录被删时再加回去，历史里才有真实大小。
type dirShrinkEntry struct {
	size int64
	at   time.Time
}

var dirShrink = make(map[uint64]dirShrinkEntry)

func noteDirShrink(parentID uint64, childSize int64) {
	if parentID == 0 || childSize == 0 {
		return
	}
	historyMu.Lock()
	if len(dirShrink) > 50000 {
		cutoff := time.Now().Add(-5 * time.Minute)
		for k, v := range dirShrink {
			if v.at.Before(cutoff) {
				delete(dirShrink, k)
			}
		}
	}
	e := dirShrink[parentID]
	e.size += childSize
	e.at = time.Now()
	dirShrink[parentID] = e
	historyMu.Unlock()
}

func takeDirShrink(id uint64) int64 {
	historyMu.Lock()
	defer historyMu.Unlock()
	e, ok := dirShrink[id]
	if !ok {
		return 0
	}
	delete(dirShrink, id)
	if time.Since(e.at) > 5*time.Minute {
		return 0
	}
	return e.size
}

func insertHistoryRows(rows []historyRow) error {
	if historyDB == nil {
		return nil
	}
	tx, err := historyDB.Begin()
	if err != nil {
		return err
	}
	stmt, err := tx.Prepare(`INSERT INTO deleted_items
		(path, name, parent_path, is_dir, size, mod_time, mod_time_ns, deleted_at, reason)
		VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)`)
	if err != nil {
		tx.Rollback()
		return err
	}
	for _, row := range rows {
		if _, err := stmt.Exec(row.Path, row.Name, row.Parent, row.IsDir,
			row.Size, row.ModTime, row.ModTimeNs, row.DeletedAt, row.Reason); err != nil {
			stmt.Close()
			tx.Rollback()
			return err
		}
	}
	stmt.Close()
	return tx.Commit()
}

// cleanupHistory 清理超过保留天数的记录，由每日定时任务调用。
func cleanupHistory() int64 {
	if historyDB == nil {
		return 0
	}
	days := selfConfig.HistoryRetentionDays
	if days <= 0 {
		days = 30
	}
	cutoff := time.Now().AddDate(0, 0, -days).Unix()
	res, err := historyDB.Exec(`DELETE FROM deleted_items WHERE deleted_at < ?`, cutoff)
	if err != nil {
		logger.Errorw("清理过期删除历史失败", "错误", err)
		return 0
	}
	n, _ := res.RowsAffected()
	if n > 0 {
		logger.Infof("已清理 %d 条超过 %d 天的删除历史", n, days)
	}
	return n
}

// closeHistory 把还没落库的分组写完并关闭数据库。
func closeHistory() {
	historyOn.Store(false)
	historyMu.Lock()
	historyClosing = true
	keys := make([]string, 0, len(historyGroups))
	for k := range historyGroups {
		keys = append(keys, k)
	}
	historyMu.Unlock()

	for _, k := range keys {
		flushHistoryGroup(k)
	}

	historyMu.Lock()
	db := historyDB
	historyDB = nil
	historyMu.Unlock()
	if db != nil {
		db.Close()
	}
}

// ---------------- 查询接口 ----------------

// HistoryReq 删除历史查询请求。
type HistoryReq struct {
	// Path 限定子树（绝对路径），不传则查全部
	Path string `json:"path"`
	// Start/End 删除发生的时间范围，支持 unix 秒、毫秒或常见字符串格式
	Start json.RawMessage `json:"start"`
	End   json.RawMessage `json:"end"`
	// Reason 过滤 deleted / moved_out / reconcile
	Reason string `json:"reason"`
	// Limit 返回条数，缺省 200，最大 2000
	Limit int `json:"limit"`
	// 游标：把上一页的 nextDeletedAt + nextId 原样传回来，翻到下一页
	BeforeDeletedAt int64 `json:"beforeDeletedAt"`
	BeforeID        int64 `json:"beforeId"`
}

// HistoryItem 一条删除记录。
type HistoryItem struct {
	ID            int64  `json:"id"`
	Path          string `json:"path"`
	Name          string `json:"name"`
	ParentPath    string `json:"parentPath"`
	IsDir         bool   `json:"isDir"`
	Size          int64  `json:"size"`
	ModTime       int64  `json:"modTime"`
	ModTimeText   string `json:"modTimeText"`
	DeletedAt     int64  `json:"deletedAt"`
	DeletedAtText string `json:"deletedAtText"`
	Reason        string `json:"reason"`
}

// HistoryRes 删除历史查询结果。
type HistoryRes struct {
	Path            string        `json:"path"`
	Start           int64         `json:"start"`
	StartSet        bool          `json:"startSet"`
	StartText       string        `json:"startText"`
	End             int64         `json:"end"`
	EndSet          bool          `json:"endSet"`
	EndText         string        `json:"endText"`
	Reason          string        `json:"reason"`
	Count           int           `json:"count"`
	Returned        int           `json:"returned"`
	HasMore         bool          `json:"hasMore"`
	NextDeletedAt   int64         `json:"nextDeletedAt"`
	NextID          int64         `json:"nextId"`
	Items           []HistoryItem `json:"items"`
	ElapsedMs       float64       `json:"elapsedMs"`
	RetentionDays   int           `json:"retentionDays"`
	PendingInMemory int           `json:"pendingInMemory"`
}

// QueryHistory 查询删除历史。
func QueryHistory(req *HistoryReq) (*HistoryRes, error) {
	begin := time.Now()
	if historyDB == nil {
		return nil, &changeQueryError{Status: http.StatusServiceUnavailable, Msg: "删除历史功能未启用（historyEnabled=false 或 historyPath 为空）"}
	}

	start, startSet, err := parseFlexTime(req.Start, "start")
	if err != nil {
		return nil, err
	}
	end, endSet, err := parseFlexTime(req.End, "end")
	if err != nil {
		return nil, err
	}
	limit := req.Limit
	if limit <= 0 {
		limit = defaultHistoryLimit
	} else if limit > maxHistoryLimit {
		limit = maxHistoryLimit
	}

	where := []string{"1=1"}
	args := make([]any, 0, 8)
	if p := strings.TrimSpace(req.Path); p != "" {
		if !filepath.IsAbs(p) {
			return nil, &changeQueryError{Status: http.StatusBadRequest, Msg: "path 必须是绝对路径"}
		}
		clean := filepath.Clean(p)
		where = append(where, "(path = ? OR path LIKE ?)")
		args = append(args, clean, clean+"/%")
	}
	if startSet {
		where = append(where, "deleted_at >= ?")
		args = append(args, start)
	}
	if endSet {
		where = append(where, "deleted_at <= ?")
		args = append(args, end)
	}
	if reason := strings.TrimSpace(req.Reason); reason != "" {
		where = append(where, "reason = ?")
		args = append(args, reason)
	}

	res := &HistoryRes{
		Path:          req.Path,
		Start:         start,
		StartSet:      startSet,
		End:           end,
		EndSet:        endSet,
		Reason:        req.Reason,
		RetentionDays: effectiveRetentionDays(),
	}
	if startSet {
		res.StartText = formatUnixText(start)
	}
	if endSet {
		res.EndText = formatUnixText(end)
	}

	countSQL := "SELECT COUNT(*) FROM deleted_items WHERE " + strings.Join(where, " AND ")
	if err := historyDB.QueryRow(countSQL, args...).Scan(&res.Count); err != nil {
		return nil, err
	}

	pageWhere := append([]string{}, where...)
	pageArgs := append([]any{}, args...)
	if req.BeforeDeletedAt > 0 || req.BeforeID > 0 {
		pageWhere = append(pageWhere, "(deleted_at < ? OR (deleted_at = ? AND id < ?))")
		pageArgs = append(pageArgs, req.BeforeDeletedAt, req.BeforeDeletedAt, req.BeforeID)
	}

	pageSQL := "SELECT id, path, name, parent_path, is_dir, size, mod_time, deleted_at, reason" +
		" FROM deleted_items WHERE " + strings.Join(pageWhere, " AND ") +
		" ORDER BY deleted_at DESC, id DESC LIMIT ?"
	pageArgs = append(pageArgs, limit+1)

	rows, err := historyDB.Query(pageSQL, pageArgs...)
	if err != nil {
		return nil, err
	}
	defer rows.Close()

	items := make([]HistoryItem, 0, limit)
	for rows.Next() {
		var it HistoryItem
		if err := rows.Scan(&it.ID, &it.Path, &it.Name, &it.ParentPath, &it.IsDir,
			&it.Size, &it.ModTime, &it.DeletedAt, &it.Reason); err != nil {
			return nil, err
		}
		it.ModTimeText = formatUnixText(it.ModTime)
		it.DeletedAtText = formatUnixText(it.DeletedAt)
		items = append(items, it)
	}
	if err := rows.Err(); err != nil {
		return nil, err
	}

	if len(items) > limit {
		items = items[:limit]
		res.HasMore = true
	}
	if len(items) > 0 {
		last := items[len(items)-1]
		res.NextDeletedAt = last.DeletedAt
		res.NextID = last.ID
	}
	res.Items = items
	res.Returned = len(items)

	historyMu.Lock()
	res.PendingInMemory = historyPending
	historyMu.Unlock()

	res.ElapsedMs = float64(time.Since(begin).Nanoseconds()) / 1e6
	return res, nil
}

func effectiveRetentionDays() int {
	if selfConfig.HistoryRetentionDays > 0 {
		return selfConfig.HistoryRetentionDays
	}
	return 30
}

// historyList 删除历史查询的处理函数（主端口与内部端口共用）。
func historyList(c *gin.Context) {
	req := &HistoryReq{}
	if err := c.ShouldBindJSON(req); err != nil && !errors.Is(err, io.EOF) {
		SendResponse(c, http.StatusBadRequest, "请求参数格式错误: "+err.Error(), nil)
		return
	}
	res, err := QueryHistory(req)
	if err != nil {
		sendQueryError(c, err)
		return
	}
	SendResponse(c, http.StatusOK, "查询成功", res)
}
