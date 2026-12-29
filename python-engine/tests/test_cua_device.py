"""远程/服务端 cua-driver 禁直连与设备桥代理测试。

验收的是用户最关心的边界：远程模式下 cua-driver **只能**经设备桥在用户桌面执行；
服务端进程既不能本地拉起它，也不能在客户端不可用时静默回落。
"""

from __future__ import annotations

import asyncio

import pytest

from app.plugins import builtin as builtin_mod
from app.tools import cua_device
from app.tools.context import set_tool_context
from app.tools.registry import SOURCE_MCP, registry


@pytest.fixture(autouse=True)
def _clean_cua_state():
    set_tool_context(project_locator={}, isolation={})
    cua_device.reset_device_cua_state()
    for name in list(registry.list_names()):
        if name.startswith("cua-driver_"):
            registry.unregister(name)
    yield
    for name in list(registry.list_names()):
        if name.startswith("cua-driver_"):
            registry.unregister(name)
    cua_device.reset_device_cua_state()
    set_tool_context(project_locator={}, isolation={})


def test_cua_driver_direct_allowed_is_fail_closed(monkeypatch):
    monkeypatch.delenv("CHIRON_DESKTOP_LOCAL", raising=False)
    assert builtin_mod.cua_driver_direct_allowed() is False
    for value in ("1", "true", "YES", "on"):
        monkeypatch.setenv("CHIRON_DESKTOP_LOCAL", value)
        assert builtin_mod.cua_driver_direct_allowed() is True
    for value in ("0", "false", ""):
        monkeypatch.setenv("CHIRON_DESKTOP_LOCAL", value)
        assert builtin_mod.cua_driver_direct_allowed() is False


def test_device_cua_backend_uses_internal_token_and_cua_endpoint(monkeypatch):
    import httpx

    captured: dict = {}

    class FakeResponse:
        status_code = 200

        def json(self):
            return {"data": {"tools": [{"name": "list_windows", "description": "d"}]}}

    class FakeClient:
        def __init__(self, *args, **kwargs):
            pass

        async def __aenter__(self):
            return self

        async def __aexit__(self, *args):
            return None

        async def post(self, url, json=None, headers=None):
            captured.update(url=url, json=json, headers=headers)
            return FakeResponse()

    monkeypatch.setattr(httpx, "AsyncClient", FakeClient)
    backend = cua_device.DeviceCuaBackend("http://gw:8080/", "tok-1", "proj-9")
    tools = asyncio.run(backend.list_tools())

    assert [t["name"] for t in tools] == ["list_windows"]
    assert captured["url"] == "http://gw:8080/v1/device-cua/proj-9"
    assert captured["headers"]["X-Internal-Token"] == "tok-1"
    assert "authorization" not in {k.lower() for k in captured["headers"]}
    assert captured["json"] == {"method": "tools/list", "params": {}}


def test_device_cua_backend_surfaces_409_device_unavailable(monkeypatch):
    import httpx

    class FakeResponse:
        status_code = 409

        def json(self):
            return {
                "success": False,
                "error": "project is not backed by a desktop client",
                "error_code": "cua_driver_device_unavailable",
            }

    class FakeClient:
        def __init__(self, *args, **kwargs):
            pass

        async def __aenter__(self):
            return self

        async def __aexit__(self, *args):
            return None

        async def post(self, url, json=None, headers=None):
            return FakeResponse()

    monkeypatch.setattr(httpx, "AsyncClient", FakeClient)
    backend = cua_device.DeviceCuaBackend("http://gw:8080", "tok", "proj-9")
    with pytest.raises(cua_device.DeviceCuaUnavailableError, match="cua_driver_device_unavailable"):
        asyncio.run(backend.list_tools())


def test_client_project_registers_hidden_proxy_tools_and_routes_calls(monkeypatch):
    calls: list[tuple] = []

    class FakeBackend:
        def __init__(self, base_url, internal_token, project_id):
            calls.append(("init", base_url, internal_token, project_id))

        async def list_tools(self):
            return [
                {"name": "list_windows", "description": "observe", "inputSchema": {"type": "object"}},
                {
                    "name": "cua-driver_click",
                    "description": "click",
                    "inputSchema": {"type": "object", "properties": {"x": {"type": "number"}}},
                },
            ]

        async def call_tool(self, local_name, arguments):
            calls.append(("call", local_name, arguments))
            return {"content": [{"type": "text", "text": "ok"}]}

    monkeypatch.setattr(cua_device, "DeviceCuaBackend", FakeBackend)
    monkeypatch.setattr(cua_device, "_backend_config", lambda: ("http://gw", "tok"))
    monkeypatch.delenv("CHIRON_DESKTOP_LOCAL", raising=False)
    locator = {"id": "proj-1", "provider": "client", "device_id": "dev-1"}
    set_tool_context(project_locator=locator)

    async def scenario():
        assert await cua_device.ensure_device_cua_tools(locator) is True
        tool = registry.get("cua-driver_list_windows")
        click = registry.get("cua-driver_click")
        assert tool is not None and click is not None
        assert registry.get("cua-driver_cua-driver_click") is None
        assert tool.source == SOURCE_MCP
        assert tool.read_only is False
        assert tool.owners == set()
        assert calls[0] == ("init", "http://gw", "tok", "proj-1")

        result = await tool.handler(limit=5)
        assert result == {"content": [{"type": "text", "text": "ok"}]}
        assert calls[-1] == ("call", "list_windows", {"limit": 5})

        # 非 client 上下文必须明确拒绝，绝不落到服务端本地执行。
        set_tool_context(project_locator={"id": "srv-1", "provider": "server"})
        before_calls = len(calls)
        denied = await tool.handler(limit=5)
        assert denied["denied"] is True
        assert "server does not execute it directly" in denied["error"]
        assert len(calls) == before_calls

    asyncio.run(scenario())


def test_local_desktop_client_project_still_uses_device_proxy(monkeypatch):
    """CHIRON_DESKTOP_LOCAL 只代表本机直连可用，不代表 client 项目可以在本机执行。

    远程客户端连到一台本地桌面引擎时，client 项目仍属于客户端那台设备：必须经
    设备桥转发，不能因为服务端自己的 cua-driver 可用就落到服务端。
    """
    monkeypatch.setenv("CHIRON_DESKTOP_LOCAL", "1")
    calls: list[tuple] = []

    class FakeBackend:
        def __init__(self, base_url, internal_token, project_id):
            calls.append(("init", project_id))

        async def list_tools(self):
            return [
                {
                    "name": "cua-driver_list_windows",
                    "description": "observe",
                    "inputSchema": {"type": "object"},
                }
            ]

        async def call_tool(self, local_name, arguments):
            calls.append(("call", local_name, arguments))
            return {"content": []}

    monkeypatch.setattr(cua_device, "DeviceCuaBackend", FakeBackend)
    monkeypatch.setattr(cua_device, "_backend_config", lambda: ("http://gw", "tok"))
    locator = {"id": "proj-1", "provider": "client", "device_id": "dev-1"}
    set_tool_context(project_locator=locator)

    async def scenario():
        assert await cua_device.ensure_device_cua_tools(locator) is True
        tool = registry.get("cua-driver_list_windows")
        assert tool is not None
        assert await tool.handler(limit=3) == {"content": []}
        assert calls[0] == ("init", "proj-1")
        assert calls[-1] == ("call", "cua-driver_list_windows", {"limit": 3})

    asyncio.run(scenario())


def test_local_direct_cua_tool_reroutes_to_device_for_client_project(monkeypatch):
    """本地直连已装载的同名 cua-driver 工具，在 client 会话里也要改走设备桥。"""
    from app.plugins.pool import _make_tool_handler

    direct_calls: list[tuple] = []

    class FakeLocalClient:
        async def call_tool(self, name, kwargs):
            direct_calls.append((name, kwargs))
            return {"local": True}

    device_calls: list[tuple] = []

    async def fake_device_call(full_name, local_name, kwargs):
        device_calls.append((full_name, local_name, kwargs))
        return {"device": True}

    monkeypatch.setattr(cua_device, "call_device_cua_tool", fake_device_call)
    handler = _make_tool_handler(FakeLocalClient(), "cua-driver_click")

    async def scenario():
        set_tool_context(project_locator={"id": "srv-1", "provider": "server"})
        assert await handler(x=1) == {"local": True}
        set_tool_context(project_locator={"id": "proj-1", "provider": "client"})
        assert await handler(x=2) == {"device": True}
        assert device_calls == [("cua-driver_click", "cua-driver_click", {"x": 2})]
        assert direct_calls == [("cua-driver_click", {"x": 1})]

    asyncio.run(scenario())


def test_synced_scope_resyncs_for_a_different_device(monkeypatch):
    monkeypatch.delenv("CHIRON_DESKTOP_LOCAL", raising=False)
    monkeypatch.setattr(cua_device, "_backend_config", lambda: ("http://gw", "tok"))
    inits: list[str] = []

    class FakeBackend:
        def __init__(self, base_url, internal_token, project_id):
            inits.append(project_id)

        async def list_tools(self):
            return [{"name": "list_windows", "description": "d", "inputSchema": {"type": "object"}}]

    monkeypatch.setattr(cua_device, "DeviceCuaBackend", FakeBackend)

    async def scenario():
        a = {"id": "proj-a", "provider": "client", "device_id": "dev-a"}
        b = {"id": "proj-a", "provider": "client", "device_id": "dev-b"}
        assert await cua_device.ensure_device_cua_tools(a) is True
        assert await cua_device.ensure_device_cua_tools(a) is True
        assert inits == ["proj-a"]
        # 换设备必须重新拉取清单，不能沿用上一个设备的同步标记
        assert await cua_device.ensure_device_cua_tools(b) is True
        assert inits == ["proj-a", "proj-a"]

    asyncio.run(scenario())


def test_discovery_failure_does_not_register_local_fallback(monkeypatch):
    monkeypatch.delenv("CHIRON_DESKTOP_LOCAL", raising=False)
    monkeypatch.setattr(cua_device, "_backend_config", lambda: ("http://gw", "tok"))

    class OfflineBackend:
        def __init__(self, *args, **kwargs):
            pass

        async def list_tools(self):
            raise cua_device.DeviceCuaUnavailableError("device offline")

    monkeypatch.setattr(cua_device, "DeviceCuaBackend", OfflineBackend)
    assert (
            asyncio.run(
                cua_device.ensure_device_cua_tools(
                    {"id": "proj-offline", "provider": "client", "device_id": "dev-1"}
                )
            )
            is False
    )
    assert not any(name.startswith("cua-driver_") for name in registry.list_names())


def test_registered_proxy_handler_fails_closed_without_gateway_config(monkeypatch):
    monkeypatch.delenv("CHIRON_DESKTOP_LOCAL", raising=False)
    monkeypatch.setattr(cua_device, "_backend_config", lambda: ("", ""))
    set_tool_context(project_locator={"id": "proj-1", "provider": "client"})
    count = cua_device._register_proxy_tools(
        [{"name": "list_windows", "description": "observe", "inputSchema": {"type": "object"}}]
    )
    assert count == 1
    tool = registry.get("cua-driver_list_windows")
    assert tool is not None
    result = asyncio.run(tool.handler())
    assert result["denied"] is True
    assert "fall back to local execution" in result["error"]


def test_reset_device_cua_state_unregisters_proxy_tools(monkeypatch):
    monkeypatch.delenv("CHIRON_DESKTOP_LOCAL", raising=False)
    monkeypatch.setattr(cua_device, "_backend_config", lambda: ("http://gw", "tok"))
    set_tool_context(project_locator={"id": "proj-1", "provider": "client", "device_id": "d"})
    count = cua_device._register_proxy_tools(
        [{"name": "list_windows", "description": "observe", "inputSchema": {"type": "object"}}]
    )
    assert count == 1
    assert registry.get("cua-driver_list_windows") is not None
    cua_device.reset_device_cua_state()
    assert registry.get("cua-driver_list_windows") is None


def test_reset_does_not_unregister_local_direct_tools():
    async def local_handler(**kwargs):
        return {"local": True}

    registry.register(
        name="cua-driver_list_windows",
        description="local direct",
        parameters={"type": "object", "properties": {}},
        handler=local_handler,
        source=SOURCE_MCP,
        read_only=False,
    )
    cua_device.reset_device_cua_state()
    assert registry.get("cua-driver_list_windows") is not None


def test_non_client_locator_unregisters_previous_device_proxy_tools(monkeypatch):
    monkeypatch.delenv("CHIRON_DESKTOP_LOCAL", raising=False)
    monkeypatch.setattr(cua_device, "_backend_config", lambda: ("http://gw", "tok"))

    class FakeBackend:
        def __init__(self, base_url, internal_token, project_id):
            pass

        async def list_tools(self):
            return [{"name": "list_windows", "description": "d", "inputSchema": {"type": "object"}}]

    monkeypatch.setattr(cua_device, "DeviceCuaBackend", FakeBackend)
    client = {"id": "proj-a", "provider": "client", "device_id": "dev-a"}
    assert asyncio.run(cua_device.ensure_device_cua_tools(client)) is True
    assert registry.get("cua-driver_list_windows") is not None

    # 换回 server 项目 / 纯聊天：全局 registry 里不能留着上一台设备的代理工具
    server = {"id": "srv-1", "provider": "server"}
    assert asyncio.run(cua_device.ensure_device_cua_tools(server)) is False
    assert registry.get("cua-driver_list_windows") is None
    assert asyncio.run(cua_device.ensure_device_cua_tools({})) is False
    assert registry.get("cua-driver_list_windows") is None


def test_device_id_drift_unregisters_old_tools_when_new_device_offline(monkeypatch):
    monkeypatch.delenv("CHIRON_DESKTOP_LOCAL", raising=False)
    monkeypatch.setattr(cua_device, "_backend_config", lambda: ("http://gw", "tok"))
    attempts = 0

    class FakeBackend:
        def __init__(self, base_url, internal_token, project_id):
            pass

        async def list_tools(self):
            nonlocal attempts
            attempts += 1
            if attempts == 1:
                return [
                    {"name": "list_windows", "description": "d", "inputSchema": {"type": "object"}}
                ]
            raise cua_device.DeviceCuaUnavailableError("device offline")

    monkeypatch.setattr(cua_device, "DeviceCuaBackend", FakeBackend)
    a = {"id": "proj-a", "provider": "client", "device_id": "dev-a"}
    b = {"id": "proj-a", "provider": "client", "device_id": "dev-b"}
    assert asyncio.run(cua_device.ensure_device_cua_tools(a)) is True
    assert registry.get("cua-driver_list_windows") is not None

    # 项目换绑到另一台离线设备：不能沿用旧设备的工具清单
    assert asyncio.run(cua_device.ensure_device_cua_tools(b)) is False
    assert registry.get("cua-driver_list_windows") is None


def test_discovery_times_out_without_registering_proxy_tools(monkeypatch):
    monkeypatch.delenv("CHIRON_DESKTOP_LOCAL", raising=False)
    monkeypatch.setattr(cua_device, "_backend_config", lambda: ("http://gw", "tok"))
    monkeypatch.setattr(cua_device, "_LIST_TIMEOUT", 0.05)

    class SlowBackend:
        def __init__(self, *args, **kwargs):
            pass

        async def list_tools(self):
            await asyncio.sleep(5)
            return [{"name": "list_windows"}]

    monkeypatch.setattr(cua_device, "DeviceCuaBackend", SlowBackend)
    locator = {"id": "proj-slow", "provider": "client", "device_id": "dev-1"}
    assert asyncio.run(cua_device.ensure_device_cua_tools(locator)) is False
    assert registry.get("cua-driver_list_windows") is None


def test_resync_drops_tools_removed_from_the_new_device(monkeypatch):
    """换设备重新发现时，旧设备独有、新清单里没有的工具必须被卸载。"""
    monkeypatch.delenv("CHIRON_DESKTOP_LOCAL", raising=False)
    monkeypatch.setattr(cua_device, "_backend_config", lambda: ("http://gw", "tok"))

    sw = {"calls": 0}

    class FakeBackend:
        def __init__(self, *args, **kwargs):
            pass

        async def list_tools(self):
            sw["calls"] += 1
            if sw["calls"] == 1:
                return [
                    {"name": "list_windows", "description": "d", "inputSchema": {"type": "object"}}
                ]
            return [{"name": "click", "description": "d", "inputSchema": {"type": "object"}}]

    monkeypatch.setattr(cua_device, "DeviceCuaBackend", FakeBackend)
    a = {"id": "proj-a", "provider": "client", "device_id": "dev-a"}
    b = {"id": "proj-a", "provider": "client", "device_id": "dev-b"}

    async def scenario():
        assert await cua_device.ensure_device_cua_tools(a) is True
        assert registry.get("cua-driver_list_windows") is not None
        assert await cua_device.ensure_device_cua_tools(b) is True
        assert registry.get("cua-driver_list_windows") is None
        assert registry.get("cua-driver_click") is not None

    asyncio.run(scenario())


def test_local_direct_tool_is_preserved_while_device_proxy_is_registered(monkeypatch):
    """本地直连同名工具不被设备代理覆盖，reset 也不能把它卸载。"""
    monkeypatch.setenv("CHIRON_DESKTOP_LOCAL", "1")
    monkeypatch.setattr(cua_device, "_backend_config", lambda: ("http://gw", "tok"))

    async def local_handler(**kwargs):
        return {"local": True}

    registry.register(
        name="cua-driver_click",
        description="local direct",
        parameters={"type": "object", "properties": {}},
        handler=local_handler,
        source=SOURCE_MCP,
        read_only=False,
    )

    class FakeBackend:
        def __init__(self, *args, **kwargs):
            pass

        async def list_tools(self):
            return [
                {"name": "click", "description": "d", "inputSchema": {"type": "object"}},
                {"name": "list_windows", "description": "d", "inputSchema": {"type": "object"}},
            ]

    monkeypatch.setattr(cua_device, "DeviceCuaBackend", FakeBackend)
    locator = {"id": "proj-1", "provider": "client", "device_id": "dev-1"}

    async def scenario():
        assert await cua_device.ensure_device_cua_tools(locator) is True
        click = registry.get("cua-driver_click")
        assert click is not None and click.handler is local_handler
        windows = registry.get("cua-driver_list_windows")
        assert windows is not None
        assert getattr(windows.handler, "_device_cua_proxy", False) is True
        cua_device.reset_device_cua_state()
        assert registry.get("cua-driver_list_windows") is None
        click_after = registry.get("cua-driver_click")
        assert click_after is not None and click_after.handler is local_handler

    asyncio.run(scenario())


def test_discovery_returning_after_scope_change_is_discarded(monkeypatch):
    """发现请求在锁外等待期间项目切回 server：旧结果回来必须丢弃。"""
    monkeypatch.delenv("CHIRON_DESKTOP_LOCAL", raising=False)
    monkeypatch.setattr(cua_device, "_backend_config", lambda: ("http://gw", "tok"))
    gate_holder: dict = {}

    class SlowBackend:
        def __init__(self, *args, **kwargs):
            pass

        async def list_tools(self):
            await gate_holder["gate"].wait()
            return [
                {"name": "list_windows", "description": "d", "inputSchema": {"type": "object"}}
            ]

    monkeypatch.setattr(cua_device, "DeviceCuaBackend", SlowBackend)
    client = {"id": "proj-a", "provider": "client", "device_id": "dev-a"}

    async def scenario():
        gate_holder["gate"] = asyncio.Event()
        task = asyncio.create_task(cua_device.ensure_device_cua_tools(client))
        await asyncio.sleep(0)
        # 此时尚未注册任何状态，但 server 调用仍须作废飞行中的发现。
        assert (
                await cua_device.ensure_device_cua_tools({"id": "srv-1", "provider": "server"})
                is False
        )
        gate_holder["gate"].set()
        assert await task is False
        assert registry.get("cua-driver_list_windows") is None

    asyncio.run(scenario())


def test_concurrent_ensure_for_different_projects_keeps_single_scope(monkeypatch):
    """两个项目并发发现时不能把双方的代理工具同时留在全局 registry 里。"""
    monkeypatch.delenv("CHIRON_DESKTOP_LOCAL", raising=False)
    monkeypatch.setattr(cua_device, "_backend_config", lambda: ("http://gw", "tok"))
    state: dict = {"opened": 0, "release": None}

    class GateBackend:
        def __init__(self, base_url, internal_token, project_id):
            self.project_id = project_id

        async def list_tools(self):
            state["opened"] += 1
            if state["opened"] >= 2:
                state["release"].set()
            await asyncio.wait_for(state["release"].wait(), timeout=1)
            return [
                {
                    "name": f"tool_{self.project_id}",
                    "description": "d",
                    "inputSchema": {"type": "object"},
                }
            ]

    monkeypatch.setattr(cua_device, "DeviceCuaBackend", GateBackend)
    a = {"id": "proj-a", "provider": "client", "device_id": "dev-a"}
    b = {"id": "proj-b", "provider": "client", "device_id": "dev-b"}

    async def scenario():
        state["release"] = asyncio.Event()
        results = await asyncio.gather(
            cua_device.ensure_device_cua_tools(a),
            cua_device.ensure_device_cua_tools(b),
        )
        assert results == [True, True]
        proxy_tools = [
            name for name in registry.list_names() if name.startswith("cua-driver_")
        ]
        assert len(proxy_tools) == 1
        assert proxy_tools[0] in {"cua-driver_tool_proj-a", "cua-driver_tool_proj-b"}
        assert len(cua_device._REGISTERED_TOOLS) == 1

    asyncio.run(scenario())
