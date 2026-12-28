//go:build windows

package main

import (
	"errors"
	"syscall"
)

const (
	errAccessDeniedWin  syscall.Errno = 5
	errSharingViolation syscall.Errno = 32
	errLockViolation    syscall.Errno = 33
)

// isTransientFSError 识别 Windows 上因文件被占用导致的瞬时错误：
// ACCESS_DENIED / SHARING_VIOLATION / LOCK_VIOLATION，可透过 *os.LinkError 等包装。
func isTransientFSError(err error) bool {
	var errno syscall.Errno
	if !errors.As(err, &errno) {
		return false
	}
	switch errno {
	case errAccessDeniedWin, errSharingViolation, errLockViolation:
		return true
	}
	return false
}
