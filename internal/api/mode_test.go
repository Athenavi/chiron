package api

import "testing"

// 工具执行模式是**请求级**参数：服务端只做归一化与兜底，不存储。
//
// 这组断言守三件事：
//  1. **空值**回落产品默认（yolo，全自动）—— 对话设置已不再暴露这一项；
//  2. **非法值**回落 auto（fail-closed）—— "给了个不认识的东西"不是"没选"，
//     不能因此放开全部工具；
//  3. 解析链里 explicit 仍然优先。曾把这个值存进 Redis 并让 runtime 也多一层来源，
//     三处状态不一致就表现为"设置存了却不生效"（前端 403、引擎仍按旧模式裁决）。
func TestNormalizeToolsMode(t *testing.T) {
	cases := []struct{ in, want string }{
		{"ask", ModeAsk},
		{"auto", ModeAuto},
		{"yolo", ModeYOLO},
		{"", DefaultToolsMode},
		{"YOLO", ModeAuto},     // 大小写不匹配 → 非法值 fail-closed
		{"rm -rf /", ModeAuto}, // 任意字符串不得成为模式
	}
	for _, c := range cases {
		if got := normalizeToolsMode(c.in); got != c.want {
			t.Errorf("normalizeToolsMode(%q) = %q, want %q", c.in, got, c.want)
		}
	}
}

func TestResolveAgentConfig_ToolsModeIsRequestScoped(t *testing.T) {
	h := &SessionRuntimeHandler{}

	// 请求显式携带 → 采用请求值
	cfg := h.resolveAgentConfig("u1", &runtimeView{}, map[string]string{}, map[string]string{
		"mode": "minimal", "tools_mode": ModeYOLO,
	})
	if cfg.toolsMode.Value != ModeYOLO || cfg.toolsMode.Source != "request" {
		t.Errorf("tools_mode: got %+v, want yolo/request", cfg.toolsMode)
	}
	if cfg.mode.Value != "minimal" || cfg.mode.Source != "request" {
		t.Errorf("mode: got %+v, want minimal/request", cfg.mode)
	}

	// 未携带 → 用户/全局默认
	cfg = h.resolveAgentConfig("u1", &runtimeView{}, map[string]string{"default_tools_mode": ModeAsk}, nil)
	if cfg.toolsMode.Value != ModeAsk || cfg.toolsMode.Source != "default" {
		t.Errorf("tools_mode default: got %+v, want ask/default", cfg.toolsMode)
	}

	// 都没有 → 系统兜底（对话模式 normal / 工具执行 yolo）
	cfg = h.resolveAgentConfig("u1", &runtimeView{}, map[string]string{}, nil)
	if cfg.toolsMode.Value != DefaultToolsMode || cfg.toolsMode.Source != "system" {
		t.Errorf("tools_mode fallback: got %+v, want %s/system", cfg.toolsMode, DefaultToolsMode)
	}
	if cfg.mode.Value != fallbackMode || cfg.mode.Source != "system" {
		t.Errorf("mode fallback: got %+v, want %s/system", cfg.mode, fallbackMode)
	}
}

// 会话 runtime 不再承载 mode / tools_mode，但 model / provider 必须保留这一层：
// 用户选定的模型希望下次继续沿用（见 session_runtime.go 的解析链说明）。
func TestResolveAgentConfig_ModelKeepsSessionLayer(t *testing.T) {
	h := &SessionRuntimeHandler{}
	cfg := h.resolveAgentConfig("u1", &runtimeView{Model: "m-session", Provider: "p1"},
		map[string]string{}, nil)
	if cfg.model.Value != "m-session" || cfg.model.Source != "session" {
		t.Errorf("model: got %+v, want m-session/session", cfg.model)
	}
	if cfg.provider.Value != "p1" {
		t.Errorf("provider: got %+v, want p1", cfg.provider)
	}
}
