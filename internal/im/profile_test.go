package im

import (
	"encoding/json"
	"testing"
)

func TestProfileRequestPayloadCarriesChatSettingsAndLocks(t *testing.T) {
	p := &Profile{
		AgentID: "a1", Name: "Bot", SystemPrompt: "be nice", MaxTurns: 12,
		Model: "m1", Provider: "p1", Temperature: 0.4,
		Mode: "code", OutputStyle: "concise", Language: "zh-CN",
		ReasoningLanguage: "en-US", Effort: "high", ToolsMode: "ask",
		ToolsLocked: true, Tools: json.RawMessage(`[{"name":"read_file"}]`),
		SkillsLocked: true, Skills: []string{"review"},
		PluginsLocked: true, Plugins: []string{"github"},
		KBIDs: []string{"kb1", "kb2"}, PersonaID: "persona1",
	}
	llm, ctx := p.RequestPayload("qq", "msg-1")
	if llm["mode"] != "code" || llm["output_style"] != "concise" || llm["language"] != "zh-CN" {
		t.Fatalf("llm = %+v", llm)
	}
	if llm["reasoning_language"] != "en-US" || llm["effort"] != "high" || llm["tools_mode"] != "ask" {
		t.Fatalf("llm = %+v", llm)
	}
	if llm["model"] != "m1" || llm["provider"] != "p1" || llm["temperature"] != 0.4 {
		t.Fatalf("llm = %+v", llm)
	}
	agent := ctx["agent"].(map[string]any)
	if agent["max_turns"] != 12 || agent["system_prompt"] != "be nice" {
		t.Fatalf("agent = %+v", agent)
	}
	if got := agent["tools"].([]any); len(got) != 1 {
		t.Fatalf("tools = %+v", got)
	}
	if ctx["skill_names"].([]string)[0] != "review" || ctx["plugin_names"].([]string)[0] != "github" {
		t.Fatalf("ctx = %+v", ctx)
	}
	if ctx["kb_ids"].([]string)[1] != "kb2" || ctx["persona_id"] != "persona1" {
		t.Fatalf("ctx = %+v", ctx)
	}
}

func TestProfileRequestPayloadDefaultsToolsModeToYolo(t *testing.T) {
	// 产品默认全自动（与 internal/api/mode.go 的 DefaultToolsMode 一致）：
	// tools_mode 空白时请求 payload 不能被当成「每次询问」。
	p := &Profile{AgentID: "a1", Name: "Bot", Mode: "normal"}
	llm, _ := p.RequestPayload("qq", "")
	if llm["tools_mode"] != "yolo" {
		t.Fatalf("tools_mode default = %v, want yolo", llm["tools_mode"])
	}
}

func TestProfileRequestPayloadOmitsUnrestrictedCapabilities(t *testing.T) {
	p := &Profile{AgentID: "a1", Name: "Bot", Mode: "normal", ToolsMode: "ask",
		Tools: json.RawMessage(`[{"name":"read_file"}]`), Skills: []string{"x"}, Plugins: []string{"y"}}
	_, ctx := p.RequestPayload("qq", "")
	agent := ctx["agent"].(map[string]any)
	if _, ok := agent["tools"]; ok {
		t.Fatal("unlocked tools must not be sent")
	}
	if _, ok := ctx["skill_names"]; ok {
		t.Fatal("unlocked skills must not be sent")
	}
	if _, ok := ctx["plugin_names"]; ok {
		t.Fatal("unlocked plugins must not be sent")
	}
}
