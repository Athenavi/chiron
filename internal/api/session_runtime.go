package api

// ── 会话运行时状态与遥测（P1 单一事实源）──
//
// 设计目标：核心诉求：让「模式 / 模型 / provider / 工具授权 /
// 上下文激活项」只存在一处，并让**两条提交链路**（SSE `/submit` 与统一 `/v1/chat/submit`）
// 读同一份解析结果 —— 此前两条链路各带一份，缺一份就静默失效（模式与模型切换无效的根因）。
//
// 存储分层：
//   Redis `session:runtime:{tenant}:{sid}`（Hash，热，TTL 24h）
//   `unified_sessions.runtime` jsonb（权威持久；Redis 缺失时由它回填）
//
// 解析优先级（唯一实现）：
//   mode        : 请求显式 > 用户默认 > 全局默认 > normal
//   tools_mode  : 请求显式 > 用户默认 > 全局默认 > yolo（产品默认全自动）
//   model       : 请求显式 > runtime > 用户默认 > 全局默认 > deepseek-chat
//   provider    : 请求显式 > runtime > 空（自动路由）
//
// **mode / tools_mode 不再有 runtime 一层**：它们是前端实时状态，每次提交随请求携带，
// 服务端只负责校验与兜底（见 mode.go）。曾把它们写进 runtime（Redis + unified_sessions.runtime）
// 时，同一份状态散落三处，任一处不一致就表现为"切换了却不生效"。
// model / provider 仍是会话语义（用户选定后希望下次继续用），保留 runtime 存储。
//
// 遥测：Redis `session:metrics:{tenant}:{sid}`（Hash，field=turn_id，value=JSON 明细），
// **汇总在读取时计算**（幂等、无增量漂移）；缺失时回落 DB（turns + usage_events）。

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"log/slog"
	"net/http"
	"strings"
	"time"

	"github.com/JulyZ0/chiron-desktop/internal/auth"
	"github.com/JulyZ0/chiron-desktop/internal/db"
	"github.com/JulyZ0/chiron-desktop/internal/model"
	"github.com/JulyZ0/chiron-desktop/internal/session"
)

const (
	sessionRuntimeTTL = 24 * time.Hour
	sessionMetricsTTL = 24 * time.Hour

	// 系统兜底（与 agents.go 的默认、引擎 settings.default_model 语义一致）
	fallbackMode = "normal"
	// 工具执行模式不再由对话设置暴露，产品默认是"全自动"（见 mode.go）。
	fallbackToolsMode = "yolo"
	fallbackModel     = "deepseek-chat"
)

// 与引擎 app/agent/modes.py 的 _BASE_MODES 对齐。
//
// PTC / creative / minimal 已移除。注意：解析链**不做白名单校验**（`pick` 直接采用
// explicit 值），旧客户端传来的这些值会原样透传给引擎，由 `get_mode_config` 显式
// 映射/回退到 normal —— 这是刻意的：在 Go 侧拦下来只会把"降级"变成"请求失败"。
// 这个集合只描述**引擎真正接受**的模式，必须与 `_BASE_MODES` 同构（`minimal` 两边都已移除）。
// 兼容旧请求靠的是上面的“不校验 + 引擎归一化”，不是靠把已删的模式留在这里 ——
// 留在这里会让一致性检查（`scripts/check_tool_policy_parity.py`）与真实行为对不上。
var validAgentModes = map[string]bool{"normal": true, "code": true}

// SessionRuntimeHandler 提供运行时状态的读写与会话遥测聚合。
type SessionRuntimeHandler struct {
	rdb        db.RedisClient
	sessionMgr *session.Manager
}

func NewSessionRuntimeHandler(rdb db.RedisClient, sessionMgr *session.Manager) *SessionRuntimeHandler {
	return &SessionRuntimeHandler{rdb: rdb, sessionMgr: sessionMgr}
}

// resolvedValue 是解析结果 + 来源（前端可展示"当前生效值 + 来自哪里"，排障也用得上）。
type resolvedValue struct {
	Value  string `json:"value"`
	Source string `json:"source"`
}

// runtimeView 是**会话级**运行时状态。
//
// 工具授权模式（ask/auto/yolo）与对话模式（normal/code）**不在其中**：
// 它们是请求级参数 —— 前端实时状态，每次提交随请求携带，服务端只校验不存储。
// 只有"用户选定后希望下次继续沿用"的项（model / provider）才落会话状态。
type runtimeView struct {
	Model      string         `json:"model,omitempty"`
	Provider   string         `json:"provider,omitempty"`
	Compaction map[string]any `json:"compaction,omitempty"`
	Context    map[string]any `json:"context,omitempty"`
	// PlanPhase 是计划阶段（planning / awaiting_approval / executing / done），空 = 普通对话。
	//
	// **它与 tools_mode 的存放位置刻意不同**：tools_mode 是前端实时状态，服务端不存；
	// plan_phase 是 host 会话状态，必须持久化 —— 刷新页面、换标签页、重连都不能让
	// "还在 planning 不许改文件"的约束消失。取值与校验见 plan_mode.go。
	PlanPhase string `json:"plan_phase,omitempty"`
	// ContextSnapshot 是**最近一轮**的上下文构成（used/limit/breakdown/largest/…）。
	//
	// 为什么必须落在这里：它原本只活在浏览器内存的 per-session run state 里 ——
	// 刷新页面就全丢，切过 8 个以上会话后旧会话也会被淘汰，而切换回来时历史接口
	// 不返回它。表现就是"切个会话，上下文构成就空了"。只有引擎的 `done` 帧知道
	// 这个值，所以由前端在收到 `done` 时写回、切换会话时读回。
	//
	// 体积可控：breakdown 是十几项的 token 计数，largest 只留前几条且不含正文。
	ContextSnapshot map[string]any `json:"context_snapshot,omitempty"`
	UpdatedAt       string         `json:"updated_at,omitempty"`
	UpdatedBy       string         `json:"updated_by,omitempty"`
}

// ── key ──

func sessionRuntimeKey(tenant, sessionID string) string {
	return db.RedisKey(fmt.Sprintf("session:runtime:%s:%s", tenant, sessionID))
}

func sessionMetricsKey(tenant, sessionID string) string {
	return db.RedisKey(fmt.Sprintf("session:metrics:%s:%s", tenant, sessionID))
}

// ── 读 ──

func (h *SessionRuntimeHandler) GetRuntime(w http.ResponseWriter, r *http.Request) {
	claims, tenant, sessionID, ok := h.authorize(w, r)
	if !ok {
		return
	}
	ctx := r.Context()
	state := h.loadRuntime(ctx, tenant, sessionID)
	defaults := h.loadDefaults(ctx, tenant, claims.UserID)
	resolved := h.resolveAgentConfig(claims.UserID, state, defaults, nil)

	OK(w, map[string]any{
		"runtime":  state,
		"defaults": defaults,
		"resolved": map[string]resolvedValue{
			"model":    resolved.model,
			"provider": resolved.provider,
		},
	})
}

// ── 写（PATCH：只改传入字段；显式 null 清除该项以回落默认链）──

func (h *SessionRuntimeHandler) PutRuntime(w http.ResponseWriter, r *http.Request) {
	claims, tenant, sessionID, ok := h.authorize(w, r)
	if !ok {
		return
	}
	var patch map[string]json.RawMessage
	if err := DecodeJSON(w, r, &patch); err != nil {
		BadRequest(w, ErrInvalidReq)
		return
	}
	// 校验取值（避免把非法值写进状态，导致引擎侧静默回退而"看起来没生效"）
	// mode / tools_mode 不再是 runtime 字段：它们是请求级参数，PATCH 里的同名键
	// 会被忽略（applyRuntimePatch 不再处理），前端也已在提交时携带。
	if raw, ok := patch["context"]; ok && len(raw) > 0 && string(raw) != "null" {
		var payload map[string]any
		if json.Unmarshal(raw, &payload) != nil {
			BadRequest(w, "invalid context: must be an object")
			return
		}
	}
	if raw, ok := patch["context_snapshot"]; ok && len(raw) > 0 && string(raw) != "null" {
		var payload map[string]any
		if json.Unmarshal(raw, &payload) != nil {
			BadRequest(w, "invalid context_snapshot: must be an object")
			return
		}
	}
	// 计划阶段：非法值直接拒绝，**不**静默收缩（收缩会把认不出的值持久化，
	// 让用户卡在一个自己没选过的阶段里）。空串 = 结束 plan 会话，合法。
	if raw, ok := patch["plan_phase"]; ok && len(raw) > 0 && string(raw) != "null" {
		var v string
		if json.Unmarshal(raw, &v) != nil {
			BadRequest(w, "invalid plan_phase: must be a string")
			return
		}
		if _, valid := normalizePlanPhase(strings.TrimSpace(v)); !valid {
			BadRequest(w, "invalid plan_phase")
			return
		}
	}

	ctx := r.Context()
	state := h.loadRuntime(ctx, tenant, sessionID)
	applyRuntimePatch(state, patch, claims.UserID)
	if err := h.saveRuntime(ctx, tenant, sessionID, state); err != nil {
		slog.Error("save session runtime failed", "session", sessionID, "error", err)
		InternalError(w, "failed to save session runtime")
		return
	}
	defaults := h.loadDefaults(ctx, tenant, claims.UserID)
	resolved := h.resolveAgentConfig(claims.UserID, state, defaults, nil)
	OK(w, map[string]any{
		"runtime": state,
		"resolved": map[string]resolvedValue{
			"model": resolved.model, "provider": resolved.provider,
		},
	})
}

// ── 会话遥测（读取时聚合，幂等）──

func (h *SessionRuntimeHandler) GetMetrics(w http.ResponseWriter, r *http.Request) {
	_, tenant, sessionID, ok := h.authorize(w, r)
	if !ok {
		return
	}
	ctx := r.Context()
	if turns, source := h.metricsFromRedis(ctx, tenant, sessionID); len(turns) > 0 {
		OK(w, aggregateMetrics(turns, source))
		return
	}
	OK(w, h.metricsFromDB(ctx, sessionID))
}

// ── 内部实现 ──

// authorize 校验登录 + 会话归属，返回 claims/tenant/sessionID。
func (h *SessionRuntimeHandler) authorize(w http.ResponseWriter, r *http.Request) (*auth.Claims, string, string, bool) {
	claims := auth.GetClaims(r.Context())
	if claims == nil {
		Unauthorized(w, ErrAuthRequired)
		return nil, "", "", false
	}
	sessionID := strings.TrimSpace(r.PathValue("session_id"))
	if sessionID == "" {
		BadRequest(w, "session_id is required")
		return nil, "", "", false
	}
	// 新会话（尚未创建）允许读写热状态：首次提交时才会建会话。
	//
	// 三种结果必须分开处理，否则"查不到"会把"不存在"和"数据库坏了"混为一谈：
	//   - 查到且不是本人 → 403（越权，与 SSE/写入路径同一口径）
	//   - 确实不存在（ErrSessionNotFound）→ 放行，首帧请求就可能在这里
	//   - 其它错误（连接池耗尽、超时、语句失败）→ **503 而非放行**
	//
	// 修前这里只判 `err == nil && s != nil`，于是 DB 抖动时归属校验被静默跳过：
	// 任何登录用户都能借 session_id 读写别人会话的运行时状态（model/provider/
	// 上下文激活项），而这条降级路径只在日志里留下一个 err。宁可直接失败也不能
	// 在"无法确认归属"时假装确认过。
	if h.sessionMgr != nil {
		s, err := h.sessionMgr.GetSession(r.Context(), sessionID)
		if status, msg := sessionOwnershipVerdict(s, err, claims.UserID); status != 0 {
			if status == http.StatusServiceUnavailable {
				slog.Error("session ownership check failed; refusing to serve runtime state",
					"session_id", sessionID, "user_id", claims.UserID, "error", err)
			}
			JSON(w, status, APIResponse{Success: false, Error: msg})
			return nil, "", "", false
		}
	}
	tenant := claims.TenantID
	if tenant == 0 {
		tenant = parseTenantID(claims.UserID)
	}
	return claims, tenantStr(tenant), sessionID, true
}

// sessionOwnershipVerdict 把"会话归属查询"的三种结果翻成 HTTP 结论。
//
// 返回 (0, "") 表示放行。抽成纯函数是为了让这条**fail-closed** 契约可被单测覆盖：
// *Manager 的字段是私有的、依赖真实 pool/redis，api 包里造不出假实现，而这里恰恰
// 是最不能出错的一处判定。
//
// 关键分支是 default：任何非"查到了"、非"确实不存在"的错误都视为"无法确认归属"，
// 而不是"没有归属限制"。修前 `err == nil && s != nil` 的写法会让一次 DB 抖动
// 变成越权通行证。
func sessionOwnershipVerdict(s *model.Session, err error, userID string) (int, string) {
	const (
		allow        = 0
		forbiddenMsg = "session does not belong to the current user"
		unverifiable = "session ownership cannot be verified, please retry"
	)
	// 查询成功且拿到实体：必须确认是本人才放行。
	//
	// `s == nil` 归到下面的"不可确认"而不是放行：GetSession 契约上不会返回
	// (nil, nil)，真出现说明调用链有 bug —— 此时放行等于用 bug 换越权。
	if err == nil && s != nil {
		if s.UserID == userID {
			return allow, ""
		}
		return http.StatusForbidden, forbiddenMsg
	}
	// 确实不存在：首帧请求就可能落在这里（会话在首次提交时才创建）。
	if errors.Is(err, session.ErrSessionNotFound) {
		return allow, ""
	}
	// 其余一律不可确认：显式失败，绝不降级放行。
	return http.StatusServiceUnavailable, unverifiable
}

// loadRuntime 读运行时状态：Redis 热层优先，缺失字段由 DB 权威层回填。
func (h *SessionRuntimeHandler) loadRuntime(ctx context.Context, tenant, sessionID string) *runtimeView {
	view := &runtimeView{Context: map[string]any{}}
	// 1) DB（权威）
	if db.GlobalDBManager != nil {
		if row, err := db.GlobalDBManager.FetchOne(ctx,
			`SELECT COALESCE(runtime, '{}'::jsonb) AS runtime FROM unified_sessions WHERE id = $1`, sessionID); err == nil && row != nil {
			if raw := stringOf(row["runtime"]); raw != "" && raw != "{}" {
				_ = json.Unmarshal([]byte(raw), view)
			}
		}
	}
	if view.Context == nil {
		view.Context = map[string]any{}
	}
	// 2) Redis（热层覆盖；TTL 到期后由 DB 兜底）
	if h.rdb != nil {
		if pairs, err := h.hashAll(ctx, sessionRuntimeKey(tenant, sessionID)); err == nil {
			mergeRuntime(view, pairs)
		}
	}
	return view
}

// saveRuntime 先写 DB（权威）再写 Redis（热层）；Redis 失败不阻断。
func (h *SessionRuntimeHandler) saveRuntime(ctx context.Context, tenant, sessionID string, state *runtimeView) error {
	payload, err := json.Marshal(state)
	if err != nil {
		return err
	}
	if db.GlobalDBManager != nil {
		if _, err := db.GlobalDBManager.Exec(ctx,
			`UPDATE unified_sessions SET runtime = $1::jsonb WHERE id = $2`, string(payload), sessionID); err != nil {
			return err
		}
	}
	if h.rdb != nil {
		key := sessionRuntimeKey(tenant, sessionID)
		args := []any{"HSET", key}
		for _, pair := range [][2]string{
			{"model", state.Model}, {"provider", state.Provider},
			{"plan_phase", state.PlanPhase},
			{"updated_at", state.UpdatedAt}, {"updated_by", state.UpdatedBy},
		} {
			args = append(args, pair[0], pair[1])
		}
		if state.Compaction != nil {
			if raw, err := json.Marshal(state.Compaction); err == nil {
				args = append(args, "compaction", string(raw))
			}
		}
		if state.Context != nil {
			if raw, err := json.Marshal(state.Context); err == nil {
				args = append(args, "context", string(raw))
			}
		}
		if state.ContextSnapshot != nil {
			if raw, err := json.Marshal(state.ContextSnapshot); err == nil {
				args = append(args, "context_snapshot", string(raw))
			}
		}
		if err := h.rdb.Do(ctx, args...).Err(); err != nil {
			slog.Warn("session runtime redis write failed (db 已写)", "session", sessionID, "error", err)
		}
		_ = h.rdb.Expire(ctx, key, sessionRuntimeTTL).Err()
	}
	return nil
}

// loadDefaults 读取默认值：用户级（users.settings）> 全局（system_settings.category='agent'）。
func (h *SessionRuntimeHandler) loadDefaults(ctx context.Context, tenant, userID string) map[string]string {
	out := map[string]string{}
	if db.GlobalDBManager != nil {
		if row, err := db.GlobalDBManager.FetchOne(ctx,
			`SELECT COALESCE(settings, '{}'::json) AS settings FROM users WHERE id = $1`, userID); err == nil && row != nil {
			var settings map[string]any
			if json.Unmarshal([]byte(stringOf(row["settings"])), &settings) == nil {
				for _, key := range []string{"default_mode", "default_tools_mode", "default_model"} {
					if v, ok := settings[key].(string); ok && v != "" {
						out[key] = v
					}
				}
			}
		}
		if rows, err := db.GlobalDBManager.FetchAll(ctx,
			`SELECT key, value::text FROM system_settings WHERE category = 'agent'`); err == nil {
			for _, row := range rows {
				key := stringOf(row["key"])
				if _, set := out[key]; set {
					continue // 用户级优先
				}
				if v := strings.Trim(stringOf(row["value"]), `"`); v != "" && v != "null" {
					out[key] = v
				}
			}
		}
	}
	return out
}

type agentConfig struct {
	mode      resolvedValue
	toolsMode resolvedValue
	model     resolvedValue
	provider  resolvedValue
	// planPhase **不参与优先级链**，直接取会话状态（空 = 普通对话）。
	//
	// 为什么单独一格而不走 `pick`：pick 的第一优先级是 explicit（请求体），
	// 而 plan_phase 恰恰**不能**由前端在提交时改写 —— 否则 planning 的只读约束
	// 只要换一次请求参数就绕过了。它只能由 PATCH /runtime 或 host 自己推进。
	planPhase string
}

// resolveAgentConfig 是**唯一**的解析实现。两条提交链路都必须调用它。
//
// explicit 是"本次请求的显式意图"（如 SSE 链路里前端传来的 llm_config.mode/model）。
// 优先级：explicit > runtime(会话) > 用户/全局默认 > 系统兜底。
func (h *SessionRuntimeHandler) resolveAgentConfig(userID string, state *runtimeView, defaults map[string]string, explicit map[string]string) agentConfig {
	pick := func(key, runtime, userKey, fallback string) resolvedValue {
		if v := explicit[key]; v != "" {
			return resolvedValue{v, "request"}
		}
		if runtime != "" {
			return resolvedValue{runtime, "session"}
		}
		if v := defaults[userKey]; v != "" {
			return resolvedValue{v, "default"}
		}
		return resolvedValue{fallback, "system"}
	}
	// mode / tools_mode 只走 explicit → 用户/全局默认 → 系统兜底：
	// 它们是前端的实时状态，没有 runtime（会话）一层，传空字符串即跳过该层。
	// model / provider 保留 runtime：用户选定后希望下次继续沿用。
	cfg := agentConfig{
		mode:      pick("mode", "", "default_mode", fallbackMode),
		toolsMode: pick("tools_mode", "", "default_tools_mode", fallbackToolsMode),
		model:     pick("model", state.Model, "default_model", fallbackModel),
		provider:  pick("provider", state.Provider, "", ""),
	}
	if cfg.provider.Value == "" {
		cfg.provider.Source = "auto"
	}
	// 计划阶段直接取会话状态，不走 explicit：它必须由 host 控制（见 agentConfig 注释）。
	if state != nil {
		cfg.planPhase = state.PlanPhase
	}
	return cfg
}

// ResolveSessionAgentConfig 是解析链的**包级入口**，供各提交链路复用。
// explicit 传该请求自带的意图（可为 nil）；返回最终生效值与来源。
//
// 两条链路（SSE `/submit` 与统一 `/v1/chat/submit`）都走这一份实现，
// 不会再出现"一条链路带 mode/model、另一条静默丢弃"的失效模式。
func ResolveSessionAgentConfig(
	ctx context.Context, rdb db.RedisClient, tenantID, userID, sessionID string, explicit map[string]string,
) agentConfig {
	h := &SessionRuntimeHandler{rdb: rdb}
	state := h.loadRuntime(ctx, tenantID, sessionID)
	defaults := h.loadDefaults(ctx, tenantID, userID)
	return h.resolveAgentConfig(userID, state, defaults, explicit)
}

// applyResolvedLLMConfig 把解析结果写进发给引擎的 `llm_config`。
//
// **两条提交链路（SSE `/submit` 与统一 `/v1/chat/submit`）必须共用这一处**：
// 各自拼一份 `llm_config` 是本模块开头列出的失效模式的翻版 —— 上一次就是这么漏掉
// 单价的：SSE 链路在 `submit_handler.go` 里调了 `applyCostDefaults`，统一链路没有，
// 于是同一个"每日费用上限"只对一个入口生效。
//
// 缺价为 0 时不写 `cost_per_1k_*`：引擎侧按 `or 0.0` 兜底，cost 轴不触发 ——
// 这是"不知道"，不是"免费"（见 `submit_cost.go` 的说明）。
func applyResolvedLLMConfig(ctx context.Context, llmConfig map[string]interface{}, cfg agentConfig) {
	if llmConfig == nil {
		return
	}
	llmConfig["mode"] = cfg.mode.Value
	llmConfig["tools_mode"] = cfg.toolsMode.Value
	// plan_phase 只在**确实处于某个阶段**时下发：空值不写，引擎侧按"普通对话"处理。
	// 写空串虽然等价（resolve_plan_phase 对空串返回 ""），但会让 llm_config 多出一个
	// 无意义的键，排查时容易被误读成"这个会话处于某个未命名阶段"。
	if cfg.planPhase != "" {
		llmConfig["plan_phase"] = cfg.planPhase
	}
	llmConfig["model"] = cfg.model.Value
	applyCostDefaults(ctx, llmConfig, cfg.model.Value)
	if cfg.provider.Value != "" {
		// 引擎侧统一从 llm_config.provider 读取（与 SSE 链路同口径），
		// 不再用顶层字段，避免两条链路各有一套写法。
		llmConfig["provider"] = cfg.provider.Value
	}
}

// InjectSessionRuntime 在代理转发前，用会话运行时状态补齐 mode / model / provider（P1-c）。
//
// 专用于**统一链路** `/v1/chat/submit`：该路由走通用代理，Go 侧此前完全不看 body，
// 于是前端在 `llm_config` 里带的 mode/model 被引擎侧（`unified_executor.submit_chat`
// 只读 message/mode/context）静默丢弃 —— 这正是"统一链路下切模型/模式无效"的根因。
// 此处在转发前把解析结果写回 body，使两条链路行为一致。
func InjectSessionRuntime(w http.ResponseWriter, r *http.Request, body map[string]interface{}) bool {
	claims := auth.GetClaims(r.Context())
	if claims == nil {
		return true // 鉴权由上游中间件负责
	}
	sessionID, _ := body["session_id"].(string)
	if sessionID == "" {
		sessionID, _ = body["sessionId"].(string) // 兼容驼峰写法
	}
	if sessionID == "" {
		return true // 无会话上下文：交给引擎按默认处理，不阻断
	}
	// 项目上下文：统一链路与 SSE 链路必须同一口径。
	//   - server 项目：服务端路径，经隔离校验后直接下发；
	//   - client 项目：按需镜像到服务端临时目录，root_path 指向镜像（工具可用），
	//     project_locator 仍保留设备身份。镜像失败要**明确拒绝**本轮，不能让工具
	//     静默退回沙箱后"改了个假项目"。
	if loc, ok := projectLocatorForSession(r.Context(), sessionID); ok {
		root, hasRoot := projectRootFromLocator(claims, loc, ok)
		if hasRoot {
			if loc.Provider == smProviderClient {
				mirror, err := ensureProjectMirror(r.Context(), smTenant(claims), claims.UserID, loc)
				if err != nil {
					JSONWithCode(w, http.StatusServiceUnavailable, "project_mirror_unavailable", nil, err.Error())
					return false
				}
				root = mirror
			}
			ctxMap, _ := body["context"].(map[string]interface{})
			if ctxMap == nil {
				ctxMap = map[string]interface{}{}
			}
			ctxMap["root_path"] = root
			ctxMap["project_locator"] = map[string]interface{}{
				"id":        loc.ID,
				"provider":  loc.Provider,
				"device_id": loc.DeviceID,
				"root":      root,
				"root_key":  loc.RootKey,
			}
			body["context"] = ctxMap
		}
	}
	tenant := claims.TenantID
	if tenant == 0 {
		tenant = parseTenantID(claims.UserID)
	}
	llmConfig, _ := body["llm_config"].(map[string]interface{})
	if llmConfig == nil {
		llmConfig = map[string]interface{}{}
	}
	explicit := map[string]string{}
	for _, key := range []string{"mode", "model"} {
		if v, ok := llmConfig[key].(string); ok && v != "" {
			explicit[key] = v
		}
	}
	// 工具授权模式：与 SSE 链路同口径 —— 前端实时状态随请求携带，非法值归一化。
	if v, ok := llmConfig["tools_mode"].(string); ok && v != "" {
		explicit["tools_mode"] = normalizeToolsMode(v)
	}
	cfg := ResolveSessionAgentConfig(r.Context(), db.Redis, tenantStr(tenant), claims.UserID, sessionID, explicit)
	applyResolvedLLMConfig(r.Context(), llmConfig, cfg)
	// 已批准计划的执行 epoch：executing 阶段的写操作凭它判定"是不是当前那一版批准"。
	// 读不到就不写，引擎侧会 fail-closed（见 plan_store.go 的 applyPlanEpoch）。
	applyPlanEpoch(r.Context(), db.Redis, llmConfig, sessionID)
	body["llm_config"] = llmConfig

	// `@路径` 引用：前端只发路径 token，文件内容在这里读取并展开。
	//
	// 这是「内容不进请求体」的落点之一（另一处是 SSE 链路的 HandleSubmit）。
	// 展开失败一律静默跳过 —— `@` 在自然语言里本来就有别的含义（邮箱、人名），
	// 不能因为一个 token 没匹配上文件就让整条消息发不出去。
	//
	// **只展开引擎实际会读的那一个**：引擎侧是
	// `body.get("message") or body.get("user_input")`（unified_executor.py），
	// 按同一优先级挑一次即可。两个都展开会在两者同时存在时把同一批文件读两遍，
	// 而第二份根本不会进入 prompt。
	if text, ok := body["message"].(string); ok && text != "" {
		body["message"] = expandFileRefs(r.Context(), sessionID, text)
	} else if text, ok := body["user_input"].(string); ok && text != "" {
		body["user_input"] = expandFileRefs(r.Context(), sessionID, text)
	}
	return true
}

// applyRuntimePatch 把 PATCH 合入状态；null 表示清除。
// mode / tools_mode 不在这里处理：它们不是 runtime 字段（见 runtimeView 注释），
// PATCH 里出现同名键会被忽略。
func applyRuntimePatch(state *runtimeView, patch map[string]json.RawMessage, userID string) {
	assign := func(raw json.RawMessage, dst *string) {
		if len(raw) == 0 || string(raw) == "null" {
			*dst = ""
			return
		}
		var v string
		if json.Unmarshal(raw, &v) == nil {
			*dst = strings.TrimSpace(v)
		}
	}
	if raw, ok := patch["model"]; ok {
		assign(raw, &state.Model)
	}
	if raw, ok := patch["provider"]; ok {
		assign(raw, &state.Provider)
	}
	if raw, ok := patch["plan_phase"]; ok {
		// 取值校验在 PutRuntime 里完成（非法值直接 400，不写状态）。
		assign(raw, &state.PlanPhase)
	}
	if raw, ok := patch["compaction"]; ok {
		if len(raw) == 0 || string(raw) == "null" {
			state.Compaction = nil
		} else {
			var m map[string]any
			if json.Unmarshal(raw, &m) == nil {
				state.Compaction = m
			}
		}
	}
	if raw, ok := patch["context"]; ok {
		if len(raw) == 0 || string(raw) == "null" {
			state.Context = map[string]any{}
		} else {
			var m map[string]any
			if json.Unmarshal(raw, &m) == nil {
				state.Context = m
			}
		}
	}
	if raw, ok := patch["context_snapshot"]; ok {
		if len(raw) == 0 || string(raw) == "null" {
			state.ContextSnapshot = nil
		} else {
			var m map[string]any
			if json.Unmarshal(raw, &m) == nil {
				state.ContextSnapshot = m
			}
		}
	}
	state.UpdatedAt = time.Now().UTC().Format(time.RFC3339)
	state.UpdatedBy = userID
}

func mergeRuntime(view *runtimeView, pairs map[string]string) {
	for field, value := range pairs {
		switch field {
		// 历史遗留：旧版本的 runtime 里存过 mode / tools_mode，这里刻意不识别 ——
		// 它们已不是会话状态（见 runtimeView 注释），读到也应忽略而不是让陈旧值复活。
		case "model":
			if value != "" {
				view.Model = value
			}
		case "provider":
			if value != "" {
				view.Provider = value
			}
		case "plan_phase":
			// 空值表示"已结束 plan 会话"：不要把它当成"Redis 没写"而忽略，
			// 否则 DB 里残留的旧阶段会复活。
			view.PlanPhase = value
		case "compaction":
			var m map[string]any
			if json.Unmarshal([]byte(value), &m) == nil {
				view.Compaction = m
			}
		case "context":
			var m map[string]any
			if json.Unmarshal([]byte(value), &m) == nil {
				view.Context = m
			}
		case "context_snapshot":
			var m map[string]any
			if json.Unmarshal([]byte(value), &m) == nil {
				view.ContextSnapshot = m
			}
		case "updated_at":
			view.UpdatedAt = value
		case "updated_by":
			view.UpdatedBy = value
		}
	}
}

func (h *SessionRuntimeHandler) hashAll(ctx context.Context, key string) (map[string]string, error) {
	// go-redis v9 的 HGETALL 返回 map[interface{}]interface{}（v8 是扁平数组）。
	// 此前按 v8 断言会**静默**得到空 map —— runtime 的 Redis 热层形同虚设
	// （功能靠 DB 回落仍可用，所以一直没被发现）。统一走 db.HashAll。
	return db.HashAll(ctx, h.rdb, key)
}

// ── 遥测聚合 ──

// metricsFromRedis 读实时层的每轮明细（field=turn_id）。
func (h *SessionRuntimeHandler) metricsFromRedis(ctx context.Context, tenant, sessionID string) ([]map[string]any, string) {
	if h.rdb == nil {
		return nil, ""
	}
	// 只读一次：以前这里调了两遍 hashAll（第一遍只为"先探错"），
	// 白跑一次往返，而且两遍之间热层可能已经变了 —— 真出错时第二遍就会拿到
	// 与第一遍不同的结果，"探测"本身没有意义。
	pairs, err := h.hashAll(ctx, sessionMetricsKey(tenant, sessionID))
	if err != nil || len(pairs) == 0 {
		return nil, ""
	}
	turns := make([]map[string]any, 0, len(pairs))
	for _, raw := range pairs {
		var item map[string]any
		if json.Unmarshal([]byte(raw), &item) == nil {
			turns = append(turns, item)
		}
	}
	return turns, "redis"
}

// metricsFromDB 回落：turns（tokens/缓存）+ usage_events（费用）聚合。
func (h *SessionRuntimeHandler) metricsFromDB(ctx context.Context, sessionID string) map[string]any {
	out := map[string]any{"source": "db", "totals": map[string]any{}, "turns": []any{}}
	if db.GlobalDBManager == nil {
		return out
	}
	row, err := db.GlobalDBManager.FetchOne(ctx, `
		SELECT count(*)                                                  AS turns,
		       COALESCE(SUM(input_tokens), 0)::bigint                     AS input_tokens,
		       COALESCE(SUM(output_tokens), 0)::bigint                    AS output_tokens,
		       COALESCE(SUM(cached_tokens), 0)::bigint                    AS cached_tokens,
		       COALESCE(SUM(CASE WHEN cache_hit THEN 1 ELSE 0 END), 0)::bigint AS cache_hits
		  FROM turns WHERE session_id = $1`, sessionID)
	if err != nil || row == nil {
		return out
	}
	item, err := db.GlobalDBManager.FetchOne(ctx,
		`SELECT COALESCE(SUM(cost_cents), 0)::bigint AS cost_cents FROM usage_events WHERE session_id = $1`, sessionID)
	cost := 0
	if err == nil && item != nil {
		cost = intOf(item["cost_cents"])
	}
	totals := map[string]any{
		"turns":         intOf(row["turns"]),
		"input_tokens":  intOf(row["input_tokens"]),
		"output_tokens": intOf(row["output_tokens"]),
		"cached_tokens": intOf(row["cached_tokens"]),
		"cache_hits":    intOf(row["cache_hits"]),
		"cost_cents":    cost,
	}
	// 命中率口径必须与实时层一致：**命中 token / 输入 token**。
	// 若这里用 hits/turns，同一会话在 Redis 过期前后会给出两个不同的"命中率"。
	if in := intOf(row["input_tokens"]); in > 0 {
		totals["cache_hit_rate"] = float64(intOf(row["cached_tokens"])) / float64(in)
	}
	// 最近若干轮的时序（供前端画趋势）
	if rows, err := db.GlobalDBManager.FetchAll(ctx, `
		SELECT id, input_tokens, output_tokens, cached_tokens, cache_hit, status, created_at,
		       COALESCE(model, '') AS model
		  FROM turns WHERE session_id = $1 ORDER BY created_at DESC LIMIT 50`, sessionID); err == nil {
		list := make([]map[string]any, 0, len(rows))
		for _, r := range rows {
			list = append(list, map[string]any{
				"turn_id":       stringOf(r["id"]),
				"input_tokens":  intOf(r["input_tokens"]),
				"output_tokens": intOf(r["output_tokens"]),
				"cached_tokens": intOf(r["cached_tokens"]),
				"cache_hit":     r["cache_hit"] == true,
				// 每轮实际使用的模型（引擎回传）：详情页按轮展示"这一轮用的哪个模型"
				"model":      stringOf(r["model"]),
				"status":     stringOf(r["status"]),
				"created_at": stringOf(r["created_at"]),
			})
		}
		out["turns"] = list
	}
	out["totals"] = totals
	return out
}

// aggregateMetrics 对实时层明细做会话级汇总（读取时计算，天然幂等）。
func aggregateMetrics(turns []map[string]any, source string) map[string]any {
	var in, out, cached, hits, cost int
	durations := make([]float64, 0, len(turns))
	tps := make([]float64, 0, len(turns))
	for _, t := range turns {
		in += intOf(t["input_tokens"])
		out += intOf(t["output_tokens"])
		cached += intOf(t["cached_tokens"])
		if t["cache_hit"] == true {
			hits++
		}
		cost += intOf(t["cost_cents"])
		if ms := float64(intOf(t["duration_ms"])); ms > 0 {
			durations = append(durations, ms)
			if tokens := intOf(t["output_tokens"]); tokens > 0 {
				tps = append(tps, float64(tokens)/(ms/1000.0))
			}
		}
	}
	totals := map[string]any{
		"turns": len(turns), "input_tokens": in, "output_tokens": out,
		"cached_tokens": cached, "cache_hits": hits, "cost_cents": cost,
	}
	// 命中率用 **token 口径**（命中 token / 输入 token），不是"有多少轮发生过命中"。
	// 后者在轮次少时给出 88.9% 这类看着精确、实则什么都没说的数字：
	// 9 轮里 8 轮命中就是 88.9%，哪怕那 8 轮的命中量都趋近于 0。
	// 分母为 0（没拿到任何输入 token）时**不给这个字段**，前端显示"—"。
	if in > 0 {
		totals["cache_hit_rate"] = float64(cached) / float64(in)
	}
	result := map[string]any{"source": source, "totals": totals, "turns": turns}
	if len(durations) > 0 {
		result["throughput"] = map[string]any{
			"ttft_ms_p50":    percentile(durations, 0.5),
			"output_tps_p50": percentile(tps, 0.5),
			"output_tps_p95": percentile(tps, 0.95),
			"sample_turns":   len(tps),
		}
	}
	return result
}

func percentile(values []float64, p float64) float64 {
	if len(values) == 0 {
		return 0
	}
	sorted := append([]float64(nil), values...)
	for i := 1; i < len(sorted); i++ {
		for j := i; j > 0 && sorted[j] < sorted[j-1]; j-- {
			sorted[j], sorted[j-1] = sorted[j-1], sorted[j]
		}
	}
	idx := int(float64(len(sorted)-1) * p)
	return sorted[idx]
}
