package api

import (
	"context"
	"net/http"
	"strings"
	"sync"
	"time"

	"github.com/JulyZ0/chiron-desktop/internal/auth"
	"github.com/JulyZ0/chiron-desktop/internal/db"
	"github.com/JulyZ0/chiron-desktop/internal/engine"
	"github.com/JulyZ0/chiron-desktop/internal/id"
	"github.com/JulyZ0/chiron-desktop/internal/im"
	"github.com/JulyZ0/chiron-desktop/internal/im/dingtalk"
	"github.com/JulyZ0/chiron-desktop/internal/im/weixin"
)

// IMHandler 管理个人 IM 机器人连接（N15，单用户）。
//
// 连接只属于创建者：tenant_id/user_id 全部来自登录态，列表与删除都按二者过滤。
// 凭据写入即单向 —— 列表只回 has_secret，任何接口都不回传明文。
type IMHandler struct {
	store   *im.Store
	rt      *im.Runtime
	dataDir string
	// python 用于校验 Profile 绑定的工具/技能目录（与前端列表同一注册表）。
	python *engine.PythonClient
	// profileCatalogLoader 仅测试注入；nil 时走真实目录加载。
	profileCatalogLoader func(context.Context, *auth.Claims, *im.Profile) (*imProfileCatalog, error)

	mu       sync.Mutex
	weixinQR map[string]*weixinLogin
	// feishuReg 是飞书扫码创建应用的会话表（见 im_feishu_registration.go）。
	// 与 weixinQR 同锁：两者都是短期扫码状态，量小、无争用热点。
	feishuReg map[string]*feishuRegistrationState
}

type weixinLogin struct {
	session *weixin.LoginSession
	label   string
	config  im.ConnectionConfig
	userID  string
	tenant  int16
	expires time.Time
}

func NewIMHandler(store *im.Store, rt *im.Runtime, dataDir string) *IMHandler {
	return &IMHandler{
		store: store, rt: rt, dataDir: dataDir,
		// 网关在注册 IM 路由前已 SetShadowPythonClient，与模型/工具代理共用同一实例。
		python:    shadowPythonClient,
		weixinQR:  make(map[string]*weixinLogin),
		feishuReg: make(map[string]*feishuRegistrationState),
	}
}

func (h *IMHandler) RegisterRoutes(mux *http.ServeMux, authMW, rlMW routeMiddleware) {
	mux.Handle("GET /v1/im/connections", authMW(rlMW(http.HandlerFunc(h.List))))
	mux.Handle("POST /v1/im/connections", authMW(rlMW(http.HandlerFunc(h.Create))))
	mux.Handle("PATCH /v1/im/connections/{id}", authMW(rlMW(http.HandlerFunc(h.Update))))
	mux.Handle("DELETE /v1/im/connections/{id}", authMW(rlMW(http.HandlerFunc(h.Delete))))
	mux.Handle("POST /v1/im/connections/{id}/rotate", authMW(rlMW(http.HandlerFunc(h.Rotate))))
	mux.Handle("POST /v1/im/connections/{id}/bind-code", authMW(rlMW(http.HandlerFunc(h.BindCode))))
	mux.Handle("POST /v1/im/connections/{id}/unbind", authMW(rlMW(http.HandlerFunc(h.Unbind))))
	mux.Handle("POST /v1/im/connections/{id}/test", authMW(rlMW(http.HandlerFunc(h.Test))))
	mux.Handle("GET /v1/im/connections/{id}/chats", authMW(rlMW(http.HandlerFunc(h.Chats))))
	h.profileRoutes(mux, authMW, rlMW)
	mux.Handle("POST /v1/im/weixin/login/start", authMW(rlMW(http.HandlerFunc(h.WeixinLoginStart))))
	mux.Handle("POST /v1/im/weixin/login/poll", authMW(rlMW(http.HandlerFunc(h.WeixinLoginPoll))))
	// 飞书/Lark 扫码一键创建应用：start 拿二维码，poll 查授权结果。
	mux.Handle("POST /v1/im/feishu/registration/start", authMW(rlMW(http.HandlerFunc(h.FeishuRegisterStart))))
	mux.Handle("POST /v1/im/feishu/registration/poll", authMW(rlMW(http.HandlerFunc(h.FeishuRegisterPoll))))
}

type imConnectionView struct {
	ID               string              `json:"id"`
	Provider         string              `json:"provider"`
	Domain           string              `json:"domain"`
	Label            string              `json:"label"`
	Enabled          bool                `json:"enabled"`
	Status           string              `json:"status"`
	Config           im.ConnectionConfig `json:"config"`
	OwnerBound       bool                `json:"owner_bound"`
	OwnerDisplayName string              `json:"owner_display_name,omitempty"`
	BoundAt          string              `json:"bound_at,omitempty"`
	HasSecret        bool                `json:"has_secret"`
	LastError        string              `json:"last_error,omitempty"`
	LastConnectedAt  string              `json:"last_connected_at,omitempty"`
}

type imConnectionBody struct {
	Provider string              `json:"provider"`
	Domain   string              `json:"domain"`
	Label    string              `json:"label"`
	Enabled  *bool               `json:"enabled"`
	Config   im.ConnectionConfig `json:"config"`
	Secret   im.Secret           `json:"secret"`
}

func (h *IMHandler) List(w http.ResponseWriter, r *http.Request) {
	claims := auth.GetClaims(r.Context())
	if claims == nil {
		Unauthorized(w, ErrAuthRequired)
		return
	}
	conns, err := h.rt.Status(r.Context(), claims.TenantID, claims.UserID)
	if err != nil {
		logAndRespond(w, err, http.StatusInternalServerError, "list im connections failed")
		return
	}
	out := make([]imConnectionView, 0, len(conns))
	for _, c := range conns {
		out = append(out, imView(c))
	}
	OK(w, map[string]any{"connections": out})
}

func (h *IMHandler) Create(w http.ResponseWriter, r *http.Request) {
	claims := auth.GetClaims(r.Context())
	if claims == nil {
		Unauthorized(w, ErrAuthRequired)
		return
	}
	if claims.APIKey {
		Forbidden(w, "IM bot configuration requires interactive login")
		return
	}
	var body imConnectionBody
	if err := DecodeJSON(w, r, &body); err != nil {
		BadRequest(w, ErrInvalidReq)
		return
	}
	body.Provider = strings.ToLower(strings.TrimSpace(body.Provider))
	body.Domain = strings.ToLower(strings.TrimSpace(body.Domain))
	switch body.Provider {
	case "feishu":
		if body.Domain == "" {
			body.Domain = "feishu"
		}
		if body.Domain != "feishu" && body.Domain != "lark" {
			BadRequest(w, "domain must be feishu or lark")
			return
		}
		if strings.TrimSpace(body.Secret.AppSecret) == "" {
			BadRequest(w, "secret.app_secret is required")
			return
		}
		if body.Config.Mode == "" {
			body.Config.Mode = "websocket"
		}
	case "dingtalk":
		mode := strings.ToLower(strings.TrimSpace(body.Config.Mode))
		if mode == "" {
			mode = "stream"
		}
		if mode == "webhook" {
			// 钉钉自定义机器人：只需要 webhook 地址（+ 可选加签密钥），
			// 没有 AppKey/AppSecret，也没有入站消息。
			if strings.TrimSpace(body.Secret.WebhookURL) == "" {
				BadRequest(w, "secret.webhook_url is required")
				return
			}
			if err := dingtalk.ValidateWebhookURL(body.Secret.WebhookURL); err != nil {
				BadRequest(w, err.Error())
				return
			}
			body.Domain = "dingtalk"
			body.Config.Mode = "webhook"
			body.Config.ToolsMode = "ask"
			break
		}
		if strings.TrimSpace(body.Secret.ClientSecret) == "" {
			BadRequest(w, "secret.client_secret is required")
			return
		}
		body.Domain = "dingtalk"
		body.Config.Mode = "stream"
	case "qq":
		if strings.TrimSpace(body.Secret.AppSecret) == "" {
			BadRequest(w, "secret.app_secret is required")
			return
		}
		body.Domain = "qq"
		body.Config.Mode = "websocket"
	case "weixin":
		if strings.TrimSpace(body.Secret.Token) == "" {
			BadRequest(w, "secret.token is required")
			return
		}
		body.Domain = "weixin"
		body.Config.Mode = "polling"
	default:
		BadRequest(w, "provider is not implemented yet (feishu, dingtalk, qq, weixin)")
		return
	}
	webhookOnly := body.Provider == "dingtalk" && body.Config.Mode == "webhook"
	if strings.TrimSpace(body.Label) == "" || (strings.TrimSpace(body.Config.AppID) == "" && !webhookOnly) {
		BadRequest(w, "label and config.app_id are required")
		return
	}
	if body.Config.ToolsMode == "" {
		body.Config.ToolsMode = "ask"
	}
	enabled := true
	if body.Enabled != nil {
		enabled = *body.Enabled
	}
	cipher, err := h.store.EncryptSecret(body.Secret)
	if err != nil {
		InternalError(w, "encrypt secret failed")
		return
	}
	connID, err := id.UUID()
	if err != nil {
		InternalError(w, "generate id failed")
		return
	}
	conn := im.Connection{
		ID: connID, TenantID: claims.TenantID, UserID: claims.UserID,
		Provider: body.Provider, Domain: body.Domain, Label: strings.TrimSpace(body.Label),
		Enabled: enabled, Status: "disabled", SecretCipher: cipher,
		Config: body.Config,
	}
	if err := h.store.InsertConnection(r.Context(), conn); err != nil {
		BadRequest(w, "connection already exists or is invalid")
		return
	}
	profile, err := h.store.EnsureProfile(r.Context(), conn)
	if err != nil {
		_ = h.store.DeleteConnection(r.Context(), claims.TenantID, claims.UserID, conn.ID)
		InternalError(w, "create bot profile failed")
		return
	}
	conn.AgentID = profile.AgentID
	db.AuditLog(r.Context(), claims.UserID, claims.TenantID, "im.connection.create",
		"im_bot_connections:"+conn.ID, "provider="+conn.Provider+" domain="+conn.Domain,
		remoteIP(r), map[string]any{"connection_id": conn.ID, "provider": conn.Provider})
	if enabled {
		h.rt.StartConnection(r.Context(), conn)
	}
	OK(w, imView(conn))
}

func (h *IMHandler) Update(w http.ResponseWriter, r *http.Request) {
	claims, conn, ok := h.owned(w, r)
	if !ok {
		return
	}
	var body struct {
		Label   string               `json:"label"`
		Enabled *bool                `json:"enabled"`
		Config  *im.ConnectionConfig `json:"config"`
	}
	if err := DecodeJSON(w, r, &body); err != nil {
		BadRequest(w, ErrInvalidReq)
		return
	}
	if strings.TrimSpace(body.Label) != "" {
		conn.Label = strings.TrimSpace(body.Label)
	}
	if body.Enabled != nil {
		conn.Enabled = *body.Enabled
	}
	if body.Config != nil {
		conn.Config = *body.Config
	}
	if conn.Config.ToolsMode == "" {
		conn.Config.ToolsMode = "ask"
	}
	if err := h.store.UpdateConnection(r.Context(), claims.TenantID, claims.UserID, *conn); err != nil {
		InternalError(w, "update connection failed")
		return
	}
	if profile, err := h.store.LoadProfile(r.Context(), *conn); err == nil && profile != nil {
		if profile.Name != conn.Label {
			profile.Name = conn.Label
			_, _ = h.store.SaveProfile(r.Context(), *conn, *profile)
		}
	}
	h.rt.Reload(r.Context(), *conn)
	db.AuditLog(r.Context(), claims.UserID, claims.TenantID, "im.connection.update",
		"im_bot_connections:"+conn.ID, "", remoteIP(r), map[string]any{"connection_id": conn.ID})
	OK(w, imView(*conn))
}

func (h *IMHandler) Delete(w http.ResponseWriter, r *http.Request) {
	claims, conn, ok := h.owned(w, r)
	if !ok {
		return
	}
	if claims.APIKey {
		Forbidden(w, "IM bot configuration requires interactive login")
		return
	}
	h.rt.StopConnection(conn.ID)
	h.store.DeleteProfile(r.Context(), *conn)
	if err := h.store.DeleteConnection(r.Context(), claims.TenantID, claims.UserID, conn.ID); err != nil {
		InternalError(w, "delete connection failed")
		return
	}
	db.AuditLog(r.Context(), claims.UserID, claims.TenantID, "im.connection.delete",
		"im_bot_connections:"+conn.ID, "", remoteIP(r), map[string]any{"connection_id": conn.ID})
	OK(w, map[string]any{"deleted": true})
}

func (h *IMHandler) Rotate(w http.ResponseWriter, r *http.Request) {
	claims, conn, ok := h.owned(w, r)
	if !ok {
		return
	}
	if claims.APIKey {
		Forbidden(w, "IM bot configuration requires interactive login")
		return
	}
	var body struct {
		Secret im.Secret `json:"secret"`
	}
	if err := DecodeJSON(w, r, &body); err != nil {
		BadRequest(w, ErrInvalidReq)
		return
	}
	if conn.Provider == "feishu" && strings.TrimSpace(body.Secret.AppSecret) == "" {
		BadRequest(w, "secret.app_secret is required")
		return
	}
	if conn.Provider == "dingtalk" {
		if conn.Config.Mode == "webhook" {
			if strings.TrimSpace(body.Secret.WebhookURL) == "" {
				BadRequest(w, "secret.webhook_url is required")
				return
			}
			if err := dingtalk.ValidateWebhookURL(body.Secret.WebhookURL); err != nil {
				BadRequest(w, err.Error())
				return
			}
		} else if strings.TrimSpace(body.Secret.ClientSecret) == "" {
			BadRequest(w, "secret.client_secret is required")
			return
		}
	}
	if conn.Provider == "qq" && strings.TrimSpace(body.Secret.AppSecret) == "" {
		BadRequest(w, "secret.app_secret is required")
		return
	}
	if conn.Provider == "weixin" && strings.TrimSpace(body.Secret.Token) == "" {
		BadRequest(w, "secret.token is required")
		return
	}
	cipher, err := h.store.EncryptSecret(body.Secret)
	if err != nil {
		InternalError(w, "encrypt secret failed")
		return
	}
	if err := h.store.RotateSecret(r.Context(), claims.TenantID, claims.UserID, conn.ID, cipher); err != nil {
		InternalError(w, "rotate secret failed")
		return
	}
	conn.SecretCipher = cipher
	h.rt.Reload(r.Context(), *conn)
	OK(w, map[string]any{"rotated": true})
}

func (h *IMHandler) BindCode(w http.ResponseWriter, r *http.Request) {
	claims, conn, ok := h.owned(w, r)
	if !ok {
		return
	}
	code, expires := h.rt.IssueBindCode(conn.ID, claims.UserID)
	OK(w, map[string]any{
		"code": code, "expires_at": expires.UTC().Format(time.RFC3339),
		"instruction": "在 IM 中给机器人发送 /bind " + code,
	})
}

func (h *IMHandler) Unbind(w http.ResponseWriter, r *http.Request) {
	claims, conn, ok := h.owned(w, r)
	if !ok {
		return
	}
	if err := h.store.ClearOwner(r.Context(), claims.TenantID, claims.UserID, conn.ID); err != nil {
		InternalError(w, "unbind failed")
		return
	}
	h.rt.ClearOwner(conn.ID)
	OK(w, map[string]any{"unbound": true})
}

func (h *IMHandler) Test(w http.ResponseWriter, r *http.Request) {
	_, conn, ok := h.owned(w, r)
	if !ok {
		return
	}
	if err := h.rt.SendTest(r.Context(), conn.ID, "Chiron 连接测试：如果你看到这条消息，说明机器人已连通。"); err != nil {
		BadRequest(w, err.Error())
		return
	}
	OK(w, map[string]any{"sent": true})
}

func (h *IMHandler) Chats(w http.ResponseWriter, r *http.Request) {
	claims, conn, ok := h.owned(w, r)
	if !ok {
		return
	}
	chats, err := h.store.ListChats(r.Context(), claims.TenantID, claims.UserID, conn.ID)
	if err != nil {
		InternalError(w, "list chats failed")
		return
	}
	OK(w, map[string]any{"chats": chats})
}

func (h *IMHandler) WeixinLoginStart(w http.ResponseWriter, r *http.Request) {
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
		Config im.ConnectionConfig `json:"config"`
	}
	if err := DecodeJSON(w, r, &body); err != nil {
		BadRequest(w, ErrInvalidReq)
		return
	}
	if strings.TrimSpace(body.Label) == "" {
		body.Label = "微信"
	}
	weixin.SetDataRoot(h.dataDir)
	session, err := weixin.StartLogin(r.Context())
	if err != nil {
		BadRequest(w, "微信扫码登录启动失败："+err.Error())
		return
	}
	key, err := id.UUID()
	if err != nil {
		InternalError(w, "generate id failed")
		return
	}
	if body.Config.ToolsMode == "" {
		body.Config.ToolsMode = "ask"
	}
	h.mu.Lock()
	h.weixinQR[key] = &weixinLogin{
		session: session, label: strings.TrimSpace(body.Label), config: body.Config,
		userID: claims.UserID, tenant: claims.TenantID,
		expires: time.Now().Add(8 * time.Minute),
	}
	h.mu.Unlock()
	OK(w, map[string]any{
		"session_key": key, "qrcode": session.QRCode, "qr_url": session.QRCodeURL,
		"expires_at": time.Now().Add(8 * time.Minute).UTC().Format(time.RFC3339),
	})
}

func (h *IMHandler) WeixinLoginPoll(w http.ResponseWriter, r *http.Request) {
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
	pending := h.weixinQR[body.SessionKey]
	h.mu.Unlock()
	if pending == nil || pending.userID != claims.UserID || time.Now().After(pending.expires) {
		BadRequest(w, "扫码会话已过期，请重新生成二维码")
		return
	}
	result, status, err := weixin.PollLogin(r.Context(), pending.session)
	if err != nil {
		h.mu.Lock()
		delete(h.weixinQR, body.SessionKey)
		h.mu.Unlock()
		OK(w, map[string]any{"status": "error", "error": err.Error()})
		return
	}
	if result == nil {
		OK(w, map[string]any{"status": status})
		return
	}
	secret := im.Secret{Token: result.Token, BaseURL: result.BaseURL, AccountID: result.AccountID}
	cipher, err := h.store.EncryptSecret(secret)
	if err != nil {
		InternalError(w, "encrypt secret failed")
		return
	}
	connID, err := id.UUID()
	if err != nil {
		InternalError(w, "generate id failed")
		return
	}
	conn := im.Connection{
		ID: connID, TenantID: pending.tenant, UserID: pending.userID,
		Provider: "weixin", Domain: "weixin", Label: pending.label,
		Enabled: true, Status: "disabled", SecretCipher: cipher, Config: pending.config,
	}
	conn.Config.AppID = ""
	conn.Config.Mode = "polling"
	if err := h.store.InsertConnection(r.Context(), conn); err != nil {
		BadRequest(w, "connection already exists or is invalid")
		return
	}
	if profile, err := h.store.EnsureProfile(r.Context(), conn); err != nil {
		_ = h.store.DeleteConnection(r.Context(), pending.tenant, pending.userID, conn.ID)
		InternalError(w, "create bot profile failed")
		return
	} else {
		conn.AgentID = profile.AgentID
	}
	h.mu.Lock()
	delete(h.weixinQR, body.SessionKey)
	h.mu.Unlock()
	h.rt.StartConnection(r.Context(), conn)
	OK(w, map[string]any{"status": "confirmed", "connection": imView(conn)})
}

func (h *IMHandler) owned(w http.ResponseWriter, r *http.Request) (*auth.Claims, *im.Connection, bool) {
	claims := auth.GetClaims(r.Context())
	if claims == nil {
		Unauthorized(w, ErrAuthRequired)
		return nil, nil, false
	}
	conn, err := h.store.GetConnection(r.Context(), claims.TenantID, claims.UserID, r.PathValue("id"))
	if err != nil || conn == nil {
		JSONWithCode(w, http.StatusNotFound, CodeIMConnectionNotFound, nil, "IM connection not found")
		return nil, nil, false
	}
	return claims, conn, true
}

func imView(c im.Connection) imConnectionView {
	view := imConnectionView{
		ID: c.ID, Provider: c.Provider, Domain: c.Domain, Label: c.Label,
		Enabled: c.Enabled, Status: c.Status, Config: c.Config,
		OwnerBound: c.OwnerRemoteID != "", OwnerDisplayName: c.OwnerDisplayName,
		HasSecret: c.SecretCipher != "", LastError: c.LastError,
	}
	if c.BoundAt != nil {
		view.BoundAt = c.BoundAt.UTC().Format(time.RFC3339)
	}
	if c.LastConnectedAt != nil {
		view.LastConnectedAt = c.LastConnectedAt.UTC().Format(time.RFC3339)
	}
	return view
}
