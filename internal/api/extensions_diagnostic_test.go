package api

import (
	"encoding/json"
	"net/http"
	"net/http/httptest"
	"testing"

	"github.com/JulyZ0/chiron-desktop/internal/engine"
	"github.com/JulyZ0/chiron-desktop/internal/market"
)

// 统一诊断端点的降级与合成行为。
//
// 这里守三件事：
//
//  1. 引擎能答时，部署级/内置的描述**原样**带出 —— 网关不重新判断 provides；
//  2. 引擎答不了时，市场目录那一半仍然给出结论，且明确标出"没读到"；
//  3. 两侧枚举漂移（引擎说某个能力有登记点、网关不认识）记进 warnings。

func decodeExtensionsDiag(t *testing.T, body []byte) extensionsDiagResponse {
	t.Helper()
	var env struct {
		Success bool                    `json:"success"`
		Data    extensionsDiagResponse  `json:"data"`
	}
	if err := json.Unmarshal(body, &env); err != nil {
		t.Fatalf("解析响应失败: %v\n%s", err, body)
	}
	if !env.Success {
		t.Fatalf("响应不成功: %s", body)
	}
	return env.Data
}

func TestExtensionsDiagnosticMergesEngineAndCatalog(t *testing.T) {
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.URL.Path != "/internal/diagnostics/extensions" {
			t.Errorf("路径不对: %s", r.URL.Path)
			w.WriteHeader(http.StatusNotFound)
			return
		}
		_ = json.NewEncoder(w).Encode(map[string]any{
			"extensions": []map[string]any{
				{
					"id":         "deploy_echo",
					"version":    "",
					"source":     "deployment",
					"provides":   []string{"tool"},
					"entry":      "handlers.py:echo",
					"integrity":  map[string]any{},
					"requires":   map[string]any{},
					"executable": true,
				},
			},
			"count":               1,
			"by_source":           map[string]int{"deployment": 1},
			"known_provides":      []string{"tool", "route", "skill"},
			"executable_provides": []string{"tool", "route"},
			"detail":              "",
		})
	}))
	defer srv.Close()

	h := &extensionsDiagnosticHandler{
		py:      engine.NewPythonClient(srv.URL),
		catalog: func() []market.Item { return nil },
	}
	rec := httptest.NewRecorder()
	h.Get(rec, httptest.NewRequest(http.MethodGet, "/v1/admin/diagnostics/extensions", nil))

	data := decodeExtensionsDiag(t, rec.Body.Bytes())
	if !data.Engine.Reachable {
		t.Fatalf("引擎应可达: %#v", data.Engine)
	}
	if len(data.Extensions) != 1 || data.Extensions[0].ID != "deploy_echo" {
		t.Fatalf("引擎描述未原样带出: %#v", data.Extensions)
	}
	// 网关不重新判断 provides —— 那是引擎的结论。
	if len(data.Extensions[0].Provides) != 1 || data.Extensions[0].Provides[0] != "tool" {
		t.Fatalf("provides 被改写: %#v", data.Extensions[0].Provides)
	}
	if len(data.Warnings) != 0 {
		t.Fatalf("枚举一致时不应有告警: %#v", data.Warnings)
	}
}

func TestExtensionsDiagnosticDegradesWhenEngineUnreachable(t *testing.T) {
	// 关闭的端口：连接被拒绝。
	srv := httptest.NewServer(http.HandlerFunc(func(http.ResponseWriter, *http.Request) {}))
	url := srv.URL
	srv.Close()

	item := market.Item{Kind: market.KindMCP, ID: "xerj", Name: "Xerj", Version: "1.0.0"}
	h := &extensionsDiagnosticHandler{
		py:      engine.NewPythonClient(url),
		catalog: func() []market.Item { return []market.Item{item} },
	}
	rec := httptest.NewRecorder()
	h.Get(rec, httptest.NewRequest(http.MethodGet, "/v1/admin/diagnostics/extensions", nil))

	// 引擎不可达**不是** 500：市场目录那一半仍然有结论。
	if rec.Code != http.StatusOK {
		t.Fatalf("引擎不可达时不应失败，实际 %d", rec.Code)
	}
	data := decodeExtensionsDiag(t, rec.Body.Bytes())
	if data.Engine.Reachable {
		t.Fatalf("引擎不可达却标记为可达: %#v", data.Engine)
	}
	// "没读到"必须说出来，否则空列表会被读成"没有扩展"。
	if data.Engine.Detail == "" {
		t.Fatal("引擎不可达时应说明原因")
	}
	if len(data.Extensions) != 1 || data.Extensions[0].Source != market.SourceCatalog {
		t.Fatalf("市场目录应仍然列出: %#v", data.Extensions)
	}
	// 市场条目是目录条目，不是已加载的扩展。
	if data.Extensions[0].Executable {
		t.Fatal("市场条目不得标记为可使用")
	}
}

func TestExtensionsDiagnosticWarnsOnEnumDrift(t *testing.T) {
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		_ = json.NewEncoder(w).Encode(map[string]any{
			"extensions":          []any{},
			"known_provides":      []string{"tool", "provider"},
			"executable_provides": []string{"tool", "provider"},
			"detail":              "",
		})
	}))
	defer srv.Close()

	h := &extensionsDiagnosticHandler{
		py:      engine.NewPythonClient(srv.URL),
		catalog: func() []market.Item { return nil },
	}
	rec := httptest.NewRecorder()
	h.Get(rec, httptest.NewRequest(http.MethodGet, "/v1/admin/diagnostics/extensions", nil))

	data := decodeExtensionsDiag(t, rec.Body.Bytes())
	if len(data.Warnings) == 0 {
		t.Fatal("引擎声明了网关不认识的能力，应产生告警")
	}
}

func TestExtensionsDiagnosticWithoutEngineClient(t *testing.T) {
	h := &extensionsDiagnosticHandler{catalog: func() []market.Item { return nil }}
	rec := httptest.NewRecorder()
	h.Get(rec, httptest.NewRequest(http.MethodGet, "/v1/admin/diagnostics/extensions", nil))

	data := decodeExtensionsDiag(t, rec.Body.Bytes())
	if data.Engine.Reachable || data.Engine.Detail == "" {
		t.Fatalf("未配置客户端应如实说明: %#v", data.Engine)
	}
}
