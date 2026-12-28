//go:build !windows

package main

// isTransientFSError 非 Windows 平台不做占用类重试（POSIX rename/remove 不会被文件锁阻塞）。
func isTransientFSError(err error) bool {
	return false
}
