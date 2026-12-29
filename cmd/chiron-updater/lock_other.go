//go:build !windows

package main

// 非 Windows 仅用于开发/测试：没有命名 mutex，退化为不加锁。
type instanceLock struct{}

func acquireUpdaterInstanceLock() (*instanceLock, error) { return &instanceLock{}, nil }

func (l *instanceLock) Release() {}
