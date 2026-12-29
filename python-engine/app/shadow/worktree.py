"""用影子私有 git 目录把真实项目投影成影子目录。

为什么不是全量复制：本机实测 1.6GB ``node_modules`` 用 robocopy 要 56s，而
88MB tracked 源码逐字节复制不到 1s。对象库仍复用真实仓库的历史：影子自己的
``gitdir`` 通过 ``objects/info/alternates`` 只读引用 ``<real>/.git/objects``，
但索引 / HEAD / refs / 锁文件全部在影子私有 ``gitdir`` 内。

此前用的是 ``git worktree add``，影子 ``.git`` 指向
``<real>/.git/worktrees/...``，于是影子里任何写 git 的操作（``git commit`` 的
``index.lock`` 等）都落在**真实仓库的 .git 里** —— 在低完整性 ``low_il`` 隔离下
真实仓库不可写，表现为 ``index.lock: Permission denied``；同时也会污染真实仓库的
worktree 元数据。改为私有 gitdir 后，影子内 git 操作只写影子沙箱目录。

创建步骤（顺序有意为之）：

1. ``git init --separate-git-dir <shadow gitdir>``（worktree 里的 ``.git`` 只是
   指向影子私有 gitdir 的文件）；
2. 写 ``<gitdir>/objects/info/alternates`` 指向真实仓库对象库；
3. ``git read-tree <anchor>`` 填索引，并 ``update-ref --no-deref HEAD <anchor>``
   把 HEAD 指向锚点提交；
4. 按真实工作区**逐字节**复制 tracked 文件（避免 autocrlf 把 LF 变 CRLF）；
5. 复制 untracked 非 ignore 文件；
6. 选择性复制小型 ignored 配置（``.env`` 等）；
7. 用 tracked 的当前状态做一个 base commit，让 Agent 看到一个“干净的起点”。

``credential=isolated`` 时，密钥文件只写脱敏占位，真实值不进入影子。
"""

from __future__ import annotations

import logging
import os
import re
import shutil
import subprocess
from collections.abc import Callable, Iterable
from pathlib import Path
from typing import Any

from app.isolation_policy import CredentialPolicy, is_secret_path
from app.shadow import manifest as mf
from app.shadow.paths import shadow_manifest_path

logger = logging.getLogger(__name__)

UNTRACKED_MAX_BYTES = 64 * 1024 * 1024

#: tracked 文件的单文件上限。与 untracked 同值，但**必须存在**：此前 tracked 完全
#: 没有 per-file 判定，一个 128 MB 的模型权重会被计入配额估算，超限时整项目
#: `ShadowError`（实测 "needs about 128 MB but the per-project quota is 100 MB"），
#: 而同样大小的 untracked 文件只是被跳过、影子照常可用。用户看到"空间不足"，
#: 真正的原因是一个文件太大 —— 报错不指向真因。
TRACKED_MAX_BYTES = 64 * 1024 * 1024


def oversize_reason(rel: str, size: int, *, tracked: bool = False) -> str | None:
    """该路径是否会因**体积超限**而不会被复制；`None` 表示会复制。

    创建前的体积预估（``manager.estimate_breakdown``）必须用**同一个判定**。两者不一致时，
    配额会按"其实根本不会被复制的字节"去拒绝创建 —— 实测一个 100 MB 的 untracked
    文件让懒模式估算虚高到 100 MB（真实落盘 0.1 MB），用户看到的是"空间不足"，而
    那个文件压根不会进影子。

    ``tracked`` 决定用哪个上限。两个上限当前同值，但分开保留：tracked 文件是用户
    仓库里**有版本**的内容，跳过它比跳过 untracked 更应该被显式告知（`record_skip`
    会把它记进 `skipped_paths`，前端 ShadowBar 因此能显示"这个文件没进影子"）。
    """
    if mf.is_ignored_config_name(rel):
        too_large = size > mf.IGNORED_CONFIG_MAX_BYTES
        return "ignored_config_too_large" if too_large else None
    limit = TRACKED_MAX_BYTES if tracked else UNTRACKED_MAX_BYTES
    if size <= limit:
        return None
    return "tracked_too_large" if tracked else "untracked_too_large"


#: meta 里最多记多少条被跳过的路径。超出部分只计数（`skipped_total`），不记路径 ——
#: node_modules 级别的跳过可能有几十万条，全塞进 meta.json 会让它变成几 MB，
#: 而每次 `load_meta()` 都要读它。
MAX_SKIPPED_RECORDS = 200

#: 跳过原因 → 界面上的一句话。键与 `oversize_reason()` 的返回值保持一致。
SKIP_REASONS: dict[str, str] = {
    "tracked_too_large": "tracked file exceeds the shadow copy limit",
    "untracked_too_large": "untracked file exceeds the shadow copy limit",
    "ignored_config_too_large": "ignored config exceeds the shadow copy limit",
    "symlink_or_dir": "symlink or submodule is not expanded in a shadow",
    "unsafe_path": "path escapes the project root",
    "read_failed": "file could not be read while copying",
}

def record_skip(
    sink: list[dict[str, Any]] | None, rel: str, reason: str, size: int
) -> None:
    """记一条"没进影子"的文件；``sink`` 为空时什么都不做。

    为什么需要：此前这些文件只是 `skipped += 1`，用户和 Agent 都看不到影子缺了什么。
    Agent 在影子里读不到某个文件、构建因为缺文件失败时，唯一的线索就是这里。
    """
    if sink is None or len(sink) >= MAX_SKIPPED_RECORDS:
        return
    sink.append({"path": _norm(rel), "reason": reason, "size": size})

#: 不允许进入 base commit 的 secret pathspec（避免把明文写进用户 .git 对象库）。
_SECRET_EXCLUDES: tuple[str, ...] = (
    ":(exclude,glob)**/.env",
    ":(exclude,glob)**/.env.*",
    ":(exclude,glob)**/.npmrc",
    ":(exclude,glob)**/.netrc",
    ":(exclude,glob)**/.ssh/**",
    ":(exclude,glob)**/.aws/**",
    ":(exclude,glob)**/.gnupg/**",
    ":(exclude,glob)**/id_rsa*",
    ":(exclude,glob)**/id_ed25519*",
    ":(exclude,glob)**/id_ecdsa*",
    ":(exclude,glob)**/id_dsa*",
    ":(exclude,glob)**/*.pem",
    ":(exclude,glob)**/*.key",
    ":(exclude,glob)**/*.p12",
    ":(exclude,glob)**/*.pfx",
)


class ShadowError(RuntimeError):
    """影子创建/操作失败；调用方按 fail-closed 处理。"""


#: 创建进度的回调签名：`(阶段名, 已完成, 总数)`。总数 0 表示该阶段没有计数。
ProgressFn = Callable[[str, int, int], None]
#: 取消判定：返回 True 时创建流程尽快收尾（在文件/阶段边界检查，不做强制中断）。
CancelFn = Callable[[], bool]


def _no_progress(_phase: str, _done: int, _total: int) -> None:
    return None


def _git_env() -> dict[str, str]:
    allow = {"PATH", "SYSTEMROOT", "WINDIR", "COMSPEC", "TEMP", "TMP"}
    env = {key: value for key, value in os.environ.items() if key in allow}
    env.update(
        {
            "GIT_CONFIG_NOSYSTEM": "1",
            "GIT_CONFIG_GLOBAL": os.devnull,
            "GIT_TERMINAL_PROMPT": "0",
            "GIT_OPTIONAL_LOCKS": "0",
            "GIT_LFS_SKIP_SMUDGE": "1",
            "GIT_ALLOW_PROTOCOL": "",
        }
    )
    if os.name == "nt":
        # Windows 长路径：影子根是
        # ``<sandbox>/{tenant}/{user}/shadows/{project_id}/worktree``，再叠上项目
        # 本来的相对路径，很容易越过 260。届时 `git worktree add` 直接报
        # ``error: could not create leading directories ...: Filename too long``
        # —— Python 侧看到的就是用户报告里的 ``FileNotFoundError [WinError 206]``。
        #
        # 系统开关 ``LongPathsEnabled`` 只解决 Win32 API 这一段，git 自己另有一道
        # `core.longpaths` 开关；而上面刚把 global/system 配置屏蔽掉（安全考虑），
        # 用户即便在全局设过也读不到。所以这里用**命令级配置**
        # （``GIT_CONFIG_COUNT`` 机制，git 2.31+）无条件注入：所有继承本 env 的
        # git 调用（含散落的 ``subprocess.run``）都生效，不必逐个调用点补 `-c`。
        env["GIT_CONFIG_COUNT"] = "1"
        env["GIT_CONFIG_KEY_0"] = "core.longpaths"
        env["GIT_CONFIG_VALUE_0"] = "true"
    return env


def _git(
    cwd: Path,
    *args: str,
    timeout: int = 120,
    check: bool = True,
    extra_config: tuple[tuple[str, str], ...] = (),
        extra_env: dict[str, str] | None = None,
) -> subprocess.CompletedProcess[bytes]:
    cmd = ["git", "-C", str(cwd)]
    for key, value in extra_config:
        cmd.extend(("-c", f"{key}={value}"))
    cmd.extend(args)
    env = _git_env()
    if extra_env:
        env.update(extra_env)
    proc = subprocess.run(
        cmd,
        cwd=str(cwd),
        env=env,
        capture_output=True,
        timeout=timeout,
    )
    if check and proc.returncode != 0:
        detail = proc.stderr.decode("utf-8", errors="replace").strip()
        raise ShadowError(f"git {' '.join(args)} failed: {detail or proc.returncode}")
    return proc


def repo_root(real_root: Path) -> Path:
    proc = _git(real_root, "rev-parse", "--show-toplevel", check=False)
    if proc.returncode != 0:
        raise ShadowError("project is not a git repository")
    raw = proc.stdout.decode("utf-8", errors="replace").strip()
    if not raw:
        raise ShadowError("git did not report a repository root")
    return Path(raw).resolve()


#: 影子私有 gitdir 在影子根目录下的固定名字（与 worktree 同级）。
_SHADOW_GITDIR_NAME = "gitdir"


def _real_git_common_dir(real_root: Path) -> Path:
    """真实仓库的公共 git 目录（普通仓库即 ``<real>/.git``）。"""
    proc = _git(real_root, "rev-parse", "--git-common-dir", check=False)
    if proc.returncode != 0:
        detail = proc.stderr.decode("utf-8", errors="replace").strip()
        raise ShadowError(f"cannot locate git common dir for shadow: {detail}")
    raw = proc.stdout.decode("utf-8", errors="replace").strip()
    if not raw:
        raise ShadowError("git did not report a git common dir")
    candidate = Path(raw)
    if not candidate.is_absolute():
        candidate = (real_root / candidate).resolve()
    return candidate


def _init_shadow_gitdir(real_root: Path, worktree: Path, shadow_gitdir: Path) -> None:
    """为影子初始化**私有** gitdir，并通过 alternates 只读复用真实对象库。

    关键点：不在真实仓库注册 linked worktree（那会把 index/HEAD/锁文件放进
    ``<real>/.git/worktrees/...``，低完整性隔离下写失败且污染真实仓库）。
    """
    if shadow_gitdir.exists():
        _rmtree(shadow_gitdir)
    shadow_gitdir.parent.mkdir(parents=True, exist_ok=True)
    init = _git(
        real_root,
        "init",
        "--quiet",
        f"--separate-git-dir={shadow_gitdir}",
        str(worktree),
        check=False,
    )
    if init.returncode != 0:
        detail = init.stderr.decode("utf-8", errors="replace").strip()
        raise ShadowError(f"git init for shadow gitdir failed: {detail}")

    real_git = _real_git_common_dir(real_root)
    real_objects = real_git / "objects"
    info = shadow_gitdir / "objects" / "info"
    try:
        info.mkdir(parents=True, exist_ok=True)
        # git alternates 一行一个路径；正斜杠形式在 Windows 上也可被 git 正确解析。
        # 必须显式 newline="\n"：Windows 默认把 \n 翻成 \r\n，git 会把行尾 \r 当成路径的一部分。
        (info / "alternates").write_text(
            real_objects.resolve().as_posix() + "\n",
            encoding="utf-8",
            newline="\n",
        )
    except OSError as exc:
        raise ShadowError(f"cannot write shadow alternates: {exc}") from exc

    # 私有 gitdir 的 config 是全新的，不会继承真实仓库的提交身份；原 linked
    # worktree 共享真实仓库 config，因此影子里 `git commit` 能用用户的 user.*。
    # 复制 local 身份保持既有行为（_git_env 屏蔽 global config，不复制就报
    # "unable to auto-detect email address"）。
    for key in ("user.name", "user.email"):
        proc = _git(real_root, "config", "--local", "--get", key, check=False)
        if proc.returncode != 0:
            continue
        value = proc.stdout.decode("utf-8", errors="replace").strip()
        if value:
            _git(worktree, "config", "--local", key, value, check=False)


def _gitdir_target_of(worktree: Path) -> Path | None:
    """解析 worktree/.git 文件里的 ``gitdir:`` 目标；不是文件/没有该行返回 None。"""
    git_file = worktree / ".git"
    try:
        if not git_file.is_file():
            return None
        text = git_file.read_text(encoding="utf-8", errors="replace").strip()
    except OSError:
        return None
    if not text.startswith("gitdir:"):
        return None
    raw = text[len("gitdir:"):].strip()
    if not raw:
        return None
    candidate = Path(raw)
    if not candidate.is_absolute():
        candidate = worktree / candidate
    try:
        return candidate.resolve()
    except OSError:
        return Path(os.path.abspath(candidate))


def is_legacy_worktree(worktree: Path) -> bool:
    """是否是旧式 linked worktree（``.git`` 指向真实仓库 ``.git/worktrees/...``）。"""
    target = _gitdir_target_of(worktree)
    if target is None:
        return False
    private = worktree.parent / _SHADOW_GITDIR_NAME
    try:
        return target != private.resolve()
    except OSError:
        return os.path.normcase(str(target)) != os.path.normcase(str(private))


def upgrade_legacy_worktree(real_root: Path, worktree: Path) -> bool:
    """把旧式 linked worktree 升级为私有 gitdir（就地，保留工作区与 HEAD/index）。

    升级后影子内写 git（commit 等）不再触碰真实仓库 ``.git``。返回是否执行了升级。
    """
    if not is_legacy_worktree(worktree):
        return False
    git_file = worktree / ".git"
    try:
        original_git_text = git_file.read_text(encoding="utf-8", errors="replace")
    except OSError as exc:
        raise ShadowError(f"cannot read legacy shadow .git file: {exc}") from exc
    legacy_dir = _gitdir_target_of(worktree)

    # 旧 worktree 解析后的 HEAD（detached sha 或分支 tip 的 sha）——新私有仓库里
    # refs 不一定存在，所以固定写成 detached sha。
    head_sha = ""
    head_proc = _git(worktree, "rev-parse", "HEAD", check=False)
    if head_proc.returncode == 0:
        head_sha = head_proc.stdout.decode("ascii", errors="replace").strip()

    try:
        git_file.unlink()
    except OSError as exc:
        raise ShadowError(f"cannot replace legacy shadow .git file: {exc}") from exc

    shadow_gitdir = worktree.parent / _SHADOW_GITDIR_NAME
    try:
        _init_shadow_gitdir(real_root, worktree, shadow_gitdir)
        if legacy_dir is not None and legacy_dir.is_dir():
            # 迁移 index：保留旧影子的暂存/工作区状态（不改变 diff 基准）。
            src_index = legacy_dir / "index"
            if src_index.is_file():
                shutil.copy2(src_index, shadow_gitdir / "index")
        if head_sha:
            moved = _git(
                worktree,
                "update-ref",
                "--no-deref",
                "HEAD",
                head_sha,
                check=False,
            )
            if moved.returncode != 0:
                detail = moved.stderr.decode("utf-8", errors="replace").strip()
                raise ShadowError(f"git update-ref for shadow HEAD failed: {detail}")
    except Exception:
        # 升级失败：恢复旧 .git 文件，保持旧式影子仍可被读取/清理。
        try:
            git_file.write_text(original_git_text, encoding="utf-8")
        except OSError:
            pass
        raise
    return True


def require_repo_root(real_root: Path) -> None:
    root = repo_root(real_root)
    if os.path.normcase(str(root)) != os.path.normcase(str(Path(real_root).resolve())):
        raise ShadowError(
            "shadow mode requires the project root to be the git repository root; "
            "monorepo subdirectories are not supported in v1"
        )
    # 这里**不再**要求已有 `HEAD`。`git init` 之后不做首次提交是完全正常的状态 ——
    # `internal/api/project_vcs.go` 刻意不顺手 `add && commit`（那会把用户全部源码
    # 写进对象库，远超"启用还原点"的同意范围）。把这种状态判成硬故障，等于让
    # "刚启用了版本跟踪的项目"永远用不了影子。空仓库由 `synthetic_base_commit`
    # 提供一个悬挂锚点，真实仓库的 ref / 工作区 / `git status` 一概不动。


def has_head(real_root: Path) -> bool:
    proc = _git(real_root, "rev-parse", "--verify", "--quiet", "HEAD", check=False)
    return proc.returncode == 0


def synthetic_base_commit(real_root: Path) -> str:
    """空仓库的锚点：一个指向空树的**悬挂提交**（不写任何 ref）。

    为什么需要它：`git worktree add` 必须有起点，而 `git init` 之后仓库可能一个
    提交都没有（理由见上）。没有锚点就只能拒绝服务影子。

    为什么不干脆在真实仓库提交一次：那会把用户全部源码写进对象库、可能触发 hooks，
    是**改写用户仓库状态**的动作，而用户同意的是"启用隔离"。
    悬挂对象只占对象库：`git status` / `git log` / 分支列表都看不到它；它的生命周期
    由影子 worktree 的 detached HEAD 持有，`git gc` 不会回收。
    """
    env = _git_env()
    env.update(
        {
            "GIT_AUTHOR_NAME": "Chiron",
            "GIT_AUTHOR_EMAIL": "chiron@localhost",
            "GIT_COMMITTER_NAME": "Chiron",
            "GIT_COMMITTER_EMAIL": "chiron@localhost",
        }
    )
    tree = subprocess.run(
        ["git", "-C", str(real_root), "mktree"],
        input=b"",
        capture_output=True,
        env=env,
        timeout=120,
    )
    if tree.returncode != 0:
        detail = tree.stderr.decode("utf-8", errors="replace").strip()
        raise ShadowError(f"git mktree for shadow base failed: {detail}")
    tree_sha = tree.stdout.decode("ascii", errors="replace").strip()
    commit = subprocess.run(
        ["git", "-C", str(real_root), "commit-tree", tree_sha, "-m", "chiron shadow base"],
        capture_output=True,
        env=env,
        timeout=120,
    )
    if commit.returncode != 0:
        detail = commit.stderr.decode("utf-8", errors="replace").strip()
        raise ShadowError(f"git commit-tree for shadow base failed: {detail}")
    sha = commit.stdout.decode("ascii", errors="replace").strip()
    if not sha:
        raise ShadowError("git commit-tree for shadow base produced no commit id")
    return sha


def repo_state(real_root: Path) -> tuple[str, str]:
    """真实仓库此刻的 ``(head_sha, branch)``；``branch`` 空串表示 detached HEAD。

    apply 前用它对照 ``meta.base_head/base_branch``：文件内容可能碰巧没变，而用户在
    真实项目里已经切了分支/提交过 —— 那时"逐文件 hash 漂移检测"完全看不出来，
    改动会被应用到错误的上下文里。读不到时返回 ``("", "")``，由调用方按"无法校验"处理。
    """
    head = _git(real_root, "rev-parse", "HEAD", check=False)
    branch = _git(real_root, "rev-parse", "--abbrev-ref", "HEAD", check=False)
    head_sha = head.stdout.decode("ascii", errors="replace").strip() if head.returncode == 0 else ""
    branch_name = (
        branch.stdout.decode("utf-8", errors="replace").strip() if branch.returncode == 0 else ""
    )
    if branch_name == "HEAD":
        branch_name = ""
    return head_sha, branch_name


def _split_z(raw: bytes) -> list[str]:
    return [os.fsdecode(item) for item in raw.split(b"\0") if item]


def tracked_paths(real_root: Path) -> list[str]:
    return _split_z(_git(real_root, "ls-files", "-z").stdout)


def _is_plain_relative(rel: str) -> bool:
    """词法判定：是不是仓库内的普通相对路径（**不碰文件系统**）。

    `_safe_source()` 的 `Path.resolve()` 每个文件一次系统调用，2410 个文件实测多花
    ~10 秒。tracked 路径来自 `git ls-files`，本身就是仓库相对路径，所以这里只需要
    挡住绝对路径/父目录跳转；**符号链接由调用方单独排除**（resolve 原本承担的正是
    "别让链接指到仓库外"这件事，改成显式 `is_symlink()` 判定，一个 lstat 就够）。
    """
    normalized = rel.replace("\\", "/")
    if not normalized or normalized.startswith("/") or normalized.startswith("../"):
        return False
    if re.match(r"^[A-Za-z]:", normalized):
        return False
    return ".." not in normalized.split("/")


def dirty_tracked_paths(
    real_root: Path,
    *,
    extra_config: tuple[tuple[str, str], ...] = (),
) -> list[str]:
    """真实工作区里**与 HEAD 不同**的 tracked 路径（modified + index 变更 + 已删除）。

    用真实仓库来回答"哪些文件脏"，而不是让影子自己 `add -u -- .`：真实仓库的索引
    带着 stat 缓存（热的），实测 0.2 秒；影子刚 `read-tree`，索引没有 stat 信息，
    git 必须把所有文件重新 hash 一遍（实测 12.6 秒）。

    ``extra_config``：调用方（sync）必须传入真实仓库的 EOL 配置。`_git_env()` 会
    屏蔽 global/system 配置，而真实工作区可能正是按 `core.autocrlf=true` checkout 的；
    不带覆盖时 CRLF 文件会被误判成"已修改"，sync 直接拒绝。
    """
    proc = _git(
        real_root,
        "status",
        "--porcelain",
        "-z",
        "--untracked-files=no",
        check=False,
        extra_config=extra_config,
    )
    if proc.returncode != 0:
        return []
    out: list[str] = []
    items = proc.stdout.split(b"\0")
    index = 0
    while index < len(items):
        raw = items[index]
        index += 1
        if not raw:
            continue
        text = os.fsdecode(raw)
        status, _, path = text[:2], text[2:3], text[3:]
        if not path:
            continue
        if "R" in status or "C" in status:
            # 重命名/复制：紧跟一条原路径，跳过
            index += 1
        out.append(path)
    return out


def untracked_paths(real_root: Path) -> list[str]:
    return _split_z(
        _git(real_root, "ls-files", "--others", "--exclude-standard", "-z").stdout
    )


def _safe_source(real_root: Path, rel: str) -> Path | None:
    normalized = rel.replace("\\", "/").strip("/")
    if not normalized or normalized.startswith("../") or normalized == "..":
        return None
    candidate = real_root / normalized
    try:
        if not candidate.is_absolute():
            return None
        resolved = candidate.resolve()
    except OSError:
        return None
    try:
        resolved.relative_to(real_root.resolve())
    except ValueError:
        return None
    return resolved


def _copy_tracked(
    real_root: Path,
    worktree: Path,
    *,
    credential_policy: CredentialPolicy,
    entries: dict[str, mf.FileEntry],
    progress: ProgressFn = _no_progress,
    cancelled: CancelFn | None = None,
    skipped_out: list[dict[str, Any]] | None = None,
) -> tuple[int, int]:
    """复制 tracked 文件（快路径：词法校验 + 排除符号链接，不做 resolve）。

    为什么值得单独一条快路径：这条路是创建影子的主成本（2410 文件 / 88MB）。
    逐文件 `Path.resolve()` + `shutil.copystat` 实测让这一步从 8 秒变成 24 秒；
    换成词法校验 + `lstat` 判符号链接后回到 ~9 秒，而"不写出仓库外"这条保证没有变弱
    —— 符号链接在 v1 本来就不支持（见模块头），现在改为显式跳过而不是靠 resolve 兜住。

    ``skipped_out`` 非空时，被跳过的路径连同原因一起记进去（上游会存进 meta）。
    """
    copied = skipped = 0
    made_dirs: set[str] = set()
    items = tracked_paths(real_root)
    total = len(items)
    progress("copy", 0, total)
    for index, rel in enumerate(items, start=1):
        if cancelled is not None and index % 200 == 0 and cancelled():
            raise ShadowError("shadow creation cancelled")
        if index % 200 == 0 or index == total:
            progress("copy", index, total)
        if not _is_plain_relative(rel):
            skipped += 1
            record_skip(skipped_out, rel, "unsafe_path", 0)
            continue
        src = real_root / rel
        dst = worktree / rel
        try:
            if src.is_symlink() or src.is_dir():
                # 符号链接 / submodule(gitlink)：v1 不展开
                skipped += 1
                record_skip(skipped_out, rel, "symlink_or_dir", 0)
                continue
            if not src.exists():
                try:
                    dst.unlink()
                except FileNotFoundError:
                    pass
                continue
            # 体积判定放在复制之前：一个 128 MB 的 tracked 文件全量复制要 3.1 秒
            # （实测），而它的内容对影子往往毫无用处（模型权重、数据集、打包产物）。
            # **不写进 `entries`** 是这里的关键：base manifest 里没有它，`diff()` 就
            # 不会把它报成 deleted，apply(allow_delete=true) 也就不会去删用户仓库里
            # 那个文件 —— 跳过只影响影子，不反向影响真实仓库。
            try:
                size = src.stat().st_size
            except OSError:
                size = 0
            reason = oversize_reason(rel, size, tracked=True)
            if reason is not None:
                skipped += 1
                record_skip(skipped_out, rel, reason, size)
                continue
            parent = str(dst.parent)
            if parent not in made_dirs:
                dst.parent.mkdir(parents=True, exist_ok=True)
                made_dirs.add(parent)
            got = mf.copy_or_redact(src, dst, rel, credential_policy=credential_policy)
            if got is None:
                skipped += 1
                record_skip(skipped_out, rel, "read_failed", 0)
                continue
            entries[_norm(rel)] = _entry(got, tracked=True, rel=rel)
            copied += 1
        except OSError as exc:
            logger.warning("shadow copy tracked failed %s: %s", rel, exc)
            skipped += 1
            record_skip(skipped_out, rel, "read_failed", 0)
    return copied, skipped


def _norm(rel: str) -> str:
    return rel.replace("\\", "/").strip("/")


def _entry(got: mf.Copied, *, tracked: bool, rel: str) -> mf.FileEntry:
    return mf.FileEntry(
        sha256=got.sha256,
        size=got.size,
        mode=got.mode,
        tracked=tracked,
        sensitive=is_secret_path(rel),
        mtime_ns=got.mtime_ns,
    )


def _copy_untracked(
    real_root: Path,
    worktree: Path,
    *,
    credential_policy: CredentialPolicy,
    entries: dict[str, mf.FileEntry],
    skipped_out: list[dict[str, Any]] | None = None,
) -> tuple[int, int]:
    copied = skipped = 0
    for rel in untracked_paths(real_root):
        if mf.is_noise(rel) or mf.is_ignored_config_name(rel):
            continue
        src = _safe_source(real_root, rel)
        if src is None:
            record_skip(skipped_out, rel, "unsafe_path", 0)
            continue
        if not src.is_file():
            continue
        try:
            size = src.stat().st_size
            reason = oversize_reason(rel, size)
            if reason is not None:
                # 体积超限是**用户最需要看见**的跳过：影子会缺这个文件，
                # 而 Agent 之后读它时会得到"不存在"，却不知道为什么。
                skipped += 1
                record_skip(skipped_out, rel, reason, size)
                continue
            dst = worktree / rel
            got = mf.copy_or_redact(src, dst, rel, credential_policy=credential_policy)
            if got is None:
                skipped += 1
                record_skip(skipped_out, rel, "read_failed", size)
                continue
            entries[_norm(rel)] = _entry(got, tracked=False, rel=rel)
            copied += 1
        except OSError as exc:
            logger.warning("shadow copy untracked failed %s: %s", rel, exc)
            skipped += 1
            record_skip(skipped_out, rel, "read_failed", 0)
    return copied, skipped


def _copy_ignored_configs(
    real_root: Path,
    worktree: Path,
    *,
    credential_policy: CredentialPolicy,
    entries: dict[str, mf.FileEntry],
    tracked: Iterable[str] | None = None,
    skipped_out: list[dict[str, Any]] | None = None,
) -> tuple[int, int]:
    """复制小型 ignored 配置（.env 等），跳过所有噪声目录。

    不调用 ``git ls-files --ignored``：node_modules 可能有几十万条，列一遍就把
    创建时间吃掉了。直接 walk，噪声目录整棵剪掉。

    ``tracked`` 可传已算好的 tracked 集合：`git ls-files` 在 2410 文件上实测 ~0.1s，
    创建路径上没必要问两遍。
    """
    copied = skipped = 0
    known = tracked if tracked is not None else tracked_paths(real_root)
    tracked_set = {rel.replace("\\", "/") for rel in known}
    for dirpath, dirnames, filenames in os.walk(real_root):
        current = Path(dirpath)
        try:
            rel_dir = current.relative_to(real_root).as_posix()
        except ValueError:
            continue
        rel_dir = "" if rel_dir == "." else rel_dir
        dirnames[:] = [
            name
            for name in dirnames
            if not mf.is_noise(f"{rel_dir}/{name}" if rel_dir else name)
        ]
        for name in filenames:
            rel = f"{rel_dir}/{name}" if rel_dir else name
            rel = rel.replace("\\", "/")
            if rel in tracked_set:
                continue
            if not mf.is_ignored_config_name(rel):
                continue
            src = current / name
            try:
                size = src.stat().st_size if src.is_file() else 0
                reason = oversize_reason(rel, size)
                if not src.is_file() or reason is not None:
                    skipped += 1
                    record_skip(skipped_out, rel, reason or "read_failed", size)
                    continue
                dst = worktree / rel
                got = mf.copy_or_redact(src, dst, rel, credential_policy=credential_policy)
                if got is None:
                    skipped += 1
                    record_skip(skipped_out, rel, "read_failed", size)
                    continue
                entries[_norm(rel)] = _entry(got, tracked=False, rel=rel)
                copied += 1
            except OSError as exc:
                logger.warning("shadow copy ignored config failed %s: %s", rel, exc)
                skipped += 1
                record_skip(skipped_out, rel, "read_failed", 0)
    return copied, skipped


def _base_commit(
    real_root: Path,
    worktree: Path,
    *,
    paths: Iterable[str] | None = None,
    source_root: Path | None = None,
) -> str:
    """把 tracked 的当前状态提交成影子 base commit。

    ``source_root``：内容从哪里读。懒拷贝创建时脏文件**不在影子目录里**（懒模式不复制
    未物化文件），只能从真实仓库取；不传就按影子目录读（apply 之后都是这种情况）。

    ``paths`` 非空时**只提交这些路径**（apply 之后用）：此前一次性提交全部 tracked
    变化，会把被 ``allow_delete=false`` 拦下的删除也吃进 HEAD —— 于是下一次 diff 的
    基准（manifest）与影子 HEAD 不一致，影子永远显示"有删除待应用"。

    ## 为什么不再用 `git add -u`

    `add -u` 会顺带 refresh 整个索引（2410 条 stat）。同机实测 **3.58 s → 1.07 s**：
    先只对目标路径 `git hash-object -w`，再用 `update-index --cacheinfo` 直接写索引
    （不触发 refresh），然后 `write-tree` + `commit-tree` + `update-ref`。
    索引里其余条目来自之前的 `read-tree HEAD`，`write-tree` 仍然生成完整树，语义不变。
    """
    limited = [_norm(rel) for rel in (paths or ()) if rel]
    if limited:
        return _base_commit_targeted(worktree, limited, source_root=source_root)
    add = _git(
        worktree,
        "add",
        "-u",
        "--",
        ".",
        *_SECRET_EXCLUDES,
        check=False,
        extra_config=(("core.autocrlf", "false"), ("core.eol", "lf")),
    )
    if add.returncode != 0:
        detail = add.stderr.decode("utf-8", errors="replace").strip()
        # 空仓库 / 无可添加路径时 git 可能报 unmatched；不是创建失败。
        if "did not match any file" not in detail and "pathspec" not in detail.lower():
            raise ShadowError(f"git add for shadow base failed: {detail}")
    return _commit_tree(worktree)


def _base_commit_targeted(
    worktree: Path, paths: list[str], *, source_root: Path | None = None
) -> str:
    """只把 ``paths`` 的当前状态写进索引并提交（不做全量 refresh）。

    ``source_root`` 非空时从那里读文件内容（懒拷贝创建：脏文件只在真实仓库里）。
    """
    source = Path(source_root) if source_root is not None else worktree
    existing: list[str] = []
    removed: list[str] = []
    for rel in paths:
        if is_secret_path(rel):
            # 密钥永不进对象库：`_SECRET_EXCLUDES` 的等价保护，在这里也必须成立。
            continue
        if source_root is not None and (source / rel).is_symlink():
            # 懒模式从真实仓库读内容：符号链接要提交的是链接本身，`hash-object` 会
            # 读成目标的字节。v1 不物化符号链接，这里直接维持 `read-tree` 的条目。
            continue
        if (source / rel).is_file():
            existing.append(rel)
        elif not (worktree / rel).exists():
            removed.append(rel)
    if removed:
        drop = _git(worktree, "update-index", "--force-remove", "--", *removed, check=False)
        if drop.returncode != 0:
            logger.warning(
                "shadow base: update-index --force-remove failed: %s",
                drop.stderr.decode("utf-8", errors="replace").strip(),
            )
    if existing:
        hashed = subprocess.run(
            ["git", "-C", str(source), "hash-object", "-w", "--stdin-paths"],
            input="\n".join(existing).encode("utf-8"),
            capture_output=True,
            cwd=str(source),
            env=_git_env(),
            timeout=120,
        )
        if hashed.returncode != 0:
            detail = hashed.stderr.decode("utf-8", errors="replace").strip()
            raise ShadowError(f"git hash-object for shadow base failed: {detail}")
        shas = hashed.stdout.decode("ascii", errors="replace").split()
        # `--cacheinfo` 的正确形态是**一条一个条目**：`--cacheinfo <mode>,<sha>,<path>`。
        # 早先这里把 (mode, sha, path) 摊平成参数列表传进去，git 会把 "100644" 当成路径
        # （`does not exist and --remove not passed`），然后每次都静默回落到 `add -u` ——
        # 快路径等于没生效，而且日志里满是噪声。
        batch: list[str] = []
        singles: list[tuple[str, str, str]] = []
        for rel, sha in zip(existing, shas, strict=False):
            try:
                mode = "100755" if (source / rel).stat().st_mode & 0o111 else "100644"
            except OSError:
                mode = "100644"
            # 路径里带逗号时逗号形态会被切错，只能走三参数形态（每条一次调用）。
            if "," in rel:
                singles.append((mode, sha, rel))
            else:
                batch.extend(("--cacheinfo", f"{mode},{sha},{rel}"))
        if batch:
            staged = _git(worktree, "update-index", "--add", *batch, check=False)
            if staged.returncode != 0:
                detail = staged.stderr.decode("utf-8", errors="replace").strip()
                logger.warning("shadow base: cacheinfo failed, falling back to add -u: %s", detail)
                return _fallback_add_u(
                    worktree, existing + removed, detail, source_root=source_root
                )
        for mode, sha, rel in singles:
            single = _git(
                worktree, "update-index", "--add", "--cacheinfo", mode, sha, rel, check=False
            )
            if single.returncode != 0:
                detail = single.stderr.decode("utf-8", errors="replace").strip()
                logger.warning("shadow base: cacheinfo failed, falling back to add -u: %s", detail)
                return _fallback_add_u(
                    worktree, existing + removed, detail, source_root=source_root
                )
    return _commit_tree(worktree)


def _fallback_add_u(
    worktree: Path, paths: list[str], detail: str, *, source_root: Path | None = None
) -> str:
    """快路径失败时的兜底：`add -u` + 提交（慢，但不会让 base 与磁盘不一致）。

    ``source_root`` 非空时**不能**在源仓库上跑 `add -u`（会改用户的索引）：直接失败，
    交给调用方回滚/报错。
    """
    if source_root is not None:
        raise ShadowError(f"git index update for shadow base failed: {detail}")
    add = _git(
        worktree,
        "add",
        "-u",
        "--",
        *paths,
        check=False,
        extra_config=(("core.autocrlf", "false"), ("core.eol", "lf")),
    )
    if add.returncode != 0:
        detail = add.stderr.decode("utf-8", errors="replace").strip() or detail
        raise ShadowError(f"git add for shadow base failed: {detail}")
    return _commit_tree(worktree)


def _commit_tree(worktree: Path) -> str:
    """用当前索引生成一个提交并移动 HEAD（等价 `commit --allow-empty`，但不 refresh 索引）。"""
    tree = _git(worktree, "write-tree", check=False)
    if tree.returncode != 0:
        detail = tree.stderr.decode("utf-8", errors="replace").strip()
        raise ShadowError(f"git write-tree for shadow base failed: {detail}")
    tree_sha = tree.stdout.decode("ascii", errors="replace").strip()
    parent = _git(worktree, "rev-parse", "HEAD", check=False)
    parent_sha = (
        parent.stdout.decode("ascii", errors="replace").strip() if parent.returncode == 0 else ""
    )
    cmd = ["git", "-C", str(worktree), "commit-tree", tree_sha]
    if parent_sha:
        cmd.extend(("-p", parent_sha))
    cmd.extend(("-m", "chiron shadow base"))
    env = _git_env()
    env.update(
        {
            "GIT_AUTHOR_NAME": "Chiron",
            "GIT_AUTHOR_EMAIL": "chiron@localhost",
            "GIT_COMMITTER_NAME": "Chiron",
            "GIT_COMMITTER_EMAIL": "chiron@localhost",
        }
    )
    commit = subprocess.run(cmd, capture_output=True, cwd=str(worktree), env=env, timeout=120)
    if commit.returncode != 0:
        detail = commit.stderr.decode("utf-8", errors="replace").strip()
        raise ShadowError(f"git commit-tree for shadow base failed: {detail}")
    commit_sha = commit.stdout.decode("ascii", errors="replace").strip()
    moved = _git(worktree, "update-ref", "HEAD", commit_sha, check=False)
    if moved.returncode != 0:
        detail = moved.stderr.decode("utf-8", errors="replace").strip()
        raise ShadowError(f"git update-ref for shadow base failed: {detail}")
    return commit_sha


def create_worktree(
    real_root: Path,
    worktree: Path,
    project_id: str,
    *,
    credential_policy: CredentialPolicy,
    progress: ProgressFn = _no_progress,
    cancelled: CancelFn | None = None,
    lazy: bool = False,
) -> dict[str, object]:
    """创建影子 worktree，返回可写入 meta 的字段。

    ``progress`` 用于把"首字之前的静默期"变成可见进度：创建是同步的重活
    （本仓库实测 13 秒级），没有进度用户只会看到"发出去了不出字"。
    ``cancelled`` 在文件/阶段边界被检查，返回 True 即以 `ShadowError("cancelled")` 收尾
    —— **不做强制中断**：删一个正在被复制的目录只会留下半成品。
    ``lazy``：懒拷贝（见 `app/shadow/lazy.py`）。tracked 文件**不复制**，只建清单；
    读到未物化路径时由后端穿透到真实仓库，写才落影子。代价是 shell 不可用，直到
    用户点「物化全部」。
    """
    real_root = Path(real_root).resolve()
    require_repo_root(real_root)
    if worktree.exists():
        raise ShadowError(f"shadow worktree already exists: {worktree}")
    worktree.parent.mkdir(parents=True, exist_ok=True)

    progress("prepare", 0, 0)
    from app.shadow import clone as clone_mod

    volume = clone_mod.volume_info(worktree.parent, real_root)
    head_proc = _git(real_root, "rev-parse", "HEAD", check=False)
    original_head = (
        head_proc.stdout.decode("ascii", errors="replace").strip()
        if head_proc.returncode == 0
        else ""
    )
    branch = _git(real_root, "rev-parse", "--abbrev-ref", "HEAD", check=False).stdout.decode(
        "utf-8", errors="replace"
    ).strip()
    if branch == "HEAD":
        branch = ""
    # 空仓库没有 HEAD：用悬挂的空树提交当锚点。`original_head` 仍原样记进 meta ——
    # 它描述的是**真实仓库**的状态（空串 = 尚未首次提交），repo_drift 靠它区分
    # "用户还没提交"与"基线曾有 HEAD、现在读不到"。
    anchor = original_head or synthetic_base_commit(real_root)

    # 影子私有 gitdir：不注册 linked worktree，不写真实仓库 `.git`。对象库通过
    # `objects/info/alternates` 复用真实 repo（只读引用），索引/HEAD/锁文件都在
    # 影子目录内，低完整性隔离下也能提交。
    _init_shadow_gitdir(real_root, worktree, worktree.parent / "gitdir")

    read_tree = _git(worktree, "read-tree", anchor, check=False)
    if read_tree.returncode != 0:
        detail = read_tree.stderr.decode("utf-8", errors="replace").strip()
        raise ShadowError(f"git read-tree failed: {detail}")
    head_ref = _git(worktree, "update-ref", "--no-deref", "HEAD", anchor, check=False)
    if head_ref.returncode != 0:
        detail = head_ref.stderr.decode("utf-8", errors="replace").strip()
        raise ShadowError(f"git update-ref for shadow HEAD failed: {detail}")

    entries: dict[str, mf.FileEntry] = {}
    # 没进影子的文件（体积超限/符号链接/读失败）：以前只 `skipped += 1`，用户和 Agent
    # 都看不到影子缺了什么。这里逐条记下来，由调用方存进 meta 并回吐给界面。
    skipped_entries: list[dict[str, Any]] = []
    # `git ls-files` 只问一次：下面 scan / ignored-config 两处都要它（2410 文件 ~0.1s）。
    tracked_list = tracked_paths(real_root)
    if lazy:
        # 懒拷贝：**不复制** tracked 文件，只为它们建立清单（只 stat，不读内容）。
        # 未物化的路径在影子里不存在，`manifest.scan(..., fallback_root=real)` 会把它们
        # 按真实仓库读 —— 于是"未物化"与"未修改"在语义上完全等价。
        #
        # untracked / ignored 配置仍然**复制**：它们很小（本仓库 85 个文件 + 十几个配置，
        # 合计几 MB），但工具链（tsconfig/.editorconfig/.npmrc）缺了就会误判。
        # `lazy=True`：只 stat 真实文件记 (size, mtime_ns)，**不读内容算 sha256**
        # —— 2410 文件 / 88MB 的哈希是创建的最大单项成本（实测 ~3.6s）。
        tracked_entries = mf.scan(
            worktree,
            tracked_list,
            previous=None,
            fallback_root=real_root,
            lazy=True,
        )
        entries.update(tracked_entries.files)
        tracked_copied, tracked_skipped = len(tracked_entries.files), 0
    else:
        tracked_copied, tracked_skipped = _copy_tracked(
            real_root,
            worktree,
            credential_policy=credential_policy,
            entries=entries,
            progress=progress,
            cancelled=cancelled,
            skipped_out=skipped_entries,
        )
    untracked_copied, untracked_skipped = _copy_untracked(
        real_root,
        worktree,
        credential_policy=credential_policy,
        entries=entries,
        skipped_out=skipped_entries,
    )
    ignored_copied, ignored_skipped = _copy_ignored_configs(
        real_root,
        worktree,
        credential_policy=credential_policy,
        entries=entries,
        tracked=tracked_list,
        skipped_out=skipped_entries,
    )
    if cancelled is not None and cancelled():
        raise ShadowError("cancelled")

    # base commit 只提交**真实工作区脏了的** tracked 文件：`add -u -- .` 会让 git 把
    # 全部 2410 个文件重新 hash 一遍（实测 12.6 秒），而我们刚刚已经知道每个文件的
    # 内容指纹了 —— 先问真实仓库"哪些 tracked 文件与 HEAD 不同"（它的索引是热的，0.2 秒）。
    progress("commit", 0, 0)
    dirty = dirty_tracked_paths(real_root)
    # 懒模式下脏文件没有复制进影子，base commit 的内容必须从真实仓库读；
    # 否则 `git index --force-remove` 会把它们从 base 树里删掉（diff_file/migrate 就错了）。
    # `anchor` 与 `original_head` 在有提交的仓库里是同一个值；空仓库时前者是悬挂提交。
    # base_commit 绝不能为空串：apply 的提交导出与 `unmigrated_commits` 都以它为起点。
    base_commit = (
        _base_commit(real_root, worktree, paths=dirty, source_root=real_root if lazy else None)
        if dirty
        else anchor
    )

    # 清单直接来自复制结果（复制时就顺手哈希了），不再 `scan(worktree)` ——
    # 那一步实测 8.7 秒，且与复制读的是同一批字节。
    progress("manifest", 0, 0)
    manifest = mf.Manifest(files=entries)
    mf.save_manifest(shadow_manifest_path(project_id), manifest)

    return {
        "real_root": str(real_root),
        "worktree": str(worktree),
        "base_commit": base_commit,
        "base_head": original_head,
        "base_branch": branch,
        "strategy": "git-worktree",
        # 懒拷贝标记：读穿透到真实仓库、shell 禁用，直到用户「物化全部」。
        "mode": "lazy" if lazy else "full",
        "credential_policy": credential_policy.value,
        # 物化策略与卷事实：创建慢/配额兑现不了时，第一眼看这里（而不是猜复制算法）。
        "materialize": clone_mod.choose_strategy(volume),
        "volume": volume.as_dict(),
        "file_count": len(manifest.files),
        "copied": {
            "tracked": tracked_copied,
            "untracked": untracked_copied,
            "ignored": ignored_copied,
            "skipped": tracked_skipped + untracked_skipped + ignored_skipped,
        },
        # 逐条列出"哪些文件没进来、为什么"。总数给计数，明细给界面与 Agent：
        # 影子缺文件时，这条是唯一的线索（读不到就是读不到，不会报错说明原因）。
        "skipped_total": tracked_skipped + untracked_skipped + ignored_skipped,
        "skipped_paths": skipped_entries,
    }


def _rmtree(path: Path) -> None:
    def _onerror(func: object, target: str, _exc: object) -> None:
        try:
            os.chmod(target, 0o700)
            func(target)  # type: ignore[operator]
        except OSError:
            pass

    shutil.rmtree(path, onerror=_onerror)


def remove_worktree(real_root: Path | None, worktree: Path) -> None:
    """删除影子 worktree（及私有 gitdir）；真实仓库不可达时退回直接删目录。"""
    if real_root is not None:
        root = Path(real_root)
        if root.is_dir():
            # 兼容旧式 linked worktree 的注销；私有 gitdir 新式影子没有登记，这里是 no-op。
            _git(root, "worktree", "remove", "--force", str(worktree), check=False)
            _git(root, "worktree", "prune", check=False)
    if worktree.exists():
        _rmtree(worktree)
    # 私有 gitdir 不是用户数据（对象库引用真实仓库），随影子一并删除。
    private_gitdir = worktree.parent / _SHADOW_GITDIR_NAME
    if private_gitdir.exists():
        _rmtree(private_gitdir)
    # journal 不是用户数据，可安全删除
    journal = worktree.parent / "journal"
    if journal.exists():
        _rmtree(journal)


def refresh_secret_files(
    real_root: Path,
    worktree: Path,
    *,
    credential_policy: CredentialPolicy,
    tracked: Iterable[str] | None = None,
) -> int:
    """切换凭证策略后重新同步密钥文件（isolated→占位，standard→真实副本）。"""
    tracked_set = set(tracked if tracked is not None else tracked_paths(real_root))
    count = 0
    for dirpath, dirnames, filenames in os.walk(real_root):
        current = Path(dirpath)
        try:
            rel_dir = current.relative_to(real_root).as_posix()
        except ValueError:
            continue
        rel_dir = "" if rel_dir == "." else rel_dir
        dirnames[:] = [
            name
            for name in dirnames
            if not mf.is_noise(f"{rel_dir}/{name}" if rel_dir else name)
        ]
        for name in filenames:
            rel = f"{rel_dir}/{name}" if rel_dir else name
            rel = rel.replace("\\", "/")
            if not is_secret_path(rel):
                continue
            if rel not in tracked_set and not mf.is_ignored_config_name(rel):
                continue
            src = current / name
            try:
                if not src.is_file():
                    continue
                got = mf.copy_or_redact(
                    src, worktree / rel, rel, credential_policy=credential_policy
                )
                if got is not None:
                    count += 1
            except OSError as exc:
                logger.warning("shadow refresh secret failed %s: %s", rel, exc)
    return count
