package api

import (
	"encoding/json"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"

	"github.com/JulyZ0/chiron-desktop/config"
	"github.com/JulyZ0/chiron-desktop/internal/auth"
	"github.com/JulyZ0/chiron-desktop/internal/engine"
)

// ── #10 MCP OAuth 网关侧：state 归属映射与公开回调 ───────────────────────────
//
// 这里钉住四件事（都是"看起来能跑、出事时才发现"的那类）：
//
//  1. 回调端点**不需要** Bearer（浏览器跳回来带不了头），认证靠一次性 state；
//  2. state **用后即删**（重放同一 state 必须失败）；
//  3. state 过期后拒绝（10 分钟 TTL）；
//  4. 未完成「授权执行」的插件不能发起 OAuth（顺序错了等于替未同意的 server 换凭据）。

// oauthTestEnv 是一个装了假引擎的插件 handler。
type oauthTestEnv struct {
	h       *PluginHandler
	dir     string
	py      *httptest.Server
	seen    []string // 假引擎收到的路径
	payload []map[string]string
}

func newOAuthTestEnv(t *testing.T, plugins ...MCPPlugin) *oauthTestEnv {
	t.Helper()
	dir := t.TempDir()
	env := &oauthTestEnv{dir: dir}

	env.py = httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		env.seen = append(env.seen, r.URL.Path)
		var body map[string]string
		_ = json.NewDecoder(r.Body).Decode(&body)
		env.payload = append(env.payload, body)
		w.Header().Set("Content-Type", "application/json")
		switch {
		case strings.HasSuffix(r.URL.Path, "/begin"):
			_, _ = w.Write([]byte(`{"authorize_url":"https://as.example.com/authorize?state=st-1","state":"st-1"}`))
		case strings.HasSuffix(r.URL.Path, "/complete"):
			_, _ = w.Write([]byte(`{"server":"remote","scope":"mcp.read"}`))
		case strings.HasSuffix(r.URL.Path, "/status"):
			_, _ = w.Write([]byte(`{"authorized":true,"scope":"mcp.read","expires_at":0,"expired":false}`))
		default: // DELETE /v1/internal/mcp-oauth/{name}
			_, _ = w.Write([]byte(`{"revoked":true}`))
		}
	}))
	t.Cleanup(env.py.Close)

	cfg := &config.Config{PluginDataDir: dir, PublicBaseURL: "http://127.0.0.1:9999"}
	env.h = NewPluginHandler(cfg, nil, engine.NewPythonClient(env.py.URL))

	if len(plugins) > 0 {
		pf := pluginsFile{MCPServers: plugins, CommandsEnabled: true}
		if err := env.h.savePluginsFile("u1", pf); err != nil {
			t.Fatalf("写 plugins.json 失败：%v", err)
		}
	}
	return env
}

func (e *oauthTestEnv) do(t *testing.T, method, target string, withUser bool) *httptest.ResponseRecorder {
	t.Helper()
	req := httptest.NewRequest(method, target, nil)
	if withUser {
		req = req.WithContext(auth.WithClaims(req.Context(), &auth.Claims{UserID: "u1"}))
	}
	rec := httptest.NewRecorder()
	switch {
	case strings.Contains(target, "/oauth/begin"):
		req.SetPathValue("name", "remote")
		e.h.BeginOAuth(rec, req)
	case strings.Contains(target, "/oauth/callback"):
		e.h.OAuthCallback(rec, req)
	case strings.Contains(target, "/oauth/status"):
		req.SetPathValue("name", "remote")
		e.h.OAuthStatus(rec, req)
	case strings.HasSuffix(target, "/oauth"):
		req.SetPathValue("name", "remote")
		e.h.RevokeOAuth(rec, req)
	default:
		t.Fatalf("未覆盖的路径 %s", target)
	}
	return rec
}

// approvedHTTPPlugin 是一个「已批准执行」的 http_sse 插件，带 OAuth client_id。
func approvedHTTPPlugin() MCPPlugin {
	p := MCPPlugin{
		Name: "remote", Transport: TransportHTTPSSE, URL: "https://mcp.example.com/mcp",
		Status: "active", OAuth: &PluginOAuth{ClientID: "chiron"},
	}
	p.Approved = true
	p.ApprovalDigest = pluginApprovalDigest(p)
	return p
}

func TestOAuthBeginRequiresApproval(t *testing.T) {
	p := MCPPlugin{ // 未 approved
		Name: "remote", Transport: TransportHTTPSSE, URL: "https://mcp.example.com/mcp",
		Status: "active", OAuth: &PluginOAuth{ClientID: "chiron"},
	}
	env := newOAuthTestEnv(t, p)
	rec := env.do(t, http.MethodPost, "/v1/plugins/remote/oauth/begin", true)
	if rec.Code != http.StatusConflict {
		t.Fatalf("未授权执行时应 409，得到 %d：%s", rec.Code, rec.Body.String())
	}
	if len(env.seen) != 0 {
		t.Fatalf("未授权时不该调用引擎，实际调用：%v", env.seen)
	}
}

func TestOAuthBeginRejectsStdioPlugin(t *testing.T) {
	p := MCPPlugin{Name: "remote", Command: "node", Status: "active"}
	p.Approved = true
	p.ApprovalDigest = pluginApprovalDigest(p)
	env := newOAuthTestEnv(t, p)
	rec := env.do(t, http.MethodPost, "/v1/plugins/remote/oauth/begin", true)
	if rec.Code != http.StatusBadRequest {
		t.Fatalf("stdio 插件应 400，得到 %d：%s", rec.Code, rec.Body.String())
	}
}

func TestOAuthBeginStoresStateAndHidesIt(t *testing.T) {
	env := newOAuthTestEnv(t, approvedHTTPPlugin())
	rec := env.do(t, http.MethodPost, "/v1/plugins/remote/oauth/begin", true)
	if rec.Code != http.StatusOK {
		t.Fatalf("应 200，得到 %d：%s", rec.Code, rec.Body.String())
	}
	var out map[string]string
	if err := json.Unmarshal(rec.Body.Bytes(), &out); err != nil {
		t.Fatalf("响应不是 JSON：%v", err)
	}
	if !strings.HasPrefix(out["authorize_url"], "https://as.example.com/authorize") {
		t.Fatalf("应回传授权地址，得到 %q", out["authorize_url"])
	}
	if _, leaked := out["state"]; leaked {
		t.Fatal("state 是一次性凭据，不该回传前端")
	}
	// 落点事实：state → (user, plugin) 已持久化，且不含 token/verifier。
	raw, err := os.ReadFile(filepath.Join(env.dir, "oauth_state.json"))
	if err != nil {
		t.Fatalf("state 未落盘：%v", err)
	}
	if !strings.Contains(string(raw), "st-1") || !strings.Contains(string(raw), `"u1"`) {
		t.Fatalf("state 文件内容不符：%s", raw)
	}
	// redirect_uri 由 PUBLIC_BASE_URL 推导。
	last := env.payload[len(env.payload)-1]
	if got := last["redirect_uri"]; got != "http://127.0.0.1:9999/v1/plugins/oauth/callback" {
		t.Fatalf("redirect_uri 推导错误：%q", got)
	}
}

func TestOAuthCallbackIsPublicAndOneShot(t *testing.T) {
	env := newOAuthTestEnv(t, approvedHTTPPlugin())
	env.do(t, http.MethodPost, "/v1/plugins/remote/oauth/begin", true)

	// **不带** claims：回调必须无需登录即可完成。
	rec := env.do(t, http.MethodGet, "/v1/plugins/oauth/callback?state=st-1&code=c1", false)
	if rec.Code != http.StatusOK {
		t.Fatalf("成功回调应 200，得到 %d：%s", rec.Code, rec.Body.String())
	}
	if ct := rec.Header().Get("Content-Type"); !strings.Contains(ct, "text/html") {
		t.Fatalf("回调应返回 HTML 结果页，得到 Content-Type=%q", ct)
	}
	if !strings.Contains(rec.Body.String(), "授权成功") {
		t.Fatalf("成功页应说明结果，实际：%s", rec.Body.String())
	}

	// 重放同一 state：必须失败。
	rec2 := env.do(t, http.MethodGet, "/v1/plugins/oauth/callback?state=st-1&code=c2", false)
	if rec2.Code != http.StatusBadRequest {
		t.Fatalf("state 重放必须失败，得到 %d", rec2.Code)
	}
	if !strings.Contains(rec2.Body.String(), "授权失败") {
		t.Fatalf("失败页应说明结果，实际：%s", rec2.Body.String())
	}
}

func TestOAuthCallbackRejectsExpiredState(t *testing.T) {
	env := newOAuthTestEnv(t, approvedHTTPPlugin())
	if err := env.h.putOAuthState("old", oauthPendingEntry{
		UserID: "u1", Name: "remote", ExpiresAt: time.Now().Add(-time.Minute).Unix(),
	}); err != nil {
		t.Fatalf("写 state 失败：%v", err)
	}
	rec := env.do(t, http.MethodGet, "/v1/plugins/oauth/callback?state=old&code=c1", false)
	if rec.Code != http.StatusBadRequest {
		t.Fatalf("过期 state 必须失败，得到 %d", rec.Code)
	}
	if len(env.seen) != 0 {
		t.Fatalf("过期 state 不该调用引擎，实际：%v", env.seen)
	}
}

// 插件名会拼进结果页，必须转义 —— 否则插件名就是一条存储型 XSS。
func TestOAuthCallbackEscapesPluginName(t *testing.T) {
	p := approvedHTTPPlugin()
	p.Name = "<img src=x onerror=alert(1)>"
	env := newOAuthTestEnv(t, p)
	if err := env.h.putOAuthState("st-x", oauthPendingEntry{
		UserID: "u1", Name: p.Name, ExpiresAt: time.Now().Add(time.Minute).Unix(),
	}); err != nil {
		t.Fatalf("写 state 失败：%v", err)
	}
	req := httptest.NewRequest(http.MethodGet, "/v1/plugins/oauth/callback?state=st-x&code=c1", nil)
	rec := httptest.NewRecorder()
	env.h.OAuthCallback(rec, req)
	if strings.Contains(rec.Body.String(), "<img src=x") {
		t.Fatalf("插件名未转义：%s", rec.Body.String())
	}
	if !strings.Contains(rec.Body.String(), "&lt;img") {
		t.Fatalf("应输出转义后的插件名：%s", rec.Body.String())
	}
}

func TestOAuthStatusAndRevokeReachEngine(t *testing.T) {
	env := newOAuthTestEnv(t, approvedHTTPPlugin())

	rec := env.do(t, http.MethodGet, "/v1/plugins/remote/oauth/status", true)
	if rec.Code != http.StatusOK {
		t.Fatalf("status 应 200，得到 %d：%s", rec.Code, rec.Body.String())
	}
	if rec := env.do(t, http.MethodDelete, "/v1/plugins/remote/oauth", true); rec.Code != http.StatusOK {
		t.Fatalf("revoke 应 200，得到 %d：%s", rec.Code, rec.Body.String())
	}
	if len(env.seen) != 2 {
		t.Fatalf("应各调用引擎一次，实际：%v", env.seen)
	}
}

// ── 配置面：oauth 字段的校验、脱敏与审批绑定 ───────────────────────────────

func TestValidatePluginOAuth(t *testing.T) {
	cases := []struct {
		name      string
		oauth     *PluginOAuth
		transport string
		wantErr   string
	}{
		{name: "未配置", oauth: nil},
		{name: "全空归一化为无", oauth: &PluginOAuth{}, transport: TransportHTTPSSE},
		{name: "正常", oauth: &PluginOAuth{ClientID: "chiron"}, transport: TransportHTTPSSE},
		{
			name: "stdio 不允许", transport: TransportStdio,
			oauth: &PluginOAuth{ClientID: "chiron"}, wantErr: "only valid for http_sse",
		},
		{
			name: "缺 client_id 却给了 scopes", transport: TransportHTTPSSE,
			oauth: &PluginOAuth{Scopes: "mcp.read"}, wantErr: "client_id is required",
		},
		{
			name: "redirect_uri 非法", transport: TransportHTTPSSE,
			oauth:   &PluginOAuth{ClientID: "x", RedirectURI: "javascript:alert(1)"},
			wantErr: "redirect_uri",
		},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			err := validatePluginOAuth(tc.oauth, tc.transport)
			if tc.wantErr == "" {
				if err != nil {
					t.Fatalf("不应报错：%v", err)
				}
				return
			}
			if err == nil || !strings.Contains(err.Error(), tc.wantErr) {
				t.Fatalf("期望包含 %q 的错误，得到 %v", tc.wantErr, err)
			}
		})
	}
}

func TestOAuthConfigChangesInvalidateApproval(t *testing.T) {
	p := approvedHTTPPlugin()
	if !pluginApprovedFor(p) {
		t.Fatal("基线插件应处于已授权状态")
	}
	// 换 client_id = 换身份，必须重新授权。
	p.OAuth = &PluginOAuth{ClientID: "someone-else"}
	if pluginApprovedFor(p) {
		t.Fatal("换 OAuth client_id 后旧授权必须失效")
	}
}

func TestScopeOrderDoesNotInvalidateApproval(t *testing.T) {
	p := approvedHTTPPlugin()
	p.OAuth = &PluginOAuth{ClientID: "chiron", Scopes: "mcp.read mcp.write"}
	digest := pluginApprovalDigest(p)
	p.OAuth = &PluginOAuth{ClientID: "chiron", Scopes: " mcp.write,mcp.read "}
	if pluginApprovalDigest(p) != digest {
		t.Fatal("scope 是集合，仅顺序/分隔符变化不该作废授权")
	}
}

func TestOAuthSecretIsMaskedInList(t *testing.T) {
	plugins := []MCPPlugin{{
		Name: "remote", Transport: TransportHTTPSSE, URL: "https://mcp.example.com/mcp",
		OAuth: &PluginOAuth{ClientID: "chiron", ClientSecret: "super-secret-value"},
	}}
	maskSensitiveEnv(plugins)
	if plugins[0].OAuth == nil || plugins[0].OAuth.ClientSecret != "redacted" {
		t.Fatalf("client_secret 必须脱敏，得到 %+v", plugins[0].OAuth)
	}
	if plugins[0].OAuth.ClientID != "chiron" {
		t.Fatal("client_id 不是凭据，应原样返回")
	}
}
