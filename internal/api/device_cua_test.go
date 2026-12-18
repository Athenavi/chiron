package api

import (
	"context"
	"encoding/base64"
	"encoding/json"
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
