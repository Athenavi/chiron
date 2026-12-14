package dingtalk

import (
	"context"
	"crypto/hmac"
	"crypto/sha256"
	"encoding/base64"
	"encoding/json"
	"io"
	"log/slog"
	"net/http"
	"net/http/httptest"
	"net/url"
	"strings"
	"testing"

	bot "github.com/JulyZ0/chiron-desktop/internal/im"
	"github.com/JulyZ0/chiron-desktop/internal/im/config"
)

// newWebhookTestAdapter 构造只允许 httptest 主机的 webhook 适配器。
func newWebhookTestAdapter(t *testing.T, rawURL, signSecret string) *webhookAdapter {
	t.Helper()
	u, err := url.Parse(rawURL)
	if err != nil {
		t.Fatalf("parse server url: %v", err)
	}
	return &webhookAdapter{
		cfg:          config.DingtalkBotConfig{WebhookURL: rawURL, SignSecret: signSecret},
		logger:       slog.New(slog.NewTextHandler(io.Discard, nil)),
		allowedHosts: []string{u.Hostname()},
		allowHTTP:    true,
		httpClient:   &http.Client{},
	}
}

func TestValidateWebhookURL(t *testing.T) {
	cases := []struct {
		name string
		raw  string
		ok   bool
	}{
		{"official", "https://oapi.dingtalk.com/robot/send?access_token=abc", true},
		{"http rejected", "http://oapi.dingtalk.com/robot/send?access_token=abc", false},
		{"other host", "https://evil.example.com/robot/send?access_token=abc", false},
		{"wrong path", "https://oapi.dingtalk.com/robot/other?access_token=abc", false},
		{"missing token", "https://oapi.dingtalk.com/robot/send", false},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			err := ValidateWebhookURL(tc.raw)
			if (err == nil) != tc.ok {
				t.Fatalf("ValidateWebhookURL(%q) error = %v, want ok=%v", tc.raw, err, tc.ok)
			}
		})
	}
}

func TestWebhookSendPostsSignedText(t *testing.T) {
	var got struct {
		query url.Values
		body  map[string]any
	}
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		got.query = r.URL.Query()
		_ = json.NewDecoder(r.Body).Decode(&got.body)
		_, _ = w.Write([]byte(`{"errcode":0,"errmsg":"ok"}`))
	}))
	defer srv.Close()

	const secret = "SECtest-secret"
	a := newWebhookTestAdapter(t, srv.URL+"/robot/send?access_token=tok", secret)
	if _, err := a.TestSend(context.Background(), "hello"); err != nil {
		t.Fatalf("TestSend: %v", err)
	}
	if got.body["msgtype"] != "text" {
		t.Fatalf("msgtype = %v", got.body["msgtype"])
	}
	text, _ := got.body["text"].(map[string]any)
	if text["content"] != "hello" {
		t.Fatalf("content = %v", text["content"])
	}
	ts := got.query.Get("timestamp")
	sign := got.query.Get("sign")
	if ts == "" || sign == "" {
		t.Fatalf("missing signature: ts=%q sign=%q", ts, sign)
	}
	mac := hmac.New(sha256.New, []byte(secret))
	_, _ = mac.Write([]byte(ts + "\n" + secret))
	want := base64.StdEncoding.EncodeToString(mac.Sum(nil))
	if sign != want {
		t.Fatalf("sign = %q, want %q", sign, want)
	}
}

func TestWebhookSendRejectsErrorResponse(t *testing.T) {
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) {
		_, _ = w.Write([]byte(`{"errcode":310000,"errmsg":"sign not match"}`))
	}))
	defer srv.Close()

	a := newWebhookTestAdapter(t, srv.URL+"/robot/send?access_token=tok", "")
	_, err := a.Send(context.Background(), bot.OutboundMessage{Text: "hi"})
	if err == nil || !strings.Contains(err.Error(), "sign not match") {
		t.Fatalf("expected sign error, got %v", err)
	}
}
