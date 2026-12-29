//go:build !windows

package main

// 非 Windows 仅用于开发/测试：不做空间检查（返回最大值）。
func availableDiskSpace(dir string) (uint64, error) {
	return ^uint64(0), nil
}
