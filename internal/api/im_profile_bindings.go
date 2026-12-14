package api

// im_profile_bindings.go —— IM Profile 的服务端强校验。
//
// 背景：IM 运行时的模型、工具、技能、插件都来自保存时的那份 Profile。以前
// 保存只校验了 JSON 形态与 KB/人格归属，写进库的模型/工具名是否真的存在、
// 当前用户是否可用要等下一轮对话才暴露（`unknown tool` / `no usable key`）。
// 这里在 PUT /v1/im/connections/{id}/profile 时按目录/注册表逐项核对，并在
// 400 响应里点名字段，避免"界面能选、运行期才失败"。

import (
	"context"
	"encoding/json"
	"fmt"
	"net/http"
	"net/url"
	"os"
	"path/filepath"
	"strings"

	"github.com/JulyZ0/chiron-desktop/config"
	"github.com/JulyZ0/chiron-desktop/internal/auth"
	"github.com/JulyZ0/chiron-desktop/internal/db"
	"github.com/JulyZ0/chiron-desktop/internal/im"
)

// imProfileCatalog 是一次校验用到的目录快照。
type imProfileCatalog struct {
	// providers 是 provider 目录中的 id（llmProviderCatalog）。
	providers map[string]struct{}
	// usableProviders 是当前可用的 provider：有 active key，或目录声明
	// RequiresKey=false（本地/自托管端点）。
	usableProviders map[string]struct{}
	// models 是 provider → 已启用模型名集合。
	models map[string]map[string]struct{}
	// tools/skills/plugins 是当前用户可见的名称集合。
	tools   map[string]struct{}
	skills  map[string]struct{}
	plugins map[string]struct{}
}

// validateProfileBindingsForSave 加载目录并校验；校验失败时已写好响应（400/503）。
func (h *IMHandler) validateProfileBindingsForSave(w http.ResponseWriter, r *http.Request, claims *auth.Claims, p *im.Profile) bool {
	catalog, err := h.loadIMProfileCatalog(r.Context(), claims, p)
	if err != nil {
		ServiceUnavailable(w, "profile catalog unavailable: "+err.Error())
		return false
	}
	if err := validateProfileBindings(p, catalog); err != nil {
		BadRequest(w, err.Error())
		return false
	}
	return true
}

// loadIMProfileCatalog 按需要加载目录：未选择模型/工具/技能/插件时不发起
// 无关查询；引擎不可用时只影响确实需要它的字段。
func (h *IMHandler) loadIMProfileCatalog(ctx context.Context, claims *auth.Claims, p *im.Profile) (*imProfileCatalog, error) {
	if claims == nil {
		return nil, fmt.Errorf("missing authenticated user")
	}
	if h.profileCatalogLoader != nil {
		return h.profileCatalogLoader(ctx, claims, p)
	}
	catalog := &imProfileCatalog{
		providers:       make(map[string]struct{}, len(llmProviderCatalog)),
		usableProviders: make(map[string]struct{}),
		models:          make(map[string]map[string]struct{}),
		tools:           make(map[string]struct{}),
		skills:          make(map[string]struct{}),
		plugins:         make(map[string]struct{}),
	}
	for _, preset := range llmProviderCatalog {
		catalog.providers[preset.ID] = struct{}{}
		if !preset.RequiresKey {
			catalog.usableProviders[preset.ID] = struct{}{}
		}
	}

	provider := strings.ToLower(strings.TrimSpace(p.Provider))
	model := strings.TrimSpace(p.Model)
	if provider != "" || model != "" {
		if db.Pool == nil {
			return nil, fmt.Errorf("database unavailable, cannot verify model/provider")
		}
		if err := loadModelCatalog(ctx, catalog); err != nil {
			return nil, err
		}
	}

	// 只在确实选择了工具时才查引擎；`tools: []` 是缺省值，不应让引擎可用性
	// 影响普通 Profile 的保存。
	if toolNames, _ := profileToolNames(p.Tools); len(toolNames) > 0 {
		if h.python == nil {
			return nil, fmt.Errorf("python engine unavailable, cannot verify tools")
		}
		var out struct {
			Tools []struct {
				Name     string `json:"name"`
				Function struct {
					Name string `json:"name"`
				} `json:"function"`
			} `json:"tools"`
		}
		if err := h.python.GetJSON(ctx, "/v1/tools", &out); err != nil {
			return nil, fmt.Errorf("load tool catalog: %w", err)
		}
		for _, tool := range out.Tools {
			name := strings.TrimSpace(tool.Function.Name)
			if name == "" {
				name = strings.TrimSpace(tool.Name)
			}
			if name != "" {
				catalog.tools[name] = struct{}{}
			}
		}
	}

	if len(p.Skills) > 0 {
		if h.python == nil {
			return nil, fmt.Errorf("python engine unavailable, cannot verify skills")
		}
		target := "/v1/skills?user_id=" + url.QueryEscape(claims.UserID) + "&tenant_id=" + url.QueryEscape(tenantStr(claims.TenantID))
		var out struct {
			Skills []struct {
				Name string `json:"name"`
			} `json:"skills"`
		}
		if err := h.python.GetJSON(ctx, target, &out); err != nil {
			return nil, fmt.Errorf("load skill catalog: %w", err)
		}
		for _, skill := range out.Skills {
			if name := strings.TrimSpace(skill.Name); name != "" {
				catalog.skills[name] = struct{}{}
			}
		}
	}

	if len(p.Plugins) > 0 {
		names, err := imPluginNamesForUser(claims.UserID)
		if err != nil {
			return nil, fmt.Errorf("load plugin catalog: %w", err)
		}
		catalog.plugins = names
	}
	return catalog, nil
}

func loadModelCatalog(ctx context.Context, catalog *imProfileCatalog) error {
	rows, err := db.Pool.Query(ctx, `SELECT COALESCE(provider,''), COALESCE(name,'') FROM llm_models WHERE enabled = true`)
	if err != nil {
		return fmt.Errorf("load models: %w", err)
	}
	defer rows.Close()
	for rows.Next() {
		var provider, name string
		if rows.Scan(&provider, &name) != nil {
			continue
		}
		provider = strings.ToLower(strings.TrimSpace(provider))
		name = strings.TrimSpace(name)
		if provider == "" || name == "" {
			continue
		}
		if catalog.models[provider] == nil {
			catalog.models[provider] = make(map[string]struct{})
		}
		catalog.models[provider][name] = struct{}{}
	}
	if err := rows.Err(); err != nil {
		return fmt.Errorf("load models: %w", err)
	}

	keyRows, err := db.Pool.Query(ctx, `SELECT DISTINCT provider FROM llm_provider_keys WHERE status = 'active'`)
	if err != nil {
		return fmt.Errorf("load provider keys: %w", err)
	}
	defer keyRows.Close()
	for keyRows.Next() {
		var provider string
		if keyRows.Scan(&provider) != nil {
			continue
		}
		if provider = strings.ToLower(strings.TrimSpace(provider)); provider != "" {
			catalog.usableProviders[provider] = struct{}{}
		}
	}
	return keyRows.Err()
}

// validateProfileBindings 是纯校验：不读库、不联网，便于单测覆盖所有拒绝分支。
func validateProfileBindings(p *im.Profile, catalog *imProfileCatalog) error {
	if p == nil || catalog == nil {
		return nil
	}
	provider := strings.ToLower(strings.TrimSpace(p.Provider))
	model := strings.TrimSpace(p.Model)
	if provider != "" {
		if _, ok := catalog.providers[provider]; !ok {
			return fmt.Errorf("provider %q is not in the provider catalog", p.Provider)
		}
		if _, ok := catalog.usableProviders[provider]; !ok {
			return fmt.Errorf("provider %q has no usable key", p.Provider)
		}
	}
	if model != "" {
		if provider != "" {
			if _, ok := catalog.models[provider][model]; !ok {
				return fmt.Errorf("model %q is not available for provider %q", model, p.Provider)
			}
		} else if !modelAvailable(catalog, model) {
			return fmt.Errorf("model %q is not available", model)
		}
	}

	toolNames, err := profileToolNames(p.Tools)
	if err != nil {
		return err
	}
	for _, name := range toolNames {
		if _, ok := catalog.tools[name]; !ok {
			return fmt.Errorf("tools: unknown tool %q", name)
		}
	}
	for _, name := range p.Skills {
		name = strings.TrimSpace(name)
		if name == "" {
			continue
		}
		if _, ok := catalog.skills[name]; !ok {
			return fmt.Errorf("skills: unknown skill %q", name)
		}
	}
	for _, name := range p.Plugins {
		name = strings.TrimSpace(name)
		if name == "" {
			continue
		}
		if _, ok := catalog.plugins[name]; !ok {
			return fmt.Errorf("plugins: unknown plugin %q", name)
		}
	}
	return nil
}

func modelAvailable(catalog *imProfileCatalog, model string) bool {
	for provider, models := range catalog.models {
		if _, ok := models[model]; !ok {
			continue
		}
		if _, ok := catalog.providers[provider]; !ok {
			continue
		}
		if _, ok := catalog.usableProviders[provider]; ok {
			return true
		}
	}
	return false
}

// profileToolNames 从 Profile.Tools 里取工具名，兼容字符串数组与
// `[{"name": "..."}]` 两种历史形态。
func profileToolNames(raw json.RawMessage) ([]string, error) {
	if len(raw) == 0 || strings.TrimSpace(string(raw)) == "" || string(raw) == "null" {
		return nil, nil
	}
	var items []any
	if err := json.Unmarshal(raw, &items); err != nil {
		return nil, fmt.Errorf("tools must be a JSON array")
	}
	names := make([]string, 0, len(items))
	for i, item := range items {
		switch v := item.(type) {
		case string:
			name := strings.TrimSpace(v)
			if name == "" {
				return nil, fmt.Errorf("tools[%d] is empty", i)
			}
			names = append(names, name)
		case map[string]any:
			name, _ := v["name"].(string)
			name = strings.TrimSpace(name)
			if name == "" {
				return nil, fmt.Errorf("tools[%d].name is required", i)
			}
			names = append(names, name)
		default:
			return nil, fmt.Errorf("tools[%d] must be a string or object", i)
		}
	}
	return names, nil
}

// imPluginNamesForUser 读取当前用户 plugins.json 里的 MCP server 名。
// 插件配置按用户隔离（{PluginDataDir}/{user_id}/plugins.json），因此文件里
// 出现的名字天然对用户可见；市场安装同样写进这份文件。
func imPluginNamesForUser(userID string) (map[string]struct{}, error) {
	root := strings.TrimSpace(os.Getenv("PLUGIN_DATA_DIR"))
	if root == "" {
		root = filepath.Join(config.GetDefaultDataDir(), "plugins")
	}
	safe := filepath.Clean(filepath.Base(userID))
	if safe == "." || safe == "" {
		safe = "unknown"
	}
	path := filepath.Join(root, safe, "plugins.json")
	data, err := os.ReadFile(path)
	if err != nil {
		if os.IsNotExist(err) {
			return map[string]struct{}{}, nil
		}
		return nil, err
	}
	var doc struct {
		MCPServers []struct {
			Name string `json:"name"`
		} `json:"mcp_servers"`
	}
	if err := json.Unmarshal(data, &doc); err != nil {
		return nil, err
	}
	out := make(map[string]struct{}, len(doc.MCPServers))
	for _, server := range doc.MCPServers {
		if name := strings.TrimSpace(server.Name); name != "" {
			out[name] = struct{}{}
		}
	}
	return out, nil
}
