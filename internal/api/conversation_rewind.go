package api

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"io"
	"log/slog"
	"net/http"
	"strings"
	"time"

	"github.com/Athenavi/chiron/internal/auth"
	"github.com/Athenavi/chiron/internal/db"
	"github.com/Athenavi/chiron/internal/engine"
	"github.com/Athenavi/chiron/internal/session"
)

// ── 对话级 rewind（回到某一步重来）─────────────────────────────────────
//
// 与 fork/branch 是**相反**的动作：
//   - fork/branch 复制一段历史到新会话，源会话留着；
//   - rewind 在**同一个会话**上截断，第 keep 条之后的消息与派生状态一起消失。
//
// 落点有两种给法，二选一：
//   - `up_to_message_id`（推荐）：保留到**这条消息**（含），由后端换算成序号。
//     前端的 ChatItem 与 messages 行数不同构（assistant 被拆成思考+正文、空内容被
//     过滤），且首屏只拉最近一页，前端数不出全局序号 —— 传 id 才永远不会错位。
//   - `keep`：1 基、语义「保留到第 keep 条（含）」，按 `messages.seq` 升序排名。
//
// 注意 keep 的坐标系**不是** `GET /.../fork-points` 的 `from_index`：后者按
// `(created_at, id)` 排序（见 `manager_queries.go` 的说明，0016 迁移的存量行 seq
// 可能与 created_at 顺序不一致）。拿 fork-points 的 index 当 keep 传，在存量数据上
// 会静默删错消息 —— 这正是前端应当传 `up_to_message_id` 的原因。

// rewindRequest 是 `POST /v1/conversations/{id}/rewind` 的请求体。
type rewindRequest struct {
	// UpToMessageID 是首选落点：保留到这条消息（含），由后端换算成 keep。
	// 与 Keep 同时给出时以本字段为准。
	UpToMessageID string `json:"up_to_message_id"`
	// Keep 必填（未给 UpToMessageID 时）：保留前多少条消息（1 基，含第 Keep 条）。
	Keep int `json:"keep"`
	// RollbackCheckpoint 打开时才回滚工作区代码；默认只截断对话。
	//
	// 默认关闭是有意的：截断对话是纯数据库操作，可再做一次分支重来；写磁盘不可逆。
	// 做成显式开关，用户才知道「代码也会被改」。
	RollbackCheckpoint bool `json:"rollback_checkpoint"`
	// CheckpointID 显式指定回滚到哪个还原点。留空则按待删回合自动挑选。
	CheckpointID string `json:"checkpoint_id"`
	// 以下三项原样透传给检查点回滚（语义见 CheckpointRestoreHandler）。
	Force      bool   `json:"force"`
	Mode       string `json:"mode"`
	StashDirty bool   `json:"stash_dirty"`
}

// rewindWorkspace 是回滚工作区的执行结果，供前端展示「代码到底有没有回去」。
type rewindWorkspace struct {
	Requested    bool   `json:"requested"`
	CheckpointID string `json:"checkpoint_id,omitempty"`
	Applied      bool   `json:"applied"`
	// Degraded 表示用户要求回滚、但找不到可用还原点，于是只截断了对话。
	// 必须显式告诉前端：静默降级会让用户以为代码也回去了。
	Degraded bool   `json:"degraded"`
	Reason   string `json:"reason,omitempty"`
}

// Rewind 是 `POST /v1/conversations/{id}/rewind`：把会话截断到第 keep 条消息，
// 可选地先把工作区回滚到对应的检查点。
//
// 顺序是「先停 run → 再回滚代码 → 最后截断对话」，每一步都不能换：
//   - 不停 run：在途回合收尾时会把消息写回刚被截断的会话，表现为"删了又长出来"；
//   - 先截断再回滚：回滚失败时对话已经没了，用户丢了历史却没拿回代码；
//   - 回滚放在截断之前，失败即可原样返回 409，对话完整保留。
func (h *ConversationHandler) Rewind(w http.ResponseWriter, r *http.Request) {
	id := r.PathValue("id")
	if id == "" {
		BadRequest(w, "id is required")
		return
	}
	claims := auth.GetClaims(r.Context())
	if claims == nil {
		Unauthorized(w, ErrAuthRequired)
		return
	}
	var req rewindRequest
	if err := DecodeJSON(w, r, &req); err != nil {
		BadRequest(w, ErrInvalidReq)
		return
	}
	if req.Keep <= 0 && req.UpToMessageID == "" {
		BadRequest(w, "keep must be greater than 0 (it is 1-based)")
		return
	}
	req.CheckpointID = strings.TrimSpace(req.CheckpointID)
	req.UpToMessageID = strings.TrimSpace(req.UpToMessageID)
	req.Mode = strings.ToLower(strings.TrimSpace(req.Mode))

	collab, _, ok := h.authorizeEditor(w, r, id)
	if !ok {
		return
	}
	// 检查点、回退锚点属于会话 owner 的工作区；editor 的写权限已由 authorizeEditor 校验。
	ownerClaims := *claims
	ownerClaims.UserID = collab.OwnerID
	if collab.SessionTenant != 0 {
		ownerClaims.TenantID = collab.SessionTenant
	}

	// 落点换算：前端传来的是真实消息 id，这里换成 1 基 keep。
	// 放在归属校验之后：换算要读库，不该为一个越权请求做额外查询。
	if req.UpToMessageID != "" {
		keep, err := h.sessionMgr.ResolveRewindKeep(r.Context(), id, ownerClaims.UserID, req.UpToMessageID)
		if err != nil {
			respondRewindError(w, err)
			return
		}
		// 换算结果覆盖 keep：两者同时给出时以消息 id 为准（见 rewindRequest 的说明）。
		req.Keep = keep
	}

	// 预检：先算清楚"会删什么"。这既是幂等判断的依据（没有可删的就别去停 run、
	// 更别去动用户的磁盘），也是"回滚到哪个检查点"的唯一线索。
	preview, err := h.sessionMgr.PreviewRewind(r.Context(), id, ownerClaims.UserID, req.Keep)
	if err != nil {
		respondRewindError(w, err)
		return
	}
	if preview.Noop && !req.RollbackCheckpoint {
		// keep >= 总数：没有可删的。幂等成功，不写库、不刷新时间戳。
		OK(w, map[string]interface{}{
			"session_id":          id,
			"kept":                preview.Kept,
			"deleted":             0,
			"removed_turns":       0,
			"removed_tool_calls":  0,
			"removed_folds":       0,
			"workspace":           rewindWorkspace{Requested: false},
			"already_at_or_after": true,
		})
		return
	}

	// ① 停掉在途 run。三步与 Delete 完全一致（本实例任务、子 Agent、引擎侧），
	// 各自独立兜底：任一步失败都不该让用户的回退动作直接失败。
	stopCtx, stopCancel := context.WithTimeout(context.WithoutCancel(r.Context()), 5*time.Second)
	defer stopCancel()
	if status, err := cancelSessionRunFor(stopCtx, h.sessionMgr, id, ownerClaims.UserID, true); err != nil {
		slog.Warn("rewind: cancel run failed", "session_id", id, "error", err)
	} else {
		slog.Info("rewind: run cancelled", "session_id", id, "status", status)
	}
	if err := BroadcastSubagentSessionCancel(stopCtx, id, "session"); err != nil {
		slog.Warn("rewind: subagent cancel broadcast failed", "session_id", id, "error", err)
	}
	if err := h.interruptEngineSession(stopCtx, id, ownerClaims.UserID, "session rewound"); err != nil {
		slog.Warn("rewind: engine interrupt failed", "session_id", id, "error", err)
	}

	// ② 可选的工作区回滚。必须在截断之前：失败就整体中止，对话原样保留。
	workspace := rewindWorkspace{Requested: req.RollbackCheckpoint}
	if req.RollbackCheckpoint {
		cid := req.CheckpointID
		if cid == "" {
			picked, err := pickRewindCheckpoint(r.Context(), &ownerClaims, id, preview.DoomedTurns, preview.TailTurn)
			if err != nil {
				respondRewindError(w, err)
				return
			}
			cid = picked
		}
		workspace.CheckpointID = cid
		switch {
		case cid == "":
			// 找不到还原点：降级为只截断对话，并**显式**告知 —— 静默降级会让
			// 用户以为代码也回去了，下一次对话就跑在被污染的代码上。
			workspace.Degraded = true
			workspace.Reason = "no usable checkpoint for the rewind point"
		default:
			// 显式传入的 cid 也必须属于**这个会话**：restore 只校验"是你的"，
			// 不校验"是不是这个会话的"。缺这一层，回退会话 A 的对话会顺手把工作区
			// 回滚到会话 B 的某一步 —— 两个动作各看一半，合起来就是错的。
			projectID, owned, err := checkpointProject(r.Context(), &ownerClaims, id, cid)
			if err != nil {
				respondRewindError(w, err)
				return
			}
			if !owned {
				JSONWithCode(w, http.StatusNotFound, CodeNotFound, nil,
					"checkpoint not found in this conversation")
				return
			}
			// 刚被取消的 run 未必已经写终态；不等一下，restore 会撞上我们自己
			// 的取消动作并返回 409。
			waitProjectIdle(r.Context(), projectID)
			applied, err := restoreCheckpointForRewind(r, w, h.pythonClient, &ownerClaims, cid, req)
			if err != nil {
				// 回滚失败：什么都不改。响应已由回滚路径写好（保留它的 409 语义）。
				slog.Warn("rewind: checkpoint restore failed, conversation left intact",
					"session_id", id, "checkpoint", cid, "error", err)
				return
			}
			workspace.Applied = applied
		}
	}

	// ③ 截断对话。
	result, err := h.sessionMgr.RewindSession(r.Context(), id, ownerClaims.UserID, req.Keep)
	if err != nil {
		respondRewindError(w, err)
		return
	}

	db.AuditLog(r.Context(), claims.UserID, claims.TenantID, "conversation.rewind",
		"sessions:"+id, "", remoteIP(r),
		map[string]any{
			"keep":               req.Keep,
			"kept":               result.Kept,
			"deleted":            result.Deleted,
			"removed_turns":      result.RemovedTurns,
			"removed_tool_calls": result.RemovedToolCalls,
			"removed_folds":      result.RemovedFolds,
			"rollback":           req.RollbackCheckpoint,
			"checkpoint_id":      workspace.CheckpointID,
			"restore_applied":    workspace.Applied,
			"restore_degraded":   workspace.Degraded,
		})

	OK(w, map[string]interface{}{
		"session_id":         id,
		"kept":               result.Kept,
		"deleted":            result.Deleted,
		"removed_turns":      result.RemovedTurns,
		"removed_tool_calls": result.RemovedToolCalls,
		"removed_folds":      result.RemovedFolds,
		"workspace":          workspace,
	})
}

// pickRewindCheckpoint 为回退挑一个工作区还原点。
//
// 优先用「第一条将被删除的消息所属回合」的检查点：那是该轮改动**之中或之前**的
// 状态，正是"回到这一步重来"要的基线。`pre_turn` 排在最前，因为它是本轮开始
// 之前的快照；`post_turn` 排后，拿它回滚至少还能回到那一轮结束时的样子。
//
// 没有待删回合时（keep == total）退而用 `tailTurn`：用户只要求"撤掉最后这一步
// 的代码改动"仍然成立，没有它就只能降级成什么都没做。
//
// 找不到就返回空串（调用方降级为只截断对话），不报错 —— 没有检查点是常态
// （项目没开检查点、或这一轮还没到建点时机），不该让整个回退失败。
func pickRewindCheckpoint(ctx context.Context, claims *auth.Claims,
	sessionID string, doomedTurns []string, tailTurn string) (string, error) {
	turnID := tailTurn
	if len(doomedTurns) > 0 {
		turnID = doomedTurns[0]
	}
	if turnID == "" || db.GlobalDBManager == nil {
		return "", nil
	}
	row, err := db.GlobalDBManager.FetchOne(ctx,
		`SELECT id FROM project_checkpoints
		  WHERE session_id = $1
		    AND turn_id = $2
		    AND state = 'ok'
		    AND COALESCE(tenant_id, 0) = $3
		    AND COALESCE(user_id, '') = $4
		  ORDER BY (COALESCE(trigger, '') = 'pre_turn') DESC, seq DESC
		  LIMIT 1`,
		sessionID, turnID, smTenantID(claims), claims.UserID)
	if err != nil {
		return "", err
	}
	if row == nil {
		return "", nil
	}
	return stringOf(row["id"]), nil
}

// errRewindRestoreFailed 表示工作区回滚没做成，调用方必须中止（不能继续截断对话）。
var errRewindRestoreFailed = errors.New("workspace restore failed")

// restoreCheckpointForRewind 用「内部子请求」复用 `CheckpointRestoreHandler`。
//
// 为什么不复制一遍回滚逻辑：那里的前置条件（归属、活跃 run、项目级写锁、
// 跨分支引导、client 镜像回写与失败撤回）有二百多行，任何一条漏掉都意味着
// "把代码覆写到错的分支"或"镜像改了、设备没改"。写用户磁盘的操作上，
// 「两份实现里有一份是错的」代价最高。
//
// 返回 (applied, err)：err 非 nil 时响应已经由回滚路径写好（保留它的 409 语义），
// 调用方必须直接 return，不能再写响应体。
func restoreCheckpointForRewind(r *http.Request, w http.ResponseWriter,
	python *engine.PythonClient, claims *auth.Claims, cid string, req rewindRequest) (bool, error) {
	if python == nil {
		JSONWithCode(w, http.StatusServiceUnavailable, CodeServiceUnavailable, nil,
			"python engine not available, cannot roll back the workspace")
		return false, errRewindRestoreFailed
	}

	payload, err := json.Marshal(map[string]interface{}{
		"force":       req.Force,
		"mode":        req.Mode,
		"stash_dirty": req.StashDirty,
	})
	if err != nil {
		JSON(w, http.StatusInternalServerError, APIResponse{Success: false, Error: "encode restore request"})
		return false, errRewindRestoreFailed
	}
	// 子请求必须沿用已按会话 owner 解析出的 claims，而不是原请求里协作者的
	// claims：检查点归属、项目隔离与设备写入都按 owner 校验；协作者权限已在
	// Rewind 入口通过 authorizeEditor 确认。r.Clone 保留原请求其余字段。
	sub := r.Clone(auth.WithClaims(r.Context(), claims))
	sub.SetPathValue("cid", cid)
	sub.Body = io.NopCloser(bytes.NewReader(payload))
	sub.ContentLength = int64(len(payload))

	capture := &captureResponse{header: http.Header{}}
	CheckpointRestoreHandler(python)(capture, sub)

	if capture.status == 0 {
		// handler 什么都没写就返回：按失败处理，绝不假定回滚成功。
		JSON(w, http.StatusInternalServerError, APIResponse{Success: false, Error: "restore returned no response"})
		return false, errRewindRestoreFailed
	}
	if capture.status >= 200 && capture.status < 300 {
		// 成功：丢弃响应体，rewind 还要接着往下走。
		return true, nil
	}
	// 失败：把回滚失败的原因原样转写出去。跨分支要 switch、工作区脏要 stash
	// 等引导信息都在这份响应里，丢掉它前端就只能显示"未知错误"。
	for k, vs := range capture.header {
		for _, v := range vs {
			w.Header().Add(k, v)
		}
	}
	w.WriteHeader(capture.status)
	_, _ = w.Write(capture.body.Bytes())
	return false, errRewindRestoreFailed
}

// captureResponse 是一个最小 ResponseWriter，用来把被调用 handler 的响应
// 缓冲下来：成功就丢弃，失败就原样转写出去。
type captureResponse struct {
	header http.Header
	status int
	body   bytes.Buffer
}

func (c *captureResponse) Header() http.Header         { return c.header }
func (c *captureResponse) WriteHeader(status int)      { c.status = status }
func (c *captureResponse) Write(p []byte) (int, error) { return c.body.Write(p) }

// respondRewindError 把存储层错误映射成 HTTP 语义。
func respondRewindError(w http.ResponseWriter, err error) {
	switch {
	case errors.Is(err, session.ErrSessionNotFound):
		NotFound(w, "conversation not found")
	case errors.Is(err, session.ErrSessionForbidden):
		Forbidden(w, "access denied")
	case errors.Is(err, session.ErrInvalidRewindKeep):
		BadRequest(w, session.ErrInvalidRewindKeep.Error()+" (it is 1-based)")
	case errors.Is(err, session.ErrRewindAnchorNotFound):
		// 落点消息已不存在：多半是前端持有一份过期快照（比如刚被别的窗口截断过）。
		// 409 而不是 400 —— 请求本身没错，是它所依据的状态过期了，重拉对话即可。
		JSONWithCode(w, http.StatusConflict, CodeRequestFailed, nil,
			"the rewind target no longer exists, reload the conversation and retry")
	default:
		logAndRespond(w, err, http.StatusInternalServerError, "rewind failed")
	}
}

// checkpointProject 校验检查点属于这个会话，并返回它所属的项目。
//
// 复用 CheckpointRestoreHandler 时它只校验"这个检查点是不是你的"，不校验
// "是不是这个会话的"。回退是「会话」上的动作，两句校验缺一句，就会让用户
// 在会话 A 里把工作区回滚到会话 B 的某一步。
//
// 顺带取 `workspace_id`：回滚前要等该项目的活跃 run 退场（见 waitProjectIdle）。
func checkpointProject(ctx context.Context, claims *auth.Claims,
	sessionID, checkpointID string) (projectID string, ok bool, err error) {
	if db.GlobalDBManager == nil {
		return "", false, errors.New("database unavailable")
	}
	row, err := db.GlobalDBManager.FetchOne(ctx,
		`SELECT COALESCE(workspace_id, '') AS workspace_id FROM project_checkpoints
		  WHERE id = $1
		    AND session_id = $2
		    AND COALESCE(tenant_id, 0) = $3
		    AND COALESCE(user_id, '') = $4`,
		checkpointID, sessionID, smTenantID(claims), claims.UserID)
	if err != nil {
		return "", false, err
	}
	if row == nil {
		return "", false, nil
	}
	return stringOf(row["workspace_id"]), true, nil
}

// waitProjectIdle 在回滚前短暂等待该项目的活跃 run 退场。
//
// 为什么需要：rewind 刚刚取消了这个会话的 run，但 `agent_runs.status` 的收口
// 是异步的（引擎侧要真的停下来才写终态）。而 CheckpointRestoreHandler 见到
// 活跃 run 就返回 409 —— 于是"点了回退，立刻报项目忙"，用户只能手动重试。
//
// 只等不报错：超时就交给 restore 自己返回 409（retryable），语义与原来一致。
// 上限刻意取得短（3 秒），回退是用户主动点的同步操作，不能在这里挂太久。
func waitProjectIdle(ctx context.Context, projectID string) {
	if projectID == "" || db.GlobalDBManager == nil {
		return
	}
	deadline := time.Now().Add(3 * time.Second)
	for {
		active, err := projectHasActiveRuns(ctx, projectID)
		if err != nil || !active {
			// 查不出来就当它空闲：真正的判定仍在 restore 里，这里只是尽力而为。
			return
		}
		if time.Now().After(deadline) {
			return
		}
		select {
		case <-ctx.Done():
			return
		case <-time.After(100 * time.Millisecond):
		}
	}
}
