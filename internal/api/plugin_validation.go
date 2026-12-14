package api

// 本文件由 plugin_handler.go 按职责外移而来（插件命令与参数校验，全为纯函数）。
// 代码逐字未改：只搬位置，不改逻辑。

import (
	"fmt"
	"net/url"
	"os"
	"strings"

	"github.com/JulyZ0/chiron-desktop/config"
)

// allowedPluginCommands 返回 PLUGIN_COMMAND_ALLOWLIST 环境变量配置的命令白名单
// （以逗号分隔的可执行文件 basename）。空列表 = 默认禁用自定义插件命令
// （安全默认：防止任意登录用户配置任意命令并在网关/引擎主机执行）。
func allowedPluginCommands() map[string]bool {
	raw := strings.TrimSpace(os.Getenv("PLUGIN_COMMAND_ALLOWLIST"))
	if raw == "" {
		return nil
	}
	allowed := make(map[string]bool)
	for _, part := range strings.Split(raw, ",") {
		part = strings.TrimSpace(part)
		if part != "" {
			allowed[part] = true
		}
	}
	return allowed
}

// pluginCommandPathAllowed 只接受**裸 basename**（走 PATH）或**绝对路径**：
// 拒绝相对路径、`..` 段与 UNC。
//
// 为什么不能只比 basename：白名单管的是"哪个**名字**能跑"，而"**从哪跑**"同样要紧 ——
// `../../tmp/npx` 与 `\\evil-host\share\npx` 会让宿主机执行**攻击者放置或远程共享**上的
// 同名二进制，名字却仍然白名单命中。
// ⚠ 与 Python 侧 `python-engine/app/tools/ssrf.py` 的 `_command_path_ok` 是**同一条规则**：
// 改动其一必须同时改另一个（MCP 客户端与 skill 安装走 Python 侧，网关走这里）。
func pluginCommandPathAllowed(command string) bool {
	if strings.TrimSpace(command) == "" {
		return false
	}
	// UNC（\\host\share\…）与协议相对形式（//host/share/…）
	if strings.HasPrefix(command, `\\`) || strings.HasPrefix(command, "//") {
		return false
	}
	parts := strings.FieldsFunc(command, func(r rune) bool { return r == '/' || r == '\\' })
	if len(parts) <= 1 {
		return true // 裸 basename
	}
	for _, p := range parts {
		if p == ".." {
			return false
		}
	}
	if strings.HasPrefix(command, "/") {
		return true // POSIX 绝对路径
	}
	// Windows 绝对路径：X:\… 或 X:/…
	return len(command) >= 3 && command[1] == ':' &&
		(command[2] == '\\' || command[2] == '/') && isASCIILetter(command[0])
}
func isASCIILetter(b byte) bool {
	return (b >= 'a' && b <= 'z') || (b >= 'A' && b <= 'Z')
}

// validatePluginCommandShape 校验命令**形态**（与授权无关，始终生效）：
// 只接受裸 basename（走 PATH）或绝对路径，拒绝相对路径、`..` 段与 UNC。
func validatePluginCommandShape(command string) error {
	if strings.TrimSpace(command) == "" {
		return fmt.Errorf("command is required")
	}
	if !pluginCommandPathAllowed(command) {
		return fmt.Errorf("plugin command %q must be a bare basename or an absolute path "+
			"(relative paths, '..' and UNC are rejected)", command)
	}
	return nil
}

// pluginAllowlistError 表示"命令合法，但不在放行名单里"。
//
// 单独成类型而不是普通 fmt.Errorf：调用方（/test）要据此返回**结构化**信息，
// 让前端能就地弹「加入白名单」，而不是把用户丢到一句无从下手的英文错误里。
type pluginAllowlistError struct {
	// Command 是命令的 basename（弹窗里要加白的就是它）。
	Command string
	// FromEnv 为 true 表示该条来自部署环境变量，后台改了也不生效（需改 env 并重启）。
	FromEnv bool
}

func (e *pluginAllowlistError) Error() string {
	if e.FromEnv {
		return fmt.Sprintf("plugin command %q is not allowed: it is restricted by the operator "+
			"allowlist in this deployment (PLUGIN_COMMAND_ALLOWLIST), ask an administrator to add it",
			e.Command)
	}
	return fmt.Sprintf("plugin command %q is not allowed: add it to the plugin command allowlist "+
		"in admin settings, then retry", e.Command)
}

// checkOperatorAllowlist 运维级命令白名单（**可选上界**，env ∪ 后台文件）。
//
// 两侧都没配 ⇒ 不下发限制（授权交给**用户级**总开关 + 每插件确认）；
// 任一非空 ⇒ 命令 basename 必须命中。后台文件改动即时生效，无需重启。
func checkOperatorAllowlist(command string, cfg *config.Config) error {
	allowed := effectivePluginCommands(cfg)
	if allowed == nil {
		return nil
	}
	// ⚠ **不能用 `filepath.Base`**：它是**平台相关**的 —— Linux 上 `\` 不是路径分隔符，
	// 于是 `C:\tools\npx` 的 basename 会变成整个字符串，在 CI（Linux）上被判"不在白名单"，
	// 而本机（Windows）却是绿的。命令字符串来自**运维配置**，不保证与运行平台同源，
	// 所以这里自己按**两种分隔符**取 basename。
	base := command
	if i := strings.LastIndexAny(command, `/\`); i >= 0 {
		base = command[i+1:]
	}
	if !allowed[base] {
		return &pluginAllowlistError{Command: base}
	}
	return nil
}

// checkPluginExecutionAllowed 是**执行**插件前的完整闸门（deny-by-default）：
//
//  1. 传输相关的形态合法 —— stdio：命令形态（validatePluginCommandShape）；
//     http_sse：url 形态（validatePluginURL）；
//  2. 放行名单命中（checkOperatorAllowlist，env ∪ 后台白名单，两侧都没配即不限制）——
//     **只对 stdio 有意义**：HTTP 传输没有要拉起的本地进程；
//  3. 用户级总开关 commands_enabled 已开启；
//  4. 该插件已被用户**一次性授权**（approved）。
//
// 创建/更新插件**不**走这里 —— 允许保存配置（未授权状态），只有真正执行才需全部通过。
func checkPluginExecutionAllowed(plugin MCPPlugin, commandsEnabled bool, cfg *config.Config) error {
	if transportOf(plugin) == TransportHTTPSSE {
		if err := validatePluginURL(plugin.URL); err != nil {
			return err
		}
	} else {
		if err := validatePluginCommandShape(plugin.Command); err != nil {
			return err
		}
		if err := checkOperatorAllowlist(plugin.Command, cfg); err != nil {
			return err
		}
	}
	if !commandsEnabled {
		return fmt.Errorf("plugin command execution is disabled for this user: " +
			"turn on \"allow plugin commands\" on the plugins page first")
	}
	if !plugin.Approved {
		return fmt.Errorf("plugin %q is not authorized yet: "+
			"click \"authorize\" on its card before testing", plugin.Name)
	}
	return nil
}

// checkPluginArgsAllowed 对插件参数做与命令同口径的防御性校验。
//
// 真正的边界是 PLUGIN_COMMAND_ALLOWLIST（**默认禁用**执行，见 checkPluginCommandAllowed），
// 且 exec.CommandContext 不走 shell ⇒ 不存在命令注入。这里只挡两类"参数本身即越权"的
// 形态：NUL/换行（可截断下游解析器）与路径穿越（可让白名单命令读写任意路径）。
func checkPluginArgsAllowed(args []string) error {
	for i, a := range args {
		if strings.ContainsAny(a, "\x00\r\n") {
			return fmt.Errorf("plugin arg #%d contains control characters", i)
		}
		if a == ".." || strings.HasPrefix(a, "../") || strings.HasSuffix(a, "/..") ||
			strings.Contains(a, "/../") {
			return fmt.Errorf("plugin arg #%d contains path traversal", i)
		}
	}
	return nil
}

// ── 传输方式（stdio / http_sse）──

// TransportStdio / TransportHTTPSSE 是 MCPPlugin.Transport 的合法取值。
//
// 空串按 stdio 对待（见 `pluginTransport`）：`plugins.json` 是网关与引擎共同读写的
// 既有文件，历史条目都没有这个字段，不能因为新增字段就让老配置失效。
const (
	TransportStdio   = "stdio"
	TransportHTTPSSE = "http_sse"
)

// pluginTransport 把存储/请求里的传输方式归一化成两个取值。
//
// 返回的 error 只表示"给了个不认识的值"，调用方必须拒绝——把未知传输当成 stdio
// 会让一个本该走 HTTP 的 server 被当成命令去执行（空 command 时表现为诡异的
// 启动失败），不如在写入时就说清楚。
func pluginTransport(p MCPPlugin) (string, error) {
	switch strings.TrimSpace(p.Transport) {
	case "", TransportStdio:
		return TransportStdio, nil
	case TransportHTTPSSE:
		return TransportHTTPSSE, nil
	default:
		return "", fmt.Errorf("unsupported plugin transport %q (want %q or %q)",
			p.Transport, TransportStdio, TransportHTTPSSE)
	}
}

// transportOf 是不带错误版的 pluginTransport（老数据里不该出现非法值；
// 出现时按 stdio 处理，读取路径不该因此整片失败）。
func transportOf(p MCPPlugin) string {
	t, err := pluginTransport(p)
	if err != nil {
		return TransportStdio
	}
	return t
}

// validatePluginTransportShape 校验传输方式与 url/command 的组合是否自洽。
//
// 两种传输的必填/互斥字段不同：
//   - stdio    ⇒ command 必填（形态校验另有 validatePluginCommandShape），url 必须为空；
//   - http_sse ⇒ url 必填且必须是 http/https，command 必须为空（否则用户以为两端都在跑）。
func validatePluginTransportShape(p MCPPlugin) error {
	transport, err := pluginTransport(p)
	if err != nil {
		return err
	}
	if transport == TransportHTTPSSE {
		if strings.TrimSpace(p.URL) == "" {
			return fmt.Errorf("url is required for %s transport", TransportHTTPSSE)
		}
		if err := validatePluginURL(p.URL); err != nil {
			return err
		}
		if strings.TrimSpace(p.Command) != "" {
			return fmt.Errorf("command must be empty for %s transport", TransportHTTPSSE)
		}
		return nil
	}
	if strings.TrimSpace(p.URL) != "" {
		return fmt.Errorf("url is only valid for %s transport", TransportHTTPSSE)
	}
	return validatePluginCommandShape(p.Command)
}

// validatePluginURL 校验 MCP HTTP 端点：只接受 http/https，且必须带主机名。
//
// ⚠ 与 Python 侧 `app/mcp/client.py` 的 `_is_private_ip`（SSRF 防护）不是同一条
// 规则：这里是**形态**校验（拒绝 file://、相对路径、空 host），私网地址在引擎侧
// 连接时再拦——因为网关进程解析出的私网判断与引擎进程不一定相同，只有真正建连
// 的那一侧才能可靠地拒。
func validatePluginURL(raw string) error {
	u, err := url.Parse(strings.TrimSpace(raw))
	if err != nil {
		return fmt.Errorf("invalid url: %v", err)
	}
	if u.Scheme != "http" && u.Scheme != "https" {
		return fmt.Errorf("url scheme must be http or https, got %q", u.Scheme)
	}
	if strings.TrimSpace(u.Host) == "" {
		return fmt.Errorf("url must include a host")
	}
	return nil
}

// pluginSensitiveKeyMarkers 是"看起来像凭据"的字段名片段（env 键名与 URL query 键名共用）。
var pluginSensitiveKeyMarkers = []string{"key", "secret", "token", "password", "api_key", "apikey"}

// maskSensitiveEnv 对 MCPPlugin.Env 中疑似敏感字段做脱敏处理，
// 并对 URL 里的 userinfo / 敏感 query 做同等处理。
//
// 为什么要连 URL 一起脱敏：MCP 的 HTTP 端点常把 token 直接放在
// `https://user:token@host/mcp` 或 `?api_key=…` 上。列表接口返回原文等于把凭据
// 回显给前端与日志，与 env 里漏一个 token 是同一类问题。
func maskSensitiveEnv(plugins []MCPPlugin) {
	for i := range plugins {
		for k, v := range plugins[i].Env {
			if len(v) <= 4 {
				continue
			}
			for _, sk := range pluginSensitiveKeyMarkers {
				if strings.Contains(strings.ToLower(k), sk) {
					plugins[i].Env[k] = v[:2] + "***" + v[len(v)-2:]
					break
				}
			}
		}
		plugins[i].URL = maskPluginURL(plugins[i].URL)
		if o := plugins[i].OAuth; o != nil && o.ClientSecret != "" {
			// client_secret 与 env 里的 token 同一性质：列表回显即泄漏。
			o.ClientSecret = "redacted"
		}
	}
}

// maskPluginURL 抹掉 URL 中的 userinfo 密码与敏感 query 值；解析失败时整体打码。
func maskPluginURL(raw string) string {
	if strings.TrimSpace(raw) == "" {
		return raw
	}
	u, err := url.Parse(raw)
	if err != nil {
		return "[redacted]"
	}
	if u.User != nil {
		if _, hasPassword := u.User.Password(); hasPassword {
			// 占位符只用字母：`url.UserPassword` 会做百分号编码，`***` 会变成
			// `%2A%2A%2A`，用户读起来像坏掉的 URL。
			u.User = url.UserPassword(u.User.Username(), "redacted")
		}
	}
	if q := u.Query(); len(q) > 0 {
		changed := false
		for k, vals := range q {
			lk := strings.ToLower(k)
			for _, sk := range pluginSensitiveKeyMarkers {
				if strings.Contains(lk, sk) {
					for j := range vals {
						// 同 userinfo：`q.Encode()` 会百分号编码 `***`，只读面板里
						// 显示成 `%2A%2A%2A` 反而让人以为 URL 坏了。
						vals[j] = "redacted"
					}
					changed = true
					break
				}
			}
		}
		if changed {
			u.RawQuery = q.Encode()
		}
	}
	return u.String()
}
