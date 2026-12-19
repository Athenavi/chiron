package api

// 设备浏览器/桌面控制 Handler 的 HTTP 边界回归：服务端只负责经设备桥转发，
// 非 client 项目、非法请求与设备不可用都必须 fail-closed，不能回落本机执行。

import (
	"context"
	"encoding/base64"
	"encoding/json"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"
	"time"

	"github.com/gorilla/websocket"
)

func doDeviceHandlerPost(t *testing.T, h http.HandlerFunc, target, body string) *httptest.ResponseRecorder {
	t.Helper()
	req := httptest.NewRequest(http.MethodPost, target, strings.NewReader(body))
	req.Header.Set("Content-Type", "application/json")
	rec := httptest.NewRecorder()
	h.ServeHTTP(rec, req)
	return rec
}

func assertDeviceHandlerError(t *testing.T, rec *httptest.ResponseRecorder, wantStatus int, wantCode, wantError string) {
	t.Helper()
	if rec.Code != wantStatus {
		t.Fatalf("status = %d, want %d; body=%s", rec.Code, wantStatus, rec.Body.String())
	}
	var resp APIResponse
	if err := json.Unmarshal(rec.Body.Bytes(), &resp); err != nil {
		t.Fatalf("decode response: %v; body=%s", err, rec.Body.String())
	}
	if resp.Success {
		t.Fatalf("success = true, want false; body=%s", rec.Body.String())
	}
	if resp.Code != wantCode {
		t.Fatalf("code = %q, want %q; body=%s", resp.Code, wantCode, rec.Body.String())
	}
	if !strings.Contains(resp.Error, wantError) {
		t.Fatalf("error = %q, want substring %q", resp.Error, wantError)
	}
}

func clientProjectLookup(projectID, deviceID string) deviceProjectLookup {
	return func(_ context.Context, id string) (deviceProject, bool) {
		if id != projectID {
			return deviceProject{}, false
		}
		return deviceProject{
			ID:       id,
			Tenant:   "1",
			User:     "u",
			Provider: smProviderClient,
			DeviceID: deviceID,
		}, true
	}
}

func TestDeviceBrowserHandlerRejectsNonClientProject(t *testing.T) {
	cases := []struct {
		name    string
		found   bool
		project deviceProject
	}{
		{name: "missing", found: false},
		{name: "server project", found: true, project: deviceProject{ID: "p-1", Provider: smProviderServer}},
		{name: "client without device", found: true, project: deviceProject{ID: "p-1", Provider: smProviderClient}},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			h := deviceBrowserHandler(func(_ context.Context, id string) (deviceProject, bool) {
				if id != "p-1" {
					t.Fatalf("lookup id = %q, want p-1", id)
				}
				return tc.project, tc.found
			})
			rec := doDeviceHandlerPost(t, h, "/v1/device-browser/p-1", `{"op":"navigate","params":{"url":"https://example.com"}}`)
			assertDeviceHandlerError(t, rec, http.StatusConflict, "browser_device_unavailable", "desktop client")
		})
	}
}

func TestDeviceBrowserHandlerRejectsInvalidJSON(t *testing.T) {
	h := deviceBrowserHandler(clientProjectLookup("p-1", "dev-browser-invalid-json"))
	rec := doDeviceHandlerPost(t, h, "/v1/device-browser/p-1", `{"op":`)
	assertDeviceHandlerError(t, rec, http.StatusBadRequest, "invalid_body", "invalid JSON body")
}

func TestDeviceBrowserHandlerReturnsBadGatewayWhenDeviceOffline(t *testing.T) {
	// 不注册设备连接：浏览器操作只能经设备桥执行，设备不可用时必须 502，不能回落无头浏览器。
	h := deviceBrowserHandler(clientProjectLookup("p-1", "dev-browser-handler-offline"))
	rec := doDeviceHandlerPost(t, h, "/v1/device-browser/p-1",
		`{"op":"navigate","params":{"url":"https://example.com"},"session_id":"s-1"}`)
	assertDeviceHandlerError(t, rec, http.StatusBadGateway, "browser_device_call_failed", "device_offline")
}

func TestEncodeBrowserOpUsesDedicatedOpAndDeviceTimeout(t *testing.T) {
	opReq, err := encodeBrowserOp(browserOpRequest{
		Op:        "navigate",
		Params:    map[string]any{"url": "https://example.com", "tab_id": 2},
		SessionID: "s-1",
	})
	if err != nil {
		t.Fatalf("encode: %v", err)
	}
	if opReq.Op != "browser" {
		t.Fatalf("op = %q, want browser", opReq.Op)
	}
	if opReq.TimeoutMS != int(deviceBrowserTimeout/time.Millisecond) {
		t.Fatalf("timeout_ms = %d, want %d", opReq.TimeoutMS, int(deviceBrowserTimeout/time.Millisecond))
	}
	raw, err := base64.StdEncoding.DecodeString(opReq.DataB64)
	if err != nil {
		t.Fatalf("decode payload: %v", err)
	}
	var got browserOpRequest
	if err := json.Unmarshal(raw, &got); err != nil {
		t.Fatalf("unmarshal payload: %v", err)
	}
	if got.Op != "navigate" || got.SessionID != "s-1" {
		t.Fatalf("payload = %+v", got)
	}
	if got.Params["url"] != "https://example.com" || got.Params["tab_id"] != float64(2) {
		t.Fatalf("params = %#v", got.Params)
	}
}

func TestDeviceBrowserHandlerRejectsInvalidOp(t *testing.T) {
	h := deviceBrowserHandler(clientProjectLookup("p-1", "dev-browser-invalid-op"))
	rec := doDeviceHandlerPost(t, h, "/v1/device-browser/p-1", `{"op":""}`)
	assertDeviceHandlerError(t, rec, http.StatusBadRequest, "invalid_browser_op", "browser op is required")
	rec = doDeviceHandlerPost(t, h, "/v1/device-browser/p-1", `{"op":"shell"}`)
	assertDeviceHandlerError(t, rec, http.StatusBadRequest, "invalid_browser_op", "unsupported browser op")
}

func TestCallDeviceBrowserRejectsUnsupportedOpBeforeDispatch(t *testing.T) {
	_, err := callDeviceBrowser(context.Background(), "t", "u", "dev-missing", browserOpRequest{Op: "shell"})
	if err == nil || !strings.Contains(err.Error(), "unsupported browser op") {
		t.Fatalf("err = %v", err)
	}
	if strings.Contains(err.Error(), "device_offline") || strings.Contains(err.Error(), "timeout") {
		t.Fatalf("should fail validation before dispatch: %v", err)
	}
	_, err = callDeviceBrowser(context.Background(), "t", "u", "dev-missing", browserOpRequest{})
	if err == nil || !strings.Contains(err.Error(), "browser op is required") {
		t.Fatalf("err = %v", err)
	}
}

func TestDecodeBrowserResultFailsClosedOnNotOKWithoutError(t *testing.T) {
	// 设备明确回 OK=false 却没给原因时必须按失败处理，不能把零值当成功交给模型。
	if _, err := decodeBrowserResult(deviceOpResponse{OK: false}); err == nil {
		t.Fatal(`decodeBrowserResult(OK=false, Error="") err = nil, want failure`)
	}
	if _, err := decodeBrowserResult(deviceOpResponse{OK: false, Error: "boom"}); err == nil || err.Error() != "boom" {
		t.Fatalf("decodeBrowserResult err = %v, want boom", err)
	}
}

func TestDeviceBrowserHandlerNotFoundWithoutProjectID(t *testing.T) {
	h := deviceBrowserHandler(func(context.Context, string) (deviceProject, bool) {
		t.Fatal("空项目 ID 不应查询项目")
		return deviceProject{}, false
	})
	for _, target := range []string{"/v1/device-browser/", "/v1/device-browser"} {
		rec := doDeviceHandlerPost(t, h, target, `{}`)
		if rec.Code != http.StatusNotFound {
			t.Fatalf("%s status = %d, want 404", target, rec.Code)
		}
	}
}

// startOnlineDevice 起一个真实的 /ws/device-fs 设备替身：注册到生产 singleton hub，
// 收到 op 就发到返回的 channel，并用 respond 生成回包。用于验证"设备在线时确实经设备桥
// 执行"的端到端路径（与离线 502 用例互补）。
func startOnlineDevice(
	t *testing.T, device string, respond func(deviceOpRequest) deviceOpResponse,
) <-chan deviceOpRequest {
	t.Helper()
	srv := httptest.NewServer(deviceServerHandler(t, deviceHubSingleton, "1", "u", device))
	t.Cleanup(srv.Close)

	wsURL := "ws" + strings.TrimPrefix(srv.URL, "http")
	client, _, err := websocket.DefaultDialer.Dial(wsURL, nil)
	if err != nil {
		t.Fatalf("dial device ws: %v", err)
	}
	t.Cleanup(func() { _ = client.Close() })

	got := make(chan deviceOpRequest, 4)
	go func() {
		for {
			var req deviceOpRequest
			if err := client.ReadJSON(&req); err != nil {
				return
			}
			got <- req
			resp := respond(req)
			resp.ID = req.ID
			_ = client.WriteJSON(resp)
		}
	}()
	waitOnline(t, deviceHubSingleton, "1", "u", device)
	return got
}

func TestDeviceBrowserHandlerExecutesOnOnlineDevice(t *testing.T) {
	const device = "dev-browser-online-roundtrip"
	raw, err := json.Marshal(map[string]any{
		"result": map[string]any{"ok": true, "url": "https://example.com"},
		"events": []any{map[string]any{"phase": "done", "action": "navigate"}},
	})
	if err != nil {
		t.Fatalf("marshal device reply: %v", err)
	}
	got := startOnlineDevice(t, device, func(deviceOpRequest) deviceOpResponse {
		return deviceOpResponse{OK: true, DataB64: base64.StdEncoding.EncodeToString(raw)}
	})

	h := deviceBrowserHandler(clientProjectLookup("p-1", device))
	rec := doDeviceHandlerPost(t, h, "/v1/device-browser/p-1",
		`{"op":"navigate","params":{"url":"https://example.com"},"session_id":"sess-1"}`)
	if rec.Code != http.StatusOK {
		t.Fatalf("status = %d, want 200; body=%s", rec.Code, rec.Body.String())
	}

	select {
	case req := <-got:
		if req.Op != "browser" {
			t.Fatalf("device op = %q, want browser", req.Op)
		}
		if req.TimeoutMS != int(deviceBrowserTimeout/time.Millisecond) {
			t.Fatalf("timeout_ms = %d, want %d", req.TimeoutMS, int(deviceBrowserTimeout/time.Millisecond))
		}
		payload, err := base64.StdEncoding.DecodeString(req.DataB64)
		if err != nil {
			t.Fatalf("decode device payload: %v", err)
		}
		var op browserOpRequest
		if err := json.Unmarshal(payload, &op); err != nil {
			t.Fatalf("unmarshal device payload: %v", err)
		}
		if op.Op != "navigate" || op.SessionID != "sess-1" || op.Params["url"] != "https://example.com" {
			t.Fatalf("device payload = %+v", op)
		}
	case <-time.After(2 * time.Second):
		t.Fatal("设备未收到 browser 操作")
	}

	var resp struct {
		Success bool `json:"success"`
		Data    struct {
			Result map[string]any      `json:"result"`
			Events []browserTraceEvent `json:"events"`
		} `json:"data"`
	}
	if err := json.Unmarshal(rec.Body.Bytes(), &resp); err != nil {
		t.Fatalf("decode response: %v; body=%s", err, rec.Body.String())
	}
	if !resp.Success || resp.Data.Result["url"] != "https://example.com" || len(resp.Data.Events) != 1 ||
		resp.Data.Events[0].Action != "navigate" {
		t.Fatalf("unexpected response: %s", rec.Body.String())
	}
}
