# OpenAI Provider — 使用 openai SDK
from __future__ import annotations

import logging
from collections.abc import AsyncIterator
from typing import Any

from openai import AsyncOpenAI

from app.gateway.key_retry import call_with_key_retry
from app.gateway.key_ring import NoUsableKeyError
from app.gateway.provider import (
    ChatMessage,
    ChatResponse,
    EmbeddingResponse,
    LLMProvider,
    ToolCall,
    cached_tokens_from_usage,
    normalize_tool_arguments,
)
from app.providers.sdk_compat import drop_unsupported_params

logger = logging.getLogger(__name__)

#: 已知**不接受** `stream_options.include_usage` 的 (provider, model)。
#:
#: 为什么要记：OpenAI 兼容族里这个参数是"OpenAI 官方扩展"，部分自建网关/第三方
#: 代理不认它并直接 400。若不记住，每次请求都要先撞一次 400 再降级 —— 用户侧表现为
#: "每个回合都慢一拍"，日志里刷满同一条告警。
#:
#: 按 (provider, model) 而不是只按 provider：同一个 provider 名下不同模型可能路由到
#: 不同的上游实现。
_WITHOUT_STREAM_USAGE: set[tuple[str, str]] = set()


def _status_of(exc: BaseException) -> int | None:
    """从异常里取 HTTP 状态码（modalities 各异，逐级尝试）。

    与 `app/gateway/key_retry._status_of` 同形，但刻意各留一份：那个是私有实现，
    跨模块 import 私有符号会让"它改签名"的代价传到计费链路来。
    """
    for attr in ("status_code", "http_status", "status"):
        value = getattr(exc, attr, None)
        if isinstance(value, int):
            return value
    response = getattr(exc, "response", None)
    code = getattr(response, "status_code", None)
    return code if isinstance(code, int) else None


def _blames_stream_options(exc: BaseException) -> bool:
    """这个 4xx 是不是在抱怨 `stream_options` / `include_usage`。"""
    text = str(exc).lower()
    return "stream_options" in text or "include_usage" in text


def _serialize_message(m: Any) -> Any:
    """一条 ChatMessage / 裸 dict → 发往上游的 OpenAI 消息 dict。

    **只改不该改的**：历史 ``assistant.tool_calls[].function.arguments`` 不是合法
    JSON 字符串时归一化（见 `normalize_tool_arguments`）——opencode-go 等网关会
    解析历史里每条 arguments，半截 JSON 直接 400 整轮请求，且历史每轮重发。
    其余字段、消息顺序、正常 arguments 的字节全部不动。
    不改原 dict（裸 dict 消息可能在调用方被复用）。
    """
    d = m.to_dict() if hasattr(m, "to_dict") else m
    if not isinstance(d, dict):
        return d
    calls = d.get("tool_calls")
    if not isinstance(calls, list) or not calls:
        return d
    fixed_calls: list[Any] = []
    changed = False
    for tc in calls:
        if not isinstance(tc, dict):
            fixed_calls.append(tc)
            continue
        call_id = str(tc.get("id") or "")
        fn = tc.get("function")
        if isinstance(fn, dict):
            raw = fn.get("arguments")
            safe = normalize_tool_arguments(raw, call_id=call_id)
            if safe != raw:
                tc = {**tc, "function": {**fn, "arguments": safe}}
                changed = True
        elif "arguments" in tc:
            # 中立格式残留（未经 to_dict 转换的裸 dict）
            raw = tc.get("arguments")
            safe = normalize_tool_arguments(raw, call_id=call_id)
            if safe != raw:
                tc = {**tc, "arguments": safe}
                changed = True
        fixed_calls.append(tc)
    if not changed:
        return d
    return {**d, "tool_calls": fixed_calls}


class OpenAIProvider(LLMProvider):
    name = "openai"
    # OpenAI 兼容族原生支持 `response_format`（json_object / json_schema）。
    # DeepSeek / 具名 OpenAI 兼容网关都继承本类，也走同一条下发路径。
    supports_response_format = True

    def __init__(
        self, api_key: str, base_url: str = "", *, key_ring: Any = None
    ) -> None:
        from app.config import settings as _settings  # 延迟导入：避免 providers ← config 循环

        kwargs: dict[str, Any] = {"api_key": api_key}
        if base_url:
            kwargs["base_url"] = base_url
        # 具名 UA：部分网关前置 Cloudflare 反滥用（如 opencode.ai），SDK 默认 UA 会 403。
        kwargs["default_headers"] = {"User-Agent": _settings.llm_http_user_agent}
        # 单次请求超时：没有它时，上游"建连成功但一直不返回"会让 await 永不返回，
        # 同步委派的子 Agent 会连带把父 turn 挂死（只能等 Go 侧回合超时兜底）。
        kwargs["timeout"] = float(_settings.llm_http_timeout)
        self._base_kwargs = dict(kwargs)
        self._client = AsyncOpenAI(**kwargs)
        # 多 key(DR 集中派):key_ring 提供各 provider 的活跃 key 集;client 按 key 缓存。
        # key_ring 为空/不可用时的兜底 = self._client(env 首 key)。
        self._key_ring = key_ring
        self._clients: dict[str, AsyncOpenAI] = {}


    async def chat_stream(
        self,
        messages: list[ChatMessage],
        model: str,
        *,
        # 0 = 不设人为上限：`_build_kwargs` 会省掉这个键，由上游用自身默认。
        max_tokens: int = 0,
        temperature: float = 0.7,
        tools: list[dict[str, Any]] | None = None,
        response_format: dict[str, Any] | None = None,
    ) -> AsyncIterator[ChatResponse]:
        kwargs = self._build_kwargs(
            messages, model, max_tokens, temperature, tools, response_format
        )
        kwargs["stream"] = True
        # 让上游在流的**最后**补一个只带 `usage` 的 chunk。
        #
        # 为什么必须有：OpenAI 兼容族的流式响应**默认不返回 usage** —— `choices` 里
        # 没有 token 计数，`chunk.usage` 恒为 None。于是下面 `input_tokens/output_tokens`
        # 一路保持 0，最终 `done` 事件带的是 0/0/0，网关落库成"有 45 行调用、token 全 0"，
        # 计费页因此永远显示 0。这不是统计坏了，是**从来没要过**这个数。
        #
        # 需要显式请求：`stream_options={"include_usage": True}`。它是 OpenAI 的扩展，
        # 部分自建网关/第三方代理不认（会 400），所以下面有降级路径。
        _stream_usage_wanted = (self.name, model) not in _WITHOUT_STREAM_USAGE
        if _stream_usage_wanted:
            kwargs["stream_options"] = {"include_usage": True}

        # M23：**提交点 = 这次 create() 成功返回** —— 它之前失败时还没 yield 任何 chunk，
        # 可以换一把 key 重试（401/403/429/5xx 换 key 往往立刻就好）；一旦进入下面的
        # chunk 循环，任何异常都**不**重试，否则会重复输出 + 重复计费。
        async def _create(client: Any) -> Any:
            # 只发 SDK 认的参数（如新 SDK 已移除 temperature，见 providers/sdk_compat.py）。
            drop_unsupported_params(client.chat.completions.create, kwargs)
            return await client.chat.completions.create(**kwargs)

        try:
            response = await call_with_key_retry(
                provider=self.name,
                resolve=self._resolve_client,
                call=_create,
                report_failure=self._report_failure,
            )
        except Exception as exc:
            # 降级：上游不认 `stream_options` 时**不能**因此让整轮对话失败 ——
            # 少一份用量统计，远好过用不了。记住 (provider, model)，后续请求不再发它，
            # 免得每个回合都先撞一次 400。
            if not (
                _stream_usage_wanted
                and _status_of(exc) in (400, 422)
                and _blames_stream_options(exc)
            ):
                raise
            _WITHOUT_STREAM_USAGE.add((self.name, model))
            kwargs.pop("stream_options", None)
            logger.warning(
                "provider %s / model %s 不接受 stream_options.include_usage（400），"
                "已降级为不带用量统计的流式请求；本回合的 token 统计将缺失。",
                self.name, model,
            )
            response = await call_with_key_retry(
                provider=self.name,
                resolve=self._resolve_client,
                call=_create,
                report_failure=self._report_failure,
            )

        tool_calls: list[dict[str, Any]] = []
        input_tokens = 0
        output_tokens = 0
        # 命中提示词缓存的输入 token（各家字段名不同，取不到即 0）：会话统计算命中率用
        cached_tokens = 0
        reasoning_content = ""
        usage_reported = False  # usage 是否已随 finish chunk 发出（避免重复累加）

        async for chunk in response:
            if not chunk.choices:
                # 最后一个 chunk 可能只有 usage
                if chunk.usage:
                    input_tokens = chunk.usage.prompt_tokens
                    output_tokens = chunk.usage.completion_tokens
                    cached_tokens = cached_tokens_from_usage(chunk.usage)
                continue

            delta = chunk.choices[0].delta

            # DeepSeek thinking mode：获取 reasoning_content（API 发送的是增量文本）
            if hasattr(delta, "reasoning_content") and delta.reasoning_content:
                reasoning_content += delta.reasoning_content  # 累积完整思考文本
                yield ChatResponse(
                    reasoning_content=delta.reasoning_content
                )  # 传递增量

            if delta.content:
                yield ChatResponse(content=delta.content)

            if delta.tool_calls:
                for tc in delta.tool_calls:
                    while len(tool_calls) <= tc.index:
                        tool_calls.append({"id": "", "name": "", "arguments": ""})
                    if tc.id:
                        tool_calls[tc.index]["id"] = tc.id
                    if tc.function:
                        if tc.function.name:
                            tool_calls[tc.index]["name"] = tc.function.name
                        if tc.function.arguments:
                            tool_calls[tc.index]["arguments"] += tc.function.arguments

            finish = chunk.choices[0].finish_reason
            if finish:
                # 捕获 Token 计数（可能和 finish_reason 在同一 chunk）
                if chunk.usage:
                    input_tokens = chunk.usage.prompt_tokens
                    output_tokens = chunk.usage.completion_tokens
                    cached_tokens = cached_tokens_from_usage(chunk.usage)
                parsed = [
                    ToolCall(id=tc["id"], name=tc["name"], arguments=tc["arguments"])
                    for tc in tool_calls
                    if tc["id"]
                ]
                yield ChatResponse(
                    tool_calls=parsed,
                    finish_reason="tool_calls" if parsed else (finish or "stop"),
                    input_tokens=input_tokens,
                    output_tokens=output_tokens,
                    cached_tokens=cached_tokens,
                )
                usage_reported = input_tokens > 0 or output_tokens > 0

        # 发出 token 统计（usage chunk 可能没有 finish_reason；
        # 若已随 finish chunk 发出则跳过，避免调用方把用量累加两次）
        if not usage_reported and (input_tokens > 0 or output_tokens > 0):
            yield ChatResponse(
                input_tokens=input_tokens,
                output_tokens=output_tokens,
                cached_tokens=cached_tokens,
                finish_reason="stop",
            )

    async def chat(
        self,
        messages: list[ChatMessage],
        model: str,
        *,
        # 0 = 不设人为上限（同 `chat_stream`）。
        max_tokens: int = 0,
        temperature: float = 0.7,
        tools: list[dict[str, Any]] | None = None,
        response_format: dict[str, Any] | None = None,
    ) -> ChatResponse:
        kwargs = self._build_kwargs(
            messages, model, max_tokens, temperature, tools, response_format
        )
        # M23：非流式调用的提交点 = 这次 create() 返回；失败时换一把 key 重试（见 key_retry）。
        async def _create(client: Any) -> Any:
            drop_unsupported_params(client.chat.completions.create, kwargs)
            return await client.chat.completions.create(**kwargs)

        resp = await call_with_key_retry(
            provider=self.name,
            resolve=self._resolve_client,
            call=_create,
            report_failure=self._report_failure,
        )

        choice = resp.choices[0]
        content = choice.message.content or ""
        tool_calls = []
        if choice.message.tool_calls:
            for tc in choice.message.tool_calls:
                tool_calls.append(
                    ToolCall(
                        id=tc.id, name=tc.function.name, arguments=tc.function.arguments
                    )
                )

        usage = resp.usage
        return ChatResponse(
            content=content,
            tool_calls=tool_calls,
            finish_reason=(
                "tool_calls" if tool_calls else (choice.finish_reason or "stop")
            ),
            input_tokens=usage.prompt_tokens if usage else 0,
            output_tokens=usage.completion_tokens if usage else 0,
            cached_tokens=cached_tokens_from_usage(usage),
        )

    async def embed(self, text: str, model: str) -> EmbeddingResponse:
        # M23：嵌入同样只在"这次调用返回之前"重试（一次 embed 没有"半途已提交"这回事）。
        async def _embed(client: Any) -> Any:
            return await client.embeddings.create(model=model, input=text)

        resp = await call_with_key_retry(
            provider=self.name,
            resolve=self._resolve_client,
            call=_embed,
            report_failure=self._report_failure,
        )
        usage = resp.usage
        return EmbeddingResponse(
            embedding=resp.data[0].embedding,
            tokens=usage.total_tokens if usage else 0,
        )

    async def close(self) -> None:
        clients = set(self._clients.values())
        clients.add(self._client)
        for c in clients:
            try:
                await c.close()
            except Exception:
                pass

    # ── helpers ──

    async def _resolve_client(self) -> tuple[Any, Any]:
        """返回本次请求使用的 client 与其 key 指纹。

        有 key_ring 时按 provider 取活跃 key（按 key 缓存 client）。取不到就**抛**：
        以前这里静默退回"用 placeholder 构造的 self._client"，于是拿假 key 打上游、
        收到一句真的 401（掩码尾缀是 placeholder 的），前端把它当成"用户的 key 失效"，
        而用户的 key 实测 200。宁可报"本机没有可用密钥"，也不要伪造上游的判决。
        """
        if self._key_ring is None:
            return self._client, None
        item = await self._key_ring.get_key(self.name)
        if item is None:
            diag = await self._key_ring.diagnose(self.name)
            logger.warning(
                "KeyRing 无可用 key for %s：%s（不回退到 placeholder，直接失败）",
                self.name,
                diag,
            )
            raise NoUsableKeyError(self.name, diag)
        key = item["key"]
        client = self._clients.get(key)
        if client is None:
            if len(self._clients) >= 8:
                self._clients.pop(next(iter(self._clients)))  # 简单 LRU 上限
            kwargs = dict(self._base_kwargs)
            kwargs["api_key"] = key
            client = AsyncOpenAI(**kwargs)
            self._clients[key] = client
        return client, item

    async def _report_failure(self, item: Any) -> None:
        if self._key_ring is not None and item is not None:
            try:
                await self._key_ring.report_failure(self.name, item["key"])
            except Exception:
                logger.exception("key ring report_failure failed")

    def _build_kwargs(
        self,
        messages: list[ChatMessage],
        model: str,
        max_tokens: int,
        temperature: float,
        tools: list[dict[str, Any]] | None,
        response_format: dict[str, Any] | None = None,
    ) -> dict[str, Any]:
        kwargs: dict[str, Any] = {
            "model": model,
            "messages": [_serialize_message(m) for m in messages],
            "temperature": temperature,
        }
        # `max_tokens <= 0` 表示**不限制**：这个键干脆不发，由 provider 用自身默认
        # （通常就是该模型的最大输出）。不能写成 0 发出去 —— OpenAI 协议把 0 当非法值
        # 直接 400；而随便填个大数又会在小窗口模型上被拒。不发才是"不设人为上限"。
        if max_tokens and max_tokens > 0:
            kwargs["max_tokens"] = max_tokens
        # 结构化输出（桌面端云端片段推理用）：**非空才写**。
        # 传 None/{} 给上游是两种不同的语义（None = 不约束、{} = 非法）—— 所以这里
        # 直接在空值时不写这个 key，而不是写 None 让 SDK 去猜。
        if response_format:
            kwargs["response_format"] = response_format
        # OpenCode（Zen / Go）要求请求带 `x-opencode-session`，否则直接
        # 400 MissingSessionID: "Request is missing x-opencode-session and cannot be
        # routed efficiently"。该头只影响对方的路由与 prompt 缓存，所以用**稳定 ID**：
        # 显式会话 ID > 请求 trace > 进程常量（见 `session_context.opencode_session_id`）。
        # **永不为空**：空值不是"等价于旧行为"，而是必然 400 —— 兜底就是为此存在。
        if self.name.startswith("opencode"):
            from app.providers.session_context import opencode_session_id  # 延迟导入：避免循环

            kwargs["extra_headers"] = {"x-opencode-session": opencode_session_id()}

        # 思考档位：**归一化之后**才发送。
        # 各 provider 对档位的词表不一致（`disabled/false/no/none/nothink/off` 都说"关"，
        # 而 SDK 只认 `minimal/low/medium/high`，没有 `max`、也没有统一的"关"）——
        # 直接透传会得到 400：我们实际踩过 `UNSUPPORTED_REASONING_EFFORT`
        # （`effort=medium` 发给 deepseek-flash）。
        # `normalize_reasoning_effort` 返回空串即表示"不要发送该字段"（退化为 provider 默认）。
        # 注：Anthropic 协议用的是 `thinking` 块，语义不同，故这条路径只覆盖 OpenAI 兼容族。
        # 思考档位（D2 起按**契约表**）：不只归一**值**，还决定参数**放哪** ——
        # OpenAI 兼容族是顶层 `reasoning_effort`，而 Anthropic 是 `thinking` 子对象、
        # Responses 是 `reasoning: {effort}`、DeepSeek 直连**根本没有**档位参数。
        # 只归一值会把字段发到不该去的地方（同样 400，且更难查）。
        from app.providers import reasoning_contract as _rc
        from app.providers.session_context import get_llm_effort

        _effort = get_llm_effort()
        reasoning_params = _rc.resolve(_effort, provider=self.name, model=model)
        if not reasoning_params and _rc.resolve_contract(self.name, model) is None:
            # **未匹配任何契约**：保持既有行为 —— 本类就是 OpenAI 兼容族，默认发顶层
            # `reasoning_effort`。否则"契约表上线"会把原本可用的第三方网关参数悄悄关掉。
            from app.providers.effort import normalize_reasoning_effort

            level = normalize_reasoning_effort(_effort)
            if level:
                reasoning_params = {"reasoning_effort": level}
        kwargs.update(reasoning_params)
        # ── 调试：检查消息序列中 tool 消息的配对 ──
        msgs = kwargs["messages"]
        for i, m in enumerate(msgs):
            if m.get("role") == "tool":
                prev = msgs[i - 1] if i > 0 else None
                if prev:
                    has_tc = bool(prev.get("tool_calls"))
                    logger.info(
                        "Tool msg #%d: prev role=%s has_tool_calls=%s tool_call_id=%s",
                        i,
                        prev.get("role"),
                        has_tc,
                        m.get("tool_call_id", ""),
                    )
        logger.info(
            "LLM call: model=%s msgs=%d roles=%s",
            model,
            len(msgs),
            [m.get("role") for m in msgs],
        )
        if tools:
            # 统一转为 OpenAI function 格式
            converted = []
            for t in tools:
                if "type" in t and t["type"] == "function":
                    converted.append(t)
                else:
                    converted.append({"type": "function", "function": t})
            kwargs["tools"] = converted
            kwargs["tool_choice"] = "auto"
        return kwargs
