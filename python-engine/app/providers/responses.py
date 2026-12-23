"""OpenAI **Responses API** provider（D2）。

## 为什么单独一个 provider

Responses（`POST /v1/responses`）与 chat/completions 是**两套请求/响应形状**，不是"换个 URL"：

| | chat/completions | Responses |
| --- | --- | --- |
| 输入 | `messages`（每项 `content` 是字符串或多模态数组） | `input` 项 + 顶层 `instructions`（system 独立出来） |
| 输出 | `choices[0].delta` | 事件流（`response.output_text.delta` / `response.completed`） |
| 推理 | 顶层 `reasoning_effort` | `reasoning: {effort, summary}` |
| 工具 | `tools[].function` | `tools[]` 顶层形状不同，调用以 `function_call` 输出项出现 |

硬塞进 `OpenAIProvider` 会让那一份代码同时维护两套形状（"两个 if 分支各自演化"），
所以这里独立实现，但**复用同一份对外契约**（`ChatResponse` / `ChatMessage` / `ToolCall`），
这样网关与上层完全无感。

## 实现要点

* **system 单独走 `instructions`** —— Responses 不把 system 放进 `input`，硬塞会 400。
* **推理档位走契约表**（`reasoning_contract.resolve`）：本 provider 的契约是 nested，
  所以产出 `{"reasoning": {"effort": ...}}` —— 与 chat/completions 的顶层字段不同。
* **失败不抛给上层形状**：HTTP 错误转成 `ChatResponse(finish_reason="error", message=...)`，
  与其它 provider 的错误语义一致（上层据此下发可诊断的 message）。
"""

from __future__ import annotations

import json
import logging
from collections.abc import AsyncIterator
from typing import Any

import httpx

from app.gateway.key_retry import KEY_SCOPED_STATUS
from app.gateway.key_ring import NoUsableKeyError
from app.gateway.provider import (
    ChatMessage,
    ChatResponse,
    LLMProvider,
    ToolCall,
    normalize_tool_arguments,
)

logger = logging.getLogger(__name__)

#: 是否为"思考摘要"事件（Responses 把推理摘要单独成流）。
_EV_TEXT = "response.output_text.delta"
_EV_REASONING = "response.reasoning_summary_text.delta"
_EV_ITEM_DONE = "response.output_item.done"
_EV_COMPLETED = "response.completed"
_EV_FAILED = "response.failed"


class ResponsesProvider(LLMProvider):
    """OpenAI Responses API 提供者。

    继承 `LLMProvider` 不只是形式：`app/main.py` 的 `providers: dict[str, LLMProvider]`
    一直把它当 LLMProvider 用（`chat` / `chat_stream` / `close` / `embed` 四件套齐全），
    但没有名义继承 ⇒ mypy 只能按赋值推断，于是"Responses 分支塞进 LLMProvider 字典"这件
    事在类型层是**看不见**的（同一原因也让构造签名逃过检查）。
    """

    name = "openai-responses"

    def __init__(
        self,
        api_key: str,
        base_url: str = "",
        *,
        timeout: float = 120.0,
        key_ring: Any = None,
    ) -> None:
        self._api_key = api_key
        #: keyset 托管时构造期拿到的只是占位 key，真实 key 每次调用从 KeyRing 取（见 `_resolve_key`）。
        self._key_ring = key_ring
        # Responses 挂在同一个 API 根下（/v1/responses）；调用方给的是 /v1 基址时去掉重复段。
        base = (base_url or "https://api.openai.com/v1").rstrip("/")
        if base.endswith("/responses"):
            base = base[: -len("/responses")]
        self._base = base
        self._timeout = timeout
        self._client: httpx.AsyncClient | None = None

    async def _resolve_key(self) -> tuple[str, Any]:
        """本次调用使用的 key。取不到就**抛**：把构造期的占位 key 发出去，上游会回一句
        "Your api key ****xxx is invalid"，前端据此判定用户的 key 失效 —— 而用户那把实测是好的。
        """
        if self._key_ring is None:
            return self._api_key, None
        item = await self._key_ring.get_key(self.name)
        if item is None:
            raise NoUsableKeyError(self.name, await self._key_ring.diagnose(self.name))
        return str(item["key"]), item

    async def _report_key_scoped(self, item: Any, status: int) -> None:
        """只有 401/403/429 才算这把凭证自己的错（与 `key_retry.is_key_scoped_failure` 同口径）。"""
        if self._key_ring is None or item is None or status not in KEY_SCOPED_STATUS:
            return
        try:
            await self._key_ring.report_failure(self.name, str(item["key"]))
        except Exception:  # noqa: BLE001 - 记账失败不打断调用方
            logger.exception("key ring report_failure failed")

    async def _get_client(self) -> httpx.AsyncClient:
        if self._client is None:
            self._client = httpx.AsyncClient(timeout=self._timeout)
        return self._client

    async def close(self) -> None:
        if self._client is not None:
            await self._client.aclose()
            self._client = None

    # ── 请求体构造（纯逻辑，可单测） ──────────────────────────────────────

    def build_payload(
        self,
        messages: list[ChatMessage],
        model: str,
        *,
        # 0 = 不设人为上限：`build_payload` 会省掉 `max_output_tokens` 这个键。
        max_tokens: int = 0,
        temperature: float = 0.7,
        tools: list[dict[str, Any]] | None = None,
        effort: str = "",
        stream: bool = True,
    ) -> dict[str, Any]:
        """把中立消息组装成 Responses 的请求体。

        **system 提取到 `instructions`**：Responses 不接受 `input` 里的 system 角色项。
        """
        instructions: list[str] = []
        items: list[dict[str, Any]] = []
        for m in messages:
            role = getattr(m, "role", "user")
            content = getattr(m, "content", "") or ""
            tool_calls = getattr(m, "tool_calls", None)
            tool_call_id = getattr(m, "tool_call_id", "") or ""

            if role == "system":
                if content.strip():
                    instructions.append(content)
                continue
            if role == "tool":
                # 工具结果在 Responses 里是 function_call_output 项。
                items.append({
                    "type": "function_call_output",
                    "call_id": tool_call_id,
                    "output": content,
                })
                continue
            if role == "assistant" and tool_calls:
                items.append({
                    "type": "message",
                    "role": "assistant",
                    "content": [{"type": "output_text", "text": content}] if content else [],
                })
                for tc in tool_calls:
                    items.append({
                        "type": "function_call",
                        "call_id": tc.id,
                        "name": tc.name,
                        # 历史里的半截 arguments（max_tokens 截断）同样会让上游
                        # 拒绝整轮请求 —— 与 chat/completions 路径同口径归一化。
                        "arguments": normalize_tool_arguments(
                            tc.arguments, call_id=tc.id
                        ),
                    })
                continue
            # user / assistant 普通文本
            text_type = "output_text" if role == "assistant" else "input_text"
            items.append({
                "type": "message",
                "role": role,
                "content": [{"type": text_type, "text": content}],
            })

        payload: dict[str, Any] = {
            "model": model,
            "input": items,
            "stream": stream,
        }
        # 与 OpenAI 同口径：`max_tokens <= 0` = **不限制**，键干脆不发，由上游用自身
        # 默认（通常是该模型最大输出）。早先无条件写入，0 会被上游当非法值拒掉。
        if max_tokens and max_tokens > 0:
            payload["max_output_tokens"] = max_tokens
        if instructions:
            payload["instructions"] = "\n\n".join(instructions)
        if tools:
            # chat/completions 的 {"type":"function","function":{...}} → Responses 的扁平形状。
            payload["tools"] = [
                {
                    "type": "function",
                    "name": (t.get("function") or {}).get("name", ""),
                    "description": (t.get("function") or {}).get("description", ""),
                    "parameters": (t.get("function") or {}).get("parameters", {}),
                }
                for t in tools
            ]
        # 推理档位：**走契约表**（本 provider 是 nested 形态）。
        from app.providers.reasoning_contract import resolve as resolve_reasoning

        payload.update(resolve_reasoning(effort, provider=self.name, model=model))
        return payload

    # ── 流式 ─────────────────────────────────────────────────────────────

    async def chat_stream(
        self,
        messages: list[ChatMessage],
        model: str,
        *,
        max_tokens: int = 0,
        temperature: float = 0.7,
        tools: list[dict[str, Any]] | None = None,
        response_format: dict[str, Any] | None = None,
    ) -> AsyncIterator[ChatResponse]:
        # Responses API 的结构化输出走 `text.format`，与 OpenAI 式 `response_format`
        # 不是同一个字段；本类 `supports_response_format` 保持 False，网关不会下发。
        # 这里保留同名参数只是为了接口形状与基类一致。
        from app.providers.session_context import get_llm_effort

        payload = self.build_payload(
            messages, model, max_tokens=max_tokens, temperature=temperature,
            tools=tools, effort=get_llm_effort(), stream=True,
        )
        url = f"{self._base}/responses"
        try:
            api_key, item = await self._resolve_key()
        except NoUsableKeyError as exc:
            yield ChatResponse(finish_reason="error", message=str(exc))
            return
        headers = {
            "Authorization": f"Bearer {api_key}",
            "Content-Type": "application/json",
            "Accept": "text/event-stream",
        }
        client = await self._get_client()
        try:
            async with client.stream("POST", url, json=payload, headers=headers) as resp:
                if resp.status_code >= 300:
                    body = (await resp.aread()).decode("utf-8", "replace")[:400]
                    logger.warning("responses: HTTP %d: %s", resp.status_code, body)
                    await self._report_key_scoped(item, resp.status_code)
                    yield ChatResponse(
                        finish_reason="error",
                        message=f"responses API error {resp.status_code}: {body}",
                    )
                    return
                async for chunk in self._parse_stream(resp):
                    yield chunk
        except httpx.HTTPError as exc:
            logger.warning("responses: transport error: %s", exc)
            yield ChatResponse(finish_reason="error", message=f"responses transport error: {exc}")

    async def _parse_stream(self, resp: httpx.Response) -> AsyncIterator[ChatResponse]:
        """把 Responses 的 SSE 事件翻成 ChatResponse。**纯解析**，不碰网络。"""
        tool_calls: list[ToolCall] = []
        input_tokens = 0
        output_tokens = 0
        cached_tokens = 0
        done = False
        # H11：畸形帧不再"静默跳过"，而是计数 —— 它会让这一回合少掉事件
        # （例如少一个 function_call），必须能出现在失败原因里，否则排查时无从下手。
        malformed = 0

        async for line in resp.aiter_lines():
            if not line or not line.startswith("data:"):
                continue
            raw = line[len("data:"):].strip()
            if not raw or raw == "[DONE]":
                continue
            try:
                evt = json.loads(raw)
            except json.JSONDecodeError:
                malformed += 1
                continue
            etype = str(evt.get("type", ""))

            if etype == _EV_TEXT:
                delta = str(evt.get("delta", ""))
                if delta:
                    yield ChatResponse(content=delta)
            elif etype == _EV_REASONING:
                delta = str(evt.get("delta", ""))
                if delta:
                    yield ChatResponse(reasoning_content=delta)
            elif etype == _EV_ITEM_DONE:
                item = evt.get("item") or {}
                if item.get("type") == "function_call":
                    tool_calls.append(ToolCall(
                        id=str(item.get("call_id") or item.get("id") or ""),
                        name=str(item.get("name") or ""),
                        arguments=str(item.get("arguments") or "{}"),
                    ))
            elif etype == _EV_COMPLETED:
                usage = (evt.get("response") or {}).get("usage") or {}
                input_tokens = int(usage.get("input_tokens") or 0)
                output_tokens = int(usage.get("output_tokens") or 0)
                details = usage.get("input_tokens_details") or {}
                cached_tokens = int(details.get("cached_tokens") or 0)
                done = True
            elif etype == _EV_FAILED:
                err = (evt.get("response") or {}).get("error") or {}
                yield ChatResponse(
                    finish_reason="error",
                    message=f"responses failed: {err.get('message') or err}",
                )
                return

        # H11：**合法终态**才允许提交这一回合。
        #
        # 旧实现的两个漏洞：
        #   · 收集到 tool_calls 就无条件 yield —— 流被截断（没有 `completed`）时，
        #     partial attempt 仍然会执行工具，副作用落在一次"没成功"的回合里；
        #   · 既没工具也没 `completed` 时什么都不产出 —— 调用方拿到空流，
        #     要么当成功、要么卡住（取决于上层写法）。
        # 现在两者都收敛成显式失败，并把畸形帧数写进原因。
        if done:
            if tool_calls:
                yield ChatResponse(
                    tool_calls=tool_calls,
                    finish_reason="tool_calls",
                    input_tokens=input_tokens,
                    output_tokens=output_tokens,
                    cached_tokens=cached_tokens,
                )
            else:
                yield ChatResponse(
                    finish_reason="stop",
                    input_tokens=input_tokens,
                    output_tokens=output_tokens,
                    cached_tokens=cached_tokens,
                )
            return

        detail = "stream ended without a terminal event"
        if tool_calls:
            detail += f"; dropped {len(tool_calls)} tool call(s) from an incomplete attempt"
        if malformed:
            detail += f"; {malformed} malformed SSE frame(s)"
        logger.warning("responses: incomplete attempt: %s", detail)
        yield ChatResponse(finish_reason="error", message=f"responses stream incomplete: {detail}")

    # ── 非流式 ───────────────────────────────────────────────────────────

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
        from app.providers.session_context import get_llm_effort

        payload = self.build_payload(
            messages, model, max_tokens=max_tokens, temperature=temperature,
            tools=tools, effort=get_llm_effort(), stream=False,
        )
        try:
            api_key, item = await self._resolve_key()
        except NoUsableKeyError as exc:
            return ChatResponse(finish_reason="error", message=str(exc))
        headers = {"Authorization": f"Bearer {api_key}", "Content-Type": "application/json"}
        client = await self._get_client()
        try:
            resp = await client.post(f"{self._base}/responses", json=payload, headers=headers)
        except httpx.HTTPError as exc:
            return ChatResponse(finish_reason="error", message=f"responses transport error: {exc}")
        if resp.status_code >= 300:
            await self._report_key_scoped(item, resp.status_code)
            return ChatResponse(
                finish_reason="error",
                message=f"responses API error {resp.status_code}: {resp.text[:400]}",
            )
        return self.parse_response(resp.json())

    def parse_response(self, body: dict[str, Any]) -> ChatResponse:
        """解析非流式响应（**纯函数**，可单测）。"""
        text_parts: list[str] = []
        tool_calls: list[ToolCall] = []
        for item in body.get("output") or []:
            itype = item.get("type")
            if itype == "message":
                for part in item.get("content") or []:
                    if part.get("type") in ("output_text", "text"):
                        text_parts.append(str(part.get("text") or ""))
            elif itype == "function_call":
                tool_calls.append(ToolCall(
                    id=str(item.get("call_id") or item.get("id") or ""),
                    name=str(item.get("name") or ""),
                    arguments=str(item.get("arguments") or "{}"),
                ))
        usage = body.get("usage") or {}
        details = usage.get("input_tokens_details") or {}
        finish = "tool_calls" if tool_calls else "stop"
        if body.get("status") == "incomplete":
            finish = "length"
        return ChatResponse(
            content="".join(text_parts),
            tool_calls=tool_calls,
            finish_reason=finish,
            input_tokens=int(usage.get("input_tokens") or 0),
            output_tokens=int(usage.get("output_tokens") or 0),
            cached_tokens=int(details.get("cached_tokens") or 0),
            model=str(body.get("model") or ""),
        )

    async def embed(self, text: str, model: str | None = None) -> Any:
        """嵌入：Responses 不提供 embed。**如实拒绝**而不是返回空向量（空向量会污染检索）。"""
        raise NotImplementedError(
            "Responses API has no embeddings endpoint; configure a chat-completions "
            "provider (or a dedicated embeddings provider) for embed()."
        )
