"""影子模式下的 git 子命令护栏。

## 为什么需要这一层

影子是 ``git worktree``，它的 ``.git`` 只是指向**真实仓库** ``.git/worktrees/<name>``
的小文件。也就是说：对象库、refs、仓库配置、hooks 全都是**用户真实仓库的**。
于是"影子只影响工作区"这句话只对**文件**成立，对 git 元数据不成立：

* ``git branch -D`` / ``git tag -d`` / ``git gc`` / ``git worktree add`` 会改真实仓库；
* ``git checkout <branch>`` 之后 apply 的内容可能来自另一个分支的上下文；
* ``credential=isolated`` 下 ``git show HEAD:.env`` / ``git log -p`` / ``git config -l``
  能读到**已提交**的密钥或带 token 的 remote URL —— 影子遮住了工作区的 ``.env``，
  遮不住对象库。这是"项目密钥脱敏"最容易漏的一侧。

## 分成两层，理由不同

1. **破坏性 subcommand**：任何 credential 策略下都拦 —— 它伤的是用户仓库的元数据；
2. **对象/配置读取**：只在 ``credential=isolated`` 下拦 —— 那里读得到脱敏没覆盖的密钥。
   换成 ``standard`` 就不用管：那时用户本来就允许 Agent 看真实 ``.env``。

## 边界（必须说清）

这是**策略级**护栏，不是 git 的能力边界：它只覆盖引擎自己的 git 入口
（``git_*`` 工具 / ``shell_exec`` / 持久 shell / 后台命令）。能绕过命令白名单的
进程仍可直接 ``git`` 读对象库 —— 彻底的做法是 shadow-local clone（P2，见
``tmp/shadow.md`` 里的影子缺口清单）。
"""

from __future__ import annotations

from app.tools.context import get_tool_context

#: 全局选项：吃一个值（`git -C dir status` 的 `dir` 不能被当成子命令）。
_VALUE_OPTIONS: frozenset[str] = frozenset(
    {
        "-C",
        "-c",
        "--git-dir",
        "--work-tree",
        "--namespace",
        "--exec-path",
        "--config",
        "--config-env",
        "--super-prefix",
        "--upload-pack",
        "--receive-pack",
    }
)

#: 无条件拦截的 subcommand（伤真实仓库的 refs / 对象库 / worktree 元数据）。
_DESTRUCTIVE: dict[str, str] = {
    "worktree": "影子本身就是一个 linked worktree，增删 worktree 会改真实仓库的 .git/worktrees",
    "gc": "会重写真实仓库的对象库，并可能回收影子正在引用的对象",
    "prune": "会删除真实仓库的对象/refs 记录",
    "repack": "会重写真实仓库的对象库",
    "filter-branch": "会重写真实仓库历史",
    "update-ref": "会直接改真实仓库的 refs",
    "symbolic-ref": "会改 HEAD/refs 指向",
    "checkout": "切换分支后 apply 的内容可能来自另一个分支的上下文",
    "switch": "切换分支后 apply 的内容可能来自另一个分支的上下文",
    "reset": "会移动影子 HEAD 并丢弃工作区状态，apply 的基准随之失效",
    "stash": "stash 写的是真实仓库共享的 refs/stash",
    "submodule": "子模块操作会改真实仓库的工作区与配置",
    "clean": "会删掉影子里的未跟踪文件（含密钥占位），使 base manifest 与磁盘脱节",
}

#: 带危险参数的 subcommand：``(subcommand, 命中的参数集, 原因)``。
_DESTRUCTIVE_FLAGS: tuple[tuple[str, frozenset[str], str], ...] = (
    (
        "branch",
        frozenset({"-d", "-D", "-m", "-M", "-c", "-C", "--delete", "--move", "--copy", "--force"}),
        "会改真实仓库的分支 refs",
    ),
    (
        "tag",
        frozenset({"-d", "--delete", "-f", "--force", "-a", "-s", "-u"}),
        "会改真实仓库的 tag refs",
    ),
    (
        "remote",
        frozenset({"add", "remove", "rm", "set-url", "rename", "prune", "set-head"}),
        "会改真实仓库的 remote 配置（含凭据 URL）",
    ),
)

#: ``credential=isolated`` 下拦截的 subcommand：它们能读到**已提交**的内容或仓库配置。
_CREDENTIAL_SENSITIVE: dict[str, str] = {
    "show": "能直接读历史里的 blob（`git show HEAD:.env` 绕过影子里的占位文件）",
    "cat-file": "能直接读对象库里的历史内容",
    "config": "能读到仓库配置（remote URL 里可能带 token）",
    "reflog": "能读到历史操作与提交内容",
}

#: 会让 log/diff 输出**文件内容**的参数。
_PATCH_FLAGS: frozenset[str] = frozenset(
    {
        "-p",
        "--patch",
        "-u",
        "--full-diff",
        "--binary",
        "--word-diff",
        "-U",
    }
)

#: 看起来像"提交范围/历史引用"的参数标记。
_REVISION_MARKERS: tuple[str, ...] = ("~", "^", "..", "@{")

_PREFIX = "shadow_git_denied: "


def shadow_active() -> bool:
    """当前回合是否在影子里执行（runtime 注入 ``shadow_root``/``workspace_mode``）。"""
    raw = get_tool_context("shadow_root")
    if raw and str(raw).strip():
        return True
    mode = str(get_tool_context("workspace_mode") or "").strip().lower()
    return mode == "shadow"


def split_subcommand(argv: list[str]) -> tuple[str, list[str]]:
    """剥掉全局选项，返回 ``(subcommand, 子命令参数)``；没有子命令时返回 ``("", [])``。"""
    index = 0
    items = list(argv)
    while index < len(items):
        token = items[index]
        if token == "--":
            index += 1
            break
        if token.startswith("-"):
            if token in _VALUE_OPTIONS:
                index += 2
                continue
            # `-C=dir` / `--git-dir=...` 这类紧贴写法：整体跳过，不吞下一个 token
            index += 1
            continue
        return token, items[index + 1 :]
    if index < len(items):
        return items[index], items[index + 1 :]
    return "", []


def _looks_like_revision(arg: str) -> bool:
    if any(marker in arg for marker in _REVISION_MARKERS):
        return True
    stripped = arg.strip()
    return len(stripped) >= 7 and all(ch in "0123456789abcdefABCDEF" for ch in stripped)


def _denial_text(hit: str, reason: str) -> str:
    return (
        f"{_PREFIX}`git {hit}` is not allowed inside a shadow workspace — {reason}. "
        "影子共享真实仓库的 .git，请改用文件工具或直接修改工作区文件；"
        "需要这类操作时请在真实项目里自行执行"
    )


def _destructive_reason(subcommand: str, args: list[str]) -> str | None:
    reason = _DESTRUCTIVE.get(subcommand)
    if reason:
        return _denial_text(subcommand, reason)
    for name, flags, flag_reason in _DESTRUCTIVE_FLAGS:
        if subcommand != name:
            continue
        for arg in args:
            if arg in flags or any(
                arg.startswith(flag + "=") for flag in flags if len(flag) > 2
            ):
                return _denial_text(f"{subcommand} {arg}", flag_reason)
    return None


def _credential_reason(subcommand: str, args: list[str]) -> str | None:
    reason = _CREDENTIAL_SENSITIVE.get(subcommand)
    if reason:
        return (
            f"{_PREFIX}`git {subcommand}` is blocked while credential policy is isolated — "
            f"{reason}. 切换会话凭证策略为 standard 才能读仓库历史/配置"
        )
    if subcommand in {"log", "diff"}:
        for arg in args:
            if arg in _PATCH_FLAGS or arg.startswith(("--patch", "--word-diff", "-U")):
                return (
                    f"{_PREFIX}`git {subcommand} {arg}` can print committed file content, "
                    "which bypasses the redacted secret files in the shadow. "
                    "切换会话凭证策略为 standard 才能读仓库历史/配置"
                )
            if _looks_like_revision(arg):
                return (
                    f"{_PREFIX}`git {subcommand} {arg}` targets a historical commit whose blob "
                    "may still contain real secrets. "
                    "切换会话凭证策略为 standard 才能读仓库历史/配置"
                )
    return None


def shadow_git_denial(
    argv: list[str], *, isolated_credentials: bool | None = None
) -> str | None:
    """影子里的 git 准入判定；``None`` = 放行。

    ``isolated_credentials`` 留空时按当前会话策略判定；显式传入便于单测断言
    （测试不必为了一个判定去构造 contextvar + 影子目录）。
    """
    if not argv or not shadow_active():
        return None
    if isolated_credentials is None:
        from app.isolation_policy import policy_from_context

        isolated_credentials = policy_from_context().isolated_credentials
    subcommand, rest = split_subcommand(argv)
    if not subcommand:
        return None
    blocked = _destructive_reason(subcommand, rest)
    if blocked:
        return blocked
    if isolated_credentials:
        return _credential_reason(subcommand, rest)
    return None


#: 会把"整个工作树"加进索引的 `git add` 形式。用它们时无法逐个确认被加入的路径，
#: 于是密钥文件会**静默进对象库**（`git add` 之后即使不提交，blob 也已经写进 `.git`）。
WHOLE_TREE_ADD_FLAGS = frozenset({"-A", "--all", "--no-ignore-removal", ":/"})


def stages_whole_tree(argv: list[str]) -> bool:
    """``git add`` 是否会整树暂存（``-A`` / ``--all`` / ``.`` / ``:/``）。纯 argv 判定。"""
    subcommand, rest = split_subcommand(argv)
    if subcommand != "add":
        return False
    for token in rest:
        if token == "--":
            continue
        if token in WHOLE_TREE_ADD_FLAGS or token == ".":
            return True
        # 合并短选项（`-Av`）同样会整树暂存。
        if token.startswith("-") and not token.startswith("--") and "A" in token[1:]:
            return True
    return False
