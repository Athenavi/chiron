package api

import (
	"context"
	"encoding/base64"
	"encoding/json"
	"net/http"
	"strings"
	"testing"
	"time"
)

func TestEncodeCuaOpUsesDedicatedOpAndDeviceTimeout(t *testing.T) {
	opReq, err := encodeCuaOp(deviceCuaRequest{
		Method: "tools/call",
		Params: map[string]any{"name": "cua-driver_list_windows", "arguments": map[string]any{}},
	})
	if err != nil {
		t.Fatalf("encode: %v", err)
	}
	if opReq.Op != "cua" {
		t.Fatalf("op = %q, want cua", opReq.Op)
	}
	if opReq.TimeoutMS != int(deviceCuaCallTimeout/time.Millisecond) {
		t.Fatalf("timeout_ms = %d", opReq.TimeoutMS)
	}
	raw, err := base64.StdEncoding.DecodeString(opReq.DataB64)
	if err != nil {
		t.Fatalf("decode payload: %v", err)
	}
	var got deviceCuaRequest
	if err := json.Unmarshal(raw, &got); err != nil {
		t.Fatalf("unmarshal payload: %v", err)
	}
	if got.Method != "tools/call" || got.Params["name"] != "cua-driver_list_windows" {
		t.Fatalf("payload = %+v", got)
	}

	listOp, err := encodeCuaOp(deviceCuaRequest{Method: "tools/list"})
	if err != nil {
		t.Fatalf("encode list: %v", err)
	}
	if listOp.TimeoutMS != int(deviceCuaListTimeout/time.Millisecond) {
		t.Fatalf("list timeout_ms = %d", listOp.TimeoutMS)
	}
}

func TestDecodeCuaResult(t *testing.T) {
	payload := base64.StdEncoding.EncodeToString([]byte(`{"tools":[{"name":"cua-driver_list_windows"}]}`))
	got, err := decodeCuaResult(deviceOpResponse{OK: true, DataB64: payload})
	if err != nil {
		t.Fatalf("decode: %v", err)
	}
	tools, ok := got["tools"].([]any)
	if !ok || len(tools) != 1 {
		t.Fatalf("tools = %#v", got["tools"])
	}

	if _, err := decodeCuaResult(deviceOpResponse{OK: false, Error: "boom"}); err == nil || err.Error() != "boom" {
		t.Fatalf("want error boom, got %v", err)
	}
	if _, err := decodeCuaResult(deviceOpResponse{OK: true, DataB64: "%%%"}); err == nil {
		t.Fatal("want invalid base64 error")
	}
	if _, err := decodeCuaResult(deviceOpResponse{OK: true, DataB64: base64.StdEncoding.EncodeToString([]byte(`null`))}); err == nil {
		t.Fatal("want empty result error")
	}
}

func TestCallDeviceCuaRejectsUnsupportedMethodBeforeDispatch(t *testing.T) {
	_, err := callDeviceCua(context.Background(), "t", "u", "d", deviceCuaRequest{Method: "initialize"})
	if err == nil || !strings.Contains(err.Error(), "unsupported cua method") {
		t.Fatalf("err = %v", err)
	}
	_, err = callDeviceCua(context.Background(), "t", "u", "d", deviceCuaRequest{Method: "tools/call"})
	if err == nil || !strings.Contains(err.Error(), "params.name") {
		t.Fatalf("err = %v", err)
	}
	if strings.Contains(err.Error(), "device offline") {
		t.Fatalf("should fail validation before dispatch: %v", err)
	}
}

func TestDeviceCuaHandlerRejectsNonClientProject(t *testing.T) {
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
			h := deviceCuaHandler(func(_ context.Context, id string) (deviceProject, bool) {
				if id != "p-1" {
					t.Fatalf("lookup id = %q, want p-1", id)
				}
				return tc.project, tc.found
			})
			rec := doDeviceHandlerPost(t, h, "/v1/device-cua/p-1", `{"method":"tools/list"}`)
			assertDeviceHandlerError(t, rec, http.StatusConflict, "cua_driver_device_unavailable",
				"cua-driver must run on the user's desktop")
		})
	}
}

func TestDeviceCuaHandlerRejectsInvalidBodyAndMethod(t *testing.T) {
	h := deviceCuaHandler(clientProjectLookup("p-1", "dev-cua-invalid-request"))

	rec := doDeviceHandlerPost(t, h, "/v1/device-cua/p-1", `{"method":`)
	assertDeviceHandlerError(t, rec, http.StatusBadRequest, "invalid_body", "invalid JSON body")

	rec = doDeviceHandlerPost(t, h, "/v1/device-cua/p-1", `{"method":"initialize"}`)
	assertDeviceHandlerError(t, rec, http.StatusBadRequest, "invalid_cua_method",
		"cua method must be tools/list or tools/call")
}

func TestDeviceCuaHandlerReturnsBadGatewayWhenDeviceOffline(t *testing.T) {
	// 不注册设备连接：cua-driver 只能经设备桥在用户桌面执行，设备不可用时必须 502，
	// 不能回落服务端本机直连。
	h := deviceCuaHandler(clientProjectLookup("p-1", "dev-cua-handler-offline"))
	rec := doDeviceHandlerPost(t, h, "/v1/device-cua/p-1", `{"method":"tools/list"}`)
	assertDeviceHandlerError(t, rec, http.StatusBadGateway, "cua_driver_device_call_failed", "device_offline")
}

func TestDeviceCuaHandlerNotFoundWithoutProjectID(t *testing.T) {
	h := deviceCuaHandler(func(context.Context, string) (deviceProject, bool) {
		t.Fatal("空项目 ID 不应查询项目")
		return deviceProject{}, false
	})
	for _, target := range []string{"/v1/device-cua/", "/v1/device-cua"} {
		rec := doDeviceHandlerPost(t, h, target, `{"method":"tools/list"}`)
		if rec.Code != http.StatusNotFound {
			t.Fatalf("%s status = %d, want 404", target, rec.Code)
		}
	}
}

func TestDeviceCuaHandlerExecutesOnOnlineDevice(t *testing.T) {
	const device = "dev-cua-online-roundtrip"
	raw, err := json.Marshal(map[string]any{
		"tools": []any{map[string]any{"name": "cua-driver_list_windows"}},
	})
	if err != nil {
		t.Fatalf("marshal device reply: %v", err)
	}
	got := startOnlineDevice(t, device, func(deviceOpRequest) deviceOpResponse {
		return deviceOpResponse{OK: true, DataB64: base64.StdEncoding.EncodeToString(raw)}
	})

	h := deviceCuaHandler(clientProjectLookup("p-cua", device))
	rec := doDeviceHandlerPost(t, h, "/v1/device-cua/p-cua", `{"method":"tools/list"}`)
	if rec.Code != http.StatusOK {
		t.Fatalf("status = %d, want 200; body=%s", rec.Code, rec.Body.String())
	}

	select {
	case req := <-got:
		if req.Op != "cua" {
			t.Fatalf("device op = %q, want cua", req.Op)
		}
		if req.TimeoutMS != int(deviceCuaListTimeout/time.Millisecond) {
			t.Fatalf("timeout_ms = %d, want %d", req.TimeoutMS, int(deviceCuaListTimeout/time.Millisecond))
		}
		payload, err := base64.StdEncoding.DecodeString(req.DataB64)
		if err != nil {
			t.Fatalf("decode device payload: %v", err)
		}
		var op deviceCuaRequest
		if err := json.Unmarshal(payload, &op); err != nil {
			t.Fatalf("unmarshal device payload: %v", err)
		}
		if op.Method != "tools/list" {
			t.Fatalf("device payload = %+v", op)
		}
	case <-time.After(2 * time.Second):
		t.Fatal("设备未收到 cua 操作")
	}

	var resp struct {
		Success bool `json:"success"`
		Data    struct {
			Tools []map[string]any `json:"tools"`
		} `json:"data"`
	}
	if err := json.Unmarshal(rec.Body.Bytes(), &resp); err != nil {
		t.Fatalf("decode response: %v; body=%s", err, rec.Body.String())
	}
	if !resp.Success || len(resp.Data.Tools) != 1 ||
		resp.Data.Tools[0]["name"] != "cua-driver_list_windows" {
		t.Fatalf("unexpected response: %s", rec.Body.String())
	}
}
