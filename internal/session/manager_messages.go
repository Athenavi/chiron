package session

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"log/slog"
	"strconv"
	"strings"
	"time"

	"github.com/Athenavi/chiron/internal/model"
	"github.com/jackc/pgx/v5"
	"github.com/jackc/pgx/v5/pgconn"
)

// ── Message helpers ───────────────────────────────────────────────────────

// SaveMessage inserts a single message into the session's message log.
// The user_id is set to NULL; SaveUserMessage/SaveAssistantMessage should be
// used for user-facing message persistence.
func (m *Manager) SaveMessage(ctx context.Context, sessionID, role, content string) error {
	if m.pool == nil {
		return nil
	}

	_, err := m.pool.Exec(ctx,
		`INSERT INTO sessions (id, tenant_id, user_id, title, created_at, updated_at)
		 VALUES ($1, $2, NULL::uuid, '', NOW(), NOW())
		 ON CONFLICT (id) DO UPDATE SET updated_at = NOW()`,
		sessionID, tenantIDFromContext(ctx))
	if err != nil {
		return fmt.Errorf("ensure session: %w", err)
	}

	msgID, err := genID()
	if err != nil {
		return fmt.Errorf("generate message id: %w", err)
	}
	_, err = m.pool.Exec(ctx,
		`INSERT INTO messages (id, session_id, role, content, created_at) VALUES ($1, $2, $3, $4, NOW())`,
		msgID, sessionID, role, content)
	if err != nil {
		return fmt.Errorf("save message: %w", err)
	}

	m.evictCache(ctx, sessionID)
	return nil
}

// isMissingColumn 判断 err 是否为"列不存在"（PG 42703 / undefined_column）。
// 用途：新增可选列时，迁移尚未执行的库仍能走旧路径写入 —— 核心消息不能因为一个
// 展示用字段而写不进去。
func isMissingColumn(err error, column string) bool {
	if err == nil {
		return false
	}
	var pgErr *pgconn.PgError
	if errors.As(err, &pgErr) {
		return pgErr.Code == "42703"
	}
	msg := strings.ToLower(err.Error())
	return strings.Contains(msg, "column") && strings.Contains(msg, strings.ToLower(column))
}

// SaveUserMessage persists the user message immediately at submit time
// (S 修复：上下文丢失 — SSE 中断/停止时不再丢失用户消息，历史可续).
//
// source 标记消息来源：空串 = 用户正常输入；非空则是系统注入的轮次
// （如续跑指令 GoalEnforceSource），前端据此区分渲染。
// ensureSessionOwned 确保会话存在、且**属于 userID** —— fail-closed。
//
// 所有"按 session_id 写入"的路径都必须经此，三种结果：
//   - 会话不存在 → 顺带创建（首条消息创建会话的正常路径）；
//   - 已存在且属于该用户 → 只刷新 updated_at；
//   - 已存在但归属不符 → `ON CONFLICT ... DO UPDATE ... WHERE` 既不更新也不返回行，
//     函数返回 ErrSessionForbidden，调用方**必须放弃写入**。
//
// 背景：此前 4 处写入（SaveUserMessage / SaveMessages / CreateTurn / CreateSession）各自
// `INSERT ... ON CONFLICT (id) DO UPDATE`，**不比对归属** —— 任何登录用户只要知道别人的
// session_id，就能往那个会话里塞消息（CreateSession 那处还会把对方的标题一起覆盖）。
func (m *Manager) ensureSessionOwned(ctx context.Context, sessionID, userID string) error {
	return m.ensureSessionOwnedWithTitle(ctx, sessionID, userID, "")
}

// ensureSessionOwnedWithTitle 同 ensureSessionOwned，但当 title 非空时**顺带**在
// 同一条 upsert 里补上会话标题（仅在标题为空时覆盖），省掉 SaveUserMessage 之后
// 原本独立的那次 `UPDATE sessions SET title`（P1：每条用户消息从 3 次 DB 往返降到 2 次）。
func (m *Manager) ensureSessionOwnedWithTitle(ctx context.Context, sessionID, userID, title string) error {
	if m.pool == nil {
		return nil
	}
	if sessionID == "" {
		return errors.New("session id is required")
	}
	// 已删除会话的墓碑：拒绝一切"按 session_id 写入"的路径。
	//
	// 否则在途回合收尾时的 upsert 会把刚删掉的 sessions 行重新建出来 ——
	// 用户删了会话、刷新后又看见它，且它带着一条后台补写的助手消息。
	if m.sessionDeleted(ctx, sessionID) {
		return fmt.Errorf("%w: %s (session deleted)", ErrSessionForbidden, sessionID)
	}
	var ensured string
	err := m.pool.QueryRow(ctx,
		`INSERT INTO sessions (id, tenant_id, user_id, title, created_at, updated_at)
		 VALUES ($1, $2, NULLIF($3, '')::uuid, LEFT($4, 255), NOW(), NOW())
		 ON CONFLICT (id) DO UPDATE SET
		     updated_at = NOW(),
		     title = CASE
		         -- 默认标题（前端建会话时写入）不能挡住首条消息标题：
		         -- 旧实现只认 '' / NULL，于是所有 UI 创建的会话永远停在“新对话”。
		         WHEN sessions.title IS NULL OR sessions.title = ''
		              OR sessions.title IN ('新对话', 'New Chat', 'New conversation', 'New chat')
		             THEN LEFT($4, 255)
		         ELSE sessions.title
		     END
		  WHERE sessions.user_id = EXCLUDED.user_id
		 RETURNING id`,
		sessionID, tenantIDFromContext(ctx), userID, title).Scan(&ensured)
	if errors.Is(err, pgx.ErrNoRows) {
		return fmt.Errorf("%w: %s", ErrSessionForbidden, sessionID)
	}
	return err
}

// ensureSessionWritableWithTitle 允许会话 owner 或具备 editor 成员资格且全局/会话
// 协作均开启的用户写入用户消息。协作者不改写会话归属，只在默认标题上补首条标题；
// 未命中上述任一条件时仍 fail-closed。
func (m *Manager) ensureSessionWritableWithTitle(ctx context.Context, sessionID, actorID, title string) error {
	err := m.ensureSessionOwnedWithTitle(ctx, sessionID, actorID, title)
	if err == nil || !errors.Is(err, ErrSessionForbidden) || m.pool == nil {
		return err
	}
	if m.sessionDeleted(ctx, sessionID) {
		return err
	}
	tag, execErr := m.pool.Exec(ctx,
		`UPDATE sessions s SET
		     updated_at = NOW(),
		     title = CASE
		         WHEN s.title IS NULL OR s.title = ''
		              OR s.title IN ('新对话', 'New Chat', 'New conversation', 'New chat')
		             THEN LEFT($3, 255)
		         ELSE s.title
		     END
		  WHERE s.id = $1 AND s.user_id <> $2 AND s.tenant_id = $4
		    AND s.collab_enabled = true
		    AND EXISTS (
		        SELECT 1 FROM session_members sm
		         WHERE sm.session_id = s.id AND sm.user_id = $2 AND sm.role = 'editor'
		    )
		    AND EXISTS (
		        SELECT 1 FROM system_settings ss
		         WHERE ss.category = 'collab' AND ss.key = 'enabled' AND ss.value = 'true'::jsonb
		    )`,
		sessionID, actorID, title, tenantIDFromContext(ctx))
	if execErr != nil {
		return execErr
	}
	if tag.RowsAffected() == 0 {
		return fmt.Errorf("%w: %s", ErrSessionForbidden, sessionID)
	}
	return nil
}

func (m *Manager) SaveUserMessage(ctx context.Context, sessionID, userID, userContent, turnID, source string) {
	if m.pool == nil || userContent == "" {
		return
	}
	// 归属校验内聚在 ensureSessionOwned（fail-closed）：归属不符时不写任何消息。
	// 标题也在这一次 upsert 里补上（P1：省掉下方原本独立的 UPDATE sessions）。
	if err := m.ensureSessionWritableWithTitle(ctx, sessionID, userID, truncateTitle(userContent)); err != nil {
		slog.Warn("save user message refused", "session", sessionID, "error", err)
		return
	}
	msgID, err := genID()
	if err != nil {
		slog.Warn("generate message id", "error", err)
		return
	}
	_, err = m.pool.Exec(ctx,
		`INSERT INTO messages (id, session_id, role, content, turn_id, source, author_user_id, created_at)
		 VALUES ($1, $2, 'user', $3, NULLIF($4, ''), $5, $6, NOW())`,
		msgID, sessionID, userContent, turnID, source, userID)
	if err != nil {
		// 迁移尚未执行时逐列退化（先保留 source，再保底丢作者列）：用户消息绝不能
		// 因为一个新增标记而丢失（丢一条就等于刷新后对话缺头）。author_user_id 为空
		// 是旧语义——前端只把它当成"未知作者"，不冒充 owner。
		switch {
		case isMissingColumn(err, "source") && isMissingColumn(err, "author_user_id"):
			_, err = m.pool.Exec(ctx,
				`INSERT INTO messages (id, session_id, role, content, turn_id, created_at)
				 VALUES ($1, $2, 'user', $3, NULLIF($4, ''), NOW())`,
				msgID, sessionID, userContent, turnID)
		case isMissingColumn(err, "source"):
			_, err = m.pool.Exec(ctx,
				`INSERT INTO messages (id, session_id, role, content, turn_id, author_user_id, created_at)
				 VALUES ($1, $2, 'user', $3, NULLIF($4, ''), $5, NOW())`,
				msgID, sessionID, userContent, turnID, userID)
		case isMissingColumn(err, "author_user_id"):
			_, err = m.pool.Exec(ctx,
				`INSERT INTO messages (id, session_id, role, content, turn_id, source, created_at)
				 VALUES ($1, $2, 'user', $3, NULLIF($4, ''), $5, NOW())`,
				msgID, sessionID, userContent, turnID, source)
		}
	}
	if err != nil {
		// 失败不再静默（000.md 第 14 条）：用户消息丢失会导致刷新后对话缺头
		slog.Error("save user message", "session", sessionID, "turn", turnID, "error", err)
	}
	// 标题与 updated_at 已在上面的 ensureSessionOwnedWithTitle upsert 中一并处理
	// （P1：此前这里还有一次独立的 UPDATE sessions，每条消息共 3 次 DB 往返）。
	m.evictCache(ctx, sessionID)
}

// SaveAssistantMessage persists the assistant reply (with optional OpenAI-format
// tool_calls JSON) after streaming completes. 分配新 id（一次性写入场景）。
func (m *Manager) SaveAssistantMessage(ctx context.Context, sessionID, assistantContent, toolCallsJSON, turnID string) {
	if m.pool == nil {
		return
	}
	msgID, err := genID()
	if err != nil {
		slog.Warn("generate message id", "error", err)
		return
	}
	m.UpsertAssistantMessage(ctx, sessionID, msgID, assistantContent, toolCallsJSON, turnID)
}

// UpsertAssistantMessage 以固定 messageID 写入/更新一条 assistant 消息。
//
// 用于"增量落库"：回合进行中按节流反复写入同一行（思考块 + 已产生正文 + 工具调用 id 集合），
// 使刷新 / 断线 / 网关重启后仍能看到已产生的部分；回合结束时用同一 id 定型，不产生重复消息。
// 此前只在回合结束才落库，长回合（多轮工具调用，常达数分钟）进行中刷新必然看到"什么都没有"。
func (m *Manager) UpsertAssistantMessage(ctx context.Context, sessionID, messageID, assistantContent, toolCallsJSON, turnID string) {
	if m.pool == nil || messageID == "" {
		return
	}
	if toolCallsJSON == "" {
		toolCallsJSON = "[]"
	}
	// 尚无任何内容（既无正文也无工具调用）：不创建空消息行
	if assistantContent == "" && toolCallsJSON == "[]" {
		return
	}
	_, err := m.pool.Exec(ctx,
		`INSERT INTO messages (id, session_id, role, content, tool_calls, turn_id, created_at)
		 VALUES ($1, $2, 'assistant', $3, $4::jsonb, NULLIF($5, ''), NOW())
		 ON CONFLICT (id) DO UPDATE SET content = EXCLUDED.content,
		   tool_calls = EXCLUDED.tool_calls,
		   turn_id = COALESCE(EXCLUDED.turn_id, messages.turn_id)`,
		messageID, sessionID, assistantContent, toolCallsJSON, turnID)
	if err != nil {
		// 失败不再静默（000.md 第 14 条）：模型已输出但不落库 => 历史与计费不一致
		slog.Error("upsert assistant message", "session", sessionID, "message", messageID, "turn", turnID, "error", err)
	}
	m.evictCache(ctx, sessionID)
}

// pgUUIDOrNil 把字符串转成 *string 供 uuid 列使用：非 uuid 格式返回 nil（写 NULL）。
// 历史数据存在 "session_xxx" 这类非 uuid 会话 ID，直接 ::uuid 强转会让整条 INSERT
// 报 22P02，导致该会话的 turn 记录全部丢失（A5）。
func pgUUIDOrNil(v string) *string {
	if len(v) != 36 {
		return nil
	}
	for i := 0; i < len(v); i++ {
		c := v[i]
		if i == 8 || i == 13 || i == 18 || i == 23 {
			if c != '-' {
				return nil
			}
			continue
		}
		isHex := (c >= '0' && c <= '9') || (c >= 'a' && c <= 'f') || (c >= 'A' && c <= 'F')
		if !isHex {
			return nil
		}
	}
	return &v
}

// CreateTurn 记录一次回合的开始（000.md 第 14 条）：turns.created -> running。
// turnID 由调用方生成并贯穿该回合的消息/工具调用/计费落库，便于幂等与故障排查。
// 会话不存在时先补建（与 SaveUserMessage 相同的 upsert），避免 FK 失败。
//
// origin 记录这一轮由谁发起（"" = 用户手动；"superagent_takeover" = 接管巡检等）。
// 标在回合而不是消息上：一个回合可能落多条消息，但"这一轮是谁发起的"只属于
// 回合本身；messages.source 描述的是某条被注入的消息。
func (m *Manager) CreateTurn(ctx context.Context, turnID, sessionID, userID, origin string) {
	if m.pool == nil || turnID == "" || sessionID == "" {
		return
	}
	if ensureErr := m.ensureSessionOwned(ctx, sessionID, userID); ensureErr != nil {
		slog.Error("ensure session for turn", "session", sessionID, "error", ensureErr)
	}
	_, err := m.pool.Exec(ctx,
		`INSERT INTO turns (id, session_id, user_id, status, started_at, created_at, origin)
		 VALUES ($1, $2, $3, 'running', NOW(), NOW(), $4)
		 ON CONFLICT (id) DO UPDATE SET status = 'running', started_at = NOW()`,
		turnID, pgUUIDOrNil(sessionID), pgUUIDOrNil(userID), origin)
	if isMissingColumn(err, "origin") {
		// 迁移尚未执行（turns.origin 不存在）时退化为旧写入：回合状态绝不能因为
		// 一个标记字段而丢失 —— 丢了就等于这一轮在历史里没有起点。
		_, err = m.pool.Exec(ctx,
			`INSERT INTO turns (id, session_id, user_id, status, started_at, created_at)
			 VALUES ($1, $2, $3, 'running', NOW(), NOW())
			 ON CONFLICT (id) DO UPDATE SET status = 'running', started_at = NOW()`,
			turnID, pgUUIDOrNil(sessionID), pgUUIDOrNil(userID))
	}
	if err != nil {
		// 回合状态写失败不阻断对话（SSE 照常），但必须可见（不再静默）
		slog.Error("create turn", "turn", turnID, "session", sessionID, "error", err)
	}
}

// finishTurnSQL 收敛回合终态：completed / failed / cancelled。
//
// ⚠️ `$7::bigint` 这两个显式 cast **不是可选的**（实测事故）：
// `turns.cached_tokens` 是 bigint，而 `cache_hit = ($7 > 0)` 里的字面量 `0` 让
// Postgres 在 prepare 阶段把**同一个参数**推断成 int4 —— 两处类型不一致，直接报
//
//	ERROR: inconsistent types deduced for parameter $7 (SQLSTATE 42P08)
//
// 于是**每一次**回合收尾都写不进库，turns 永远停在 `running`：会话地图/侧边栏
// 永久显示"运行中"，刷新也不会变，用户看到的就是"主 Agent 一直阻塞"。
// 显式 cast 让两处推断到同一个类型。
const finishTurnSQL = `
UPDATE turns
   SET status = $2, error = NULLIF($3, ''), input_tokens = $4, output_tokens = $5,
       model = NULLIF($6, ''), cached_tokens = $7::bigint, cache_hit = ($7::bigint > 0),
       finished_at = NOW()
 WHERE id = $1`

// FinishTurn 收敛回合终态：completed / failed / cancelled，并记录 token 用量与所用模型。
//
// status 为非法值时回退 completed；失败原因写入 turns.error 便于排查。
// model / cachedTokens 由引擎随 done 事件回传 —— 会话地图详情页据此展示"每轮用了哪个
// 模型"与"缓存命中率"。取不到时分别写空值与 0：统计少算，但不阻断回合收尾。
func (m *Manager) FinishTurn(ctx context.Context, turnID, status, errMsg, model string, inputTokens, outputTokens, cachedTokens int) {
	if m.pool == nil || turnID == "" {
		return
	}
	switch status {
	case "completed", "failed", "cancelled":
	default:
		status = "completed"
	}
	_, err := m.pool.Exec(ctx, finishTurnSQL,
		turnID, status, errMsg, inputTokens, outputTokens, model, cachedTokens)
	if err != nil {
		slog.Error("finish turn", "turn", turnID, "status", status, "error", err)
	}
}

// SaveToolCall persists a tool call record (S 修复：工具调用过程落库，刷新后显示一致).
//
// 显式写 `is_error = false` 而不是留给列默认值：`tool_calls.is_error` 在 0001 baseline
// 里是**可空且无默认值**，省略它就写进 NULL。而列表查询要把这一列扫进 Go 的 `bool`，
// pgx 遇 NULL 直接报错 ⇒ 一条 NULL 记录让**整页**工具调用查询失败 ⇒ 刷新后工具卡片
// **全部消失**（2026-11-03 生产故障，症状酷似"没落库"，实际数据完好）。
//
// 这里写 false 是对的语义：本函数在工具**开始执行前**调用，此时还没有结果、
// 自然也没有错误；真正的错误状态由 `UpdateToolCall` 回填。
func (m *Manager) SaveToolCall(ctx context.Context, sessionID, toolCallID, toolName, inputJSON, turnID string) {
	if m.pool == nil || toolCallID == "" {
		return
	}
	_, err := m.pool.Exec(ctx,
		`INSERT INTO tool_calls (id, session_id, tool_name, input, output, is_error, turn_id, created_at)
		 VALUES ($1, $2, $3, $4::jsonb, '', false, NULLIF($5, ''), NOW())
		 ON CONFLICT (id) DO UPDATE SET tool_name = EXCLUDED.tool_name, input = EXCLUDED.input,
		   is_error = COALESCE(tool_calls.is_error, EXCLUDED.is_error),
		   turn_id = COALESCE(EXCLUDED.turn_id, tool_calls.turn_id)`,
		toolCallID, sessionID, toolName, normalizeToolInput(inputJSON), turnID)
	if err != nil {
		slog.Error("save tool call", "session", sessionID, "turn", turnID, "error", err)
	}
}

// normalizeToolInput 保证写入 jsonb 列（tool_calls.input / messages.tool_calls）的内容合法。
// 模型的 arguments 可能为空串（无参调用）或被截断的半成品 JSON，直接 $4::jsonb 会因
// invalid input syntax for type json 让整条 INSERT 失败 —— 记录只打日志，表现为
// "工具调用历史与结果刷新后全部丢失"。此处降级为合法 JSON，宁可少字段也不丢记录。
func normalizeToolInput(inputJSON string) string {
	trimmed := strings.TrimSpace(inputJSON)
	if trimmed == "" {
		return "{}"
	}
	if json.Valid([]byte(trimmed)) {
		return trimmed
	}
	// 非 JSON（截断/半成品）：包一层保留原文，供前端展示
	if b, err := json.Marshal(map[string]string{"raw": trimmed}); err == nil {
		return string(b)
	}
	return "{}"
}

// UpdateToolCall stores the tool result on the matching record (S 修复).
func (m *Manager) UpdateToolCall(ctx context.Context, toolCallID, output string, isError bool, turnID string) {
	if m.pool == nil || toolCallID == "" {
		return
	}
	_, err := m.pool.Exec(ctx,
		`UPDATE tool_calls
		 SET output = $2, is_error = $3, turn_id = COALESCE(NULLIF($4, ''), turn_id)
		 WHERE id = $1`,
		toolCallID, output, isError, turnID)
	if err != nil {
		slog.Error("update tool call", "call", toolCallID, "error", err)
	}
}

// outputPreviewBytes 是工具调用列表里 output 的预览长度（字符）。
//
// 为什么不整段返回：output 是 text，写入侧上限截断后仍可达 256KB，而一页 50 条
// 的全量正文足以让响应体上到十几 MB —— 加载性能的头号杀手。
// 预览够渲染卡片首屏，完整内容由 /v1/chat/sessions/{id}/tool-calls/{tcID}/output 分段取。
const outputPreviewBytes = 4096

// ToolCallPage 是一页工具调用，外加它自己的游标。
//
// 与 MessagePage 分开而不是共用：两张表的 created_at 分布不同（工具调用发生在两条
// 消息之间），用 messages 的游标去筛 tool_calls 会漏取本页该显示的工具调用。
// 两个游标必须独立推进，任一表取不到不影响另一张。
type ToolCallPage struct {
	ToolCalls []model.ToolCall
	HasMore   bool
	// Cursor 指向本页最早一条（created_at|id），前端用它请求更早一页
	Cursor string
}

// GetToolCallsPage retrieves a page of tool call records older than the cursor,
// aligned with GetMessagesPage pagination (created_at|id cursor).
//
// output 只返回前 outputPreviewBytes 个字符，完整长度见 OutputBytes，
// 是否被截见 OutputTruncated。判定由 SQL 算：left() 按字符截取，多字节文本下
// 用 len() 比较字节数会误判。
func (m *Manager) GetToolCallsPage(ctx context.Context, sessionID string, limit int, before string) (ToolCallPage, error) {
	page := ToolCallPage{}
	if m.pool == nil || limit <= 0 {
		return page, nil
	}
	// total/truncated 都在库里算：output_bytes 已在迁移 0015 回填，
	// 未回填的存量行由 COALESCE 兜底成真实字节数。
	//
	// ⚠ 这里每一个**可空列**都必须 COALESCE 兜底，不能直接 Scan 到 Go 值类型。
	// 真实故障（2026-11-03 生产）：`tool_calls.is_error` 在 0001 baseline 里是
	// `is_error boolean`（可空且无默认值），而 `SaveToolCall` 的 INSERT 不写这一列 ⇒
	// 凡是没有经过 `UpdateToolCall` 回填的记录，`is_error` 一律是 NULL；
	// `compaction` / `goal_incomplete` / `guardrail` 这类**系统留痕记录永远不会有
	// output 回填**，所以必然是 NULL。pgx 把 NULL 扫进 `bool` 会直接报错，
	// 一条脏记录就让**整页**查询失败 ⇒ `tool_calls` 返回空数组 ⇒ 前端刷新后
	// "我的工具调用结果全消失了"。症状与"数据没落库"完全一样，极易误判 ——
	// 实际数据完好，坏的是读取。
	//
	// session_id / tool_name / created_at 同样是可空列，Scan 到 string/time.Time
	// 有一模一样的炸法，因此一并兜底：宁可给一个中性值，也不让一条记录带走整页。
	query := `SELECT id,
		          COALESCE(session_id, ''),
		          COALESCE(tool_name, ''),
		          COALESCE(input, '{}'::json),
		          left(output, ` + strconv.Itoa(outputPreviewBytes) + `),
		          COALESCE(output_bytes, octet_length(output)),
		          (COALESCE(output_bytes, octet_length(output))
		             > octet_length(left(output, ` + strconv.Itoa(outputPreviewBytes) + `))),
		          COALESCE(is_error, false),
		          COALESCE(created_at, TIMESTAMP 'epoch')
		 FROM tool_calls WHERE session_id = $1`
	args := []interface{}{sessionID}
	if before != "" {
		parts := strings.SplitN(before, "|", 2)
		if len(parts) == 2 {
			if t, err := time.Parse(time.RFC3339Nano, parts[0]); err == nil {
				// 行值比较而不是 `a < x OR (a = x AND b < y)`：前者能让
				// (session_id, created_at DESC, id DESC) 这条索引保序扫描并提前终止，
				// 后者常被优化器拆成两次扫。
				query += ` AND (created_at, id) < ($2, $3)`
				args = append(args, t, parts[1])
			}
		}
	}
	query += ` ORDER BY created_at DESC, id DESC LIMIT $` + strconv.Itoa(len(args)+1)
	args = append(args, limit+1)

	rows, err := m.pool.Query(ctx, query, args...)
	if err != nil {
		return page, err
	}
	defer rows.Close()
	var out []model.ToolCall
	for rows.Next() {
		var tc model.ToolCall
		var inputJSON []byte
		var created time.Time
		if err := rows.Scan(&tc.ID, &tc.SessionID, &tc.ToolName, &inputJSON, &tc.Output, &tc.OutputBytes, &tc.OutputTruncated, &tc.IsError, &created); err != nil {
			return page, err
		}
		tc.Input = string(inputJSON)
		tc.CreatedAt = created
		out = append(out, tc)
	}
	if err := rows.Err(); err != nil {
		return page, err
	}
	// 多取一条用于判断是否还有更早的：多出来的那条不进结果，只用来置 HasMore。
	if len(out) > limit {
		page.HasMore = true
		out = out[:limit]
	}
	for i, j := 0, len(out)-1; i < j; i, j = i+1, j-1 {
		out[i], out[j] = out[j], out[i]
	}
	page.ToolCalls = out
	// 游标取反转后的首条（即本页最早的那条），与 MessagePage 口径一致。
	if len(out) > 0 {
		first := out[0]
		page.Cursor = first.CreatedAt.UTC().Format(time.RFC3339Nano) + "|" + first.ID
	}
	return page, nil
}

// GetToolCalls returns all tool call records for a session, oldest first.
//
// 可空列一律 COALESCE：`is_error` / `session_id` / `tool_name` / `created_at` 在
// 0001 baseline 里都可空，而 `SaveToolCall` 曾经不写 `is_error`（写进 NULL）。
// pgx 把 NULL 扫进 `bool`/`string`/`time.Time` 会直接报错，一条脏记录就让整个
// 会话的工具调用读取失败 —— 与 GetToolCallsPage 是同一个根因，必须同修复。
func (m *Manager) GetToolCalls(ctx context.Context, sessionID string) ([]model.ToolCall, error) {
	if m.pool == nil {
		return nil, nil
	}
	rows, err := m.pool.Query(ctx,
		`SELECT id, COALESCE(session_id, ''), COALESCE(tool_name, ''),
		        COALESCE(input, '{}'::json), output, COALESCE(is_error, false),
		        COALESCE(created_at, TIMESTAMP 'epoch')
		 FROM tool_calls WHERE session_id = $1 ORDER BY created_at ASC, id ASC`,
		sessionID)
	if err != nil {
		return nil, err
	}
	defer rows.Close()
	var out []model.ToolCall
	for rows.Next() {
		var tc model.ToolCall
		var inputJSON []byte
		var created time.Time
		if err := rows.Scan(&tc.ID, &tc.SessionID, &tc.ToolName, &inputJSON, &tc.Output, &tc.IsError, &created); err != nil {
			return nil, err
		}
		tc.Input = string(inputJSON)
		tc.CreatedAt = created
		out = append(out, tc)
	}
	return out, rows.Err()
}

// toolOutputMaxChunk 是单次按需读取 output 的字符上限。
//
// 服务端强制夹取、忽略客户端传入的更大值：否则一次请求就能把 256KB 的
// 单条输出整段拉走，"分段读取"退化成"全量读取"，分页省下的带宽又花回去。
const toolOutputMaxChunk = 64 * 1024

// ClampToolOutputLimit 把请求的分段上限收敛成服务端实际采用的字符数。
//
// 导出是为了让 API 层回填 `limit` 字段时与真正下发的查询用**同一个**函数：
// 两处各写一遍夹取逻辑，改了一边忘另一边，响应里报的上限就会与真实读取量不符，
// 而前端正是靠 `片段长度 < 请求上限` 判断"是否到末尾"—— 报错就会提前停或空转。
func ClampToolOutputLimit(limit int) int {
	if limit <= 0 {
		return outputPreviewBytes
	}
	if limit > toolOutputMaxChunk {
		return toolOutputMaxChunk
	}
	return limit
}

// ToolOutputSlice 是一段工具调用 output 原文及其定位信息。
//
// 用结构体而不是多返回值：这里每个字段都是调用方**必须**看的（内容、两个口径
// 的总量、下一段起点），漏接任何一个都会让前端的分段读取悄悄错位。
type ToolOutputSlice struct {
	// Content 是本段原文。
	Content string
	// TotalBytes 是库中 output 的完整**字节**数（列表接口 output_bytes 的口径）。
	TotalBytes int
	// TotalChars 是完整**字符（码点）**数，与 substring 同口径。
	TotalChars int
	// NextOffset 是下一段的起始字符偏移，由服务端算好。
	//
	// 不让客户端自己算：`substring(... for n)` 按 Unicode 码点切，而 JavaScript
	// 的 `string.length` 数的是 UTF-16 码元 —— 遇到 emoji 这类增补平面字符，
	// 两者相差一倍，客户端以 `已收内容的 .length` 当 offset 会**跳过**若干字符。
	// 只有服务端知道自己切到哪了，所以由这里给出。
	NextOffset int
	Found      bool
}

// NextToolOutputOffset 计算下一段的起始字符偏移。
//
// **按码点（rune）计数**，与服务端 `substring(... for n)` 同口径。直接写
// `offset + len(chunk)` 会按字节数推进：一段纯中文会让 offset 涨三倍，
// 下一段从越过末尾的位置开始，于是「展开全文」只拿到第一段。
//
// 两条边界：
//   - 越过末尾时停在 totalChars —— 调用方据此判定「已读完」；
//   - 不后退。客户端传了越界 offset 时 `offset + n` 可能小于 offset，
//     若如实返回会让前端把 pointer 往回拨，配合重试就成了死循环。
func NextToolOutputOffset(offset int, chunk string, totalChars int) int {
	next := offset + len([]rune(chunk))
	if next > totalChars {
		next = totalChars
	}
	if next < offset {
		next = offset
	}
	return next
}

// GetToolCallOutput 按需分段读取一条工具调用的完整 output。
//
// offset 为 0 基**字符**偏移，负数按 0 处理；limit 经 ClampToolOutputLimit 收敛。
//
// 必须同时按 id 与 session_id 过滤：tool_calls.id 是可枚举的，不是能力凭证。
// 只按 id 查等于让任何知道 UUID 的人跨会话读别人的工具输出。
// 「不属于本会话」与「不存在」返回同一个 Found=false，避免探测存在性。
func (m *Manager) GetToolCallOutput(ctx context.Context, sessionID, toolCallID string, offset, limit int) (ToolOutputSlice, error) {
	if m.pool == nil || sessionID == "" || toolCallID == "" {
		return ToolOutputSlice{}, nil
	}
	if offset < 0 {
		offset = 0
	}
	limit = ClampToolOutputLimit(limit)

	// substring 的起始位置是 1 基，所以 offset 要 +1。
	// 三个长度字段一次查回：多查一次就多一次往返，而它们本来就是同一行的列。
	var out ToolOutputSlice
	err := m.pool.QueryRow(ctx,
		`SELECT substring(output from $3 for $4), octet_length(output), char_length(output)
		 FROM tool_calls WHERE id = $1 AND session_id = $2`,
		toolCallID, sessionID, offset+1, limit).
		Scan(&out.Content, &out.TotalBytes, &out.TotalChars)
	if errors.Is(err, pgx.ErrNoRows) {
		return ToolOutputSlice{}, nil
	}
	if err != nil {
		return ToolOutputSlice{}, err
	}

	// 下一段起点：越过末尾就停在末尾。客户端据此判断「已读完」，
	// 不必再拿片段长度去猜 —— 那个猜测正是口径错的来源。
	out.NextOffset = NextToolOutputOffset(offset, out.Content, out.TotalChars)
	out.Found = true
	return out, nil
}

// SaveMessages saves user + assistant messages and updates the session title.
func (m *Manager) SaveMessages(ctx context.Context, sessionID, userID, userContent, assistantContent string) {
	if m.pool == nil {
		return
	}

	if err := m.ensureSessionOwned(ctx, sessionID, userID); err != nil {
		slog.Warn("save messages refused", "session", sessionID, "error", err)
		return
	}

	// H14：这一轮的**三次写**放进同一个事务。
	//
	// 旧实现是三条独立语句、各自吞掉错误：用户消息写成功而助手消息失败时，库里留下
	// "用户问了一句、模型没答"的半轮对话 —— 用户刷新后看到自己的问题孤零零挂着，
	// 重新提问又会把同一轮再写一遍（历史里出现两条一样的问题）。
	//
	// 现在要么整轮落库，要么一条都不落；标题更新也一起（否则会出现"标题是这句，
	// 消息里没有这句"）。
	tx, err := m.pool.Begin(ctx)
	if err != nil {
		slog.Warn("save messages: begin tx failed", "session", sessionID, "error", err)
		return
	}
	committed := false
	defer func() {
		if !committed {
			_ = tx.Rollback(ctx)
		}
	}()

	if userContent != "" {
		msgID, err := genID()
		if err != nil {
			slog.Warn("generate message id", "error", err)
			return
		}
		if _, err = tx.Exec(ctx,
			`INSERT INTO messages (id, session_id, role, content, created_at) VALUES ($1, $2, 'user', $3, NOW())`,
			msgID, sessionID, userContent); err != nil {
			slog.Warn("save user message (rolled back)", "error", err)
			return
		}
	}
	if assistantContent != "" {
		msgID, err := genID()
		if err != nil {
			slog.Warn("generate message id", "error", err)
			return
		}
		if _, err = tx.Exec(ctx,
			`INSERT INTO messages (id, session_id, role, content, created_at) VALUES ($1, $2, 'assistant', $3, NOW())`,
			msgID, sessionID, assistantContent); err != nil {
			slog.Warn("save assistant message (rolled back)", "error", err)
			return
		}
	}

	if userContent != "" {
		if _, err := tx.Exec(ctx,
			`UPDATE sessions SET title = LEFT($1, 255), updated_at = NOW()
			 WHERE id = $2 AND (title = '' OR title IS NULL)`,
			truncateTitle(userContent), sessionID); err != nil {
			slog.Warn("update session title (rolled back)", "error", err)
			return
		}
	}
	if err := tx.Commit(ctx); err != nil {
		slog.Warn("save messages: commit failed", "session", sessionID, "error", err)
		return
	}
	committed = true
	m.evictCache(ctx, sessionID)
}
