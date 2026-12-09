package main

import (
	"encoding/json"
	"fmt"
	"sync"
	"time"

	gojson "github.com/goccy/go-json"
	jsoniter "github.com/json-iterator/go"
)

type ListItem struct {
	ID          uint64 `json:"id"`
	Name        string `json:"name"`
	Path        string `json:"path"`
	Size        int64  `json:"size"`
	ModTime     int64  `json:"modTime"`
	ModTimeText string `json:"modTimeText"`
	IsDir       bool   `json:"isDir"`
	Invalid     bool   `json:"invalid"`
}

type ListRes struct {
	Items []ListItem `json:"items"`
	Total int        `json:"total"`
}

type Response struct {
	Status  int         `json:"status"`
	Message string      `json:"message"`
	Data    interface{} `json:"data,omitempty"`
}

func build(n int) Response {
	items := make([]ListItem, n)
	for i := range items {
		items[i] = ListItem{
			ID:          uint64(i + 1),
			Name:        "2026年度甲方乙方合作协议书补充条款_000123.docx",
			Path:        "/data/合同/2026年度甲方乙方合作协议书补充条款_000123.docx",
			Size:        20480 + int64(i),
			ModTime:     1765200000,
			ModTimeText: "2026-12-08 08:00:00",
			IsDir:       false,
		}
	}
	return Response{Status: 200, Message: "", Data: ListRes{Items: items, Total: n}}
}

func bench(name string, n int, round int, fn func(Response) ([]byte, error)) float64 {
	r := build(n)
	// 预热
	for i := 0; i < 50; i++ {
		if _, err := fn(r); err != nil {
			panic(err)
		}
	}
	start := time.Now()
	var wg sync.WaitGroup
	for g := 0; g < 4; g++ {
		wg.Add(1)
		go func() {
			defer wg.Done()
			for i := 0; i < round/4; i++ {
				if _, err := fn(r); err != nil {
					panic(err)
				}
			}
		}()
	}
	wg.Wait()
	per := float64(time.Since(start).Microseconds()) / float64(round)
	b, _ := fn(r)
	fmt.Printf("%-14s n=%4d  %7.1f µs/次  %6d bytes\n", name, n, per, len(b))
	return per
}

func main() {
	var mu sync.Mutex
	_ = mu
	for _, n := range []int{10, 100, 1000} {
		bench("encoding/json", n, 2000, func(r Response) ([]byte, error) { return json.Marshal(r) })
		bench("jsoniter", n, 2000, func(r Response) ([]byte, error) { return jsoniter.Marshal(r) })
		bench("go-json", n, 2000, func(r Response) ([]byte, error) { return gojson.Marshal(r) })
		fmt.Println()
	}
}
