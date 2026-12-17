"""把多份评测报告汇总为 Markdown 对照摘要（E3 可重复生成）。

用法::

    python -m evals.summarize out/chiron-loop-full.json out/deepagents-full.json
    python -m evals.summarize out/chiron-loop-full.json out/deepagents-full.json \\
        --out out/summary.md --all-tasks

摘要包含：公平性核对、核心效率/稳定性指标对照、分类差异、失败任务逐项明细与
**启发式**归因、逐任务差异。归因只用于快速定位，结论仍需结合原始报告人工复核。
"""

from __future__ import annotations

import argparse
import json
import sys
from pathlib import Path
from typing import Any

from evals.report import (
    EFFICIENCY_METRICS,
    FAIRNESS_KEYS,
    STABILITY_METRICS,
    SuiteReport,
    compare,
)

_CORE_EFFICIENCY: tuple[str, ...] = (
    "avg_steps",
    "avg_tool_calls",
    "avg_tokens",
    "cache_hit_rate",
    "avg_wall_ms",
    "avg_llm_ms",
    "llm_call_ms_p50",
    "llm_call_ms_p95",
    "llm_call_ms_trimmed_mean",
    "avg_tool_ms",
    "avg_ttft_ms",
    "avg_context_peak_tokens",
)
_CORE_STABILITY: tuple[str, ...] = (
    "tool_errors",
    "tool_arg_errors",
    "llm_errors",
    "truncations",
    "llm_spikes",
    "interrupted",
    "errors",
)


def load_reports(paths: list[str]) -> dict[str, SuiteReport]:
    """从报告 JSON 读取多侧结果（与 `evals.cli compare` 同一还原逻辑）。"""
    from evals.cli import _report_from_dict

    reports: dict[str, SuiteReport] = {}
    for raw in paths:
        payload = json.loads(Path(raw).read_text(encoding="utf-8"))
        if not isinstance(payload, dict):
            raise SystemExit(f"invalid report (expected object): {raw}")
        agent = str(payload.get("agent") or raw)
        reports[agent] = _report_from_dict(payload)
    return reports


def _pct(value: Any) -> str:
    try:
        return f"{float(value) * 100:.2f}%"
    except (TypeError, ValueError):
        return str(value)


def _num(value: Any, digits: int = 2) -> str:
    try:
        number = float(value)
    except (TypeError, ValueError):
        return str(value)
    if digits == 0:
        return f"{int(round(number)):,}"
    return f"{number:,.{digits}f}"


def _leader(metric: str, values: dict[str, Any], *, higher_is_better: bool) -> str:
    present = {a: float(v) for a, v in values.items() if v is not None}
    if len(present) < 2:
        return "—"
    if len(set(present.values())) == 1:
        return "持平"
    return (max if higher_is_better else min)(present, key=lambda a: present[a])


def classify_failure(
        failures_by_agent: dict[str, list[str]],
        metrics_by_agent: dict[str, dict[str, Any]],
) -> str:
    """启发式归因（仅用于摘要定位，需人工复核）。

    优先级：稳定性/轮次上限 → 护栏/工具层口径 → 共同失败（固件/模型）→ 单侧差异。
    """
    failed_agents = [a for a, fs in failures_by_agent.items() if fs]
    if not failed_agents:
        return "—"

    for agent in failed_agents:
        metrics = metrics_by_agent.get(agent) or {}
        stops = metrics.get("stop_reasons") or {}
        if (
                metrics.get("interrupted", 0)
                or metrics.get("errors", 0)
                or metrics.get("llm_errors", 0)
                or stops.get("timeout")
                or stops.get("max_turns")
        ):
            return "稳定性/轮次上限（interrupted / error / max_turns / timeout）"

    joined = " ".join(
        failure for failures in failures_by_agent.values() for failure in failures
    ).lower()
    if "guardrail" in joined or "tool_denied" in joined:
        return "护栏/工具层口径（guardrail / tool_denied，核对两侧工具策略）"

    if len(failed_agents) > 1:
        return "共同失败（固件难度或模型行为，先复核断言与固件）"
    return "单侧差异（模型随机性/循环差异）"


def _render_fairness(table: dict[str, Any], agents: list[str], lines: list[str]) -> None:
    fairness = table.get("fairness") or {}
    aligned = bool(fairness.get("aligned"))
    diff_keys = fairness.get("diff_keys") or []
    lines.append("## 公平性核对")
    lines.append("")
    if aligned:
        lines.append("公平性：**一致**（关键配置与任务集合均对齐）。")
    else:
        pieces: list[str] = []
        if diff_keys:
            pieces.append("`diff_keys`: " + ", ".join(f"`{k}`" for k in diff_keys))
        task_diff = fairness.get("task_set_diff") or {}
        for agent, missing in task_diff.items():
            if missing:
                pieces.append(
                    f"{agent} 缺 {len(missing)} 条任务：{', '.join(f'`{m}`' for m in missing)}"
                )
        lines.append("公平性：**不一致** — " + ("；".join(pieces) or "（见 checks）"))
    checks = fairness.get("checks") or {}
    lines.append("")
    lines.append("| 配置键 | " + " | ".join(agents) + " | 对齐 |")
    lines.append("|---" * (len(agents) + 2) + "|")
    for key in FAIRNESS_KEYS:
        row = checks.get(key)
        if not isinstance(row, dict):
            continue
        cells = []
        for agent in agents:
            value = row.get(agent)
            cells.append(str(value) if value is not None else "—")
        ok = "✅" if row.get("_aligned") else "❌"
        lines.append(f"| `{key}` | " + " | ".join(cells) + f" | {ok} |")
    lines.append("")


def _render_overview(table: dict[str, Any], agents: list[str], lines: list[str]) -> None:
    lines.append("## 核心指标对照")
    lines.append("")
    lines.append("| 指标 | " + " | ".join(agents) + " | 更优 |")
    lines.append("|---" * (len(agents) + 2) + "|")

    pass_values = {a: table.get(a, {}).get("pass@k") for a in agents}
    avg_values = {a: table.get(a, {}).get("avg@k") for a in agents}
    lines.append(
        "| pass@k | "
        + " | ".join(_pct(v) for v in pass_values.values())
        + f" | {_leader('pass@k', pass_values, higher_is_better=True)} |"
    )
    lines.append(
        "| avg@k | "
        + " | ".join(_pct(v) for v in avg_values.values())
        + f" | {_leader('avg@k', avg_values, higher_is_better=True)} |"
    )

    eff = table.get("efficiency_diff") or {}
    for metric in _CORE_EFFICIENCY:
        row = eff.get(metric) or {}
        cells = [_num(row.get(agent)) for agent in agents]
        leader = row.get("_leader") or "—"
        if row.get("_spread") == 0:
            leader = "持平"
        lines.append(f"| `{metric}` | " + " | ".join(cells) + f" | {leader} |")

    stab = table.get("stability_diff") or {}
    for metric in _CORE_STABILITY:
        row = stab.get(metric) or {}
        cells = [_num(row.get(agent), 0) for agent in agents]
        leader = row.get("_leader") or "—"
        if row.get("_spread") == 0:
            leader = "持平"
        lines.append(f"| `{metric}` | " + " | ".join(cells) + f" | {leader} |")
    lines.append("")


def _render_categories(table: dict[str, Any], agents: list[str], lines: list[str]) -> None:
    diff = table.get("by_category_diff") or {}
    lines.append("## 分类对照（pass@k）")
    lines.append("")
    lines.append("| 分类 | " + " | ".join(agents) + " | spread |")
    lines.append("|---" * (len(agents) + 2) + "|")
    for category in sorted(diff):
        row = diff[category]
        cells = [_pct(row.get(agent)) for agent in agents]
        spread = row.get("_spread", 0.0)
        lines.append(
            f"| `{category}` | " + " | ".join(cells) + f" | {_num(spread)} |"
        )
    lines.append("")


def _render_request_meta(
        reports: dict[str, SuiteReport], agents: list[str], lines: list[str]
) -> None:
    """展示各侧首个非空的 LLM 请求属性（client/model/streaming/stream_usage/session）。"""
    metas: dict[str, dict[str, Any]] = {}
    for agent in agents:
        report = reports.get(agent)
        if report is None:
            continue
        for task in report.tasks:
            meta = task.llm_request_meta
            if isinstance(meta, dict) and meta:
                metas[agent] = dict(meta)
                break
    if not metas:
        return
    keys = sorted({key for meta in metas.values() for key in meta})
    lines.append("## LLM 请求属性")
    lines.append("")
    lines.append("| 属性 | " + " | ".join(agents) + " |")
    lines.append("|---" * (len(agents) + 1) + "|")
    for key in keys:
        cells = []
        for agent in agents:
            value = (metas.get(agent) or {}).get(key)
            cells.append(str(value) if value is not None else "—")
        lines.append(f"| `{key}` | " + " | ".join(cells) + " |")
    lines.append("")


def _render_failures(
        table: dict[str, Any],
        reports: dict[str, SuiteReport],
        agents: list[str],
        lines: list[str],
) -> None:
    failures_by_task: dict[str, dict[str, list[str]]] = {}
    tool_errors_by_task: dict[str, dict[str, list[dict[str, Any]]]] = {}
    all_errors_by_agent: dict[str, dict[tuple[str, str], int]] = {}
    categories: dict[str, str] = {}
    for agent, report in reports.items():
        for task in report.tasks:
            categories[task.task_id] = task.category
            if task.failures:
                failures_by_task.setdefault(task.task_id, {})[agent] = list(task.failures)
            samples = [s for s in (task.tool_error_samples or []) if isinstance(s, dict)]
            if samples:
                tool_errors_by_task.setdefault(task.task_id, {})[agent] = samples
                bucket = all_errors_by_agent.setdefault(agent, {})
                for sample in samples:
                    key = (str(sample.get("name") or ""), str(sample.get("error") or ""))
                    bucket[key] = bucket.get(key, 0) + int(sample.get("count") or 0)

    task_rows = table.get("tasks") or {}
    failed_ids = sorted(
        task_id
        for task_id, row in task_rows.items()
        if any(float(row.get(a, {}).get("pass_rate", 1.0)) < 1.0 for a in agents)
    )
    lines.append("## 失败任务归因（启发式）")
    lines.append("")
    if not failed_ids:
        lines.append("两侧均无失败任务。")
    else:
        lines.append("| 任务 | 分类 | " + " | ".join(agents) + " | 归因 |")
        lines.append("|---" * (len(agents) + 3) + "|")
        for task_id in failed_ids:
            row = task_rows.get(task_id) or {}
            cells = []
            for agent in agents:
                m = row.get(agent) or {}
                cells.append(
                    f"pass={_pct(m.get('pass_rate'))} steps={_num(m.get('avg_steps'))} "
                    f"tokens={_num(m.get('avg_tokens'), 0)}"
                )
            failures_for_task = {
                agent: failures_by_task.get(task_id, {}).get(agent, []) for agent in agents
            }
            metrics_for_task = {
                agent: row.get(agent) or {} for agent in agents
            }
            reason = classify_failure(failures_for_task, metrics_for_task)
            detail = " ; ".join(
                f"{agent}: {fs[0]}" for agent, fs in failures_for_task.items() if fs
            )
            tool_detail = " ; ".join(
                f"{agent}: {sample.get('name')}×{sample.get('count')} "
                f"({str(sample.get('error', ''))[:80]})"
                for agent in agents
                for sample in tool_errors_by_task.get(task_id, {}).get(agent, [])[:2]
            )
            if tool_detail:
                detail = (detail + " ; 工具错误: " + tool_detail) if detail else tool_detail
            detail = detail.replace("|", "\\|").replace("\n", " ")
            lines.append(
                f"| `{task_id}` | `{categories.get(task_id, '')}` | "
                + " | ".join(cells)
                + f" | **{reason}**<br>{detail} |"
            )
        lines.append("")

    if any(all_errors_by_agent.values()):
        lines.append("### 工具错误样本（Top）")
        lines.append("")
        lines.append("| 侧 | 工具 | 错误摘要 | 次数 |")
        lines.append("|---|---|---|---|")
        for agent in agents:
            bucket = all_errors_by_agent.get(agent) or {}
            top = sorted(bucket.items(), key=lambda item: (-item[1], item[0][0], item[0][1]))[:5]
            for (name, error), count in top:
                err = error.replace("|", "\\|").replace("\n", " ")
                lines.append(f"| `{agent}` | `{name}` | {err[:120]} | {count} |")
        lines.append("")


def _render_tasks(
        table: dict[str, Any],
        agents: list[str],
        *,
        all_tasks: bool,
        lines: list[str],
) -> None:
    task_rows = table.get("tasks") or {}
    lines.append("## 逐任务对照")
    lines.append("")
    if all_tasks:
        selected = sorted(task_rows)
    else:
        selected = []
        for task_id, row in sorted(task_rows.items()):
            passes = [float(row.get(a, {}).get("pass_rate", 1.0)) for a in agents]
            steps = [float(row.get(a, {}).get("avg_steps", 0.0)) for a in agents]
            if len(set(passes)) > 1 or (steps and max(steps) - min(steps) >= 2.0):
                selected.append(task_id)

    if not selected:
        lines.append("（默认仅列出 pass@k 有差异或步骤差 ≥ 2 的任务；加 `--all-tasks` 显示全部。）")
        lines.append("")
        return

    lines.append("| 任务 | " + " | ".join(agents) + " |")
    lines.append("|---" * (len(agents) + 1) + "|")
    for task_id in selected:
        row = task_rows.get(task_id) or {}
        cells = []
        for agent in agents:
            m = row.get(agent) or {}
            cells.append(
                f"pass={_pct(m.get('pass_rate'))} · steps={_num(m.get('avg_steps'))} "
                f"· tools={_num(m.get('avg_tool_calls'))} · tokens={_num(m.get('avg_tokens'), 0)} "
                f"· wall={_num(m.get('avg_wall_ms'), 0)}ms"
            )
        lines.append(f"| `{task_id}` | " + " | ".join(cells) + " |")
    lines.append("")


def render_summary(
        reports: dict[str, SuiteReport],
        *,
        all_tasks: bool = False,
) -> str:
    """渲染多份报告为 Markdown 摘要（确定性排序，可直接写入文件比对）。"""
    if len(reports) < 2:
        raise ValueError("at least two reports are required")
    table = compare(reports)
    agents = list(reports.keys())
    total_tasks = len(table.get("tasks") or {})
    suite = reports[agents[0]].suite
    repeat = reports[agents[0]].repeat

    lines: list[str] = [
        "# 循环对照摘要",
        "",
        f"- suite：`{suite}`；任务数：{total_tasks}；repeat：{repeat}",
        "- 侧：" + "、".join(f"`{a}`" for a in agents),
        "",
    ]
    _render_fairness(table, agents, lines)
    _render_request_meta(reports, agents, lines)
    _render_overview(table, agents, lines)
    _render_categories(table, agents, lines)
    _render_failures(table, reports, agents, lines)
    _render_tasks(table, agents, all_tasks=all_tasks, lines=lines)
    lines.append(
        "> 归因由启发式规则生成，仅用于定位；结论请结合原始报告与工作区复核。"
    )
    lines.append("")
    return "\n".join(lines)


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        prog="evals-summarize",
        description="E3：把多份评测报告汇总为可读的 Markdown 对照摘要",
    )
    parser.add_argument("reports", nargs="+", help="报告 JSON 路径（至少两份）")
    parser.add_argument("--out", default="", help="输出 Markdown 路径（默认打印到 stdout）")
    parser.add_argument(
        "--all-tasks", action="store_true", help="逐任务对照列出全部任务（默认仅差异任务）"
    )
    args = parser.parse_args(argv)
    try:
        reports = load_reports(args.reports)
        markdown = render_summary(reports, all_tasks=args.all_tasks)
    except (OSError, ValueError, SystemExit) as exc:
        print(f"summarize failed: {exc}", file=sys.stderr)
        return 1
    if args.out:
        out = Path(args.out)
        out.parent.mkdir(parents=True, exist_ok=True)
        out.write_text(markdown, encoding="utf-8")
        print(f"summary written: {out}")
    else:
        print(markdown)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
