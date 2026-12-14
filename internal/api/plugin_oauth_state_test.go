package api

// ── #10：state 存储后端的用例 ───────────────────────────────────────────────
//
// 本机没有 Redis，`db.Redis` 为 nil，所有端到端用例都走文件后端 —— 那意味着
// 「多副本下 state 能被另一副本消费」这条核心收益没有任何断言守着。这里用假
// 实现直接钉住 Redis 后端的语义，尤其是**一次性**：裸 GET + DEL 会让两个并发
// 回调都成功，等于把一次 code 变成两次可用。

import (
	"context"
	"sync"
	"testing"
	"time"

	"github.com/redis/go-redis/v9"

	"github.com/JulyZ0/chiron-desktop/internal/db"
)

// fakeOAuthStateRedis 只实现后端真正用到的两个命令。
type fakeOAuthStateRedis struct {
	mu      sync.Mutex
	data    map[string]string
	doErr   error
	evalErr error
}

func newFakeOAuthStateRedis() *fakeOAuthStateRedis {
	return &fakeOAuthStateRedis{data: map[string]string{}}
}

func (f *fakeOAuthStateRedis) Do(ctx context.Context, args ...interface{}) *redis.Cmd {
	cmd := redis.NewCmd(ctx)
	f.mu.Lock()
	defer f.mu.Unlock()
	if f.doErr != nil {
		cmd.SetErr(f.doErr)
		return cmd
	}
	// SET key value NX EX n
	key, _ := args[1].(string)
	value, _ := args[2].([]byte)
	if _, exists := f.data[key]; exists {
		// go-redis 把 nil bulk reply 报成 redis.Nil。
		cmd.SetErr(redis.Nil)
		return cmd
	}
	f.data[key] = string(value)
	cmd.SetVal("OK")
	return cmd
}

func (f *fakeOAuthStateRedis) Eval(ctx context.Context, _ string, keys []string, _ ...interface{}) *redis.Cmd {
	cmd := redis.NewCmd(ctx)
	f.mu.Lock()
	defer f.mu.Unlock()
	if f.evalErr != nil {
		cmd.SetErr(f.evalErr)
		return cmd
	}
	value, ok := f.data[keys[0]]
	if !ok {
		cmd.SetErr(redis.Nil)
		return cmd
	}
	delete(f.data, keys[0])
	cmd.SetVal(value)
	return cmd
}

func (f *fakeOAuthStateRedis) size() int {
	f.mu.Lock()
	defer f.mu.Unlock()
	return len(f.data)
}

func validEntry() oauthPendingEntry {
	return oauthPendingEntry{
		UserID:    "u1",
		Name:      "remote",
		ExpiresAt: time.Now().Add(time.Minute).Unix(),
	}
}

// state 必须一次性：第二次 take 拿不到，且键已从 Redis 消失。
func TestRedisOAuthStateTakeIsOneShot(t *testing.T) {
	backend := newFakeOAuthStateRedis()
	store := redisOAuthStateStore{client: backend}

	if err := store.put("st-1", validEntry()); err != nil {
		t.Fatalf("put 失败：%v", err)
	}
	entry, ok := store.take("st-1")
	if !ok {
		t.Fatal("首次 take 必须成功")
	}
	if entry.UserID != "u1" || entry.Name != "remote" {
		t.Fatalf("取回的归属不对：%+v", entry)
	}
	if _, ok := store.take("st-1"); ok {
		t.Fatal("state 重放必须失败")
	}
	if backend.size() != 0 {
		t.Fatalf("消费后键应已删除，剩余 %d", backend.size())
	}
}

// 已存在的 state 不能再写：静默覆盖会让先到的回调拿到后写的归属。
func TestRedisOAuthStatePutRejectsDuplicate(t *testing.T) {
	backend := newFakeOAuthStateRedis()
	store := redisOAuthStateStore{client: backend}

	if err := store.put("st-1", validEntry()); err != nil {
		t.Fatalf("首次 put 失败：%v", err)
	}
	if err := store.put("st-1", validEntry()); err == nil {
		t.Fatal("同名 state 重复写入必须报错")
	}
}

// TTL 正常会挡住过期项；这里覆盖的是「手工写入的脏数据」那条防御分支。
func TestRedisOAuthStateRejectsExpiredEntry(t *testing.T) {
	backend := newFakeOAuthStateRedis()
	store := redisOAuthStateStore{client: backend}

	if err := store.put("st-old", oauthPendingEntry{
		UserID:    "u1",
		Name:      "remote",
		ExpiresAt: time.Now().Add(-time.Minute).Unix(),
	}); err != nil {
		t.Fatalf("put 失败：%v", err)
	}
	if _, ok := store.take("st-old"); ok {
		t.Fatal("过期 state 必须失败")
	}
}

// Redis 故障不能伪装成「state 无效」：返回 false 但必须走告警分支，而不是
// 悄悄当成过期。这里只断言不 panic 且不放行。
func TestRedisOAuthStateTakeFailsClosedOnError(t *testing.T) {
	backend := newFakeOAuthStateRedis()
	backend.evalErr = context.DeadlineExceeded
	store := redisOAuthStateStore{client: backend}

	if _, ok := store.take("st-1"); ok {
		t.Fatal("Redis 故障时必须拒绝，不能放行")
	}
	failing := redisOAuthStateStore{client: &fakeOAuthStateRedis{data: map[string]string{}, doErr: context.DeadlineExceeded}}
	if err := failing.put("st-1", validEntry()); err == nil {
		t.Fatal("Redis 写入故障必须冒泡给调用方（begin 要返回 500）")
	}
}

// 没有 Redis 的单机部署必须继续用文件后端 —— 换后端不能让既有安装功能倒退。
func TestOAuthStateStoreFallsBackToFileWithoutRedis(t *testing.T) {
	previous := db.Redis
	db.Redis = nil
	t.Cleanup(func() { db.Redis = previous })

	h := &PluginHandler{dataDir: t.TempDir()}
	if _, ok := h.stateStore().(fileOAuthStateStore); !ok {
		t.Fatalf("无 Redis 时应选文件后端，实际 %T", h.stateStore())
	}
}
