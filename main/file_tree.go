package main

import (
	"errors"
	"fmt"
	"math/bits"
	"net/http"
	"path/filepath"
	"sort"
	"strings"
	"time"

	"github.com/gin-gonic/gin"
	"go.uber.org/zap"
)

const (
	defaultListLimit = 200
	maxListLimit     = 2000
	// maxListCollect 递归列举最多收集的条目数，超过就截断返回，
	// 避免把百万级子树铺平成 JSON 把内存和带宽一起打爆
	maxListCollect = 200000
)

// ListReq 列目录请求
type ListReq struct {
	// Path 必填，索引根目录（go.yaml roots）下的绝对路径，也可以传单个文件
	Path string `json:"path"`
	// Recursive 是否递归子目录，缺省 false：只列直系子项
	Recursive *bool `json:"recursive"`
	// OnlyDirs / OnlyFiles 二选一过滤，都传 true 会返回 400
	OnlyDirs  bool `json:"onlyDirs"`
	OnlyFiles bool `json:"onlyFiles"`
	// SortBy 0:时间 1:名称 2:大小（与 /filess/search 的约定一致）
	SortBy int `json:"sortBy"`
	// SortOrder 0:降序 1:升序（与 /filess/search 的约定一致）
	SortOrder int `json:"sortOrder"`
	Offset    int `json:"offset"`
	// Limit 返回条数上限，缺省 200，最大 2000；count 始终是过滤后的完整条数
	Limit int `json:"limit"`
}

// ListItem 目录下的一个条目
type ListItem struct {
	ID          uint64 `json:"id"`
	Name        string `json:"name"`
	Path        string `json:"path"`
	Size        int64  `json:"size"`
	ModTime     int64  `json:"modTime"`
	ModTimeText string `json:"modTimeText"`
	IsDir       bool   `json:"isDir"`
	// Invalid 虚拟节点（通过 /filess/create 造出来的名字）为 true
	Invalid bool `json:"invalid"`
}

// ListRes 列目录结果
type ListRes struct {
	Path      string     `json:"path"`
	IsDir     bool       `json:"isDir"` // 传入的 path 本身是不是目录
	Recursive bool       `json:"recursive"`
	Count     int        `json:"count"` // 过滤后的完整条数（分页前）
	Offset    int        `json:"offset"`
	Limit     int        `json:"limit"`
	Returned  int        `json:"returned"`
	HasMore   bool       `json:"hasMore"`   // 后面还有没有下一页
	Truncated bool       `json:"truncated"` // 递归收集达到 maxListCollect 被截断
	Scanned   int        `json:"scanned"`
	ElapsedMs float64    `json:"elapsedMs"`
	Items     []ListItem `json:"items"`
}

// ListDir 列出目录下的子文件与子目录。
//
// 直接子项靠 TreeMap[parentID] 拿，成本是 O(子项数)；递归则是对子树的深度遍历，
// 全程只持读锁、不碰磁盘。
func (f *FileSystemIndex) ListDir(req *ListReq) (*ListRes, error) {
	begin := time.Now()

	p := strings.TrimSpace(req.Path)
	if p == "" {
		return nil, &changeQueryError{http.StatusBadRequest, "path 不能为空"}
	}
	if !filepath.IsAbs(p) {
		return nil, &changeQueryError{http.StatusBadRequest, "path 必须是绝对路径，例如 /root/go/2"}
	}
	p = filepath.Clean(p)

	if req.OnlyDirs && req.OnlyFiles {
		return nil, &changeQueryError{http.StatusBadRequest, "onlyDirs 与 onlyFiles 不能同时为 true"}
	}
	recursive := false
	if req.Recursive != nil {
		recursive = *req.Recursive
	}
	limit := req.Limit
	if limit <= 0 {
		limit = defaultListLimit
	} else if limit > maxListLimit {
		limit = maxListLimit
	}
	offset := req.Offset
	if offset < 0 {
		offset = 0
	}

	res := &ListRes{
		Path:      p,
		Recursive: recursive,
		Limit:     limit,
		Scanned:   0,
	}
	items := make([]ListItem, 0, min(limit, 256))

	mu.RLock()

	rootID, rootNode, found := resolveIndexedPathLocked(p)
	if !found {
		mu.RUnlock()
		return nil, &changeQueryError{http.StatusNotFound,
			"路径未被索引：" + p + "（只支持 go.yaml 中 roots 覆盖的路径，且需等首批扫描完成）"}
	}
	res.IsDir = rootNode.IsDir()

	if res.IsDir {
		// 防御：父子关系一旦被并发改坏，最多遍历 len(Nodes)+1 个节点就收手
		maxVisit := len(Nodes) + 1
		stack := make([]uint64, 0, 64)
		stack = append(stack, rootID)

	scan:
		for len(stack) > 0 {
			cur := stack[len(stack)-1]
			stack = stack[:len(stack)-1]
			for childID := range TreeMap[cur] {
				res.Scanned++
				if res.Scanned > maxVisit {
					break scan
				}
				node, exists := Nodes[childID]
				if !exists {
					continue
				}
				if node.IsDir() && recursive {
					stack = append(stack, childID)
				}
				if req.OnlyDirs && !node.IsDir() {
					continue
				}
				if req.OnlyFiles && node.IsDir() {
					continue
				}
				if len(items) >= maxListCollect {
					res.Truncated = true
					break scan
				}
				items = append(items, newListItem(childID, &node))
			}
		}
	} else {
		// 传的是文件本身，就把这个文件当成唯一结果
		items = append(items, newListItem(rootID, &rootNode))
		res.Scanned = 1
	}

	mu.RUnlock()

	sortListItems(items, req.SortBy, req.SortOrder)

	res.Count = len(items)
	res.Offset = min(offset, res.Count)
	end := min(res.Offset+limit, res.Count)
	res.Items = items[res.Offset:end]
	res.Returned = len(res.Items)
	res.HasMore = end < res.Count
	res.ElapsedMs = float64(time.Since(begin).Microseconds()) / 1000
	return res, nil
}

func newListItem(id uint64, node *FileNode) ListItem {
	return ListItem{
		ID:          node.GetRealID(),
		Name:        Store.Get(node.NameOff, node.NameLen),
		Path:        Store.Get(node.PathOff, node.PathLen),
		Size:        node.Size,
		ModTime:     node.ModTime,
		ModTimeText: formatUnixText(node.ModTime),
		IsDir:       node.IsDir(),
		Invalid:     node.Invalid,
	}
}

// sortListItems 排序，并且保证全序：主键相同时按名称、再按 ID 兜底。
// 没有这个兜底，分页会漏掉/重复条目（map 遍历顺序是随机的）。
func sortListItems(items []ListItem, sortBy, sortOrder int) {
	desc := sortOrder == 0
	sort.Slice(items, func(i, j int) bool {
		a, b := &items[i], &items[j]
		var less, equal bool
		switch sortBy {
		case 2: // 大小
			less, equal = a.Size < b.Size, a.Size == b.Size
		case 1: // 名称
			less, equal = a.Name < b.Name, a.Name == b.Name
		default: // 时间
			less, equal = a.ModTime < b.ModTime, a.ModTime == b.ModTime
		}
		if equal {
			if a.Name != b.Name {
				return a.Name < b.Name
			}
			return a.ID < b.ID
		}
		if desc {
			return !less
		}
		return less
	})
}

// DigestReq 目录指纹请求
type DigestReq struct {
	// Path 必填，绝对路径
	Path string `json:"path"`
	// Recursive 是否递归子目录，缺省 true
	Recursive *bool `json:"recursive"`
	// IncludeDirs 目录自身是否也计入指纹，缺省 true（目录被删除时指纹也会变）
	IncludeDirs *bool `json:"includeDirs"`
}

// DigestRes 目录指纹结果
//
// 两路指纹的分工（注意：StructHash 的用途只有"让删除可被检出"，不是用来记新增）：
//
//	Hash       含(路径, mtime, 大小, 类型) → 任何增、删、改都会变，是"有没有变"的主口径
//	StructHash 只含(路径, 类型)          → 纯修改不会变，只有路径集合变了才变
//
// 新增和修改都不需要 StructHash 来发现——Hash 已经盖住了。StructHash 存在的唯一理由是
// "删除不留痕，而删除 1 个又新增 1 个时 count 会抵消"，只有它能把"路径集合变了"这件事
// 单独暴露出来。客户端比对两次结果：
//
//	hash 相同                        → 没变（不必再看 structHash）
//	structHash 相同 + hash 不同      → 纯修改，没有任何增删改名
//	structHash 不同 + count 变少     → 有删除
//	structHash 不同 + count 变多     → 有新增
//	structHash 不同 + count 不变     → 改名/移动，或删增数量正好抵消（分不出是哪种）
//
// 注意方向信息不在指纹里：同一个摘要对"多一项"和"少一项"的反应完全相同，
// 是 count 的增减在提供方向。也正因为如此，"删了几个"这种数量无法从指纹得到。
type DigestRes struct {
	Path          string  `json:"path"`
	Hash          string  `json:"hash"`       // 内容指纹：路径 + mtime + 大小 + 类型
	StructHash    string  `json:"structHash"` // 路径集合指纹（删除探针）：只含路径 + 类型，对 mtime/大小不敏感
	Recursive     bool    `json:"recursive"`
	IncludeDirs   bool    `json:"includeDirs"`
	Count         int     `json:"count"` // 参与指纹的条目数（不含 path 自身）
	FileCount     int     `json:"fileCount"`
	DirCount      int     `json:"dirCount"`
	TotalSize     int64   `json:"totalSize"`
	LatestModTime int64   `json:"latestModTime"`
	LatestText    string  `json:"latestText"`
	Scanned       int     `json:"scanned"`
	ElapsedMs     float64 `json:"elapsedMs"`
}

const (
	fnvOffset64 = 14695981039346656037
	fnvPrime64  = 1099511628211
)

// DigestDir 计算目录子树的指纹，成本 O(子树节点数)，只读内存索引。
//
// 指纹是「每项单独哈希后累加」的多重集加法指纹：与遍历顺序无关，
// 任何增、删、改都会让它变化，因此可以拿来补 /filess/changed 看不见删除的盲区。
// 它不是密码学哈希，用途是"有没有变"，不是防篡改。
//
// 同时累加两路：一路含元数据（Hash），一路只有路径和类型（StructHash），
// 两路一起比对才能区分"纯修改"和"有增删"，见 DigestRes 的注释。
func (f *FileSystemIndex) DigestDir(req *DigestReq) (*DigestRes, error) {
	begin := time.Now()

	p := strings.TrimSpace(req.Path)
	if p == "" {
		return nil, &changeQueryError{http.StatusBadRequest, "path 不能为空"}
	}
	if !filepath.IsAbs(p) {
		return nil, &changeQueryError{http.StatusBadRequest, "path 必须是绝对路径，例如 /root/go/2"}
	}
	p = filepath.Clean(p)

	recursive := true
	if req.Recursive != nil {
		recursive = *req.Recursive
	}
	includeDirs := true
	if req.IncludeDirs != nil {
		includeDirs = *req.IncludeDirs
	}

	res := &DigestRes{Path: p, Recursive: recursive, IncludeDirs: includeDirs}

	// 内容指纹两路（sumA/sumB），结构指纹两路（structA/structB）
	var sumA, sumB, structA, structB uint64

	collect := func(node *FileNode) {
		isDir := node.IsDir()
		if isDir {
			res.DirCount++
			if !includeDirs {
				return
			}
		} else {
			res.FileCount++
		}
		res.Count++
		res.TotalSize += node.Size
		if node.ModTime > res.LatestModTime {
			res.LatestModTime = node.ModTime
		}
		path := Store.Get(node.PathOff, node.PathLen)
		ph := hashPath(path) // 路径只哈希一次，两路指纹复用
		// 指纹吃纳秒级 mtime：秒级精度下"同一秒内同大小的二次改写"看起来完全没变
		mtNs := node.ModTimeNs
		if mtNs == 0 {
			mtNs = node.ModTime * 1000000000
		}
		h := hashDigestFrom(ph, mtNs, digestSize(node), isDir, node.Invalid)
		sumA += h
		sumB += bits.RotateLeft64(h, 29)
		s := hashStructFrom(ph, isDir, node.Invalid)
		structA += s
		structB += bits.RotateLeft64(s, 37)
	}

	mu.RLock()

	rootID, rootNode, found := resolveIndexedPathLocked(p)
	if !found {
		mu.RUnlock()
		return nil, &changeQueryError{http.StatusNotFound,
			"路径未被索引：" + p + "（只支持 go.yaml 中 roots 覆盖的路径，且需等首批扫描完成）"}
	}

	if rootNode.IsDir() {
		maxVisit := len(Nodes) + 1
		stack := make([]uint64, 0, 64)
		stack = append(stack, rootID)
	scan:
		for len(stack) > 0 {
			cur := stack[len(stack)-1]
			stack = stack[:len(stack)-1]
			for childID := range TreeMap[cur] {
				res.Scanned++
				if res.Scanned > maxVisit {
					break scan
				}
				node, exists := Nodes[childID]
				if !exists {
					continue
				}
				if node.IsDir() && recursive {
					stack = append(stack, childID)
				}
				collect(&node)
			}
		}
	} else {
		res.Scanned = 1
		collect(&rootNode)
	}

	mu.RUnlock()

	res.Hash = fmt.Sprintf("%016x%016x", sumA, sumB)
	res.StructHash = fmt.Sprintf("%016x%016x", structA, structB)
	if res.LatestModTime > 0 {
		res.LatestText = formatUnixText(res.LatestModTime)
	}
	res.ElapsedMs = float64(time.Since(begin).Microseconds()) / 1000
	return res, nil
}

// hashPath 只对路径做 FNV-1a，两种指纹共用这一段（避免为每个节点多分配内存）
func hashPath(path string) uint64 {
	h := uint64(fnvOffset64)
	for i := 0; i < len(path); i++ {
		h ^= uint64(path[i])
		h *= fnvPrime64
	}
	return h
}

func hashFlags(isDir, invalid bool) uint64 {
	var flags uint64
	if isDir {
		flags |= 1
	}
	if invalid {
		flags |= 2
	}
	return flags
}

// digestSize 指纹里取用的"大小"。
// 目录的 Size 是累计子树字节数（由 UpsertParentSize 增量维护的派生聚合值），
// 它的漂移不该单独把目录判成"内容变了"——子树里真实的改动已经由各子项自己体现。
func digestSize(node *FileNode) int64 {
	if node.IsDir() {
		return 0
	}
	return node.Size
}

// hashDigestFrom 内容指纹：路径 + mtime + 大小 + 类型（pathHash 由调用方预先算好）
func hashDigestFrom(pathHash uint64, modTime, size int64, isDir, invalid bool) uint64 {
	h := pathHash
	mix := func(v uint64) {
		h ^= v
		h *= fnvPrime64
	}
	mix(uint64(modTime))
	mix(uint64(size))
	mix(hashFlags(isDir, invalid))
	return h
}

// hashStructFrom 结构指纹：只含路径 + 类型，mtime 和大小变化不影响它
func hashStructFrom(pathHash uint64, isDir, invalid bool) uint64 {
	h := pathHash
	h ^= hashFlags(isDir, invalid)
	h *= fnvPrime64
	return h
}

// listDir 列目录接口
func listDir(c *gin.Context) {
	var req ListReq
	if err := c.ShouldBindJSON(&req); err != nil {
		SendResponse(c, http.StatusBadRequest, "参数错误："+err.Error(), nil)
		return
	}
	result, err := fileSystem.ListDir(&req)
	if err != nil {
		sendQueryError(c, err)
		return
	}
	SendResponse(c, http.StatusOK, "", result)
}

// digestDir 目录指纹接口
func digestDir(c *gin.Context) {
	var req DigestReq
	if err := c.ShouldBindJSON(&req); err != nil {
		SendResponse(c, http.StatusBadRequest, "参数错误："+err.Error(), nil)
		return
	}
	result, err := fileSystem.DigestDir(&req)
	if err != nil {
		sendQueryError(c, err)
		return
	}
	SendResponse(c, http.StatusOK, "", result)
}

// sendQueryError 把带状态码的查询错误回给客户端
func sendQueryError(c *gin.Context, err error) {
	var qErr *changeQueryError
	if errors.As(err, &qErr) {
		SendResponse(c, qErr.Status, qErr.Msg, nil)
		return
	}
	logger.Errorw("查询失败", zap.Error(err))
	SendResponse(c, http.StatusInternalServerError, err.Error(), nil)
}
