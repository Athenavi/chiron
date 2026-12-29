"""会话级网络/凭证策略的判定契约。"""

from __future__ import annotations

import pytest

from app.isolation_policy import (
    CredentialPolicy,
    GitNetworkPolicy,
    NetworkPolicy,
    browser_url_denial,
    credential_tool_denial,
    credential_write_denial,
    fail_closed_browser_url_denial,
    fail_closed_credential_denial,
    fail_closed_network_denial,
    git_network_denial,
    is_secret_path,
    network_tool_denial,
    policy_from_context,
    request_url_denial,
    set_policy_context,
)


@pytest.fixture(autouse=True)
def _reset_tool_context():
    """contextvars 是跨用例共享的合并语义；不清会让别的测试看到上一个用例的根。"""
    yield
    from app.tools.context import set_tool_context

    set_tool_context(project_root="", shadow_root="", isolation={})


def test_default_policy_matches_historical_behaviour() -> None:
    set_policy_context(None)
    policy = policy_from_context()
    assert policy.network is NetworkPolicy.DEFAULT
    assert policy.credentials is CredentialPolicy.STANDARD
    assert network_tool_denial("web_fetch") is None
    assert credential_write_denial(".env") is None


def test_offline_blocks_network_tools_but_not_file_tools() -> None:
    set_policy_context({"network": "offline", "credentials": "standard"})
    assert network_tool_denial("web_fetch") is not None
    assert network_tool_denial("use_capability") is not None
    assert network_tool_denial("some_mcp_tool", source="mcp") is not None
    assert network_tool_denial("read_file") is None
    assert network_tool_denial("shell_exec") is None


def test_offline_allows_browser_tools_but_gates_urls(monkeypatch) -> None:
    """禁网 ≠ 禁用浏览器：工具放行，边界落在地址上。

    整块禁掉会顺手把"在内网查一下本地文档站"这类正当用途也砍掉，而用户要的是
    "别把数据送出去"。所以工具闸门放行，由 `browser_url_denial` 逐条判地址。

    域名解析必须打桩：判定会真的调 getaddrinfo，而开发机的 hosts 可能把公网域名
    指向回环（典型来源是代理软件写入的 `127.0.0.1 api.github.com`）。那样"公网
    应被拦"的断言就变成在考验跑测试的机器，而不是被测逻辑。
    """
    import socket as _socket

    def _fake_getaddrinfo(host, *args, **kwargs):
        table = {
            "example.com": ["104.20.23.154"],
            "api.github.com": ["140.82.121.6"],
            "internal.corp": ["10.1.2.3"],
            # DNS 同时返回一公一私：必须整条拦下，否则就是绕过口子。
            "split.example.com": ["10.0.0.5", "8.8.8.8"],
            "unresolvable.example": None,
        }
        ips = table.get(host, [])
        if ips is None:
            raise _socket.gaierror("name resolution failed")
        return [(_socket.AF_INET, _socket.SOCK_STREAM, 6, "", (ip, 0)) for ip in ips]

    # 直接替换 socket 模块上的函数：isolation_policy 里就是 `socket.getaddrinfo`，
    # 换成字符串路径不行 —— `app.isolation_policy` 是模块而非包，pytest 无法解析。
    monkeypatch.setattr(_socket, "getaddrinfo", _fake_getaddrinfo)

    set_policy_context({"network": "offline", "credentials": "standard"})

    # 工具本身可用
    for name in ("browser_navigate", "browser_read", "browser_tab_create", "browser_click"):
        assert network_tool_denial(name) is None, name

    # 本机 / 内网可去
    for url in (
        "http://localhost:8080/docs",
        "http://127.0.0.1:8000/",
        "http://10.1.2.3/",
        "http://192.168.0.10/",
        "http://172.20.0.5/",
        # 172.16/12 的上下边界都算私有：172.16.0.0 – 172.31.255.255
        "http://172.16.0.1/",
        "http://172.31.255.255/",
        "http://[::1]:9000/",
    ):
        assert browser_url_denial(url) is None, url

    # 内网域名：解析到私有地址，放行
    assert browser_url_denial("http://internal.corp/wiki") is None

    # 外网一律拦下
    for url in (
        "https://example.com/",
        "https://api.github.com/x",
        "http://8.8.8.8/",
        # 172.32.x 已越过 172.16/12 上界（172.31.255.255），属于公网
        "http://172.32.0.1/",
        "http://172.15.255.255/",
    ):
        assert browser_url_denial(url) is not None, url

    # 解析出一公一私时必须拦（防止 DNS 返回混合结果绕过）
    assert browser_url_denial("http://split.example.com/") is not None

    # 解析失败按"不可判定"处理，安全侧拒绝
    assert browser_url_denial("http://unresolvable.example/") is not None

    # 非 http(s) 也拦：与工具层 _validate_url 同一口径
    assert browser_url_denial("file:///C:/Windows/win.ini") is not None


def test_default_policy_does_not_gate_browser_urls() -> None:
    """策略没开时不能误伤：这是逐条判地址的闸门，默认必须全放行。"""
    set_policy_context(None)
    assert browser_url_denial("https://example.com/") is None


def test_isolated_blocks_secret_writes_only(tmp_path) -> None:
    from app.tools.context import set_tool_context

    shadow = tmp_path / "shadow"
    shadow.mkdir()
    set_tool_context(shadow_root=str(shadow))
    set_policy_context({"network": "default", "credentials": "isolated"})
    assert credential_write_denial(".env") is not None
    assert credential_write_denial("config/.env.local") is not None
    assert credential_write_denial("id_rsa") is not None
    assert credential_write_denial("src/main.py") is None
    assert credential_write_denial("docs/keys.md") is None


def test_isolated_credential_gate_blocks_browser_and_write_mcp(tmp_path) -> None:
    """`credential=isolated` 必须同时盖住浏览器与写型 MCP（否则承诺名不副实）。"""
    from app.tools.context import set_tool_context

    shadow = tmp_path / "shadow"
    shadow.mkdir()
    set_tool_context(shadow_root=str(shadow))

    # standard 下都放行（不能把默认行为改坏）
    set_policy_context({"network": "default", "credentials": "standard"})
    assert credential_tool_denial("browser_navigate") is None
    assert credential_tool_denial("kb_search", source="mcp") is None
    assert credential_tool_denial("use_capability") is None

    set_policy_context({"network": "default", "credentials": "isolated"})
    assert credential_tool_denial("browser_navigate") is not None
    assert credential_tool_denial("browser_screenshot") is not None
    assert credential_tool_denial("use_capability") is not None
    # 未声明只读的 MCP 工具：fail-closed
    assert credential_tool_denial("some_mcp_tool", source="mcp") is not None
    # 明确声明只读的检索类 server：仍可用
    assert credential_tool_denial("kb_search", source="mcp", read_only=True) is None
    # cua-driver 内置插件：即使声明只读也必须按前缀整体禁用
    assert credential_tool_denial("cua-driver_list_apps", source="mcp", read_only=False) is not None
    assert credential_tool_denial("cua-driver_list_apps", source="mcp", read_only=True) is not None
    # 内置文件/web 工具不受影响（凭证策略不是"禁网"）
    assert credential_tool_denial("read_file") is None
    assert credential_tool_denial("web_fetch") is None


def test_credential_gate_requires_shadow(tmp_path) -> None:
    """没有影子时 `isolated` 不算生效 ⇒ 工具闸门也不该拦（与 policy_from_context 一致）。"""
    from app.tools.context import set_tool_context

    set_tool_context(shadow_root="")
    set_policy_context({"network": "default", "credentials": "isolated"})
    assert policy_from_context().credentials is CredentialPolicy.STANDARD
    assert credential_tool_denial("browser_navigate") is None


def test_secret_path_detection_is_path_segment_aware() -> None:
    assert is_secret_path(".env")
    assert is_secret_path("a/.env.production")
    assert is_secret_path("home/.ssh/id_ed25519")
    assert is_secret_path("certs/server.pem")
    assert not is_secret_path("src/environment.ts")
    assert not is_secret_path("docs/secrets.md")


def test_invalid_values_fall_back_to_historical_defaults() -> None:
    set_policy_context({"network": "bogus", "credentials": "bogus"})
    policy = policy_from_context()
    assert policy.network is NetworkPolicy.DEFAULT
    assert policy.credentials is CredentialPolicy.STANDARD


def test_active_workspace_root_prefers_shadow(tmp_path) -> None:
    from app.tools.context import set_tool_context
    from app.tools.sandbox import workspace_dir

    shadow = tmp_path / "shadow"
    shadow.mkdir()
    project = tmp_path / "project"
    project.mkdir()
    set_tool_context(project_root=str(project), shadow_root=str(shadow))
    assert workspace_dir() == shadow
    set_tool_context(shadow_root="")
    assert workspace_dir() == project


def test_git_network_defaults_to_allow() -> None:
    """默认必须允许：历史硬编码的"永远禁网"是缺陷，不是设计。"""
    set_policy_context(None)
    assert policy_from_context().git_network is GitNetworkPolicy.ALLOW
    assert git_network_denial("fetch") is None
    assert git_network_denial("push") is None


def test_git_network_is_independent_of_network_policy() -> None:
    """两个开关互不牵连：offline 不禁 git，deny 不禁工具外呼。"""
    set_policy_context({"network": "offline", "credentials": "standard"})
    assert git_network_denial("fetch") is None
    assert git_network_denial("ls-remote") is None

    set_policy_context(
        {"network": "default", "credentials": "standard", "git_network": "deny"}
    )
    assert network_tool_denial("web_fetch") is None
    assert git_network_denial("clone") is not None
    assert git_network_denial("push") is not None
    assert git_network_denial("submodule") is not None
    # 本地子命令在任何策略下都放行
    assert git_network_denial("status") is None
    assert git_network_denial("commit") is None
    assert git_network_denial("log") is None


def test_git_safe_config_opens_only_whitelisted_protocols() -> None:
    """allow 时也只放开真实传输协议，`ext::` 永远不在其中。"""
    from app.tools.git_tools import (
        GIT_NETWORK_PROTOCOLS,
        git_allow_protocol_env,
        git_safe_config,
    )

    allow = dict(git_safe_config(GitNetworkPolicy.ALLOW))
    assert allow["protocol.allow"] == "never"
    for name in GIT_NETWORK_PROTOCOLS:
        assert allow[f"protocol.{name}.allow"] == "always", name
    assert "protocol.ext.allow" not in allow
    protocols = git_allow_protocol_env(GitNetworkPolicy.ALLOW).split(":")
    assert "ext" not in protocols
    assert "https" in protocols

    deny = dict(git_safe_config(GitNetworkPolicy.DENY))
    assert deny["protocol.allow"] == "never"
    assert [k for k in deny if k.startswith("protocol.")] == ["protocol.allow"]
    assert git_allow_protocol_env(GitNetworkPolicy.DENY) == ""


def test_git_network_denial_cites_source() -> None:
    """拒绝信息要能告诉用户"去哪儿改"，否则只会撞同一面墙。"""
    set_policy_context(
        {
            "network": "default",
            "credentials": "standard",
            "git_network": "deny",
            "source_git_network": "project",
        }
    )
    reason = git_network_denial("fetch")
    assert reason is not None
    assert "source=project" in reason
    assert "git fetch" in reason


def test_fail_closed_network_denial_keeps_local_tools_alive() -> None:
    """闸门崩溃时：联网类工具拒，本地工具放行。

    一刀切禁掉全部工具会把"一次 import 抖动"放大成"Agent 变成砖头"，
    而放行全部工具又等于隔离失效。这里锁的是两者之间那条线。
    """
    # 联网工具：拒
    for name in ("web_fetch", "web_search", "use_capability", "skill_install"):
        assert fail_closed_network_denial(name) is not None, name
    assert fail_closed_network_denial("some_tool", source="mcp") is not None
    assert fail_closed_network_denial("computer_click") is not None

    # 本地工具：放行
    for name in ("read_file", "edit_file", "shell_exec", "todo_write"):
        assert fail_closed_network_denial(name) is None, name

    # 浏览器：网络边界在 URL 上，工具本身不该被这里拦
    assert fail_closed_network_denial("browser_navigate") is None


def test_fail_closed_credential_denial_blocks_credential_carriers() -> None:
    """凭证闸门崩溃时，可能携带用户凭据的入口一律拒。"""
    assert fail_closed_credential_denial("browser_navigate") is not None
    assert fail_closed_credential_denial("computer_screenshot") is not None
    assert fail_closed_credential_denial("cua-driver_launch_app") is not None
    assert fail_closed_network_denial("cua-driver_list_apps") is not None
    assert fail_closed_credential_denial("use_capability") is not None
    assert fail_closed_credential_denial("mcp_tool", source="mcp") is not None

    # 声明只读的 MCP 检索工具继续放行（与主路径同一口径）
    assert fail_closed_credential_denial("mcp_read", source="mcp", read_only=True) is None
    # 本地工具不受影响
    assert fail_closed_credential_denial("read_file") is None


def test_fail_closed_browser_url_denial_allows_only_local(monkeypatch) -> None:
    """URL 闸门崩溃时的兜底：本机/内网放行，其余全拒。

    判定只依赖标准库，所以这里不必打桩上下文策略 —— 这正是它能作为兜底的前提。
    """
    import socket as _socket

    def _fake_getaddrinfo(host, *args, **kwargs):
        table = {
            "example.com": ["93.184.216.34"],
            "internal.corp": ["10.1.2.3"],
        }
        ips = table.get(host)
        if ips is None:
            raise _socket.gaierror("name resolution failed")
        return [(_socket.AF_INET, _socket.SOCK_STREAM, 6, "", (ip, 0)) for ip in ips]

    monkeypatch.setattr(_socket, "getaddrinfo", _fake_getaddrinfo)

    # 本机与内网放行
    for url in ("http://localhost:8080/", "http://127.0.0.1/", "http://10.1.2.3/",
                "http://internal.corp/wiki"):
        assert fail_closed_browser_url_denial(url) is None, url

    # 外网、非 http(s)、解析失败一律拒
    for url in ("https://example.com/", "file:///C:/Windows/win.ini",
                "http://unresolvable.example/"):
        assert fail_closed_browser_url_denial(url) is not None, url

    # 没有地址可判（tab 操作）交给工具自己校验
    assert fail_closed_browser_url_denial("") is None


def test_request_url_denial_blocks_external_subresources() -> None:
    """页面内部请求（fetch / img / ws）的闸门口径。

    与 `browser_url_denial` 的三点差别都要钉住：不读上下文策略（由调用方决定是否
    启用）、不做 DNS、协议口径包含 ws/wss。前两点写错的表现是"闸门静默失效"，
    单看代码看不出来，所以用测试锁死。
    """
    # 不产生网络出口的协议放行。
    for url in ("data:text/html,hi", "blob:https://x/abc", "about:blank"):
        assert request_url_denial(url) is None, url

    # 本机与内网**字面量**放行（离线时这些不出本机）。
    for url in (
        "http://localhost:3000/app.js",
        "http://127.0.0.1/x",
        "http://10.0.0.5/y",
        "http://192.168.1.9/z",
        "http://172.20.0.1/w",
        "http://[::1]/q",
        "http://169.254.1.1/m",
        "ws://127.0.0.1:9000/sock",
    ):
        assert request_url_denial(url) is None, url

    # 外网一律拒；ws/wss 是独立出网通道，不能被漏掉。
    for url in (
        "https://example.com/a.js",
        "http://8.8.8.8/x",
        "wss://example.com/sock",
        "ws://example.com/sock",
        "ftp://example.com/f",
    ):
        assert request_url_denial(url) is not None, url


def test_request_url_denial_never_resolves_dns(monkeypatch) -> None:
    """不做 DNS：每个子资源解析一次会拖垮事件循环，结果还可被 rebinding 操控。

    内网**域名**因此判不出来而被拒 —— 这是有意接受的代价（换 IP 可用），
    比起让一个解析失败的域名悄悄出网要安全得多。
    """
    import socket

    def _boom(*args, **kwargs):
        raise AssertionError("请求级闸门不该做 DNS 解析")

    monkeypatch.setattr(socket, "getaddrinfo", _boom)
    assert request_url_denial("http://internal.corp/wiki") is not None
