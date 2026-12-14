"""plan-mode 只读门：planning 阶段禁写、yolo 不得覆盖、未知阶段 fail-closed。

门的位置很关键：它插在**模式判定之前**（`ToolGuard.evaluate` 的第 3.5 步）。
若哪天有人把它挪到 mode 判定之后，`yolo` 就会把 block 降级成 allow，
"先出计划再动手"的产品约束只需一次请求就失效 —— 本文件守着这条线。
"""

from __future__ import annotations

import pytest

from app.agent.guards import (
    PLAN_PHASE_AWAITING_APPROVAL,
    PLAN_PHASE_DONE,
    PLAN_PHASE_EXECUTING,
    PLAN_PHASE_PLANNING,
    SESSION_MODE_ASK,
    SESSION_MODE_AUTO,
    SESSION_MODE_YOLO,
    ToolGuard,
    resolve_plan_epoch,
    resolve_plan_phase,
)

#: 各动作级别各取一个代表工具（read 之外）。
_STATE_CHANGING = [
    ("write_file", {"path": "src/a.py", "content": "x = 1"}),
    ("edit_file", {"path": "src/a.py", "old": "a", "new": "b"}),
    ("delete_file", {"path": "src/a.py"}),
    ("web_fetch", {"url": "https://example.com/doc"}),
]


def _evaluate(tool, args=None, mode=SESSION_MODE_YOLO, phase=PLAN_PHASE_PLANNING):
    return ToolGuard().evaluate(tool, args or {}, mode, phase)


class TestResolvePlanPhase:
    def test_empty_means_not_a_plan_session(self):
        # 空值必须放行：绝大多数对话没有计划阶段，把空当 planning 会让所有人一提交就被禁写。
        assert resolve_plan_phase(None) == ""
        assert resolve_plan_phase("") == ""

    @pytest.mark.parametrize(
        "phase",
        [
            PLAN_PHASE_PLANNING,
            PLAN_PHASE_AWAITING_APPROVAL,
            PLAN_PHASE_EXECUTING,
            PLAN_PHASE_DONE,
        ],
    )
    def test_valid_phases_pass_through(self, phase):
        assert resolve_plan_phase(phase) == phase

    @pytest.mark.parametrize("raw", ["bogus", "PLANNING", 123, True, ["planning"]])
    def test_unknown_value_fails_closed_to_planning(self, raw):
        # 认不出的值不是"没选"，而是"给了个不认识的东西" ⇒ 按最严阶段处理。
        assert resolve_plan_phase(raw) == PLAN_PHASE_PLANNING


class TestResolvePlanEpoch:
    """执行 epoch 的归一化：认不出一律 0，而 0 永远匹配不上任何已批准计划。"""

    @pytest.mark.parametrize("raw", [None, "", "abc", 0, -1, -5, 1.5, [], {}, True, False])
    def test_unusable_values_become_zero(self, raw):
        # 关键不变量：这些值**不能**被"修正"成 1（比如收缩到"第一版"）——
        # 那会让一个没有凭据的回合恰好通过第一版计划的校验。
        assert resolve_plan_epoch(raw) == 0

    @pytest.mark.parametrize("raw,expected", [(1, 1), (7, 7), ("3", 3), (" 12 ", 12)])
    def test_positive_values_pass_through(self, raw, expected):
        assert resolve_plan_epoch(raw) == expected


class TestPlanningGate:
    @pytest.mark.parametrize("tool,args", _STATE_CHANGING)
    def test_state_changing_tools_blocked(self, tool, args):
        v = _evaluate(tool, args)
        assert v.action == "block"
        assert "planning" in v.reason

    def test_read_tool_passes(self):
        v = _evaluate("read_file", {"path": "src/a.py"})
        assert v.action == "allow"

    def test_todo_write_passes(self):
        # 只改本轮清单、不碰文件也不触外网，计划阶段恰是最需要它的动作。
        v = _evaluate("todo_write", {"todos": "[]"})
        assert v.action == "allow"

    @pytest.mark.parametrize("mode", [SESSION_MODE_YOLO, SESSION_MODE_ASK, SESSION_MODE_AUTO])
    def test_mode_never_overrides_the_gate(self, mode):
        # 核心不变量：yolo 只关"要不要问用户"，不能关"这个阶段不许改"。
        for tool, args in _STATE_CHANGING:
            assert _evaluate(tool, args, mode=mode).action == "block"

    def test_unknown_phase_behaves_like_planning(self):
        v = _evaluate("write_file", {"path": "src/a.py", "content": "x"}, phase="weird")
        assert v.action == "block"

    def test_no_phase_keeps_normal_behavior(self):
        # 普通对话不能被误伤：空 phase + yolo 仍应放行写入。
        assert _evaluate("write_file", {"path": "src/a.py", "content": "x"}, phase="").action == "allow"

    def test_executing_phase_allows_writes(self):
        v = _evaluate("write_file", {"path": "src/a.py", "content": "x"}, phase=PLAN_PHASE_EXECUTING)
        assert v.action == "allow"

    def test_awaiting_approval_also_allows_reads(self):
        # 审批中仍可继续读代码，否则用户看不到计划依据什么。
        v = _evaluate("read_file", {"path": "src/a.py"}, phase=PLAN_PHASE_AWAITING_APPROVAL)
        assert v.action == "allow"
