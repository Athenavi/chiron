//go:build windows

package main

import (
	"errors"
	"syscall"
	"unsafe"
)

var (
	kernel32         = syscall.NewLazyDLL("kernel32.dll")
	procCreateMutexW = kernel32.NewProc("CreateMutexW")
)

const errorAlreadyExists syscall.Errno = 183

// instanceLock 用命名 Windows mutex 保证同一时刻只有一个 chiron-updater 在替换安装目录。
// 进程退出/崩溃时由内核自动释放，不存在残留锁文件的问题。
type instanceLock struct {
	handle syscall.Handle
}

func acquireUpdaterInstanceLock() (*instanceLock, error) {
	name, err := syscall.UTF16PtrFromString(`Local\ChironUpdater`)
	if err != nil {
		return nil, err
	}
	r1, _, callErr := procCreateMutexW.Call(0, 0, uintptr(unsafe.Pointer(name)))
	if r1 == 0 {
		if errno, ok := callErr.(syscall.Errno); ok && errno != 0 {
			return nil, errno
		}
		return nil, errors.New("create-mutex-failed")
	}
	if errno, ok := callErr.(syscall.Errno); ok && errno == errorAlreadyExists {
		_ = syscall.CloseHandle(syscall.Handle(r1))
		return nil, errors.New("updater-already-running")
	}
	return &instanceLock{handle: syscall.Handle(r1)}, nil
}

func (l *instanceLock) Release() {
	if l != nil && l.handle != 0 {
		_ = syscall.CloseHandle(l.handle)
		l.handle = 0
	}
}
