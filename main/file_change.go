package main

import (
	"container/heap"
	"encoding/json"
	"fmt"
	"net/http"
	"path/filepath"
	"sort"
	"strconv"
	"strings"
	"time"
)

// 变更查询的返回值上限
const (
	defaultChangeLimit = 100
	maxChangeLimit     = 1000
)

// ChangeQueryReq 目录时间范围变更查询请求。
//
// 时间字段（start / end）既接受 unix 时间戳（数字，秒；大于 1e12 视为毫秒），
// 也接受字符串：\"2006-01-02 15:04:05\"、\"2006-01-02 15:04\"、\"2006-01-02\"、
// \"2006/01/02 15:04:05\"、RFC3339，均按服务端本地时区解析。
// start 缺省表示不设下限（从 1970 年起），end 缺省表示当前时间。
type ChangeQueryReq struct {
	// Path 必填，索引根目录（go.yaml roots）下的绝对路径；也可以传单个文件
	Path string `json:"path"`
	// Start 起始时间（含），缺省表示不设下限
	Start json.RawMessage `json:"start"`
	// End 结束时间（含），缺省表示当前时间
	End json.RawMessage `json:"end"`
	// Recursive 是否递归子目录，缺省 true
	Recursive *bool `json:"recursive"`
	// IncludeDirs 目录自身（mtime 命中范围）是否算作变更项，缺省 false：只统计文件
	IncludeDirs bool `json:"includeDirs"`
	// Limit 返回明细条数上限，缺省 100，最大 1000；Count 始终是完整命中数
	Limit int `json:"limit"`
	// BeforeModTime / BeforeID 游标翻页：只返回严格早于该游标的命中项。
	// 首次请求两个都不传；翻下一页时把上一页响应里的 nextModTime / nextId 原样带回来。
	// 游标是 (mtime, id) 复合键，同一秒内多个文件也不会漏或重。
	BeforeModTime int64  `json:"beforeModTime"`
	BeforeID      uint64 `json:"beforeId"`
}

// ChangeItem 命中的单个变更项
type ChangeItem struct {
	ID          uint64 `json:"id"`
	Name        string `json:"name"`
	Path        string `json:"path"`
	Size        int64  `json:"size"`
	ModTime     int64  `json:"modTime"`
	ModTimeText string `json:"modTimeText"`
	IsDir       bool   `json:"isDir"`
}

// ChangeQueryRes 变更查询结果
type ChangeQueryRes struct {
	Path          string       `json:"path"`
	Start         int64        `json:"start"`
	StartSet      bool         `json:"startSet"`
	StartText     string       `json:"startText"`
	End           int64        `json:"end"`
	EndSet        bool         `json:"endSet"`
	EndText       string       `json:"endText"`
	Changed       bool         `json:"changed"`  // 时间范围内是否发生过变更
	Count         int          `json:"count"`    // 命中的变更项总数
	Returned      int          `json:"returned"` // files 中实际返回的条数
	Truncated     bool         `json:"truncated"`
	HasMore       bool         `json:"hasMore"`       // 本页之后还有更早的命中项，可带游标继续翻
	NextModTime   int64        `json:"nextModTime"`   // 下一页游标（本页最后一条的 mtime），hasMore=false 时为 0
	NextID        uint64       `json:"nextId"`        // 下一页游标（本页最后一条的 id）
	LatestModTime int64        `json:"latestModTime"` // 命中项中最新的 mtime，可用于下次增量查询
	LatestText    string       `json:"latestText"`
	Scanned       int          `json:"scanned"` // 实际遍历的节点数
	ElapsedMs     float64      `json:"elapsedMs"`
	Files         []ChangeItem `json:"files"`
}

// changeQueryError 携带 HTTP 状态码的查询错误
type changeQueryError struct {
	Status int
	Msg    string
}

func (e *changeQueryError) Error() string { return e.Msg }

// QueryChange 判断 dir 子树内是否有文件在 [start, end] 内发生变更。
//
// 判定依据是索引节点里记录的 mtime（FileNode.ModTime，来自 os.Stat 的修改时间），
// 遍历 TreeMap 父子关系做子树递归，全程只持读锁，不触碰磁盘。
func (f *FileSystemIndex) QueryChange(req *ChangeQueryReq) (*ChangeQueryRes, error) {
	begin := time.Now()

	p := strings.TrimSpace(req.Path)
	if p == "" {
		return nil, &changeQueryError{http.StatusBadRequest, "path 不能为空"}
	}
	if !filepath.IsAbs(p) {
		return nil, &changeQueryError{http.StatusBadRequest, "path 必须是绝对路径，例如 /root/go/2"}
	}
	p = filepath.Clean(p)

	startSec, startSet, err := parseFlexTime(req.Start, "start")
	if err != nil {
		return nil, &changeQueryError{http.StatusBadRequest, err.Error()}
	}
	endSec, endSet, err := parseFlexTime(req.End, "end")
	if err != nil {
		return nil, &changeQueryError{http.StatusBadRequest, err.Error()}
	}
	if !endSet {
		endSec = time.Now().Unix()
	}
	if startSet && startSec > endSec {
		return nil, &changeQueryError{http.StatusBadRequest,
			fmt.Sprintf("start(%s) 不能晚于 end(%s)", formatUnixText(startSec), formatUnixText(endSec))}
	}

	limit := req.Limit
	if limit <= 0 {
		limit = defaultChangeLimit
	} else if limit > maxChangeLimit {
		limit = maxChangeLimit
	}
	recursive := true
	if req.Recursive != nil {
		recursive = *req.Recursive
	}

	if req.BeforeModTime < 0 {
		return nil, &changeQueryError{http.StatusBadRequest, "beforeModTime 不能为负数"}
	}
	// 游标是 (mtime, id) 复合键：只取严格早于它的项，保证同一秒内多条也能稳定翻页
	cursorSet := req.BeforeModTime > 0 || req.BeforeID > 0
	afterCursor := func(node *FileNode) bool {
		if !cursorSet {
			return true
		}
		if node.ModTime != req.BeforeModTime {
			return node.ModTime < req.BeforeModTime
		}
		return node.GetRealID() < req.BeforeID
	}

	res := &ChangeQueryRes{
		Path:     p,
		Start:    startSec,
		StartSet: startSet,
		End:      endSec,
		EndSet:   endSet,
	}
	if startSet {
		res.StartText = formatUnixText(startSec)
	}
	res.EndText = formatUnixText(endSec)

	inRange := func(mt int64) bool { return mt >= startSec && mt <= endSec }

	// 只保留 mtime 最新的一页，避免大目录下把全部命中项都塞进内存；
	// 多留一条哨兵用来判断「后面还有没有」，这样 hasMore 不需要再扫一遍
	keep := limit + 1
	h := make(changeHeap, 0, min(keep, 16))

	collect := func(node *FileNode) {
		if !inRange(node.ModTime) {
			return
		}
		res.Count++
		if node.ModTime > res.LatestModTime {
			res.LatestModTime = node.ModTime
		}
		if !afterCursor(node) {
			return
		}
		item := ChangeItem{
			ID:          node.GetRealID(),
			Name:        Store.Get(node.NameOff, node.NameLen),
			Path:        Store.Get(node.PathOff, node.PathLen),
			Size:        node.Size,
			ModTime:     node.ModTime,
			ModTimeText: formatUnixText(node.ModTime),
			IsDir:       node.IsDir(),
		}
		if len(h) < keep {
			heap.Push(&h, item)
			return
		}
		// 堆顶是当前保留集合里最旧的一条，比它新才值得替换
		if lessChangeItem(h[0], item) {
			heap.Pop(&h)
			heap.Push(&h, item)
		}
	}

	mu.RLock()

	rootID, rootNode, found := resolveIndexedPathLocked(p)
	if !found {
		mu.RUnlock()
		return nil, &changeQueryError{http.StatusNotFound,
			"路径未被索引：" + p + "（只支持 go.yaml 中 roots 覆盖的路径，且需等首次扫描完成）"}
	}

	scanned := 0
	if rootNode.IsDir() {
		stack := make([]uint64, 0, 64)
		stack = append(stack, rootID)
		// 防御：父子关系一旦被并发改坏，最多遍历 len(Nodes)+1 个节点就收手，避免死循环
		maxVisit := len(Nodes) + 1

	scan:
		for len(stack) > 0 {
			cur := stack[len(stack)-1]
			stack = stack[:len(stack)-1]
			for childID := range TreeMap[cur] {
				scanned++
				if scanned > maxVisit {
					break scan
				}
				node, exists := Nodes[childID]
				if !exists || node.Invalid {
					continue
				}
				if node.IsDir() {
					if recursive {
						stack = append(stack, childID)
					}
					if !req.IncludeDirs {
						continue
					}
				}
				collect(&node)
			}
		}
	} else {
		scanned = 1
		collect(&rootNode)
	}
	mu.RUnlock()

	files := []ChangeItem(h)
	// 倒序：最新的在前；同 mtime 时按 id 降序，保证与游标走的全序一致
	sort.Slice(files, func(i, j int) bool { return lessChangeItem(files[j], files[i]) })

	res.Scanned = scanned
	res.Changed = res.Count > 0
	if len(files) > limit {
		res.HasMore = true
		files = files[:limit]
	}
	res.Returned = len(files)
	res.Truncated = res.Count > len(files)
	if res.HasMore && len(files) > 0 {
		last := files[len(files)-1]
		res.NextModTime = last.ModTime
		res.NextID = last.ID
	}
	res.Files = files
	if res.LatestModTime > 0 {
		res.LatestText = formatUnixText(res.LatestModTime)
	}
	res.ElapsedMs = float64(time.Since(begin).Microseconds()) / 1000
	return res, nil
}

// resolveIndexedPathLocked 把路径解析成索引节点，调用方必须持有 mu 读锁。
// 兼容 roots 配置里带尾斜杠（/mnt/foo/）与不带尾斜杠两种存法。
func resolveIndexedPathLocked(p string) (uint64, FileNode, bool) {
	candidates := [2]string{p, ""}
	n := 1
	if p != "/" && !strings.HasSuffix(p, "/") {
		candidates[1] = p + "/"
		n = 2
	}
	for i := 0; i < n; i++ {
		pathOff, _ := GetPathOff(candidates[i])
		if pathOff == 0 {
			continue
		}
		id, ok := PathMap[pathOff]
		if !ok {
			continue
		}
		node, ok := Nodes[id]
		if !ok {
			continue
		}
		return id, node, true
	}
	return 0, FileNode{}, false
}

// lessChangeItem 定义变更项的全序：(ModTime, ID) 升序。
// 必须是全序，否则同一秒内的多条在堆里顺序不定，游标翻页会漏或重。
func lessChangeItem(a, b ChangeItem) bool {
	if a.ModTime != b.ModTime {
		return a.ModTime < b.ModTime
	}
	return a.ID < b.ID
}

// changeHeap 按 (ModTime, ID) 的小顶堆，堆顶是最旧的一条
type changeHeap []ChangeItem

func (h changeHeap) Len() int           { return len(h) }
func (h changeHeap) Less(i, j int) bool { return lessChangeItem(h[i], h[j]) }
func (h changeHeap) Swap(i, j int)      { h[i], h[j] = h[j], h[i] }
func (h *changeHeap) Push(x any)        { *h = append(*h, x.(ChangeItem)) }
func (h *changeHeap) Pop() any {
	old := *h
	n := len(old)
	it := old[n-1]
	*h = old[:n-1]
	return it
}

var changeTimeLayouts = []string{
	"2006-01-02 15:04:05",
	"2006-01-02T15:04:05",
	"2006-01-02 15:04",
	"2006-01-02",
	"2006/01/02 15:04:05",
	"2006/01/02",
	time.RFC3339,
}

// parseFlexTime 解析宽松时间输入，返回 unix 秒与「是否显式传入」
func parseFlexTime(raw json.RawMessage, field string) (int64, bool, error) {
	s := strings.TrimSpace(string(raw))
	if s == "" || s == "null" {
		return 0, false, nil
	}

	if s[0] == '"' {
		var str string
		if err := json.Unmarshal(raw, &str); err != nil {
			return 0, false, fmt.Errorf("%s 解析失败: %v", field, err)
		}
		str = strings.TrimSpace(str)
		if str == "" {
			return 0, false, nil
		}
		if n, err := strconv.ParseInt(str, 10, 64); err == nil {
			return normalizeUnixSeconds(n), true, nil
		}
		for _, layout := range changeTimeLayouts {
			if t, err := time.ParseInLocation(layout, str, time.Local); err == nil {
				return t.Unix(), true, nil
			}
		}
		return 0, false, fmt.Errorf("%s 时间格式无法识别: %q，可用 unix 秒/毫秒 或 \"2006-01-02 15:04:05\"", field, str)
	}

	if n, err := strconv.ParseInt(s, 10, 64); err == nil {
		return normalizeUnixSeconds(n), true, nil
	}
	var f float64
	if err := json.Unmarshal(raw, &f); err == nil {
		return normalizeUnixSeconds(int64(f)), true, nil
	}
	return 0, false, fmt.Errorf("%s 必须是 unix 时间戳（秒/毫秒）或时间字符串", field)
}

// normalizeUnixSeconds 超过 1e12 的时间戳按毫秒处理（1e12 秒约等于公元 33658 年）
func normalizeUnixSeconds(n int64) int64 {
	if n > 1e12 || n < -1e12 {
		return n / 1000
	}
	return n
}

func formatUnixText(sec int64) string {
	return time.Unix(sec, 0).Format("2006-01-02 15:04:05")
}
