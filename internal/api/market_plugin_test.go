package api

// ZP-2 后端契约：插件包作为组合安装单元。
//
// 技能与 MCP 复用既有落点安装器，子资源按插件 id 命名空间隔离；因此这里同时
// 断言**落点事实**（plugins.json 条目、引擎收到的技能安装/启停/删除请求），
// 而不是只看安装返回的 ref。blocked 包必须在任何写入前拒绝，并把原因带到
// HTTP 422；外部插件的内嵌技能按自身字节计算摘要并隔离（inert）。

import (
	"context"
	"crypto/sha256"
	"encoding/json"
	"errors"
	"fmt"
	"net/http"
	"net/http/httptest"
	"os"
	"strings"
	"sync"
	"testing"

	"github.com/Athenavi/chiron/config"
	"github.com/Athenavi/chiron/internal/auth"
	"github.com/Athenavi/chiron/internal/engine"
	"github.com/Athenavi/chiron/internal/market"
)

type fakePluginPython struct {
	mu       sync.Mutex
	skills   map[string]map[string]any
	installs []map[string]any
}

func newFakePluginPython() *fakePluginPython {
	return &fakePluginPython{skills: map[string]map[string]any{}}
}

func pluginTestWriteJSON(w http.ResponseWriter, value any) {
	w.Header().Set("Content-Type", "application/json")
	_ = json.NewEncoder(w).Encode(value)
}

func (f *fakePluginPython) ServeHTTP(w http.ResponseWriter, r *http.Request) {
	f.mu.Lock()
	defer f.mu.Unlock()

	switch {
	case r.Method == http.MethodPost && r.URL.Path == "/v1/skills/install":
		var body map[string]any
		if err := json.NewDecoder(r.Body).Decode(&body); err != nil {
			http.Error(w, err.Error(), http.StatusBadRequest)
			return
		}
		inline, _ := body["inline"].(string)
		var skill map[string]any
		if err := json.Unmarshal([]byte(inline), &skill); err != nil {
			http.Error(w, "inline is not a JSON object", http.StatusBadRequest)
			return
		}
		name, _ := skill["name"].(string)
		if name == "" {
			http.Error(w, "missing skill name", http.StatusBadRequest)
			return
		}
		if required, _ := body["integrity_required"].(bool); required {
			got, _ := body["sha256"].(string)
			sum := sha256.Sum256([]byte(inline))
			if got != fmt.Sprintf("%x", sum) {
				http.Error(w, "sha256 mismatch", http.StatusBadRequest)
				return
			}
		}
		enabled := true
		if inert, _ := body["inert"].(bool); inert {
			enabled = false
		}
		f.skills[name] = map[string]any{"name": name, "enabled": enabled}
		f.installs = append(f.installs, body)
		pluginTestWriteJSON(w, map[string]any{
			"skill": map[string]any{"name": name}, "scope": "user", "enabled": enabled,
		})

	case r.Method == http.MethodPut && strings.HasPrefix(r.URL.Path, "/v1/skills/"):
		name := strings.TrimPrefix(r.URL.Path, "/v1/skills/")
		skill, ok := f.skills[name]
		if !ok || name == "" || strings.Contains(name, "/") {
			http.NotFound(w, r)
			return
		}
		var body struct {
			Enabled *bool `json:"enabled"`
		}
		if err := json.NewDecoder(r.Body).Decode(&body); err != nil {
			http.Error(w, err.Error(), http.StatusBadRequest)
			return
		}
		if body.Enabled != nil {
			skill["enabled"] = *body.Enabled
		}
		pluginTestWriteJSON(w, map[string]any{"skill": skill})

	case r.Method == http.MethodDelete && strings.HasPrefix(r.URL.Path, "/v1/skills/"):
		name := strings.TrimPrefix(r.URL.Path, "/v1/skills/")
		if _, ok := f.skills[name]; !ok {
			http.NotFound(w, r)
			return
		}
		delete(f.skills, name)
		pluginTestWriteJSON(w, map[string]any{"deleted": true})

	default:
		http.NotFound(w, r)
	}
}

func (f *fakePluginPython) skillEnabled(name string) (bool, bool) {
	f.mu.Lock()
	defer f.mu.Unlock()
	skill, ok := f.skills[name]
	if !ok {
		return false, false
	}
	enabled, _ := skill["enabled"].(bool)
	return enabled, true
}

func (f *fakePluginPython) skillNames() []string {
	f.mu.Lock()
	defer f.mu.Unlock()
	names := make([]string, 0, len(f.skills))
	for name := range f.skills {
		names = append(names, name)
	}
	return names
}

func (f *fakePluginPython) lastInstall() map[string]any {
	f.mu.Lock()
	defer f.mu.Unlock()
	if len(f.installs) == 0 {
		return nil
	}
	return f.installs[len(f.installs)-1]
}

func newPluginTestEnv(t *testing.T) (pluginMarketInstaller, *PluginHandler, *fakePluginPython) {
	t.Helper()
	dir := t.TempDir()
	cfg := &config.Config{PluginDataDir: dir}
	plugins := &PluginHandler{cfg: cfg, dataDir: dir}
	fake := newFakePluginPython()
	srv := httptest.NewServer(fake)
	t.Cleanup(srv.Close)
	return pluginMarketInstaller{plugins: plugins, py: engine.NewPythonClient(srv.URL)}, plugins, fake
}

func pluginClaimsCtx() context.Context {
	return auth.WithClaims(context.Background(), &auth.Claims{UserID: "u1", TenantID: 1})
}

func builtinPluginItem(t *testing.T, id string) market.Item {
	t.Helper()
	for _, item := range market.BuiltinItems() {
		if item.ID == id {
			return item
		}
	}
	t.Fatalf("内置插件条目 %q 不存在", id)
	return market.Item{}
}

func TestPluginInstaller_StarterKitLifecycle(t *testing.T) {
	inst, plugins, fake := newPluginTestEnv(t)
	ctx := pluginClaimsCtx()
	item := builtinPluginItem(t, "plugin:starter-kit")
	const skillName = "starter-kit-starter-skill"
	const mcpName = "starter-kit-starter-files"

	ref, err := inst.Install(ctx, item, nil)
	if err != nil {
		t.Fatalf("安装 starter-kit 失败: %v", err)
	}
	if got := refStringOf(ref, "name"); got != "starter-kit" {
		t.Errorf("ref.name = %q，want starter-kit", got)
	}
	skillRefs := refMapList(ref["skills"])
	if len(skillRefs) != 1 || refStringOf(skillRefs[0], "name") != skillName {
		t.Errorf("ref.skills = %#v，want 1 个 %s", ref["skills"], skillName)
	}
	mcpRefs := refMapList(ref["mcp"])
	if len(mcpRefs) != 1 || refStringOf(mcpRefs[0], "name") != mcpName {
		t.Errorf("ref.mcp = %#v，want 1 个 %s", ref["mcp"], mcpName)
	}
	commands, ok := ref["commands"].([]string)
	if !ok || len(commands) != 1 || commands[0] != "starter-check" {
		t.Errorf("ref.commands = %#v，want [starter-check]", ref["commands"])
	}
	if ref["ui"] == nil {
		t.Error("ref.ui 必须记录插件 UI 元数据")
	}
	if enabled, found := fake.skillEnabled(skillName); !found || !enabled {
		t.Errorf("技能 %s 应已被引擎安装且启用: found=%v enabled=%v", skillName, found, enabled)
	}

	pf, err := plugins.readPluginsFile("u1")
	if err != nil {
		t.Fatalf("读取 plugins.json 失败: %v", err)
	}
	if len(pf.MCPServers) != 1 {
		t.Fatalf("plugins.json mcp 条目 = %d，want 1", len(pf.MCPServers))
	}
	entry := pf.MCPServers[0]
	if entry.Name != mcpName {
		t.Errorf("mcp 名称 = %q，want %s", entry.Name, mcpName)
	}
	if entry.Status != pluginStatusActive {
		t.Errorf("内置插件 mcp status = %q，want active（仍需逐条授权）", entry.Status)
	}
	if entry.Approved {
		t.Error("插件包安装后 mcp 不得自动授权")
	}
	if entry.Env["STARTER_GREETING"] != "Hello" {
		t.Errorf("userConfig 默认值应写入落点 Env: %#v", entry.Env)
	}

	// 安装幂等：重复安装不产生重复 MCP、重复技能。
	if _, err := inst.Install(ctx, item, nil); err != nil {
		t.Fatalf("重复安装应幂等: %v", err)
	}
	pf, err = plugins.readPluginsFile("u1")
	if err != nil {
		t.Fatal(err)
	}
	if len(pf.MCPServers) != 1 {
		t.Errorf("重复安装后 mcp 条目 = %d，want 1", len(pf.MCPServers))
	}
	if names := fake.skillNames(); len(names) != 1 || names[0] != skillName {
		t.Errorf("重复安装后技能 = %v，want [%s]", names, skillName)
	}

	// 停用立刻生效：MCP 落点 inactive 且技能关闭。
	if err := inst.SetEnabled(ctx, item, ref, false); err != nil {
		t.Fatalf("停用失败: %v", err)
	}
	pf, err = plugins.readPluginsFile("u1")
	if err != nil {
		t.Fatal(err)
	}
	if pf.MCPServers[0].Status != pluginStatusInactive {
		t.Errorf("停用后 status = %q，want inactive", pf.MCPServers[0].Status)
	}
	if enabled, found := fake.skillEnabled(skillName); !found || enabled {
		t.Errorf("停用后技能应仍存在但 enabled=false: found=%v enabled=%v", found, enabled)
	}

	if err := inst.SetEnabled(ctx, item, ref, true); err != nil {
		t.Fatalf("启用失败: %v", err)
	}
	pf, err = plugins.readPluginsFile("u1")
	if err != nil {
		t.Fatal(err)
	}
	if pf.MCPServers[0].Status != pluginStatusActive {
		t.Errorf("启用后 status = %q，want active", pf.MCPServers[0].Status)
	}
	if enabled, _ := fake.skillEnabled(skillName); !enabled {
		t.Error("启用后技能应恢复 enabled=true")
	}

	// 卸载幂等：重复卸载 tolerate 404、不报错，落点清空。
	if err := inst.Uninstall(ctx, item, ref); err != nil {
		t.Fatalf("卸载失败: %v", err)
	}
	if names := fake.skillNames(); len(names) != 0 {
		t.Errorf("卸载后技能仍存在: %v", names)
	}
	pf, err = plugins.readPluginsFile("u1")
	if err != nil {
		t.Fatal(err)
	}
	if len(pf.MCPServers) != 0 {
		t.Errorf("卸载后 mcp 条目 = %d，want 0", len(pf.MCPServers))
	}
	if err := inst.Uninstall(ctx, item, ref); err != nil {
		t.Fatalf("重复卸载应幂等: %v", err)
	}
}

func TestPluginInstaller_BlockedRejectedWithReason(t *testing.T) {
	inst, plugins, fake := newPluginTestEnv(t)
	ctx := pluginClaimsCtx()
	blocked := market.Item{
		Kind: market.KindPlugin, ID: "plugin:blocked-legacy", Name: "blocked-legacy",
		Source: market.SourceBuiltin,
		Payload: []byte(`{"license_status":"blocked",` +
			`"blocked_reason":"upstream SKILL.md frontmatter says Proprietary; LICENSE.txt says Apache-2.0; pending clarification",` +
			`"skills":[]}`),
	}

	_, err := inst.Install(ctx, blocked, nil)
	if !errors.Is(err, market.ErrPluginBlocked) {
		t.Fatalf("blocked 包必须返回 ErrPluginBlocked，got %v", err)
	}
	if !strings.Contains(err.Error(), "upstream SKILL.md frontmatter says Proprietary") {
		t.Errorf("错误必须携带 blocked_reason，got %q", err.Error())
	}
	if names := fake.skillNames(); len(names) != 0 {
		t.Errorf("blocked 包不得触碰任何落点，技能=%v", names)
	}
	if _, readErr := plugins.readPluginsFile("u1"); !os.IsNotExist(readErr) {
		t.Errorf("blocked 包不得创建 plugins.json，readErr=%v", readErr)
	}

	// 缺 license_status 也按 blocked 处理（fail-closed）。
	missing := market.Item{
		Kind: market.KindPlugin, ID: "plugin:no-license", Name: "no-license",
		Source:  market.SourceBuiltin,
		Payload: []byte(`{"skills":[{"name":"x"}]}`),
	}
	if _, err := inst.Install(ctx, missing, nil); !errors.Is(err, market.ErrPluginBlocked) ||
		!strings.Contains(err.Error(), "missing license_status") {
		t.Errorf("缺 license_status 必须按 blocked 拒绝，got %v", err)
	}

	// HTTP 层 422 且原因可见。
	rec := httptest.NewRecorder()
	writeInstallError(rec, fmt.Errorf("%w: %s", market.ErrPluginBlocked,
		"upstream SKILL.md frontmatter says Proprietary; pending clarification"))
	if rec.Code != http.StatusUnprocessableEntity {
		t.Errorf("blocked 安装 status = %d，want 422; body=%s", rec.Code, rec.Body.String())
	}
	if !strings.Contains(rec.Body.String(), "pending clarification") {
		t.Errorf("422 响应必须包含原因，body=%s", rec.Body.String())
	}
}

func TestPluginInstaller_UserConfigAndExternalIntegrity(t *testing.T) {
	inst, plugins, fake := newPluginTestEnv(t)
	ctx := pluginClaimsCtx()
	base := builtinPluginItem(t, "plugin:starter-kit")

	var payload map[string]any
	if err := json.Unmarshal(base.Payload, &payload); err != nil {
		t.Fatal(err)
	}
	buildItem := func(fields []any) market.Item {
		copied := make(map[string]any, len(payload))
		for k, v := range payload {
			copied[k] = v
		}
		copied["userConfig"] = fields
		raw, err := json.Marshal(copied)
		if err != nil {
			t.Fatal(err)
		}
		item := base
		item.Payload = raw
		return item
	}

	requiredKey := buildItem([]any{
		map[string]any{"key": "STARTER_GREETING", "type": "string", "default": "Hello"},
		map[string]any{"key": "API_TOKEN", "type": "secret", "required": true},
		map[string]any{"key": "ENABLE_CACHE", "type": "boolean", "default": "true"},
		map[string]any{"key": "MAX_ITEMS", "type": "number", "default": "10"},
	})
	if _, err := inst.Install(ctx, requiredKey, nil); !errors.Is(err, market.ErrBadRequest) ||
		!strings.Contains(err.Error(), `missing required plugin config "API_TOKEN"`) {
		t.Fatalf("缺必填 userConfig 应 400，got %v", err)
	}

	invalidType := buildItem([]any{
		map[string]any{"key": "API_TOKEN", "type": "secret", "required": true},
		map[string]any{"key": "ENABLE_CACHE", "type": "boolean", "default": "maybe"},
	})
	if _, err := inst.Install(ctx, invalidType, map[string]string{"API_TOKEN": "secret-value-123"}); !errors.Is(err, market.ErrBadRequest) ||
		!strings.Contains(err.Error(), "must be boolean") {
		t.Fatalf("非法 boolean userConfig 应 400，got %v", err)
	}
	if _, readErr := plugins.readPluginsFile("u1"); !os.IsNotExist(readErr) {
		t.Errorf("userConfig 校验失败不得写入落点，readErr=%v", readErr)
	}

	external := requiredKey
	external.Source = "team"
	external.ManifestURL = "https://market.test/plugins/starter-kit.json"
	ref, err := inst.Install(ctx, external, map[string]string{"API_TOKEN": "secret-value-123"})
	if err != nil {
		t.Fatalf("外部插件安装失败: %v", err)
	}
	refJSON, _ := json.Marshal(ref)
	if strings.Contains(string(refJSON), "secret-value-123") {
		t.Errorf("安装 ref 不得携带 userConfig 凭据值: %s", refJSON)
	}

	body := fake.lastInstall()
	if body == nil {
		t.Fatal("假 Python 引擎未收到技能安装")
	}
	if required, _ := body["integrity_required"].(bool); !required {
		t.Errorf("外部插件内嵌技能必须要求 sha256 复验: %#v", body)
	}
	if inert, _ := body["inert"].(bool); !inert {
		t.Errorf("外部插件内嵌技能必须 inert 安装: %#v", body)
	}

	pf, err := plugins.readPluginsFile("u1")
	if err != nil {
		t.Fatal(err)
	}
	if len(pf.MCPServers) != 1 {
		t.Fatalf("plugins.json mcp 条目 = %d，want 1", len(pf.MCPServers))
	}
	entry := pf.MCPServers[0]
	if entry.Status != pluginStatusInactive {
		t.Errorf("外部插件 mcp status = %q，want inactive（装完隔离）", entry.Status)
	}
	if entry.Env["API_TOKEN"] != "secret-value-123" {
		t.Errorf("userConfig 值应写入落点 Env（供运行时使用）: %#v", entry.Env)
	}
	if entry.Env["STARTER_GREETING"] != "Hello" || entry.Env["ENABLE_CACHE"] != "true" ||
		entry.Env["MAX_ITEMS"] != "10" {
		t.Errorf("userConfig 默认值未正确生效: %#v", entry.Env)
	}
	if enabled, found := fake.skillEnabled("starter-kit-starter-skill"); !found || enabled {
		t.Errorf("外部插件内嵌技能必须以 enabled=false 隔离: found=%v enabled=%v", found, enabled)
	}

	// Update 复用落点里用户填过的 userConfig，不要求前端重填；ref 记录 previous_name。
	updatedItem := external
	updatedItem.Version = "0.2.0"
	updatedRef, err := inst.Update(ctx, updatedItem, ref)
	if err != nil {
		t.Fatalf("更新插件失败: %v", err)
	}
	if updated, _ := updatedRef["updated"].(bool); !updated {
		t.Errorf("更新后 ref.updated 应为 true: %#v", updatedRef)
	}
	if previous := refStringOf(updatedRef, "previous_name"); previous != "starter-kit" {
		t.Errorf("更新后 previous_name = %q，want starter-kit", previous)
	}
	pf, err = plugins.readPluginsFile("u1")
	if err != nil {
		t.Fatal(err)
	}
	if len(pf.MCPServers) != 1 || pf.MCPServers[0].Env["API_TOKEN"] != "secret-value-123" {
		t.Errorf("更新后应保留用户已填的 Env: %#v", pf.MCPServers)
	}

	if err := inst.Uninstall(ctx, external, updatedRef); err != nil {
		t.Fatalf("卸载外部插件失败: %v", err)
	}
}

func TestPluginEnableCheck_CoversBundleMCP(t *testing.T) {
	inst, plugins, _ := newPluginTestEnv(t)
	ctx := pluginClaimsCtx()
	item := builtinPluginItem(t, "plugin:starter-kit")
	ref, err := inst.Install(ctx, item, nil)
	if err != nil {
		t.Fatalf("安装失败: %v", err)
	}
	check := newPluginEnableCheck(plugins, plugins.cfg)

	if err := check(ctx, item, ref); !errors.Is(err, market.ErrEnableDenied) ||
		!strings.Contains(err.Error(), "must be approved") {
		t.Fatalf("未授权启用插件包应拒绝，got %v", err)
	}

	pf, err := plugins.readPluginsFile("u1")
	if err != nil {
		t.Fatal(err)
	}
	pf.MCPServers[0].Approved = true
	pf.CommandsEnabled = true
	if err := plugins.savePluginsFile("u1", pf); err != nil {
		t.Fatal(err)
	}
	if err := check(ctx, item, ref); err != nil {
		t.Fatalf("已授权且 commands_enabled=true 应允许启用: %v", err)
	}

	pf.CommandsEnabled = false
	if err := plugins.savePluginsFile("u1", pf); err != nil {
		t.Fatal(err)
	}
	if err := check(ctx, item, ref); !errors.Is(err, market.ErrEnableDenied) ||
		!strings.Contains(err.Error(), "commands are disabled") {
		t.Errorf("commands_enabled=false 应拒绝启用插件包，got %v", err)
	}

	// 纯技能/命令/UI 的插件包没有 MCP，不需要插件授权闸。
	if err := check(ctx, item, map[string]any{"name": "starter-kit"}); err != nil {
		t.Errorf("无 MCP 的插件包不应被插件授权闸拦住: %v", err)
	}
}
