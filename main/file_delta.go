package main

import (
	"bufio"
	"encoding/binary"
	"fmt"
	"io"
	"os"
	"path/filepath"
	"sort"
	"strconv"
	"strings"
	"sync"
	"sync/atomic"

	"go.uber.org/zap"
)

// 增量快照（delta）
//
// 背景：全量快照要遍历并重写整个 Nodes（百万节点约 130MB），所以 WAL 阈值
// 只能设得很高（默认 100MB），结果是 WAL 长期不被清理、每次重启都要重放
// 几十万条记录。delta 只写"自上次基线以来动过的节点"，让 checkpoint 变便宜，
// 阈值才能降到 16MB 左右，重启重放量随之下降一个数量级。
//
// 文件布局：
//
//	index.db          基线（全量，格式与旧版一致）
//	index.db.0.delta  第 0 份增量
//	index.db.1.delta  第 1 份增量
//	...
//
// 启动时：读基线 → 按序号升序应用 delta → 重放 WAL。
// 合并：delta 数量超过 maxDeltaFiles，或总大小超过基线 1/4 时，重写一次全量
// 基线并删除所有 delta。脏节点占比超过一半时直接写全量，省掉一次合并。

const DeltaMagic = "DLTGO001"

// DeltaVersion 是 delta 文件格式版本，与快照的 IndexVersion 独立演进。
const DeltaVersion uint32 = 1

const (
	// defaultMaxDeltaFiles 是磁盘上允许同时存在的增量文件数硬上限（安全阀）。
	//
	// 它不参与"什么时候该合并"的决策：合并要重写整份索引，成本与 delta 内容多少
	// 无关，所以哪怕攒到几十份、每份只有几 KB，也不值得为"少打开几个文件"付一次
	// 全量写。真正的主判据是体积（见 deltaMergeRatio）。这个上限只防病态场景——
	// 例如反复重启、每分钟都产生一份几 KB 的补丁，启动时不宜打开上千个文件。
	defaultMaxDeltaFiles = 64
	// defaultDeltaMergeRatio 表示 delta 总大小达到基线的 1/4 就合并
	defaultDeltaMergeRatio = 4
)

// maxDeltaFilesLimit 返回允许累积的增量文件数硬上限（go.yaml: maxDeltaFiles）。
// 它只在"体积判据一直没触发"时兜底，正常场景应该由 deltaMergeRatio 先触发；
// 调小会让合并更频繁（每次更小的全量重写），调大则容忍更长的增量链。
func maxDeltaFilesLimit() int {
	if n := selfConfig.MaxDeltaFiles; n > 0 {
		return n
	}
	return defaultMaxDeltaFiles
}

// deltaMergeRatioLimit 返回 delta 总量相对基线的合并比例（go.yaml: deltaMergeRatio）。
// 值 N 表示 delta 总量超过基线的 1/N 就合并；调大则容忍更长的增量链。
func deltaMergeRatioLimit() int {
	if n := selfConfig.DeltaMergeRatio; n > 0 {
		return n
	}
	return defaultDeltaMergeRatio
}

var (
	dirtyMu     sync.Mutex
	dirtyUpsert = make(map[uint64]struct{}, 4096)
	dirtyDelete = make(map[uint64]struct{}, 1024)

	// dirtyEnabled 在批量加载（LoadSnapshot / 应用 delta / 重放 WAL）期间关闭，
	// 避免把"加载"误记成"变更"，也避免冷启动扫描把整库标脏。
	dirtyEnabled atomic.Bool

	// replaying 在重放 WAL 期间为 true：重放里的删除走 Remove()，
	// 而 Remove 内部会 WriteWAL，不拦住就会"重放写重放"，日志越放越长。
	replaying atomic.Bool
)

// markNodeDirty 记录一个节点需要写进下一份 delta。
// 同一个 ID 先删后建时，以最终状态为准：建覆盖删。
func markNodeDirty(id uint64) {
	if !dirtyEnabled.Load() {
		return
	}
	dirtyMu.Lock()
	dirtyUpsert[id] = struct{}{}
	delete(dirtyDelete, id)
	dirtyMu.Unlock()
}

// markNodeDeleted 记录一个节点在下一份 delta 里要标记为删除。
func markNodeDeleted(id uint64) {
	if !dirtyEnabled.Load() {
		return
	}
	dirtyMu.Lock()
	dirtyDelete[id] = struct{}{}
	delete(dirtyUpsert, id)
	dirtyMu.Unlock()
}

// takeDirty 取走当前脏集合的 ID 列表（不清空）。调用方负责在写盘成功后 clearDirtyIDs。
func takeDirty() (upserts []uint64, deletes []uint64) {
	dirtyMu.Lock()
	upserts = make([]uint64, 0, len(dirtyUpsert))
	for id := range dirtyUpsert {
		upserts = append(upserts, id)
	}
	deletes = make([]uint64, 0, len(dirtyDelete))
	for id := range dirtyDelete {
		deletes = append(deletes, id)
	}
	dirtyMu.Unlock()
	return
}

// clearDirtyIDs 只清掉指定 ID，避免误删写盘期间新产生的脏标记。
func clearDirtyIDs(upserts, deletes []uint64) {
	dirtyMu.Lock()
	for _, id := range upserts {
		delete(dirtyUpsert, id)
	}
	for _, id := range deletes {
		delete(dirtyDelete, id)
	}
	dirtyMu.Unlock()
}

func dirtyCount() (int, int) {
	dirtyMu.Lock()
	u, d := len(dirtyUpsert), len(dirtyDelete)
	dirtyMu.Unlock()
	return u, d
}

func deltaPath(basePath string, seq int) string {
	return fmt.Sprintf("%s.%d.delta", basePath, seq)
}

// listDeltaFiles 返回已有的 delta 序号，升序排列。
func listDeltaFiles(basePath string) []int {
	dir := filepath.Dir(basePath)
	prefix := filepath.Base(basePath) + "."
	entries, err := os.ReadDir(dir)
	if err != nil {
		return nil
	}
	seqs := make([]int, 0, 4)
	for _, e := range entries {
		name := e.Name()
		if !strings.HasPrefix(name, prefix) || !strings.HasSuffix(name, ".delta") {
			continue
		}
		mid := strings.TrimSuffix(strings.TrimPrefix(name, prefix), ".delta")
		if n, err := strconv.Atoi(mid); err == nil {
			seqs = append(seqs, n)
		}
	}
	sort.Ints(seqs)
	return seqs
}

func removeAllDeltas(basePath string) {
	for _, seq := range listDeltaFiles(basePath) {
		if err := os.Remove(deltaPath(basePath, seq)); err != nil && !os.IsNotExist(err) {
			logger.Errorw("删除增量快照失败", "seq", seq, zap.Error(err))
		}
	}
}

// SaveDelta 把当前脏集合写成一份增量文件。
//
// 返回 (写入节点数, 是否建议改为全量, error)。needFull 为 true 时调用方应改用
// SaveSnapshot —— 脏节点超过总数一半时，增量并不比全量小，还多出一份合并成本。
func SaveDelta(basePath string) (written int, needFull bool, err error) {
	mu.RLock()
	upserts, deletes := takeDirty()

	if len(upserts) == 0 && len(deletes) == 0 {
		mu.RUnlock()
		return 0, false, nil
	}
	if len(Nodes) > 0 && len(upserts)*2 > len(Nodes) {
		mu.RUnlock()
		return len(upserts), true, nil
	}

	// 只保留仍然存在的节点：已删除的会由 deletes 覆盖
	nodes := make([]FileNode, 0, len(upserts))
	for _, id := range upserts {
		if node, ok := Nodes[id]; ok && node.ID != 0 {
			nodes = append(nodes, node)
		}
	}

	seqs := listDeltaFiles(basePath)
	seq := 0
	if len(seqs) > 0 {
		seq = seqs[len(seqs)-1] + 1
	}
	path := deltaPath(basePath, seq)

	f, err := os.Create(path + ".tmp")
	if err != nil {
		mu.RUnlock()
		return 0, false, err
	}

	bw := bufio.NewWriterSize(f, 64*1024)
	writeErr := func() error {
		if _, err := bw.WriteString(DeltaMagic); err != nil {
			return err
		}
		if err := binary.Write(bw, binary.LittleEndian, DeltaVersion); err != nil {
			return err
		}
		if err := binary.Write(bw, binary.LittleEndian, uint32(len(nodes))); err != nil {
			return err
		}
		if err := binary.Write(bw, binary.LittleEndian, uint32(len(deletes))); err != nil {
			return err
		}

		padding := make([]byte, 7)
		for i := range nodes {
			node := &nodes[i]
			binary.Write(bw, binary.LittleEndian, node.ID)
			binary.Write(bw, binary.LittleEndian, node.ParentID)
			binary.Write(bw, binary.LittleEndian, node.Size)
			binary.Write(bw, binary.LittleEndian, node.ModTime)
			binary.Write(bw, binary.LittleEndian, node.ModTimeNs)

			var flags byte
			if node.Invalid {
				flags |= 0x01
			}
			bw.WriteByte(flags)
			bw.Write(padding)

			var name string
			if node.Invalid {
				name = Store.Get(node.NameOff, node.NameLen)
			} else {
				name = Store.Get(node.PathOff, node.PathLen)
			}
			nBuf := []byte(name)
			if err := binary.Write(bw, binary.LittleEndian, uint16(len(nBuf))); err != nil {
				return err
			}
			if _, err := bw.Write(nBuf); err != nil {
				return err
			}
		}

		for _, id := range deletes {
			if err := binary.Write(bw, binary.LittleEndian, id); err != nil {
				return err
			}
		}

		return bw.Flush()
	}()

	if writeErr != nil {
		mu.RUnlock()
		f.Close()
		os.Remove(path + ".tmp")
		return 0, false, writeErr
	}
	if err := f.Close(); err != nil {
		mu.RUnlock()
		return 0, false, err
	}
	if err := os.Rename(path+".tmp", path); err != nil {
		mu.RUnlock()
		return 0, false, err
	}
	mu.RUnlock()

	// 写盘成功后才清脏；clearDirtyIDs 按 ID 清，写盘期间新增的同 ID 变更
	// 仍由 WAL 兜底，不会静默丢失。
	clearDirtyIDs(upserts, deletes)

	return len(nodes), false, nil
}

// applyAllDeltas 按序号升序应用所有增量文件，返回成功应用的文件数。
func applyAllDeltas(basePath string) int {
	seqs := listDeltaFiles(basePath)
	applied := 0
	for _, seq := range seqs {
		if err := applyDelta(deltaPath(basePath, seq)); err != nil {
			// 单个增量损坏不阻断启动：跳过它继续，最坏情况是少几条节点，
			// 后续全量扫描/对账会把它们补回来
			logger.Errorw("应用增量快照失败，已跳过", "seq", seq, zap.Error(err))
			continue
		}
		applied++
	}
	return applied
}

// applyDelta 把一个 delta 文件合并进内存索引。
func applyDelta(path string) error {
	f, err := os.Open(path)
	if err != nil {
		return err
	}
	defer f.Close()

	br := bufio.NewReaderSize(f, 256*1024)
	tmp := make([]byte, 64)

	if _, err := io.ReadFull(br, tmp[:8]); err != nil {
		return fmt.Errorf("read magic: %w", err)
	}
	if string(tmp[:8]) != DeltaMagic {
		return fmt.Errorf("invalid delta magic")
	}
	if _, err := io.ReadFull(br, tmp[:4]); err != nil {
		return fmt.Errorf("read version: %w", err)
	}
	if ver := binary.LittleEndian.Uint32(tmp[:4]); ver != DeltaVersion {
		return fmt.Errorf("unsupported delta version %d", ver)
	}
	if _, err := io.ReadFull(br, tmp[:4]); err != nil {
		return fmt.Errorf("read upsert count: %w", err)
	}
	upsertCount := binary.LittleEndian.Uint32(tmp[:4])
	if _, err := io.ReadFull(br, tmp[:4]); err != nil {
		return fmt.Errorf("read delete count: %w", err)
	}
	deleteCount := binary.LittleEndian.Uint32(tmp[:4])

	for i := uint32(0); i < upsertCount; i++ {
		var n FileNode
		if _, err := io.ReadFull(br, tmp[:50]); err != nil {
			return fmt.Errorf("node %d: read header: %w", i, err)
		}
		n.ID = binary.LittleEndian.Uint64(tmp[0:8])
		n.ParentID = binary.LittleEndian.Uint64(tmp[8:16])
		n.Size = int64(binary.LittleEndian.Uint64(tmp[16:24]))
		n.ModTime = int64(binary.LittleEndian.Uint64(tmp[24:32]))
		n.ModTimeNs = int64(binary.LittleEndian.Uint64(tmp[32:40]))
		n.Invalid = (tmp[40] & 0x01) != 0

		strLen := binary.LittleEndian.Uint16(tmp[48:50])
		strBuf := make([]byte, strLen)
		if _, err := io.ReadFull(br, strBuf); err != nil {
			return fmt.Errorf("node %d: read path: %w", i, err)
		}
		str := string(strBuf)

		if n.Invalid {
			nOff, nLen := Store.PutName(str)
			n.NameOff = nOff
			n.NameLen = nLen
			SetNode(&n)
		} else {
			ApplyToMemory(&n, str)
		}
	}

	for i := uint32(0); i < deleteCount; i++ {
		if _, err := io.ReadFull(br, tmp[:8]); err != nil {
			return fmt.Errorf("delete %d: %w", i, err)
		}
		removeNodeByID(binary.LittleEndian.Uint64(tmp[:8]))
	}

	return nil
}

// removeNodeByID 从内存索引里摘掉一个节点（不写 WAL、不发事件、不递归）。
// 用于应用 delta 里的删除记录 —— delta 中父子节点各自有独立记录。
func removeNodeByID(id uint64) {
	node, ok := Nodes[id]
	if !ok {
		return
	}
	curPath := Store.Get(node.PathOff, node.PathLen)
	pathOff, hash := GetPathOff(curPath)
	delete(PathMap, pathOff)
	delete(PathHashIdMap, hash)
	if children, ok := TreeMap[node.ParentID]; ok {
		delete(children, id)
	}
	delete(ChildTreeMap, id)
	delete(TreeMap, id)
	delete(Nodes, id)
}

// shouldMergeDeltas 判断增量链是否该合并成新基线。
// shouldMergeDeltas 判断现在是否该合并增量链。
//
// 主判据是体积：delta 总量超过基线的 1/deltaMergeRatio。
// 份数只是硬上限，用来兜住"体积一直很小但份数无限增长"的病态场景。
//
// 为什么份数不能当主判据：合并的成本是重写整份索引（百万节点约 130MB、数秒），
// 与 delta 里有多少内容无关；而不合并的代价只是启动时多 open/read 几个文件
// （每份几 KB，微秒级）。所以几份小补丁触发一次全量写是纯亏——旧实现按
// "份数 >= 8" 合并，每次重启只改几十个文件的场景会在第 9 次重启白付一次全量。
func shouldMergeDeltas(basePath string) bool {
	seqs := listDeltaFiles(basePath)
	if len(seqs) == 0 {
		return false
	}

	var total int64
	for _, seq := range seqs {
		if info, err := os.Stat(deltaPath(basePath, seq)); err == nil {
			total += info.Size()
		}
	}

	// 主判据：体积达到基线的一部分。基线缺失（首次冷启动）时无法比较，
	// 跳过体积判据、只靠下面的份数兜底。
	if baseInfo, err := os.Stat(basePath); err == nil && baseInfo.Size() > 0 {
		if total*int64(deltaMergeRatioLimit()) > baseInfo.Size() {
			return true
		}
	}

	// 安全阀：份数到硬上限，无条件合并（用 >= 而不是 >：语义是"磁盘上最多
	// 同时存在 maxDeltaFiles 个"，攒够的那一次 checkpoint 就先合并再写）。
	return len(seqs) >= maxDeltaFilesLimit()
}

// mergeDeltas 写一份新的全量基线并删除所有增量文件。
func mergeDeltas(basePath string) error {
	if err := SaveSnapshot(basePath); err != nil {
		return err
	}
	removeAllDeltas(basePath)
	return nil
}
