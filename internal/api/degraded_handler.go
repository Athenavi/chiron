package api

import (
	"encoding/json"
	"log/slog"
	"net/http"
	"regexp"
	"strings"
)

// DegradedInfo 描述网关进入降级模式的原因（按依赖分组）。
//
// 降级模式只在显式 DEGRADED_MODE=true（桌面本地栈默认注入）且 PostgreSQL 不可用时启用：
// 网关仍然监听端口、托管前端产物，但业务路由全部不挂载，只提供：
//   - GET /healthz、GET /health：200 + degraded 状态（壳/前端用来确认进程在监听）；
//   - GET /ready：503 + 每个依赖的状态与原因；
//   - GET /v1/system/components：诊断用的依赖健康事实（仅 loopback）；
//   - /v1/admin/components*：组件管理控制面（仅 loopback，无 PG 时无法做常规鉴权）；
//   - 其余 /v1/* 与未知路径：503 + service_unavailable + 原因；
//   - GET 静态前端产物（CHIRON_WEB_ROOT 可用时）：让用户能打开界面看到降级提示。
type DegradedInfo struct {
	Postgres string `json:"postgres,omitempty"`
	Redis    string `json:"redis,omitempty"`
}

// degradedCredentialPattern 去掉 DSN 里的 user:password 片段（错误信息可能来自驱动）。
var degradedCredentialPattern = regexp.MustCompile(`://[^/\s@]+@`)

func redactDegradedReason(reason string) string {
	text := strings.TrimSpace(degradedCredentialPattern.ReplaceAllString(reason, "://***@"))
	if len(text) > 500 {
		text = text[:500] + "…"
	}
	return text
}

// Reasons 返回脱敏后的依赖失败原因（组件名 → 可读原因）。
func (d DegradedInfo) Reasons() map[string]string {
	out := map[string]string{}
	if value := redactDegradedReason(d.Postgres); value != "" {
		out["postgres"] = value
	}
	if value := redactDegradedReason(d.Redis); value != "" {
		out["redis"] = value
	}
	return out
}

// Summary 把原因拼成一行可读摘要（日志与错误文案用）。
func (d DegradedInfo) Summary() string {
	parts := make([]string, 0, 2)
	if value := redactDegradedReason(d.Postgres); value != "" {
		parts = append(parts, "PostgreSQL unavailable: "+value)
	}
	if value := redactDegradedReason(d.Redis); value != "" {
		parts = append(parts, "Redis unavailable: "+value)
	}
	if len(parts) == 0 {
		return "dependencies unavailable"
	}
	return strings.Join(parts, "; ")
}

func (d DegradedInfo) dependencyState() map[string]string {
	state := map[string]string{"postgres": "unknown", "redis": "unknown"}
	if strings.TrimSpace(d.Postgres) != "" {
		state["postgres"] = "down"
	}
	if strings.TrimSpace(d.Redis) != "" {
		state["redis"] = "down"
	}
	return state
}

func degradedStatusPayload(d DegradedInfo) map[string]any {
	state := d.dependencyState()
	return map[string]any{
		"status":   "degraded",
		"degraded": true,
		"postgres": state["postgres"],
		"redis":    state["redis"],
		"reasons":  d.Reasons(),
	}
}

func writeDegradedJSON(w http.ResponseWriter, status int, payload any) {
	w.Header().Set("Content-Type", "application/json; charset=utf-8")
	w.Header().Set("Cache-Control", "no-store")
	w.WriteHeader(status)
	if err := json.NewEncoder(w).Encode(payload); err != nil {
		slog.Warn("degraded response write failed", "error", err)
	}
}

func writeDegradedFailure(w http.ResponseWriter, info DegradedInfo, status int, message string) {
	writeDegradedJSON(w, status, APIResponse{
		Success:   false,
		Error:     message,
		Code:      CodeServiceUnavailable,
		Retryable: BoolPtr(true),
		Data:      map[string]any{"degraded": true, "reasons": info.Reasons()},
	})
}

// withDegradedCORS 给降级服务补最小 CORS 支持：Electron 的 file:// 页面与 loopback
// 诊断请求可能带 Origin；非 loopback 来源不回显 Origin（避免把降级细节暴露给任意站点）。
func withDegradedCORS(next http.HandlerFunc) http.HandlerFunc {
	return func(w http.ResponseWriter, r *http.Request) {
		if isLoopbackPeer(r.RemoteAddr) {
			if origin := strings.TrimSpace(r.Header.Get("Origin")); origin != "" {
				w.Header().Set("Access-Control-Allow-Origin", origin)
				w.Header().Set("Vary", "Origin")
				w.Header().Set("Access-Control-Allow-Credentials", "true")
			}
			if r.Method == http.MethodOptions {
				w.Header().Set("Access-Control-Allow-Methods", "GET, POST, PUT, OPTIONS")
				w.Header().Set("Access-Control-Allow-Headers", "Authorization, Content-Type, X-API-Key, Idempotency-Key")
				w.WriteHeader(http.StatusNoContent)
				return
			}
		} else if r.Method == http.MethodOptions {
			w.WriteHeader(http.StatusNoContent)
			return
		}
		next(w, r)
	}
}

// loopbackOnly 在降级模式下把诊断/组件管理限制在本机来源。
//
// 无 PG 时没有常规用户体系可鉴权；桌面本地模式本来就以 loopback 为信任边界（契约 §4）。
// 非 loopback 请求一律 503，绝不在公网暴露“免鉴权组件管理”。
func loopbackOnly(info DegradedInfo, next http.HandlerFunc) http.HandlerFunc {
	return func(w http.ResponseWriter, r *http.Request) {
		if !isLoopbackPeer(r.RemoteAddr) {
			writeDegradedFailure(w, info, http.StatusServiceUnavailable,
				"gateway is degraded and this endpoint is only available from localhost")
			return
		}
		next(w, r)
	}
}

// NewDegradedHandler 构造网关的最小降级服务。
//
// webRoot 非空且含 index.html 时托管 SPA；否则非 API 路径也返回 503 JSON。
func NewDegradedHandler(info DegradedInfo, webRoot string) http.Handler {
	mux := http.NewServeMux()

	status := func(w http.ResponseWriter, r *http.Request) {
		if r.Method != http.MethodGet && r.Method != http.MethodHead {
			writeDegradedFailure(w, info, http.StatusMethodNotAllowed, "method not allowed")
			return
		}
		writeDegradedJSON(w, http.StatusOK, degradedStatusPayload(info))
	}
	mux.HandleFunc("/healthz", withDegradedCORS(status))
	mux.HandleFunc("/health", withDegradedCORS(status))

	mux.HandleFunc("/ready", withDegradedCORS(func(w http.ResponseWriter, r *http.Request) {
		if r.Method != http.MethodGet && r.Method != http.MethodHead {
			writeDegradedFailure(w, info, http.StatusMethodNotAllowed, "method not allowed")
			return
		}
		state := info.dependencyState()
		writeDegradedJSON(w, http.StatusServiceUnavailable, APIResponse{
			Success: false,
			Error:   "dependencies not ready: " + info.Summary(),
			Data: map[string]any{
				"postgres": state["postgres"],
				"redis":    state["redis"],
				"degraded": true,
				"reasons":  info.Reasons(),
			},
		})
	}))

	// 逐组件诊断态（只给 loopback；degraded 下不信任任何非本机来源）。
	mux.HandleFunc("GET /v1/system/components", loopbackOnly(info, withDegradedCORS(func(w http.ResponseWriter, r *http.Request) {
		state := info.dependencyState()
		reasons := info.Reasons()
		postgres := map[string]any{"available": state["postgres"] == "up"}
		if reason := reasons["postgres"]; reason != "" {
			postgres["error"] = reason
		}
		redis := map[string]any{"available": state["redis"] == "up"}
		if reason := reasons["redis"]; reason != "" {
			redis["error"] = reason
		}
		writeDegradedJSON(w, http.StatusOK, map[string]any{
			"success": true,
			"data": map[string]any{
				"postgres": postgres,
				"redis":    redis,
				"engine": map[string]any{
					"healthy": false,
					"error":   "degraded mode: gateway started without PostgreSQL",
				},
				"gateway": map[string]any{
					"healthy":  true,
					"degraded": true,
					"reasons":  reasons,
				},
			},
		})
	})))

	// 组件管理控制面（仅 loopback）：控制通道本身还有随机 token 鉴权。
	componentHandler := NewComponentHandler()
	mux.HandleFunc("GET /v1/admin/components", loopbackOnly(info, withDegradedCORS(http.HandlerFunc(componentHandler.List))))
	mux.HandleFunc("GET /v1/admin/components/events", loopbackOnly(info, withDegradedCORS(http.HandlerFunc(componentHandler.Events))))
	mux.HandleFunc("POST /v1/admin/components/{id}/{action}", loopbackOnly(info, withDegradedCORS(http.HandlerFunc(componentHandler.Action))))
	mux.HandleFunc("GET /v1/admin/components/{id}/config", loopbackOnly(info, withDegradedCORS(http.HandlerFunc(componentHandler.GetConfig))))
	mux.HandleFunc("PUT /v1/admin/components/{id}/config", loopbackOnly(info, withDegradedCORS(http.HandlerFunc(componentHandler.PutConfig))))
	mux.HandleFunc("GET /v1/admin/components/{id}/logs", loopbackOnly(info, withDegradedCORS(http.HandlerFunc(componentHandler.Logs))))

	var spa http.Handler
	if strings.TrimSpace(webRoot) != "" {
		h, err := newSPAHandler(webRoot)
		if err != nil {
			slog.Warn("degraded mode: web root unusable; SPA hosting disabled", "web_root", webRoot, "error", err)
		} else {
			spa = h
		}
	}

	mux.HandleFunc("/", withDegradedCORS(func(w http.ResponseWriter, r *http.Request) {
		if spa != nil && (r.Method == http.MethodGet || r.Method == http.MethodHead) && !isReservedAPIPath(r.URL.Path) {
			spa.ServeHTTP(w, r)
			return
		}
		writeDegradedFailure(w, info, http.StatusServiceUnavailable, "gateway is degraded: "+info.Summary())
	}))

	return mux
}
