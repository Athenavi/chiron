package api

import (
	"net/http"

	"github.com/JulyZ0/chiron-desktop/internal/engine"
)

// ZcodePluginsHandler 是内置 ZCode 插件包清单与插件命令的只读入口。
//
// 清单、许可证门禁与命令解析的真相在 Python 引擎（app/plugins/zcode_packages.py /
// app/plugins/zcode_commands.py）；网关只做认证与代理，避免在 Go 侧再维护一份 manifest。
type ZcodePluginsHandler struct {
	python *engine.PythonClient
}

func NewZcodePluginsHandler(python *engine.PythonClient) *ZcodePluginsHandler {
	return &ZcodePluginsHandler{python: python}
}

func (h *ZcodePluginsHandler) RegisterRoutes(
	mux *http.ServeMux,
	authMW, rlMW routeMiddleware,
) {
	mux.Handle("GET /v1/zcode-plugins", authMW(rlMW(http.HandlerFunc(h.List))))
	// 内置插件命令（commands/*.md）：与技能共用“可加载包”门禁，前端 `/` 面板消费。
	mux.Handle("GET /v1/commands", authMW(rlMW(http.HandlerFunc(h.ListCommands))))
}

func (h *ZcodePluginsHandler) List(w http.ResponseWriter, r *http.Request) {
	if h.python == nil {
		ServiceUnavailable(w, "engine unavailable")
		return
	}
	var resp map[string]interface{}
	if err := h.python.GetJSON(r.Context(), "/v1/plugins/zcode", &resp); err != nil {
		ServiceUnavailable(w, "zcode plugin list failed")
		return
	}
	OK(w, resp)
}

func (h *ZcodePluginsHandler) ListCommands(w http.ResponseWriter, r *http.Request) {
	if h.python == nil {
		ServiceUnavailable(w, "engine unavailable")
		return
	}
	var resp map[string]interface{}
	if err := h.python.GetJSON(r.Context(), "/v1/commands", &resp); err != nil {
		ServiceUnavailable(w, "plugin command list failed")
		return
	}
	OK(w, resp)
}
