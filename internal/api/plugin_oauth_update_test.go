package api

import (
	"encoding/json"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"strings"
	"testing"

	"github.com/JulyZ0/chiron-desktop/config"
	"github.com/JulyZ0/chiron-desktop/internal/auth"
)

// ── Update 与 OAuth 凭据的交互 ─────────────────────────────────────────────
//
// 列表接口把 `client_secret` 脱敏成 `redacted`，前端因此**拿不到原值**。如果
// Update 把「字段缺席」当成「清空」，用户只是改个 scopes 保存一次，机密客户端
// 的 secret 就被悄悄抹掉 —— 下次连接才会以 401 的形式暴露，极难归因。
//
// 语义：**缺席 = 保持原值；显式空串 = 清空。**

func newUpdateTestEnv(t *testing.T) (*PluginHandler, string) {
	t.Helper()
	dir := t.TempDir()
	h := NewPluginHandler(&config.Config{PluginDataDir: dir}, nil)
	p := approvedHTTPPlugin()
	p.OAuth = &PluginOAuth{ClientID: "chiron", ClientSecret: "s3cret-value", Scopes: "mcp.read"}
	h.mu.Lock()
	err := h.savePluginsFile("u1", pluginsFile{MCPServers: []MCPPlugin{p}, CommandsEnabled: true})
	h.mu.Unlock()
	if err != nil {
		t.Fatalf("写 plugins.json 失败：%v", err)
	}
	return h, dir
}

func updatePlugin(t *testing.T, h *PluginHandler, body string) *httptest.ResponseRecorder {
	t.Helper()
	req := httptest.NewRequest(http.MethodPut, "/v1/plugins/remote", strings.NewReader(body))
	req = req.WithContext(auth.WithClaims(req.Context(), &auth.Claims{UserID: "u1"}))
	req.SetPathValue("name", "remote")
	rec := httptest.NewRecorder()
	h.Update(rec, req)
	return rec
}

// storedOAuth 读回落盘后的 oauth 配置（绕过接口，直接看事实）。
func storedOAuth(t *testing.T, h *PluginHandler) *PluginOAuth {
	t.Helper()
	plugins, err := h.readPlugins("u1")
	if err != nil {
		t.Fatalf("读 plugins.json 失败：%v", err)
	}
	if len(plugins) != 1 {
		t.Fatalf("期望 1 个插件，得到 %d", len(plugins))
	}
	return plugins[0].OAuth
}

func TestUpdateKeepsClientSecretWhenOmitted(t *testing.T) {
	h, _ := newUpdateTestEnv(t)

	// 前端只改 scopes：secret 字段缺席。
	rec := updatePlugin(t, h, `{"oauth":{"client_id":"chiron","scopes":"mcp.read mcp.write"}}`)
	if rec.Code != http.StatusOK {
		t.Fatalf("应 200，得到 %d：%s", rec.Code, rec.Body.String())
	}
	if got := storedOAuth(t, h); got == nil || got.ClientSecret != "s3cret-value" {
		t.Fatalf("secret 缺席时必须沿用原值，落盘为 %+v", got)
	}

	// 读写接口口径一致：响应里只能是脱敏值。
	var resp struct {
		Data MCPPlugin `json:"data"`
	}
	if err := json.Unmarshal(rec.Body.Bytes(), &resp); err != nil {
		t.Fatalf("响应不是 JSON：%v", err)
	}
	if resp.Data.OAuth == nil || resp.Data.OAuth.ClientSecret != "redacted" {
		t.Fatalf("Update 响应必须脱敏，得到 %+v", resp.Data.OAuth)
	}
	if strings.Contains(rec.Body.String(), "s3cret-value") {
		t.Fatal("响应体泄露了 client_secret")
	}
}

func TestUpdateClearsClientSecretWhenEmpty(t *testing.T) {
	h, _ := newUpdateTestEnv(t)

	// 显式空串 = 用户要清掉它（公共客户端）。
	rec := updatePlugin(t, h, `{"oauth":{"client_id":"chiron","client_secret":""}}`)
	if rec.Code != http.StatusOK {
		t.Fatalf("应 200，得到 %d：%s", rec.Code, rec.Body.String())
	}
	if got := storedOAuth(t, h); got == nil || got.ClientSecret != "" {
		t.Fatalf("显式空串必须清空 secret，落盘为 %+v", got)
	}
}

// 清空整个 oauth（传 null）是合法操作，且不该把 secret 遗留成孤儿。
func TestUpdateClearsWholeOAuthConfig(t *testing.T) {
	h, _ := newUpdateTestEnv(t)

	rec := updatePlugin(t, h, `{"oauth":null}`)
	if rec.Code != http.StatusOK {
		t.Fatalf("应 200，得到 %d：%s", rec.Code, rec.Body.String())
	}
	if got := storedOAuth(t, h); got != nil {
		t.Fatalf("oauth:null 应清空配置，落盘为 %+v", got)
	}
}

// 磁盘上不该出现脱敏占位符：`redacted` 一旦被当成真值写回，secret 就永久丢了。
func TestUpdateNeverPersistsRedactedPlaceholder(t *testing.T) {
	h, dir := newUpdateTestEnv(t)

	if rec := updatePlugin(t, h, `{"oauth":{"client_id":"chiron"}}`); rec.Code != http.StatusOK {
		t.Fatalf("应 200，得到 %d：%s", rec.Code, rec.Body.String())
	}
	raw, err := os.ReadFile(filepath.Join(dir, "u1", "plugins.json"))
	if err != nil {
		t.Fatalf("读 plugins.json 失败：%v", err)
	}
	if strings.Contains(string(raw), "redacted") {
		t.Fatalf("脱敏占位符被写进了磁盘：%s", raw)
	}
}
