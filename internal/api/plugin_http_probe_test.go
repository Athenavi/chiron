package api

import (
	"context"
	"net"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"
)

// mcp.example.test 在测试里不会真的解析：SSRF 判定把「解析失败」当作非私网
// （与 Python 侧 `except socket.gaierror: pass` 一致），随后由我们注入的
// DialContext 把连接导向 httptest —— 这样既走到真实 HTTP 分支，又不碰网络。
const probeTestHost = "mcp.example.test"

// withProbeDial 把 mcpProbeClient 的拨号固定到 addr，返回恢复函数。
func withProbeDial(t *testing.T, addr string) {
	t.Helper()
	old := mcpProbeClient
	mcpProbeClient = &http.Client{
		CheckRedirect: old.CheckRedirect,
		Transport: &http.Transport{
			DialContext: func(ctx context.Context, network, _ string) (net.Conn, error) {
				return (&net.Dialer{}).DialContext(ctx, network, addr)
			},
		},
	}
	t.Cleanup(func() { mcpProbeClient = old })
}

func TestPluginURLHostRestrictedMatchesEngineRule(t *testing.T) {
	cases := []struct {
		host string
		want bool
	}{
		{"localhost", true},
		{"app.localhost", true},
		{"127.0.0.1", true},
		{"::1", true},
		{"10.1.2.3", true},
		{"192.168.1.10", true},
		{"169.254.1.1", true},
		{"0.0.0.0", true},
		{"8.8.8.8", false},
		{"", false},
	}
	for _, tc := range cases {
		if got := pluginURLHostRestricted(tc.host); got != tc.want {
			t.Fatalf("host %q: want restricted=%v, got %v", tc.host, tc.want, got)
		}
	}
}

func TestProbeMCPHTTPServerRejectsPrivateHost(t *testing.T) {
	for _, raw := range []string{
		"http://localhost:3000/mcp",
		"http://127.0.0.1:3000/mcp",
		"http://10.0.0.5/mcp",
	} {
		ok, msg := probeMCPHTTPServer(context.Background(), MCPPlugin{
			Name: "p", Transport: TransportHTTPSSE, URL: raw,
		})
		if ok {
			t.Fatalf("%s: 私网地址必须判为不可用", raw)
		}
		if !strings.Contains(msg, "SSRF") {
			t.Fatalf("%s: 拒绝理由应说明 SSRF 防护，得到 %q", raw, msg)
		}
	}
}

func TestProbeMCPHTTPServerRejectsBadURL(t *testing.T) {
	ok, msg := probeMCPHTTPServer(context.Background(), MCPPlugin{
		Name: "p", Transport: TransportHTTPSSE, URL: "not-a-url",
	})
	if ok || !strings.Contains(msg, "无效") {
		t.Fatalf("非法 URL 应判为不可用，得到 ok=%v msg=%q", ok, msg)
	}
}

func TestProbeMCPHTTPServerSuccess(t *testing.T) {
	var gotPath, gotAccept string
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		gotPath = r.URL.Path
		gotAccept = r.Header.Get("Accept")
		w.Header().Set("Content-Type", "application/json")
		_, _ = w.Write([]byte(`{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":"2025-06-18"}}`))
	}))
	defer srv.Close()
	withProbeDial(t, strings.TrimPrefix(srv.URL, "http://"))

	ok, msg := probeMCPHTTPServer(context.Background(), MCPPlugin{
		Name: "p", Transport: TransportHTTPSSE, URL: "http://" + probeTestHost + "/mcp",
	})
	if !ok {
		t.Fatalf("应探测成功，得到 %q", msg)
	}
	// 与引擎侧同源：base + /messages。
	if gotPath != "/mcp/messages" {
		t.Fatalf("探测路径应为 /mcp/messages，得到 %q", gotPath)
	}
	if !strings.Contains(gotAccept, "text/event-stream") {
		t.Fatalf("应声明可接受 SSE，得到 %q", gotAccept)
	}
}

func TestProbeMCPHTTPServerUnauthorizedIsActionable(t *testing.T) {
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) {
		http.Error(w, "unauthorized", http.StatusUnauthorized)
	}))
	defer srv.Close()
	withProbeDial(t, strings.TrimPrefix(srv.URL, "http://"))

	ok, msg := probeMCPHTTPServer(context.Background(), MCPPlugin{
		Name: "p", Transport: TransportHTTPSSE, URL: "http://" + probeTestHost + "/mcp",
	})
	if ok {
		t.Fatal("401 不应判为连通")
	}
	if !strings.Contains(msg, "需要授权") {
		t.Fatalf("401 应提示需要授权（前端据此引导 OAuth），得到 %q", msg)
	}
}

func TestProbeMCPHTTPServerRejectsNonMCPBody(t *testing.T) {
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) {
		w.Header().Set("Content-Type", "text/html")
		_, _ = w.Write([]byte("<html>hello</html>"))
	}))
	defer srv.Close()
	withProbeDial(t, strings.TrimPrefix(srv.URL, "http://"))

	ok, msg := probeMCPHTTPServer(context.Background(), MCPPlugin{
		Name: "p", Transport: TransportHTTPSSE, URL: "http://" + probeTestHost + "/mcp",
	})
	if ok {
		t.Fatal("非 JSON-RPC 响应不应判为连通")
	}
	if !strings.Contains(msg, "JSON-RPC") {
		t.Fatalf("拒绝理由应说明不是 MCP JSON-RPC，得到 %q", msg)
	}
}

// 执行闸对两种传输的分流：stdio 要命令、http_sse 只看 url —— 两边都不应把
// 对方的必填项当成拦截理由。
func TestCheckPluginExecutionAllowedSplitsByTransport(t *testing.T) {
	cfg := testPluginConfig(t)
	t.Setenv("PLUGIN_COMMAND_ALLOWLIST", "")

	httpPlugin := MCPPlugin{
		Name: "remote", Transport: TransportHTTPSSE,
		URL: "https://mcp.example.test/mcp", Status: "active", Approved: true,
	}
	if err := checkPluginExecutionAllowed(httpPlugin, true, cfg); err != nil {
		t.Fatalf("已授权的 HTTP 插件不应被执行闸拦下（它没有 command）：%v", err)
	}

	badHTTP := httpPlugin
	badHTTP.URL = "ftp://mcp.example.test/mcp"
	if err := checkPluginExecutionAllowed(badHTTP, true, cfg); err == nil {
		t.Fatal("HTTP 插件的 url 形态仍须校验")
	}

	stdio := MCPPlugin{Name: "local", Command: "node", Status: "active", Approved: true}
	if err := checkPluginExecutionAllowed(stdio, true, cfg); err != nil {
		t.Fatalf("stdio 插件应通过：%v", err)
	}
}
