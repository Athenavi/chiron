package api

// ── P3 计划与审批：Redis 存储 ─────────────────────────────────────────
//
// **为什么是 Redis 而不是 `plans` 表**：同属「host 判定权」的另一个状态
// `goal` 就是纯 Redis（见 submit_handler.go 的 `goalKeyPrefix` / `goalTTL`）。
// 两个状态应当同构 —— 否则同一个模块里两套生命周期、两套清理逻辑，早晚不一致。
// 一个会话同一时刻只有一个在议的计划，变更是「用户点一次批准」级别的低频事件，
// 不值得为它加一张表和一条 migration。
//
// **但与 `goal` 的失效方向相反，这是本文件最容易改错的一点**：
//
//	goal：读不到 ⇒ 当作没有目标，重新开始（fail-soft，最多重跑一轮）
//	plan：读不到 ⇒ 当作**没有已批准的计划**，拒绝进入 executing（fail-closed）
//
// 反过来（读不到就放行）意味着 Redis 丢一次数据 = 曾经的批准自动复活，而批准
// 是「允许模型改代码」的授权，不能靠「大概还在」来维持。调用方必须把
// `loadPlan` 的 (nil, nil) 当作「没有计划」，而不是「随便跑」。
//
// **键布局**：`plan:{session_id}` 是一个 Redis hash，字段与 `Plan` 的 json tag
// 同名。用 hash 而不是 JSON string，是为了让审批的 CAS 能在 Lua 里直接
// `HGET revision` / `HINCRBY epoch`，不必在脚本里 cjson 往返。

import (
	"context"
	"errors"
	"log/slog"
	"strconv"
	"time"

	"github.com/JulyZ0/chiron-desktop/internal/db"
)

const (
	// planKeyPrefix 是计划状态在 Redis 里的键前缀（会话级）。
	planKeyPrefix = "plan:"

	// planTTL 是计划的存活时间。与 goal 一致取 24h：计划的有效期本质上是
	// 「用户还记不记得自己批过这版」，跨天之后重新确认是更安全的默认。
	// TTL 到期后 `loadPlan` 返回不存在，于是执行阶段被拒绝、用户看到
	// 「计划已失效，请重新批准」—— 这是 fail-closed 想要的表现。
	planTTL = 24 * time.Hour
)

// 计划存储的两种失败。二者在 HTTP 层映射不同：前者 404（没有这个计划），
// 后者 503（存储不可用，不能假装成功）。
var (
	errPlanNotFound         = errors.New("plan not found")
	errPlanStoreUnavailable = errors.New("plan store unavailable")
)

// Plan 是一个会话在议的计划。
//
// `Revision` 是**稿次**：模型每改一次稿就 +1。审批必须带上它试着批的那一版，
// 不匹配即 409 —— 防止「用户看到的是 A 稿、批准时写进去的是 B 稿」。
//
// `Epoch` 只在**批准**时递增。executing 阶段的工具调用携带它，stale epoch
// 的调用被拒（见 plan_epoch.go）。reject 不递增：没有发生执行授权，就不该
// 让在途的东西失效。
type Plan struct {
	PlanID    string `json:"plan_id"`
	SessionID string `json:"session_id"`
	TurnID    string `json:"turn_id"`
	Revision  int    `json:"revision"`
	Content   string `json:"content"`
	Approved  bool   `json:"approved"`
	Epoch     int    `json:"epoch"`
}

// planDecideResult 是审批 CAS 的结论。
type planDecideResult int

const (
	// planDecideOK：审批已落库。
	planDecideOK planDecideResult = iota
	// planDecideNotFound：会话没有在议计划，或 plan_id 对不上。
	// 两者合并成同一个结论是有意的：区分开等于告诉调用方"你这个 id 是别人的"。
	planDecideNotFound
	// planDecideRevisionMismatch：用户试着批的是旧稿。
	planDecideRevisionMismatch
)

// planKey 返回会话计划所在键（带全局前缀）。
func planKey(sessionID string) string {
	return db.RedisKey(planKeyPrefix + sessionID)
}

// boolString 把布尔写成 Redis hash 里能直接读回的 '1' / '0'。
func boolString(v bool) string {
	if v {
		return "1"
	}
	return "0"
}

// planToFields 把 Plan 摊成 HSET 需要的 field/value 序列。
//
// 字段名与 json tag 一致：排障时 `HGETALL plan:<sid>` 的输出能直接对照 API 响应，
// 不用在脑子里做一次命名映射。
func planToFields(p Plan) []interface{} {
	return []interface{}{
		"plan_id", p.PlanID,
		"session_id", p.SessionID,
		"turn_id", p.TurnID,
		"revision", strconv.Itoa(p.Revision),
		"content", p.Content,
		"approved", boolString(p.Approved),
		"epoch", strconv.Itoa(p.Epoch),
	}
}

// planFromHash 把 HGETALL 的结果还原成 Plan。
//
// 数字字段解析失败时按 0 处理而不是报错：revision=0 永远不会匹配任何审批请求，
// epoch=0 永远不会匹配任何携带 epoch 的调用 —— 也就是说损坏的数据会**拒绝执行**
// 而不是放行。这比返回 error 更有用：调用方拿到的是一个明确不可用的计划。
func planFromHash(h map[string]string) *Plan {
	if len(h) == 0 || h["plan_id"] == "" {
		return nil
	}
	revision, _ := strconv.Atoi(h["revision"])
	epoch, _ := strconv.Atoi(h["epoch"])
	return &Plan{
		PlanID:    h["plan_id"],
		SessionID: h["session_id"],
		TurnID:    h["turn_id"],
		Revision:  revision,
		Content:   h["content"],
		Approved:  h["approved"] == "1",
		Epoch:     epoch,
	}
}

// savePlan 整体覆盖写回计划（新建或改稿都用它），并续上 TTL。
func savePlan(ctx context.Context, rdb db.RedisClient, p Plan) error {
	if rdb == nil || p.SessionID == "" {
		return errPlanStoreUnavailable
	}
	key := planKey(p.SessionID)
	args := append([]interface{}{"HSET", key}, planToFields(p)...)
	if err := rdb.Do(ctx, args...).Err(); err != nil {
		return err
	}
	if err := rdb.Do(ctx, "EXPIRE", key, int(planTTL.Seconds())).Err(); err != nil {
		return err
	}
	return nil
}

// loadPlan 读回会话在议的计划。
//
// 返回 (nil, nil) 表示**不存在**：调用方必须按 fail-closed 处理（拒绝 executing），
// 不能把它当成"没有约束"。真正的存储错误才返回 error（→ 503），
// 让"没有计划"与"读不到"在调用方能分开 —— 两者都拒绝执行，但一个该提示用户
// 重新批准，另一个该提示重试。
func loadPlan(ctx context.Context, rdb db.RedisClient, sessionID string) (*Plan, error) {
	if rdb == nil {
		return nil, errPlanStoreUnavailable
	}
	if sessionID == "" {
		return nil, errPlanNotFound
	}
	pairs, err := db.HashAll(ctx, rdb, planKey(sessionID))
	if err != nil {
		return nil, err
	}
	return planFromHash(pairs), nil
}

// revisePlan 把模型产出的新稿写回，并**让旧批准失效**。
//
// 这是 P3 的「修订 diff」赖以成立的那一半：用户批准过的东西一旦变了，
// 必须重新同意。实现上只需 revision+1 且 approved=false —— 审批请求带的还是
// 旧 revision，CAS 自然 409。客户端的 diff 展示是另一半（把改动摆给用户看）。
//
// 并发说明：改稿由引擎在**同一回合**内串行产出，因此这里是读-改-写而不是 CAS。
// 若将来允许多路同时改稿，这里必须一并改成 Lua —— 否则两次改稿可能写出同一个
// revision，让「旧批准」意外继续匹配。
func revisePlan(ctx context.Context, rdb db.RedisClient, sessionID, planID, content string) (*Plan, error) {
	current, err := loadPlan(ctx, rdb, sessionID)
	if err != nil {
		return nil, err
	}
	next := Plan{
		PlanID:    planID,
		SessionID: sessionID,
		Revision:  1,
		Content:   content,
	}
	if current != nil {
		// 稿次只增不减；批准状态显式清零（不复制），epoch 保留 ——
		// 已发生的执行授权序列不能被一次改稿抹掉，否则旧调用会"重新变新鲜"。
		next.Revision = current.Revision + 1
		next.TurnID = current.TurnID
		next.Epoch = current.Epoch
		next.Approved = false
	}
	if err := savePlan(ctx, rdb, next); err != nil {
		return nil, err
	}
	return &next, nil
}

// planDecideScript 是审批的原子 CAS。
//
// 为什么必须一条脚本：`HGET revision` 与随后的 `HSET approved` 若分两次往返，
// 两个并发请求会**都读到旧 revision、都通过**，「revision 不匹配即 409」就名存
// 实亡。脚本在 Redis 内单线程执行，比较与写入之间不可能插入第三方写。
//
// 返回码（与 planDecideResult 对应）：
//
//	0 = 已落库
//	1 = 键不存在 / 没有 revision 字段
//	3 = plan_id 不匹配（与「不存在」合并成同一结论，见 planDecideNotFound）
//	2 = revision 与调用方出示的不一致
//
// ARGV = [expected_revision, action, ttl_seconds, plan_id]
const planDecideScript = `
local key = KEYS[1]
if redis.call('EXISTS', key) == 0 then
  return 1
end
local storedID = redis.call('HGET', key, 'plan_id')
if (not storedID) or storedID ~= ARGV[4] then
  return 3
end
local current = redis.call('HGET', key, 'revision')
if (not current) or current ~= ARGV[1] then
  return 2
end
if ARGV[2] == 'approve' then
  redis.call('HSET', key, 'approved', '1')
  redis.call('HINCRBY', key, 'epoch', 1)
else
  redis.call('HSET', key, 'approved', '0')
end
redis.call('EXPIRE', key, ARGV[3])
return 0
`

// decidePlan 执行一次审批，返回 CAS 结论。
func decidePlan(ctx context.Context, rdb db.RedisClient, sessionID, planID, action string, revision int) (planDecideResult, error) {
	if rdb == nil {
		return planDecideNotFound, errPlanStoreUnavailable
	}
	if sessionID == "" || planID == "" {
		return planDecideNotFound, nil
	}
	raw, err := rdb.Eval(ctx, planDecideScript,
		[]string{planKey(sessionID)},
		strconv.Itoa(revision),
		action,
		int(planTTL.Seconds()),
		planID,
	).Int64()
	if err != nil {
		return planDecideNotFound, err
	}
	switch raw {
	case 0:
		return planDecideOK, nil
	case 1, 3:
		return planDecideNotFound, nil
	case 2:
		return planDecideRevisionMismatch, nil
	default:
		// 脚本返回值超出约定：当成存储故障，宁可 503 也不要误判成"成功"。
		return planDecideNotFound, errPlanStoreUnavailable
	}
}

// approveEpoch 返回计划当前的有效执行 epoch；没有已批准的计划时返回 0。
//
// 0 永远不会匹配任何工具的 `plan_epoch` 参数（参数是正整数），所以调用方可以
// 直接用返回值做校验，不必先判 nil。这是 P3 执行阶段拒绝 stale 调用的入口。
func approveEpoch(ctx context.Context, rdb db.RedisClient, sessionID string) (int, error) {
	p, err := loadPlan(ctx, rdb, sessionID)
	if err != nil {
		return 0, err
	}
	if p == nil || !p.Approved {
		return 0, nil
	}
	return p.Epoch, nil
}

// applyPlanEpoch 把当前生效的执行 epoch 下发给引擎（`llm_config.plan_epoch`）。
//
// 只写 **已批准** 的 epoch：未批准时存储里是 0，而写 0 会让引擎误以为"有凭据"。
// 读不到（Redis 故障）时同样不写 —— 引擎侧 `executing` 阶段拿不到 epoch 会拒绝
// 状态变更（见 tool_execution.py），这正是 fail-closed 想要的：宁可让用户看到
// 「计划已失效，请重新批准」，也不要让一次存储抖动变成"授权照旧有效"。
//
// 它**不做 plan_phase 的判定**：阶段由 runtime 状态决定（P2），epoch 只是它的补充。
func applyPlanEpoch(ctx context.Context, rdb db.RedisClient, llmConfig map[string]interface{}, sessionID string) {
	if llmConfig == nil || sessionID == "" || rdb == nil {
		return
	}
	epoch, err := approveEpoch(ctx, rdb, sessionID)
	if err != nil {
		slog.Warn("plan epoch unavailable; engine will refuse state changes in executing phase",
			"session", sessionID, "error", err)
		return
	}
	if epoch > 0 {
		llmConfig["plan_epoch"] = epoch
	}
}
