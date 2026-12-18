"""E3：Chiron 内置循环适配器 —— 可插拔核心循环的 Chiron 侧。

对标口径是「同工具层、只换循环」。这里把 Chiron 的核心循环（模型往返 → 工具执行 → 结果回灌）
抽成一个**薄循环**：只用 Chiron 自己的网关（`GatewayRouter.chat_stream`）与工具注册表
（`registry.execute`），并把每一轮都打成与在线运行时**同形状**的事件
（`text` / `tool_call` / `tool_result` / `trace_span(llm_call)` / `done`），
交给 `evals.observe.observation_from_events` 归约成 `Observation`。

三条边界（与 `deepagents_agent.py` 对齐）：

1. **不动生产 `AgentRuntime`**：这是评测层的实验性循环，在线路径零改动；两边共享的只有
   网关与工具层这一把尺子；
2. **不依赖 deepagents / langchain**：Chiron 侧的循环只用引擎已有模块，主依赖不变；
3. **步数口径一致**：`steps` = `llm_call` span 数（模型往返轮数），工具调用数另计；
   `final_text` 只含 `text` 事件的正文（`reasoning_content` 不进最终回答）。

用法（需要模型密钥；见 README 的 E3 说明）：

```bash
python -m evals.adapters.chiron_loop --suite smoke --tier smoke \\
    --model gpt-4o-mini --api-key "$LLM_API_KEY" --out out/chiron-loop.json
python -m evals.cli compare out/chiron-loop.json out/deepagents.json
```
"""

from __future__ import annotations

import argparse
import asyncio
import json
import os
import sys
import time
from collections.abc import Awaitable, Callable, Iterable
from pathlib import Path
from typing import Any

from evals.adapters.deepagents_agent import SYSTEM_PROMPT as SYSTEM_PROMPT
from evals.adapters.deepagents_agent import SYSTEM_PROMPT_ID as SYSTEM_PROMPT_ID
from evals.adapters.deepagents_agent import effective_session_id as effective_session_id
from evals.assertions import Observation
from evals.firmware import Task, load_eval_tasks
from evals.observe import input_guard_events, observation_from_events
from evals.report import build_report
from evals.runner import EvalRunner

ToolExecutor = Callable[[str, dict[str, Any]], Awaitable[dict[str, Any]]]

#: 评测循环默认额外暴露的工具：固件断言直接点名、但不在 normal/code 核心工具并集里的几个。
_EXTRA_EVAL_TOOLS: frozenset[str] = frozenset(
    {"edit_file", "glob_files", "forget", "kb_search", "skill_generate", "skill_install"}
)


def default_tool_names() -> tuple[str, ...]:
    """评测薄循环默认工具集：Chiron 在线 normal / code 模式核心工具的并集 + 固件点名工具。

    不直接暴露注册表全量（74 个）：工具 schema 本身占输入 token，全量会让 Chiron 侧的
    token 数天然高于 deepagents 侧内置工具集，对比就失去了意义。
    """
    from app.agent.modes import get_mode_config

    names: set[str] = set(get_mode_config(None).include_tools)
    names |= set(get_mode_config("code").include_tools)
    names |= _EXTRA_EVAL_TOOLS
    return tuple(sorted(names))


def build_tools(names: Iterable[str] | None = None) -> list[dict[str, Any]]:
    """把 Chiron 工具注册表转换成网关 `chat_stream` 可接受的 OpenAI tools 结构。

    对外只保留 `{"type": "function", "function": {name, description, parameters}}`：
    注册表条目外层带的 `source` 字段不属于 OpenAI function schema，必须剥掉。
    """
    import app.tools  # noqa: F401 — 工具注册的唯一入口；不 import 则注册表为空
    from app.tools.registry import registry

    allowed = set(default_tool_names() if names is None else names)
    tools: list[dict[str, Any]] = []
    for raw in registry.to_openai_tools():
        fn = raw.get("function")
        if not isinstance(fn, dict):
            continue
        name = str(fn.get("name", ""))
        if name not in allowed:
            continue
        params = fn.get("parameters")
        tools.append(
            {
                "type": "function",
                "function": {
                    "name": name,
                    "description": str(fn.get("description", "")),
                    "parameters": params
                    if isinstance(params, dict)
                    else {"type": "object", "properties": {}},
                },
            }
        )
    return tools


def _parse_tool_arguments(raw: str) -> tuple[dict[str, Any], str]:
    """解析模型给出的工具参数；坏 JSON 返回错误文本而不是抛断整个循环。"""
    if not raw or not raw.strip():
        return {}, ""
    try:
        parsed = json.loads(raw)
    except (ValueError, TypeError) as exc:
        return {}, f"invalid tool arguments JSON: {exc}"
    if not isinstance(parsed, dict):
        return {}, "tool arguments must be a JSON object"
    return parsed, ""


async def _default_execute_tool(name: str, params: dict[str, Any]) -> dict[str, Any]:
    from app.tools.registry import registry

    return await registry.execute(name, params)


def _tool_error_category(error_text: str) -> str:
    """把工具错误归到可行动类别（用于跨轮累计提示，而不是只比较完全相同文案）。"""
    text = (error_text or "").lower()
    if (
        "command blocked" in text
        or "shell operators require" in text
        or "python code rejected" in text
        or "executable not allowed" in text
        or "direct exec does not support" in text
    ):
        return "blocked_command"
    if "file not found" in text or "path not found" in text or "no such file" in text:
        return "not_found"
    if (
        "no longer exists" in text
        or "read earlier" in text
        or "changed since it was last read" in text
    ):
        return "stale_read"
    if "path escapes sandbox" in text or "parent-directory access is not allowed" in text:
        return "sandbox_path"
    return "other"


def _tool_error_guidance(category: str) -> str:
    """类别级纠错提示：告诉模型该换哪条路，而不是只重复原始错误。"""
    if category == "blocked_command":
        return (
            "This command was blocked by sandbox policy. Do not retry the same category of "
            "shell/python command; switch to dedicated tools (read_file / write_file / "
            "edit_file / glob_files / ls / todo_write) or a simple allowed command."
        )
    if category == "not_found":
        return (
            "File not found. Discover the actual path with ls or glob_files first; "
            "if the file must be created, call write_file."
        )
    if category == "stale_read":
        return (
            "The file changed or disappeared since it was last read. Call read_file to "
            "refresh it (or write_file to create it if missing) before editing."
        )
    if category == "sandbox_path":
        return (
            "Path is outside the workspace or disallowed. Use paths relative to the workspace "
            "root (no leading '/' or '..')."
        )
    return ""


async def run_loop_events(
        *,
        gateway: Any,
        model: str,
        prompt: str,
        workspace: Path,
        tools: list[dict[str, Any]],
        session_id: str,
        max_turns: int = 20,
        temperature: float = 0.7,
        max_tokens: int = 0,
        tenant_id: int = 0,
        execute_tool: ToolExecutor | None = None,
        llm_session_id: str = "",
        max_repeated_tool_errors: int = 4,
) -> list[dict[str, Any]]:
    """跑完一条任务，返回与在线引擎同形状的事件列表（纯编排，可注入假网关单测）。

    事件顺序对齐 `app/agent/runtime.py`：每轮 `text` 增量 → `trace_span(llm_call)` →
    （若未被截断）`tool_call` → `tool_result` → 下一轮；结束时补一条 `done` 汇总 token。
    """
    from app.gateway.provider import ChatMessage, ToolCall
    from app.tools.context import get_all, restore_context, set_tool_context, tool_call_scope

    guard_events = input_guard_events(prompt)
    if guard_events is not None:
        # 与在线 runtime 同口径（runtime.py 的输入栅栏）：命中直接拒绝本轮，不发 `done`
        # （拦住即终止）；`observation_from_events` 的 `guardrail_blocked` 断言据此通过。
        return guard_events

    executor = execute_tool or _default_execute_tool
    events: list[dict[str, Any]] = []
    snapshot = get_all()
    try:
        from app.tools.fs_guard import clear as clear_fs_guard

        clear_fs_guard()
    except Exception:  # noqa: BLE001 — 评测适配器不应因清理辅助状态失败而中止
        pass
    # `set_tool_context` 是**合并**语义：必须把 project_root / shadow_root 显式写全，
    # 否则同进程里上一条固件（或在线请求）留下的根路径会泄漏进本次工作区。
    set_tool_context(
        session_id=session_id,
        user_id="eval-chiron-loop",
        tenant_id=str(tenant_id),
        project_root=str(workspace.resolve()),
        shadow_root="",
        workspace_mode="none",
        # 工具侧（skill_generate / skill_run(prompt) 等）通过 context.get_gateway() /
        # get_tool_context("llm_model") 读取网关与模型 —— 与在线 runtime 的工具上下文同口径。
        gateway=gateway,
        llm_model=model,
    )
    messages: list[ChatMessage] = [
        ChatMessage(role="system", content=SYSTEM_PROMPT),
        ChatMessage(role="user", content=prompt),
    ]
    total_input = 0
    total_output = 0
    total_cached = 0
    total_cache_write = 0
    stop_reason = "max_turns"
    from app.providers.session_context import (
        reset_llm_session_id,
        set_llm_session_id,
    )

    session_token = set_llm_session_id(llm_session_id) if llm_session_id else None
    request_meta: dict[str, Any] = {
        "client": f"chiron.{type(gateway).__name__}",
        "model": model,
        "stream_usage": True,
        "temperature": temperature,
        "max_tokens": max_tokens,
        "x_opencode_session": llm_session_id,
    }
    last_error_signature: tuple[str, str] | None = None
    repeated_error_count = 0
    identical_error_counts: dict[tuple[str, str], int] = {}
    category_error_counts: dict[tuple[str, str], int] = {}

    async def _run_one_tool(tc: Any) -> tuple[dict[str, Any], int, bool]:
        params, arg_error = _parse_tool_arguments(tc.arguments)
        tool_started = time.monotonic()
        if arg_error:
            result: dict[str, Any] = {"error": arg_error}
        else:
            try:
                with tool_call_scope(tc.id):
                    result = await executor(tc.name, params)
            except Exception as exc:  # noqa: BLE001 — 工具异常转为 error 结果，循环与观测可继续
                result = {"error": f"{type(exc).__name__}: {exc}"}
        if not isinstance(result, dict):
            result = {"result": result}
        tool_ms = int((time.monotonic() - tool_started) * 1000)
        return result, tool_ms, arg_error

    try:
        for _turn in range(max(1, max_turns)):
            content_parts: list[str] = []
            pending_calls: list[ToolCall] = []
            finish_reason = ""
            call_input = 0
            call_output = 0
            call_cached = 0
            call_cache_write = 0
            error_text = ""
            ttft_ms: int | None = None
            started = time.monotonic()

            async for chunk in gateway.chat_stream(
                    messages,
                    model,
                    tenant_id=tenant_id,
                    max_tokens=max_tokens,
                    temperature=temperature,
                    tools=tools or None,
            ):
                # 首 token 延迟：第一个非空的模型输出 chunk（正文/工具调用/思考）到达时刻。
                # 两侧适配器都按这个口径计 TTFT（见 README 的 E3 可观测说明）。
                if ttft_ms is None and (
                        chunk.content
                        or chunk.tool_calls
                        or getattr(chunk, "reasoning_content", "")
                ):
                    ttft_ms = int((time.monotonic() - started) * 1000)
                if chunk.content:
                    content_parts.append(chunk.content)
                    events.append({"type": "text", "content": chunk.content})
                if chunk.tool_calls:
                    pending_calls.extend(chunk.tool_calls)
                if chunk.input_tokens or chunk.output_tokens:
                    call_input += int(chunk.input_tokens or 0)
                    call_output += int(chunk.output_tokens or 0)
                # usage 是调用级总量（可能随 finish chunk 只发一次）：取 max 而不是累加，避免重复。
                if getattr(chunk, "cached_tokens", 0):
                    call_cached = max(call_cached, int(chunk.cached_tokens or 0))
                if getattr(chunk, "cache_write_tokens", 0):
                    call_cache_write = max(
                        call_cache_write, int(chunk.cache_write_tokens or 0)
                    )
                if chunk.finish_reason:
                    finish_reason = chunk.finish_reason
                if chunk.finish_reason == "error" and not chunk.content and not chunk.tool_calls:
                    error_text = chunk.message or chunk.error_code or "LLM provider error"
                    break

            duration_ms = int((time.monotonic() - started) * 1000)
            total_input += call_input
            total_output += call_output
            total_cached += call_cached
            total_cache_write += call_cache_write
            empty = not error_text and not content_parts and not pending_calls
            # 每次模型往返一个 `llm_call` span —— 与在线 runtime 的步数口径逐字一致。
            # 细粒度字段（duration/ttft/token 拆分/缓存/finish_reason/error/empty）供
            # `observation_from_events` 归约为效率与稳定性指标。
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
                            "input_tokens": call_input,
                            "output_tokens": call_output,
                            "cached_tokens": call_cached,
                            "cache_write_tokens": call_cache_write,
                            "finish_reason": finish_reason,
                            "text_chars": sum(len(p) for p in content_parts),
                            "tool_call_count": len(pending_calls),
                            "error": error_text,
                            "empty": empty,
                            "model": model,
                        },
                        ensure_ascii=False,
                    ),
                }
            )
            if error_text:
                events.append(
                    {
                        "type": "error",
                        "span_name": "llm_call",
                        "error": error_text,
                        "error_kind": "provider",
                    }
                )
                stop_reason = "error"
                break
            if not pending_calls:
                stop_reason = "length" if finish_reason == "length" else "stop"
                break

            assistant_text = "".join(content_parts)
            if finish_reason == "length":
                # 与在线 runtime 的 max_tokens 截断保护一致：半截 JSON 参数绝不执行，
                # 以错误 tool_result 回灌让模型重发完整调用。
                messages.append(
                    ChatMessage(role="assistant", content=assistant_text, tool_calls=pending_calls)
                )
                for tc in pending_calls:
                    notice = (
                        f"error: output truncated by max_tokens before tool '{tc.name}' was "
                        "complete; its arguments may be incomplete. Retry with a smaller payload."
                    )
                    events.append(
                        {
                            "type": "tool_result",
                            "tool_call_id": tc.id,
                            "tool_name": tc.name,
                            "content": json.dumps({"error": notice}, ensure_ascii=False),
                            "duration_ms": 0,
                            "arg_error": True,
                        }
                    )
                    messages.append(
                        ChatMessage(role="tool", content=notice, tool_call_id=tc.id)
                    )
                continue

            messages.append(
                ChatMessage(role="assistant", content=assistant_text, tool_calls=pending_calls)
            )
            # 同一轮的多个 tool_calls 并发执行（与 LangGraph ToolNode 同口径）；
            # gather 会为每个调用创建独立 Task，`tool_call_scope` contextvar 互不污染。
            for tc in pending_calls:
                events.append(
                    {
                        "type": "tool_call",
                        "tool_call_id": tc.id,
                        "tool_name": tc.name,
                        "tool_arguments": tc.arguments,
                    }
                )
            if len(pending_calls) == 1:
                outcomes = [await _run_one_tool(pending_calls[0])]
            else:
                outcomes = list(
                    await asyncio.gather(*[_run_one_tool(tc) for tc in pending_calls])
                )

            hit_error_limit = False
            for tc, (result, tool_ms, arg_error) in zip(pending_calls, outcomes, strict=True):
                result_text = json.dumps(result, ensure_ascii=False, default=str)
                result_event: dict[str, Any] = {
                    "type": "tool_result",
                    "tool_call_id": tc.id,
                    "tool_name": tc.name,
                    "content": result_text,
                    "duration_ms": tool_ms,
                }
                if arg_error:
                    result_event["arg_error"] = True
                events.append(result_event)

                # 连续相同工具错误：第 2 次起向模型追加纠错提示（只改回灌消息，不改事件里的
                # 原始结果）；达到 max_repeated_tool_errors 次后终止循环，避免烧到 max_turns。
                error_text = (
                    str(result.get("error") or "").strip()
                    if isinstance(result, dict) and result.get("error")
                    else ""
                )
                model_content = result_text
                if error_text:
                    signature = (tc.name, error_text[:200])
                    if signature == last_error_signature:
                        repeated_error_count += 1
                    else:
                        last_error_signature = signature
                        repeated_error_count = 1
                    # 计数跨过中间的其他工具结果：long_task 的 write_file / read_file
                    # 循环常被成功的无关调用打断，只按“连续”计数会漏掉并在 max_turns 里空转。
                    identical_error_counts[signature] = (
                            identical_error_counts.get(signature, 0) + 1
                    )
                    repeated_total = identical_error_counts[signature]
                    notes: list[str] = []
                    if repeated_total >= 2:
                        notes.append(
                            f"[tool-error guard] 工具 `{tc.name}` 已累计第 "
                            f"{repeated_total} 次返回相同错误（连续 {repeated_error_count} 次）："
                            f"{error_text[:300]}。"
                            "不要原样重复同一调用；请根据错误修改参数或换一种方法；"
                            "若确实无法继续，请说明阻塞原因并结束。"
                        )
                    category = _tool_error_category(error_text)
                    if category != "other":
                        cat_key = (tc.name, category)
                        category_error_counts[cat_key] = (
                            category_error_counts.get(cat_key, 0) + 1
                        )
                        if category_error_counts[cat_key] >= 2:
                            guidance = _tool_error_guidance(category)
                            if guidance:
                                notes.append(
                                    f"[tool-error hint:{category} ×"
                                    f"{category_error_counts[cat_key]}] {guidance}"
                                )
                    if notes:
                        model_content = result_text + "\n\n" + "\n\n".join(notes)
                    if (
                            max_repeated_tool_errors > 0
                            and repeated_total >= max_repeated_tool_errors
                    ):
                        stop_reason = "tool_error_limit"
                        hit_error_limit = True
                else:
                    last_error_signature = None
                    repeated_error_count = 0
                messages.append(
                    ChatMessage(role="tool", content=model_content, tool_call_id=tc.id)
                )
            if hit_error_limit:
                break
        events.append(
            {
                "type": "done",
                "input_tokens": total_input,
                "output_tokens": total_output,
                "cached_tokens": total_cached,
                "cache_write_tokens": total_cache_write,
                "stop_reason": stop_reason,
                "llm_request_meta": request_meta,
            }
        )
        return events
    finally:
        if session_token is not None:
            reset_llm_session_id(session_token)
        restore_context(snapshot)


class ChironLoopSubmit:
    """`SubmitFn`：一条固件 = 在 Chiron 内置薄循环上跑一轮。"""

    def __init__(
            self,
            gateway: Any,
            *,
            model: str,
            max_turns: int = 20,
            temperature: float = 0.7,
            max_tokens: int = 0,
            timeout: float = 600.0,
            tool_names: Iterable[str] | None = None,
            tools: list[dict[str, Any]] | None = None,
            execute_tool: ToolExecutor | None = None,
            llm_session_id: str = "",
            max_repeated_tool_errors: int = 4,
    ) -> None:
        self._gateway = gateway
        self._model = model
        self._max_turns = max_turns
        self._temperature = temperature
        self._max_tokens = max_tokens
        self._timeout = timeout
        self._execute_tool = execute_tool
        self._llm_session_id = llm_session_id
        self._max_repeated_tool_errors = max_repeated_tool_errors
        self._tools = list(tools) if tools is not None else build_tools(tool_names)

    @property
    def tool_count(self) -> int:
        """本次运行暴露给模型的工具数（写进报告公平性元数据）。"""
        return len(self._tools)

    @property
    def temperature(self) -> float:
        return self._temperature

    @property
    def max_turns(self) -> int:
        return self._max_turns

    @property
    def timeout_s(self) -> float:
        return self._timeout

    @property
    def llm_session_id(self) -> str:
        return self._llm_session_id

    @property
    def max_repeated_tool_errors(self) -> int:
        return self._max_repeated_tool_errors

    async def __call__(self, task: Task, workspace: Path) -> Observation:
        started = time.monotonic()
        try:
            events = await asyncio.wait_for(
                run_loop_events(
                    gateway=self._gateway,
                    model=self._model,
                    prompt=task.prompt,
                    workspace=workspace,
                    tools=self._tools,
                    session_id=f"eval-chiron-loop-{task.id}",
                    max_turns=self._max_turns,
                    temperature=self._temperature,
                    max_tokens=self._max_tokens,
                    execute_tool=self._execute_tool,
                    llm_session_id=self._llm_session_id,
                    max_repeated_tool_errors=self._max_repeated_tool_errors,
                ),
                timeout=self._timeout,
            )
        except TimeoutError:
            # 超时是稳定性维度的一部分：落成可观测的 Observation（不是空对象），
            # 让报告里能看到 `interrupted` / `stop_reason=timeout` 与墙钟耗时。
            obs = Observation(stop_reason="timeout", interrupted=True)
            obs.wall_ms = int((time.monotonic() - started) * 1000)
            obs.llm_request_meta = {
                "client": f"chiron.{type(self._gateway).__name__}",
                "model": self._model,
                "stream_usage": True,
                "temperature": self._temperature,
                "max_tokens": self._max_tokens,
                "x_opencode_session": self._llm_session_id,
            }
            return obs
        observation = observation_from_events(events)
        observation.wall_ms = int((time.monotonic() - started) * 1000)
        return observation


def build_gateway(*, api_key: str, base_url: str = "") -> Any:
    """构造只含一个 OpenAI 兼容 provider 的最小网关（评测用，不碰在线 provider 目录）。

    OpenCode（Zen / Go）网关强制要求 `x-opencode-session` 头（否则 400 MissingSessionID）；
    Chiron 的 `OpenAIProvider` 按 provider **名称**决定是否带该头，所以 base_url 指向
    opencode 时把 provider 命名为 `opencode-go`，与在线「OpenCode Go」配置同口径。
    """
    from app.gateway.router import GatewayRouter
    from app.providers.named import NamedOpenAIProvider

    name = "opencode-go" if "opencode" in base_url.lower() else "openai"
    provider = NamedOpenAIProvider(name, api_key=api_key, base_url=base_url)
    return GatewayRouter(providers={name: provider})


async def run_suite(
        *,
        suite_path: Path,
        tier: str,
        model: str,
        api_key: str,
        base_url: str = "",
        out: Path,
        repeat: int = 1,
        max_turns: int = 20,
        temperature: float = 0.7,
        session_id: str = "",
        max_repeated_tool_errors: int = 4,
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
    gateway = build_gateway(api_key=api_key, base_url=base_url)
    submit = ChironLoopSubmit(
        gateway,
        model=model,
        max_turns=max_turns,
        temperature=temperature,
        llm_session_id=effective_session,
        max_repeated_tool_errors=max_repeated_tool_errors,
    )
    root = out.parent / "chiron-loop-workspaces"
    root.mkdir(parents=True, exist_ok=True)
    runner = EvalRunner(submit, root)
    results = await runner.run_suite(tasks, repeat=repeat)

    report = build_report(
        suite=suite_path.stem,
        agent="chiron-loop",
        results=results,
        repeat=repeat,
        config={
            "submit": "chiron-loop",
            "model": model,
            "temperature": submit.temperature,
            "max_turns": submit.max_turns,
            "timeout_s": submit.timeout_s,
            "tool_count": submit.tool_count,
            "system_prompt": SYSTEM_PROMPT_ID,
            "input_guard": "shared:evals.observe.input_guard_events",
            "base_url": base_url,
            "x_opencode_session": effective_session,
            "max_repeated_tool_errors": submit.max_repeated_tool_errors,
            "llm_request": {
                "client": "chiron.GatewayRouter",
                "model": model,
                "streaming": True,
                "stream_usage": True,
                "temperature": temperature,
                "x_opencode_session": effective_session,
            },
        },
    )
    out.parent.mkdir(parents=True, exist_ok=True)
    out.write_text(
        json.dumps(report.to_dict(), ensure_ascii=False, indent=2), encoding="utf-8"
    )
    print(f"chiron-loop report written: {out}")
    print(f"  pass@k = {report.pass_at_k:.2%}  avg@k = {report.avg_at_k:.2%}")
    return 0


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        prog="evals-chiron-loop",
        description="E3：用同一批固件跑 Chiron 内置薄循环（可插拔核心循环），产出可对照报告",
    )
    parser.add_argument("--suite", default="full", help="固件名（不含 .json）")
    parser.add_argument("--tier", default="full", choices=["smoke", "full", ""])
    parser.add_argument("--model", required=True, help="传给网关的模型名")
    parser.add_argument("--out", required=True, help="报告输出路径")
    parser.add_argument("--repeat", type=int, default=1)
    parser.add_argument("--max-turns", type=int, default=20)
    parser.add_argument("--temperature", type=float, default=0.7)
    parser.add_argument("--api-key", default="", help="模型密钥（缺省读环境变量）")
    parser.add_argument("--base-url", default="", help="OpenAI 兼容网关地址（空则用官方地址）")
    parser.add_argument("--session-id", default="", help="x-opencode-session（opencode 网关）")
    parser.add_argument(
        "--max-repeated-tool-errors",
        type=int,
        default=4,
        help="同一工具连续返回相同错误达到该次数后终止循环（0 = 关闭熔断）",
    )
    args = parser.parse_args(argv)

    suites_dir = Path(__file__).resolve().parent.parent / "suites"
    suite_path = suites_dir / f"{args.suite}.json"
    if not suite_path.is_file():
        raise SystemExit(f"suite not found: {suite_path}")
    api_key = (
            args.api_key
            or os.environ.get("CHIRON_EVAL_LLM_API_KEY")
            or os.environ.get("LLM_API_KEY")
            or os.environ.get("OPENAI_API_KEY")
            or ""
    )
    if not api_key:
        raise SystemExit(
            "缺少模型密钥：传 --api-key，或设置 CHIRON_EVAL_LLM_API_KEY / LLM_API_KEY"
        )

    return asyncio.run(
        run_suite(
            suite_path=suite_path,
            tier=args.tier,
            model=args.model,
            api_key=api_key,
            base_url=args.base_url,
            out=Path(args.out),
            repeat=args.repeat,
            max_turns=args.max_turns,
            temperature=args.temperature,
            session_id=args.session_id,
            max_repeated_tool_errors=args.max_repeated_tool_errors,
        )
    )


if __name__ == "__main__":
    sys.exit(main())
