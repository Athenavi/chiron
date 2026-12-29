"""P7：单一能力代理（app/tools/use_capability.py）单测。

钉住 Reasonix usecap 的核心性质：**代理工具的 schema 字节不随 MCP 增删而变**，
且 MCP（隐藏来源）不进模型可见清单、只能经代理调用。
"""

from __future__ import annotations

import copy

import pytest

from app.tools import use_capability as uc
from app.tools.registry import SOURCE_MCP, registry


@pytest.fixture(autouse=True)
def _clean_mcp() -> None:
    """每个用例前后清掉测试注册的 MCP 工具，避免污染全局注册表。"""
    def _drop() -> None:
        for name in list(registry.list_names()):
            tool = registry.get(name)
            if tool is not None and tool.source == SOURCE_MCP:
                registry.unregister(name)

    _drop()
    yield
    _drop()


def _register_mcp(name: str, desc: str = "an external tool") -> None:
    async def handler(**kwargs: object) -> dict[str, object]:
        return {"ok": True, "echo": kwargs}

    registry.register(
        name=name, description=desc, parameters={"type": "object"}, handler=handler, source=SOURCE_MCP
    )


def test_schema_is_fixed_regardless_of_mcp() -> None:
    before = uc.capability_schema()
    _register_mcp("mcp_alpha")
    after = uc.capability_schema()
    assert before == after, "proxy schema must not change when an MCP tool is added"

    _register_mcp("mcp_beta")
    registry.unregister("mcp_alpha")
    assert uc.capability_schema() == before, "proxy schema must not change when MCP tools churn"


def test_schema_is_isolated_copy() -> None:
    s = uc.capability_schema()
    s["properties"]["capability"]["type"] = "number"
    assert uc.capability_schema()["properties"]["capability"]["type"] == "string"


def test_mcp_tool_not_in_visible_tools() -> None:
    _register_mcp("mcp_hidden")
    names = [t["function"]["name"] for t in registry.to_openai_tools("u1")]
    assert "mcp_hidden" not in names, "hidden-source tools must not enter the visible list"


def test_list_capabilities_includes_hidden() -> None:
    _register_mcp("mcp_hidden")
    caps = [c["name"] for c in registry.list_capabilities("u1")]
    assert "mcp_hidden" in caps


async def test_use_capability_lists_when_no_args() -> None:
    _register_mcp("mcp_hidden")
    out = await uc.use_capability()
    assert any(c["name"] == "mcp_hidden" for c in out["capabilities"])


async def test_registry_accepts_no_args_for_discovery() -> None:
    """无参调用必须能穿过 registry 的 schema 校验 —— 这是模型发现能力的唯一入口。"""
    out = await registry.execute("use_capability", {})
    assert "capabilities" in out
    assert "error" not in out


async def test_use_capability_invokes_hidden_capability() -> None:
    _register_mcp("mcp_echo")
    out = await uc.use_capability("mcp_echo", {"x": 1})
    assert out.get("ok") is True
    assert out.get("echo") == {"x": 1}


async def test_use_capability_rejects_builtin() -> None:
    # 内置工具不经代理；若它恰好不在当前可见清单（如 browser_navigate），
    # 错误信息必须给出 tool_search 的恢复路径，否则模型只会原样重试。
    out = await uc.use_capability("read_file", {"path": "a"})
    assert "error" in out
    assert "built-in" in out["error"]
    assert "tool_search" in out["error"]


async def test_use_capability_unknown() -> None:
    out = await uc.use_capability("does_not_exist")
    assert "error" in out
    assert "unknown capability" in out["error"]


def test_proxy_tool_is_registered_and_visible() -> None:
    names = [t["function"]["name"] for t in registry.to_openai_tools("u1")]
    assert uc.USE_CAPABILITY_NAME in names


def test_schema_shape() -> None:
    schema = copy.deepcopy(uc.capability_schema())
    assert schema["type"] == "object"
    assert set(schema["properties"]) == {"capability", "arguments"}
    # 无参调用是发现能力的唯一入口：schema 不能再把 capability 标成 required，
    # 否则 provider 会在 handler 之前拒绝调用，工具描述里的 "Omit to list" 永远不可达。
    assert not schema.get("required")


async def test_plugin_scope_filters_other_mcp_tools() -> None:
    """收窄到选中插件后，普通 MCP 工具仍按插件名前缀过滤。"""
    from app.tools.context import get_all, restore_context, set_tool_context

    _register_mcp("alpha_echo")
    _register_mcp("beta_echo")
    prev = get_all()
    set_tool_context(plugin_names=["alpha"])
    try:
        denied = await uc.use_capability("beta_echo", {})
        assert "error" in denied
        assert "not enabled for this conversation" in denied["error"]
        ok = await uc.use_capability("alpha_echo", {"x": 1})
        assert ok.get("ok") is True
        listed = await uc.use_capability()
        names = [c["name"] for c in listed["capabilities"]]
        assert "alpha_echo" in names
        assert "beta_echo" not in names
    finally:
        restore_context(prev)


async def test_device_cua_proxy_is_exempt_from_plugin_scope(monkeypatch) -> None:
    """client 项目的设备 cua 代理工具不属于用户勾选的插件，但必须保持可达。"""
    import app.tools.cua_device as cua_device_mod
    from app.tools.context import get_all, restore_context, set_tool_context

    async def fake_call(full_name, local_name, kwargs):
        return {"ok": True, "full_name": full_name, "local_name": local_name, "args": kwargs}

    monkeypatch.setattr(cua_device_mod, "call_device_cua_tool", fake_call)
    _register_mcp("other_plugin_tool")
    registry.register(
        name="cua-driver_click",
        description="device cua",
        parameters={"type": "object", "properties": {}},
        handler=cua_device_mod._make_device_cua_handler("cua-driver_click", "click"),
        source=SOURCE_MCP,
        read_only=False,
    )
    prev = get_all()
    set_tool_context(
        plugin_names=["alpha"],
        project_locator={"id": "proj-1", "provider": "client", "device_id": "dev-1"},
    )
    try:
        listed = await uc.use_capability()
        names = [c["name"] for c in listed["capabilities"]]
        assert "cua-driver_click" in names
        assert "other_plugin_tool" not in names
        out = await uc.use_capability("cua-driver_click", {"x": 1})
        assert out.get("ok") is True
        assert out.get("local_name") == "click"
        assert out.get("args") == {"x": 1}
    finally:
        restore_context(prev)
