package main

import (
	"net/http"
	_ "net/http/pprof"
	"os"
	"runtime"
	"strconv"
)

// init 允许通过 SFS_MEMRATE 调整堆采样粒度，默认保持运行时的 512 KB。
// 取精确的 inuse_space 构成时设 SFS_MEMRATE=1（每个对象都采样），
// 只适合短时间的测量进程，长期开启会显著拖慢分配路径。
func init() {
	if v := os.Getenv("SFS_MEMRATE"); v != "" {
		if n, err := strconv.Atoi(v); err == nil && n >= 1 {
			runtime.MemProfileRate = n
		}
	}
}

// startPprofDebug 只在设置了 SFS_PPROF 环境变量时，额外开一个本机回环的
// 调试端口（默认 127.0.0.1:6060），用于取堆快照分析内存构成。
// 不设变量时进程里没有任何 pprof 路由，线上不暴露。
func startPprofDebug() {
	addr := os.Getenv("SFS_PPROF")
	if addr == "" {
		return
	}
	if addr == "1" {
		addr = "127.0.0.1:6060"
	}
	go func() {
		logger.Infow("pprof 调试端口已启动", "地址", addr, "采样粒度", runtime.MemProfileRate)
		if err := http.ListenAndServe(addr, nil); err != nil {
			logger.Warnw("pprof 调试端口启动失败", "error", err)
		}
	}()
}
