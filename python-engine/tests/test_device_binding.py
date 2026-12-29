"""桌面设备绑定的统一入口测试。

远程连接下的 client 项目必须在用户桌面执行 ``browser_*`` 与 ``cua-driver_*``。
所有会执行工具的入口（SSE 主循环、统一链路 submit_task、TaskRouter 子任务）都要
绑定同一份 ``project_locator``；漏掉一条链路，那条路径就会在服务端静默执行。
"""

from __future__ import annotations

import asyncio
from types import SimpleNamespace

import pytest

import app.main  # noqa: F401 — 初始化 app 包，避免循环导入
from app.api.unified_executor import UnifiedChatHandler
from app.tools import browser, cua_device
from app.tools.context import get_project_locator, set_tool_context
from app.tools.device_context import apply_device_binding, project_locator_of

TENANT = "tenant-device-test"


@pytest.fixture(autouse=True)
def _clean_context():
    set_tool_context(project_locator={}, project_root="", project="", plugin_names=[])
    browser.set_device_project("")
    cua_device.reset_device_cua_state()
    yield
    set_tool_context(project_locator={}, project_root="", project="", plugin_names=[])
    browser.set_device_project("")
    cua_device.reset_device_cua_state()


def test_project_locator_of_filters_shape():
    assert project_locator_of(
        {"project_locator": {"id": " p1 ", "provider": "client", "device_id": 3}}
    ) == {"id": "p1", "provider": "client"}
    assert project_locator_of(None) == {}
    assert project_locator_of({"project_locator": "p1"}) == {}


async def test_apply_device_binding_sets_browser_and_cua(monkeypatch):
    cua_seen: list[dict] = []

    async def fake_ensure(locator):
        cua_seen.append(dict(locator))
        return True

    monkeypatch.setattr(cua_device, "ensure_device_cua_tools", fake_ensure)
    locator = {"id": "proj-1", "provider": "client", "device_id": "dev-1"}
    returned = await apply_device_binding(locator)

    assert returned == locator
    assert browser._current_device_project() == "proj-1"
    assert cua_seen == [locator]


async def test_unified_submit_task_binds_client_project_to_device(monkeypatch):
    """统一链路（/v1/chat/submit、/v1/quick-execute）也必须绑定设备归属。"""
    handler = UnifiedChatHandler()
    seen: dict = {}

    async def fake_ensure(locator):
        seen["cua_locator"] = dict(locator)
        return True

    monkeypatch.setattr(cua_device, "ensure_device_cua_tools", fake_ensure)

    async def fake_route_task(**kwargs):
        seen["router_locator"] = get_project_locator()
        seen["browser_project"] = browser._current_device_project()
        return {
            "task_id": "task_device_1",
            "status": "completed",
            "total_duration_ms": 1,
            "subtasks": [],
            "output": {"subtasks_completed": 1, "outputs": [{"output": {"ok": True}}]},
        }

    handler.router.route_task = fake_route_task  # type: ignore[method-assign]
    locator = {"id": "proj-client-9", "provider": "client", "device_id": "dev-9"}
    res = await handler.submit_task(
        user_input="打开浏览器看首页",
        tenant_id=TENANT,
        mode="auto",
        context={"project_locator": locator, "root_path": "/desktop/proj"},
    )

    assert res["success"] is True
    assert seen["cua_locator"] == locator
    assert seen["router_locator"] == locator
    assert seen["browser_project"] == "proj-client-9"


async def test_unified_submit_task_server_project_clears_device_binding(monkeypatch):
    handler = UnifiedChatHandler()
    browser.set_device_project("proj-stale", "client")

    async def fake_ensure(locator):
        return False

    monkeypatch.setattr(cua_device, "ensure_device_cua_tools", fake_ensure)

    async def fake_route_task(**kwargs):
        return {
            "task_id": "task_device_2",
            "status": "completed",
            "total_duration_ms": 1,
            "subtasks": [],
            "output": {"subtasks_completed": 1, "outputs": [{"output": {"ok": True}}]},
        }

    handler.router.route_task = fake_route_task  # type: ignore[method-assign]
    res = await handler.submit_task(
        user_input="在服务端处理",
        tenant_id=TENANT,
        mode="auto",
        context={"project_locator": {"id": "srv-1", "provider": "server"}},
    )
    assert res["success"] is True
    assert browser._current_device_project() == ""


async def test_concurrent_turns_keep_device_binding_isolated(monkeypatch):
    """并发回合各自绑定的设备归属互不串台（ContextVar 按任务隔离）。"""
    from app.config import settings
    from app.tools.browser_device import DeviceBrowserBackend

    monkeypatch.setattr(settings, "gateway_internal_url", "http://gw")
    monkeypatch.setattr(settings, "internal_token", "tok")

    async def fake_ensure(locator):
        return True

    monkeypatch.setattr(cua_device, "ensure_device_cua_tools", fake_ensure)

    loc_a = {"id": "proj-a", "provider": "client", "device_id": "dev-a"}
    loc_b = {"id": "proj-b", "provider": "client", "device_id": "dev-b"}
    ready_a = asyncio.Event()
    ready_b = asyncio.Event()
    seen: dict[str, str] = {}

    async def turn(label: str, loc: dict[str, str], mine: asyncio.Event, other: asyncio.Event):
        set_tool_context(project_locator=loc)
        await apply_device_binding(loc)
        mine.set()
        await other.wait()
        await asyncio.sleep(0)
        backend = browser._mgr()
        assert isinstance(backend, DeviceBrowserBackend)
        seen[f"{label}_locator"] = get_project_locator().get("id", "")
        seen[f"{label}_browser"] = browser._current_device_project()
        seen[f"{label}_ctxvar"] = browser._device_project.get()
        seen[f"{label}_backend"] = backend._project

    await asyncio.gather(
        turn("a", loc_a, ready_a, ready_b),
        turn("b", loc_b, ready_b, ready_a),
    )
    assert seen == {
        "a_locator": "proj-a",
        "a_browser": "proj-a",
        "a_ctxvar": "proj-a",
        "a_backend": "proj-a",
        "b_locator": "proj-b",
        "b_browser": "proj-b",
        "b_ctxvar": "proj-b",
        "b_backend": "proj-b",
    }


async def test_concurrent_subagents_inherit_parent_device_binding(monkeypatch):
    """子代理执行工具时继承父回合的 client 项目归属，并发时互不串台。"""
    from app.agent.multi_agent import SubAgent
    from app.gateway.provider import ChatResponse, ToolCall

    async def fake_ensure(locator):
        return True

    monkeypatch.setattr(cua_device, "ensure_device_cua_tools", fake_ensure)

    loc_a = {"id": "proj-a", "provider": "client", "device_id": "dev-a"}
    loc_b = {"id": "proj-b", "provider": "client", "device_id": "dev-b"}
    gates = {"a": asyncio.Event(), "b": asyncio.Event()}
    seen: dict[str, str] = {}

    async def worker(label: str, loc: dict[str, str]):
        other = "b" if label == "a" else "a"
        turns = 0

        async def chat_stream(**_kwargs):
            nonlocal turns
            turns += 1
            if turns == 1:
                yield ChatResponse(
                    tool_calls=[
                        ToolCall(id=f"call-{label}", name="browser_navigate", arguments="{}")
                    ],
                    finish_reason="tool_calls",
                )
            else:
                yield ChatResponse(content="done", finish_reason="stop")

        async def tool_executor(call: dict) -> dict:
            # 两个子代理都进入工具执行后再各自读取归属，确保中途有真实的交错。
            gates[label].set()
            await gates[other].wait()
            await asyncio.sleep(0)
            seen[f"{label}_browser"] = browser._current_device_project()
            seen[f"{label}_locator"] = get_project_locator().get("id", "")
            return {"ok": True}

        set_tool_context(project_locator=loc)
        await apply_device_binding(loc)
        agent = SubAgent(
            name=f"sub-{label}",
            description="device binding test",
            system_prompt="You are a helper.",
            gateway=SimpleNamespace(chat_stream=chat_stream),  # type: ignore[arg-type]
            tool_executor=tool_executor,
        )
        result = await agent.run("use the browser", context={"session_id": f"sess-{label}"})
        assert result.success is True
        # 子代理执行完（内部 set_tool_context 只合并三个身份键）后父任务绑定仍在。
        seen[f"{label}_after"] = browser._current_device_project()

    await asyncio.gather(worker("a", loc_a), worker("b", loc_b))
    assert seen == {
        "a_browser": "proj-a",
        "a_locator": "proj-a",
        "a_after": "proj-a",
        "b_browser": "proj-b",
        "b_locator": "proj-b",
        "b_after": "proj-b",
    }
