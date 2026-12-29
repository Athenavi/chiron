package api

import (
	"encoding/json"
	"net/http"
	"strings"
	"unicode/utf8"

	"github.com/Athenavi/chiron/internal/db"
	"github.com/Athenavi/chiron/internal/im"
)

func (h *IMHandler) profileRoutes(mux *http.ServeMux, authMW, rlMW routeMiddleware) {
	mux.Handle("GET /v1/im/connections/{id}/profile", authMW(rlMW(http.HandlerFunc(h.GetProfile))))
	mux.Handle("PUT /v1/im/connections/{id}/profile", authMW(rlMW(http.HandlerFunc(h.PutProfile))))
}

func (h *IMHandler) GetProfile(w http.ResponseWriter, r *http.Request) {
	_, conn, ok := h.owned(w, r)
	if !ok {
		return
	}
	profile, err := h.store.EnsureProfile(r.Context(), *conn)
	if err != nil {
		InternalError(w, "ensure bot profile failed")
		return
	}
	conn.AgentID = profile.AgentID
	OK(w, map[string]any{"connection": imView(*conn), "profile": profile})
}

func (h *IMHandler) PutProfile(w http.ResponseWriter, r *http.Request) {
	claims, conn, ok := h.owned(w, r)
	if !ok {
		return
	}
	if claims.APIKey {
		Forbidden(w, "IM bot configuration requires interactive login")
		return
	}
	profile, err := h.store.EnsureProfile(r.Context(), *conn)
	if err != nil {
		InternalError(w, "ensure bot profile failed")
		return
	}
	var body im.Profile
	if err := DecodeJSON(w, r, &body); err != nil {
		BadRequest(w, ErrInvalidReq)
		return
	}
	body.AgentID = profile.AgentID
	normalizeProfile(&body, conn.Label)
	if msg := validateProfile(&body); msg != "" {
		BadRequest(w, msg)
		return
	}
	if !h.validateProfileBindingsForSave(w, r, claims, &body) {
		return
	}
	if err := h.store.ValidateProfileRefs(r.Context(), claims.TenantID, claims.UserID, body.KBIDs, body.PersonaID); err != nil {
		BadRequest(w, err.Error())
		return
	}
	saved, err := h.store.SaveProfile(r.Context(), *conn, body)
	if err != nil {
		InternalError(w, "save bot profile failed")
		return
	}
	conn.AgentID = saved.AgentID
	conn.Label = saved.Name
	db.AuditLog(r.Context(), claims.UserID, claims.TenantID, "im.profile.update",
		"im_bot_connections:"+conn.ID, "agent="+saved.AgentID, remoteIP(r),
		map[string]any{"connection_id": conn.ID, "agent_id": saved.AgentID})
	OK(w, map[string]any{"connection": imView(*conn), "profile": saved})
}

func normalizeProfile(p *im.Profile, fallbackName string) {
	p.Name = strings.TrimSpace(p.Name)
	if p.Name == "" {
		p.Name = fallbackName
	}
	if p.Mode == "" {
		p.Mode = "normal"
	}
	if p.OutputStyle == "" {
		p.OutputStyle = "default"
	}
	if p.Language == "" {
		p.Language = "auto"
	}
	if p.ReasoningLanguage == "" {
		p.ReasoningLanguage = "auto"
	}
	// 缺省与产品默认（DefaultToolsMode = yolo）一致；合法值校验仍在 validateProfile。
	if p.ToolsMode == "" {
		p.ToolsMode = ModeYOLO
	}
	if p.MaxTurns <= 0 {
		p.MaxTurns = 40
	}
	if p.TimeoutSeconds <= 0 {
		p.TimeoutSeconds = 900
	}
	p.KBIDs = uniqueStrings(p.KBIDs)
	p.Skills = uniqueStrings(p.Skills)
	p.Plugins = uniqueStrings(p.Plugins)
	if len(p.Tools) == 0 || strings.TrimSpace(string(p.Tools)) == "" || string(p.Tools) == "null" {
		p.Tools = json.RawMessage("[]")
	}
}

func validateProfile(p *im.Profile) string {
	if p == nil {
		return "profile is required"
	}
	if utf8.RuneCountInString(p.Name) > 255 {
		return "name is too long"
	}
	if utf8.RuneCountInString(p.Description) > 2000 {
		return "description is too long"
	}
	if utf8.RuneCountInString(p.SystemPrompt) > 8000 {
		return "system_prompt is too long"
	}
	if p.Temperature < 0 || p.Temperature > 2 {
		return "temperature must be between 0 and 2"
	}
	if p.MaxTurns < 1 || p.MaxTurns > 200 {
		return "max_turns must be between 1 and 200"
	}
	if p.TimeoutSeconds < 10 || p.TimeoutSeconds > 3600 {
		return "timeout_seconds must be between 10 and 3600"
	}
	switch p.Mode {
	case "normal", "minimal", "code":
		// minimal 已从产品移除，但旧 Profile 仍可能带着它：接受并归一化到 normal，
		// 而不是让用户“保存一个没改过的旧配置”时突然收到 invalid mode。
		if p.Mode == "minimal" {
			p.Mode = "normal"
		}
	default:
		return "invalid mode"
	}
	switch p.OutputStyle {
	case "default", "concise", "detailed", "teaching", "code":
	default:
		return "invalid output_style"
	}
	for _, lang := range []string{p.Language, p.ReasoningLanguage} {
		switch lang {
		case "auto", "zh-CN", "en-US", "ar":
		default:
			return "invalid language"
		}
	}
	switch p.Effort {
	case "", "low", "high", "max":
	default:
		return "invalid effort"
	}
	switch p.ToolsMode {
	case "ask", "auto", "yolo":
	default:
		return "invalid tools_mode"
	}
	if len(p.KBIDs) > 20 || len(p.Skills) > 50 || len(p.Plugins) > 50 {
		return "too many bindings"
	}
	var tools []any
	if err := json.Unmarshal(p.Tools, &tools); err != nil {
		return "tools must be a JSON array"
	}
	if p.ToolsLocked && len(tools) == 0 {
		return "tools_locked requires at least one tool"
	}
	if p.SkillsLocked && len(p.Skills) == 0 {
		return "skills_locked requires at least one skill"
	}
	if p.PluginsLocked && len(p.Plugins) == 0 {
		return "plugins_locked requires at least one plugin"
	}
	return ""
}
