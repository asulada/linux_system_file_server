package main

// 复刻 master 分支 main/file_index.go 的建索引路径，测 100 万名字的真实耗时。
// 逻辑与 master 逐行一致：FNV-1a hash、256 分片、map[uint64]*roaring64.Bitmap、
// generateNgrams 每次分配 []string。

import (
	"fmt"
	"hash/fnv"
	"math/rand"
	"regexp"
	"runtime"
	"strings"
	"sync"
	"time"

	"github.com/RoaringBitmap/roaring/roaring64"
)

const (
	ShardCount = 256
	MinGram    = 1
	MaxGram    = 10
)

var splitRegexp = regexp.MustCompile(`[^\p{L}\p{Nd}]+`)

type NgramShard struct {
	mu   sync.RWMutex
	data map[uint64]*roaring64.Bitmap
}

type IndexManager struct {
	shards [ShardCount]*NgramShard
}

func NewIndexManager() *IndexManager {
	mgr := &IndexManager{}
	for i := 0; i < ShardCount; i++ {
		mgr.shards[i] = &NgramShard{data: make(map[uint64]*roaring64.Bitmap, 8192)}
	}
	return mgr
}

func (mgr *IndexManager) hash(s string) uint64 {
	h := fnv.New64a()
	h.Write([]byte(s))
	return h.Sum64()
}

func (mgr *IndexManager) AddToIndex(name string, id uint64) {
	grams := mgr.generateNgrams(name)
	for _, g := range grams {
		h := mgr.hash(g)
		shard := mgr.shards[h%ShardCount]
		shard.mu.Lock()
		rb, ok := shard.data[h]
		if !ok {
			rb = roaring64.NewBitmap()
			shard.data[h] = rb
		}
		rb.Add(id)
		shard.mu.Unlock()
	}
}

func (mgr *IndexManager) generateNgrams(path string) []string {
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

func (mgr *IndexManager) gramCount() int {
	n := 0
	for _, s := range mgr.shards {
		n += len(s.data)
	}
	return n
}

var mots = []string{"合同", "协议", "报告", "总结", "计划", "方案", "预算", "决算", "发票", "凭证",
	"会议纪要", "通知", "公告", "申请", "审批", "流程", "规范", "制度", "手册", "模板",
	"甲方", "乙方", "丙方", "供应商", "客户", "员工", "部门", "财务", "人事", "行政",
	"技术", "研发", "测试", "运维", "产品", "运营", "市场", "销售", "采购", "库存",
	"季度", "年度", "月度", "周报", "汇总", "明细", "清单", "台账"}
var exts = []string{".docx", ".xlsx", ".pdf", ".txt", ".pptx", ".doc", ".csv"}

func genNames(n int, seed int64) []string {
	random := rand.New(rand.NewSource(seed))
	names := make([]string, 0, n)
	for i := 0; i < n; i++ {
		parts := make([]string, 0, 5)
		for j := 0; j < 2+random.Intn(4); j++ {
			parts = append(parts, mots[random.Intn(len(mots))])
		}
		names = append(names, fmt.Sprintf("%s_%05d%s", strings.Join(parts, ""), i, exts[random.Intn(len(exts))]))
	}
	return names
}

func memStats() string {
	var m runtime.MemStats
	runtime.ReadMemStats(&m)
	return fmt.Sprintf("HeapAlloc=%dMB TotalAlloc=%dMB NumGC=%d",
		m.HeapAlloc>>20, m.TotalAlloc>>20, m.NumGC)
}

func main() {
	const N = 1000000
	names := genNames(N, 2026)
	totalRunes := 0
	for _, nm := range names {
		totalRunes += len([]rune(nm))
	}
	fmt.Printf("名字数=%d 平均字数=%.1f\n", N, float64(totalRunes)/float64(N))

	runtime.GC()
	runtime.ReadMemStats(new(runtime.MemStats))

	start := time.Now()
	mgr := NewIndexManager()
	for i, nm := range names {
		mgr.AddToIndex(nm, uint64(i+1))
	}
	elapsed := time.Since(start)
	runtime.GC()
	fmt.Printf("建索引耗时=%v  唯一gram=%d  每名字平均gram=%.1f\n", elapsed, mgr.gramCount(), float64(mgr.gramCount())/float64(N))
	fmt.Println(memStats())
}
