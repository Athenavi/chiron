package api

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"io"
	"net/http"
	"net/url"
	"os"
	"regexp"
	"strings"
	"time"
)

// ComponentHandler 暴露「本地组件管理」控制面：
//
//	GET  /v1/admin/components                 组件列表（状态/端口/自愈/错误原因）
//	POST /v1/admin/components/{id}/{action}   启停/重启/安装/卸载/重置自愈
//	GET  /v1/admin/components/{id}/config     组件配置 + 字段 schema
//	PUT  /v1/admin/components/{id}/config     保存配置
//	GET  /v1/admin/components/{id}/logs       日志尾部
//	GET  /v1/admin/components/events          安装/启停/自愈/熔断事件
//
// 桌面本地模式的真实执行器是 Electron 主进程（本地栈编排、端口分配、组件监督都在那里），
// 它通过 loopback 控制通道暴露同一组操作；网关只做鉴权、审计口径与代理，避免桌面端与
// Web 端出现两套实现。团队模式（容器/编排）没有控制通道：读接口返回 managedBy=external
// 的只读清单，写接口 fail-closed 返回 component_control_unavailable，绝不假装操作成功。
const (
	envComponentControlURL   = "CHIRON_COMPONENT_CONTROL_URL"
	envComponentControlToken = "CHIRON_COMPONENT_CONTROL_TOKEN"

	componentActionTimeout    = 135 * time.Second
	componentReadTimeout      = 30 * time.Second
	componentMaxRequestBody   = 1 << 20
	componentMaxResponseBytes = 8 << 20

	codeComponentControlUnavailable = "component_control_unavailable"
)

var componentIDPattern = regexp.MustCompile(`^[a-z0-9][a-z0-9._-]{0,63}$`)

// componentActions 是渲染进程可触发的全部组件动作。
// 白名单必须收敛在网关：控制通道本身有 token，不能让任意 action 字符串原样拼进上游路径。
var componentActions = map[string]bool{
	"start":           true,
	"stop":            true,
	"restart":         true,
	"install":         true,
	"uninstall":       true,
	"self-heal-reset": true,
}

// componentExternalList 是团队/外部托管模式下的只读组件清单。
// 顺序与前端页签顺序一致，也解释了「为什么这里没有开关」。
func componentExternalList() []map[string]interface{} {
	items := []struct {
		id   string
		kind string
		port string
	}{
		{"knowledge-service", "service", "dynamic"},
		{"xerj", "service", "fixed"},
		{"mcp-broker", "service", "dynamic"},
		{"pageindex", "package", "dynamic"},
		{"langextract", "package", "dynamic"},
	}
	out := make([]map[string]interface{}, 0, len(items))
	for _, item := range items {
		out = append(out, map[string]interface{}{
			"id":               item.id,
			"kind":             item.kind,
			"optional":         true,
			"portPolicy":       item.port,
			"installed":        nil,
			"state":            "unknown",
			"desiredState":     "unknown",
			"managedBy":        "external",
			"availableActions": []string{},
			"lastError": map[string]interface{}{
				"code":    "external_managed",
				"message": "组件由部署编排管理，网关无法直接启停",
				"hint":    "请在容器的编排配置（compose/systemd）中启停该组件",
			},
		})
	}
	return out
}

type ComponentHandler struct {
	controlURL   string
	controlToken string
	client       *http.Client
}

func NewComponentHandler() *ComponentHandler {
	return newComponentHandler(
		strings.TrimSpace(os.Getenv(envComponentControlURL)),
		strings.TrimSpace(os.Getenv(envComponentControlToken)),
		nil,
	)
}

func newComponentHandler(controlURL, controlToken string, client *http.Client) *ComponentHandler {
	if client == nil {
		// 不设全局 Timeout：读请求用短超时，install/start 这类长操作单独给预算。
		client = &http.Client{}
	}
	return &ComponentHandler{
		controlURL:   strings.TrimSpace(controlURL),
		controlToken: strings.TrimSpace(controlToken),
		client:       client,
	}
}

// configured 判断是否存在可用且安全的控制通道。
//
// 只接受 loopback：控制通道是「本机主进程」的内部面，配成外部地址不仅不可达，
// 还等于把组件启停/配置写入能力发到网络另一头。非 loopback 视为未配置（只读展示）。
func (h *ComponentHandler) configured() bool {
	if h == nil || h.controlURL == "" {
		return false
	}
	u, err := url.Parse(h.controlURL)
	if err != nil || (u.Scheme != "http" && u.Scheme != "https") || u.Hostname() == "" {
		return false
	}
	host := u.Hostname()
	return host == "127.0.0.1" || host == "::1" || host == "localhost"
}

func validComponentID(id string) bool {
	return componentIDPattern.MatchString(id)
}

type componentControlError struct {
	Code      string `json:"code"`
	Message   string `json:"message"`
	Hint      string `json:"hint,omitempty"`
	Retryable bool   `json:"retryable"`
}

// proxy 把请求转发到控制通道，并统一翻译两侧的错误/成功形状：
//   - 上游 2xx 且为 JSON  → 作为 data 交给 OK()；
//   - 上游非 2xx 且带 error 对象 → JSONWithRetryable 透传 code/message/retryable；
//   - 网络错误 / 超时 / 响应不可解析 → 503 component_control_unavailable。
func (h *ComponentHandler) proxy(
	w http.ResponseWriter,
	r *http.Request,
	method, path, query string,
	body []byte,
	timeout time.Duration,
) {
	if !h.configured() {
		JSONWithRetryable(w, http.StatusServiceUnavailable, codeComponentControlUnavailable, nil,
			"本地组件控制通道未配置：无法执行组件操作", false)
		return
	}

	target := strings.TrimRight(h.controlURL, "/") + path
	if query != "" {
		target += "?" + query
	}
	ctx, cancel := context.WithTimeout(r.Context(), timeout)
	defer cancel()

	var reader io.Reader
	if body != nil {
		reader = bytes.NewReader(body)
	}
	req, err := http.NewRequestWithContext(ctx, method, target, reader)
	if err != nil {
		JSONWithRetryable(w, http.StatusServiceUnavailable, codeComponentControlUnavailable, nil,
			"组件控制通道地址无效", false)
		return
	}
	req.Header.Set("Accept", "application/json")
	if h.controlToken != "" {
		req.Header.Set("Authorization", "Bearer "+h.controlToken)
	}
	if body != nil {
		req.Header.Set("Content-Type", "application/json")
	}

	resp, err := h.client.Do(req)
	if err != nil {
		JSONWithRetryable(w, http.StatusServiceUnavailable, codeComponentControlUnavailable, nil,
			"组件控制通道不可达："+err.Error(), true)
		return
	}
	defer resp.Body.Close()

	raw, err := io.ReadAll(io.LimitReader(resp.Body, componentMaxResponseBytes+1))
	if err != nil {
		JSONWithRetryable(w, http.StatusBadGateway, codeComponentControlUnavailable, nil,
			"读取组件控制通道响应失败："+err.Error(), true)
		return
	}
	if len(raw) > componentMaxResponseBytes {
		JSONWithRetryable(w, http.StatusBadGateway, codeComponentControlUnavailable, nil,
			"组件控制通道响应过大", false)
		return
	}

	if resp.StatusCode >= 200 && resp.StatusCode < 300 {
		var data interface{}
		if err := json.Unmarshal(raw, &data); err != nil {
			JSONWithRetryable(w, http.StatusBadGateway, codeComponentControlUnavailable, nil,
				"组件控制通道返回了非 JSON 响应", true)
			return
		}
		OK(w, data)
		return
	}

	var envelope struct {
		Error *componentControlError `json:"error"`
	}
	if err := json.Unmarshal(raw, &envelope); err == nil && envelope.Error != nil && envelope.Error.Code != "" {
		status := resp.StatusCode
		if status < 400 || status > 599 {
			status = http.StatusBadGateway
		}
		JSONWithRetryable(w, status, envelope.Error.Code, nil, envelope.Error.Message, envelope.Error.Retryable)
		return
	}
	// 上游错误没有结构化体（例如反向代理页）：不把原文 HTML 透给前端。
	JSONWithRetryable(w, http.StatusBadGateway, codeComponentControlUnavailable, nil,
		"组件控制通道返回错误（HTTP "+http.StatusText(resp.StatusCode)+"）", true)
}

// List GET /v1/admin/components
func (h *ComponentHandler) List(w http.ResponseWriter, r *http.Request) {
	if !h.configured() {
		OK(w, map[string]interface{}{
			"managedBy":  "external",
			"components": componentExternalList(),
		})
		return
	}
	h.proxy(w, r, http.MethodGet, "/components", "", nil, componentReadTimeout)
}

// Events GET /v1/admin/components/events?since=<cursor>
func (h *ComponentHandler) Events(w http.ResponseWriter, r *http.Request) {
	if !h.configured() {
		OK(w, map[string]interface{}{"managedBy": "external", "events": []interface{}{}})
		return
	}
	h.proxy(w, r, http.MethodGet, "/events", r.URL.RawQuery, nil, componentReadTimeout)
}

// Action POST /v1/admin/components/{id}/{action}
func (h *ComponentHandler) Action(w http.ResponseWriter, r *http.Request) {
	id := r.PathValue("id")
	action := r.PathValue("action")
	if !validComponentID(id) {
		JSONWithCode(w, http.StatusBadRequest, CodeInvalidRequest, nil, "非法的组件 id")
		return
	}
	if !componentActions[action] {
		JSONWithCode(w, http.StatusBadRequest, CodeInvalidRequest, nil, "不支持的组件动作："+action)
		return
	}
	body, err := io.ReadAll(io.LimitReader(r.Body, componentMaxRequestBody+1))
	if err != nil {
		BadRequest(w, "读取请求体失败："+err.Error())
		return
	}
	if len(body) > componentMaxRequestBody {
		JSONWithCode(w, http.StatusRequestEntityTooLarge, CodeInvalidRequest, nil, "请求体过大")
		return
	}
	if len(bytes.TrimSpace(body)) == 0 {
		body = []byte("{}")
	}
	timeout := componentReadTimeout
	if action == "install" || action == "uninstall" {
		timeout = componentActionTimeout
	}
	h.proxy(w, r, http.MethodPost, "/components/"+url.PathEscape(id)+"/"+url.PathEscape(action), "", body, timeout)
}

// GetConfig GET /v1/admin/components/{id}/config
func (h *ComponentHandler) GetConfig(w http.ResponseWriter, r *http.Request) {
	id := r.PathValue("id")
	if !validComponentID(id) {
		JSONWithCode(w, http.StatusBadRequest, CodeInvalidRequest, nil, "非法的组件 id")
		return
	}
	if !h.configured() {
		OK(w, map[string]interface{}{
			"componentId":   id,
			"managedBy":     "external",
			"config":        map[string]interface{}{},
			"schema":        []interface{}{},
			"restartNeeded": false,
		})
		return
	}
	h.proxy(w, r, http.MethodGet, "/components/"+url.PathEscape(id)+"/config", "", nil, componentReadTimeout)
}

// PutConfig PUT /v1/admin/components/{id}/config
func (h *ComponentHandler) PutConfig(w http.ResponseWriter, r *http.Request) {
	id := r.PathValue("id")
	if !validComponentID(id) {
		JSONWithCode(w, http.StatusBadRequest, CodeInvalidRequest, nil, "非法的组件 id")
		return
	}
	body, err := io.ReadAll(io.LimitReader(r.Body, componentMaxRequestBody+1))
	if err != nil {
		BadRequest(w, "读取请求体失败："+err.Error())
		return
	}
	if len(body) > componentMaxRequestBody {
		JSONWithCode(w, http.StatusRequestEntityTooLarge, CodeInvalidRequest, nil, "请求体过大")
		return
	}
	var probe map[string]interface{}
	if err := json.Unmarshal(body, &probe); err != nil {
		JSONWithCode(w, http.StatusBadRequest, CodeInvalidRequest, nil, "配置必须是 JSON 对象")
		return
	}
	h.proxy(w, r, http.MethodPut, "/components/"+url.PathEscape(id)+"/config", "", body, componentReadTimeout)
}

// Logs GET /v1/admin/components/{id}/logs?tail=<n>
func (h *ComponentHandler) Logs(w http.ResponseWriter, r *http.Request) {
	id := r.PathValue("id")
	if !validComponentID(id) {
		JSONWithCode(w, http.StatusBadRequest, CodeInvalidRequest, nil, "非法的组件 id")
		return
	}
	if !h.configured() {
		OK(w, map[string]interface{}{
			"componentId": id,
			"managedBy":   "external",
			"lines":       []string{},
			"text":        "",
		})
		return
	}
	h.proxy(w, r, http.MethodGet, "/components/"+url.PathEscape(id)+"/logs", r.URL.RawQuery, nil, componentReadTimeout)
}

// isComponentControlError 供测试/调用方判断错误是否为控制通道不可用。
func isComponentControlError(err error) bool {
	var target *url.Error
	return errors.As(err, &target)
}
