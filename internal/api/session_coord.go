package api

import (
	"context"
	"errors"
	"log/slog"
	"strings"
	"sync"
	"time"

	"github.com/Athenavi/chiron/internal/db"
)

// ── Agent 跨实例协调 ─────────────────────────────────────────────
//
// 多网关实例下 agent 任务的"同一 session 防重"与"取消"原依赖进程内
// sessionCancels(仅单实例有效)。这里补齐:
//  1. 同 session Redis 运行锁(agent:run-lock:<sid>,SET NX + TTL),杜绝重复执行;
//  2. 取消经 Redis 广播(agent:cancel),持有该 session 的实例执行真实取消。
// Redis 不可用时均兑底为本地行为并告警(与 SharedSemaphore 一致)。
//
// 批 E2（run 锁可恢复性）：
//   - 锁值改为每次 run 的唯一 token(调用方生成),release 用 Lua compare-and-del
//     (防旧 run 误删新 run 的锁);
//   - TTL 收紧为 5min,持有者通过 RefreshSessionRunLock 每 60s 续期;
//     实例崩溃后锁在 ≤5min 自动过期,同一 session 可重试(历史消息已持久化);
//   - 续期同样校验 token,防止已易主的锁被旧持有者无限续期。

var (
	agentRunLockPrefix = db.RedisKey("agent:run-lock:")
	agentCancelChannel = db.RedisKey("agent:cancel")
)

const (
	agentRunLockTTL = 5 * time.Minute // 崩溃后锁自动过期上限;持有者 60s 心跳续期
	// sessionRunLockHeartbeat 续期间隔（TTL 的 1/5）。任何长于一分钟的 run 都必须续期，
	// 否则锁会在运行中途过期、同一会话被另一个请求/实例重新抢占 ⇒ 两个 runtime 并发跑。
	sessionRunLockHeartbeat = 60 * time.Second
)

const sessionRunLockAcquireLua = `
if redis.call('SET', KEYS[1], ARGV[1], 'NX', 'EX', ARGV[2]) then
  return 1
end
return 0
`

// sessionRunLockRenewLua 单脚本原子的"探测+续期"：
// 1=仍属本 token 且已续期，-1=键已不存在，0=已被其它 token 持有。
// 续期与夺回都基于这个三态判定 —— **"键消失(可安全夺回)"与"已易主(必须停心跳)"必须区分**，
// 否则一次 Redis 抖动就会被当成"锁已易主"，心跳单向终止后锁在 TTL 中途过期，
// 而 run 仍在运行 ⇒ 同会话第二个 runtime 可以启动（正是这条机制要防的事）。
const sessionRunLockRenewLua = `
local v = redis.call('GET', KEYS[1])
if v == false then
  return -1
end
if v == ARGV[1] then
  redis.call('SET', KEYS[1], ARGV[1], 'EX', ARGV[2])
  return 1
end
return 0
`

// sessionRunLockReclaimLua 夺回一把**已消失**的锁（NX，绝不覆盖活人的锁）。
const sessionRunLockReclaimLua = `
return redis.call('SET', KEYS[1], ARGV[1], 'NX', 'EX', ARGV[2]) and 1 or 0
`

const sessionRunLockReleaseLua = `
if redis.call('GET', KEYS[1]) == ARGV[1] then
  return redis.call('DEL', KEYS[1])
end
return 0
`

var errRedisUnavailable = errors.New("redis unavailable")

// AcquireSessionRunLock 为 session 抢占跨实例运行锁（原子 SET NX + TTL）。
// runToken 必须为本次 run 的唯一标识（由调用方生成，如 userID+随机 hex），
// 用于续期与释放时的归属校验，避免旧 run 误删/续期新 run 的锁。
// 返回：release（Redis 获锁时非 nil，任务结束/取消必须调用）、ok=是否持有、
// err!=nil 表示 Redis 不可用——调用方应兑底为进程内 sessionCancels。
func AcquireSessionRunLock(ctx context.Context, sessionID, runToken string) (release func(), ok bool, err error) {
	if db.Redis == nil {
		return nil, false, errRedisUnavailable
	}
	key := agentRunLockPrefix + sessionID
	res := db.Redis.Eval(ctx, sessionRunLockAcquireLua,
		[]string{key}, runToken, int(agentRunLockTTL.Seconds()))
	if resErr := res.Err(); resErr != nil {
		return nil, false, resErr
	}
	n, _ := res.Int()
	if n != 1 {
		return nil, false, nil // 已被其它实例持有（同 session 正在运行）
	}
	var once sync.Once
	return func() {
		once.Do(func() {
			_ = releaseSessionRunLock(context.Background(), key, runToken)
		})
	}, true, nil
}

// 返回三态："renewed"=续期成功（含夺回已消失的锁），"lost"=锁已被其它 token 持有，
// err != nil 表示 Redis 瞬时故障 —— 归属未知，调用方应重试而非停心跳。
// 夺回只可能发生在"键不存在"时（NX），所以并发新 run 已持锁的场合绝不抢锁。
func RefreshSessionRunLock(ctx context.Context, sessionID, runToken string) (state string, err error) {
	if db.Redis == nil {
		return "lost", errRedisUnavailable
	}
	key := agentRunLockPrefix + sessionID
	res := db.Redis.Eval(ctx, sessionRunLockRenewLua,
		[]string{key}, runToken, int(agentRunLockTTL.Seconds()))
	if resErr := res.Err(); resErr != nil {
		return "lost", resErr
	}
	n, convErr := res.Int()
	if convErr != nil {
		return "lost", convErr
	}
	switch n {
	case 1:
		return "renewed", nil
	case -1:
		// 锁消失（心跳曾中断 / Redis 抖动后 TTL 到期）：run 仍存活时夺回。
		rec := db.Redis.Eval(ctx, sessionRunLockReclaimLua,
			[]string{key}, runToken, int(agentRunLockTTL.Seconds()))
		if rec.Err() != nil {
			return "lost", rec.Err()
		}
		if got, _ := rec.Int(); got == 1 {
			slog.Warn("session run lock was lost to expiry and has been reclaimed",
				"session_id", sessionID)
			return "renewed", nil
		}
		return "lost", nil
	default:
		return "lost", nil
	}
}

// releaseSessionRunLock compare-and-del 释放（仅当锁仍属于本次 runToken）。
//
// ⚠️ 必须做 nil 检查：它与另外两个入口（Acquire / Refresh）不同 —— 它在 **defer** 里被调用，
// 而 defer 排在 run goroutine 的 `recover()` **之后**执行，一旦 `db.Redis` 已在收尾时被清空，
// 这里就会 nil 解引用，panic 不会被 recover 接住，**直接带走整个网关进程**。
func releaseSessionRunLock(ctx context.Context, key, runToken string) error {
	if db.Redis == nil {
		return errRedisUnavailable
	}
	res := db.Redis.Eval(ctx, sessionRunLockReleaseLua, []string{key}, runToken)
	return res.Err()
}

// StartSessionRunLockHeartbeat 启动 run 锁续期心跳，返回**幂等**的停止函数。
//
// 与 AcquireSessionRunLock 配套：TTL 只有 5 分钟，长于它的 run 必须续期。停止条件有三个 ——
// ctx 结束、显式 stop、锁被**其它 token** 持有（真易主）。**Redis 瞬时故障不停止**：
// 一次抖动就弃用心跳会把"崩溃后可重试"扩大成"活着也得重新排队"，甚至制造同会话双 runtime
// 的窗口（锁中途过期而 run 还在跑），所以错误只记日志、下一拍重试；键消失时
// RefreshSessionRunLock 会以 NX 安全夺回（绝不覆盖活人的锁）。
// **只在持有锁的分支调用**；返回的 stop 必须在 **run 自己的 goroutine** 里 defer
// （在 HTTP handler 里 defer 会在响应返回时立刻停掉心跳）。
//
// 统一放在这里而不是各 handler 各写一份：`/submit` 与 `/v1/agent/followup` 都要这把锁，
// 两份实现必然漂移（followup 此前就**完全没有**心跳，锁会在运行中途过期）。
func StartSessionRunLockHeartbeat(ctx context.Context, sessionID, runToken string) func() {
	if db.Redis == nil {
		return func() {}
	}
	stop := make(chan struct{})
	var once sync.Once
	go func() {
		ticker := time.NewTicker(sessionRunLockHeartbeat)
		defer ticker.Stop()
		for {
			select {
			case <-ctx.Done():
				return
			case <-stop:
				return
			case <-ticker.C:
				state, err := RefreshSessionRunLock(ctx, sessionID, runToken)
				if err != nil {
					slog.Warn("session run lock heartbeat refresh failed (retrying next tick)",
						"session_id", sessionID, "error", err)
					continue
				}
				if state == "lost" {
					slog.Warn("session run lock heartbeat stopped: lock now held by another owner",
						"session_id", sessionID)
					return
				}
			}
		}
	}()
	return func() { once.Do(func() { close(stop) }) }
}

// CancelSessionBroadcast 把取消请求广播给所有网关实例（本实例未命中时调用）。
// payload: sessionID|userID，接收端校验归属后执行取消。
func CancelSessionBroadcast(ctx context.Context, sessionID, userID string) error {
	return cancelSessionBroadcast(ctx, sessionID, userID, false)
}

// cancelSessionBroadcast 发送跨实例取消；shared=true 时 payload 追加 "|shared"，
// 表示调用方已校验过协作权限，接收端允许取消该会话当前活跃任务（仍按 sessionID 隔离）。
func cancelSessionBroadcast(ctx context.Context, sessionID, userID string, shared bool) error {
	if db.Redis == nil {
		return errRedisUnavailable
	}
	payload := sessionID + "|" + userID
	if shared {
		payload += "|shared"
	}
	if err := db.Redis.Publish(ctx, agentCancelChannel, payload).Err(); err != nil {
		return err
	}
	// 同一意图也要传达给**子 Agent**：父回合被取消本身不再连带取消它们
	// （见 BroadcastSubagentSessionCancel 的说明），所以"用户显式停止"必须显式发这一份。
	if err := BroadcastSubagentSessionCancel(ctx, sessionID, "parent"); err != nil {
		slog.Warn("subagent session cancel broadcast failed",
			"session_id", sessionID, "error", err)
	}
	slog.Info("session cancel broadcast", "session_id", sessionID)
	return nil
}

// StartAgentCancelSubscriber 启动跨实例取消订阅（main 中调用一次）。
// 收到广播后在本实例 sessionCancels 中查找并校验用户，命中则取消该任务。
func StartAgentCancelSubscriber(ctx context.Context) {
	if db.Redis == nil {
		slog.Warn("agent cancel subscriber disabled: redis unavailable")
		return
	}
	go func() {
		pubsub := db.Redis.Subscribe(ctx, agentCancelChannel)
		defer pubsub.Close()
		ch := pubsub.Channel()
		slog.Info("agent cancel subscriber started")
		for {
			select {
			case <-ctx.Done():
				return
			case msg, ok := <-ch:
				if !ok {
					slog.Warn("agent cancel subscriber channel closed")
					return
				}
				parts := strings.Split(msg.Payload, "|")
				if len(parts) < 2 {
					continue
				}
				sessionID, userID := parts[0], parts[1]
				shared := len(parts) > 2 && parts[2] == "shared"
				if v, loaded := sessionCancels.Load(sessionID); loaded {
					sc := v.(*sessionCancel)
					if sc.userID != userID && !shared {
						continue // 不是本用户的 session：不删、也不放回（避免误删新条目）
					}
					// 原子认领：并发下若条目已被替换/删除，就不要再取消（可能已是新 run）
					if !sessionCancels.CompareAndDelete(sessionID, v) {
						continue
					}
					// 与 cancelSessionRun 同一顺序、同一理由：先落「用户下的令」。
					// 少了这一步，跨实例停止在引擎侧与「网关超时/客户端断开」没有区别，
					// 引擎会把这条 run 当外因中断保留现场并让 reconciler 自动复活它。
					markUserStop(ctx, sessionID)
					sc.cancel()
					slog.Info("session cancelled via cross-instance broadcast",
						"session_id", sessionID)
				}
			}
		}
	}()
}
