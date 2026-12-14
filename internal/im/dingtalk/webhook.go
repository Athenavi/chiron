// Package dingtalk 的 Webhook 模式适配器。
//
// 边界（现实中必须说清楚）：钉钉「自定义机器人」只提供**出站** webhook，
// 它不能接收用户消息。想双向对话只能用企业内部应用 + Stream 模式。
// 因此这个适配器实现的是「通知机器人」：连接建立后可以主动推送文本，
// 不存在入站消息 —— Messages() 永远不产出。设置页会把这类连接标为「仅通知」，
// 不显示「绑定账号」。
//
// 为什么仍然实现完整的 bot.Adapter：连接表、凭据加密、启用/停用、测试发送
// 这些生命周期与其它平台一致；为通知再建一套平行的存储只会多一份要维护的凭据路径。
package dingtalk

import (
	"bytes"
	"context"
	"crypto/hmac"
	"crypto/sha256"
	"encoding/base64"
	"encoding/json"
	"fmt"
	"io"
	"log/slog"
	"net/http"
	"net/url"
	"strconv"
	"strings"
	"sync"
	"time"

	bot "github.com/JulyZ0/chiron-desktop/internal/im"
	"github.com/JulyZ0/chiron-desktop/internal/im/config"
)

const (
	// webhookSendPath 是自定义机器人发送消息的固定路径。
	webhookSendPath = "/robot/send"
	// webhookSendTimeout 单条通知的超时。
	webhookSendTimeout = 15 * time.Second
	// webhookMaxResponseBytes 读取响应体的上限，避免异常端点撑爆内存。
	webhookMaxResponseBytes = 64 << 10
)

// webhookAdapter 是钉钉自定义机器人的出站适配器。
type webhookAdapter struct {
	cfg    config.DingtalkBotConfig
	logger *slog.Logger
	msgCh  chan bot.InboundMessage

	httpClient *http.Client
	// allowedHosts 与 allowHTTP 属于实例，避免测试修改包级安全策略。
	allowedHosts []string
	allowHTTP    bool

	cancel context.CancelFunc
	once   sync.Once
}

// NewWebhook 创建钉钉 Webhook（通知）适配器。
func NewWebhook(cfg config.DingtalkBotConfig, logger *slog.Logger) bot.Adapter {
	return &webhookAdapter{
		cfg:          cfg,
		logger:       logger.With("platform", "dingtalk", "mode", "webhook"),
		allowedHosts: []string{"oapi.dingtalk.com"},
		httpClient:   &http.Client{Timeout: webhookSendTimeout},
	}
}

func (a *webhookAdapter) Platform() bot.Platform { return bot.PlatformDingtalk }
func (a *webhookAdapter) Name() string           { return "dingtalk_webhook" }

func (a *webhookAdapter) Start(ctx context.Context) error {
	if err := a.validateConfig(); err != nil {
		return err
	}
	ctx, a.cancel = context.WithCancel(ctx)
	a.msgCh = make(chan bot.InboundMessage)
	// Webhook 机器人无入站消息。channel 保持打开：runtime 的 dispatchLoop 会在
	// ctx 取消时退出（Stop 会 cancel），这里不需要额外把 channel 关掉 —— 关闭
	// 反而会让连接在启动后立刻被当作"消息源结束"。
	return nil
}

func (a *webhookAdapter) Stop() error {
	a.once.Do(func() {
		if a.cancel != nil {
			a.cancel()
		}
	})
	return nil
}

func (a *webhookAdapter) Send(ctx context.Context, msg bot.OutboundMessage) (bot.SendResult, error) {
	if strings.TrimSpace(msg.Text) == "" {
		return bot.SendResult{}, nil
	}
	if err := a.postText(ctx, msg.Text); err != nil {
		return bot.SendResult{}, err
	}
	return bot.SendResult{}, nil
}

func (a *webhookAdapter) SendTyping(context.Context, string) error { return nil }

func (a *webhookAdapter) Messages() <-chan bot.InboundMessage { return a.msgCh }

// TestSend 发一条固定的连通性消息（不依赖"先收到用户消息"）。
func (a *webhookAdapter) TestSend(ctx context.Context, text string) (bot.SendResult, error) {
	return a.Send(ctx, bot.OutboundMessage{Text: text})
}

func (a *webhookAdapter) validateConfig() error {
	u, err := parseWebhookURL(a.cfg.WebhookURL)
	if err != nil {
		return err
	}
	if !a.hostAllowed(u) {
		return fmt.Errorf("dingtalk webhook host %q is not allowed", u.Hostname())
	}
	if u.Scheme != "https" && !a.allowHTTP {
		return fmt.Errorf("dingtalk webhook must use https")
	}
	if strings.TrimSpace(u.Query().Get("access_token")) == "" {
		return fmt.Errorf("dingtalk webhook url is missing access_token")
	}
	return nil
}

// ValidateWebhookURL 供 API 层在建连接时先拦一次。与适配器启动时同一判据：
// 只接受 https + oapi.dingtalk.com/robot/send + access_token，避免把 SSRF
// 面留到"连接已保存、后台启动失败"才暴露。
func ValidateWebhookURL(raw string) error {
	u, err := parseWebhookURL(raw)
	if err != nil {
		return err
	}
	if !strings.EqualFold(u.Scheme, "https") {
		return fmt.Errorf("dingtalk webhook must use https")
	}
	if !strings.EqualFold(u.Hostname(), "oapi.dingtalk.com") {
		return fmt.Errorf("dingtalk webhook host must be oapi.dingtalk.com")
	}
	if strings.TrimSpace(u.Query().Get("access_token")) == "" {
		return fmt.Errorf("dingtalk webhook url is missing access_token")
	}
	return nil
}

func parseWebhookURL(raw string) (*url.URL, error) {
	u, err := url.Parse(strings.TrimSpace(raw))
	if err != nil || u.Host == "" {
		return nil, fmt.Errorf("invalid dingtalk webhook url")
	}
	if u.User != nil {
		return nil, fmt.Errorf("dingtalk webhook url must not contain credentials")
	}
	if u.Path != webhookSendPath {
		return nil, fmt.Errorf("dingtalk webhook path must be %s", webhookSendPath)
	}
	if u.Fragment != "" {
		return nil, fmt.Errorf("dingtalk webhook url must not contain a fragment")
	}
	return u, nil
}

func (a *webhookAdapter) hostAllowed(u *url.URL) bool {
	for _, host := range a.allowedHosts {
		if strings.EqualFold(u.Hostname(), host) {
			return true
		}
	}
	return false
}

func (a *webhookAdapter) postText(ctx context.Context, text string) error {
	u, err := parseWebhookURL(a.cfg.WebhookURL)
	if err != nil {
		return err
	}
	if !a.hostAllowed(u) {
		return fmt.Errorf("dingtalk webhook host %q is not allowed", u.Hostname())
	}
	q := u.Query()
	if secret := strings.TrimSpace(a.cfg.SignSecret); secret != "" {
		ts := strconv.FormatInt(time.Now().UnixMilli(), 10)
		mac := hmac.New(sha256.New, []byte(secret))
		_, _ = mac.Write([]byte(ts + "\n" + secret))
		q.Set("timestamp", ts)
		q.Set("sign", base64.StdEncoding.EncodeToString(mac.Sum(nil)))
		u.RawQuery = q.Encode()
	}
	body, err := json.Marshal(map[string]any{
		"msgtype": "text",
		"text":    map[string]string{"content": text},
		"at":      map[string]bool{"isAtAll": false},
	})
	if err != nil {
		return err
	}
	ctx, cancel := context.WithTimeout(ctx, webhookSendTimeout)
	defer cancel()
	req, err := http.NewRequestWithContext(ctx, http.MethodPost, u.String(), bytes.NewReader(body))
	if err != nil {
		return err
	}
	req.Header.Set("Content-Type", "application/json; charset=utf-8")
	resp, err := a.httpClient.Do(req)
	if err != nil {
		return fmt.Errorf("dingtalk webhook send failed: %w", err)
	}
	defer resp.Body.Close()
	raw, _ := io.ReadAll(io.LimitReader(resp.Body, webhookMaxResponseBytes))
	if resp.StatusCode < 200 || resp.StatusCode >= 300 {
		return fmt.Errorf("dingtalk webhook returned HTTP %d", resp.StatusCode)
	}
	var out struct {
		ErrCode int    `json:"errcode"`
		ErrMsg  string `json:"errmsg"`
	}
	if err := json.Unmarshal(raw, &out); err != nil {
		return fmt.Errorf("dingtalk webhook returned an invalid response")
	}
	if out.ErrCode != 0 {
		return fmt.Errorf("dingtalk webhook rejected message: %s (%d)", out.ErrMsg, out.ErrCode)
	}
	return nil
}
