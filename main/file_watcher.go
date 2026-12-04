package main

import (
	"context"
	"encoding/json"
	"errors"
	"io/fs"
	"os"
	"path/filepath"
	"runtime/debug"
	"sort"
	"strings"
	"sync"
	"sync/atomic"
	"time"
	"unsafe"

	"go.uber.org/zap"
	"golang.org/x/sys/unix"
)

type OffsetStringChan struct {
	offset uint64
	path   string
}

// safeRecover 捕获 panic 并记录堆栈，防止单点 panic 导致整个服务退出
func safeRecover(where string) {
	if r := recover(); r != nil {
		logger.Errorw("捕获 panic",
			zap.String("位置", where),
			zap.Any("panic", r),
			zap.ByteString("stack", debug.Stack()))
	}
}

// isMountReady 检查路径对应的文件系统是否已挂载。
// 通过 /proc/mounts 判断：从 path 向上查找祖先链，命中已挂载点即认为就绪。
// 适用于 systemd automount 按需挂载场景（未挂载时目录存在但内容不可见）。
func isMountReady(path string) bool {
	mounted := getMountedPoints()
	for p := filepath.Clean(path); ; p = filepath.Dir(p) {
		if _, ok := mounted[p]; ok {
			if p == "/" {
				// 如果一路退到了根目录才匹配上，说明你要的目标盘【根本没挂载】
				return false
			}
			return true // 在 / 之前就匹配上了（比如匹配到 /mnt/nfts5），说明盘好了！
		}
		if p == "/" || p == "." || p == "" {
			break
		}
	}
	return false
}

// getMountedPoints 读取 /proc/mounts 返回所有已挂载点集合
func getMountedPoints() map[string]struct{} {
	res := make(map[string]struct{}, 64)
	data, err := os.ReadFile("/proc/mounts")
	if err != nil {
		logger.Warnw("读取 /proc/mounts 失败", zap.Error(err))
		return res
	}
	for _, line := range strings.Split(string(data), "\n") {
		fields := strings.Fields(line)
		if len(fields) < 2 {
			continue
		}
		// 解码挂载点中的转义字符（如空格 \040）
		mp := strings.ReplaceAll(fields[1], "\\040", " ")
		res[filepath.Clean(mp)] = struct{}{}
	}
	return res
}

// underPendingRoot 判断 path 是否位于 pendingRoots 中的某个根目录之下
func underPendingRoot(path string, pendingRoots []string) bool {
	for _, root := range pendingRoots {
		root = filepath.Clean(root) // 规范化，防止配置带尾斜杠（如 /mnt/nfts5/）导致失配
		if path == root || strings.HasPrefix(path, root+"/") {
			return true
		}
	}
	return false
}

// 根目录挂载状态的"上次观测值"。
//
// rootReady 存的是上一次看到的挂载状态。它必须能被事件循环直接改写：
// 内核卸载文件系统时会发 IN_UNMOUNT，把对应 root 立刻记成不可用，
// 这样即便 umount && mount 在 60 秒采样间隔内跑完（两次采样都是 true），
// 下一次采样也能看到 true→false→true 的变化并触发恢复。
//
// rootDev 存挂载点所在文件系统的身份，用来判断"挂回来的是不是同一块盘"。
// 光看 st_dev 不够：loop/dm/USB 重新枚举会让设备号变，NFS/CIFS 每次重新挂载
// 都会重新分配匿名设备号——这些都会把"同一块盘"误判成"换了盘"，白扫一遍全量。
// 所以再加三个旁证：文件系统类型、挂载源（/proc/mounts 第一列）、总块数。
var (
	rootStateMu sync.Mutex
	rootReady   = make(map[string]bool)
	rootDev     = make(map[string]rootIdentity)
)

// rootIdentity 是判断"同一块盘"的依据集合。字段都可比较，能直接用于 ==。
type rootIdentity struct {
	Dev    uint64 `json:"dev"`    // st_dev
	FSType string `json:"fstype"` // ext4 / nfs4 / cifs / tmpfs ...
	Source string `json:"source"` // /proc/mounts 第一列：/dev/disk/by-uuid/xxx、192.168.1.10:/export
	Blocks uint64 `json:"blocks"` // 文件系统总字节数（statfs Blocks*Bsize），用于挡住"设备号撞车"
}

// sameDisk 判断两次观测到的是不是同一个文件系统。
//
// 顺序有讲究：设备号先命中就直接认（本地盘的常见路径，零成本）；
// 设备号不一致时再看挂载源与类型——网络盘重新挂载只有这条能认出来。
// 都认不出就当换盘，宁可多扫一次，也不能让索引描述另一块盘。
func sameDisk(a, b rootIdentity) bool {
	// 挂载源不同 → 一定不是同一个东西。这条必须放在设备号判断前面：
	// 换了一块同容量的盘、恰好占到同一个设备节点时（跨重启换盘很常见），
	// 设备号会一样，但按 UUID / 设备节点写的挂载源会变。
	if a.Source != "" && b.Source != "" && a.Source != b.Source {
		return false
	}
	if a.Dev != 0 && a.Dev == b.Dev {
		return true
	}
	if a.FSType != "" && a.Source != "" && a.FSType == b.FSType && a.Source == b.Source {
		// 块数任一侧拿不到时不参与判断；都拿到就必须相等（resize 过视为换盘，安全方向）
		if a.Blocks == 0 || b.Blocks == 0 || a.Blocks == b.Blocks {
			return true
		}
	}
	return false
}

// probeRoot 采集一个 root 当前的挂载身份；路径不存在或无权限时返回 false。
func probeRoot(path string) (rootIdentity, bool) {
	var id rootIdentity
	var st unix.Stat_t
	if err := unix.Stat(path, &st); err != nil {
		return id, false
	}
	id.Dev = uint64(st.Dev)

	var sf unix.Statfs_t
	if err := unix.Statfs(path, &sf); err == nil {
		id.Blocks = uint64(sf.Blocks) * uint64(sf.Bsize)
	}

	if e, ok := lookupMountEntry(path); ok {
		id.FSType = e.fstype
		id.Source = e.source
	}
	return id, true
}

type mountEntry struct {
	source string
	fstype string
}

// lookupMountEntry 返回 path 最近的祖先挂载点信息；一路退到 / 才命中时视为未挂载。
func lookupMountEntry(path string) (mountEntry, bool) {
	entries := make(map[string]mountEntry, 64)
	data, err := os.ReadFile("/proc/mounts")
	if err != nil {
		return mountEntry{}, false
	}
	for _, line := range strings.Split(string(data), "\n") {
		fields := strings.Fields(line)
		if len(fields) < 3 {
			continue
		}
		mp := filepath.Clean(strings.ReplaceAll(fields[1], "\\040", " "))
		entries[mp] = mountEntry{
			source: strings.ReplaceAll(fields[0], "\\040", " "),
			fstype: fields[2],
		}
	}
	for p := filepath.Clean(path); ; p = filepath.Dir(p) {
		if e, ok := entries[p]; ok {
			if p == "/" {
				return mountEntry{}, false
			}
			return e, true
		}
		if p == "/" || p == "." || p == "" {
			break
		}
	}
	return mountEntry{}, false
}

// rootOf 返回 path 所属的根目录（取最长前缀），不属于任何 root 时返回 ""
func rootOf(path string, roots []string) string {
	best := ""
	for _, r := range roots {
		r = filepath.Clean(r)
		if path == r || strings.HasPrefix(path, r+"/") {
			if len(r) > len(best) {
				best = r
			}
		}
	}
	return best
}

// markRootNotReady 把 root 记成"当前不可用"，等重新挂载后恢复
func markRootNotReady(root, why string) {
	rootStateMu.Lock()
	was := rootReady[root]
	rootReady[root] = false
	rootStateMu.Unlock()
	if was {
		logger.Warnw("根目录所在文件系统已卸载，监听失效，等待重新挂载", "路径", root, "原因", why)
	}
}

var (
	scanningRootsMu sync.Mutex
	scanningRoots   = make(map[string]bool)
)

// scanAndWatchRoot 对单个根目录执行扫描+监听。
// 幂等：重复调用时通过 scanningRoots 互斥避免并发重复扫描。
// 已知限制：重扫只做 Upsert（新增/更新），不会 diff 删除磁盘上已移除的旧索引条目；
//
//	磁盘卸载期间被删除的文件会残留为幽灵条目（下次重启快照重建时清除）。
func (f *FileSystemIndex) scanAndWatchRoot(root string) {
	scanningRootsMu.Lock()
	if scanningRoots[root] {
		scanningRootsMu.Unlock()
		return
	}
	scanningRoots[root] = true
	scanningRootsMu.Unlock()
	defer func() {
		scanningRootsMu.Lock()
		delete(scanningRoots, root)
		scanningRootsMu.Unlock()
	}()

	logger.Infow("扫描根目录", "路径", root)
	scanChan := make(chan *ScanResult, 10000)
	go func() {
		defer safeRecover("scanAndWatchRoot 扫描协程")
		defer close(scanChan) // defer 保证 panic 恢复后也关闭，避免 setupWatches 永久阻塞
		f.scanRoot(root, scanChan)
	}()
	f.setupWatches(f.fd, scanChan)
}

// rootsDevFile 记录每个 root 当前索引所描述的那块盘的设备号（st_dev）。
//
// 只用它回答一个问题：重启后盘挂回来时，是同一块盘还是换了一块？
// 没有这份记录，启动时未挂载的 root 就无法判断，只能按"换盘"清空重扫，
// 于是 automount 场景每次开机都要全量扫一遍。
//
// 单独一个小文件而不是塞进 index.db：index.db 是定长快照格式，加字段要升版本、
// 触发全量重扫，为一个 st_dev 不值当。
func rootsDevFile() string {
	if dir := filepath.Dir(selfConfig.DumpPath); dir != "" && dir != "." {
		return filepath.Join(dir, "roots.dev")
	}
	return "roots.dev"
}

// loadRootDevs 读取上次记录的挂载身份，文件不存在或损坏都返回空表（不致命）。
// 兼容第一版格式（map[root]st_dev 的纯数字），读到的只带 Dev，其余字段为空。
func loadRootDevs() map[string]rootIdentity {
	out := make(map[string]rootIdentity)
	data, err := os.ReadFile(rootsDevFile())
	if err != nil {
		return out
	}
	if err := json.Unmarshal(data, &out); err == nil {
		return out
	}
	old := make(map[string]uint64)
	if err := json.Unmarshal(data, &old); err == nil {
		logger.Infow("设备号记录为旧格式，已按设备号迁移", "条目数", len(old))
		for k, v := range old {
			out[k] = rootIdentity{Dev: v}
		}
		return out
	}
	logger.Warnw("设备号记录损坏，按首次运行处理", "文件", rootsDevFile(), "错误", err)
	return make(map[string]rootIdentity)
}

// saveRootDevsLocked 落盘设备号表，调用方必须已持有 rootStateMu。
// 先写 .tmp 再 rename，避免进程被 kill 时留下半截文件。
func saveRootDevsLocked() {
	data, err := json.Marshal(rootDev)
	if err != nil {
		return
	}
	path := rootsDevFile()
	tmp := path + ".tmp"
	if err := os.WriteFile(tmp, data, 0o644); err != nil {
		logger.Warnw("设备号记录写入失败", "文件", tmp, "错误", err)
		return
	}
	if err := os.Rename(tmp, path); err != nil {
		logger.Warnw("设备号记录落盘失败", "文件", path, "错误", err)
	}
}

// watchMounts 定期检查所有根目录的挂载状态，磁盘恢复时把索引接回去。
//
// 恢复分两档，按 st_dev 判断挂回来的是不是同一块盘：
//   - 同一块盘：只重建 watch（不读盘），成本 O(目录数)
//   - 换了一块盘：清空该 root 的旧节点再全量重扫，否则索引描述的是一堆新盘上不存在的文件
//
// 之所以不能只靠"这次和上次采样"比对状态：umount && mount 若在采样间隔内完成，
// 两次采样都看到 true，中间态被跳过。所以 IN_UNMOUNT 会直接改写 rootReady
// （见 markRootNotReady），把变化留给下一次采样去发现。
func (f *FileSystemIndex) watchMounts(roots []string) {
	defer safeRecover("watchMounts")
	rootStateMu.Lock()
	// 先读上次记录的设备号：启动时未挂载的 root 靠它才能在挂回来时判断是不是同一块盘。
	savedDev := loadRootDevs()
	for _, root := range roots {
		ready := isMountReady(root)
		rootReady[root] = ready
		if id, ok := probeRoot(root); ok && ready {
			rootDev[root] = id
		} else if d, ok := savedDev[root]; ok {
			rootDev[root] = d
		}
	}
	saveRootDevsLocked()
	rootStateMu.Unlock()

	// 采样周期由 mountCheckInterval 配置（秒），默认 60。
	// 稳态下这就是唯一开销（每 root 一次 isMountReady + 一次 stat）；
	// 它只影响「盘挂回来后多久接上监听」，不影响卸载瞬间的冻结（那是事件驱动的）。
	interval := time.Duration(selfConfig.MountCheckInterval) * time.Second
	if interval <= 0 {
		interval = 60 * time.Second
	} else if interval < time.Second {
		interval = time.Second
	}
	logger.Infow("挂载状态采样已启动", "周期", interval.String())
	ticker := time.NewTicker(interval)
	defer ticker.Stop()

	for {
		if Cancel.Load() {
			return
		}
		select {
		case <-ticker.C:
			for _, root := range roots {
				ok := isMountReady(root)
				curID, hasDev := probeRoot(root)

				rootStateMu.Lock()
				prev := rootReady[root]
				oldID := rootDev[root]
				rootReady[root] = ok
				if ok && hasDev && curID != oldID {
					rootDev[root] = curID
					saveRootDevsLocked()
				}
				rootStateMu.Unlock()

				switch {
				case ok && !prev:
					// 挂载恢复（含 umount→mount 被 IN_UNMOUNT 提前标脏的情况）
					switch {
					case !hasDev:
						logger.Warnw("挂载点已就绪但读不到挂载信息，本轮跳过恢复", "路径", root)
					case sameDisk(oldID, curID):
						// 同一块盘：索引描述的仍是盘上的内容，只把 watch 挂回去
						n := f.recoverWatches(root)
						logger.Infow("挂载点恢复，仅重建监听（未读盘）", "路径", root, "目录数", n)
					default:
						// oldID 为空：没有历史记录，无法证明是同一块盘；
						// 否则就是确定换了盘。两种都清空重扫——宁可多扫一次，
						// 也不能让索引描述另一块盘上并不存在的文件。
						why := "换盘"
						if oldID.Dev == 0 && oldID.Source == "" {
							why = "无历史记录"
						}
						logger.Warnw("挂载点恢复但身份不符，清空重扫", "路径", root, "原因", why,
							"旧设备", oldID.Dev, "新设备", curID.Dev, "新挂载源", curID.Source, "文件系统", curID.FSType)
						removed := f.purgeRoot(root)
						f.scanAndWatchRoot(root)
						logger.Infow("清空重扫完成", "路径", root, "清理节点", removed)
					}
				case ok && prev && hasDev && oldID.Dev != 0 && !sameDisk(oldID, curID):
					// 中间态没被采样到，但盘换了
					logger.Warnw("设备号变化（换盘），清空重扫", "路径", root, "旧设备", oldID.Dev, "新设备", curID.Dev)
					removed := f.purgeRoot(root)
					f.scanAndWatchRoot(root)
					logger.Infow("清空重扫完成", "路径", root, "清理节点", removed)
				case !ok && prev:
					logger.Warnw("检测到挂载点消失，索引冻结（不清节点，等恢复）", "路径", root)
				}
			}
		}
	}
}

// recoverWatches 只重建 root 下的 watch，不读盘。
//
// 文件系统卸载时内核会摘掉该盘上所有 watch（IN_UNMOUNT + IN_IGNORED），
// 重新挂载不会自动恢复；这里按索引里已有的目录路径逐个重挂。
// 关键点：必须先 DeleteWd 清掉旧映射——内核已把它们作废，留着会让 addWatch
// 看到 PathToWd 里有记录就直接 return，watch 永远补不回来。
func (f *FileSystemIndex) recoverWatches(root string) int {
	mu.RLock()
	paths := make([]string, 0, 256)
	offsets := make([]uint64, 0, 256)
	for pathOffset, id := range PathMap {
		node, ok := Nodes[id]
		if !ok || !node.IsDir() {
			continue
		}
		path := GetPathUint64(pathOffset)
		if path == "" || !underPendingRoot(path, []string{root}) {
			continue
		}
		paths = append(paths, path)
		offsets = append(offsets, pathOffset)
	}
	mu.RUnlock()

	for i, path := range paths {
		DeleteWd(offsets[i])
		f.addWatch(f.fd, path, offsets[i])
	}
	return len(paths)
}

// purgeRoot 清空某个 root 下的全部索引节点（换盘后必须做）。
// 只删最外层：父路径也在待删集合里时跳过，避免 walkDelete 重复遍历。
// 不写删除历史——这是维护动作，不是用户删文件。
func (f *FileSystemIndex) purgeRoot(root string) int {
	type entry struct {
		path  string
		isDir bool
	}
	var targets []entry

	mu.RLock()
	for pathOffset, id := range PathMap {
		node, ok := Nodes[id]
		if !ok {
			continue
		}
		path := GetPathUint64(pathOffset)
		if path == "" || !underPendingRoot(path, []string{root}) {
			continue
		}
		targets = append(targets, entry{path: path, isDir: node.IsDir()})
	}
	mu.RUnlock()

	// 短的在前，父路径先 CHOSEN，子路径就会被前缀覆盖判定跳过
	sort.Slice(targets, func(i, j int) bool { return len(targets[i].path) < len(targets[j].path) })

	chosen := make([]string, 0, 16)
	deleted := 0
	for _, t := range targets {
		covered := false
		for _, c := range chosen {
			if strings.HasPrefix(t.path, c+"/") {
				covered = true
				break
			}
		}
		if covered {
			continue
		}
		chosen = append(chosen, t.path)
		f.removeSilent(t.path, t.isDir)
		deleted++
	}
	return deleted
}

func (f *FileSystemIndex) Close() {
	if f.fd != 0 {
		unix.Close(f.fd)
		f.fd = 0
	}
}

// 1 启动入口：根据 storageExists 判断加载模式
func (f *FileSystemIndex) Start(roots []string, storagePath string) {
	// 监听掩码按配置组装：IN_ATTRIB 会产生大量"改了元数据但没改内容"的事件，
	// 默认不监听，只有 watchAttrib: true 时才加上
	watchMask = buildWatchMask(selfConfig.WatchAttrib)
	logger.Infow("inotify 监听掩码", "watchAttrib", selfConfig.WatchAttrib, "mask", watchMask)
	logger.Infow("增量快照合并阈值", "maxDeltaFiles", maxDeltaFilesLimit(), "deltaMergeRatio", deltaMergeRatioLimit())

	fd, _ := unix.InotifyInit()

	f.fd = fd

	// 批量加载阶段：关闭脏追踪，也跳过逐条建 N-gram。
	// 这一段是"读盘"，不是"变更"；N-gram 交给末尾的 buildNgramIndexAsync 统一重建。
	dirtyEnabled.Store(false)

	// 0. 基线不存在时，残留的增量文件无从应用（delta 记的是"相对基线的差异"）。
	// 不丢弃的话，会在空索引上应用一批孤立节点，随后被判定为"热启动"而跳过全量扫描，
	// 结果是索引残缺但服务不报错——手工删 index.db 想强制重扫时最容易踩到这个坑。
	if _, statErr := os.Stat(storagePath); os.IsNotExist(statErr) {
		if n := len(listDeltaFiles(storagePath)); n > 0 {
			logger.Warnw("基线不存在但存在残留增量文件，已丢弃并全量重扫", "份数", n)
		}
		removeAllDeltas(storagePath)
	}

	// 1. 尝试从二进制文件加载
	err := LoadSnapshot(storagePath)
	if err != nil {
		logger.Errorw("加载失败", zap.Error(err))
		// 快照不可用（格式升级后 magic 不匹配 / 文件损坏）：旧 WAL 里的记录同样不可信，
		// 直接丢弃并走冷启动全量重扫，避免重放半截日志后与磁盘长期不一致
		if rmErr := os.Remove(selfConfig.WalPath); rmErr == nil {
			logger.Warnw("已丢弃与快照不匹配的 WAL 文件，将全量重扫", "路径", selfConfig.WalPath)
		}
		// 基线不可用时，残留的增量文件同样不可信
		removeAllDeltas(storagePath)
	}

	// 2. 应用增量快照（基线之后累积的变更）
	if applied := applyAllDeltas(storagePath); applied > 0 {
		logger.Infow("已应用增量快照", "份数", applied)
	}

	// 3. 重放 WAL。
	// dirtyEnabled 在这里打开：重放产生的变更必须落盘，否则下次 checkpoint
	// 清掉 WAL 时会一起丢掉（快照和 delta 都不含它们）。
	// replaying 关掉 WAL 写入，避免 Remove 等路径把重放本身又写回日志。
	dirtyEnabled.Store(true)
	replaying.Store(true)
	ReplayWAL()
	replaying.Store(false)

	// 快照加载 / WAL 重放之后统一重算目录 Size：
	// 重放路径对"父目录累计大小"的维护与在线增量不同步，不重算会让目录 Size 在崩溃重启后漂移
	onReplayDone()

	// 重放完立刻固化并清空 WAL：
	// 1) 重放的变更进入 delta，不会随 WAL 一起丢；
	// 2) 下次重启不必再重放同一批累积记录。
	if walSize() > 0 {
		CheckpointNow("启动重放完成")
	}

	//加载到数据
	if err == nil && len(Nodes) > 0 {
		logger.Info("热启动：正在从内存恢复监听...")
		// 收集未挂载的 root：跳过其监听恢复。挂载状态由 watchMounts 统一接管，
		// 它按 roots.dev 里记的设备号判断是"同盘补 watch"还是"换盘清空重扫"。
		pendingRoots := make([]string, 0, len(roots))
		for _, root := range roots {
			if !isMountReady(root) {
				logger.Warnw("根目录未挂载，已跳过监听恢复，等挂载后由采样器接管", "路径", root)
				pendingRoots = append(pendingRoots, root)
			}
		}
		pathChan := make(chan *OffsetStringChan, 10000)
		go func() {
			defer safeRecover("热启动恢复监听")
			for pathOffset, id := range PathMap {
				node := Nodes[id]
				if node.IsDir() {
					path := GetPathUint64(pathOffset)
					// 跳过未挂载 root 下的目录，挂载恢复后由 watchMounts 统一处理
					if underPendingRoot(path, pendingRoots) {
						continue
					}
					pathChan <- &OffsetStringChan{
						offset: pathOffset,
						path:   path,
					}
				}
			}
			close(pathChan)
			logger.Info("热启动：完成")
		}()
		func() {
			mu.RLock()
			defer mu.RUnlock()
			for path := range pathChan {
				f.addWatch(fd, path.path, path.offset)
			}
		}()
	} else {
		logger.Info("冷启动：正在遍历磁盘初始化...")
		// 冷启动扫描是"读盘"不是"变更"：关掉脏追踪（否则百万节点全标脏），
		// 扫描结束后直接写一份全量基线
		dirtyEnabled.Store(false)
		// 只扫描已挂载的根目录；未挂载的交给 watchMounts（挂载后按 roots.dev 决定补 watch 还是重扫）
		readyRoots := make([]string, 0, len(roots))
		for _, root := range roots {
			if isMountReady(root) {
				readyRoots = append(readyRoots, root)
			} else {
				logger.Warnw("根目录未挂载，本次跳过扫描，等挂载后由采样器接管", "路径", root)
			}
		}
		scanChan := make(chan *ScanResult, 10000)

		go f.ParallelBFSScan(readyRoots, scanChan)
		f.setupWatches(fd, scanChan)
		dirtyEnabled.Store(true)
		go coldStartPersist(storagePath)
	}

	// 后台监控所有根目录的挂载状态，挂载恢复时自动重新扫描监听
	go f.watchMounts(roots)

	go f.runEventLoop(fd)
	go f.StartPersistenceTask(context.Background(), storagePath)

	// 到这里 Nodes 已是完整状态（热启动加载完 / 冷启动扫描完），
	// 打开脏追踪：之后的变更才会进增量快照。
	dirtyEnabled.Store(true)

	// 后台重建 N-gram 搜索索引；建好之前 /search 返回 503，
	// /changed、/list、/digest 不受影响。
	buildNgramIndexAsync()
}

// scanRoot 扫描单个根目录，将结果发送到 scanChan。
// 注意：不关闭 scanChan，由调用方决定关闭时机。
func (f *FileSystemIndex) scanRoot(root string, scanChan chan<- *ScanResult) {
	// 1. 内部任务队列：存放待扫描的目录路径
	taskQueue := make(chan string, 100000)
	var wg sync.WaitGroup

	// 2. 启动 Worker 池（消费 taskQueue，生产结果到 scanChan）
	const numWorkers = 4 // 根据磁盘性能调整，SSD 建议 8-16
	for i := 0; i < numWorkers; i++ {
		go func() {
			defer safeRecover("scanRoot worker")
			for path := range taskQueue {
				func() {
					defer wg.Done() // defer 保证 doProcess panic 恢复后计数仍减少，避免 wg.Wait 永久阻塞
					f.doProcess(path, taskQueue, scanChan, &wg)
				}()
			}
		}()
	}
	// 3. 注入根目录
	info, err := os.Stat(root)
	if err != nil {
		logger.Errorw("根目录不可达", zap.Error(err), "路径", root)
		wg.Wait()
		close(taskQueue)
		return
	}

	// 根目录直接作为结果发送
	scanChan <- &ScanResult{
		Path:       root,
		Name:       info.Name(),
		ParentPath: filepath.Dir(root),
		IsDir:      true,
		ModTime:    info.ModTime(),
	}

	// 增加计数并存入待处理队列
	wg.Add(1)
	taskQueue <- root

	// 4. 阻塞直到所有任务（包含后续发现的子目录）完成
	wg.Wait()
	close(taskQueue)
}

// ParallelBFSScan 执行广度优先扫描
func (f *FileSystemIndex) ParallelBFSScan(roots []string, scanChan chan<- *ScanResult) {
	logger.Info("广度优先扫描开始...", roots)

	for _, root := range roots {
		f.scanRoot(root, scanChan)
	}
	close(scanChan)
	logger.Info("所有目录扫描及任务分发完成")
}

// doProcess 处理单个目录的扫描逻辑
func (f *FileSystemIndex) doProcess(path string, taskQueue chan string, scanChan chan<- *ScanResult, wg *sync.WaitGroup) {
	//logger.Info("广度优先扫描：发现目录", path)
	// 使用 ReadDir 减少一次 os.Stat 调用
	entries, err := os.ReadDir(path)
	if err != nil {
		zap.L().Error("读取目录失败", zap.Error(err), zap.String("路径", path))
		return
	}

	for _, entry := range entries {
		fullPath := filepath.Join(path, entry.Name())
		if entry.IsDir() {
			info, _ := entry.Info()
			// 发送目录数据到结果通道
			scanChan <- &ScanResult{
				Path:       fullPath,
				Name:       entry.Name(),
				ParentPath: path,
				IsDir:      true,
				ModTime:    info.ModTime(),
			}

			// 发现新子目录，增加全局计数
			wg.Add(1)

			// 【死锁防御】：如果任务队列满了，不能让当前 Worker 阻塞
			select {
			case taskQueue <- fullPath:
				// 成功放入队列
			default:
				// 队列满时，开启临时协程投递，确保当前 Worker 能继续消费 taskQueue
				go func(p string) { taskQueue <- p }(fullPath)
			}
		} else {
			if f.ignoreSuffix(entry.Name()) {
				continue
			}
			// 文件直接发送结果
			scanChan <- &ScanResult{
				Path:  fullPath,
				IsDir: false,
			}
		}
	}
}

// setupWatches 并行处理索引入库与 Inotify 监听
func (f *FileSystemIndex) setupWatches(fd int, scanChan <-chan *ScanResult) {
	var watchWg sync.WaitGroup
	const workers = 4

	for i := 0; i < workers; i++ {
		watchWg.Add(1)
		go func() {
			defer watchWg.Done()
			defer safeRecover("setupWatches worker")
			for result := range scanChan {
				if result.IsDir {
					// 1. 更新数据库/内存索引
					f.UpsertDir(result.Path, result.Name, result.ParentPath, result.ModTime)

				} else {
					//logger.Info("索引文件", result.Path)
					f.Upsert(result.Path)
				}
			}
		}()
	}

	watchWg.Wait()

	// 扫描阶段 4 个 worker 并发消费结果，子项可能先于父目录入库。
	// 那种情况下 Upsert 里查不到 parentID，子节点会被挂到 0 号父级上，永远不出现在
	// 列表/指纹里（索引看着有，查询看不到）。扫描收尾统一按路径重建一次父子关系。
	if fixed := repairParentLinks(); fixed > 0 {
		logger.Warnw("扫描收尾修复了父子关系", "修正节点数", fixed)
	}
	logger.Info("所有索引及监听建立完成")
}

// repairParentLinks 按路径重建 TreeMap / ChildTreeMap / FileNode.ParentID。
// 这是幂等的：父子关系本来就对时，它只是重算一遍。
// 调用方必须不持有 mu（函数内部会加写锁）。
func repairParentLinks() int {
	mu.Lock()
	defer mu.Unlock()
	return repairParentLinksLocked()
}

// repairParentLinksLocked 是 repairParentLinks 的持锁版本
func repairParentLinksLocked() int {
	newTree := make(map[uint64]map[uint64]struct{}, len(TreeMap))
	newChild := make(map[uint64]uint64, len(ChildTreeMap))
	fixed := 0

	for id, node := range Nodes {
		if node.Invalid || node.PathLen == 0 {
			continue
		}
		path := Store.Get(node.PathOff, node.PathLen)
		pKey, _ := GetPathOff(filepath.Dir(path))
		parentID := PathMap[pKey]
		if parentID == id {
			// 防御：自己不能是自己的父级
			parentID = 0
		}
		if node.ParentID != parentID {
			node.ParentID = parentID
			SetNode(&node)
			fixed++
		}
		if newTree[parentID] == nil {
			newTree[parentID] = make(map[uint64]struct{}, 8)
		}
		newTree[parentID][id] = struct{}{}
		newChild[id] = parentID
	}

	TreeMap = newTree
	ChildTreeMap = newChild
	return fixed
}

type ScanResult struct {
	Path       string
	Name       string
	ParentPath string
	IsDir      bool
	ModTime    time.Time
}

//func (f *FileSystemIndex) setupWatches(fd int, paths <-chan string) {
//	for i := 0; i < 4; i++ { // 32个并发协程建立监听
//		go func() {
//			for path := range paths {
//				wd, err := unix.InotifyAddWatch(fd, path, watchMask)
//				if err == nil {
//					PutWd(path, wd)
//				} else {
//					logger.Error("监听目录失败", path, err)
//				}
//			}
//		}()
//	}
//	logger.Info("所有目录已添加监听")
//}

// 3. Searcher 核心逻辑：Upsert 与级联删除
func (f *FileSystemIndex) Upsert(path string) {
	info, err := os.Stat(path)
	if err != nil {
		// 事件与 stat 之间存在竞态：IN_ATTRIB/CREATE 抵达时文件可能已被删除，
		// 这种情况交给随后的 IN_DELETE 处理，不必当错误报。
		if !os.IsNotExist(err) {
			logger.Errorw("索引文件失败", zap.Error(err), "路径", path)
		}
		return
	}

	mu.Lock()
	defer mu.Unlock()

	offset, _ := GetPathOff(path)
	// 如果已存在，仅更新元数据（如 Size, ModTime）
	if offset != 0 {
		if id, exists := PathMap[offset]; exists {
			node := Nodes[id]
			// 【核心优化 1】：比对元数据
			// 大小和 mtime 都没变才是无效触发（如仅打开查看、chmod）
			// 必须比到纳秒：同一个文件在同一秒内被改写两次且大小不变时，
			// 秒级 mtime 完全一样，只比秒会把第二次改写当成无效触发丢掉
			mt := info.ModTime()
			if node.Size == info.Size() && node.ModTime == mt.Unix() && node.ModTimeNs == mt.UnixNano() {
				return
			}
			oldSize := node.Size
			node.Size = info.Size()

			node.ModTime = mt.Unix()
			node.ModTimeNs = mt.UnixNano()

			f.UpsertParentSize(id, node.Size-oldSize)
			SetNode(&node)
			WriteWAL(OpUpdate, &node, path)
			searchCache.InvalidateByID(id)
			return
		}
	}

	// 新增节点
	id := SetRealID(atomic.AddUint64(&lastID, 1), info.IsDir())
	parentPath := filepath.Dir(path)
	pOffset, _ := GetPathOff(parentPath)

	// 通过 PathMap 查找父节点 ID
	parentID := PathMap[pOffset]

	// 1. 将字符串存入字节块
	pOff, pLen, offset, ppHash := Store.PutPath(path)
	// 从完整路径中计算文件名的偏移量，避免重复存储
	nameStr := info.Name()
	dirLen := len(path) - len(nameStr)
	nOff := pOff + uint64(dirLen)

	nLen := len(nameStr)
	// 验证文件名长度不会溢出 uint16
	if nLen > 65535 {
		logger.Errorf("文件名过长: %s, 长度: %d", nameStr, nLen)
		return
	}
	node := &FileNode{
		ID: id, ParentID: parentID,
		Size: info.Size(), ModTime: info.ModTime().Unix(), ModTimeNs: info.ModTime().UnixNano(),
		NameOff: nOff,
		NameLen: uint16(nLen),
		PathOff: pOff,
		PathLen: pLen,
	}
	SetNode(node)

	PathMap[offset] = id
	PathHashIdMap[ppHash] = offset

	// 1. 获取或创建 Parent 的子节点集合
	if TreeMap[parentID] == nil {
		TreeMap[parentID] = make(map[uint64]struct{})
	}

	// 2. 直接插入，Map 内部会自动处理，不需要赋值写回
	TreeMap[parentID][id] = struct{}{}

	ChildTreeMap[id] = parentID

	f.UpsertParentSize(id, info.Size())
	//SizeSort = true
	//NameSort = true
	// 批量加载阶段（冷启动扫描）跳过逐条建索引，末尾统一后台重建
	if dirtyEnabled.Load() {
		indexManager.AddToIndex(info.Name(), id)
	}
	WriteWAL(OpUpsert, node, path)
	invalidated := searchCache.InvalidateByNewFile(info.Name())
	if invalidated {
		logger.Infof("新增文件 '%s' 触发了 %d 个缓存失效", info.Name(), 1)
	}
}
func (f *FileSystemIndex) UpsertParentSize(childId uint64, size int64) {
	// 更新父节点的 Size
	for true {
		if parentID, ok := ChildTreeMap[childId]; ok {
			if childId == 0 {
				return
			}
			parentNode := Nodes[parentID]
			parentNode.Size += size
			SetNode(&parentNode)
			childId = parentID
		} else {
			return
		}
	}
}

func (f *FileSystemIndex) UpsertDir(path string, name string, parentPath string, mt time.Time) {
	// 目录 mtime 一律以磁盘为准：事件路径传进来的是 time.Now()（"发现时刻"），
	// 扫描路径传的是真实 mtime，两者混用会让同一个目录在不同启动轮次拿到不同时间，
	// 目录指纹因此每轮都变。stat 一次换确定性，成本只是一次系统调用。
	if info, err := os.Stat(path); err == nil {
		mt = info.ModTime()
	}

	mu.Lock()
	defer mu.Unlock()

	offset, _ := GetPathOff(path)
	// 如果已存在，仅更新元数据（如 Size, ModTime）
	if offset != 0 {
		if id, exists := PathMap[offset]; exists {
			node := Nodes[id]
			if node.ModTime == mt.Unix() && node.ModTimeNs == mt.UnixNano() {
				// 元数据没变，只需确保监听在位
				f.addWatch(f.fd, path, offset)
				return
			}
			node.ModTime = mt.Unix()
			node.ModTimeNs = mt.UnixNano()
			SetNode(&node)
			WriteWAL(OpUpdate, &node, path)
			searchCache.InvalidateByID(id)
		}
		// 2. 添加系统监听
		f.addWatch(f.fd, path, offset)
		return
	}

	// 新增节点
	id := SetRealID(atomic.AddUint64(&lastID, 1), true)

	// 通过 PathMap 查找父节点 ID
	parentOffset, _ := GetPathOff(parentPath)
	parentID := PathMap[parentOffset]

	// 1. 将字符串存入字节块
	pOff, pLen, offset, pHash := Store.PutPath(path)
	// 从完整路径中计算目录名的偏移量，避免重复存储
	dirLen := len(path) - len(name)
	nOff := pOff + uint64(dirLen)

	nLen := len(name)
	// 验证文件名长度不会溢出 uint16
	if nLen > 65535 {
		logger.Errorf("目录名过长: %s, 长度: %d", name, nLen)
		return
	}
	node := &FileNode{
		ID: id, ParentID: parentID, Size: 0, ModTime: mt.Unix(), ModTimeNs: mt.UnixNano(),
		NameOff: nOff,
		NameLen: uint16(nLen),
		PathOff: pOff,
		PathLen: pLen,
	}
	SetNode(node)

	offset = GetUint64(pOff, pLen)
	PathMap[offset] = id
	PathHashIdMap[pHash] = offset

	// 1. 获取或创建 Parent 的子节点集合
	if TreeMap[parentID] == nil {
		TreeMap[parentID] = make(map[uint64]struct{})
	}

	// 2. 直接插入，Map 内部会自动处理，不需要赋值写回
	TreeMap[parentID][id] = struct{}{}
	ChildTreeMap[id] = parentID

	f.addWatch(f.fd, path, offset)
	// 如果是新目录，启动异步扫描，补充已有内容
	go f.scanDirectory(path)
	if dirtyEnabled.Load() {
		indexManager.AddToIndex(name, id)
	}
	WriteWAL(OpUpsert, node, path)
	invalidated := searchCache.InvalidateByNewFile(name)
	if invalidated {
		logger.Infof("新增文件 '%s' 触发了 %d 个缓存失效", name, 1)
	}
}

func (f *FileSystemIndex) scanDirectory(path string) {
	entries, err := os.ReadDir(path)
	if err != nil {
		logger.Errorw("扫描目录失败", zap.Error(err), "路径", path)
		return
	}
	for _, entry := range entries {
		// 跳过应忽略的文件（基于后缀）
		if !entry.IsDir() && f.ignoreSuffix(entry.Name()) {
			continue
		}
		fullPath := filepath.Join(path, entry.Name())
		if entry.IsDir() {
			// 注意：UpsertDir 内部会加锁，且如果是新目录会再次触发扫描，实现递归
			f.UpsertDir(fullPath, entry.Name(), path, time.Now())
		} else {
			f.Upsert(fullPath)
		}
	}
}

func (f *FileSystemIndex) Remove(path string, isDir bool) {
	f.removeWithReason(path, isDir, deleteReasonDeleted)
}

// RemoveMovedOut 处理「移出监控区」：索引里确实要删，但对业务方来说这不是删除。
func (f *FileSystemIndex) RemoveMovedOut(path string, isDir bool) {
	f.removeWithReason(path, isDir, deleteReasonMoved)
}

// RemoveReconciled 处理「溢出对账时发现磁盘上已经不存在」的节点。
func (f *FileSystemIndex) RemoveReconciled(path string, isDir bool) {
	f.removeWithReason(path, isDir, deleteReasonRecon)
}

func (f *FileSystemIndex) removeWithReason(path string, isDir bool, reason string) {
	f.remove(path, isDir, true, reason)
}

// removeSilent 删节点但不写删除历史：换盘清空、对账清理都属于维护动作，
// 不是用户删文件，记进去只会污染 /filess/history。
func (f *FileSystemIndex) removeSilent(path string, isDir bool) {
	f.remove(path, isDir, false, deleteReasonRecon)
}

func (f *FileSystemIndex) remove(path string, isDir bool, record bool, reason string) {
	mu.Lock()
	defer mu.Unlock()

	pathOffset, hash := GetPathOff(path)
	id, ok := PathMap[pathOffset]
	if !ok {
		return
	}

	// 删除历史只记「最外层」这一条：目录递归删时 walkDelete 会在每个子节点上
	// 跑一遍，若在那里记录，rm -rf 十万个文件就是十万条。
	if record && !replaying.Load() && historyOn.Load() {
		name := filepath.Base(path)
		size, modTime, modTimeNs := int64(0), int64(0), int64(0)
		isDirNode := isDir
		if node, exists := Nodes[id]; exists {
			name = Store.Get(node.NameOff, node.NameLen)
			size, modTime, modTimeNs = node.Size, node.ModTime, node.ModTimeNs
			isDirNode = node.IsDir()
		}
		if isDirNode {
			// 子项先被删会把这个目录的 Size 扣到 0，补回删除前的子树大小
			size += takeDirShrink(id)
		}
		recordDelete(historyRow{
			Path:      path,
			Name:      name,
			Parent:    filepath.Dir(path),
			IsDir:     isDirNode,
			Size:      size,
			ModTime:   modTime,
			ModTimeNs: modTimeNs,
			DeletedAt: time.Now().Unix(),
			Reason:    reason,
		})
	}

	var walkDelete func(uint64)
	walkDelete = func(currID uint64) {
		// 先获取节点信息，后面会用到
		node, nodeExists := Nodes[currID]
		if !nodeExists {
			// 节点不存在，直接清理集合
			delete(TreeMap, currID)
			delete(ChildTreeMap, currID)
			return
		}

		// 1. 递归清理所有子节点
		for childID := range TreeMap[currID] {
			walkDelete(childID)
		}

		// 2. 获取路径并清理索引
		curPath := Store.Get(node.PathOff, node.PathLen)
		pathOff, hash := GetPathOff(curPath)

		// 3. 清理搜索索引 (N-gram)
		indexManager.RemoveFromIndex(Store.Get(node.NameOff, node.NameLen), currID)
		if !replaying.Load() {
			WriteWAL(OpDelete, &node, curPath)
		}

		delete(PathMap, pathOff)
		delete(PathHashIdMap, hash)

		// 3. 清理 WdMap 和 PathToWd
		DeleteWd(pathOffset)

		// 4. 更新父节点的 Size（在删除 ChildTreeMap 之前调用）
		//f.UpsertParentSize(currID, -node.Size)

		// 5. 删除父子关系
		delete(ChildTreeMap, currID)
		delete(TreeMap, currID)

		// 6. 最后删除节点本身
		DeleteNodeFromMap(currID)
		searchCache.InvalidateByID(currID)
	}

	if isDir {
		// 获取要删除的目录节点
		node := Nodes[id]
		// 【核心修复】只在最外层更新一次父节点的 Size
		noteDirShrink(node.ParentID, node.Size)
		f.UpsertParentSize(id, -node.Size)
		// 递归删除所有子节点（不更新父节点 Size）
		walkDelete(id)
	} else {
		// 单个文件删除：O(1) 移除父子关系
		if node, exists := Nodes[id]; exists {
			// 从父节点的子节点集合中移除
			if children, ok := TreeMap[node.ParentID]; ok {
				delete(children, id) // O(1) 操作

				// 更新父节点的 Size
				noteDirShrink(node.ParentID, node.Size)
				f.UpsertParentSize(id, -node.Size)
			}

			// 清理搜索索引
			indexManager.RemoveFromIndex(Store.Get(node.NameOff, node.NameLen), id)
			if !replaying.Load() {
				WriteWAL(OpDelete, &node, path)
			}

			// 清理 PathMap 和 Nodes
			delete(PathMap, pathOffset)
			delete(PathHashIdMap, hash)

			DeleteNodeFromMap(id)

			// 清理反向索引
			delete(ChildTreeMap, id)

			// 确保清理空的子节点集合（理论上文件不应该有子节点）
			delete(TreeMap, id)
			searchCache.InvalidateByID(id)
		}
	}
}

// recovering 保证同一时刻只有一次全量对账在跑，避免溢出风暴时重复重扫
var recovering atomic.Bool

// recoverIndexAfterOverflow 在事件队列溢出后做一次全量对账：
//  1. 重扫所有根目录，补上丢失的新增/修改事件；
//  2. 清理索引里磁盘上已不存在的节点，补上丢失的删除事件。
//
// 这是慢路径（O(全部条目)，含一次全量 stat），只在溢出时触发，异步执行，
// 期间事件循环照常工作。
func (f *FileSystemIndex) recoverIndexAfterOverflow(reason string) {
	if !recovering.CompareAndSwap(false, true) {
		logger.Warnw("已有对账任务在执行，跳过本次", "原因", reason)
		return
	}
	go func() {
		defer recovering.Store(false)
		defer safeRecover("recoverIndexAfterOverflow")
		start := time.Now()
		roots := selfConfig.Roots
		logger.Errorw("索引可能与磁盘漂移，开始全量对账", "原因", reason, "根目录", roots)

		scanned := 0
		for _, root := range roots {
			scanned += f.rescanRootForRecover(root)
		}
		pruned := f.pruneMissingNodes(roots)
		logger.Infow("全量对账完成", "重扫条目", scanned, "清理幽灵", pruned, "耗时", time.Since(start))
	}()
}

// rescanRootForRecover 遍历单个根目录，把磁盘现状写回索引（是否真的变更由 Upsert 内部比对决定）
func (f *FileSystemIndex) rescanRootForRecover(root string) int {
	count := 0
	err := filepath.WalkDir(root, func(path string, d fs.DirEntry, err error) error {
		if err != nil {
			return nil // 权限不足、瞬时消失等：跳过该项，不中断整体对账
		}
		if Cancel.Load() {
			return fs.SkipAll
		}
		name := d.Name()
		if d.IsDir() {
			info, ierr := d.Info()
			if ierr != nil {
				return nil
			}
			f.UpsertDir(path, name, filepath.Dir(path), info.ModTime())
		} else {
			if f.ignoreSuffix(name) {
				return nil
			}
			f.Upsert(path)
		}
		count++
		return nil
	})
	if err != nil {
		logger.Errorw("对账重扫失败", zap.Error(err), "路径", root)
	}
	return count
}

// pruneMissingNodes 清理索引里磁盘上已不存在的节点（溢出时丢掉的删除事件）
func (f *FileSystemIndex) pruneMissingNodes(roots []string) int {
	type pathPair struct {
		path  string
		isDir bool
	}
	var list []pathPair
	mu.RLock()
	for pathOff, id := range PathMap {
		path := GetPathUint64(pathOff)
		if path == "" || !underPendingRoot(path, roots) {
			continue
		}
		node := Nodes[id]
		list = append(list, pathPair{path: path, isDir: node.IsDir()})
	}
	mu.RUnlock()

	pruned := 0
	for _, p := range list {
		if Cancel.Load() {
			break
		}
		if _, err := os.Stat(p.path); err != nil && os.IsNotExist(err) {
			f.RemoveReconciled(p.path, p.isDir)
			pruned++
		}
	}
	return pruned
}

func (f *FileSystemIndex) ignoreSuffix(name string) bool {
	//判断字符串结尾是否以 .swp结尾
	for _, suffix := range selfConfig.ExcludeSuffix {
		if strings.HasSuffix(name, suffix) {
			return true
		}
	}
	return false
}

func getEventNames(mask uint32) string {
	var events []string
	if mask&unix.IN_ACCESS != 0 {
		events = append(events, "ACCESS")
	}
	if mask&unix.IN_MODIFY != 0 {
		events = append(events, "MODIFY")
	}
	if mask&unix.IN_ATTRIB != 0 {
		events = append(events, "ATTRIB")
	}
	if mask&unix.IN_CLOSE_WRITE != 0 {
		events = append(events, "CLOSE_WRITE")
	}
	if mask&unix.IN_CLOSE_NOWRITE != 0 {
		events = append(events, "CLOSE_NOWRITE")
	}
	if mask&unix.IN_OPEN != 0 {
		events = append(events, "OPEN")
	}
	if mask&unix.IN_MOVED_FROM != 0 {
		events = append(events, "MOVED_FROM")
	}
	if mask&unix.IN_MOVED_TO != 0 {
		events = append(events, "MOVED_TO")
	}
	if mask&unix.IN_CREATE != 0 {
		events = append(events, "CREATE")
	}
	if mask&unix.IN_DELETE != 0 {
		events = append(events, "DELETE")
	}
	if mask&unix.IN_DELETE_SELF != 0 {
		events = append(events, "DELETE_SELF")
	}
	if mask&unix.IN_MOVE_SELF != 0 {
		events = append(events, "MOVE_SELF")
	}
	if mask&unix.IN_ISDIR != 0 {
		events = append(events, "ISDIR")
	}

	if len(events) == 0 {
		return "UNKNOWN"
	}
	return strings.Join(events, "|")
}

// 4. Watcher 核心：Inotify 事件循环
func (f *FileSystemIndex) runEventLoop(fd int) {
	buf := make([]byte, 4096)
	for {
		if Cancel.Load() {
			break
		}
		n, err := unix.Read(fd, buf)
		if err != nil {
			// 信号中断：正常重试
			if errors.Is(err, unix.EINTR) {
				continue
			}
			// 非阻塞模式下暂无事件
			if errors.Is(err, unix.EAGAIN) {
				time.Sleep(10 * time.Millisecond)
				continue
			}
			// 其余错误（EBADF/EINVAL 等）原代码直接把 n 当长度用，
			// n == -1 会变成 uint32 的 42 亿次空转刷日志，这里必须退出/退避
			logger.Errorw("读取 inotify 事件失败", zap.Error(err), "fd", fd)
			if errors.Is(err, unix.EBADF) {
				logger.Error("inotify 句柄已失效，事件循环退出（索引将不再跟随磁盘变化，需重启）")
				break
			}
			time.Sleep(200 * time.Millisecond)
			continue
		}
		if n <= 0 {
			time.Sleep(time.Millisecond)
			continue
		}
		var offset uint32
		for offset < uint32(n) {
			// 单个事件处理包 recover，防止任一事件 panic 导致整个服务退出
			var eventLen uint32
			func() {
				defer safeRecover("runEventLoop 事件处理")
				event := (*unix.InotifyEvent)(unsafe.Pointer(&buf[offset]))
				// 先计算事件长度并交给外层递增，panic/return 时也不会死循环
				eventLen = uint32(unix.SizeofInotifyEvent) + event.Len
				// 逻辑分支处理
				mask := event.Mask

				if mask == 0 {
					logger.Warn("警告：接收到无效的 inotify 事件")
					return
				}

				// 队列溢出：内核丢弃了事件，此后的索引必然与磁盘漂移。
				// 溢出事件的 wd 是 -1、没有文件名，必须在解析路径前拦下。
				if mask&unix.IN_Q_OVERFLOW != 0 {
					logger.Errorw("inotify 事件队列溢出，部分事件已丢失，开始全量对账")
					f.recoverIndexAfterOverflow("IN_Q_OVERFLOW")
					return
				}
				// 文件系统被卸载 / watch 被内核摘掉：该 wd 上的一切从此失效。
				// IN_UNMOUNT 一定属于卸载，直接记 root 不可用并把旧 wd 映射清掉；
				// IN_IGNORED 也可能只是"被监听的目录被删了"，只有盘真的不在时才当卸载处理。
				if mask&(unix.IN_UNMOUNT|unix.IN_IGNORED) != 0 {
					wd := int(event.Wd)
					if pathOffset := GetWdPath(wd); pathOffset != 0 {
						path := GetPathUint64(pathOffset)
						if root := rootOf(path, selfConfig.Roots); root != "" {
							if mask&unix.IN_UNMOUNT != 0 {
								// 收到 IN_UNMOUNT 就说明盘确实被卸过。这里不看 isMountReady：
								// umount && mount 若在几十毫秒内跑完，处理事件时盘已经回来了，
								// 用当前状态判断会得出"一切正常"，watch 却已经没了。
								markRootNotReady(root, "IN_UNMOUNT")
							} else if !isMountReady(root) {
								// IN_IGNORED 也可能只是"被监听的目录被删了"，只有盘真不在时才当卸载
								markRootNotReady(root, "IN_IGNORED")
							}
						}
						if mask&unix.IN_UNMOUNT != 0 {
							// 内核已把这个 wd 作废，留着会让 recoverWatches 误判"已监听"
							DeleteWd(pathOffset)
							return
						}
					}
					if mask&unix.IN_UNMOUNT != 0 {
						return
					}
				}

				name := unix.ByteSliceToString(buf[offset+unix.SizeofInotifyEvent : offset+unix.SizeofInotifyEvent+event.Len])

				if name == "" || name == "." || name == ".." {
					return
				}
				isDir := (mask & unix.IN_ISDIR) != 0

				if !isDir && f.ignoreSuffix(name) {
					return
				}
				// 解析事件名称
				eventDesc := getEventNames(mask)

				parentOffset := GetWdPath(int(event.Wd))
				dirPath := GetPathUint64(parentOffset)
				fullPath := filepath.Join(dirPath, name)

				if mask&(unix.IN_MOVED_FROM|unix.IN_MOVED_TO) != 0 {
					zap.L().Info("处理移动事件", zap.Uint32("mask", event.Mask), zap.String("事件", eventDesc), zap.String("路径", fullPath))
					f.handleMoveEvent(event, fullPath, fd, name, isDir, dirPath)
				} else if mask&(unix.IN_DELETE_SELF) != 0 {
					zap.L().Info("处理删除事件 1", zap.Uint32("mask", event.Mask), zap.String("事件", eventDesc), zap.String("路径", fullPath))
					f.Remove(dirPath, isDir)
				} else if mask&unix.IN_DELETE != 0 {
					zap.L().Info("处理删除事件 2", zap.Uint32("mask", event.Mask), zap.String("事件", eventDesc), zap.String("路径", fullPath))
					f.Remove(fullPath, isDir)
				} else {
					if isDir {
						zap.L().Info("创建或更新目录", zap.String("事件", eventDesc), zap.String("路径", fullPath))
						f.UpsertDir(fullPath, name, dirPath, time.Now())
					} else {
						zap.L().Info("创建或更新文件", zap.String("事件", eventDesc), zap.String("路径", fullPath))
						f.Upsert(fullPath)
					}
				}
			}()
			if eventLen == 0 {
				break // 防御：事件长度异常时跳出，避免死循环
			}
			offset += eventLen
		}
	}
}

func (f *FileSystemIndex) addWatch(fd int, path string, offset uint64) {
	if _, ok := PathToWd[offset]; ok {
		return
	}
	wd, err := unix.InotifyAddWatch(fd, path, watchMask)
	if err == nil {
		//logger.Info("监听目录成功 ", fullPath, " wd ", wd)
		PutWd(offset, wd)
	} else {
		zap.L().Error("监听目录失败", zap.Error(err), zap.String("路径", path))
	}
}

// 监听 移动事件
// 引入一个临时的 pendingMoves 缓存，用来暂存等待匹配的移动事件。
func (f *FileSystemIndex) handleMoveEvent(event *unix.InotifyEvent, fullPath string, fd int, fileName string, isDir bool, pPath string) {
	f.muMove.Lock()
	defer f.muMove.Unlock()

	// 1. 处理移出 (FROM)
	if (event.Mask & unix.IN_MOVED_FROM) != 0 {
		if isDir {
			zap.L().Info("目录移出", zap.String("路径", fullPath))
		} else {
			zap.L().Info("文件移出", zap.String("路径", fullPath))
		}
		f.pendingMoves[event.Cookie] = &MoveEvent{
			OldPath:  fullPath,
			OldName:  fileName,
			OldPPath: pPath,
			Expiry:   time.Now().Add(100 * time.Millisecond), // 100ms 内等待匹配
		}
		// 启动一个清理协程，如果 100ms 没匹配上，说明是移出到监控区域外，执行删除
		go func(cookie uint32, path string) {
			time.Sleep(110 * time.Millisecond)
			f.muMove.Lock()
			if _, exists := f.pendingMoves[cookie]; exists {
				delete(f.pendingMoves, cookie)
				f.muMove.Unlock()
				f.RemoveMovedOut(path, isDir) // 移出监控区
			} else {
				f.muMove.Unlock()
			}
		}(event.Cookie, fullPath)
		return
	}

	// 2. 处理移入 (TO)
	if (event.Mask & unix.IN_MOVED_TO) != 0 {
		if move, exists := f.pendingMoves[event.Cookie]; exists {
			if isDir {
				zap.L().Info("目录重命名", zap.String("路径", fullPath))
			} else {
				zap.L().Info("文件重命名", zap.String("路径", fullPath))
			}
			// 【核心优化】匹配成功：执行重命名而不是删除再新建
			delete(f.pendingMoves, event.Cookie)
			info, err := os.Stat(fullPath)
			if err != nil {
				zap.L().Error("文件不存在", zap.Error(err), zap.String("路径", fullPath))
				return
			}
			f.RenameNode(move.OldPath, move.OldName, fullPath, fileName, fd, move.OldPPath, pPath, info.ModTime().Unix(), info.ModTime().UnixNano())
		} else {
			if isDir {
				zap.L().Info("目录移入", zap.String("路径", fullPath))
				//f.UpsertDir(fullPath, fileName, filepath.Dir(fullPath), time.Now())
				//f.addWatch(fd, fullPath)
				scanChan := make(chan *ScanResult, 10000)
				go f.ParallelBFSScan([]string{fullPath}, scanChan)
				f.setupWatches(fd, scanChan)

			} else {
				zap.L().Info("文件移入", zap.String("路径", fullPath))
				// 如果没匹配到 Cookie，说明是从外部移入，执行新增
				f.Upsert(fullPath)
			}

		}

	}
}

// addWatchLocked 内部版本：假设调用者已经持有 mu 锁
func (f *FileSystemIndex) addWatchLocked(fd int, fullPath string, pathOff uint64) {
	wd, _ := unix.InotifyAddWatch(fd, fullPath, watchMask)
	PutWd(pathOff, wd)
}

// O(1) 路径重命名 (RenameNode)
// 由于我们存储了全路径，重命名时只需修改对应的 Node。如果是目录，则需要级联修改其下所有子项的路径前缀。
func (f *FileSystemIndex) RenameNode(oldPath string, oldName string, newPath string, newName string, fd int, oldPPath string, newPPath string, mtSec int64, mtimeNs int64) {
	mu.Lock()
	defer mu.Unlock()
	oldPathOff, olfHash := GetPathOff(oldPath)
	id, ok := PathMap[oldPathOff]
	if !ok {
		return
	}

	indexManager.RemoveFromIndex(oldName, id)

	node := Nodes[id]
	// 获取父节点信息
	oldParentID := node.ParentID

	oldPathLen := len(oldPath)

	// 1. 将字符串存入字节块
	pOff, pLen, ppOff, ppHash := Store.PutPath(newPath)

	// 【修复】目标路径已存在节点时（覆盖重命名），先彻底清理旧节点，防止孤立节点累积导致重复记录
	if existingOff, existingHash := GetPathOff(newPath); existingOff != 0 {
		if existingID, exists := PathMap[existingOff]; exists && existingID != id {
			if existingNode, nodeExists := Nodes[existingID]; nodeExists {
				// 从旧父节点的子节点集合中移除
				if children, ok := TreeMap[existingNode.ParentID]; ok {
					delete(children, existingID)
				}
				// 更新父节点大小
				f.UpsertParentSize(existingID, -existingNode.Size)
				// 清理搜索索引 (N-gram)
				indexManager.RemoveFromIndex(Store.Get(existingNode.NameOff, existingNode.NameLen), existingID)
				WriteWAL(OpDelete, &existingNode, newPath)
				// 清理路径索引
				delete(PathMap, existingOff)
				delete(PathHashIdMap, existingHash)
				DeleteWd(existingOff)
				// 清理节点
				DeleteNodeFromMap(existingID)
				delete(ChildTreeMap, existingID)
				delete(TreeMap, existingID)
				searchCache.InvalidateByID(existingID)
			}
		}
	}
	WriteWALRename(id, mtSec, oldPath, newPath)

	// 从完整路径中计算文件名的偏移量，避免重复存储
	dirLen := len(newPath) - len(newName)
	nOff := pOff + uint64(dirLen)

	nLen := len(newName)
	// 验证文件名长度不会溢出 uint16
	if nLen > 65535 {
		logger.Errorf("文件名过长: %s, 长度: %d", newName, nLen)
		return
	}
	// 1. 处理节点本身数据
	delete(PathMap, oldPathOff)
	delete(PathHashIdMap, olfHash)

	node.NameOff = nOff
	node.NameLen = uint16(nLen)
	node.PathOff = pOff
	node.PathLen = pLen

	// 更新父节点的 Size
	f.UpsertParentSize(id, -node.Size) // 减去旧父节点的 size

	// 2. 更新父子关系
	// 从旧父节点的子节点集合中移除
	if oldParentChildren, exists := TreeMap[oldParentID]; exists {
		delete(oldParentChildren, id)
	}

	parentOff, _ := GetPathOff(newPPath)
	// 计算新父节点 ID
	newParentID, exists := PathMap[parentOff]
	if !exists {
		// 如果新父节点不存在，说明是跨根目录移动或父节点已被删除
		logger.Error("新父节点不存在", newPPath)
		return
	}
	// 更新为新父节点的引用
	node.ParentID = newParentID

	// 确保新父节点的子节点集合存在并添加
	if TreeMap[newParentID] == nil {
		TreeMap[newParentID] = make(map[uint64]struct{})
	}
	TreeMap[newParentID][id] = struct{}{}
	ChildTreeMap[id] = newParentID

	node.ModTime = mtSec
	// 重命名不改内容，mtime 原样保留（含纳秒）。此前这里按秒回推纳秒，
	// 会把纳秒抹成 0，导致 mv 过的文件退回秒级精度，digest 指纹在 mv 前后不一致。
	if mtimeNs == 0 {
		mtimeNs = mtSec * 1000000000
	}
	node.ModTimeNs = mtimeNs
	SetNode(&node)
	PathMap[ppOff] = id
	PathHashIdMap[ppHash] = ppOff

	// 2. 处理子项
	if node.IsDir() {
		// 3 同步更新自身的 wd 索引
		DeleteWd(oldPathOff)
		f.addWatchLocked(fd, newPath, ppOff)

		var renameChild func(uint64)
		renameChild = func(pid uint64) {
			for childID := range TreeMap[pid] {
				childNode := Nodes[childID]
				childOldPath := Store.Get(childNode.PathOff, childNode.PathLen)
				//childOldPathOffset := GetUint64(childNode.PathOff, childNode.PathLen)
				childOldPathOff, childOldPathHash := GetPathOff(childOldPath)

				// 安全且高效的路径拼接
				updatedPath := newPath + childOldPath[oldPathLen:]

				// 更新 PathMap 索引
				delete(PathMap, childOldPathOff)
				delete(PathHashIdMap, childOldPathHash)

				cPathOff, cPathlen, cpPathOff, cpPathHash := Store.PutPath(updatedPath)
				childNode.PathOff = cPathOff
				childNode.PathLen = cPathlen
				SetNode(&childNode)

				PathMap[cpPathOff] = childID
				PathHashIdMap[cpPathHash] = cpPathOff

				// 3. 【核心优化】如果是目录，直接通过 O(1) 反向索引更新 wd 信息
				if childNode.IsDir() {
					DeleteWd(childOldPathOff)
					f.addWatchLocked(fd, updatedPath, cpPathOff)

					renameChild(childID)
					searchCache.InvalidateByID(childID)
				}
			}
		}
		renameChild(id)
	}
	f.UpsertParentSize(id, node.Size) // 加到新父节点上
	//NameSort = true
	indexManager.AddToIndex(newName, id)
	searchCache.InvalidateByID(id)
}

func ApplyToMemory(n *FileNode, path string) {
	mu.Lock()
	defer mu.Unlock()

	// 1. 提取文件名 (Name)
	name := filepath.Base(path)

	// 2. 存入你的 StringStore (Store)，获取偏移量
	// 这样 Nodes 里的 NameOff 和 NameLen 就恢复了
	pOff, pLen, ppOff, pHash := Store.PutPath(path)
	// 计算文件名在已存储路径中的偏移位置
	dirLen := len(path) - len(name)
	nOff := pOff + uint64(dirLen)

	nLen := len(name)
	// 验证文件名长度不会溢出 uint16
	if nLen > 65535 {
		logger.Errorf("文件名过长: %s, 长度: %d", name, nLen)
		return
	}
	// 3. 更新 Node 字段
	n.NameOff = nOff
	n.NameLen = uint16(nLen)
	n.PathOff = pOff
	n.PathLen = pLen

	// 4. 填充 Nodes Map
	SetNode(n)

	// 5. 恢复路径反查 ID 的 Map
	PathMap[ppOff] = n.ID
	PathHashIdMap[pHash] = ppOff

	// 6. 恢复树形结构 (TreeMap)
	if TreeMap[n.ParentID] == nil {
		TreeMap[n.ParentID] = make(map[uint64]struct{})
	}
	TreeMap[n.ParentID][n.ID] = struct{}{}
	ChildTreeMap[n.ID] = n.ParentID

	// 7. 恢复搜索索引 (N-gram)
	// 批量加载阶段跳过，交给 buildNgramIndexAsync 后台统一重建
	if searchReady.Load() {
		indexManager.AddToIndex(name, n.ID)
	}

	// 8. 维护全局最大 ID，确保新产生的 ID 不冲突
	realID := n.GetRealID()
	if realID > atomic.LoadUint64(&lastID) {
		atomic.StoreUint64(&lastID, realID)
	}
}

func ApplyToMemoryUnLock(n *FileNode, path string) {
	// 1. 提取文件名 (Name)
	name := filepath.Base(path)

	// 2. 存入你的 StringStore (Store)，获取偏移量
	// 这样 Nodes 里的 NameOff 和 NameLen 就恢复了
	pOff, pLen, ppOff, pHash := Store.PutPath(path)
	// 计算文件名在已存储路径中的偏移位置
	dirLen := len(path) - len(name)
	nOff := pOff + uint64(dirLen)
	nLen := len(name)
	// 验证文件名长度不会溢出 uint16
	if nLen > 65535 {
		logger.Errorf("文件名过长: %s, 长度: %d", name, nLen)
		return
	}
	// 3. 更新 Node 字段
	n.NameOff = nOff
	n.NameLen = uint16(nLen)
	n.PathOff = pOff
	n.PathLen = pLen

	// 4. 填充 Nodes Map
	SetNode(n)

	// 5. 恢复路径反查 ID 的 Map
	PathMap[ppOff] = n.ID
	PathHashIdMap[pHash] = ppOff

	// 6. 恢复树形结构 (TreeMap)
	if TreeMap[n.ParentID] == nil {
		TreeMap[n.ParentID] = make(map[uint64]struct{})
	}
	TreeMap[n.ParentID][n.ID] = struct{}{}
	ChildTreeMap[n.ID] = n.ParentID

	// 7. 恢复搜索索引 (N-gram)
	// 批量加载阶段跳过，交给 buildNgramIndexAsync 后台统一重建
	if searchReady.Load() {
		indexManager.AddToIndex(name, n.ID)
	}

	// 8. 维护全局最大 ID，确保新产生的 ID 不冲突
	realID := n.GetRealID()
	if realID > atomic.LoadUint64(&lastID) {
		atomic.StoreUint64(&lastID, realID)
	}
}
