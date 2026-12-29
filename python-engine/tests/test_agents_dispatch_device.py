"""回归：/v1/agents/dispatch 也必须绑定项目/设备上下文。

远程连接下的 client 项目，``browser_*`` 与 ``cua-driver_*`` 只能在用户桌面执行。
``/v1/agents/dispatch`` 是请求级旁路（不走 ``AgentRuntime.run`` /
``unified_executor.submit_task``）：此前既不设置工具上下文，也不调用
``apply_device_binding`` —— 这条路径上的 client 项目工具会落到服务端本地实现。
"""

from __future__ import annotations

from types import SimpleNamespace
from unittest.mock import patch

import pytest

import app.main  # noqa: F401 — 初始化 app 包，避免循环导入
from app.api.agents import AgentDispatchRequest, dispatch_agent
from app.tools import browser, cua_device
from app.tools.context import get_all, get_project_locator, set_tool_context


class _FakeGateway:
    """占位 gateway —— SubAgent.run 被 mock，只需要它是普通对象。"""


def _result() -> SimpleNamespace:
    return SimpleNamespace(
        success=True,
        output="ok",
        error="",
        tool_calls=[],
        token_usage={},
        duration=0.1,
    )


@pytest.fixture(autouse=True)
def _clean_device_state():
    set_tool_context(project_locator={}, project_root="", project="", plugin_names=[])
    browser.set_device_project("")
    cua_device.reset_device_cua_state()
    yield
    set_tool_context(project_locator={}, project_root="", project="", plugin_names=[])
    browser.set_device_project("")
    cua_device.reset_device_cua_state()


async def test_dispatch_binds_client_project_to_device(monkeypatch):
    cua_seen: list[dict] = []
    captured: dict = {}
    locator = {"id": "proj-client-1", "provider": "client", "device_id": "dev-1"}

    async def fake_ensure(item):
        cua_seen.append(dict(item))
        return True

    async def fake_run(self, task, context=None, tenant_id=""):
        captured["locator"] = get_project_locator()
        captured["tool_ctx"] = get_all()
        captured["run_context"] = dict(context or {})
        captured["browser_project"] = browser._current_device_project()
        return _result()

    monkeypatch.setattr(cua_device, "ensure_device_cua_tools", fake_ensure)
    with patch("app.main._gateway", _FakeGateway()):
        with patch("app.agent.multi_agent.SubAgent.run", fake_run):
            result = await dispatch_agent(
                AgentDispatchRequest(
                    task="打开浏览器看首页",
                    system_prompt="You are a helper.",
                    tenant_id=7,
                    user_id="user-1",
                    session_id="sess-1",
                    context={
                        "project_locator": locator,
                        "root_path": "/mirror/proj-client-1",
                        "project": "proj-client-1",
                        "plugin_names": ["p1"],
                    },
                )
            )

    assert result["success"] is True
    assert cua_seen == [locator]
    assert captured["locator"] == locator
    assert captured["browser_project"] == "proj-client-1"
    assert captured["tool_ctx"]["project_root"] == "/mirror/proj-client-1"
    assert captured["tool_ctx"]["project"] == "proj-client-1"
    assert captured["tool_ctx"]["plugin_names"] == ["p1"]
    assert captured["tool_ctx"]["session_id"] == "sess-1"
    assert captured["tool_ctx"]["user_id"] == "user-1"
    assert captured["run_context"]["project_locator"] == locator
    assert captured["run_context"]["session_id"] == "sess-1"
    assert captured["run_context"]["user_id"] == "user-1"


async def test_dispatch_server_project_does_not_use_device_browser(monkeypatch):
    browser.set_device_project("stale-project", "client")
    captured: dict = {}

    async def fake_ensure(item):
        return False

    async def fake_run(self, task, context=None, tenant_id=""):
        captured["browser_project"] = browser._current_device_project()
        captured["locator"] = get_project_locator()
        return _result()

    monkeypatch.setattr(cua_device, "ensure_device_cua_tools", fake_ensure)
    with patch("app.main._gateway", _FakeGateway()):
        with patch("app.agent.multi_agent.SubAgent.run", fake_run):
            result = await dispatch_agent(
                AgentDispatchRequest(
                    task="在服务端处理",
                    system_prompt="You are a helper.",
                    tenant_id=7,
                    user_id="user-1",
                    context={"project_locator": {"id": "srv-1", "provider": "server"}},
                )
            )

    assert result["success"] is True
    assert captured["locator"] == {"id": "srv-1", "provider": "server"}
    assert captured["browser_project"] == ""
    # 派发结束恢复：旧绑定不得残留到同一上下文的后续调用。
    assert browser._current_device_project() == ""
    assert get_project_locator() == {}


async def test_dispatch_restores_previous_tool_context(monkeypatch):
    previous = {"id": "prev-project", "provider": "client", "device_id": "dev-prev"}
    set_tool_context(project_locator=previous, project_root="/prev", project="prev-project")

    async def fake_ensure(item):
        return True

    async def fake_run(self, task, context=None, tenant_id=""):
        assert get_project_locator() == {
            "id": "new-project",
            "provider": "client",
            "device_id": "dev-new",
        }
        assert browser._current_device_project() == "new-project"
        return _result()

    monkeypatch.setattr(cua_device, "ensure_device_cua_tools", fake_ensure)
    with patch("app.main._gateway", _FakeGateway()):
        with patch("app.agent.multi_agent.SubAgent.run", fake_run):
            result = await dispatch_agent(
                AgentDispatchRequest(
                    task="切换项目",
                    system_prompt="You are a helper.",
                    tenant_id=7,
                    user_id="user-1",
                    context={
                        "project_locator": {
                            "id": "new-project",
                            "provider": "client",
                            "device_id": "dev-new",
                        }
                    },
                )
            )

    assert result["success"] is True
    assert get_project_locator() == previous
    assert get_all().get("project_root") == "/prev"
    assert browser._current_device_project() == "prev-project"


async def test_dispatch_subagent_uses_guard_chain_executor(monkeypatch):
    """派发出的子代理必须走 guard 链执行器，且继承会话身份。"""
    captured: dict = {}

    async def fake_guarded(runtime, tool_call, task, *, allow_approval=True):
        captured["tool_call"] = tool_call
        captured["task"] = task
        captured["allow_approval"] = allow_approval
        return {"ok": True}, None

    monkeypatch.setattr("app.agent.tool_execution.guarded_execute_tool", fake_guarded)

    async def fake_ensure(item):
        return True

    async def fake_run(self, task, context=None, tenant_id=""):
        assert self._tool_executor is not None
        captured["result"] = await self._tool_executor(
            {"name": "demo_tool", "arguments": {"x": 1}}
        )
        return _result()

    monkeypatch.setattr(cua_device, "ensure_device_cua_tools", fake_ensure)
    with patch("app.main._gateway", _FakeGateway()):
        with patch("app.agent.multi_agent.SubAgent.run", fake_run):
            result = await dispatch_agent(
                AgentDispatchRequest(
                    task="调用工具",
                    system_prompt="You are a helper.",
                    tenant_id=7,
                    user_id="user-1",
                    session_id="sess-1",
                    context={
                        "project_locator": {
                            "id": "proj-1",
                            "provider": "client",
                            "device_id": "dev-1",
                        }
                    },
                )
            )

    assert result["success"] is True
    assert captured["result"] == {"ok": True, "tool": "demo_tool"}
    assert captured["tool_call"] == {"name": "demo_tool", "arguments": {"x": 1}}
    assert captured["allow_approval"] is False
    assert captured["task"].tenant_id == 7
    assert captured["task"].user_id == "user-1"
    assert captured["task"].session_id == "sess-1"
