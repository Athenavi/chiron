package api

// ── 设备桌面控制（cua-driver）转发 ──
//
// 远程模式下 cua-driver 必须在**用户自己的桌面客户端**上运行：它驱动的是用户
// 眼前的窗口、键鼠与 UIA 树。若让服务端 Python 引擎直接拉起 cua-driver，模型
// 看到的会是服务器会话（常为无桌面/错误机器），更糟的是用户以为在操作自己的
// 电脑而实际执行在服务端。因此：
//
//	Python 引擎 ──HTTP──► /v1/device-cua/<projectID>
//	                          └─► deviceHub.Call(op=cua) ──► /ws/device-fs
//	                                                          └─► Electron 主进程
//	                                                                └─► 本机 cua-driver.exe mcp
//
// 与 device-browser 同口径：只接受内部令牌、只接受 provider=client 的项目；
// 非设备项目返回 409，引擎侧据此拒绝执行而**不回落**到服务端直连。
// 端点只暴露 MCP 的两条只读/动作入口（tools/list / tools/call），参数原样透传，
// 不在 Go 侧复制工具清单（避免契约出现第二个真相源）。

import (
	"context"
	"encoding/base64"
	"encoding/json"
	"errors"
	"fmt"
	"net/http"
	"strings"
	"time"
)

const (
	// deviceCuaListTimeout：回合开始时的工具发现不应让会话等太久（桌面离线/卡住时
	// 10s 内放弃，后续调用再按需重试）。
	deviceCuaListTimeout = 10 * time.Second
	// deviceCuaCallTimeout 比桌面端代理单次 MCP 调用略长，留出 WebSocket 排队与
	// 跨副本转发余量；两层超时让卡住的客户端表现为明确错误而不是永久挂起。
	deviceCuaCallTimeout = 60 * time.Second
	// deviceCuaContextMargin 让设备连接层计时先到，响应报错更具体。
	deviceCuaContextMargin = 2 * time.Second
)

func cuaTimeoutFor(method string) time.Duration {
	if method == "tools/list" {
		return deviceCuaListTimeout
	}
	return deviceCuaCallTimeout
}

type deviceCuaRequest struct {
	Method string         `json:"method"`
	Params map[string]any `json:"params,omitempty"`
}

func encodeCuaOp(req deviceCuaRequest) (deviceOpRequest, error) {
	raw, err := json.Marshal(req)
	if err != nil {
		return deviceOpRequest{}, fmt.Errorf("encode cua op: %w", err)
	}
	return deviceOpRequest{
		Op:        "cua",
		DataB64:   base64.StdEncoding.EncodeToString(raw),
		TimeoutMS: int(cuaTimeoutFor(req.Method) / time.Millisecond),
	}, nil
}

func decodeCuaResult(resp deviceOpResponse) (map[string]any, error) {
	if !resp.OK {
		if resp.Error == "" {
			return nil, errors.New("device cua call failed")
		}
		return nil, errors.New(resp.Error)
	}
	raw, err := base64.StdEncoding.DecodeString(resp.DataB64)
	if err != nil {
		return nil, fmt.Errorf("decode cua result: %w", err)
	}
	var out map[string]any
	if err := json.Unmarshal(raw, &out); err != nil {
		return nil, fmt.Errorf("parse cua result: %w", err)
	}
	if out == nil {
		return nil, errors.New("empty cua result")
	}
	return out, nil
}

func callDeviceCua(
	ctx context.Context, tenant, user, device string, req deviceCuaRequest,
) (map[string]any, error) {
	switch strings.TrimSpace(req.Method) {
	case "tools/list", "tools/call":
	default:
		return nil, fmt.Errorf("unsupported cua method: %s", req.Method)
	}
	if req.Method == "tools/call" {
		name, _ := req.Params["name"].(string)
		if strings.TrimSpace(name) == "" {
			return nil, errors.New("cua tools/call requires params.name")
		}
	}
	opReq, err := encodeCuaOp(req)
	if err != nil {
		return nil, err
	}

	timeout := cuaTimeoutFor(req.Method)
	callCtx, cancel := context.WithTimeout(ctx, timeout+deviceCuaContextMargin)
	defer cancel()

	resp, err := deviceHubSingleton.Call(callCtx, tenant, user, device, opReq)
	if err != nil {
		if errors.Is(err, context.DeadlineExceeded) {
			return nil, fmt.Errorf(
				"device cua timeout after %s: the desktop client did not respond", timeout)
		}
		return nil, err
	}
	return decodeCuaResult(resp)
}

// DeviceCuaHandler 暴露 `POST /v1/device-cua/{projectID}`，由 internalTokenMW 包裹。
func DeviceCuaHandler() http.HandlerFunc {
	return deviceCuaHandler(deviceProjectByID)
}

func deviceCuaHandler(lookup deviceProjectLookup) http.HandlerFunc {
	return func(w http.ResponseWriter, r *http.Request) {
		rest := strings.TrimPrefix(r.URL.Path, "/v1/device-cua/")
		if rest == r.URL.Path || rest == "" {
			http.NotFound(w, r)
			return
		}
		proj, ok := lookup(r.Context(), rest)
		if !ok || proj.Provider != smProviderClient || proj.DeviceID == "" {
			JSONWithCode(w, http.StatusConflict, "cua_driver_device_unavailable", nil,
				"project is not backed by a desktop client; cua-driver must run on the user's desktop")
			return
		}

		var body deviceCuaRequest
		if err := json.NewDecoder(r.Body).Decode(&body); err != nil {
			JSONWithCode(w, http.StatusBadRequest, "invalid_body", nil, "invalid JSON body")
			return
		}
		if body.Method != "tools/list" && body.Method != "tools/call" {
			JSONWithCode(w, http.StatusBadRequest, "invalid_cua_method", nil,
				"cua method must be tools/list or tools/call")
			return
		}

		result, err := callDeviceCua(r.Context(), proj.Tenant, proj.User, proj.DeviceID, body)
		if err != nil {
			JSONWithCode(w, http.StatusBadGateway, "cua_driver_device_call_failed", nil, err.Error())
			return
		}
		OK(w, result)
	}
}
