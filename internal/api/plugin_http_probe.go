package api

// MCP HTTP（SSE）传输的连接探测。
//
// 为什么单独成文件：`PluginHandler.Test` 原本只会「拉起本地进程 + 写一行
// initialize」。HTTP 传输没有进程可拉，探测方式完全不同（发 POST、看响应、
// 处理 401/SSE），混进那个函数会让原本清晰的 stdio 分支难以阅读。
//
// 与引擎侧的**同源性**是这里最重要的一条：
//   - 同样的端点规则：`strings.TrimSuffix(url, "/") + "/messages"`（见
//     `python-engine/app/mcp/client.py` 的 `HTTPSSEConnection._post`）；
//   - 同样的 SSRF 口径：解析出的地址是环回/私网/链路本地就拒绝
//     （`_is_private_ip`）。不一致会造成最糟的一种体验：网关说「连通」，
//     引擎却拒绝连接。
//
// 探测结论只用于给用户看，**不**作为执行授权 —— 授权仍由
// `pluginApprovedFor` + 用户级总开关决定。

import (
	"context"
	"fmt"
	"io"
	"net"
	"net/http"
	"net/url"
	"strings"
	"time"
)

// mcpProbeMaxBody 限制读取量：MCP 的 initialize 响应很小，读 64KB 足够判断
// 是不是 JSON-RPC，也避免对端返回超大 SSE 流把网关拖住。
const mcpProbeMaxBody = 64 << 10

// mcpProbeClient 不跟随重定向。
//
// 与 `helpers.go` 的 httpClient 同一理由：初始 URL 过了私网校验，但攻击者
// 服务器可以用 302 把请求引到 169.254.169.254 / 127.0.0.1，校验就失效了。
var mcpProbeClient = &http.Client{
	Timeout: 8 * time.Second,
	CheckRedirect: func(*http.Request, []*http.Request) error {
		return http.ErrUseLastResponse
	},
}

// pluginURLHostRestricted 判断主机是否指向环回/私网/链路本地地址。
//
// 与 Python 侧 `_is_private_ip` 保持同一判定集合。DNS 解析失败时返回 false
// （交给实际请求去失败）—— 与 Python 侧 `except (socket.gaierror, OSError): pass`
// 的行为一致。
func pluginURLHostRestricted(host string) bool {
	if host == "" {
		return false
	}
	lower := strings.ToLower(host)
	if lower == "localhost" || strings.HasSuffix(lower, ".localhost") {
		return true
	}
	if ip := net.ParseIP(host); ip != nil {
		return isRestrictedIP(ip)
	}
	ips, err := net.LookupIP(host)
	if err != nil {
		return false
	}
	for _, ip := range ips {
		if isRestrictedIP(ip) {
			return true
		}
	}
	return false
}

func isRestrictedIP(ip net.IP) bool {
	return ip.IsLoopback() || ip.IsPrivate() || ip.IsLinkLocalUnicast() ||
		ip.IsLinkLocalMulticast() || ip.IsUnspecified()
}

// probeMCPHTTPServer 对 HTTP（SSE）MCP 端点做一次 initialize 探测。
//
// 返回 ok 与面向用户的说明。常见结果：
//   - 2xx 且响应像 JSON-RPC ⇒ ok；
//   - 401/403 ⇒ 端点可达但需要授权（OAuth / token），这不是「配置错」；
//   - 私网地址 ⇒ 明确告知引擎侧会拒绝，而不是让用户以为"再试一次就好"。
func probeMCPHTTPServer(ctx context.Context, plugin MCPPlugin) (bool, string) {
	raw := strings.TrimSpace(plugin.URL)
	u, err := url.Parse(raw)
	if err != nil || u.Hostname() == "" {
		return false, "无效的 MCP 端点 URL"
	}
	if pluginURLHostRestricted(u.Hostname()) {
		return false, fmt.Sprintf(
			"SSRF 防护：%s 解析到环回/私网地址，引擎侧会拒绝连接该 server",
			u.Hostname(),
		)
	}
	// 与引擎侧一致：base url + /messages。
	endpoint := strings.TrimSuffix(raw, "/") + "/messages"
	payload := `{"jsonrpc":"2.0","id":1,"method":"initialize","params":` +
		`{"protocolVersion":"2025-06-18","capabilities":{},` +
		`"clientInfo":{"name":"chiron","version":"1.0"}}}`
	req, err := http.NewRequestWithContext(ctx, http.MethodPost, endpoint,
		strings.NewReader(payload))
	if err != nil {
		return false, "构造探测请求失败：" + err.Error()
	}
	req.Header.Set("Content-Type", "application/json")
	// SSE 传输要求客户端声明可接受的事件流；不声明时部分 server 直接 406。
	req.Header.Set("Accept", "application/json, text/event-stream")

	resp, err := mcpProbeClient.Do(req)
	if err != nil {
		return false, "连接失败：" + err.Error()
	}
	defer resp.Body.Close()

	if resp.StatusCode == http.StatusUnauthorized || resp.StatusCode == http.StatusForbidden {
		return false, fmt.Sprintf(
			"端点可达，但需要授权（HTTP %d）。请先完成该 server 的 OAuth 授权或补全 token",
			resp.StatusCode,
		)
	}
	body, _ := io.ReadAll(io.LimitReader(resp.Body, mcpProbeMaxBody))
	if resp.StatusCode < 200 || resp.StatusCode >= 300 {
		return false, fmt.Sprintf("端点返回 HTTP %d：%s", resp.StatusCode,
			strings.TrimSpace(string(body)))
	}
	// SSE 响应是 `event: message\ndata: {...}`；JSON 响应则是裸对象。两者都含
	// "jsonrpc"，用它作为「这是 MCP 而不是普通网页」的最小判据。
	if !strings.Contains(string(body), "jsonrpc") {
		return false, "响应不是 MCP JSON-RPC（未找到 initialize 应答）"
	}
	return true, "MCP 握手成功（HTTP SSE）"
}
