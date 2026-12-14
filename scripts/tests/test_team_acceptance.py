#!/usr/bin/env python3
"""team_acceptance 的离线自测：R2 门禁、编排退出码、R6 结果摄入与摘要渲染。

不联网、不跑磁盘基准：R2 用合成报告逐条验证判据，编排用注入的假阶段函数，
R6 用临时 JSON 文件。重点：

* **退出码语义**：0=无 FAIL 且有 PASS，1=有 FAIL，77=全部 SKIP（环境不具备，
  不是通过）。三者混淆会让 CI 把"没主机"当成"验收通过"。
* **SKIP 不伪造 PASS**：缺 base-url / 缺挂载点 / 缺 R6 证据都必须落 SKIP 且进
  pending_real_host。
* **R2 门禁两侧**：读/写 P95 超阈值、git 不可用、I/O 错误都要 FAIL；`--skip-git`
  只能是 SKIP。
* **JSON 可机读**：schema/kind/gates/summary/exit_code 齐全，stdout `--json`
  可被 json.loads 直接消费。

跑法：

    python -m unittest discover -s scripts/tests -p 'test_*.py' -v
    python scripts/tests/test_team_acceptance.py
"""

from __future__ import annotations

import io
import json
import os
import sys
import tempfile
import unittest
from contextlib import redirect_stdout
from pathlib import Path

SCRIPTS_DIR = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(SCRIPTS_DIR))

import r2_mount_bench as r2  # noqa: E402
import team_acceptance as ta  # noqa: E402

ENV_KEYS = (
    "CHIRON_TEAM_BASE_URL",
    "CHIRON_TEAM_EMAIL",
    "CHIRON_R2_ROOT",
    "CHIRON_OWNER_PASSWORD",
)


def synthetic_r2(
    *,
    read_p95: float = 10.0,
    write_p95: float = 20.0,
    git: bool = True,
    skip_git: bool = False,
    samples: bool = True,
    errors: list[str] | None = None,
) -> dict:
    count = 10 if samples else 0
    return {
        "root": "R:/project",
        "read": {"p50_ms": read_p95 / 2, "p95_ms": read_p95, "samples": count},
        "write": {"p50_ms": write_p95 / 2, "p95_ms": write_p95, "samples": count},
        "list": {"p50_ms": 1.0, "p95_ms": 2.0, "samples": 10},
        "rename": {"p50_ms": 1.0, "p95_ms": 2.0, "samples": 10},
        "delete": {"p50_ms": 1.0, "p95_ms": 2.0, "samples": 10},
        "git": {
            "available": None if skip_git else git,
            "ms": 5.0,
            "error": "" if git else "not a repo",
            "skipped": skip_git,
        },
        "errors": errors or [],
    }


class TestR2Gate(unittest.TestCase):
    def test_within_thresholds_passes(self):
        verdict = r2.evaluate(synthetic_r2(), read_p95_ms=50, write_p95_ms=150)
        self.assertTrue(verdict["passed"], verdict)

    def test_read_p95_over_threshold_fails(self):
        verdict = r2.evaluate(synthetic_r2(read_p95=80), read_p95_ms=50, write_p95_ms=150)
        self.assertFalse(verdict["passed"])
        self.assertTrue(any("读 P95" in reason for reason in verdict["reasons"]), verdict)

    def test_write_p95_over_threshold_fails(self):
        verdict = r2.evaluate(synthetic_r2(write_p95=200), read_p95_ms=50, write_p95_ms=150)
        self.assertFalse(verdict["passed"])
        self.assertTrue(any("写 P95" in reason for reason in verdict["reasons"]), verdict)

    def test_git_unavailable_fails(self):
        verdict = r2.evaluate(synthetic_r2(git=False), read_p95_ms=50, write_p95_ms=150)
        self.assertFalse(verdict["passed"])
        self.assertTrue(any("git" in reason for reason in verdict["reasons"]), verdict)

    def test_skip_git_is_not_gated_but_not_passed_either(self):
        report = synthetic_r2(skip_git=True)
        verdict = r2.evaluate(report, read_p95_ms=50, write_p95_ms=150)
        self.assertTrue(verdict["passed"], "skip-git 时 I/O 仍可判定")
        # 但验收脚本必须把 r2.git 记为 SKIP（见 TestStageR2）
        self.assertIsNone(report["git"]["available"])

    def test_io_errors_fail(self):
        verdict = r2.evaluate(synthetic_r2(errors=["PermissionError: denied"]), read_p95_ms=50, write_p95_ms=150)
        self.assertFalse(verdict["passed"])

    def test_no_samples_fails(self):
        verdict = r2.evaluate(synthetic_r2(samples=False), read_p95_ms=50, write_p95_ms=150)
        self.assertFalse(verdict["passed"])


def opts(**over):
    # 清掉可能污染默认值的主机环境变量，保证单测与机器环境无关。
    saved = {key: os.environ.pop(key) for key in ENV_KEYS if key in os.environ}
    try:
        argv: list[str] = []
        for key, value in over.items():
            flag = "--" + key.replace("_", "-")
            if isinstance(value, bool):
                if value:
                    argv.append(flag)
                continue
            argv.extend([flag, str(value)])
        return ta.build_parser().parse_args(argv)
    finally:
        os.environ.update(saved)


class TestStageR2(unittest.TestCase):
    def test_missing_root_is_skip_not_pass(self):
        stage = ta.stage_r2(opts(), log=lambda _m: None)
        self.assertEqual(stage["status"], "SKIP")
        self.assertEqual(stage["gates"][0]["name"], "r2.mount")
        self.assertEqual(stage["gates"][0]["status"], "SKIP")

    def test_nonexistent_root_fails(self):
        stage = ta.stage_r2(opts(r2_root="Z:/definitely-not-mounted"), log=lambda _m: None)
        self.assertEqual(stage["status"], "FAIL")
        self.assertEqual(stage["gates"][0]["status"], "FAIL")

    def test_skip_git_gate_is_skip(self):
        with tempfile.TemporaryDirectory() as tmp:
            stage = ta.stage_r2(
                opts(r2_root=tmp, r2_files=2, r2_rounds=1, r2_skip_git=True),
                log=lambda _m: None,
            )
        git_gate = next(g for g in stage["gates"] if g["name"] == "r2.git")
        self.assertEqual(git_gate["status"], "SKIP")
        # I/O 正常时阶段本身可以 PASS，但 r2.git 仍是 SKIP。
        self.assertEqual(stage["status"], "PASS")


class TestStageR6(unittest.TestCase):
    def _write(self, payload: dict) -> str:
        handle = tempfile.NamedTemporaryFile("w", suffix=".json", delete=False, encoding="utf-8")
        with handle:
            json.dump(payload, handle)
        self.addCleanup(lambda: Path(handle.name).unlink(missing_ok=True))
        return handle.name

    def test_no_report_is_skip_with_checklist(self):
        stage = ta.stage_r6(opts(), log=lambda _m: None)
        self.assertEqual(stage["status"], "SKIP")
        self.assertEqual(stage["gates"][0]["name"], "r6.load_test")
        self.assertTrue(stage["data"]["checklist"])

    def test_complete_report_passes(self):
        path = self._write(
            {
                "metrics_checked": True,
                "runs": [
                    {
                        "pool": 2,
                        "first_token_p95_ms": 900,
                        "engine_rss_mb": [320, 318],
                        "idle_reclaimed": True,
                    },
                    {
                        "pool": 4,
                        "first_token_p95_ms": 850,
                        "engine_rss_mb": [330, 325, 322, 320],
                        "idle_reclaimed": True,
                    },
                ],
            }
        )
        stage = ta.stage_r6(opts(r6_report=path, r6_first_token_p95_ms=1000), log=lambda _m: None)
        self.assertEqual(stage["status"], "PASS", stage["gates"])

    def test_missing_pool_fails_coverage(self):
        path = self._write(
            {
                "metrics_checked": True,
                "runs": [{"pool": 2, "first_token_p95_ms": 900, "engine_rss_mb": [320], "idle_reclaimed": True}],
            }
        )
        stage = ta.stage_r6(opts(r6_report=path), log=lambda _m: None)
        coverage = next(g for g in stage["gates"] if g["name"] == "r6.pool_coverage")
        self.assertEqual(coverage["status"], "FAIL")
        self.assertEqual(stage["status"], "FAIL")

    def test_missing_metrics_evidence_fails(self):
        path = self._write(
            {
                "runs": [
                    {"pool": 2, "first_token_p95_ms": 900, "engine_rss_mb": [320], "idle_reclaimed": True},
                    {"pool": 4, "first_token_p95_ms": 850, "engine_rss_mb": [330], "idle_reclaimed": True},
                ]
            }
        )
        stage = ta.stage_r6(opts(r6_report=path), log=lambda _m: None)
        metrics_endpoint = next(g for g in stage["gates"] if g["name"] == "r6.metrics_endpoint")
        self.assertEqual(metrics_endpoint["status"], "FAIL")

    def test_unreadable_report_fails_schema(self):
        stage = ta.stage_r6(opts(r6_report="Z:/missing-r6.json"), log=lambda _m: None)
        self.assertEqual(stage["status"], "FAIL")
        self.assertEqual(stage["gates"][0]["name"], "r6.report_schema")


def fake_stage(name: str, status: str, gates: list[dict]) -> tuple:
    def runner(_opts, _log):
        return ta.make_stage(name, status, "fixture", gates)

    return runner


class TestAcceptanceAggregation(unittest.TestCase):
    def _runners(self, env, r2_gate, web, r6):
        return {
            "env": fake_stage("env", env[0], env[1]),
            "r2": fake_stage("r2", r2_gate[0], r2_gate[1]),
            "web": fake_stage("web", web[0], web[1]),
            "r6": fake_stage("r6", r6[0], r6[1]),
        }

    def test_all_skip_exits_77(self):
        runners = self._runners(
            ("SKIP", [ta.make_check("env.base_url", "SKIP", "no host")]),
            ("SKIP", [ta.make_check("r2.mount", "SKIP", "no root")]),
            ("SKIP", [ta.make_check("web.e2e", "SKIP", "no host")]),
            ("SKIP", [ta.make_check("r6.load_test", "SKIP", "no report")]),
        )
        report = ta.run_acceptance(opts(), stage_runners=runners, log=lambda _m: None)
        self.assertEqual(report["summary"]["exit_code"], ta.EXIT_ENV_MISSING)
        self.assertEqual(report["summary"]["fail"], 0)
        self.assertTrue(report["pending_real_host"])

    def test_skip_plus_pass_exits_0(self):
        runners = self._runners(
            ("SKIP", [ta.make_check("env.base_url", "SKIP", "no host")]),
            ("PASS", [ta.make_check("r2.mount", "PASS", "R:/project")]),
            ("SKIP", [ta.make_check("web.e2e", "SKIP", "no host")]),
            ("SKIP", [ta.make_check("r6.load_test", "SKIP", "no report")]),
        )
        report = ta.run_acceptance(opts(), stage_runners=runners, log=lambda _m: None)
        self.assertEqual(report["summary"]["exit_code"], ta.EXIT_OK)

    def test_any_fail_exits_1_and_names_gate(self):
        runners = self._runners(
            ("PASS", [ta.make_check("env.health", "PASS", "HTTP 200")]),
            ("FAIL", [ta.make_check("r2.read_p95", "FAIL", "P95 80ms")]),
            ("SKIP", [ta.make_check("web.e2e", "SKIP", "no host")]),
            ("SKIP", [ta.make_check("r6.load_test", "SKIP", "no report")]),
        )
        report = ta.run_acceptance(opts(), stage_runners=runners, log=lambda _m: None)
        self.assertEqual(report["summary"]["exit_code"], ta.EXIT_FAIL)
        self.assertIn("r2.read_p95", report["summary"]["failed_gates"])

    def test_stage_crash_becomes_fail_gate(self):
        def boom(_opts, _log):
            raise RuntimeError("boom")

        runners = self._runners(
            ("SKIP", [ta.make_check("env.base_url", "SKIP", "no host")]),
            ("SKIP", [ta.make_check("r2.mount", "SKIP", "no root")]),
            ("SKIP", [ta.make_check("web.e2e", "SKIP", "no host")]),
            ("SKIP", [ta.make_check("r6.load_test", "SKIP", "no report")]),
        )
        runners["web"] = boom
        report = ta.run_acceptance(opts(), stage_runners=runners, log=lambda _m: None)
        self.assertEqual(report["summary"]["exit_code"], ta.EXIT_FAIL)
        self.assertIn("web.stage", report["summary"]["failed_gates"])


class TestWebGatesAndSummary(unittest.TestCase):
    def test_gate_merge_fail_dominates(self):
        gates = ta._merge_web_gates(
            [
                {"name": "受邀人登录", "status": "PASS", "detail": ""},
                {"name": "受邀人设置密码", "status": "FAIL", "detail": "HTTP 400"},
                {"name": "强制下线", "status": "SKIP", "detail": ""},
            ]
        )
        status = {g["name"]: g["status"] for g in gates}
        self.assertEqual(status["web.invite"], "FAIL")
        self.assertEqual(status["web.force_logout"], "SKIP")
        self.assertEqual(len(gates), 2, "同 id 门禁必须合并")

    def test_mask_email_hides_identity(self):
        self.assertEqual(ta.mask_email("owner@company.com"), "o***@company.com")
        self.assertEqual(ta.mask_email("plainuser"), "p***")
        self.assertEqual(ta.mask_email(""), "")

    def test_summary_renders_gates_and_pending(self):
        runners = {
            "env": fake_stage("env", "SKIP", [ta.make_check("env.base_url", "SKIP", "no host")]),
            "r2": fake_stage("r2", "PASS", [ta.make_check("r2.read_p95", "PASS", "10ms", value=10.0, threshold=50.0)]),
            "web": fake_stage("web", "SKIP", [ta.make_check("web.e2e", "SKIP", "no host")]),
            "r6": fake_stage("r6", "SKIP", [ta.make_check("r6.load_test", "SKIP", "no report")]),
        }
        report = ta.run_acceptance(opts(), stage_runners=runners, log=lambda _m: None)
        text = ta.format_summary(report)
        self.assertIn("退出码 0", text)
        self.assertIn("r2.read_p95", text)
        self.assertIn("待执行", text)
        self.assertIn("10.0 / 门限 50.0", text)


class TestMainJsonOutput(unittest.TestCase):
    def test_json_mode_without_host_is_machine_readable(self):
        saved = {key: os.environ.pop(key) for key in ENV_KEYS if key in os.environ}
        try:
            buffer = io.StringIO()
            with redirect_stdout(buffer):
                code = ta.main(["--json"])
        finally:
            os.environ.update(saved)
        self.assertEqual(code, ta.EXIT_ENV_MISSING)
        payload = json.loads(buffer.getvalue())
        self.assertEqual(payload["schema"], 1)
        self.assertEqual(payload["kind"], "team-acceptance")
        self.assertTrue(payload["generated_at"].endswith("Z"))
        self.assertEqual(payload["summary"]["exit_code"], ta.EXIT_ENV_MISSING)
        self.assertEqual([stage["name"] for stage in payload["stages"]], list(ta.STAGE_ORDER))
        for stage in payload["stages"]:
            self.assertEqual(stage["status"], "SKIP")
            self.assertTrue(stage["gates"], "每个阶段至少要有一条门禁")


if __name__ == "__main__":
    unittest.main()
