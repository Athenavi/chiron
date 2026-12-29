package api

// ── 设备浏览器操作转发（S1）──
//
// 目标：让 agent 的 browser_* 调用在**用户自己的桌面客户端**上执行，而不是在服务端
// 起一个无头 Chromium。动机是内存：一个 Chromium 实例 100–300MB，团队并发时比推理
// 还占地方；而浏览器本来就该跑在"用户眼前那一块"上。
//
// 复用现有设备通道，不新造通道：
//
//	Python 引擎 ──HTTP──► /v1/device-browser/<projectID>
//	                          └─► deviceHub.Call(op=browser) ──► /ws/device-fs
//	                                                              └─► Electron 主进程
//	                                                                    └─► WebContentsView
//
// 为什么走 deviceHub 而不是另开一条 WS：请求-响应配对、超时、跨网关副本路由（Redis
// req:/resp:）、断线检测、票据撤销监控都已经在 device_fs.go 里做好了。重造一遍只会
// 得到一套行为不一致、且少了这些保护的平行实现。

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

// deviceBrowserTimeout 是单条浏览器操作的上限。
//
// 比文件操作长：navigate 要等 domcontentloaded，click 要等元素可交互，页面慢时
// 10s 是不够的。但不能无限 —— 引擎侧也有一层超时，两层都设是为了让"客户端卡住"
// 表现为一条明确的错误而不是会话永久挂起。
const deviceBrowserTimeout = 45 * time.Second

// deviceBrowserAllowedOps 是设备端支持的 browser op 白名单。
//
// 参数继续透传（语义归引擎），但 op 是有限枚举：未知 op 在 Go 侧就拒绝，
// 不用把请求发到用户桌面再等 device-browser.cjs 报 unsupported。
var deviceBrowserAllowedOps = map[string]struct{}{
	"navigate":   {},
	"click":      {},
	"type":       {},
	"read":       {},
	"screenshot": {},
	"scroll":     {},
	"get_state":  {},
	"tab_list":   {},
	"tab_create": {},
	"tab_switch": {},
	"tab_close":  {},
}

func isDeviceBrowserOpAllowed(op string) bool {
	_, ok := deviceBrowserAllowedOps[strings.TrimSpace(op)]
	return ok
}

// browserOpRequest 是发给设备端的一条浏览器操作。
//
// Params 用 map 而不是逐字段展开：browser_* 有 11 个工具、参数各不相同（selector /
// text / direction / amount / full_page …），逐个建模会让 Go 侧成为工具契约的第二
// 个真相源 —— 工具加一个参数就要同步改三处。这里只做**透传**，语义由引擎侧定义。
type browserOpRequest struct {
	// Op 是工具名去掉 `browser_` 前缀后的部分：navigate / click / type / read /
	// screenshot / scroll / get_state / tab_list / tab_create / tab_switch / tab_close。
	Op string `json:"op"`
	// Params 是原样透传的工具参数。
	Params map[string]any `json:"params,omitempty"`
	// SessionID 用于设备端把操作归到正确的浏览器视图上（一个客户端可能有多个会话
	// 各开一个面板）。缺省时设备端用默认视图。
	SessionID string `json:"session_id,omitempty"`
}

// browserTraceEvent 是**过程**的一条记录，用于服务端审计与 agent 上下文。
//
// 用户明确要求"调用过程和结果实时上传"：只回最终结果是不够的，agent 需要在页面
// 加载失败、元素没找到时看到中间发生了什么，审计也需要"点了哪里"而不只是"点了"。
type browserTraceEvent struct {
	// Phase: start | element | done | error
	Phase string `json:"phase"`
	// Action 是操作名（navigate / click …），便于按动作聚合审计。
	Action string `json:"action"`
	// Target 是操作对象：url 或 selector。**不含页面内容**（体积与隐私）。
	Target string `json:"target,omitempty"`
	// Detail 是给人看的短说明（"点击 · 提交按钮"）。
	Detail string `json:"detail,omitempty"`
	// ElapsedMS 是该阶段耗时。
	ElapsedMS int64 `json:"elapsed_ms,omitempty"`
	// At 是客户端时钟（Unix 毫秒）。仅作参考：服务端以自己的接收时间为审计真相。
	At int64 `json:"at,omitempty"`
}

// deviceBrowserResult 是设备端回传的执行结果。
//
// Result 与 browser_* 工具的返回结构一致，引擎直接把它当成工具结果；Events 是过程。
type deviceBrowserResult struct {
	Result map[string]any      `json:"result,omitempty"`
	Events []browserTraceEvent `json:"events,omitempty"`
}

// encodeBrowserOp 把浏览器请求塞进通用 deviceOpRequest。
//
// 复用 Op 字段会与文件操作的名字空间冲突（"read" 在两边含义不同），所以固定用
// `browser` 这个 op，真正的动作用 Browser.Op 表达。载荷走 DataB64：它与文件写入
// 共用同一条通道，二进制安全，不会被 JSON 嵌套转义放大。
func encodeBrowserOp(req browserOpRequest) (deviceOpRequest, error) {
	raw, err := json.Marshal(req)
	if err != nil {
		return deviceOpRequest{}, fmt.Errorf("encode browser op: %w", err)
	}
	return deviceOpRequest{
		Op:      "browser",
		DataB64: base64.StdEncoding.EncodeToString(raw),
		// 不设 TimeoutMS 时 deviceHub 会用缺省 15s，比这里的 45s 先到，慢页面会被
		// 误报成超时。与 cua 一致：请求里带上本操作的上限，让外层 45s 成为实际截止。
		TimeoutMS: int(deviceBrowserTimeout / time.Millisecond),
	}, nil
}

// decodeBrowserResult 解析设备端回包。
func decodeBrowserResult(resp deviceOpResponse) (deviceBrowserResult, error) {
	if !resp.OK {
		if resp.Error != "" {
			return deviceBrowserResult{}, errors.New(resp.Error)
		}
		// 设备明确回了失败却没给原因：按失败处理，不能把零值当成功交给模型去
		// 编造"操作已完成"（与 decodeCuaResult 同一 fail-closed 口径）。
		return deviceBrowserResult{}, errors.New("device browser call failed")
	}
	raw, err := base64.StdEncoding.DecodeString(resp.DataB64)
	if err != nil {
		return deviceBrowserResult{}, fmt.Errorf("decode browser result: %w", err)
	}
	var out deviceBrowserResult
	if err := json.Unmarshal(raw, &out); err != nil {
		return deviceBrowserResult{}, fmt.Errorf("parse browser result: %w", err)
	}
	return out, nil
}

// callDeviceBrowser 执行一条浏览器操作。
func callDeviceBrowser(
	ctx context.Context, tenant, user, device string, req browserOpRequest,
) (deviceBrowserResult, error) {
	op := strings.TrimSpace(req.Op)
	if op == "" {
		return deviceBrowserResult{}, errors.New("browser op is required")
	}
	if !isDeviceBrowserOpAllowed(op) {
		return deviceBrowserResult{}, fmt.Errorf("unsupported browser op: %s", op)
	}
	req.Op = op
	opReq, err := encodeBrowserOp(req)
	if err != nil {
		return deviceBrowserResult{}, err
	}

	callCtx, cancel := context.WithTimeout(ctx, deviceBrowserTimeout)
	defer cancel()

	resp, err := deviceHubSingleton.Call(callCtx, tenant, user, device, opReq)
	if err != nil {
		// 最常见的原因是"设备不在线"。必须翻译成**可行动**的错误：引擎据此提示
		// 用户"改用桌面端连接"，而不是一句无从下手的 timeout。
		if errors.Is(err, context.DeadlineExceeded) {
			return deviceBrowserResult{}, fmt.Errorf(
				"device browser timeout after %s: the desktop client did not respond",
				deviceBrowserTimeout)
		}
		return deviceBrowserResult{}, err
	}
	return decodeBrowserResult(resp)
}

// DeviceBrowserHandler 暴露 `POST /v1/device-browser/{projectID}`，由 internalTokenMW 包裹。
//
// 与 device-webdav 同口径：**只接受内部令牌**。这个端点能把任意操作发到用户机器上的
// 浏览器，等于一份远端控制能力，绝不能暴露给普通会话令牌。
//
// 只接受 provider=client 的项目：服务端项目没有"用户的设备"，浏览器无处可跑。
func DeviceBrowserHandler() http.HandlerFunc {
	return deviceBrowserHandler(deviceProjectByID)
}

func deviceBrowserHandler(lookup deviceProjectLookup) http.HandlerFunc {
	return func(w http.ResponseWriter, r *http.Request) {
		rest := strings.TrimPrefix(r.URL.Path, "/v1/device-browser/")
		if rest == r.URL.Path || rest == "" {
			http.NotFound(w, r)
			return
		}
		proj, ok := lookup(r.Context(), rest)
		if !ok || proj.Provider != smProviderClient || proj.DeviceID == "" {
			// 非 client 项目/缺设备 ⇒ 无用户桌面；服务端禁止回落无头浏览器。
			JSONWithCode(w, http.StatusConflict, "browser_device_unavailable", nil,
				"project is not backed by a desktop client; browser tools need a client device")
			return
		}

		var body struct {
			Op        string         `json:"op"`
			Params    map[string]any `json:"params"`
			SessionID string         `json:"session_id"`
		}
		if err := json.NewDecoder(r.Body).Decode(&body); err != nil {
			JSONWithCode(w, http.StatusBadRequest, "invalid_body", nil, "invalid JSON body")
			return
		}
		op := strings.TrimSpace(body.Op)
		if op == "" {
			JSONWithCode(w, http.StatusBadRequest, "invalid_browser_op", nil, "browser op is required")
			return
		}
		if !isDeviceBrowserOpAllowed(op) {
			JSONWithCode(w, http.StatusBadRequest, "invalid_browser_op", nil,
				fmt.Sprintf("unsupported browser op: %s", op))
			return
		}

		result, err := callDeviceBrowser(r.Context(), proj.Tenant, proj.User, proj.DeviceID,
			browserOpRequest{Op: op, Params: body.Params, SessionID: body.SessionID})
		if err != nil {
			JSONWithCode(w, http.StatusBadGateway, "browser_device_call_failed", nil, err.Error())
			return
		}
		OK(w, result)
	}
}
