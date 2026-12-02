package main

import (
	"context"
	"os"
	"path/filepath"
	"runtime/debug"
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

// waitForMountAndScan 等待挂载点就绪后执行扫描（冷启动时未挂载的 root 使用）
func (f *FileSystemIndex) waitForMountAndScan(root string) {
	defer safeRecover("waitForMountAndScan")
	logger.Warnw("根目录未挂载，后台等待挂载...", "路径", root)
	for {
		if Cancel.Load() {
			return
		}
		if isMountReady(root) {
			logger.Infow("检测到挂载点就绪，开始扫描", "路径", root)
			f.scanAndWatchRoot(root)
			return
		}
		time.Sleep(10 * time.Second)
	}
}

// watchMounts 定期检查所有根目录的挂载状态。
// 挂载点从"未挂载"变为"已挂载"时触发该目录的扫描+监听。
func (f *FileSystemIndex) watchMounts(roots []string) {
	defer safeRecover("watchMounts")
	prev := make(map[string]bool, len(roots))
	for _, root := range roots {
		prev[root] = isMountReady(root)
	}

	ticker := time.NewTicker(30 * time.Second)
	defer ticker.Stop()

	for {
		if Cancel.Load() {
			return
		}
		select {
		case <-ticker.C:
			for _, root := range roots {
				ok := isMountReady(root)
				if ok && !prev[root] {
					logger.Infow("检测到挂载点恢复，重新扫描", "路径", root)
					go f.scanAndWatchRoot(root)
				} else if !ok && prev[root] {
					logger.Warnw("检测到挂载点消失", "路径", root)
				}
				prev[root] = ok
			}
		}
	}
}

func (f *FileSystemIndex) Close() {
	if f.fd != 0 {
		unix.Close(f.fd)
		f.fd = 0
	}
}

// 1 启动入口：根据 storageExists 判断加载模式
func (f *FileSystemIndex) Start(roots []string, storagePath string) {
	fd, _ := unix.InotifyInit()

	f.fd = fd
	// 1. 尝试从二进制文件加载
	err := LoadSnapshot(storagePath)
	if err != nil {
		logger.Errorw("加载失败", zap.Error(err))
	}
	ReplayWAL()

	//加载到数据
	if err == nil && len(Nodes) > 0 {
		logger.Info("热启动：正在从内存恢复监听...")
		// 收集未挂载的 root：跳过其监听恢复，等待挂载成功后重新扫描
		pendingRoots := make([]string, 0, len(roots))
		for _, root := range roots {
			if !isMountReady(root) {
				logger.Warnw("根目录未挂载，后台等待挂载", "路径", root)
				pendingRoots = append(pendingRoots, root)
				go f.waitForMountAndScan(root)
			}
		}
		pathChan := make(chan *OffsetStringChan, 10000)
		go func() {
			defer safeRecover("热启动恢复监听")
			for pathOffset, id := range PathMap {
				node := Nodes[id]
				if node.IsDir() {
					path := GetPathUint64(pathOffset)
					// 跳过未挂载 root 下的目录，挂载恢复后再由 waitForMountAndScan 扫描监听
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
		// 只扫描已挂载的根目录，未挂载的启动后台等待（挂载成功后自动扫描监听）
		readyRoots := make([]string, 0, len(roots))
		for _, root := range roots {
			if isMountReady(root) {
				readyRoots = append(readyRoots, root)
			} else {
				logger.Warnw("根目录未挂载，后台等待挂载", "路径", root)
				go f.waitForMountAndScan(root)
			}
		}
		scanChan := make(chan *ScanResult, 10000)

		go f.ParallelBFSScan(readyRoots, scanChan)
		f.setupWatches(fd, scanChan)
	}

	// 后台监控所有根目录的挂载状态，挂载恢复时自动重新扫描监听
	go f.watchMounts(roots)

	go f.runEventLoop(fd)
	go f.StartPersistenceTask(context.Background(), storagePath)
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
	logger.Info("所有索引及监听建立完成")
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
		logger.Errorw("索引文件失败", zap.Error(err), "路径", path)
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
			// 如果大小和修改时间都没变，说明是无效触发（如 Win10 仅打开查看）
			if node.Size == info.Size() && node.ModTime == info.ModTime().Unix() {
				return
			}
			oldSize := node.Size
			node.Size = info.Size()

			node.ModTime = info.ModTime().Unix()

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
		Size: info.Size(), ModTime: info.ModTime().Unix(),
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
	indexManager.AddToIndex(info.Name(), id)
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

func (f *FileSystemIndex) UpsertDir(path string, name string, parentPath string, time time.Time) {
	mu.Lock()
	defer mu.Unlock()

	offset, _ := GetPathOff(path)
	// 如果已存在，仅更新元数据（如 Size, ModTime）
	if offset != 0 {
		if id, exists := PathMap[offset]; exists {
			node := Nodes[id]
			node.ModTime = time.Unix()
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
		ID: id, ParentID: parentID, Size: 0, ModTime: time.Unix(),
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
	indexManager.AddToIndex(name, id)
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
	mu.Lock()
	defer mu.Unlock()

	pathOffset, hash := GetPathOff(path)
	id, ok := PathMap[pathOffset]
	if !ok {
		return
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
		WriteWAL(OpDelete, &node, curPath)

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
		delete(Nodes, currID)
		searchCache.InvalidateByID(currID)
	}

	if isDir {
		// 获取要删除的目录节点
		node := Nodes[id]
		// 【核心修复】只在最外层更新一次父节点的 Size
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
				f.UpsertParentSize(id, -node.Size)
			}

			// 清理搜索索引
			indexManager.RemoveFromIndex(Store.Get(node.NameOff, node.NameLen), id)
			WriteWAL(OpDelete, &node, path)

			// 清理 PathMap 和 Nodes
			delete(PathMap, pathOffset)
			delete(PathHashIdMap, hash)

			delete(Nodes, id)

			// 清理反向索引
			delete(ChildTreeMap, id)

			// 确保清理空的子节点集合（理论上文件不应该有子节点）
			delete(TreeMap, id)
			searchCache.InvalidateByID(id)
		}
	}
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
		n, _ := unix.Read(fd, buf)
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
				f.Remove(path, isDir) // 确定是删除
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
			f.RenameNode(move.OldPath, move.OldName, fullPath, fileName, fd, move.OldPPath, pPath, info.ModTime().Unix())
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
func (f *FileSystemIndex) RenameNode(oldPath string, oldName string, newPath string, newName string, fd int, oldPPath string, newPPath string, time int64) {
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
				delete(Nodes, existingID)
				delete(ChildTreeMap, existingID)
				delete(TreeMap, existingID)
				searchCache.InvalidateByID(existingID)
			}
		}
	}
	WriteWALRename(id, time, oldPath, newPath)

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

	node.ModTime = time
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
	indexManager.AddToIndex(name, n.ID)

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
	indexManager.AddToIndex(name, n.ID)

	// 8. 维护全局最大 ID，确保新产生的 ID 不冲突
	realID := n.GetRealID()
	if realID > atomic.LoadUint64(&lastID) {
		atomic.StoreUint64(&lastID, realID)
	}
}
