package main

import (
	"fmt"
	"os"
	"runtime"
	"strings"
	"time"
)

type FileNode struct {
	ID       uint64
	ParentID uint64

	Size      int64
	ModTime   int64
	ModTimeNs int64
	Invalid   bool

	NameOff uint64
	NameLen uint16
	PathOff uint64
	PathLen uint16
}

const N = 1000000
const DIRS = 2000

var mots = []string{"合同", "协议", "报告", "总结", "计划", "方案", "预算", "决算", "发票", "凭证",
	"会议纪要", "通知", "公告", "申请", "审批", "流程", "规范", "制度", "手册", "模板",
	"甲方", "乙方", "丙方", "供应商", "客户", "员工", "部门", "财务", "人事", "行政",
	"技术", "研发", "测试", "运维", "产品", "运营", "市场", "销售", "采购", "库存"}
var exts = []string{".docx", ".xlsx", ".pdf", ".txt", ".pptx"}

func genPath(i int) (dir, name, full string) {
	d := i / (N / DIRS)
	dir = fmt.Sprintf("/mnt/sfs/root1/部门%03d_%s", d, mots[d%len(mots)])
	var b strings.Builder
	b.WriteString(mots[i%len(mots)])
	b.WriteString(mots[(i/7)%len(mots)])
	b.WriteString(mots[(i/13)%len(mots)])
	b.WriteString(fmt.Sprintf("_%05d", i))
	b.WriteString(exts[i%len(exts)])
	name = b.String()
	return dir, name, dir + "/" + name
}

func hashStr(s string) uint64 {
	var h uint64 = 14695981039346656037
	for i := 0; i < len(s); i++ {
		h ^= uint64(s[i])
		h *= 1099511628211
	}
	return h
}

var sink any

func main() {
	mode := "a"
	if len(os.Args) > 1 {
		mode = os.Args[1]
	}
	t0 := time.Now()
	buf := make([]byte, 0, N*80)
	var nodes map[uint64]FileNode
	var vec []FileNode
	var pm, ph map[uint64]uint64
	var tree map[uint64]map[uint64]struct{}

	if mode == "a" {
		nodes = make(map[uint64]FileNode, N)
		pm = make(map[uint64]uint64, N)
		ph = make(map[uint64]uint64, N)
		if mode2 := os.Getenv("TREE"); mode2 == "1" {
			tree = make(map[uint64]map[uint64]struct{}, DIRS)
		}
	} else {
		vec = make([]FileNode, N)
		pm = make(map[uint64]uint64, N)
	}

	for i := 0; i < N; i++ {
		dir, name, full := genPath(i)
		off := uint64(len(buf))
		buf = append(buf, full...)
		n := FileNode{ID: uint64(i), ParentID: uint64(i / (1)),
			Size: int64(i % 4096), ModTime: 1700000000, ModTimeNs: 1700000000123456789,
			NameOff: off + uint64(len(dir)+1), NameLen: uint16(len(name)),
			PathOff: off, PathLen: uint16(len(full))}
		if mode == "a" {
			nodes[uint64(i)] = n
			pm[hashStr(full)] = uint64(i)
			ph[hashStr(full)^1] = uint64(i)
			if tree != nil {
				p := uint64(i / (N / DIRS))
				if tree[p] == nil {
					tree[p] = make(map[uint64]struct{}, N/DIRS)
				}
				tree[p][uint64(i)] = struct{}{}
			}
		} else {
			vec[i] = n
			pm[hashStr(full)] = uint64(i)
		}
	}

	runtime.GC()
	runtime.GC()
	var m runtime.MemStats
	runtime.ReadMemStats(&m)
	sink = nodes
	if sink == nil {
		sink = vec
	}
	fmt.Printf("模式=%s tree=%s HeapAlloc=%3dMB Sys=%3dMB 池len=%dMB 池cap=%dMB 耗时=%v\n",
		mode, os.Getenv("TREE"), m.HeapAlloc>>20, m.Sys>>20, len(buf)>>20, cap(buf)>>20, time.Since(t0).Round(time.Millisecond))
	_ = ph
	_ = tree
}
