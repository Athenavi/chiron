package im

import (
	"context"
	"encoding/json"
	"fmt"
	"strings"
	"time"

	"github.com/Athenavi/chiron/internal/id"
)

// Profile 是机器人行为配置（落在 agents 行，kind='im_bot'）。
//
// 连接表只保留平台/凭据/owner/项目；模型、工具、技能、插件、知识库、人格与
// 对话设置全部在这里。这样 /agents 页的机器人 Tab 与运行时读的是同一份事实。
type Profile struct {
	AgentID           string          `json:"agent_id"`
	Name              string          `json:"name"`
	Description       string          `json:"description,omitempty"`
	SystemPrompt      string          `json:"system_prompt,omitempty"`
	Tools             json.RawMessage `json:"tools"`
	Skills            []string        `json:"skills"`
	Plugins           []string        `json:"plugins"`
	KBIDs             []string        `json:"kb_ids"`
	Model             string          `json:"model,omitempty"`
	Provider          string          `json:"provider,omitempty"`
	Temperature       float64         `json:"temperature,omitempty"`
	Mode              string          `json:"mode"`
	OutputStyle       string          `json:"output_style"`
	Language          string          `json:"language"`
	ReasoningLanguage string          `json:"reasoning_language"`
	Effort            string          `json:"effort"`
	ToolsMode         string          `json:"tools_mode"`
	PersonaID         string          `json:"persona_id,omitempty"`
	MaxTurns          int             `json:"max_turns"`
	TimeoutSeconds    int             `json:"timeout_seconds"`
	ToolsLocked       bool            `json:"tools_locked"`
	SkillsLocked      bool            `json:"skills_locked"`
	PluginsLocked     bool            `json:"plugins_locked"`
	CreatedAt         time.Time       `json:"created_at,omitempty"`
	UpdatedAt         time.Time       `json:"updated_at,omitempty"`
}

const imProfileSelect = `
	SELECT id AS id, COALESCE(name,'') AS name, COALESCE(description,'') AS description,
	       COALESCE(system_prompt,'') AS system_prompt,
	       COALESCE(tools,'[]'::json) AS tools, COALESCE(llm_config,'{}'::json) AS llm_config,
	       COALESCE(max_turns,40) AS max_turns, COALESCE(timeout_seconds,900) AS timeout_seconds,
	       COALESCE(enabled,true) AS enabled, COALESCE(kb_id,'') AS kb_id,
	       COALESCE(skills,'[]'::json) AS skills, COALESCE(plugins,'[]'::json) AS plugins,
	       COALESCE(created_at, NOW()) AS created_at, COALESCE(updated_at, NOW()) AS updated_at
	  FROM agents
	 WHERE id=$1 AND tenant_id=$2 AND user_id=$3 AND kind='im_bot'`

// EnsureProfile 保证连接有一条 Profile；现有连接懒回填。
func (s *Store) EnsureProfile(ctx context.Context, conn Connection) (*Profile, error) {
	if conn.AgentID != "" {
		if p, err := s.loadProfileByID(ctx, conn.AgentID, conn.TenantID, conn.UserID); err == nil && p != nil {
			return p, nil
		}
	}
	s.profileMu.Lock()
	defer s.profileMu.Unlock()
	// 双检：并发调用时第一个已经回填。
	if c, err := s.GetConnectionByID(ctx, conn.ID); err == nil && c != nil && c.AgentID != "" {
		if p, err := s.loadProfileByID(ctx, c.AgentID, c.TenantID, c.UserID); err == nil && p != nil {
			return p, nil
		}
	}
	agentID, err := id.UUID()
	if err != nil {
		return nil, err
	}
	// tools_mode 缺省按产品默认全自动（与 internal/api/mode.go 的 DefaultToolsMode 一致）。
	llm := map[string]any{
		"mode":               "normal",
		"output_style":       "default",
		"language":           "auto",
		"reasoning_language": "auto",
		"effort":             "",
		"tools_mode":         firstNonEmpty(conn.Config.ToolsMode, "yolo"),
		"temperature":        0.6,
		"kb_ids":             []string{},
		"capabilities": map[string]any{
			"tools_locked": false, "skills_locked": false, "plugins_locked": false,
		},
	}
	if conn.Config.Model != "" {
		llm["model"] = conn.Config.Model
	}
	if conn.Config.Provider != "" {
		llm["provider"] = conn.Config.Provider
	}
	if conn.Config.PersonaID != "" {
		llm["persona_id"] = conn.Config.PersonaID
	}
	rawLLM, _ := json.Marshal(llm)
	name := firstNonEmpty(conn.Label, "IM Bot")
	_, err = s.db.Execute(ctx, `
		INSERT INTO agents
		  (id, tenant_id, user_id, name, description, system_prompt, tools, llm_config,
		   max_turns, timeout_seconds, enabled, visibility, kind, kb_id, skills, plugins,
		   created_at, updated_at)
		VALUES ($1,$2,$3,$4,'','','[]'::json,$5,40,900,true,'private','im_bot','','[]'::json,'[]'::json,NOW(),NOW())`,
		agentID, conn.TenantID, conn.UserID, name, string(rawLLM))
	if err != nil {
		return nil, fmt.Errorf("im: create bot profile: %w", err)
	}
	if _, err := s.db.Execute(ctx, `UPDATE im_bot_connections SET agent_id=$2, updated_at=NOW() WHERE id=$1`, conn.ID, agentID); err != nil {
		return nil, fmt.Errorf("im: link bot profile: %w", err)
	}
	p, err := s.loadProfileByID(ctx, agentID, conn.TenantID, conn.UserID)
	if err != nil {
		return nil, err
	}
	if p == nil {
		return nil, fmt.Errorf("im: bot profile not found after create")
	}
	return p, nil
}

func (s *Store) LoadProfile(ctx context.Context, conn Connection) (*Profile, error) {
	if conn.AgentID == "" {
		return s.EnsureProfile(ctx, conn)
	}
	return s.loadProfileByID(ctx, conn.AgentID, conn.TenantID, conn.UserID)
}

func (s *Store) loadProfileByID(ctx context.Context, agentID string, tenantID int16, userID string) (*Profile, error) {
	row, err := s.db.FetchOne(ctx, imProfileSelect, agentID, tenantID, userID)
	if err != nil || row == nil {
		return nil, err
	}
	p := &Profile{
		AgentID:        stringOf(row["id"]),
		Name:           stringOf(row["name"]),
		Description:    stringOf(row["description"]),
		SystemPrompt:   stringOf(row["system_prompt"]),
		Tools:          rawJSON(row["tools"]),
		MaxTurns:       int(asInt64(row["max_turns"])),
		TimeoutSeconds: int(asInt64(row["timeout_seconds"])),
		Skills:         jsonStrings(row["skills"]),
		Plugins:        jsonStrings(row["plugins"]),
		CreatedAt:      asTime(row["created_at"]),
		UpdatedAt:      asTime(row["updated_at"]),
	}
	if kb := stringOf(row["kb_id"]); kb != "" {
		p.KBIDs = []string{kb}
	}
	var cfg map[string]any
	if raw := rawJSON(row["llm_config"]); len(raw) > 0 {
		_ = json.Unmarshal(raw, &cfg)
	}
	if cfg == nil {
		cfg = map[string]any{}
	}
	p.Model = mapString(cfg, "model")
	p.Provider = mapString(cfg, "provider")
	p.Temperature = mapFloat(cfg, "temperature")
	p.Mode = firstNonEmpty(mapString(cfg, "mode"), "normal")
	p.OutputStyle = firstNonEmpty(mapString(cfg, "output_style"), "default")
	p.Language = firstNonEmpty(mapString(cfg, "language"), "auto")
	p.ReasoningLanguage = firstNonEmpty(mapString(cfg, "reasoning_language"), "auto")
	p.Effort = mapString(cfg, "effort")
	// 缺省按产品默认全自动（与 internal/api/mode.go 的 DefaultToolsMode 一致）。
	p.ToolsMode = firstNonEmpty(mapString(cfg, "tools_mode"), "yolo")
	p.PersonaID = mapString(cfg, "persona_id")
	if ids := mapStrings(cfg, "kb_ids"); len(ids) > 0 {
		p.KBIDs = ids
	}
	if caps, ok := cfg["capabilities"].(map[string]any); ok {
		p.ToolsLocked = mapBool(caps, "tools_locked")
		p.SkillsLocked = mapBool(caps, "skills_locked")
		p.PluginsLocked = mapBool(caps, "plugins_locked")
	}
	if p.MaxTurns <= 0 {
		p.MaxTurns = 40
	}
	if p.TimeoutSeconds <= 0 {
		p.TimeoutSeconds = 900
	}
	return p, nil
}

func (s *Store) DeleteProfile(ctx context.Context, conn Connection) {
	if conn.AgentID == "" {
		return
	}
	_, _ = s.db.Execute(ctx, `DELETE FROM agents WHERE id=$1 AND tenant_id=$2 AND user_id=$3 AND kind='im_bot'`,
		conn.AgentID, conn.TenantID, conn.UserID)
}

func rawJSON(v any) json.RawMessage {
	switch raw := v.(type) {
	case nil:
		return json.RawMessage("[]")
	case string:
		if strings.TrimSpace(raw) == "" {
			return json.RawMessage("[]")
		}
		return json.RawMessage(raw)
	case []byte:
		if len(raw) == 0 {
			return json.RawMessage("[]")
		}
		return json.RawMessage(raw)
	default:
		data, err := json.Marshal(raw)
		if err != nil {
			return json.RawMessage("[]")
		}
		return data
	}
}

func jsonStrings(v any) []string {
	raw := rawJSON(v)
	var out []string
	if err := json.Unmarshal(raw, &out); err != nil {
		return nil
	}
	return out
}

func normalizeJSONArray(raw json.RawMessage) string {
	if len(raw) == 0 || strings.TrimSpace(string(raw)) == "" || string(raw) == "null" {
		return "[]"
	}
	var arr []any
	if err := json.Unmarshal(raw, &arr); err != nil {
		return "[]"
	}
	data, _ := json.Marshal(arr)
	return string(data)
}

func decodeJSONArray(raw json.RawMessage) []any {
	var out []any
	if err := json.Unmarshal(raw, &out); err != nil {
		return []any{}
	}
	return out
}

func mapString(m map[string]any, key string) string {
	if m == nil {
		return ""
	}
	if s, ok := m[key].(string); ok {
		return strings.TrimSpace(s)
	}
	return ""
}

func mapFloat(m map[string]any, key string) float64 {
	if m == nil {
		return 0
	}
	switch n := m[key].(type) {
	case float64:
		return n
	case int:
		return float64(n)
	case json.Number:
		v, _ := n.Float64()
		return v
	}
	return 0
}

func mapBool(m map[string]any, key string) bool {
	if m == nil {
		return false
	}
	b, _ := m[key].(bool)
	return b
}

func mapStrings(m map[string]any, key string) []string {
	if m == nil {
		return nil
	}
	raw, ok := m[key]
	if !ok {
		return nil
	}
	switch v := raw.(type) {
	case []string:
		return v
	case []any:
		out := make([]string, 0, len(v))
		for _, item := range v {
			if s, ok := item.(string); ok && strings.TrimSpace(s) != "" {
				out = append(out, strings.TrimSpace(s))
			}
		}
		return out
	}
	return nil
}

// ValidateProfileRefs 校验知识库/人格归属，避免保存时"界面能选、运行越权"。
func (s *Store) ValidateProfileRefs(ctx context.Context, tenantID int16, userID string, kbIDs []string, personaID string) error {
	if len(kbIDs) > 0 {
		row, err := s.db.FetchOne(ctx, `
			SELECT count(*) AS n FROM knowledge_bases
			 WHERE tenant_id=$1 AND id = ANY($2)
			   AND (user_id=$3 OR visibility='tenant') AND enabled`,
			tenantID, kbIDs, userID)
		if err != nil {
			return err
		}
		if row == nil || int(asInt64(row["n"])) != len(uniqueStrings(kbIDs)) {
			return fmt.Errorf("knowledge base not found or not accessible")
		}
	}
	if strings.TrimSpace(personaID) != "" {
		row, err := s.db.FetchOne(ctx, `
			SELECT count(*) AS n FROM personas
			 WHERE tenant_id=$1 AND id=$2 AND enabled`, tenantID, personaID)
		if err != nil {
			return err
		}
		if row == nil || asInt64(row["n"]) == 0 {
			return fmt.Errorf("persona not found or disabled")
		}
	}
	return nil
}

func uniqueStrings(values []string) []string {
	seen := map[string]bool{}
	out := make([]string, 0, len(values))
	for _, v := range values {
		v = strings.TrimSpace(v)
		if v != "" && !seen[v] {
			seen[v] = true
			out = append(out, v)
		}
	}
	return out
}
