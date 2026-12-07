package main

import (
	"context"
	"os"
	"os/signal"
	"syscall"
	"time"
)

// getNextRunTime 计算下一个执行时间（每天指定时刻）
func getNextRunTime(hour, minute, second int) time.Time {
	now := time.Now()

	// 构造今天的执行时间
	next := time.Date(now.Year(), now.Month(), now.Day(), hour, minute, second, 0, now.Location())

	// 如果今天的执行时间已经过了，就设置为明天
	if now.After(next) || now.Equal(next) {
		next = next.Add(24 * time.Hour)
	}

	return next
}

// StartPersistenceTask 开启持久化守护任务
func (f *FileSystemIndex) StartPersistenceTask(ctx context.Context, storagePath string) {
	// 1. 计算到下一个凌晨3点的时间间隔
	nextRun := getNextRunTime(3, 0, 0)
	saveTimer := time.NewTimer(time.Until(nextRun))
	defer saveTimer.Stop()

	// 2. 监听系统中断信号 (Ctrl+C 或 kill)
	sigChan := make(chan os.Signal, 1)
	signal.Notify(sigChan, os.Interrupt, syscall.SIGTERM)

	logger.Info("持久化守护协程已启动，下次执行时间: ", nextRun.Format("2006-01-02 15:04:05"))

	for {
		func() {
			defer safeRecover("StartPersistenceTask")
			select {
			case <-saveTimer.C:
				// 清理无用字节块
				logger.Infof("执行定时清理无用字节块...")
				Store.Compact()

				// 清理超过保留天数的删除历史
				cleanupHistory()

				// 定时保存
				logger.Infof("执行定时自动保存...")
				CheckAndCheckpoint()

				// 重置定时器到下一个凌晨3点
				nextRun = getNextRunTime(3, 0, 0)
				saveTimer.Reset(time.Until(nextRun))
				logger.Info("下次执行时间: ", nextRun.Format("2006-01-02 15:04:05"))

			case sig := <-sigChan:
				Cancel.Store(true)
				// 捕获到退出信号
				logger.Infof("收到信号 [%v]，正在执行安全退出前的数据保存...", sig)
				start := time.Now()

				// 优先写增量：退出时不必重写整个索引。
				// 固化失败时 WAL 会保留，下次启动重放即可。
				CheckpointNow("收到退出信号")
				closeHistory()
				ngramDBClose()

				logger.Infof("数据已安全持久化，耗时: %v", time.Since(start))
				os.Exit(0)

			case <-ctx.Done():
				// 如果父 context 被取消（用于程序内部逻辑退出）
				CheckpointNow("context 取消")
				closeHistory()
				ngramDBClose()
				return
			}
		}()
		if ctx.Err() != nil {
			return
		}
	}
}
