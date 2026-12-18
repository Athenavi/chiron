package api

// 设备浏览器/桌面控制 Handler 的 HTTP 边界回归：服务端只负责经设备桥转发，
// 非 client 项目、非法请求与设备不可用都必须 fail-closed，不能回落本机执行。

import (
	"context"
	"encoding/json"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"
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
