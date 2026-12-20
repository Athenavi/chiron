package im

import (
	"context"
	"encoding/json"
	"strings"
)

func (s *Store) SaveProfile(ctx context.Context, conn Connection, p Profile) (*Profile, error) {
	p.Name = strings.TrimSpace(p.Name)
	if p.Name == "" {
		p.Name = conn.Label
	}
	if p.Name == "" {
		p.Name = "IM Bot"
	}
	cfg := map[string]any{
		"mode": p.Mode, "output_style": p.OutputStyle,
		"language": p.Language, "reasoning_language": p.ReasoningLanguage,
		"effort": p.Effort, "tools_mode": firstNonEmpty(p.ToolsMode, "yolo"),
		"temperature": p.Temperature,
		"kb_ids":      p.KBIDs,
		"capabilities": map[string]any{
			"tools_locked": p.ToolsLocked, "skills_locked": p.SkillsLocked,
			"plugins_locked": p.PluginsLocked,
		},
	}
	if p.Model != "" {
		cfg["model"] = p.Model
	}
	if p.Provider != "" {
		cfg["provider"] = p.Provider
	}
	if p.PersonaID != "" {
		cfg["persona_id"] = p.PersonaID
	}
	rawLLM, _ := json.Marshal(cfg)
	tools := normalizeJSONArray(p.Tools)
	skills, _ := json.Marshal(p.Skills)
	plugins, _ := json.Marshal(p.Plugins)
	kbID := ""
	if len(p.KBIDs) > 0 {
		kbID = p.KBIDs[0]
	}
	if _, err := s.db.Execute(ctx, `
		UPDATE agents SET name=$4, description=$5, system_prompt=$6, tools=$7::json,
		       llm_config=$8::json, max_turns=$9, timeout_seconds=$10,
		       kb_id=$11, skills=$12::json, plugins=$13::json, updated_at=NOW()
		 WHERE id=$1 AND tenant_id=$2 AND user_id=$3 AND kind='im_bot'`,
		p.AgentID, conn.TenantID, conn.UserID, p.Name, p.Description, p.SystemPrompt,
		string(tools), string(rawLLM), p.MaxTurns, p.TimeoutSeconds,
		kbID, string(skills), string(plugins)); err != nil {
		return nil, err
	}
	_, _ = s.db.Execute(ctx, `UPDATE im_bot_connections SET label=$2, updated_at=NOW() WHERE id=$1`, conn.ID, p.Name)
	return s.loadProfileByID(ctx, p.AgentID, conn.TenantID, conn.UserID)
}

// RequestPayload 把 Profile 转成机器人回合的 llm_config 与 context。
func (p *Profile) RequestPayload(platform, messageID string) (map[string]any, map[string]any) {
	llm := map[string]any{
		"tools_mode": firstNonEmpty(p.ToolsMode, "yolo"),
		"mode":       firstNonEmpty(p.Mode, "normal"),
	}
	if p.Model != "" {
		llm["model"] = p.Model
	}
	if p.Provider != "" {
		llm["provider"] = p.Provider
	}
	if p.Temperature > 0 {
		llm["temperature"] = p.Temperature
	}
	if p.OutputStyle != "" && p.OutputStyle != "default" {
		llm["output_style"] = p.OutputStyle
	}
	if p.Language != "" && p.Language != "auto" {
		llm["language"] = p.Language
	}
	if p.ReasoningLanguage != "" && p.ReasoningLanguage != "auto" {
		llm["reasoning_language"] = p.ReasoningLanguage
	}
	if p.Effort != "" {
		llm["effort"] = p.Effort
	}
	if messageID != "" {
		llm["client_msg_id"] = platform + ":" + messageID
	}

	agent := map[string]any{
		"id": p.AgentID, "name": p.Name,
		"system_prompt": p.SystemPrompt, "max_turns": p.MaxTurns,
	}
	if p.Model != "" {
		agent["model"] = p.Model
	}
	if p.Temperature > 0 {
		agent["temperature"] = p.Temperature
	}
	if p.ToolsLocked {
		agent["tools"] = decodeJSONArray(p.Tools)
	}
	ctx := map[string]any{"agent": agent}
	if p.SkillsLocked {
		ctx["skill_names"] = p.Skills
	}
	if p.PluginsLocked {
		ctx["plugin_names"] = p.Plugins
	}
	if len(p.KBIDs) > 0 {
		ctx["kb_ids"] = p.KBIDs
		ctx["kb_id"] = p.KBIDs[0]
	}
	if p.PersonaID != "" {
		ctx["persona_id"] = p.PersonaID
	}
	return llm, ctx
}
