"""S1 组合运行准入测试（admission：开关、重算摘要、拒绝语义）。"""

from __future__ import annotations

import asyncio
from types import SimpleNamespace
from typing import Any

import pytest

from app.agent.modes import AgentMode, ModeConfig, get_mode_config
from app.composition import parse_composition, resolve_composition
from app.composition.admission import (
    WORKBENCH_KEY,
    Admission,
    admit_selection,
    admit_task_mode_cfg,
    apply_to_mode_cfg,
)
from app.config import settings


def _task(selection: Any = None, *, mode: str = "normal") -> Any:
    wb = {} if selection is None else {WORKBENCH_KEY: selection}
    return SimpleNamespace(id="t1", llm_config={"mode": mode}, workbench_context=wb)


def _assert_cfg_equal(actual: ModeConfig | None, expected: ModeConfig) -> None:
    assert actual is not None
    assert actual.persona == expected.persona
    assert actual.include_context == expected.include_context
    assert actual.include_tools == expected.include_tools
    assert actual.extra_tools == expected.extra_tools
    assert actual.enable_compaction == expected.enable_compaction
    assert actual.compaction == expected.compaction


class TestSwitch:
    def test_disabled_keeps_mode_config_even_with_selection(self, monkeypatch: pytest.MonkeyPatch):
        monkeypatch.setattr(settings, "composition_switch_enabled", False)
        normal = get_mode_config("normal")
        res = admit_task_mode_cfg(_task({"id": "ghost"}), normal)
        assert res.ok
        assert res.composition is None
        assert res.mode_cfg == normal

    def test_enabled_without_selection_keeps_mode_config(self, monkeypatch: pytest.MonkeyPatch):
        monkeypatch.setattr(settings, "composition_switch_enabled", True)
        code = get_mode_config("code")
        res = admit_task_mode_cfg(_task(None, mode="code"), code)
        assert res.mode_cfg == code
        assert res.composition is None
        assert res.diagnostics == ()


class TestBuiltinEquivalence:
    @pytest.mark.parametrize(("cid", "mode"), [("standard", "normal"), ("code", "code")])
    def test_builtin_composition_projects_to_same_mode_config(
            self, monkeypatch: pytest.MonkeyPatch, cid: str, mode: str
    ):
        monkeypatch.setattr(settings, "composition_switch_enabled", True)
        res = admit_task_mode_cfg(
            _task({"id": cid, "composition_revision": 1, "kernel": "native"}),
            get_mode_config("normal"),
        )
        assert res.ok
        assert res.composition is not None
        assert res.composition.id == cid
        expected = get_mode_config(mode)
        assert res.mode_cfg is not None
        assert res.mode_cfg.mode == expected.mode
        _assert_cfg_equal(res.mode_cfg, expected)

    def test_session_composition_overrides_mode(self, monkeypatch: pytest.MonkeyPatch):
        monkeypatch.setattr(settings, "composition_switch_enabled", True)
        res = admit_task_mode_cfg(_task({"id": "standard"}, mode="code"))
        assert res.ok
        assert res.mode_cfg is not None
        assert res.mode_cfg.mode == AgentMode.NORMAL
        assert res.mode_cfg.include_tools == get_mode_config("normal").include_tools


class TestDigestVerification:
    def test_valid_fingerprint_is_accepted(self):
        fp = resolve_composition("code").composition.fingerprint  # type: ignore[union-attr]
        res = admit_selection(
            get_mode_config("normal"),
            {"id": "code", "composition_revision": 1, "kernel": "native", "fingerprint": fp},
        )
        assert res.ok
        assert res.fingerprint == fp

    def test_fingerprint_mismatch_is_rejected(self):
        res = admit_selection(
            get_mode_config("normal"),
            {"id": "code", "composition_revision": 1, "kernel": "native", "fingerprint": "0" * 64},
        )
        assert res.mode_cfg is None
        assert [d.code for d in res.diagnostics] == ["conflict"]
        assert res.diagnostics[0].ref == "fingerprint"

    def test_revision_mismatch_is_rejected(self):
        res = admit_selection(
            get_mode_config("normal"),
            {"id": "code", "composition_revision": 9, "kernel": "native"},
        )
        assert res.mode_cfg is None
        assert [(d.code, d.ref) for d in res.diagnostics] == [("conflict", "composition_revision")]

    def test_kernel_mismatch_is_rejected(self):
        res = admit_selection(
            get_mode_config("normal"),
            {"id": "code", "composition_revision": 1, "kernel": "deepagents"},
        )
        assert res.mode_cfg is None
        assert [(d.code, d.ref) for d in res.diagnostics] == [("conflict", "kernel")]


class TestRejections:
    def test_unknown_id_is_rejected(self, monkeypatch: pytest.MonkeyPatch):
        monkeypatch.setattr(settings, "composition_switch_enabled", True)
        res = admit_task_mode_cfg(_task({"id": "ghost"}))
        assert isinstance(res, Admission)
        assert res.mode_cfg is None
        assert res.composition is None
        assert [d.code for d in res.diagnostics] == ["unknown_composition"]

    def test_non_mapping_selection_is_rejected(self):
        res = admit_selection(get_mode_config("normal"), "code")
        assert res.mode_cfg is None
        assert [d.code for d in res.diagnostics] == ["unknown_composition"]

    def test_missing_id_is_rejected(self):
        res = admit_selection(get_mode_config("normal"), {"kernel": "native"})
        assert res.mode_cfg is None
        assert [d.code for d in res.diagnostics] == ["unknown_composition"]

    def test_unavailable_kernel_is_rejected(self):
        spec = parse_composition({"id": "da", "kernel": "deepagents", "tool_groups": ["web"]})
        res = admit_selection(get_mode_config("normal"), {"id": "da"}, deployment=(spec,))
        assert res.mode_cfg is None
        assert [d.code for d in res.diagnostics] == ["capability_unsupported"]

    def test_rejected_task_has_no_mode_cfg(self, monkeypatch: pytest.MonkeyPatch):
        monkeypatch.setattr(settings, "composition_switch_enabled", True)
        res = admit_task_mode_cfg(_task({"id": "ghost"}))
        assert res.mode_cfg is None
        assert res.composition is None
        assert not res.ok


class TestProjection:
    def test_extra_tools_are_cleared(self):
        res = resolve_composition("standard")
        assert res.composition is not None
        base = ModeConfig(mode=AgentMode.NORMAL, extra_tools=frozenset({"x"}))
        projected = apply_to_mode_cfg(base, res.composition)
        assert projected.extra_tools == frozenset()
        assert projected.include_tools == res.composition.tools


class TestUnifiedChatAdmission:
    def test_rejected_composition_fails_closed(self, monkeypatch: pytest.MonkeyPatch):
        monkeypatch.setattr(settings, "composition_switch_enabled", True)
        from app.api.unified_executor import UnifiedChatHandler

        handler = object.__new__(UnifiedChatHandler)
        result = asyncio.run(
            handler._execute_via_agent(
                "hello",
                1,
                "trace",
                agent_config={},
                llm_config={"mode": "normal"},
                workbench_context={WORKBENCH_KEY: {"id": "ghost"}},
            )
        )
        assert result["status"] == "error"
        assert result["output"]["error"] == "composition_rejected"
        assert result["output"]["diagnostics"][0]["code"] == "unknown_composition"

    def test_disabled_switch_falls_through(self, monkeypatch: pytest.MonkeyPatch):
        monkeypatch.setattr(settings, "composition_switch_enabled", False)
        import app.main as main_mod

        async def _no_gateway() -> Any:
            raise RuntimeError("no gateway")

        monkeypatch.setattr(main_mod, "get_gateway", _no_gateway)
        from app.api.unified_executor import UnifiedChatHandler

        handler = object.__new__(UnifiedChatHandler)
        result = asyncio.run(
            handler._execute_via_agent(
                "hello",
                1,
                "trace",
                agent_config={},
                llm_config={"mode": "normal"},
                workbench_context={WORKBENCH_KEY: {"id": "ghost"}},
            )
        )
        assert result["status"] == "error"
        # 开关关闭时不走组合拒绝，而是按旧路径继续（此处因未初始化 gateway 而止）。
        assert result["output"]["error"] == "LLM gateway not initialized"
