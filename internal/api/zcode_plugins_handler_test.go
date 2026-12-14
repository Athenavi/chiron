package api

// zcode_plugins_handler_test.go —— 插件命令代理的网关半边。
//
// 网关对 `/v1/commands` 只做两件事：认证后的转发与错误归一。命令解析、许可证门禁
// 都在引擎（app/plugins/zcode_commands.py），所以这里锁的是"路径转发正确"与
// "引擎不可用时不以空列表伪装成功"。

import (
	"encoding/json"
	"net/http"
	"net/http/httptest"
	"testing"

	"github.com/JulyZ0/chiron-desktop/internal/engine"
)

func TestZcodeCommandsProxyForwardsToEngine(t *testing.T) {
	var seenPath string
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		seenPath = r.URL.Path
		w.Header().Set("Content-Type", "application/json")
		_, _ = w.Write([]byte(`{"commands":[{"name":"greet","plugin":"demo-plugin"}]}`))
	}))
	defer srv.Close()

	h := NewZcodePluginsHandler(engine.NewPythonClient(srv.URL))
	rec := httptest.NewRecorder()
	h.ListCommands(rec, httptest.NewRequest(http.MethodGet, "/v1/commands", nil))

	if seenPath != "/v1/commands" {
		t.Fatalf("转发路径 = %q，期望 /v1/commands", seenPath)
	}
	if rec.Code != http.StatusOK {
		t.Fatalf("状态码 = %d，期望 200（body=%s）", rec.Code, rec.Body.String())
	}
	var out APIResponse
	if err := json.Unmarshal(rec.Body.Bytes(), &out); err != nil {
		t.Fatalf("响应不是 APIResponse: %v", err)
	}
	if !out.Success {
		t.Fatalf("success=false: %s", rec.Body.String())
	}
	data, ok := out.Data.(map[string]any)
	if !ok {
		t.Fatalf("data 类型 = %T，期望对象", out.Data)
	}
	commands, ok := data["commands"].([]any)
	if !ok || len(commands) != 1 {
		t.Fatalf("commands = %#v，期望 1 条", data["commands"])
	}
}

func TestZcodeCommandsProxyFailsClosedWithoutEngine(t *testing.T) {
	h := NewZcodePluginsHandler(nil)
	rec := httptest.NewRecorder()
	h.ListCommands(rec, httptest.NewRequest(http.MethodGet, "/v1/commands", nil))

	if rec.Code != http.StatusServiceUnavailable {
		t.Fatalf("状态码 = %d，期望 503", rec.Code)
	}
}
