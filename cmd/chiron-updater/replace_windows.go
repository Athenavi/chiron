//go:build windows

package main

import (
	"errors"
	"os"
	"syscall"
	"unsafe"
)

var procReplaceFileW = kernel32.NewProc("ReplaceFileW")

const (
	replaceFileIgnoreMergeErrors = 0x00000002
	errorFileNotFoundWin         = 2
)

// replaceTarget 用 ReplaceFileW 把 tmp 原子替换到 target。
//
// 与 os.Rename 不同，ReplaceFileW 保留目标文件原有的 ACL、只读/隐藏属性与备用数据流：
// 否则替换后的文件会继承 staging（userData）目录的权限，在 IT 管理的机器上可能让
// 原本只有管理员可写/全体可读的文件权限被悄悄改变（或反过来放宽）。
// 目标不存在（首次安装该文件）时退回 os.Rename。
func replaceTarget(tmp, target string) error {
	err := replaceTargetW(tmp, target)
	if err == nil {
		return nil
	}
	if errors.Is(err, syscall.Errno(errorFileNotFoundWin)) || os.IsNotExist(err) {
		return os.Rename(tmp, target)
	}
	return err
}

func replaceTargetW(tmp, target string) error {
	replacement, err := syscall.UTF16PtrFromString(tmp)
	if err != nil {
		return err
	}
	replaced, err := syscall.UTF16PtrFromString(target)
	if err != nil {
		return err
	}
	r1, _, callErr := procReplaceFileW.Call(
		uintptr(unsafe.Pointer(replaced)),
		uintptr(unsafe.Pointer(replacement)),
		0,
		replaceFileIgnoreMergeErrors,
		0,
		0,
	)
	if r1 == 0 {
		if errno, ok := callErr.(syscall.Errno); ok && errno != 0 {
			return &os.LinkError{Op: "replace", Old: tmp, New: target, Err: errno}
		}
		return errors.New("replace-file-failed")
	}
	return nil
}
