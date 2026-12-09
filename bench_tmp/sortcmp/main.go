package main

import (
	"cmp"
	"fmt"
	"math/rand"
	"runtime"
	"slices"
	"sort"
	"sync"
	"time"
)

type ListItem struct {
	ID          uint64
	Name        string
	Path        string
	Size        int64
	ModTime     int64
	ModTimeText string
	IsDir       bool
	Invalid     bool
}

func gen(n int) []ListItem {
	items := make([]ListItem, n)
	for i := range items {
		items[i] = ListItem{
			ID:      uint64(i + 1),
			Name:    fmt.Sprintf("鏂囦欢%04d.docx", rand.Intn(n/2)),
			Path:    fmt.Sprintf("/data/鐩綍%02d/鏂囦欢%04d.docx", rand.Intn(50), i),
			Size:    rand.Int63n(1 << 20),
			ModTime: int64(1765200000 + rand.Intn(1000)),
		}
	}
	return items
}

func sortOld(items []ListItem) {
	sort.Slice(items, func(i, j int) bool {
		a, b := &items[i], &items[j]
		var less, equal bool
		less, equal = a.ModTime < b.ModTime, a.ModTime == b.ModTime
		if equal {
			if a.Name != b.Name {
				return a.Name < b.Name
			}
			return a.ID < b.ID
		}
		return less
	})
}

func sortNew(items []ListItem) {
	slices.SortFunc(items, func(a, b ListItem) int {
		c := cmp.Compare(a.ModTime, b.ModTime)
		if c == 0 {
			if a.Name != b.Name {
				return cmp.Compare(a.Name, b.Name)
			}
			return cmp.Compare(a.ID, b.ID)
		}
		return c
	})
}

func benchSort(name string, n, round int, fn func([]ListItem)) float64 {
	src := gen(n)
	dst := make([]ListItem, n)
	// 棰勭儹
	for i := 0; i < 20; i++ {
		copy(dst, src)
		fn(dst)
	}
	start := time.Now()
	var wg sync.WaitGroup
	for g := 0; g < 4; g++ {
		wg.Add(1)
		go func() {
			defer wg.Done()
			buf := make([]ListItem, n)
			for i := 0; i < round/4; i++ {
				copy(buf, src)
				fn(buf)
			}
		}()
	}
	wg.Wait()
	per := float64(time.Since(start).Microseconds()) / float64(round)
	fmt.Printf("%-16s n=%5d  %9.1f 碌s/娆n", name, n, per)
	return per
}

func allocBytes(n, round int, fn func([]ListItem)) float64 {
	src := gen(n)
	buf := make([]ListItem, n)
	for i := 0; i < 10; i++ {
		copy(buf, src)
		fn(buf)
	}
	var m0, m1 runtime.MemStats
	runtime.GC()
	runtime.ReadMemStats(&m0)
	for i := 0; i < round; i++ {
		copy(buf, src)
		fn(buf)
	}
	runtime.ReadMemStats(&m1)
	return float64(m1.TotalAlloc-m0.TotalAlloc) / float64(round)
}

func main() {
	for _, n := range []int{1000, 10000} {
		a := allocBytes(n, 2000, sortOld)
		b := allocBytes(n, 2000, sortNew)
		fmt.Printf("鍒嗛厤 n=%5d  sort.Slice=%8.0f B/娆? slices.SortFunc=%8.0f B/娆n\n", n, a, b)
	}
	for _, n := range []int{100, 1000, 10000, 100000} {
		a := benchSort("sort.Slice", n, 500, sortOld)
		b := benchSort("slices.SortFunc", n, 500, sortNew)
		fmt.Printf("  鈫?蹇?%.2f脳\n\n", a/b)
	}
}

