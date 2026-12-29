package weixin

import (
	"context"
	"encoding/json"
	"fmt"
	"io"
	"log/slog"
	"net/http"
	"net/http/httptest"
	"path/filepath"
	"strings"
	"testing"
	"time"

	bot "github.com/Athenavi/chiron/internal/im"
	"github.com/Athenavi/chiron/internal/im/config"
)

func TestStartReturnsMissingToken(t *testing.T) {
	isolateWeixinUserConfig(t)
	t.Setenv("WEIXIN_TEST_TOKEN", "")
	a := New(config.WeixinBotConfig{
		TokenEnv:  "WEIXIN_TEST_TOKEN",
		AccountID: "missing-account",
	}, slog.New(slog.NewTextHandler(io.Discard, nil)))

	err := a.Start(context.Background())
	if err == nil || !strings.Contains(err.Error(), "token") {
		t.Fatalf("Start error = %v, want missing token", err)
	}
}

func TestSendTextPostsIlinkMessage(t *testing.T) {
	t.Setenv("WEIXIN_TEST_TOKEN", "token-1")
	var gotAuth string
	var gotPayload map[string]any
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.URL.Path != sendMessagePath {
			http.NotFound(w, r)
			return
		}
		gotAuth = r.Header.Get("Authorization")
		if err := json.NewDecoder(r.Body).Decode(&gotPayload); err != nil {
			t.Fatalf("decode request: %v", err)
		}
		_ = json.NewEncoder(w).Encode(map[string]any{
			"ret":        0,
			"errcode":    0,
			"message_id": "wx-msg-1",
		})
	}))
	defer server.Close()

	result, err := SendText(context.Background(), config.WeixinBotConfig{
		TokenEnv: "WEIXIN_TEST_TOKEN",
		APIBase:  server.URL,
	}, "chat-1", "hello weixin")
	if err != nil {
		t.Fatalf("SendText: %v", err)
	}
	if result.MessageID != "wx-msg-1" {
		t.Fatalf("message id = %q, want wx-msg-1", result.MessageID)
	}
	if gotAuth != "Bearer token-1" {
		t.Fatalf("Authorization = %q, want Bearer token-1", gotAuth)
	}
	msg, ok := gotPayload["msg"].(map[string]any)
	if !ok {
		t.Fatalf("payload msg = %#v, want object", gotPayload["msg"])
	}
	if msg["to_user_id"] != "chat-1" || msg["message_type"] != float64(weixinMsgTypeBot) || msg["message_state"] != float64(weixinMsgStateDone) {
		t.Fatalf("msg metadata = %#v", msg)
	}
	items, ok := msg["item_list"].([]any)
	if !ok || len(items) != 1 {
		t.Fatalf("item_list = %#v, want one text item", msg["item_list"])
	}
	item, ok := items[0].(map[string]any)
	if !ok || item["type"] != float64(weixinItemText) {
		t.Fatalf("item = %#v, want text item", items[0])
	}
	textItem, ok := item["text_item"].(map[string]any)
	if !ok || textItem["text"] != "hello weixin" {
		t.Fatalf("text item = %#v, want hello weixin", item["text_item"])
	}
}

func isolateWeixinUserConfig(t *testing.T) {
	t.Helper()
	home := t.TempDir()
	t.Setenv("HOME", home)
	t.Setenv("USERPROFILE", home)
	t.Setenv("XDG_CONFIG_HOME", filepath.Join(home, ".config"))
	t.Setenv("AppData", filepath.Join(home, "AppData"))
	SetDataRoot(filepath.Join(home, "weixin-data"))
}

func TestLogPollHealthThrottlesEmptyPolls(t *testing.T) {
	a := &adapter{logger: slog.Default().With("platform", "weixin")}
	a.logPollHealth(ilinkResponse{})
	first := a.lastPollLog
	if first.IsZero() {
		t.Fatal("first empty poll should update heartbeat timestamp")
	}
	a.logPollHealth(ilinkResponse{})
	if !a.lastPollLog.Equal(first) {
		t.Fatalf("second empty poll updated heartbeat timestamp: got %v want %v", a.lastPollLog, first)
	}
	stale := time.Now().Add(-6 * time.Minute)
	a.lastPollLog = stale
	a.logPollHealth(ilinkResponse{})
	if !a.lastPollLog.After(stale) {
		t.Fatalf("stale empty poll did not refresh heartbeat timestamp: got %v after %v", a.lastPollLog, stale)
	}
}

func TestLogPollHealthLogsNonEmptyPolls(t *testing.T) {
	a := &adapter{logger: slog.Default().With("platform", "weixin")}
	a.logPollHealth(ilinkResponse{Msgs: []ilinkMessage{{MessageID: "msg-1"}}})
	if a.lastPollLog.IsZero() {
		t.Fatal("non-empty poll should update heartbeat timestamp")
	}
}

func TestGetUpdatesAcceptsNumericIlinkMessageID(t *testing.T) {
	t.Setenv("WEIXIN_TEST_TOKEN", "token-1")
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.URL.Path != getUpdatesPath {
			http.NotFound(w, r)
			return
		}
		_ = json.NewEncoder(w).Encode(map[string]any{
			"ret":     0,
			"errcode": 0,
			"msgs": []map[string]any{
				{
					"message_id":   123456789,
					"from_user_id": "wx-user-1",
					"to_user_id":   "bot-account",
					"msg_type":     1,
					"item_list": []map[string]any{
						{"type": weixinItemText, "text_item": map[string]string{"text": "hello"}},
					},
				},
			},
		})
	}))
	defer server.Close()

	a := &adapter{
		cfg: config.WeixinBotConfig{
			TokenEnv:  "WEIXIN_TEST_TOKEN",
			APIBase:   server.URL,
			AccountID: "bot-account",
		},
		logger:        slog.Default().With("platform", "weixin"),
		msgCh:         make(chan bot.InboundMessage, 1),
		contextTokens: make(map[string]string),
	}
	updates, err := a.getUpdates(context.Background())
	if err != nil {
		t.Fatalf("getUpdates: %v", err)
	}
	if len(updates) != 0 {
		t.Fatalf("updates = %d, want 0", len(updates))
	}
	select {
	case msg := <-a.msgCh:
		if msg.MessageID != "123456789" || msg.UserID != "wx-user-1" || msg.Text != "hello" {
			t.Fatalf("message = %+v, want numeric id converted and text preserved", msg)
		}
	case <-context.Background().Done():
		t.Fatal("unreachable")
	default:
		t.Fatal("expected queued inbound message")
	}
}

func TestSaveAccountRejectsTraversalID(t *testing.T) {
	isolateWeixinUserConfig(t)
	for _, id := range []string{"../../evil", `..\evil`, "a/b", ".."} {
		if err := saveAccount(id, savedAccount{Token: "t"}); err == nil {
			t.Fatalf("saveAccount(%q) accepted a non-local id", id)
		}
		if path := savedAccountPath(id); path != "" {
			t.Fatalf("savedAccountPath(%q) = %q, want empty", id, path)
		}
	}
	if err := saveAccount("bot-123", savedAccount{Token: "t"}); err != nil {
		t.Fatalf("saveAccount(valid id): %v", err)
	}
}

func TestGroupUpdateWithoutMentionIgnored(t *testing.T) {
	a := &adapter{
		cfg:           config.WeixinBotConfig{RequireMention: true},
		logger:        slog.New(slog.NewTextHandler(io.Discard, nil)),
		msgCh:         make(chan bot.InboundMessage, 1),
		contextTokens: make(map[string]string),
	}
	var upd ilinkUpdate
	upd.UpdateType = "message"
	upd.Message.ChatType = "group"
	upd.Message.ChatID = "room-1"
	upd.Message.Text = "普通群消息"
	upd.Message.MessageID = "msg-1"
	a.handleUpdate(upd)
	select {
	case msg := <-a.msgCh:
		t.Fatalf("group update without @bot should be ignored, got %+v", msg)
	default:
	}
}

func TestGroupUpdateWithMentionQueuedAndStripped(t *testing.T) {
	a := &adapter{
		cfg:           config.WeixinBotConfig{RequireMention: true},
		logger:        slog.New(slog.NewTextHandler(io.Discard, nil)),
		msgCh:         make(chan bot.InboundMessage, 1),
		contextTokens: make(map[string]string),
	}
	var upd ilinkUpdate
	upd.UpdateType = "message"
	upd.Message.ChatType = "group"
	upd.Message.ChatID = "room-1"
	upd.Message.Text = "@bot 你好"
	upd.Message.MessageID = "msg-2"
	a.handleUpdate(upd)
	msg := <-a.msgCh
	if msg.ChatType != bot.ChatGroup || msg.Text != "你好" {
		t.Fatalf("message = %+v, want group message with mention stripped", msg)
	}
}

func TestIlinkGroupImageEntersMediaChannel(t *testing.T) {
	fetchCalls := 0
	a := &adapter{
		cfg:           config.WeixinBotConfig{RequireMention: true},
		logger:        slog.New(slog.NewTextHandler(io.Discard, nil)),
		msgCh:         make(chan bot.InboundMessage, 1),
		contextTokens: make(map[string]string),
		fetchMedia: func(_ context.Context, rawURL string) ([]byte, string, error) {
			fetchCalls++
			return []byte("png-bytes"), "image/png", nil
		},
	}
	a.handleIlinkMessage(ilinkMessage{
		MessageID:  "msg-img",
		FromUserID: "wx-user-1",
		RoomID:     "room-1",
		Mentioned:  true,
		ItemList: []ilinkItem{{
			Type:      weixinItemImage,
			ImageItem: &ilinkMediaItem{URL: "https://example.com/pic.png", FileName: "pic.png"},
		}},
	})
	msg := <-a.msgCh
	if msg.ChatType != bot.ChatGroup {
		t.Fatalf("chat type = %q, want group", msg.ChatType)
	}
	if len(msg.Media) != 1 {
		t.Fatalf("media items = %d, want 1", len(msg.Media))
	}
	if fetchCalls != 0 {
		t.Fatalf("media fetched %d times before admission, want 0", fetchCalls)
	}
	data, _, err := msg.Media[0].Load(context.Background())
	if err != nil || string(data) != "png-bytes" {
		t.Fatalf("deferred load = %q, %v", data, err)
	}
	if fetchCalls != 1 {
		t.Fatalf("media fetched %d times after load, want 1", fetchCalls)
	}
}

func TestIlinkFileDownloadFailureKeepsReadablePlaceholder(t *testing.T) {
	a := &adapter{
		cfg:           config.WeixinBotConfig{RequireMention: true},
		logger:        slog.New(slog.NewTextHandler(io.Discard, nil)),
		msgCh:         make(chan bot.InboundMessage, 1),
		contextTokens: make(map[string]string),
		fetchMedia: func(context.Context, string) ([]byte, string, error) {
			return nil, "", fmt.Errorf("boom")
		},
	}
	a.handleIlinkMessage(ilinkMessage{
		MessageID:  "msg-file",
		FromUserID: "wx-user-1",
		RoomID:     "room-1",
		Mentioned:  true,
		ItemList: []ilinkItem{{
			Type:     weixinItemFile,
			FileItem: &ilinkMediaItem{URL: "https://example.com/report.pdf", FileName: "report.pdf"},
		}},
	})
	msg := <-a.msgCh
	if len(msg.Media) != 1 {
		t.Fatalf("media items = %d, want 1", len(msg.Media))
	}
	if _, _, err := msg.Media[0].Load(context.Background()); err == nil {
		t.Fatal("deferred load should report the injected failure")
	}
	if !strings.Contains(msg.Media[0].FailureText, "report.pdf") {
		t.Fatalf("failure text = %q, want it to name the file", msg.Media[0].FailureText)
	}
}

func TestHandleUpdateSavesContextTokenForSend(t *testing.T) {
	isolateWeixinUserConfig(t)
	t.Cleanup(func() { SetDataRoot("") })
	a := &adapter{
		cfg:           config.WeixinBotConfig{AccountID: "acct-ctx"},
		logger:        slog.New(slog.NewTextHandler(io.Discard, nil)),
		msgCh:         make(chan bot.InboundMessage, 1),
		contextTokens: make(map[string]string),
	}
	var upd ilinkUpdate
	upd.UpdateType = "message"
	upd.Message.MessageID = "msg-ctx-1"
	upd.Message.ChatID = "chat-1"
	upd.Message.From.UserID = "wx-user-1"
	upd.Message.Text = "hello"
	upd.Message.ContextToken = "ctx-update-1"
	a.handleUpdate(upd)
	if got := a.contextToken("chat-1"); got != "ctx-update-1" {
		t.Fatalf("context token = %q, want ctx-update-1", got)
	}
	// 持久化：新 adapter 通过 loadContextTokens 应能读回。
	b := &adapter{
		cfg:           config.WeixinBotConfig{AccountID: "acct-ctx"},
		logger:        slog.New(slog.NewTextHandler(io.Discard, nil)),
		contextTokens: make(map[string]string),
	}
	b.loadContextTokens()
	if got := b.contextToken("chat-1"); got != "ctx-update-1" {
		t.Fatalf("persisted context token = %q, want ctx-update-1", got)
	}
}

func TestSendTextPostsPersistedContextToken(t *testing.T) {
	t.Setenv("WEIXIN_TEST_TOKEN", "token-1")
	isolateWeixinUserConfig(t)
	t.Cleanup(func() { SetDataRoot("") })
	store := &adapter{
		cfg:           config.WeixinBotConfig{AccountID: "acct-ctx"},
		logger:        slog.New(slog.NewTextHandler(io.Discard, nil)),
		contextTokens: make(map[string]string),
	}
	store.setContextToken("chat-ctx", "ctx-persisted")

	var gotPayload map[string]any
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.URL.Path != sendMessagePath {
			http.NotFound(w, r)
			return
		}
		_ = json.NewDecoder(r.Body).Decode(&gotPayload)
		_ = json.NewEncoder(w).Encode(map[string]any{"ret": 0, "errcode": 0, "message_id": "wx-msg-ctx"})
	}))
	defer server.Close()

	if _, err := SendText(context.Background(), config.WeixinBotConfig{
		TokenEnv:  "WEIXIN_TEST_TOKEN",
		APIBase:   server.URL,
		AccountID: "acct-ctx",
	}, "chat-ctx", "hello"); err != nil {
		t.Fatalf("SendText: %v", err)
	}
	msg, ok := gotPayload["msg"].(map[string]any)
	if !ok {
		t.Fatalf("payload msg = %#v, want object", gotPayload["msg"])
	}
	if msg["context_token"] != "ctx-persisted" {
		t.Fatalf("msg context_token = %v, want ctx-persisted", msg["context_token"])
	}
}

func TestSendMessagePrepareFailedMentionsContextToken(t *testing.T) {
	t.Setenv("WEIXIN_TEST_TOKEN", "token-1")
	isolateWeixinUserConfig(t)
	t.Cleanup(func() { SetDataRoot("") })
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		_ = json.NewEncoder(w).Encode(map[string]any{"ret": -2, "errcode": 0, "errmsg": "prepare failed"})
	}))
	defer server.Close()

	_, err := SendText(context.Background(), config.WeixinBotConfig{
		TokenEnv:  "WEIXIN_TEST_TOKEN",
		APIBase:   server.URL,
		AccountID: "acct-missing",
	}, "chat-missing", "hello")
	if err == nil || !strings.Contains(err.Error(), "context_token") {
		t.Fatalf("err = %v, want context_token hint", err)
	}
}
