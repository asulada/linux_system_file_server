package main

import (
	"fmt"
	"runtime"
)

func buildTree(dirs, per int) map[uint64]map[uint64]struct{} {
	tree := make(map[uint64]map[uint64]struct{}, dirs+8)
	for d := uint64(1); d <= uint64(dirs); d++ {
		set := make(map[uint64]struct{}, per)
		for i := 0; i < per; i++ {
			set[uint64(dirs)+d*1000+uint64(i)] = struct{}{}
		}
		tree[d] = set
	}
	return tree
}

// heapLive 在 keep 仍然可达的情况下取 HeapAlloc
func heapLive(keep any) uint64 {
	runtime.GC()
	runtime.GC()
	var m runtime.MemStats
	runtime.ReadMemStats(&m)
	runtime.KeepAlive(keep)
	return m.HeapAlloc
}

func main() {
	for _, c := range [][2]int{{2000, 500}, {100000, 10}} {
		tree := buildTree(c[0], c[1])
		entries := 0
		for _, set := range tree {
			entries += len(set)
		}
		used := heapLive(tree)
		var base uint64
		{
			empty := make(map[uint64]map[uint64]struct{}, 8)
			base = heapLive(empty)
			runtime.KeepAlive(empty)
		}
		fmt.Printf("目录=%-6d 每目录子项=%-4d 总条目=%d  TreeMap≈%.1f MB  %.1f B/条目  %.0f B/目录\n",
			c[0], c[1], entries, float64(used-base)/1024/1024,
			float64(used-base)/float64(entries), float64(used-base)/float64(c[0]))
	}
}
