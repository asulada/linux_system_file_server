package main

// CSR 倒排（file_index_csr.go）与 roaring64 版语义必须逐 id 一致：
// 同样的名字集合、同样的关键词，返回的 id 集合（含多关键词求交）必须相同，
// 运行期新增/删除叠加 overlay 之后也必须相同。这里把两套实现放在同一进程里对拍。

import (
	"math/rand"
	"os"
	"sort"
	"testing"

	"github.com/RoaringBitmap/roaring/roaring64"
)

var testMots = []string{"合同", "协议", "报告", "总结", "计划", "方案", "预算", "决算", "发票", "凭证",
	"会议纪要", "通知", "公告", "申请", "审批", "流程", "规范", "制度", "手册", "模板",
	"甲方", "乙方", "丙方", "供应商", "客户", "员工", "部门", "财务", "人事", "行政",
	"技术", "研发", "测试", "运维", "产品", "运营", "市场", "销售", "采购", "库存"}

func genTestNames(n int, seed int64) []string {
	r := rand.New(rand.NewSource(seed))
	out := make([]string, n)
	for i := 0; i < n; i++ {
		s := ""
		for j := 0; j < 2+r.Intn(4); j++ {
			s += testMots[r.Intn(len(testMots))]
		}
		out[i] = s + "_" + itoa6(i)
	}
	return out
}

func itoa6(i int) string {
	b := []byte{'0', '0', '0', '0', '0', '0'}
	for p := 5; p >= 0; p-- {
		b[p] = byte('0' + i%10)
		i /= 10
	}
	return string(b)
}

// refIndex 是 master 内存后端那份实现的等价体：hash -> roaring64.Bitmap。
type refIndex struct {
	m map[uint64]*roaring64.Bitmap
}

func newRefIndex() *refIndex { return &refIndex{m: make(map[uint64]*roaring64.Bitmap)} }

func (r *refIndex) add(name string, id uint32) {
	for _, g := range generateNgrams(name) {
		h := hashGram(g)
		rb := r.m[h]
		if rb == nil {
			rb = roaring64.NewBitmap()
			r.m[h] = rb
		}
		rb.Add(uint64(id))
	}
}

func (r *refIndex) remove(name string, id uint32) {
	for _, g := range generateNgrams(name) {
		if rb := r.m[hashGram(g)]; rb != nil {
			rb.Remove(uint64(id))
		}
	}
}

func (r *refIndex) search(keywords []string) []uint64 {
	var acc *roaring64.Bitmap
	for _, k := range keywords {
		rb := r.m[hashGram(k)]
		if rb == nil {
			return nil
		}
		if acc == nil {
			acc = rb.Clone()
		} else {
			acc.And(rb)
		}
	}
	if acc == nil {
		return nil
	}
	out := make([]uint64, 0, acc.GetCardinality())
	it := acc.Iterator()
	for it.HasNext() {
		out = append(out, it.Next())
	}
	return out
}

func TestCSRMatchesRoaring(t *testing.T) {
	for _, pfor := range []bool{true, false} {
		names := genTestNames(20000, 42)
		ref := newRefIndex()
		csr := newCSRIndex(pfor)
		for i, nm := range names {
			id := uint32(i + 1)
			ref.add(nm, id)
			csr.add(nm, id)
		}
		csr.freeze()

		queries := [][]string{
			{"合同"}, {"报"}, {"部门"}, {"供应商"}, {"台账"}, {"x000"},
			{"合同", "报告"}, {"部", "报"}, {"合同", "报告", "汇总"},
			{"完全不存在的词"},
		}
		check := func(stage string) {
			t.Helper()
			for _, q := range queries {
				got := csr.search(q)
				want := ref.search(q)
				if !sameSet(got, want) {
					t.Fatalf("pfor=%v %s 查询 %v 不一致: csr=%d ref=%d", pfor, stage, q, len(got), len(want))
				}
			}
		}
		check("初次构建")

		// 运行期删除 200 个、新增 200 个，走 overlay 路径
		for i := 0; i < 200; i++ {
			id := uint32(i*7 + 1)
			nm := names[id-1]
			ref.remove(nm, id)
			csr.remove(nm, id)
		}
		extra := genTestNames(200, 99)
		for i, nm := range extra {
			id := uint32(len(names) + i + 1)
			ref.add(nm, id)
			csr.add(nm, id)
		}
		check("overlay 增删后")

		// 删了再加回来（同一 id 先删后加，overlay 里要保持一致）
		for i := 0; i < 50; i++ {
			id := uint32(i*7 + 1)
			nm := names[id-1]
			ref.add(nm, id)
			csr.add(nm, id)
		}
		check("删后加回")
	}
}

func sameSet(a, b []uint64) bool {
	if len(a) != len(b) {
		return false
	}
	sort.Slice(a, func(i, j int) bool { return a[i] < a[j] })
	for i := range a {
		if a[i] != b[i] {
			return false
		}
	}
	return true
}

var pforDbg = os.Getenv("PFOR") != "0"

// TestCSRGramList 不比对查询，直接比"某个 gram 的完整 id 列表"：
// 打包游标的问题（块边界、位宽、块内偏移）会在这里暴露成具体缺失的 id。
func TestCSRGramList(t *testing.T) {
	names := genTestNames(20000, 42)
	ref := newRefIndex()
	csr := newCSRIndex(pforDbg)
	for i, nm := range names {
		id := uint32(i + 1)
		ref.add(nm, id)
		csr.add(nm, id)
	}
	csr.freeze()

	kw := "合同"
	got := csr.search([]string{kw})
	want := ref.search([]string{kw})
	inWant := map[uint64]bool{}
	for _, v := range want {
		inWant[v] = true
	}
	miss := 0
	for _, v := range want {
		found := false
		for _, g := range got {
			if g == v {
				found = true
				break
			}
		}
		if !found {
			if miss < 5 {
				t.Logf("缺失 id=%d", v)
			}
			miss++
		}
	}
	t.Logf("pfor=%v gram=%s want=%d got=%d miss=%d", pforDbg, kw, len(want), len(got), miss)
	for _, s := range csr.shards {
		for i, k := range s.keys {
			if k == hashGram(kw) {
				t.Logf("分片=%d idx=%d start=%d df=%d 块=%d..%d", s.id, i, s.offs[i], s.offs[i+1]-s.offs[i], s.offs[i]/csrBlockSize, (s.offs[i+1]-1)/csrBlockSize)
			}
		}
	}
	if miss > 0 {
		t.Fatalf("gram=%s 缺失 %d 个 id", kw, miss)
	}
}

// TestCSRFirstBlock 验证"从极小 id 开始"的 gram 不会丢值：真实场景里目录节点
// 先于文件创建，id 是最小的一批，正好落在每个 gram 的头几个块里。
func TestCSRFirstBlock(t *testing.T) {
	pfor := os.Getenv("PFOR") != "0"
	csr := newCSRIndex(pfor)
	const n = 5000
	for i := 1; i <= n; i++ {
		csr.add("部", uint32(i))
	}
	csr.freeze()
	got := csr.search([]string{"部"})
	if len(got) != n {
		t.Fatalf("pfor=%v want=%d got=%d", pfor, n, len(got))
	}
	seen := make(map[uint64]bool, len(got))
	for _, v := range got {
		seen[v] = true
	}
	for i := 1; i <= n; i++ {
		if !seen[uint64(i)] {
			t.Fatalf("pfor=%v 缺失 id=%d", pfor, i)
		}
	}
}

// TestCSRDirID 验证目录位（IsDirMask=1<<63）在 csrID/csrExpand 里能原样往返，
// 且目录节点真的能查得到 —— 这是 1M 实测里"少 2000 个目录"的直接回归点。
func TestCSRDirID(t *testing.T) {
	for _, id := range []uint64{0, 1, 51, 1<<31 - 1, IsDirMask, IsDirMask | 1, IsDirMask | 8000} {
		v, ok := csrID(id)
		if !ok {
			t.Fatalf("id=%d 被 csrID 拒绝", id)
		}
		if got := csrExpand(v); got != id {
			t.Fatalf("往返不一致 id=%d got=%d", id, got)
		}
	}
	csr := newCSRIndex(os.Getenv("PFOR") != "0")
	for i := 0; i < 100; i++ {
		if v, ok := csrID(uint64(i) | IsDirMask); ok {
			csr.add("部", v)
		}
		if v, ok := csrID(uint64(1000 + i)); ok {
			csr.add("部", v)
		}
	}
	csr.freeze()
	got := csr.search([]string{"部"})
	dirs, files := 0, 0
	for _, id := range got {
		if id&IsDirMask != 0 {
			dirs++
		} else {
			files++
		}
	}
	if len(got) != 200 || dirs != 100 || files != 100 {
		t.Fatalf("want 200(100 目录/100 文件) got %d(%d/%d)", len(got), dirs, files)
	}
}
