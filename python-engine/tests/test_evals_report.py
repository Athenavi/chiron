"""评测报告的**脱敏**（`evals/report.py`）。

报告是**会上传的制品**（CI artifact / 贴进 issue），而失败明细里有两类自由文本：
① 断言 `detail`（带固件文本）② 异常 `error`（可能带 URL / 密钥）。
"报告脱敏"是安全边界的一条 ⇒ 这里把它钉住。

两条纪律：
* **复用引擎那份规则集**（`app/subagent/redact.py`），**不新造第二份清单**（两份必然漂移）；
* 评测套件本身**不 import 引擎**（runner 走 HTTP 真实路径），
  所以脱敏是**惰性 import**，引擎不在场时跳过并留痕（fail-soft，但必须可见）。
"""
from __future__ import annotations

import json

from evals.assertions import Check, Evaluation, Observation
from evals.report import SuiteReport, TaskSummary, compare, summarize
from evals.runner import TaskResult


def _result(*, detail: str = "", error: str = "") -> TaskResult:
    check = Check(kind="final_text_contains", ok=False, detail=detail)
    return TaskResult(
        task_id="t1",
        category="smoke",
        passed=False,
        evaluation=Evaluation(passed=False, success_checks=[check], efficiency_notes=[]),
        observation=Observation(),
        attempt=1,
        error=error,
    )


def test_failure_detail_is_redacted():
    """断言 detail 里的密钥形态不得原样进报告。"""
    summary = summarize("t1", "smoke", [_result(detail="期望含 password=hunter2secret")])

    joined = " ".join(summary.failures)
    assert "hunter2secret" not in joined, joined
    assert "[REDACTED" in joined, joined


def test_error_text_is_redacted():
    """异常文本同样要脱敏 —— 它是最容易夹带 URL / 密钥的那一类。"""
    summary = summarize(
        "t1", "smoke", [_result(error="RuntimeError: openai_key=sk-abcdefghijklmnopqrstuvwxyz")]
    )

    joined = " ".join(summary.failures)
    assert "sk-abcdefghijklmnopqrstuvwxyz" not in joined, joined
    assert "[REDACTED" in joined, joined


def test_ordinary_failure_text_is_not_over_redacted():
    """脱敏只认**明确的密钥形态**，不能把正常断言文本也打码（否则报告失去可读性）。"""
    summary = summarize("t1", "smoke", [_result(detail="最终回答缺少「排序」二字")])

    joined = " ".join(summary.failures)
    assert "排序" in joined
    assert "[REDACTED" not in joined


def test_summary_covers_observability_percentiles_and_stability():
    """汇总必须覆盖全部可观测维度：token 拆分/缓存、耗时、分位数、方差、稳定性计数。"""

    def _res(
            wall_ms: int,
            *,
            llm_samples: list[dict],
            tool_samples: list[dict],
            ttft_ms: int,
            cache: int,
            stop: str = "stop",
    ) -> TaskResult:
        obs = Observation(
            steps=2,
            tokens=120,
            wall_ms=wall_ms,
            input_tokens=100,
            output_tokens=20,
            cached_tokens=cache,
            cache_write_tokens=5,
            ttft_ms=ttft_ms,
            llm_ms=300,
            tool_ms=40,
            context_peak_tokens=1500,
            truncations=1 if stop == "length" else 0,
            llm_errors=0,
            empty_responses=0,
            tool_errors=1,
            tool_arg_errors=2,
            stop_reason=stop,
            interrupted=stop == "max_turns",
            llm_samples=llm_samples,
            tool_samples=tool_samples,
        )
        return TaskResult(
            task_id="t1",
            category="file_edit",
            passed=True,
            evaluation=Evaluation(passed=True, success_checks=[], efficiency_notes=[]),
            observation=obs,
            attempt=0,
        )

    r1 = _res(
        1000,
        llm_samples=[
            {"duration_ms": 100, "ttft_ms": 30},
            {"duration_ms": 300, "ttft_ms": 90},
        ],
        tool_samples=[{"name": "read_file", "duration_ms": 10}],
        ttft_ms=30,
        cache=40,
    )
    r2 = _res(
        2000,
        llm_samples=[{"duration_ms": 500}],
        tool_samples=[{"name": "read_file", "duration_ms": 30}],
        ttft_ms=60,
        cache=60,
        stop="max_turns",
    )

    summary = summarize("t1", "file_edit", [r1, r2])

    assert summary.avg_input_tokens == 100
    assert summary.avg_output_tokens == 20
    assert summary.avg_cached_tokens == 50
    assert summary.avg_cache_write_tokens == 5
    assert summary.cache_hit_rate == 0.5  # (40 + 60) / (100 + 100)
    assert summary.avg_llm_ms == 300
    assert summary.avg_tool_ms == 40
    assert summary.avg_ttft_ms == 45
    assert summary.avg_context_peak_tokens == 1500
    # 分位数：llm durations [100, 300, 500] → p50=300, p95=480
    assert summary.llm_call_ms_p50 == 300.0
    assert summary.llm_call_ms_p95 == 480.0
    assert summary.tool_call_ms_p50 == 20.0
    assert summary.wall_ms_p50 == 1500.0
    assert summary.wall_ms_std == 500.0
    assert summary.truncations == 0
    assert summary.tool_errors == 2
    assert summary.tool_arg_errors == 4
    assert summary.interrupted == 1
    assert summary.stop_reasons == {"max_turns": 1, "stop": 1}


def test_compare_flags_fairness_stability_and_directions():
    """compare 必须给出公平性核对、稳定性极差，并区分指标更优方向。"""
    aligned_config = {
        "model": "m",
        "temperature": 0.7,
        "max_turns": 20,
        "timeout_s": 600.0,
        "tool_count": 48,
        "system_prompt": "shared",
        "input_guard": "shared",
    }
    chiron = SuiteReport(
        "smoke",
        "chiron-loop",
        [
            TaskSummary(
                "t1",
                "file_edit",
                2,
                2,
                2.0,
                2.0,
                100.0,
                1000.0,
                cache_hit_rate=0.6,
            )
        ],
        2,
        config=dict(aligned_config),
    )
    deep = SuiteReport(
        "smoke",
        "deepagents",
        [
            TaskSummary(
                "t1",
                "file_edit",
                2,
                1,
                3.0,
                3.0,
                200.0,
                2000.0,
                cache_hit_rate=0.4,
                truncations=1,
                llm_errors=2,
            )
        ],
        2,
        config={**aligned_config, "max_turns": 30},
    )

    table = compare({"chiron-loop": chiron, "deepagents": deep})

    fairness = table["fairness"]
    assert fairness["aligned"] is False  # type: ignore[index]
    assert fairness["diff_keys"] == ["max_turns"]  # type: ignore[index]
    eff = table["efficiency_diff"]
    assert eff["cache_hit_rate"]["_direction"] == "higher"  # type: ignore[index]
    assert eff["cache_hit_rate"]["_leader"] == "chiron-loop"  # type: ignore[index]
    assert eff["avg_tokens"]["_direction"] == "lower"  # type: ignore[index]
    stability = table["stability_diff"]
    assert stability["llm_errors"]["_leader"] == "chiron-loop"  # type: ignore[index]
    assert stability["llm_errors"]["_spread"] == 2.0  # type: ignore[index]
    assert table["chiron-loop"]["stability"]["stop_reasons"] == {}  # type: ignore[index]


def test_report_round_trip_preserves_observability_and_fairness():
    """报告落盘 → `_report_from_dict` 还原后，新指标、config 与对照仍可用。"""
    from evals import cli

    task = TaskSummary(
        "t1",
        "file_edit",
        2,
        1,
        2.5,
        3.0,
        120.0,
        1500.0,
        avg_input_tokens=100.0,
        avg_output_tokens=20.0,
        avg_cached_tokens=40.0,
        cache_hit_rate=0.4,
        avg_llm_ms=300.0,
        avg_tool_ms=50.0,
        avg_ttft_ms=120.0,
        avg_context_peak_tokens=900.0,
        wall_ms_p50=1500.0,
        wall_ms_p95=1900.0,
        wall_ms_std=400.0,
        llm_call_ms_p50=110.0,
        llm_call_ms_p95=350.0,
        tool_call_ms_p50=20.0,
        tool_call_ms_p95=60.0,
        truncations=1,
        llm_errors=2,
        empty_responses=0,
        tool_errors=1,
        tool_arg_errors=3,
        interrupted=1,
        errors=0,
        stop_reasons={"length": 1, "stop": 1},
    )
    report = SuiteReport(
        "smoke",
        "chiron-loop",
        [task],
        2,
        config={
            "model": "m",
            "temperature": 0.7,
            "max_turns": 20,
            "timeout_s": 600.0,
            "tool_count": 48,
            "system_prompt": "shared",
            "input_guard": "shared",
        },
    )
    payload = json.loads(json.dumps(report.to_dict(), ensure_ascii=False))

    restored = cli._report_from_dict(payload)

    assert restored.config["tool_count"] == 48
    restored_task = restored.tasks[0]
    assert restored_task.avg_cached_tokens == 40.0
    assert restored_task.llm_call_ms_p95 == 350.0
    assert restored_task.stop_reasons == {"length": 1, "stop": 1}
    assert restored.efficiency()["cache_hit_rate"] == 0.4
    assert restored.stability()["llm_errors"] == 2.0


def test_compare_flags_task_set_mismatch():
    """两侧跑了不同任务集合时必须判不公平（少跑的一侧 pass@k 分母更小）。"""
    cfg = {
        "model": "m",
        "temperature": 0.7,
        "max_turns": 20,
        "timeout_s": 600.0,
        "tool_count": 49,
        "system_prompt": "shared",
        "input_guard": "shared",
    }

    def _task(task_id: str) -> TaskSummary:
        return TaskSummary(task_id, "file_edit", 1, 1, 1.0, 1.0, 10.0, 100.0)

    chiron = SuiteReport("full", "chiron-loop", [_task("t1"), _task("t2")], 1, config=dict(cfg))
    deep = SuiteReport("full", "deepagents", [_task("t1")], 1, config=dict(cfg))

    fairness = compare({"chiron-loop": chiron, "deepagents": deep})["fairness"]
    assert fairness["aligned"] is False
    assert fairness["diff_keys"] == []
    assert fairness["task_set_aligned"] is False
    assert fairness["task_set_diff"]["chiron-loop"] == []
    assert fairness["task_set_diff"]["deepagents"] == ["t2"]


def test_summarize_aggregates_tool_error_samples_and_llm_request_meta():
    ok = Evaluation(passed=True, success_checks=[], efficiency_notes=[])
    obs1 = Observation(
        tool_samples=[
            {"name": "read_file", "duration_ms": 1, "error": "ENOENT a", "arg_error": False},
            {"name": "read_file", "duration_ms": 1, "error": "ENOENT a", "arg_error": False},
            {"name": "write_file", "duration_ms": 1, "error": "", "arg_error": False},
        ],
        llm_request_meta={
            "client": "chiron.GatewayRouter",
            "x_opencode_session": "s1",
            "stream_usage": True,
        },
    )
    obs2 = Observation(
        tool_samples=[
            {"name": "write_file", "duration_ms": 1, "error": "ENOENT a", "arg_error": False},
        ]
    )
    r1 = TaskResult(
        task_id="t1", category="file_edit", passed=True, evaluation=ok, observation=obs1, attempt=1
    )
    r2 = TaskResult(
        task_id="t1", category="file_edit", passed=True, evaluation=ok, observation=obs2, attempt=2
    )

    summary = summarize("t1", "file_edit", [r1, r2])

    assert summary.tool_error_samples == [
        {"name": "read_file", "error": "ENOENT a", "count": 2},
        {"name": "write_file", "error": "ENOENT a", "count": 1},
    ]
    assert summary.llm_request_meta["x_opencode_session"] == "s1"
    payload = summary.to_dict()
    assert payload["tool_error_samples"][0]["count"] == 2
    assert payload["llm_request_meta"]["client"] == "chiron.GatewayRouter"


def test_observation_from_events_aggregates_tool_errors_and_reads_request_meta():
    from evals.observe import observation_from_events

    events = [
        {"type": "tool_call", "tool_call_id": "c1", "tool_name": "read_file", "tool_arguments": "{}"},
        {
            "type": "tool_result",
            "tool_call_id": "c1",
            "tool_name": "read_file",
            "content": json.dumps({"error": "ENOENT x"}),
            "duration_ms": 3,
        },
        {"type": "tool_call", "tool_call_id": "c2", "tool_name": "read_file", "tool_arguments": "{}"},
        {
            "type": "tool_result",
            "tool_call_id": "c2",
            "tool_name": "read_file",
            "content": json.dumps({"error": "ENOENT x"}),
            "duration_ms": 3,
        },
        {
            "type": "done",
            "input_tokens": 1,
            "output_tokens": 1,
            "stop_reason": "stop",
            "llm_request_meta": {
                "client": "chiron.GatewayRouter",
                "model": "m",
                "x_opencode_session": "s1",
                "stream_usage": True,
            },
        },
    ]

    obs = observation_from_events(events)

    assert obs.tool_errors == 2
    assert obs.tool_error_samples == [{"name": "read_file", "error": "ENOENT x", "count": 2}]
    assert obs.llm_request_meta["x_opencode_session"] == "s1"


def test_report_round_trip_preserves_tool_error_samples_and_request_meta():
    from evals import cli

    report = SuiteReport(
        "full",
        "chiron-loop",
        [
            TaskSummary(
                "t1",
                "file_edit",
                1,
                1,
                1.0,
                1.0,
                10.0,
                100.0,
                tool_error_samples=[{"name": "read_file", "error": "ENOENT", "count": 2}],
                llm_request_meta={"x_opencode_session": "s1", "stream_usage": True},
            )
        ],
        1,
    )

    restored = cli._report_from_dict(json.loads(json.dumps(report.to_dict())))

    assert restored.tasks[0].tool_error_samples == [
        {"name": "read_file", "error": "ENOENT", "count": 2}
    ]
    assert restored.tasks[0].llm_request_meta == {"x_opencode_session": "s1", "stream_usage": True}


def test_compare_flags_opencode_session_mismatch():
    cfg = {
        "model": "m",
        "temperature": 0.7,
        "max_turns": 20,
        "timeout_s": 600.0,
        "tool_count": 49,
        "system_prompt": "shared",
        "input_guard": "shared",
        "x_opencode_session": "sess-1",
    }
    task = TaskSummary("t1", "file_edit", 1, 1, 1.0, 1.0, 10.0, 100.0)
    chiron = SuiteReport("full", "chiron-loop", [task], 1, config=dict(cfg))
    deep = SuiteReport(
        "full", "deepagents", [task], 1, config={**cfg, "x_opencode_session": "sess-2"}
    )

    fairness = compare({"chiron-loop": chiron, "deepagents": deep})["fairness"]

    assert fairness["aligned"] is False
    assert fairness["diff_keys"] == ["x_opencode_session"]


def test_summary_reports_trimmed_mean_and_llm_spikes():
    obs = Observation(
        llm_samples=[{"duration_ms": 100} for _ in range(8)]
                    + [{"duration_ms": 5000}, {"duration_ms": 6000}]
    )
    result = TaskResult(
        task_id="t1",
        category="file_edit",
        passed=True,
        evaluation=Evaluation(passed=True, success_checks=[], efficiency_notes=[]),
        observation=obs,
        attempt=1,
    )

    summary = summarize("t1", "file_edit", [result])

    assert summary.llm_call_ms_trimmed_mean == 712.5
    assert summary.llm_spikes == 2
    payload = summary.to_dict()
    assert payload["llm_call_ms_trimmed_mean"] == 712.5
    assert payload["llm_spikes"] == 2
