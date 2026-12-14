package api

import (
	"sync"
	"testing"
)

// 本地锁的注册表不能只增不减：项目增删频繁，泄漏会随运行时长线性增长。
func TestLocalGitLockReleasedWhenUnused(t *testing.T) {
	const id = "proj-leak-check"

	release, err := acquireLocalGitLock(id)
	if err != nil {
		t.Fatalf("首次抢锁应成功，得到 %v", err)
	}
	release()

	localGitLocksMu.Lock()
	_, stillThere := localGitLocks[id]
	localGitLocksMu.Unlock()
	if stillThere {
		t.Fatal("锁已完全释放，注册表里不该还留着这个项目")
	}
}

// 同一项目同一时刻只能有一个持有者。
func TestLocalGitLockExcludesConcurrentHolder(t *testing.T) {
	const id = "proj-exclusive"

	release, err := acquireLocalGitLock(id)
	if err != nil {
		t.Fatalf("首次抢锁应成功，得到 %v", err)
	}
	defer release()

	if _, err := acquireLocalGitLock(id); err != errGitWriteBusy {
		t.Fatalf("第二次抢锁应返回 errGitWriteBusy，得到 %v", err)
	}

	// 抢失败不能留下引用，否则释放后注册表会残留（refs 永远大于 0）。
	localGitLocksMu.Lock()
	entry := localGitLocks[id]
	refs := 0
	if entry != nil {
		refs = entry.refs
	}
	localGitLocksMu.Unlock()
	if refs != 1 {
		t.Fatalf("持有中应恰好 1 个引用（抢失败的不计入），实际 %d", refs)
	}
}

// 释放后可以重新获取，且不同项目互不阻塞。
func TestLocalGitLockReusableAfterRelease(t *testing.T) {
	const id = "proj-reuse"

	for i := 0; i < 3; i++ {
		release, err := acquireLocalGitLock(id)
		if err != nil {
			t.Fatalf("第 %d 轮抢锁失败：%v", i, err)
		}
		release()
	}

	releaseA, err := acquireLocalGitLock("proj-a")
	if err != nil {
		t.Fatalf("proj-a 抢锁失败：%v", err)
	}
	defer releaseA()
	releaseB, err := acquireLocalGitLock("proj-b")
	if err != nil {
		t.Fatalf("proj-b 应与 proj-a 无关，却抢不到：%v", err)
	}
	releaseB()
}

// 并发抢同一项目时，任意时刻至多一个成功；且全部结束后注册表必须清空。
func TestLocalGitLockConcurrentNoLeakAndNoDoubleHold(t *testing.T) {
	const id = "proj-concurrent"
	const workers = 64

	var (
		mu       sync.Mutex
		holders  int
		maxSeen  int
		acquired int
	)

	var wg sync.WaitGroup
	for i := 0; i < workers; i++ {
		wg.Add(1)
		go func() {
			defer wg.Done()
			release, err := acquireLocalGitLock(id)
			if err != nil {
				return // 被拒是正常结果
			}
			mu.Lock()
			holders++
			acquired++
			if holders > maxSeen {
				maxSeen = holders
			}
			mu.Unlock()

			mu.Lock()
			holders--
			mu.Unlock()
			release()
		}()
	}
	wg.Wait()

	if maxSeen > 1 {
		t.Fatalf("并发下出现 %d 个同时持有者，互斥被破坏", maxSeen)
	}
	if acquired == 0 {
		t.Fatal("64 个并发请求里一个都没抢到，锁实现可能有问题")
	}

	localGitLocksMu.Lock()
	_, stillThere := localGitLocks[id]
	localGitLocksMu.Unlock()
	if stillThere {
		t.Fatal("全部释放后注册表仍有残留，存在引用计数泄漏")
	}
}
