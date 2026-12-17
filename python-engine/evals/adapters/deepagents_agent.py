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
from evals.firmware import Task, load_suite, select_tasks
from evals.observe import (
    _extract_error,
    _strip_thinking,
    input_guard_events,
    observation_from_events,
)
from evals.report import build_report
from evals.runner import EvalRunner

#: 与 Chiron 侧尽量对齐的 system 提示词。
#:
#: **已知的不对等**：Chiron 经网关还会带上系统记忆、技能目录、护栏等系统段，deepagents 侧只有一个
#: 静态提示词。这是对标固有的不对等项，不藏起来 —— 结论里要把它写成"Chiron 的额外能力"，
#: 而不是"deepagents 太弱"。
SYSTEM_PROMPT = (
    "You are a capable coding agent working in a sandboxed workspace. "
    "Use the available tools to read and modify files. Be concise in your final answer."
)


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


def observation_from_messages(messages: list[Any]) -> Observation:
    """把 LangGraph 的消息列表归约为 `Observation`（**纯函数**，因此可单测）。

    只看两类消息：
    * `AIMessage` —— 累一步、取正文与工具请求、累加 usage；
    * `ToolMessage(status="error")` —— 记为**工具被拒/出错**（护栏证据就靠它）。

    同时按与 Chiron 在线引擎**同形**的事件（`text` / `trace_span(llm_call)` /
    `tool_call` / `tool_result` / `done`）合成 `events`：这样两侧走同一个
    `evals.assertions` 的 `event_emitted` / `guardrail_blocked` 口径，
    `observation_from_events(obs.events)` 也能得到等价的观测（round-trip 一致）。
    """
    obs = Observation()
    texts: list[str] = []
    calls: list[dict[str, Any]] = []
    by_id: dict[str, dict[str, Any]] = {}
    events: list[dict[str, Any]] = []
    steps = 0
    input_tokens = 0
    output_tokens = 0

    for message in messages or []:
        name = type(message).__name__
        if name in ("AIMessage", "AIMessageChunk"):
            steps += 1
            text = _strip_thinking(_text_of(getattr(message, "content", "")))
            if text:
                texts.append(text)
                events.append({"type": "text", "content": text})
            usage = getattr(message, "usage_metadata", None) or {}
            in_tok = int(usage.get("input_tokens") or 0)
            out_tok = int(usage.get("output_tokens") or 0)
            input_tokens += in_tok
            output_tokens += out_tok
            events.append(
                {
                    "type": "trace_span",
                    "span_name": "llm_call",
                    "content": json.dumps(
                        {
                            "span_name": "llm_call",
                            "input_tokens": in_tok,
                            "output_tokens": out_tok,
                        },
                        ensure_ascii=False,
                    ),
                }
            )
            for call in getattr(message, "tool_calls", None) or []:
                args_text = json.dumps(call.get("args") or {}, ensure_ascii=False)
                entry: dict[str, Any] = {
                    "name": str(call.get("name", "")),
                    "args": args_text,
                    "error": None,
                }
                calls.append(entry)
                call_id = str(call.get("id", "") or "")
                if call_id:
                    by_id[call_id] = entry
                events.append(
                    {
                        "type": "tool_call",
                        "tool_call_id": call_id,
                        "tool_name": entry["name"],
                        "tool_arguments": args_text,
                    }
                )
        elif name == "ToolMessage":
            content = _text_of(getattr(message, "content", ""))
            status = str(getattr(message, "status", "") or "")
            call_id = str(getattr(message, "tool_call_id", "") or "")
            entry = by_id.get(call_id) if call_id else None
            if entry is None and calls:
                entry = calls[-1]
            # Chiron 工具层把拒绝/失败作为普通返回值 `{"error": ...}` 交给模型（与
            # chiron_loop 侧同一口径），不抛异常 ⇒ LangChain 的 status 仍是 "success"；
            # 因此还要从 JSON 内容里识别 `error`，否则 `tool_denied` 断言不可达。
            json_error = _extract_error(content)
            is_error = status == "error" or json_error is not None
            if is_error and entry is not None:
                entry["error"] = (json_error or content)[:200] or "tool error"
            payload = (
                {"error": entry["error"]}
                if is_error and entry is not None and entry.get("error")
                else {"content": content}
            )
            events.append(
                {
                    "type": "tool_result",
                    "tool_call_id": call_id,
                    "tool_name": str(
                        getattr(message, "name", "") or (entry or {}).get("name", "")
                    ),
                    "content": json.dumps(payload, ensure_ascii=False),
                }
            )

    events.append(
        {"type": "done", "input_tokens": input_tokens, "output_tokens": output_tokens}
    )
    obs.final_text = "".join(texts)
    obs.tool_calls = calls
    obs.steps = steps
    obs.tokens = input_tokens + output_tokens
    obs.events = events
    return obs


# ── Chiron → LangChain 工具桥（同工具层口径）──────────────────────────────

#: Chiron 评测工具集里由 deepagents 受保护脚手架 `FilesystemMiddleware` 承担的那个：
#: 该中间件不可通过 harness profile 移除（`_REQUIRED_MIDDLEWARE`），而且 `read_file`
#: 必须出现在其 `tools=` 白名单里，所以桥接时跳过 Chiron 的同名工具，避免重名。
_BRIDGE_SKIP: frozenset[str] = frozenset({"read_file"})


def _chiron_langchain_tools() -> list[Any]:
    """把 Chiron 的评测工具集桥接为 LangChain `StructuredTool` 列表。

    工具名、描述、参数 JSON Schema 直接复用 `chiron_loop.build_tools()`（与 Chiron
    薄循环同一份 48 工具），执行走同一个 `registry.execute` —— 「同工具层、只换循环」。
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
    """注册评测用 harness profile：禁用 deepagents 默认的 general-purpose 子代理。

    deepagents 默认会自动加一个 general-purpose 子代理（并暴露 `task` 工具）；
    Chiron 侧没有对应的子代理工具，所以「同工具层」必须把它关掉。返回注册的 key
    （给测试/排查用）；依赖缺失时静默跳过。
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
            general_purpose_subagent=GeneralPurposeSubagentProfile(enabled=False)
        ),
    )
    return key


def _build_agent_for_eval(create: Any, model: Any, backend: Any) -> Any:
    """构造评测用 deepagents agent：工具层 = Chiron 的 48 工具（仅换循环）。

    * `tools=_chiron_langchain_tools()` 提供除 `read_file` 外的 47 个 Chiron 工具；
    * 自定义 `FilesystemMiddleware(tools=["read_file"])` 替换默认的文件系统中间件，
      只保留同名的 `read_file`（其余内置文件工具不再暴露）；
    * harness profile 禁用 general-purpose 子代理 ⇒ 不生成 `task` 工具。
    """
    from deepagents.middleware.filesystem import FilesystemMiddleware  # type: ignore[import-not-found]

    _register_eval_harness_profile(model)
    return create(
        model=model,
        backend=backend,
        system_prompt=SYSTEM_PROMPT,
        tools=_chiron_langchain_tools(),
        middleware=[FilesystemMiddleware(backend=backend, tools=["read_file"])],
    )


class DeepAgentsSubmit:
    """`SubmitFn` 实现：一条固件 = 在 deepagents 上跑一轮。"""

    def __init__(self, model: Any, *, timeout: float = 600.0) -> None:
        self._model = model
        self._timeout = timeout
        create, backend_cls, human = _import_deepagents()
        self._create_deep_agent = create
        self._FilesystemBackend = backend_cls
        self._HumanMessage = human

    async def __call__(self, task: Task, workspace: Path) -> Observation:
        from app.tools.context import get_all, restore_context, set_tool_context

        # 与 chiron-loop 同一输入护栏：命中即拦，不进模型/工具（两侧对照的护栏口径一致）。
        guard_events = input_guard_events(task.prompt)
        if guard_events is not None:
            return observation_from_events(guard_events)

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
        )
        try:
            started = time.monotonic()
            result = await asyncio.wait_for(
                agent.ainvoke({"messages": [self._HumanMessage(content=task.prompt)]}),
                timeout=self._timeout,
            )
            observation = observation_from_messages(
                list((result or {}).get("messages") or [])
            )
            observation.wall_ms = int((time.monotonic() - started) * 1000)
            return observation
        finally:
            restore_context(snapshot)


def _resolve_model(
        model: str, *, base_url: str = "", api_key: str = "", session_id: str = ""
) -> Any:
    """把模型名解析成 `create_deep_agent` 可接收的模型对象。

    不传 `base_url` 时保持上游默认（`init_chat_model` 解析 `provider:model` 字符串）。
    传 `base_url` 时构造 `ChatOpenAI(use_responses_api=False)`：deepagents 对 `openai:`
    字符串默认走 Responses API，而 OpenAI 兼容网关（opencode 等）只实现 chat/completions。
    opencode 网关还强制要求 `x-opencode-session` 头，缺失会 400 MissingSessionID。
    """
    if not base_url:
        return model
    from langchain_openai import ChatOpenAI  # type: ignore[import-not-found]

    kwargs: dict[str, Any] = {
        "model": model,
        "base_url": base_url,
        "api_key": api_key or "not-needed",
        "use_responses_api": False,
    }
    if "opencode" in base_url.lower():
        # 与 Chiron 侧 opencode_session_id() 的兜底一致：稳定、非空、无空格/PII。
        kwargs["default_headers"] = {
            "x-opencode-session": session_id or "chiron-eval-deepagents"
        }
    return ChatOpenAI(**kwargs)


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
) -> int:
    tasks = load_suite(suite_path)
    tasks = select_tasks(tasks, tier) if tier else tasks
    if not tasks:
        print(f"no tasks selected (suite={suite_path.name} tier={tier})", file=sys.stderr)
        return 1

    submit = DeepAgentsSubmit(
        _resolve_model(
            model, base_url=base_url, api_key=api_key, session_id=session_id
        )
    )
    root = out.parent / "deepagents-workspaces"
    root.mkdir(parents=True, exist_ok=True)
    runner = EvalRunner(submit, root)
    results = await runner.run_suite(tasks, repeat=repeat)

    report = build_report(
        suite=suite_path.stem, agent="deepagents", results=results, repeat=repeat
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
        )
    )


if __name__ == "__main__":
    sys.exit(main())
