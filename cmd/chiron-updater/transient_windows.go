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
	// ERROR_UNABLE_TO_REMOVE_REPLACED：ReplaceFileW 在“被替换文件”被杀软扫描/索引器
	// 短暂占用时会返回 1175，同样属于可退避重试的占用类错误。
	errUnableToRemoveReplaced syscall.Errno = 1175
)

// isTransientFSError 识别 Windows 上因文件被占用导致的瞬时错误：
// ACCESS_DENIED / SHARING_VIOLATION / LOCK_VIOLATION / UNABLE_TO_REMOVE_REPLACED，
// 可透过 *os.LinkError 等包装。
func isTransientFSError(err error) bool {
	var errno syscall.Errno
	if !errors.As(err, &errno) {
		return false
	}
	switch errno {
	case errAccessDeniedWin, errSharingViolation, errLockViolation, errUnableToRemoveReplaced:
		return true
	}
	return false
}
