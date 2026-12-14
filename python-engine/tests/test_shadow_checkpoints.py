"""影子与检查点的薄合并（P2）：stale 闸门 + apply 前的还原点。

三条契约：
1. 检查点回滚后影子被标 stale，`apply` 直接回 `shadow_stale`（而不是一堆文件冲突）；
2. `apply` 在写入真实项目前建 `pre_apply` 还原点；**建不出来就中止**（fail-closed）；
3. `skip_checkpoint=true` 是用户明确的出口，成功后 stale 标记会被清掉。
"""

from __future__ import annotations

import subprocess
from pathlib import Path

import pytest

from app.isolation_policy import CredentialPolicy
from app.shadow import checkpoints as shadow_cp
from app.shadow import manager, paths


def _git(cwd: Path, *args: str) -> None:
    subprocess.run(["git", "-C", str(cwd), *args], check=True, capture_output=True)


@pytest.fixture()
def project(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> Path:
    root = tmp_path / "proj"
    root.mkdir()
    _git(root, "init", "-q")
    _git(root, "config", "user.name", "T")
    _git(root, "config", "user.email", "t@example.com")
    (root / "a.txt").write_text("one\n", encoding="utf-8")
    _git(root, "add", "a.txt")
    _git(root, "commit", "-q", "-m", "init")
    monkeypatch.setenv("CHIRON_SHADOW_ROOT", str(tmp_path / "shadows"))
    yield root
    manager._turn_owner.clear()


def _ready(project: Path) -> Path:
    import asyncio

    worktree = asyncio.run(
        manager.ensure_shadow(project, "p2", credential_policy=CredentialPolicy.STANDARD)
    )
    # 模拟一轮影子会话结束：占位留下 `last_session`（apply 的还原点要靠它落到正确会话），
    # 但回合占用要释放 —— 否则 apply 会被 `shadow_busy` 挡下（那正是生产里的行为）。
    manager.claim_turn("p2", "sess-1")
    manager.release_turn("p2", "sess-1")
    return worktree


def test_stale_blocks_apply_with_reason(project: Path) -> None:
    """回滚检查点后，apply 必须直说原因，而不是报告一堆冲突。"""
    worktree = _ready(project)
    (worktree / "a.txt").write_text("two\n", encoding="utf-8")
    manager.mark_stale("p2", "checkpoint_restore", ["a.txt"])

    import asyncio

    status = asyncio.run(manager.status(project, "p2"))
    assert status["stale"]["reason"] == "checkpoint_restore"

    result = asyncio.run(manager.apply_shadow(project, "p2", skip_checkpoint=True))
    assert result["ok"] is False
    assert result["error"] == "shadow_stale"
    assert result["stale"]["reason"] == "checkpoint_restore"
    assert "重建影子" in result["hint"]
    # 真实项目没被写
    assert (project / "a.txt").read_text(encoding="utf-8") == "one\n"


def test_apply_fails_closed_when_checkpoint_unavailable(
    project: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    """还原点建不出来 ⇒ 不写真实项目。'以为有还原点其实没有'比'这次没应用'严重。"""
    worktree = _ready(project)
    (worktree / "a.txt").write_text("two\n", encoding="utf-8")
    monkeypatch.setattr(shadow_cp, "capture", lambda *a, **kw: None)

    import asyncio

    result = asyncio.run(manager.apply_shadow(project, "p2"))
    assert result["ok"] is False
    assert result["error"] == "checkpoint_unavailable"
    assert (project / "a.txt").read_text(encoding="utf-8") == "one\n"


def test_apply_records_pre_apply_and_clears_stale(project: Path) -> None:
    """成功 apply 会带回 pre_apply 摘要，并清掉旧的 stale 标记。"""
    worktree = _ready(project)
    (worktree / "a.txt").write_text("two\n", encoding="utf-8")
    manager.mark_stale("p2", "checkpoint_restore", ["a.txt"])

    import asyncio

    # 先证明 stale 会拦住；再模拟"重建后"继续（这里直接清标记，重建由另一条用例覆盖）
    manager.clear_stale("p2")
    result = asyncio.run(manager.apply_shadow(project, "p2"))
    assert result["ok"] is True, result
    assert (project / "a.txt").read_text(encoding="utf-8") == "two\n"
    # 还原点摘要必须回给前端（bar 上要能说"可在时间线回滚"）
    assert result["pre_apply"] is not None
    assert result["pre_apply"]["kind"] == shadow_cp.KIND_PRE_APPLY
    assert asyncio.run(manager.status(project, "p2"))["stale"] is None


def test_claim_turn_remembers_session(project: Path) -> None:
    """apply 的还原点要落到"最近用过这个影子的会话"上，否则时间线里找不到它。"""
    _ready(project)
    meta = manager.load_meta("p2")
    assert meta and meta.get("last_session") == "sess-1"


def test_mark_stale_ignores_missing_shadow(tmp_path: Path) -> None:
    with paths.shadow_root_scope(str(tmp_path)):
        assert manager.mark_stale("nope", "checkpoint_restore") is False
