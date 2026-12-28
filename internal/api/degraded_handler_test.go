package api

import (
	"encoding/json"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"strings"
	"testing"
)

func loopbackRequest(method, target string) *http.Request {
	req := httptest.NewRequest(method, target, nil)
	req.RemoteAddr = "127.0.0.1:51234"
	return req
}

func degradedTestInfo() DegradedInfo {
	return DegradedInfo{Postgres: `failed to connect: postgres://chiron:s3cret@127.0.0.1:5432/chiron: dial tcp 127.0.0.1:5432: connectex: No connection could be made`}
}

func TestDegradedHandlerHealthzAndReady(t *testing.T) {
	t.Setenv(envComponentControlURL, "")
	t.Setenv(envComponentControlToken, "")
	h := NewDegradedHandler(degradedTestInfo(), "")

	rec := httptest.NewRecorder()
	h.ServeHTTP(rec, loopbackRequest(http.MethodGet, "/healthz"))
	if rec.Code != http.StatusOK {
		t.Fatalf("healthz status = %d, want 200", rec.Code)
	}
	if ct := rec.Header().Get("Content-Type"); !strings.HasPrefix(ct, "application/json") {
		t.Fatalf("healthz content-type = %q, want application/json", ct)
	}
	var health map[string]any
	if err := json.Unmarshal(rec.Body.Bytes(), &health); err != nil {
		t.Fatalf("healthz body is not JSON: %v (%s)", err, rec.Body.String())
	}
	if health["status"] != "degraded" || health["degraded"] != true {
		t.Fatalf("healthz status = %v degraded=%v, want degraded true", health["status"], health["degraded"])
	}
	reasons, _ := health["reasons"].(map[string]any)
	if reason, _ := reasons["postgres"].(string); !strings.Contains(reason, "No connection could be made") {
		t.Fatalf("healthz reasons.postgres = %v", reasons["postgres"])
	}
	if strings.Contains(rec.Body.String(), "s3cret") {
		t.Fatalf("healthz leaked DSN password: %s", rec.Body.String())
	}

	rec = httptest.NewRecorder()
	h.ServeHTTP(rec, loopbackRequest(http.MethodGet, "/health"))
	if rec.Code != http.StatusOK {
		t.Fatalf("health status = %d, want 200", rec.Code)
	}

	rec = httptest.NewRecorder()
	h.ServeHTTP(rec, loopbackRequest(http.MethodGet, "/ready"))
	if rec.Code != http.StatusServiceUnavailable {
		t.Fatalf("ready status = %d, want 503", rec.Code)
	}
	var ready struct {
		Success bool           `json:"success"`
		Error   string         `json:"error"`
		Data    map[string]any `json:"data"`
	}
	if err := json.Unmarshal(rec.Body.Bytes(), &ready); err != nil {
		t.Fatalf("ready body is not JSON: %v", err)
	}
	if ready.Success {
		t.Fatalf("ready.success = true, want false")
	}
	if ready.Data["postgres"] != "down" || ready.Data["degraded"] != true {
		t.Fatalf("ready data = %v", ready.Data)
	}
	if ready.Data["redis"] != "unknown" {
		t.Fatalf("ready redis = %v, want unknown (not yet checked)", ready.Data["redis"])
	}
	if _, ok := ready.Data["reasons"].(map[string]any); !ok {
		t.Fatalf("ready data.reasons missing: %v", ready.Data)
	}
}

func TestDegradedHandlerOnlyExposesDiagnosticsAndComponentsToLoopback(t *testing.T) {
	t.Setenv(envComponentControlURL, "")
	t.Setenv(envComponentControlToken, "")
	h := NewDegradedHandler(degradedTestInfo(), "")

	// 非 loopback：诊断与组件管理一律拒绝。
	for _, path := range []string{"/v1/system/components", "/v1/admin/components"} {
		req := httptest.NewRequest(http.MethodGet, path, nil)
		req.RemoteAddr = "10.0.0.5:44321"
		rec := httptest.NewRecorder()
		h.ServeHTTP(rec, req)
		if rec.Code != http.StatusServiceUnavailable {
			t.Fatalf("non-loopback %s status = %d, want 503", path, rec.Code)
		}
		var body map[string]any
		if err := json.Unmarshal(rec.Body.Bytes(), &body); err != nil {
			t.Fatalf("non-loopback %s body is not JSON: %v", path, err)
		}
		if body["code"] != CodeServiceUnavailable {
			t.Errorf("non-loopback %s code = %v, want %s", path, body["code"], CodeServiceUnavailable)
		}
	}

	// loopback：逐组件诊断可用。
	rec := httptest.NewRecorder()
	h.ServeHTTP(rec, loopbackRequest(http.MethodGet, "/v1/system/components"))
	if rec.Code != http.StatusOK {
		t.Fatalf("loopback system/components status = %d, want 200", rec.Code)
	}
	var diag struct {
		Success bool `json:"success"`
		Data    struct {
			Postgres struct {
				Available bool   `json:"available"`
				Error     string `json:"error"`
			} `json:"postgres"`
			Gateway struct {
				Healthy  bool `json:"healthy"`
				Degraded bool `json:"degraded"`
			} `json:"gateway"`
		} `json:"data"`
	}
	if err := json.Unmarshal(rec.Body.Bytes(), &diag); err != nil {
		t.Fatalf("system/components body is not JSON: %v", err)
	}
	if !diag.Success || diag.Data.Postgres.Available || diag.Data.Postgres.Error == "" || !diag.Data.Gateway.Degraded {
		t.Fatalf("unexpected diagnostics payload: %s", rec.Body.String())
	}

	// loopback：组件管理控制面可用（无控制通道时返回 external 只读列表）。
	rec = httptest.NewRecorder()
	h.ServeHTTP(rec, loopbackRequest(http.MethodGet, "/v1/admin/components"))
	if rec.Code != http.StatusOK {
		t.Fatalf("loopback admin/components status = %d, want 200 (%s)", rec.Code, rec.Body.String())
	}
	var listed struct {
		Success bool `json:"success"`
		Data    struct {
			ManagedBy  string           `json:"managedBy"`
			Components []map[string]any `json:"components"`
		} `json:"data"`
	}
	if err := json.Unmarshal(rec.Body.Bytes(), &listed); err != nil {
		t.Fatalf("admin/components body is not JSON: %v", err)
	}
	if !listed.Success || listed.Data.ManagedBy != "external" || len(listed.Data.Components) != 5 {
		t.Fatalf("unexpected component list: %s", rec.Body.String())
	}
}

func TestDegradedHandlerUnknownAPIReturns503WithReason(t *testing.T) {
	t.Setenv(envComponentControlURL, "")
	t.Setenv(envComponentControlToken, "")
	h := NewDegradedHandler(degradedTestInfo(), "")

	rec := httptest.NewRecorder()
	h.ServeHTTP(rec, loopbackRequest(http.MethodGet, "/v1/conversations"))
	if rec.Code != http.StatusServiceUnavailable {
		t.Fatalf("unknown API status = %d, want 503", rec.Code)
	}
	var body struct {
		Success bool   `json:"success"`
		Error   string `json:"error"`
		Code    string `json:"code"`
		Data    struct {
			Degraded bool           `json:"degraded"`
			Reasons  map[string]any `json:"reasons"`
		} `json:"data"`
	}
	if err := json.Unmarshal(rec.Body.Bytes(), &body); err != nil {
		t.Fatalf("unknown API body is not JSON: %v", err)
	}
	if body.Success || body.Code != CodeServiceUnavailable {
		t.Fatalf("unknown API body = %s", rec.Body.String())
	}
	if !strings.Contains(body.Error, "gateway is degraded") || !strings.Contains(body.Error, "PostgreSQL") {
		t.Fatalf("unknown API error should carry the degraded reason: %q", body.Error)
	}
	if !body.Data.Degraded || body.Data.Reasons["postgres"] == nil {
		t.Fatalf("unknown API data should carry degraded reasons: %s", rec.Body.String())
	}
}

func TestDegradedHandlerServesSPAButNotAPI(t *testing.T) {
	t.Setenv(envComponentControlURL, "")
	t.Setenv(envComponentControlToken, "")
	root := t.TempDir()
	if err := os.WriteFile(filepath.Join(root, "index.html"), []byte("<html><body>chiron-spa-shell</body></html>"), 0o644); err != nil {
		t.Fatal(err)
	}
	if err := os.MkdirAll(filepath.Join(root, "assets"), 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(root, "assets", "app.js"), []byte("console.log('spa-asset')"), 0o644); err != nil {
		t.Fatal(err)
	}
	h := NewDegradedHandler(degradedTestInfo(), root)

	rec := httptest.NewRecorder()
	h.ServeHTTP(rec, loopbackRequest(http.MethodGet, "/"))
	if rec.Code != http.StatusOK || !strings.Contains(rec.Body.String(), "chiron-spa-shell") {
		t.Fatalf("SPA root status=%d body=%q", rec.Code, rec.Body.String())
	}
	rec = httptest.NewRecorder()
	h.ServeHTTP(rec, loopbackRequest(http.MethodGet, "/assets/app.js"))
	if rec.Code != http.StatusOK || !strings.Contains(rec.Body.String(), "spa-asset") {
		t.Fatalf("SPA asset status=%d body=%q", rec.Code, rec.Body.String())
	}
	// API 路径不能被 SPA 兜底成 index.html。
	rec = httptest.NewRecorder()
	h.ServeHTTP(rec, loopbackRequest(http.MethodGet, "/v1/does-not-exist"))
	if rec.Code != http.StatusServiceUnavailable {
		t.Fatalf("unknown /v1 path status=%d, want 503 (not SPA fallback)", rec.Code)
	}
	if !strings.HasPrefix(rec.Header().Get("Content-Type"), "application/json") {
		t.Fatalf("unknown /v1 path content-type=%q, want JSON", rec.Header().Get("Content-Type"))
	}
}

func TestDegradedHandlerCORSAndOptionalRequests(t *testing.T) {
	t.Setenv(envComponentControlURL, "")
	t.Setenv(envComponentControlToken, "")
	h := NewDegradedHandler(degradedTestInfo(), "")

	req := loopbackRequest(http.MethodOptions, "/v1/admin/components/xerj/start")
	req.Header.Set("Origin", "null")
	req.Header.Set("Access-Control-Request-Method", "POST")
	rec := httptest.NewRecorder()
	h.ServeHTTP(rec, req)
	if rec.Code != http.StatusNoContent {
		t.Fatalf("loopback OPTIONS status = %d, want 204", rec.Code)
	}
	if got := rec.Header().Get("Access-Control-Allow-Origin"); got != "null" {
		t.Fatalf("Access-Control-Allow-Origin = %q, want null", got)
	}
	if got := rec.Header().Get("Access-Control-Allow-Methods"); !strings.Contains(got, "POST") {
		t.Fatalf("Access-Control-Allow-Methods = %q", got)
	}

	// 非 loopback 的 OPTIONS 不给 CORS 许可。
	remote := httptest.NewRequest(http.MethodOptions, "/v1/admin/components", nil)
	remote.RemoteAddr = "10.0.0.5:44321"
	remote.Header.Set("Origin", "https://evil.example")
	rec = httptest.NewRecorder()
	h.ServeHTTP(rec, remote)
	if rec.Header().Get("Access-Control-Allow-Origin") != "" {
		t.Fatalf("non-loopback OPTIONS must not echo Access-Control-Allow-Origin")
	}
}
