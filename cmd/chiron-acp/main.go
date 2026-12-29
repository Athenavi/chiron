// Command chiron-acp 是 Chiron 的 **ACP（Agent Client Protocol）前端**。
//
// 作用：让支持 ACP 的编辑器/客户端（Zed 等）把 Chiron 的 agent 当"本地 agent"用 ——
// 编辑器用标准协议说话，本进程负责翻译成 Chiron 网关的 HTTP API。
//
//	editor ──(ACP: JSON-RPC 2.0, 换行分隔, stdio)──> chiron-acp ──(HTTP/SSE)──> gateway ──> engine
//
// 为什么是独立进程而不是网关的一个路由：ACP 说的是 **stdio + JSON-RPC**，而网关是 HTTP 服务；
// 把 stdio 语义塞进 HTTP 服务会同时破坏两者。独立进程也让"编辑器崩了不影响网关"自然成立。
//
// 环境变量：
//
//	CHIRON_GATEWAY_URL  Chiron 网关地址（默认 http://127.0.0.1:8080）
//	CHIRON_ACP_TOKEN    调用网关用的 Bearer token（**必填**；缺失时 initialize 会如实报错）
//
// 协议范围（够用且完整，不做半成品）：
//
//	initialize        —— 能力协商（loadSession / 会话模式）
//	authenticate      —— 校验 token 可用（本进程不存储凭据，只做一次探活）
//	session/new       —— 在网关上建一个会话，返回可用模式
//	session/load      —— 从网关读历史并回放为 session/update
//	session/prompt    —— 发一轮，边流边推 session/update；审批请求经 session/request_permission 询问编辑器
//	session/set_mode  —— 切换 default / code / plan（plan = 构造性只读：plan_phase=planning）
//	session/cancel    —— 取消正在跑的一轮（通知）
//
// 未实现的方法一律返回 -32601（Method not found）—— 明确失败，不假装支持。
package main

import (
	"bufio"
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"log"
	"net/http"
	"net/url"
	"os"
	"strings"
	"sync"
	"time"
)

const (
	protocolVersion = 1

	// ACP 的 session/update 里用到的 kinds（与 ACP 规范一致）。
	updateAgentMessage = "agent_message_chunk"
	updateUserMessage  = "user_message_chunk"
	updateAgentThought = "agent_thought_chunk"
	updateToolCall     = "tool_call"
	updateToolCallDone = "tool_call_update"

	// 停止原因（ACP 规范）。
	stopEndTurn    = "end_turn"
	stopMaxTokens  = "max_tokens"
	stopCancelled  = "cancelled"
	stopRefusal    = "refusal"
	stopMaxTurns   = "max_turn_requests"
	gatewayTimeout = 300 * time.Second
)

// ── JSON-RPC 2.0 ────────────────────────────────────────────────────────────

type rpcRequest struct {
	JSONRPC string          `json:"jsonrpc"`
	ID      json.RawMessage `json:"id,omitempty"`
	Method  string          `json:"method"`
	Params  json.RawMessage `json:"params,omitempty"`
	// Result / Error 是客户端对 agent→client 请求（如 session/request_permission）的回执。
	Result json.RawMessage `json:"result,omitempty"`
	Error  *rpcError       `json:"error,omitempty"`
}

type rpcError struct {
	Code    int    `json:"code"`
	Message string `json:"message"`
	Data    any    `json:"data,omitempty"`
}

type rpcResponse struct {
	JSONRPC string          `json:"jsonrpc"`
	ID      json.RawMessage `json:"id"`
	Result  any             `json:"result,omitempty"`
	Error   *rpcError       `json:"error,omitempty"`
}

type rpcNotification struct {
	JSONRPC string `json:"jsonrpc"`
	Method  string `json:"method"`
	Params  any    `json:"params,omitempty"`
}

const (
	codeParseError     = -32700
	codeInvalidRequest = -32600
	codeMethodNotFound = -32601
	codeInvalidParams  = -32602
	codeInternalError  = -32603
)

// ── 连接 ────────────────────────────────────────────────────────────────────

// clientReply 是客户端对 callClient 请求的回执（result 或 error 二选一）。
type clientReply struct {
	result json.RawMessage
	err    error
}

type conn struct {
	gateway string
	token   string
	client  *http.Client

	mu      sync.Mutex
	out     *bufio.Writer
	nextID  int
	waiters map[int]chan clientReply

	modeMu sync.Mutex
	modes  map[string]string

	cancelMu   sync.Mutex
	cancelling map[string]context.CancelFunc
}

func newConn(gateway, token string) *conn {
	return &conn{
		gateway:    strings.TrimRight(gateway, "/"),
		token:      token,
		client:     &http.Client{Timeout: gatewayTimeout},
		out:        bufio.NewWriter(os.Stdout),
		waiters:    map[int]chan clientReply{},
		modes:      map[string]string{},
		cancelling: map[string]context.CancelFunc{},
	}
}

func (c *conn) write(v any) {
	b, err := json.Marshal(v)
	if err != nil {
		log.Printf("acp: marshal outbound failed: %v", err)
		return
	}
	c.mu.Lock()
	defer c.mu.Unlock()
	c.out.Write(b)
	c.out.WriteByte('\n')
	if err := c.out.Flush(); err != nil {
		log.Printf("acp: flush failed: %v", err)
	}
}

func (c *conn) reply(id json.RawMessage, result any, rerr *rpcError) {
	if len(id) == 0 {
		return // 通知不需要回执
	}
	c.write(rpcResponse{JSONRPC: "2.0", ID: id, Result: result, Error: rerr})
}

// notifySessionUpdate 推一条 session/update（ACP 的流式通道）。
func (c *conn) notifySessionUpdate(sessionID string, update map[string]any) {
	c.write(rpcNotification{
		JSONRPC: "2.0",
		Method:  "session/update",
		Params:  map[string]any{"sessionId": sessionID, "update": update},
	})
}

// callClient 调用**客户端**的方法（如 session/request_permission），等待其结果。
//
// 客户端的回执可以是 result（成功）或 error（拒绝/不支持）；两者都通过 dispatch 的
// 「无 method 且带 id」分支送回这里。context 取消时放弃等待并移除 waiter。
func (c *conn) callClient(ctx context.Context, method string, params any) (json.RawMessage, error) {
	c.mu.Lock()
	c.nextID++
	id := c.nextID
	ch := make(chan clientReply, 1)
	c.waiters[id] = ch
	c.mu.Unlock()

	c.write(map[string]any{"jsonrpc": "2.0", "id": id, "method": method, "params": params})

	select {
	case res := <-ch:
		return res.result, res.err
	case <-ctx.Done():
		c.mu.Lock()
		delete(c.waiters, id)
		c.mu.Unlock()
		return nil, ctx.Err()
	}
}

// ── 网关调用 ────────────────────────────────────────────────────────────────

func (c *conn) doJSON(ctx context.Context, method, path string, body any, out any) error {
	var buf bytes.Buffer
	if body != nil {
		if err := json.NewEncoder(&buf).Encode(body); err != nil {
			return err
		}
	}
	req, err := http.NewRequestWithContext(ctx, method, c.gateway+path, &buf)
	if err != nil {
		return err
	}
	req.Header.Set("Content-Type", "application/json")
	if c.token != "" {
		req.Header.Set("Authorization", "Bearer "+c.token)
	}
	resp, err := c.client.Do(req)
	if err != nil {
		return err
	}
	defer resp.Body.Close()
	raw, _ := io.ReadAll(io.LimitReader(resp.Body, 1<<20))
	if resp.StatusCode >= 300 {
		return fmt.Errorf("gateway %s %s: status %d: %s", method, path, resp.StatusCode, strings.TrimSpace(string(raw)))
	}
	if out != nil {
		if err := json.Unmarshal(raw, out); err != nil {
			return fmt.Errorf("gateway %s %s: bad JSON: %w", method, path, err)
		}
	}
	return nil
}

// ── 方法实现 ────────────────────────────────────────────────────────────────

func (c *conn) handleInitialize(id json.RawMessage, _ json.RawMessage) {
	authMethods := []map[string]any{}
	if c.token == "" {
		// 如实声明：没有 token 就连不上网关，别让客户端以为"没事"。
		authMethods = append(authMethods, map[string]any{
			"id":          "chiron-token",
			"name":        "Chiron API token",
			"description": "Set CHIRON_ACP_TOKEN to a Chiron API token (or JWT) before starting chiron-acp.",
		})
	}
	c.reply(id, map[string]any{
		"protocolVersion": protocolVersion,
		"agentCapabilities": map[string]any{
			// 支持 session/load：从网关历史回放旧会话。
			"loadSession": true,
			// 我们支持流式回复与"取消当前轮"；不宣称支持客户端侧 fs 代理。
			"promptCapabilities": map[string]any{
				"image":           false,
				"audio":           false,
				"embeddedContext": false,
			},
		},
		"authMethods": authMethods,
	}, nil)
}

func (c *conn) handleAuthenticate(id json.RawMessage) {
	if c.token == "" {
		c.reply(id, nil, &rpcError{
			Code:    codeInvalidParams,
			Message: "no token configured: set CHIRON_ACP_TOKEN",
		})
		return
	}
	// 一次探活：token 不可用时**当场**失败，而不是等到用户发第一条消息。
	ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
	defer cancel()
	if err := c.doJSON(ctx, http.MethodGet, "/v1/models", nil, nil); err != nil {
		c.reply(id, nil, &rpcError{Code: codeInvalidParams, Message: "authentication failed: " + err.Error()})
		return
	}
	c.reply(id, map[string]any{}, nil)
}

func (c *conn) handleSessionNew(id json.RawMessage, params json.RawMessage) {
	var p struct {
		Cwd        string         `json:"cwd"`
		McpServers []any          `json:"mcpServers"`
		Meta       map[string]any `json:"_meta"`
	}
	_ = json.Unmarshal(params, &p) // 参数可空：ACP 允许只带 cwd

	ctx, cancel := context.WithTimeout(context.Background(), 30*time.Second)
	defer cancel()

	// 在网关上建一个真实会话 —— 这样会话历史、计费、审计都与会话一致地成立，
	// 而不是在 ACP 进程里伪造一个只存在于内存的 id。
	var resp struct {
		Data struct {
			ID string `json:"id"`
		} `json:"data"`
		ID string `json:"id"`
	}
	body := map[string]any{
		"title":      "ACP session",
		"llm_config": map[string]any{},
	}
	if err := c.doJSON(ctx, http.MethodPost, "/v1/conversations", body, &resp); err != nil {
		c.reply(id, nil, &rpcError{Code: codeInternalError, Message: "failed to create session: " + err.Error()})
		return
	}
	sessionID := resp.Data.ID
	if sessionID == "" {
		sessionID = resp.ID
	}
	if sessionID == "" {
		c.reply(id, nil, &rpcError{Code: codeInternalError, Message: "gateway did not return a session id"})
		return
	}
	c.setMode(sessionID, "default")
	c.reply(id, map[string]any{"sessionId": sessionID, "modes": availableModes("default")}, nil)
}

func (c *conn) handleSessionPrompt(id json.RawMessage, params json.RawMessage) {
	var p struct {
		SessionID string `json:"sessionId"`
		Prompt    []struct {
			Type string `json:"type"`
			Text string `json:"text"`
		} `json:"prompt"`
	}
	if err := json.Unmarshal(params, &p); err != nil {
		c.reply(id, nil, &rpcError{Code: codeInvalidParams, Message: "invalid params: " + err.Error()})
		return
	}
	if p.SessionID == "" {
		c.reply(id, nil, &rpcError{Code: codeInvalidParams, Message: "sessionId is required"})
		return
	}
	// 本轮文本 = 所有 text 块拼接（非 text 块当前不支持，如实忽略而不是编造）。
	var sb strings.Builder
	for _, b := range p.Prompt {
		if b.Type == "text" {
			sb.WriteString(b.Text)
		}
	}
	content := strings.TrimSpace(sb.String())
	if content == "" {
		c.reply(id, nil, &rpcError{Code: codeInvalidParams, Message: "prompt must contain text"})
		return
	}

	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()
	c.cancelMu.Lock()
	c.cancelling[p.SessionID] = cancel
	c.cancelMu.Unlock()
	defer func() {
		c.cancelMu.Lock()
		delete(c.cancelling, p.SessionID)
		c.cancelMu.Unlock()
	}()

	stop, err := c.streamPrompt(ctx, p.SessionID, content)
	if err != nil {
		if errors.Is(err, context.Canceled) {
			c.reply(id, map[string]any{"stopReason": stopCancelled}, nil)
			return
		}
		c.reply(id, nil, &rpcError{Code: codeInternalError, Message: err.Error()})
		return
	}
	c.reply(id, map[string]any{"stopReason": stop}, nil)
}

func (c *conn) handleSessionCancel(params json.RawMessage) {
	var p struct {
		SessionID string `json:"sessionId"`
	}
	if err := json.Unmarshal(params, &p); err != nil {
		return
	}
	c.cancelMu.Lock()
	cancel := c.cancelling[p.SessionID]
	c.cancelMu.Unlock()
	if cancel != nil {
		cancel()
	}
	// 同时通知网关侧真取消（引擎会中断这一轮）。
	ctx, cancelCtx := context.WithTimeout(context.Background(), 10*time.Second)
	defer cancelCtx()
	_ = c.doJSON(ctx, http.MethodPost, "/v1/agent/interrupt",
		map[string]any{"session_id": p.SessionID}, nil)
}

// ── 会话模式与会话加载（H19/H22）──────────────────────────────────────────────
//
// ACP 的 modes 是会话级状态（session/set_mode 切换）。三种模式：
//
//	default：引擎 normal 模式（读写由 tools_mode 授权决定）；
//	code：   引擎 code 模式（编码 persona）；
//	plan：   构造性只读子 Agent（H22）—— 下发 plan_phase=planning，引擎 guards
//	         在 planning 阶段只放行只读工具与 todo_write，模型构造方案/计划而不改状态。

func availableModes(current string) map[string]any {
	return map[string]any{
		"currentModeId": current,
		"availableModes": []map[string]any{
			{"id": "default", "name": "Default", "description": "Standard agent mode."},
			{"id": "code", "name": "Code", "description": "Coding agent persona."},
			{"id": "plan", "name": "Plan (read-only)", "description": "Constructive read-only: produce a plan; state-changing tools are blocked."},
		},
	}
}

func validSessionMode(mode string) bool {
	switch mode {
	case "default", "code", "plan":
		return true
	}
	return false
}

func (c *conn) setMode(sessionID, mode string) {
	c.modeMu.Lock()
	c.modes[sessionID] = mode
	c.modeMu.Unlock()
}

func (c *conn) modeFor(sessionID string) string {
	c.modeMu.Lock()
	defer c.modeMu.Unlock()
	if mode := c.modes[sessionID]; mode != "" {
		return mode
	}
	return "default"
}

// sessionLLMConfig 把 ACP 会话模式翻译成提交给网关的 llm_config。
//
// plan 模式的只读门是**服务端会话状态**（runtime.plan_phase），不是提交字段：网关会
// 忽略请求体里的 plan_phase（internal/api/plan_mode.go），真正的切换在
// handleSessionSetMode 里 PUT /v1/sessions/{id}/runtime。所以 plan 与 default 提交
// 相同的 llm_config，plan_phase 由网关从会话状态注入。
func sessionLLMConfig(mode string) map[string]any {
	if mode == "code" {
		return map[string]any{"mode": "code"}
	}
	return map[string]any{"mode": "normal"}
}

func (c *conn) handleSessionSetMode(id json.RawMessage, params json.RawMessage) {
	var p struct {
		SessionID string `json:"sessionId"`
		ModeID    string `json:"modeId"`
	}
	if err := json.Unmarshal(params, &p); err != nil || p.SessionID == "" || p.ModeID == "" {
		c.reply(id, nil, &rpcError{Code: codeInvalidParams, Message: "sessionId and modeId are required"})
		return
	}
	if !validSessionMode(p.ModeID) {
		c.reply(id, nil, &rpcError{Code: codeInvalidParams, Message: "unknown session mode: " + p.ModeID})
		return
	}
	// 切到 plan：写会话 runtime.plan_phase=planning（引擎 planning 阶段只放行只读工具与
	// todo_write）；切回 default/code：null 清除阶段，回到普通对话。
	var patch map[string]any
	if p.ModeID == "plan" {
		patch = map[string]any{"plan_phase": "planning"}
	} else {
		patch = map[string]any{"plan_phase": nil}
	}
	ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
	defer cancel()
	path := "/v1/sessions/" + url.PathEscape(p.SessionID) + "/runtime"
	if err := c.doJSON(ctx, http.MethodPut, path, patch, nil); err != nil {
		c.reply(id, nil, &rpcError{Code: codeInternalError, Message: "failed to switch mode: " + err.Error()})
		return
	}
	c.setMode(p.SessionID, p.ModeID)
	c.reply(id, map[string]any{}, nil)
}

func (c *conn) handleSessionLoad(id json.RawMessage, params json.RawMessage) {
	var p struct {
		SessionID string `json:"sessionId"`
	}
	if err := json.Unmarshal(params, &p); err != nil || p.SessionID == "" {
		c.reply(id, nil, &rpcError{Code: codeInvalidParams, Message: "sessionId is required"})
		return
	}
	ctx, cancel := context.WithTimeout(context.Background(), 30*time.Second)
	defer cancel()
	// 网关 GET /v1/conversations/{id} 返回 {success, data:{messages:[...]}}。工具调用过程
	// 不回放：历史里的 tool_calls 是 OpenAI 格式而不是逐条事件序列，编造配对不如少回放。
	var resp struct {
		Data struct {
			Messages []struct {
				Role    string `json:"role"`
				Content string `json:"content"`
			} `json:"messages"`
		} `json:"data"`
	}
	path := "/v1/conversations/" + url.PathEscape(p.SessionID) + "?limit=200"
	if err := c.doJSON(ctx, http.MethodGet, path, nil, &resp); err != nil {
		c.reply(id, nil, &rpcError{Code: codeInvalidParams, Message: "failed to load session: " + err.Error()})
		return
	}
	c.modeMu.Lock()
	if _, ok := c.modes[p.SessionID]; !ok {
		c.modes[p.SessionID] = "default"
	}
	c.modeMu.Unlock()
	for _, m := range resp.Data.Messages {
		if m.Content == "" {
			continue
		}
		kind := updateAgentMessage
		switch m.Role {
		case "user":
			kind = updateUserMessage
		case "assistant":
			kind = updateAgentMessage
		default:
			continue
		}
		c.notifySessionUpdate(p.SessionID, map[string]any{
			"sessionUpdate": kind,
			"content":       map[string]any{"type": "text", "text": m.Content},
		})
	}
	c.reply(id, map[string]any{}, nil)
}

// ── 审批：引擎 approval 事件 → 编辑器的 session/request_permission ────────────

type sseEvent struct {
	Type      string `json:"type"`
	Content   string `json:"content"`
	ID        string `json:"tool_call_id"`
	Name      string `json:"tool_name"`
	Arguments string `json:"tool_arguments"`
	Error     string `json:"error"`
	Stop      string `json:"stop_reason"`
}

// permissionOptions 是发给客户端的两个选项。裁决失败（客户端报错、取消、未知选项）
// 一律按拒绝处理 —— 不能替用户默认批准。
var permissionOptions = []map[string]any{
	{"optionId": "allow_once", "name": "Allow", "kind": "allow_once"},
	{"optionId": "reject_once", "name": "Reject", "kind": "reject_once"},
}

func (c *conn) requestPermission(ctx context.Context, sessionID string, ev sseEvent) bool {
	raw, err := c.callClient(ctx, "session/request_permission", map[string]any{
		"sessionId": sessionID,
		"toolCall": map[string]any{
			"toolCallId": ev.ID,
			"title":      ev.Name,
			"kind":       "other",
			"status":     "pending",
			"rawInput":   ev.Arguments,
		},
		"options": permissionOptions,
	})
	if err != nil {
		log.Printf("chiron-acp: request_permission failed for %s: %v (treated as reject)", ev.ID, err)
		return false
	}
	return permissionApproved(raw)
}

func permissionApproved(raw json.RawMessage) bool {
	var resp struct {
		Outcome struct {
			Outcome  string `json:"outcome"`
			OptionID string `json:"optionId"`
		} `json:"outcome"`
	}
	if err := json.Unmarshal(raw, &resp); err != nil {
		return false
	}
	return resp.Outcome.Outcome == "selected" && resp.Outcome.OptionID == "allow_once"
}

func (c *conn) submitApproval(sessionID, toolCallID string, approved bool) error {
	decision := "reject"
	if approved {
		decision = "approve"
	}
	reqCtx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
	defer cancel()
	return c.doJSON(reqCtx, http.MethodPost, "/v1/agent/approval", map[string]any{
		"session_id":   sessionID,
		"tool_call_id": toolCallID,
		"approved":     approved,
		"decision":     decision,
		"reason":       "ACP session/request_permission",
	}, nil)
}

// ── 流式：把网关 SSE 事件翻译成 ACP session/update ─────────────────────────────

func (c *conn) streamPrompt(ctx context.Context, sessionID, content string) (string, error) {
	payload := map[string]any{
		"content":    content,
		"session_id": sessionID,
		"llm_config": sessionLLMConfig(c.modeFor(sessionID)),
	}
	raw, err := json.Marshal(payload)
	if err != nil {
		return "", err
	}
	req, err := http.NewRequestWithContext(ctx, http.MethodPost, c.gateway+"/v1/agent/submit", bytes.NewReader(raw))
	if err != nil {
		return "", err
	}
	req.Header.Set("Content-Type", "application/json")
	req.Header.Set("Accept", "text/event-stream")
	if c.token != "" {
		req.Header.Set("Authorization", "Bearer "+c.token)
	}

	streamClient := &http.Client{} // 流式：不用总超时（长回合很常见）
	resp, err := streamClient.Do(req)
	if err != nil {
		return "", fmt.Errorf("submit failed: %w", err)
	}
	defer resp.Body.Close()
	if resp.StatusCode >= 300 {
		body, _ := io.ReadAll(io.LimitReader(resp.Body, 8192))
		return "", fmt.Errorf("submit rejected: status %d: %s", resp.StatusCode, strings.TrimSpace(string(body)))
	}

	// ── H42：严格区分 SSE / 202-JSON / 其它 ────────────────────────────────
	//
	// 此前只判断"不是 3xx 就当事件流扫"。而网关的 `/v1/agent/submit` 既可能回
	// `text/event-stream`，也可能回 **202 + JSON 回执**（本仓 routes_agent.go 就是后者）。
	// 回执里没有任何 `data:` 行 ⇒ 扫描循环一次都不进 ⇒ 函数返回默认的 `end_turn`，
	// 编辑器于是显示"回答完成"，可实际上这一轮根本没有内容。这是**假成功**。
	contentType := strings.ToLower(resp.Header.Get("Content-Type"))
	body := bufio.NewReaderSize(resp.Body, 64*1024)
	isSSE := strings.Contains(contentType, "text/event-stream")
	if !isSSE {
		// 头不可信时看**内容形态**：真实网关可能漏设 Content-Type（或经代理被改写），
		// 此时 `data:` 帧仍然说明这是事件流。判据只看开头几行，不读整包。
		if head, _ := body.Peek(4096); looksLikeSSE(head) {
			isSSE = true
		}
	}
	if !isSSE {
		raw, _ := io.ReadAll(io.LimitReader(body, 64*1024))
		text := strings.TrimSpace(string(raw))
		// 202 + JSON：网关只接受了任务，并没有把这一轮的事件流交出来。
		// 没有事件流就拿不到 assistant 终态 ⇒ 如实失败，而不是假装 end_turn。
		if resp.StatusCode == http.StatusAccepted {
			return "", fmt.Errorf(
				"gateway accepted the turn (202) but returned no event stream (%s); "+
					"cannot report an assistant terminal state — body: %s",
				contentType, truncateForLog(text))
		}
		// 少数实现会在 JSON 里直接给出终态；只有在**明确**属于助手输出时才认。
		if stop, ok := terminalStopFromJSON(text); ok {
			return stop, nil
		}
		return "", fmt.Errorf("submit returned %s (status %d) without an event stream: %s",
			contentType, resp.StatusCode, truncateForLog(text))
	}

	stop := stopEndTurn
	// sawAnyEvent：这一轮到底有没有**任何**助手侧产物（文本/思考/工具调用/结果）。
	// 没有产物却有 done，只能说明网关这一侧什么都没做成 —— 不能报"答完了"。
	sawAnyEvent := false
	scanner := bufio.NewScanner(body)
	scanner.Buffer(make([]byte, 0, 64*1024), 4*1024*1024)
	for scanner.Scan() {
		line := scanner.Text()
		if !strings.HasPrefix(line, "data:") {
			continue // "event:" / 注释 / 空行：ACP 侧只需要载荷
		}
		payloadText := strings.TrimSpace(strings.TrimPrefix(line, "data:"))
		if payloadText == "" || payloadText == "[DONE]" {
			continue
		}
		var ev sseEvent
		if err := json.Unmarshal([]byte(payloadText), &ev); err != nil {
			continue // 无法解析的帧：跳过而不是中断整轮
		}
		switch ev.Type {
		case "text":
			if ev.Content != "" {
				sawAnyEvent = true
				c.notifySessionUpdate(sessionID, map[string]any{
					"sessionUpdate": updateAgentMessage,
					"content":       map[string]any{"type": "text", "text": ev.Content},
				})
			}
		case "thinking":
			if ev.Content != "" {
				sawAnyEvent = true
				c.notifySessionUpdate(sessionID, map[string]any{
					"sessionUpdate": updateAgentThought,
					"content":       map[string]any{"type": "text", "text": ev.Content},
				})
			}
		case "tool_call":
			sawAnyEvent = true
			c.notifySessionUpdate(sessionID, map[string]any{
				"sessionUpdate": updateToolCall,
				"toolCallId":    ev.ID,
				"title":         ev.Name,
				"kind":          "other",
				"status":        "in_progress",
				"rawInput":      ev.Arguments,
			})
		case "approval":
			// 引擎在工具需要用户批准时发 approval 事件。把裁决权交给编辑器：
			// session/request_permission 等待客户端选择，再把结果 POST /v1/agent/approval。
			if ev.ID != "" {
				approved := c.requestPermission(ctx, sessionID, ev)
				if err := c.submitApproval(sessionID, ev.ID, approved); err != nil {
					log.Printf("chiron-acp: submit approval for %s failed: %v", ev.ID, err)
				}
			}
		case "tool_result":
			sawAnyEvent = true
			status := "completed"
			if strings.Contains(ev.Content, `"error"`) {
				status = "failed"
			}
			c.notifySessionUpdate(sessionID, map[string]any{
				"sessionUpdate": updateToolCallDone,
				"toolCallId":    ev.ID,
				"status":        status,
				"rawOutput":     ev.Content,
			})
		case "error":
			// 引擎侧错误：如实收尾（ACP 没有"error 事件"，用 refusal 表达"这一轮没做成"）。
			if ev.Error != "" {
				c.notifySessionUpdate(sessionID, map[string]any{
					"sessionUpdate": updateAgentMessage,
					"content":       map[string]any{"type": "text", "text": "\n[error] " + ev.Error},
				})
			}
			return stopRefusal, nil
		case "cancelled":
			return stopCancelled, nil
		case "done":
			// 段级 done 是引擎的终态标记。但**一个助手侧产物都没有**且没带 stop 时
			// 不能当成"答完了"（空转的 done），继续等 turn_done。
			if !sawAnyEvent && ev.Stop == "" {
				continue
			}
			return stop, nil
		case "turn_done":
			// 网关的整轮终态：权威的"这轮结束了"。仍然要求这一轮真的产出过东西。
			if !sawAnyEvent {
				return "", fmt.Errorf("turn finished without any assistant output (session=%s)", sessionID)
			}
			return stop, nil
		}
	}
	if err := scanner.Err(); err != nil {
		if errors.Is(ctx.Err(), context.Canceled) {
			return stopCancelled, context.Canceled
		}
		return "", fmt.Errorf("stream read failed: %w", err)
	}
	// ── H42：流结束但**没有终态事件** ⇒ 必须失败 ────────────────────────────
	//
	// 此前无论扫到什么（甚至一条都没有）都返回 `end_turn`。于是"网关半路断开"
	// 与"模型确实答完了"在编辑器里长得一模一样。
	return "", fmt.Errorf("event stream ended without a terminal turn event (session=%s)", sessionID)
}

// truncateForLog 把网关回执截短，避免把整页 HTML/JSON 塞进 ACP 错误里。
func truncateForLog(s string) string {
	const limit = 512
	if len(s) <= limit {
		return s
	}
	return s[:limit] + "…"
}

// looksLikeSSE 只看开头几行判断是不是事件流（`data:` / `event:` / `:` 注释 / `id:`）。
//
// 为什么不能只信 Content-Type：经反代、或在测试桩里，这个头经常缺失或被改写。
// 只看"开头是不是 JSON 对象"也不够 —— SSE 的第一行也可能恰好以 `{` 开头的注释。
func looksLikeSSE(head []byte) bool {
	if len(head) == 0 {
		return false
	}
	for _, line := range strings.Split(string(head), "\n") {
		line = strings.TrimRight(line, "\r")
		trimmed := strings.TrimSpace(line)
		if trimmed == "" {
			continue
		}
		switch {
		case strings.HasPrefix(trimmed, "data:"),
			strings.HasPrefix(trimmed, "event:"),
			strings.HasPrefix(trimmed, "id:"),
			strings.HasPrefix(trimmed, "retry:"),
			strings.HasPrefix(trimmed, ":"):
			return true
		default:
			return false // 第一行有内容且不是 SSE 帧 ⇒ 按普通响应处理
		}
	}
	return false
}

// terminalStopFromJSON 只在 JSON 回执**明确**表达助手终态时才接受。
//
// 判据刻意保守：必须有非空 `stop_reason`（或 `stopReason`）且不是错误 envelope。
// "有个 200 和一个 JSON" 不等于"这一轮答完了" —— 那正是 H42 要消灭的假成功。
func terminalStopFromJSON(body string) (string, bool) {
	if body == "" {
		return "", false
	}
	var probe struct {
		OK        *bool  `json:"ok"`
		Success   *bool  `json:"success"`
		Error     string `json:"error"`
		Stop      string `json:"stop_reason"`
		StopCamel string `json:"stopReason"`
	}
	if err := json.Unmarshal([]byte(body), &probe); err != nil {
		return "", false
	}
	if probe.Error != "" {
		return "", false
	}
	if probe.OK != nil && !*probe.OK {
		return "", false
	}
	if probe.Success != nil && !*probe.Success {
		return "", false
	}
	stop := probe.Stop
	if stop == "" {
		stop = probe.StopCamel
	}
	switch stop {
	case stopEndTurn, stopMaxTokens, stopCancelled, stopRefusal, stopMaxTurns:
		return stop, true
	}
	return "", false
}

// ── 主循环 ──────────────────────────────────────────────────────────────────

func (c *conn) dispatch(ctx context.Context, raw []byte) {
	var req rpcRequest
	if err := json.Unmarshal(raw, &req); err != nil {
		c.write(rpcResponse{
			JSONRPC: "2.0",
			ID:      json.RawMessage("null"),
			Error:   &rpcError{Code: codeParseError, Message: "invalid JSON"},
		})
		return
	}

	switch req.Method {
	case "initialize":
		c.handleInitialize(req.ID, req.Params)
	case "authenticate":
		c.handleAuthenticate(req.ID)
	case "session/new":
		c.handleSessionNew(req.ID, req.Params)
	case "session/prompt":
		// ── H42：一轮 prompt 可能跑几分钟，**不能**在这里同步等 ──────────────
		//
		// 此前 `dispatch` 是同步调用的，于是 stdin 循环被这一轮堵住：
		// `session/cancel` 与「审批/权限」回执都得排队——用户点了取消，编辑器
		// 却要等模型自己跑完才被读到；而取消的价值恰恰是"立刻停"。
		// 这里改成独立 goroutine：阅读循环继续收报文，取消与回执即时生效。
		// 写回路径本来就在 `c.write` 的互斥量里，多协程并发输出是安全的。
		go func(id json.RawMessage, params json.RawMessage) {
			// 单个请求崩掉不能带走整个进程（否则编辑器侧表现为"agent 突然消失"）。
			defer func() {
				if r := recover(); r != nil {
					log.Printf("chiron-acp: session/prompt panic: %v", r)
					c.reply(id, nil, &rpcError{Code: codeInternalError, Message: "internal error"})
				}
			}()
			c.handleSessionPrompt(id, params)
		}(req.ID, req.Params)
	case "session/cancel":
		c.handleSessionCancel(req.Params)
	case "session/load":
		c.handleSessionLoad(req.ID, req.Params)
	case "session/set_mode":
		c.handleSessionSetMode(req.ID, req.Params)
	default:
		// 客户端对我们发起的请求的回执（有 id、无 method）：由 callClient 的等待者消费。
		if len(req.ID) > 0 && req.Method == "" {
			var n int
			if err := json.Unmarshal(req.ID, &n); err == nil {
				c.mu.Lock()
				ch := c.waiters[n]
				delete(c.waiters, n)
				c.mu.Unlock()
				if ch != nil {
					reply := clientReply{result: req.Result}
					if req.Error != nil {
						reply.err = fmt.Errorf("client error %d: %s", req.Error.Code, req.Error.Message)
					}
					ch <- reply
				}
				return
			}
		}
		c.reply(req.ID, nil, &rpcError{
			Code:    codeMethodNotFound,
			Message: "method not supported by chiron-acp: " + req.Method,
		})
	}
}

func main() {
	gateway := os.Getenv("CHIRON_GATEWAY_URL")
	if gateway == "" {
		gateway = "http://127.0.0.1:8080"
	}
	token := strings.TrimSpace(os.Getenv("CHIRON_ACP_TOKEN"))

	log.SetOutput(os.Stderr) // stdout 是协议通道，日志一律走 stderr
	log.Printf("chiron-acp started (gateway=%s, token=%s)", gateway, tokenState(token))

	c := newConn(gateway, token)
	ctx := context.Background()

	scanner := bufio.NewScanner(os.Stdin)
	scanner.Buffer(make([]byte, 0, 64*1024), 8*1024*1024)
	for scanner.Scan() {
		line := bytes.TrimSpace(scanner.Bytes())
		if len(line) == 0 {
			continue
		}
		c.dispatch(ctx, line)
	}
	if err := scanner.Err(); err != nil {
		log.Printf("chiron-acp: stdin read failed: %v", err)
	}
	log.Printf("chiron-acp: stdin closed, exiting")
}

func tokenState(token string) string {
	if token == "" {
		return "missing (set CHIRON_ACP_TOKEN)"
	}
	return "set"
}
