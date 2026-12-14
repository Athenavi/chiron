"""用户态懒拷贝：创建成本、读穿透、shell 拒绝、物化出口。

四条契约：
1. 懒模式创建**不复制** tracked 文件：worktree 里没有它们，清单照样完整；
2. `status()` 不把未物化当成删除（`scan(fallback_root=...)`）；
3. 未物化的路径**读得到**（后端穿透到真实仓库），写入落影子；
4. shell 在懒模式下被拒绝并给出可执行出口；`materialize_all` 之后 shell 恢复。
"""

from __future__ import annotations

import asyncio
import subprocess
import sys
import time
from pathlib import Path

import pytest

from app.isolation_policy import CredentialPolicy
from app.shadow import lazy, manager
from app.shadow import manifest as mf
from app.shadow.paths import shadow_manifest_path


def _git(cwd: Path, *args: str) -> None:
    subprocess.run(["git", "-C", str(cwd), *args], check=True, capture_output=True)


@pytest.fixture()
def project(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> Path:
    root = tmp_path / "proj"
    (root / "src").mkdir(parents=True)
    _git(root, "init", "-q")
    _git(root, "config", "user.name", "T")
    _git(root, "config", "user.email", "t@example.com")
    (root / "src" / "app.py").write_text("print('base')\n", encoding="utf-8")
    (root / "README.md").write_text("# proj\n", encoding="utf-8")
    _git(root, "add", ".")
    _git(root, "commit", "-q", "-m", "init")
    monkeypatch.setenv("CHIRON_SHADOW_ROOT", str(tmp_path / "shadows"))
    monkeypatch.setenv("CHIRON_SHADOW_LAZY", "1")
    yield root
    manager._turn_owner.clear()


def _create(project: Path) -> Path:
    return asyncio.run(
        manager.ensure_shadow(project, "lz", credential_policy=CredentialPolicy.STANDARD)
    )


def _manifest(project_id: str = "lz") -> mf.Manifest:
    return mf.load_manifest(shadow_manifest_path(project_id))


def test_lazy_creation_skips_content_hashing(project: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    """SH-1：创建时未物化的 tracked 条目只记 (size, mtime_ns)，一次内容读取都不做。"""
    calls: list[str] = []
    real_sha = mf._sha256

    def spy(path: Path) -> str:
        calls.append(str(path))
        return real_sha(path)

    monkeypatch.setattr(mf, "_sha256", spy)
    _create(project)
    assert calls == [], f"lazy creation hashed {len(calls)} files: {calls[:3]}"
    manifest = _manifest()
    for rel in ("src/app.py", "README.md"):
        entry = manifest.files[rel]
        assert entry.sha256 == ""  # 未哈希
        assert entry.size > 0
        assert entry.mtime_ns != 0
    # 影子目录里确实没有它们（省掉的是复制 + 哈希两件事）。
    assert not (manager.shadow_worktree("lz") / "src" / "app.py").exists()


def test_read_only_does_not_count_as_modified(
    project: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    """只读未改不是修改：读文件不能改变 (size, mtime_ns) 指纹。"""
    _create(project)
    calls: list[str] = []
    real_sha = mf._sha256

    def spy(path: Path) -> str:
        calls.append(str(path))
        return real_sha(path)

    monkeypatch.setattr(mf, "_sha256", spy)
    (project / "src" / "app.py").read_text(encoding="utf-8")
    (project / "README.md").read_bytes()
    for _ in range(2):  # 前端 8s 轮询：连续两次都不能产生哈希 I/O
        status = asyncio.run(manager.status(project, "lz"))
        assert status["changes"]["modified"] == 0
        assert status["changes"]["deleted"] == 0
    assert calls == []


def test_real_repo_change_after_lazy_create_is_reported_not_ignored(project: Path) -> None:
    """未物化路径的真实内容同期被改：必须报出来，且 apply 按冲突中止而不是覆盖。"""
    worktree = _create(project)
    (project / "src" / "app.py").write_text("print('user changed')\n", encoding="utf-8")
    status = asyncio.run(manager.status(project, "lz"))
    assert status["changes"]["modified"] == 1
    assert [item["path"] for item in status["change_list"]] == ["src/app.py"]
    result = asyncio.run(manager.apply_shadow(project, "lz", skip_checkpoint=True))
    assert result["ok"] is False
    assert "src/app.py" in result["conflicts"]
    # 用户的新内容没有被影子里的旧内容覆盖
    assert (project / "src" / "app.py").read_text(encoding="utf-8") == "print('user changed')\n"
    assert not (worktree / "src" / "app.py").exists()


def test_unmaterialized_diff_matches_full_mode(
    project: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    """同一仓库、同一改动：懒模式与 full 模式的 diff 结论必须一致。"""
    lazy_wt = _create(project)
    monkeypatch.setenv("CHIRON_SHADOW_LAZY", "0")
    full_wt = asyncio.run(
        manager.ensure_shadow(project, "full", credential_policy=CredentialPolicy.STANDARD)
    )
    lazy_status = asyncio.run(manager.status(project, "lz"))
    full_status = asyncio.run(manager.status(project, "full"))
    assert lazy_status["changes"] == full_status["changes"]
    assert lazy_status["changes"] == {"modified": 0, "added": 0, "deleted": 0, "sensitive": 0}

    for worktree in (lazy_wt, full_wt):
        (worktree / "src").mkdir(parents=True, exist_ok=True)
        (worktree / "src" / "app.py").write_text("print('changed')\n", encoding="utf-8")
    lazy_status = asyncio.run(manager.status(project, "lz"))
    full_status = asyncio.run(manager.status(project, "full"))
    assert lazy_status["changes"] == full_status["changes"]
    assert lazy_status["changes"]["modified"] == 1


def test_lazy_creation_subsecond_on_large_tree(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    """2410 文件规模：创建路径的固定开销必须有上界（此前哈希 88MB 约 3.6s）。

    测试里文件内容很小（哈希本来就快），所以这条主要约束**创建路径的固定开销**
    （git worktree + read-tree + 2410 次 stat + base commit 判定）；"一次内容哈希
    都不做"由 `test_lazy_creation_skips_content_hashing` 单独保证。

    阈值按平台分开：1s 这个数字是在 Linux CI 上量的，Windows 光是 git 子进程创建
    + 2410 次 NTFS stat 的固定开销就要约 2.7s（本机串行 2.671s / 4 worker 并行
    2.735s，多次一致），用 1s 必然失败 —— 那是平台成本，不是回归。Windows 上放宽
    到 10s 仍能抓住本用例要抓的退化：full 模式（复制 + 哈希全部 tracked 内容）
    在 Windows 上跑 2 分钟都未完成，与 10s 相距一个数量级以上。
    """
    root = tmp_path / "big"
    (root / "src").mkdir(parents=True)
    for index in range(2410):
        path = root / "src" / f"m{index // 100}" / f"f{index}.py"
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(f"VALUE_{index} = {index}\n", encoding="utf-8")
    _git(root, "init", "-q")
    _git(root, "config", "user.name", "T")
    _git(root, "config", "user.email", "t@example.com")
    _git(root, "add", "-A")
    _git(root, "commit", "-q", "-m", "init")
    monkeypatch.setenv("CHIRON_SHADOW_ROOT", str(tmp_path / "shadows"))
    monkeypatch.setenv("CHIRON_SHADOW_LAZY", "1")
    try:
        started = time.perf_counter()
        asyncio.run(
            manager.ensure_shadow(root, "big", credential_policy=CredentialPolicy.STANDARD)
        )
        elapsed = time.perf_counter() - started
    finally:
        manager._turn_owner.clear()
    manifest = _manifest("big")
    assert len(manifest.files) == 2410
    assert all(entry.sha256 == "" for entry in manifest.files.values())
    # Linux CI 量得 1s；Windows 的 git 子进程 + NTFS stat 固定开销约 2.7s，故放宽到 10s。
    budget = 10.0 if sys.platform == "win32" else 1.0
    assert elapsed < budget, (
        f"lazy creation took {elapsed:.3f}s (target <= {budget}s on {sys.platform})"
    )


def test_lazy_creation_with_dirty_real_file_keeps_base_content(project: Path) -> None:
    """创建时真实工作区已有未提交改动：影子要从真实仓库读它，base commit 不能把它删掉。"""
    (project / "src" / "app.py").write_text("print('dirty')\n", encoding="utf-8")
    _create(project)
    status = asyncio.run(manager.status(project, "lz"))
    assert status["changes"]["modified"] == 0
    # diff_file 的基线来自 base commit：若创建时把它从 base 树里 force-remove 了，
    # 这里会显示成"整文件新增"。
    assert manager.diff_file(project, "lz", "src/app.py")["diff"] == ""


def test_lazy_creation_does_not_copy_tracked(project: Path) -> None:
    worktree = _create(project)
    meta = manager.load_meta("lz")
    assert meta and meta["mode"] == lazy.MODE_LAZY
    # tracked 文件不在影子目录里 —— 这就是省下来的复制
    assert not (worktree / "src" / "app.py").exists()
    assert (project / "src" / "app.py").exists()
    # 但清单是完整的（否则 diff 会把整树报成删除）
    status = asyncio.run(manager.status(project, "lz"))
    assert status["mode"] == lazy.MODE_LAZY
    assert status["changes"]["deleted"] == 0
    assert status["changes"]["modified"] == 0


def test_status_sees_shadow_edit_without_copying_others(project: Path) -> None:
    worktree = _create(project)
    (worktree / "src").mkdir(parents=True, exist_ok=True)
    (worktree / "src" / "app.py").write_text("print('changed')\n", encoding="utf-8")
    status = asyncio.run(manager.status(project, "lz"))
    assert status["changes"]["modified"] == 1
    assert status["change_list"][0]["path"] == "src/app.py"


def test_apply_writes_only_the_changed_file(project: Path) -> None:
    """懒模式下 apply 只搬改动文件：未物化的那些在真实仓库里本来就对。"""
    worktree = _create(project)
    (worktree / "src").mkdir(parents=True, exist_ok=True)
    (worktree / "src" / "app.py").write_text("print('changed')\n", encoding="utf-8")
    result = asyncio.run(manager.apply_shadow(project, "lz", skip_checkpoint=True))
    assert result["ok"] is True, result
    assert (project / "src" / "app.py").read_text(encoding="utf-8") == "print('changed')\n"
    # README 从未复制，也不该被"写回"成空
    assert (project / "README.md").read_text(encoding="utf-8") == "# proj\n"


def test_materialize_all_flips_mode_and_copies(project: Path) -> None:
    worktree = _create(project)
    result = manager.materialize_all(project, "lz")
    assert result["ok"] is True
    assert result["mode"] == lazy.MODE_FULL
    assert (worktree / "src" / "app.py").exists()
    assert (worktree / "README.md").exists()
    assert manager.load_meta("lz")["mode"] == lazy.MODE_FULL
    # 转 full 后不能把每个文件都报成 modified（未哈希基线必须已被真实 sha256 替换）。
    status = asyncio.run(manager.status(project, "lz"))
    assert status["changes"]["modified"] == 0
    assert status["changes"]["deleted"] == 0


def test_status_disk_bytes_matches_usage_in_lazy_mode(project: Path) -> None:
    """懒模式下 size_bytes 与 disk_bytes 必须是两个口径，且只有后者等于磁盘占用。

    懒模式不复制 tracked 文件，所以 manifest 的 size_bytes 是"逻辑大小"（含未落盘条目），
    而 disk_bytes 才是真实占用。两者混用时同一个影子在 ShadowBar 与管理页显示不同占用，
    且 over_quota 会误判。
    """
    # 放大 tracked 内容：影子自身还有 meta.json / manifest.json / journal 的开销，
    # 内容太小时元数据反而更大，那就测不出"未物化 ⇒ 逻辑大小 > 磁盘占用"这个关系。
    (project / "big.bin").write_bytes(b"x" * (256 * 1024))
    _git(project, "add", "big.bin")
    _git(project, "commit", "-q", "-m", "big")
    _create(project)
    status = asyncio.run(manager.status(project, "lz"))
    usage = manager.usage("lz")
    assert status["mode"] == lazy.MODE_LAZY
    # disk_bytes 与 usage()/list_shadows()/全局配额同源：必须是同一个数。
    assert status["disk_bytes"] == usage["size_bytes"]
    # 懒模式未物化：逻辑大小 > 磁盘占用（tracked 内容都没落盘）。
    assert status["size_bytes"] > status["disk_bytes"]
    # 配额判定走磁盘口径，不能拿逻辑大小误报。
    assert status["over_quota"] is False


def test_status_disk_bytes_equals_size_after_materialize(project: Path) -> None:
    """物化成 full 之后，两个口径只应差影子自身的元数据开销。"""
    _create(project)
    manager.materialize_all(project, "lz")
    status = asyncio.run(manager.status(project, "lz"))
    assert status["mode"] == lazy.MODE_FULL
    assert status["disk_bytes"] == manager.usage("lz")["size_bytes"]
    # 磁盘口径含 meta.json/manifest.json/journal，所以只会**略大于**内容口径。
    assert status["disk_bytes"] >= status["size_bytes"]
    assert status["disk_bytes"] - status["size_bytes"] < 64 * 1024


def test_over_quota_uses_disk_not_manifest_size(
    project: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    """配额处在逻辑大小与磁盘占用之间时，懒影子不该被判超配额。"""
    _create(project)
    status = asyncio.run(manager.status(project, "lz"))
    # 把配额卡在磁盘占用之上、逻辑大小之下：只有按 manifest 判才会报超。
    monkeypatch.setattr(manager, "quota_bytes", lambda: status["disk_bytes"] + 1)
    roomy = asyncio.run(manager.status(project, "lz"))
    assert roomy["over_quota"] is False
    monkeypatch.setattr(manager, "quota_bytes", lambda: max(0, status["disk_bytes"] - 1))
    tight = asyncio.run(manager.status(project, "lz"))
    assert tight["over_quota"] is True


def test_shell_denied_while_lazy(project: Path) -> None:
    """外部命令看不到未物化文件：明确拒绝，而不是让构建假失败。"""
    from app.tools import context as tool_context

    _create(project)
    token = tool_context._current_context.set(
        {"shadow_root": str(manager.shadow_worktree("lz")), "project_id": "lz"}
    )
    try:
        reason = lazy.shell_denial()
        assert reason and "shadow_lazy_shell" in reason
        # 物化之后放行
        manager.materialize_all(project, "lz")
        assert lazy.shell_denial() is None
    finally:
        tool_context._current_context.reset(token)


def test_shell_allowed_when_full_mode(project: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setenv("CHIRON_SHADOW_LAZY", "0")
    from app.tools import context as tool_context

    _create(project)
    token = tool_context._current_context.set(
        {"shadow_root": str(manager.shadow_worktree("lz")), "project_id": "lz"}
    )
    try:
        assert lazy.shell_denial() is None
    finally:
        tool_context._current_context.reset(token)
