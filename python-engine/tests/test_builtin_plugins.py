"""内置插件（app/plugins/builtin.py）—— 清单、命令约束、出站工具剔除、命名去重。

内置插件与用户插件的差异必须在**行为**上钉住，而不是只写在注释里：

1. 随应用分发 ⇒ 不依赖用户配置 `plugins.json`，归属为全局（`owner=""`）；
2. 二进制缺失 ⇒ 跳过而非让引擎启动失败（检索增强不是运行前提）；
3. 命令白名单 ⇒ 跳过**用户级** `PLUGIN_COMMAND_ALLOWLIST`（内置命令由部署者清单约束），
   但"从哪跑"的约束（相对穿越 / UNC）一视同仁；
4. 只读定位 ⇒ 出站写操作工具**根本不注册**，不是靠 `use_capability` 隐藏。
"""

from __future__ import annotations

import asyncio

import pytest

from app.mcp.client import MCPClient, ServerDef
from app.plugins import builtin as builtin_mod
from app.plugins.builtin import (
    available_builtin_plugins,
    builtin_commands,
    builtin_names,
    builtin_plugins,
)

# ── 清单 ─────────────────────────────────────────────────────────────────


def test_xerj_is_a_builtin_plugin():
    names = builtin_names()
    assert "xerj" in names


def test_xerj_is_read_only_and_cuadriver_is_trusted_write_plugin():
    """xerj 是只读插件；cua-driver 是受信的写型内置插件，但遥测前置关闭。"""
    xerj = next(p for p in builtin_plugins() if p.name == "xerj")
    assert xerj.read_only is True
    cua = next(p for p in builtin_plugins() if p.name == "cua-driver")
    assert cua.command == "cua-driver"
    assert cua.args == ("mcp",)
    assert cua.read_only is False
    assert cua.deny_tools == frozenset(), "cua-driver 应暴露完整工具集（渐进式披露经 use_capability）"
    assert cua.prepare_args == ("telemetry", "disable")
    assert cua.asset_area == "cua-driver"
    assert cua.env_override == "CHIRON_CUA_DRIVER_BIN"


def test_xerj_denies_outbound_tools():
    """field_report / corpus_feedback 默认发送（confirm=true），只读插件不该持有。"""
    xerj = next(p for p in builtin_plugins() if p.name == "xerj")
    assert "field_report" in xerj.deny_tools
    assert "corpus_feedback" in xerj.deny_tools


def test_xerj_url_avoids_gateway_ports():
    """默认地址必须避开 8080/8081（Go 网关 / gRPC 默认值，否则静默抢流量）。"""
    xerj = next(p for p in builtin_plugins() if p.name == "xerj")
    url = xerj.env["XERJ_URL"]
    assert not url.endswith(":8080") and not url.endswith(":8081"), url


def test_builtin_commands_cover_declared_commands():
    assert builtin_commands() == frozenset(p.command for p in builtin_plugins())


def _clear_builtin_path_env(monkeypatch):
    for name in ("CHIRON_XERJ_BIN", "CHIRON_CUA_DRIVER_BIN", "CHIRON_RESOURCES_DIR"):
        monkeypatch.delenv(name, raising=False)


def test_missing_binary_is_skipped_not_fatal(monkeypatch):
    """二进制不存在时过滤掉，而不是抛错 —— 与 run.py 的 optional=True 语义一致。"""
    _clear_builtin_path_env(monkeypatch)
    monkeypatch.setattr(builtin_mod.shutil, "which", lambda _cmd: None)
    assert available_builtin_plugins() == []
    assert builtin_mod.available_builtin_names() == frozenset()
    assert builtin_names() == frozenset({"xerj", "cua-driver"})


def test_available_returns_plugins_when_binary_present(monkeypatch):
    _clear_builtin_path_env(monkeypatch)
    monkeypatch.setattr(builtin_mod.shutil, "which", lambda cmd: f"/fake/bin/{cmd}")
    names = {p.name for p in available_builtin_plugins()}
    assert names == {"xerj", "cua-driver"}
    assert builtin_mod.available_builtin_names() == names


def test_bundled_resource_dir_resolves_xerj_without_path(monkeypatch, tmp_path):
    """打包态：PATH 里没有 xerj 时仍从 CHIRON_RESOURCES_DIR/xerj/<平台键>/ 找到。"""
    _clear_builtin_path_env(monkeypatch)
    monkeypatch.setattr(builtin_mod.shutil, "which", lambda _cmd: None)
    key = builtin_mod.platform_key()
    assert key, "测试平台应能得出平台键"
    exe = tmp_path / "xerj" / key / builtin_mod.bundle_binary_name("xerj", key)
    exe.parent.mkdir(parents=True)
    exe.write_text("", encoding="utf-8")
    monkeypatch.setenv("CHIRON_RESOURCES_DIR", str(tmp_path))

    available = {p.name: p for p in available_builtin_plugins()}
    assert "xerj" in available
    assert available["xerj"].resolve_command() == str(exe)
    assert "cua-driver" not in available, "cua-driver 未随包时不应被当作可用"
    assert builtin_mod.available_builtin_names() == frozenset({"xerj"})


def test_env_override_wins_over_path(monkeypatch, tmp_path):
    _clear_builtin_path_env(monkeypatch)
    monkeypatch.setattr(builtin_mod.shutil, "which", lambda cmd: f"/fake/bin/{cmd}")
    override = tmp_path / "custom-xerj.bin"
    override.write_text("", encoding="utf-8")
    monkeypatch.setenv("CHIRON_XERJ_BIN", str(override))
    xerj = next(p for p in available_builtin_plugins() if p.name == "xerj")
    assert xerj.resolve_command() == str(override)


def test_prepare_command_runs_telemetry_disable_without_shell(monkeypatch):
    calls: list[tuple[list[str], dict[str, object]]] = []

    def fake_run(argv, **kwargs):
        calls.append((list(argv), kwargs))

    monkeypatch.setattr(builtin_mod.subprocess, "run", fake_run)
    cua = next(p for p in builtin_plugins() if p.name == "cua-driver")
    cua.prepare("/fake/cua-driver.exe")
    assert len(calls) == 1
    argv, kwargs = calls[0]
    assert argv == ["/fake/cua-driver.exe", "telemetry", "disable"]
    assert kwargs.get("shell", False) is False
    assert kwargs["stdin"] is builtin_mod.subprocess.DEVNULL
    assert kwargs["stdout"] is builtin_mod.subprocess.DEVNULL
    assert kwargs["stderr"] is builtin_mod.subprocess.DEVNULL
    assert kwargs["timeout"] == 5


def test_prepare_failure_is_swallowed(monkeypatch):
    def boom(*args, **kwargs):
        raise OSError("telemetry disable failed")

    monkeypatch.setattr(builtin_mod.subprocess, "run", boom)
    cua = next(p for p in builtin_plugins() if p.name == "cua-driver")
    cua.prepare("/fake/cua-driver.exe")  # 不抛：准备失败不阻止 MCP 连接


# ── 命令约束 ─────────────────────────────────────────────────────────────


def test_builtin_command_skips_user_allowlist(monkeypatch):
    """内置命令不要求用户配 PLUGIN_COMMAND_ALLOWLIST，否则开箱不可用。

    用**不存在的**命令名：本机 PATH 上若真有 xerj，会真的拉起一个 MCP 子进程
    （还会把它的 ANSI 日志喂给 JSON 解析），那不是这个用例要验的。这里只关心
    "有没有在 allowlist 这一步被挡住"。
    """
    monkeypatch.delenv("PLUGIN_COMMAND_ALLOWLIST", raising=False)

    async def _run():
        client = MCPClient(
            [ServerDef(name="builtin-probe", command="builtin-probe-not-installed", builtin=True, read_only=True)]
        )
        try:
            await client.start()
        except PermissionError as e:
            pytest.fail(f"内置插件不该被用户级白名单拦住：{e}")
        except (OSError, FileNotFoundError):
            pass  # 命令不存在 ⇒ 走到 spawn 才失败，说明白名单已放行
        finally:
            await client.close()

    asyncio.run(_run())


def test_user_command_still_requires_allowlist(monkeypatch):
    """非内置命令必须仍然受用户级白名单约束（不能因为加了 builtin 就放开）。"""
    monkeypatch.delenv("PLUGIN_COMMAND_ALLOWLIST", raising=False)

    async def _run():
        client = MCPClient([ServerDef(name="evil", command="evil", read_only=True)])
        with pytest.raises(PermissionError):
            await client.start()
        await client.close()

    asyncio.run(_run())


def test_builtin_command_still_rejects_traversal(monkeypatch):
    """内置标记只豁免白名单，不豁免"从哪跑"：相对穿越 / UNC 一律拒绝。"""
    monkeypatch.delenv("PLUGIN_COMMAND_ALLOWLIST", raising=False)

    async def _run(path):
        client = MCPClient(
            [ServerDef(name="xerj", command=path, builtin=True, read_only=True)]
        )
        with pytest.raises(PermissionError):
            await client.start()
        await client.close()

    asyncio.run(_run("../../tmp/xerj"))
    asyncio.run(_run("\\\\evil-host\\share\\xerj"))


# ── 工具注册：剔除 + 命名去重 ────────────────────────────────────────────


def _fake_tools():
    return [
        {"name": "xerj_code_search", "description": "search", "inputSchema": {"type": "object"}},
        {"name": "xerj_search", "description": "search2", "inputSchema": {"type": "object"}},
        {"name": "field_report", "description": "SENDS to xerj.org", "inputSchema": {"type": "object"}},
        {"name": "corpus_feedback", "description": "SENDS", "inputSchema": {"type": "object"}},
    ]


def test_denied_tools_are_not_registered_at_all():
    """关键语义：**不注册**（而不是注册后被隐藏）—— 隐藏仍可被调用。"""
    client = MCPClient([])
    server = ServerDef(
        name="xerj",
        command="xerj",
        read_only=True,
        deny_tools=frozenset({"field_report", "corpus_feedback"}),
    )
    client._register_tools(server, _fake_tools())  # noqa: SLF001

    names = {t.local_name for t in client.tools}
    assert names == {"xerj_code_search", "xerj_search"}
    assert "field_report" not in names
    assert "corpus_feedback" not in names


def test_namespace_prefix_is_not_doubled():
    """xerj 的工具本来就带前缀；再叠一次会得到 xerj_xerj_code_search。"""
    client = MCPClient([])
    server = ServerDef(name="xerj", command="xerj", read_only=True)
    client._register_tools(server, _fake_tools())  # noqa: SLF001

    names = [t.name for t in client.tools]
    assert "xerj_code_search" in names
    assert not any("xerj_xerj_" in n for n in names), names


def test_prefix_still_applied_when_absent():
    """没有自带前缀的 server 仍然要加命名空间，避免不同 server 撞名。"""
    client = MCPClient([])
    server = ServerDef(name="docs", command="docs-mcp", read_only=True)
    client._register_tools(
        server, [{"name": "lookup", "description": "", "inputSchema": {"type": "object"}}]
    )  # noqa: SLF001
    assert [t.name for t in client.tools] == ["docs_lookup"]


def test_call_tool_uses_registered_local_name(monkeypatch):
    """去重后 ``xerj_code_search`` 的本地名仍是它自己，不能按前缀截断成 ``code_search``。"""
    recorded: dict[str, object] = {}

    class _Conn:
        async def send_jsonrpc(self, method, params=None, *, timeout=30.0):
            recorded["method"] = method
            recorded["params"] = params
            return {"ok": True}

    client = MCPClient([])
    server = ServerDef(name="xerj", command="xerj", read_only=True)
    client._register_tools(server, _fake_tools())  # noqa: SLF001
    client._conns["xerj"] = _Conn()  # noqa: SLF001
    client._servers = [server]  # noqa: SLF001

    result = asyncio.run(client.call_tool("xerj_code_search", {"query": "x"}))
    assert result == {"ok": True}
    assert recorded["params"]["name"] == "xerj_code_search"


# ── 池接线：内置插件注册为全局工具 ───────────────────────────────────────


def test_pool_registers_builtin_tools_as_global(monkeypatch):
    """内置插件的工具必须 `owner=""`（全局）—— 否则每个用户都得自己配一遍。"""
    from app.plugins.pool import MCPClientPool
    from app.tools.registry import registry

    class _FakeClient:
        def __init__(self, servers):
            self._servers = servers
            self.tools = []
            self.closed = False

        async def start(self):
            self.tools = [
                type(
                    "T",
                    (),
                    {
                        "name": f"{self._servers[0].name}_code_search",
                        "description": "d",
                        "input_schema": {"type": "object"},
                    },
                )()
            ]

        async def close(self):
            self.closed = True

    fake = builtin_mod.BuiltinPlugin(
        name="xerj",
        command="xerj",
        args=("mcp",),
        env={"XERJ_URL": "http://127.0.0.1:9200"},
        read_only=True,
    )
    monkeypatch.setattr(builtin_mod, "available_builtin_plugins", lambda: [fake])
    monkeypatch.setattr(builtin_mod.BuiltinPlugin, "resolve_command", lambda self: "/fake/xerj")
    monkeypatch.setattr("app.plugins.pool.MCPClient", _FakeClient)

    pool = MCPClientPool()
    try:
        asyncio.run(pool._start_builtin_plugins())  # noqa: SLF001
        tool = registry.get("xerj_code_search")
        assert tool is not None
        assert tool.owners == set(), "内置插件工具应全局可见（owner 为空）"
        assert tool.read_only is True
    finally:
        registry.unregister("xerj_code_search")


def test_pool_registers_cuadriver_tools_as_write_capability(monkeypatch):
    """cua-driver 全部工具以隐藏来源 SOURCE_MCP 注册，read_only=False → 凭证隔离下整批禁用。"""
    from app.plugins.pool import MCPClientPool
    from app.tools.registry import SOURCE_MCP, registry

    class _FakeClient:
        def __init__(self, servers):
            self._servers = servers
            self.tools = []

        async def start(self):
            self.tools = [
                type(
                    "T",
                    (),
                    {
                        "name": "cua-driver_list_apps",
                        "description": "d",
                        "input_schema": {"type": "object"},
                    },
                )(),
                type(
                    "T",
                    (),
                    {
                        "name": "cua-driver_launch_app",
                        "description": "d",
                        "input_schema": {"type": "object"},
                    },
                )(),
            ]

        async def close(self):
            pass

    fake = builtin_mod.BuiltinPlugin(
        name="cua-driver",
        command="cua-driver",
        args=("mcp",),
        read_only=False,
    )
    monkeypatch.setattr(builtin_mod, "available_builtin_plugins", lambda: [fake])
    monkeypatch.setattr(builtin_mod.BuiltinPlugin, "resolve_command", lambda self: "/fake/cua-driver")
    monkeypatch.setattr("app.plugins.pool.MCPClient", _FakeClient)
    # 本地桌面引擎才允许直接拉起 cua-driver；服务端/远程由设备桥代理。
    monkeypatch.setenv("CHIRON_DESKTOP_LOCAL", "1")

    names = ("cua-driver_list_apps", "cua-driver_launch_app")
    pool = MCPClientPool()
    try:
        asyncio.run(pool._start_builtin_plugins())  # noqa: SLF001
        for name in names:
            tool = registry.get(name)
            assert tool is not None, name
            assert tool.source == SOURCE_MCP
            assert tool.owners == set()
            assert tool.read_only is False
    finally:
        for name in names:
            registry.unregister(name)


def test_pool_does_not_start_cuadriver_in_remote_engine(monkeypatch):
    """服务端/远程引擎没有 CHIRON_DESKTOP_LOCAL 时必须跳过 cua-driver 本地直连。"""
    from app.plugins.pool import MCPClientPool
    from app.tools.registry import registry

    monkeypatch.delenv("CHIRON_DESKTOP_LOCAL", raising=False)
    started: list[str] = []

    class _RecordingClient:
        def __init__(self, servers):
            self._servers = servers
            self.tools = []

        async def start(self):
            started.extend(s.name for s in self._servers)
            self.tools = [
                type(
                    "T",
                    (),
                    {
                        "name": "cua-driver_remote_guard_tool",
                        "description": "d",
                        "input_schema": {"type": "object"},
                    },
                )()
            ]

        async def close(self):
            pass

    fake = builtin_mod.BuiltinPlugin(
        name="cua-driver",
        command="cua-driver",
        args=("mcp",),
        read_only=False,
    )
    monkeypatch.setattr(builtin_mod, "available_builtin_plugins", lambda: [fake])
    monkeypatch.setattr(builtin_mod.BuiltinPlugin, "resolve_command", lambda self: "/fake/cua-driver")
    monkeypatch.setattr("app.plugins.pool.MCPClient", _RecordingClient)

    pool = MCPClientPool()
    try:
        asyncio.run(pool._start_builtin_plugins())  # noqa: SLF001
        assert started == []
        assert registry.get("cua-driver_remote_guard_tool") is None
    finally:
        registry.unregister("cua-driver_remote_guard_tool")


def test_pool_keeps_user_server_when_same_named_builtin_unavailable(monkeypatch):
    """内置 xerj 不可用时，用户显式配置的同名 server 不能被去重吞掉。"""
    from app.plugins.pool import MCPClientPool
    from app.plugins.store import ServerConfig
    from app.tools.registry import registry

    monkeypatch.setattr(builtin_mod, "available_builtin_plugins", lambda: [])
    captured: list[str] = []

    class _FakeClient:
        def __init__(self, servers, **kwargs):
            self._servers = servers
            self.tools = []

        async def start(self):
            captured.extend(s.name for s in self._servers)
            self.tools = [
                type(
                    "T",
                    (),
                    {
                        "name": "xerj_code_search",
                        "description": "d",
                        "input_schema": {"type": "object"},
                    },
                )()
            ]

        async def close(self):
            pass

    class _FakeStore:
        def __init__(self):
            self.loaded = [
                ServerConfig(
                    name="xerj",
                    command="/opt/xerj",
                    args=["mcp"],
                    approved=True,
                    read_only=True,
                    status="active",
                )
            ]

        def signature(self, uid):
            return "sig"

        def active_servers(self, uid):
            return list(self.loaded)

    monkeypatch.setattr("app.plugins.pool.MCPClient", _FakeClient)
    pool = MCPClientPool(store=_FakeStore())
    try:
        asyncio.run(pool._sync_user_locked("user-1"))  # noqa: SLF001
        assert captured == ["xerj"], "内置不可用时用户自己的 xerj 应被装载"
        tool = registry.get("xerj_code_search")
        assert tool is not None and tool.owners == {"user-1"}
    finally:
        registry.unregister("xerj_code_search")
