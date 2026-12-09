package main

// 倒排结构对照 bench：同一份真实文件名，两条路径分别建索引并查询。
//
//	mode=roaring  复刻 main/file_index.go 的内存后端（256 分片 map[uint64]*roaring64.Bitmap）
//	mode=csr      P2 原型：词典字符串池 + 前缀和 offsets + id 升序 values
//	              （pfor=1 时 values 按 64 一组差值位打包 + 块末值跳跃索引；
//	                pfor=0 时 values 存原始 uint32）
//
// 用途：在 1M 规模上回答「纯内存路线把倒排换成 CSR+PFor 能降到多少、查询会不会变慢、
// 结果集是否与 roaring 逐 id 一致」。两种 mode 各起一个进程，避免堆互相污染；
// 每个查询输出 ids/checksum/耗时，两条输出用 diff 对比即验证正确性。
//
// 注意：本程序只测数据结构，不是生产实现——没有增量增删、没有持久化、没有分片锁。

import (
	"flag"
	"fmt"
	"hash/fnv"
	"math/bits"
	"math/rand"
	"os"
	"path/filepath"
	"regexp"
	"runtime"
	"sort"
	"strings"
	"sync"
	"time"

	"github.com/RoaringBitmap/roaring/roaring64"
)

const (
	ShardCount = 256
	MinGram    = 1
	MaxGram    = 10
	blockSize  = 64
)

var splitRegexp = regexp.MustCompile(`[^\p{L}\p{Nd}]+`)

// generateNgrams 与 main/file_index.go 逐字一致（含每次分配 []string 的行为）。
func generateNgrams(path string) []string {
	chunks := splitRegexp.Split(strings.ToLower(path), -1)
	var res []string
	for _, chunk := range chunks {
		runes := []rune(chunk)
		n := len(runes)
		for i := 0; i < n; i++ {
			for length := MinGram; length <= MaxGram && i+length <= n; length++ {
				res = append(res, string(runes[i:i+length]))
			}
		}
	}
	return res
}

// ---------- 通用 ----------

type memSampler struct {
	stop chan struct{}
	done chan struct{}
	peak uint64
}

// startSampler 每 20ms 取一次 HeapAlloc，记录建库过程的堆峰值。
func startSampler() *memSampler {
	s := &memSampler{stop: make(chan struct{}), done: make(chan struct{})}
	go func() {
		defer close(s.done)
		var m runtime.MemStats
		t := time.NewTicker(20 * time.Millisecond)
		defer t.Stop()
		for {
			select {
			case <-s.stop:
				return
			case <-t.C:
				runtime.ReadMemStats(&m)
				if m.HeapAlloc > s.peak {
					s.peak = m.HeapAlloc
				}
			}
		}
	}()
	return s
}

func (s *memSampler) Stop() uint64 {
	close(s.stop)
	<-s.done
	return s.peak
}

// genSynthetic 生成与 bigtree3.py 同风格的拟真中文文件名（用途：本机预检）。
var mots = []string{"合同", "协议", "报告", "总结", "计划", "方案", "预算", "决算", "发票", "凭证",
	"会议纪要", "通知", "公告", "申请", "审批", "流程", "规范", "制度", "手册", "模板",
	"甲方", "乙方", "丙方", "供应商", "客户", "员工", "部门", "财务", "人事", "行政",
	"技术", "研发", "测试", "运维", "产品", "运营", "市场", "销售", "采购", "库存",
	"季度", "年度", "月度", "周报", "汇总", "明细", "清单", "台账"}
var exts = []string{".docx", ".xlsx", ".pdf", ".txt", ".pptx", ".doc", ".csv"}

func genSynthetic(n int) []string {
	r := rand.New(rand.NewSource(2026))
	out := make([]string, 0, n)
	for i := 0; i < n; i++ {
		var b strings.Builder
		for j := 0; j < 2+r.Intn(4); j++ {
			b.WriteString(mots[r.Intn(len(mots))])
		}
		fmt.Fprintf(&b, "_%05d%s", i, exts[r.Intn(len(exts))])
		out = append(out, b.String())
	}
	return out
}

func totalAlloc() uint64 {
	var m runtime.MemStats
	runtime.ReadMemStats(&m)
	return m.TotalAlloc
}

func heapMB() (uint64, uint64, uint64, uint32) {
	var m runtime.MemStats
	runtime.ReadMemStats(&m)
	return m.HeapAlloc >> 20, m.HeapSys >> 20, m.TotalAlloc >> 20, m.NumGC
}

func loadNames(dir string) []string {
	var names []string
	err := filepath.WalkDir(dir, func(p string, d os.DirEntry, err error) error {
		if err != nil {
			return nil
		}
		if d.IsDir() {
			return nil
		}
		names = append(names, d.Name())
		return nil
	})
	if err != nil {
		fmt.Println("walk error:", err)
	}
	sort.Strings(names) // 两进程取同一顺序，id 才能对齐
	return names
}

// ---------- roaring（master 内存后端） ----------

type NgramShard struct {
	mu   sync.RWMutex
	data map[uint64]*roaring64.Bitmap
}

type roaringIndex struct {
	shards [ShardCount]*NgramShard
}

func newRoaringIndex() *roaringIndex {
	m := &roaringIndex{}
	for i := 0; i < ShardCount; i++ {
		m.shards[i] = &NgramShard{data: make(map[uint64]*roaring64.Bitmap, 8192)}
	}
	return m
}

func hashStr(s string) uint64 {
	h := fnv.New64a()
	h.Write([]byte(s))
	return h.Sum64()
}

func (m *roaringIndex) add(name string, id uint64) {
	for _, g := range generateNgrams(name) {
		h := hashStr(g)
		sh := m.shards[h%ShardCount]
		sh.mu.Lock()
		rb, ok := sh.data[h]
		if !ok {
			rb = roaring64.NewBitmap()
			sh.data[h] = rb
		}
		rb.Add(id)
		sh.mu.Unlock()
	}
}

func (m *roaringIndex) gramCount() int {
	n := 0
	for _, s := range m.shards {
		n += len(s.data)
	}
	return n
}

var bitmapPool = sync.Pool{New: func() any { return roaring64.NewBitmap() }}

// search 与 master 同语义：每个关键词当作 gram 精确查找，多关键词求交。
func (m *roaringIndex) search(parts []string) []uint64 {
	var out *roaring64.Bitmap
	for _, kw := range parts {
		h := hashStr(kw)
		sh := m.shards[h%ShardCount]
		sh.mu.RLock()
		rb, ok := sh.data[h]
		if !ok {
			sh.mu.RUnlock()
			if out != nil {
				out.Clear()
				bitmapPool.Put(out)
			}
			return nil
		}
		if out == nil {
			out = bitmapPool.Get().(*roaring64.Bitmap)
			out.Or(rb)
		} else {
			out.And(rb)
		}
		sh.mu.RUnlock()
		if out.IsEmpty() {
			break
		}
	}
	if out == nil {
		return nil
	}

	res := make([]uint64, 0, out.GetCardinality())
	it := out.Iterator()
	for it.HasNext() {
		res = append(res, it.Next())
	}
	out.Clear()
	bitmapPool.Put(out)
	return res
}

// ---------- CSR + PFor ----------

type csrIndex struct {
	blob     []byte   // 词典：所有 gram 按字典序拼接
	offs     []uint32 // 长度 ngram+1，词典字节偏移
	df       []uint32 // 每个 gram 的文档数
	blkStart []uint32 // 每个 gram 的块起点（blocks 数组下标）

	// 块索引（pfor=1 使用）
	blkBase []uint32
	blkBw   []uint8
	blkLast []uint32 // 块内最大值：二分跳跃用
	blkOff  []uint32 // 块数据在 data 中的字节偏移
	data    []byte

	// 原始 values（pfor=0 使用）
	raw []uint32

	nposts uint64
	pfor   bool
}

func (ix *csrIndex) gramAt(i uint32) string {
	return string(ix.blob[ix.offs[i]:ix.offs[i+1]])
}

// findGram 词典二分查找。
func (ix *csrIndex) findGram(g string) (uint32, bool) {
	lo, hi := uint32(0), uint32(len(ix.df))
	for lo < hi {
		mid := lo + (hi-lo)/2
		if ix.gramAt(mid) < g {
			lo = mid + 1
		} else {
			hi = mid
		}
	}
	if lo < uint32(len(ix.df)) && ix.gramAt(lo) == g {
		return lo, true
	}
	return 0, false
}

func buildCSR(names []string, usePFor bool) *csrIndex {
	// 第一遍：统计 df。map[string]uint32 的 key 就是词典里的字符串本体。
	counts := make(map[string]uint32, 1<<22)
	for _, nm := range names {
		for _, g := range generateNgrams(nm) {
			counts[g]++
		}
	}
	keys := make([]string, 0, len(counts))
	for g := range counts {
		keys = append(keys, g)
	}
	sort.Strings(keys)

	ix := &csrIndex{pfor: usePFor}
	ix.df = make([]uint32, len(keys))
	ix.offs = make([]uint32, len(keys)+1)
	var blob []byte
	blob = make([]byte, 0, len(keys)*6)
	for i, k := range keys {
		ix.df[i] = counts[k]
		ix.offs[i] = uint32(len(blob))
		blob = append(blob, k...)
	}
	ix.offs[len(keys)] = uint32(len(blob))
	ix.blob = blob
	for i := 0; i < len(keys); i++ {
		ix.nposts += uint64(ix.df[i])
	}
	fmt.Printf("  [build] 唯一gram=%d 倒排总量=%d\n", len(keys), ix.nposts)

	// gram -> 下标，填充用；填完立刻释放。
	pos := make(map[string]uint32, len(keys))
	for i, k := range keys {
		pos[k] = uint32(i)
	}
	counts = nil

	starts := make([]uint32, len(keys)+1)
	for i := 0; i < len(keys); i++ {
		starts[i+1] = starts[i] + ix.df[i]
	}
	values := make([]uint32, ix.nposts)
	cursor := make([]uint32, len(keys))
	copy(cursor, starts[:len(keys)])
	for i, nm := range names {
		id := uint32(i + 1)
		for _, g := range generateNgrams(nm) {
			k := pos[g]
			p := cursor[k]
			// 同一个 gram 在同一个名字里可能重复出现（"合同合同"），去重
			if p > starts[k] && values[p-1] == id {
				continue
			}
			values[p] = id
			cursor[k] = p + 1
		}
	}
	// 上面去重会让 df 偏大，收缩到真实游标位置
	total := uint32(0)
	for i := 0; i < len(keys); i++ {
		ix.df[i] = cursor[i] - starts[i]
		total += ix.df[i]
	}
	ix.nposts = uint64(total)
	pos = nil
	runtime.GC()

	if !usePFor {
		// 只做 P2-1（CSR，不压缩）：values 原样存 uint32，用 blkStart 当偏移表。
		ix.raw = make([]uint32, total)
		ix.blkStart = make([]uint32, len(keys)+1)
		w := 0
		for i := 0; i < len(keys); i++ {
			ix.blkStart[i] = uint32(w)
			s := starts[i]
			e := starts[i] + ix.df[i]
			copy(ix.raw[w:], values[s:e])
			w += int(ix.df[i])
		}
		ix.blkStart[len(keys)] = uint32(w)
		values = nil
		runtime.GC()
		return ix
	}

	// PFor：64 个 id 一块，块内差值按最小位宽打包，块末值单列做二分跳跃。
	nblk := uint32(0)
	for i := range ix.df {
		nblk += (ix.df[i] + blockSize - 1) / blockSize
	}
	ix.blkStart = make([]uint32, len(keys)+1)
	ix.blkBase = make([]uint32, 0, nblk)
	ix.blkBw = make([]uint8, 0, nblk)
	ix.blkLast = make([]uint32, 0, nblk)
	ix.blkOff = make([]uint32, 0, nblk)
	ix.data = make([]byte, 0, total*3/4)

	var buf [blockSize]uint32
	var packed [blockSize * 4]byte
	for i := 0; i < len(keys); i++ {
		ix.blkStart[i] = uint32(len(ix.blkBase))
		s := starts[i]
		e := s + ix.df[i]
		for b := s; b < e; b += blockSize {
			end := b + blockSize
			if end > e {
				end = e
			}
			n := int(end - b)
			copy(buf[:n], values[b:end])
			bw := 0
			for j := 1; j < n; j++ {
				if l := bits.Len32(buf[j] - buf[j-1]); l > bw {
					bw = l
				}
			}
			need := (n-1)*bw/8 + 1
			if bw == 0 {
				need = 0
			}
			ix.blkBase = append(ix.blkBase, buf[0])
			ix.blkBw = append(ix.blkBw, uint8(bw))
			ix.blkLast = append(ix.blkLast, buf[n-1])
			ix.blkOff = append(ix.blkOff, uint32(len(ix.data)))
			if bw > 0 {
				packDeltas(buf[:n], bw, packed[:need])
				ix.data = append(ix.data, packed[:need]...)
			}
		}
	}
	ix.blkStart[len(keys)] = uint32(len(ix.blkBase))
	values = nil
	runtime.GC()
	return ix
}

// packDeltas 把 buf[1:] - buf[:] 按 bw 位 LSB-first 打包。
func packDeltas(buf []uint32, bw int, out []byte) {
	var acc uint64
	accBits := 0
	wi := 0
	mask := uint64(1)<<uint(bw) - 1
	for i := 1; i < len(buf); i++ {
		d := uint64(buf[i]-buf[i-1]) & mask
		acc |= d << uint(accBits)
		accBits += bw
		for accBits >= 8 {
			out[wi] = byte(acc)
			wi++
			acc >>= 8
			accBits -= 8
		}
	}
	if accBits > 0 {
		out[wi] = byte(acc)
	}
}

type cursor struct {
	ix   *csrIndex
	g    uint32
	dfs  uint32
	blk  uint32 // 当前块（绝对下标）
	nblk uint32
	pos  int // buf 内下一个位置
	cnt  int // buf 有效元素数
	buf  [blockSize]uint32
	cur  uint32
	ok   bool
}

func (ix *csrIndex) cursorOf(g uint32) cursor {
	return cursor{ix: ix, g: g, dfs: ix.df[g], blk: ix.blkStart[g], nblk: ix.blkStart[g+1]}
}

func (c *cursor) decode(blk uint32) {
	ix := c.ix
	n := int(c.dfs - (blk-ix.blkStart[c.g])*blockSize)
	if n > blockSize {
		n = blockSize
	}
	c.cnt = n
	c.blk = blk
	bw := int(ix.blkBw[blk])
	c.buf[0] = ix.blkBase[blk]
	if n > 1 && bw > 0 {
		src := ix.data[ix.blkOff[blk]:]
		var acc uint64
		accBits := 0
		bi := 0
		prev := c.buf[0]
		mask := uint64(1)<<uint(bw) - 1
		for i := 1; i < n; i++ {
			for accBits < bw {
				acc |= uint64(src[bi]) << uint(accBits)
				bi++
				accBits += 8
			}
			d := uint32(acc & mask)
			acc >>= uint(bw)
			accBits -= bw
			prev += d
			c.buf[i] = prev
		}
	}
}

// seek 返回 >= x 的最小 id；请求必须单调不减。
func (c *cursor) seek(x uint32) (uint32, bool) {
	if c.ok && c.cur >= x {
		return c.cur, true
	}
	for c.pos < c.cnt {
		v := c.buf[c.pos]
		c.pos++
		if v >= x {
			c.cur, c.ok = v, true
			return v, true
		}
	}
	lo, hi := c.blk+1, c.nblk
	if c.cnt == 0 {
		lo = c.blk // 还没解码过任何块：从本 gram 的第一块开始
	}
	for lo < hi {
		mid := lo + (hi-lo)/2
		if c.ix.blkLast[mid] < x {
			lo = mid + 1
		} else {
			hi = mid
		}
	}
	if lo >= c.nblk {
		c.ok = false
		return 0, false
	}
	c.decode(lo)
	c.pos = 0
	for c.pos < c.cnt {
		v := c.buf[c.pos]
		c.pos++
		if v >= x {
			c.cur, c.ok = v, true
			return v, true
		}
	}
	c.ok = false
	return 0, false
}

// search 与 master 内存后端同语义：关键词当作 gram 精确查找，多个关键词求交。
// 求交按 df 升序取最小驱动集，其余用跳跃 seek 探测，等价于 roaring 的 And。
func (ix *csrIndex) search(parts []string) []uint64 {
	grams := make([]uint32, 0, len(parts))
	for _, kw := range parts {
		g, found := ix.findGram(kw)
		if !found {
			return nil
		}
		grams = append(grams, g)
	}
	sort.Slice(grams, func(i, j int) bool { return ix.df[grams[i]] < ix.df[grams[j]] })

	if len(grams) == 1 {
		return ix.allOf(grams[0])
	}

	out := make([]uint64, 0, ix.df[grams[0]])
	if !ix.pfor {
		for _, id := range ix.allOf(grams[0]) {
			ok := true
			for _, g := range grams[1:] {
				if v, found := ix.seekRaw(g, uint32(id)); !found || v != uint32(id) {
					ok = false
					break
				}
			}
			if ok {
				out = append(out, id)
			}
		}
		return out
	}

	driver := ix.cursorOf(grams[0])
	others := make([]cursor, 0, len(grams)-1)
	for _, g := range grams[1:] {
		others = append(others, ix.cursorOf(g))
	}
	v, ok := driver.seek(0)
	for ok {
		matched := true
		next := v
		for i := range others {
			x, ok2 := others[i].seek(v)
			if !ok2 {
				return out
			}
			if x != v {
				matched = false
				next = x // 比 x 小的驱动值不可能命中
				break
			}
		}
		if matched {
			out = append(out, uint64(v))
			next = v + 1
		}
		v, ok = driver.seek(next)
	}
	return out
}

// seekRaw 在未压缩 values 上二分查找第一个 >= x 的 id。
func (ix *csrIndex) seekRaw(g, x uint32) (uint32, bool) {
	s := ix.blkStart[g]
	n := ix.df[g]
	lo, hi := uint32(0), n
	for lo < hi {
		mid := lo + (hi-lo)/2
		if ix.raw[s+mid] < x {
			lo = mid + 1
		} else {
			hi = mid
		}
	}
	if lo < n {
		return ix.raw[s+lo], true
	}
	return 0, false
}

func (ix *csrIndex) allOf(g uint32) []uint64 {
	df := ix.df[g]
	out := make([]uint64, 0, df)
	if !ix.pfor {
		s := ix.blkStart[g]
		for i := uint32(0); i < df; i++ {
			out = append(out, uint64(ix.raw[s+i]))
		}
		return out
	}
	c := ix.cursorOf(g)
	for v, ok := c.seek(0); ok; v, ok = c.seek(v + 1) {
		out = append(out, uint64(v))
	}
	return out
}

// ---------- 输出 ----------

func checksum(ids []uint64) uint64 {
	h := fnv.New64a()
	var b [8]byte
	for _, id := range ids {
		for i := 0; i < 8; i++ {
			b[i] = byte(id >> (8 * i))
		}
		h.Write(b[:])
	}
	return h.Sum64()
}

func main() {
	mode := flag.String("mode", "roaring", "roaring|csr")
	dir := flag.String("dir", "/mnt/sfs/root1", "要遍历的目录（取文件名）")
	pfor := flag.Bool("pfor", true, "csr 模式：values 是否差值位打包")
	qs := flag.String("q", "合同,报告,汇总,台账,供应商,财务报表,会议纪要,部,报,表,xlsx", "逗号分隔的关键词")
	repeat := flag.Int("repeat", 20, "每个关键词重复次数（取中位数）")
	synth := flag.Int("n", 0, "大于 0 时用合成文件名代替遍历目录（本机预检用）")
	flag.Parse()

	fmt.Printf("MODE=%s pfor=%v pid=%d goroutine默认procs=%d\n", *mode, *pfor, os.Getpid(), runtime.GOMAXPROCS(0))

	tLoad := time.Now()
	var names []string
	if *synth > 0 {
		names = genSynthetic(*synth)
	} else {
		names = loadNames(*dir)
	}
	fmt.Printf("文件数=%d 装载耗时=%v\n", len(names), time.Since(tLoad))

	runtime.GC()
	ha0, _, _, _ := heapMB()
	fmt.Printf("装载后 HeapAlloc=%dMB\n", ha0)

	keywords := strings.Split(*qs, ",")
	sm := startSampler()
	tBuild := time.Now()

	var ro *roaringIndex
	var cs *csrIndex
	if *mode == "roaring" {
		ro = newRoaringIndex()
		for i, nm := range names {
			ro.add(nm, uint64(i+1))
		}
	} else {
		cs = buildCSR(names, *pfor)
	}
	buildDur := time.Since(tBuild)
	peak := sm.Stop()

	runtime.GC()
	ha, sys, ta, ngc := heapMB()
	fmt.Printf("BUILD 耗时=%v\n", buildDur)
	fmt.Printf("PEAK HeapAlloc=%dMB\n", peak>>20)
	fmt.Printf("STEADY HeapAlloc=%dMB HeapSys=%dMB TotalAlloc=%dMB NumGC=%d\n", ha, sys, ta, ngc)
	if ro != nil {
		fmt.Printf("唯一gram=%d\n", ro.gramCount())
	}
	if cs != nil {
		var dsum uint64
		var dmax uint32
		for _, d := range cs.df {
			dsum += uint64(d)
			if d > dmax {
				dmax = d
			}
		}
		fmt.Printf("唯一gram=%d 倒排总量=%d dfmax=%d 词表字节=%dMB 块数=%d 打包字节=%dMB\n",
			len(cs.df), dsum, dmax, len(cs.blob)>>20, len(cs.blkBase), len(cs.data)>>20)
	}

	// 查询：每个关键词跑 repeat 次取中位数；同时报单次分配的 TotalAlloc 增量。
	for _, kw := range keywords {
		kw = strings.TrimSpace(kw)
		if kw == "" {
			continue
		}
		parts := strings.Split(kw, "+")
		durs := make([]time.Duration, 0, *repeat)
		var res []uint64
		runtime.GC()
		taBefore := totalAlloc()
		for i := 0; i < *repeat; i++ {
			t := time.Now()
			if ro != nil {
				res = ro.search(parts)
			} else {
				res = cs.search(parts)
			}
			durs = append(durs, time.Since(t))
		}
		taAfter := totalAlloc()
		sort.Slice(durs, func(i, j int) bool { return durs[i] < durs[j] })
		fmt.Printf("RESULT gram=%s total=%d checksum=%016x p50=%v p99=%v allocPerQ=%dKB\n",
			kw, len(res), checksum(res), durs[len(durs)/2],
			durs[(len(durs)*99)/100], (taAfter-taBefore)/1024/uint64(*repeat))
	}
}
