package im

import (
	"context"
	"encoding/json"
	"fmt"
	"log/slog"
	"strings"
	"sync"
	"testing"
	"time"

	"github.com/Athenavi/chiron/internal/broadcast"
)

type fakeSQL struct {
	mu    sync.Mutex
	conns []Connection
	chats map[string]Chat
}

func (f *fakeSQL) FetchOne(_ context.Context, sql string, args ...interface{}) (map[string]interface{}, error) {
	f.mu.Lock()
	defer f.mu.Unlock()
	if strings.Contains(sql, "FROM agents") {
		return map[string]interface{}{
			"id": "a1", "name": "Bot", "description": "", "system_prompt": "",
			"tools": "[]", "llm_config": "{}", "max_turns": 40, "timeout_seconds": 120,
			"enabled": true, "kb_id": "", "skills": "[]", "plugins": "[]",
		}, nil
	}
	if strings.Contains(sql, "FROM im_bot_chats") && len(args) >= 3 {
		key := args[0].(string) + "\x00" + args[1].(string) + "\x00" + args[2].(string)
		if c, ok := f.chats[key]; ok {
			return chatRow(c), nil
		}
	}
	return nil, nil
}

func (f *fakeSQL) FetchAll(_ context.Context, sql string, _ ...interface{}) ([]map[string]interface{}, error) {
	f.mu.Lock()
	defer f.mu.Unlock()
	if strings.Contains(sql, "im_bot_connections") {
		out := make([]map[string]interface{}, 0, len(f.conns))
		for _, c := range f.conns {
			out = append(out, connectionRow(c))
		}
		return out, nil
	}
	return nil, nil
}

func (f *fakeSQL) Execute(_ context.Context, sql string, args ...interface{}) (int64, error) {
	f.mu.Lock()
	defer f.mu.Unlock()
	if strings.Contains(sql, "owner_remote_id") && len(args) >= 3 {
		id := args[0].(string)
		for i := range f.conns {
			if f.conns[i].ID == id {
				f.conns[i].OwnerRemoteID = args[1].(string)
				f.conns[i].OwnerDisplayName = args[2].(string)
			}
		}
	}
	if strings.Contains(sql, "INSERT INTO im_bot_chats") && len(args) >= 10 {
		c := Chat{
			ConnectionID: args[0].(string), TenantID: args[1].(int16),
			UserID: args[2].(string), RemoteChatID: args[3].(string), ThreadID: args[4].(string),
			ChatType: ChatType(args[5].(string)), RemoteUserID: args[6].(string),
			SessionID: args[7].(string), ProjectID: args[8].(string), Model: args[9].(string),
		}
		f.chats[c.ConnectionID+"\x00"+c.RemoteChatID+"\x00"+c.ThreadID] = c
	}
	return 1, nil
}

func connectionRow(c Connection) map[string]interface{} {
	cfg, _ := json.Marshal(c.Config)
	return map[string]interface{}{
		"id": c.ID, "tenant_id": c.TenantID, "user_id": c.UserID, "provider": c.Provider,
		"domain": c.Domain, "label": c.Label, "enabled": c.Enabled, "status": c.Status,
		"secret_cipher": c.SecretCipher, "config": string(cfg),
		"owner_remote_id": c.OwnerRemoteID, "owner_display_name": c.OwnerDisplayName,
	}
}

func chatRow(c Chat) map[string]interface{} {
	return map[string]interface{}{
		"connection_id": c.ConnectionID, "tenant_id": c.TenantID, "user_id": c.UserID,
		"remote_chat_id": c.RemoteChatID, "remote_thread_id": c.ThreadID,
		"chat_type": string(c.ChatType), "remote_user_id": c.RemoteUserID,
		"session_id": c.SessionID, "project_id": c.ProjectID, "model": c.Model,
	}
}

type fakeAdapter struct {
	ch   chan InboundMessage
	sent []OutboundMessage
	mu   sync.Mutex
}

func newFakeAdapter() *fakeAdapter { return &fakeAdapter{ch: make(chan InboundMessage, 16)} }

func (f *fakeAdapter) Platform() Platform          { return PlatformFeishu }
func (f *fakeAdapter) Start(context.Context) error { return nil }
func (f *fakeAdapter) Stop() error                 { return nil }
func (f *fakeAdapter) Send(_ context.Context, m OutboundMessage) (SendResult, error) {
	f.mu.Lock()
	f.sent = append(f.sent, m)
	f.mu.Unlock()
	return SendResult{MessageID: "out"}, nil
}
func (f *fakeAdapter) SendTyping(context.Context, string) error { return nil }
func (f *fakeAdapter) Messages() <-chan InboundMessage          { return f.ch }
func (f *fakeAdapter) Name() string                             { return "fake" }
func (f *fakeAdapter) texts() []string {
	f.mu.Lock()
	defer f.mu.Unlock()
	out := make([]string, 0, len(f.sent))
	for _, m := range f.sent {
		out = append(out, m.Text)
	}
	return out
}

type fakeAPI struct {
	hub         *broadcast.Hub
	submitted   []string
	attachments [][]map[string]any
	approvals   []string
	sessions    int
	busySubmits int
	submitEvent func(*fakeAPI)
}

func (f *fakeAPI) CreateSession(context.Context, string) (string, error) {
	f.sessions++
	return "s1", nil
}
func (f *fakeAPI) BindProject(context.Context, string, string) error { return nil }
func (f *fakeAPI) Submit(_ context.Context, sessionID, text string, _ map[string]any, _ map[string]any, attachments []map[string]any) error {
	f.submitted = append(f.submitted, text)
	f.attachments = append(f.attachments, attachments)
	if f.busySubmits > 0 {
		f.busySubmits--
		// 模拟上一轮的尾部事件迟到（订阅在首次 Submit 之前就已建立）：
		// 先是旧文本，再是链级 turn_done。重试成功的那一轮必须把这些旧轮残留
		// 全部丢掉，而不是当成自己本轮的内容/终态。
		f.hub.Publish(broadcast.Event{Type: "text", SessionID: sessionID, Data: map[string]string{"content": "stale-turn-output"}})
		f.hub.Publish(broadcast.Event{Type: "turn_done", SessionID: sessionID, Data: map[string]string{"session_id": sessionID}})
		return &APIError{Status: 400, Code: "session_busy", Message: "this session already has a turn in progress"}
	}
	if f.submitEvent != nil {
		f.submitEvent(f)
	} else {
		f.hub.Publish(broadcast.Event{Type: "text", SessionID: sessionID, Data: map[string]string{"content": "hello"}})
		f.hub.Publish(broadcast.Event{Type: "turn_done", SessionID: sessionID, Data: map[string]string{}})
	}
	return nil
}
func (f *fakeAPI) Approval(_ context.Context, _, toolCallID string, approved bool, _ string) error {
	answer := "no"
	if approved {
		answer = "yes"
	}
	f.approvals = append(f.approvals, toolCallID+"="+answer)
	return nil
}
func (f *fakeAPI) Answer(context.Context, string, string, string) error { return nil }
func (f *fakeAPI) Interrupt(context.Context, string) error              { return nil }
func (f *fakeAPI) Steer(context.Context, string, string) error          { return nil }

func newTestRuntime(t *testing.T, conn Connection, adapter *fakeAdapter, api *fakeAPI) *Runtime {
	t.Helper()
	sql := &fakeSQL{conns: []Connection{conn}, chats: map[string]Chat{}}
	store := NewStore(sql, nil)
	hub := broadcast.NewHub(nil)
	t.Cleanup(hub.Close)
	rt := NewRuntime(RuntimeConfig{
		Store: store, Hub: hub,
		Adapter: func(Connection, Secret, *slog.Logger) (Adapter, error) { return adapter, nil },
		API:     func(Connection) (API, error) { return api, nil },
	})
	api.hub = hub
	rt.StartConnection(context.Background(), conn)
	t.Cleanup(rt.StopAll)
	return rt
}

func waitText(t *testing.T, adapter *fakeAdapter, needle string) {
	t.Helper()
	deadline := time.Now().Add(2 * time.Second)
	for time.Now().Before(deadline) {
		for _, text := range adapter.texts() {
			if strings.Contains(text, needle) {
				return
			}
		}
		time.Sleep(10 * time.Millisecond)
	}
	t.Fatalf("did not see %q in %v", needle, adapter.texts())
}

func TestBindThenTurn(t *testing.T) {
	conn := Connection{ID: "c1", TenantID: 1, UserID: "u1", Provider: "feishu", Domain: "feishu", Enabled: true}
	adapter := newFakeAdapter()
	api := &fakeAPI{}
	rt := newTestRuntime(t, conn, adapter, api)

	code, _ := rt.IssueBindCode("c1", "u1")
	adapter.ch <- InboundMessage{
		Platform: PlatformFeishu, ChatType: ChatDM, ChatID: "chat1", UserID: "remote1",
		UserName: "Owner", Text: "/bind " + code, MessageID: "m-bind",
	}
	waitText(t, adapter, "绑定成功")

	adapter.ch <- InboundMessage{
		Platform: PlatformFeishu, ChatType: ChatDM, ChatID: "chat1", UserID: "remote1",
		UserName: "Owner", Text: "你好", MessageID: "m1",
	}
	waitText(t, adapter, "hello")
	if len(api.submitted) != 1 || api.submitted[0] != "你好" {
		t.Fatalf("submitted = %v", api.submitted)
	}
}

func TestUnboundUserRejected(t *testing.T) {
	conn := Connection{ID: "c1", TenantID: 1, UserID: "u1", Provider: "feishu", Domain: "feishu", Enabled: true}
	adapter := newFakeAdapter()
	rt := newTestRuntime(t, conn, adapter, &fakeAPI{})
	_ = rt
	adapter.ch <- InboundMessage{
		Platform: PlatformFeishu, ChatType: ChatDM, ChatID: "chat1", UserID: "stranger",
		Text: "hello", MessageID: "m1",
	}
	waitText(t, adapter, "尚未绑定")
}

func TestApprovalShortIDRoundTrip(t *testing.T) {
	conn := Connection{ID: "c1", TenantID: 1, UserID: "u1", Provider: "feishu", Domain: "feishu", Enabled: true, OwnerRemoteID: "remote1"}
	adapter := newFakeAdapter()
	api := &fakeAPI{}
	api.submitEvent = func(f *fakeAPI) {
		f.hub.Publish(broadcast.Event{Type: "approval", SessionID: "s1", Data: map[string]any{
			"id": "call_123", "name": "shell_exec",
		}})
		f.hub.Publish(broadcast.Event{Type: "turn_done", SessionID: "s1", Data: map[string]string{}})
	}
	rt := newTestRuntime(t, conn, adapter, api)
	_ = rt
	adapter.ch <- InboundMessage{
		Platform: PlatformFeishu, ChatType: ChatDM, ChatID: "chat1", UserID: "remote1",
		Text: "run", MessageID: "m1",
	}
	waitText(t, adapter, "需要批准")
	texts := adapter.texts()
	short := ""
	for _, line := range strings.Split(strings.Join(texts, "\n"), "\n") {
		fields := strings.Fields(line)
		for i, field := range fields {
			if field == "/approve" && i+1 < len(fields) {
				short = fields[i+1]
				break
			}
		}
		if short != "" {
			break
		}
	}
	if short == "" {
		t.Fatalf("no approve id in %v", texts)
	}
	adapter.ch <- InboundMessage{
		Platform: PlatformFeishu, ChatType: ChatDM, ChatID: "chat1", UserID: "remote1",
		OperatorID: "remote1", Text: "/approve " + short, MessageID: "m2",
	}
	deadline := time.Now().Add(2 * time.Second)
	for time.Now().Before(deadline) {
		if len(api.approvals) == 1 {
			if api.approvals[0] != "call_123=yes" {
				t.Fatalf("approval = %v", api.approvals)
			}
			return
		}
		time.Sleep(10 * time.Millisecond)
	}
	t.Fatalf("approval not submitted: %v", api.approvals)
}

func TestCompletionJSONIsNotSentToIM(t *testing.T) {
	conn := Connection{ID: "c1", TenantID: 1, UserID: "u1", Provider: "feishu", Domain: "feishu", Enabled: true, OwnerRemoteID: "remote1"}
	adapter := newFakeAdapter()
	api := &fakeAPI{}
	api.submitEvent = func(f *fakeAPI) {
		f.hub.Publish(broadcast.Event{Type: "completion", SessionID: "s1", Data: map[string]string{
			"content": `{"outcome":"completed","findings":[{"obligation":{"id":"no-error"}}]}`,
		}})
		f.hub.Publish(broadcast.Event{Type: "turn_done", SessionID: "s1", Data: map[string]string{}})
	}
	rt := newTestRuntime(t, conn, adapter, api)
	_ = rt
	adapter.ch <- InboundMessage{
		Platform: PlatformFeishu, ChatType: ChatDM, ChatID: "chat1", UserID: "remote1",
		Text: "run", MessageID: "m1",
	}
	deadline := time.Now().Add(2 * time.Second)
	for time.Now().Before(deadline) {
		if len(adapter.texts()) > 0 {
			for _, text := range adapter.texts() {
				if strings.Contains(text, "outcome") || strings.Contains(text, "obligation") {
					t.Fatalf("internal completion leaked: %q", text)
				}
			}
			return
		}
		time.Sleep(10 * time.Millisecond)
	}
}

func TestConnectionFromRowAcceptsJSONBMap(t *testing.T) {
	c := connectionFromRow(map[string]interface{}{
		"id": "c1", "tenant_id": int16(1), "user_id": "u1",
		"provider": "qq", "domain": "qq", "label": "Q",
		"enabled": true, "status": "connected",
		"config": map[string]interface{}{"app_id": "1906569137", "mode": "websocket"},
	})
	if c.Config.AppID != "1906569137" {
		t.Fatalf("app_id = %q, want 1906569137 (config=%+v)", c.Config.AppID, c.Config)
	}
}

func TestInboundMediaIsSubmittedAsAttachment(t *testing.T) {
	conn := Connection{ID: "c1", TenantID: 1, UserID: "u1", Provider: "feishu", Domain: "feishu", Enabled: true, OwnerRemoteID: "remote1"}
	adapter := newFakeAdapter()
	api := &fakeAPI{}
	rt := newTestRuntime(t, conn, adapter, api)
	_ = rt
	adapter.ch <- InboundMessage{
		Platform: PlatformFeishu, ChatType: ChatDM, ChatID: "chat1", UserID: "remote1",
		MessageID: "m-media",
		Media: []InboundMedia{{
			Name: "pic.png", MIME: "image/png",
			Data: []byte{0x89, 'P', 'N', 'G', '\r', '\n', 0x1a, '\n'},
		}},
	}
	deadline := time.Now().Add(2 * time.Second)
	for time.Now().Before(deadline) {
		if len(api.submitted) > 0 {
			if api.submitted[0] != "" {
				t.Fatalf("submitted text = %q, want empty for media-only message", api.submitted[0])
			}
			if len(api.attachments) != 1 || len(api.attachments[0]) != 1 {
				t.Fatalf("attachments = %#v, want one attachment", api.attachments)
			}
			att := api.attachments[0][0]
			if att["name"] != "pic.png" || att["mime_type"] != "image/png" || att["is_image"] != true {
				t.Fatalf("attachment = %#v", att)
			}
			if url, _ := att["url"].(string); !strings.HasPrefix(url, "data:image/png;base64,") {
				t.Fatalf("attachment url = %q, want image data url", url)
			}
			return
		}
		time.Sleep(10 * time.Millisecond)
	}
	t.Fatal("media-only message was not submitted")
}

func TestInboundMediaFailureRepliesAndDoesNotSubmit(t *testing.T) {
	conn := Connection{ID: "c1", TenantID: 1, UserID: "u1", Provider: "feishu", Domain: "feishu", Enabled: true, OwnerRemoteID: "remote1"}
	adapter := newFakeAdapter()
	api := &fakeAPI{}
	rt := newTestRuntime(t, conn, adapter, api)
	_ = rt
	adapter.ch <- InboundMessage{
		Platform: PlatformFeishu, ChatType: ChatDM, ChatID: "chat1", UserID: "remote1",
		MessageID: "m-media-fail",
		Media: []InboundMedia{{
			Name: "report.pdf", FailureText: "[文件下载失败: report.pdf]",
			Load: func(context.Context) ([]byte, string, error) {
				return nil, "", fmt.Errorf("boom")
			},
		}},
	}
	waitText(t, adapter, "文件下载失败: report.pdf")
	time.Sleep(100 * time.Millisecond)
	if len(api.submitted) != 0 {
		t.Fatalf("media-only failure should not submit an empty turn, got %v", api.submitted)
	}
}

// TestSubmitRetriesSessionBusy 固定住"上一轮刚收尾时的 session_busy 不应直接
// 报给用户"：机器人上一轮结束（或超时中断）与本地状态清空之间，服务端会话运行锁
// 可能还持有片刻。重试后本轮应正常拿到回复，且旧轮迟到的 turn_done 不能提前结束
// 本轮（否则用户只看到"发送失败"或收不到新回合的输出）。
func TestSubmitRetriesSessionBusy(t *testing.T) {
	conn := Connection{ID: "c1", TenantID: 1, UserID: "u1", Provider: "feishu", Domain: "feishu", Enabled: true, OwnerRemoteID: "remote1"}
	adapter := newFakeAdapter()
	api := &fakeAPI{busySubmits: 1}
	_ = newTestRuntime(t, conn, adapter, api)
	adapter.ch <- InboundMessage{
		Platform: PlatformFeishu, ChatType: ChatDM, ChatID: "chat1", UserID: "remote1",
		Text: "你好", MessageID: "m-busy",
	}
	waitText(t, adapter, "hello")
	for _, text := range adapter.texts() {
		if strings.Contains(text, "发送失败") || strings.Contains(text, "session_busy") {
			t.Fatalf("transient session_busy leaked to user: %q", text)
		}
		if strings.Contains(text, "stale-turn-output") {
			t.Fatalf("stale previous-turn output leaked into the retried turn: %q", text)
		}
	}
	if len(api.submitted) != 2 || api.submitted[1] != "你好" {
		t.Fatalf("submitted = %v, want one busy attempt plus one accepted submit", api.submitted)
	}
}
