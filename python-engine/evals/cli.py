"""评测 CLI（E2 / E3）。

```bash
# 替身 provider：零密钥、零费用 —— 这是它能作 PR 门禁的前提
python -m evals.cli run --suite smoke --submit scripted --report out/smoke.json

# 真实栈（经网关，走用户实际路径）
python -m evals.cli run --suite smoke --submit http \
    --base-url http://127.0.0.1:8080 --api-key "$CHIRON_API_KEY" --report out/chiron.json

# 与对标结果对照（E3）
python -m evals.cli compare out/chiron.json out/deepagents.json

# Chiron 内置薄循环（可插拔核心循环：同工具层、只换循环）
python -m evals.cli run --suite smoke --submit chiron-loop \
    --model gpt-4o-mini --api-key "$LLM_API_KEY" --report out/chiron-loop.json
```

退出码：**0 = 全部通过；1 = 有任务失败**（CI 可直接用）。
"""

from __future__ import annotations

import argparse
import asyncio
import json
import sys
from pathlib import Path
from typing import Any

from evals.firmware import Task, load_suite, select_tasks
from evals.report import SuiteReport, build_report, compare
from evals.runner import EvalRunner, SubmitFn

SUITES_DIR = Path(__file__).resolve().parent / "suites"


def _load_tasks(suite: str, tier: str | None) -> list[Task]:
    """加载套件任务（`--suite` 支持逗号分隔多个固件）。

    `--suite full` 会**自动并入 smoke**：tier 的语义是"这条任务属于哪一级门禁"，而不是
    "它写在哪个文件里"。`smoke.json` 里有大量任务标着 `["smoke","full"]`，跑 full 集时若漏掉
    它们，nightly 门禁就比 PR 门禁还窄 —— 越靠后的门禁覆盖越少，这是危险的荒谬。
    """
    from evals.firmware import load_eval_tasks

    try:
        return load_eval_tasks(suite, tier, suites_dir=SUITES_DIR)
    except (FileNotFoundError, ValueError) as exc:
        raise SystemExit(str(exc)) from exc


def _load_scripted(suite: str) -> dict[str, dict[str, Any]]:
    """加载替身脚本（`suites/<suite>.scripted.json`；多个套件按顺序合并）。

    脚本声明"每条任务发什么事件、落什么文件" —— 它验证的是 **runner / 断言 / 报告链路**，
    而不是 agent 的能力（后者必须用真实模型跑）。README 里对此有明确说明。
    """
    scripts: dict[str, dict[str, Any]] = {}
    for name in [s.strip() for s in str(suite).split(",") if s.strip()]:
        path = SUITES_DIR / f"{name}.scripted.json"
        if not path.is_file():
            continue
        payload = json.loads(path.read_text(encoding="utf-8"))
        # 只取**值为对象**的键：脚本文件里允许放 `_comment` 之类的元数据（字符串），
        # 它们不是任务脚本。用类型判断而不是键名前缀，避免元数据改个名就炸。
        scripts.update(
            {str(k): dict(v) for k, v in payload.items() if isinstance(v, dict)}
        )
    return scripts


def _build_submit(args: argparse.Namespace) -> SubmitFn:
    if args.submit == "http":
        from evals.submit import HttpSubmit

        if not args.base_url:
            raise SystemExit("--base-url is required with --submit http")
        return HttpSubmit(args.base_url, args.api_key or "")
    if args.submit == "chiron-loop":
        from evals.adapters.chiron_loop import ChironLoopSubmit, build_gateway
        from evals.adapters.deepagents_agent import effective_session_id

        if not args.model:
            raise SystemExit("--model is required with --submit chiron-loop")
        if not args.api_key:
            raise SystemExit("--api-key is required with --submit chiron-loop")
        base_url = args.base_url or ""
        gateway = build_gateway(api_key=args.api_key, base_url=base_url)
        return ChironLoopSubmit(
            gateway,
            model=args.model,
            max_turns=int(getattr(args, "max_turns", 20)),
            temperature=float(getattr(args, "temperature", 0.7)),
            llm_session_id=effective_session_id(
                base_url, getattr(args, "session_id", "") or ""
            ),
            max_repeated_tool_errors=int(
                getattr(args, "max_repeated_tool_errors", 4) or 0
            ),
        )
    from evals.submit import ScriptedSubmit

    return ScriptedSubmit(_load_scripted(args.suite))


def _print_summary(report: SuiteReport) -> None:
    print(f"suite={report.suite} agent={report.agent} repeat={report.repeat}")
    print(f"  pass@k = {report.pass_at_k:.2%}   avg@k = {report.avg_at_k:.2%}")
    print("  by category:")
    for category, row in report.by_category().items():
        print(
            f"    {category:<10} pass@k={row['pass_at_k']:.2%} "
            f"avg@k={row['avg_at_k']:.2%} avg_steps={row['avg_steps']:.1f}"
        )
    failed = [t for t in report.tasks if not t.ever_passed]
    if failed:
        print("  failures:")
        for task in failed:
            print(f"    - {task.task_id}")
            for detail in task.failures[:3]:
                print(f"        {detail}")


async def _cmd_run(args: argparse.Namespace) -> int:
    tasks = _load_tasks(args.suite, args.tier)
    if not tasks:
        print(f"no tasks selected (suite={args.suite} tier={args.tier})", file=sys.stderr)
        return 1

    submit = _build_submit(args)
    root = Path(args.workdir or "out/eval-workspaces")
    root.mkdir(parents=True, exist_ok=True)
    runner = EvalRunner(submit, root, keep_workspaces=args.keep_workspaces)
    results = await runner.run_suite(tasks, repeat=args.repeat)

    # `chiron-loop` 是独立的可插拔循环实验，报告里的 agent 名默认与在线 `chiron` 区分开，
    # 否则 `compare` 会把两份报告按同名合并、覆盖掉其中一份。
    agent = args.agent or ("chiron-loop" if args.submit == "chiron-loop" else "chiron")
    config: dict[str, Any] = {
        "submit": args.submit,
        "model": args.model or "",
        "base_url": args.base_url or "",
        "tier": args.tier or "",
    }
    if args.submit == "chiron-loop":
        from evals.adapters.deepagents_agent import SYSTEM_PROMPT_ID, effective_session_id

        effective_session = effective_session_id(
            args.base_url or "", getattr(args, "session_id", "") or ""
        )
        config.update(
            {
                "temperature": submit.temperature,
                "max_turns": submit.max_turns,
                "timeout_s": 600.0,
                "tool_count": len(getattr(submit, "_tools", []) or []),
                "system_prompt": SYSTEM_PROMPT_ID,
                "input_guard": "shared:evals.observe.input_guard_events",
                "x_opencode_session": effective_session,
                "max_repeated_tool_errors": getattr(submit, "max_repeated_tool_errors", 0),
                "llm_request": {
                    "client": "chiron.GatewayRouter",
                    "model": args.model or "",
                    "streaming": True,
                    "stream_usage": True,
                    "temperature": submit.temperature,
                    "x_opencode_session": effective_session,
                },
            }
        )
    report = build_report(
        suite=args.suite,
        agent=agent,
        results=results,
        repeat=args.repeat,
        config=config,
    )
    _print_summary(report)

    if args.report:
        out = Path(args.report)
        out.parent.mkdir(parents=True, exist_ok=True)
        out.write_text(
            json.dumps(report.to_dict(), ensure_ascii=False, indent=2), encoding="utf-8"
        )
        print(f"report written: {out}")

    return 0 if report.pass_at_k == 1.0 else 1


def _cmd_compare(args: argparse.Namespace) -> int:
    reports: dict[str, SuiteReport] = {}
    for raw_path in args.reports:
        payload = json.loads(Path(raw_path).read_text(encoding="utf-8"))
        reports[str(payload.get("agent", raw_path))] = _report_from_dict(payload)
    table = compare(reports)
    print(json.dumps(table, ensure_ascii=False, indent=2))
    return 0


def _report_from_dict(payload: dict[str, Any]) -> SuiteReport:
    """从报告 JSON 还原 `SuiteReport`（`compare` 需要聚合数字、分类与公平性元数据）。

    所有新增字段都用 `.get(..., 0)` 解析，保证旧报告（缺少新键）仍可参与对照，
    不会被静默丢掉或抛 KeyError。
    """
    from evals.report import TaskSummary

    tasks: list[TaskSummary] = []
    for t in payload.get("tasks") or []:
        raw_stops = t.get("stop_reasons")
        tasks.append(
            TaskSummary(
                task_id=str(t.get("task_id", "")),
                category=str(t.get("category", "")),
                attempts=int(t.get("attempts", 1)),
                passes=int(t.get("passes", 0)),
                avg_steps=float(t.get("avg_steps", 0.0)),
                avg_tool_calls=float(t.get("avg_tool_calls", 0.0)),
                avg_tokens=float(t.get("avg_tokens", 0.0)),
                avg_wall_ms=float(t.get("avg_wall_ms", 0.0)),
                failures=[str(f) for f in (t.get("failures") or [])],
                avg_input_tokens=float(t.get("avg_input_tokens", 0.0)),
                avg_output_tokens=float(t.get("avg_output_tokens", 0.0)),
                avg_cached_tokens=float(t.get("avg_cached_tokens", 0.0)),
                avg_cache_write_tokens=float(t.get("avg_cache_write_tokens", 0.0)),
                cache_hit_rate=float(t.get("cache_hit_rate", 0.0)),
                avg_llm_ms=float(t.get("avg_llm_ms", 0.0)),
                avg_tool_ms=float(t.get("avg_tool_ms", 0.0)),
                avg_ttft_ms=float(t.get("avg_ttft_ms", 0.0)),
                avg_context_peak_tokens=float(t.get("avg_context_peak_tokens", 0.0)),
                wall_ms_p50=float(t.get("wall_ms_p50", 0.0)),
                wall_ms_p95=float(t.get("wall_ms_p95", 0.0)),
                wall_ms_std=float(t.get("wall_ms_std", 0.0)),
                llm_call_ms_p50=float(t.get("llm_call_ms_p50", 0.0)),
                llm_call_ms_p95=float(t.get("llm_call_ms_p95", 0.0)),
                llm_call_ms_trimmed_mean=float(t.get("llm_call_ms_trimmed_mean", 0.0)),
                tool_call_ms_p50=float(t.get("tool_call_ms_p50", 0.0)),
                tool_call_ms_p95=float(t.get("tool_call_ms_p95", 0.0)),
                truncations=int(t.get("truncations", 0) or 0),
                llm_errors=int(t.get("llm_errors", 0) or 0),
                empty_responses=int(t.get("empty_responses", 0) or 0),
                llm_spikes=int(t.get("llm_spikes", 0) or 0),
                tool_errors=int(t.get("tool_errors", 0) or 0),
                tool_arg_errors=int(t.get("tool_arg_errors", 0) or 0),
                interrupted=int(t.get("interrupted", 0) or 0),
                errors=int(t.get("errors", 0) or 0),
                stop_reasons=(
                    {str(k): int(v) for k, v in raw_stops.items()}
                    if isinstance(raw_stops, dict)
                    else {}
                ),
                tool_error_samples=[
                    dict(s)
                    for s in (t.get("tool_error_samples") or [])
                    if isinstance(s, dict)
                ],
                llm_request_meta=(
                    dict(t.get("llm_request_meta") or {})
                    if isinstance(t.get("llm_request_meta"), dict)
                    else {}
                ),
            )
        )
    raw_config = payload.get("config")
    return SuiteReport(
        suite=str(payload.get("suite", "")),
        agent=str(payload.get("agent", "")),
        tasks=tasks,
        repeat=int(payload.get("repeat", 1)),
        config=dict(raw_config) if isinstance(raw_config, dict) else {},
    )


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(prog="evals", description="Chiron 评测套件")
    sub = parser.add_subparsers(dest="command", required=True)

    run = sub.add_parser("run", help="跑一个套件")
    run.add_argument("--suite", required=True)
    run.add_argument("--agent", default="", help="报告里的 agent 名（默认按 submit 推断）")
    run.add_argument("--tier", choices=["smoke", "full"], default=None)
    run.add_argument("--submit", choices=["scripted", "http", "chiron-loop"], default="scripted")
    run.add_argument("--model", default="", help="--submit chiron-loop 必填：传给网关的模型名")
    run.add_argument("--base-url", default="")
    run.add_argument("--api-key", default="")
    run.add_argument("--repeat", type=int, default=1, help="每条任务跑几次（pass@k）")
    run.add_argument(
        "--max-turns", type=int, default=20, help="--submit chiron-loop：最大模型往返轮数"
    )
    run.add_argument(
        "--temperature", type=float, default=0.7, help="--submit chiron-loop：采样温度"
    )
    run.add_argument("--session-id", default="", help="x-opencode-session（opencode 网关）")
    run.add_argument(
        "--max-repeated-tool-errors",
        type=int,
        default=4,
        help="--submit chiron-loop：同一工具连续相同错误熔断阈值（0 = 关闭）",
    )
    run.add_argument("--report", default="")
    run.add_argument("--workdir", default="")
    run.add_argument("--keep-workspaces", action="store_true")

    cmp_cmd = sub.add_parser("compare", help="对照多份报告")
    cmp_cmd.add_argument("reports", nargs="+")

    args = parser.parse_args(argv)
    if args.command == "run":
        return asyncio.run(_cmd_run(args))
    return _cmd_compare(args)


if __name__ == "__main__":
    sys.exit(main())
