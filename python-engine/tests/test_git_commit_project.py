"""项目绑定会话里的 git_commit：确认 → 同步影子 → 已保存凭据提交推送。

这里只测 Python 侧编排（凭据元数据预检、apply 顺序、部分成功语义）；
真实 git/凭据推送由 Go 内部端点与网关测试覆盖。关键不变量：
  * 没有已保存凭据绝不回退到环境变量/ssh-agent/credential helper/匿名推送；
  * 凭据不可用时影子尚未同步，真实项目零副作用；
  * apply 失败不进入网关 commit-push；push 失败保留提交并如实返回部分成功。
"""

from __future__ import annotations

import json
from pathlib import Path
from typing import Any

import pytest

from app.shadow import manager as shadow_manager
from app.tools import git_tools

CRED = {
    "id": "cred-1",
    "label": "GitHub",
    "kind": "https_token",
    "host": "github.com",
    "username": "alice",
    "token": "ghp_must_never_leak",
    "secret": "ghp_must_never_leak",
}


@pytest.fixture(autouse=True)
def _isolate_project_tool_context():
    yield
    from app.tools.context import set_tool_context

    set_tool_context(
        session_id="",
        user_id="",
        tenant_id="",
        gateway=None,
        project="",
        project_locator={},
        project_root="",
        shadow_root="",
        workspace_mode="",
        isolation={},
        tool_call_id="",
    )


def _project_context(tmp_path: Path, *, mode: str = "shadow") -> Path:
    from app.tools.context import set_tool_context

    real = tmp_path / "real"
    real.mkdir(exist_ok=True)
    shadow = tmp_path / "shadow" / "proj-1" / "worktree"
    set_tool_context(
        session_id="sess-1",
        user_id="user-1",
        tenant_id="7",
        project="proj-1",
        project_locator={"id": "proj-1", "provider": "server", "root": str(real)},
        project_root=str(real),
        shadow_root=str(shadow) if mode == "shadow" else "",
        workspace_mode=mode,
        isolation={},
        tool_call_id="call-1",
        gateway=None,
    )
    return real


def _fake_gateway(
        events: list[str],
        seen: dict[str, Any] | None = None,
        *,
        creds: list[dict[str, Any]] | None = None,
        post_result: dict[str, Any] | None = None,
):
    async def _fake(
            method: str,
            path: str,
            *,
            params: dict[str, Any] | None = None,
            payload: dict[str, Any] | None = None,
            timeout: float = 30.0,
    ):
        events.append(f"{method} {path.rsplit('/', 1)[-1]}")
        if seen is not None:
            seen[method] = {"params": params, "payload": payload}
        if method == "GET":
            return {
                "credentials": [CRED] if creds is None else creds,
                "remote": {"name": "origin", "host": "github.com", "scheme": "https"},
            }, None
        if method == "POST":
            if post_result is not None:
                return post_result, None
            return {
                "ok": True,
                "committed": True,
                "pushed": True,
                "commit_sha": "a" * 40,
                "short_sha": "aaaaaaa",
                "branch": "main",
                "remote": payload["remote"],
                "credential_id": payload["credential_id"],
                "files": payload["paths"],
            }, None
        return None, {"error": "unexpected"}

    return _fake


async def test_project_commit_requires_saved_credential_before_any_sync(
        tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    _project_context(tmp_path)
    events: list[str] = []
    seen: dict[str, Any] = {}
    monkeypatch.setattr(git_tools, "_gateway_git_json", _fake_gateway(events, seen))

    async def fail_apply(*args: Any, **kwargs: Any) -> dict[str, Any]:
        raise AssertionError("shadow must not be applied without a saved credential")

    monkeypatch.setattr(shadow_manager, "apply_shadow", fail_apply)

    result = await git_tools.git_commit("feat: sync")
    assert result["error"] == "git_credential_required"
    assert [c["id"] for c in result["available_credentials"]] == ["cred-1"]
    assert result["available_credentials"][0]["label"] == "GitHub"
    # 只暴露元数据，绝不返回 secret/token
    dumped = json.dumps(result, ensure_ascii=False)
    assert "ghp_must_never_leak" not in dumped
    assert "POST commit-push" not in events
    assert seen["GET"]["params"]["remote"] == "origin"


async def test_project_commit_rejects_unknown_or_unbound_credential(
        tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    _project_context(tmp_path)
    events: list[str] = []
    monkeypatch.setattr(git_tools, "_gateway_git_json", _fake_gateway(events))

    async def fail_apply(*args: Any, **kwargs: Any) -> dict[str, Any]:
        raise AssertionError("shadow must not be applied with an invalid credential")

    monkeypatch.setattr(shadow_manager, "apply_shadow", fail_apply)

    result = await git_tools.git_commit("feat: sync", credential_id="other-cred")
    assert result["error"] == "git_credential_unavailable"
    assert [c["id"] for c in result["available_credentials"]] == ["cred-1"]
    assert "POST commit-push" not in events


async def test_project_commit_syncs_shadow_then_commits_push_with_credential(
        tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    real = _project_context(tmp_path)
    events: list[str] = []
    seen: dict[str, Any] = {}
    apply_kwargs: dict[str, Any] = {}
    monkeypatch.setattr(git_tools, "_gateway_git_json", _fake_gateway(events, seen))

    async def fake_status() -> dict[str, Any]:
        return {"files": [{"status": " M", "path": "src/app.py"}]}

    async def fake_apply(*args: Any, **kwargs: Any) -> dict[str, Any]:
        events.append("apply")
        apply_kwargs["args"] = args
        apply_kwargs.update(kwargs)
        return {
            "ok": True,
            "applied": ["src/app.py"],
            "skipped_sensitive": ["config/.env"],
        }

    monkeypatch.setattr(git_tools, "git_status", fake_status)
    monkeypatch.setattr(shadow_manager, "apply_shadow", fake_apply)

    result = await git_tools.git_commit("feat: sync", credential_id="cred-1")

    assert result["ok"] is True
    assert result["committed"] is True and result["pushed"] is True
    assert result["synced"] is True
    assert result["shadow_sync"]["skipped_sensitive"] == ["config/.env"]
    assert events == ["GET credentials", "apply", "POST commit-push"]
    assert apply_kwargs["args"][0] == real
    assert apply_kwargs["allow_active_session"] == "sess-1"
    assert apply_kwargs["allow_delete"] is False
    assert apply_kwargs["only_paths"] is None
    payload = seen["POST"]["payload"]
    assert payload == {
        "user_id": "user-1",
        "tenant_id": "7",
        "session_id": "sess-1",
        "approval_id": "call-1",
        "message": "feat: sync",
        "credential_id": "cred-1",
        "remote": "origin",
        "paths": ["src/app.py"],
    }
    assert "ghp_must_never_leak" not in json.dumps(payload, ensure_ascii=False)


async def test_project_commit_enables_shadow_deletions_when_status_has_deleted(
        tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    _project_context(tmp_path)
    events: list[str] = []
    apply_kwargs: dict[str, Any] = {}
    monkeypatch.setattr(git_tools, "_gateway_git_json", _fake_gateway(events))

    async def fake_status() -> dict[str, Any]:
        return {"files": [{"status": " D", "path": "old.txt"}]}

    async def fake_apply(*args: Any, **kwargs: Any) -> dict[str, Any]:
        events.append("apply")
        apply_kwargs.update(kwargs)
        return {"ok": True, "applied": ["old.txt"]}

    monkeypatch.setattr(git_tools, "git_status", fake_status)
    monkeypatch.setattr(shadow_manager, "apply_shadow", fake_apply)

    result = await git_tools.git_commit("chore: drop old", credential_id="cred-1")
    assert result["ok"] is True
    assert apply_kwargs["allow_delete"] is True


async def test_project_commit_stops_before_gateway_when_shadow_sync_fails(
        tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    _project_context(tmp_path)
    events: list[str] = []
    monkeypatch.setattr(git_tools, "_gateway_git_json", _fake_gateway(events))

    async def fake_status() -> dict[str, Any]:
        return {"files": []}

    async def fake_apply(*args: Any, **kwargs: Any) -> dict[str, Any]:
        events.append("apply")
        return {"ok": False, "error": "shadow_stale", "conflicts": []}

    monkeypatch.setattr(git_tools, "git_status", fake_status)
    monkeypatch.setattr(shadow_manager, "apply_shadow", fake_apply)

    result = await git_tools.git_commit("feat: sync", credential_id="cred-1")
    assert result["error"] == "shadow_stale"
    assert not result.get("committed")
    assert events == ["GET credentials", "apply"]


async def test_project_commit_reports_partial_success_when_push_fails(
        tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    _project_context(tmp_path)
    events: list[str] = []
    post_result = {
        "ok": False,
        "committed": True,
        "pushed": False,
        "commit_sha": "b" * 40,
        "short_sha": "bbbbbbb",
        "branch": "main",
        "remote": "origin",
        "commit_error": "",
        "push_error": "remote rejected the push",
    }
    monkeypatch.setattr(
        git_tools, "_gateway_git_json", _fake_gateway(events, post_result=post_result)
    )

    async def fake_status() -> dict[str, Any]:
        return {"files": []}

    async def fake_apply(*args: Any, **kwargs: Any) -> dict[str, Any]:
        events.append("apply")
        return {"ok": True, "applied": ["a.txt"]}

    monkeypatch.setattr(git_tools, "git_status", fake_status)
    monkeypatch.setattr(shadow_manager, "apply_shadow", fake_apply)

    result = await git_tools.git_commit("feat: sync", credential_id="cred-1")
    assert result["committed"] is True
    assert result["pushed"] is False
    assert result["synced"] is True
    assert result["push_error"] == "remote rejected the push"
    assert "不会自动回滚" in result["hint"]


async def test_direct_workspace_skips_shadow_sync(
        tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    _project_context(tmp_path, mode="direct")
    events: list[str] = []
    seen: dict[str, Any] = {}
    monkeypatch.setattr(git_tools, "_gateway_git_json", _fake_gateway(events, seen))

    async def fail_apply(*args: Any, **kwargs: Any) -> dict[str, Any]:
        raise AssertionError("direct mode must not apply shadow")

    monkeypatch.setattr(shadow_manager, "apply_shadow", fail_apply)

    result = await git_tools.git_commit(
        "fix: direct", credential_id="cred-1", paths=["a.py"]
    )
    assert result["ok"] is True
    assert result["pushed"] is True
    assert "synced" not in result
    assert events == ["GET credentials", "POST commit-push"]
    assert seen["POST"]["payload"]["paths"] == ["a.py"]
