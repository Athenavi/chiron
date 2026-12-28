"""KernelHost：执行内核访问 Chiron 执行链的唯一门面（S2）。

内核实现（native / deepagents）不直接触碰 ``gateway``、工具注册表或会话存储：

- ``call_model``：把中立消息与工具定义交给 Chiron 模型网关（返回流式 chunk）；
- ``execute_tools``：把工具调用交给 Chiron 工具执行链（``_guarded_execute_tool``，
  含组合快照、工具策略、审批、hook）；需要人工审批时抛
  :class:`KernelApprovalRequiredError` 而不是私自执行；
- ``session_id`` / ``user_id`` / ``tenant_id``：当前回合的归属身份。
"""

from __future__ import annotations

import json
from collections.abc import AsyncIterator, Sequence
from dataclasses import dataclass, field
from typing import Any, Protocol, runtime_checkable


class KernelHostError(RuntimeError):
    """内核宿主不可用（例如模型网关未初始化）。"""


class KernelApprovalRequiredError(RuntimeError):
    """工具调用需要人工审批：内核适配层必须把 ``event`` 映射为 AgentEvent 并等待决策。"""

    def __init__(self, event: Any) -> None:
        self.event = event
        super().__init__("tool call requires human approval")


@dataclass(frozen=True)
class KernelToolCall:
    """内核发起的一次工具调用（中立于具体内核协议）。"""

    id: str
    name: str
    arguments: dict[str, Any] = field(default_factory=dict)


@dataclass(frozen=True)
class KernelToolResult:
    """工具执行结果；``content`` 已序列化为文本，错误以 ``is_error`` 区分。"""

    id: str
    name: str
    content: str
    is_error: bool = False


@runtime_checkable
class KernelHost(Protocol):
    """内核可用的唯一对外接口。"""

    @property
    def session_id(self) -> str: ...

    @property
    def user_id(self) -> str: ...

    @property
    def tenant_id(self) -> int: ...

    def tool_definitions(self) -> list[dict[str, Any]]:
        """当前组合快照过滤后的 Chiron 工具定义（OpenAI function 格式）。"""
        ...

    def call_model(
            self,
            messages: Sequence[dict[str, Any]],
            *,
            tools: Sequence[dict[str, Any]] | None = None,
            **kwargs: Any,
    ) -> AsyncIterator[Any]:
        """调用 Chiron 模型网关（流式 chunk）。"""
        ...

    async def execute_tools(self, calls: Sequence[KernelToolCall]) -> list[KernelToolResult]:
        """经 Chiron 工具执行链执行工具调用。"""
        ...


class RuntimeKernelHost:
    """以现有 ``AgentRuntime`` 为后端实现 :class:`KernelHost`。"""

    def __init__(self, runtime: Any, task: Any, *, mode_cfg: Any = None) -> None:
        self._runtime = runtime
        self._task = task
        self._mode_cfg = mode_cfg

    def tool_definitions(self) -> list[dict[str, Any]]:
        """由 runtime 的 ``_get_core_tools`` 生成组合快照内的工具定义。

        组合 ceiling / 按需激活由 runtime 的 tool context（已在分派前设置）决定；
        无组合上下文（mode_cfg 为空）时返回空表，不暴露未收口的工具。
        """
        if self._mode_cfg is None:
            return []
        get_tools = getattr(self._runtime, "_get_core_tools", None)
        if not callable(get_tools):
            return []
        defs = get_tools(self._mode_cfg)
        return list(defs or [])

    @property
    def session_id(self) -> str:
        return str(getattr(self._task, "session_id", "") or "")

    @property
    def user_id(self) -> str:
        return str(getattr(self._task, "user_id", "") or "")

    @property
    def tenant_id(self) -> int:
        raw = getattr(self._task, "tenant_id", 0)
        try:
            return int(raw or 0)
        except (TypeError, ValueError):
            return 0

    async def call_model(
            self,
            messages: Sequence[dict[str, Any]],
            *,
            tools: Sequence[dict[str, Any]] | None = None,
            **kwargs: Any,
    ) -> AsyncIterator[Any]:
        """把中立消息转换为网关消息并流式调用 ``gateway.chat_stream``。"""
        gateway = getattr(self._runtime, "_gateway", None)
        if gateway is None:
            raise KernelHostError("model gateway is not initialized")
        from app.agent.compaction import _to_chat_messages
        from app.config import settings

        cfg = getattr(self._task, "llm_config", None) or {}
        model = str(kwargs.get("model") or cfg.get("model") or settings.default_model)
        temperature = kwargs.get(
            "temperature", cfg.get("temperature", settings.default_temperature)
        )
        provider_hint = str(kwargs.get("provider_hint") or cfg.get("provider") or "")
        raw_max_tokens = kwargs.get("max_tokens", cfg.get("max_tokens"))
        if raw_max_tokens is None:
            raw_max_tokens = settings.default_max_tokens
        try:
            max_tokens = int(raw_max_tokens or 0)
        except (TypeError, ValueError):
            max_tokens = 0
        async for chunk in gateway.chat_stream(
                messages=_to_chat_messages(list(messages)),
                model=model,
                provider_hint=provider_hint,
                tenant_id=self.tenant_id,
                max_tokens=max_tokens,
                temperature=temperature,
                tools=list(tools) if tools is not None else None,
        ):
            yield chunk

    async def execute_tools(self, calls: Sequence[KernelToolCall]) -> list[KernelToolResult]:
        """走 ``_guarded_execute_tool``（栅栏/策略/审批/hook）执行工具。"""
        results: list[KernelToolResult] = []
        for call in calls:
            tool_call = {
                "id": call.id,
                "name": call.name,
                "arguments": json.dumps(call.arguments, ensure_ascii=False),
            }
            result, approval_event = await self._runtime._guarded_execute_tool(
                tool_call, self._task
            )
            if approval_event is not None:
                raise KernelApprovalRequiredError(approval_event)
            payload = result if isinstance(result, dict) else {"content": result}
            is_error = bool(payload.get("error")) if isinstance(payload, dict) else False
            results.append(
                KernelToolResult(
                    id=call.id,
                    name=call.name,
                    content=json.dumps(payload, ensure_ascii=False, default=str),
                    is_error=is_error,
                )
            )
        return results
