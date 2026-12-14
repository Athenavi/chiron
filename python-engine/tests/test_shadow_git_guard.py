"""影子 git 护栏：破坏性 subcommand 与（isolated 下）历史/配置读取。

影子是 ``git worktree``，``.git`` 指向**真实仓库**。因此"影子只影响工作区"只对文件
成立，对 git 元数据不成立 —— 这组用例钉住那条边界：

* 破坏性操作（``worktree`` / ``gc`` / ``branch -D`` / ``tag -d`` / ``checkout`` …）
  在任何凭证策略下都拦；
* ``credential=isolated`` 下再拦"能读到已提交密钥"的读取（``show`` / ``cat-file`` /
  ``config`` / 带 ``-p`` 的 ``log`` / 指向历史提交的 ``diff``）；
* 不在影子里 ⇒ 全部放行（这是普通模式，不是本护栏的管辖范围）。
"""

from __future__ import annotations

import pytest

from app.shadow.git_guard import shadow_active, shadow_git_denial, split_subcommand
from app.tools.context import set_tool_context


@pytest.fixture(autouse=True)
def _shadow_off_after():
    yield
    set_tool_context(project_root="", shadow_root="", workspace_mode="none")


def _in_shadow(tmp_path, *, workspace_mode: str = "shadow") -> None:
    shadow = tmp_path / "shadow"
    shadow.mkdir(exist_ok=True)
    set_tool_context(shadow_root=str(shadow), workspace_mode=workspace_mode)


def test_split_subcommand_skips_global_options() -> None:
    assert split_subcommand(["status", "--porcelain"]) == ("status", ["--porcelain"])
    assert split_subcommand(["-C", "repo", "branch", "-D", "x"]) == ("branch", ["-D", "x"])
    assert split_subcommand(["-c", "user.name=x", "commit", "-m", "m"]) == ("commit", ["-m", "m"])
    assert split_subcommand([]) == ("", [])
    assert split_subcommand(["--version"]) == ("", [])


def test_guard_is_noop_outside_shadow(tmp_path) -> None:
    set_tool_context(shadow_root="", workspace_mode="none")
    assert shadow_active() is False
    # 普通模式：这些都是日常操作，不该被影子护栏拦
    assert shadow_git_denial(["worktree", "add", "/tmp/x"]) is None
    assert shadow_git_denial(["gc", "--prune=now"], isolated_credentials=True) is None


def test_shadow_blocks_destructive_subcommands(tmp_path) -> None:
    _in_shadow(tmp_path)
    assert shadow_active() is True
    for argv in (
        ["worktree", "add", "../w2"],
        ["worktree", "remove", "--force", "../w2"],
        ["gc", "--prune=now"],
        ["prune"],
        ["repack", "-ad"],
        ["checkout", "main"],
        ["switch", "release"],
        ["reset", "--hard"],
        ["update-ref", "refs/heads/main", "HEAD"],
        ["stash", "push"],
    ):
        denial = shadow_git_denial(argv)
        assert denial is not None, argv
        assert "shadow_git_denied" in denial


def test_shadow_blocks_destructive_flags(tmp_path) -> None:
    _in_shadow(tmp_path)
    for argv in (
        ["branch", "-D", "feature"],
        ["branch", "--delete", "feature"],
        ["tag", "-d", "v1"],
        ["remote", "set-url", "origin", "https://x/y.git"],
    ):
        assert shadow_git_denial(argv) is not None, argv
    # 只读的列表形式必须放行，否则影子里的 git 工具全废
    assert shadow_git_denial(["branch"]) is None
    assert shadow_git_denial(["branch", "-a"]) is None
    assert shadow_git_denial(["tag", "-l"]) is None
    assert shadow_git_denial(["remote", "-v"]) is None


def test_isolated_credentials_block_history_and_config(tmp_path) -> None:
    _in_shadow(tmp_path)
    for argv in (
        ["show", "HEAD:.env"],
        ["cat-file", "-p", "HEAD"],
        ["config", "--list"],
        ["reflog"],
        ["log", "-p"],
        ["log", "--patch", "-3"],
        ["diff", "HEAD~3", "HEAD"],
        ["diff", "abc1234..def5678"],
    ):
        denial = shadow_git_denial(argv, isolated_credentials=True)
        assert denial is not None, argv
        # 至少要说清"这是凭证策略拦的、怎么恢复"，否则用户只能猜
        assert "shadow_git_denied" in denial
        assert "standard" in denial


def test_isolated_credentials_allow_plain_queries(tmp_path) -> None:
    _in_shadow(tmp_path)
    # 不带 patch / 不含历史引用的查询不该被拦：强度要刚好够挡住密钥
    assert shadow_git_denial(["status", "--porcelain"], isolated_credentials=True) is None
    assert shadow_git_denial(["log", "--oneline", "-10"], isolated_credentials=True) is None
    assert shadow_git_denial(["diff"], isolated_credentials=True) is None


def test_standard_credentials_allow_history_reads(tmp_path) -> None:
    _in_shadow(tmp_path)
    # standard 下用户本来就允许 Agent 看真实 `.env`，读历史没有新增暴露面
    assert shadow_git_denial(["show", "HEAD:.env"], isolated_credentials=False) is None
    assert shadow_git_denial(["config", "--list"], isolated_credentials=False) is None


def test_isolated_flag_is_read_from_session_policy(tmp_path) -> None:
    """不显式传参时按会话策略判定（工具热路径就是这么调的）。"""
    from app.isolation_policy import set_policy_context

    _in_shadow(tmp_path)
    set_policy_context({"network": "default", "credentials": "isolated"})
    try:
        assert shadow_git_denial(["show", "HEAD:.env"]) is not None
    finally:
        set_policy_context(None)
