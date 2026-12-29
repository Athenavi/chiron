//go:build windows

package main

import (
	"errors"
	"syscall"
	"time"
)

const (
	processSynchronize   = 0x00100000
	waitObject0          = 0x00000000
	waitTimeoutCode      = 0x00000102
	waitFailedCode       = 0xffffffff
	errorInvalidParamWin = 87
)

// waitForProcessExit 等待 pid 退出，最多等待 timeout。
//   - 进程已不存在（OpenProcess 返回 ERROR_INVALID_PARAMETER）→ 立刻返回 nil；
//   - 等待超时或打不开进程（可能仍在运行）→ 返回错误，调用方不得继续更新。
func waitForProcessExit(pid int, timeout time.Duration) error {
	if pid <= 0 {
		return nil
	}
	deadline := time.Now().Add(timeout)
	for {
		handle, err := syscall.OpenProcess(processSynchronize, false, uint32(pid))
		if err != nil {
			if errors.Is(err, syscall.Errno(errorInvalidParamWin)) {
				return nil
			}
			if errors.Is(err, syscall.Errno(errAccessDeniedWin)) {
				// 权限不足无法打开进程：既不能确认它已经退出，也不该空等满 60 秒超时。
				return errors.New("wait-access-denied")
			}
			// 其他临时错误：继续轮询到超时
		} else {
			remaining := time.Until(deadline)
			if remaining <= 0 {
				_ = syscall.CloseHandle(handle)
				return errors.New("wait-timeout")
			}
			ms := uint32(remaining / time.Millisecond)
			if ms == 0 {
				ms = 1
			}
			event, waitErr := syscall.WaitForSingleObject(handle, ms)
			_ = syscall.CloseHandle(handle)
			if waitErr != nil {
				return waitErr
			}
			switch event {
			case waitObject0:
				return nil
			case waitTimeoutCode:
				return errors.New("wait-timeout")
			case waitFailedCode:
				return errors.New("wait-failed")
			}
		}
		if time.Now().After(deadline) {
			return errors.New("wait-timeout")
		}
		time.Sleep(100 * time.Millisecond)
	}
}
