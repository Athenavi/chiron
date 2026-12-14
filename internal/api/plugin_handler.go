package api

import (
	"bufio"
	"context"
	"encoding/json"
	"errors"
	"log/slog"
	"net/http"
	"os"
	"os/exec"
	"path/filepath"
	"regexp"
	"strings"
	"sync"
	"time"

	"github.com/JulyZ0/chiron-desktop/config"
	"github.com/JulyZ0/chiron-desktop/internal/auth"
	"github.com/JulyZ0/chiron-desktop/internal/engine"
)

// PluginHandler manages per-user MCP plugin configurations.
// 配置存储：{PluginDataDir}/{user_id}/plugins.json（用户级隔离，S 安全修复：
// 原实现全局单文件，任何登录用户都可读写/修改其他用户的插件配置）。
type PluginHandler struct {
	cfg           *config.Config
	authenticator *auth.Authenticator
	dataDir       string
	mu            sync.Mutex
	// python 只用于只读的内置插件清单（真相在引擎的 builtin.py）。
	python *engine.PythonClient
}

// MCPPlugin represents an MCP server configuration entry.
type MCPPlugin struct {
	Name string `json:"name"`
	// Transport：传输方式。空串 = "stdio"（老数据/新建默认），可选 "http_sse"。
	//
	// 之所以用**空串代表 stdio** 而不是 `omitempty` 的显式默认：`plugins.json` 是
	// 网关与引擎共同读写的既有文件，历史上所有条目都没有这个字段。加一层"空 =
	// stdio"的归一化（`pluginTransport`），老配置无需迁移即可继续工作。
	Transport string `json:"transport,omitempty"`
	// Command：stdio 传输要拉起的可执行文件。http_sse 传输下必须为空。
	Command string            `json:"command"`
	Args    []string          `json:"args,omitempty"`
	Env     map[string]string `json:"env,omitempty"`
	// URL：http_sse 传输的 MCP 端点。stdio 传输下必须为空。
	//
	// 凭据可能出现在 userinfo 或 query 里（部分 server 这样传 token），所以这条
	// 字段与 Env 一样按**敏感**对待：列表返回时脱敏，并且计入审批摘要。
	URL         string `json:"url,omitempty"`
	Description string `json:"description,omitempty"`
	Version     string `json:"version,omitempty"`
	Status      string `json:"status"`
	Source      string `json:"source,omitempty"` // "market" = 市场授权叠加项（非用户本地配置）
	// Approved：**用户级**「每插件一次性授权」——该插件是否已被用户确认可以执行。
	// 默认 false（未授权，不可执行）。
	//
	// H24：**任何影响"执行什么"的改动都会重置它**（command / args / env / read_only），
	// 不只是 command —— 用户当初同意的是那组参数，不是"任何参数组合"。
	Approved bool `json:"approved,omitempty"`
	// ApprovalDigest 是批准时那组执行参数的摘要（`pluginApprovalDigest`）。
	//
	// 它让"授权绑定到具体配置"这件事**可核对**：审批通过时写入，配置一改就清空。
	// 引擎侧只看 `approved`（有摘要说明绑定成立），网关侧在 /test 与 broker 入口比对摘要。
	ApprovalDigest string `json:"approval_digest,omitempty"`
	// ReadOnly：该 server 是否**只提供只读操作**。默认 false = fail-closed。
	//
	// 引擎侧据此分流（python-engine/app/plugins/pool.py:331）：
	//   - true  ⇒ 引擎**直连**该 server，工具走进程内连接；
	//   - false ⇒ 引擎不连，改为注册"经独立 MCP broker 调用"的代理工具。
	//
	// 语义是**安全声明而非偏好**：声明 true 等于说"这个 server 的凭据可以留在 agent
	// 能读到的进程里"。只能对确定不含写/删/外部副作用、且不持有高权限凭据的 server 声明
	// （例如 xerj 这类只读检索服务）。审计见 app/plugins/audit.py。
	ReadOnly bool `json:"read_only,omitempty"`
	// OAuth：插件级的 OAuth 客户端配置（见 plugin_oauth.go）。
	//
	// 为什么放在插件条目上而不是全局配置：每个 MCP server 的授权服务器与 client
	// 注册各不相同，全局一份无法表达。它属于「执行输入」——换 client 等于换身份，
	// 所以计入审批摘要（v3），改动会重置 `approved`。
	OAuth *PluginOAuth `json:"oauth,omitempty"`
}

// pluginsFile is the on-disk structure of plugins.json.
type pluginsFile struct {
	MCPServers []MCPPlugin `json:"mcp_servers"`
	// CommandsEnabled：**用户级总开关**——是否允许执行本用户的插件命令（默认 false = 未授权）。
	// 与运维级的 PLUGIN_COMMAND_ALLOWLIST（**可选上界**）是两层不同的闸，
	// 完整执行闸见 checkPluginExecutionAllowed。
	CommandsEnabled bool `json:"commands_enabled,omitempty"`
}

func NewPluginHandler(cfg *config.Config, authenticator *auth.Authenticator, python ...*engine.PythonClient) *PluginHandler {
	dir := cfg.PluginDataDir
	if dir == "" {
		dir = filepath.Join(".", "data", "plugins")
	}
	h := &PluginHandler{cfg: cfg, authenticator: authenticator, dataDir: dir}
	if len(python) > 0 {
		h.python = python[0]
	}
	return h
}

// userPluginPath 返回当前用户的插件配置文件路径。
func (h *PluginHandler) userPluginPath(userID string) string {
	// 安全：清理 userID 防止路径遍历（如 ../tenant/evil）
	safe := filepath.Clean(filepath.Base(userID))
	if safe == "." || safe == "" {
		safe = "unknown"
	}
	return filepath.Join(h.dataDir, safe, "plugins.json")
}

// resolveUser 从请求认证信息取当前用户 ID（authMW 已保证登录）。
func (h *PluginHandler) resolveUser(r *http.Request) string {
	claims := auth.GetClaims(r.Context())
	if claims != nil {
		return claims.UserID
	}
	return ""
}

// ── Builtin ──

// Builtin 返回内置 MCP 插件清单（含不可用项与安装提示）。
// 只读代理引擎：内置插件的命令/可用性判断在 `python-engine/app/plugins/builtin.py`。
func (h *PluginHandler) Builtin(w http.ResponseWriter, r *http.Request) {
	if h.python == nil {
		JSONWithCode(w, http.StatusServiceUnavailable, CodeServiceUnavailable, nil,
			"python engine unavailable")
		return
	}
	var resp map[string]interface{}
	if err := h.python.GetJSON(r.Context(), "/v1/plugins/builtin", &resp); err != nil {
		JSONWithCode(w, http.StatusBadGateway, CodeServiceUnavailable, nil,
			"failed to read builtin plugins: "+err.Error())
		return
	}
	OK(w, resp)
}

// ── List ──

func (h *PluginHandler) List(w http.ResponseWriter, r *http.Request) {
	userID := h.resolveUser(r)
	if userID == "" {
		Unauthorized(w, ErrAuthRequired)
		return
	}
	plugins, err := h.readPlugins(userID)
	if err != nil {
		if os.IsNotExist(err) {
			OK(w, []MCPPlugin{})
			return
		}
		slog.Error("plugin list: read plugins.json", "error", err)
		InternalError(w, "failed to read plugins config")
		return
	}

	for i := range plugins {
		if plugins[i].Status == "" {
			plugins[i].Status = "active"
		}
	}

	maskSensitiveEnv(plugins)
	OK(w, plugins)
}

// ── Install ──

func (h *PluginHandler) Install(w http.ResponseWriter, r *http.Request) {
	userID := h.resolveUser(r)
	if userID == "" {
		Unauthorized(w, ErrAuthRequired)
		return
	}
	name := r.PathValue("name")
	if name == "" {
		BadRequest(w, "plugin name is required")
		return
	}
	if !validPluginName(name) {
		BadRequest(w, "invalid plugin name")
		return
	}

	var body struct {
		Transport   string            `json:"transport,omitempty"`
		Command     string            `json:"command"`
		Args        []string          `json:"args,omitempty"`
		Env         map[string]string `json:"env,omitempty"`
		URL         string            `json:"url,omitempty"`
		Description string            `json:"description"`
		Version     string            `json:"version"`
		ReadOnly    bool              `json:"read_only,omitempty"`
		OAuth       *PluginOAuth      `json:"oauth,omitempty"`
	}
	if err := DecodeJSON(w, r, &body); err != nil {
		BadRequest(w, ErrInvalidReq)
		return
	}
	if err := validatePluginOAuth(body.OAuth, body.Transport); err != nil {
		BadRequest(w, err.Error())
		return
	}
	// 传输方式决定必填字段：stdio 要 command、http_sse 要 url，两者互斥。
	// 这里的校验是**形态**校验（是否自洽），与"能否执行"无关 —— 允许先存下来，
	// 执行时再由用户级闸（总开关 + 每插件授权）决定。
	candidate := MCPPlugin{
		Name: name, Transport: body.Transport, Command: body.Command,
		Args: body.Args, Env: body.Env, URL: body.URL,
		Description: body.Description, Version: body.Version,
		Status: "active", ReadOnly: body.ReadOnly, OAuth: normalizePluginOAuth(body.OAuth),
	}
	if err := validatePluginTransportShape(candidate); err != nil {
		BadRequest(w, err.Error())
		return
	}
	// 创建**不再**要求命中运维白名单（那是可选上界）：只校验命令**形态**，允许先把插件存
	// 下来；能否执行由**用户级**闸（总开关 + 每插件授权）在真正执行时决定。
	// HTTP 传输没有命令可管，跳过命令白名单（url 的形态已在上一步校验）。
	if transportOf(candidate) == TransportStdio {
		if err := checkOperatorAllowlist(body.Command, h.cfg); err != nil {
			Forbidden(w, "plugin command not allowed")
			return
		}
	}

	h.mu.Lock()
	defer h.mu.Unlock()

	plugins, err := h.readPlugins(userID)
	if err != nil && !os.IsNotExist(err) {
		slog.Error("plugin install: read plugins.json", "error", err)
		InternalError(w, "failed to read plugins config")
		return
	}
	if plugins == nil {
		plugins = []MCPPlugin{}
	}

	for _, p := range plugins {
		if p.Name == name {
			BadRequest(w, "plugin already installed: "+name)
			return
		}
	}

	plugin := MCPPlugin{
		Name: name, Transport: candidate.Transport, Command: body.Command,
		Args: body.Args, Env: body.Env, URL: body.URL,
		Description: body.Description, Version: body.Version, Status: "active",
		ReadOnly: body.ReadOnly, OAuth: candidate.OAuth,
	}
	plugins = append(plugins, plugin)

	if err := h.writePlugins(userID, plugins); err != nil {
		slog.Error("plugin install: write plugins.json", "error", err)
		InternalError(w, "failed to save plugins config")
		return
	}

	slog.Info("plugin installed", "user", userID, "name", name, "command", body.Command)
	OK(w, plugin)
}

// ── Uninstall ──

func (h *PluginHandler) Uninstall(w http.ResponseWriter, r *http.Request) {
	userID := h.resolveUser(r)
	if userID == "" {
		Unauthorized(w, ErrAuthRequired)
		return
	}
	name := r.PathValue("name")
	if name == "" {
		BadRequest(w, "plugin name is required")
		return
	}

	h.mu.Lock()
	defer h.mu.Unlock()

	plugins, err := h.readPlugins(userID)
	if err != nil {
		if os.IsNotExist(err) {
			NotFound(w, "plugin not found: "+name)
			return
		}
		slog.Error("plugin uninstall: read plugins.json", "error", err)
		InternalError(w, "failed to read plugins config")
		return
	}

	found := false
	updated := make([]MCPPlugin, 0, len(plugins))
	for _, p := range plugins {
		if p.Name == name {
			found = true
			continue
		}
		updated = append(updated, p)
	}
	if !found {
		NotFound(w, "plugin not found: "+name)
		return
	}

	if err := h.writePlugins(userID, updated); err != nil {
		slog.Error("plugin uninstall: write plugins.json", "error", err)
		InternalError(w, "failed to save plugins config")
		return
	}

	slog.Info("plugin uninstalled", "user", userID, "name", name)
	OK(w, map[string]string{"status": "deleted", "name": name})
}

// ── Update ──

func (h *PluginHandler) Update(w http.ResponseWriter, r *http.Request) {
	userID := h.resolveUser(r)
	if userID == "" {
		Unauthorized(w, ErrAuthRequired)
		return
	}
	name := r.PathValue("name")
	if name == "" {
		BadRequest(w, "plugin name is required")
		return
	}
	var body struct {
		Transport   *string            `json:"transport,omitempty"`
		Command     *string            `json:"command"`
		Args        *[]string          `json:"args,omitempty"`
		Env         *map[string]string `json:"env,omitempty"`
		URL         *string            `json:"url,omitempty"`
		Description *string            `json:"description,omitempty"`
		Version     *string            `json:"version,omitempty"`
		Status      *string            `json:"status,omitempty"`
		ReadOnly    *bool              `json:"read_only,omitempty"`
		// OAuth 用 RawMessage：*PluginOAuth 分不清「未提供」与「显式置空」，
		// 而清空 OAuth 配置（传 null）是合法操作。nil 表示未提供。
		OAuth json.RawMessage `json:"oauth,omitempty"`
	}
	if err := DecodeJSON(w, r, &body); err != nil {
		BadRequest(w, ErrInvalidReq)
		return
	}
	var oauthProvided bool
	var oauthValue *PluginOAuth
	// client_secret 在列表接口里是脱敏值（`redacted`），前端拿不到原值。因此
	// 「字段缺席」必须理解为**保持原值**，只有显式给空串才视为清空 —— 否则用户
	// 只改 scopes 保存一次，就会把机密客户端的 secret 悄悄抹掉。
	var oauthSecretProvided bool
	if len(body.OAuth) > 0 {
		oauthProvided = true
		if strings.TrimSpace(string(body.OAuth)) != "null" {
			if err := json.Unmarshal(body.OAuth, &oauthValue); err != nil {
				BadRequest(w, "invalid oauth config")
				return
			}
			var fields map[string]json.RawMessage
			if err := json.Unmarshal(body.OAuth, &fields); err == nil {
				_, oauthSecretProvided = fields["client_secret"]
			}
		}
		oauthValue = normalizePluginOAuth(oauthValue)
	}
	if body.Status != nil && *body.Status != "active" && *body.Status != "inactive" {
		BadRequest(w, "status must be active or inactive")
		return
	}
	if body.Transport == nil && body.Command == nil && body.Args == nil && body.Env == nil &&
		body.URL == nil && body.Description == nil && body.Version == nil &&
		body.Status == nil && body.ReadOnly == nil && !oauthProvided {
		BadRequest(w, "nothing to update")
		return
	}

	h.mu.Lock()
	defer h.mu.Unlock()

	plugins, err := h.readPlugins(userID)
	if err != nil {
		InternalError(w, "failed to read plugins config")
		return
	}
	updated := false
	for i := range plugins {
		if plugins[i].Name != name {
			continue
		}
		// 授权输入快照：比较的是"用户当初批准的那组执行参数"。
		before := pluginApprovalInput(plugins[i])
		// 先把本次要改的字段全部应用，再统一做**组合**校验 —— 传输方式与
		// command/url 是互斥关系，逐字段校验会把"同时把 transport 改成 http_sse
		// 并清空 command"这种合法更新判成非法。
		if body.Transport != nil {
			plugins[i].Transport = *body.Transport
		}
		if body.Command != nil {
			plugins[i].Command = *body.Command
		}
		if body.Args != nil {
			plugins[i].Args = *body.Args
		}
		if body.Env != nil {
			plugins[i].Env = *body.Env
		}
		if body.URL != nil {
			plugins[i].URL = *body.URL
		}
		if body.Description != nil {
			plugins[i].Description = *body.Description
		}
		if body.Version != nil {
			plugins[i].Version = *body.Version
		}
		if body.Status != nil {
			plugins[i].Status = *body.Status
		}
		if body.ReadOnly != nil {
			plugins[i].ReadOnly = *body.ReadOnly
		}
		if oauthProvided {
			// secret 缺席 ⇒ 沿用已存值；显式空串 ⇒ 清空。
			if oauthValue != nil && !oauthSecretProvided && plugins[i].OAuth != nil {
				oauthValue.ClientSecret = plugins[i].OAuth.ClientSecret
			}
			plugins[i].OAuth = oauthValue
		}
		if err := validatePluginTransportShape(plugins[i]); err != nil {
			BadRequest(w, err.Error())
			return
		}
		// 命令形态/运维白名单只对 stdio 有意义；HTTP 传输没有命令可管。
		if transportOf(plugins[i]) == TransportStdio {
			if err := checkOperatorAllowlist(plugins[i].Command, h.cfg); err != nil {
				Forbidden(w, "plugin command not allowed")
				return
			}
		}
		if err := validatePluginOAuth(plugins[i].OAuth, transportOf(plugins[i])); err != nil {
			BadRequest(w, err.Error())
			return
		}
		// 上面 normalize 过一次，这里落盘的是归一化后的形状（全空 ⇒ nil）。
		plugins[i].OAuth = normalizePluginOAuth(plugins[i].OAuth)
		// H24：**任何影响"到底执行什么"的改动都要让旧授权失效**。
		//
		// 旧实现只对 `Command` 重置 `Approved`：于是把 `args` 从 `["--read-only"]` 改成
		// `["--exec", "rm -rf /"]`、或在 `env` 里塞进别的 token，都不需要重新授权 ——
		// 用户当初同意的是"跑这个命令"，不是"跑任何参数组合"。
		//
		// `ReadOnly` 同样算：它决定引擎是**直连**还是走 broker，改它就是改执行面。
		approvalInputChanged := pluginApprovalInput(plugins[i]) != before
		if approvalInputChanged {
			plugins[i].Approved = false
			plugins[i].ApprovalDigest = ""
		}
		updated = true
		break
	}
	if !updated {
		NotFound(w, "plugin not found: "+name)
		return
	}
	if err := h.writePlugins(userID, plugins); err != nil {
		InternalError(w, "failed to save plugins config")
		return
	}
	for _, p := range plugins {
		if p.Name == name {
			// 与列表接口同口径：`client_secret` 是凭据，读接口一律脱敏。
			// 写接口若回明文，用户每保存一次浏览器/日志里就多一份 secret。
			view := []MCPPlugin{p}
			maskSensitiveEnv(view)
			OK(w, view[0])
			return
		}
	}
	OK(w, map[string]string{"name": name, "updated": "true"})
}

// ── Test ──

func (h *PluginHandler) Test(w http.ResponseWriter, r *http.Request) {
	// 执行**不再**强制 owner/admin —— 授权已下沉到**用户级**（总开关 + 每插件一次性授权）；
	// 完整闸门见下方 checkPluginExecutionAllowed。
	userID := h.resolveUser(r)
	if userID == "" {
		Unauthorized(w, ErrAuthRequired)
		return
	}
	name := r.PathValue("name")
	if name == "" {
		BadRequest(w, "plugin name is required")
		return
	}

	pf, err := h.readPluginsFile(userID)
	if err != nil {
		InternalError(w, "failed to read plugins config")
		return
	}
	plugins := pf.MCPServers
	var plugin *MCPPlugin
	for i := range plugins {
		if plugins[i].Name == name {
			plugin = &plugins[i]
			break
		}
	}
	if plugin == nil {
		NotFound(w, "plugin not found: "+name)
		return
	}

	start := time.Now()
	ctx, cancel := context.WithTimeout(r.Context(), 8*time.Second)
	defer cancel()

	// 执行闸（deny-by-default）：命令形态 + 放行名单 + 用户总开关 + 该插件已授权
	// H24：先按**摘要**判定"这份授权是否仍对应当前配置"，再走总开关/allowlist 检查。
	// 老数据（approved 但没有 digest）在这里就判为未授权 —— 宁可让用户重按一次同意。
	if !pluginApprovedFor(*plugin) {
		Forbidden(w, "plugin is not approved for its current configuration")
		return
	}
	if err := checkPluginExecutionAllowed(*plugin, pf.CommandsEnabled, h.cfg); err != nil {
		resp := map[string]interface{}{
			"ok": false, "message": err.Error(),
			"duration_ms": time.Since(start).Milliseconds(),
		}
		// 命令被放行名单挡下时，前端要能就地弹「加入白名单」——
		// 只给一句英文错误会让用户卡在"配置了插件却永远连不上"。
		var allowErr *pluginAllowlistError
		if errors.As(err, &allowErr) {
			resp["code"] = "plugin_command_not_allowed"
			resp["command"] = allowErr.Command
			resp["from_env"] = allowErr.FromEnv
		}
		OK(w, resp)
		return
	}
	// 参数校验：挡控制字符与路径穿越（命令白名单之外的补充，见 checkPluginArgsAllowed）。
	if err := checkPluginArgsAllowed(plugin.Args); err != nil {
		OK(w, map[string]interface{}{
			"ok": false, "message": "plugin args rejected: " + err.Error(),
			"duration_ms": time.Since(start).Milliseconds(),
		})
		return
	}

	// HTTP（SSE）传输没有进程可拉：发一次 initialize 探测端点是否可用。
	// 放在这里的理由同工：前面的授权闸对两种传输**同样**适用，只有"怎么建连"不同。
	if transportOf(*plugin) == TransportHTTPSSE {
		ok, msg := probeMCPHTTPServer(ctx, *plugin)
		OK(w, map[string]interface{}{
			"ok": ok, "message": msg, "transport": TransportHTTPSSE,
			"duration_ms": time.Since(start).Milliseconds(),
		})
		return
	}

	cmd := exec.CommandContext(ctx, plugin.Command, plugin.Args...)
	// P0 安全：仅传递安全的环境变量到插件子进程，避免泄露宿主密钥
	cmd.Env = []string{
		"PATH=" + os.Getenv("PATH"),
		"HOME=" + os.Getenv("HOME"),
		"LANG=" + os.Getenv("LANG"),
		"TERM=" + os.Getenv("TERM"),
	}
	// 如果 PATH 为空，设置合理默认值
	if cmd.Env[0] == "PATH=" {
		cmd.Env[0] = "PATH=/usr/local/bin:/usr/bin:/bin"
	}
	for k, v := range plugin.Env {
		cmd.Env = append(cmd.Env, k+"="+v)
	}
	stdin, err := cmd.StdinPipe()
	if err != nil {
		logAndRespond(w, err, http.StatusInternalServerError, "stdin pipe failed")
		return
	}
	stdout, err := cmd.StdoutPipe()
	if err != nil {
		logAndRespond(w, err, http.StatusInternalServerError, "stdout pipe failed")
		return
	}
	if err := cmd.Start(); err != nil {
		OK(w, map[string]interface{}{
			"ok": false, "message": "plugin process start failed",
			"duration_ms": time.Since(start).Milliseconds(),
		})
		return
	}
	// cmd.Start 成功后确保清理：context 超时后 exec.CommandContext 会终止进程树
	defer func() {
		_ = cmd.Process.Kill()
		_ = cmd.Wait() // 等待子进程退出，防止僵尸进程
	}()

	req := `{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"chiron","version":"1.0"}}}`
	if _, err := stdin.Write([]byte(req + "\n")); err != nil {
		OK(w, map[string]interface{}{
			"ok": false, "message": "write handshake request failed",
			"duration_ms": time.Since(start).Milliseconds(),
		})
		return
	}

	type respLine struct {
		line string
		err  error
	}
	ch := make(chan respLine, 1)
	go func() {
		line, err := bufio.NewReader(stdout).ReadString('\n')
		ch <- respLine{line: line, err: err}
	}()

	select {
	case resp := <-ch:
		ok := resp.err == nil && strings.Contains(resp.line, "jsonrpc")
		msg := "MCP 握手成功"
		if !ok {
			msg = "无有效 MCP initialize 响应" + strings.TrimSpace(resp.line)
			if resp.err != nil {
				msg = "read response failed"
			}
		}
		OK(w, map[string]interface{}{
			"ok": ok, "message": msg,
			"duration_ms": time.Since(start).Milliseconds(),
		})
	case <-ctx.Done():
		OK(w, map[string]interface{}{
			"ok": false, "message": "连接超时（无 MCP initialize 响应）",
			"duration_ms": time.Since(start).Milliseconds(),
		})
	}
}

// ── Internal helpers ──

func (h *PluginHandler) readPluginsFile(userID string) (pluginsFile, error) {
	data, err := os.ReadFile(h.userPluginPath(userID))
	if err != nil {
		return pluginsFile{}, err
	}
	var pf pluginsFile
	if err := json.Unmarshal(data, &pf); err != nil {
		return pluginsFile{}, err
	}
	if pf.MCPServers == nil {
		pf.MCPServers = []MCPPlugin{}
	}
	return pf, nil
}

func (h *PluginHandler) readPlugins(userID string) ([]MCPPlugin, error) {
	pf, err := h.readPluginsFile(userID)
	if err != nil {
		return nil, err
	}
	return pf.MCPServers, nil
}

// savePluginsFile 原子写 plugins.json（临时文件 + Rename，权限 0600）。
//
// 为什么必须原子（H5 的"原子安装/更新"）：市场安装与插件页配置写的是**同一份文件**。
// 直接 os.WriteFile 在截断与写满之间崩溃会留下半截 JSON —— 用户看到的是"插件全没了"，
// 而市场侧还会以为"记录在、配置也在"。临时文件 + Rename 让读侧永远看到完整的一代。
func (h *PluginHandler) savePluginsFile(userID string, pf pluginsFile) error {
	if pf.MCPServers == nil {
		pf.MCPServers = []MCPPlugin{}
	}
	path := h.userPluginPath(userID)
	dir := filepath.Dir(path)
	if err := os.MkdirAll(dir, 0o755); err != nil {
		return err
	}
	data, err := json.MarshalIndent(pf, "", "  ")
	if err != nil {
		return err
	}
	tmp, err := os.CreateTemp(dir, "plugins.json.tmp*")
	if err != nil {
		return err
	}
	tmpName := tmp.Name()
	defer func() {
		// Rename 成功后是幂等 no-op；失败路径上它负责清理残片。
		_ = os.Remove(tmpName)
	}()
	if _, err := tmp.Write(data); err != nil {
		tmp.Close()
		return err
	}
	if err := tmp.Chmod(0o600); err != nil {
		// Windows 上 Chmod 语义有限，失败不致命（文件仍在用户私有目录下）。
		slog.Debug("plugin config: chmod failed", "error", err)
	}
	if err := tmp.Close(); err != nil {
		return err
	}
	return os.Rename(tmpName, path)
}

func (h *PluginHandler) writePlugins(userID string, plugins []MCPPlugin) error {
	// 保留 file 级既有字段（如 commands_enabled），避免"改插件把用户总开关写没"。
	pf, err := h.readPluginsFile(userID)
	if err != nil && !os.IsNotExist(err) {
		pf = pluginsFile{}
	}
	pf.MCPServers = plugins
	return h.savePluginsFile(userID, pf)
}

// ── Authorization（用户级）──

// GetAuthorization GET /v1/plugins/authorization —— 返回用户级总开关状态。
func (h *PluginHandler) GetAuthorization(w http.ResponseWriter, r *http.Request) {
	userID := h.resolveUser(r)
	if userID == "" {
		Unauthorized(w, ErrAuthRequired)
		return
	}
	pf, err := h.readPluginsFile(userID)
	if err != nil && !os.IsNotExist(err) {
		InternalError(w, "failed to read plugins config")
		return
	}
	OK(w, map[string]bool{"commands_enabled": pf.CommandsEnabled})
}

// SetAuthorization PUT /v1/plugins/authorization —— 设置用户级总开关
// （是否允许执行本用户的插件命令；默认 false）。
func (h *PluginHandler) SetAuthorization(w http.ResponseWriter, r *http.Request) {
	userID := h.resolveUser(r)
	if userID == "" {
		Unauthorized(w, ErrAuthRequired)
		return
	}
	var body struct {
		CommandsEnabled *bool `json:"commands_enabled"`
	}
	if err := DecodeJSON(w, r, &body); err != nil || body.CommandsEnabled == nil {
		BadRequest(w, "commands_enabled is required")
		return
	}

	h.mu.Lock()
	defer h.mu.Unlock()
	pf, err := h.readPluginsFile(userID)
	if err != nil && !os.IsNotExist(err) {
		InternalError(w, "failed to read plugins config")
		return
	}
	pf.CommandsEnabled = *body.CommandsEnabled
	if err := h.savePluginsFile(userID, pf); err != nil {
		InternalError(w, "failed to save plugins config")
		return
	}
	slog.Info("plugin authorization updated", "user", userID, "commands_enabled", *body.CommandsEnabled)
	OK(w, map[string]bool{"commands_enabled": pf.CommandsEnabled})
}

// Approve POST /v1/plugins/{name}/approve —— 对单个插件做**一次性授权**
// （缺省 approve，显式传 `{"approved": false}` 撤销）。改命令会由 Update 自动重置为未授权。
func (h *PluginHandler) Approve(w http.ResponseWriter, r *http.Request) {
	userID := h.resolveUser(r)
	if userID == "" {
		Unauthorized(w, ErrAuthRequired)
		return
	}
	name := r.PathValue("name")
	if name == "" {
		BadRequest(w, "plugin name is required")
		return
	}
	approved := true
	if r.ContentLength != 0 {
		var body struct {
			Approved *bool `json:"approved"`
		}
		if err := DecodeJSON(w, r, &body); err == nil && body.Approved != nil {
			approved = *body.Approved
		}
	}

	h.mu.Lock()
	defer h.mu.Unlock()
	pf, err := h.readPluginsFile(userID)
	if err != nil {
		NotFound(w, "plugin not found: "+name)
		return
	}
	found := false
	for i := range pf.MCPServers {
		if pf.MCPServers[i].Name != name {
			continue
		}
		if approved {
			// 授权前先确认命令形态合法（别授权一个根本执行不了的命令）。
			if err := validatePluginCommandShape(pf.MCPServers[i].Command); err != nil {
				BadRequest(w, err.Error())
				return
			}
		}
		pf.MCPServers[i].Approved = approved
		if approved {
			// H24：把"批准了什么"落成摘要 —— 之后任何影响执行面的改动都会清空它，
			// 于是"这份授权还成不成立"可以**核对**，而不是只信一个 bool。
			pf.MCPServers[i].ApprovalDigest = pluginApprovalDigest(pf.MCPServers[i])
		} else {
			pf.MCPServers[i].ApprovalDigest = ""
		}
		found = true
		break
	}
	if !found {
		NotFound(w, "plugin not found: "+name)
		return
	}
	if err := h.savePluginsFile(userID, pf); err != nil {
		InternalError(w, "failed to save plugins config")
		return
	}
	slog.Info("plugin authorization updated", "user", userID, "name", name, "approved", approved)
	OK(w, map[string]interface{}{"name": name, "approved": approved})
}

var validPluginName = func() func(string) bool {
	re := regexp.MustCompile(`^[a-zA-Z0-9_.-]{1,64}$`)
	return re.MatchString
}()
