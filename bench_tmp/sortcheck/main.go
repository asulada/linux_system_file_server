package main

import (
	"cmp"
	"fmt"
	"math/rand"
	"slices"
	"sort"
)

type ListItem struct {
	ID      uint64
	Name    string
	Size    int64
	ModTime int64
}

type ChangeItem struct {
	ID      uint64
	Name    string
	ModTime int64
}

// ---------- file_tree.go 新实现 ----------
func sortListItemsNew(items []ListItem, sortBy, sortOrder int) {
	desc := sortOrder == 0
	slices.SortFunc(items, func(a, b ListItem) int {
		var c int
		switch sortBy {
		case 2:
			c = cmp.Compare(a.Size, b.Size)
		case 1:
			c = cmp.Compare(a.Name, b.Name)
		default:
			c = cmp.Compare(a.ModTime, b.ModTime)
		}
		if desc {
			c = -c
		}
		if c == 0 {
			if a.Name != b.Name {
				return cmp.Compare(a.Name, b.Name)
			}
			return cmp.Compare(a.ID, b.ID)
		}
		return c
	})
}

// ---------- file_tree.go 旧实现 ----------
func sortListItemsOld(items []ListItem, sortBy, sortOrder int) {
	desc := sortOrder == 0
	sort.Slice(items, func(i, j int) bool {
		a, b := &items[i], &items[j]
		var less, equal bool
		switch sortBy {
		case 2:
			less, equal = a.Size < b.Size, a.Size == b.Size
		case 1:
			less, equal = a.Name < b.Name, a.Name == b.Name
		default:
			less, equal = a.ModTime < b.ModTime, a.ModTime == b.ModTime
		}
		if equal {
			if a.Name != b.Name {
				return a.Name < b.Name
			}
			return a.ID < b.ID
		}
		if desc {
			return !less
		}
		return less
	})
}

// ---------- file_change.go ----------
func sortChangedNew(files []ChangeItem) {
	slices.SortFunc(files, func(a, b ChangeItem) int {
		if a.ModTime != b.ModTime {
			return cmp.Compare(b.ModTime, a.ModTime)
		}
		return cmp.Compare(b.ID, a.ID)
	})
}

func lessChangeItem(a, b ChangeItem) bool {
	if a.ModTime != b.ModTime {
		return a.ModTime < b.ModTime
	}
	return a.ID < b.ID
}

func sortChangedOld(files []ChangeItem) {
	sort.Slice(files, func(i, j int) bool { return lessChangeItem(files[j], files[i]) })
}

func idsOf[T any](xs []T, f func(T) uint64) []uint64 {
	out := make([]uint64, len(xs))
	for i, x := range xs {
		out[i] = f(x)
	}
	return out
}

func main() {
	rand.New(rand.NewSource(7))
	fail := 0

	// ListItem：故意让 ModTime/Name/Size 大量重复，压 tie-break
	base := make([]ListItem, 20000)
	for i := range base {
		base[i] = ListItem{
			ID:      uint64(i),
			Name:    fmt.Sprintf("文件%d", rand.Intn(50)),
			Size:    rand.Int63n(5) * 100,
			ModTime: int64(rand.Intn(8)),
		}
	}
	for _, sortBy := range []int{0, 1, 2} {
		for _, order := range []int{0, 1} {
			a := append([]ListItem(nil), base...)
			b := append([]ListItem(nil), base...)
			sortListItemsOld(a, sortBy, order)
			sortListItemsNew(b, sortBy, order)
			ia, ib := idsOf(a, func(x ListItem) uint64 { return x.ID }), idsOf(b, func(x ListItem) uint64 { return x.ID })
			if !slices.Equal(ia, ib) {
				fail++
				fmt.Printf("MISMATCH list sortBy=%d order=%d\n", sortBy, order)
			} else {
				fmt.Printf("OK list sortBy=%d order=%d  first5=%v\n", sortBy, order, ib[:5])
			}
		}
	}

	ch := make([]ChangeItem, 20000)
	for i := range ch {
		ch[i] = ChangeItem{ID: uint64(i), ModTime: int64(rand.Intn(6))}
	}
	a := append([]ChangeItem(nil), ch...)
	b := append([]ChangeItem(nil), ch...)
	sortChangedOld(a)
	sortChangedNew(b)
	ia, ib := idsOf(a, func(x ChangeItem) uint64 { return x.ID }), idsOf(b, func(x ChangeItem) uint64 { return x.ID })
	if !slices.Equal(ia, ib) {
		fail++
		fmt.Println("MISMATCH changed desc")
	} else {
		fmt.Printf("OK changed desc  first5=%v\n", ib[:5])
	}

	if fail > 0 {
		fmt.Printf("FAILED %d\n", fail)
	} else {
		fmt.Println("ALL EQUAL")
	}
}
