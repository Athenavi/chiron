package api

// ── #10：授权 state 的存储后端 ──────────────────────────────────────────────
//
// state 是「这次回调属于哪个用户/插件」的一次性凭据，10 分钟过期、用后即删。
//
// 两种后端：
//   * Redis（多副本部署）：回调可能落在**另一副本**，文件存储在那里查不到 state，
//     表现为"授权明明成功了却提示状态不存在"。Redis 天然共享。
//   * 本地文件（单机部署 / 未配置 Redis）：与历史行为完全一致。
//
// 关键语义是 `take` 必须**原子消费**：裸 GET + DEL 会让两个并发回调都读到同一
// state，等于把一次 code 变成两次可用。Redis 侧用 Lua 单命令完成取出并删除。

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"log/slog"
	"time"

	"github.com/redis/go-redis/v9"

	"github.com/JulyZ0/chiron-desktop/internal/db"
)

// oauthStateStore 是 state → 归属映射的存储。实现方负责过期与一次性消费。
type oauthStateStore interface {
	put(state string, entry oauthPendingEntry) error
	take(state string) (oauthPendingEntry, bool)
}

// oauthStateKey 给 state 加统一前缀；state 本身是随机串，不会与别的键冲突。
func oauthStateKey(state string) string {
	return db.RedisKey("oauth:state:" + state)
}

// oauthStateRedis 是 state 后端实际用到的 Redis 能力。
//
// 刻意窄于 db.RedisClient：依赖面越小越好测（假实现只需两个方法），也让「这里
// 只用到 SET 与一段 Lua」这件事写在类型上。
type oauthStateRedis interface {
	Do(ctx context.Context, args ...interface{}) *redis.Cmd
	Eval(ctx context.Context, script string, keys []string, args ...interface{}) *redis.Cmd
}

// ── Redis 后端 ─────────────────────────────────────────────────────────

type redisOAuthStateStore struct {
	client oauthStateRedis
}

func (s redisOAuthStateStore) put(state string, entry oauthPendingEntry) error {
	encoded, err := json.Marshal(entry)
	if err != nil {
		return err
	}
	// TTL 由 Redis 兜底：用户点了授权却不回跳是常态，不清会无限增长。
	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()
	// NX：state 是随机串，同名意味着重复投递或碰撞 —— 静默覆盖会让先到的那次
	// 回调拿到后写的归属。宁可报错让 begin 返回 500，也不要错误地放行。
	// SET 带 NX 且键已存在时返回 nil bulk reply，go-redis 表现为 redis.Nil。
	_, err = s.client.Do(ctx, "SET", oauthStateKey(state), encoded, "NX", "EX", int(oauthStateTTL.Seconds())).Text()
	if err != nil {
		if errors.Is(err, redis.Nil) {
			return fmt.Errorf("oauth state already exists")
		}
		return err
	}
	return nil
}

func (s redisOAuthStateStore) take(state string) (oauthPendingEntry, bool) {
	// GETDEL 需要 Redis 6.2+；用 Lua 表达同样语义，兼容更老的部署。
	const script = `
local v = redis.call('GET', KEYS[1])
if v then redis.call('DEL', KEYS[1]) end
return v
`
	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()
	raw, err := s.client.Eval(ctx, script, []string{oauthStateKey(state)}).Text()
	if err != nil {
		if errors.Is(err, redis.Nil) {
			// 键不存在：state 无效、已过期，或已被别的副本消费掉。
			return oauthPendingEntry{}, false
		}
		// 真故障（连接断开、超时）。必须留痕 —— 否则运维只会看到"授权状态不存在"，
		// 把一次 Redis 事故误诊成用户操作问题。
		slog.Warn("mcp oauth: failed to read state from redis", "error", err)
		return oauthPendingEntry{}, false
	}
	var entry oauthPendingEntry
	if json.Unmarshal([]byte(raw), &entry) != nil {
		return oauthPendingEntry{}, false
	}
	// TTL 已保证过期项读不到；这里再判一次，防手工写入的脏数据。
	if entry.ExpiresAt <= time.Now().Unix() {
		return oauthPendingEntry{}, false
	}
	return entry, true
}

// ── 文件后端（历史行为）────────────────────────────────────────────────

type fileOAuthStateStore struct {
	h *PluginHandler
}

func (s fileOAuthStateStore) put(state string, entry oauthPendingEntry) error {
	return s.h.putOAuthStateFile(state, entry)
}

func (s fileOAuthStateStore) take(state string) (oauthPendingEntry, bool) {
	return s.h.takeOAuthStateFile(state)
}

// stateStore 选后端。每次现算而不缓存：Redis 可能在启动后才连上（或测试里中途
// 注入），现算能立刻切过去，而这次判断只是一次指针读取。
func (h *PluginHandler) stateStore() oauthStateStore {
	if db.Redis != nil {
		return redisOAuthStateStore{client: db.Redis}
	}
	return fileOAuthStateStore{h: h}
}

// putOAuthState / takeOAuthState 是唯一对外入口，后端由 stateStore() 决定。
func (h *PluginHandler) putOAuthState(state string, entry oauthPendingEntry) error {
	return h.stateStore().put(state, entry)
}

func (h *PluginHandler) takeOAuthState(state string) (oauthPendingEntry, bool) {
	return h.stateStore().take(state)
}
