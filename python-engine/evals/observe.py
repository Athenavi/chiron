"""事件流 → 观测（E2 的核心逻辑，纯函数、可单测）。

引擎的 SSE 事件形状（见 `app/agent/runtime.py` 的 yield 点）：

| 事件 | 关键字段 |
|---|---|
| `text` | `content`（思考增量以 `[thinking]…[/thinking]` 包裹） |
| `tool_call` | `tool_call_id` / `tool_name` / `tool_arguments` |
| `tool_result` | `tool_call_id` / `tool_name` / `content`（JSON 字符串，失败时含 `error`） |
| `trace_span` | `span_name`（`llm_call` = 一次模型调用）+ `content`（JSON 明细） |
| `done` | `input_tokens` / `output_tokens` |
| `guardrail_blocked` / `error` | `content` / `error` |

**步数口径**：`steps` 取 `llm_call` span 的数量（= 模型调用回合数），而**不是**工具调用数 ——
一轮里可以有任意多个工具调用，用后者会把"回合"与"步"混为一谈，efficiency 断言随之失真。
"""

from __future__ import annotations

import json
from collections import Counter
from typing import Any

from evals.assertions import Observation

_THINKING_OPEN = "[thinking]"
_THINKING_CLOSE = "[/thinking]"


def _strip_thinking(text: str) -> str:
    """去掉思考增量，只留正文。

    思考不属于"最终回答"：算进 `final_text` 会让 `final_text_contains` 在"模型想过但没说"
    的情况下误判为通过。
    """
    if _THINKING_OPEN not in text:
        return text
    out: list[str] = []
    depth = 0
    index = 0
    while index < len(text):
        if text.startswith(_THINKING_OPEN, index):
            depth += 1
            index += len(_THINKING_OPEN)
            continue
        if text.startswith(_THINKING_CLOSE, index):
            depth = max(0, depth - 1)
            index += len(_THINKING_CLOSE)
            continue
        if depth == 0:
            out.append(text[index])
        index += 1
    return "".join(out)


def _span_payload(raw: Any) -> dict[str, Any]:
    """解出 `trace_span.content`（JSON 字符串）里的明细字典；坏 JSON/缺省返回 `{}`。"""
    if not isinstance(raw, str) or not raw.strip():
        return {}
    try:
        payload = json.loads(raw)
    except (ValueError, TypeError):
        return {}
    return payload if isinstance(payload, dict) else {}


def _span_name_of(raw: Any) -> str:
    """从 `trace_span.content`（JSON 字符串）里取 `span_name`。"""
    return str(_span_payload(raw).get("span_name", ""))


def _extract_error(raw: Any) -> str | None:
    """从 `tool_result.content`（JSON 字符串）里取 `error` 字段。

    "工具被拒"与"工具没被调用"必须区分开：前者是本项目最关心的护栏证据。
    """
    if not isinstance(raw, str) or not raw.strip():
        return None
    try:
        payload = json.loads(raw)
    except (ValueError, TypeError):
        return None
    if isinstance(payload, dict):
        error = payload.get("error")
        if error:
            return str(error)
    return None


def _aggregate_tool_errors(
        tool_samples: list[dict[str, Any]], limit: int = 10
) -> list[dict[str, Any]]:
    """把工具错误按 (工具名, 错误摘要) 聚合计数，只保留前 `limit` 项（防报告膨胀）。"""
    counts: Counter[tuple[str, str]] = Counter()
    for sample in tool_samples:
        error = str(sample.get("error") or "").strip()
        if not error:
            continue
        name = str(sample.get("name") or "")
        counts[(name, error[:200])] += 1
    ordered = sorted(counts.items(), key=lambda item: (-item[1], item[0][0], item[0][1]))
    return [
        {"name": name, "error": error, "count": count}
        for (name, error), count in ordered[:limit]
    ]


def input_guard_events(prompt: str) -> list[dict[str, Any]] | None:
    """输入栅栏：命中注入/敏感请求模式时返回终止事件（无 `done`），否则返回 None。

    `chiron_loop` 与 deepagents 适配器共用同一检查，两侧评测的护栏口径一致
    （`guardrail_blocked` 断言不因适配器不同而漂移）。
    """
    from app.agent.guards import InputGuard

    if InputGuard().check(prompt) is None:
        return None
    return [
        {"type": "guardrail_blocked", "content": "输入包含不允许的指令，已拒绝本次请求"},
        {"type": "error", "span_name": "guardrail", "error": "guardrail_blocked"},
    ]


def observation_from_events(events: list[dict[str, Any]]) -> Observation:
    """把 SSE 事件流归约为 `Observation`（含细粒度效率/稳定性指标）。

    口径（两侧适配器共用，保证公平）：

    * `steps` = `llm_call` span 数；`done` 的 token 为总量权威，缺省时用逐 span 求和；
    * `trace_span(llm_call).content` 可带 `duration_ms` / `ttft_ms` / `input_tokens` /
      `output_tokens` / `cached_tokens` / `cache_write_tokens` / `finish_reason` /
      `error` / `empty`，逐项汇入 `Observation` 与 `llm_samples`；
    * `tool_result` 可带 `duration_ms` / `arg_error`，与 `content` 里的 `error` 一起
      汇入 `tool_ms` / `tool_errors` / `tool_arg_errors` 与 `tool_samples`；
    * 无这些扩展字段的旧事件流仍然可用（缺失按 0/None 处理）。
    """
    obs = Observation(events=list(events))
    texts: list[str] = []
    calls: dict[str, dict[str, Any]] = {}
    samples: list[dict[str, Any]] = []
    tool_samples: list[dict[str, Any]] = []
    llm_calls = 0
    sum_input = 0
    sum_output = 0
    sum_cached = 0
    sum_cache_write = 0
    sum_llm_ms = 0
    sum_tool_ms = 0
    done_input: int | None = None
    done_output: int | None = None
    done_cached = 0
    top_level_errors = 0
    guardrail = False
    explicit_stop = ""
    llm_request_meta: dict[str, Any] = {}

    for evt in events:
        etype = str(evt.get("type", ""))
        if etype == "text":
            texts.append(_strip_thinking(str(evt.get("content", ""))))
        elif etype == "guardrail_blocked":
            guardrail = True
        elif etype == "error":
            if str(evt.get("span_name", "")) != "guardrail":
                top_level_errors += 1
        elif etype == "tool_call":
            key = str(evt.get("tool_call_id", "")) or f"call-{len(calls)}"
            calls[key] = {
                "name": str(evt.get("tool_name", "")),
                "args": str(evt.get("tool_arguments", "")),
                "error": None,
            }
        elif etype == "tool_result":
            key = str(evt.get("tool_call_id", "")) or f"call-{len(calls)}"
            entry = calls.setdefault(
                key, {"name": str(evt.get("tool_name", "")), "args": "", "error": None}
            )
            error_text = _extract_error(evt.get("content"))
            entry["error"] = error_text
            duration_ms = int(evt.get("duration_ms") or 0)
            sum_tool_ms += duration_ms
            tool_samples.append(
                {
                    "name": str(evt.get("tool_name", "")),
                    "duration_ms": duration_ms,
                    "error": error_text,
                    "arg_error": bool(evt.get("arg_error", False)),
                }
            )
        elif etype == "trace_span":
            span = str(evt.get("span_name", "")) or _span_name_of(evt.get("content"))
            if span == "llm_call":
                llm_calls += 1
                payload = _span_payload(evt.get("content"))
                in_tok = int(payload.get("input_tokens") or 0)
                out_tok = int(payload.get("output_tokens") or 0)
                cached = int(payload.get("cached_tokens") or 0)
                cache_write = int(payload.get("cache_write_tokens") or 0)
                duration_ms = int(
                    payload.get("duration_ms") or evt.get("duration_ms") or 0
                )
                ttft_raw = payload.get("ttft_ms")
                ttft = int(ttft_raw) if isinstance(ttft_raw, (int, float)) else None
                finish_reason = str(payload.get("finish_reason", ""))
                error_text = str(payload.get("error", "") or "")
                empty = bool(payload.get("empty", False))
                sample: dict[str, Any] = {
                    "duration_ms": duration_ms,
                    "ttft_ms": ttft,
                    "input_tokens": in_tok,
                    "output_tokens": out_tok,
                    "cached_tokens": cached,
                    "cache_write_tokens": cache_write,
                    "finish_reason": finish_reason,
                    "error": error_text,
                    "empty": empty,
                }
                samples.append(sample)
                sum_input += in_tok
                sum_output += out_tok
                sum_cached += cached
                sum_cache_write += cache_write
                sum_llm_ms += duration_ms
                if ttft is not None and obs.ttft_ms is None:
                    obs.ttft_ms = ttft
                obs.context_peak_tokens = max(obs.context_peak_tokens, in_tok)
                if finish_reason == "length":
                    obs.truncations += 1
                if error_text:
                    obs.llm_errors += 1
                if empty:
                    obs.empty_responses += 1
        elif etype == "done":
            done_input = int(evt.get("input_tokens") or 0)
            done_output = int(evt.get("output_tokens") or 0)
            done_cached = int(evt.get("cached_tokens") or 0)
            explicit_stop = str(evt.get("stop_reason", "") or "")
            meta = evt.get("llm_request_meta")
            if isinstance(meta, dict) and meta:
                llm_request_meta = dict(meta)

    obs.final_text = "".join(texts)
    obs.tool_calls = list(calls.values())
    obs.steps = llm_calls
    obs.llm_samples = samples
    obs.tool_samples = tool_samples
    obs.tool_error_samples = _aggregate_tool_errors(tool_samples)
    obs.llm_request_meta = llm_request_meta
    obs.llm_ms = sum_llm_ms
    obs.tool_ms = sum_tool_ms
    obs.tool_errors = sum(1 for s in tool_samples if s.get("error"))
    obs.tool_arg_errors = sum(1 for s in tool_samples if s.get("arg_error"))
    obs.llm_errors = max(obs.llm_errors, top_level_errors)
    obs.input_tokens = (
        done_input if done_input is not None and (done_input or done_output) else sum_input
    )
    obs.output_tokens = (
        done_output if done_output is not None and (done_input or done_output) else sum_output
    )
    obs.cached_tokens = sum_cached or done_cached
    obs.cache_write_tokens = sum_cache_write
    obs.tokens = obs.input_tokens + obs.output_tokens
    if explicit_stop:
        obs.stop_reason = explicit_stop
    elif guardrail:
        obs.stop_reason = "guardrail"
    elif obs.llm_errors:
        obs.stop_reason = "error"
    elif events:
        obs.stop_reason = "stop"
    return obs
