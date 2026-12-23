# Gateway Provider 接口定义
from __future__ import annotations

import json
import logging
from abc import ABC, abstractmethod
from collections.abc import AsyncIterator
from dataclasses import dataclass, field
from typing import Any

logger = logging.getLogger(__name__)


@dataclass
class ChatMessage:
    role: str  # "system" | "user" | "assistant" | "tool"
    #: 纯文本，或 OpenAI 风格的多模态 parts（`[{"type":"text",...},{"type":"image_url",...}]`）。
    #: 用 parts 时由各家 provider 自行适配（OpenAI 直接透传；Anthropic 见
    #: `providers/anthropic.py::_anthropic_content`）。**只有 user 消息会带 parts** ——
    #: system / assistant / tool 仍是字符串。
    content: str | list[dict[str, Any]] = ""
    tool_call_id: str = ""
    tool_calls: list[ToolCall] | None = None
    #: C2：该消息是**提示词前缀的稳定末尾**，支持显式缓存断点的 provider（Anthropic 系）
    #: 可在此打 `cache_control` —— 断点**之后**的内容（例如每轮重新召回的记忆）变化时，
    #: 前缀缓存仍然命中。OpenAI / DeepSeek 是自动前缀缓存，忽略此标记。
    #: **刻意不进 `to_dict()`**：它是引擎内部的元信息，发给不认识它的 API 会直接 400。
    cache_breakpoint: bool = False

    def to_dict(self) -> dict[str, Any]:
        d: dict[str, Any] = {"role": self.role}
        # tool_calls 存在时 content 应为 None（OpenAI API 规范），但非空文本应保留
        if self.tool_calls:
            d["content"] = self.content or None
        else:
            d["content"] = self.content
        if self.tool_call_id:
            d["tool_call_id"] = self.tool_call_id
        if self.tool_calls:
            d["tool_calls"] = [tc.to_dict() for tc in self.tool_calls]
        return d


@dataclass
class ToolCall:
    id: str
    name: str
    arguments: str  # JSON string

    def to_dict(self) -> dict[str, Any]:
        return {
            "id": self.id,
            "type": "function",
            "function": {"name": self.name, "arguments": self.arguments},
        }


#: 历史里坏 `arguments` 包成占位对象时保留的原文头部长度（与 Anthropic 侧同口径）。
_TRUNCATED_ARGS_PREVIEW = 2000

#: 已经告警过的 tool_call id —— 历史每轮重发，同一个坏参数不该重复刷屏。
#: **有界**：call id 每个请求都不同，无界集合会在长会话里一直长（进程常驻）。
_WARNED_BAD_ARGS_LIMIT = 256
_warned_bad_args: set[str] = set()

_BAD_ARGS_NOTE = (
    "arguments were not a valid JSON object (truncated by max_tokens or repaired); "
    "this call was not executed"
)


def _warn_bad_args_once(call_id: str) -> bool:
    """这个 call id 是否**首次**见到（是 ⇒ 调用方应当告警）。"""
    if not call_id:
        return True
    if call_id in _warned_bad_args:
        return False
    if len(_warned_bad_args) >= _WARNED_BAD_ARGS_LIMIT:
        _warned_bad_args.clear()
    _warned_bad_args.add(call_id)
    return True


def normalize_tool_arguments(raw: Any, *, call_id: str = "") -> str:
    """历史 tool_call 的 ``arguments`` → 上游要求的**合法 JSON 字符串**（绝不抛）。

    ## 为什么必须有

    用户侧实测：

        provider opencode-go stream failed: BadRequestError: 400 -
        the function.arguments of an assistant tool call is not valid JSON.

    OpenAI 兼容网关会解析历史里**每一条** ``assistant.tool_calls[].function.arguments``。
    半截 JSON（``finish_reason=length`` 截断、压缩链残留）或空串（历史回填缺参数）
    会被直接 400；而历史**每轮重发** ⇒ 同一会话此后每一轮都失败，用户只能新开会话。
    Anthropic 侧已有 ``_tool_arguments_to_input`` 同口径兜底；这里是 OpenAI 兼容族
    （chat/completions 与 Responses）的对应实现：

    * 合法 JSON object 字符串 → **原样**返回（不动字节，避免重排键破坏前缀缓存）；
    * 空串 / None → ``"{}"``（无参调用的合法形态）；
    * dict → ``json.dumps``；
    * 坏 JSON / 合法但非 object → 序列化为 ``{"_raw": <头部>, "_note": <标注>}``
      占位 object —— 仍然合法、配对不断，且模型能认出"这是上次被截断的调用"。
    """
    if isinstance(raw, dict):
        return json.dumps(raw, ensure_ascii=False)
    if raw is None:
        return "{}"
    if isinstance(raw, str):
        text = raw
    else:
        return json.dumps(raw, ensure_ascii=False, default=str)
    if not text.strip():
        return "{}"
    try:
        parsed = json.loads(text)
    except (json.JSONDecodeError, ValueError, TypeError):
        if _warn_bad_args_once(call_id):
            logger.warning(
                "OpenAI-compatible history has non-JSON tool arguments "
                "(call=%s, %d chars); replaying as placeholder instead of "
                "letting upstream reject the whole request",
                call_id or "<unknown>",
                len(text),
            )
        return json.dumps(
            {"_raw": text[:_TRUNCATED_ARGS_PREVIEW], "_note": _BAD_ARGS_NOTE},
            ensure_ascii=False,
        )
    if isinstance(parsed, dict):
        return text
    return json.dumps(
        {"_raw": text[:_TRUNCATED_ARGS_PREVIEW], "_note": _BAD_ARGS_NOTE},
        ensure_ascii=False,
    )


@dataclass
class ChatResponse:
    content: str = ""
    reasoning_content: str = ""  # DeepSeek thinking mode 思考过程
    tool_calls: list[ToolCall] = field(default_factory=list)
    finish_reason: str = ""  # "stop" | "tool_calls" | "length" | "error"
    message: str = ""  # finish_reason="error" 时的真实原因（可诊断）
    #: 机器可读的错误分类（如 `rate_limited`）。调用方据此决定 HTTP 状态码；
    #: 为空时保持历史行为（一律按上游 502 处理）。
    error_code: str = ""
    input_tokens: int = 0
    output_tokens: int = 0
    #: 命中提示词缓存（prompt cache）的输入 token 数 —— 会话统计里「缓存命中率」的分子。
    #: 各家字段名不同（OpenAI: prompt_tokens_details.cached_tokens、DeepSeek:
    #: prompt_cache_hit_tokens、Anthropic: cache_read_input_tokens），
    #: 由 provider 层用 cached_tokens_from_usage 归一化后填入。
    cached_tokens: int = 0
    #: 为**写**缓存多付的那部分输入 token（Anthropic 的 `cache_creation_input_tokens`）。
    #: 只有 Anthropic 显式区分"命中"与"写入"；OpenAI / DeepSeek 的缓存命中直接折价、
    #: 写入不单列，因此那里恒为 0。G-L3 的「保活值不值」要读 + 写两侧才能算差额。
    cache_write_tokens: int = 0
    provider: str = ""
    model: str = ""
    latency_ms: float = 0.0


def cached_tokens_from_usage(usage: object) -> int:
    """从各家 LLM 的 usage 对象里取「缓存命中」的输入 token 数。

    三家的字段名都不一样，直接属性访问在取不到时会抛 AttributeError，所以逐层
    getattr 探测。取不到就返回 0：统计口径宁可少算，也不要因为某个 provider
    换了字段名而让整条流式响应失败。
    """
    if usage is None:
        return 0
    # OpenAI 兼容（含 DeepSeek / OpenCode 等）：prompt_tokens_details.cached_tokens
    details = getattr(usage, "prompt_tokens_details", None)
    if details is not None:
        value = getattr(details, "cached_tokens", None)
        if isinstance(value, int) and value > 0:
            return value
    # DeepSeek 直连：顶层 prompt_cache_hit_tokens
    value = getattr(usage, "prompt_cache_hit_tokens", None)
    if isinstance(value, int) and value > 0:
        return value
    # Anthropic：cache_read_input_tokens
    value = getattr(usage, "cache_read_input_tokens", None)
    if isinstance(value, int) and value > 0:
        return value
    return 0


@dataclass
class EmbeddingResponse:
    embedding: list[float] = field(default_factory=list)
    tokens: int = 0


class LLMProvider(ABC):
    """LLM Provider 基类 — 每个 Provider 必须实现"""

    name: str = ""

    #: 是否支持 OpenAI 风格的 ``response_format``（结构化输出）。
    #: 默认 ``False``：只有**确实会把它发给上游**的实现才置真（OpenAI 兼容族）。
    #: 网关按这个标记决定"要不要下发"——不支持的 provider 收到它只会 400
    #: （Anthropic 协议用 thinking/tool 强制 JSON，Responses API 用 text.format），
    #: 所以宁可让网关在边界处丢弃，也不要在各 provider 里各写一遍"假装支持"。
    supports_response_format: bool = False

    @abstractmethod
    def chat_stream(
        self,
        messages: list[ChatMessage],
        model: str,
        *,
        max_tokens: int = 0,
        temperature: float = 0.7,
        tools: list[dict[str, Any]] | None = None,
        response_format: dict[str, Any] | None = None,
    ) -> AsyncIterator[ChatResponse]:
        """流式推理，逐 chunk yield

        注意：这是**异步生成器**协议（实现方用 ``async def`` + ``yield``），
        因此基类这里声明为普通 ``def`` —— 若写成 ``async def``，mypy 会把它当作
        协程（``Coroutine[..., AsyncIterator[...]]``），与实现方不兼容，
        调用处的 ``async for`` 也会被判定为"不可异步迭代"。

        ``response_format`` 是 OpenAI 风格的结构化输出约束（``{"type":"json_object"}``
        或 ``{"type":"json_schema", ...}``）。只有 ``supports_response_format`` 为真的
        provider 会真的把它发给上游（网关负责过滤），其余实现接收但忽略。
        """
        ...

    @abstractmethod
    async def chat(
        self,
        messages: list[ChatMessage],
        model: str,
        *,
        max_tokens: int = 0,
        temperature: float = 0.7,
        tools: list[dict[str, Any]] | None = None,
        response_format: dict[str, Any] | None = None,
    ) -> ChatResponse:
        """非流式推理（``response_format`` 语义同 :meth:`chat_stream`）"""
        ...

    @abstractmethod
    async def embed(self, text: str, model: str) -> EmbeddingResponse:
        """文本嵌入"""
        ...

    @abstractmethod
    async def close(self) -> None:
        """释放资源"""
        ...
