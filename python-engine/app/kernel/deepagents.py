"""deepagents 0.7.53 执行内核适配（S2.3，部署级可选依赖）。

收口边界：

- **模型**只经 :class:`~app.kernel.host.KernelHost` 的 ``call_model`` 访问 Chiron 模型网关
  （不传 ``model=None``，不直接触碰 gateway）；
- **工具**只暴露 Chiron 组合快照内的工具（``host.tool_definitions()``），执行经
  ``host.execute_tools`` 走组合上限、工具策略、审批与 hook；deepagents 自带的
  ``FilesystemMiddleware`` / ``SubAgentMiddleware`` 用同名空中间件原位替换，``task`` /
  ``delete`` / ``glob`` / ``grep`` / ``execute`` 等内置工具不会出现在模型工具面；
- **遥测**：进入前强制关闭 LangSmith/LangChain tracing；
- **fail-closed**：依赖缺失、版本或能力契约不匹配时抛 ``KernelUnavailableError``，
  解析层也会输出 ``capability_unsupported``，不静默降级到 native。
"""

from __future__ import annotations

import asyncio
import json
import logging
import os
import uuid
from collections.abc import AsyncIterator, Sequence
from typing import Any

from app.kernel.host import KernelApprovalRequiredError, KernelHost, KernelToolCall

logger = logging.getLogger(__name__)

KERNEL_ID = "deepagents"

_TRACING_FLAGS = (
    "LANGCHAIN_TRACING",
    "LANGCHAIN_TRACING_V2",
    "LANGSMITH_TRACING",
    "LANGSMITH_TRACING_V2",
)
_API_KEYS = ("LANGCHAIN_API_KEY", "LANGSMITH_API_KEY")
_ENDPOINTS = ("LANGCHAIN_ENDPOINT", "LANGSMITH_ENDPOINT")


def disable_langsmith_telemetry(environ: dict[str, str] | None = None) -> None:
    """关闭 LangChain/LangSmith 追踪并清掉相关 API key（调用 deepagents 前执行）。"""
    env = os.environ if environ is None else environ
    for key in _TRACING_FLAGS:
        env[key] = "false"
    for key in _API_KEYS + _ENDPOINTS:
        env.pop(key, None)


def _lc_content_text(content: Any) -> str:
    if isinstance(content, str):
        return content
    if isinstance(content, list):
        parts: list[str] = []
        for block in content:
            if isinstance(block, str):
                parts.append(block)
            elif isinstance(block, dict) and block.get("type") == "text":
                parts.append(str(block.get("text", "")))
        return "".join(parts)
    return str(content or "")


def _neutral_from_lc_messages(messages: Sequence[Any]) -> list[dict[str, Any]]:
    """LangChain 消息 → Chiron 中立消息（供 ``KernelHost.call_model`` 使用）。"""
    out: list[dict[str, Any]] = []
    for msg in messages:
        name = type(msg).__name__
        content = _lc_content_text(getattr(msg, "content", ""))
        if "SystemMessage" in name:
            out.append({"role": "system", "content": content})
        elif "HumanMessage" in name:
            out.append({"role": "user", "content": content})
        elif "AIMessage" in name or "AIMessageChunk" in name:
            entry: dict[str, Any] = {"role": "assistant", "content": content}
            calls: list[dict[str, str]] = []
            for tc in getattr(msg, "tool_calls", None) or []:
                if isinstance(tc, dict):
                    args = tc.get("args") or {}
                    call_id = str(tc.get("id") or "")
                    call_name = str(tc.get("name") or "")
                else:
                    args = getattr(tc, "args", {}) or {}
                    call_id = str(getattr(tc, "id", "") or "")
                    call_name = str(getattr(tc, "name", "") or "")
                calls.append(
                    {
                        "id": call_id,
                        "name": call_name,
                        "arguments": json.dumps(args, ensure_ascii=False, default=str),
                    }
                )
            if calls:
                entry["tool_calls"] = calls
            out.append(entry)
        elif "ToolMessage" in name:
            out.append(
                {
                    "role": "tool",
                    "content": content,
                    "tool_call_id": str(getattr(msg, "tool_call_id", "") or ""),
                }
            )
    return out


def _safe_args(raw: str) -> dict[str, Any]:
    try:
        parsed = json.loads(raw or "{}")
    except (TypeError, json.JSONDecodeError):
        return {}
    return parsed if isinstance(parsed, dict) else {}


def _make_host_chat_model(host: KernelHost) -> Any:
    from langchain_core.language_models.base import LangSmithParams
    from langchain_core.language_models.chat_models import BaseChatModel
    from langchain_core.messages import AIMessage
    from langchain_core.outputs import ChatGeneration, ChatResult
    from langchain_core.utils.function_calling import convert_to_openai_tool
    from pydantic import Field

    class _HostChatModel(BaseChatModel):
        host: Any = Field(exclude=True)
        gateway_tools: list[dict[str, Any]] = Field(default_factory=list, exclude=True)

        @property
        def _llm_type(self) -> str:
            return "chiron-kernel-host"

        def _get_ls_params(
                self, stop: list[str] | None = None, run_manager: Any = None, **kwargs: Any
        ) -> LangSmithParams:
            return {
                "ls_provider": "chiron",
                "ls_model_name": "kernel-host",
                "ls_model_type": "chat",
            }

        def bind_tools(self, tools: Any, **kwargs: Any) -> Any:
            converted: list[dict[str, Any]] = []
            for tool in tools:
                try:
                    converted.append(convert_to_openai_tool(tool))
                except Exception as exc:  # noqa: BLE001 — 转换失败不注入伪工具
                    logger.warning("deepagents: cannot convert tool %r: %s", tool, exc)
            return self.model_copy(update={"gateway_tools": converted})

        def _generate(self, messages: Any, stop: Any = None, run_manager: Any = None, **kwargs: Any) -> Any:
            return asyncio.run(
                self._agenerate(messages, stop=stop, run_manager=run_manager, **kwargs)
            )

        async def _agenerate(
                self, messages: Any, stop: Any = None, run_manager: Any = None, **kwargs: Any
        ) -> Any:
            neutral = _neutral_from_lc_messages(messages)
            parts: list[str] = []
            reasoning_parts: list[str] = []
            tool_calls: list[dict[str, Any]] = []
            in_tok = out_tok = cached = 0
            finish_reason = ""
            async for chunk in self.host.call_model(
                    neutral, tools=self.gateway_tools or None
            ):
                content = getattr(chunk, "content", "") or ""
                if content:
                    parts.append(content)
                reasoning = getattr(chunk, "reasoning_content", "") or ""
                if reasoning:
                    reasoning_parts.append(reasoning)
                for tc in getattr(chunk, "tool_calls", None) or []:
                    tool_calls.append(
                        {
                            "name": str(getattr(tc, "name", "") or ""),
                            "args": _safe_args(str(getattr(tc, "arguments", "") or "{}")),
                            "id": str(getattr(tc, "id", "") or uuid.uuid4().hex),
                            "type": "tool_call",
                        }
                    )
                in_tok += int(getattr(chunk, "input_tokens", 0) or 0)
                out_tok += int(getattr(chunk, "output_tokens", 0) or 0)
                cached += int(getattr(chunk, "cached_tokens", 0) or 0)
                fr = str(getattr(chunk, "finish_reason", "") or "")
                if fr:
                    finish_reason = fr
                if fr == "error" and not content and not getattr(chunk, "tool_calls", None):
                    raise RuntimeError(
                        str(getattr(chunk, "message", "") or "LLM provider error")
                    )
            extra: dict[str, Any] = {}
            if reasoning_parts:
                extra["reasoning_content"] = "".join(reasoning_parts)
            if cached:
                extra["cached_tokens"] = cached
            usage: dict[str, int] | None = None
            if in_tok or out_tok:
                usage = {
                    "input_tokens": in_tok,
                    "output_tokens": out_tok,
                    "total_tokens": in_tok + out_tok,
                }
            ai = AIMessage(
                content="".join(parts),
                tool_calls=tool_calls,
                additional_kwargs=extra,
                response_metadata={"finish_reason": finish_reason} if finish_reason else {},
                usage_metadata=usage,
            )
            return ChatResult(generations=[ChatGeneration(message=ai)])

    return _HostChatModel(host=host)


def _make_host_tools(host: KernelHost) -> list[Any]:
    """把组合工具面转成 LangChain BaseTool；执行一律经 ``host.execute_tools``。"""
    from langchain_core.tools import BaseTool

    class _HostTool(BaseTool):
        host: Any = None

        def _run(self, **kwargs: Any) -> str:
            raise RuntimeError("Chiron host tools are async only")

        async def _arun(self, **kwargs: Any) -> str:
            call = KernelToolCall(id=uuid.uuid4().hex, name=self.name, arguments=kwargs)
            try:
                results = await self.host.execute_tools([call])
            except KernelApprovalRequiredError:
                return json.dumps(
                    {
                        "error": "approval_required",
                        "message": "tool call requires human approval; not executed",
                    },
                    ensure_ascii=False,
                )
            if not results:
                return json.dumps({"error": "tool_not_executed"}, ensure_ascii=False)
            return str(results[0].content)

    tools: list[Any] = []
    seen: set[str] = set()
    for raw in host.tool_definitions():
        if not isinstance(raw, dict):
            continue
        raw_fn = raw.get("function")
        fn: dict[str, Any] = raw_fn if isinstance(raw_fn, dict) else raw
        name = str(fn.get("name") or "").strip()
        if not name or name in seen:
            continue
        schema = fn.get("parameters")
        if not isinstance(schema, dict) or not schema:
            schema = {"type": "object", "properties": {}}
        seen.add(name)
        tools.append(
            _HostTool(
                name=name,
                description=str(fn.get("description") or ""),
                args_schema=schema,
                host=host,
            )
        )
    return tools


def _guard_middleware() -> list[Any]:
    """同名空中间件：原位替换 deepagents 默认的 fs / subagent 中间件（工具收口）。"""
    from langchain.agents.middleware.types import AgentMiddleware

    class FilesystemMiddleware(AgentMiddleware):  # noqa: N801 — .name 必须等于默认名
        tools: tuple[Any, ...] = ()

    class SubAgentMiddleware(AgentMiddleware):  # noqa: N801 — .name 必须等于默认名
        tools: tuple[Any, ...] = ()

    return [FilesystemMiddleware(), SubAgentMiddleware()]


def _initial_lc_messages(task: Any) -> list[Any]:
    from langchain_core.messages import AIMessage, HumanMessage, ToolMessage

    messages: list[Any] = []
    for item in getattr(task, "history", None) or []:
        if not isinstance(item, dict):
            continue
        role = str(item.get("role") or "")
        content = item.get("content") or ""
        if role == "user":
            messages.append(HumanMessage(content=_lc_content_text(content)))
        elif role == "assistant":
            calls: list[dict[str, Any]] = []
            for tc in item.get("tool_calls") or []:
                if not isinstance(tc, dict):
                    continue
                raw_args = tc.get("args") if "args" in tc else tc.get("arguments", {})
                if isinstance(raw_args, str):
                    args = _safe_args(raw_args)
                elif isinstance(raw_args, dict):
                    args = raw_args
                else:
                    args = {}
                raw_fn = tc.get("function")
                fn: dict[str, Any] = raw_fn if isinstance(raw_fn, dict) else {}
                calls.append(
                    {
                        "name": str(tc.get("name") or fn.get("name") or ""),
                        "args": args,
                        "id": str(tc.get("id") or ""),
                        "type": "tool_call",
                    }
                )
            messages.append(AIMessage(content=_lc_content_text(content), tool_calls=calls))
        elif role == "tool":
            messages.append(
                ToolMessage(
                    content=_lc_content_text(content),
                    tool_call_id=str(item.get("tool_call_id") or ""),
                    name=str(item.get("name") or ""),
                )
            )
    content = getattr(task, "content", "") or ""
    if content:
        messages.append(HumanMessage(content=content))
    return messages


def _ai_message_from_output(output: Any) -> Any | None:
    if output is None:
        return None
    if hasattr(output, "tool_calls") and hasattr(output, "content"):
        return output
    gens = getattr(output, "generations", None)
    if gens:
        try:
            first = gens[0]
            if isinstance(first, list) and first:
                return getattr(first[0], "message", None)
            return getattr(first, "message", None)
        except Exception:  # noqa: BLE001
            return None
    return None


class DeepAgentsKernel:
    """deepagents 0.7.53 内核（可选依赖；只经 KernelHost 访问模型/工具）。"""

    kernel_id = KERNEL_ID

    def __init__(self, runtime: Any) -> None:
        self._runtime = runtime

    async def run(self, task: Any, host: KernelHost) -> AsyncIterator[Any]:
        from app.agent.runtime_types import AgentEvent
        from app.composition import kernels as kernel_registry
        from app.kernel.native import KernelUnavailableError

        if not kernel_registry.probe_kernel(self.kernel_id).available:
            raise KernelUnavailableError(self.kernel_id)
        disable_langsmith_telemetry()
        try:
            from deepagents import create_deep_agent
        except Exception as exc:  # noqa: BLE001 — 缺依赖/版本不匹配：fail-closed
            raise KernelUnavailableError(self.kernel_id) from exc

        trace_id = str(getattr(task, "trace_id", "") or "")
        model_name = str((getattr(task, "llm_config", None) or {}).get("model") or "")
        model = _make_host_chat_model(host)
        tools = _make_host_tools(host)
        agent = create_deep_agent(
            model=model,
            tools=tools,
            system_prompt=(getattr(task, "system_prompt", "") or None),
            middleware=_guard_middleware(),
            subagents=[],
        )
        inputs = {"messages": _initial_lc_messages(task)}
        total_in = total_out = 0
        try:
            async for event in agent.astream_events(inputs, version="v2"):
                kind = event.get("event")
                data = event.get("data") or {}
                if kind == "on_chat_model_end":
                    msg = _ai_message_from_output(data.get("output"))
                    if msg is None:
                        continue
                    text = _lc_content_text(getattr(msg, "content", ""))
                    if text:
                        yield AgentEvent(type="text", content=text, trace_id=trace_id)
                    for tc in getattr(msg, "tool_calls", None) or []:
                        args_json = json.dumps(
                            tc.get("args") or {}, ensure_ascii=False, default=str
                        )
                        yield AgentEvent(
                            type="tool_call",
                            tool_call_id=str(tc.get("id") or ""),
                            tool_name=str(tc.get("name") or ""),
                            tool_arguments=args_json,
                            trace_id=trace_id,
                        )
                    usage = getattr(msg, "usage_metadata", None) or {}
                    in_tok = int(usage.get("input_tokens") or 0)
                    out_tok = int(usage.get("output_tokens") or 0)
                    total_in += in_tok
                    total_out += out_tok
                    if in_tok or out_tok:
                        yield AgentEvent(
                            type="usage",
                            input_tokens=in_tok,
                            output_tokens=out_tok,
                            model=model_name,
                            trace_id=trace_id,
                        )
                elif kind == "on_tool_end":
                    out = data.get("output")
                    tool_text = _lc_content_text(getattr(out, "content", out))
                    tool_call_id = str(
                        getattr(out, "tool_call_id", "") or event.get("run_id") or ""
                    )
                    tool_name = str(getattr(out, "name", "") or event.get("name") or "")
                    yield AgentEvent(
                        type="tool_result",
                        tool_call_id=tool_call_id,
                        tool_name=tool_name,
                        content=tool_text,
                        trace_id=trace_id,
                    )
            yield AgentEvent(
                type="done",
                input_tokens=total_in,
                output_tokens=total_out,
                model=model_name,
                trace_id=trace_id,
            )
        except Exception as exc:  # noqa: BLE001 — 映射为现有 error 事件
            logger.warning(
                "deepagents kernel run failed (task=%s): %s",
                getattr(task, "id", ""),
                exc,
            )
            yield AgentEvent(type="error", error=str(exc), trace_id=trace_id)
            yield AgentEvent(type="done", model=model_name, trace_id=trace_id)
