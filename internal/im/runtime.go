package im

import (
	"context"
	"crypto/rand"
	"encoding/hex"
	"errors"
	"fmt"
	"log/slog"
	"strings"
	"sync"
	"time"

	"github.com/Athenavi/chiron/internal/broadcast"
)

// API 是 Runtime 对 Chiron 业务面的窄接口。生产实现是 LocalAPI；单测用假件。
type API interface {
	CreateSession(ctx context.Context, title string) (string, error)
	BindProject(ctx context.Context, projectID, sessionID string) error
	Submit(ctx context.Context, sessionID, text string, llmConfig, workbenchCtx map[string]any, attachments []map[string]any) error
	Approval(ctx context.Context, sessionID, toolCallID string, approved bool, reason string) error
	Answer(ctx context.Context, sessionID, toolCallID, answer string) error
	Interrupt(ctx context.Context, sessionID string) error
	Steer(ctx context.Context, sessionID, text string) error
}

// AdapterFactory 把一个连接构造成平台适配器。
//
// 放在 Runtime 外注入，是为了让 `internal/im` 不 import 具体适配器包：
// adapter 包反过来依赖 im 的类型，直接 import 会形成环。
type AdapterFactory func(Connection, Secret, *slog.Logger) (Adapter, error)

// APIFactory 构造连接所属用户的 LocalAPI。
type APIFactory func(Connection) (API, error)

type RuntimeConfig struct {
	Store       *Store
	Hub         *broadcast.Hub
	Adapter     AdapterFactory
	API         APIFactory
	Logger      *slog.Logger
	MaxQueue    int
	SendTimeout time.Duration
}

type Runtime struct {
	cfg RuntimeConfig
	log *slog.Logger

	base context.Context

	mu    sync.Mutex
	conns map[string]*connState
	codes map[string]bindCode
	seen  map[string]time.Time
}

type connState struct {
	conn    Connection
	secret  Secret
	adapter Adapter
	api     API
	cancel  context.CancelFunc
	status  string
	err     string

	mu    sync.Mutex
	chats map[string]*chatState
}

type chatState struct {
	key       string
	sessionID string
	projectID string
	model     string

	mu        sync.Mutex
	running   bool
	cancel    context.CancelFunc
	queue     []queuedMessage
	approvals map[string]approvalRef
	asks      map[string]askRef
}

type queuedMessage struct {
	text      string
	messageID string
	media     []InboundMedia
}

type approvalRef struct {
	toolCallID string
	sessionID  string
	expiresAt  time.Time
}

type askRef struct {
	toolCallID string
	sessionID  string
	expiresAt  time.Time
}

type bindCode struct {
	connectionID string
	userID       string
	expiresAt    time.Time
	used         bool
}

func NewRuntime(cfg RuntimeConfig) *Runtime {
	if cfg.Logger == nil {
		cfg.Logger = slog.Default()
	}
	if cfg.MaxQueue <= 0 {
		cfg.MaxQueue = 1
	}
	if cfg.SendTimeout <= 0 {
		cfg.SendTimeout = 20 * time.Second
	}
	return &Runtime{
		cfg:   cfg,
		log:   cfg.Logger.With("component", "im_runtime"),
		conns: make(map[string]*connState),
		codes: make(map[string]bindCode),
		seen:  make(map[string]time.Time),
	}
}

func (r *Runtime) Start(ctx context.Context) {
	r.base = ctx
	if r.cfg.Store == nil || r.cfg.Adapter == nil || r.cfg.API == nil {
		r.log.Warn("im runtime not configured; skipping start")
		return
	}
	conns, err := r.cfg.Store.ListEnabledConnections(ctx)
	if err != nil {
		r.log.Error("im: load enabled connections failed", "err", err)
		return
	}
	for _, c := range conns {
		r.StartConnection(ctx, c)
	}
}

func (r *Runtime) StartConnection(parent context.Context, conn Connection) {
	// 设置页请求的 context 在响应结束时会被取消；适配器必须挂在网关生命周期上，
	// 否则用户点一次「保存」后连接会立刻被 cancel。
	if r.base != nil {
		parent = r.base
	}
	r.StopConnection(conn.ID)
	if !conn.Enabled {
		return
	}
	profile, err := r.cfg.Store.EnsureProfile(parent, conn)
	if err != nil {
		r.setStateError(conn.ID, "profile_error", err)
		return
	}
	conn.AgentID = profile.AgentID
	secret, err := r.cfg.Store.OpenSecret(conn.SecretCipher)
	if err != nil {
		r.setStateError(conn.ID, "secret_unavailable", err)
		return
	}
	api, err := r.cfg.API(conn)
	if err != nil {
		r.setStateError(conn.ID, "api_unavailable", err)
		return
	}
	adapter, err := r.cfg.Adapter(conn, secret, r.log)
	if err != nil {
		r.setStateError(conn.ID, "adapter_unavailable", err)
		return
	}
	ctx, cancel := context.WithCancel(parent)
	st := &connState{
		conn: conn, secret: secret, adapter: adapter, api: api,
		cancel: cancel, status: "connecting", chats: make(map[string]*chatState),
	}
	r.mu.Lock()
	r.conns[conn.ID] = st
	r.mu.Unlock()

	if err := adapter.Start(ctx); err != nil {
		cancel()
		r.setStateError(conn.ID, "start_failed", err)
		_ = r.cfg.Store.SetStatus(context.Background(), conn.ID, "error", err.Error(), false)
		return
	}
	st.status = "connected"
	_ = r.cfg.Store.SetStatus(context.Background(), conn.ID, "connected", "", true)
	go r.dispatchLoop(ctx, st)
	r.log.Info("im connection started", "connection", conn.ID, "provider", conn.Provider, "domain", conn.Domain)
}

func (r *Runtime) StopConnection(id string) {
	r.mu.Lock()
	st := r.conns[id]
	delete(r.conns, id)
	r.mu.Unlock()
	if st == nil {
		return
	}
	st.cancel()
	_ = st.adapter.Stop()
	_ = r.cfg.Store.SetStatus(context.Background(), id, "disabled", "", false)
	r.log.Info("im connection stopped", "connection", id)
}

func (r *Runtime) StopAll() {
	r.mu.Lock()
	ids := make([]string, 0, len(r.conns))
	for id := range r.conns {
		ids = append(ids, id)
	}
	r.mu.Unlock()
	for _, id := range ids {
		r.StopConnection(id)
	}
}

func (r *Runtime) setStateError(id, status string, err error) {
	msg := ""
	if err != nil {
		msg = err.Error()
	}
	r.mu.Lock()
	if st := r.conns[id]; st != nil {
		st.status = status
		st.err = msg
	}
	r.mu.Unlock()
	_ = r.cfg.Store.SetStatus(context.Background(), id, status, msg, false)
	r.log.Warn("im connection error", "connection", id, "status", status, "err", msg)
}

// IssueBindCode 生成一次性 owner 绑定码（内存态，单实例）。
func (r *Runtime) IssueBindCode(connID, userID string) (string, time.Time) {
	var raw [5]byte
	_, _ = rand.Read(raw[:])
	code := strings.ToUpper(hex.EncodeToString(raw[:]))
	expires := time.Now().Add(10 * time.Minute)
	r.mu.Lock()
	r.codes[code] = bindCode{connectionID: connID, userID: userID, expiresAt: expires}
	r.mu.Unlock()
	return code, expires
}

func (r *Runtime) dispatchLoop(ctx context.Context, st *connState) {
	for {
		select {
		case <-ctx.Done():
			return
		case msg, ok := <-st.adapter.Messages():
			if !ok {
				return
			}
			r.handleMessage(ctx, st, msg)
		}
	}
}

func (r *Runtime) handleMessage(ctx context.Context, st *connState, msg InboundMessage) {
	text := strings.TrimSpace(msg.Text)
	// 同一条卡片消息上的 approve / deny 共享 open_message_id；只按 message_id
	// 去重会把第二次点击当成重复投递吞掉。把正文一起进键，既保留普通消息的
	// 重放保护，又允许同一张卡片上的不同命令各处理一次。
	if msg.MessageID != "" && r.markSeen(st.conn.ID, msg.MessageID+":"+text) {
		return
	}
	if text == "" && len(msg.Media) == 0 {
		_ = r.sendText(ctx, st, msg, "目前只支持文本消息。")
		return
	}
	actor := firstNonEmpty(msg.OperatorID, msg.UserID)
	if msg.ResolveUserName != nil && (msg.UserName == "" || msg.UserName == msg.UserID) {
		rctx, cancel := context.WithTimeout(ctx, 3*time.Second)
		if name := strings.TrimSpace(msg.ResolveUserName(rctx)); name != "" {
			msg.UserName = name
		}
		cancel()
	}

	// 未绑定：只接受 /bind <code>，其他消息一律给出明确指引。
	if st.conn.OwnerRemoteID == "" {
		if cmd, args := parseCommand(text); cmd == "bind" {
			r.tryBind(ctx, st, msg, actor, args)
			return
		}
		_ = r.sendText(ctx, st, msg, "此机器人尚未绑定。请在 Chiron 设置 → IM 机器人中生成绑定码，然后发送 /bind <code>。")
		return
	}
	if actor != st.conn.OwnerRemoteID {
		_ = r.sendText(ctx, st, msg, "此机器人仅限绑定用户使用。")
		return
	}
	if msg.ChatType != ChatDM && msg.ChatType != ChatDirect {
		if !st.conn.Config.AllowGroups {
			_ = r.sendText(ctx, st, msg, "此机器人未开启群聊。")
			return
		}
		if len(st.conn.Config.GroupIDs) > 0 && !contains(st.conn.Config.GroupIDs, msg.ChatID) {
			_ = r.sendText(ctx, st, msg, "此群不在允许列表中。")
			return
		}
	}

	state, err := r.ensureChatState(ctx, st, msg)
	if err != nil {
		_ = r.sendText(ctx, st, msg, "创建会话失败："+err.Error())
		return
	}
	if cmd, args := parseCommand(text); cmd != "" {
		if r.handleCommand(ctx, st, state, msg, cmd, args) {
			return
		}
	}
	r.enqueueTurn(ctx, st, state, msg, text)
}

func (r *Runtime) tryBind(ctx context.Context, st *connState, msg InboundMessage, actor, code string) {
	code = strings.ToUpper(strings.TrimSpace(code))
	if actor == "" {
		_ = r.sendText(ctx, st, msg, "无法识别发送者身份，绑定失败。")
		return
	}
	r.mu.Lock()
	entry, ok := r.codes[code]
	if ok && (entry.used || time.Now().After(entry.expiresAt) || entry.connectionID != st.conn.ID) {
		ok = false
	}
	if ok {
		entry.used = true
		r.codes[code] = entry
	}
	r.mu.Unlock()
	if !ok {
		_ = r.sendText(ctx, st, msg, "绑定码无效或已过期，请在设置页重新生成。")
		return
	}
	if err := r.cfg.Store.BindOwner(ctx, st.conn.ID, actor, firstNonEmpty(msg.UserName, actor)); err != nil {
		_ = r.sendText(ctx, st, msg, "绑定写入失败，请稍后重试。")
		return
	}
	st.conn.OwnerRemoteID = actor
	st.conn.OwnerDisplayName = firstNonEmpty(msg.UserName, actor)
	_ = r.sendText(ctx, st, msg, "绑定成功。现在可以直接给我发消息了。发送 /help 查看命令。")
}

func (r *Runtime) handleCommand(ctx context.Context, st *connState, state *chatState, msg InboundMessage, cmd string, args string) bool {
	switch cmd {
	case "help":
		_ = r.sendText(ctx, st, msg, helpText())
		return true
	case "status":
		_ = r.sendText(ctx, st, msg, r.statusText(state))
		return true
	case "new":
		sessionID, err := st.api.CreateSession(ctx, sessionTitle(st.conn, msg))
		if err != nil {
			_ = r.sendText(ctx, st, msg, "新建会话失败："+err.Error())
			return true
		}
		if err := st.api.BindProject(ctx, st.conn.Config.ProjectID, sessionID); err != nil {
			_ = r.sendText(ctx, st, msg, "会话已创建，但绑定项目失败："+err.Error())
		}
		state.mu.Lock()
		state.sessionID = sessionID
		state.projectID = st.conn.Config.ProjectID
		state.model = st.conn.Config.Model
		state.mu.Unlock()
		_ = r.cfg.Store.UpsertChat(ctx, Chat{
			ConnectionID: st.conn.ID, TenantID: st.conn.TenantID, UserID: st.conn.UserID,
			RemoteChatID: msg.ChatID, ThreadID: msg.ThreadID, ChatType: msg.ChatType,
			RemoteUserID: msg.UserID, SessionID: sessionID, ProjectID: st.conn.Config.ProjectID,
			Model: st.conn.Config.Model,
		})
		_ = r.sendText(ctx, st, msg, "已新建会话。")
		return true
	case "stop":
		state.mu.Lock()
		sessionID := state.sessionID
		state.mu.Unlock()
		if sessionID == "" {
			_ = r.sendText(ctx, st, msg, "当前没有会话。")
			return true
		}
		if err := st.api.Interrupt(ctx, sessionID); err != nil {
			_ = r.sendText(ctx, st, msg, "停止失败："+err.Error())
			return true
		}
		_ = r.sendText(ctx, st, msg, "已请求停止当前任务。")
		return true
	case "steer":
		if strings.TrimSpace(args) == "" {
			_ = r.sendText(ctx, st, msg, "用法：/steer <要补充的指令>")
			return true
		}
		state.mu.Lock()
		sessionID := state.sessionID
		state.mu.Unlock()
		if err := st.api.Steer(ctx, sessionID, args); err != nil {
			_ = r.sendText(ctx, st, msg, "追加指令失败："+err.Error())
			return true
		}
		_ = r.sendText(ctx, st, msg, "已把补充指令送入当前任务。")
		return true
	case "approve", "deny":
		r.decideApproval(ctx, st, state, msg, strings.TrimSpace(args), cmd == "approve")
		return true
	case "answer":
		r.answerAsk(ctx, st, state, msg, args)
		return true
	case "bind":
		_ = r.sendText(ctx, st, msg, "你已经完成绑定。")
		return true
	default:
		_ = r.sendText(ctx, st, msg, "未知命令。发送 /help 查看可用命令。")
		return true
	}
}

func (r *Runtime) decideApproval(ctx context.Context, st *connState, state *chatState, msg InboundMessage, shortID string, approved bool) {
	state.mu.Lock()
	ref, ok := state.approvals[shortID]
	if ok {
		delete(state.approvals, shortID)
	}
	state.mu.Unlock()
	if !ok || time.Now().After(ref.expiresAt) {
		_ = r.sendText(ctx, st, msg, "审批已过期或不存在。")
		return
	}
	if err := st.api.Approval(ctx, ref.sessionID, ref.toolCallID, approved, ""); err != nil {
		_ = r.sendText(ctx, st, msg, "提交审批失败："+err.Error())
		return
	}
	if approved {
		_ = r.sendText(ctx, st, msg, "已批准。")
	} else {
		_ = r.sendText(ctx, st, msg, "已拒绝。")
	}
}

func (r *Runtime) answerAsk(ctx context.Context, st *connState, state *chatState, msg InboundMessage, args string) {
	fields := strings.Fields(args)
	if len(fields) < 2 {
		_ = r.sendText(ctx, st, msg, "用法：/answer <id> <回答>")
		return
	}
	shortID := fields[0]
	answer := strings.TrimSpace(strings.TrimPrefix(args, shortID))
	state.mu.Lock()
	ref, ok := state.asks[shortID]
	if ok {
		delete(state.asks, shortID)
	}
	state.mu.Unlock()
	if !ok || time.Now().After(ref.expiresAt) {
		_ = r.sendText(ctx, st, msg, "问题已过期或不存在。")
		return
	}
	if err := st.api.Answer(ctx, ref.sessionID, ref.toolCallID, answer); err != nil {
		_ = r.sendText(ctx, st, msg, "提交回答失败："+err.Error())
		return
	}
	_ = r.sendText(ctx, st, msg, "已提交回答。")
}

func (r *Runtime) ensureChatState(ctx context.Context, st *connState, msg InboundMessage) (*chatState, error) {
	key := chatKey(st.conn.ID, msg.ChatID, msg.ThreadID)
	st.mu.Lock()
	state := st.chats[key]
	st.mu.Unlock()
	if state != nil && state.sessionID != "" {
		return state, nil
	}
	chat, err := r.cfg.Store.GetChat(ctx, st.conn.ID, msg.ChatID, msg.ThreadID)
	if err != nil {
		return nil, err
	}
	if chat == nil || chat.SessionID == "" {
		sessionID, err := st.api.CreateSession(ctx, sessionTitle(st.conn, msg))
		if err != nil {
			return nil, err
		}
		if err := st.api.BindProject(ctx, st.conn.Config.ProjectID, sessionID); err != nil {
			return nil, fmt.Errorf("bind project: %w", err)
		}
		chat = &Chat{
			ConnectionID: st.conn.ID, TenantID: st.conn.TenantID, UserID: st.conn.UserID,
			RemoteChatID: msg.ChatID, ThreadID: msg.ThreadID, ChatType: msg.ChatType,
			RemoteUserID: msg.UserID, SessionID: sessionID, ProjectID: st.conn.Config.ProjectID,
			Model: st.conn.Config.Model,
		}
		if err := r.cfg.Store.UpsertChat(ctx, *chat); err != nil {
			return nil, err
		}
	}
	state = &chatState{
		key: key, sessionID: chat.SessionID, projectID: chat.ProjectID, model: chat.Model,
		approvals: make(map[string]approvalRef), asks: make(map[string]askRef),
	}
	st.mu.Lock()
	st.chats[key] = state
	st.mu.Unlock()
	r.cfg.Store.TouchChat(ctx, st.conn.ID, msg.ChatID, msg.ThreadID)
	return state, nil
}

func (r *Runtime) enqueueTurn(ctx context.Context, st *connState, state *chatState, msg InboundMessage, text string) {
	state.mu.Lock()
	if state.running {
		if len(state.queue) >= r.cfg.MaxQueue {
			state.mu.Unlock()
			_ = r.sendText(ctx, st, msg, "当前任务仍在运行，排队已满。请等待完成或发送 /stop。")
			return
		}
		state.queue = append(state.queue, queuedMessage{text: text, messageID: msg.MessageID, media: msg.Media})
		state.mu.Unlock()
		_ = r.sendText(ctx, st, msg, "已排队，当前任务结束后处理。")
		return
	}
	state.running = true
	state.mu.Unlock()
	go r.runTurn(ctx, st, state, msg, text)
}

func (r *Runtime) runTurn(ctx context.Context, st *connState, state *chatState, msg InboundMessage, text string) {
	runCtx, cancel := context.WithCancel(ctx)
	state.mu.Lock()
	state.cancel = cancel
	sessionID := state.sessionID
	state.mu.Unlock()

	profile, err := r.cfg.Store.LoadProfile(ctx, st.conn)
	if err != nil || profile == nil {
		_ = r.sendText(ctx, st, msg, "机器人配置缺失或不可用，请在 Agents 页面修复后重试。")
		return
	}
	if profile.TimeoutSeconds > 0 {
		var timeoutCancel context.CancelFunc
		runCtx, timeoutCancel = context.WithTimeout(runCtx, time.Duration(profile.TimeoutSeconds)*time.Second)
		defer timeoutCancel()
	}
	defer func() {
		cancel()
		state.mu.Lock()
		state.cancel = nil
		state.running = false
		next := queuedMessage{}
		hasNext := false
		if len(state.queue) > 0 {
			next = state.queue[0]
			state.queue = state.queue[1:]
			state.running = true
			hasNext = true
		}
		state.mu.Unlock()
		if hasNext {
			nextMsg := msg
			nextMsg.Media = next.media
			go r.runTurn(ctx, st, state, nextMsg, next.text)
		}
	}()

	// 媒体在网关放行发送者之后才下载（适配器只提供 Load 回调）。下载失败的
	// 条目立即回一条可读提示，其余成功项作为附件随本轮提交；全部失败且没有
	// 正文时不再提交空回合，避免会话静默卡住。
	attachments, failures := r.loadInboundMedia(runCtx, msg.Media)
	for _, failure := range failures {
		_ = r.sendText(ctx, st, msg, failure)
	}
	if strings.TrimSpace(text) == "" && len(attachments) == 0 {
		return
	}

	subID := "im:" + st.conn.ID + ":" + state.key + ":" + fmt.Sprint(time.Now().UnixNano())
	ch := r.cfg.Hub.Subscribe(subID)
	defer r.cfg.Hub.Unsubscribe(subID)

	render := newRenderer(r, st, state, msg)
	llm, wbCtx := profile.RequestPayload(st.conn.PlatformLabel(), msg.MessageID)
	retried, err := r.submitTurn(runCtx, st, sessionID, text, llm, wbCtx, attachments)
	if err != nil {
		_ = r.sendText(ctx, st, msg, "发送失败："+err.Error())
		return
	}
	// 重试过说明上一轮刚刚收尾：Hub 对同会话保序，它迟到的链级 turn_done 一定
	// 排在本轮事件之前，读到就丢弃，别误当成本轮的终态。
	ignoreStaleTurnDone := retried
	for {
		select {
		case <-runCtx.Done():
			if errors.Is(runCtx.Err(), context.DeadlineExceeded) {
				_ = st.api.Interrupt(context.Background(), sessionID)
				_ = r.sendText(ctx, st, msg, "本轮已超过机器人配置的超时时间，已请求停止。")
				render.flush(ctx)
				// 继续等旧轮真正收尾（turn_done）再放行下一条：否则下一条提交会
				// 撞上尚未释放的会话运行锁（session_busy），而且旧轮迟到的
				// turn_done 会被下一轮的订阅误当成自己的终态。
				r.waitTurnDone(ctx, ch, sessionID, render)
				return
			}
			render.flush(ctx)
			return
		case ev, ok := <-ch:
			if !ok {
				render.flush(ctx)
				return
			}
			if ev.SessionID != "" && ev.SessionID != sessionID {
				continue
			}
			if ignoreStaleTurnDone {
				// 重试前（订阅早已建立）上一轮可能还有尾部事件没读完：
				// 全部丢弃，直到它的链级 turn_done 为止（Hub 对同会话保序）。
				if ev.Type == "turn_done" {
					ignoreStaleTurnDone = false
				}
				continue
			}
			done := render.handle(ctx, ev)
			if done {
				return
			}
		}
	}
}

const (
	// submitBusyRetryWindow 是收到 session_busy 后等待上一轮收尾的总时长。
	// 正常情况下服务端在释放会话运行锁之后才广播 turn_done；这里兜住超时中断后
	// 立刻来新消息、跨实例交接等短暂重叠窗口。
	submitBusyRetryWindow = 10 * time.Second
	// submitBusyRetryFirst / submitBusyRetryMax 是退避的起点与上限。
	submitBusyRetryFirst = 150 * time.Millisecond
	submitBusyRetryMax   = time.Second
	// oldTurnDoneGrace 是超时中断后等待服务端回传 turn_done 的宽限时间。
	oldTurnDoneGrace = 15 * time.Second
	// codeSessionBusy 与 internal/api 的 CodeSessionBusy 对齐（这里不直接 import
	// internal/api：api 包依赖 im 包，反向 import 会成环）。
	codeSessionBusy = "session_busy"
)

// submitTurn 提交本轮；若服务端以 session_busy 拒绝（上一轮仍在收尾），在
// submitBusyRetryWindow 内指数退避重试。retried 表示发生过重试 —— 调用方据此
// 丢弃旧轮迟到的 turn_done。
func (r *Runtime) submitTurn(ctx context.Context, st *connState, sessionID, text string, llm, wbCtx map[string]any, attachments []map[string]any) (retried bool, err error) {
	deadline := time.Now().Add(submitBusyRetryWindow)
	backoff := submitBusyRetryFirst
	for {
		err = st.api.Submit(ctx, sessionID, text, llm, wbCtx, attachments)
		if err == nil {
			return retried, nil
		}
		var apiErr *APIError
		if !errors.As(err, &apiErr) || apiErr.Code != codeSessionBusy {
			return retried, err
		}
		retried = true
		if ctx.Err() != nil || !time.Now().Before(deadline) {
			return retried, err
		}
		timer := time.NewTimer(backoff)
		select {
		case <-ctx.Done():
			timer.Stop()
			return retried, err
		case <-timer.C:
		}
		if backoff < submitBusyRetryMax {
			backoff *= 2
			if backoff > submitBusyRetryMax {
				backoff = submitBusyRetryMax
			}
		}
	}
}

// waitTurnDone 在发出 Interrupt 后继续消费事件，直到旧轮的链级 turn_done 到达、
// 事件流关闭、连接取消或宽限期满。
func (r *Runtime) waitTurnDone(ctx context.Context, ch <-chan broadcast.Event, sessionID string, render *renderer) {
	timer := time.NewTimer(oldTurnDoneGrace)
	defer timer.Stop()
	for {
		select {
		case <-ctx.Done():
			return
		case <-timer.C:
			return
		case ev, ok := <-ch:
			if !ok {
				return
			}
			if ev.SessionID != "" && ev.SessionID != sessionID {
				continue
			}
			if render.handle(ctx, ev) {
				return
			}
		}
	}
}

func (r *Runtime) sendText(ctx context.Context, st *connState, msg InboundMessage, text string) error {
	if strings.TrimSpace(text) == "" {
		return nil
	}
	sctx, cancel := context.WithTimeout(ctx, r.cfg.SendTimeout)
	defer cancel()
	_, err := st.adapter.Send(sctx, OutboundMessage{
		ConnectionID:   st.conn.ID,
		Domain:         st.conn.Domain,
		ChatID:         msg.ChatID,
		ChatType:       msg.ChatType,
		Text:           text,
		ReplyToMsgID:   msg.MessageID,
		SessionWebhook: msg.SessionWebhook,
	})
	return err
}

func (r *Runtime) markSeen(connectionID, messageID string) bool {
	key := connectionID + ":" + messageID
	now := time.Now()
	r.mu.Lock()
	defer r.mu.Unlock()
	if t, ok := r.seen[key]; ok && now.Sub(t) < 24*time.Hour {
		return true
	}
	if len(r.seen) > 10000 {
		for k, t := range r.seen {
			if now.Sub(t) > 24*time.Hour {
				delete(r.seen, k)
			}
		}
	}
	r.seen[key] = now
	return false
}

func (r *Runtime) statusText(state *chatState) string {
	state.mu.Lock()
	defer state.mu.Unlock()
	status := "空闲"
	if state.running {
		status = "运行中"
	}
	session := state.sessionID
	if len(session) > 8 {
		session = session[:8]
	}
	return fmt.Sprintf("会话：%s\n模型：%s\n状态：%s", firstNonEmpty(session, "未创建"), firstNonEmpty(state.model, "默认"), status)
}

func (r *Runtime) Status(ctx context.Context, tenantID int16, userID string) ([]Connection, error) {
	conns, err := r.cfg.Store.ListConnections(ctx, tenantID, userID)
	if err != nil {
		return nil, err
	}
	r.mu.Lock()
	defer r.mu.Unlock()
	for i := range conns {
		if st := r.conns[conns[i].ID]; st != nil {
			conns[i].Status = st.status
			conns[i].LastError = st.err
		}
	}
	return conns, nil
}

func (r *Runtime) Reload(ctx context.Context, conn Connection) {
	r.StopConnection(conn.ID)
	if conn.Enabled {
		if r.base != nil {
			ctx = r.base
		}
		r.StartConnection(ctx, conn)
	}
}

func (c Connection) PlatformLabel() string {
	switch c.Provider {
	case "feishu":
		if strings.EqualFold(c.Domain, "lark") {
			return "lark"
		}
		return "feishu"
	default:
		return firstNonEmpty(c.Provider, "im")
	}
}

func chatKey(connectionID, chatID, threadID string) string {
	return connectionID + "\x00" + chatID + "\x00" + threadID
}

func sessionTitle(c Connection, msg InboundMessage) string {
	name := firstNonEmpty(msg.UserName, msg.UserID, msg.ChatID)
	if len(name) > 40 {
		name = name[:40]
	}
	return "[" + c.PlatformLabel() + "] " + name
}

func contains(values []string, target string) bool {
	for _, v := range values {
		if v == target {
			return true
		}
	}
	return false
}

func helpText() string {
	return strings.Join([]string{
		"/help 查看命令",
		"/status 查看当前会话与运行状态",
		"/new 新建会话",
		"/stop 停止当前任务",
		"/steer <文本> 给当前任务补充指令",
		"/approve <id> 批准操作",
		"/deny <id> 拒绝操作",
		"/answer <id> <回答> 回答提问",
	}, "\n")
}

// ClearOwner 只清绑定关系，不重建 adapter；下一条消息会重新进入绑定流程。
func (r *Runtime) ClearOwner(connID string) {
	r.mu.Lock()
	if st := r.conns[connID]; st != nil {
		st.conn.OwnerRemoteID = ""
		st.conn.OwnerDisplayName = ""
	}
	r.mu.Unlock()
}

// SendTest 向该连接最近活跃的会话发送一条测试消息。
func (r *Runtime) SendTest(ctx context.Context, connID, text string) error {
	r.mu.Lock()
	st := r.conns[connID]
	r.mu.Unlock()
	if st == nil {
		return fmt.Errorf("连接未启动")
	}
	// 支持主动发送的适配器（钉钉 Webhook 通知机器人）不需要 owner 与历史会话：
	// 它的目标地址就在连接凭据里。优先走这条路径，既让「仅通知」连接能测试，
	// 也避免对 Stream 适配器额外放宽 owner 约束。
	if ts, ok := st.adapter.(TestSender); ok {
		sctx, cancel := context.WithTimeout(ctx, r.cfg.SendTimeout)
		defer cancel()
		_, err := ts.TestSend(sctx, text)
		return err
	}
	if st.conn.OwnerRemoteID == "" {
		return fmt.Errorf("尚未绑定 owner")
	}
	chats, err := r.cfg.Store.ListChats(ctx, st.conn.TenantID, st.conn.UserID, connID)
	if err != nil {
		return err
	}
	if len(chats) == 0 {
		return fmt.Errorf("还没有可发送的会话，请先在 IM 里给机器人发一条消息")
	}
	chat := chats[0]
	sctx, cancel := context.WithTimeout(ctx, r.cfg.SendTimeout)
	defer cancel()
	_, err = st.adapter.Send(sctx, OutboundMessage{
		ConnectionID: connID, Domain: st.conn.Domain,
		ChatID: chat.RemoteChatID, ChatType: chat.ChatType,
		Text: text,
	})
	return err
}
