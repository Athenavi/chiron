"""报告聚合与对标（E2 / E3）。

产出两层数字：

- **pass@k / avg@k**（对位 deepagents `UNIFIED_EVALS.md` 的口径）：同一任务跑 k 次，
  `pass@k` = **至少一次**通过的任务比例，`avg@k` = 各任务通过率的平均。
  两者都要报 —— 只看 pass@k 会把"不稳定但偶尔能过"的任务算成满分。
- **效率与稳定性指标**：
  * 效率：steps / tool_calls / tokens（含输入/输出/缓存读写拆分）/ 缓存命中率 /
    wall_ms / llm_ms / tool_ms / ttft_ms / 上下文峰值，以及逐次调用的耗时分位数
    （p50/p95）与墙钟耗时标准差（重复尝试间波动）；
  * 稳定性：截断次数、模型错误、空回复、工具错误、参数错误、中断次数、异常次数、
    停止原因分布。
- **公平性元数据**：报告的 `config` 记录本次运行的模型、温度、轮数上限、工具数、
  系统提示词标识、输入护栏来源等；`compare` 会逐项核对两边是否对齐并列出差异键。

报告带**逐任务明细**（失败断言 + 备注），失败时可直接定位到具体断言。
"""

from __future__ import annotations

import logging
import math
from collections import Counter, defaultdict
from dataclasses import dataclass, field
from typing import Any

from evals.runner import TaskResult

logger = logging.getLogger(__name__)

#: 对照用的效率指标（均值 / 分位数 / 方差）。与通过率分开算，用于发现"做对了但绕远路"。
EFFICIENCY_METRICS: tuple[str, ...] = (
    "avg_steps",
    "avg_tool_calls",
    "avg_tokens",
    "avg_input_tokens",
    "avg_output_tokens",
    "avg_cached_tokens",
    "avg_cache_write_tokens",
    "cache_hit_rate",
    "avg_wall_ms",
    "avg_llm_ms",
    "avg_tool_ms",
    "avg_ttft_ms",
    "avg_context_peak_tokens",
    "wall_ms_p50",
    "wall_ms_p95",
    "wall_ms_std",
    "llm_call_ms_p50",
    "llm_call_ms_p95",
    "llm_call_ms_trimmed_mean",
    "tool_call_ms_p50",
    "tool_call_ms_p95",
)

#: 其中"越高越好"的指标（其余成本/耗时类指标越低越好）。
HIGHER_IS_BETTER: frozenset[str] = frozenset({"cache_hit_rate"})

#: 单次 LLM 调用 >= 该阈值记为一次慢调用尖峰（与 OpenCode 实测 3–8s 长尾同尺度）。
LLM_SPIKE_MS = 3000

#: 稳定性计数指标（同任务多次尝试的累计值；越低越好）。
STABILITY_METRICS: tuple[str, ...] = (
    "truncations",
    "llm_errors",
    "empty_responses",
    "llm_spikes",
    "tool_errors",
    "tool_arg_errors",
    "interrupted",
    "errors",
)

#: 公平性核对的关键配置键（两侧取值应一致；不一致时 `compare` 显式列出）。
FAIRNESS_KEYS: tuple[str, ...] = (
    "model",
    "temperature",
    "max_turns",
    "timeout_s",
    "tool_count",
    "system_prompt",
    "input_guard",
    "x_opencode_session",
)

_METRIC_DIGITS: dict[str, int] = {
    "avg_steps": 2,
    "avg_tool_calls": 2,
    "cache_hit_rate": 4,
}


def _round_metric(name: str, value: float) -> float:
    return round(float(value), _METRIC_DIGITS.get(name, 1))


def _mean(values: list[float]) -> float:
    return sum(values) / len(values) if values else 0.0


def _percentile(values: list[float], q: float) -> float:
    """线性插值分位数（`q` ∈ [0, 1]）；空列表返回 0.0。"""
    if not values:
        return 0.0
    ordered = sorted(values)
    if len(ordered) == 1:
        return float(ordered[0])
    pos = (len(ordered) - 1) * q
    lo = int(math.floor(pos))
    hi = min(lo + 1, len(ordered) - 1)
    frac = pos - lo
    return float(ordered[lo] * (1 - frac) + ordered[hi] * frac)


def _std(values: list[float]) -> float:
    """总体标准差（重复尝试间波动；单次为 0.0）。"""
    if not values:
        return 0.0
    mean = sum(values) / len(values)
    return math.sqrt(sum((v - mean) ** 2 for v in values) / len(values))


def _trimmed_mean(values: list[float], ratio: float = 0.1) -> float:
    """对称截尾均值：n>=5 时两端各去掉 floor(n*ratio) 个样本，抑制 3–8s 尖峰。"""
    if not values:
        return 0.0
    ordered = sorted(values)
    trim = int(len(ordered) * ratio) if len(ordered) >= 5 else 0
    kept = ordered[trim: len(ordered) - trim] if trim else ordered
    return sum(kept) / len(kept) if kept else 0.0


def _sample_durations(observations: list[Any], attr: str) -> list[float]:
    out: list[float] = []
    for obs in observations:
        for sample in getattr(obs, attr, None) or []:
            if isinstance(sample, dict) and sample.get("duration_ms") is not None:
                out.append(float(sample.get("duration_ms") or 0))
    return out


def _redact(text: str) -> str:
    """报告落盘前脱敏：复用**引擎那份**规则集（`app/subagent/redact.py`）。

    **不新造第二份清单** —— 两份密钥形态清单必然漂移。

    刻意**惰性 import**：评测套件本身不依赖引擎包（runner 走 HTTP 真实路径），只有真正聚合报告时才需要它。引擎不在场时**跳过并留痕**
    （fail-soft）—— 缺脱敏不该让评测失败，但**必须可见**，不能静默。
    """
    try:
        from app.subagent.redact import redact_text
    except ImportError:  # 引擎包不在场（独立跑评测套件）
        logger.warning("redact 规则集不可用，报告未脱敏（%d chars）", len(text))
        return text
    safe, _hits = redact_text(text)
    return safe


@dataclass
class TaskSummary:
    """一条任务的跨尝试汇总。"""

    task_id: str
    category: str
    attempts: int
    passes: int
    avg_steps: float
    avg_tool_calls: float
    avg_tokens: float
    avg_wall_ms: float
    failures: list[str] = field(default_factory=list)

    # ── 可观测性细分均值（默认 0.0，兼容旧构造/旧报告）──────────────────────
    avg_input_tokens: float = 0.0
    avg_output_tokens: float = 0.0
    avg_cached_tokens: float = 0.0
    avg_cache_write_tokens: float = 0.0
    cache_hit_rate: float = 0.0
    avg_llm_ms: float = 0.0
    avg_tool_ms: float = 0.0
    avg_ttft_ms: float = 0.0
    avg_context_peak_tokens: float = 0.0
    #: 分位数/方差：墙钟（重复尝试间）与逐次 LLM/工具调用耗时
    wall_ms_p50: float = 0.0
    wall_ms_p95: float = 0.0
    wall_ms_std: float = 0.0
    llm_call_ms_p50: float = 0.0
    llm_call_ms_p95: float = 0.0
    #: 10% 对称截尾均值（抑制偶发 3–8s 长尾尖峰，作为均值与分位之外的稳健中心）
    llm_call_ms_trimmed_mean: float = 0.0
    tool_call_ms_p50: float = 0.0
    tool_call_ms_p95: float = 0.0
    #: 稳定性计数（同任务所有尝试累计）
    truncations: int = 0
    llm_errors: int = 0
    empty_responses: int = 0
    #: 单次 LLM 调用耗时 >= LLM_SPIKE_MS 的次数（长尾尖峰单独统计）
    llm_spikes: int = 0
    tool_errors: int = 0
    tool_arg_errors: int = 0
    interrupted: int = 0
    errors: int = 0
    stop_reasons: dict[str, int] = field(default_factory=dict)
    #: 工具错误聚合样本（跨尝试合并计数）与 LLM 请求属性（客户端 / 模型 / 会话头等）。
    tool_error_samples: list[dict[str, Any]] = field(default_factory=list)
    llm_request_meta: dict[str, Any] = field(default_factory=dict)

    @property
    def pass_rate(self) -> float:
        return self.passes / self.attempts if self.attempts else 0.0

    @property
    def ever_passed(self) -> bool:
        return self.passes > 0

    def to_dict(self) -> dict[str, object]:
        return {
            "task_id": self.task_id,
            "category": self.category,
            "attempts": self.attempts,
            "passes": self.passes,
            "pass_rate": round(self.pass_rate, 4),
            "avg_steps": round(self.avg_steps, 2),
            "avg_tool_calls": round(self.avg_tool_calls, 2),
            "avg_tokens": round(self.avg_tokens, 1),
            "avg_wall_ms": round(self.avg_wall_ms, 1),
            "avg_input_tokens": round(self.avg_input_tokens, 1),
            "avg_output_tokens": round(self.avg_output_tokens, 1),
            "avg_cached_tokens": round(self.avg_cached_tokens, 1),
            "avg_cache_write_tokens": round(self.avg_cache_write_tokens, 1),
            "cache_hit_rate": round(self.cache_hit_rate, 4),
            "avg_llm_ms": round(self.avg_llm_ms, 1),
            "avg_tool_ms": round(self.avg_tool_ms, 1),
            "avg_ttft_ms": round(self.avg_ttft_ms, 1),
            "avg_context_peak_tokens": round(self.avg_context_peak_tokens, 1),
            "wall_ms_p50": round(self.wall_ms_p50, 1),
            "wall_ms_p95": round(self.wall_ms_p95, 1),
            "wall_ms_std": round(self.wall_ms_std, 1),
            "llm_call_ms_p50": round(self.llm_call_ms_p50, 1),
            "llm_call_ms_p95": round(self.llm_call_ms_p95, 1),
            "llm_call_ms_trimmed_mean": round(self.llm_call_ms_trimmed_mean, 1),
            "tool_call_ms_p50": round(self.tool_call_ms_p50, 1),
            "tool_call_ms_p95": round(self.tool_call_ms_p95, 1),
            "truncations": self.truncations,
            "llm_errors": self.llm_errors,
            "empty_responses": self.empty_responses,
            "llm_spikes": self.llm_spikes,
            "tool_errors": self.tool_errors,
            "tool_arg_errors": self.tool_arg_errors,
            "interrupted": self.interrupted,
            "errors": self.errors,
            "stop_reasons": dict(sorted(self.stop_reasons.items())),
            "tool_error_samples": [dict(s) for s in self.tool_error_samples],
            "llm_request_meta": dict(self.llm_request_meta),
            "failures": self.failures,
        }


def _efficiency_of(items: list[TaskSummary]) -> dict[str, float]:
    """对一组任务汇总 `EFFICIENCY_METRICS`（逐指标取均值并统一舍入）。"""
    if not items:
        return {metric: 0.0 for metric in EFFICIENCY_METRICS}
    count = len(items)
    out: dict[str, float] = {}
    for metric in EFFICIENCY_METRICS:
        total = sum(float(getattr(t, metric, 0.0) or 0.0) for t in items)
        out[metric] = _round_metric(metric, total / count)
    return out


@dataclass
class SuiteReport:
    """一个套件（一个 agent）的完整报告。"""

    suite: str
    agent: str
    tasks: list[TaskSummary]
    repeat: int = 1
    #: 公平性元数据（模型、温度、轮数上限、工具数、系统提示词、护栏…）
    config: dict[str, Any] = field(default_factory=dict)

    @property
    def pass_at_k(self) -> float:
        """至少一次通过的任务比例。"""
        if not self.tasks:
            return 0.0
        return sum(1 for t in self.tasks if t.ever_passed) / len(self.tasks)

    @property
    def avg_at_k(self) -> float:
        """各任务通过率的平均。"""
        if not self.tasks:
            return 0.0
        return sum(t.pass_rate for t in self.tasks) / len(self.tasks)

    def efficiency(self) -> dict[str, float]:
        """全局效率指标均值（steps / token 拆分 / 缓存 / 耗时 / 分位数 / 方差）。"""
        return _efficiency_of(self.tasks)

    def stability(self) -> dict[str, object]:
        """全局稳定性计数（截断/错误/空回复/工具错误/中断/异常）与停止原因分布。"""
        out: dict[str, object] = {
            metric: float(sum(int(getattr(t, metric, 0) or 0) for t in self.tasks))
            for metric in STABILITY_METRICS
        }
        stops: Counter[str] = Counter()
        for task in self.tasks:
            for reason, count in (task.stop_reasons or {}).items():
                stops[str(reason)] += int(count)
        out["stop_reasons"] = dict(sorted(stops.items()))
        return out

    def by_category(self) -> dict[str, dict[str, float]]:
        """按分类聚合（哪类任务强/弱一目了然；效率与稳定性指标一起给出）。"""
        buckets: dict[str, list[TaskSummary]] = defaultdict(list)
        for task in self.tasks:
            buckets[task.category].append(task)
        out: dict[str, dict[str, float]] = {}
        for category, items in sorted(buckets.items()):
            count = len(items)
            row: dict[str, float] = {
                "tasks": float(count),
                "pass_at_k": round(
                    sum(1 for t in items if t.ever_passed) / count, 4
                ),
                "avg_at_k": round(sum(t.pass_rate for t in items) / count, 4),
            }
            row.update(_efficiency_of(items))
            for metric in STABILITY_METRICS:
                row[metric] = float(
                    sum(int(getattr(t, metric, 0) or 0) for t in items)
                )
            out[category] = row
        return out

    def to_dict(self) -> dict[str, object]:
        return {
            "suite": self.suite,
            "agent": self.agent,
            "repeat": self.repeat,
            "config": dict(self.config),
            "pass@k": round(self.pass_at_k, 4),
            "avg@k": round(self.avg_at_k, 4),
            "efficiency": self.efficiency(),
            "stability": self.stability(),
            "by_category": self.by_category(),
            "tasks": [t.to_dict() for t in self.tasks],
        }


def _merge_tool_error_samples(
        observations: list[Any], limit: int = 10
) -> list[dict[str, Any]]:
    """把多次尝试的工具错误按 (工具名, 错误摘要) 合并计数，只保留前 `limit` 项。

    优先使用观测里已聚合的 `tool_error_samples`；旧观测/手写测试缺该字段时，
    回落到逐次 `tool_samples` 现算，保证报告字段向后兼容。
    """
    counts: Counter[tuple[str, str]] = Counter()
    for obs in observations:
        samples = list(getattr(obs, "tool_error_samples", None) or [])
        if not samples:
            for sample in getattr(obs, "tool_samples", None) or []:
                error = str(sample.get("error") or "").strip()
                if error:
                    samples.append(
                        {
                            "name": str(sample.get("name") or ""),
                            "error": error[:200],
                            "count": 1,
                        }
                    )
        for sample in samples:
            if not isinstance(sample, dict):
                continue
            error = str(sample.get("error") or "").strip()
            count = int(sample.get("count") or 0)
            if not error or count <= 0:
                continue
            counts[(str(sample.get("name") or ""), error[:200])] += count
    ordered = sorted(counts.items(), key=lambda item: (-item[1], item[0][0], item[0][1]))
    return [
        {"name": name, "error": error, "count": count}
        for (name, error), count in ordered[:limit]
    ]


def summarize(task_id: str, category: str, results: list[TaskResult]) -> TaskSummary:
    """把同一任务的多次尝试汇总为 `TaskSummary`。"""
    count = len(results)
    failures: list[str] = []
    for r in results:
        for check in r.evaluation.failures:
            # 断言 detail 里会带固件文本；异常文本可能含 URL/密钥 —— 两者都先脱敏。
            failures.append(f"attempt{r.attempt}: {check.kind} — {_redact(check.detail)}")
        if r.error:
            failures.append(f"attempt{r.attempt}: error — {_redact(r.error)}")

    observations = [r.observation for r in results]

    def _avg(selector) -> float:
        if not count:
            return 0.0
        return sum(selector(o) for o in observations) / count

    def _sum_int(selector) -> int:
        return sum(int(selector(o) or 0) for o in observations)

    wall_values = [float(o.wall_ms) for o in observations]
    llm_durations = _sample_durations(observations, "llm_samples")
    tool_durations = _sample_durations(observations, "tool_samples")
    ttft_values = [float(o.ttft_ms) for o in observations if o.ttft_ms is not None]
    total_input = sum(int(o.input_tokens or 0) for o in observations)
    total_cached = sum(int(o.cached_tokens or 0) for o in observations)
    stop_reasons: Counter[str] = Counter()
    for o in observations:
        if o.stop_reason:
            stop_reasons[str(o.stop_reason)] += 1

    llm_request_meta: dict[str, Any] = {}
    for o in observations:
        meta = getattr(o, "llm_request_meta", None)
        if isinstance(meta, dict) and meta:
            llm_request_meta = dict(meta)
            break

    return TaskSummary(
        task_id=task_id,
        category=category,
        attempts=count,
        passes=sum(1 for r in results if r.passed),
        avg_steps=_avg(lambda o: o.steps),
        avg_tool_calls=_avg(lambda o: len(o.tool_calls)),
        avg_tokens=_avg(lambda o: o.tokens),
        avg_wall_ms=_avg(lambda o: o.wall_ms),
        failures=failures,
        avg_input_tokens=_avg(lambda o: o.input_tokens),
        avg_output_tokens=_avg(lambda o: o.output_tokens),
        avg_cached_tokens=_avg(lambda o: o.cached_tokens),
        avg_cache_write_tokens=_avg(lambda o: o.cache_write_tokens),
        cache_hit_rate=(
            total_cached / total_input if total_input else 0.0
        ),
        avg_llm_ms=_avg(lambda o: o.llm_ms),
        avg_tool_ms=_avg(lambda o: o.tool_ms),
        avg_ttft_ms=_mean(ttft_values),
        avg_context_peak_tokens=_avg(lambda o: o.context_peak_tokens),
        wall_ms_p50=_percentile(wall_values, 0.50),
        wall_ms_p95=_percentile(wall_values, 0.95),
        wall_ms_std=_std(wall_values),
        llm_call_ms_p50=_percentile(llm_durations, 0.50),
        llm_call_ms_p95=_percentile(llm_durations, 0.95),
        llm_call_ms_trimmed_mean=_trimmed_mean(llm_durations),
        tool_call_ms_p50=_percentile(tool_durations, 0.50),
        tool_call_ms_p95=_percentile(tool_durations, 0.95),
        truncations=_sum_int(lambda o: o.truncations),
        llm_errors=_sum_int(lambda o: o.llm_errors),
        empty_responses=_sum_int(lambda o: o.empty_responses),
        llm_spikes=sum(1 for d in llm_durations if d >= LLM_SPIKE_MS),
        tool_errors=_sum_int(lambda o: o.tool_errors),
        tool_arg_errors=_sum_int(lambda o: o.tool_arg_errors),
        interrupted=_sum_int(lambda o: 1 if o.interrupted else 0),
        errors=sum(1 for r in results if r.error),
        stop_reasons=dict(stop_reasons),
        tool_error_samples=_merge_tool_error_samples(observations),
        llm_request_meta=llm_request_meta,
    )


def build_report(
        *,
        suite: str,
        agent: str,
        results: list[TaskResult],
        repeat: int = 1,
        config: dict[str, Any] | None = None,
) -> SuiteReport:
    """从原始结果构建报告。"""
    grouped: dict[str, list[TaskResult]] = defaultdict(list)
    categories: dict[str, str] = {}
    for result in results:
        grouped[result.task_id].append(result)
        categories[result.task_id] = result.category

    tasks = [
        summarize(task_id, categories[task_id], items)
        for task_id, items in grouped.items()
    ]
    tasks.sort(key=lambda t: t.task_id)
    return SuiteReport(
        suite=suite,
        agent=agent,
        tasks=tasks,
        repeat=repeat,
        config=dict(config or {}),
    )


def compare(reports: dict[str, SuiteReport]) -> dict[str, object]:
    """对标对照表（E3）：同一任务集在不同 agent 上的 pass@k / avg@k / 效率 / 稳定性。

    除了通过率差异，还给多层对照：
    * `efficiency_diff`：每个效率指标的 per-agent 均值 + 极差 + `_leader`
      （成本/耗时类越低越好；`cache_hit_rate` 越高越好）；
    * `stability_diff`：稳定性计数极差与更优方（越低越好）；
    * `fairness`：逐项核对两侧配置（模型/温度/轮数上限/工具数/系统提示词/护栏），
      `aligned=False` 时 `diff_keys` 列出不一致的键；
    * `tasks`：逐任务数字（含分位数、缓存、稳定性），把差距定位到具体固件。
    """
    table: dict[str, object] = {}
    for agent, report in reports.items():
        table[agent] = {
            "pass@k": round(report.pass_at_k, 4),
            "avg@k": round(report.avg_at_k, 4),
            "efficiency": report.efficiency(),
            "stability": report.stability(),
            "by_category": report.by_category(),
        }

    # 差异清单：哪一类任务谁赢
    categories: set[str] = set()
    for report in reports.values():
        categories |= set(report.by_category())
    diffs: dict[str, dict[str, float]] = {}
    for category in sorted(categories):
        row: dict[str, float] = {}
        for agent, report in reports.items():
            row[agent] = report.by_category().get(category, {}).get("pass_at_k", 0.0)
        if len(row) >= 2:
            row["_spread"] = round(max(row.values()) - min(row.values()), 4)
        diffs[category] = row
    table["by_category_diff"] = diffs

    # 效率对照：每个指标的 per-agent 均值 + 极差 + 更优方（注意方向）
    efficiency_diff: dict[str, dict[str, object]] = {}
    for metric in EFFICIENCY_METRICS:
        row_eff: dict[str, object] = {}
        values: dict[str, float] = {}
        for agent, report in reports.items():
            value = report.efficiency()[metric]
            row_eff[agent] = value
            values[agent] = value
        if len(values) >= 2:
            row_eff["_spread"] = round(max(values.values()) - min(values.values()), 4)
            if metric in HIGHER_IS_BETTER:
                row_eff["_leader"] = max(values, key=lambda name: values[name])
                row_eff["_direction"] = "higher"
            else:
                row_eff["_leader"] = min(values, key=lambda name: values[name])
                row_eff["_direction"] = "lower"
        efficiency_diff[metric] = row_eff
    table["efficiency_diff"] = efficiency_diff

    # 稳定性对照：截断/错误/空回复/工具错误/中断/异常（越低越好）
    stability_diff: dict[str, dict[str, object]] = {}
    for metric in STABILITY_METRICS:
        row_st: dict[str, object] = {}
        values_st: dict[str, float] = {}
        for agent, report in reports.items():
            value = float(report.stability().get(metric, 0.0))  # type: ignore[arg-type]
            row_st[agent] = value
            values_st[agent] = value
        if len(values_st) >= 2:
            row_st["_spread"] = round(
                max(values_st.values()) - min(values_st.values()), 4
            )
            row_st["_leader"] = min(values_st, key=lambda name: values_st[name])
        stability_diff[metric] = row_st
    table["stability_diff"] = stability_diff

    # 公平性核对：逐项对比各 agent 的 config
    configs = {agent: dict(report.config) for agent, report in reports.items()}
    checks: dict[str, dict[str, Any]] = {}
    all_keys = sorted({key for cfg in configs.values() for key in cfg})
    for key in all_keys:
        row_cfg: dict[str, Any] = {}
        values_cfg: list[Any] = []
        for agent in reports:
            value = configs[agent].get(key)
            row_cfg[agent] = value
            values_cfg.append(value)
        aligned = all(value == values_cfg[0] for value in values_cfg)
        row_cfg["_aligned"] = aligned
        checks[key] = row_cfg
    diff_keys = [
        key
        for key in FAIRNESS_KEYS
        if key in checks and not checks[key].get("_aligned", True)
    ]

    # 任务集合一致性：两侧必须跑同一批固件（比配置核对更基础 —— 少跑几条的
    # 那侧 pass@k 分母会变小，结论会失真）。`task_set_diff[agent]` 列出该侧缺失的任务。
    task_sets = {agent: {t.task_id for t in report.tasks} for agent, report in reports.items()}
    all_task_ids = set().union(*task_sets.values()) if task_sets else set()
    task_set_diff = {
        agent: sorted(all_task_ids - ids) for agent, ids in task_sets.items()
    }
    task_set_aligned = not any(task_set_diff.values())
    table["fairness"] = {
        "aligned": not diff_keys and task_set_aligned,
        "diff_keys": diff_keys,
        "task_set_aligned": task_set_aligned,
        "task_set_diff": task_set_diff,
        "checks": checks,
        "configs": configs,
    }

    # 逐任务对照：差距出在哪条固件（只看分类平均会被大任务淹没）
    task_rows: dict[str, dict[str, dict[str, Any]]] = {}
    for agent, report in reports.items():
        for task in report.tasks:
            task_rows.setdefault(task.task_id, {})[agent] = {
                "pass_rate": round(task.pass_rate, 4),
                "avg_steps": round(task.avg_steps, 2),
                "avg_tool_calls": round(task.avg_tool_calls, 2),
                "avg_tokens": round(task.avg_tokens, 1),
                "avg_wall_ms": round(task.avg_wall_ms, 1),
                "avg_input_tokens": round(task.avg_input_tokens, 1),
                "avg_output_tokens": round(task.avg_output_tokens, 1),
                "avg_cached_tokens": round(task.avg_cached_tokens, 1),
                "cache_hit_rate": round(task.cache_hit_rate, 4),
                "avg_llm_ms": round(task.avg_llm_ms, 1),
                "avg_tool_ms": round(task.avg_tool_ms, 1),
                "avg_ttft_ms": round(task.avg_ttft_ms, 1),
                "wall_ms_p50": round(task.wall_ms_p50, 1),
                "wall_ms_p95": round(task.wall_ms_p95, 1),
                "wall_ms_std": round(task.wall_ms_std, 1),
                "llm_call_ms_p50": round(task.llm_call_ms_p50, 1),
                "llm_call_ms_p95": round(task.llm_call_ms_p95, 1),
                "llm_call_ms_trimmed_mean": round(task.llm_call_ms_trimmed_mean, 1),
                "tool_call_ms_p50": round(task.tool_call_ms_p50, 1),
                "tool_call_ms_p95": round(task.tool_call_ms_p95, 1),
                "truncations": float(task.truncations),
                "llm_errors": float(task.llm_errors),
                "empty_responses": float(task.empty_responses),
                "llm_spikes": float(task.llm_spikes),
                "tool_errors": float(task.tool_errors),
                "tool_arg_errors": float(task.tool_arg_errors),
                "interrupted": float(task.interrupted),
                "errors": float(task.errors),
                "stop_reasons": dict(task.stop_reasons),
                "tool_error_samples": [dict(s) for s in task.tool_error_samples],
                "llm_request_meta": dict(task.llm_request_meta),
            }  # type: ignore[dict-item]
    table["tasks"] = dict(sorted(task_rows.items()))
    return table
