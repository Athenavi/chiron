package api

// 飞书/Lark 扫码一键接入（N15：官方 SDK 的 Device Authorization Grant 流程）。
//
// 为什么要单独一层会话状态：`registration.RegisterApp` 是**阻塞轮询**的（拿到
// 二维码后一直轮询到用户确认或过期）。HTTP 请求不能挂 10 分钟等它 —— 用户关掉
// 弹窗，请求仍在，网关会累积 goroutine。这里把流程拆成「start 返回二维码 +
// 后台 goroutine 轮询 + poll 查询结果」，与微信扫码登录同一套形状。
//
// 安全边界：
//   - 只有交互登录可以发起（API Key 不行）；
//   - 会话按 user/tenant 隔离，poll 只能看自己的会话；
//   - 返回给前端的**永远不含 App Secret**，连接视图只给 has_secret。
//
// 顺带修掉的既有产品问题：此前飞书接入要求用户先去开放平台手动建应用、开权限、
// 订阅事件、发布版本，任何一步漏了都表现为「机器人不出声」。扫码流程把这些
// 预置进确认页，用户只需在飞书里点一次确认。

import (
	"context"
	"errors"
	"net/http"
	"strings"
	"sync"
	"time"

	"github.com/JulyZ0/chiron-desktop/internal/auth"
	"github.com/JulyZ0/chiron-desktop/internal/db"
	"github.com/JulyZ0/chiron-desktop/internal/id"
	"github.com/JulyZ0/chiron-desktop/internal/im"

	"github.com/larksuite/oapi-sdk-go/v3/scene/registration"
)

const (
	feishuRegistrationTTL = 10 * time.Minute
	feishuQRWaitTimeout   = 20 * time.Second
)

// feishuRegistrationState 是一次扫码创建应用的后台状态。
//
// 所有字段都在 mu 下读写：后台 goroutine 写，HTTP handler 读。
type feishuRegistrationState struct {
	mu sync.Mutex

	status    string // pending | confirmed | denied | expired | error
	err       string
	qrURL     string
	expiresAt time.Time
	conn      *im.Connection

	// 创建连接需要但不来自 SDK 的上下文。
	label   string
	domain  string
	config  im.ConnectionConfig
	userID  string
	tenant  int16
	started time.Time

	cancel context.CancelFunc
}

func (s *feishuRegistrationState) setStatus(status, errText string) {
	s.mu.Lock()
	defer s.mu.Unlock()
	s.status = status
	s.err = errText
}

func (s *feishuRegistrationState) snapshot() (status, errText, qrURL string, expiresAt time.Time, conn *im.Connection) {
	s.mu.Lock()
	defer s.mu.Unlock()
	return s.status, s.err, s.qrURL, s.expiresAt, s.conn
}

func (h *IMHandler) FeishuRegisterStart(w http.ResponseWriter, r *http.Request) {
	claims := auth.GetClaims(r.Context())
	if claims == nil {
		Unauthorized(w, ErrAuthRequired)
		return
	}
	if claims.APIKey {
		Forbidden(w, "IM bot configuration requires interactive login")
		return
	}
	var body struct {
		Label  string              `json:"label"`
		Domain string              `json:"domain"`
		Config im.ConnectionConfig `json:"config"`
	}
	if err := DecodeJSON(w, r, &body); err != nil {
		BadRequest(w, ErrInvalidReq)
		return
	}
	body.Label = strings.TrimSpace(body.Label)
	if body.Label == "" {
		body.Label = "飞书机器人"
	}
	body.Domain = strings.ToLower(strings.TrimSpace(body.Domain))
	if body.Domain == "" {
		body.Domain = "feishu"
	}
	if body.Domain != "feishu" && body.Domain != "lark" {
		BadRequest(w, "domain must be feishu or lark")
		return
	}
	if body.Config.ToolsMode == "" {
		body.Config.ToolsMode = "ask"
	}

	key, err := id.UUID()
	if err != nil {
		InternalError(w, "generate id failed")
		return
	}
	ctx, cancel := context.WithTimeout(context.Background(), feishuRegistrationTTL)
	st := &feishuRegistrationState{
		status:    "pending",
		expiresAt: time.Now().Add(feishuRegistrationTTL),
		label:     body.Label,
		domain:    body.Domain,
		config:    body.Config,
		userID:    claims.UserID,
		tenant:    claims.TenantID,
		started:   time.Now(),
		cancel:    cancel,
	}

	// 先入表再启动：用户在二维码出现后几乎立刻确认时，后台 goroutine 可能
	// 在 start 返回前就把状态写成 confirmed —— 此时若还没入表，首次 poll
	// 会得到"会话已过期"，用户得重扫一次。
	h.mu.Lock()
	// 顺手清掉过期会话：扫码是低频操作，不需要单独的后台清扫器。
	for k, old := range h.feishuReg {
		if time.Now().After(old.expiresAt) {
			delete(h.feishuReg, k)
		}
	}
	h.feishuReg[key] = st
	h.mu.Unlock()

	qrCh := make(chan *registration.QRCodeInfo, 1)
	errCh := make(chan error, 1)
	go h.runFeishuRegistration(ctx, st, qrCh, errCh)

	// 等二维码就绪再返回：用户点完「扫码创建」立刻要看到码，而不是先看到一个
	// 空弹窗再等一次轮询。SDK 在 begin 成功后同步回调 OnQRCode。
	var qr *registration.QRCodeInfo
	select {
	case qr = <-qrCh:
	case runErr := <-errCh:
		cancel()
		h.dropFeishuReg(key)
		BadRequest(w, "飞书扫码流程启动失败："+runErr.Error())
		return
	case <-time.After(feishuQRWaitTimeout):
		cancel()
		h.dropFeishuReg(key)
		BadRequest(w, "飞书扫码流程启动超时，请检查网络后重试")
		return
	case <-r.Context().Done():
		// 浏览器走了：让后台流程自然超时，不在请求路径上留下 goroutine。
		return
	}
	if qr == nil || strings.TrimSpace(qr.URL) == "" {
		cancel()
		h.dropFeishuReg(key)
		BadRequest(w, "飞书未返回有效的二维码链接")
		return
	}
	st.mu.Lock()
	st.qrURL = qr.URL
	st.mu.Unlock()

	db.AuditLog(r.Context(), claims.UserID, claims.TenantID, "im.feishu.registration.start",
		"feishu_registration:"+key, "domain="+body.Domain, remoteIP(r),
		map[string]any{"session": key, "domain": body.Domain})

	OK(w, map[string]any{
		"session_key": key,
		"qr_url":      qr.URL,
		"expires_at":  st.expiresAt.UTC().Format(time.RFC3339),
	})
}

func (h *IMHandler) dropFeishuReg(key string) {
	h.mu.Lock()
	delete(h.feishuReg, key)
	h.mu.Unlock()
}

func (h *IMHandler) FeishuRegisterPoll(w http.ResponseWriter, r *http.Request) {
	claims := auth.GetClaims(r.Context())
	if claims == nil {
		Unauthorized(w, ErrAuthRequired)
		return
	}
	var body struct {
		SessionKey string `json:"session_key"`
	}
	if err := DecodeJSON(w, r, &body); err != nil {
		BadRequest(w, ErrInvalidReq)
		return
	}
	h.mu.Lock()
	pending := h.feishuReg[body.SessionKey]
	h.mu.Unlock()
	if pending == nil || pending.userID != claims.UserID || pending.tenant != claims.TenantID {
		BadRequest(w, "扫码会话已过期，请重新生成二维码")
		return
	}
	status, errText, _, expiresAt, conn := pending.snapshot()
	if time.Now().After(expiresAt) && status == "pending" {
		pending.setStatus("expired", "二维码已过期，请重新生成")
		status = "expired"
	}
	out := map[string]any{"status": status, "expires_at": expiresAt.UTC().Format(time.RFC3339)}
	if errText != "" {
		out["error"] = errText
	}
	if conn != nil {
		out["connection"] = imView(*conn)
	}
	OK(w, out)
}

// runFeishuRegistration 在后台跑完 SDK 的扫码流程，成功后落库并启动连接。
//
// 失败**不**写任何连接：用户拒绝授权、二维码过期都只更新会话状态。这样不会在
// 设置页留下一个「有 App ID 但没 Secret」的半截连接。
func (h *IMHandler) runFeishuRegistration(ctx context.Context, st *feishuRegistrationState, qrCh chan<- *registration.QRCodeInfo, errCh chan<- error) {
	defer st.cancel()

	result, err := registration.RegisterApp(ctx, &registration.Options{
		Source:     "chiron",
		CreateOnly: true,
		AppPreset: &registration.AppPreset{
			Name: st.label,
			Desc: "Chiron AI Agent",
		},
		Addons: &registration.AppAddons{
			Scopes: registration.AppAddonsScopes{
				Tenant: []string{"im:message", "im:message:send_as_bot"},
			},
			Events: registration.AppAddonsEvents{
				Items: registration.AppAddonsEventItems{
					Tenant: []string{"im.message.receive_v1"},
				},
			},
			Callbacks: registration.AppAddonsCallbacks{
				Items: []string{"card.action.trigger"},
			},
		},
		OnQRCode: func(info *registration.QRCodeInfo) {
			// 缓冲 1：start 只消费一次；poll 路径重复回调也不会阻塞 SDK。
			select {
			case qrCh <- info:
			default:
			}
		},
	})
	if err != nil {
		// 非阻塞：二维码已经发出时 start 早已返回，没有人再读 errCh；
		// 缓冲 1 保证这里不会卡住后台 goroutine。
		select {
		case errCh <- err:
		default:
		}
		var denied *registration.AccessDeniedError
		var expired *registration.ExpiredError
		switch {
		case errors.As(err, &denied):
			st.setStatus("denied", "已拒绝授权")
		case errors.As(err, &expired):
			st.setStatus("expired", "二维码已过期，请重新生成")
		case errors.Is(err, context.Canceled), errors.Is(err, context.DeadlineExceeded):
			st.setStatus("expired", "扫码流程已超时，请重新生成")
		default:
			st.setStatus("error", "飞书应用创建失败："+err.Error())
		}
		return
	}
	if strings.TrimSpace(result.ClientID) == "" || strings.TrimSpace(result.ClientSecret) == "" {
		select {
		case errCh <- errors.New("飞书未返回应用凭据"):
		default:
		}
		st.setStatus("error", "飞书未返回应用凭据")
		return
	}

	domain := st.domain
	if result.UserInfo != nil && strings.EqualFold(result.UserInfo.TenantBrand, "lark") {
		domain = "lark"
	}
	secret := im.Secret{AppSecret: result.ClientSecret}
	cipher, err := h.store.EncryptSecret(secret)
	if err != nil {
		st.setStatus("error", "凭据加密失败")
		return
	}
	connID, err := id.UUID()
	if err != nil {
		st.setStatus("error", "生成连接 id 失败")
		return
	}
	config := st.config
	config.AppID = result.ClientID
	config.Mode = "websocket"
	conn := im.Connection{
		ID: connID, TenantID: st.tenant, UserID: st.userID,
		Provider: "feishu", Domain: domain, Label: st.label,
		Enabled: true, Status: "disabled", SecretCipher: cipher, Config: config,
	}
	if err := h.store.InsertConnection(context.Background(), conn); err != nil {
		st.setStatus("error", "保存连接失败："+err.Error())
		return
	}
	profile, err := h.store.EnsureProfile(context.Background(), conn)
	if err != nil {
		_ = h.store.DeleteConnection(context.Background(), st.tenant, st.userID, conn.ID)
		st.setStatus("error", "创建机器人 Profile 失败")
		return
	}
	conn.AgentID = profile.AgentID

	st.mu.Lock()
	st.status = "confirmed"
	st.conn = &conn
	st.mu.Unlock()

	// 后台启动：StartConnection 不做网络阻塞（WebSocket 连接在自己的 goroutine 里），
	// 但用独立上下文避免请求取消后连接被一起 cancel。
	h.rt.StartConnection(context.Background(), conn)
	db.AuditLog(context.Background(), st.userID, st.tenant, "im.feishu.registration.confirm",
		"im_bot_connections:"+conn.ID, "domain="+domain, "",
		map[string]any{"connection_id": conn.ID, "provider": "feishu", "domain": domain})
}
