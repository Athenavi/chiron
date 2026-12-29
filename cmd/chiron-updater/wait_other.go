//go:build !windows

package main

import (
	"errors"
	"syscall"
	"time"
)

// waitForProcessExit 等待 pid 退出，最多等待 timeout（非 Windows 仅用于开发/测试）。
func waitForProcessExit(pid int, timeout time.Duration) error {
	if pid <= 0 {
		return nil
	}
	deadline := time.Now().Add(timeout)
	for {
		err := syscall.Kill(pid, 0)
		if errors.Is(err, syscall.ESRCH) {
			return nil
		}
		if errors.Is(err, syscall.EPERM) {
			// 进程存在但无权限发信号：视为仍在运行，等超时
		} else if err != nil {
			return err
		}
		if time.Now().After(deadline) {
			return errors.New("wait-timeout")
		}
		time.Sleep(100 * time.Millisecond)
	}
}
