"""懒拷贝的**读穿透**（后端层）：这是"零复制还能读"的关键一环。

三条契约（都在 `LocalWorkspaceBackend` 上验证，因为它是文件工具的唯一入口）：
1. 未物化的文件**读得到**，且内容等于真实仓库那份；
2. 目录枚举 / glob / grep 看到「影子 ∪ 真实」的并集（否则 Agent 会以为仓库是空的）；
3. 写入落影子（不碰真实项目），`status()` 能看见这条改动。
"""

from __future__ import annotations

import asyncio
import subprocess
from pathlib import Path

import pytest

from app.backends.local import LocalWorkspaceBackend
from app.isolation_policy import CredentialPolicy
from app.shadow import manager
from app.tools import context as tool_context


def _git(cwd: Path, *args: str) -> None:
    subprocess.run(["git", "-C", str(cwd), *args], check=True, capture_output=True)


@pytest.fixture()
def shadow(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> Path:
    root = tmp_path / "proj"
    (root / "src").mkdir(parents=True)
    _git(root, "init", "-q")
    _git(root, "config", "user.name", "T")
    _git(root, "config", "user.email", "t@example.com")
    (root / "src" / "app.py").write_text("print('base')\n", encoding="utf-8")
    (root / "src" / "util.py").write_text("VALUE = 42\n", encoding="utf-8")
    (root / "README.md").write_text("# proj\n", encoding="utf-8")
    _git(root, "add", ".")
    _git(root, "commit", "-q", "-m", "init")
    monkeypatch.setenv("CHIRON_SHADOW_ROOT", str(tmp_path / "shadows"))
    monkeypatch.setenv("CHIRON_SHADOW_LAZY", "1")
    worktree = asyncio.run(
        manager.ensure_shadow(root, "rt", credential_policy=CredentialPolicy.STANDARD)
    )
    token = tool_context._current_context.set(
        {"shadow_root": str(worktree), "project_id": "rt", "workspace_root": str(worktree)}
    )
    try:
        yield worktree
    finally:
        tool_context._current_context.reset(token)
        manager._turn_owner.clear()


def test_read_unmaterialized_file_pierces_to_real(shadow: Path) -> None:
    backend = LocalWorkspaceBackend()
    assert not (shadow / "src" / "app.py").exists()  # 懒模式：没复制
    result = asyncio.run(backend.read("src/app.py", limit=0))
    assert result.error is None
    assert result.content == "print('base')\n"


def test_stat_unmaterialized_file(shadow: Path) -> None:
    backend = LocalWorkspaceBackend()
    info = asyncio.run(backend.stat("README.md"))
    assert info is not None and info.is_file


def test_ls_shows_union(shadow: Path) -> None:
    """目录里大部分文件没物化：只列影子会让 Agent 看到"空仓库"。"""
    backend = LocalWorkspaceBackend()
    entries = asyncio.run(backend.ls("src")).entries
    names = {Path(item).name for item in entries}
    assert {"app.py", "util.py"} <= names


def test_glob_shows_union(shadow: Path) -> None:
    backend = LocalWorkspaceBackend()
    paths = asyncio.run(backend.glob("*.py", path="src")).paths
    names = {Path(item).name for item in paths}
    assert {"app.py", "util.py"} <= names


def test_grep_searches_unmaterialized(shadow: Path) -> None:
    backend = LocalWorkspaceBackend()
    result = asyncio.run(backend.grep(r"VALUE\s*=\s*42", path="."))
    assert result.error is None
    assert any(Path(match.path).name == "util.py" for match in result.matches)


def test_write_lands_in_shadow_only(shadow: Path) -> None:
    backend = LocalWorkspaceBackend()
    asyncio.run(backend.write("src/app.py", "print('shadow')\n"))
    assert (shadow / "src" / "app.py").read_text(encoding="utf-8") == "print('shadow')\n"
    real = Path(manager.load_meta("rt")["real_root"])  # type: ignore[index]
    assert (real / "src" / "app.py").read_text(encoding="utf-8") == "print('base')\n"
    status = asyncio.run(manager.status(real, "rt"))
    assert status["changes"]["modified"] == 1


def test_templates_are_readable_in_isolated_mode(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    """`.env.example` 是模板不是密钥：isolated 下也必须能读（否则 Agent 改不了样板）。

    这里必须自己设影子根：不设就会落到**真实沙箱目录**，既污染开发机，也会因为
    上一轮遗留的同名影子 meta 而与当前项目根不匹配（`shadow belongs to a different
    project root`）—— 测试之间的隔离要自己负责，不能靠运气。
    """
    root = tmp_path / "proj2"
    root.mkdir()
    _git(root, "init", "-q")
    _git(root, "config", "user.name", "T")
    _git(root, "config", "user.email", "t@example.com")
    (root / ".env.example").write_text("TOKEN=\n", encoding="utf-8")
    (root / ".env").write_text("TOKEN=real\n", encoding="utf-8")
    _git(root, "add", ".env.example")
    _git(root, "commit", "-q", "-m", "init")
    monkeypatch.setenv("CHIRON_SHADOW_ROOT", str(tmp_path / "shadows-iso"))
    monkeypatch.setenv("CHIRON_SHADOW_LAZY", "1")
    worktree = asyncio.run(
        manager.ensure_shadow(root, "iso", credential_policy=CredentialPolicy.ISOLATED)
    )
    token = tool_context._current_context.set(
        {"shadow_root": str(worktree), "project_id": "iso", "workspace_root": str(worktree)}
    )
    try:
        backend = LocalWorkspaceBackend()
        template = asyncio.run(backend.read(".env.example", limit=0))
        assert template.content == "TOKEN=\n"
        secret = asyncio.run(backend.read(".env", limit=0))
        # 密钥仍按 isolated 处理：内容不是真实值
        assert "real" not in (secret.content or "")
    finally:
        tool_context._current_context.reset(token)
        manager._turn_owner.clear()
