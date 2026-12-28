"""S2.1：内核注册表与部署可用性探测（fail-closed，不静默降级）。"""

from __future__ import annotations

from types import SimpleNamespace

import pytest

from app.agent.modes import get_mode_config
from app.composition import kernels
from app.composition.admission import admit_selection
from app.composition.schema import parse_composition
from app.composition.store import build_catalog


@pytest.fixture(autouse=True)
def _clear_probe_cache():
    kernels.reset_kernel_probe_cache()
    yield
    kernels.reset_kernel_probe_cache()


class TestKernelProbe:
    def test_native_always_available(self):
        probe = kernels.probe_kernel("native")
        assert probe.available is True
        assert probe.reason == ""

    def test_unknown_kernel_unavailable(self):
        probe = kernels.probe_kernel("ghost")
        assert probe.available is False
        assert "unknown" in probe.reason

    def test_deepagents_missing_package(self, monkeypatch: pytest.MonkeyPatch):
        def _missing(name: str) -> str:
            raise kernels.importlib.metadata.PackageNotFoundError(name)

        monkeypatch.setattr(kernels, "_package_version", _missing)
        probe = kernels.probe_kernel("deepagents")
        assert probe.available is False
        assert "not installed" in probe.reason

    def test_deepagents_wrong_version(self, monkeypatch: pytest.MonkeyPatch):
        monkeypatch.setattr(kernels, "_package_version", lambda name: "0.7.52")
        probe = kernels.probe_kernel("deepagents")
        assert probe.available is False
        assert kernels.DEEPAGENTS_PINNED_VERSION in probe.reason

    def test_deepagents_missing_capability(self, monkeypatch: pytest.MonkeyPatch):
        monkeypatch.setattr(
            kernels, "_package_version", lambda name: kernels.DEEPAGENTS_PINNED_VERSION
        )

        def _import(name: str) -> SimpleNamespace:
            if name == "deepagents":
                return SimpleNamespace(create_deep_agent=object())
            return SimpleNamespace()

        monkeypatch.setattr(kernels, "_import_module", _import)
        probe = kernels.probe_kernel("deepagents")
        assert probe.available is False
        assert "BackendProtocol" in probe.reason

    def test_deepagents_probe_ok(self, monkeypatch: pytest.MonkeyPatch):
        monkeypatch.setattr(
            kernels, "_package_version", lambda name: kernels.DEEPAGENTS_PINNED_VERSION
        )
        modules = {
            "deepagents": SimpleNamespace(create_deep_agent=object()),
            "deepagents.backends.protocol": SimpleNamespace(BackendProtocol=object()),
            "deepagents.middleware.filesystem": SimpleNamespace(FilesystemMiddleware=object()),
            "deepagents.middleware.subagents": SimpleNamespace(SubAgentMiddleware=object()),
        }
        monkeypatch.setattr(kernels, "_import_module", lambda name: modules[name])
        probe = kernels.probe_kernel("deepagents")
        assert probe.available is True


class TestAvailableKernels:
    def test_executable_kernels_include_native_and_deepagents(self):
        assert kernels.EXECUTABLE_KERNELS == frozenset({"native", "deepagents"})

    def test_available_kernels_requires_probe_ok(self, monkeypatch: pytest.MonkeyPatch):
        monkeypatch.setattr(
            kernels,
            "probe_kernel",
            lambda kernel_id: kernels.KernelProbe(kernel_id, available=kernel_id == "native"),
        )
        assert kernels.available_kernels() == frozenset({"native"})
        monkeypatch.setattr(
            kernels,
            "probe_kernel",
            lambda kernel_id: kernels.KernelProbe(kernel_id, available=True),
        )
        assert kernels.available_kernels() == frozenset({"native", "deepagents"})


class TestKernelRegistryWiring:
    def test_admission_uses_kernel_registry(self, monkeypatch: pytest.MonkeyPatch):
        spec = parse_composition({"id": "da", "kernel": "deepagents", "tool_groups": ["web"]})
        monkeypatch.setattr(
            kernels, "available_kernels", lambda: frozenset({"native", "deepagents"})
        )
        res = admit_selection(get_mode_config("normal"), {"id": "da"}, deployment=(spec,))
        assert res.mode_cfg is not None
        assert res.composition is not None
        assert res.composition.kernel == "deepagents"

    def test_admission_rejects_kernel_outside_registry(self):
        spec = parse_composition({"id": "da", "kernel": "deepagents", "tool_groups": ["web"]})
        res = admit_selection(
            get_mode_config("normal"),
            {"id": "da"},
            deployment=(spec,),
            available_kernels=frozenset({"native"}),
        )
        assert res.mode_cfg is None
        assert [d.code for d in res.diagnostics] == ["capability_unsupported"]

    def test_build_catalog_uses_kernel_registry(self, monkeypatch: pytest.MonkeyPatch):
        spec = parse_composition({"id": "da", "kernel": "deepagents", "tool_groups": ["web"]})
        layers = {"user": (spec,)}
        denied = next(
            e
            for e in build_catalog(layers, available_kernels=frozenset({"native"}))
            if e["id"] == "da"
        )
        assert denied["ok"] is False
        assert [d["code"] for d in denied["diagnostics"]] == ["capability_unsupported"]

        monkeypatch.setattr(
            kernels, "available_kernels", lambda: frozenset({"native", "deepagents"})
        )
        allowed = next(e for e in build_catalog(layers) if e["id"] == "da")
        assert allowed["ok"] is True
        assert allowed["kernel"] == "deepagents"
