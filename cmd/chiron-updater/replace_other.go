//go:build !windows

package main

import "os"

// replaceTarget 在非 Windows 平台退化为普通 rename（POSIX 上 rename 本身即是原子的）。
func replaceTarget(tmp, target string) error {
	return os.Rename(tmp, target)
}
