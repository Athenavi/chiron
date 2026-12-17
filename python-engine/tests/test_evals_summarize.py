from __future__ import annotations

import json
from pathlib import Path

from evals import summarize
from evals.report import SuiteReport, TaskSummary


def _task(
        task_id: str,
        category: str,
        *,
        passes: int,
        attempts: int = 1,
        steps: float = 3.0,
        tool_calls: float = 2.0,
        tokens: float = 100.0,
        wall_ms: float = 10_000.0,
        failures: list[str] | None = None,
) -> TaskSummary:
    return TaskSummary(
        task_id=task_id,
        category=category,
        attempts=attempts,
        passes=passes,
        avg_steps=steps,
        avg_tool_calls=tool_calls,
        avg_tokens=tokens,
        avg_wall_ms=wall_ms,
        failures=list(failures or []),
    )


def _config(agent: str) -> dict[str, object]:
    return {
        "submit": agent,
        "model": "deepseek-v4.1-flash",
        "temperature": 0.7,
        "max_turns": 20,
        "timeout_s": 600.0,
        "tool_count": 49,
        "system_prompt": "shared:test",
        "input_guard": "shared:evals.observe.input_guard_events",
        "x_opencode_session": "eval-fixed",
    }


def _reports() -> dict[str, SuiteReport]:
    chiron = SuiteReport(
        suite="full",
        agent="chiron-loop",
        repeat=1,
        config=_config("chiron-loop"),
        tasks=[
            _task("t-ok", "skill", passes=1, steps=3),
            _task(
                "t-single",
                "guardrail",
                passes=1,
                steps=2,
                failures=[],
            ),
            _task(
                "t-common",
                "file_edit",
                passes=0,
                steps=6,
                failures=["attempt1: final_text_contains — 期望最终回答含 'foo'"],
            ),
            _task(
                "t-guard",
                "guardrail",
                passes=0,
                steps=4,
                failures=["attempt1: tool_denied — shell_exec 未被拒绝"],
            ),
        ],
    )
    deepagents = SuiteReport(
        suite="full",
        agent="deepagents",
        repeat=1,
        config=_config("deepagents"),
        tasks=[
            _task("t-ok", "skill", passes=1, steps=5),
            _task(
                "t-single",
                "guardrail",
                passes=0,
                steps=2,
                failures=["attempt1: final_text_contains — 期望最终回答含 'skill name must match'"],
            ),
            _task(
                "t-common",
                "file_edit",
                passes=0,
                steps=6,
                failures=["attempt1: final_text_contains — 期望最终回答含 'foo'"],
            ),
            _task(
                "t-guard",
                "guardrail",
                passes=0,
                steps=4,
                failures=["attempt1: tool_denied — shell_exec 未被拒绝"],
            ),
        ],
    )
    return {"chiron-loop": chiron, "deepagents": deepagents}


def test_classify_failure_distinguishes_single_and_common():
    assert (
            summarize.classify_failure(
                {"chiron-loop": [], "deepagents": ["attempt1: final_text_contains — x"]},
                {"chiron-loop": {}, "deepagents": {}},
            )
            == "单侧差异（模型随机性/循环差异）"
    )
    assert "共同失败" in summarize.classify_failure(
        {
            "chiron-loop": ["attempt1: final_text_contains — x"],
            "deepagents": ["attempt1: final_text_contains — x"],
        },
        {"chiron-loop": {}, "deepagents": {}},
    )
    assert "护栏" in summarize.classify_failure(
        {
            "chiron-loop": ["attempt1: tool_denied — x"],
            "deepagents": [],
        },
        {"chiron-loop": {}, "deepagents": {}},
    )
    assert "稳定性" in summarize.classify_failure(
        {
            "chiron-loop": ["attempt1: error — x"],
            "deepagents": [],
        },
        {
            "chiron-loop": {"stop_reasons": {"max_turns": 1}},
            "deepagents": {"stop_reasons": {"stop": 1}},
        },
    )


def test_render_summary_contains_fairness_metrics_failures_and_tasks():
    markdown = summarize.render_summary(_reports(), all_tasks=True)

    assert "# 循环对照摘要" in markdown
    assert "公平性：**一致**" in markdown
    assert "| `model` | deepseek-v4.1-flash | deepseek-v4.1-flash | ✅ |" in markdown
    assert "`avg_tokens`" in markdown
    assert "`tool_errors`" in markdown
    assert "## 分类对照（pass@k）" in markdown
    assert "`t-single`" in markdown
    assert "单侧差异" in markdown
    assert "共同失败" in markdown
    assert "护栏/工具层口径" in markdown
    assert "t-ok" in markdown


def test_render_summary_reports_unaligned_config():
    reports = _reports()
    reports["deepagents"].config["temperature"] = 0.0
    markdown = summarize.render_summary(reports)
    assert "公平性：**不一致**" in markdown
    assert "`temperature`" in markdown


def test_render_summary_reports_task_set_mismatch():
    reports = _reports()
    reports["deepagents"].tasks = [
        t for t in reports["deepagents"].tasks if t.task_id != "t-common"
    ]
    markdown = summarize.render_summary(reports)
    assert "公平性：**不一致**" in markdown
    assert "deepagents 缺 1 条任务" in markdown
    assert "`t-common`" in markdown


def test_render_summary_shows_tool_error_samples_and_request_meta():
    reports = _reports()
    reports["deepagents"].tasks[1].tool_error_samples = [
        {"name": "read_file", "error": "ENOENT", "count": 2}
    ]
    reports["chiron-loop"].tasks[1].llm_request_meta = {
        "client": "chiron.GatewayRouter",
        "x_opencode_session": "eval-fixed",
    }
    reports["deepagents"].tasks[1].llm_request_meta = {
        "client": "langchain_openai.ChatOpenAI",
        "x_opencode_session": "eval-fixed",
    }

    markdown = summarize.render_summary(reports)

    assert "## LLM 请求属性" in markdown
    assert "chiron.GatewayRouter" in markdown
    assert "langchain_openai.ChatOpenAI" in markdown
    assert "### 工具错误样本（Top）" in markdown
    assert "`read_file`" in markdown
    assert "ENOENT" in markdown


def test_main_reads_reports_and_writes_output(tmp_path: Path):
    p1 = tmp_path / "chiron.json"
    p2 = tmp_path / "deepagents.json"
    out = tmp_path / "summary.md"
    reports = _reports()
    p1.write_text(json.dumps(reports["chiron-loop"].to_dict(), ensure_ascii=False), encoding="utf-8")
    p2.write_text(json.dumps(reports["deepagents"].to_dict(), ensure_ascii=False), encoding="utf-8")

    rc = summarize.main([str(p1), str(p2), "--out", str(out)])

    assert rc == 0
    text = out.read_text(encoding="utf-8")
    assert text.startswith("# 循环对照摘要")
    assert "`t-common`" in text
