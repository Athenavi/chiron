package main

import "time"

// fsRetryDelays 与 update-incremental.cjs 的 DEFAULT_RENAME_RETRY_DELAYS_MS 保持同一退避序列。
// 变量形式仅用于测试注入更短等待，生产代码不修改。
var fsRetryDelays = []time.Duration{
	50 * time.Millisecond,
	100 * time.Millisecond,
	200 * time.Millisecond,
	400 * time.Millisecond,
	800 * time.Millisecond,
	time.Second,
	time.Second,
}

// retryTransient 对占用类错误（Windows 上杀软扫描、索引服务或残留子进程持锁）按退避序列重试；
// 其他错误立即返回。替换、删除与回滚落盘点都走这里。
func retryTransient(op func() error) error {
	var err error
	for attempt := 0; ; attempt++ {
		err = op()
		if err == nil || !isTransientFSError(err) || attempt >= len(fsRetryDelays) {
			return err
		}
		time.Sleep(fsRetryDelays[attempt])
	}
}
