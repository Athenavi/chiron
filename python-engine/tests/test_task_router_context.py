"""TaskRouter 子任务必须继承父工具上下文，且并行/直接调用不污染调用方。

统一链路（submit_task）在调用 route_task 前把 session / user / 项目身份 /
plugin_names 写进工具上下文。子任务执行器若用空 session / ``task_<trace>`` 直接
覆盖，或执行完不恢复快照，会出现：

  · 工具看到的 session 不是真实会话（记录 / 副作用挂错会话）；
  · client 项目的设备绑定与插件范围丢失（浏览器/cua 回落服务端或选错工具）。
"""

from __future__ import annotations

import asyncio
from typing import Any

import pytest

from app.core.capabilities import (
    Capability,
    CapabilityParam,
    CapabilityResult,
    CapabilityType,
    WorkstationType,
)
from app.core.task_router import SubTask, TaskRouter
from app.tools.context import (
    get_all,
    get_plugin_names,
    get_project_locator,
    get_tenant_id_int,
    get_tool_context,
    restore_context,
    set_tool_context,
)


@pytest.fixture(autouse=True)
def _isolate_context(monkeypatch):
    """隔离工具上下文并屏蔽 span 落库（Redis 不属于本组单测）。"""

    async def _noop(*args: Any, **kwargs: Any) -> None:
        return None

    monkeypatch.setattr("app.trace.record_span", _noop)
    prev = get_all()
    restore_context({})
    yield
    restore_context(prev)


class _FakeRegistry:
    def __init__(self, cap: Capability) -> None:
        self._cap = cap

    async def get_by_id(
            self, capability_id: str, tenant_id: int = 0
    ) -> Capability | None:
        return self._cap if capability_id == self._cap.capability_id else None


def _snapshot() -> dict[str, Any]:
    return {
        "session_id": get_tool_context("session_id", ""),
        "user_id": get_tool_context("user_id", ""),
        "tenant_int": get_tenant_id_int(),
        "locator": get_project_locator(),
        "project_root": get_tool_context("project_root", ""),
        "project": get_tool_context("project", ""),
        "plugin_names": list(get_plugin_names()),
    }


def _make_cap(seen: dict[str, dict[str, Any]]) -> Capability:
    async def _executor(**kwargs: Any) -> dict[str, Any]:
        seen[str(kwargs.get("tag", ""))] = _snapshot()
        return {"reply": "ok"}

    return Capability(
        capability_id="agent:probe",
        name="probe",
        description="test capability",
        workstation_type=WorkstationType.AGENT,
        capability_type=CapabilityType.SERVICE,
        input_schema=[
            CapabilityParam(name="task", type="string", description="任务描述", required=True),
            CapabilityParam(name="tag", type="string", description="tag", required=True),
        ],
        output_schema=CapabilityResult(fields=["reply"]),
        tags=["probe"],
        _executor=_executor,
    )


def _subtask(cap: Capability, *, tag: str, subtask_id: str = "sub_0") -> SubTask:
    return SubTask(
        subtask_id=subtask_id,
        description="检查上下文",
        capability_id=cap.capability_id,
        parameters={"task": "检查上下文", "tag": tag},
    )


async def test_execute_single_task_inherits_parent_context_and_restores():
    seen: dict[str, dict[str, Any]] = {}
    cap = _make_cap(seen)
    locator = {"id": "proj-1", "provider": "client", "device_id": "dev-1"}
    set_tool_context(
        session_id="sess-parent",
        user_id="user-parent",
        tenant_id=5,
        project_locator=locator,
        project_root="/mirror/proj-1",
        project="proj-1",
        plugin_names=["p1"],
    )
    router = TaskRouter()
    router.registry = _FakeRegistry(cap)  # type: ignore[assignment]
    result = await router._execute_single_task(
        _subtask(cap, tag="one"),
        tenant_id=7,
        trace_id="trace-1",
        completed_tasks={},
    )
    assert result.status == "completed", result.error
    assert seen["one"] == {
        "session_id": "sess-parent",
        "user_id": "user-parent",
        "tenant_int": 7,
        "locator": locator,
        "project_root": "/mirror/proj-1",
        "project": "proj-1",
        "plugin_names": ["p1"],
    }
    # 结束后必须恢复调用方快照：session 不被改成 task_*，tenant_id 回到调用方值。
    after = _snapshot()
    assert after["session_id"] == "sess-parent"
    assert after["tenant_int"] == 5
    assert after["locator"] == locator
    assert after["plugin_names"] == ["p1"]


async def test_execute_single_task_falls_back_to_task_session_without_parent():
    seen: dict[str, dict[str, Any]] = {}
    cap = _make_cap(seen)
    router = TaskRouter()
    router.registry = _FakeRegistry(cap)  # type: ignore[assignment]

    with_trace = await router._execute_single_task(
        _subtask(cap, tag="trace"),
        tenant_id=3,
        trace_id="trace-9",
        completed_tasks={},
    )
    assert with_trace.status == "completed", with_trace.error
    assert seen["trace"]["session_id"] == "task_trace-9"

    no_trace = await router._execute_single_task(
        _subtask(cap, tag="sub"), tenant_id=3, trace_id="", completed_tasks={}
    )
    assert no_trace.status == "completed", no_trace.error
    assert seen["sub"]["session_id"] == "sub_0"


async def test_concurrent_execute_single_task_keeps_contexts_isolated():
    seen: dict[str, dict[str, Any]] = {}
    cap = _make_cap(seen)
    router = TaskRouter()
    router.registry = _FakeRegistry(cap)  # type: ignore[assignment]

    async def run_one(idx: int) -> str:
        locator = {"id": f"proj-{idx}", "provider": "client", "device_id": f"dev-{idx}"}
        set_tool_context(
            session_id=f"sess-{idx}",
            user_id=f"user-{idx}",
            tenant_id=idx + 1,
            project_locator=locator,
            project_root=f"/mirror/{idx}",
            project=f"proj-{idx}",
            plugin_names=[f"p{idx}"],
        )
        # 交错两个并行子任务：一个先让出，另一个先进入 _execute_single_task。
        await asyncio.sleep(0.02 if idx == 0 else 0)
        result = await router._execute_single_task(
            _subtask(cap, tag=str(idx), subtask_id=f"sub_{idx}"),
            tenant_id=idx + 1,
            trace_id=f"trace-{idx}",
            completed_tasks={},
        )
        assert result.status == "completed", result.error
        assert get_tool_context("session_id") == f"sess-{idx}"
        assert get_project_locator()["id"] == f"proj-{idx}"
        return str(get_tool_context("session_id"))

    outer = float(get_tenant_id_int())
    results = await asyncio.gather(run_one(0), run_one(1))
    assert results == ["sess-0", "sess-1"]
    for idx in (0, 1):
        snap = seen[str(idx)]
        assert snap["session_id"] == f"sess-{idx}"
        assert snap["user_id"] == f"user-{idx}"
        assert snap["tenant_int"] == idx + 1
        assert snap["locator"] == {
            "id": f"proj-{idx}",
            "provider": "client",
            "device_id": f"dev-{idx}",
        }
        assert snap["project_root"] == f"/mirror/{idx}"
        assert snap["project"] == f"proj-{idx}"
        assert snap["plugin_names"] == [f"p{idx}"]
    assert get_tool_context("session_id", "") == ""
    assert float(get_tenant_id_int()) == outer
