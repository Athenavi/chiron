"""影子工作区：创建、diff、apply、密钥脱敏。"""

from __future__ import annotations

import os
import shutil
import stat
import subprocess
from pathlib import Path

import pytest

from app.isolation_policy import CredentialPolicy
from app.shadow import manager
from app.shadow import manifest as mf
from app.shadow import worktree as wt
from app.shadow.paths import shadow_worktree


def _git(repo: Path, *args: str) -> None:
    subprocess.run(["git", *args], cwd=repo, check=True, capture_output=True)


@pytest.fixture()
def repo(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> Path:
    if shutil.which("git") is None:
        pytest.skip("git not available")
    repo = tmp_path / "repo"
    repo.mkdir()
    _git(repo, "init", "-q")
    _git(repo, "config", "user.email", "test@example.invalid")
    _git(repo, "config", "user.name", "test")
    (repo / "a.txt").write_text("a1\n", encoding="utf-8")
    (repo / "sub").mkdir()
    (repo / "sub" / "b.txt").write_text("b1\n", encoding="utf-8")
    (repo / ".gitignore").write_text("node_modules/\n.env\n", encoding="utf-8")
    (repo / "node_modules").mkdir()
    (repo / "node_modules" / "x.js").write_text("x\n", encoding="utf-8")
    (repo / ".env").write_text("SECRET=real-value\nOTHER=keep\n", encoding="utf-8")
    _git(repo, "add", ".gitignore", "a.txt", "sub/b.txt")
    _git(repo, "commit", "-qm", "init")
    # 用户未提交改动与未跟踪文件：影子必须原样带上
    (repo / "a.txt").write_text("a2-dirty\n", encoding="utf-8")
    (repo / "c.txt").write_text("c-new\n", encoding="utf-8")
    monkeypatch.setenv("CHIRON_SHADOW_ROOT", str(tmp_path / "shadows"))
    return repo


@pytest.fixture()
def empty_repo(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> Path:
    """刚 `git init`、还没有任何提交的仓库。

    这是"在设置里启用版本跟踪"之后的**正常状态**：`internal/api/project_vcs.go`
    刻意不顺手提交（那会把用户全部源码写进对象库）。影子必须在这种仓库里也能用。
    """
    if shutil.which("git") is None:
        pytest.skip("git not available")
    repo = tmp_path / "empty"
    repo.mkdir()
    _git(repo, "init", "-q")
    _git(repo, "config", "user.email", "test@example.invalid")
    _git(repo, "config", "user.name", "test")
    (repo / "main.py").write_text("print(1)\n", encoding="utf-8")
    (repo / "sub").mkdir()
    (repo / "sub" / "util.py").write_text("x = 1\n", encoding="utf-8")
    monkeypatch.setenv("CHIRON_SHADOW_ROOT", str(tmp_path / "shadows"))
    return repo


def _head_of(repo: Path) -> str:
    proc = subprocess.run(
        ["git", "rev-parse", "--verify", "--quiet", "HEAD"],
        cwd=repo,
        capture_output=True,
    )
    return proc.stdout.decode("ascii", errors="replace").strip() if proc.returncode == 0 else ""


async def test_shadow_create_in_repo_without_commit(empty_repo: Path) -> None:
    """没有提交的仓库也能建影子，且**不替用户提交任何东西**。

    回归：`require_repo_root` 曾经直接抛 `git repository has no commit yet`，
    让"刚启用版本跟踪的项目"永远建不了影子（用户看到的是 rebuild 409）。
    """
    assert _head_of(empty_repo) == ""

    shadow = await manager.ensure_shadow(
        empty_repo, "p_empty", credential_policy=CredentialPolicy.STANDARD
    )
    assert (shadow / "main.py").read_text(encoding="utf-8") == "print(1)\n"
    assert (shadow / "sub" / "util.py").read_text(encoding="utf-8") == "x = 1\n"

    # 真实仓库依旧没有 HEAD，也没有多出任何分支：我们没替用户在仓库里"开个头"。
    # （锚点提交会挂在影子 worktree 的 detached HEAD 上，所以 `git log --all` 能看到它 ——
    # 这正是它不被 `gc` 回收的原因；但 `git log`（无 --all）/ `git status` / `git branch`
    # 都看不到，用户视角的仓库状态没有任何改变。）
    assert _head_of(empty_repo) == ""
    branches = subprocess.run(
        ["git", "branch", "--list"], cwd=empty_repo, capture_output=True
    )
    assert branches.stdout.decode("utf-8", errors="replace").strip() == ""

    status = await manager.status(empty_repo, "p_empty")
    assert status["state"] == "ready"
    # 创建时就没有 HEAD，之后也还没有 ⇒ 不是漂移（否则每次 apply 都会被拦下）。
    assert status["repo_drift"] == {}


async def test_shadow_apply_in_repo_without_commit(empty_repo: Path) -> None:
    """空仓库里 agent 的改动能正常写回真实项目。"""
    shadow = await manager.ensure_shadow(
        empty_repo, "p_empty2", credential_policy=CredentialPolicy.STANDARD
    )
    (shadow / "main.py").write_text("print(2)\n", encoding="utf-8")
    (shadow / "new.py").write_text("y = 2\n", encoding="utf-8")

    status = await manager.status(empty_repo, "p_empty2")
    assert status["state"] == "dirty"

    result = await manager.apply_shadow(
        empty_repo,
        "p_empty2",
        credential_policy=CredentialPolicy.STANDARD,
        skip_checkpoint=True,
    )
    assert result["ok"], result
    assert (empty_repo / "main.py").read_text(encoding="utf-8") == "print(2)\n"
    assert (empty_repo / "new.py").read_text(encoding="utf-8") == "y = 2\n"
    # apply 之后真实仓库仍然没有 HEAD（我们没替用户提交）。
    assert _head_of(empty_repo) == ""


@pytest.fixture(autouse=True)
def _no_runtime_handles(monkeypatch: pytest.MonkeyPatch) -> None:
    async def _noop() -> None:
        return None

    monkeypatch.setattr(manager, "_reset_runtime_handles", _noop)
    manager._active_turns.clear()
    yield
    manager._active_turns.clear()


async def test_shadow_create_status_and_apply(repo: Path) -> None:
    shadow = await manager.ensure_shadow(
        repo, "p1", credential_policy=CredentialPolicy.STANDARD
    )
    assert (shadow / "a.txt").read_text(encoding="utf-8") == "a2-dirty\n"
    assert (shadow / "c.txt").read_text(encoding="utf-8") == "c-new\n"
    assert (shadow / ".env").read_text(encoding="utf-8") == "SECRET=real-value\nOTHER=keep\n"
    assert not (shadow / "node_modules" / "x.js").exists()
    status = await manager.status(repo, "p1")
    assert status["state"] == "ready"
    assert status["changes"] == {"modified": 0, "added": 0, "deleted": 0, "sensitive": 0}

    (shadow / "a.txt").write_text("agent\n", encoding="utf-8")
    (shadow / "agent.txt").write_text("new\n", encoding="utf-8")
    (shadow / "sub" / "b.txt").unlink()
    status = await manager.status(repo, "p1")
    assert status["state"] == "dirty"
    assert status["changes"] == {"modified": 1, "added": 1, "deleted": 1, "sensitive": 0}

    result = await manager.apply_shadow(
        repo, "p1", credential_policy=CredentialPolicy.STANDARD, allow_delete=True
    )
    assert result["ok"], result
    assert (repo / "a.txt").read_text(encoding="utf-8") == "agent\n"
    assert (repo / "agent.txt").read_text(encoding="utf-8") == "new\n"
    assert not (repo / "sub" / "b.txt").exists()
    assert (await manager.status(repo, "p1"))["state"] == "ready"


async def test_isolated_credentials_mask_shadow_secrets(repo: Path) -> None:
    await manager.rebuild_shadow(
        repo, "p2", credential_policy=CredentialPolicy.ISOLATED
    )
    shadow = shadow_worktree("p2")
    env_text = (shadow / ".env").read_text(encoding="utf-8")
    assert "real-value" not in env_text
    assert "SECRET=[redacted]" in env_text
    assert "OTHER=[redacted]" in env_text


async def test_drift_conflict_aborts_without_writing(repo: Path) -> None:
    shadow = await manager.ensure_shadow(
        repo, "p3", credential_policy=CredentialPolicy.STANDARD
    )
    (shadow / "a.txt").write_text("agent\n", encoding="utf-8")
    # 用户在真实项目里同时改了同一文件 → apply 必须中止，且不写入
    (repo / "a.txt").write_text("user\n", encoding="utf-8")
    result = await manager.apply_shadow(
        repo, "p3", credential_policy=CredentialPolicy.STANDARD
    )
    assert result["ok"] is False
    assert "a.txt" in result["conflicts"]
    assert (repo / "a.txt").read_text(encoding="utf-8") == "user\n"


async def test_apply_refuses_while_turn_active(repo: Path) -> None:
    shadow = await manager.ensure_shadow(
        repo, "p4", credential_policy=CredentialPolicy.STANDARD
    )
    (shadow / "a.txt").write_text("agent\n", encoding="utf-8")
    manager.mark_turn_active("p4")
    try:
        result = await manager.apply_shadow(
            repo, "p4", credential_policy=CredentialPolicy.STANDARD
        )
        assert result["ok"] is False
        assert result["error"] == "shadow_busy"
        discarded = await manager.discard_shadow(repo, "p4")
        assert discarded["ok"] is False
    finally:
        manager.mark_turn_inactive("p4")
    result = await manager.apply_shadow(
        repo, "p4", credential_policy=CredentialPolicy.STANDARD
    )
    assert result["ok"], result


async def test_apply_allows_owning_session_but_not_other_sessions(repo: Path) -> None:
    shadow = await manager.ensure_shadow(
        repo, "p4-owner", credential_policy=CredentialPolicy.STANDARD
    )
    (shadow / "agent-owned.txt").write_text("from agent\n", encoding="utf-8")
    assert manager.claim_turn("p4-owner", "sess-a") is None
    try:
        other = await manager.apply_shadow(
            repo,
            "p4-owner",
            credential_policy=CredentialPolicy.STANDARD,
            allow_active_session="sess-b",
        )
        assert other["ok"] is False
        assert other["error"] == "shadow_busy"
        assert not (repo / "agent-owned.txt").exists()

        mine = await manager.apply_shadow(
            repo,
            "p4-owner",
            credential_policy=CredentialPolicy.STANDARD,
            allow_active_session="sess-a",
        )
        assert mine["ok"], mine
        assert (repo / "agent-owned.txt").read_text(encoding="utf-8") == "from agent\n"
    finally:
        manager.release_turn("p4-owner", "sess-a")


async def test_apply_preserves_file_mode(repo: Path) -> None:
    """apply 不能把可执行/只读文件改成 0600（此前 mkstemp 的权限被 os.replace 带了下来）。"""
    if os.name == "nt":
        pytest.skip("Windows 不表达 POSIX 权限位；只读位由 test_apply_preserves_readonly 覆盖")
    script = repo / "run.sh"
    script.write_text("#!/bin/sh\necho old\n", encoding="utf-8")
    script.chmod(0o755)
    config = repo / "config.ini"
    config.write_text("a=1\n", encoding="utf-8")
    config.chmod(0o444)
    _git(repo, "add", "run.sh", "config.ini")
    _git(repo, "commit", "-qm", "modes")

    shadow = await manager.ensure_shadow(
        repo, "p5", credential_policy=CredentialPolicy.STANDARD
    )
    for name, text in (("run.sh", "#!/bin/sh\necho new\n"), ("config.ini", "a=2\n")):
        target = shadow / name
        target.chmod(0o644)  # 影子内先放开，模拟 Agent 正常写入
        target.write_text(text, encoding="utf-8")

    result = await manager.apply_shadow(
        repo, "p5", credential_policy=CredentialPolicy.STANDARD
    )
    assert result["ok"], result
    assert script.read_text(encoding="utf-8") == "#!/bin/sh\necho new\n"
    assert stat.S_IMODE(script.stat().st_mode) == 0o755
    assert stat.S_IMODE(config.stat().st_mode) == 0o444


async def test_apply_preserves_readonly_on_windows(repo: Path) -> None:
    if os.name != "nt":
        pytest.skip("只读位是 Windows 的语义")
    doc = repo / "notes.md"
    doc.write_text("old\n", encoding="utf-8")
    _git(repo, "add", "notes.md")
    _git(repo, "commit", "-qm", "notes")
    doc.chmod(0o444)

    shadow = await manager.ensure_shadow(
        repo, "p6", credential_policy=CredentialPolicy.STANDARD
    )
    target = shadow / "notes.md"
    target.chmod(0o666)
    target.write_text("new\n", encoding="utf-8")
    result = await manager.apply_shadow(
        repo, "p6", credential_policy=CredentialPolicy.STANDARD
    )
    assert result["ok"], result
    assert doc.read_text(encoding="utf-8") == "new\n"
    assert os.access(doc, os.W_OK) is False


async def test_apply_aborts_when_repo_switches_branch(repo: Path) -> None:
    """真实仓库切了分支 ⇒ apply 必须中止（文件内容没变的漂移看不出来）。"""
    _git(repo, "branch", "release")
    shadow = await manager.ensure_shadow(
        repo, "p7", credential_policy=CredentialPolicy.STANDARD
    )
    (shadow / "a.txt").write_text("agent\n", encoding="utf-8")
    _git(repo, "checkout", "-q", "release")

    status = await manager.status(repo, "p7")
    assert "branch" in status["repo_drift"]

    result = await manager.apply_shadow(
        repo, "p7", credential_policy=CredentialPolicy.STANDARD
    )
    assert result["ok"] is False
    assert result["error"] == "shadow_repo_drift"
    assert "branch" in result["drift"]
    # 真实文件没被改
    assert (repo / "a.txt").read_text(encoding="utf-8") == "a2-dirty\n"

    forced = await manager.apply_shadow(
        repo, "p7", credential_policy=CredentialPolicy.STANDARD, force=True
    )
    assert forced["ok"], forced
    assert "forced_drift" in forced
    # apply 之后漂移基线跟着更新：再查 status 不该继续报漂移
    assert (await manager.status(repo, "p7"))["repo_drift"] == {}


async def test_apply_aborts_when_repo_head_moves(repo: Path) -> None:
    shadow = await manager.ensure_shadow(
        repo, "p8", credential_policy=CredentialPolicy.STANDARD
    )
    (shadow / "a.txt").write_text("agent\n", encoding="utf-8")
    # 用户在真实项目里提交了别的东西：分支没变，HEAD 变了
    (repo / "other.txt").write_text("x\n", encoding="utf-8")
    _git(repo, "add", "other.txt")
    _git(repo, "commit", "-qm", "user commit")

    result = await manager.apply_shadow(
        repo, "p8", credential_policy=CredentialPolicy.STANDARD
    )
    assert result["ok"] is False
    assert result["error"] == "shadow_repo_drift"
    assert "head" in result["drift"]


async def test_credential_switch_refuses_dirty_secret_edits(repo: Path) -> None:
    """还原占位会覆盖 Agent 对 `.env` 的改动 ⇒ 必须先 apply/discard。"""
    await manager.ensure_shadow(repo, "p9", credential_policy=CredentialPolicy.STANDARD)
    shadow = shadow_worktree("p9")
    (shadow / ".env").write_text("SECRET=agent-edited\n", encoding="utf-8")

    with pytest.raises(Exception) as excinfo:
        await manager.ensure_shadow(
            repo, "p9", credential_policy=CredentialPolicy.ISOLATED
        )
    assert "secret files" in str(excinfo.value)
    # 没被静默改掉
    assert "agent-edited" in (shadow / ".env").read_text(encoding="utf-8")


def test_claim_turn_serializes_sessions() -> None:
    """同一项目同一时刻只允许一个会话写影子。"""
    manager._active_turns.clear()
    manager._turn_owner.clear()
    assert manager.claim_turn("pA", "s1") is None
    assert manager.claim_turn("pA", "s1") is None  # 同会话幂等
    busy = manager.claim_turn("pA", "s2")
    assert busy is not None and "shadow_busy" in busy
    # 别人的释放不生效
    manager.release_turn("pA", "s2")
    assert manager.turn_owner("pA") == "s1"
    manager.release_turn("pA", "s1")
    assert manager.turn_owner("pA") == ""
    assert manager.claim_turn("pA", "s2") is None
    manager.release_turn("pA", "s2")


async def test_base_commit_keeps_blocked_deletions(repo: Path) -> None:
    """`allow_delete=false` 跳过的删除不能被吃进 base commit（下一轮仍应看到它）。"""
    shadow = await manager.ensure_shadow(
        repo, "p10", credential_policy=CredentialPolicy.STANDARD
    )
    (shadow / "a.txt").write_text("agent\n", encoding="utf-8")
    (shadow / "sub" / "b.txt").unlink()

    result = await manager.apply_shadow(
        repo, "p10", credential_policy=CredentialPolicy.STANDARD
    )
    assert result["ok"], result
    assert result["skipped_delete"] == ["sub/b.txt"]
    assert (repo / "a.txt").read_text(encoding="utf-8") == "agent\n"
    # 删除仍待用户决定：status 必须继续报告它，而不是被 base commit 悄悄吞掉
    status = await manager.status(repo, "p10")
    assert [item["path"] for item in status["change_list"]] == ["sub/b.txt"]


async def test_apply_exports_shadow_commits_as_patches(repo: Path) -> None:
    """Agent 在影子里提交过：apply 必须导出 patch 并报告提交数（否则历史静默丢失）。"""
    shadow = await manager.ensure_shadow(
        repo, "p11", credential_policy=CredentialPolicy.STANDARD
    )
    _git(shadow, "checkout", "-q", "-B", "agent-work")
    (shadow / "feat.txt").write_text("f1\n", encoding="utf-8")
    _git(shadow, "add", "feat.txt")
    _git(shadow, "commit", "-qm", "agent: add feat")

    result = await manager.apply_shadow(
        repo, "p11", credential_policy=CredentialPolicy.STANDARD
    )
    assert result["ok"], result
    assert result["shadow_commits"] == 1
    assert result["patch_files"], result
    patch = Path(result["patch_dir"]) / result["patch_files"][0]
    assert "agent: add feat" in patch.read_text(encoding="utf-8")


async def test_migrate_commits_onto_real_branch(repo: Path) -> None:
    """迁移是 apply 的**替代路径**：一次拿到内容 + 历史（不 apply 直接迁）。"""
    shadow = await manager.ensure_shadow(
        repo, "p12", credential_policy=CredentialPolicy.STANDARD
    )
    _git(shadow, "checkout", "-q", "-B", "agent-work")
    (shadow / "feat.txt").write_text("f1\n", encoding="utf-8")
    _git(shadow, "add", "feat.txt")
    _git(shadow, "commit", "-qm", "agent: add feat")

    before = _head(repo)
    migrated = await manager.migrate_commits(repo, "p12")
    assert migrated["ok"], migrated
    assert migrated["commits"] == 1
    assert _head(repo) != before
    assert "agent: add feat" in _log(repo)
    assert (repo / "feat.txt").read_text(encoding="utf-8") == "f1\n"


async def test_migrate_after_apply_points_at_patches(repo: Path) -> None:
    """已经 apply 过 ⇒ 内容在项目里、历史在 patch 里；迁移必须明确拒绝而不是撞一半。"""
    shadow = await manager.ensure_shadow(
        repo, "p16", credential_policy=CredentialPolicy.STANDARD
    )
    _git(shadow, "checkout", "-q", "-B", "agent-work")
    (shadow / "feat.txt").write_text("f1\n", encoding="utf-8")
    _git(shadow, "add", "feat.txt")
    _git(shadow, "commit", "-qm", "agent: add feat")
    applied = await manager.apply_shadow(
        repo, "p16", credential_policy=CredentialPolicy.STANDARD
    )
    assert applied["ok"], applied

    result = await manager.migrate_commits(repo, "p16")
    assert result["ok"] is False
    assert result["error"] == "already_applied"
    assert result["patch_dir"]


async def test_migrate_refuses_commits_touching_secrets(repo: Path) -> None:
    """把含 `.env` 的提交迁进真实仓库 = 把密钥写进历史，必须拒绝。"""
    shadow = await manager.ensure_shadow(
        repo, "p13", credential_policy=CredentialPolicy.STANDARD
    )
    _git(shadow, "checkout", "-q", "-B", "agent-work")
    (shadow / ".env").write_text("SECRET=committed\n", encoding="utf-8")
    _git(shadow, "add", "-f", ".env")
    _git(shadow, "commit", "-qm", "oops: commit env")

    result = await manager.migrate_commits(repo, "p13")
    assert result["ok"] is False
    assert result["error"] == "secret_paths_in_commits"
    assert ".env" in result["paths"]


async def test_migrate_refuses_when_real_worktree_dirty(repo: Path) -> None:
    """待迁移提交碰到的文件在真实项目里已有同名未跟踪文件 ⇒ 迁移必须拒绝。"""
    shadow = await manager.ensure_shadow(
        repo, "p14", credential_policy=CredentialPolicy.STANDARD
    )
    _git(shadow, "checkout", "-q", "-B", "agent-work")
    (shadow / "feat.txt").write_text("f1\n", encoding="utf-8")
    _git(shadow, "add", "feat.txt")
    _git(shadow, "commit", "-qm", "agent: add feat")
    (repo / "feat.txt").write_text("user already made this file\n", encoding="utf-8")

    result = await manager.migrate_commits(repo, "p14")
    assert result["ok"] is False
    assert result["error"] == "dirty_worktree"
    assert "feat.txt" in result["paths"]


async def test_quota_blocks_creation(monkeypatch: pytest.MonkeyPatch, repo: Path) -> None:
    monkeypatch.setattr(manager, "quota_bytes", lambda: 1)
    blocked = manager.check_create_space(repo, "p15")
    assert blocked and "quota exceeded" in blocked
    with pytest.raises(Exception) as excinfo:
        await manager.ensure_shadow(repo, "p15", credential_policy=CredentialPolicy.STANDARD)
    assert "quota exceeded" in str(excinfo.value)


def test_estimate_is_close_to_shadow_size(repo: Path) -> None:
    estimate = manager.estimate_bytes(repo)
    assert estimate > 0
    assert estimate < 10 * 1024 * 1024  # 测试仓库很小；预估不应把 .git 算进来


def test_estimate_excludes_untracked_that_copy_would_skip(
    repo: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    """体积超限的 untracked 不计入配额估算，且单独回吐为 excluded。

    否则一个永远不会被复制的大文件会把估算撑爆，用户看到"空间不足"，而那个文件
    根本不会进影子。这里用调小的阈值模拟大文件，避免测试真的写 64 MB。
    """
    monkeypatch.setattr(wt, "UNTRACKED_MAX_BYTES", 1024)
    big = repo / "capture.bin"
    big.write_bytes(b"z" * 4096)

    total, excluded = manager.estimate_breakdown(repo)
    assert excluded >= 4096, "超限字节必须被单独报出，而不是混进配额"
    assert manager.estimate_bytes(repo) == total

    # 复制侧用同一个判定：它确实会被跳过（不是仅估算侧的说法）。
    assert wt.oversize_reason("capture.bin", 4096) == "untracked_too_large"
    assert wt.oversize_reason("capture.bin", 512) is None


def test_estimate_excludes_oversized_ignored_config(
    repo: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    """ignored 配置走自己的阈值（默认 256 KB），估算也必须跟着走。"""
    monkeypatch.setattr(mf, "IGNORED_CONFIG_MAX_BYTES", 64)
    (repo / ".env.local").write_bytes(b"K=" + b"v" * 512)

    _total, excluded = manager.estimate_breakdown(repo)
    assert excluded >= 512
    assert wt.oversize_reason(".env.local", 512) == "ignored_config_too_large"
    assert wt.oversize_reason(".env.local", 32) is None


def test_copy_skips_oversized_untracked_and_reports_count(
    repo: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    """创建时确实跳过（existing behavior），确保估算侧的排除与复制侧一致。"""
    monkeypatch.setattr(wt, "UNTRACKED_MAX_BYTES", 1024)
    (repo / "huge.bin").write_bytes(b"q" * 8192)

    worktree = repo.parent / "wt-copy"
    worktree.mkdir()
    entries: dict[str, mf.FileEntry] = {}
    copied, skipped = wt._copy_untracked(
        repo,
        worktree,
        credential_policy=CredentialPolicy.STANDARD,
        entries=entries,
    )
    assert skipped == 1
    assert "huge.bin" not in entries
    assert not (worktree / "huge.bin").exists()


def test_copy_records_why_each_file_was_skipped(
    repo: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    """被跳过的文件要能说出**路径和原因**，而不只是一个计数。

    影子缺文件时用户唯一能拿到的线索就是这里：影子里读不到它，和它真的被删了，
    从现象上无法区分。
    """
    monkeypatch.setattr(wt, "UNTRACKED_MAX_BYTES", 1024)
    (repo / "huge.bin").write_bytes(b"q" * 8192)
    (repo / "small.bin").write_bytes(b"q" * 16)

    worktree = repo.parent / "wt-skip"
    worktree.mkdir()
    entries: dict[str, mf.FileEntry] = {}
    skipped_out: list[dict[str, object]] = []
    copied, skipped = wt._copy_untracked(
        repo,
        worktree,
        credential_policy=CredentialPolicy.STANDARD,
        entries=entries,
        skipped_out=skipped_out,
    )

    assert copied >= 1 and skipped == 1
    # fixture 里本来就有 untracked 的 c.txt，所以只断言"大文件被跳过、小文件进去了"。
    assert "small.bin" in entries and "huge.bin" not in entries
    assert [item["path"] for item in skipped_out] == ["huge.bin"]
    assert skipped_out[0]["reason"] == "untracked_too_large"
    assert skipped_out[0]["size"] == 8192
    # 原因必须能对上一句人话，否则前端只能显示原始 key。
    assert "untracked_too_large" in wt.SKIP_REASONS


def test_record_skip_caps_recorded_paths(monkeypatch: pytest.MonkeyPatch) -> None:
    """跳过记录有上限：几万条跳过不能把 meta.json 撑成几 MB（每次 load_meta 都读它）。"""
    monkeypatch.setattr(wt, "MAX_SKIPPED_RECORDS", 3)
    sink: list[dict[str, object]] = []
    for index in range(10):
        wt.record_skip(sink, f"f{index}.bin", "untracked_too_large", index)

    assert len(sink) == 3
    assert sink[0]["path"] == "f0.bin"
    # sink 为空时是无操作：调用方不必到处判空。
    wt.record_skip(None, "x.bin", "untracked_too_large", 1)


def test_status_reports_skipped_files_from_meta() -> None:
    """status 侧把 meta 里的跳过记录转成界面结构；老影子（无此字段）返回空。"""
    payload = manager._skipped_payload(
        {
            "skipped_paths": [{"path": "a.bin", "reason": "untracked_too_large", "size": 10}],
            "skipped_total": 7,
        }
    )
    assert payload["total"] == 7
    assert payload["truncated"] is True  # 7 > 1 条明细
    assert payload["items"][0]["path"] == "a.bin"

    legacy = manager._skipped_payload({})
    assert legacy == {"total": 0, "truncated": False, "items": []}


def test_oversize_reason_separates_tracked_and_untracked(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """tracked 与 untracked 各用自己的上限，且原因词不同。

    分开保留两个上限的原因：tracked 文件是用户仓库里**有版本**的内容，跳过它比
    跳过 untracked 更应该被显式告知 —— 前端据此显示不同的一句话。
    """
    monkeypatch.setattr(wt, "TRACKED_MAX_BYTES", 2048)
    monkeypatch.setattr(wt, "UNTRACKED_MAX_BYTES", 1024)

    assert wt.oversize_reason("m.bin", 1024, tracked=True) is None
    assert wt.oversize_reason("m.bin", 4096, tracked=True) == "tracked_too_large"
    # 同一个 2048 字节：untracked 侧已超限，tracked 侧还没到
    assert wt.oversize_reason("m.bin", 2048) == "untracked_too_large"
    assert wt.oversize_reason("m.bin", 2048, tracked=True) is None
    # 原因必须能对上一句人话，否则前端只能显示原始 key。
    assert "tracked_too_large" in wt.SKIP_REASONS


def test_copy_tracked_skips_oversized_and_reports_reason(
    repo: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    """tracked 的大文件在**复制阶段**就被跳过，路径/原因/体积都记下来。

    修复前 `_copy_tracked` 完全没有体积判定：一个 128 MB 的模型权重会被整份复制
    （实测 3.1 秒）并计入配额估算。这里用调小的阈值模拟，避免测试真的写 64 MB。
    """
    monkeypatch.setattr(wt, "TRACKED_MAX_BYTES", 1024)
    (repo / "model.bin").write_bytes(b"m" * 8192)
    _git(repo, "add", "model.bin")
    _git(repo, "commit", "-qm", "add big")

    worktree = repo.parent / "wt-tracked"
    worktree.mkdir()
    entries: dict[str, mf.FileEntry] = {}
    skipped_out: list[dict[str, object]] = []
    copied, skipped = wt._copy_tracked(
        repo,
        worktree,
        credential_policy=CredentialPolicy.STANDARD,
        entries=entries,
        skipped_out=skipped_out,
    )

    assert skipped == 1
    assert "model.bin" not in entries
    assert not (worktree / "model.bin").exists()
    assert skipped_out == [
        {"path": "model.bin", "reason": "tracked_too_large", "size": 8192}
    ]
    # 其余 tracked 文件照常复制（fixture 里有 a.txt / sub/b.txt）
    assert copied >= 2 and "a.txt" in entries


def test_estimate_excludes_oversized_tracked(
    repo: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    """超限的 tracked 不计入配额估算 —— 与 `_copy_tracked` 必须同一判定。

    口径不一致的后果实测过：128 MB 的 tracked 文件在估算侧被计入配额，创建在
    **复制之前**就以 "quota exceeded" 失败，用户看到的是"空间不足"，而真因是
    单个文件过大。
    """
    monkeypatch.setattr(wt, "TRACKED_MAX_BYTES", 1024)
    (repo / "weights.bin").write_bytes(b"w" * 8192)
    _git(repo, "add", "weights.bin")
    _git(repo, "commit", "-qm", "add weights")

    total, excluded = manager.estimate_breakdown(repo)
    assert excluded >= 8192, "超限字节必须单独报出，而不是混进配额"
    assert manager.estimate_bytes(repo) == total


async def test_oversized_tracked_does_not_block_creation(
    repo: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    """一个超大 tracked 文件不能让**整个项目**建不了影子。

    修复前：配额 100 MB + 128 MB tracked 文件，`estimate_bytes` 把它算进总量，
    `ensure_shadow` 直接 ShadowError("shadow quota exceeded")，耗时 2.4 秒才失败。
    用户真正需要的信息是"这个文件太大，没进影子"，而不是"空间不足"。

    同时钉住两条安全边界：不把被跳过的文件报成 deleted（`diff` 两侧都没有它），
    因此 apply 不会去删用户仓库里的那个文件。
    """
    monkeypatch.setattr(wt, "TRACKED_MAX_BYTES", 1024)
    (repo / "weights.bin").write_bytes(b"w" * 8192)
    _git(repo, "add", "weights.bin")
    _git(repo, "commit", "-qm", "add weights")
    # 配额放得下仓库里的小文件，放不下那个 8 KB 的大文件
    monkeypatch.setattr(manager, "quota_bytes", lambda: 4096)

    shadow = await manager.ensure_shadow(
        repo, "tk-big", credential_policy=CredentialPolicy.STANDARD
    )
    assert shadow.is_dir()
    assert not (shadow / "weights.bin").exists()

    status = await manager.status(repo, "tk-big")
    assert status["skipped"]["total"] == 1
    assert status["skipped"]["items"][0]["path"] == "weights.bin"
    assert status["skipped"]["items"][0]["reason"] == "tracked_too_large"
    # 关键：跳过 ≠ 删除。报成 deleted 会让 apply(allow_delete=true) 删掉真实文件。
    assert status["changes"]["deleted"] == 0
    assert (repo / "weights.bin").exists()


async def test_diff_file_short_circuits_oversized_current(
    repo: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    """超过上限就不展开 diff —— 既省内存也省纯 Python difflib 的 CPU。

    这里把阈值调小模拟大文件：真写 2 MB 只会让测试变慢，判定逻辑完全一样。
    """
    shadow = await manager.ensure_shadow(repo, "d1", credential_policy=CredentialPolicy.STANDARD)
    monkeypatch.setattr(manager, "MAX_DIFF_BYTES", 1024)
    (shadow / "big.txt").write_text("x" * 4096, encoding="utf-8")

    result = manager.diff_file(repo, "d1", "big.txt")
    assert result["too_large"] is True
    assert result["diff"] == ""
    assert result["size"] == 4096
    assert result["limit"] == 1024
    assert result["binary"] is False  # 不是二进制，只是没展开


async def test_diff_file_short_circuits_oversized_base(
    repo: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    """基线侧的大文件同样要短路。

    影子里的文件被删掉时当前侧是 0 字节，只按当前大小判会漏掉"删掉一个 200 MB
    文件"这种情况 —— 那恰恰是 diff 最贵的一类。
    """
    (repo / "big_base.txt").write_text("y" * 4096, encoding="utf-8")
    _git(repo, "add", "big_base.txt")
    _git(repo, "commit", "-qm", "add big")
    shadow = await manager.ensure_shadow(repo, "d2", credential_policy=CredentialPolicy.STANDARD)
    monkeypatch.setattr(manager, "MAX_DIFF_BYTES", 1024)
    (shadow / "big_base.txt").unlink()

    result = manager.diff_file(repo, "d2", "big_base.txt")
    assert result["too_large"] is True
    assert result["size"] == 4096


async def test_diff_file_still_renders_small_files(
    repo: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    """短路不能误伤正常文件。"""
    shadow = await manager.ensure_shadow(repo, "d3", credential_policy=CredentialPolicy.STANDARD)
    monkeypatch.setattr(manager, "MAX_DIFF_BYTES", 1024)
    (shadow / "small.txt").write_text("hello\n", encoding="utf-8")

    result = manager.diff_file(repo, "d3", "small.txt")
    assert not result.get("too_large")
    assert "+hello" in result["diff"]


def _head(repo: Path) -> str:
    return subprocess.run(
        ["git", "-C", str(repo), "rev-parse", "HEAD"],
        check=True, capture_output=True, text=True,
    ).stdout.strip()


def _log(repo: Path) -> str:
    return subprocess.run(
        ["git", "-C", str(repo), "log", "--format=%s", "-5"],
        check=True, capture_output=True, text=True,
    ).stdout


# ── 影子同步（本地提交/切分支后把基线移到新 HEAD）───────────────────────


async def test_sync_follows_head_without_changes(repo: Path) -> None:
    """影子干净时，sync 只把 detached HEAD/工作区移到新 HEAD。"""
    await manager.ensure_shadow(repo, "p20", credential_policy=CredentialPolicy.STANDARD)
    # 先把创建时的 dirty a.txt 提交掉，真实仓库 tracked 变干净。
    _git(repo, "add", "a.txt")
    _git(repo, "commit", "-qm", "user commit")

    result = await manager.sync_shadow(repo, "p20", mode="rebase")
    assert result["ok"], result
    assert result["mode"] == "follow"
    status = await manager.status(repo, "p20")
    assert status["repo_drift"] == {}
    assert status["state"] == "ready"


async def test_sync_rebases_agent_change_onto_new_head(repo: Path) -> None:
    """影子有 agent 改动、真实仓库前进时，改动被 rebase 到新 HEAD 且仍显示为改动。"""
    shadow = await manager.ensure_shadow(
        repo, "p21", credential_policy=CredentialPolicy.STANDARD
    )
    (shadow / "a.txt").write_text("agent\n", encoding="utf-8")
    _git(repo, "add", "a.txt")
    _git(repo, "commit", "-qm", "user commit")

    result = await manager.sync_shadow(repo, "p21", mode="rebase")
    assert result["ok"], result
    assert result["mode"] == "rebase"
    assert (shadow / "a.txt").read_text(encoding="utf-8") == "agent\n"
    status = await manager.status(repo, "p21")
    assert status["repo_drift"] == {}
    assert status["changes"]["modified"] >= 1


async def test_sync_rebases_onto_switched_branch(repo: Path) -> None:
    """切到另一分支后 sync：只把 agent 对未变文件的改动带过去。"""
    _git(repo, "branch", "release")
    shadow = await manager.ensure_shadow(
        repo, "p22", credential_policy=CredentialPolicy.STANDARD
    )
    (shadow / "sub" / "b.txt").write_text("agent-b\n", encoding="utf-8")
    _git(repo, "add", "a.txt")
    _git(repo, "commit", "-qm", "user commit")
    _git(repo, "checkout", "-q", "release")

    result = await manager.sync_shadow(repo, "p22", mode="rebase")
    assert result["ok"], result
    assert (shadow / "sub" / "b.txt").read_text(encoding="utf-8") == "agent-b\n"
    status = await manager.status(repo, "p22")
    assert status["repo_drift"] == {}
    assert status["changes"]["modified"] >= 1


async def test_sync_conflict_rolls_back_shadow(repo: Path) -> None:
    """rebase 冲突时影子必须保持同步前状态，并返回冲突文件列表。"""
    shadow = await manager.ensure_shadow(
        repo, "p23", credential_policy=CredentialPolicy.STANDARD
    )
    (shadow / "a.txt").write_text("agent\n", encoding="utf-8")
    # 真实仓库把同一文件提交成另一个内容：agent 的改动无法自动重放。
    (repo / "a.txt").write_text("user\n", encoding="utf-8")
    _git(repo, "add", "a.txt")
    _git(repo, "commit", "-qm", "user commit")

    result = await manager.sync_shadow(repo, "p23", mode="rebase")
    assert result["ok"] is False
    assert result["error"] == "shadow_sync_conflict"
    assert "a.txt" in result["conflicts"]
    assert (shadow / "a.txt").read_text(encoding="utf-8") == "agent\n"


async def test_sync_refuses_dirty_real_repo(repo: Path) -> None:
    """真实仓库有未提交 tracked 改动时拒绝同步：基线会歧义。"""
    await manager.ensure_shadow(repo, "p24", credential_policy=CredentialPolicy.STANDARD)
    # 先让 HEAD 前进（否则 sync 走 noop，根本不判断脏），同时保留 a.txt 未提交。
    (repo / "other.txt").write_text("x\n", encoding="utf-8")
    _git(repo, "add", "other.txt")
    _git(repo, "commit", "-qm", "user commit")

    result = await manager.sync_shadow(repo, "p24", mode="rebase")
    assert result["ok"] is False
    assert result["error"] == "repo_dirty"


async def test_sync_refuses_lazy_shadow(repo: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    """懒拷贝影子未物化时 rebase 会把 tracked 文件当成全部删除 ⇒ 先拒绝。"""
    monkeypatch.setenv("CHIRON_SHADOW_LAZY", "1")
    await manager.ensure_shadow(repo, "p25", credential_policy=CredentialPolicy.STANDARD)
    result = await manager.sync_shadow(repo, "p25", mode="rebase")
    assert result["ok"] is False
    assert result["error"] == "shadow_lazy_requires_materialize"
