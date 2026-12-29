"""S1 组合存储层与目录/会话切换端点测试。"""

from __future__ import annotations

import asyncio
import json
from typing import Any

import pytest
from fastapi import FastAPI
from fastapi.testclient import TestClient

from app.agent.modes import CODE_TOOL_NAMES, CORE_TOOL_NAMES
from app.api import compositions as comp_api
from app.composition import resolve_composition
from app.composition.schema import CompositionError
from app.composition.store import (
    SCOPE_DEPLOYMENT,
    SCOPE_TENANT,
    SCOPE_USER,
    build_catalog,
    load_composition_layers,
    load_session_composition,
    save_session_composition,
    spec_from_row,
)
from app.config import settings
from app.tools.groups import GROUPS

INTERNAL_TOKEN = "test-internal-token"


def _row(
        cid: str = "reader",
        *,
        scope: str = SCOPE_TENANT,
        tenant_id: int | None = 1,
        user_id: str | None = None,
        name: str = "",
        description: str = "",
        spec: Any = None,
        revision: int = 1,
) -> dict[str, Any]:
    if spec is None:
        spec = {"extends": "standard", "tool_groups": ["web"]}
    if not isinstance(spec, str):
        spec = json.dumps(spec)
    return {
        "id": cid,
        "scope": scope,
        "tenant_id": tenant_id,
        "user_id": user_id,
        "name": name,
        "description": description,
        "spec": spec,
        "revision": revision,
    }


class _FakePool:
    def __init__(
            self,
            *,
            comp_rows: list[dict[str, Any]] | None = None,
            session_row: dict[str, Any] | None = None,
            update_row: dict[str, Any] | None = None,
            legacy_session_row: dict[str, Any] | None = None,
            legacy_update_row: dict[str, Any] | None = None,
    ) -> None:
        self.comp_rows = comp_rows or []
        self.session_row = session_row
        self.update_row = update_row
        self.legacy_session_row = legacy_session_row
        self.legacy_update_row = legacy_update_row
        self.fetch_calls: list[tuple[str, tuple[Any, ...]]] = []
        self.fetchrow_calls: list[tuple[str, tuple[Any, ...]]] = []

    async def fetch(self, sql: str, *args: Any) -> list[dict[str, Any]]:
        self.fetch_calls.append((sql, args))
        return self.comp_rows

    async def fetchrow(self, sql: str, *args: Any) -> dict[str, Any] | None:
        self.fetchrow_calls.append((sql, args))
        if sql.startswith("UPDATE "):
            if "UPDATE unified_sessions" in sql:
                return self.update_row
            return self.legacy_update_row
        if "FROM unified_sessions" in sql:
            return self.session_row
        return self.legacy_session_row


class TestSpecFromRow:
    def test_columns_override_id_and_revision(self):
        row = _row(
            "child",
            revision=7,
            spec={"id": "evil", "revision": 999, "extends": "standard", "tool_groups": ["web"]},
        )
        spec = spec_from_row(row)
        assert spec.id == "child"
        assert spec.revision == 7
        assert spec.extends == "standard"

    def test_non_object_spec_rejected(self):
        with pytest.raises(CompositionError):
            spec_from_row(_row(spec="[]"))

    def test_unknown_field_in_spec_rejected(self):
        with pytest.raises(CompositionError):
            spec_from_row(_row(spec={"extends": "standard", "bogus": 1}))

    def test_non_positive_revision_rejected(self):
        with pytest.raises(CompositionError):
            spec_from_row(_row(revision=0))

    def test_name_and_description_columns_are_authoritative(self):
        row = _row(
            name="阅读助手",
            description="窄工具面",
            spec={"extends": "standard", "tool_groups": ["web"], "name": "旧名"},
        )
        spec = spec_from_row(row)
        assert spec.name == "阅读助手"
        assert spec.description == "窄工具面"


class TestLoadLayers:
    def test_buckets_by_scope_and_skips_bad_rows(self):
        pool = _FakePool(
            comp_rows=[
                _row("deploy_x", scope=SCOPE_DEPLOYMENT, tenant_id=None),
                _row("tenant_x", scope=SCOPE_TENANT),
                _row("user_x", scope=SCOPE_USER, user_id="u1"),
                _row("broken", scope=SCOPE_TENANT, spec={"extends": "standard", "tool_groups": "web"}),
            ]
        )
        layers = asyncio.run(load_composition_layers(pool, tenant_id=3, user_id="u1"))
        assert [s.id for s in layers[SCOPE_DEPLOYMENT]] == ["deploy_x"]
        assert [s.id for s in layers[SCOPE_TENANT]] == ["tenant_x"]
        assert [s.id for s in layers[SCOPE_USER]] == ["user_x"]
        assert pool.fetch_calls[0][1] == (3, "u1")


class TestBuildCatalog:
    def test_builtins_match_modes(self):
        catalog = build_catalog({})
        assert [e["id"] for e in catalog] == ["standard", "code"]
        for cid, names in (("standard", CORE_TOOL_NAMES), ("code", CODE_TOOL_NAMES)):
            entry = next(e for e in catalog if e["id"] == cid)
            assert entry["ok"] is True
            assert entry["source"] == "builtin"
            assert entry["kernel"] == "native"
            assert entry["tool_count"] == len(names)
            assert entry["diagnostics"] == []

    def test_tenant_derived_is_cataloged(self):
        layers = {SCOPE_TENANT: (spec_from_row(_row("reader")),)}
        by_id = {e["id"]: e for e in build_catalog(layers)}
        reader = by_id["reader"]
        assert reader["ok"] is True
        assert reader["source"] == "tenant"
        assert reader["tool_count"] == len(GROUPS["web"].tools)
        assert by_id["standard"]["ok"] is True

    def test_deepagents_kernel_unsupported_in_s1(self):
        layers = {
            SCOPE_DEPLOYMENT: (
                spec_from_row(
                    _row(
                        "da",
                        scope=SCOPE_DEPLOYMENT,
                        tenant_id=None,
                        spec={"kernel": "deepagents", "tool_groups": ["web"]},
                    )
                ),
            )
        }
        entry = next(
            e
            for e in build_catalog(layers, available_kernels=frozenset({"native"}))
            if e["id"] == "da"
        )
        assert entry["ok"] is False
        assert [d["code"] for d in entry["diagnostics"]] == ["capability_unsupported"]

    def test_broken_derived_surfaces_diagnostics(self):
        layers = {
            SCOPE_TENANT: (
                spec_from_row(
                    _row("bad", spec={"extends": "standard", "tool_groups": ["nope"]})
                ),
            )
        }
        entry = next(e for e in build_catalog(layers) if e["id"] == "bad")
        assert entry["ok"] is False
        assert [d["code"] for d in entry["diagnostics"]] == ["unknown_group"]


class TestSessionStorage:
    def test_load_missing_session_returns_none(self):
        pool = _FakePool(session_row=None)
        result = asyncio.run(
            load_session_composition(pool, session_id="s1", tenant_id=1, user_id="u1")
        )
        assert result is None
        sql, args = pool.fetchrow_calls[0]
        assert "tenant_id = $2 AND user_id = $3" in sql
        assert args == ("s1", 1, "u1")

    def test_load_maps_columns(self):
        pool = _FakePool(
            session_row={
                "composition_id": "code",
                "composition_revision": 2,
                "kernel": "native",
                "mode": "code",
            }
        )
        result = asyncio.run(
            load_session_composition(pool, session_id="s1", tenant_id=1, user_id="u1")
        )
        assert result is not None
        assert result.composition_id == "code"
        assert result.composition_revision == 2
        assert result.kernel == "native"

    def test_save_writes_resolved_values(self):
        res = resolve_composition("code")
        assert res.composition is not None
        pool = _FakePool(update_row={"id": "s1"})
        ok = asyncio.run(
            save_session_composition(
                pool,
                session_id="s1",
                tenant_id=1,
                user_id="u1",
                composition=res.composition,
            )
        )
        assert ok is True
        sql, args = pool.fetchrow_calls[0]
        assert "SET composition_id = $4, composition_revision = $5" in sql
        assert args == ("s1", 1, "u1", "code", 1, "native")

    def test_load_falls_back_to_sessions_table(self):
        pool = _FakePool(
            session_row=None,
            legacy_session_row={
                "composition_id": "code",
                "composition_revision": 1,
                "kernel": "native",
                "mode": None,
            },
        )
        result = asyncio.run(
            load_session_composition(pool, session_id="s1", tenant_id=1, user_id="u1")
        )
        assert result is not None
        assert result.composition_id == "code"
        assert result.composition_revision == 1
        assert result.kernel == "native"
        assert result.mode is None
        assert len(pool.fetchrow_calls) == 2
        assert "FROM sessions" in pool.fetchrow_calls[1][0]

    def test_save_falls_back_to_sessions_table(self):
        res = resolve_composition("code")
        assert res.composition is not None
        pool = _FakePool(update_row=None, legacy_update_row={"id": "s1"})
        ok = asyncio.run(
            save_session_composition(
                pool,
                session_id="s1",
                tenant_id=1,
                user_id="u1",
                composition=res.composition,
            )
        )
        assert ok is True
        assert len(pool.fetchrow_calls) == 2
        assert "UPDATE sessions" in pool.fetchrow_calls[1][0]
        assert pool.fetchrow_calls[1][1] == ("s1", 1, "u1", "code", 1, "native")

    def test_save_missing_row_returns_false(self):
        res = resolve_composition("standard")
        assert res.composition is not None
        pool = _FakePool(update_row=None)
        ok = asyncio.run(
            save_session_composition(
                pool,
                session_id="ghost",
                tenant_id=1,
                user_id="u1",
                composition=res.composition,
            )
        )
        assert ok is False
        assert len(pool.fetchrow_calls) == 2
        assert "UPDATE unified_sessions" in pool.fetchrow_calls[0][0]
        assert "UPDATE sessions" in pool.fetchrow_calls[1][0]


_EMPTY_SESSION = {
    "composition_id": None,
    "composition_revision": None,
    "kernel": None,
    "mode": "normal",
}


def _headers() -> dict[str, str]:
    return {"X-Internal-Token": INTERNAL_TOKEN}


def _owner_params() -> dict[str, Any]:
    return {"tenant_id": 1, "user_id": "u1"}


@pytest.fixture
def client(monkeypatch: pytest.MonkeyPatch) -> TestClient:
    monkeypatch.setattr(settings, "composition_switch_enabled", True)
    monkeypatch.setattr(settings, "internal_token", INTERNAL_TOKEN)
    monkeypatch.setattr(settings, "llm_gateway_key", "")
    app = FastAPI()
    app.include_router(comp_api.router)
    return TestClient(app)


class TestCompositionApi:
    def test_disabled_by_default(self, monkeypatch: pytest.MonkeyPatch):
        monkeypatch.setattr(settings, "composition_switch_enabled", False)
        monkeypatch.setattr(settings, "internal_token", INTERNAL_TOKEN)
        monkeypatch.setattr(settings, "llm_gateway_key", "")
        app = FastAPI()
        app.include_router(comp_api.router)
        r = TestClient(app).get("/v1/compositions", params=_owner_params(), headers=_headers())
        assert r.status_code == 404

    def test_requires_gateway_credentials(self, client: TestClient, monkeypatch: pytest.MonkeyPatch):
        monkeypatch.setattr(comp_api, "get_pool", lambda: _FakePool())
        r = client.get("/v1/compositions", params=_owner_params())
        assert r.status_code == 401

    def test_catalog_lists_builtins(self, client: TestClient, monkeypatch: pytest.MonkeyPatch):
        monkeypatch.setattr(comp_api, "get_pool", lambda: _FakePool())
        monkeypatch.setattr(
            comp_api.kernels, "available_kernels", lambda: frozenset({"native"})
        )
        r = client.get("/v1/compositions", params=_owner_params(), headers=_headers())
        assert r.status_code == 200
        body = r.json()
        assert [c["id"] for c in body["compositions"]] == ["standard", "code"]
        assert body["available_kernels"] == ["native"]
        assert all(c["ok"] for c in body["compositions"])

    def test_catalog_reflects_kernel_registry(
            self, client: TestClient, monkeypatch: pytest.MonkeyPatch
    ):
        pool = _FakePool(
            comp_rows=[_row("da", spec={"kernel": "deepagents", "tool_groups": ["web"]})]
        )
        monkeypatch.setattr(comp_api, "get_pool", lambda: pool)
        monkeypatch.setattr(
            comp_api.kernels,
            "available_kernels",
            lambda: frozenset({"native", "deepagents"}),
        )
        r = client.get("/v1/compositions", params=_owner_params(), headers=_headers())
        assert r.status_code == 200
        body = r.json()
        assert body["available_kernels"] == ["deepagents", "native"]
        da = next(c for c in body["compositions"] if c["id"] == "da")
        assert da["ok"] is True
        assert da["kernel"] == "deepagents"

    def test_put_requires_owner(self, client: TestClient, monkeypatch: pytest.MonkeyPatch):
        monkeypatch.setattr(comp_api, "get_pool", lambda: _FakePool())
        r = client.put(
            "/v1/sessions/s1/composition", headers=_headers(), json={"composition_id": "code"}
        )
        assert r.status_code == 400

    def test_put_selects_composition_and_ignores_client_snapshot_fields(
            self, client: TestClient, monkeypatch: pytest.MonkeyPatch
    ):
        pool = _FakePool(session_row=dict(_EMPTY_SESSION), update_row={"id": "s1"})
        monkeypatch.setattr(comp_api, "get_pool", lambda: pool)
        r = client.put(
            "/v1/sessions/s1/composition",
            params=_owner_params(),
            headers=_headers(),
            json={
                "composition_id": "code",
                "composition_revision": 999,
                "kernel": "deepagents",
                "fingerprint": "forged",
            },
        )
        assert r.status_code == 200
        body = r.json()
        assert body["composition_id"] == "code"
        assert body["composition_revision"] == 1
        assert body["kernel"] == "native"
        update_args = [args for sql, args in pool.fetchrow_calls if "UPDATE unified_sessions" in sql]
        assert update_args == [("s1", 1, "u1", "code", 1, "native")]

    def test_put_unknown_composition_is_rejected(
            self, client: TestClient, monkeypatch: pytest.MonkeyPatch
    ):
        pool = _FakePool(session_row=dict(_EMPTY_SESSION), update_row={"id": "s1"})
        monkeypatch.setattr(comp_api, "get_pool", lambda: pool)
        r = client.put(
            "/v1/sessions/s1/composition",
            params=_owner_params(),
            headers=_headers(),
            json={"composition_id": "ghost"},
        )
        assert r.status_code == 422
        assert [d["code"] for d in r.json()["detail"]["diagnostics"]] == ["unknown_composition"]
        assert not any("UPDATE" in sql for sql, _ in pool.fetchrow_calls)

    def test_put_deepagents_composition_rejected_in_s1(
            self, client: TestClient, monkeypatch: pytest.MonkeyPatch
    ):
        pool = _FakePool(
            comp_rows=[_row("da", spec={"kernel": "deepagents", "tool_groups": ["web"]})],
            session_row=dict(_EMPTY_SESSION),
            update_row={"id": "s1"},
        )
        monkeypatch.setattr(comp_api, "get_pool", lambda: pool)
        monkeypatch.setattr(
            comp_api.kernels, "available_kernels", lambda: frozenset({"native"})
        )
        r = client.put(
            "/v1/sessions/s1/composition",
            params=_owner_params(),
            headers=_headers(),
            json={"composition_id": "da"},
        )
        assert r.status_code == 422
        assert r.json()["detail"]["diagnostics"][0]["code"] == "capability_unsupported"

    def test_put_deepagents_composition_when_registry_available(
            self, client: TestClient, monkeypatch: pytest.MonkeyPatch
    ):
        pool = _FakePool(
            comp_rows=[_row("da", spec={"kernel": "deepagents", "tool_groups": ["web"]})],
            session_row=dict(_EMPTY_SESSION),
            update_row={"id": "s1"},
        )
        monkeypatch.setattr(comp_api, "get_pool", lambda: pool)
        monkeypatch.setattr(
            comp_api.kernels,
            "available_kernels",
            lambda: frozenset({"native", "deepagents"}),
        )
        r = client.put(
            "/v1/sessions/s1/composition",
            params=_owner_params(),
            headers=_headers(),
            json={"composition_id": "da"},
        )
        assert r.status_code == 200
        assert r.json()["kernel"] == "deepagents"

    def test_put_foreign_session_returns_404(
            self, client: TestClient, monkeypatch: pytest.MonkeyPatch
    ):
        pool = _FakePool(session_row=None)
        monkeypatch.setattr(comp_api, "get_pool", lambda: pool)
        r = client.put(
            "/v1/sessions/foreign/composition",
            params=_owner_params(),
            headers=_headers(),
            json={"composition_id": "code"},
        )
        assert r.status_code == 404
        assert not any("UPDATE" in sql for sql, _ in pool.fetchrow_calls)
