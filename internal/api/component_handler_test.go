package api

import (
	"io"
	"net/http"
	"net/http/httptest"
	"os"
	"strings"
	"sync"
	"testing"
)

type componentControlCall struct {
	Method string
	Path   string
	Query  string
	Auth   string
	Body   string
}

type mockComponentControl struct {
	mu      sync.Mutex
	calls   []componentControlCall
	handler http.HandlerFunc
}

func (m *mockComponentControl) record(r *http.Request) string {
	body, _ := io.ReadAll(r.Body)
	m.mu.Lock()
	m.calls = append(m.calls, componentControlCall{
		Method: r.Method,
		Path:   r.URL.Path,
		Query:  r.URL.RawQuery,
		Auth:   r.Header.Get("Authorization"),
		Body:   string(body),
	})
	m.mu.Unlock()
	return string(body)
}

func (m *mockComponentControl) count() int {
	m.mu.Lock()
	defer m.mu.Unlock()
	return len(m.calls)
}

func (m *mockComponentControl) last() componentControlCall {
	m.mu.Lock()
	defer m.mu.Unlock()
	if len(m.calls) == 0 {
		return componentControlCall{}
	}
	return m.calls[len(m.calls)-1]
}

func newMockControl(t *testing.T, handler http.HandlerFunc) (*httptest.Server, *mockComponentControl) {
	t.Helper()
	mock := &mockComponentControl{handler: handler}
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		mock.record(r)
		mock.handler(w, r)
	}))
	t.Cleanup(srv.Close)
	return srv, mock
}

func componentActionRequest(id, action, body string) *http.Request {
	req := httptest.NewRequest(http.MethodPost, "/v1/admin/components/"+id+"/"+action, strings.NewReader(body))
	req.SetPathValue("id", id)
	req.SetPathValue("action", action)
	return req
}

func TestComponentHandlerExternalModeIsReadOnly(t *testing.T) {
	h := newComponentHandler("", "", nil)

	rr := httptest.NewRecorder()
	h.List(rr, httptest.NewRequest(http.MethodGet, "/v1/admin/components", nil))
	if rr.Code != http.StatusOK {
		t.Fatalf("List status = %d, want 200", rr.Code)
	}
	body := decodeBody(t, rr)
	data := body["data"].(map[string]interface{})
	if data["managedBy"] != "external" {
		t.Fatalf("managedBy = %v, want external", data["managedBy"])
	}
	components := data["components"].([]interface{})
	if len(components) != 5 {
		t.Fatalf("components len = %d, want 5", len(components))
	}
	seen := map[string]bool{}
	for _, raw := range components {
		item := raw.(map[string]interface{})
		seen[item["id"].(string)] = true
		if item["managedBy"] != "external" {
			t.Errorf("component %v managedBy = %v", item["id"], item["managedBy"])
		}
		if actions, _ := item["availableActions"].([]interface{}); len(actions) != 0 {
			t.Errorf("component %v availableActions should be empty in external mode", item["id"])
		}
	}
	for _, id := range []string{"knowledge-service", "xerj", "mcp-broker", "pageindex", "langextract"} {
		if !seen[id] {
			t.Errorf("missing external component %q", id)
		}
	}

	rr = httptest.NewRecorder()
	h.Action(rr, componentActionRequest("xerj", "start", "{}"))
	if rr.Code != http.StatusServiceUnavailable {
		t.Fatalf("Action external status = %d, want 503", rr.Code)
	}
	if got := decodeBody(t, rr)["code"]; got != codeComponentControlUnavailable {
		t.Fatalf("Action external code = %v, want %s", got, codeComponentControlUnavailable)
	}

	rr = httptest.NewRecorder()
	req := httptest.NewRequest(http.MethodGet, "/v1/admin/components/xerj/config", nil)
	req.SetPathValue("id", "xerj")
	h.GetConfig(rr, req)
	if rr.Code != http.StatusOK {
		t.Fatalf("GetConfig external status = %d, want 200", rr.Code)
	}
	if decodeBody(t, rr)["data"].(map[string]interface{})["managedBy"] != "external" {
		t.Fatalf("GetConfig external managedBy mismatch")
	}

	rr = httptest.NewRecorder()
	h.Events(rr, httptest.NewRequest(http.MethodGet, "/v1/admin/components/events", nil))
	if rr.Code != http.StatusOK {
		t.Fatalf("Events external status = %d, want 200", rr.Code)
	}
	if events, ok := decodeBody(t, rr)["data"].(map[string]interface{})["events"].([]interface{}); !ok || len(events) != 0 {
		t.Fatalf("Events external should return empty events array")
	}
}

func TestComponentHandlerProxyListAndAuth(t *testing.T) {
	srv, mock := newMockControl(t, func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("Content-Type", "application/json")
		_, _ = w.Write([]byte(`{"managedBy":"local-controller","components":[{"id":"xerj","state":"running"}]}`))
	})
	h := newComponentHandler(srv.URL, "secret-token", srv.Client())

	rr := httptest.NewRecorder()
	h.List(rr, httptest.NewRequest(http.MethodGet, "/v1/admin/components", nil))
	if rr.Code != http.StatusOK {
		t.Fatalf("List status = %d, want 200", rr.Code)
	}
	data := decodeBody(t, rr)["data"].(map[string]interface{})
	if data["managedBy"] != "local-controller" {
		t.Fatalf("managedBy = %v, want local-controller", data["managedBy"])
	}
	comps := data["components"].([]interface{})
	if len(comps) != 1 || comps[0].(map[string]interface{})["id"] != "xerj" {
		t.Fatalf("unexpected proxied components: %v", comps)
	}
	call := mock.last()
	if call.Method != http.MethodGet || call.Path != "/components" {
		t.Fatalf("upstream call = %s %s, want GET /components", call.Method, call.Path)
	}
	if call.Auth != "Bearer secret-token" {
		t.Fatalf("upstream Authorization = %q, want Bearer secret-token", call.Auth)
	}

	// 非 loopback 地址视为未配置：读走只读 external，写 fail-closed。
	hRemote := newComponentHandler("http://example.com:9999", "t", nil)
	rr = httptest.NewRecorder()
	hRemote.List(rr, httptest.NewRequest(http.MethodGet, "/v1/admin/components", nil))
	if decodeBody(t, rr)["data"].(map[string]interface{})["managedBy"] != "external" {
		t.Fatalf("non-loopback control url must be treated as external")
	}
	rr = httptest.NewRecorder()
	hRemote.Action(rr, componentActionRequest("xerj", "start", "{}"))
	if rr.Code != http.StatusServiceUnavailable {
		t.Fatalf("non-loopback Action status = %d, want 503", rr.Code)
	}
}

func TestComponentHandlerActionValidationAndProxy(t *testing.T) {
	srv, mock := newMockControl(t, func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("Content-Type", "application/json")
		_, _ = w.Write([]byte(`{"component":{"id":"xerj","state":"running"},"result":{"ok":true}}`))
	})
	h := newComponentHandler(srv.URL, "tok", srv.Client())

	req := componentActionRequest("xerj", "start", `{"requestedBy":"test"}`)
	rr := httptest.NewRecorder()
	h.Action(rr, req)
	if rr.Code != http.StatusOK {
		t.Fatalf("Action status = %d, want 200; body=%s", rr.Code, rr.Body.String())
	}
	data := decodeBody(t, rr)["data"].(map[string]interface{})
	if data["component"].(map[string]interface{})["state"] != "running" {
		t.Fatalf("unexpected proxied action data: %v", data)
	}
	call := mock.last()
	if call.Method != http.MethodPost || call.Path != "/components/xerj/start" {
		t.Fatalf("upstream call = %s %s", call.Method, call.Path)
	}
	if call.Body != `{"requestedBy":"test"}` {
		t.Fatalf("upstream body = %q, want passthrough", call.Body)
	}

	before := mock.count()
	rr = httptest.NewRecorder()
	h.Action(rr, componentActionRequest("../evil", "start", "{}"))
	if rr.Code != http.StatusBadRequest {
		t.Fatalf("invalid id status = %d, want 400", rr.Code)
	}
	rr = httptest.NewRecorder()
	h.Action(rr, componentActionRequest("xerj", "exec", "{}"))
	if rr.Code != http.StatusBadRequest {
		t.Fatalf("invalid action status = %d, want 400", rr.Code)
	}
	if mock.count() != before {
		t.Fatalf("invalid requests must not reach control channel")
	}

	// 空请求体按 {} 转发，避免上游 JSON 解析失败。
	rr = httptest.NewRecorder()
	h.Action(rr, componentActionRequest("xerj", "restart", ""))
	if rr.Code != http.StatusOK {
		t.Fatalf("empty body action status = %d, want 200", rr.Code)
	}
	if got := mock.last().Body; got != "{}" {
		t.Fatalf("empty body forwarded as %q, want {}", got)
	}
}

func TestComponentHandlerUpstreamErrorPassthrough(t *testing.T) {
	srv, _ := newMockControl(t, func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("Content-Type", "application/json")
		w.WriteHeader(http.StatusConflict)
		_, _ = w.Write([]byte(`{"error":{"code":"port_occupied","message":"端口 9200 已被占用","hint":"结束占用进程后重试","retryable":false}}`))
	})
	h := newComponentHandler(srv.URL, "tok", srv.Client())

	rr := httptest.NewRecorder()
	h.Action(rr, componentActionRequest("xerj", "start", "{}"))
	if rr.Code != http.StatusConflict {
		t.Fatalf("status = %d, want 409", rr.Code)
	}
	body := decodeBody(t, rr)
	if body["success"] != false || body["code"] != "port_occupied" {
		t.Fatalf("unexpected error body: %v", body)
	}
	if msg, _ := body["error"].(string); !strings.Contains(msg, "9200") {
		t.Fatalf("error message not preserved: %v", body["error"])
	}
	if retryable, ok := body["retryable"].(bool); !ok || retryable {
		t.Fatalf("retryable = %v, want false", body["retryable"])
	}

	// 上游错误没有结构化体：不透传 HTML/原文，统一返回 502 + 稳定码。
	badSrv, _ := newMockControl(t, func(w http.ResponseWriter, r *http.Request) {
		w.WriteHeader(http.StatusInternalServerError)
		_, _ = w.Write([]byte("<html>broken</html>"))
	})
	hBad := newComponentHandler(badSrv.URL, "tok", badSrv.Client())
	rr = httptest.NewRecorder()
	hBad.Action(rr, componentActionRequest("xerj", "stop", "{}"))
	if rr.Code != http.StatusBadGateway {
		t.Fatalf("unstructured upstream error status = %d, want 502", rr.Code)
	}
	body = decodeBody(t, rr)
	if body["code"] != codeComponentControlUnavailable {
		t.Fatalf("unstructured upstream error code = %v", body["code"])
	}
	if strings.Contains(rr.Body.String(), "broken") {
		t.Fatalf("upstream HTML must not be exposed: %s", rr.Body.String())
	}

	// 上游不可达：503 + retryable=true。
	closed := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {}))
	closedURL := closed.URL
	closed.Close()
	hClosed := newComponentHandler(closedURL, "tok", closed.Client())
	rr = httptest.NewRecorder()
	hClosed.List(rr, httptest.NewRequest(http.MethodGet, "/v1/admin/components", nil))
	if rr.Code != http.StatusServiceUnavailable {
		t.Fatalf("unreachable status = %d, want 503", rr.Code)
	}
	body = decodeBody(t, rr)
	if body["code"] != codeComponentControlUnavailable {
		t.Fatalf("unreachable code = %v", body["code"])
	}
	if retryable, ok := body["retryable"].(bool); !ok || !retryable {
		t.Fatalf("unreachable retryable = %v, want true", body["retryable"])
	}
}

func TestComponentHandlerConfigLogsAndEvents(t *testing.T) {
	srv, mock := newMockControl(t, func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("Content-Type", "application/json")
		switch {
		case r.Method == http.MethodGet && r.URL.Path == "/components/xerj/config":
			_, _ = w.Write([]byte(`{"componentId":"xerj","config":{"enabled":true},"schema":[{"key":"enabled","type":"boolean"}]}`))
		case r.Method == http.MethodPut && r.URL.Path == "/components/xerj/config":
			_, _ = w.Write([]byte(`{"componentId":"xerj","config":{"enabled":false},"restartNeeded":true}`))
		case r.Method == http.MethodGet && r.URL.Path == "/components/xerj/logs":
			_, _ = w.Write([]byte(`{"componentId":"xerj","lines":["a","b"],"text":"a\nb"}`))
		case r.Method == http.MethodGet && r.URL.Path == "/events":
			_, _ = w.Write([]byte(`{"events":[{"type":"restart","componentId":"xerj"}]}`))
		default:
			w.WriteHeader(http.StatusNotFound)
			_, _ = w.Write([]byte(`{"error":{"code":"not_found","message":"not found"}}`))
		}
	})
	h := newComponentHandler(srv.URL, "tok", srv.Client())

	req := httptest.NewRequest(http.MethodGet, "/v1/admin/components/xerj/config", nil)
	req.SetPathValue("id", "xerj")
	rr := httptest.NewRecorder()
	h.GetConfig(rr, req)
	if rr.Code != http.StatusOK {
		t.Fatalf("GetConfig status = %d, want 200", rr.Code)
	}
	if mock.last().Path != "/components/xerj/config" {
		t.Fatalf("GetConfig upstream path = %s", mock.last().Path)
	}

	req = httptest.NewRequest(http.MethodPut, "/v1/admin/components/xerj/config", strings.NewReader(`{"enabled":false}`))
	req.SetPathValue("id", "xerj")
	rr = httptest.NewRecorder()
	h.PutConfig(rr, req)
	if rr.Code != http.StatusOK {
		t.Fatalf("PutConfig status = %d, want 200", rr.Code)
	}
	if mock.last().Method != http.MethodPut || mock.last().Body != `{"enabled":false}` {
		t.Fatalf("PutConfig upstream call = %s body=%q", mock.last().Method, mock.last().Body)
	}

	req = httptest.NewRequest(http.MethodPut, "/v1/admin/components/xerj/config", strings.NewReader(`[]`))
	req.SetPathValue("id", "xerj")
	rr = httptest.NewRecorder()
	h.PutConfig(rr, req)
	if rr.Code != http.StatusBadRequest {
		t.Fatalf("PutConfig non-object status = %d, want 400", rr.Code)
	}

	req = httptest.NewRequest(http.MethodGet, "/v1/admin/components/xerj/logs?tail=50", nil)
	req.SetPathValue("id", "xerj")
	rr = httptest.NewRecorder()
	h.Logs(rr, req)
	if rr.Code != http.StatusOK {
		t.Fatalf("Logs status = %d, want 200", rr.Code)
	}
	if mock.last().Path != "/components/xerj/logs" || mock.last().Query != "tail=50" {
		t.Fatalf("Logs upstream call = %s?%s", mock.last().Path, mock.last().Query)
	}

	rr = httptest.NewRecorder()
	h.Events(rr, httptest.NewRequest(http.MethodGet, "/v1/admin/components/events?since=7", nil))
	if rr.Code != http.StatusOK {
		t.Fatalf("Events status = %d, want 200", rr.Code)
	}
	if mock.last().Query != "since=7" {
		t.Fatalf("Events query = %q, want since=7", mock.last().Query)
	}
	data := decodeBody(t, rr)["data"].(map[string]interface{})
	if events := data["events"].([]interface{}); len(events) != 1 {
		t.Fatalf("events len = %d, want 1", len(events))
	}

	// 非法 id 一律 400，不打上游。
	before := mock.count()
	req = httptest.NewRequest(http.MethodGet, "/v1/admin/components/bad%20id/logs", nil)
	req.SetPathValue("id", "bad id")
	rr = httptest.NewRecorder()
	h.Logs(rr, req)
	if rr.Code != http.StatusBadRequest || mock.count() != before {
		t.Fatalf("invalid logs id status=%d upstreamCalls=%d", rr.Code, mock.count()-before)
	}
}

func TestComponentRoutesUseAdminPermissions(t *testing.T) {
	// 路由文件必须把组件控制面的读写分别挂在 PermAdminRead / PermAdminWrite 上：
	// 漏一处就是任意登录用户可启停/卸载本机组件。
	src, err := os.ReadFile("routes_system.go")
	if err != nil {
		t.Fatalf("read routes_system.go: %v", err)
	}
	text := string(src)
	for _, needle := range []string{
		`GET /v1/admin/components`,
		`GET /v1/admin/components/events`,
		`POST /v1/admin/components/{id}/{action}`,
		`GET /v1/admin/components/{id}/config`,
		`PUT /v1/admin/components/{id}/config`,
		`GET /v1/admin/components/{id}/logs`,
		`RequirePermission(auth.PermAdminRead)`,
		`RequirePermission(auth.PermAdminWrite)`,
		`componentRead(http.HandlerFunc(componentHandler.List))`,
		`componentWrite(http.HandlerFunc(componentHandler.Action))`,
		`componentWrite(http.HandlerFunc(componentHandler.PutConfig))`,
	} {
		if !strings.Contains(text, needle) {
			t.Errorf("routes_system.go missing %q", needle)
		}
	}
}

func TestComponentHandlerForwardsHintFromControlChannel(t *testing.T) {
	srv, _ := newMockControl(t, func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("Content-Type", "application/json")
		w.WriteHeader(http.StatusConflict)
		_, _ = w.Write([]byte(`{"error":{"code":"port_occupied","message":"端口 9200 已被占用","hint":"先释放占用进程再重试","retryable":false}}`))
	})
	h := newComponentHandler(srv.URL, "tok", srv.Client())
	rr := httptest.NewRecorder()
	h.Action(rr, componentActionRequest("xerj", "start", "{}"))
	if rr.Code != http.StatusConflict {
		t.Fatalf("status = %d, want 409", rr.Code)
	}
	body := decodeBody(t, rr)
	if body["hint"] != "先释放占用进程再重试" {
		t.Fatalf("hint = %v, want forwarded hint", body["hint"])
	}
}
