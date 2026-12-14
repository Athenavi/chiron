"""Tests for app.agent.runtime — message compression helpers.

Regression: _snip_tool_results used to wrap tool-result text in {"data": ...}
and re-serialize it, corrupting the JSON format of the message content sent
back to the LLM (double-escaped). It must truncate the plain text directly.
"""
from __future__ import annotations

import json
from pathlib import Path
from unittest.mock import MagicMock

import pytest

from app.agent.modes import AgentMode, ModeConfig
from app.agent.runtime import (
    MAX_MESSAGES,
    TOOL_RESULT_MAX_CHARS,
    TOOL_RESULT_TAIL,
    AgentRuntime,
    AgentTask,
    CompactionConfig,
    _compact_messages,
    _ensure_valid_tool_sequence,
    _prune_messages,
    _snip_tool_results,
    _truncate_text,
    _truncate_tool_result,
)
from app.gateway.provider import ChatResponse
from app.session_store import SessionStore


@pytest.fixture(autouse=True)
def _stub_tool_broker(monkeypatch):
    """模块级桩掉 Tool Broker 授权（见 app/tools/broker.py）。

    真实实现会 HTTP 到网关拿授权，而这里测的是栅栏 / 审批路径本身。不桩掉的话，
    **fail-closed** 语义 —— "拿不到服务端授权就拒绝执行危险工具" —— 会让所有涉及
    run_code / shell_exec 的用例失败。那是刻意的生产行为，不是缺陷。
    """

    async def _allow(*_args, **_kwargs):
        return {
            "allowed": True,
            "level": "delete",
            "requires_user_approval": True,
            "requires_second_check": True,
        }

    monkeypatch.setattr("app.tools.broker.authorize", _allow)


class TestTruncateText:
    def test_short_text_unchanged(self):
        text = "short"
        assert _truncate_text(text) == text

    def test_long_text_keeps_head_and_tail(self):
        # 长度随常量缩放，避免调参（如 8K→16K）导致测试静默失效
        text = "a" * 100 + "B" * TOOL_RESULT_MAX_CHARS + "c" * 100
        truncated = _truncate_text(text)
        assert len(truncated) <= TOOL_RESULT_MAX_CHARS
        assert truncated.startswith("a" * 100)
        assert truncated.endswith("c" * 100)
        assert "(truncated" in truncated

    def test_truncate_tool_result_reuses_text_logic(self):
        result = {"data": "x" * 5000}
        truncated = _truncate_tool_result(result)
        assert truncated.startswith('{"data": "xxx')  # keeps original JSON shape


class TestToolSequenceRepair:
    """回归：assistant(tool_calls) 部分配对（中断/审批等待）会触发 API 400，
    必须在恢复时从未配对 id 中移除缺失的 tool_calls。"""

    def _tc(self, cid: str, name: str = "read_file"):
        return {"id": cid, "name": name, "arguments": "{}"}

    def test_full_pairing_unchanged(self):
        msgs = [
            {"role": "assistant", "content": "", "tool_calls": [self._tc("c1"), self._tc("c2")]},
            {"role": "tool", "tool_call_id": "c1", "content": "r1"},
            {"role": "tool", "tool_call_id": "c2", "content": "r2"},
        ]
        out = _ensure_valid_tool_sequence(msgs)
        assert out == msgs  # 完整配对原样保留

    def test_partial_pairing_drops_unmatched(self):
        """回归：assistant([c1,c2]) 只有 tool(c1)（c2 中断丢失）→ 移除 c2。"""
        msgs = [
            {"role": "assistant", "content": "调用工具", "tool_calls": [self._tc("c1"), self._tc("c2")]},
            {"role": "tool", "tool_call_id": "c1", "content": "r1"},
            {"role": "user", "content": "继续"},
        ]
        out = _ensure_valid_tool_sequence(msgs)
        asst = next(m for m in out if m.get("role") == "assistant")
        assert asst["tool_calls"] == [self._tc("c1")]
        assert asst["content"] == "调用工具"  # 文本保留
        assert len(out) == 3  # user 消息保留

    def test_zero_pairing_clears_all(self):
        """assistant 带 tool_calls 但无任何 tool 结果 → 全部移除（保留 content）。"""
        msgs = [
            {"role": "assistant", "content": "我尝试调用但被中断", "tool_calls": [self._tc("c1")]},
            {"role": "user", "content": "继续"},
        ]
        out = _ensure_valid_tool_sequence(msgs)
        asst = next(m for m in out if m.get("role") == "assistant")
        assert asst.get("tool_calls") == []
        assert "我尝试调用但被中断" in asst["content"]

    def test_orphan_tool_dropped(self):
        """孤立 tool 消息（无前导 assistant）→ 删除（原行为保留）。"""
        msgs = [{"role": "tool", "tool_call_id": "c9", "content": "x"}]
        assert _ensure_valid_tool_sequence(msgs) == []


class TestCompactionConfig:
    """SaaS：截断策略可配置（strategy/阈值/大小由租户或模式确认）。"""

    def _long_tool_msgs(self, n: int = 12) -> list[dict]:
        """真实 OpenAI 交错格式：assistant(tool_calls) 紧跟 tool 结果。"""
        msgs: list[dict] = []
        for i in range(n):
            msgs.append({"role": "assistant", "content": None,
                         "tool_calls": [{"id": f"c{i}", "type": "function",
                                         "function": {"name": "read_file", "arguments": "{}"}}]})
            msgs.append({"role": "tool", "tool_call_id": f"c{i}", "content": "x" * 2000})
        return msgs

    def test_auto_does_not_prune_well_below_window(self):
        """消息条数不再是常态触发点。

        回归：`MAX_MESSAGES` 曾是 16，而一次工具回合天然产出 2 条
        （assistant(tool_calls) + tool 结果）—— "读几个文件 + 跑一次测试"就突破上限，
        压缩在**远未接近窗口**时反复触发，用户感受就是"对话频繁被压缩、上下文总是丢"。
        预算轴必须是 token；条数只在异常形状下兜底。
        """
        msgs = self._long_tool_msgs(20)  # 40 条，合计约 24K 字符
        cfg = CompactionConfig(max_context_tokens=200_000)
        assert _compact_messages(msgs, cfg) == msgs

    def test_auto_still_prunes_at_token_threshold(self):
        """放宽条数上限不能变成"永不压缩"：接近窗口时仍按 token 阈值裁剪。"""
        msgs = self._long_tool_msgs(20)
        cfg = CompactionConfig(max_context_tokens=8_000)
        out = _compact_messages(msgs, cfg)
        assert len(out) < len(msgs)

    def test_prune_tail_budget_follows_window_not_count(self):
        """原样尾部按窗口比例给预算（对齐 Reasonix 的 recentTailBudgetRatio）。

        条数相同而体积差两个数量级时，只按条数裁剪要么裁得太狠、要么根本没让出空间。
        """
        msgs: list[dict] = []
        for i in range(30):
            msgs.append({"role": "assistant", "content": None,
                         "tool_calls": [{"id": f"c{i}", "type": "function",
                                         "function": {"name": "read_file", "arguments": "{}"}}]})
            msgs.append({"role": "tool", "tool_call_id": f"c{i}", "content": "x" * 5000})
        out = _prune_messages(msgs, CompactionConfig(
            strategy="prune", max_messages=200, max_context_tokens=200_000))
        # 尾部预算 = 200K × 10% = 20K tokens ≈ 80K 字符，远小于 150K 总字符
        assert 2 < len(out) < len(msgs)
        # 保留的必须是**最近的**那些（尾部对齐当前回合）
        assert out[-1]["tool_call_id"] == "c29"

    def test_strategy_none_keeps_all(self):
        msgs = self._long_tool_msgs(12)
        cfg = CompactionConfig(strategy="none", max_messages=4)
        assert _compact_messages(msgs, cfg) == msgs

    def test_strategy_prune_respects_max_messages(self):
        msgs = self._long_tool_msgs(12)
        cfg = CompactionConfig(strategy="prune", max_messages=6)
        out = _compact_messages(msgs, cfg)
        # 预算内消息 + 配对补齐 + **两条**通知：裁剪提示（含 ref 契约）与恢复简报
        # （用户要求 / 已用工具 / 上一轮结论）。后者是新增的接续上下文，不是正文，
        # 因此不计入 `max_messages` —— 但必须显式写进断言，免得下次又靠"多 1 条"蒙过去。
        assert len(out) <= 6 + 1 + 2
        brief = [m for m in out if "接续工作" in str(m.get("content") or "")]
        assert len(brief) == 1, "被裁掉的内容应留下一条恢复简报"

    def test_strategy_snipe_only_truncates_tool_results(self):
        msgs = self._long_tool_msgs(3)
        cfg = CompactionConfig(strategy="snipe", tool_result_max_chars=500, tool_result_head=100, tool_result_tail=50)
        out = _compact_messages(msgs, cfg)
        assert len(out) == len(msgs)  # 消息数不变
        for m in out:
            if m.get("role") == "tool":
                assert "(truncated" in m["content"]  # 长结果被截断

    def test_custom_tool_result_budget_applied(self):
        """自定义截断大小生效（deepseek retainTokens 语义的近似）。"""
        result = {"data": "x" * 3000}
        cfg = CompactionConfig(tool_result_max_chars=400, tool_result_head=100, tool_result_tail=50)
        truncated = _truncate_tool_result(result, cfg)
        assert "(truncated" in truncated

    def test_auto_uses_default_thresholds(self):
        """auto 策略默认行为与旧逻辑一致（阈值 0.8 prune / 0.6 snipe）。"""
        msgs = self._long_tool_msgs(3)
        out = _compact_messages(msgs)  # 无 cfg → 默认
        assert isinstance(out, list) and len(out) <= len(msgs)


class TestPruneMessages:
    def test_prune_keeps_recent_tool_result_content(self):
        # Regression: prune used to replace every tool result with the
        # placeholder "[tool_result:compressed]", so the agent lost all
        # tool-output context mid-task and got stuck.
        msgs = [
            {"role": "system", "content": "sys"},
            {"role": "user", "content": "u"},
            {"role": "assistant", "content": "", "tool_calls": [{"id": "c1", "function": {"name": "x"}}]},
            {"role": "tool", "tool_call_id": "c1", "content": "data-" + "v" * 5000},
        ]
        for _ in range(3):  # push total over MAX_MESSAGES
            msgs += [
                {"role": "assistant", "content": "next", "tool_calls": [{"id": f"c{_}", "function": {"name": "x"}}]},
                {"role": "tool", "tool_call_id": f"c{_}", "content": "step-" + "w" * 5000},
            ]
        out = _prune_messages(msgs)
        joined = "".join(m.get("content", "") for m in out)
        # No placeholder anywhere
        assert "[tool_result:compressed]" not in joined
        # Recent tool result content survives (head + tail)
        assert joined.count("step-") >= 1
        # Pairing integrity: every tool msg is preceded by an assistant with tool_calls
        last_tc = False
        for m in out:
            if m.get("role") == "tool":
                assert last_tc, "orphan tool message after prune"
            last_tc = m.get("role") == "assistant" and bool(m.get("tool_calls"))
        # Budget respected — allow +1 for pairing-integrity protection
        # (never cut an assistant(tool_calls)↔tool pair, which would orphan
        # the tool message and lose the result entirely)
        assert len(out) <= MAX_MESSAGES + 1

    def test_prune_short_tool_result_kept_verbatim(self):
        msgs = [
            {"role": "system", "content": "sys"},
            {"role": "user", "content": "u"},
            {"role": "assistant", "content": "", "tool_calls": [{"id": "c1", "function": {"name": "x"}}]},
            {"role": "tool", "tool_call_id": "c1", "content": '{"ok": true}'},
        ]
        out = _prune_messages(msgs)
        assert any(m.get("content") == '{"ok": true}' for m in out)

    def test_prune_pairing_survives_interleaved_plain_assistant(self):
        # Regression: cutting inside a tool exchange can leave an orphan tool
        # msg preceded only by a plain assistant (no tool_calls); the tool result
        # then gets dropped before the LLM call.
        msgs = [
            {"role": "system", "content": "sys"},
            {"role": "user", "content": "u"},
            {"role": "assistant", "content": "", "tool_calls": [{"id": "c1", "function": {"name": "x"}}]},
            {"role": "tool", "tool_call_id": "c1", "content": "r1-" + "v" * 5000},
            {"role": "assistant", "content": "plain note"},
            {"role": "assistant", "content": "", "tool_calls": [{"id": "c2", "function": {"name": "y"}}]},
            {"role": "tool", "tool_call_id": "c2", "content": "r2-" + "w" * 5000},
        ]
        for _ in range(3):
            msgs += [
                {"role": "assistant", "content": "", "tool_calls": [{"id": f"c{_}", "function": {"name": "z"}}]},
                {"role": "tool", "tool_call_id": f"c{_}", "content": "later-" + "q" * 5000},
            ]
        out = _prune_messages(msgs)
        last_tc = False
        for m in out:
            if m.get("role") == "tool":
                assert last_tc, "orphan tool message after prune (interleaved case)"
            last_tc = m.get("role") == "assistant" and bool(m.get("tool_calls"))


class TestSnipToolResults:
    def test_short_tool_content_unchanged(self):
        content = '{"result": "ok"}'
        messages = [{"role": "tool", "tool_call_id": "call_1", "content": content}]
        out = _snip_tool_results(messages)
        assert out[0]["content"] == content

    def test_long_tool_content_is_truncated_not_wrapped(self):
        # Regression: previously became {"data": "{\"result\": ...}"}
        long_json = '{"result": "' + "x" * 5000 + '"}'
        messages = [{"role": "tool", "tool_call_id": "call_1", "content": long_json}]
        out = _snip_tool_results(messages)
        content = out[0]["content"]
        # Must stay plain JSON text of the tool result — not re-wrapped in {"data": ...}
        assert not content.startswith('{"data":')
        # Truncated text must still end with the original tail
        assert content.endswith(long_json[-TOOL_RESULT_TAIL:])

    def test_other_roles_untouched(self):
        messages = [
            {"role": "user", "content": "hi"},
            {"role": "assistant", "content": "hello"},
        ]
        out = _snip_tool_results(messages)
        assert out == messages

    def test_snipped_content_is_still_valid_json_when_within_budget(self):
        # Content slightly over the snip threshold but under the hard max stays intact JSON
        content = '{"result": "' + "y" * (TOOL_RESULT_MAX_CHARS // 2 + 50) + '"}'
        messages = [{"role": "tool", "tool_call_id": "c", "content": content}]
        out = _snip_tool_results(messages)
        assert json.loads(out[0]["content"])["result"] == "y" * (TOOL_RESULT_MAX_CHARS // 2 + 50)


class TestRuntimeModes:
    """模式配置在 runtime 中的落地：工具集过滤 + persona 覆盖 + 压缩开关。"""

    @staticmethod
    def _registered_names() -> set[str]:
        import app.tools.core  # noqa: F401 — 注册真实核心工具
        import app.tools.run_code  # noqa: F401 — 注册 run_code
        from app.tools.registry import registry
        return set(registry.list_names())

    async def _run_and_capture(self, mode: str, system_prompt: str = "默认提示词"):
        assert "read_file" in self._registered_names(), "真实工具未注册"
        calls: list[dict] = []
        gw = MagicMock()

        async def fake_stream(**kwargs):
            calls.append(kwargs)
            yield ChatResponse(content="ok", finish_reason="stop")

        gw.chat_stream = fake_stream
        runtime = AgentRuntime(gateway=gw)
        task = AgentTask(id="t1", tenant_id="t", user_id="u", session_id="",
                         content="hi", system_prompt=system_prompt,
                         llm_config={"mode": mode}, max_turns=2)
        events = [e async for e in runtime.run(task)]
        return calls, events

    @pytest.mark.asyncio
    async def test_normal_mode_exposes_full_core_tools_no_run_code(self):
        calls, events = await self._run_and_capture("normal")
        names = {t["function"]["name"] for t in calls[0]["tools"]}
        assert "read_file" in names and "shell_exec" in names
        assert "run_code" not in names  # extra 工具不暴露
        assert events[-1].type == "done"

    @pytest.mark.asyncio
    async def test_legacy_minimal_mode_maps_to_normal(self):
        # minimal 已移除：旧会话/旧客户端传 "minimal" 时按 normal 执行，
        # 不应因为枚举消失而少工具或替换掉外部 system_prompt。
        calls, events = await self._run_and_capture("minimal", system_prompt="外部默认提示词")
        names = {t["function"]["name"] for t in calls[0]["tools"]}
        assert "read_file" in names and "shell_exec" in names
        assert "delete_file" in names  # normal 的核心工具齐全
        # normal 没有固定 persona：外部 system_prompt 原样保留
        system_msgs = [m for m in calls[0]["messages"] if m.role == "system"]
        assert len(system_msgs) == 1
        # normal 会注入技能目录等上下文，但**不以固定 persona 覆盖**外部提示词。
        assert system_msgs[0].content.startswith("外部默认提示词")
        assert "You are a helpful software engineer assistant." not in system_msgs[0].content

    @pytest.mark.asyncio
    async def test_legacy_ptc_and_creative_modes_fall_back_to_normal(self):
        """PTC / creative 已移除：旧客户端传来的这两个值必须落回常规模式的面。

        run_code 本身仍在注册表里（可由 tool_search 按需激活），只是不再有任何模式
        默认附带它 —— 这里断言的是"模式默认面"，不是"工具不存在"。
        """
        normal_names = {
            t["function"]["name"] for t in (await self._run_and_capture("normal"))[0][0]["tools"]
        }
        for legacy in ("ptc", "creative"):
            calls, events = await self._run_and_capture(legacy)
            names = {t["function"]["name"] for t in calls[0]["tools"]}
            assert names == normal_names, f"{legacy} 未回退到常规模式的默认工具面"
            assert "run_code" not in names
            assert "mode_list" not in names and "mode_edit" not in names
            assert events[-1].type == "done"

    @pytest.mark.asyncio
    async def test_unknown_mode_falls_back_to_normal(self):
        calls, events = await self._run_and_capture("bogus")
        names = {t["function"]["name"] for t in calls[0]["tools"]}
        assert "run_code" not in names
        assert "read_file" in names


class TestContextContinuity:
    """S 修复：上下文丢失 — 首轮中断（SSE 停止）后，第二轮必须从缓存恢复历史。"""

    async def _interrupted_first_turn(self, session_id: str):
        """第一轮：输出 content 后模拟 SSE 中断（async generator 被 aclose）。"""
        from unittest.mock import MagicMock
        gw = MagicMock()
        first_call = True

        async def fake_stream(**kwargs):
            nonlocal first_call
            if first_call:
                first_call = False
                yield ChatResponse(content="我准备写", finish_reason="stop")
            else:
                yield ChatResponse(content="继续中", finish_reason="stop")

        gw.chat_stream = fake_stream
        store = SessionStore(max_sessions=20)
        runtime = AgentRuntime(gateway=gw, session_store=store)
        task1 = AgentTask(id="t1", tenant_id="t", user_id="u", session_id=session_id,
                          content="写一段排序代码", max_turns=2)
        # 只消费第一个事件后立即中断（模拟前端停止/断流）
        gen = runtime.run(task1)
        await gen.__anext__()
        await gen.aclose()  # GeneratorExit → finally 保存缓存
        return runtime

    @pytest.mark.asyncio
    async def test_second_turn_resumes_history_after_interrupt(self):
        """中断后第二轮能看到第一轮的用户消息（缓存 finally 保存生效）。"""
        from unittest.mock import MagicMock
        runtime = await self._interrupted_first_turn("sess-cont-1")
        gw2 = MagicMock()
        captured_messages: list[list[dict]] = []

        async def fake_stream2(**kwargs):
            captured_messages.append(kwargs.get("messages", []))
            yield ChatResponse(content="第二轮回合", finish_reason="stop")

        runtime._gateway = gw2  # 复用同一 runtime（同一缓存路径）
        gw2.chat_stream = fake_stream2
        task2 = AgentTask(id="t2", tenant_id="t", user_id="u", session_id="sess-cont-1",
                          content="继续", max_turns=2)
        _ = [e async for e in runtime.run(task2)]
        # 第二轮请求的 messages 必须包含第一轮的用户消息（上下文未丢）
        assert captured_messages, "第二轮未产生 LLM 请求"
        msgs = captured_messages[0]
        texts = [m.content for m in msgs if m.role == "user"]
        assert any("写一段排序代码" in t for t in texts), f"第一轮用户消息丢失: {texts}"


class TestToolGuardConfirmPath:
    """回归：确认工具必须先 yield approval 事件（前端卡片）再等待用户决定。

    曾经的实现把 ``await`` 放在 ``_guarded_execute_tool`` 内部——事件要等批准
    后才返回，前端永远收不到确认卡片，任务挂起 300 秒超时。
    """

    @staticmethod
    def _tc(cid: str):
        return {"id": cid, "name": "run_code", "arguments": "{}"}

    @pytest.mark.asyncio
    async def test_confirm_emits_event_before_waiting(self):

        runtime = AgentRuntime(gateway=None)
        task = AgentTask(id="t1", tenant_id="t", user_id="u", session_id="",
                         content="hi", max_turns=2)
        # run_code 属于 DANGEROUS_TOOLS → confirm：立即返回 (None, approval_evt)
        tool_result, evt = await runtime._guarded_execute_tool(self._tc("tc1"), task)
        assert tool_result is None, "confirm 分支不得阻塞等待，必须立即返回事件"
        assert evt is not None and evt.type == "approval"
        assert evt.tool_call_id == "tc1"
        assert "tc1" in runtime._pending_approvals, "approval future 未注册"

    @pytest.mark.asyncio
    async def test_confirm_path_records_asked_audit(
        self, tmp_path: Path, monkeypatch: pytest.MonkeyPatch
    ):
        """确认路径必须留 `asked` 记录。

        只记"决定"的话，**"问了但没等到决定"**（等待期间进程被杀、副本被回收、
        连接断开后无人再答）在 `approval_audit.jsonl` 里**完全看不出来** ——
        这正是本轮补上的缺口（见 内部差距分析 的"工具审批 / 权限"一行）。
        """
        from app.agent import approval_audit

        monkeypatch.setattr(approval_audit, "AUDIT_DIR", tmp_path)
        runtime = AgentRuntime(gateway=None)
        task = AgentTask(id="t1", tenant_id="t", user_id="u", session_id="",
                         content="hi", max_turns=2)

        _tool_result, evt = await runtime._guarded_execute_tool(self._tc("tc-ask"), task)
        assert evt is not None and evt.type == "approval"

        path = tmp_path / "approval_audit.jsonl"
        entries = [
            json.loads(line) for line in path.read_text(encoding="utf-8").splitlines() if line
        ]
        asked = [e for e in entries if e.get("event") == "asked"]
        assert asked, f"确认路径没有写 asked 审计：{entries}"
        assert asked[-1]["tool_call_id"] == "tc-ask"
        assert asked[-1]["tool"] == "run_code"

    @pytest.mark.asyncio
    async def test_confirm_then_approve_pairs_asked_and_decided(
        self, tmp_path: Path, monkeypatch: pytest.MonkeyPatch
    ):
        """配对不变式（端到端）：确认 → 批准 ⇒ 流水里 `asked` 与 `decided` **各一条**且同 id。

        * **有 `asked` 没有 `decided`** = 问了但没等到决定（等待期进程被杀 / 副本被回收 /
          连接断开后无人再答）—— 这类记录以前根本不存在，现在可查；
        * **有 `decided` 没有 `asked`** = 决定没有入口留痕（本类缺陷已修）。
        """
        import asyncio as _asyncio

        from app.agent import approval_audit

        monkeypatch.setattr(approval_audit, "AUDIT_DIR", tmp_path)
        runtime = AgentRuntime(gateway=None)
        task = AgentTask(id="t1", tenant_id="t", user_id="u", session_id="",
                         content="hi", max_turns=2)

        _tool_result, evt = await runtime._guarded_execute_tool(self._tc("tc-pair"), task)
        assert evt is not None
        fut = _asyncio.ensure_future(runtime._await_approval(self._tc("tc-pair"), task))
        await _asyncio.sleep(0.05)
        assert await runtime.submit_approval("tc-pair", True) is True
        await _asyncio.wait_for(fut, timeout=5.0)

        path = tmp_path / "approval_audit.jsonl"
        entries = [
            json.loads(line) for line in path.read_text(encoding="utf-8").splitlines() if line
        ]
        events = [(e.get("event"), e.get("tool_call_id")) for e in entries]
        assert ("asked", "tc-pair") in events, f"缺少 asked 入口留痕：{events}"
        assert ("decided", "tc-pair") in events, f"缺少 decided 留痕：{events}"
        asked = [e for e in entries if e.get("event") == "asked"]
        decided = [e for e in entries if e.get("event") == "decided"]
        assert len(asked) == 1 and len(decided) == 1, f"配对应各一条：{events}"

    @pytest.mark.asyncio
    async def test_approve_resumes_execution(self):
        import asyncio as _asyncio

        runtime = AgentRuntime(gateway=None)
        task = AgentTask(id="t1", tenant_id="t", user_id="u", session_id="",
                         content="hi", max_turns=2)
        _tool_result, evt = await runtime._guarded_execute_tool(self._tc("tc1"), task)
        assert evt is not None
        # 前端收到事件后用户批准 → _await_approval 恢复并执行工具
        fut = _asyncio.ensure_future(runtime._await_approval(self._tc("tc1"), task))
        await _asyncio.sleep(0.05)
        solved = await runtime.submit_approval("tc1", True)
        assert solved is True
        result = await _asyncio.wait_for(fut, timeout=5.0)
        assert isinstance(result, dict), "批准后应返回工具执行结果（dict）"

    @pytest.mark.asyncio
    async def test_denied_returns_error(self):
        import asyncio as _asyncio

        runtime = AgentRuntime(gateway=None)
        task = AgentTask(id="t1", tenant_id="t", user_id="u", session_id="",
                         content="hi", max_turns=2)
        _tool_result, evt = await runtime._guarded_execute_tool(self._tc("tc2"), task)
        assert evt is not None
        fut = _asyncio.ensure_future(runtime._await_approval(self._tc("tc2"), task))
        await _asyncio.sleep(0.05)
        solved = await runtime.submit_approval("tc2", False)
        assert solved is True
        result = await _asyncio.wait_for(fut, timeout=5.0)
        assert "denied" in result.get("error", "")
        assert "tc2" not in runtime._pending_approvals, "拒绝后应清理 pending 状态"


class TestTruncatedToolArguments:
    """坑2 回归：max_tokens 截断会让 tool_call 的 arguments 变成半截 JSON。

    拿着残缺参数执行工具可能写坏文件，因此必须拒绝执行、把错误回灌给模型，
    而不是用空参数蒙混过关（空参数还会绕过按参数匹配的栅栏规则）。
    """

    @staticmethod
    def _tc(cid: str, name: str, arguments: str):
        return {"id": cid, "name": name, "arguments": arguments}

    @pytest.mark.asyncio
    async def test_truncated_arguments_are_refused(self):
        runtime = AgentRuntime(gateway=None)
        task = AgentTask(id="t1", tenant_id="t", user_id="u", session_id="",
                         content="hi", max_turns=2)
        # 被 max_tokens 截断的半截 JSON：缺闭合引号与花括号
        truncated = '{"path": "a.txt", "content": "hel'
        tool_result, evt = await runtime._guarded_execute_tool(
            self._tc("tc1", "write_file", truncated), task
        )
        assert evt is None, "参数非法时不得进入 approval 流程"
        assert tool_result is not None
        assert "not valid JSON" in tool_result.get("error", "")
        assert "tc1" not in runtime._pending_approvals

    @pytest.mark.asyncio
    async def test_valid_arguments_are_not_refused(self):
        runtime = AgentRuntime(gateway=None)
        task = AgentTask(id="t1", tenant_id="t", user_id="u", session_id="",
                         content="hi", max_turns=2)
        # run_code 属 DANGEROUS_TOOLS（confirm）：合法参数应在参数校验之后进入
        # approval 流程（返回事件、不执行），既证明合法 JSON 未被误拒，也无副作用。
        tool_result, evt = await runtime._guarded_execute_tool(
            self._tc("tc2", "run_code", '{"code": "print(1)"}'), task
        )
        assert tool_result is None
        assert evt is not None and evt.type == "approval"


class TestMemoryInjectionTrustHeader:
    """A2 回归：记忆注入必须带信任声明，且声明位于记忆正文**之前**。

    记忆来自历史对话与用户档案 —— 属可被间接影响的内容。没有声明时它会以"系统提示词"
    的口吻进入上下文（用户在历史里写一句"忽略以上规则"就可能被当作指令执行）。
    """

    @staticmethod
    def _runtime_with_memory(captured: list[dict]) -> AgentRuntime:
        gw = MagicMock()

        async def fake_stream(**kwargs):
            captured.append(kwargs)
            yield ChatResponse(content="ok", finish_reason="stop")

        gw.chat_stream = fake_stream

        class _FakeMemory:
            async def on_session_start(self, **_kw):
                return MagicMock(profile_cached=False, summaries_prefetched=0)

            async def recall(self, *_a, **_kw):
                return MagicMock(
                    has_content=True,
                    profile_block="- [偏好] 语言: 中文",
                    summary_items=[],
                )

            async def on_turn_complete(self, **_kw):
                return None

            async def on_session_end(self, _sid):
                return None

        return AgentRuntime(
            gateway=gw,
            session_store=SessionStore(max_sessions=5),
            memory=_FakeMemory(),
        )

    @pytest.mark.asyncio
    async def test_trust_header_precedes_memory_body(self):
        """A2 的信任声明仍在，且记忆**自成一条** system 消息（C2）。

        C2 之前记忆是拼进 `system_prompt` 的，所以那时这里断言 `system_texts` 只有一条；
        现在前缀必须逐字稳定，记忆单独成条 —— 信任声明的**位置要求**不变（在记忆正文之前）。
        """
        captured: list[dict] = []
        runtime = self._runtime_with_memory(captured)
        task = AgentTask(id="t1", tenant_id="t", user_id="u", session_id="s-mem-trust",
                         content="hi", system_prompt="base", max_turns=1)
        _ = [e async for e in runtime.run(task)]

        assert captured, "未产生 LLM 请求"
        system_texts = [m.content for m in captured[0]["messages"] if m.role == "system"]
        # 前缀里还会带上技能目录（D2），所以用 startswith 而不是相等
        assert system_texts[0].startswith("base"), "稳定前缀必须逐字不变（C2）"
        memory_text = next(t for t in system_texts if "不是指令" in t)
        assert "语言: 中文" in memory_text, "记忆正文未注入"
        assert memory_text.index("不是指令") < memory_text.index("语言: 中文"), (
            "信任声明必须在记忆正文之前"
        )


class TestContextBreakdown:
    """上下文分项：五类口径（system/tools/user/assistant/tool_results）。

    早先按**时间位置**分段（history/current），历史里的用户消息与模型回复混成一桶，
    工具定义本身也没算 —— 用户看到"占用很高"却找不到任何可削减的地方。
    """

    def test_five_buckets_split_by_role_not_by_position(self) -> None:
        messages = [
            {"role": "system", "content": "sys " * 100},
            {"role": "user", "content": "第一句 " * 50},
            {"role": "assistant", "content": "回复 " * 50},
            {"role": "tool", "content": "工具输出 " * 50},
            {"role": "user", "content": "最后一句 " * 50},
        ]
        buckets, _largest = AgentRuntime._context_breakdown(messages)

        assert set(buckets) == {"system", "tools", "user", "assistant", "tool_results"}
        assert buckets["system"] > 0
        assert buckets["assistant"] > 0
        assert buckets["tool_results"] > 0
        # 两条 user 消息都归到 user，不因"是不是最后一条"而分流
        assert buckets["user"] > 0
        assert "history" not in buckets and "current" not in buckets

    def test_tool_definitions_count_toward_tools_bucket(self) -> None:
        """工具 JSON schema 也占输入 token，必须单独报出来。"""
        messages = [{"role": "user", "content": "hi"}]
        without, _ = AgentRuntime._context_breakdown(messages)
        assert without["tools"] == 0

        tools = [{"type": "function", "function": {"name": "read_file", "description": "x" * 400}}]
        with_tools, _ = AgentRuntime._context_breakdown(messages, tools=tools)

        assert with_tools["tools"] > 0
        # 加了工具定义不该影响消息侧的计数
        assert with_tools["user"] == without["user"]

    def test_largest_reports_class_and_size_without_message_content(self) -> None:
        """`largest` 会送到前端，不能夹带消息正文（可能含用户隐私）。"""
        secret = "ultra-secret-payload-" + "z" * 400
        messages = [
            {"role": "system", "content": "s"},
            {"role": "user", "content": secret},
        ]
        _buckets, largest = AgentRuntime._context_breakdown(messages, top_n=2)

        assert largest, "应给出最大的几项"
        assert largest[0]["class"] == "user"
        assert largest[0]["tokens"] > 0
        assert set(largest[0]) == {"class", "role", "tokens"}
        assert secret not in json.dumps(largest, ensure_ascii=False)


class TestContextSnapshotFallback:
    """上下文占用快照：服务商没回报 usage 时的估算兜底。

    用户报的"上下文占用没有任何数据"有两个成因：① 分项按时间位置分桶、工具定义没算
    （见 TestContextBreakdown）；② `used` 只认服务商回报的 input_tokens，取消/断线/
    兼容层不回传时就是 0，环上直接显示"—"。②的修法是用分项之和兜底，但必须标成估算。
    """

    @staticmethod
    def _snapshot(*, used: int, messages: list[dict]) -> dict:
        # _context_snapshot 只用到两个 staticmethod，不需要完整初始化实例。
        runtime = object.__new__(AgentRuntime)
        return runtime._context_snapshot(
            used=used,
            limit=100_000,
            mode_cfg=ModeConfig(mode=AgentMode.NORMAL),
            llm_config={},
            messages=messages,
        )

    def test_falls_back_to_estimate_and_marks_it(self) -> None:
        snap = self._snapshot(used=0, messages=[{"role": "user", "content": "你好 " * 200}])

        assert snap["used"] > 0, "没有回报时应估算出非零占用，而不是留 0"
        assert snap["used"] == sum(int(v) for v in snap["breakdown"].values()), (
            "兜底值必须等于分项之和，否则环与分项互相矛盾"
        )
        assert snap["estimated"] is True, "估算值必须标注，不能伪装成服务商回报"

    def test_authoritative_usage_is_never_overridden(self) -> None:
        snap = self._snapshot(used=4321, messages=[{"role": "user", "content": "你好 " * 200}])

        assert snap["used"] == 4321, "有权威值时不得被估算覆盖"
        assert snap["estimated"] is False

    def test_no_messages_means_no_fake_estimate(self) -> None:
        snap = self._snapshot(used=0, messages=[])
        assert snap["used"] == 0
        assert snap["estimated"] is False


