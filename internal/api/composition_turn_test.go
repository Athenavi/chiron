package api

import (
	"context"
	"encoding/json"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"

	"github.com/Athenavi/chiron/internal/engine"
)

func TestSessionCompositionSnapshotRequiresOwner(t *testing.T) {
	ctx := context.Background()
	if snap := sessionCompositionSnapshot(ctx, 0, "u1", "s1"); snap != nil {
		t.Fatalf("tenant=0 不应读取快照: %#v", snap)
	}
	if snap := sessionCompositionSnapshot(ctx, 1, "", "s1"); snap != nil {
		t.Fatalf("user 为空不应读取快照: %#v", snap)
	}
	if snap := sessionCompositionSnapshot(ctx, 1, "u1", ""); snap != nil {
		t.Fatalf("session 为空不应读取快照: %#v", snap)
	}
}

func TestGuardCompositionSwitchRejectsBusySession(t *testing.T) {
	const sid = "test-composition-busy-session"
	sessionCancels.Store(sid, func() {})
	t.Cleanup(func() { sessionCancels.Delete(sid) })

	req := httptest.NewRequest(http.MethodPut, "/v1/sessions/"+sid+"/composition", nil)
	req.SetPathValue("session_id", sid)
	rec := httptest.NewRecorder()
	if guardCompositionSwitch(rec, req, map[string]interface{}{}) {
		t.Fatal("运行中的会话不得允许切换组合")
	}
	if rec.Code != http.StatusConflict {
		t.Fatalf("status = %d, want 409", rec.Code)
	}
	if !strings.Contains(rec.Body.String(), CodeCompositionLocked) {
		t.Fatalf("响应应带 %s: %s", CodeCompositionLocked, rec.Body.String())
	}
}

func TestGuardCompositionSwitchAllowsIdleSession(t *testing.T) {
	const sid = "test-composition-idle-session"
	sessionCancels.Delete(sid)
	req := httptest.NewRequest(http.MethodPut, "/v1/sessions/"+sid+"/composition", nil)
	req.SetPathValue("session_id", sid)
	rec := httptest.NewRecorder()
	if !guardCompositionSwitch(rec, req, map[string]interface{}{}) {
		t.Fatalf("空闲会话应放行，actual status=%d body=%s", rec.Code, rec.Body.String())
	}
}

func TestPassThroughClientErrorPreservesDiagnostics(t *testing.T) {
	rec := httptest.NewRecorder()
	err := &engine.UpstreamError{
		Method: http.MethodPut,
		Path:   "/v1/sessions/s1/composition",
		Status: http.StatusUnprocessableEntity,
		Body:   `{"detail":{"code":"composition_invalid","diagnostics":[{"code":"unknown_kernel","message":"bad","ref":"kernel"}]}}`,
	}
	if !passThroughClientError(rec, err) {
		t.Fatal("422 组合不可解析应被透传")
	}
	if rec.Code != http.StatusUnprocessableEntity {
		t.Fatalf("status = %d, want 422", rec.Code)
	}
	var body map[string]interface{}
	if jsonErr := json.Unmarshal(rec.Body.Bytes(), &body); jsonErr != nil {
		t.Fatalf("响应不是 JSON: %v", jsonErr)
	}
	if body["code"] != "composition_invalid" {
		t.Fatalf("code = %#v, want composition_invalid", body["code"])
	}
	params, _ := body["params"].(map[string]interface{})
	diags, _ := params["diagnostics"].([]interface{})
	if len(diags) != 1 {
		t.Fatalf("diagnostics 未透传: %#v", body)
	}
}

func TestPassThroughClientErrorDefaultsMessageToCode(t *testing.T) {
	rec := httptest.NewRecorder()
	err := &engine.UpstreamError{
		Method: http.MethodPut,
		Path:   "/v1/sessions/s1/composition",
		Status: http.StatusUnprocessableEntity,
		Body:   `{"detail":{"code":"composition_invalid","diagnostics":[]}}`,
	}
	if !passThroughClientError(rec, err) {
		t.Fatal("422 组合不可解析应被透传")
	}
	var body map[string]interface{}
	if jsonErr := json.Unmarshal(rec.Body.Bytes(), &body); jsonErr != nil {
		t.Fatalf("响应不是 JSON: %v", jsonErr)
	}
	if body["error"] != "composition_invalid" {
		t.Fatalf("error = %#v, want composition_invalid", body["error"])
	}
}

func TestPassThroughClientErrorMapsNotFound(t *testing.T) {
	rec := httptest.NewRecorder()
	err := &engine.UpstreamError{
		Method: http.MethodPut,
		Path:   "/v1/sessions/s1/composition",
		Status: http.StatusNotFound,
		Body:   `{"detail":"session not found"}`,
	}
	if !passThroughClientError(rec, err) {
		t.Fatal("404 应被透传")
	}
	if rec.Code != http.StatusNotFound {
		t.Fatalf("status = %d, want 404", rec.Code)
	}
	if !strings.Contains(rec.Body.String(), CodeNotFound) {
		t.Fatalf("响应应带 %s: %s", CodeNotFound, rec.Body.String())
	}
}

func TestPassThroughClientErrorIgnoresServerErrors(t *testing.T) {
	rec := httptest.NewRecorder()
	err := &engine.UpstreamError{Status: http.StatusBadGateway, Body: `{"detail":"engine down"}`}
	if passThroughClientError(rec, err) {
		t.Fatal("5xx 不应由校验透传路径处理")
	}
}
