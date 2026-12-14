package api

import (
	"strings"
	"testing"
)

// ── 传输方式：stdio / http_sse 的形态约束与授权绑定 ─────────────────────────
//
// 背景：在此之前的插件模型只有 `command`，`plugins.json` 里没有任何 HTTP 端点
// 的概念 —— 产品根本无法连接一个 HTTP MCP server。新增 `transport` / `url` 时，
// 有三条容易做错的语义，这里逐条钉住：
//
//  1. 空 transport 必须等价于 stdio（老配置不能失效）；
//  2. 两种传输的必填/互斥字段不同（stdio 要 command、http_sse 要 url）；
//  3. url 改变执行面，必须让旧的一次性授权失效。

func TestPluginTransportDefaultsToStdio(t *testing.T) {
	for _, raw := range []string{"", "  ", TransportStdio} {
		p := MCPPlugin{Name: "demo", Command: "node", Transport: raw}
		got, err := pluginTransport(p)
		if err != nil {
			t.Fatalf("transport=%q 不应报错：%v", raw, err)
		}
		if got != TransportStdio {
			t.Fatalf("transport=%q 应归一化为 stdio，得到 %q", raw, got)
		}
	}
}

func TestPluginTransportRejectsUnknownValue(t *testing.T) {
	_, err := pluginTransport(MCPPlugin{Name: "demo", Transport: "websocket"})
	if err == nil {
		t.Fatal("未知传输方式必须被拒绝，不能被静默当成 stdio")
	}
}

func TestValidatePluginTransportShape(t *testing.T) {
	cases := []struct {
		name    string
		plugin  MCPPlugin
		wantErr string // 空串 = 应通过
	}{
		{
			name:   "stdio 要 command",
			plugin: MCPPlugin{Name: "a", Command: "node"},
		},
		{
			name:    "stdio 没有 command",
			plugin:  MCPPlugin{Name: "a"},
			wantErr: "command is required",
		},
		{
			name:    "stdio 不能带 url",
			plugin:  MCPPlugin{Name: "a", Command: "node", URL: "https://x/mcp"},
			wantErr: "only valid for http_sse",
		},
		{
			name:    "stdio 命令不能是相对穿越",
			plugin:  MCPPlugin{Name: "a", Command: "../../tmp/node"},
			wantErr: "absolute path",
		},
		{
			name:   "http_sse 要 url",
			plugin: MCPPlugin{Name: "a", Transport: TransportHTTPSSE, URL: "https://mcp.example/mcp"},
		},
		{
			name:    "http_sse 没有 url",
			plugin:  MCPPlugin{Name: "a", Transport: TransportHTTPSSE},
			wantErr: "url is required",
		},
		{
			name:    "http_sse 不能同时带 command",
			plugin:  MCPPlugin{Name: "a", Transport: TransportHTTPSSE, URL: "https://mcp.example/mcp", Command: "node"},
			wantErr: "command must be empty",
		},
		{
			name:    "http_sse url 必须是 http(s)",
			plugin:  MCPPlugin{Name: "a", Transport: TransportHTTPSSE, URL: "file:///etc/passwd"},
			wantErr: "scheme must be http or https",
		},
		{
			name:    "http_sse url 缺少 host",
			plugin:  MCPPlugin{Name: "a", Transport: TransportHTTPSSE, URL: "https:///mcp"},
			wantErr: "must include a host",
		},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			err := validatePluginTransportShape(tc.plugin)
			if tc.wantErr == "" {
				if err != nil {
					t.Fatalf("应通过，得到错误：%v", err)
				}
				return
			}
			if err == nil {
				t.Fatalf("应被拒绝（%s），却通过了", tc.wantErr)
			}
			if !strings.Contains(err.Error(), tc.wantErr) {
				t.Fatalf("拒绝理由应含 %q，得到：%v", tc.wantErr, err)
			}
		})
	}
}

// http 传输的 url 是执行面的一部分：换端点 = 换执行对象，必须重新授权。
func TestPluginApprovalCoversTransportAndURL(t *testing.T) {
	httpPlugin := MCPPlugin{
		Name: "remote", Transport: TransportHTTPSSE,
		URL: "https://a.example/mcp", Status: "active",
	}
	httpPlugin.Approved = true
	httpPlugin.ApprovalDigest = pluginApprovalDigest(httpPlugin)
	if !pluginApprovedFor(httpPlugin) {
		t.Fatal("同一份 http 配置的授权应通过")
	}

	t.Run("换 url", func(t *testing.T) {
		p := httpPlugin
		p.URL = "https://b.example/mcp"
		if pluginApprovedFor(p) {
			t.Fatal("换 url 后旧授权必须失效")
		}
	})
	t.Run("改回 stdio", func(t *testing.T) {
		p := httpPlugin
		p.Transport, p.URL, p.Command = "", "", "node"
		if pluginApprovedFor(p) {
			t.Fatal("传输方式变化后旧授权必须失效")
		}
	})
}

// 老数据里"没写 transport"与"显式写 stdio"是同一份配置，摘要必须一致 ——
// 否则升级后所有既有插件都要用户重新点一次同意。
func TestPluginApprovalDigestTreatsEmptyTransportAsStdio(t *testing.T) {
	a := pluginFixture(nil)
	b := pluginFixture(func(p *MCPPlugin) { p.Transport = TransportStdio })
	if pluginApprovalDigest(a) != pluginApprovalDigest(b) {
		t.Fatal("空 transport 与显式 stdio 必须是同一份授权输入")
	}
}

// ── URL 脱敏：列表接口不能回显端点里的凭据 ─────────────────────────────────

func TestMaskPluginURLRedactsCredentials(t *testing.T) {
	cases := []struct {
		in       string
		mustNot  []string
		mustHave []string
	}{
		{
			in:       "https://user:s3cr3t@mcp.example/mcp",
			mustNot:  []string{"s3cr3t"},
			mustHave: []string{"user", "redacted"},
		},
		{
			in:       "https://mcp.example/mcp?api_key=abcdef123456",
			mustNot:  []string{"abcdef123456"},
			mustHave: []string{"api_key", "redacted"},
		},
		{
			in:       "https://mcp.example/mcp?page=2",
			mustHave: []string{"page=2"},
		},
		{in: "", mustHave: []string{""}},
	}
	for _, tc := range cases {
		got := maskPluginURL(tc.in)
		for _, bad := range tc.mustNot {
			if strings.Contains(got, bad) {
				t.Fatalf("%q 脱敏后仍含 %q：%q", tc.in, bad, got)
			}
		}
		for _, want := range tc.mustHave {
			if !strings.Contains(got, want) {
				t.Fatalf("%q 脱敏后应含 %q，得到 %q", tc.in, want, got)
			}
		}
	}
}

func TestMaskSensitiveEnvAlsoRedactsURL(t *testing.T) {
	plugins := []MCPPlugin{{
		Name: "remote", Transport: TransportHTTPSSE,
		URL: "https://user:tok3nvalue@mcp.example/mcp",
	}}
	maskSensitiveEnv(plugins)
	if strings.Contains(plugins[0].URL, "tok3nvalue") {
		t.Fatalf("maskSensitiveEnv 必须一并脱敏 URL：%q", plugins[0].URL)
	}
	// 脱敏只作用于返回副本，不应影响存储里的原值 —— 这里检查函数语义：
	// 传入切片会被原地修改，所以调用方（List）必须在副本上调用。
}
