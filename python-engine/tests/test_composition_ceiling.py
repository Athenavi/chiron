"""K4：组合解析后的工具面是硬上限。

两处收口点：
1. ``_get_core_tools``：按需激活（``tool_search``）集合与组合上限取交集，
   平台交互工具 ``tool_search`` / ``ask_user`` 固定附加；
2. ``tool_search``：只在组合上限（+ 平台工具）内检索与激活，不暴露组合外工具。

没有组合生效（上限为 ``None``）时保持历史行为不变。
"""

from __future__ import annotations

import asyncio
from types import SimpleNamespace
from typing import Any

import app.tools  # noqa: F401 — 触发内置工具注册
from app.agent.modes import get_mode_config
from app.agent.runtime import AgentRuntime
from app.composition.admission import WORKBENCH_KEY, admit_task_mode_cfg
from app.config import settings
from app.tools.context import get_all, get_tool_ceiling, restore_context, set_tool_context
from app.tools.tool_search import tool_search


def _tool_names(tools: list[dict[str, Any]] | None) -> set[str]:
    return {t["function"]["name"] for t in (tools or [])}


def test_no_ceiling_keeps_legacy_activation():
    before = get_all()
    try:
        set_tool_context(activated_tools={"glob_files"}, composition_tool_ceiling=None)
        runtime = AgentRuntime(gateway=None)
        names = _tool_names(runtime._get_core_tools(get_mode_config("normal")))
        assert "glob_files" in names
    finally:
        restore_context(before)


def test_ceiling_blocks_activation_outside_composition():
    before = get_all()
    try:
        set_tool_context(
            activated_tools={"glob_files"},
            composition_tool_ceiling=frozenset({"read_file"}),
        )
        runtime = AgentRuntime(gateway=None)
        names = _tool_names(runtime._get_core_tools(get_mode_config("normal")))
        assert "glob_files" not in names
        assert {"read_file", "tool_search", "ask_user"} <= names
    finally:
        restore_context(before)


def test_tool_search_only_sees_tools_within_ceiling():
    before = get_all()
    try:
        set_tool_context(
            activated_tools=set(),
            composition_tool_ceiling=frozenset({"read_file"}),
        )
        narrow = asyncio.run(tool_search(query="", limit=20))
        assert set(narrow["activated"]) <= {"read_file", "ask_user"}
        assert "glob_files" not in narrow["activated"]
        assert all(m["name"] in {"read_file", "ask_user"} for m in narrow["matches"])

        set_tool_context(activated_tools=set(), composition_tool_ceiling=None)
        wide = asyncio.run(tool_search(query="glob_files", limit=20))
        assert "glob_files" in wide["activated"]
    finally:
        restore_context(before)


def test_ceiling_is_replaced_and_cleared_across_turns():
    """跨轮清理：每轮 runtime 都会显式写本轮的 ceiling（无组合时写 None）。"""
    before = get_all()
    try:
        set_tool_context(activated_tools=set(), composition_tool_ceiling=frozenset({"read_file"}))
        assert get_tool_ceiling() == frozenset({"read_file"})
        runtime = AgentRuntime(gateway=None)
        narrow = _tool_names(runtime._get_core_tools(get_mode_config("normal")))
        assert "glob_files" not in narrow

        set_tool_context(activated_tools={"glob_files"}, composition_tool_ceiling=None)
        assert get_tool_ceiling() is None
        wide = _tool_names(runtime._get_core_tools(get_mode_config("normal")))
        assert "glob_files" in wide
    finally:
        restore_context(before)


def test_admission_snapshot_is_frozen_for_the_turn(monkeypatch):
    """步级冻结：准入后传入的 ceiling 是回合内硬上限，回合中改选只影响下一轮。"""
    monkeypatch.setattr(settings, "composition_switch_enabled", True)
    task = SimpleNamespace(
        id="t-freeze",
        llm_config={"mode": "normal"},
        workbench_context={WORKBENCH_KEY: {"id": "standard"}},
    )
    admission = admit_task_mode_cfg(task)
    assert admission.ok and admission.composition is not None
    frozen = frozenset(admission.composition.tools)
    before = get_all()
    try:
        set_tool_context(activated_tools=set(), composition_tool_ceiling=frozen)
        # 回合进行中会话被改选为更宽的 code：本回合上限仍是快照时的 standard。
        task.workbench_context = {WORKBENCH_KEY: {"id": "code"}}
        runtime = AgentRuntime(gateway=None)
        names = _tool_names(runtime._get_core_tools(get_mode_config("normal")))
        assert "run_code" not in names
        assert "edit_file" not in names

        # 下一轮重新准入才会采用新快照。
        next_admission = admit_task_mode_cfg(task)
        assert next_admission.ok and next_admission.composition is not None
        assert "run_code" in next_admission.composition.tools
        assert "edit_file" in next_admission.composition.tools
    finally:
        restore_context(before)
