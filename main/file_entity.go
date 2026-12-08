package main

import (
	"sync"
	"sync/atomic"
	"time"

	"golang.org/x/sys/unix"
)

func init() {
	Cancel.Store(false)
}

// 2. 并行扫描与监听逻辑
const (
	// IndexMagic 魔数，标识文件类型
	// 【格式版本】2026-12 增加 ModTimeNs 字段：快照头部 42 → 50 字节、WAL 记录 34 → 42 字节。
	// 旧索引文件会被识别为 magic 不匹配，自动丢弃并走冷启动全量重扫。
	IndexMagic   = "IDXGO126"
	IndexVersion = 2 // 版本号，结构变更时升级
)

// watchMask 监听的事件集合，Start() 里会按配置 watchAttrib 重新赋值
var watchMask = buildWatchMask(false)

// buildWatchMask 组装 inotify 监听掩码。
//
// IN_ATTRIB 覆盖 chmod / chown / utimensat（rsync --perms -t、tar 解包回写时间、python os.utime），
// 这类操作不改内容、不触发 IN_CLOSE_WRITE，不监听就永远感知不到。
// 代价是它对每一次 chmod/chown 都产生一个事件，而我们只能用「stat 一次 + 比对 size/mtime」
// 判断是否真的变了 —— 实测 500 个文件 chmod 产生 500 个事件、其中真实变更 0 个；
// 一次 10 万文件的 chmod -R 就足以冲爆 16384 的事件队列，反过来触发全量对账。
// 所以默认关闭，由确有此需求的部署自己打开。
func buildWatchMask(attrib bool) uint32 {
	m := uint32(unix.IN_CLOSE_WRITE | unix.IN_CREATE | unix.IN_DELETE |
		unix.IN_MOVE | unix.IN_DELETE_SELF)
	if attrib {
		m |= unix.IN_ATTRIB
	}
	return m
}

// FileNode 存储在内存中的详细信息
type FileNode struct {
	ID       uint64
	ParentID uint64

	Size    int64
	ModTime int64
	// ModTimeNs 纳秒级 mtime（time.Time.UnixNano）。
	// 秒级的 ModTime 无法区分"同一秒内同大小的二次改写"，会让指纹和去重判定漏掉变更。
	ModTimeNs int64
	//是否是虚拟的文件名
	Invalid bool

	// 指向字节块的偏移量和长度
	NameOff uint64
	NameLen uint16
	PathOff uint64
	PathLen uint16
}

type StringStore struct {
	mu   sync.RWMutex
	Data []byte
}

// 辅助方法：处理 IsDir 标志位
const IsDirMask uint64 = 1 << 63

func (n *FileNode) IsDir() bool       { return n.ID&IsDirMask != 0 }
func (n *FileNode) GetRealID() uint64 { return n.ID &^ IsDirMask }

func SetRealID(id uint64, isDir bool) uint64 {
	if isDir {
		id |= IsDirMask // 只在是目录时设置标志位
	}
	// 是文件时什么都不做，因为 realID 最高位1本来就是 0
	return id
}
func SetNode(node *FileNode) {
	Nodes[node.ID] = *node
	// 记进脏集合，供下一次增量快照落盘。
	// 批量加载期间 dirtyEnabled 为 false，不会把"读盘"误记成"变更"。
	markNodeDirty(node.ID)
}

// SetNodeDerived 写回"派生字段"，例如目录 Size（由子项累加得出）、
// 字符串存储的 PathOff/NameOff（由 Compact 重新布局得出）。
//
// 这些值每次启动都会重新计算（rebuildDirSizes / 重放后重建），内容并没有变，
// 因此不标脏：一旦标脏，一次重启就会把所有目录写进 delta（实测 4.8 万目录 = 7.2MB），
// 一次 Compact 会把整个索引写进 delta。
func SetNodeDerived(node *FileNode) {
	Nodes[node.ID] = *node
}

// DeleteNodeFromMap 是 delete(Nodes, id) 的唯一入口。
// 集中在这里是为了同时维护增量快照的删除集合。
func DeleteNodeFromMap(id uint64) {
	delete(Nodes, id)
	markNodeDeleted(id)
}

type MoveEvent struct {
	OldPath  string
	OldName  string
	OldPPath string
	Expiry   time.Time
}

var (
	mu     sync.RWMutex
	lastID uint64
	Nodes  = make(map[uint64]FileNode, 200000)
	// 路径哈希 -> id（一次哈希直达节点，不再经「偏移量→id」二次查找）。
	// Key/Value 都是纯数字，GC 直接跳过扫描。
	PathHashIdMap = make(map[uint64]uint64, 200000)
	TreeMap       = make(map[uint64]map[uint64]struct{}, 50000)
	// ChildTreeMap（id -> parentID）已删除：它与 FileNode.ParentID 同值双写，
	// 读点一律改读 Nodes[id].ParentID。

	wdMu sync.RWMutex
	//WdMap    = make(map[int]string, 50000)
	//PathToWd = make(map[string]int, 50000) // Path -> wd (用于重命名时快速更新路径)
	WdMap    = make(map[int]uint64, 50000)
	PathToWd = make(map[uint64]int, 50000) // Path -> wd (用于重命名时快速更新路径)

	// 3. 排序向量：只存 Nodes 的下标，极致省内存
	TimeIdx []uint64 // 按时间排序
	SizeIdx []uint64 // 按大小排序
	NameIdx []uint64 // 按名称排序

	SizeSort bool
	NameSort bool

	Store = &StringStore{} // ✅ 初始化为空实例

	indexManager = NewIndexManager()

	walMu sync.Mutex

	Cancel atomic.Bool
)

func PutWd(offset uint64, wd int) {
	wdMu.Lock()
	defer wdMu.Unlock()
	WdMap[wd] = offset
	PathToWd[offset] = wd
}
func DeleteWd(offset uint64) {
	wdMu.Lock()
	defer wdMu.Unlock()
	if wd, exists := PathToWd[offset]; exists {
		delete(WdMap, wd)
		delete(PathToWd, offset)
	}
}
func GetWdPath(wd int) uint64 {
	wdMu.RLock()
	defer wdMu.RUnlock()
	return WdMap[wd]
}

type FileSystemIndex struct {
	fd           int
	muMove       sync.Mutex
	pendingMoves map[uint32]*MoveEvent // Cookie -> Event
}

// 根据 路径 的 偏移量 和 长度 获取 uint64 数字
func GetUint64(offset uint64, length uint16) uint64 {
	if offset > (1<<48)-1 {
		panic("offset overflow: exceeds 48-bit limit")
	}
	return offset<<16 | uint64(length)
}

func GetPathUint64(key uint64) string {
	offset := (key >> 16)
	length := uint16(key & 0xFFFF)

	if length == 0 {
		return ""
	}
	// 这里会产生一个临时 string，但因为是按需产生，不会常驻堆区，不增加 GC 常驻压力
	return Store.Get(offset, length)
}

// GetIdByPath 按路径字符串查节点 id：hash(路径) 一次直达。
// 返回 (id, 路径哈希)；路径不在索引里时返回 (0, 0)。
//
// 原先是 GetPathOff：先 PathHashIdMap[hash] 拿到 pathKey，再用 PathMap[pathKey]
// 拿 id——同一份数据两张表、两次哈希。现在合为一张，返回值含义也从 pathKey 变成 id。
func GetIdByPath(path string) (uint64, uint64) {
	pathHash := indexManager.hash(path)
	if id, exists := PathHashIdMap[pathHash]; exists {
		return id, pathHash
	}
	return 0, 0
}

func NewFileSystemIndex() *FileSystemIndex {
	return &FileSystemIndex{
		pendingMoves: make(map[uint32]*MoveEvent, 1000),
	}
}

// 性能监控装饰器
func TimeTrack(start time.Time, funcName string) {
	elapsed := time.Since(start)
	logger.Infow("方法执行时间",
		"function", funcName,
		"duration", elapsed)
}
