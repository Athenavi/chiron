package api

import (
	"bytes"
	"context"
	"crypto/sha256"
	"encoding/json"
	"fmt"
	"log/slog"
	"regexp"
	"strconv"
	"strings"

	"github.com/Athenavi/chiron/internal/auth"
	"github.com/Athenavi/chiron/internal/engine"
	"github.com/Athenavi/chiron/internal/market"
)

// ── 落点 5/5：plugin → 技能 + MCP 的组合安装 ─────────────────────

// pluginMarketInstaller 把一个插件包拆成已有落点安装：技能走引擎、MCP 写
// plugins.json；命令与 UI 在运行时尚未接入前只记在安装 ref 里（可卸载、可展示），
// 不伪造可执行。
//
// 所有子资源都**按插件 id 命名空间**（`<plugin>-<child>`）：
//   - 重装/卸载同一包时名字稳定，重复调用天然幂等；
//   - 不覆盖用户手工安装的同名技能/插件，也不因两个包都带 `helper` 而冲突。
//
// 许可证策略先于任何落点检查：`license_status != "ok"` 的包一律拒绝，并把
// blocked_reason 带给用户（ErrPluginBlocked → 422）。这是 fail-closed：
// 缺 status、未知 status 都按 blocked 处理，不能靠省略字段绕过。
type pluginMarketInstaller struct {
	plugins *PluginHandler
	py      *engine.PythonClient
}

var (
	_ market.Installer = pluginMarketInstaller{}
	_ market.Updater   = pluginMarketInstaller{}
	_ market.Enabler   = pluginMarketInstaller{}
)

type pluginConfigField struct {
	Key         string `json:"key"`
	Label       string `json:"label,omitempty"`
	Description string `json:"description,omitempty"`
	Type        string `json:"type,omitempty"`
	Required    bool   `json:"required,omitempty"`
	Default     string `json:"default,omitempty"`
}

type pluginChildMCP struct {
	Name        string   `json:"name"`
	Transport   string   `json:"transport,omitempty"`
	Command     string   `json:"command"`
	Args        []string `json:"args,omitempty"`
	URL         string   `json:"url,omitempty"`
	Description string   `json:"description,omitempty"`
	Version     string   `json:"version,omitempty"`
	ReadOnly    bool     `json:"read_only,omitempty"`
}

type pluginCommand struct {
	Name        string `json:"name"`
	Description string `json:"description,omitempty"`
	Template    string `json:"template,omitempty"`
}

type pluginBundle struct {
	LicenseStatus string              `json:"license_status"`
	BlockedReason string              `json:"blocked_reason,omitempty"`
	UserConfig    []pluginConfigField `json:"userConfig,omitempty"`
	Skills        []json.RawMessage   `json:"skills,omitempty"`
	MCP           []pluginChildMCP    `json:"mcp,omitempty"`
	Commands      []pluginCommand     `json:"commands,omitempty"`
	UI            json.RawMessage     `json:"ui,omitempty"`
}

var (
	pluginConfigKeyRE = regexp.MustCompile(`^[A-Za-z_][A-Za-z0-9_]*$`)
	pluginPartUnsafe  = regexp.MustCompile(`[^a-z0-9_-]+`)
)

func parsePluginBundle(payload []byte) (*pluginBundle, error) {
	trimmed := bytes.TrimSpace(payload)
	if len(trimmed) == 0 {
		return nil, fmt.Errorf("%w: plugin payload is empty", market.ErrBadRequest)
	}
	var object map[string]json.RawMessage
	if err := json.Unmarshal(trimmed, &object); err != nil || object == nil {
		return nil, fmt.Errorf("%w: plugin payload must be a JSON object", market.ErrBadRequest)
	}
	var b pluginBundle
	if err := json.Unmarshal(trimmed, &b); err != nil {
		return nil, fmt.Errorf("%w: invalid plugin payload: %v", market.ErrBadRequest, err)
	}

	status := strings.ToLower(strings.TrimSpace(b.LicenseStatus))
	if status != "ok" {
		reason := strings.TrimSpace(b.BlockedReason)
		if reason == "" {
			switch status {
			case "blocked":
				reason = "license policy marks this plugin as blocked"
			case "":
				reason = "plugin payload is missing license_status"
			default:
				reason = "license_status=" + status
			}
		}
		return nil, fmt.Errorf("%w: %s", market.ErrPluginBlocked, reason)
	}

	hasComponent := len(b.Skills) > 0 || len(b.MCP) > 0 || len(b.Commands) > 0 ||
		(len(bytes.TrimSpace(b.UI)) > 0 && !bytes.Equal(bytes.TrimSpace(b.UI), []byte("null")))
	if !hasComponent {
		return nil, fmt.Errorf("%w: plugin bundle declares no skills, mcp, commands or ui", market.ErrBadRequest)
	}
	if len(b.Skills) > 0 {
		for i, raw := range b.Skills {
			var obj map[string]json.RawMessage
			if err := json.Unmarshal(raw, &obj); err != nil || len(obj) == 0 {
				return nil, fmt.Errorf("%w: plugin skill #%d must be a JSON object", market.ErrBadRequest, i+1)
			}
		}
	}
	seenMCP := map[string]bool{}
	for i := range b.MCP {
		entry := &b.MCP[i]
		entry.Name = strings.TrimSpace(entry.Name)
		if entry.Name == "" {
			return nil, fmt.Errorf("%w: plugin mcp #%d is missing name", market.ErrBadRequest, i+1)
		}
		if seenMCP[entry.Name] {
			return nil, fmt.Errorf("%w: duplicate plugin mcp name %q", market.ErrBadRequest, entry.Name)
		}
		seenMCP[entry.Name] = true
	}
	seenCommands := map[string]bool{}
	for i := range b.Commands {
		b.Commands[i].Name = strings.TrimSpace(b.Commands[i].Name)
		if b.Commands[i].Name == "" {
			return nil, fmt.Errorf("%w: plugin command #%d is missing name", market.ErrBadRequest, i+1)
		}
		if seenCommands[b.Commands[i].Name] {
			return nil, fmt.Errorf("%w: duplicate plugin command name %q", market.ErrBadRequest, b.Commands[i].Name)
		}
		seenCommands[b.Commands[i].Name] = true
	}
	ui := bytes.TrimSpace(b.UI)
	if len(ui) > 0 && !bytes.Equal(ui, []byte("null")) {
		var uiObj map[string]json.RawMessage
		if err := json.Unmarshal(ui, &uiObj); err != nil || len(uiObj) == 0 {
			return nil, fmt.Errorf("%w: plugin ui must be a non-empty JSON object", market.ErrBadRequest)
		}
	}
	return &b, nil
}

// resolvePluginConfig 校验 userConfig 声明并要求必填项有值（env 优先，其次默认值）。
// 返回的新 env 供 MCP 落点存储，不会写入安装 ref 或日志。
func resolvePluginConfig(fields []pluginConfigField, env map[string]string) (map[string]string, error) {
	out := make(map[string]string, len(env)+len(fields))
	for k, v := range env {
		out[k] = v
	}
	seen := make(map[string]bool, len(fields))
	for _, f := range fields {
		key := strings.TrimSpace(f.Key)
		if !pluginConfigKeyRE.MatchString(key) {
			return nil, fmt.Errorf("%w: invalid plugin userConfig key %q", market.ErrBadRequest, f.Key)
		}
		if seen[key] {
			return nil, fmt.Errorf("%w: duplicate plugin userConfig key %q", market.ErrBadRequest, key)
		}
		seen[key] = true
		typ := strings.ToLower(strings.TrimSpace(f.Type))
		switch typ {
		case "", "string", "secret", "boolean", "number":
		default:
			return nil, fmt.Errorf("%w: unsupported plugin userConfig type %q for %q",
				market.ErrBadRequest, f.Type, key)
		}
		rawValue, provided := out[key]
		value := strings.TrimSpace(rawValue)
		if value == "" && f.Default != "" {
			rawValue, provided = f.Default, true
			value = strings.TrimSpace(rawValue)
		}
		if value == "" {
			if f.Required {
				return nil, fmt.Errorf("%w: missing required plugin config %q", market.ErrBadRequest, key)
			}
			continue
		}
		if typ == "boolean" {
			if _, err := strconv.ParseBool(value); err != nil {
				return nil, fmt.Errorf("%w: plugin config %q must be boolean", market.ErrBadRequest, key)
			}
		}
		if typ == "number" {
			if _, err := strconv.ParseFloat(value, 64); err != nil {
				return nil, fmt.Errorf("%w: plugin config %q must be number", market.ErrBadRequest, key)
			}
		}
		if provided {
			out[key] = rawValue
		}
	}
	return out, nil
}

func pluginPart(s string, max int) string {
	part := pluginPartUnsafe.ReplaceAllString(strings.ToLower(strings.TrimSpace(s)), "-")
	part = strings.Trim(part, "-")
	if len(part) > max {
		part = strings.Trim(part[:max], "-")
	}
	return part
}

func pluginNamespace(item market.Item) string {
	base := item.ID
	if i := strings.IndexByte(base, ':'); i >= 0 {
		base = base[i+1:]
	}
	if part := pluginPart(base, 24); part != "" {
		return part
	}
	if part := pluginPart(item.Name, 24); part != "" {
		return part
	}
	return "plugin"
}

func pluginChildName(namespace, child, fallback string) string {
	part := pluginPart(firstNonEmpty(child, fallback), 32)
	if part == "" {
		part = "item"
	}
	return namespace + "-" + part
}

// rewriteSkillPayload 把内嵌技能改成**命名空间里的名字**后再交给引擎：
// 引擎按 payload.name 落盘，若保留原名字会覆盖用户自己的同名技能。
func rewriteSkillPayload(raw json.RawMessage, name string) ([]byte, error) {
	var obj map[string]json.RawMessage
	if err := json.Unmarshal(raw, &obj); err != nil || len(obj) == 0 {
		return nil, fmt.Errorf("skill payload must be a JSON object")
	}
	encodedName, _ := json.Marshal(name)
	obj["name"] = encodedName
	return json.Marshal(obj)
}

func pluginSHA256Hex(data []byte) string {
	sum := sha256.Sum256(data)
	return fmt.Sprintf("%x", sum[:])
}

func refMapList(value any) []map[string]any {
	switch typed := value.(type) {
	case []map[string]any:
		return typed
	case []any:
		out := make([]map[string]any, 0, len(typed))
		for _, entry := range typed {
			if m, ok := entry.(map[string]any); ok {
				out = append(out, m)
			}
		}
		return out
	case map[string]any:
		return []map[string]any{typed}
	default:
		return nil
	}
}

// pluginBundleMCPNames 取出插件安装 ref 里的 MCP 子插件名，供启用前授权检查。
func pluginBundleMCPNames(ref map[string]any) []string {
	children := refMapList(ref["mcp"])
	names := make([]string, 0, len(children))
	for _, child := range children {
		names = append(names, refStringOf(child, "name"))
	}
	return names
}

func (p pluginMarketInstaller) Install(ctx context.Context, item market.Item, env map[string]string) (map[string]any, error) {
	claims := auth.GetClaims(ctx)
	if claims == nil || claims.UserID == "" {
		return nil, fmt.Errorf("%w: missing identity", market.ErrBadRequest)
	}
	bundle, err := parsePluginBundle(item.Payload)
	if err != nil {
		return nil, err
	}
	if len(bundle.Skills) > 0 && p.py == nil {
		return nil, fmt.Errorf("%w: python engine unavailable for plugin skills", errInstallNotImplemented)
	}
	if len(bundle.MCP) > 0 && p.plugins == nil {
		return nil, fmt.Errorf("%w: plugin store unavailable for plugin mcp", errInstallNotImplemented)
	}
	effectiveEnv, err := resolvePluginConfig(bundle.UserConfig, env)
	if err != nil {
		return nil, err
	}

	namespace := pluginNamespace(item)
	sk := skillMarketInstaller{py: p.py}
	mc := mcpMarketInstaller{plugins: p.plugins}
	type childRef struct {
		item market.Item
		ref  map[string]any
	}
	var skillChildren, mcpChildren []childRef
	rollback := func() {
		for i := len(mcpChildren) - 1; i >= 0; i-- {
			child := mcpChildren[i]
			if err := mc.Uninstall(ctx, child.item, child.ref); err != nil {
				slog.Warn("plugin install rollback: uninstall mcp failed", "market_id", item.ID, "error", err)
			}
		}
		for i := len(skillChildren) - 1; i >= 0; i-- {
			child := skillChildren[i]
			if err := sk.Uninstall(ctx, child.item, child.ref); err != nil {
				slog.Warn("plugin install rollback: uninstall skill failed", "market_id", item.ID, "error", err)
			}
		}
	}

	for i, raw := range bundle.Skills {
		var meta struct {
			Name string `json:"name"`
		}
		_ = json.Unmarshal(raw, &meta)
		childName := pluginChildName(namespace, meta.Name, fmt.Sprintf("skill-%d", i+1))
		payload, err := rewriteSkillPayload(raw, childName)
		if err != nil {
			rollback()
			return nil, fmt.Errorf("%w: plugin skill #%d: %v", market.ErrBadRequest, i+1, err)
		}
		child := market.Item{
			Kind:    market.KindSkill,
			ID:      fmt.Sprintf("%s#skill/%d", item.ID, i),
			Name:    childName,
			Payload: payload,
			Source:  item.Source,
		}
		if item.Source != market.SourceBuiltin {
			// 外部插件的内嵌技能按自身字节哈希交给引擎复验；外层 manifest 的
			// 摘要只覆盖整个包，不能直接用来校验子技能。
			child.SHA256 = pluginSHA256Hex(payload)
		}
		ref, err := sk.Install(ctx, child, effectiveEnv)
		if err != nil {
			rollback()
			return nil, err
		}
		skillChildren = append(skillChildren, childRef{item: child, ref: ref})
	}

	for i, entry := range bundle.MCP {
		childName := pluginChildName(namespace, entry.Name, fmt.Sprintf("mcp-%d", i+1))
		payload, err := json.Marshal(entry)
		if err != nil {
			rollback()
			return nil, fmt.Errorf("%w: plugin mcp #%d: %v", market.ErrBadRequest, i+1, err)
		}
		child := market.Item{
			Kind:    market.KindMCP,
			ID:      fmt.Sprintf("%s#mcp/%d", item.ID, i),
			Name:    childName,
			Payload: payload,
			Source:  item.Source,
		}
		ref, err := mc.Install(ctx, child, effectiveEnv)
		if err != nil {
			rollback()
			return nil, err
		}
		mcpChildren = append(mcpChildren, childRef{item: child, ref: ref})
	}

	ref := map[string]any{"name": namespace, "market_id": item.ID}
	if len(skillChildren) > 0 {
		list := make([]map[string]any, 0, len(skillChildren))
		for _, child := range skillChildren {
			list = append(list, child.ref)
		}
		ref["skills"] = list
	}
	if len(mcpChildren) > 0 {
		list := make([]map[string]any, 0, len(mcpChildren))
		for _, child := range mcpChildren {
			list = append(list, child.ref)
		}
		ref["mcp"] = list
	}
	if len(bundle.Commands) > 0 {
		names := make([]string, 0, len(bundle.Commands))
		for _, command := range bundle.Commands {
			names = append(names, command.Name)
		}
		ref["commands"] = names
	}
	if ui := bytes.TrimSpace(bundle.UI); len(ui) > 0 && !bytes.Equal(ui, []byte("null")) {
		var uiValue any
		if err := json.Unmarshal(ui, &uiValue); err == nil {
			ref["ui"] = uiValue
		}
	}
	return ref, nil
}

func (p pluginMarketInstaller) Uninstall(ctx context.Context, item market.Item, ref map[string]any) error {
	claims := auth.GetClaims(ctx)
	if claims == nil || claims.UserID == "" {
		return fmt.Errorf("%w: missing identity", market.ErrBadRequest)
	}
	mc := mcpMarketInstaller{plugins: p.plugins}
	for _, childRef := range refMapList(ref["mcp"]) {
		child := market.Item{Kind: market.KindMCP, ID: item.ID, Source: item.Source}
		if err := mc.Uninstall(ctx, child, childRef); err != nil {
			return err
		}
	}
	sk := skillMarketInstaller{py: p.py}
	for _, childRef := range refMapList(ref["skills"]) {
		child := market.Item{Kind: market.KindSkill, ID: item.ID, Source: item.Source}
		if err := sk.Uninstall(ctx, child, childRef); err != nil {
			return err
		}
	}
	return nil
}

// Update 实现 market.Updater：先撤旧子资源再按新内容重装；MCP 落点里用户填过的
// Env 只在本函数内临时取回复用，不写入 ref/日志。
func (p pluginMarketInstaller) Update(ctx context.Context, item market.Item, ref map[string]any) (map[string]any, error) {
	env := p.storedMCPEnv(ctx, ref)
	if err := p.Uninstall(ctx, item, ref); err != nil {
		return nil, err
	}
	newRef, err := p.Install(ctx, item, env)
	if err != nil {
		return nil, err
	}
	if previous := refStringOf(ref, "name"); previous != "" {
		newRef["previous_name"] = previous
	}
	newRef["updated"] = true
	return newRef, nil
}

func (p pluginMarketInstaller) storedMCPEnv(ctx context.Context, ref map[string]any) map[string]string {
	if p.plugins == nil {
		return nil
	}
	claims := auth.GetClaims(ctx)
	if claims == nil || claims.UserID == "" {
		return nil
	}
	names := pluginBundleMCPNames(ref)
	if len(names) == 0 {
		return nil
	}
	wanted := make(map[string]bool, len(names))
	for _, name := range names {
		if name != "" {
			wanted[name] = true
		}
	}
	p.plugins.mu.Lock()
	defer p.plugins.mu.Unlock()
	pf, err := p.plugins.readPluginsFile(claims.UserID)
	if err != nil {
		return nil
	}
	out := map[string]string{}
	for _, entry := range pf.MCPServers {
		if !wanted[entry.Name] {
			continue
		}
		for k, v := range entry.Env {
			out[k] = v
		}
	}
	return out
}

// SetEnabled 实现 market.Enabler：MCP 先切（执行面 fail-closed），再切内嵌技能。
func (p pluginMarketInstaller) SetEnabled(ctx context.Context, item market.Item, ref map[string]any, enabled bool) error {
	claims := auth.GetClaims(ctx)
	if claims == nil || claims.UserID == "" {
		return fmt.Errorf("%w: missing identity", market.ErrBadRequest)
	}
	mc := mcpMarketInstaller{plugins: p.plugins}
	for _, childRef := range refMapList(ref["mcp"]) {
		child := market.Item{Kind: market.KindMCP, ID: item.ID, Source: item.Source}
		if err := mc.SetEnabled(ctx, child, childRef, enabled); err != nil {
			return err
		}
	}
	sk := skillMarketInstaller{py: p.py}
	for _, childRef := range refMapList(ref["skills"]) {
		child := market.Item{Kind: market.KindSkill, ID: item.ID, Source: item.Source}
		if err := sk.SetEnabled(ctx, child, childRef, enabled); err != nil {
			return err
		}
	}
	return nil
}
