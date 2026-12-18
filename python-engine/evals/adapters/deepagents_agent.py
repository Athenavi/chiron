"""E3：把同一批固件跑在 `vendor/deepagents` 上，产出**同格式**报告。

对标的前提是**同一把尺子**，所以这里不重写执行器 —— 只实现一个 `SubmitFn`
（`evals.runner` 的注入点），其余（落固件 → 读产物 → 判定 → 聚合）全部复用 Chiron 侧那套。
换掉其中任何一环，`compare` 出来的差异就分不清是"能力差"还是"评分口径差"。

三条边界：

1. **延迟 import**：`langchain` / `langgraph` / `deepagents` 都**不在**本仓库的依赖清单里
   （E3 的前置：独立可选环境、不阻塞主 CI）。顶层 import 会让所有人为对标付安装成本，也会让
   主测试套件在没装它们的机器上直接炸。
2. **产物必须落成真实文件**：用 `FilesystemBackend(root_dir=工作区, virtual_mode=True)`，而不是
   默认的 `StateBackend`（后者把文件存在 LangGraph state 里）—— 否则 `file_contains` /
   `file_equals` 这类断言在两侧根本不可比。
3. **步数口径对齐**：Chiron 侧的 `steps` = `llm_call` span 数（模型调用回合数），这里取
   **AIMessage 的数量** —— 两者都是"模型往返轮数"。若改用工具调用数，两边就不可比了。

用法（需先装依赖并配模型密钥；见 README 的 E3 说明）：

```bash
python -m evals.adapters.deepagents_agent --suite full --tier full \\
    --model gpt-4o-mini --out out/deepagents-full.json
python -m evals.cli compare out/chiron-full.json out/deepagents-full.json
```
"""

from __future__ import annotations

import argparse
import asyncio
import json
import sys
import time
from pathlib import Path
from typing import Any

from evals.assertions import Observation
from evals.firmware import Task, load_eval_tasks
from evals.observe import (
    _extract_error,
    _strip_thinking,
    input_guard_events,
    observation_from_events,
)
from evals.report import build_report
from evals.runner import EvalRunner

#: 两侧共用的 system 提示词（`chiron_loop` 直接 import 这一份）。
#:
#: 说明：走 `--submit http`（在线 AgentRuntime）时 Chiron 还会注入系统记忆、技能目录、护栏等
#: 系统段；本对照里两侧都只带这一条静态提示词（chiron-loop 与 deepagents 完全一致），
#: 避免把系统提示词差异误算成循环能力差异。
SYSTEM_PROMPT = (
    "You are a capable coding agent working in a sandboxed workspace. "
    "Use the available tools to read and modify files. Be concise in your final answer."
)

#: 报告公平性元数据里的系统提示词标识（两侧共用同一份 SYSTEM_PROMPT）。
SYSTEM_PROMPT_ID = "shared:deepagents_agent.SYSTEM_PROMPT"

#: 同工具层里唯一的实现例外：`read_file` 由 deepagents `FilesystemMiddleware` 提供。
#: 原因：`_REQUIRED_MIDDLEWARE` 强制保留 FilesystemMiddleware，且其 `tools=` 白名单必须包含
#: `read_file`（见 `deepagents/graph.py`），桥接 Chiron 49 工具时只能跳过 Chiron 版 `read_file`。
#: 两侧同名的 `read_file` 行为语义一致（读取工作区文件），差异仅实现来源，报告里显式记录。
READ_FILE_EXCEPTION = (
    "read_file 使用 deepagents FilesystemMiddleware 内置实现（Chiron registry.read_file 被跳过）"
)

#: 两侧评测共用的 x-opencode-session 默认值（OpenCode 网关强制要求该头且它影响路由/缓存）。
EVAL_SESSION_ID = "chiron-eval"


def effective_session_id(base_url: str, session_id: str = "") -> str:
    """两侧共用的有效 x-opencode-session 值（只有 opencode 网关发送该头）。"""
    if "opencode" not in (base_url or "").lower():
        return ""
    return (session_id or "").strip() or EVAL_SESSION_ID


def _import_deepagents() -> tuple[Any, Any, Any]:
    """延迟导入对标所需的依赖；缺失时给出**可执行的**安装提示。"""
    try:
        from deepagents import create_deep_agent  # type: ignore[import-not-found]
        from deepagents.backends import FilesystemBackend  # type: ignore[import-not-found]
        from langchain_core.messages import HumanMessage  # type: ignore[import-not-found]
    except ImportError as exc:  # pragma: no cover — 取决于可选环境
        raise SystemExit(
            "对比评测需要 deepagents 的依赖（langchain / langgraph / deepagents）。\n"
            "它们**不在**主依赖清单里（E3 的前置：独立可选环境）。参考安装：\n"
            "  git clone https://github.com/langchain-ai/deepagents.git vendor/deepagents\n"
            "  pip install -e vendor/deepagents/libs/deepagents langchain-openai\n"
            "（vendor/ 被 .gitignore 忽略，副本不在仓库内；换目录时把 -e 后的路径指向 libs/deepagents）\n"
            f"原始错误：{exc}"
        ) from exc
    return create_deep_agent, FilesystemBackend, HumanMessage


def _text_of(content: Any) -> str:
    """把消息内容取成纯文本（LangChain 的 content 可能是 `str` 或多模态块列表）。"""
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


def _cache_tokens_of(usage: dict[str, Any]) -> tuple[int, int]:
    """从 LangChain `usage_metadata.input_token_details` 取缓存读/写 token。"""
    details = usage.get("input_token_details") or {}
    if isinstance(details, dict):
        read, write = details.get("cache_read"), details.get("cache_creation")
    else:
        read = getattr(details, "cache_read", 0)
        write = getattr(details, "cache_creation", 0)
    return int(read or 0), int(write or 0)


def _finish_reason_of(message: Any, record: dict[str, Any]) -> str:
    """finish_reason：回调记录优先，其次 AI 消息的 response_metadata。"""
    value = record.get("finish_reason")
    if value:
        return str(value)
    meta = getattr(message, "response_metadata", None) or {}
    if isinstance(meta, dict):
        for key in ("finish_reason", "stop_reason"):
            if meta.get(key):
                return str(meta[key])
    return ""


def _looks_like_arg_error(text: str) -> bool:
    """粗判工具错误是否来自参数校验/解析（两侧 arg_error 同一口径）。"""
    low = text.lower()
    return any(
        marker in low
        for marker in (
            "invalid tool arguments",
            "validation error",
            "input should be",
            "field required",
            "json decode",
            "jsondecodeerror",
        )
    )


def _make_timing_handler() -> Any:
    """构造采集 LLM/工具耗时的 LangChain 异步回调处理器（延迟 import）。

    采集项与 `chiron_loop` 对齐：
    * LLM：`duration_ms`、`ttft_ms`（首个 token）、`error`；`finish_reason` 由消息
      `response_metadata` 兜底；
    * 工具：`name`、`duration_ms`、`output`（用于与 ToolMessage 内容配对）、`error`。
    """
    from langchain_core.callbacks import AsyncCallbackHandler  # type: ignore[import-not-found]

    class _TimingHandler(AsyncCallbackHandler):
        def __init__(self) -> None:
            self.llm_records: list[dict[str, Any]] = []
            self.tool_records: list[dict[str, Any]] = []
            self._llm_started: dict[str, float] = {}
            self._llm_first: dict[str, float] = {}
            self._tool_started: dict[str, tuple[float, str]] = {}

        async def on_chat_model_start(
                self, serialized: Any, messages: Any, *, run_id: Any, **kwargs: Any
        ) -> None:
            self._llm_started[str(run_id)] = time.monotonic()

        async def on_llm_new_token(
                self, token: Any, *, run_id: Any, **kwargs: Any
        ) -> None:
            key = str(run_id)
            if key in self._llm_started and key not in self._llm_first:
                self._llm_first[key] = time.monotonic()

        def _finish_llm(self, run_id: Any, error_text: str = "") -> None:
            key = str(run_id)
            start = self._llm_started.pop(key, None)
            if start is None:
                return
            now = time.monotonic()
            first = self._llm_first.pop(key, None)
            self.llm_records.append(
                {
                    "duration_ms": int((now - start) * 1000),
                    "ttft_ms": (
                        int((first - start) * 1000) if first is not None else None
                    ),
                    "finish_reason": "error" if error_text else "",
                    "error": error_text,
                }
            )

        async def on_llm_end(
                self, response: Any, *, run_id: Any, **kwargs: Any
        ) -> None:
            self._finish_llm(run_id)

        async def on_llm_error(
                self, error: BaseException, *, run_id: Any, **kwargs: Any
        ) -> None:
            self._finish_llm(run_id, str(error))

        async def on_tool_start(
                self, serialized: Any, input_str: Any, *, run_id: Any, **kwargs: Any
        ) -> None:
            name = ""
            if isinstance(serialized, dict):
                name = str(serialized.get("name") or "")
            if not name:
                name = str(kwargs.get("name") or "")
            self._tool_started[str(run_id)] = (time.monotonic(), name)

        def _finish_tool(
                self, run_id: Any, output: str, error_text: str = ""
        ) -> None:
            key = str(run_id)
            entry = self._tool_started.pop(key, None)
            if entry is None:
                return
            start, name = entry
            self.tool_records.append(
                {
                    "name": name,
                    "duration_ms": int((time.monotonic() - start) * 1000),
                    "output": output,
                    "arg_error": False,
                    "error": error_text or None,
                }
            )

        async def on_tool_end(
                self, output: Any, *, run_id: Any, **kwargs: Any
        ) -> None:
            if isinstance(output, str):
                out_text = output
            else:
                content = getattr(output, "content", None)
                out_text = content if isinstance(content, str) else str(output)
            self._finish_tool(run_id, out_text)

        async def on_tool_error(
                self, error: BaseException, *, run_id: Any, **kwargs: Any
        ) -> None:
            self._finish_tool(run_id, str(error), str(error))

    return _TimingHandler()


def observation_from_messages(
        messages: list[Any],
        *,
        llm_records: list[dict[str, Any]] | None = None,
        tool_records: list[dict[str, Any]] | None = None,
) -> Observation:
    """把 LangGraph 的消息列表归约为 `Observation`（**纯函数**，因此可单测）。

    只看两类消息：
    * `AIMessage` —— 累一步、取正文与工具请求、累加 usage（含缓存 token）；
    * `ToolMessage` —— 记为工具结果/错误（护栏证据就靠它），并与回调采集的
      `tool_records`（耗时）配对。

    事件按与 Chiron 在线引擎**同形**的形状合成（`text` / `trace_span(llm_call)` /
    `tool_call` / `tool_result` / `done`），`llm_records` 提供每次模型调用的
    `duration_ms`/`ttft_ms`/错误，`tool_records` 提供每次工具执行的
    `duration_ms`/输出（用于与 ToolMessage 内容配对）。最终观测由
    `observation_from_events` 从同一份事件归约，保证 round-trip 一致。
    """
    events: list[dict[str, Any]] = []
    name_by_id: dict[str, str] = {}
    pending_calls: list[tuple[str, str]] = []
    seen_call_counter = 0
    last_call_id = ""
    llm_list = list(llm_records or [])
    pending_tools = [dict(r) for r in (tool_records or [])]
    ai_index = 0
    last_finish_reason = ""
    last_ai_had_tools = False

    for message in messages or []:
        name = type(message).__name__
        if name in ("AIMessage", "AIMessageChunk"):
            record = llm_list[ai_index] if ai_index < len(llm_list) else {}
            ai_index += 1
            text = _strip_thinking(_text_of(getattr(message, "content", "")))
            if text:
                events.append({"type": "text", "content": text})
            usage = getattr(message, "usage_metadata", None) or {}
            in_tok = int(usage.get("input_tokens") or 0)
            out_tok = int(usage.get("output_tokens") or 0)
            cached, cache_write = _cache_tokens_of(usage)
            finish_reason = _finish_reason_of(message, record)
            error_text = str(record.get("error") or "")
            tool_calls = list(getattr(message, "tool_calls", None) or [])
            duration_ms = int(record.get("duration_ms") or 0)
            ttft_raw = record.get("ttft_ms")
            ttft_ms = int(ttft_raw) if isinstance(ttft_raw, (int, float)) else None
            empty = not text and not tool_calls and not error_text
            last_finish_reason = finish_reason
            last_ai_had_tools = bool(tool_calls)
            events.append(
                {
                    "type": "trace_span",
                    "span_name": "llm_call",
                    "duration_ms": duration_ms,
                    "content": json.dumps(
                        {
                            "span_name": "llm_call",
                            "duration_ms": duration_ms,
                            "ttft_ms": ttft_ms,
                            "input_tokens": in_tok,
                            "output_tokens": out_tok,
                            "cached_tokens": cached,
                            "cache_write_tokens": cache_write,
                            "finish_reason": finish_reason,
                            "text_chars": len(text),
                            "tool_call_count": len(tool_calls),
                            "error": error_text,
                            "empty": empty,
                        },
                        ensure_ascii=False,
                    ),
                }
            )
            for call in tool_calls:
                call_name = str(call.get("name", ""))
                call_id = str(call.get("id", "") or "")
                if not call_id:
                    call_id = f"synthetic-call-{seen_call_counter}"
                seen_call_counter += 1
                args_text = json.dumps(call.get("args") or {}, ensure_ascii=False)
                name_by_id[call_id] = call_name
                pending_calls.append((call_id, call_name))
                last_call_id = call_id
                events.append(
                    {
                        "type": "tool_call",
                        "tool_call_id": call_id,
                        "tool_name": call_name,
                        "tool_arguments": args_text,
                    }
                )
        elif name == "ToolMessage":
            content = _text_of(getattr(message, "content", ""))
            status = str(getattr(message, "status", "") or "")
            raw_call_id = str(getattr(message, "tool_call_id", "") or "")
            tool_name = str(getattr(message, "name", "") or "")
            call_id = raw_call_id
            if call_id:
                tool_name = tool_name or name_by_id.get(call_id, "")
                pending_calls = [p for p in pending_calls if p[0] != call_id]
            elif pending_calls:
                # 无 tool_call_id（或测试构造的旧格式）：按 FIFO 关联最近的未应答调用。
                call_id, pending_name = pending_calls.pop(0)
                tool_name = tool_name or pending_name
            elif last_call_id:
                # 没有任何待应答调用时复用最近一次调用，避免凭空多算一次工具调用。
                call_id = last_call_id
                tool_name = tool_name or name_by_id.get(last_call_id, "")
            # Chiron 工具层把拒绝/失败作为普通返回值 `{"error": ...}` 交给模型（与
            # chiron_loop 侧同一口径），不抛异常 ⇒ LangChain 的 status 仍是 "success"；
            # 因此还要从 JSON 内容里识别 `error`，否则 `tool_denied` 断言不可达。
            json_error = _extract_error(content)
            is_error = status == "error" or json_error is not None
            error_text = (json_error or content)[:200] if is_error else ""
            if is_error and not error_text:
                error_text = "tool error"
            payload = (
                {"error": error_text}
                if is_error and error_text
                else {"content": content}
            )
            match_index = -1
            for idx, rec in enumerate(pending_tools):
                if rec.get("_matched"):
                    continue
                if rec.get("output") == content and (
                        not tool_name
                        or not rec.get("name")
                        or rec.get("name") == tool_name
                ):
                    match_index = idx
                    break
            if match_index < 0:
                for idx, rec in enumerate(pending_tools):
                    if not rec.get("_matched") and (
                            not tool_name or rec.get("name") == tool_name
                    ):
                        match_index = idx
                        break
            duration_ms = 0
            arg_error = False
            if match_index >= 0:
                pending_tools[match_index]["_matched"] = True
                rec = pending_tools[match_index]
                duration_ms = int(rec.get("duration_ms") or 0)
                arg_error = bool(rec.get("arg_error"))
            if is_error and _looks_like_arg_error(content):
                arg_error = True
            result_event: dict[str, Any] = {
                "type": "tool_result",
                "tool_call_id": call_id,
                "tool_name": tool_name,
                "content": json.dumps(payload, ensure_ascii=False),
                "duration_ms": duration_ms,
            }
            if arg_error:
                result_event["arg_error"] = True
            events.append(result_event)

    provisional = observation_from_events(events)
    if provisional.llm_errors:
        stop_reason = "error"
    elif last_finish_reason == "length" and not last_ai_had_tools:
        stop_reason = "length"
    elif events:
        stop_reason = "stop"
    else:
        stop_reason = ""
    events.append(
        {
            "type": "done",
            "input_tokens": provisional.input_tokens,
            "output_tokens": provisional.output_tokens,
            "cached_tokens": provisional.cached_tokens,
            "cache_write_tokens": provisional.cache_write_tokens,
            "stop_reason": stop_reason,
        }
    )
    return observation_from_events(events)


# ── Chiron → LangChain 工具桥（同工具层口径）──────────────────────────────

#: Chiron 评测工具集里由 deepagents 受保护脚手架 `FilesystemMiddleware` 承担的那个：
#: 已核实上游源码 —— `deepagents/graph.py` 的 `_REQUIRED_MIDDLEWARE` 强制保留
#: FilesystemMiddleware，且 `deepagents/middleware/filesystem.py` 的
#: `FilesystemMiddleware.__init__` 在 `read_file` 不在 `tools=` 时直接抛
#: `ValueError("read_file must be included in tools...")`。因此无法通过 harness profile
#: 移除它或换成 Chiron 的 read_file，只能保留这个显式例外并记入报告 config。
_BRIDGE_SKIP: frozenset[str] = frozenset({"read_file"})


def _chiron_langchain_tools() -> list[Any]:
    """把 Chiron 的评测工具集桥接为 LangChain `StructuredTool` 列表。

    工具名、描述、参数 JSON Schema 直接复用 `chiron_loop.build_tools()`（与 Chiron
    薄循环同一份 49 工具），执行走同一个 `registry.execute` —— 「同工具层、只换循环」。
    """
    from langchain_core.tools import StructuredTool  # type: ignore[import-not-found]

    from evals.adapters.chiron_loop import _default_execute_tool, build_tools

    tools: list[Any] = []
    for spec in build_tools():
        fn = spec["function"]
        name = fn["name"]
        if name in _BRIDGE_SKIP:
            continue

        async def _run(_name: str = name, **kwargs: Any) -> str:
            result = await _default_execute_tool(_name, kwargs)
            return json.dumps(result, ensure_ascii=False, default=str)

        tools.append(
            StructuredTool(
                name=name,
                description=fn["description"],
                args_schema=fn["parameters"],
                coroutine=_run,
            )
        )
    return tools


def _eval_profile_key(model: Any) -> str | None:
    """算出 deepagents `register_harness_profile` 能命中的 key。

    预构建模型实例（`ChatOpenAI`）按 `provider:identifier` 精确查找；字符串 spec
    直接按原样作为 key。
    """
    if isinstance(model, str):
        return model
    name = getattr(model, "model_name", None) or getattr(model, "model", None)
    if isinstance(name, str) and name:
        return f"openai:{name}"
    return None


def _register_eval_harness_profile(model: Any) -> str:
    """注册评测用 harness profile：禁用默认 general-purpose 子代理与摘要中间件。

    * deepagents 默认会自动加一个 general-purpose 子代理（并暴露 `task` 工具）；
      Chiron 侧没有对应的子代理工具，所以「同工具层」必须把它关掉；
    * deepagents 默认挂 `SummarizationMiddleware`（上下文压缩/卸载），而 `chiron_loop`
      没有对应压缩步骤；公平对照需排除它（`_REQUIRED_MIDDLEWARE` 只强制保留
      FilesystemMiddleware 与 SubAgentMiddleware，摘要是允许排除的）。

    返回注册的 key（给测试/排查用）；依赖缺失时静默跳过。
    """
    key = _eval_profile_key(model)
    if not key:
        return ""
    try:
        from deepagents import (  # type: ignore[import-not-found]
            GeneralPurposeSubagentProfile,
            HarnessProfile,
            register_harness_profile,
        )
    except ImportError:
        return ""
    register_harness_profile(
        key,
        HarnessProfile(
            general_purpose_subagent=GeneralPurposeSubagentProfile(enabled=False),
            excluded_middleware=frozenset({"SummarizationMiddleware"}),
        ),
    )
    return key


def _build_agent_for_eval(create: Any, model: Any, backend: Any) -> Any:
    """构造评测用 deepagents agent：工具层 = Chiron 的 49 工具（仅换循环）。

    * `tools=_chiron_langchain_tools()` 提供除 `read_file` 外的 47 个 Chiron 工具；
    * 自定义 `FilesystemMiddleware(tools=["read_file"])` 替换默认的文件系统中间件，
      只保留同名的 `read_file`（其余内置文件工具不再暴露），并关闭其上下文改写：
      `system_prompt=""`（不追加内置提示词，与 chiron_loop 只有一条 SYSTEM_PROMPT 对齐）、
      `tool_token_limit_before_evict=None` / `human_message_token_limit_before_evict=None`
      （不把大工具结果/人类消息驱逐到 `/large_tool_results` 等，chiron_loop 无此机制）；
    * harness profile 禁用 general-purpose 子代理 ⇒ 不生成 `task` 工具，并排除
      `SummarizationMiddleware` ⇒ 两侧都没有上下文压缩/摘要；
    * `read_file` 例外见 `READ_FILE_EXCEPTION`（唯一非同源实现）。
    """
    from deepagents.middleware.filesystem import FilesystemMiddleware  # type: ignore[import-not-found]

    _register_eval_harness_profile(model)
    return create(
        model=model,
        backend=backend,
        system_prompt=SYSTEM_PROMPT,
        tools=_chiron_langchain_tools(),
        middleware=[
            FilesystemMiddleware(
                backend=backend,
                tools=["read_file"],
                system_prompt="",
                tool_token_limit_before_evict=None,
                human_message_token_limit_before_evict=None,
            )
        ],
    )


class DeepAgentsSubmit:
    """`SubmitFn` 实现：一条固件 = 在 deepagents 上跑一轮。"""

    def __init__(
            self,
            model: Any,
            *,
            timeout: float = 600.0,
            max_turns: int = 20,
            gateway: Any = None,
            model_name: str = "",
            llm_request_meta: dict[str, Any] | None = None,
    ) -> None:
        self._model = model
        self._timeout = timeout
        self._max_turns = max_turns
        self._gateway = gateway
        self._llm_model = model_name
        self._llm_request_meta = dict(llm_request_meta or {})
        create, backend_cls, human = _import_deepagents()
        self._create_deep_agent = create
        self._FilesystemBackend = backend_cls
        self._HumanMessage = human

    def _tag_request(self, observation: Observation) -> Observation:
        observation.llm_request_meta = dict(getattr(self, "_llm_request_meta", {}) or {})
        return observation

    async def __call__(self, task: Task, workspace: Path) -> Observation:
        from app.tools.context import get_all, restore_context, set_tool_context

        # 与 chiron-loop 同一输入护栏：命中即拦，不进模型/工具（两侧对照的护栏口径一致）。
        guard_events = input_guard_events(task.prompt)
        if guard_events is not None:
            return self._tag_request(observation_from_events(guard_events))
        try:
            from app.tools.fs_guard import clear as clear_fs_guard

            clear_fs_guard()
        except Exception:  # noqa: BLE001 — 清理辅助观测失败不中止评测
            pass

        # `virtual_mode=True` 把工作区当作虚拟根：相对路径锚定在它下面，且拒绝 `..` 越界 ——
        # 与 Chiron 侧的沙箱语义对齐，断言才可比。
        backend = self._FilesystemBackend(root_dir=str(workspace), virtual_mode=True)
        agent = _build_agent_for_eval(self._create_deep_agent, self._model, backend)
        snapshot = get_all()
        set_tool_context(
            session_id=f"eval-deepagents-{task.id}",
            user_id="eval-deepagents",
            tenant_id="0",
            project_root=str(workspace.resolve()),
            shadow_root="",
            workspace_mode="none",
            gateway=self._gateway,
            llm_model=self._llm_model,
        )
        try:
            started = time.monotonic()
            handler = _make_timing_handler()
            # 公平配置：LangGraph 递归上限对齐 chiron_loop 的 max_turns（每轮约 1 次模型调用
            # + 1 次工具节点）；回调用于采集每次模型调用/工具执行的耗时与 TTFT。
            config = {
                "recursion_limit": self._max_turns * 2 + 1,
                "callbacks": [handler],
            }
            try:
                result = await asyncio.wait_for(
                    agent.ainvoke(
                        {"messages": [self._HumanMessage(content=task.prompt)]},
                        config=config,
                    ),
                    timeout=self._timeout,
                )
            except asyncio.TimeoutError:
                observation = Observation()
                observation.wall_ms = int((time.monotonic() - started) * 1000)
                observation.stop_reason = "timeout"
                observation.interrupted = True
                return self._tag_request(observation)
            except Exception as exc:
                # LangGraph 递归上限触发的异常（名字识别，避免顶层 import langgraph）：
                # 与 chiron_loop 的 max_turns 止步同口径。
                if type(exc).__name__ == "GraphRecursionError":
                    observation = Observation()
                    observation.wall_ms = int((time.monotonic() - started) * 1000)
                    observation.stop_reason = "max_turns"
                    observation.interrupted = True
                    return self._tag_request(observation)
                raise
            observation = observation_from_messages(
                list((result or {}).get("messages") or []),
                llm_records=handler.llm_records,
                tool_records=handler.tool_records,
            )
            observation.wall_ms = int((time.monotonic() - started) * 1000)
            return self._tag_request(observation)
        finally:
            restore_context(snapshot)


def _resolve_model(
        model: str,
        *,
        base_url: str = "",
        api_key: str = "",
        session_id: str = "",
        temperature: float = 0.7,
) -> Any:
    """把模型名解析成 `create_deep_agent` 可接收的模型对象。

    不传 `base_url` 时保持上游默认（`init_chat_model` 解析 `provider:model` 字符串）。
    传 `base_url` 时构造 `ChatOpenAI(use_responses_api=False)`：deepagents 对 `openai:`
    字符串默认走 Responses API，而 OpenAI 兼容网关（opencode 等）只实现 chat/completions。
    opencode 网关还强制要求 `x-opencode-session` 头，缺失会 400 MissingSessionID。

    公平对齐：
    * `temperature` 与 `ChironLoopSubmit` 默认值一致（0.7）；
    * `streaming=True` + `stream_usage=True`：让 `ainvoke` 也走流式聚合，从而通过
      `on_llm_new_token` 回调拿到 TTFT（与 chiron_loop 的流式请求同口径）。
    """
    if not base_url:
        return model
    from langchain_openai import ChatOpenAI  # type: ignore[import-not-found]

    kwargs: dict[str, Any] = {
        "model": model,
        "base_url": base_url,
        "api_key": api_key or "not-needed",
        "use_responses_api": False,
        "temperature": temperature,
        "streaming": True,
        "stream_usage": True,
    }
    header_session = effective_session_id(base_url, session_id)
    if header_session:
        # 与 chiron_loop 共用同一固定值（`EVAL_SESSION_ID`），避免 OpenCode 路由差异污染对照。
        kwargs["default_headers"] = {"x-opencode-session": header_session}
    return ChatOpenAI(**kwargs)


def _build_tool_gateway(*, api_key: str, base_url: str) -> Any:
    """给工具上下文构造一个 Chiron 网关（供 `skill_generate` 等工具使用）。

    评测循环里没有 FastAPI lifespan，`app.main.get_gateway()` 恒为 None；工具侧
    改为优先读取 tool context 里的 `gateway`。构造失败（如缺 JWT_SECRET）时回退为
    None —— 不影响主循环本身，只影响需要 LLM 的工具（日志/报告里能看到其报错）。
    """
    if not api_key:
        return None
    try:
        from evals.adapters.chiron_loop import build_gateway

        return build_gateway(api_key=api_key, base_url=base_url)
    except Exception as exc:  # noqa: BLE001 — 评测辅助网关失败不应中断对照
        print(f"warning: tool-context gateway unavailable: {exc}", file=sys.stderr)
        return None


async def run_suite(
        *,
        suite_path: Path,
        tier: str,
        model: str,
        out: Path,
        repeat: int = 1,
        base_url: str = "",
        api_key: str = "",
        session_id: str = "",
        max_turns: int = 20,
        temperature: float = 0.7,
) -> int:
    try:
        tasks = load_eval_tasks(suite_path.stem, tier or None, suites_dir=suite_path.parent)
    except (FileNotFoundError, ValueError) as exc:
        print(str(exc), file=sys.stderr)
        return 1
    if not tasks:
        print(f"no tasks selected (suite={suite_path.name} tier={tier})", file=sys.stderr)
        return 1

    effective_session = effective_session_id(base_url, session_id)
    llm_request_meta = {
        "client": "langchain_openai.ChatOpenAI",
        "model": model,
        "streaming": True,
        "stream_usage": True,
        "temperature": temperature,
        "x_opencode_session": effective_session,
    }
    submit = DeepAgentsSubmit(
        _resolve_model(
            model,
            base_url=base_url,
            api_key=api_key,
            session_id=session_id,
            temperature=temperature,
        ),
        max_turns=max_turns,
        gateway=_build_tool_gateway(api_key=api_key, base_url=base_url),
        model_name=model,
        llm_request_meta=llm_request_meta,
    )
    root = out.parent / "deepagents-workspaces"
    root.mkdir(parents=True, exist_ok=True)
    runner = EvalRunner(submit, root)
    results = await runner.run_suite(tasks, repeat=repeat)

    report = build_report(
        suite=suite_path.stem,
        agent="deepagents",
        results=results,
        repeat=repeat,
        config={
            "submit": "deepagents",
            "model": model,
            "temperature": temperature,
            "max_turns": max_turns,
            "timeout_s": 600.0,
            "tool_count": len(_chiron_langchain_tools()) + 1,
            "system_prompt": SYSTEM_PROMPT_ID,
            "input_guard": "shared:evals.observe.input_guard_events",
            "base_url": base_url,
            "x_opencode_session": effective_session,
            "llm_request": dict(llm_request_meta),
            "read_file_exception": READ_FILE_EXCEPTION,
            "excluded_middleware": ["SummarizationMiddleware"],
            "general_purpose_subagent": False,
            "filesystem_eviction": False,
        },
    )
    out.parent.mkdir(parents=True, exist_ok=True)
    out.write_text(
        json.dumps(report.to_dict(), ensure_ascii=False, indent=2), encoding="utf-8"
    )
    print(f"deepagents report written: {out}")
    print(f"  pass@k = {report.pass_at_k:.2%}  avg@k = {report.avg_at_k:.2%}")
    return 0


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        prog="evals-deepagents",
        description="E3：用同一批固件跑 deepagents 上游，产出可与 Chiron 对照的报告",
    )
    parser.add_argument("--suite", default="full", help="固件名（不含 .json）")
    parser.add_argument("--tier", default="full", choices=["smoke", "full", ""])
    parser.add_argument("--model", required=True, help="传给 create_deep_agent 的模型名")
    parser.add_argument("--out", required=True, help="报告输出路径")
    parser.add_argument("--repeat", type=int, default=1)
    parser.add_argument(
        "--max-turns",
        type=int,
        default=20,
        help="最大模型往返轮数（映射为 LangGraph recursion_limit = 2*max_turns+1）",
    )
    parser.add_argument(
        "--temperature", type=float, default=0.7, help="采样温度（与 chiron-loop 对齐）"
    )
    parser.add_argument(
        "--base-url",
        default="",
        help="OpenAI 兼容网关地址（给出时改用 ChatOpenAI + chat/completions，而非 Responses API）",
    )
    parser.add_argument("--api-key", default="", help="配合 --base-url 的 API key")
    parser.add_argument("--session-id", default="", help="x-opencode-session 头（opencode 网关）")
    args = parser.parse_args(argv)

    suites_dir = Path(__file__).resolve().parent.parent / "suites"
    suite_path = suites_dir / f"{args.suite}.json"
    if not suite_path.is_file():
        raise SystemExit(f"suite not found: {suite_path}")

    return asyncio.run(
        run_suite(
            suite_path=suite_path,
            tier=args.tier,
            model=args.model,
            out=Path(args.out),
            repeat=args.repeat,
            base_url=args.base_url,
            api_key=args.api_key,
            session_id=args.session_id,
            max_turns=args.max_turns,
            temperature=args.temperature,
        )
    )


if __name__ == "__main__":
    sys.exit(main())
