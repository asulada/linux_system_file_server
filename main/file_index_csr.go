package main

// 纯内存倒排索引的紧凑实现（内存优化计划 P2-1 / P2-2）。
//
// 为什么要换掉 roaring64：memory 后端每个 gram 一张 Bitmap，1M 节点时 430 万
// 个 gram 的"每 gram 固定开销"（map 槽 + Bitmap 结构体 + 容器头 + 稀疏数组）
// 吃掉 1GB 以上，实测倒排整体 1.38GB（HeapAlloc），而真正的倒排数据只有
// 5200 万条 id。这里改成：构建期用 map+切片累积，构建完"冻结"成一次性分配的
// 有序数组（CSR），运行期的新增/删除写进很小的 overlay，查询时叠加。
//
// 组成：
//   - 分片：仍是 256 片（与 roaring 版一致），每片自带 RWMutex；
//   - CSR：keys（FNV-64a hash，升序）+ offs（前缀和）+ vals（id，升序去重）；
//   - PFor：vals 按 64 个一块做"块内差值 + 最小位宽位打包"，块索引常驻。
// 默认开启打包；SFS_NGRAM_PFOR=0 关掉（换回 4 字节原样：多占内存、省 CPU）。

import (
	"math/bits"
	"sort"
	"sync"
	"sync/atomic"
)

// csrID 把节点 id 收敛到 uint32。CSR 用 4 字节存倒排 id（百万级节点绰绰有余，
// 4 字节也是位置编码的甜点）。真超过 2^32 时拒绝入索引，且只警告一次。
var csrOverflowOnce sync.Once

func csrID(id uint64) (uint32, bool) {
	// 目录节点的 id 带 IsDirMask(1<<63)，直接截断会丢掉"是目录"这件事（早期
	// 版本甚至当成越界跳过，1M 实测导致 2000 个目录名查不到）。所以把目录位
	// 搬到 uint32 的最高位：低 31 位放真实 id，bit31 = 是否目录。
	real := id &^ IsDirMask
	if real >= 1<<31 {
		csrOverflowOnce.Do(func() {
			logger.Warnw("倒排索引真实 id 超过 31 位，已跳过", "id", id)
		})
		return 0, false
	}
	v := uint32(real)
	if id&IsDirMask != 0 {
		v |= 1 << 31
	}
	return v, true
}

// csrExpand 是 csrID 的逆运算：把压缩过的 id 还原成节点 id（带回目录位）。
func csrExpand(v uint32) uint64 {
	id := uint64(v & (1<<31 - 1))
	if v&(1<<31) != 0 {
		id |= IsDirMask
	}
	return id
}

// gramCount 统计唯一 gram 总数（仅用于日志）。
func (ix *csrIndex) gramCount() int {
	n := 0
	for i := 0; i < ShardCount; i++ {
		s := ix.shards[i]
		s.mu.RLock()
		n += len(s.keys)
		s.mu.RUnlock()
	}
	return n
}

const (
	// csrBlockSize 是 PFor 的块大小：一块 64 个 id，块内差值共用一个位宽。
	// 块索引开销约 13B/块，块越大索引越省、但每次 seek 的解码量越大。
	csrBlockSize = 64

	// csrCompactionThreshold 是 overlay 条目数上限，超过就整库重建。
	// 重建走 buildNgramIndexAsync 同一条路径（后台进行，期间查询照常可用）。
	csrCompactionThreshold = 100000
)

// csrPostings 是冻结后某个 gram 的增量：新增与删除两个升序 id 列表。
type csrPostings struct {
	adds []uint32
	dels []uint32
}

// csrShard 一个分片。构建期只用 build；冻结后 build 置空，改用 CSR 数组。
type csrShard struct {
	id int // 分片号，日志/调试用

	mu     sync.RWMutex
	frozen bool

	keys []uint64 // 升序 hash
	offs []uint32 // len(keys)+1，前缀和

	vals []uint32 // 未打包时的 id（升序去重）

	data    []byte   // 打包后的位流
	blkBase []uint32 // 每块首值
	blkLast []uint32 // 每块末值（升序，用于块级二分）
	blkBw   []uint8  // 每块差值的位宽
	blkOff   []uint32 // 每块在 data 中的字节偏移
	blkStart []uint32 // len(keys)+1，每个 gram 的起始块号

	build   map[uint64][]uint32    // 仅构建期
	overlay map[uint64]*csrPostings // 仅冻结后
}

type csrIndex struct {
	shards [ShardCount]*csrShard
	pfor   bool

	// overlayCount 累计 overlay 条目数，用于判断是否需要重建
	overlayCount atomic.Int64
}

func newCSRIndex(pfor bool) *csrIndex {
	ix := &csrIndex{pfor: pfor}
	for i := 0; i < ShardCount; i++ {
		ix.shards[i] = &csrShard{
			id:    i,
			build: make(map[uint64][]uint32, 8192),
		}
	}
	return ix
}

// ---------------------------------------------------------------- 构建期

func (ix *csrIndex) add(name string, id uint32) {
	for _, g := range generateNgrams(name) {
		h := hashGram(g)
		s := ix.shards[h%ShardCount]
		s.mu.Lock()
		if s.frozen {
			s.overlayAddLocked(h, id)
		} else {
			s.build[h] = append(s.build[h], id)
		}
		s.mu.Unlock()
	}
}

func (ix *csrIndex) remove(name string, id uint32) {
	for _, g := range generateNgrams(name) {
		h := hashGram(g)
		s := ix.shards[h%ShardCount]
		s.mu.Lock()
		if s.frozen {
			s.overlayDelLocked(h, id)
		} else if l, ok := s.build[h]; ok {
			// 构建期删除：直接从待冻结的切片里摘掉（构建期列表短，够快）
			for i, v := range l {
				if v == id {
					s.build[h] = append(l[:i], l[i+1:]...)
					break
				}
			}
		}
		s.mu.Unlock()
	}
}

// freeze 把构建期的 map 折叠成 CSR 数组，并释放 map。
func (ix *csrIndex) freeze() {
	var wg sync.WaitGroup
	for i := 0; i < ShardCount; i++ {
		wg.Add(1)
		go func(s *csrShard) {
			defer wg.Done()
			s.freeze(ix.pfor)
		}(ix.shards[i])
	}
	wg.Wait()
}

func (s *csrShard) freeze(pfor bool) {
	s.mu.Lock()
	defer s.mu.Unlock()
	if s.frozen {
		return
	}

	keys := make([]uint64, 0, len(s.build))
	total := 0
	for k, l := range s.build {
		keys = append(keys, k)
		total += len(l)
	}
	sort.Slice(keys, func(i, j int) bool { return keys[i] < keys[j] })

	offs := make([]uint32, len(keys)+1)
	vals := make([]uint32, 0, total)
	for i, k := range keys {
		l := s.build[k]
		sort.Slice(l, func(a, b int) bool { return l[a] < l[b] })
		// 原地去重：同一个名字里重复出现的 gram（"合同合同"）只留一份
		n := 0
		for j, v := range l {
			if j > 0 && l[j-1] == v {
				continue
			}
			l[n] = v
			n++
		}
		vals = append(vals, l[:n]...)
		offs[i+1] = uint32(len(vals))
	}

	s.keys = keys
	s.offs = offs
	if pfor {
		s.pack(vals)
	} else {
		s.vals = vals
	}
	s.build = nil
	s.overlay = make(map[uint64]*csrPostings, 64)
	s.frozen = true
}

// pack 把每个 gram 的 id 序列切成 64 个一块并位打包。
//
// 关键约束：块必须按 gram 对齐，不能跨 gram 共享一块。差值编码要求块内 id
// 单调不减，而 gram A 的末值可能远大于 gram B 的首值（id 是哈希顺序排的），
// 跨 gram 的块会出现"负差值"，回绕成巨大值把整块解错。所以每个 gram 单独从
// 块边界开始，末块允许不满（blkStart 记录每个 gram 的起始块号）。
func (s *csrShard) pack(vals []uint32) {
	ng := len(s.offs) - 1
	blocks := 0
	for g := 0; g < ng; g++ {
		if df := s.offs[g+1] - s.offs[g]; df > 0 {
			blocks += (int(df) + csrBlockSize - 1) / csrBlockSize
		}
	}
	s.blkStart = make([]uint32, ng+1)
	s.blkBase = make([]uint32, 0, blocks)
	s.blkLast = make([]uint32, 0, blocks)
	s.blkBw = make([]uint8, 0, blocks)
	s.blkOff = make([]uint32, 0, blocks)
	data := make([]byte, 0, len(vals)+len(vals)/4+64)
	deltas := make([]uint32, 0, csrBlockSize)

	for g := 0; g < ng; g++ {
		start := int(s.offs[g])
		df := int(s.offs[g+1] - s.offs[g])
		s.blkStart[g] = uint32(len(s.blkBase))
		for i := 0; i < df; i += csrBlockSize {
			end := i + csrBlockSize
			if end > df {
				end = df
			}
			deltas = deltas[:0]
			prev := vals[start+i]
			for _, v := range vals[start+i : start+end] {
				deltas = append(deltas, v-prev)
				prev = v
			}
			var w uint8
			for _, d := range deltas {
				if b := uint8(bits.Len32(d)); b > w {
					w = b
				}
			}
			s.blkBase = append(s.blkBase, vals[start+i])
			s.blkLast = append(s.blkLast, vals[start+end-1])
			s.blkBw = append(s.blkBw, w)
			s.blkOff = append(s.blkOff, uint32(len(data)))
			data = appendPacked(data, deltas, w)
		}
	}
	s.blkStart[ng] = uint32(len(s.blkBase))
	s.data = data
}

// ---------------------------------------------------------------- 运行期增量

// 以下三个 overlay*Locked 都要求调用方持有 s.mu 写锁。
// 若第一次写进 overlay 时才发现该 gram 完全不存在于 CSR（构建后新建的文件带来
// 的新 gram），overlay 天然就能表达"只有新增"，不需要额外结构。
func (s *csrShard) overlayPostingLocked(h uint64) *csrPostings {
	p := s.overlay[h]
	if p == nil {
		p = &csrPostings{}
		s.overlay[h] = p
	}
	return p
}

func (s *csrShard) overlayAddLocked(h uint64, id uint32) {
	p := s.overlayPostingLocked(h)
	i := sort.Search(len(p.adds), func(k int) bool { return p.adds[k] >= id })
	if i < len(p.adds) && p.adds[i] == id {
		return
	}
	p.adds = append(p.adds, 0)
	copy(p.adds[i+1:], p.adds[i:])
	p.adds[i] = id
	if j := sort.Search(len(p.dels), func(k int) bool { return p.dels[k] >= id }); j < len(p.dels) && p.dels[j] == id {
		p.dels = append(p.dels[:j], p.dels[j+1:]...)
	}
}

func (s *csrShard) overlayDelLocked(h uint64, id uint32) {
	p := s.overlayPostingLocked(h)
	i := sort.Search(len(p.dels), func(k int) bool { return p.dels[k] >= id })
	if i < len(p.dels) && p.dels[i] == id {
		return
	}
	p.dels = append(p.dels, 0)
	copy(p.dels[i+1:], p.dels[i:])
	p.dels[i] = id
	if j := sort.Search(len(p.adds), func(k int) bool { return p.adds[k] >= id }); j < len(p.adds) && p.adds[j] == id {
		p.adds = append(p.adds[:j], p.adds[j+1:]...)
	}
}

// ---------------------------------------------------------------- 游标

// csrCursor 在一个 gram 的 id 列表上做"找第一个 >= x"。
// 打包时：块级二分（块末值）定位块 → 解一块（最多 64 个）→ 块内二分。
type csrCursor struct {
	s     *csrShard
	start uint32 // 该 gram 在 vals/块空间里的起点
	n     uint32 // df
	pfor  bool

	vals []uint32
	data []byte
	base []uint32
	last []uint32
	bw   []uint8
	off  []uint32

	cur uint32
	ok  bool

	decv   [csrBlockSize]uint32
	decn   int
	decb   uint32
	bstart uint32 // 本 gram 首块（全局块号）
	bend   uint32 // 本 gram 末块+1
	hasDec bool
}

func (s *csrShard) cursorOf(i int) csrCursor {
	c := csrCursor{
		s:     s,
		start: s.offs[i],
		n:     s.offs[i+1] - s.offs[i],
		pfor:  s.data != nil,
	}
	if c.pfor {
		c.data, c.base, c.last, c.bw, c.off = s.data, s.blkBase, s.blkLast, s.blkBw, s.blkOff
		c.bstart, c.bend = s.blkStart[i], s.blkStart[i+1]
	} else {
		c.vals = s.vals
	}
	return c
}

func (c *csrCursor) decodeBlock(b uint32) {
	if c.hasDec && c.decb == b {
		return
	}
	// 块号是"分片内全局块号"，但块按 gram 对齐：本 gram 的第 k 块覆盖
	// 自己的 [k*64, min((k+1)*64, df))，因此块内下标从 0 开始。
	from := int(b-c.bstart) * csrBlockSize
	cnt := int(c.n) - from
	if cnt > csrBlockSize {
		cnt = csrBlockSize
	}
	o := c.off[b]
	acc := c.base[b]
	for i := 0; i < cnt; i++ {
		acc += readPacked(c.data, o, c.bw[b], uint32(i))
		c.decv[i] = acc
	}
	c.decn = cnt
	c.decb = b
	c.hasDec = true
}

func (c *csrCursor) seek(x uint32) (uint32, bool) {
	if c.n == 0 {
		c.ok = false
		return 0, false
	}
	if c.ok && c.cur >= x {
		return c.cur, true
	}
	if !c.pfor {
		lo, hi := uint32(0), c.n
		for lo < hi {
			mid := lo + (hi-lo)/2
			if c.vals[c.start+mid] < x {
				lo = mid + 1
			} else {
				hi = mid
			}
		}
		if lo >= c.n {
			c.ok = false
			return 0, false
		}
		c.cur = c.vals[c.start+lo]
		c.ok = true
		return c.cur, true
	}

	lo := c.bstart
	hi := c.bend - 1
	// 快路径：上次解的块还在本 gram 范围内，且块末值仍 >= x
	if c.hasDec && c.decb >= lo && c.decb <= hi && c.last[c.decb] >= x {
		lo = c.decb
	}
	a, b := lo, hi+1
	for a < b {
		mid := a + (b-a)/2
		if c.last[mid] < x {
			a = mid + 1
		} else {
			b = mid
		}
	}
	if a > hi {
		c.ok = false
		return 0, false
	}
	c.decodeBlock(a)
	cnt := uint32(c.decn)
	aa, bb := uint32(0), cnt
	for aa < bb {
		mid := aa + (bb-aa)/2
		if c.decv[mid] < x {
			aa = mid + 1
		} else {
			bb = mid
		}
	}
	if aa >= cnt {
		c.ok = false
		return 0, false
	}
	c.cur = c.decv[aa]
	c.ok = true
	return c.cur, true
}

// ---------------------------------------------------------------- 对外查询

// csrKey 一个关键词在查询期的全部信息（调用前已持读锁）。
type csrKey struct {
	s   *csrShard
	i   int  // keys 下标，-1 表示只存在于 overlay
	df  uint32
	ov  *csrPostings
	cur csrCursor
}

func (k *csrKey) contains(id uint32) bool {
	if delHas(k.ov, id) {
		return false
	}
	if k.i >= 0 {
		if v, ok := k.cur.seek(id); ok && v == id {
			return true
		}
	}
	if k.ov != nil {
		j := sort.Search(len(k.ov.adds), func(t int) bool { return k.ov.adds[t] >= id })
		return j < len(k.ov.adds) && k.ov.adds[j] == id
	}
	return false
}

// search 返回所有关键词同时命中的 id（升序）。
// 多关键词时按候选数升序挑最小驱动集，其余用 seek 探测（等价于位图 And）。
func (ix *csrIndex) search(keywords []string) []uint64 {
	ks := make([]csrKey, 0, len(keywords))
	release := func() {
		for i := range ks {
			ks[i].s.mu.RUnlock()
		}
	}
	for _, kw := range keywords {
		if len(kw) < MinGram {
			continue
		}
		h := hashGram(kw)
		s := ix.shards[h%ShardCount]
		s.mu.RLock()
		if !s.frozen {
			s.mu.RUnlock()
			release()
			return nil // 构建中：给空结果比给错结果安全
		}
		i := sort.Search(len(s.keys), func(t int) bool { return s.keys[t] >= h })
		found := i < len(s.keys) && s.keys[i] == h
		ov := s.overlay[h]
		var df uint32
		if found {
			df = s.offs[i+1] - s.offs[i]
		} else {
			i = -1
		}
		if ov != nil {
			df += uint32(len(ov.adds))
		}
		if i < 0 && (ov == nil || len(ov.adds) == 0) {
			s.mu.RUnlock()
			release()
			return nil // 该关键词不存在
		}
		ks = append(ks, csrKey{s: s, i: i, df: df, ov: ov})
	}
	defer release()
	if len(ks) == 0 {
		return nil
	}
	for i := range ks {
		if ks[i].i >= 0 {
			ks[i].cur = ks[i].s.cursorOf(ks[i].i)
		}
	}
	sort.SliceStable(ks, func(a, b int) bool { return ks[a].df < ks[b].df })

	drv := &ks[0]
	out := make([]uint64, 0, drv.df)

	if drv.i >= 0 {
		// 驱动集走 CSR，并把 overlay 新增归并进来（两条升序流）
		v, ok := drv.cur.seek(0)
		ai := 0
		var adds []uint32
		if drv.ov != nil {
			adds = drv.ov.adds
		}
		for {
			var id uint32
			switch {
			case ok && ai < len(adds) && v == adds[ai]:
				// 同一 id 在 CSR 与 overlay 里都有（删掉又加回来）：只出一次
				id = v
				v, ok = drv.cur.seek(v + 1)
				ai++
			case ok && (ai >= len(adds) || v < adds[ai]):
				id = v
				v, ok = drv.cur.seek(v + 1)
			case ai < len(adds):
				id = adds[ai]
				ai++
			default:
				return out
			}
			if delHas(drv.ov, id) {
				continue
			}
			matched := true
			for j := 1; j < len(ks); j++ {
				if !ks[j].contains(id) {
					matched = false
					break
				}
			}
			if matched {
				out = append(out, csrExpand(id))
			}
		}
	}

	// 驱动集只在 overlay 里（该 gram 是构建后新出现的）
	for _, id := range drv.ov.adds {
		matched := true
		for j := 1; j < len(ks); j++ {
			if !ks[j].contains(id) {
				matched = false
				break
			}
		}
		if matched {
			out = append(out, csrExpand(id))
		}
	}
	return out
}

func delHas(p *csrPostings, id uint32) bool {
	if p == nil || len(p.dels) == 0 {
		return false
	}
	i := sort.Search(len(p.dels), func(k int) bool { return p.dels[k] >= id })
	return i < len(p.dels) && p.dels[i] == id
}

// ---------------------------------------------------------------- 位打包

func appendPacked(dst []byte, deltas []uint32, w uint8) []byte {
	if w == 0 {
		return dst
	}
	totalBits := len(deltas) * int(w)
	totalBytes := (totalBits + 7) / 8
	start := len(dst)
	dst = append(dst, make([]byte, totalBytes)...)
	bit := 0
	for _, d := range deltas {
		if w == 32 {
			b := start + bit/8
			dst[b] = byte(d)
			dst[b+1] = byte(d >> 8)
			dst[b+2] = byte(d >> 16)
			dst[b+3] = byte(d >> 24)
			bit += 32
			continue
		}
		for i := uint8(0); i < w; i++ {
			if d&(1<<i) != 0 {
				b := start + bit/8
				dst[b] |= 1 << uint(bit%8)
			}
			bit++
		}
	}
	return dst
}

func readPacked(data []byte, off uint32, w uint8, i uint32) uint32 {
	if w == 0 {
		return 0
	}
	bit := int(i) * int(w)
	base := int(off)
	if w == 32 {
		p := base + bit/8
		return uint32(data[p]) | uint32(data[p+1])<<8 | uint32(data[p+2])<<16 | uint32(data[p+3])<<24
	}
	var v uint32
	p := base + bit/8
	shift := uint(bit % 8)
	// 最多跨 5 个字节（w<=31 且 shift<=7 → 38 位）
	acc := uint64(0)
	for k := 0; k < 5; k++ {
		if p+k < len(data) {
			acc |= uint64(data[p+k]) << (8 * uint(k))
		}
	}
	v = uint32(acc>>shift) & ((1 << w) - 1)
	return v
}
