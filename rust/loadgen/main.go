// 压测客户端：只测服务端，不受 Python GIL 影响。
//
// 为什么需要它：`pstress.py` 的读者是 8 个 Python 线程 + urllib + json，GIL 把请求
// 串行化，8 线程合计 671 次/s、每请求 12ms——那 11ms 全是客户端开销，把写侧优化
// 65% 也测不出来（服务端命中缓存实测 p50 0.25ms）。这里用 Go 的多协程 + keep-alive
// 连接池，口径为「同机、同关键词、同并发」。
//
// 用法（测试机上）：
//
//	./loadgen -base http://127.0.0.1:19102 -workers 8 -secs 20 -keys txt,xlsx,pdf,doc,合同,截图,日志
//	./loadgen -base http://127.0.0.1:19102 -workers 8 -secs 20 -churn /mnt/churn/root/churnbench -rate 1000
package main

import (
	"bytes"
	"encoding/json"
	"flag"
	"fmt"
	"io"
	"net/http"
	"os"
	"path/filepath"
	"sort"
	"strings"
	"sync"
	"sync/atomic"
	"time"
)

type loginReq struct {
	Name string `json:"name"`
	Pwd  string `json:"pwd"`
}

type loginRes struct {
	Data    string `json:"data"`
	Message string `json:"message"`
	Status  int    `json:"status"`
}

type searchReq struct {
	Key       []string `json:"key"`
	SortBy    int      `json:"sortBy"`
	SortOrder int      `json:"sortOrder"`
	Offset    int      `json:"offset"`
	Limit     int      `json:"limit"`
}

func mustDo(c *http.Client, r *http.Request, out interface{}) error {
	resp, err := c.Do(r)
	if err != nil {
		return err
	}
	defer resp.Body.Close()
	body, err := io.ReadAll(resp.Body)
	if err != nil {
		return err
	}
	if resp.StatusCode != 200 {
		return fmt.Errorf("http %d: %.120s", resp.StatusCode, body)
	}
	return json.Unmarshal(body, out)
}

func main() {
	base := flag.String("base", "http://127.0.0.1:19102", "服务地址")
	user := flag.String("user", "admin", "用户名")
	pass := flag.String("pass", "admin", "密码")
	workers := flag.Int("workers", 8, "并发读者数")
	secs := flag.Int("secs", 20, "采样时长（秒）")
	keys := flag.String("keys", "txt,xlsx,pdf,doc,合同,截图,日志", "关键词，逗号分隔（与 pstress 相同）")
	limit := flag.Int("limit", 20, "limit")
	churn := flag.String("churn", "", "写入目录（空=只读；给出则按 -rate 建/删文件制造 churn）")
	rate := flag.Int("rate", 1000, "churn 每秒新建文件数")
	flag.Parse()

	tr := &http.Transport{
		MaxIdleConns:        256,
		MaxIdleConnsPerHost: 256,
		IdleConnTimeout:     30 * time.Second,
		DisableCompression:  true,
	}
	client := &http.Client{Transport: tr, Timeout: 20 * time.Second}

	// 登录
	lb, _ := json.Marshal(loginReq{Name: *user, Pwd: *pass})
	req, _ := http.NewRequest("POST", *base+"/filess/login", bytes.NewReader(lb))
	req.Header.Set("Content-Type", "application/json")
	var lr loginRes
	if err := mustDo(client, req, &lr); err != nil {
		fmt.Fprintf(os.Stderr, "登录失败: %v\n", err)
		os.Exit(1)
	}
	if lr.Data == "" {
		fmt.Fprintf(os.Stderr, "登录未取到 token: %+v\n", lr)
		os.Exit(1)
	}
	token := lr.Data
	keyList := strings.Split(*keys, ",")

	var latMu sync.Mutex
	lat := make([]float64, 0, 1<<16)
	var q, errs int64

	stop := make(chan struct{})
	var wg sync.WaitGroup

	readOne := func(k string) {
		body, _ := json.Marshal(searchReq{Key: []string{k}, SortBy: 0, SortOrder: 0, Offset: 0, Limit: *limit})
		r, _ := http.NewRequest("POST", *base+"/filess/search", bytes.NewReader(body))
		r.Header.Set("token", token)
		r.Header.Set("Content-Type", "application/json")
		t0 := time.Now()
		var out map[string]interface{}
		err := mustDo(client, r, &out)
		ms := float64(time.Since(t0).Microseconds()) / 1000.0
		if err != nil {
			atomic.AddInt64(&errs, 1)
			return
		}
		atomic.AddInt64(&q, 1)
		latMu.Lock()
		lat = append(lat, ms)
		latMu.Unlock()
	}

	for w := 0; w < *workers; w++ {
		wg.Add(1)
		go func(w int) {
			defer wg.Done()
			i := w
			for {
				select {
				case <-stop:
					return
				default:
				}
				readOne(keyList[i%len(keyList)])
				i++
			}
		}(w)
	}

	// churn：按 rate 建文件，窗口 500 删最老，与 pstress.py 同口径
	if *churn != "" {
		wg.Add(1)
		go func() {
			defer wg.Done()
			_ = os.MkdirAll(*churn, 0o755)
			interval := time.Second / time.Duration(*rate)
			tick := time.NewTicker(interval)
			defer tick.Stop()
			var n int
			var ring []string
			for {
				select {
				case <-stop:
					return
				case <-tick.C:
					name := filepath.Join(*churn, fmt.Sprintf("c_%d_%s.docx", n, keyList[n%len(keyList)]))
					if err := os.WriteFile(name, []byte("x"), 0o644); err == nil {
						ring = append(ring, name)
						if len(ring) > 500 {
							_ = os.Remove(ring[0])
							ring = ring[1:]
						}
					}
					n++
				}
			}
		}()
	}

	time.Sleep(time.Duration(*secs) * time.Second)
	close(stop)
	wg.Wait()

	latMu.Lock()
	sort.Float64s(lat)
	pick := func(p float64) float64 {
		if len(lat) == 0 {
			return 0
		}
		i := int(float64(len(lat)) * p)
		if i >= len(lat) {
			i = len(lat) - 1
		}
		return lat[i]
	}
	out := map[string]interface{}{
		"phase":     map[bool]string{true: "churn+query", false: "query"}[*churn != ""],
		"workers":   *workers,
		"secs":      *secs,
		"q":         atomic.LoadInt64(&q),
		"qps":       math(atomic.LoadInt64(&q), *secs),
		"err":       atomic.LoadInt64(&errs),
		"p50":       round(pick(0.50)),
		"p90":       round(pick(0.90)),
		"p95":       round(pick(0.95)),
		"p99":       round(pick(0.99)),
		"max":       round(pick(1.0)),
	}
	latMu.Unlock()
	b, _ := json.Marshal(out)
	fmt.Println(string(b))
}

func math(n int64, secs int) float64 {
	if secs <= 0 {
		return 0
	}
	return round(float64(n) / float64(secs))
}

func round(f float64) float64 {
	return float64(int(f*1000)) / 1000
}
