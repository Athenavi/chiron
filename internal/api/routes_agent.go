package api

import (
	"context"
	"crypto/rand"
	"encoding/hex"
	"log/slog"
	"net/http"
	"strings"
	"sync"
	"time"

	"github.com/Athenavi/chiron/internal/auth"
	"github.com/Athenavi/chiron/internal/broadcast"
	"github.com/Athenavi/chiron/internal/engine"
	"github.com/Athenavi/chiron/internal/session"
	"github.com/Athenavi/chiron/internal/settings"
)

// routes_agent.go —— Agent 提交/取消/事件的路由注册。
// 由 gateway_router.go 按业务域拆分而来（纯移动：函数签名、函数体、调用点一字未改）。

// rejectSessionBusy 拒绝"同会话已有一轮在跑"的提交。
//
// 这里显式带 `retryable=true`：会话忙是**暂时性**的（上一轮跑完/被停止后同一个请求就能过），
// 而此前只有一个 400 + 文案，客户端只能把它当"请求内容有问题"而放弃重试 —— 与 409
// `session_busy`（`session_recover.go` 的同一语义）给出的结论也自相矛盾。
// 状态码保持 400 不变（既有集成方按它分支），只补上服务端结论。
func rejectSessionBusy(w http.ResponseWriter, msg string) {
	JSONWithRetryable(w, http.StatusBadRequest, CodeSessionBusy, nil, msg, true)
}

// ── Agent submit/cancel/events ──

func registerAgentRoutes(
	mux *http.ServeMux,
	authMW, rlMW, publicMW, sanitizeMW routeMiddleware,
	submitHandler *SubmitHandler,
	agentSem *SharedSemaphore,
	userSem *UserSemaphorePool,
	eventHub *broadcast.Hub,
	sessionMgr *session.Manager,
	authenticator *auth.Authenticator,
	// submitTimeout 单次提交（一条 SSE 回合）的后台执行上限；
	// 来自 config.AgentSubmitTimeout，<=0 时回退 DefaultAgentTimeout。
	submitTimeout time.Duration,
	// pythonClient 用于"纯透传"端点（输出控制 / 提示精炼）——网关不存储、不改写。
	pythonClient *engine.PythonClient,
	// stores 读取全局协作开关（可选：测试里不传即只允许 owner 本人提交）。
	stores ...*settings.Store,
) {
	var settingsStore *settings.Store
	if len(stores) > 0 {
		settingsStore = stores[0]
	}
	mux.Handle("POST /v1/agent/approval", authMW(rlMW(http.HandlerFunc(submitHandler.SubmitApproval))))
	// 结构化提问的回答：与审批同源（引擎 ask_user 阻塞等待用户输入），此前漏注册导致 404
	mux.Handle("POST /v1/agent/answer", authMW(rlMW(http.HandlerFunc(submitHandler.SubmitAnswer))))
	// 真取消（ACP `session/cancel` 的落点）：与 approval / answer 同一套校验 —— 三者都是
	// "从外部作用于正在运行的 agent 循环"的通道，少了身份校验就成了骚扰与成本攻击的入口。
	mux.Handle("POST /v1/agent/interrupt", authMW(rlMW(http.HandlerFunc(submitHandler.SubmitInterrupt))))
	// 运行中指导：与 interrupt 同一套准入（归属 + 身份 + run token），但**不终止** run，
	// 只把文本排进队列、由引擎在下一轮边界注入。拒绝时引擎会给 `ok:false`，
	// SubmitSteer 负责把它翻成 4xx/409/429，不让"没送到"看起来像"送到了"。
	mux.Handle("POST /v1/agent/steer", authMW(rlMW(http.HandlerFunc(submitHandler.SubmitSteer))))

	// 手动修复卡住的会话：一次失败若没写成终态，同会话的唯一活跃位会被永久占住，
	// 该会话再也提交不了新消息（用户只看到"请求失败"）。本端点让用户立即恢复，
	// 而不是等 reconciler 的 6 分钟兜底。严格闸门见 RecoverSession 的注释。
	mux.Handle("POST /v1/agent/sessions/{session_id}/recover",
		authMW(rlMW(http.HandlerFunc(submitHandler.RecoverSession))))

	// 差距B：输出控制（风格 / 语言偏好）与提示精炼 —— **纯透传**到引擎。
	// 两者都是"用户的实时选择 / 一次性动作"：网关不存储、不改写、不做业务判断，
	// 因此直接转发（唯一必要的是身份与限流，与 agent 的其它外部通道一致）。
	if pythonClient != nil {
		mux.Handle("GET /v1/agent/output-controls",
			authMW(rlMW(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
				pythonClient.ForwardRequest(w, r, "/v1/agent/output-controls")
			}))))
		mux.Handle("POST /v1/agent/refine",
			authMW(rlMW(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
				pythonClient.ForwardRequest(w, r, "/v1/agent/refine")
			}))))

		// M7 人工介入闭环：某一步在等人（审批 / ask_user）时，那一轮以 `awaiting_input` 收尾，
		// 现场落在引擎的 `pending_interactions` 里。这两条路由让用户**看见**并**答上**它。
		// 与 approval/answer 同源的是"认证 + 会话归属 + 身份只来自 claims"；与它们不同的是
		// 这里**不唤醒续跑** —— 答复只把票写成 answered，接着跑由下一轮提交在引擎侧接手
		// （见 interactions.go 顶部说明）。
		interactionH := NewInteractionHandler(pythonClient, sessionMgr, settingsStore)
		mux.Handle("GET /v1/agent/sessions/{session_id}/interactions",
			authMW(rlMW(http.HandlerFunc(interactionH.List))))
		mux.Handle("POST /v1/agent/interactions/{interaction_id}/resolve",
			authMW(rlMW(http.HandlerFunc(interactionH.Resolve))))
		// M21：跨会话汇总（侧边栏角标的数据源）与用户级 SSE（实时提醒）。
		// 前者是"我到底还欠哪些会话"，后者是"刚多了一张票"的推送 —— 两者都只认 claims。
		mux.Handle("GET /v1/agent/interactions",
			authMW(rlMW(http.HandlerFunc(interactionH.ListForUser))))
		mux.Handle("GET /v1/agent/interactions/stream",
			authMW(rlMW(UserSSEHandler(eventHub))))

		// 后台作业管理：列表/详情/终止。作业生命周期在引擎的 Redis 里，
		// 即使发起它的 turn 已结束或前端刷新过，仍可查询与终止。
		jobsH := NewJobsHandler(pythonClient, sessionMgr, settingsStore)
		mux.Handle("GET /v1/jobs", authMW(rlMW(http.HandlerFunc(jobsH.List))))
		mux.Handle("GET /v1/jobs/{job_id}", authMW(rlMW(http.HandlerFunc(jobsH.Get))))
		mux.Handle("POST /v1/jobs/{job_id}/kill", authMW(rlMW(http.HandlerFunc(jobsH.Kill))))
	}

	// submitHandlerFunc 提取为命名函数，用于 legacy 和 v1 双路由注册
	submitHandlerFunc := func(w http.ResponseWriter, r *http.Request) {
		var body struct {
			Content   string                 `json:"content"`
			SessionID string                 `json:"session_id"`
			LLMConfig map[string]interface{} `json:"llm_config"`
			// 工作台上下文（kb_id / agent / skill_names / workflow_id 等）：由前端
			// ChatView.buildContext 组装。此前该字段未被解析 → 前端的"带知识库/技能/
			// Agent 进入对话"在网关就被丢弃，是六大工作台互通的根断点。
			Context map[string]interface{} `json:"context"`
			// 附件（媒体库选中的文件：图片/文档/音频）。此前同样**完全未被解析** ——
			// 前端把它作为 `attachments` 发过来，网关直接丢弃，引擎永远看不到，
			// 用户侧现象就是"选了文件却用不上"。这里原样透传给引擎，由引擎决定怎么
			// 给模型看（图片→image_url 块走能力判定；docx/pdf→文本提取；其余→提示）。
			Attachments []map[string]interface{} `json:"attachments"`
		}
		if err := DecodeJSON(w, r, &body); err != nil {
			BadRequest(w, "invalid request")
			return
		}
		// 只带附件、不带文字是**合法**输入（前端 ChatInput 明确允许这种状态点发送）。
		// 此前一律要求 content 非空，于是"选个文件直接发"必然 400；而错误码映射把
		// "content is required" 归成 invalid_request，用户看到的是"请求内容不被接受"，
		// 与真实原因（内容为空）完全对不上。
		if strings.TrimSpace(body.Content) == "" && len(body.Attachments) == 0 {
			BadRequest(w, "content is required")
			return
		}
		claims := auth.GetClaims(r.Context())
		if claims == nil {
			Unauthorized(w, ErrAuthRequired)
			return
		}
		userID := claims.UserID
		// 日费用熔断（R7）：在拿会话锁/信号量之前判，超限直接 429，不启动昂贵链路。
		if rejectIfOverDailyBudget(w, r, claims.TenantID, userID) {
			return
		}

		// ── 会话归属校验（fail-closed）──
		//
		// session_id 来自请求体，此前这里**不校验归属**就直接落库并转发引擎：
		// SaveUserMessage 的 ensure-session 用 `ON CONFLICT (id) DO UPDATE`（只更新时间戳、
		// 不比对归属），紧接着 GetMessages 又按 session_id 直查 —— 于是知道别人的
		// session_id 就能**往那个会话写消息，并把对方历史读进自己的 LLM 上下文**（IDOR）。
		//
		// 策略与 SSE 入口（events.go 的 SSEHandler）完全一致：**新会话放行**（前端先建会话
		// 再提交、以及首条消息创建会话的路径），已存在的会话必须是本人的。
		// user_id 全局唯一，因此它同时覆盖租户维度。
		if sessionMgr != nil && body.SessionID != "" {
			collab, accessErr := resolveCollabSession(r.Context(), sessionMgr, settingsStore, body.SessionID, claims)
			if accessErr != nil {
				InternalError(w, "session check failed")
				return
			}
			// Found=false：尚未创建的新会话放行，首次提交时由 SaveUserMessage 建行。
			if collab.Found && (collab.Role == "" || !collab.Caps().Submit) {
				Forbidden(w, "session does not belong to the current user")
				return
			}
		}

		// Reject concurrent submits within the same session（跨实例：Redis 运行锁）
		// 修复：后台任务不得挂在 r.Context() 上——202 响应返回后客户端连接可关闭/断开，
		// 会立即取消整条 submit 链路（曾致 "request cancelled before attempt 1" 的
		// "Service temporarily unavailable"）。WithoutCancel 保留 ctx 携带值（trace 等），
		// 仅剥离取消/超时；下方独立超时兜底。
		//
		// 修复：此前硬编码 180s，比 api.DefaultAgentTimeout(300s) 更短，长回合
		// （多轮 LLM + 工具调用）必然被提前取消，表现为"思考/工具调用做一半就断"。
		// 现取配置项 AGENT_SUBMIT_TIMEOUT（默认 5 分钟），并兜底不低于 DefaultAgentTimeout。
		turnLimit := submitTimeout
		// 这里限的是**整条 submit 链**（Goal FSM 的 N 轮续跑串行），不是单轮；
		// 单轮上限在 submitOnce 内由 turnTimeout() 另设。两者共用一个预算时，
		// 第一轮用完时间后 HandleSubmit 的续跑循环就 `ctx.Err() != nil` 退出，
		// 轮数上限（agentgoal.MaxRounds）永远执行不到 —— 表现为"长任务做一半就停"。
		goalLimit := time.Duration(0)
		if submitHandler != nil {
			goalLimit = submitHandler.goalTimeout()
		}
		limit := submitChainTimeout(turnLimit, goalLimit)
		ctx, cancel := context.WithTimeout(context.WithoutCancel(r.Context()), limit)
		// 批 E2：每次 run 唯一 token（锁归属校验：续期/释放均需匹配，防旧 run 误删新锁）
		var rnd [12]byte
		_, _ = rand.Read(rnd[:])
		runToken := userID + "-" + hex.EncodeToString(rnd[:])
		// 同会话已有回合在跑时的拒绝提示。必须说清"在跑的是上一轮"——它很可能正卡在
		// 等待子 Agent（委派），而用户只看到"发不出去"，不知道该等还是该停。
		// 相关：python-engine/app/tools/subagent.py 的委派语义（默认后台、可被「停止」中止）。
		const sessionBusyMsg = "this session already has a turn in progress (it may be waiting on a sub-agent) — stop it or wait for it to finish"
		releaseRun, runLocked, lockErr := AcquireSessionRunLock(r.Context(), body.SessionID, runToken)
		if lockErr != nil {
			// Redis 不可用：兑底进程内防重（多实例下退化为近似限制）
			slog.Warn("session run lock degraded to in-process (redis unavailable)",
				"session_id", body.SessionID)
			if _, loaded := sessionCancels.LoadOrStore(body.SessionID, &sessionCancel{userID: userID, cancel: cancel}); loaded {
				cancel()
				rejectSessionBusy(w, sessionBusyMsg)
				return
			}
		} else if !runLocked {
			cancel() // cancel the new one since there's already an active task
			rejectSessionBusy(w, sessionBusyMsg)
			return
		} else {
			// 分布式锁持有成功：登记本地 registry（供取消）
			sessionCancels.Store(body.SessionID, &sessionCancel{userID: userID, cancel: cancel})
		}

		releaseSem, ok := agentSem.TryAcquire(r.Context())
		if !ok {
			// ⚠️ 必须连 run 锁一起放掉：否则本会话被这把锁挡住 5 分钟（TTL），
			// 而实际什么都没跑 —— 用户会反复看到 "already has a turn in progress"。
			if releaseRun != nil {
				releaseRun()
			}
			sessionCancels.Delete(body.SessionID)
			cancel()
			TooManyRequests(w)
			return
		}
		releaseUser, userOK := userSem.TryAcquire(r.Context(), smTenant(claims), userID)
		if !userOK {
			releaseSem()
			if releaseRun != nil {
				releaseRun()
			}
			sessionCancels.Delete(body.SessionID)
			cancel()
			TooManyRequests(w)
			return
		}

		// 批 E2：run 锁心跳续期（60s/次，TTL=5min）。统一走 session_coord 的同一份实现
		// （与 /v1/agent/followup 共用），避免两处各写一份又漂移。
		// 持有实例崩溃后无续期，锁 ≤5min 自动过期，用户可重试（历史消息已持久化）。
		var stopHeartbeat func()
		if releaseRun != nil {
			stopHeartbeat = StartSessionRunLockHeartbeat(ctx, body.SessionID, runToken)
		}

		// ── 工作台互通兜底：只带 agent_id 时由网关补全 Agent 配置 ──
		// 前端「带 Agent 进对话」在拉不到 /v1/agents 配置时只发 agent_id，而引擎侧
		// 只读 context.agent（dict）→ 会静默退化成"没带 Agent"。桌面端与直连 API
		// 同样只传 id，所以补全放在网关，而不是要求每个客户端都发全量配置。
		resolveAgentContext(r.Context(), body.Context, claims.TenantID, userID)

		Accepted(w, map[string]string{"status": "accepted", "session_id": body.SessionID})
		// H12：登记这一轮。它是 detached goroutine —— `http.Server.Shutdown` 看不见它，
		// 不登记的话停机时会被直接掐断，而客户端早就收到 202"已受理"了。
		runDone := InFlight().Track()
		go func() {
			defer runDone()
			// cleanup 必须在广播链级 turn_done **之前**完成（handleSubmit 的
			// beforeTurnDone 会在发布 turn_done 前调用它）：客户端收到 turn_done
			// 会立刻提交下一条消息，若此时会话运行锁还没释放，下一条就会被
			// 400 session_busy 拒绝（IM 机器人表现为"发送失败：..."）。
			// 用 sync.Once 保证只执行一次；外层 defer 兜住 panic / 提前返回。
			// 顺序要求：先从 sessionCancels 摘掉本轮条目，再释放运行锁——
			// 反过来的话，下一轮可能在旧 run 摘除前就抢到锁并登记自己的
			// cancel 条目，随后被旧 run 的 Delete 误删。
			var cleanupOnce sync.Once
			cleanup := func() {
				cleanupOnce.Do(func() {
					sessionCancels.Delete(body.SessionID)
					cancel()
					if stopHeartbeat != nil {
						stopHeartbeat()
					}
					if releaseRun != nil {
						releaseRun()
					}
					releaseSem()
					releaseUser()
				})
			}
			defer func() {
				if r := recover(); r != nil {
					slog.Error("submit handler panic", "panic", r)
				}
				cleanup()
			}()
			submitHandler.handleSubmit(ctx, userID, body.SessionID, body.Content, body.LLMConfig, body.Context, body.Attachments, cleanup)
		}()
	}
	// 限流：submit 会触发一次完整 agent run（昂贵链路），此前只有 authMW —— 缺少按用户/
	// 租户的速率闸门，被劫持的 token 或异常客户端可高频触发昂贵链路。
	// （`retryable` 由 TooManyRequests 统一给出，见 response.go。）
	submitMW := authMW(rlMW(sanitizeMW(http.HandlerFunc(submitHandlerFunc))))
	// Legacy 路由：向前兼容旧版前端
	mux.Handle("POST /submit", submitMW)
	// 版本化路由：v1 agent submit 入口
	mux.Handle("POST /v1/agent/submit", submitMW)

	// cancelHandlerFunc 提取为命名函数，用于 legacy 和 v1 双路由注册
	// 会话协作需要复用同一套角色/全局开关判定，settingsStore 与其它处理器一致注入。
	cancelHandlerFunc := func(w http.ResponseWriter, r *http.Request) {
		handleCancel(w, r, sessionMgr, settingsStore)
	}
	cancelMW := authMW(rlMW(http.HandlerFunc(cancelHandlerFunc)))
	mux.Handle("POST /cancel", cancelMW)
	mux.Handle("POST /v1/agent/cancel", cancelMW)

	// 实时通道统一为 SSE（events.go：Redis Stream + Pub/Sub 跨实例、Last-Event-ID 断线重放）。
	// 批 B-3′：下线 /ws/{sessionId} 与 WebSocketHub（前端仅 EventSource）。
	sseHandler := SSEHandler(eventHub, sessionMgr, settingsStore)
	mux.Handle("GET /events", authMW(rlMW(sseHandler)))
	mux.Handle("GET /v1/events", authMW(rlMW(sseHandler)))
	// 设备文件桥（S1，只读）：桌面端主动外连，供远程模式读写本机项目文件。
	// 鉴权只认一次性票据，不做浏览器来源限制以外的额外放行：
	// checkWebSocketOrigin 仍是显式白名单。
	// H46：WS 只认**一次性票据**；票据由下面的 cockpit 端点用登录 token + Ed25519
	// 设备归属证明换取（query token 的旧路径已删除）。
	mux.HandleFunc("GET /ws/device-fs", DeviceFSHandler(deviceHubSingleton, deviceTicketSingleton))
	mux.Handle("POST /v1/device-fs/ticket", authMW(rlMW(http.HandlerFunc(
		DeviceFSTicketHandler(deviceTicketSingleton, authenticator)))))
}
