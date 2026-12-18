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


def test_local_desktop_does_not_use_device_proxy(monkeypatch):
    monkeypatch.setenv("CHIRON_DESKTOP_LOCAL", "1")

    class MustNotConstruct:
        def __init__(self, *args, **kwargs):
            raise AssertionError("local desktop mode must not call device cua endpoint")

    monkeypatch.setattr(cua_device, "DeviceCuaBackend", MustNotConstruct)
    assert (
            asyncio.run(
                cua_device.ensure_device_cua_tools(
                    {"id": "proj-1", "provider": "client", "device_id": "dev-1"}
                )
            )
            is False
    )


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
