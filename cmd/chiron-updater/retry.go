package main

import "time"

// fsRetryDelays 与 update-incremental.cjs 的 DEFAULT_RENAME_RETRY_DELAYS_MS 保持同一退避序列。
// 总计约 14.5 秒：覆盖杀软扫描/索引服务短暂持锁（Windows 上常见 5~10 秒）的情况；
// 超过后立即回滚，而不是无限空等。变量形式仅用于测试注入更短等待，生产代码不修改。
var fsRetryDelays = []time.Duration{
	100 * time.Millisecond,
	200 * time.Millisecond,
	400 * time.Millisecond,
	800 * time.Millisecond,
	time.Second,
	1500 * time.Millisecond,
	2 * time.Second,
	2 * time.Second,
	2 * time.Second,
	2 * time.Second,
	2 * time.Second,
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
