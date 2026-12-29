// Package weixin 实现微信 iLink Bot 适配器。
// 参考 Hermes Agent 的 weixin adapter：
// - getupdates 长轮询
// - sendmessage / sendtyping
// - context_token 持久化
// - 二维码登录
// - DM allowlist（默认只对 allowlist 内用户开放 DM；群聊默认关闭）
package weixin

import (
	"bytes"
	"context"
	"crypto/rand"
	"crypto/sha256"
	"encoding/base64"
	"encoding/hex"
	"encoding/json"
	"fmt"
	"io"
	"log/slog"
	"net/http"
	"net/url"
	"os"
	"path/filepath"
	"strings"
	"sync"
	"time"

	bot "github.com/Athenavi/chiron/internal/im"
	"github.com/Athenavi/chiron/internal/im/config"
)

const (
	defaultWeixinAPI = "https://ilinkai.weixin.qq.com"
	getUpdatesPath   = "/ilink/bot/getupdates"
	sendMessagePath  = "/ilink/bot/sendmessage"
	sendTypingPath   = "/ilink/bot/sendtyping"
	uploadMediaPath  = "/ilink/bot/getuploadurl"
	getBotQRPath     = "/ilink/bot/get_bot_qrcode"
	getQRStatusPath  = "/ilink/bot/get_qrcode_status"

	ilinkAppID          = "bot"
	ilinkClientVersion  = (2 << 16) | (2 << 8)
	ilinkChannelVersion = "2.2.0"
	weixinItemText      = 1
	weixinItemImage     = 2
	weixinItemFile      = 3
	weixinMsgTypeBot    = 2
	weixinMsgStateDone  = 2

	// maxWeixinMediaBytes 与 IM 网关/引擎的入站附件上限一致。
	maxWeixinMediaBytes = 20 * 1024 * 1024

	weixinHTTPTimeout = 30 * time.Second
)

var weixinHTTPClient = &http.Client{Timeout: weixinHTTPTimeout}

// ilinkUpdate 微信 iLink getupdates 返回的更新消息。
type ilinkUpdate struct {
	UpdateID   int64  `json:"update_id"`
	UpdateType string `json:"update_type"`
	Message    struct {
		MessageID ilinkString `json:"message_id"`
		ChatID    string      `json:"chat_id"`
		ChatType  string      `json:"chat_type"`
		From      struct {
			UserID   string `json:"user_id"`
			UserName string `json:"user_name"`
		} `json:"from"`
		Text         string `json:"text"`
		Timestamp    int64  `json:"timestamp"`
		ContextToken string `json:"context_token"`
		// Mentioned / AtUsers 是部分 iLink 版本携带的结构化 @ 标记；
		// 缺失时适配器退化为检查正文是否包含 "@"。
		Mentioned bool     `json:"mentioned"`
		AtUsers   []string `json:"at_users"`
	} `json:"message"`
}

// ilinkItem 是 iLink 消息 item_list 的一项（文本 / 图片 / 文件）。
type ilinkItem struct {
	Type     int `json:"type"`
	TextItem struct {
		Text string `json:"text"`
	} `json:"text_item"`
	// 不同 iLink 版本把媒体字段放在顶层或 *_item 子对象里，这里都接住。
	URL       string          `json:"url"`
	FileName  string          `json:"file_name"`
	ImageItem *ilinkMediaItem `json:"image_item"`
	FileItem  *ilinkMediaItem `json:"file_item"`
	MediaItem *ilinkMediaItem `json:"media_item"`
	VoiceItem *ilinkMediaItem `json:"voice_item"`
	VideoItem *ilinkMediaItem `json:"video_item"`
}

type ilinkMediaItem struct {
	URL      string `json:"url"`
	FileName string `json:"file_name"`
	Name     string `json:"name"`
}

type ilinkMessage struct {
	MessageID    ilinkString `json:"message_id"`
	FromUserID   string      `json:"from_user_id"`
	ToUserID     string      `json:"to_user_id"`
	RoomID       string      `json:"room_id"`
	ChatRoomID   string      `json:"chat_room_id"`
	ContextToken string      `json:"context_token"`
	MsgType      int         `json:"msg_type"`
	// Mentioned / AtUsers 见 ilinkUpdate.Message 的同名字段。
	Mentioned bool        `json:"mentioned"`
	AtUsers   []string    `json:"at_users"`
	ItemList  []ilinkItem `json:"item_list"`
}

type ilinkResponse struct {
	Ret                  int            `json:"ret"`
	Errcode              int            `json:"errcode"`
	Errmsg               string         `json:"errmsg"`
	Updates              []ilinkUpdate  `json:"updates"`
	Msgs                 []ilinkMessage `json:"msgs"`
	HasMore              bool           `json:"has_more"`
	ContextToken         string         `json:"context_token"`
	GetUpdatesBuf        string         `json:"get_updates_buf"`
	LongpollingTimeoutMs int            `json:"longpolling_timeout_ms"`
}

type ilinkString string

func (s *ilinkString) UnmarshalJSON(data []byte) error {
	if string(data) == "null" {
		*s = ""
		return nil
	}
	var str string
	if err := json.Unmarshal(data, &str); err == nil {
		*s = ilinkString(str)
		return nil
	}
	var num json.Number
	if err := json.Unmarshal(data, &num); err == nil {
		*s = ilinkString(num.String())
		return nil
	}
	return fmt.Errorf("ilink string: expected string or number, got %s", string(data))
}

// adapter 微信适配器实现。
type adapter struct {
	cfg    config.WeixinBotConfig
	logger *slog.Logger
	msgCh  chan bot.InboundMessage
	cancel context.CancelFunc

	mu            sync.Mutex
	contextTokens map[string]string
	syncBuf       string
	lastUpdateID  int64
	pollReadyOnce sync.Once
	lastPollLog   time.Time

	// fetchMedia 覆盖入站附件下载（测试注入）；nil 时用 fetchWeixinMedia。
	fetchMedia func(ctx context.Context, url string) ([]byte, string, error)
}

// New 创建微信 Bot 适配器。
var weixinDataRoot string

func dataRoot() string { return weixinDataRoot }

// SetDataRoot 由设置页/登录流程注入 Chiron 的数据目录，避免适配器依赖 Reasonix 的用户目录。
func SetDataRoot(root string) { weixinDataRoot = root }

func New(cfg config.WeixinBotConfig, logger *slog.Logger) bot.Adapter {
	if cfg.DataDir != "" {
		weixinDataRoot = cfg.DataDir
	}
	return &adapter{
		cfg:           cfg,
		logger:        logger.With("platform", "weixin"),
		contextTokens: make(map[string]string),
	}
}

func (a *adapter) Platform() bot.Platform { return bot.PlatformWeixin }
func (a *adapter) Name() string           { return "weixin" }

func (a *adapter) Start(ctx context.Context) error {
	a.msgCh = make(chan bot.InboundMessage, 64)
	ctx, a.cancel = context.WithCancel(ctx)
	a.loadContextTokens()
	if a.token() == "" {
		return a.tokenMissingError()
	}

	a.logger.Info("weixin polling started", "account", logHash(a.accountID()), "api_base", a.apiBase())
	go a.pollLoop(ctx)
	return nil
}

func (a *adapter) Stop() error {
	if a.cancel != nil {
		a.cancel()
	}
	return nil
}

func (a *adapter) Send(ctx context.Context, msg bot.OutboundMessage) (bot.SendResult, error) {
	return a.sendMessage(ctx, msg)
}

func (a *adapter) SendTyping(ctx context.Context, chatID string) error {
	return a.sendTyping(ctx, chatID)
}

func (a *adapter) Messages() <-chan bot.InboundMessage {
	return a.msgCh
}

// SendText sends one plain text message to a saved Weixin iLink conversation.
// It is used by desktop settings as an actual connection test.
func SendText(ctx context.Context, cfg config.WeixinBotConfig, chatID, text string) (bot.SendResult, error) {
	if cfg.DataDir != "" {
		weixinDataRoot = cfg.DataDir
	}
	a := &adapter{cfg: cfg, logger: slog.Default().With("platform", "weixin"), contextTokens: make(map[string]string)}
	// 载入该账号持久化的会话上下文：缺少 context_token 时 iLink sendmessage 会返回
	// ret=-2 errcode=0: prepare failed。
	a.loadContextTokens()
	return a.sendMessage(ctx, bot.OutboundMessage{ChatID: chatID, Text: text})
}

// token 从环境变量获取微信 token。
func (a *adapter) token() string {
	if token := strings.TrimSpace(a.cfg.Token); token != "" {
		return token
	}
	if token := os.Getenv(a.cfg.TokenEnv); token != "" {
		return token
	}
	account, _ := loadSavedAccount(a.accountID())
	if account.Token != "" {
		return account.Token
	}
	if a.cfg.AccountID == "" {
		account, _ = loadAnySavedAccount()
		return account.Token
	}
	return ""
}

func (a *adapter) tokenMissingError() error {
	return fmt.Errorf("weixin token is not configured; complete QR login in settings first")
}

// apiBase 返回 API base URL。
func (a *adapter) apiBase() string {
	if a.cfg.APIBase != "" {
		return a.cfg.APIBase
	}
	account, _ := loadSavedAccount(a.accountID())
	if account.BaseURL != "" {
		return strings.TrimRight(account.BaseURL, "/")
	}
	return defaultWeixinAPI
}

func (a *adapter) accountID() string {
	if a.cfg.AccountID != "" {
		return a.cfg.AccountID
	}
	return "default"
}

func (a *adapter) contextToken(chatID string) string {
	a.mu.Lock()
	defer a.mu.Unlock()
	return a.contextTokens[chatID]
}

func (a *adapter) setContextToken(chatID, token string) {
	a.mu.Lock()
	if token == "" {
		delete(a.contextTokens, chatID)
	} else {
		a.contextTokens[chatID] = token
	}
	a.mu.Unlock()
	a.saveContextTokens()
}

func (a *adapter) tokenStorePath() string {
	root := dataRoot()
	if root == "" {
		return ""
	}
	return filepath.Join(weixinAccountDir(root), a.accountID()+".context-tokens.json")
}

func (a *adapter) loadContextTokens() {
	path := a.tokenStorePath()
	if path == "" {
		return
	}
	data, err := os.ReadFile(path)
	if err != nil {
		return
	}
	var tokens map[string]string
	if err := json.Unmarshal(data, &tokens); err != nil {
		a.logger.Warn("failed to load weixin context tokens", "err", err)
		return
	}
	a.mu.Lock()
	a.contextTokens = tokens
	a.mu.Unlock()
}

func (a *adapter) saveContextTokens() {
	path := a.tokenStorePath()
	if path == "" {
		return
	}
	if err := os.MkdirAll(filepath.Dir(path), 0o700); err != nil {
		a.logger.Warn("failed to create weixin token dir", "err", err)
		return
	}
	a.mu.Lock()
	data, err := json.MarshalIndent(a.contextTokens, "", "  ")
	a.mu.Unlock()
	if err != nil {
		return
	}
	if err := atomicWriteFile(path, data); err != nil {
		a.logger.Warn("failed to save weixin context tokens", "err", err)
	}
}

func atomicWriteFile(path string, data []byte) error {
	tmp := path + ".tmp"
	if err := os.WriteFile(tmp, data, 0o600); err != nil {
		return err
	}
	return os.Rename(tmp, path)
}

func ilinkGET(ctx context.Context, baseURL, endpoint string) (map[string]any, error) {
	req, err := http.NewRequestWithContext(ctx, http.MethodGet, strings.TrimRight(baseURL, "/")+"/"+strings.TrimLeft(endpoint, "/"), nil)
	if err != nil {
		return nil, err
	}
	req.Header.Set("iLink-App-Id", ilinkAppID)
	req.Header.Set("iLink-App-ClientVersion", fmt.Sprintf("%d", ilinkClientVersion))
	resp, err := weixinHTTPClient.Do(req)
	if err != nil {
		return nil, err
	}
	defer resp.Body.Close()
	data, _ := io.ReadAll(resp.Body)
	if resp.StatusCode >= 400 {
		if len(data) > 200 {
			data = data[:200]
		}
		return nil, fmt.Errorf("HTTP %d: %s", resp.StatusCode, string(data))
	}
	var out map[string]any
	if err := json.Unmarshal(data, &out); err != nil {
		return nil, err
	}
	return out, nil
}

// pollLoop 长轮询获取更新。
func (a *adapter) pollLoop(ctx context.Context) {
	// 启动时短暂等待让登录完成
	if !bot.SleepCtx(ctx, 2*time.Second) {
		return
	}

	for {
		if ctx.Err() != nil {
			return
		}

		updates, err := a.getUpdates(ctx)
		if err != nil {
			a.logger.Error("getupdates failed", "err", err)
			if !bot.SleepCtx(ctx, 5*time.Second) {
				return
			}
			continue
		}

		for _, upd := range updates {
			a.handleUpdate(upd)
		}

		// 没有更新时短暂等待
		if len(updates) == 0 {
			if !bot.SleepCtx(ctx, 500*time.Millisecond) {
				return
			}
		}
	}
}

// getUpdates 调用微信 iLink getupdates API。
func (a *adapter) getUpdates(ctx context.Context) ([]ilinkUpdate, error) {
	tok := a.token()
	if tok == "" {
		return nil, a.tokenMissingError()
	}

	url := a.apiBase() + getUpdatesPath

	a.mu.Lock()
	payload := map[string]any{
		"get_updates_buf": a.syncBuf,
		"base_info": map[string]string{
			"channel_version": ilinkChannelVersion,
		},
	}
	a.mu.Unlock()

	body, _ := json.Marshal(payload)
	req, err := http.NewRequestWithContext(ctx, http.MethodPost, url, bytes.NewBuffer(body))
	if err != nil {
		return nil, err
	}
	setIlinkHeaders(req, tok, body)

	resp, err := weixinHTTPClient.Do(req)
	if err != nil {
		return nil, err
	}
	defer resp.Body.Close()

	var result ilinkResponse
	if err := json.NewDecoder(resp.Body).Decode(&result); err != nil {
		return nil, err
	}
	if result.Ret != 0 || result.Errcode != 0 {
		return nil, fmt.Errorf("getupdates error ret=%d errcode=%d: %s", result.Ret, result.Errcode, result.Errmsg)
	}
	a.pollReadyOnce.Do(func() {
		a.logger.Info("weixin getupdates ready", "account", logHash(a.accountID()), "api_base", a.apiBase())
	})
	a.logPollHealth(result)

	a.mu.Lock()
	if result.GetUpdatesBuf != "" {
		a.syncBuf = result.GetUpdatesBuf
	}
	if len(result.Updates) > 0 {
		last := result.Updates[len(result.Updates)-1]
		a.lastUpdateID = last.UpdateID
	}
	a.mu.Unlock()

	if len(result.Msgs) > 0 {
		for _, msg := range result.Msgs {
			a.handleIlinkMessage(msg)
		}
	}
	return result.Updates, nil
}

func (a *adapter) logPollHealth(result ilinkResponse) {
	shouldLog := len(result.Updates) > 0 || len(result.Msgs) > 0
	a.mu.Lock()
	if !shouldLog && time.Since(a.lastPollLog) >= 5*time.Minute {
		shouldLog = true
	}
	if shouldLog {
		a.lastPollLog = time.Now()
	}
	a.mu.Unlock()
	if !shouldLog {
		return
	}
	a.logger.Info("weixin getupdates heartbeat",
		"updates", len(result.Updates),
		"msgs", len(result.Msgs),
		"has_more", result.HasMore,
		"timeout_ms", result.LongpollingTimeoutMs)
}

// handleUpdate 处理单条微信更新消息。
func (a *adapter) handleUpdate(upd ilinkUpdate) {
	if upd.UpdateType != "message" {
		a.logger.Info("weixin update ignored", "reason", "non_message", "update_type", upd.UpdateType)
		return
	}

	m := upd.Message
	if m.ContextToken != "" && m.ChatID != "" {
		a.setContextToken(m.ChatID, m.ContextToken)
	}
	chatType := bot.ChatDM
	if m.ChatType == "group" {
		chatType = bot.ChatGroup
	}
	text := strings.TrimSpace(m.Text)
	if chatType == bot.ChatGroup {
		if a.cfg.RequireMention && !weixinMentioned(m.Mentioned, m.AtUsers, text) {
			a.logger.Info("weixin update ignored", "reason", "missing_mention", "chat", logHash(m.ChatID), "message", logHash(string(m.MessageID)))
			return
		}
		text = stripLeadingWeixinMention(text)
	}

	ib := bot.InboundMessage{
		Platform:  bot.PlatformWeixin,
		ChatType:  chatType,
		ChatID:    m.ChatID,
		UserID:    m.From.UserID,
		UserName:  m.From.UserName,
		Text:      text,
		MessageID: string(m.MessageID),
	}

	select {
	case a.msgCh <- ib:
		a.logger.Info("weixin inbound queued", "source", "update", "chat_type", chatType, "chat", logHash(ib.ChatID), "user", logHash(ib.UserID), "message", logHash(ib.MessageID), "text_chars", len([]rune(ib.Text)))
	default:
		a.logger.Warn("weixin message channel full")
	}
}

func (a *adapter) handleIlinkMessage(m ilinkMessage) {
	if m.FromUserID == "" || m.FromUserID == a.accountID() {
		a.logger.Info("weixin message ignored", "reason", "self_or_missing_sender", "from", logHash(m.FromUserID), "message", logHash(string(m.MessageID)))
		return
	}
	chatType, chatID := guessIlinkChat(m, a.accountID())
	if chatID == "" {
		a.logger.Info("weixin message ignored", "reason", "missing_chat", "from", logHash(m.FromUserID), "message", logHash(string(m.MessageID)))
		return
	}
	if m.ContextToken != "" {
		a.setContextToken(chatID, m.ContextToken)
	}
	text, media, unsupported := a.parseIlinkItems(m.ItemList)
	if chatType == bot.ChatGroup {
		if a.cfg.RequireMention && !weixinMentioned(m.Mentioned, m.AtUsers, text) {
			a.logger.Info("weixin message ignored", "reason", "missing_mention", "chat", logHash(chatID), "message", logHash(string(m.MessageID)))
			return
		}
		text = stripLeadingWeixinMention(text)
	}
	if unsupported && text == "" && len(media) == 0 {
		// 平台只给了无法识别的非文本项：给用户一条可读提示，而不是静默丢弃。
		text = "[收到一条暂不支持的微信消息类型]"
	}
	if text == "" && len(media) == 0 {
		a.logger.Info("weixin message ignored", "reason", "empty_text", "from", logHash(m.FromUserID), "message", logHash(string(m.MessageID)))
		return
	}
	ib := bot.InboundMessage{
		Platform:  bot.PlatformWeixin,
		ChatType:  chatType,
		ChatID:    chatID,
		UserID:    m.FromUserID,
		UserName:  m.FromUserID,
		Text:      text,
		MessageID: string(m.MessageID),
		Media:     media,
	}
	select {
	case a.msgCh <- ib:
		a.logger.Info("weixin inbound queued", "source", "message", "chat_type", chatType, "chat", logHash(ib.ChatID), "user", logHash(ib.UserID), "message", logHash(ib.MessageID), "text_chars", len([]rune(ib.Text)), "media_items", len(media))
	default:
		a.logger.Warn("weixin message channel full")
	}
}

// weixinMentioned 判断群聊消息是否 @ 了机器人。iLink 没有统一的 @ 列表，
// 因此优先用结构化字段，缺失时退化为正文包含 "@"。
func weixinMentioned(mentioned bool, atUsers []string, text string) bool {
	if mentioned || len(atUsers) > 0 {
		return true
	}
	return strings.Contains(text, "@")
}

// stripLeadingWeixinMention 去掉群聊正文开头的 "@xxx"（机器人昵称未知，
// 只剥离第一个 @词元）。
func stripLeadingWeixinMention(text string) string {
	text = strings.TrimSpace(text)
	if !strings.HasPrefix(text, "@") {
		return text
	}
	rest := text[1:]
	if end := strings.IndexAny(rest, " \t\n"); end >= 0 {
		return strings.TrimSpace(rest[end:])
	}
	return ""
}

func logHash(id string) string {
	if id == "" {
		return ""
	}
	sum := sha256.Sum256([]byte(id))
	return hex.EncodeToString(sum[:])[:12]
}

func extractIlinkText(items []ilinkItem) string {
	var out []string
	for _, item := range items {
		if item.Type == weixinItemText && item.TextItem.Text != "" {
			out = append(out, item.TextItem.Text)
		}
	}
	return strings.TrimSpace(strings.Join(out, "\n"))
}

// parseIlinkItems 把 item_list 拆成文本与统一的 InboundMedia 通道。
// 返回 unsupported=true 表示出现了既无文本也无下载地址的项（调用方给出提示）。
func (a *adapter) parseIlinkItems(items []ilinkItem) (string, []bot.InboundMedia, bool) {
	text := extractIlinkText(items)
	media := make([]bot.InboundMedia, 0)
	unsupported := false
	for _, item := range items {
		if item.Type == weixinItemText {
			continue
		}
		rawURL, name := ilinkItemMedia(item)
		if rawURL == "" {
			unsupported = true
			continue
		}
		isImage := item.Type == weixinItemImage || item.ImageItem != nil
		failureText := "[图片下载失败]"
		if !isImage {
			if name != "" {
				failureText = fmt.Sprintf("[文件下载失败: %s]", name)
			} else {
				failureText = "[文件下载失败]"
			}
		}
		media = append(media, a.deferredMedia(rawURL, name, isImage, failureText))
	}
	return text, media, unsupported
}

func ilinkItemMedia(item ilinkItem) (string, string) {
	for _, mediaItem := range []*ilinkMediaItem{item.ImageItem, item.FileItem, item.MediaItem, item.VoiceItem, item.VideoItem} {
		if mediaItem == nil {
			continue
		}
		if rawURL := strings.TrimSpace(mediaItem.URL); rawURL != "" {
			name := firstNonEmptyString(mediaItem.FileName, mediaItem.Name)
			return rawURL, name
		}
	}
	return strings.TrimSpace(item.URL), strings.TrimSpace(item.FileName)
}

// deferredMedia 构造延迟下载的入站媒体；失败时保留可读 FailureText。
func (a *adapter) deferredMedia(rawURL, name string, isImage bool, failureText string) bot.InboundMedia {
	mimeType := ""
	if isImage {
		mimeType = "image/*"
	}
	return bot.InboundMedia{
		Name:        name,
		MIME:        mimeType,
		FailureText: failureText,
		Load: func(ctx context.Context) ([]byte, string, error) {
			fetch := a.fetchMedia
			if fetch == nil {
				fetch = fetchWeixinMedia
			}
			data, _, err := fetch(ctx, rawURL)
			if err != nil {
				a.logger.Warn("weixin media download failed", "err", err)
				return nil, "", err
			}
			return data, name, nil
		},
	}
}

// fetchWeixinMedia 下载 iLink 附件 URL。只允许 HTTPS。
func fetchWeixinMedia(ctx context.Context, rawURL string) ([]byte, string, error) {
	parsed, err := url.Parse(strings.TrimSpace(rawURL))
	if err != nil || parsed.Scheme != "https" || parsed.Host == "" || parsed.User != nil {
		return nil, "", fmt.Errorf("weixin media download: refusing non-https attachment url")
	}
	req, err := http.NewRequestWithContext(ctx, http.MethodGet, parsed.String(), nil)
	if err != nil {
		return nil, "", err
	}
	resp, err := weixinHTTPClient.Do(req)
	if err != nil {
		return nil, "", err
	}
	defer resp.Body.Close()
	if resp.StatusCode != http.StatusOK {
		return nil, "", fmt.Errorf("weixin media fetch failed (%d)", resp.StatusCode)
	}
	data, err := io.ReadAll(io.LimitReader(resp.Body, maxWeixinMediaBytes+1))
	if err != nil {
		return nil, "", err
	}
	if len(data) == 0 || len(data) > maxWeixinMediaBytes {
		return nil, "", fmt.Errorf("weixin media must be between 1 byte and %d bytes", maxWeixinMediaBytes)
	}
	mimeType := ""
	if ct := resp.Header.Get("Content-Type"); ct != "" {
		mimeType = strings.TrimSpace(strings.Split(ct, ";")[0])
	}
	return data, mimeType, nil
}

func guessIlinkChat(m ilinkMessage, accountID string) (bot.ChatType, string) {
	roomID := firstNonEmptyString(m.RoomID, m.ChatRoomID)
	if roomID != "" {
		return bot.ChatGroup, roomID
	}
	if m.ToUserID != "" && accountID != "" && m.ToUserID != accountID && m.MsgType == 1 {
		return bot.ChatGroup, m.ToUserID
	}
	return bot.ChatDM, m.FromUserID
}

func setIlinkHeaders(req *http.Request, token string, body []byte) {
	req.Header.Set("Content-Type", "application/json")
	req.Header.Set("AuthorizationType", "ilink_bot_token")
	req.Header.Set("Authorization", "Bearer "+token)
	req.Header.Set("Content-Length", fmt.Sprintf("%d", len(body)))
	req.Header.Set("X-WECHAT-UIN", randomWechatUIN())
	req.Header.Set("iLink-App-Id", ilinkAppID)
	req.Header.Set("iLink-App-ClientVersion", fmt.Sprintf("%d", ilinkClientVersion))
}

func randomWechatUIN() string {
	var b [4]byte
	if _, err := rand.Read(b[:]); err != nil {
		return base64.StdEncoding.EncodeToString(fmt.Appendf(nil, "%d", time.Now().UnixNano()))
	}
	return base64.StdEncoding.EncodeToString(fmt.Appendf(nil, "%d", uint32(b[0])<<24|uint32(b[1])<<16|uint32(b[2])<<8|uint32(b[3])))
}

func firstNonEmptyString(vals ...string) string {
	for _, v := range vals {
		if v != "" {
			return v
		}
	}
	return ""
}

// sendMessage 使用微信 iLink sendmessage API 发送消息。
func (a *adapter) sendMessage(ctx context.Context, msg bot.OutboundMessage) (bot.SendResult, error) {
	tok := a.token()
	if tok == "" {
		return bot.SendResult{}, a.tokenMissingError()
	}

	url := a.apiBase() + sendMessagePath

	payload := map[string]any{
		"base_info": map[string]string{"channel_version": ilinkChannelVersion},
		"msg": map[string]any{
			"from_user_id":  "",
			"to_user_id":    msg.ChatID,
			"client_id":     fmt.Sprintf("reasonix-%d", time.Now().UnixNano()),
			"message_type":  weixinMsgTypeBot,
			"message_state": weixinMsgStateDone,
			"item_list": []map[string]any{
				{"type": weixinItemText, "text_item": map[string]string{"text": msg.Text}},
			},
		},
	}
	if contextToken := a.contextToken(msg.ChatID); contextToken != "" {
		if m, ok := payload["msg"].(map[string]any); ok {
			m["context_token"] = contextToken
		}
	}

	body, _ := json.Marshal(payload)
	req, err := http.NewRequestWithContext(ctx, http.MethodPost, url, bytes.NewBuffer(body))
	if err != nil {
		return bot.SendResult{}, err
	}
	setIlinkHeaders(req, tok, body)

	resp, err := weixinHTTPClient.Do(req)
	if err != nil {
		return bot.SendResult{}, err
	}
	defer resp.Body.Close()

	var result struct {
		Ret       int         `json:"ret"`
		Errcode   int         `json:"errcode"`
		Errmsg    string      `json:"errmsg"`
		MessageID ilinkString `json:"message_id"`
	}
	respBody, _ := io.ReadAll(resp.Body)
	if err := json.Unmarshal(respBody, &result); err != nil {
		return bot.SendResult{}, err
	}
	if result.Ret != 0 || result.Errcode != 0 {
		if a.contextToken(msg.ChatID) != "" {
			a.setContextToken(msg.ChatID, "")
			return a.sendMessage(ctx, msg)
		}
		if result.Ret == -2 || strings.Contains(strings.ToLower(result.Errmsg), "prepare failed") {
			return bot.SendResult{}, fmt.Errorf(
				"sendmessage error ret=%d errcode=%d: %s（缺少有效的会话上下文 context_token：请先在微信里给机器人发一条消息，再重试）",
				result.Ret, result.Errcode, result.Errmsg,
			)
		}
		return bot.SendResult{}, fmt.Errorf("sendmessage error ret=%d errcode=%d: %s", result.Ret, result.Errcode, result.Errmsg)
	}

	return bot.SendResult{MessageID: string(result.MessageID)}, nil
}

// sendTyping 发送"正在输入"状态。
func (a *adapter) sendTyping(ctx context.Context, chatID string) error {
	tok := a.token()
	if tok == "" {
		return a.tokenMissingError()
	}

	url := a.apiBase() + sendTypingPath

	payload := map[string]any{
		"base_info":     map[string]string{"channel_version": ilinkChannelVersion},
		"ilink_user_id": chatID,
		"status":        1,
	}
	if contextToken := a.contextToken(chatID); contextToken != "" {
		payload["context_token"] = contextToken
	}
	body, _ := json.Marshal(payload)

	req, err := http.NewRequestWithContext(ctx, http.MethodPost, url, bytes.NewBuffer(body))
	if err != nil {
		return err
	}
	setIlinkHeaders(req, tok, body)

	resp, err := weixinHTTPClient.Do(req)
	if err != nil {
		return err
	}
	defer resp.Body.Close()

	var result struct {
		Ret     int    `json:"ret"`
		Errcode int    `json:"errcode"`
		Errmsg  string `json:"errmsg"`
	}
	if err := json.NewDecoder(resp.Body).Decode(&result); err != nil {
		return err
	}
	if result.Ret != 0 || result.Errcode != 0 {
		return fmt.Errorf("sendtyping error ret=%d errcode=%d: %s", result.Ret, result.Errcode, result.Errmsg)
	}

	return nil
}
