"""T0 安全收尾的三条契约。

1. **密钥口径统一**：`is_secret_path` 与检查点侧 `SECRET_GLOBS` 必须给出同一答案
   （早先 `*.env` 只在检查点侧被排除，于是 `prod.env` 在 isolated 下既不脱敏、
   也允许写回真实项目）；
2. **模板不算密钥**：`.env.example` 这类样板必须可读可改，否则 Agent 连模板都动不了，
   而 `git add -A` 的拦截会因为仓库里有个模板就整条命令被拒；
3. **shell 层 `git add -A` 不把密钥写进对象库**：`git add` 之后即使不提交，
   blob 也已经落在 `.git` 里，`git cat-file` 就能读出来。
"""

from __future__ import annotations

import subprocess
from pathlib import Path

import pytest

from app.agent.git_checkpoint import SECRET_GLOBS
from app.isolation_policy import is_secret_path
from app.shadow.git_guard import stages_whole_tree
from app.tools.sandbox import check_command_text


@pytest.mark.parametrize(
    "path",
    [
        ".env",
        ".env.local",
        ".env.production",
        "prod.env",
        "secrets.env",
        ".npmrc",
        ".netrc",
        "credentials",
        "credentials.json",
        "id_rsa",
        "id_ed25519.pub",
        "certs/server.pem",
        "certs/server.key",
        "store.p12",
        "app.jks",
        ".ssh/config",
        ".aws/credentials",
        ".gnupg/pubring.kbx",
        "vault.kdbx",
    ],
)
def test_secret_predicate_covers_checkpoint_globs(path: str) -> None:
    """两个判定必须一致：检查点排除的文件，影子也必须脱敏/禁写。"""
    assert is_secret_path(path) is True, path
    # 至少有一条 SECRET_GLOBS 能匹配（证明两侧口径没有分叉）
    from fnmatch import fnmatch

    assert any(fnmatch(path, glob) or fnmatch(Path(path).name, glob) for glob in SECRET_GLOBS), path


@pytest.mark.parametrize(
    "path", [".env.example", ".env.sample", ".env.template", ".env.dist", "src/app.py", "README.md"]
)
def test_templates_are_not_secrets(path: str) -> None:
    assert is_secret_path(path) is False, path


@pytest.mark.parametrize(
    ("argv", "expected"),
    [
        (["add", "-A"], True),
        (["add", "--all"], True),
        (["add", "."], True),
        (["add", ":/"], True),
        (["add", "-Av"], True),
        (["-C", "/tmp", "add", "-A"], True),
        (["add", "--", "."], True),
        (["add", "src/app.py"], False),
        (["add", "-p"], False),
        (["commit", "-a"], False),
        (["status"], False),
    ],
)
def test_stages_whole_tree(argv: list[str], expected: bool) -> None:
    assert stages_whole_tree(argv) is expected


@pytest.fixture()
def repo(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> Path:
    root = tmp_path / "repo"
    root.mkdir()
    for args in (
        ("init", "-q"),
        ("config", "user.name", "T"),
        ("config", "user.email", "t@example.com"),
    ):
        subprocess.run(["git", "-C", str(root), *args], check=True, capture_output=True)
    (root / "app.py").write_text("print(1)\n", encoding="utf-8")
    subprocess.run(["git", "-C", str(root), "add", "app.py"], check=True, capture_output=True)
    subprocess.run(
        ["git", "-C", str(root), "commit", "-q", "-m", "init"], check=True, capture_output=True
    )
    monkeypatch.setattr("app.tools.sandbox.workspace_dir", lambda: str(root))
    return root


def test_whole_tree_add_blocked_when_secrets_untracked(repo: Path) -> None:
    """`git add -A` 会把未跟踪的 `prod.env` 写进对象库 ⇒ 拒绝，并给替代做法。"""
    (repo / "prod.env").write_text("TOKEN=real\n", encoding="utf-8")
    reason = check_command_text("git add -A")
    assert reason and "prod.env" in reason
    assert "git add <文件>" in reason


def test_whole_tree_add_allowed_when_only_templates(repo: Path) -> None:
    """只有模板时不该拦：`.env.example` 不含真实值，拦它只会制造误报。"""
    (repo / ".env.example").write_text("TOKEN=\n", encoding="utf-8")
    assert check_command_text("git add -A") is None


def test_explicit_path_add_allowed(repo: Path) -> None:
    (repo / "prod.env").write_text("TOKEN=real\n", encoding="utf-8")
    assert check_command_text("git add prod.env") is None


def test_ignored_secrets_do_not_block(repo: Path) -> None:
    """被 .gitignore 忽略的密钥不会被 `add -A` 收进去 ⇒ 不拦（也避免昂贵的 ignored 枚举）。"""
    (repo / ".gitignore").write_text("*.env\n", encoding="utf-8")
    (repo / "prod.env").write_text("TOKEN=real\n", encoding="utf-8")
    assert check_command_text("git add -A") is None
