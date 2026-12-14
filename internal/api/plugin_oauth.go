package api

// ── #10：MCP OAuth 授权的网关侧 ─────────────────────────────────────────────
//
// 分工：
//   * Python（app/mcp/oauth.py + oauth_flow.py）持有 PKCE、token 交换与加密存储；
//   * 网关负责**归属**与**浏览器可见的那一跳**：`state → 用户/插件` 的映射、
//     公开回调端点、以及把 token 状态翻给前端。
//
// 两个概念必须分清（错误信息里也说清）：
//   1. 「授权插件执行」（approved）——用户同意这台机器上运行该 server；
//   2. 「OAuth 授权」（oauth）——server 的远端要求走 OAuth，需要浏览器同意一次。
//
// 回调端点**不能**要求 Bearer：浏览器从第三方跳回来时带不了请求头。它由一次性的
// `state` 认证 —— `state` 只在这里生成、10 分钟过期、用后即删。

import (
	"encoding/json"
	"errors"
	"fmt"
	"html"
	"log/slog"
	"net/http"
	"net/url"
	"os"
	"path/filepath"
	"strings"
	"time"

	"github.com/JulyZ0/chiron-desktop/internal/engine"
)

// PluginOAuth 是插件的 OAuth 客户端配置（插件级，不是全局配置）。
//
// 每个 MCP server 的授权服务器不同、client 注册也不同，所以这些字段属于插件条目。
// ClientSecret 与 Env 同等按**敏感**对待：列表脱敏 + 计入审批摘要。
type PluginOAuth struct {
	ClientID string `json:"client_id,omitempty"`
	// ClientSecret 仅供「机密客户端」使用；公共客户端（PKCE）留空。
	ClientSecret string `json:"client_secret,omitempty"`
	Scopes       string `json:"scopes,omitempty"`
	// RedirectURI 一般留空（由 PUBLIC_BASE_URL 推导）；仅在反向代理改写路径时才需要。
	RedirectURI string `json:"redirect_uri,omitempty"`
}

// oauthStateTTL 与 Python 侧 PENDING_TTL_SECONDS 对齐（10 分钟）。
const oauthStateTTL = 10 * time.Minute

// normalizePluginOAuth 把「四个字段全空」归并为 nil，并统一 trim / scope 归一化。
//
// 为什么归并成 nil：`plugins.json` 是长期存续的文件，前端每次保存若都回传一个
// `{}`，文件里会堆满空对象；而归并后「有没有配 OAuth」在磁盘上只有一个表示。
func normalizePluginOAuth(in *PluginOAuth) *PluginOAuth {
	if in == nil {
		return nil
	}
	out := &PluginOAuth{
		ClientID:     strings.TrimSpace(in.ClientID),
		ClientSecret: strings.TrimSpace(in.ClientSecret),
		Scopes:       normalizeScopes(in.Scopes),
		RedirectURI:  strings.TrimSpace(in.RedirectURI),
	}
	if out.ClientID == "" && out.ClientSecret == "" && out.Scopes == "" && out.RedirectURI == "" {
		return nil
	}
	return out
}

// validatePluginOAuth 校验 OAuth 配置与传输方式的组合。
//
// 规则：
//   - OAuth 只对 http_sse 有意义（stdio 的本地进程不走远端授权）；
//   - 没有 client_id 却有 client_secret / scopes，是"填了一半"的配置，写入时就说清楚；
//   - redirect_uri 若手填，必须是 http/https 绝对地址（回调要靠浏览器打开）。
func validatePluginOAuth(in *PluginOAuth, transport string) error {
	o := normalizePluginOAuth(in)
	if o == nil {
		return nil
	}
	t := strings.TrimSpace(transport)
	if t == "" {
		t = TransportStdio
	}
	if t != TransportHTTPSSE {
		return fmt.Errorf("oauth is only valid for %s transport", TransportHTTPSSE)
	}
	if o.ClientID == "" && (o.ClientSecret != "" || o.Scopes != "") {
		return fmt.Errorf("oauth.client_id is required when oauth.client_secret or oauth.scopes is set")
	}
	if o.RedirectURI != "" {
		if err := validatePluginURL(o.RedirectURI); err != nil {
			return fmt.Errorf("oauth.redirect_uri: %v", err)
		}
	}
	return nil
}

// oauthPendingEntry 是 `state` 与归属的映射。**不含 token 与 code_verifier**。
type oauthPendingEntry struct {
	UserID    string `json:"user_id"`
	Name      string `json:"name"`
	ExpiresAt int64  `json:"expires_at"`
}

func (h *PluginHandler) oauthStatePath() string {
	return filepath.Join(h.dataDir, "oauth_state.json")
}

func (h *PluginHandler) readOAuthStates() map[string]oauthPendingEntry {
	data, err := os.ReadFile(h.oauthStatePath())
	if err != nil {
		return map[string]oauthPendingEntry{}
	}
	var out map[string]oauthPendingEntry
	if json.Unmarshal(data, &out) != nil || out == nil {
		return map[string]oauthPendingEntry{}
	}
	return out
}

func (h *PluginHandler) writeOAuthStates(states map[string]oauthPendingEntry) error {
	if err := os.MkdirAll(h.dataDir, 0o700); err != nil {
		return err
	}
	encoded, err := json.Marshal(states)
	if err != nil {
		return err
	}
	tmp := h.oauthStatePath() + ".tmp"
	if err := os.WriteFile(tmp, encoded, 0o600); err != nil {
		return err
	}
	return os.Rename(tmp, h.oauthStatePath())
}

// putOAuthStateFile / takeOAuthStateFile 是**文件后端**的实现，共用 h.mu（与
// plugins.json 的读写同一把锁），顺带清理过期项：用户点了授权却不回跳是常态，
// 不清会无限增长。多副本部署下由 Redis 后端替代（见 plugin_oauth_state.go）。
func (h *PluginHandler) putOAuthStateFile(state string, entry oauthPendingEntry) error {
	h.mu.Lock()
	defer h.mu.Unlock()
	states := h.readOAuthStates()
	now := time.Now().Unix()
	for k, v := range states {
		if v.ExpiresAt <= now {
			delete(states, k)
		}
	}
	states[state] = entry
	return h.writeOAuthStates(states)
}

func (h *PluginHandler) takeOAuthStateFile(state string) (oauthPendingEntry, bool) {
	h.mu.Lock()
	defer h.mu.Unlock()
	states := h.readOAuthStates()
	entry, ok := states[state]
	if !ok {
		return oauthPendingEntry{}, false
	}
	delete(states, state)
	if err := h.writeOAuthStates(states); err != nil {
		slog.Warn("mcp oauth: failed to persist state store", "error", err)
	}
	if entry.ExpiresAt <= time.Now().Unix() {
		return oauthPendingEntry{}, false
	}
	return entry, true
}

// oauthRedirectURI 推导回调地址。回调必须落在**本服务可达**的地址上：
// 桌面默认 127.0.0.1，部署方可用 PUBLIC_BASE_URL 指定公网域名。
func (h *PluginHandler) oauthRedirectURI(p MCPPlugin) string {
	if p.OAuth != nil && strings.TrimSpace(p.OAuth.RedirectURI) != "" {
		return strings.TrimSpace(p.OAuth.RedirectURI)
	}
	base := strings.TrimSpace(h.cfg.PublicBaseURL)
	if base == "" {
		port := strings.TrimSpace(h.cfg.Port)
		if port == "" {
			port = "8080"
		}
		base = "http://127.0.0.1:" + port
	}
	return strings.TrimRight(base, "/") + "/v1/plugins/oauth/callback"
}

type pyOAuthBeginResp struct {
	AuthorizeURL string `json:"authorize_url"`
	State        string `json:"state"`
}

type pyOAuthStatusResp struct {
	Authorized bool    `json:"authorized"`
	Scope      string  `json:"scope"`
	ExpiresAt  float64 `json:"expires_at"`
	Expired    bool    `json:"expired"`
}

// BeginOAuth 生成授权 URL。前置条件是**执行已授权**：没同意运行这个 server 之前，
// 不该先替它去第三方换凭据。
func (h *PluginHandler) BeginOAuth(w http.ResponseWriter, r *http.Request) {
	userID := h.resolveUser(r)
	// 与 List/Install/Update 一致：authMW 正常会拦住未登录请求，但这里再挡一次 ——
	// resolveUser 返回空串时 `userPluginPath` 会退化成 `unknown` 用户目录。
	if userID == "" {
		Unauthorized(w, ErrAuthRequired)
		return
	}
	name := r.PathValue("name")
	plugins, err := h.readPlugins(userID)
	if err != nil && !errors.Is(err, os.ErrNotExist) {
		writeJSON(w, http.StatusInternalServerError, map[string]string{"error": "读取插件配置失败"})
		return
	}
	idx := -1
	for i := range plugins {
		if plugins[i].Name == name {
			idx = i
			break
		}
	}
	if idx < 0 {
		writeJSON(w, http.StatusNotFound, map[string]string{"error": "插件不存在"})
		return
	}
	plugin := plugins[idx]
	if transportOf(plugin) != TransportHTTPSSE {
		writeJSON(w, http.StatusBadRequest, map[string]string{"error": "只有 http_sse 传输的插件需要 OAuth 授权"})
		return
	}
	if !pluginApprovedFor(plugin) {
		writeJSON(w, http.StatusConflict, map[string]string{"error": "请先在该插件卡片上点「授权」确认运行它，再发起 OAuth 授权"})
		return
	}
	if plugin.OAuth == nil || strings.TrimSpace(plugin.OAuth.ClientID) == "" {
		writeJSON(w, http.StatusBadRequest, map[string]string{"error": "该插件未配置 OAuth client_id"})
		return
	}
	if h.python == nil {
		writeJSON(w, http.StatusServiceUnavailable, map[string]string{"error": "引擎未就绪"})
		return
	}
	req := map[string]any{
		"user_id":      userID,
		"server_name":  plugin.Name,
		"server_url":   plugin.URL,
		"client_id":    strings.TrimSpace(plugin.OAuth.ClientID),
		"redirect_uri": h.oauthRedirectURI(plugin),
		"scopes":       strings.TrimSpace(plugin.OAuth.Scopes),
	}
	var out pyOAuthBeginResp
	if err := h.python.PostJSON(r.Context(), "/v1/internal/mcp-oauth/begin", req, &out); err != nil {
		writeJSON(w, http.StatusBadGateway, map[string]string{"error": oauthUpstreamMessage(err)})
		return
	}
	if out.AuthorizeURL == "" || out.State == "" {
		writeJSON(w, http.StatusBadGateway, map[string]string{"error": "授权服务器未返回可用的授权地址"})
		return
	}
	if err := h.putOAuthState(out.State, oauthPendingEntry{
		UserID:    userID,
		Name:      plugin.Name,
		ExpiresAt: time.Now().Add(oauthStateTTL).Unix(),
	}); err != nil {
		writeJSON(w, http.StatusInternalServerError, map[string]string{"error": "保存授权状态失败"})
		return
	}
	// 不回传 state 的日志；前端只需要地址。
	writeJSON(w, http.StatusOK, map[string]string{"authorize_url": out.AuthorizeURL})
}

// OAuthCallback 是**公开**端点（无 Bearer）：由一次性 state 认证。
//
// 返回一页**自包含 HTML**，而不是 302 回前端：桌面端用 `file://` 打开构建产物
// （hash 路由），网关根路径在没有 `CHIRON_WEB_ROOT` 时根本没有页面可跳；跳过去
// 只会让用户看到 404，还以为授权失败。这一页只陈述结果，用户回到应用后由前端
// 轮询/刷新 `oauth/status` 拿到真实状态。
func (h *PluginHandler) OAuthCallback(w http.ResponseWriter, r *http.Request) {
	state := strings.TrimSpace(r.URL.Query().Get("state"))
	code := strings.TrimSpace(r.URL.Query().Get("code"))
	if state == "" || code == "" {
		writeOAuthResultPage(w, http.StatusBadRequest, false, "授权回调缺少参数")
		return
	}
	entry, ok := h.takeOAuthState(state)
	if !ok {
		writeOAuthResultPage(w, http.StatusBadRequest, false, "授权状态不存在或已过期，请回到应用中重新发起授权")
		return
	}
	if h.python == nil {
		writeOAuthResultPage(w, http.StatusServiceUnavailable, false, "引擎未就绪，请稍后重试")
		return
	}
	var out struct {
		Server string `json:"server"`
		Scope  string `json:"scope"`
	}
	err := h.python.PostJSON(r.Context(), "/v1/internal/mcp-oauth/complete", map[string]string{
		"user_id": entry.UserID,
		"state":   state,
		"code":    code,
	}, &out)
	if err != nil {
		slog.Warn("mcp oauth: callback exchange failed", "server", entry.Name, "error", err)
		writeOAuthResultPage(w, http.StatusBadGateway, false, "授权未完成："+oauthUpstreamMessage(err))
		return
	}
	writeOAuthResultPage(w, http.StatusOK, true, "「"+entry.Name+"」授权完成，可以关闭此页面并回到应用")
}

// writeOAuthResultPage 输出一个最小结果页。
//
// 所有动态内容过 `html.EscapeString`：`entry.Name` 来自用户配置的插件名，
// 直接拼进 HTML 就是一个存储型 XSS。
func writeOAuthResultPage(w http.ResponseWriter, status int, ok bool, msg string) {
	title, color := "授权失败", "#d4380d"
	if ok {
		title, color = "授权成功", "#389e0d"
	}
	w.Header().Set("Content-Type", "text/html; charset=utf-8")
	w.Header().Set("Cache-Control", "no-store")
	w.WriteHeader(status)
	_, _ = w.Write([]byte(`<!doctype html><html lang="zh-CN"><head><meta charset="utf-8">` +
		`<meta name="viewport" content="width=device-width,initial-scale=1">` +
		`<title>` + html.EscapeString(title) + `</title></head>` +
		`<body style="margin:0;font-family:system-ui,-apple-system,'Segoe UI',sans-serif;` +
		`display:flex;min-height:100vh;align-items:center;justify-content:center;background:#f5f5f5">` +
		`<div style="background:#fff;border-radius:12px;padding:40px 48px;max-width:520px;` +
		`box-shadow:0 2px 12px rgba(0,0,0,.08);text-align:center">` +
		`<div style="font-size:20px;font-weight:600;color:` + color + `">` + html.EscapeString(title) + `</div>` +
		`<p style="margin:16px 0 0;color:#555;line-height:1.6">` + html.EscapeString(msg) + `</p>` +
		`</div></body></html>`))
}

// OAuthStatus 返回授权状态（不含任何 token 字段）。
func (h *PluginHandler) OAuthStatus(w http.ResponseWriter, r *http.Request) {
	userID := h.resolveUser(r)
	if userID == "" {
		Unauthorized(w, ErrAuthRequired)
		return
	}
	name := r.PathValue("name")
	if h.python == nil {
		writeJSON(w, http.StatusServiceUnavailable, map[string]string{"error": "引擎未就绪"})
		return
	}
	path := "/v1/internal/mcp-oauth/status?user_id=" + url.QueryEscape(userID) +
		"&server_name=" + url.QueryEscape(name)
	var out pyOAuthStatusResp
	if err := h.python.GetJSON(r.Context(), path, &out); err != nil {
		writeJSON(w, http.StatusBadGateway, map[string]string{"error": oauthUpstreamMessage(err)})
		return
	}
	writeJSON(w, http.StatusOK, out)
}

// RevokeOAuth 撤销授权：引擎会先尽力在授权服务器上按 RFC 7009 撤销，再删本地 token。
// 返回值里的 `remote` 区分三态（revoked / local_only / remote_failed）——
// 远端失败时本地仍已删除，前端据此提示用户「第三方侧可能仍需手动撤销」。
func (h *PluginHandler) RevokeOAuth(w http.ResponseWriter, r *http.Request) {
	userID := h.resolveUser(r)
	if userID == "" {
		Unauthorized(w, ErrAuthRequired)
		return
	}
	name := r.PathValue("name")
	if h.python == nil {
		writeJSON(w, http.StatusServiceUnavailable, map[string]string{"error": "引擎未就绪"})
		return
	}
	path := "/v1/internal/mcp-oauth/" + url.PathEscape(name) + "?user_id=" + url.QueryEscape(userID)
	var out map[string]any
	if err := h.python.DeleteJSON(r.Context(), path, &out); err != nil {
		writeJSON(w, http.StatusBadGateway, map[string]string{"error": oauthUpstreamMessage(err)})
		return
	}
	writeJSON(w, http.StatusOK, out)
}

// oauthUpstreamMessage 把引擎错误翻成可展示的提示。
// 用 `errors.As` 取 UpstreamError 的 body：那里面是 FastAPI 的 `{"detail": ...}`，
// 正是用户需要看到的原因（例如"未发现授权服务器元数据"）。
func oauthUpstreamMessage(err error) string {
	var upstream *engine.UpstreamError
	if errors.As(err, &upstream) {
		var payload struct {
			Detail string `json:"detail"`
		}
		if json.Unmarshal([]byte(upstream.Body), &payload) == nil && payload.Detail != "" {
			return payload.Detail
		}
		if upstream.Status == http.StatusNotFound {
			return "引擎不支持 MCP OAuth 授权（版本过旧）"
		}
	}
	return "引擎侧授权失败，请查看日志"
}
