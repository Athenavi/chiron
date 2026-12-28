"""S2.3：deepagents 内核适配测试（无第三方依赖时跳过集成部分）。"""

from __future__ import annotations

import asyncio
import json
from types import SimpleNamespace
from typing import Any

import pytest

from app.composition import kernels
from app.gateway.provider import ChatResponse, ToolCall
from app.kernel.deepagents import (
    DeepAgentsKernel,
    _neutral_from_lc_messages,
    disable_langsmith_telemetry,
)
from app.kernel.host import KernelToolCall, KernelToolResult
from app.kernel.native import KernelUnavailableError


class _FakeHost:
    """只经 KernelHost 接口的测试宿主（不碰 gateway / 工具注册表）。"""

    def __init__(self, tool_defs: list[dict[str, Any]] | None = None) -> None:
        self.session_id = "s1"
        self.user_id = "u1"
        self.tenant_id = 7
        self._tool_defs = tool_defs or [
            {
                "type": "function",
                "function": {
                    "name": "chiron_probe",
                    "description": "probe tool",
                    "parameters": {
                        "type": "object",
                        "properties": {"value": {"type": "string"}},
                        "required": ["value"],
                    },
                },
            }
        ]
        self.model_calls: list[tuple[list[dict[str, Any]], list[dict[str, Any]]]] = []
        self.tool_calls: list[KernelToolCall] = []

    def tool_definitions(self) -> list[dict[str, Any]]:
        return self._tool_defs

    async def call_model(
            self,
            messages: Any,
            *,
            tools: Any = None,
            **kwargs: Any,
    ):
        self.model_calls.append((list(messages), list(tools or [])))
        has_tool_result = any(m.get("role") == "tool" for m in messages)
        if not has_tool_result:
            yield ChatResponse(
                tool_calls=[
                    ToolCall(id="call-1", name="chiron_probe", arguments=json.dumps({"value": "v"}))
                ],
                finish_reason="tool_calls",
                input_tokens=10,
                output_tokens=5,
            )
        else:
            yield ChatResponse(
                content="deepagents-ok",
                finish_reason="stop",
                input_tokens=3,
                output_tokens=2,
            )

    async def execute_tools(self, calls: Any) -> list[KernelToolResult]:
        results: list[KernelToolResult] = []
        for call in calls:
            self.tool_calls.append(call)
            results.append(
                KernelToolResult(
                    id=call.id,
                    name=call.name,
                    content=json.dumps({"result": "probe-result"}),
                )
            )
        return results


def _task(**overrides: Any) -> SimpleNamespace:
    values: dict[str, Any] = {
        "id": "t1",
        "tenant_id": 7,
        "user_id": "u1",
        "session_id": "s1",
        "content": "run probe",
        "system_prompt": "system prompt",
        "history": [],
        "llm_config": {"model": "fake-model"},
        "trace_id": "trace-1",
    }
    values.update(overrides)
    return SimpleNamespace(**values)


def _collect(iterator: Any) -> list[Any]:
    async def _run() -> list[Any]:
        return [event async for event in iterator]

    return asyncio.run(_run())


class TestTelemetryGuard:
    def test_disables_tracing_and_clears_keys(self):
        env = {
            "LANGCHAIN_TRACING": "true",
            "LANGCHAIN_TRACING_V2": "true",
            "LANGSMITH_TRACING": "true",
            "LANGSMITH_TRACING_V2": "true",
            "LANGCHAIN_API_KEY": "secret",
            "LANGSMITH_API_KEY": "secret",
            "LANGSMITH_ENDPOINT": "https://example.invalid",
            "KEEP_ME": "1",
        }
        disable_langsmith_telemetry(env)
        for key in (
                "LANGCHAIN_TRACING",
                "LANGCHAIN_TRACING_V2",
                "LANGSMITH_TRACING",
                "LANGSMITH_TRACING_V2",
        ):
            assert env[key] == "false"
        for key in (
                "LANGCHAIN_API_KEY",
                "LANGSMITH_API_KEY",
                "LANGSMITH_ENDPOINT",
        ):
            assert key not in env
        assert env["KEEP_ME"] == "1"


class TestMessageConversion:
    def test_converts_langchain_messages_to_neutral(self):
        human = type("HumanMessage", (SimpleNamespace,), {})
        ai = type("AIMessage", (SimpleNamespace,), {})
        tool = type("ToolMessage", (SimpleNamespace,), {})
        system = type("SystemMessage", (SimpleNamespace,), {})
        messages = [
            system(content="sys"),
            human(content="hi"),
            ai(content="", tool_calls=[{"id": "c1", "name": "chiron_probe", "args": {"value": "v"}}]),
            tool(content="probe-result", tool_call_id="c1"),
        ]
        neutral = _neutral_from_lc_messages(messages)
        assert [m["role"] for m in neutral] == ["system", "user", "assistant", "tool"]
        assert neutral[1]["content"] == "hi"
        assert json.loads(neutral[2]["tool_calls"][0]["arguments"]) == {"value": "v"}
        assert neutral[2]["tool_calls"][0]["name"] == "chiron_probe"
        assert neutral[3] == {"role": "tool", "content": "probe-result", "tool_call_id": "c1"}


class TestHostChatModel:
    def test_adapter_streams_host_chunks_into_ai_message(self):
        pytest.importorskip("langchain_core")

        from langchain_core.messages import HumanMessage

        from app.kernel.deepagents import _make_host_chat_model, _make_host_tools

        host = _FakeHost()
        model = _make_host_chat_model(host)
        tools = _make_host_tools(host)
        assert len(tools) == 1
        bound = model.bind_tools(tools)
        assert isinstance(bound.gateway_tools, list) and bound.gateway_tools
        assert bound.gateway_tools[0]["function"]["name"] == "chiron_probe"
        result = asyncio.run(bound._agenerate([HumanMessage(content="go")]))
        message = result.generations[0].message
        assert message.tool_calls and message.tool_calls[0]["name"] == "chiron_probe"
        assert host.model_calls and host.model_calls[0][1]


class TestDeepAgentsKernel:
    def test_unavailable_probe_fails_closed(self, monkeypatch: pytest.MonkeyPatch):
        monkeypatch.setattr(
            kernels,
            "probe_kernel",
            lambda kernel_id: kernels.KernelProbe(kernel_id, available=False),
        )
        with pytest.raises(KernelUnavailableError) as exc:
            _collect(DeepAgentsKernel(runtime=None).run(_task(), _FakeHost()))
        assert exc.value.kernel_id == "deepagents"

    def test_runs_graph_through_host_tools_only(self, monkeypatch: pytest.MonkeyPatch):
        pytest.importorskip("deepagents")
        pytest.importorskip("langchain_core")
        monkeypatch.setattr(
            kernels,
            "probe_kernel",
            lambda kernel_id: kernels.KernelProbe(kernel_id, available=True),
        )
        host = _FakeHost()
        events = _collect(DeepAgentsKernel(runtime=None).run(_task(), host))
        types = [e.type for e in events]
        assert "tool_call" in types
        assert "tool_result" in types
        assert "text" in types
        assert types[-1] == "done"
        tool_call = next(e for e in events if e.type == "tool_call")
        assert tool_call.tool_name == "chiron_probe"
        assert json.loads(tool_call.tool_arguments) == {"value": "v"}
        tool_result = next(e for e in events if e.type == "tool_result")
        assert "probe-result" in tool_result.content
        assert [c.name for c in host.tool_calls] == ["chiron_probe"]
        assert host.tool_calls[0].arguments == {"value": "v"}
        # 工具面只应来自 Chiron host；deepagents 默认的 task/delete/glob/grep/execute 被收口
        sent_tools = host.model_calls[0][1]
        names = {
            (t.get("function") or {}).get("name")
            for t in sent_tools
            if isinstance(t, dict)
        }
        assert names == {"chiron_probe"}

    def test_approval_required_returns_explicit_error_not_executed(
            self, monkeypatch: pytest.MonkeyPatch
    ):
        pytest.importorskip("deepagents")
        pytest.importorskip("langchain_core")
        from app.kernel.host import KernelApprovalRequiredError

        monkeypatch.setattr(
            kernels,
            "probe_kernel",
            lambda kernel_id: kernels.KernelProbe(kernel_id, available=True),
        )
        host = _FakeHost()

        async def _needs_approval(calls: Any) -> list[KernelToolResult]:
            host.tool_calls.append(calls[0])
            raise KernelApprovalRequiredError(object())

        host.execute_tools = _needs_approval  # type: ignore[method-assign]
        events = _collect(DeepAgentsKernel(runtime=None).run(_task(), host))
        tool_result = next(e for e in events if e.type == "tool_result")
        assert "approval_required" in tool_result.content
