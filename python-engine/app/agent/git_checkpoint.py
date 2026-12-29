"""git_checkpoint — 代码检查点原语（P0.5：snapshot / diff / restore）。

**这不是模型可调用的工具**：检查点引擎只由回合钩子与回滚 API 驱动。
模型若能自行回滚，就能"掩盖"自己的错误。

本模块是**纯函数层**：不连数据库、不读全局上下文、不碰 HTTP、不依赖沙箱单例。
所有效果都只发生在传入的 ``root`` 上，因此可以在临时目录里完整单测。
上层（P1 的 ``project_checkpoints`` 表、P2 的回滚 API）负责把结果落库与对外暴露。

设计要点（每一条都在下面的实现里直接体现）：

* 快照：独立 index + pathspec 排除 + 前缀裁剪（monorepo 子目录）
* 回滚：三分类差异 + 默认不删
* 单文件/单回合：同一个原语
* 密钥：``add`` 的同一次调用里排除，而不是 ``add`` 后 ``rm --cached``
* 盲区：空目录、gitlink、symlink、大小写改名

几条**用实测换来的**硬约束（都是踩过的坑，不要"简化"掉）：

1. ``GIT_INDEX_FILE`` 必须放在工作区之外。放在里面会被 ``add`` 收进快照，
   于是 ``write-tree`` 每次都不一样，"内容相同则 tree 相同"这个去重前提直接失效。
2. 读回文件用 ``git cat-file --filters``，**不是** ``git show``，也**不是**
   ``git checkout``。``show`` 会把 CRLF 静默改成 LF；``checkout`` 会污染用户暂存区。
3. 解析任何 git 路径输出都用 ``-z``。默认 ``core.quotepath=true`` 会把中文路径
   转成 ``"\\344\\270\\255.py"``，按行解析直接拿到错误文件名。
4. 恢复 ``added`` 类文件前必须 ``mkdir -p`` 父目录，否则报
   ``No such file or directory`` —— 而且**退出码可能仍是 0**，不能只看返回值。
5. 动手前必须用 :func:`resolve_layout` 定出"项目根在仓库里的前缀"（``--show-prefix``）。
   git 会向上查找父仓库：项目根若是某个大仓库的子目录，``read-tree HEAD`` /
   ``write-tree`` 默认是**仓库全局**口径 —— 会把父仓库其它文件一起写进快照，
   而上报的路径口径却是子目录。monorepo 模式下必须先摘掉独立索引里**前缀之外**
   的条目（实测：光靠 pathspec 排除管不到 ``read-tree`` 已经带进来的条目），
   再 ``write-tree``；写完后还要用 ``--full-name`` 复核一遍，见 :func:`snapshot`。

D4（未跟踪文件）：默认**不进 git 对象库**，而进本模块自带的按 sha256 分片的
内容寻址存储（``UntrackedStore``）。理由：agent 新建的文件数量不可控，塞进用户的
``.git/objects`` 会污染仓库体积、拖慢用户的 ``git gc``；而分片 CAS 天然去重、
可按快照引用计数清理，也便于后续放进独立表（路径 → 摘要）。
"""

from __future__ import annotations

import fnmatch
import hashlib
import json
import logging
import os
import shutil
import stat
import subprocess
import tempfile
import time
from collections.abc import Callable, Iterable, Iterator, Mapping, Sequence
from contextlib import contextmanager
from contextvars import ContextVar
from dataclasses import dataclass, field
from datetime import UTC, datetime
from functools import wraps
from pathlib import Path
from typing import Literal, ParamSpec, TypeVar, cast

logger = logging.getLogger(__name__)

# ---------------------------------------------------------------------------
# 排除与保护
# ---------------------------------------------------------------------------

#: 密钥类。剔除后**必须计数并告知用户**：
#: 用户有权知道自己的密钥没有被保护进检查点。
SECRET_GLOBS: tuple[str, ...] = (
    ".env",
    ".env.*",
    "*.env",
    "*.pem",
    "*.key",
    "*.p12",
    "*.pfx",
    "*.keystore",
    "*.jks",
    "*.ppk",
    "id_rsa*",
    "id_dsa*",
    "id_ecdsa*",
    "id_ed25519*",
    ".ssh/**",
    ".aws/**",
    ".gnupg/**",
    ".npmrc",
    ".netrc",
    "credentials*",
    "*.kdbx",
)

#: 噪声类。剔除后**静默**：提了只会让非技术用户困惑。
#: 这类路径同时进**保护列表**，确保它们不会出现在回滚的 ``removed`` 清单里 ——
#: 否则会诱导用户删掉自己的 ``node_modules``。
NOISE_GLOBS: tuple[str, ...] = (
    ".git/**",
    "node_modules/**",
    "__pycache__/**",
    "*.pyc",
    "*.pyo",
    ".venv/**",
    "venv/**",
    "dist/**",
    "build/**",
    "target/**",
    "out/**",
    ".idea/**",
    ".vscode/**",
    ".pytest_cache/**",
    ".mypy_cache/**",
    ".ruff_cache/**",
    ".next/**",
    ".nuxt/**",
    ".turbo/**",
)

#: 单条未跟踪路径的字节上限。
#:
#: 网关 `checkpoint_untracked.path` 是 varchar(1024) 且是 btree 主键的一部分，
#: 超过它的路径会让**整次上报 500 并回滚**（一个文件毁掉整个还原点）。这里提前
#: 跳过并计入 skipped_count，用户至少能在时间线上看到"有文件没被保护"。
MAX_CHECKPOINT_PATH_BYTES = 1000

#: 影响工作区字节（而非仓库对象）的 Git 配置项。
#:
#: 回滚用 ``cat-file --filters`` 把 blob 还原成"工作区应有的字节"，而这一步会读
#: **当前**仓库配置。用户在两次检查点之间改了 ``core.autocrlf`` 之后，同一棵树
#: 会还原出不同的换行符 —— ``git status`` 立刻变脏，而且这不是用户改的。
#: 建点时记下这三项，回滚时用 ``git -c`` 重放建点时刻的解释规则。
EOL_CONFIG_KEYS: tuple[str, ...] = ("core.autocrlf", "core.eol", "core.safecrlf")


def read_eol_config(root: Path) -> dict[str, str]:
    """读取影响 EOL 处理的仓库配置（未设置的不出现）。

    用 ``--get-regexp`` 一次拿三项；没有匹配时 git 退出码是 1，按"未配置"返回空。
    同一键在多级配置里重复出现时取**最后一条**（与 git 的覆盖顺序一致）。
    """
    proc = _run_git(root, "config", "--get-regexp", r"^core\.(autocrlf|eol|safecrlf)$")
    if proc.returncode != 0:
        return {}
    out: dict[str, str] = {}
    for raw in proc.stdout.decode("utf-8", errors="replace").splitlines():
        parts = raw.split(None, 1)
        if not parts:
            continue
        key = parts[0].strip()
        value = parts[1].strip() if len(parts) > 1 else ""
        if key in EOL_CONFIG_KEYS and value:
            out[key] = value
    return out


def _config_args(config: Mapping[str, str] | None) -> list[str]:
    """把记录的配置转成 ``git -c k=v`` 参数；只认已知键，避免把任意配置注入 git。"""
    args: list[str] = []
    for key in EOL_CONFIG_KEYS:
        value = (config or {}).get(key)
        if value:
            args += ["-c", f"{key}={value}"]
    return args


#: 无论项目是否信任自定义 filter，都必须放行的 driver。
#:
#: LFS 的 smudge 只从本地/远端对象库取回内容，不执行仓库内脚本；而回滚 LFS 文件
#: 必须让 smudge 跑起来，否则工作区拿到的是指针文本。其它 driver 的 smudge/process
#: 是**任意命令**，由仓库的 ``.gitattributes`` 指定 —— 恢复一个旧检查点时不该因为
#: 那一刻的 attributes 就执行当前仓库配置里的命令。
ALWAYS_TRUSTED_FILTERS: tuple[str, ...] = ("lfs",)

#: LFS 指针文件的前缀（spec v1）。用来在 smudge 失败时判断"缺对象"而不是"文件损坏"。
LFS_POINTER_PREFIX = b"version https://git-lfs.github.com/spec/v1"


def configured_filter_drivers(root: Path) -> dict[str, dict[str, str]]:
    """仓库里定义的 filter driver → 其 ``clean/smudge/process/required`` 配置。

    必须走 ``_run_git_unchecked``：``_run_git`` 的共享 guard 会把**所有** filter
    命令改成空串（见 :func:`app.tools.git_tools._config_overrides`），那样这里读到的
    就全是空值，无法区分"未配置"和"被 guard 中和"，也就无法按信任策略恢复 LFS。
    """
    proc = _run_git_unchecked(root, "config", "--null", "--list")
    if proc.returncode != 0:
        return {}
    drivers: dict[str, dict[str, str]] = {}
    for entry in proc.stdout.decode("utf-8", errors="replace").split("\0"):
        if not entry:
            continue
        key, separator, value = entry.partition("\n")
        if not separator or not key.lower().startswith("filter."):
            continue
        parts = key.split(".")
        if len(parts) < 3:
            continue
        attribute = parts[-1].lower()
        if attribute not in ("clean", "smudge", "process", "required"):
            continue
        driver = ".".join(parts[1:-1])
        if not driver:
            continue
        drivers.setdefault(driver, {})[attribute] = value
    return drivers


def filter_override_args(
    root: Path, *, trust_all: bool
) -> tuple[tuple[tuple[str, str], ...], list[str]]:
    """按项目信任策略生成的 filter 覆盖项，以及被中和的 driver 名。

    背景：共享 git guard 默认把**所有**仓库 filter 中和成空命令。这对普通工具调用
    是对的（不执行仓库里声明的任意程序），但回滚 LFS 文件时必须让 ``git-lfs smudge``
    跑起来，否则工作区得到的是指针文本。

    因此这里显式给出**每一项**的取值：

    * 受信任的 driver（``lfs``，或项目打开了 ``trust_filters``）：恢复真实命令；
    * 未受信任的 driver：继续置空并 ``required=false``。

    返回的覆盖项交给 :func:`_read_blob` 通过 ``_run_git_unchecked(overrides=...)``
    使用 —— 只有这一条读取路径会绕过 guard 的 filter 中和，其它 git 调用不受影响。
    """
    overrides: list[tuple[str, str]] = []
    neutralized: list[str] = []
    for driver, entries in sorted(configured_filter_drivers(root).items()):
        trusted = trust_all or driver in ALWAYS_TRUSTED_FILTERS
        if trusted:
            for attribute in ("smudge", "process", "required"):
                if attribute in entries:
                    overrides.append((f"filter.{driver}.{attribute}", entries[attribute]))
            continue
        neutralized.append(driver)
        for attribute in ("clean", "smudge", "process"):
            overrides.append((f"filter.{driver}.{attribute}", ""))
        overrides.append((f"filter.{driver}.required", "false"))
    return tuple(overrides), neutralized


def is_lfs_pointer(data: bytes) -> bool:
    """``data`` 是否是 LFS 指针（只看开头一小段，不解析整份文件）。"""
    return data[:120].startswith(LFS_POINTER_PREFIX)


#: 内置“不应纳入检查点”的路径。只作用于**未跟踪/忽略文件**；
#: 已跟踪文件命中时由 `checkpoint_service` 阻止建点并给项目级警告。
CHECKPOINT_BLACKLIST_GLOBS: tuple[str, ...] = (
    # 二进制/构建产物
    "*.exe",
    "*.exe~",
    "*.dll",
    "*.dylib",
    "*.test",
    "*.out",
    "go.work",
    "build/**",
    "out/**",
    "dist/**",
    # Python
    "__pycache__/**",
    "*.py[cod]",
    ".pytest_cache/**",
    ".ruff_cache/**",
    "*.egg-info/**",
    # Node / Vue
    "node_modules/**",
    ".next/**",
    # IDE / 临时
    ".idea/**",
    ".vscode/**",
    "*.swp",
    "*.swo",
    "*~",
)

#: 回滚时**永不删除**的路径。剔除类 + 用户 VCS 元数据 —— 删了 ``.git`` 是灾难级。
PROTECTED_GLOBS: tuple[str, ...] = SECRET_GLOBS + NOISE_GLOBS + (".git", ".gitmodules")


def _is_excluded(rel: str, globs: Sequence[str]) -> bool:
    """判断工作区相对路径是否命中排除/保护列表。

    三套匹配缺一不可（``fnmatch`` 的一行正则做不到全部）：

    * 整段匹配：``node_modules/**`` 命中根层目录；
    * 目录型 glob 的任意层级匹配：``a/node_modules/x`` 也要命中；
    * 纯文件名 glob 的 basename 匹配：``sub/.env`` 要命中 ``.env``。

    **不要**用 ``rel.lstrip("./")`` 去前缀：``str.lstrip`` 按**字符集**剥离，
    会把 ``.env`` 变成 ``env`` —— 于是密钥排除在 Python 侧整个失效。
    """
    rel = rel.replace(os.sep, "/")
    while rel.startswith("./"):
        rel = rel[2:]
    rel = rel.lstrip("/")
    base = rel.rsplit("/", 1)[-1]
    for pattern in globs:
        if fnmatch.fnmatch(rel, pattern):
            return True
        if pattern.endswith("/**"):
            stem = pattern[:-3]
            if fnmatch.fnmatch(rel, f"{stem}/**") or f"/{stem}/" in f"/{rel}/":
                return True
        elif "/" not in pattern and fnmatch.fnmatch(base, pattern):
            return True
    return False


def _exclude_spec(globs: Sequence[str]) -> list[str]:
    """把 glob 列表翻成 ``git add`` 的 pathspec 排除项。

    **必须是同一一次 ``git add`` 调用里的排除**。实测对照：
    ``add -A`` 后 ``git rm --cached .env`` 的树同样干净，但密钥 blob 已经写进
    ``.git/objects``，``git fsck --lost-found`` 能把明文捞出来（``LEAKED_IN_OBJECTS``）；
    而 pathspec 排除是 ``SAFE_NOT_WRITTEN`` —— blob 根本没生成。
    """
    spec: list[str] = []
    for pattern in globs:
        spec.append(f":(exclude,glob){pattern}")
        # git 的 glob 里 ``**/x`` 不匹配根层的 ``x``，所以两种都加。
        if not pattern.startswith("**/"):
            spec.append(f":(exclude,glob)**/{pattern}")
    return spec


# ---------------------------------------------------------------------------
# 资源上限（D7）
# ---------------------------------------------------------------------------


#: D7 下限：单次检查点预算**不得低于** 4 GB（用户明确要求）。
#:
#: 这条下限高于"实测增量"一个数量级以上（实测每次检查点约 34 KB），
#: 所以它不是为了省钱，而是为了**永不因为预算而丢失检查点**：
#: 用户花钱买的磁盘，不该由我们替他省。
MIN_CHECKPOINT_BYTES: int = 4 * 1024 * 1024 * 1024


_BYTE_UNITS: dict[str, int] = {
    "": 1,
    "b": 1,
    "k": 1024,
    "kb": 1024,
    "m": 1024**2,
    "mb": 1024**2,
    "g": 1024**3,
    "gb": 1024**3,
    "t": 1024**4,
    "tb": 1024**4,
}


def _as_bytes(value: object) -> int | None:
    """把设置值解析成字节数；无法解释就返回 ``None``（由调用方回退默认）。

    设置来自 JSON 时是整数，来自配置文件/表单时可能是 ``"4gb"``、``"8192 MB"``。
    两种都认 —— 否则用户填了「4GB」却被静默忽略，是最难解释的一类失效。

    ``bool`` 是 ``int`` 的子类，必须**先**排除，否则 ``True`` 会被当成 1 字节。
    """
    if isinstance(value, bool):
        return None
    if isinstance(value, int):
        return value if value >= 0 else None
    if not isinstance(value, str):
        return None
    text = value.strip().lower().replace(" ", "").replace("_", "")
    if not text:
        return None
    number, unit = text, ""
    # 按后缀长度倒序，否则 "kb" 会被 "b" 抢先吃掉。
    for suffix in sorted(_BYTE_UNITS, key=len, reverse=True):
        if suffix and text.endswith(suffix):
            number, unit = text[: -len(suffix)], suffix
            break
    try:
        amount = float(number)
    except ValueError:
        return None
    if amount < 0 or amount != amount:  # NaN
        return None
    return int(amount * _BYTE_UNITS[unit])


def _as_bool(value: object) -> bool | None:
    """从设置值里取布尔；无法解释就返回 ``None``。

    设置可能来自 JSON（``true``）、环境变量或表单（``"1"``/``"true"``），
    两种都要认。**非法值一律回退到调用方的默认**，而 D5 的默认是"禁止"——
    解析失败时落在安全侧。
    """
    if isinstance(value, bool):
        return value
    if isinstance(value, str):
        text = value.strip().lower()
        if text in ("1", "true", "yes", "on"):
            return True
        if text in ("0", "false", "no", "off"):
            return False
    return None


@dataclass(frozen=True)
class Limits:
    """单文件与单次检查点的体积上限。

    默认值来自实测（``$TMPDIR/d7c``，1000 个文件的仓库）：

    * 首快照（含全部内容）1.4 MB；
    * 之后每次"改 5 个文件"的检查点增量约 **34 KB**；
    * 20 次检查点累计增量 692 KB。

    即"每次检查点约为仓库体积的 2.4%"。按会话 50 个检查点估算约 1.7 MB，
    全局保留 200 个约 7 MB —— 对用户 ``.git`` 是可接受的量级，
    因此默认上限取**远大于**实测的值，只用于挡住异常情况（巨型二进制、
    误提交的模型权重），而不是日常约束。

    **可配置**（D7）：用户可通过 ``resolve()`` 传入自己的设置覆盖；
    但单次预算存在硬下限 ``MIN_CHECKPOINT_BYTES``（4 GB），低于它的配置会被抬到 4 GB。
    """

    #: 单文件上限。超过则跳过并计数（不静默截断 —— 半截文件比不存更糟）。
    max_file_bytes: int = 64 * 1024 * 1024
    #: 单次检查点总量上限。**不低于** ``MIN_CHECKPOINT_BYTES``。
    max_checkpoint_bytes: int = MIN_CHECKPOINT_BYTES

    @classmethod
    def resolve(
        cls,
        settings: Mapping[str, object] | None = None,
        *,
        repo_objects_bytes: int = 0,
    ) -> Limits:
        """把用户设置解析成 ``Limits``；缺失或非法项回退到默认。

        配置键：``max_file_bytes``、``max_checkpoint_bytes``。
        ``max_checkpoint_bytes`` 无论用户写多少，都不会低于 4 GB ——
        这是 D7 的硬下限，不是建议值。
        """
        settings = settings or {}
        adaptive = adaptive_limits(
            repo_objects_bytes, override=_as_bytes(settings.get("max_checkpoint_bytes"))
        )
        file_limit = _as_bytes(settings.get("max_file_bytes"))
        if file_limit is None or file_limit <= 0:
            return adaptive
        return Limits(
            max_file_bytes=file_limit,
            max_checkpoint_bytes=adaptive.max_checkpoint_bytes,
        )


def adaptive_limits(repo_objects_bytes: int = 0, *, override: int | None = None) -> Limits:
    """按仓库现有对象体积放大预算（D7 的"自适应"）。

    规则：取 ``仓库对象体积 × 10``，但**不低于 4 GB**（``MIN_CHECKPOINT_BYTES``）。
    用户显式配置时用 ``override`` 替换自适应部分，同样受 4 GB 下限约束。

    为什么不设上界：上界只会让"用户明确要求的大预算"被静默砍掉。
    真正该防的是单文件失控（``max_file_bytes``）与磁盘不足，而不是总量。
    """
    if override is not None and override > 0:
        budget = max(MIN_CHECKPOINT_BYTES, override)
    else:
        budget = max(MIN_CHECKPOINT_BYTES, int(repo_objects_bytes) * 10)
    return Limits(max_checkpoint_bytes=budget)


# ---------------------------------------------------------------------------
# git 调用
# ---------------------------------------------------------------------------


class GitError(RuntimeError):
    """git 子命令失败（非零退出）。"""


#: 显式指定 git 可执行文件的设置项（值为绝对路径）。
#:
#: 打包运行时（Electron 主进程拉起的引擎）PATH 往往只有系统默认几项，用户自己装
#: 在别处的 git 会找不到 —— 症状是"时间线一直空白"，而原因埋在子进程异常里
#: （``[WinError 2]`` 对用户没有任何行动价值）。因此允许多一条显式路径。
GIT_BIN_ENV = "CHIRON_GIT_BIN"


def git_bin() -> str:
    """git 可执行文件名/路径：``CHIRON_GIT_BIN`` 优先，否则用 PATH 里的 ``git``。"""
    return (os.environ.get(GIT_BIN_ENV) or "").strip() or "git"


_GIT_INDEX_AND_IDENTITY_ENV = frozenset(
    {
        "GIT_INDEX_FILE",
        "GIT_AUTHOR_NAME",
        "GIT_AUTHOR_EMAIL",
        "GIT_COMMITTER_NAME",
        "GIT_COMMITTER_EMAIL",
        # 让 ``cat-file --filters`` 按目标快照的 attributes 解释。
        "GIT_ATTR_SOURCE",
    }
)


@dataclass(frozen=True)
class _GitGuard:
    top: Path
    overrides: tuple[tuple[str, str], ...]


_ACTIVE_GIT_GUARD: ContextVar[_GitGuard | None] = ContextVar("chiron_git_guard", default=None)
_P = ParamSpec("_P")
_R = TypeVar("_R")


def _git_env(index_file: Path | None = None) -> dict[str, str]:
    """Build the shared minimal Git environment plus an isolated index and fixed identity."""
    from app.tools.git_tools import _git_environment

    env = _git_environment()
    if index_file is not None:
        env["GIT_INDEX_FILE"] = str(index_file)
    env.update(
        {
            "GIT_AUTHOR_NAME": "Chiron",
            "GIT_AUTHOR_EMAIL": "chiron@local",
            "GIT_COMMITTER_NAME": "Chiron",
            "GIT_COMMITTER_EMAIL": "chiron@local",
        }
    )
    return env


def _git_argv(
    root: Path,
    *args: str,
    overrides: tuple[tuple[str, str], ...] = (),
) -> list[str]:
    from app.tools.git_tools import _GIT_SAFE_CONFIG

    cmd = [git_bin(), "--no-pager", "-C", str(root)]
    # Keep internal/checkpoint calls aligned with the device gateway while the
    # shared tool table is reused for all other settings.
    safe_config = (*_GIT_SAFE_CONFIG, ("core.alternateRefsCommand", ""))
    if os.name == "nt":
        # Git for Windows 默认仍受 MAX_PATH 限制；临时目录 + 对象库路径容易超 260 字符，
        # 导致 write-tree/commit-tree 在 Windows 上报 "Filename too long"（CI Linux 不暴露）。
        safe_config = (*safe_config, ("core.longpaths", "true"))
    for key, value in (*safe_config, *overrides):
        cmd.extend(("-c", f"{key}={value}"))
    cmd.extend(args)
    return cmd


def _run_git_unchecked(
    root: Path,
    *args: str,
    env: Mapping[str, str] | None = None,
    timeout: int = 120,
    stdin: bytes | None = None,
    overrides: tuple[tuple[str, str], ...] = (),
) -> subprocess.CompletedProcess[bytes]:
    exe = git_bin()
    cmd = _git_argv(root, *args, overrides=overrides)
    child_env = _git_env()
    if env is not None:
        for key, value in env.items():
            if key in _GIT_INDEX_AND_IDENTITY_ENV:
                child_env[key] = str(value)
    creationflags = getattr(subprocess, "CREATE_NO_WINDOW", 0) if os.name == "nt" else 0
    try:
        return subprocess.run(
            cmd,
            capture_output=True,
            input=stdin,
            stdin=subprocess.DEVNULL if stdin is None else None,
            env=child_env,
            timeout=timeout,
            creationflags=creationflags,
            check=False,
        )
    except FileNotFoundError as exc:
        raise GitError(
            f"未找到 git（git executable not found）: {exe!r}；"
            f"检查点已跳过。请安装 git，或设置环境变量 {GIT_BIN_ENV} "
            f"指向 git 可执行文件的绝对路径。"
        ) from exc
    except subprocess.TimeoutExpired as exc:
        raise GitError(
            f"git {' '.join(args)} timed out after {timeout}s "
            f"(repository too large or locked by another process)"
        ) from exc


@contextmanager
def _git_guard(root: Path) -> Iterator[None]:
    """Share one fail-closed configuration probe across a checkpoint operation."""
    active = _ACTIVE_GIT_GUARD.get()
    if active is not None and _same_dir(active.top, root):
        yield
        return

    from app.tools.git_tools import _config_overrides

    probe = _run_git_unchecked(root, "config", "--includes", "--null", "--list", timeout=30)
    if probe.returncode != 0:
        detail = probe.stderr.decode("utf-8", errors="replace").strip()
        raise GitError(f"git repository configuration probe failed: {detail or f'exit {probe.returncode}'}")
    try:
        overrides = _config_overrides(probe.stdout.decode("utf-8", errors="replace"))
    except ValueError as exc:
        raise GitError(f"git repository configuration probe failed: {exc}") from exc

    # 守卫的 key 必须是**调用方传入的 root**，不能是 `--show-toplevel`。
    #
    # 旧实现把 top 设成仓库顶层：当 root 是 monorepo 子目录时，
    #   `_run_git(inner)` 看到 active.top=outer ≠ inner → 再次 `_git_guard(inner)`
    #   → 又把 top 设成 outer → 无限递归。子目录项目（以及任何在父仓库内的项目）
    #   的检查点因此直接失败（maximum recursion depth exceeded）。
    #
    # 用 root 作为 key 后：同一次操作里的子进程调用共享同一份 overrides；
    # 不同 root（例如普通目录的影子裸仓库）各探一次，这是正确且必要的。
    token = _ACTIVE_GIT_GUARD.set(_GitGuard(top=root, overrides=overrides))
    try:
        yield
    finally:
        _ACTIVE_GIT_GUARD.reset(token)


def _guarded_git(func: Callable[_P, _R]) -> Callable[_P, _R]:
    @wraps(func)
    def wrapped(*args: _P.args, **kwargs: _P.kwargs) -> _R:
        raw_root = args[0] if args else kwargs["root"]
        with _git_guard(Path(cast("Path", raw_root))):
            return func(*args, **kwargs)

    return wrapped


def _run_git(
    root: Path,
    *args: str,
    env: Mapping[str, str] | None = None,
    timeout: int = 120,
    stdin: bytes | None = None,
) -> subprocess.CompletedProcess[bytes]:
    """Run Git with raw byte I/O after the shared repository configuration guard."""
    active = _ACTIVE_GIT_GUARD.get()
    if active is None or not _same_dir(active.top, root):
        with _git_guard(root):
            return _run_git(root, *args, env=env, timeout=timeout, stdin=stdin)
    return _run_git_unchecked(
        root,
        *args,
        env=env,
        timeout=timeout,
        stdin=stdin,
        overrides=active.overrides,
    )


def _must(proc: subprocess.CompletedProcess[bytes], what: str) -> bytes:
    if proc.returncode != 0:
        detail = proc.stderr.decode("utf-8", errors="replace").strip()
        raise GitError(f"{what} failed (exit={proc.returncode}): {detail}")
    return proc.stdout


def _has_head(root: Path, env: Mapping[str, str] | None = None) -> bool:
    """仓库是否已有 HEAD（空仓库 / unborn branch 返回 False）。

    **不能**用 ``read-tree HEAD`` 的退出码判断：对象库损坏、权限不足、索引被占用
    同样返回非 0，而旧实现会把它静默降级成「空树」—— 快照随后缺失全部已跟踪
    文件却仍标记为成功。这里先用 ``rev-parse --verify HEAD`` 把"真的没有 HEAD"
    与"读失败"分开。
    """
    proc = _run_git(root, "rev-parse", "--verify", "--quiet", "HEAD", env=env)
    return proc.returncode == 0


def _is_junction(path: Path) -> bool:
    """Windows junction 检测（Python 3.12+）；其它平台恒 False。

    ``Path.is_symlink()`` 对 junction 返回 False，而 ``os.walk(followlinks=False)``
    仍可能进入 junction —— 枚举/删除时必须单独挡一次，否则会把项目外内容收进
    快照、或在回滚删除时穿过 junction 删到项目外。
    """
    checker = getattr(path, "is_junction", None)
    try:
        return bool(checker()) if callable(checker) else False
    except OSError:
        return False



def _split_z(raw: bytes) -> list[str]:
    """按 NUL 切分 git 的输出。**唯一**可靠的解析方式。"""
    return [os.fsdecode(item) for item in raw.split(b"\0") if item]


def _same_dir(a: Path, b: Path) -> bool:
    """两个路径是否指同一个目录（跟随符号链接，Windows 大小写不敏感）。

    ``rev-parse --show-toplevel`` 输出的是 git 自己的路径风格（Windows 上是
    ``C:/Users/...`` 正斜杠），与 ``Path`` 的 ``\\`` 写法不能直接比较字符串；
    而 macOS 的 ``/var`` → ``/private/var``、Windows 的大小写差异都会让
    "同一个目录"被判成不同。因此先 ``realpath`` 再 ``normcase``。
    """
    try:
        left = os.path.normcase(os.path.realpath(a))
        right = os.path.normcase(os.path.realpath(b))
    except OSError:
        return False
    return left == right


@dataclass(frozen=True)
class RepoLayout:
    """项目根与它所在 git 仓库的关系：``root`` 是仓库顶层，还是它下面某个前缀。

    ``prefix`` 是**POSIX 风格、带结尾斜杠**的仓库内前缀（``packages/foo/``）；
    项目根就是仓库顶层时为空串。空串与非空串的差别贯穿整个模块：

    * 快照：非空时独立索引必须先裁到前缀内（:func:`_restrict_index_to_prefix`）；
    * 路径口径：``Snapshot.tree_paths`` / ``DiffPlan`` / ``restore`` 一律是
      **项目根口径**（``src/a.py``），而不是仓库根口径（``packages/foo/src/a.py``），
      因此所有 git 命令都带 ``--relative`` / 相对 cwd 的路径；
    * commit / ref 仍然写进**父仓库**的对象库与 ref 命名空间 —— 这是既定设计：
      用户的项目本来就在那个仓库里，把检查点放到别处会让 ``git gc`` 认不出它们。

    为什么不再"拒绝子目录项目"：monorepo 是常见布局，把项目根指向子目录是用户
    的正当选择。拒绝只会让这类项目完全没有还原点；正确做法是**限定快照范围**。
    """

    #: 项目根（调用方传入的 ``root``，未解析符号链接）。
    root: Path
    #: 仓库工作区顶层（``rev-parse --show-toplevel`` 的输出）。
    top: Path
    #: 项目根相对仓库顶层的前缀，POSIX 分隔、带结尾斜杠；顶层项目为空串。
    prefix: str = ""

    @property
    def nested(self) -> bool:
        """项目根是不是仓库里的子目录。"""
        return bool(self.prefix)

    def contains(self, repo_path: str) -> bool:
        """仓库根口径的路径是否落在项目根子树内（索引条目都是文件，不必判目录）。"""
        if not self.prefix:
            return True
        return repo_path.replace(os.sep, "/").startswith(self.prefix)

    def relative(self, repo_path: str) -> str:
        """仓库根口径 → 项目根口径；前缀之外的原样返回（调用方负责丢弃）。"""
        if not self.prefix:
            return repo_path
        text = repo_path.replace(os.sep, "/")
        return text[len(self.prefix):] if text.startswith(self.prefix) else text


@_guarded_git
def resolve_layout(root: Path) -> RepoLayout:
    """解析 ``root`` 所在的仓库布局；不是仓库时抛可行动的 ``GitError``。

    这是原来的 ``verify_repo_root``：**不再拒绝**"项目根嵌在父仓库里"，
    而是把前缀解析出来交给快照/回滚使用。仍会失败（并给出行动项）的只有两种：

    * 根本不在任何仓库里 —— 提示先 ``git init``；
    * 能进仓库、却拿不到可用前缀（``--show-prefix`` 失败或为空而顶层又不同）——
      此时无法确定快照边界，宁可明确失败也不生成"看起来成功、实际是父仓库"的快照。
    """
    root = Path(root)
    proc = _run_git(root, "rev-parse", "--show-toplevel")
    detail = proc.stderr.decode("utf-8", errors="replace").strip()
    if proc.returncode != 0:
        raise GitError(
            f"not a git repository: {root}"
            + (f" ({detail})" if detail else "")
            + "；检查点需要版本控制，请先在该目录执行 git init。"
        )
    top_raw = proc.stdout.decode("utf-8", errors="replace").strip()
    if not top_raw:
        # 正常仓库不会走到这里；保底也拒绝，避免"空值当成匹配"。
        raise GitError(f"git rev-parse --show-toplevel returned nothing for {root}")
    top = Path(top_raw)
    if _same_dir(top, root):
        return RepoLayout(root=root, top=top, prefix="")

    # 子目录（monorepo）：前缀决定快照边界，拿不到就只能失败。
    proc = _run_git(root, "rev-parse", "--show-prefix")
    prefix = proc.stdout.decode("utf-8", errors="replace").strip().replace("\\", "/")
    if proc.returncode != 0 or not prefix:
        raise GitError(
            f"cannot determine the project prefix inside the git repository: {root} "
            f"(repository top-level: {top_raw})；检查点无法确定快照边界，"
            "请确认项目目录位于仓库工作区内（不要是符号链接跳出去的目录），"
            "或在项目根单独 git init。"
        )
    if not prefix.endswith("/"):
        prefix += "/"
    return RepoLayout(root=root, top=top, prefix=prefix)


def verify_repo_root(root: Path) -> RepoLayout:
    """旧名保留：校验 ``root`` 在一个 git 仓库里，并返回它的 :class:`RepoLayout`。

    语义已放宽 —— 子目录项目**不再**被拒绝（见 :class:`RepoLayout` 的说明）。
    调用方拿返回值就能知道要不要走前缀裁剪；只关心"是不是仓库"的调用方可以忽略它。
    """
    return resolve_layout(root)


def _repo_objects_bytes(root: Path) -> int:
    """仓库对象库体积（用于 D7 的自适应预算）。读不到就当 0。"""
    out = _run_git(root, "count-objects", "-v")
    if out.returncode != 0:
        return 0
    for line in out.stdout.decode("utf-8", errors="replace").splitlines():
        if line.startswith("size:"):
            try:
                return int(line.split(":", 1)[1].strip()) * 1024
            except ValueError:
                return 0
    return 0


# ---------------------------------------------------------------------------
# 未跟踪文件的哈希分片存储（D4）
# ---------------------------------------------------------------------------


class UntrackedStore:
    """按内容寻址的未跟踪文件存储：``<root>/<sha256[:2]>/<sha256[2:]>``。

    为什么两字符分片：单目录放十万个文件会让 ``ls``/杀毒/备份都变慢；
    两字符 = 最多 256 个子目录，路径深度只有两层。

    **分布实测**（400 条真实 sha256 的前缀统计）：201 个不同前缀，空桶 55，
    平均 1.56 个/桶，最大的桶 6 个 —— 与随机分布的期望一致。也就是说单目录
    文件数约为总量的 1/256，十万个未跟踪文件时最深目录约 400 个，可以接受。
    （这是**前缀分布**的实测，不是磁盘占用；体积取决于内容本身，与分片无关。）

    内容寻址带来三个免费的性质：同一文件在多个检查点里**只存一份**；
    写盘前天然去重；摘要本身就是完整性校验（读回时比对，损坏立刻发现）。
    """

    def __init__(self, root: Path) -> None:
        self.root = Path(root)

    def _path(self, digest: str) -> Path:
        return self.root / digest[:2] / digest[2:]

    def put(self, data: bytes) -> str:
        digest = hashlib.sha256(data).hexdigest()
        target = self._path(digest)
        if target.exists():
            return digest  # 已有同内容 → 不重写（去重的实际落点）
        target.parent.mkdir(parents=True, exist_ok=True)
        # 先写临时文件再 replace：中途崩溃不会留下半截 blob 被后续快照误用。
        fd, tmp = tempfile.mkstemp(dir=str(target.parent), prefix=".tmp-")
        try:
            with os.fdopen(fd, "wb") as fh:
                fh.write(data)
            os.replace(tmp, target)
        except BaseException:
            try:
                os.unlink(tmp)
            except OSError:
                pass
            raise
        return digest

    def get(self, digest: str) -> bytes:
        data = self._path(digest).read_bytes()
        actual = hashlib.sha256(data).hexdigest()
        if actual != digest:
            # 内容损坏：宁可报错也不要静默恢复出一份错文件。
            raise GitError(f"untracked object corrupt: expected {digest}, got {actual}")
        return data

    def exists(self, digest: str) -> bool:
        return self._path(digest).exists()


# ---------------------------------------------------------------------------
# 快照
# ---------------------------------------------------------------------------

#: 未跟踪文件的存放策略。
#: * ``store``（D4 默认）：不进 git 对象库，进上面的分片 CAS；
#: * ``tree``：并入 git tree（``add -A``），实现简单但会污染用户 ``.git/objects``。
UntrackedMode = Literal["store", "tree"]


@dataclass(frozen=True)
class Snapshot:
    """一次快照的结果。

    ``tree`` 只覆盖**已跟踪**文件（``store`` 模式下）；未跟踪文件在 ``untracked``
    里，``path -> sha256``。两者合起来才是完整的工作区状态。
    """

    tree: str
    untracked: Mapping[str, str] = field(default_factory=dict)
    #: git 树里实际存在的路径（相对 ``root``，POSIX 分隔）。
    tree_paths: frozenset[str] = frozenset()
    #: tree 里 filemode 不是 ``100644``/``100755`` 的条目（gitlink / tree）。
    non_regular: frozenset[str] = frozenset()
    skipped_secrets: int = 0
    skipped_oversized: int = 0
    mode: UntrackedMode = "store"
    #: D+ 敏感文件的原始工作区字节：path -> CAS sha256（绕过 smudge/filter）。
    raw: Mapping[str, str] = field(default_factory=dict)
    #: 与 ``raw`` 对应的 Git 模式（100644/100755）。
    raw_modes: Mapping[str, str] = field(default_factory=dict)
    #: 建点时刻影响 EOL 的仓库配置（``core.autocrlf`` 等）。回滚时重放，
    #: 保证 tree → 工作区字节的转换与建点那一刻一致。
    git_config: Mapping[str, str] = field(default_factory=dict)

    def paths(self) -> frozenset[str]:
        """完整路径集（树内 + CAS 内）。"""
        return frozenset(self.tree_paths) | frozenset(self.untracked)


def _tree_entries(
    root: Path, tree: str, *, prefix: str = ""
) -> tuple[frozenset[str], frozenset[str]]:
    """列出树内的常规文件路径，以及非普通文件（gitlink 等）的路径。

    ``ls-tree -r -l -z`` 的格式是 ``<mode> <type> <sha> <size>\\t<path>\\0``
    （已实测）。``-z`` 不能省：否则中文路径是八进制转义的。

    ``prefix`` 非空（monorepo 子目录）时加 ``--full-name`` 并**显式**剥前缀：
    默认的 ``ls-tree`` 输出是相对 cwd 的（在子目录里调用时前缀已被 git 去掉、
    且前缀之外的条目被过滤掉）—— 那正是"看起来 0 个文件"的成因。
    显式剥前缀让口径与 :func:`diff`（``--relative``）和 :func:`restore`
    （``root / path``）保持同一个：**项目根口径**。
    """
    args = ["ls-tree", "-r", "-l", "-z"]
    if prefix:
        args.append("--full-name")
    proc = _run_git(root, *args, tree)
    if proc.returncode != 0:
        return frozenset(), frozenset()
    regular: set[str] = set()
    special: set[str] = set()
    for item in proc.stdout.split(b"\0"):
        if not item:
            continue
        meta, _, raw_path = item.partition(b"\t")
        parts = meta.split()
        if len(parts) < 3:
            continue
        mode = parts[0].decode("ascii", errors="replace")
        path = os.fsdecode(raw_path).replace(os.sep, "/")
        if prefix:
            if not path.startswith(prefix):
                # 前缀之外的条目不该出现在快照里；snapshot() 会用 --full-name
                # 复核并报错，这里只是不让它混进"项目根口径"的清单。
                continue
            path = path[len(prefix):]
        # 160000 = gitlink（嵌套仓库 / submodule），其**内部内容不在树里**。
        if mode in ("100644", "100755"):
            regular.add(path)
        else:
            special.add(path)
    return frozenset(regular), frozenset(special)


def _tree_modes(root: Path, tree: str, *, prefix: str = "") -> dict[str, str]:
    """树里常规文件的 ``path -> mode``（``100644`` / ``100755``）。

    ``restore`` 用它恢复可执行位：``shutil.move`` 落地的新文件默认是 0644，
    直接覆盖会把 0755 的脚本变成不可执行 —— 用户回滚后发现脚本"坏了"，而
    ``git status`` 只显示权限变化（甚至不显示）。
    """
    args = ["ls-tree", "-r", "-z"]
    if prefix:
        args.append("--full-name")
    proc = _run_git(root, *args, tree)
    if proc.returncode != 0:
        return {}
    out: dict[str, str] = {}
    for item in proc.stdout.split(b"\0"):
        if not item:
            continue
        meta, _, raw_path = item.partition(b"\t")
        parts = meta.split()
        if len(parts) < 3:
            continue
        mode = parts[0].decode("ascii", errors="replace")
        if mode not in ("100644", "100755"):
            continue
        path = os.fsdecode(raw_path).replace(os.sep, "/")
        if prefix:
            if not path.startswith(prefix):
                continue
            path = path[len(prefix):]
        out[path] = mode
    return out


def tree_size_bytes(root: Path, tree: str, *, prefix: str = "") -> int:
    """树里常规文件的字节总量（``ls-tree -l`` 的 size 列）。

    用于上报 ``byte_size``。只统计普通文件；symlink/gitlink 的体积不代表内容。
    """
    args = ["ls-tree", "-r", "-l", "-z"]
    if prefix:
        args.append("--full-name")
    proc = _run_git(root, *args, tree)
    if proc.returncode != 0:
        return 0
    total = 0
    for item in proc.stdout.split(b"\0"):
        if not item:
            continue
        meta, _, raw_path = item.partition(b"\t")
        parts = meta.split()
        if len(parts) < 4 or parts[0].decode("ascii", errors="replace") not in ("100644", "100755"):
            continue
        path = os.fsdecode(raw_path).replace(os.sep, "/")
        if prefix and not path.startswith(prefix):
            continue
        try:
            total += int(parts[3])
        except ValueError:
            continue
    return total


def latest_checkpoint_commit(
    root: Path,
    session_id: str,
    *,
    before_seq: int | None = None,
    index_file: Path | None = None,
) -> str | None:
    """该会话在 ``before_seq`` 之前最大的检查点 commit（用作新点的父提交）。

    ``checkpoint_hooks`` 此前从不传 ``parent_sha``，于是所有检查点都是根提交，
    与模块头"父提交是上一个检查点"的设计不符；审计/增量能力因此缺失。
    这里直接读当前仓库的 ref（shadow 裸仓库同样适用），取序号小于当前值的
    最大一个。
    """
    prefix = checkpoint_ref_prefix(session_id)
    proc = _run_git(
        root,
        "for-each-ref",
        "--format=%(refname) %(objectname)",
        prefix,
        env=_git_env(index_file),
    )
    if proc.returncode != 0:
        return None
    best_seq = -1
    best_sha: str | None = None
    for line in proc.stdout.decode("utf-8", errors="replace").splitlines():
        name, _, sha = line.strip().partition(" ")
        if not name.startswith(prefix) or not sha:
            continue
        tail = name[len(prefix):]
        head, _, _ = tail.partition("-")
        if not head.isdigit():
            continue
        seq = int(head)
        if before_seq is not None and seq >= before_seq:
            continue
        if seq > best_seq:
            best_seq = seq
            best_sha = sha
    return best_sha


def staged_paths(root: Path) -> list[str]:
    """用户暂存区里与 HEAD 不同的路径（0=无 HEAD 时退回 index 全量）。

    回滚不改 `.git/index`。如果被回滚的路径本来有暂存改动，之后执行
    「只提交已暂存内容」会把**回滚前**的旧内容提交上去 —— 用户看到的提交结果
    与工作区不一致。恢复端点用这个列表生成 ``index_stale`` 警告。
    """
    proc = _run_git(root, "diff", "--cached", "--name-only", "-z")
    if proc.returncode != 0:
        proc = _run_git(root, "ls-files", "-z")
    if proc.returncode != 0:
        return []
    return sorted({p.replace(os.sep, "/") for p in _split_z(proc.stdout)})


def index_patch(root: Path, paths: Sequence[str]) -> bytes:
    """备份"当前暂存区相对 HEAD 的改动"为可 ``git apply --cached`` 的补丁。

    回滚之后 index 仍是回滚前的内容；若用户选择把它同步到快照（或丢弃暂存），
    先留下这份补丁，反悔时能原样装回。``--binary`` 让二进制文件也能进补丁；
    ``--relative`` 让 monorepo 子目录里的路径就是项目根口径。
    """
    if not paths:
        return b""
    proc = _run_git(
        root,
        "diff", "--cached", "--binary", "--no-color", "--relative",
        # 共享 guard 把 `diff.external` 置空；不带 `--no-ext-diff` 时 git 会尝试
        # 启动一个空命令并报 "cannot spawn :"。补丁也不该用 textconv 输出。
        "--no-ext-diff", "--no-textconv",
        "--", *paths,
    )
    if proc.returncode != 0:
        raise GitError(
            "index patch failed: " + proc.stderr.decode("utf-8", errors="replace").strip()
        )
    return proc.stdout


def apply_index_action(
    root: Path, *, mode: str, paths: Sequence[str]
) -> tuple[list[str], list[tuple[str, str]]]:
    """把 ``paths`` 的暂存区同步到工作区（``stage``）或退回 HEAD（``reset``）。

    返回 ``(done, failed)``。逐路径失败会出现在 ``failed`` 里 —— 一个被占用的
    文件不该让整批操作看起来完全没发生。

    ``stage``：``git add --sparse``（cone 外路径也能暂存）；``reset``：
    ``git reset -- <paths>``，HEAD 里没有的新文件会从索引里移除、工作区保留。
    """
    picked = [p for p in paths if p]
    if not picked:
        return [], []
    if mode == "reset":
        proc = _run_git(root, "reset", "-q", "--", *picked)
        if proc.returncode == 0:
            return picked, []
        return [], [(p, proc.stderr.decode("utf-8", errors="replace").strip()) for p in picked]
    if mode == "stage":
        env = _git_env()
        if _git_add_paths(root, picked, env=env, sparse=_sparse_enabled(root)):
            return picked, []
        return [], [(p, "git add failed") for p in picked]
    raise GitError(f"unknown index mode: {mode!r}")


def _restore_parts(rel: str) -> list[str]:
    text = str(rel).replace("\\", "/").strip()
    parts = text.split("/")
    if (
        not text
        or text.startswith("/")
        or (len(text) > 1 and text[1] == ":")
        or any(part in {"", ".", ".."} for part in parts)
    ):
        raise GitError(f"invalid restore path: {rel!r}")
    return parts


def _restore_destination(root: Path, rel: str) -> Path:
    """安全落地路径：逐级校验父目录不是 symlink/junction、且解析后仍在 root 内。

    旧实现直接 ``root / path`` + ``dest.parent.mkdir``：工作区里某个父目录被换成
    指向项目外的 symlink/junction 时，回滚会把文件写到项目外；目标路径恰好是
    目录时 ``shutil.move`` 还会把文件**移进**那个目录（留下 ``0.bin``）。
    """
    root_real = Path(root).resolve()
    parts = _restore_parts(rel)
    current = root_real
    for part in parts[:-1]:
        current = current / part
        if current.is_symlink() or _is_junction(current):
            raise GitError(f"restore path escapes project root through symlink: {rel}")
        if current.exists() and not current.is_dir():
            raise GitError(f"restore parent is not a directory: {rel}")
        current.mkdir(exist_ok=True)
        if not current.resolve().is_relative_to(root_real):
            raise GitError(f"restore path escapes project root: {rel}")
    dest = current / parts[-1]
    if dest.is_symlink():
        # 目标是符号链接：替换链接本身，绝不写到链接指向的位置。
        dest.unlink()
    elif dest.is_dir():
        raise GitError(f"restore destination is a directory: {rel}")
    if not dest.parent.resolve().is_relative_to(root_real):
        raise GitError(f"restore path escapes project root: {rel}")
    return dest


def _restore_delete_target(root: Path, rel: str) -> Path:
    """删除前的安全解析：父目录必须是 root 内的真实目录。"""
    root_real = Path(root).resolve()
    parts = _restore_parts(rel)
    current = root_real
    for part in parts[:-1]:
        current = current / part
        if current.is_symlink() or _is_junction(current):
            raise GitError(f"delete path escapes project root through symlink: {rel}")
        if not current.exists():
            raise FileNotFoundError(rel)
        if not current.is_dir():
            raise GitError(f"delete parent is not a directory: {rel}")
    dest = current / parts[-1]
    if not dest.parent.resolve().is_relative_to(root_real):
        raise GitError(f"delete path escapes project root: {rel}")
    return dest


def _full_tree_paths(root: Path, tree: str) -> list[str]:
    """树的**仓库根口径**路径清单（``--full-name``）。

    只用于"快照有没有越过项目根"的复核：默认输出是相对 cwd 的，在子目录里
    前缀之外的条目会被 git 过滤掉 —— 用它复核等于自欺。
    """
    proc = _run_git(root, "ls-tree", "-r", "-z", "--name-only", "--full-name", tree)
    if proc.returncode != 0:
        return []
    return [p.replace(os.sep, "/") for p in _split_z(proc.stdout)]


def _restrict_index_to_prefix(layout: RepoLayout, env: Mapping[str, str]) -> None:
    """把独立索引里**项目根前缀之外**的条目全部摘掉（monorepo 子目录）。

    为什么必须在 ``write-tree`` 之前、且必须**显式**摘：

    * ``read-tree HEAD`` 是**仓库全局**口径 —— 索引里立刻有父仓库的所有条目；
    * ``add -u -- .`` 只更新 cwd 子树，**不会**删除别的条目；
    * 于是 ``write-tree`` 会把父仓库其它文件一起写进快照。用户以为保护了
      ``packages/foo``，实际把整个 monorepo 存了一份（还混进别人的密钥）。

    ``update-index --force-remove --stdin`` 的路径解析实测结论：**相对 cwd**。
    因此这条命令必须在**仓库顶层**执行（``-C top``）。在子目录里执行时，
    传进去的 ``other/o.py`` 会被解释成 ``packages/foo/other/o.py``，静默不匹配
    —— 退出码仍是 0，父仓库条目原封不动留在索引里。

    只删**索引条目**，不碰工作区文件、也不读 blob 内容（与密钥排除同一个理由：
    ``add`` 之后再删，明文早已落盘）。
    """
    proc = _run_git(layout.top, "ls-files", "-z", "--cached", "--full-name", env=env)
    if proc.returncode != 0:
        # 索引刚建/空仓库：没有可摘的东西；后面的 --full-name 复核会兜底。
        return
    outside = [p for p in _split_z(proc.stdout) if not layout.contains(p)]
    if not outside:
        return
    payload = b"".join(os.fsencode(p) + b"\0" for p in outside)
    proc = _run_git(
        layout.top,
        "update-index",
        "--force-remove",
        "-z",
        "--stdin",
        env=env,
        stdin=payload,
    )
    if proc.returncode != 0:
        raise GitError(
            "update-index (restrict to project prefix) failed: "
            + proc.stderr.decode("utf-8", errors="replace").strip()
        )


def _oversized_paths(root: Path, limit: int) -> set[str]:
    """找出超过单文件上限的路径，以便在 ``add`` **之前**就排除掉。

    必须在 add 之前：``add`` 之后再剔除，blob 已经落盘了 —— 与密钥那条是同一个道理。
    """
    if limit <= 0:
        return set()
    candidates: set[str] = set()
    for args in (("ls-files", "-z"), ("ls-files", "-o", "--exclude-standard", "-z")):
        proc = _run_git(root, *args)
        if proc.returncode == 0:
            candidates.update(_split_z(proc.stdout))
    oversized: set[str] = set()
    for rel in candidates:
        try:
            if (root / rel).is_file() and (root / rel).stat().st_size > limit:
                oversized.add(rel)
        except OSError:
            continue
    return oversized


@_guarded_git
def snapshot(
    root: Path,
    *,
    index_file: Path,
    store_root: Path | None = None,
    limits: Limits | None = None,
    settings: Mapping[str, object] | None = None,
    untracked_mode: UntrackedMode = "store",
) -> Snapshot:
    """把当前工作区写成 tree 对象，返回树 sha（以及未跟踪文件的 CAS 清单）。

    ``index_file`` **必须**在工作区之外（见模块头部第 1 条）。调用方通常传
    ``<appdata>/chiron/snapidx/<workspace_id>``；持久化的 index 是热态 179 ms 的来源。

    ``limits`` 显式传入时优先；否则按 ``settings``（D7 用户配置）+ 仓库对象体积
    解析 —— 单次预算硬下限 4 GB，用户设置只能往上调。

    第一步**必须**是 :func:`resolve_layout`：git 会向上找父仓库，不解析前缀就会
    把父仓库当工作区快照（见 :class:`RepoLayout`）。

    **monorepo 子目录**（``root`` 是仓库里的子目录）走同一条路径，只是多两步：
    ``read-tree HEAD`` 之后摘掉前缀之外的索引条目（:func:`_restrict_index_to_prefix`），
    ``write-tree`` 之后再复核树里没有前缀之外的路径。于是 ``tree`` 只含项目根子树，
    而路径口径仍是仓库根（tree 是仓库根的子树，``diff`` 用 ``--relative`` 转成
    项目根口径，``restore`` 用 ``cat-file <tree>:./<path>`` 反过来取）。
    """
    root = Path(root)
    layout = resolve_layout(root)
    prefix = layout.prefix
    index_file = Path(index_file)
    index_file.parent.mkdir(parents=True, exist_ok=True)
    env = _git_env(index_file)
    limits = limits or Limits.resolve(settings, repo_objects_bytes=_repo_objects_bytes(root))

    # 1) 从 HEAD 起步，让未变更文件直接继承父树 —— write-tree 只写差异 blob。
    #
    # **只有真的没有 HEAD 才能退回空树**。旧实现把所有 read-tree 失败都当成
    # "空仓库"：对象库损坏/权限不足时索引是空的，`add -u` 也没有候选，于是
    # 产出一个缺失全部已跟踪文件的树，却仍然上报 state=ok —— 后续预览/回滚
    # 都会以这个错树为准。
    if _has_head(root, env):
        _must(_run_git(root, "read-tree", "HEAD", env=env), "read-tree HEAD")
    else:
        _must(_run_git(root, "read-tree", "--empty", env=env), "read-tree empty")
    # 1.5) monorepo：read-tree 是**仓库全局**口径，必须裁到项目根子树。
    if prefix:
        _restrict_index_to_prefix(layout, env)

    oversized = _oversized_paths(root, limits.max_file_bytes)
    # 树快照**只**排除密钥，不排除噪声。
    #
    #   理由：树里只会出现"用户已跟踪"的文件（`add -u` 与 `read-tree` 都只碰已跟踪
    #   路径）。已跟踪 == 用户认为它需要版本控制。若还按 `node_modules/**`、
    #   `dist/**` 去排除，会把**名字恰好是 dist/build/out/target 的源码目录**静默
    #   剔掉 —— 那是最难排查的一类数据丢失。
    #   噪声排除只留给未跟踪文件收集（`_collect_untracked`）：那里确实绝大多数是生成物。
    spec = _exclude_spec(list(SECRET_GLOBS))
    spec += [f":(exclude,literal){p}" for p in sorted(oversized)]

    # 2) 先把索引里**已存在**的排除项摘掉。
    #
    #    pathspec 排除只作用于"这次要 add 的路径"，管不到 `read-tree HEAD` 已经
    #    带进索引的条目。实测（$TMPDIR/headenv）：用户把 `.env` 提交过一次之后，
    #    `read-tree HEAD` + `add -u -- . ':(exclude,glob).env'` 的树里**仍然有 .env**。
    #    所以必须显式 `update-index --force-remove`。
    #
    #    这条命令只删**索引条目**，不碰工作区文件，也不读 blob 内容 ——
    #    因此不会像 `add` 那样把明文写进对象库。
    staged_excluded = [
        p
        for p in _index_paths(root, env)
        if _is_excluded(p, SECRET_GLOBS) or p in oversized
    ]
    if staged_excluded:
        payload = b"".join(os.fsencode(p) + b"\0" for p in staged_excluded)
        proc = _run_git(root, "update-index", "--force-remove", "-z", "--stdin", env=env, stdin=payload)
        if proc.returncode != 0:
            raise GitError(
                "update-index failed: "
                + proc.stderr.decode("utf-8", errors="replace").strip()
            )

    # 3) 写入独立索引。
    #    ``-u``：只更新已跟踪文件（store 模式；未跟踪交给 CAS）
    #    ``-A``：含未跟踪文件（tree 模式）
    #
    #    空仓库（还没有 HEAD，也没有已跟踪文件）时 ``add`` 一个候选都没有，
    #    git 会因 `:(exclude,...)` 全不匹配而**报错退出**（实测
    #    `did not match any file(s) known to git`）。这不是失败，跳过即可 ——
    #    靠匹配 stderr 字符串来判断太脆，直接看候选集。
    add_flag = "-A" if untracked_mode == "tree" else "-u"
    has_candidates = bool(_index_paths(root, env))
    if untracked_mode == "tree" and not has_candidates:
        has_candidates = bool(_untracked_candidates(root))
    if has_candidates:
        proc = _run_git(root, "add", add_flag, "--", ".", *spec, env=env)
        if proc.returncode != 0:
            if b"did not match any file" not in proc.stderr:
                raise GitError(
                    "git add failed: " + proc.stderr.decode("utf-8", errors="replace").strip()
                )

    # 3.5) 补上"用户已暂存、但 HEAD 里还没有"的新文件。
    #
    #   这类文件**三处机制都不管**，实测（$TMPDIR/staged）确认会被静默丢掉：
    #     * `read-tree HEAD` —— HEAD 里没有它，所以索引里也没有；
    #     * `add -u`        —— 只更新"已跟踪"文件，它在 HEAD 里不叫已跟踪；
    #     * `ls-files -o`   —— 它已进索引，所以不算未跟踪。
    #   结果是「用户 git add 了 new.py，检查点里却没有 new.py」。这是最坏的一类
    #   丢失：用户已经明确表达过"这个文件要留下"。
    #
    #   从**用户自己的 index** 取路径（这里故意不传独立 env），再喂给独立索引。
    staged_new: list[str] = []
    if untracked_mode != "tree":
        staged_new = [
            p
            for p in _staged_added_paths(root)
            if not _is_excluded(p, SECRET_GLOBS) and p not in oversized and (root / p).is_file()
        ]
        if staged_new and not _git_add_paths(root, staged_new, env=env, sparse=True):
            raise GitError("git add (staged new) failed")
        # sparse-checkout：cone 外的已跟踪文件默认被 add -u 忽略。只对**工作区
        # 实际存在**的 skip-worktree 路径显式 add --sparse；缺失的不能传，否则
        # 会被记成删除（实测），让检查点丢掉 cone 外的全部已有文件。
        sparse_existing = [
            p
            for p in _outside_cone_paths(root, prefix=prefix)
            if (root / p).is_file()
            and not _is_excluded(p, SECRET_GLOBS)
            and p not in oversized
        ]
        if sparse_existing:
            _git_add_paths(root, sparse_existing, env=env, sparse=True)

    tree = _must(_run_git(root, "write-tree", env=env), "write-tree").decode("ascii").strip()

    # 4) 复核：树里**不得**有项目根前缀之外的路径。
    #
    #    这一条是 monorepo 模式的安全边界。没有它，一次前缀裁剪失败（例如上面
    #    ``update-index`` 静默不匹配）就会让快照变成"整个父仓库"，而上报的
    #    ``file_count`` 还是子目录那点数字 —— 用户永远不会发现自己的 repo 被复制
    #    进了检查点。宁可这次检查点失败（fail-open 只是少一个还原点）。
    if prefix:
        stray = [p for p in _full_tree_paths(root, tree) if not p.startswith(prefix)]
        if stray:
            preview = ", ".join(stray[:5]) + (" ..." if len(stray) > 5 else "")
            raise GitError(
                f"checkpoint snapshot leaked paths outside project root {root} "
                f"(prefix {prefix!r}): {preview}；已放弃本次快照，"
                "不会把父仓库的内容写进检查点。"
            )

    untracked: dict[str, str] = {}
    skipped = 0
    raw_blacklist = (settings or {}).get("extra_blacklist", ())
    if not isinstance(raw_blacklist, (list, tuple)):
        raw_blacklist = ()
    extra_blacklist = tuple(
        str(item) for item in raw_blacklist if item
    )
    if untracked_mode == "store":
        untracked, skipped = _collect_untracked(
            root, store_root, index_file, limits, oversized,
            extra_blacklist=extra_blacklist,
        )

    tree_paths, non_regular = _tree_entries(root, tree, prefix=prefix)
    secrets = sum(1 for p in _untracked_candidates(root) if _is_excluded(p, SECRET_GLOBS))

    return Snapshot(
        tree=tree,
        untracked=untracked,
        tree_paths=tree_paths,
        non_regular=non_regular,
        skipped_secrets=secrets,
        skipped_oversized=len(oversized) + skipped,
        mode=untracked_mode,
        git_config=read_eol_config(root),
    )


def _index_paths(root: Path, env: Mapping[str, str]) -> list[str]:
    """当前**独立 index** 里已暂存的路径（POSIX 分隔）。

    用于在 ``add`` 之前把"已经从 HEAD 继承进来"的排除项摘掉 ——
    pathspec 排除管不到索引里已存在的条目（见 ``snapshot()`` 第 2 步）。
    """
    proc = _run_git(root, "ls-files", "-z", "--cached", env=env)
    if proc.returncode != 0:
        return []
    return [p.replace(os.sep, "/") for p in _split_z(proc.stdout)]


def _staged_added_paths(root: Path) -> list[str]:
    """**用户自己的 index** 里已暂存、但 HEAD 里还没有的路径。

    这是 ``snapshot()`` 第 3.5 步的输入。不加 ``GIT_INDEX_FILE``（``_git_env()``
    已经把它清掉了），所以读到的是仓库默认 index —— 也就是用户真正的暂存区。

    没有 HEAD 时（`git init` 后还没第一次提交），``diff --cached HEAD`` 无法工作；
    此时返回 **index 里的全部路径**。旧实现返回空，导致用户在首次提交前
    `git add` 的文件既不在 tree（无 HEAD）也不在 untracked（已进 index），
    检查点直接变成 0 个文件。
    """
    if _run_git(root, "rev-parse", "--verify", "--quiet", "HEAD").returncode != 0:
        proc = _run_git(root, "ls-files", "-z")
        if proc.returncode != 0:
            return []
        return [p.replace(os.sep, "/") for p in _split_z(proc.stdout)]
    # ``--relative`` 不能省：不带它时 ``diff --cached`` 输出的是**仓库根**口径
    # （``packages/foo/new.txt``），而其余一切路径都是项目根口径（``new.txt``）。
    # 混用会让恢复时去 ``cat-file <tree>:packages/foo/new.txt`` 取到错误对象。
    proc = _run_git(
        root, "diff", "--cached", "--name-only", "-z", "--relative", "--diff-filter=A", "HEAD"
    )
    if proc.returncode != 0:
        return []
    return [p.replace(os.sep, "/") for p in _split_z(proc.stdout)]


def _sparse_enabled(root: Path) -> bool:
    proc = _run_git(root, "config", "--bool", "core.sparseCheckout")
    return proc.returncode == 0 and proc.stdout.decode("ascii", errors="replace").strip() == "true"


def cone_outside(root: Path, paths: Iterable[str], *, prefix: str = "") -> set[str]:
    """``paths`` 中位于 sparse-checkout cone **之外**的项（项目根口径）。

    与 :func:`_outside_cone_paths` 的区别是输入不是 ``ls-files`` 全集，而是调用方
    关心的候选集（回滚的 ``restored``/``added``）。回滚必须尊重 sparse：cone 外
    路径写进去之后会被 ``git sparse-checkout reapply`` 再次删掉，用户看到"回滚成功"
    而文件依旧缺失。这里把它们提前挑出来，由调用方报告成 ``sparse_skipped``。

    sparse 未启用、或老 Git 没有 ``check-rules`` 时返回空集合 —— 宁可多写一个
    cone 外文件（现状行为），也不能凭空跳过本该恢复的路径。
    """
    items = [p.replace(os.sep, "/") for p in paths if p]
    if not items or not _sparse_enabled(root):
        return set()
    repo_paths = [(prefix + p) if prefix else p for p in items]
    payload = b"".join(os.fsencode(p) + b"\0" for p in repo_paths)
    rules = _run_git(root, "sparse-checkout", "check-rules", "-z", stdin=payload)
    if rules.returncode != 0:
        return set()
    in_cone = {p.replace(os.sep, "/") for p in _split_z(rules.stdout)}
    return {
        p
        for p, repo_path in zip(items, repo_paths, strict=False)
        if repo_path not in in_cone
    }


def _outside_cone_paths(root: Path, *, prefix: str = "") -> list[str]:
    """工作区内、位于 sparse-checkout cone **之外**的已跟踪文件（项目根口径）。

    不能只看 index 的 skip-worktree 位：文件被 agent/外部重新创建后，Git 会把
    ``S`` 位清掉（实测），于是"cone 外被修改"看起来和普通跟踪文件一样，而
    ``add -u`` 仍不会更新它。这里用 ``git sparse-checkout check-rules`` 得到
    cone 内集合，再取差集；只返回调用方随后会过滤"实际存在"的候选。
    """
    if not _sparse_enabled(root):
        return []
    listed = _run_git(root, "ls-files", "-z", "--full-name")
    if listed.returncode != 0:
        return []
    full_paths = [p for p in _split_z(listed.stdout) if p]
    if not full_paths:
        return []
    payload = b"".join(os.fsencode(p) + b"\0" for p in full_paths)
    rules = _run_git(
        root, "sparse-checkout", "check-rules", "-z",
        stdin=payload,
    )
    if rules.returncode != 0:
        # 老 Git 没有 check-rules：退回 skip-worktree 位（可能漏掉被重新创建的
        # cone 外文件，但不会误删）。
        return _skip_worktree_paths(root, prefix=prefix)
    in_cone = {p.replace(os.sep, "/") for p in _split_z(rules.stdout)}
    out: list[str] = []
    for path in full_paths:
        norm = path.replace(os.sep, "/")
        if norm in in_cone:
            continue
        if prefix:
            if not norm.startswith(prefix):
                continue
            norm = norm[len(prefix):]
        out.append(norm)
    return out


def _skip_worktree_paths(root: Path, *, prefix: str = "") -> list[str]:
    """用户 index 里标记为 skip-worktree 的路径（sparse-checkout 的 cone 外文件）。

    ``git ls-files -v -z`` 的格式是 ``<flag> <path>\\0``；``S`` 表示 skip-worktree。
    这些路径默认被 ``git add`` 忽略，因此快照需要单独判断它们是否实际存在。
    ``--full-name`` + 剥前缀把路径统一成项目根口径（monorepo 子目录）。
    """
    proc = _run_git(root, "ls-files", "-v", "-z", "--full-name")
    if proc.returncode != 0:
        return []
    out: list[str] = []
    for item in _split_z(proc.stdout):
        if len(item) <= 2 or item[0] != "S" or item[1] != " ":
            continue
        path = item[2:].replace(os.sep, "/")
        if prefix:
            if not path.startswith(prefix):
                continue
            path = path[len(prefix):]
        out.append(path)
    return out


def _git_add_paths(root: Path, paths: list[str], *, env: Mapping[str, str], sparse: bool) -> bool:
    """把一组显式路径加入独立 index；返回是否成功。

    ``--sparse`` 允许更新 cone 外条目，但只应传**工作区实际存在**的路径：
    传缺失路径会把它们记成删除（实测）。老 Git 不支持 ``--sparse`` 时回退普通
    ``add``，失败只返回 False（调用方保留已有的 HEAD 内容）。
    """
    if not paths:
        return True
    payload = b"".join(os.fsencode(p) + b"\0" for p in paths)
    args = ["add"]
    if sparse:
        args.append("--sparse")
    args += ["--pathspec-from-file=-", "--pathspec-file-nul"]
    proc = _run_git(root, *args, env=env, stdin=payload)
    if proc.returncode == 0:
        return True
    if sparse:
        # 老 Git 没有 --sparse：退回普通 add（cone 外会失败/被忽略）。
        args = ["add", "--pathspec-from-file=-", "--pathspec-file-nul"]
        proc = _run_git(root, *args, env=env, stdin=payload)
        return proc.returncode == 0
    return False


def raw_diff(root: Path, raw: Mapping[str, str]) -> tuple[list[str], list[str]]:
    """目标 raw 文件相对当前工作区的 ``(restored, added)``。

    与 Git tree diff 分开：raw 路径必须按**工作区原始字节**比较，不能用 tree
    （否则 .gitattributes 变更会让 tree 相同、字节不同，或反过来）。
    """
    restored: list[str] = []
    added: list[str] = []
    for path, digest in raw.items():
        target = Path(root) / path
        if not target.is_file():
            added.append(path)
            continue
        try:
            actual = hashlib.sha256(target.read_bytes()).hexdigest()
        except OSError:
            restored.append(path)
            continue
        if actual != digest:
            restored.append(path)
    return restored, added


def merge_raw_plan(root: Path, plan: DiffPlan, raw: Mapping[str, str]) -> DiffPlan:
    """把 raw 路径从 tree diff 中摘出来，再按原始字节重新分类。

    raw 是 D+ 的“精确覆盖层”：同一路径若在 raw 里，tree diff 的
    restored/added/removed 全部让位给 raw 比较，避免两套口径同时改同一个文件。
    """
    if not raw:
        return plan
    keys = set(raw)
    raw_restored, raw_added = raw_diff(root, raw)
    restored = tuple(dict.fromkeys(
        [p for p in plan.restored if p not in keys] + raw_restored
    ))
    added = tuple(dict.fromkeys(
        [p for p in plan.added if p not in keys] + raw_added
    ))
    removed = tuple(p for p in plan.removed if p not in keys)
    return DiffPlan(
        restored=restored,
        added=added,
        removed=removed,
        protected_removed=plan.protected_removed,
        unsupported=plan.unsupported,
        type_changed=plan.type_changed,
    )


def tracked_blacklisted(
    root: Path, *, extra: Sequence[str] = ()
) -> list[str]:
    """已跟踪、但命中黑名单的路径（项目根口径）。

    这些文件不排除出 tree（排除会让 tree 不完整，allow_delete 时还可能误删），
    但检查点创建会被阻止：用户必须先 `git rm --cached` + 加入忽略规则，或移出项目。

    ``extra`` 是项目设置里的额外排除规则，与内置名单同权：命中同样阻止建点 ——
    用户既然声明"这些不要进快照"，静默把已跟踪的它们放进 tree 就违背了设置。
    """
    proc = _run_git(root, "ls-files", "-z")
    if proc.returncode != 0:
        return []
    blacklist = tuple(CHECKPOINT_BLACKLIST_GLOBS) + tuple(extra)
    return sorted(
        p.replace(os.sep, "/")
        for p in _split_z(proc.stdout)
        if _is_excluded(p, blacklist)
    )


def _untracked_candidates(root: Path) -> list[str]:
    """git 眼中的未跟踪文件（**包含** .gitignore 忽略的文件）。

    产品决策：还原点覆盖 ignored 文件（本地配置、构建产物等），但由
    `CHECKPOINT_BLACKLIST_GLOBS` 与 SECRET_GLOBS 再过滤一次。旧实现用
    `--exclude-standard`，被 .gitignore 的本地文件完全不受保护。
    """
    proc = _run_git(root, "ls-files", "-o", "-z")
    if proc.returncode != 0:
        return []
    return _split_z(proc.stdout)


def _collect_untracked(
    root: Path,
    store_root: Path | None,
    index_file: Path,
    limits: Limits,
    oversized: Iterable[str],
    extra_blacklist: Sequence[str] = (),
) -> tuple[dict[str, str], int]:
    """把未跟踪文件写进 CAS，返回 ``(path -> sha256, 跳过数)``。

    剔除规则与树模式一致：密钥与噪声都不进，超限的也跳过（并计数）。
    """
    if store_root is None:
        # 默认与 index 同目录（都在工作区之外），不再额外要求配置。
        store_root = Path(index_file).parent / "untracked"
    store = UntrackedStore(Path(store_root))
    skip = {p.replace(os.sep, "/") for p in oversized}
    manifest: dict[str, str] = {}
    skipped = 0
    total = 0
    for rel in _untracked_candidates(root):
        norm = rel.replace(os.sep, "/")
        if len(os.fsencode(norm)) > MAX_CHECKPOINT_PATH_BYTES:
            skipped += 1
            continue
        excluded = SECRET_GLOBS + NOISE_GLOBS + CHECKPOINT_BLACKLIST_GLOBS + tuple(extra_blacklist)
        if norm in skip or _is_excluded(norm, excluded):
            continue
        path = root / rel
        try:
            if not path.is_file():
                continue  # 目录、符号链接的悬空目标等都不进
            size = path.stat().st_size
        except OSError:
            continue
        if size > limits.max_file_bytes or total + size > limits.max_checkpoint_bytes:
            skipped += 1
            continue
        try:
            data = path.read_bytes()
        except OSError:
            skipped += 1
            continue
        manifest[norm] = store.put(data)
        total += size
    return manifest, skipped


# ---------------------------------------------------------------------------
# 差异（三分类）
# ---------------------------------------------------------------------------


@dataclass(frozen=True)
class DiffPlan:
    """回滚前的改动分类。

    ``removed`` **默认不会被执行** —— 它只是清单，等用户勾选。
    """

    restored: tuple[str, ...] = ()
    added: tuple[str, ...] = ()
    removed: tuple[str, ...] = ()
    #: 本会出现在 ``removed`` 但因保护列表而**被剔除**的路径。
    #: 单独列出便于排查，但绝不呈现为"可删除项"。
    protected_removed: tuple[str, ...] = ()
    #: 目标里是 gitlink / 非常规文件，内容无法恢复。
    unsupported: tuple[str, ...] = ()
    #: ``T``（类型变化：文件 ↔ 符号链接 ↔ 目录）的路径。它们同样出现在
    #: ``restored`` 里（回滚动作相同 —— 写回目标内容），单列是为了让冲突预检
    #: 能说清"这不是改了几个字，是这个路径原来是什么已经不是了"。
    type_changed: tuple[str, ...] = ()

    def is_empty(self) -> bool:
        return not (self.restored or self.added or self.removed)


def _tree_diff(root: Path, base: str, target: str) -> list[tuple[str, str]]:
    """``git diff-tree`` 的 ``(status, path)`` 列表。

    ``-z`` 下每项是 ``<status>\\0<path>\\0``（已实测）。``R``/``C`` 会多带一个路径，
    这里按状态长度跳过额外项 —— 不加 ``-M`` 时不会出现，但解析要稳。
    """
    # ``--relative`` 是这里的关键：两份树都是**仓库根口径**（monorepo 子目录下
    # 树里的路径是 ``packages/foo/src/a.txt``），而 ``_tree_entries`` /
    # ``ls-files`` 都是**项目根口径**（``src/a.txt``）。``--relative`` 在
    # ``-C root`` 的子目录里过滤并剥掉前缀，正好把树路径翻成项目根口径 ——
    # 实测 ``M\\0a.py``。不加它，``restore()`` 会拿仓库根路径去拼
    # ``root / path``，写进 ``packages/foo/packages/foo/src/a.txt``，
    # 而 ``written`` 返回空、``ok=True`` —— 用户看到"回滚成功"却没改动任何文件（实测）。
    proc = _run_git(
        root, "diff-tree", "-r", "-z", "--no-commit-id", "--relative", "--name-status", base, target
    )
    if proc.returncode != 0:
        raise GitError(
            "diff-tree failed: " + proc.stderr.decode("utf-8", errors="replace").strip()
        )
    fields = _split_z(proc.stdout)
    out: list[tuple[str, str]] = []
    i = 0
    while i < len(fields):
        status = fields[i]
        if len(status) >= 2 and status[0] in "RC":
            # R100\0old\0new\0 —— 取新路径
            if i + 2 < len(fields):
                out.append((status[0], fields[i + 2]))
            i += 3
        else:
            if i + 1 < len(fields):
                out.append((status[:1], fields[i + 1]))
            i += 2
    return out


@_guarded_git
def diff(
    root: Path,
    *,
    current: Snapshot,
    target: Snapshot,
    protected: Sequence[str] | None = None,
) -> DiffPlan:
    """算出"回到 ``target``"需要做哪些事。

    语义：

    * ``restored``：目标有、当前内容不同（或当前没有但目标有 —— 见 ``added``）；
    * ``added``：目标有、当前完全没有；
    * ``removed``：当前有、目标没有 —— **需要用户勾选才执行**。

    注意 ``diff`` 比较的是两份**快照**，不是"快照 vs 磁盘"。
    调用方要先对当前状态 ``snapshot()`` 一次，结果才反映磁盘。
    """
    guard = tuple(protected) if protected is not None else PROTECTED_GLOBS

    restored: list[str] = []
    added: list[str] = []
    removed: list[str] = []
    protected_hit: list[str] = []
    type_changed: list[str] = []

    for status, path in _tree_diff(root, current.tree, target.tree):
        if status == "A":
            added.append(path)
        elif status == "D":
            if _is_excluded(path, guard):
                protected_hit.append(path)
            else:
                removed.append(path)
        elif status == "T":
            # 类型变化（文件 ↔ 符号链接 ↔ 子模块）。动作与 M 相同（写回目标内容），
            # 但预检要能区分开：一个"改了内容"和一个"整条路径换了物种"对用户的
            # 提示完全不同，而 diff-tree 已经免费给出了这个信息。
            type_changed.append(path)
            restored.append(path)
        else:  # M
            restored.append(path)

    # 未跟踪文件按内容摘要比较。
    cur_untracked = {p.replace(os.sep, "/"): h for p, h in current.untracked.items()}
    tgt_untracked = {p.replace(os.sep, "/"): h for p, h in target.untracked.items()}
    for path, digest in tgt_untracked.items():
        if path not in cur_untracked:
            added.append(path)
        elif cur_untracked[path] != digest:
            restored.append(path)
    for path in cur_untracked:
        if path not in tgt_untracked:
            if _is_excluded(path, guard):
                protected_hit.append(path)
            else:
                removed.append(path)

    unsupported = sorted(p for p in target.non_regular if p not in target.tree_paths)

    def _uniq(items: Iterable[str]) -> tuple[str, ...]:
        seen: set[str] = set()
        out: list[str] = []
        for item in items:
            if item not in seen:
                seen.add(item)
                out.append(item)
        return tuple(out)

    return DiffPlan(
        restored=_uniq(restored),
        added=_uniq(added),
        removed=_uniq(removed),
        protected_removed=_uniq(protected_hit),
        unsupported=tuple(unsupported),
        type_changed=_uniq(type_changed),
    )


# 逐路径冲突预检

#: ``PathVerdict.kind`` 的合法取值（稳定字符串，日志/前端可直接比对）。
#:
#: * ``externally_modified`` —— 路径两侧都在，但内容与检查点记录的不同：用户在
#:   检查点之后手改过它，写回会**覆盖**这份手改；
#: * ``deleted`` —— 检查点里有、当前工作区没有：恢复是**重建**，不覆盖任何东西；
#: * ``type_changed`` —— 两侧都在但"物种"变了（文件 ↔ 符号链接 ↔ gitlink），
#:   来自 ``diff-tree`` 的 ``T``；写回会把这个路径原本是什么整个替换掉；
#: * ``untouched`` —— 两侧逐字节一致：恢复会写同一份内容，没有可担心的。
PathVerdictKind = Literal["externally_modified", "deleted", "type_changed", "untouched"]

PATH_EXTERNALLY_MODIFIED: PathVerdictKind = "externally_modified"
PATH_DELETED: PathVerdictKind = "deleted"
PATH_TYPE_CHANGED: PathVerdictKind = "type_changed"
PATH_UNTOUCHED: PathVerdictKind = "untouched"

#: 预检对"待恢复路径集合"的覆盖程度。
#:
#: * ``complete`` —— 每条待恢复路径都拿到了判定，风险面说清了；
#: * ``partial`` —— 有路径无法判定（目标里是 gitlink、树读不出来、预检本身失败）。
#:   这些路径仍会被写入，但**我们说不出**它有没有覆盖用户手改 —— 必须让用户知道；
#: * ``none`` —— 没做预检（调用方没要求），或压根没有待恢复路径。
CoverageLevel = Literal["complete", "partial", "none"]

COVERAGE_COMPLETE: CoverageLevel = "complete"
COVERAGE_PARTIAL: CoverageLevel = "partial"
COVERAGE_NONE: CoverageLevel = "none"


@dataclass(frozen=True)
class PathVerdict:
    """一条待恢复路径的"当前状态 vs 检查点记录"判定。

    ``risky`` 回答的是**唯一那个用户会关心的问题**：这次恢复会不会盖掉我的手改？
    它是预计算的字段而不是属性，因为判定规则集中在 :func:`precheck_restore`
    里，调用方（前端、网关）不该各自重新推导一遍。
    """

    #: 项目根口径的相对路径（POSIX 分隔），与 :class:`DiffPlan` 同一口径。
    path: str
    kind: PathVerdictKind
    #: 恢复这条路径是否会覆盖用户的手改 / 替换掉不同物种的条目。
    risky: bool
    #: 人类可读的补充说明（当前为空字符串时表示无需解释）。
    detail: str = ""

    @property
    def overrides_user_edit(self) -> bool:
        """:attr:`risky` 的同义可读别名 —— 调用方读代码时不用猜 ``risky`` 指什么。"""
        return self.risky


def _status_map(root: Path, current_tree: str, target_tree: str) -> dict[str, str]:
    """``path -> status``（``A``/``M``/``T``/``D``/``R``/``C``），以 target 为"目标侧"。

    这里**不新造采集**：数据源就是 :func:`diff` 用的那个 :func:`_tree_diff`。
    两份树、一次 ``diff-tree``，与预览走的是同一条 git 调用 —— 预检与预览
    因此不可能给出互相矛盾的说法。
    """
    deltas: dict[str, str] = {}
    for status, path in _tree_diff(root, current_tree, target_tree):
        deltas[path] = status
    return deltas


def _verdict_for_status(status: str | None, path: str) -> PathVerdict | None:
    """把 ``diff-tree`` 状态翻成判定；``None`` 表示"不属于恢复覆盖范围，跳过"。

    状态是 ``current_tree -> target_tree`` 的方向（见 :func:`_status_map`）：

    * ``A``：目标有、当前没有 → 恢复是重建 → ``deleted``（不 risky）；
    * ``T``：类型变化 → ``type_changed``（risky：会替换掉另一物种的条目）；
    * ``M`` / ``R`` / ``C`` 等：内容不同 → ``externally_modified``（risky）；
    * ``D``：当前有、目标没有 → 这是 ``removed`` 类，需要用户勾选才执行，
      **不是**"恢复会覆盖"的对象，因此不产出判定；
    * ``None``（两侧完全一致）→ ``untouched``。
    """
    if status == "D":
        return None
    if status == "A":
        return PathVerdict(path=path, kind=PATH_DELETED, risky=False, detail="检查点之后被删除")
    if status == "T":
        return PathVerdict(path=path, kind=PATH_TYPE_CHANGED, risky=True, detail="类型与检查点不同")
    if status is None:
        return PathVerdict(path=path, kind=PATH_UNTOUCHED, risky=False)
    return PathVerdict(path=path, kind=PATH_EXTERNALLY_MODIFIED, risky=True, detail="内容与检查点不同")


def _verdict_for_identity(path: str, target: str | None, current: str | None) -> PathVerdict | None:
    """按内容身份（sha256）判定单个路径。git 树外的路径（CAS）也走这条。

    ``target`` 是检查点记录的身份，``current`` 是当前工作区的身份；``None`` 表示
    "这一侧没有这个路径"。
    """
    if target is None:
        # 只在当前存在：属于 ``removed`` 类，同 ``D`` —— 不在恢复覆盖范围。
        return None
    if current is None:
        return PathVerdict(path=path, kind=PATH_DELETED, risky=False, detail="检查点之后被删除")
    if current != target:
        return PathVerdict(
            path=path, kind=PATH_EXTERNALLY_MODIFIED, risky=True, detail="内容与检查点不同"
        )
    return PathVerdict(path=path, kind=PATH_UNTOUCHED, risky=False)


def precheck_manifest(
    target: Mapping[str, str],
    current: Mapping[str, str],
    *,
    paths: Sequence[str] | None = None,
) -> tuple[PathVerdict, ...]:
    """纯清单版预检（无 git 树）：``path -> sha256`` 两侧对比。

    普通目录（没有 git 仓库的项目）的整个快照就是一份清单，没有树可比 ——
    但用户关心的那件事完全相同（"这次恢复会盖掉我哪几处手改"），所以判定规则
    必须与 :func:`precheck_restore` 一致，**不能**另写一套。
    """
    tgt = {p.replace(os.sep, "/"): h for p, h in target.items()}
    cur = {p.replace(os.sep, "/"): h for p, h in current.items()}
    candidates = [p.replace(os.sep, "/") for p in paths] if paths is not None else sorted(tgt)
    out: list[PathVerdict] = []
    for path in candidates:
        verdict = _verdict_for_identity(path, tgt.get(path), cur.get(path))
        if verdict is not None:
            out.append(verdict)
    out.sort(key=lambda v: v.path)
    return tuple(out)


@_guarded_git
def precheck_restore(
    root: Path,
    target_tree: str,
    current_tree: str,
    *,
    paths: Sequence[str] | None = None,
    target_untracked: Mapping[str, str] | None = None,
    current_untracked: Mapping[str, str] | None = None,
) -> tuple[PathVerdict, ...]:
    """在真正动文件之前，逐路径回答"这一条恢复会不会盖掉用户的东西"。

    ``paths`` 是**待恢复路径**（``DiffPlan.restored`` + ``added``）；``None`` 表示
    "目标树里所有与当前不同的路径"。给出 ``paths`` 时，两侧完全一致的路径也会
    产出一条 ``untouched`` 判定 —— 否则这类路径在 ``diff-tree`` 里根本不出现，
    调用方会误以为"没判定 = 有风险"。

    未跟踪文件（CAS 里的路径）不在任何树里，靠 ``target_untracked`` /
    ``current_untracked``（``path -> sha256``）单独比对；两个映射都不给时这部分
    路径不产出判定，覆盖度因此应判为 ``partial``（见 :func:`precheck_coverage`）。

    ``removed`` 类路径（当前有、目标没有）**不产出判定**：它们属于"需要用户勾选
    才执行"的那一栏，恢复默认不会碰它们。
    """
    deltas = _status_map(root, current_tree, target_tree)
    tgt_untracked = {p.replace(os.sep, "/"): h for p, h in (target_untracked or {}).items()}
    cur_untracked = {p.replace(os.sep, "/"): h for p, h in (current_untracked or {}).items()}

    if paths is None:
        candidates = [p for p, status in deltas.items() if status != "D"]
        candidates += [p for p in tgt_untracked if p not in deltas]
    else:
        candidates = [p.replace(os.sep, "/") for p in paths]

    out: list[PathVerdict] = []
    for path in candidates:
        if path in tgt_untracked or path in cur_untracked:
            verdict = _verdict_for_identity(path, tgt_untracked.get(path), cur_untracked.get(path))
        else:
            verdict = _verdict_for_status(deltas.get(path), path)
        if verdict is not None:
            out.append(verdict)
    out.sort(key=lambda v: v.path)
    return tuple(out)


def precheck_coverage(
    verdicts: Sequence[PathVerdict], *, unverifiable: Iterable[str] = ()
) -> CoverageLevel:
    """预检覆盖度。

    ``unverifiable`` 是"我们已知说不出话"的路径（目标里是 gitlink、超大/密钥被
    跳过等）。它们不产出判定，却**仍会**出现在目标快照里 —— 只要非空，覆盖度
    就只能报 ``partial``，否则用户会把"没有冲突提示"读成"切面干净"。
    """
    if any(True for _ in unverifiable):
        return COVERAGE_PARTIAL
    if not verdicts:
        return COVERAGE_NONE
    return COVERAGE_COMPLETE


# ---------------------------------------------------------------------------
# 恢复（两阶段落地）
# ---------------------------------------------------------------------------


@dataclass(frozen=True)
class RestoreResult:
    """回滚结果。

    ``failed`` 非空即"部分成功" —— 这是真实可达状态，不是理论推演：
    实测 ``chmod 444`` 的文件会让 ``cp`` 报 ``Permission denied``，
    而其余文件已经落地（实测 land1 样本）。
    此时**已落的文件不回退**（反转风险更大），并把清单交给用户。
    """

    written: tuple[str, ...] = ()
    added: tuple[str, ...] = ()
    deleted: tuple[str, ...] = ()
    #: 因为删文件而变空、随后被清掉的父目录（相对仓库根）。
    #: 单独一栏是因为它不是"删了用户的文件"，而是收拾残局。
    pruned_dirs: tuple[str, ...] = ()
    failed: tuple[tuple[str, str], ...] = ()
    #: 因为 ``allow_delete=False`` 而**没有删**的 ``removed`` 类路径。
    skipped_removed: tuple[str, ...] = ()
    #: 因为命中保护列表而从未进入"可删除项"的路径（永远不删）。
    protected_removed: tuple[str, ...] = ()
    #: 目标里有、但位于 sparse-checkout cone 之外而**没有写**的路径。
    #: 写进去也会被下次 ``reapply`` 删掉，所以如实跳过并报告。
    sparse_skipped: tuple[str, ...] = ()
    #: 因为项目未信任自定义 filter 而被中和（不执行）的 driver 名。
    #: 被中和的路径仍会落盘（按 EOL 转换后的原始 blob），只是不跑仓库里的脚本。
    filters_neutralized: tuple[str, ...] = ()
    #: 靠 ``git lfs fetch`` 懒加载后才恢复成功的路径。
    lfs_fetched: tuple[str, ...] = ()
    #: 恢复出来的空目录（快照里有、git 不跟踪）。
    metadata_dirs: tuple[str, ...] = ()
    #: 元数据恢复失败（mtime/硬链接/ADS）——内容已恢复，只是这些属性没设上。
    metadata_failed: tuple[tuple[str, str], ...] = ()
    #: 目标里是 gitlink 等无法恢复的内容。
    unsupported: tuple[str, ...] = ()
    #: 逐路径冲突预检：每条待恢复路径的"当前 vs 检查点"判定。
    #:
    #: **空元组是默认值，也是"没做预检"的意思** —— 调用方不传 ``precheck=True``
    #: 时这里就为空，既有调用方的行为与返回值一个字节都不变。要看风险面的调用方
    #: （网关回滚 API）显式打开，并读 :attr:`risky_paths` / :attr:`coverage`。
    verdicts: tuple[PathVerdict, ...] = ()
    #: 预检覆盖度；``none`` = 没做预检。见 :func:`precheck_coverage`。
    coverage: CoverageLevel = "none"

    @property
    def ok(self) -> bool:
        return not self.failed

    @property
    def risky_paths(self) -> tuple[str, ...]:
        """会被这次恢复**覆盖掉用户手改**的路径（``risky`` 判定的子集）。"""
        return tuple(v.path for v in self.verdicts if v.risky)

    @property
    def has_conflicts(self) -> bool:
        """是否存在会被覆盖的手改。**不阻断恢复** —— 只用于提示与确认弹窗。"""
        return any(v.risky for v in self.verdicts)


def _read_blob(
    root: Path,
    tree: str,
    path: str,
    *,
    attr_source: str | None = None,
    config: Mapping[str, str] | None = None,
    filter_overrides: tuple[tuple[str, str], ...] | None = None,
) -> bytes:
    """取树里的内容，并且**过 smudge 过滤器**。

    ``--filters`` 是这里唯一正确的选择（实测）：

    * ``git show <tree>:f`` 取的是仓库内的 blob，已被 ``add`` 规范化成 LF；
      在 ``core.autocrlf=true`` 下写回工作区就是 CRLF → LF 的静默篡改，
      ``git status`` 立刻变脏。
    * ``git cat-file --filters`` 会应用 ``.gitattributes`` / ``core.autocrlf``，
      还原成工作区应有的字节，``git status`` 保持为空。

    ``path`` 是**项目根**相对路径（``_tree_diff`` / ``_tree_entries`` 的口径）。
    ``cat-file`` 默认按**仓库根**解析，所以必须写成 ``<tree>:./<path>`` ——
    ``./`` 让它跟着 ``-C root`` 的工作目录走（实测：monorepo 子目录下
    ``<tree>:src/a.txt`` 报 ``path does not exist``，``<tree>:./src/a.txt`` 正常）。
    手工拼 ``rev-parse --show-prefix`` 也能对，但多一次子进程且要处理分隔符。
    """
    env = _git_env()
    if attr_source:
        # 让 smudge/clean 过滤器按**目标快照**的 .gitattributes 解释，而不是当前
        # 工作区。否则还原一个同时改了 .gitattributes 的点时，其它文件可能按
        # 新规则（EOL 等）落地，内容与那一刻不一致。老版本 git 会忽略这个变量，
        # 行为退回现状，不会报错。
        env["GIT_ATTR_SOURCE"] = attr_source
    # 重放建点时刻的 EOL 配置：``cat-file --filters`` 会读**当前** ``core.autocrlf``，
    # 用户在两次检查点之间改了它之后，同一棵树会还原出不同的换行符。
    eol = tuple(
        (key, value)
        for key in EOL_CONFIG_KEYS
        if (value := (config or {}).get(key))
    )
    if filter_overrides is None:
        # 默认路径：共享 guard 的中和照旧生效（所有仓库 filter 都不执行）。
        proc = _run_git(
            root, *_config_args(config), "cat-file", "--filters", f"{tree}:./{path}", env=env
        )
    else:
        # 显式给了信任策略：绕过 guard 的中和，只用调用方给的 filter 覆盖项 + EOL 重放。
        proc = _run_git_unchecked(
            root,
            "cat-file", "--filters", f"{tree}:./{path}",
            env=env,
            overrides=(*eol, *filter_overrides),
        )
    if proc.returncode != 0:
        raise GitError(
            f"cat-file failed for {path}: "
            + proc.stderr.decode("utf-8", errors="replace").strip()
        )
    return proc.stdout


def _retry_after_lfs_fetch(
    root: Path,
    tree: str,
    path: str,
    *,
    attr_source: str | None = None,
    config: Mapping[str, str] | None = None,
    filter_overrides: tuple[tuple[str, str], ...] | None = None,
) -> bytes | None:
    """smudge 失败且目标 blob 是 LFS 指针时，``git lfs fetch`` 后重试一次。

    返回 ``None`` = 不是 LFS 指针 / 本机没有 git-lfs / 没有远端 / fetch 失败。
    调用方据此保留原始错误 —— 这里不掩盖失败，只多给一条可能的恢复路径。
    网络请求可能很慢，``fetch`` 用独立超时；它失败不影响其它文件回滚。
    """
    probe = _run_git(root, "cat-file", "blob", f"{tree}:./{path}")
    if probe.returncode != 0 or not is_lfs_pointer(probe.stdout):
        return None
    fetch = _run_git(
        root,
        "lfs", "fetch", f"--include={path}", "--exclude=",
        timeout=300,
    )
    if fetch.returncode != 0:
        logger.info(
            "checkpoint restore: lfs fetch failed path=%s: %s",
            path, fetch.stderr.decode("utf-8", errors="replace").strip()[:300],
        )
        return None
    try:
        return _read_blob(
            root, tree, path,
            attr_source=attr_source, config=config, filter_overrides=filter_overrides,
        )
    except GitError:
        return None


@dataclass(frozen=True)
class RollbackPolicy:
    """回滚的可配置项（D5）。

    **默认禁止删除**（``allow_delete=False``）。这是刻意的：开启删除后，
    用户丢失的是"agent 新建但还没提交的文件"，而这类文件**不在 git 里**，
    删掉就只能靠检查点的 CAS 找回 —— 代价远高于"多留一个文件"。
    用户在设置里显式打开才生效，且命中 ``PROTECTED_GLOBS`` 的路径永不删。
    """

    allow_delete: bool = False

    @classmethod
    def from_settings(cls, settings: Mapping[str, object] | None = None) -> RollbackPolicy:
        """从用户设置解析。**缺失或非法一律回落到"禁止"**。

        ``settings`` 里认 ``allow_delete`` 的 JSON 布尔、``"true"``/``"1"`` 等写法；
        解析不了的字符串当作没配置 —— 宁可少删，不可误删。
        """
        value = _as_bool((settings or {}).get("allow_delete"))
        return cls(allow_delete=bool(value))


def _prune_empty_dirs(root: Path, paths: Iterable[str]) -> list[str]:
    """删除文件后清掉因此变空的父目录，向上直到 ``root``（不含）。

    不清理的话，回滚会留下一堆空目录：git 不跟踪空目录，所以 ``git status``
    依然干净，用户却看到一堆空壳。这是"回滚了但看起来没回滚"的典型困扰。

    只删**确实为空**的目录，且绝不越过 ``root``；任何异常都静默跳过
    （目录非空、被占用、权限不足都不是回滚失败）。
    """
    root = Path(root).resolve()
    removed: list[str] = []
    for rel in paths:
        parent = (root / rel).parent
        while parent != root and root in parent.parents:
            try:
                parent.rmdir()  # 只在空目录时成功
            except OSError:
                break
            removed.append(str(parent.relative_to(root)).replace(os.sep, "/"))
            parent = parent.parent
    return removed


# ---------------------------------------------------------------------------
# 文件系统元数据（空目录 / mtime / 硬链接 / ADS）
# ---------------------------------------------------------------------------

#: 元数据层级（`project_checkpoint_settings.metadata_tier`）。
#:   1 = 只记空目录（最便宜，git 本来就不跟踪它们）；
#:   2 = 再加 mode/mtime；
#:   3 = 再加硬链接分组与 Windows ADS（需要读流内容进 CAS）。
#: 层级越高，建点/上报越慢；默认 1，由项目设置显式调高。

@dataclass(frozen=True)
class FsMetadata:
    """一条文件系统元数据。``kind`` 为 ``empty_dir`` 或 ``file``。"""

    path: str
    kind: str = "file"
    mode: int = 0
    size: int = 0
    mtime_ns: int | None = None
    link_group: str = ""
    acl_sha256: str = ""
    #: Windows 备用数据流：``(name, CAS sha256, size)``。
    ads: tuple[tuple[str, str, int], ...] = ()


def _empty_dirs(root: Path, extra_blacklist: Sequence[str] = ()) -> list[str]:
    """工作区里的空目录（项目根口径），跳过密钥/噪声/黑名单目录。

    不含项目根本身：回滚不该把"项目目录存在"当成快照内容。
    """
    root = Path(root)
    out: list[str] = []
    skip = SECRET_GLOBS + NOISE_GLOBS + CHECKPOINT_BLACKLIST_GLOBS + tuple(extra_blacklist)
    for dirpath, dirnames, filenames in os.walk(root):
        base = Path(dirpath)
        kept: list[str] = []
        for name in dirnames:
            rel = (base / name).relative_to(root).as_posix()
            if name == ".git" or _is_excluded(rel, skip):
                continue
            kept.append(name)
        dirnames[:] = kept
        if base == root:
            continue
        if not dirnames and not filenames:
            out.append(base.relative_to(root).as_posix())
    return sorted(out)


def _ads_entries(path: Path, store: UntrackedStore) -> tuple[tuple[str, str, int], ...]:
    """读取 Windows 备用数据流并写进 CAS；其它平台/无权限返回空。"""
    if os.name != "nt" or not hasattr(os, "listxattr"):
        return ()
    getxattr = getattr(os, "getxattr", None)
    if getxattr is None:
        return ()
    try:
        names = os.listxattr(path)
    except OSError:
        return ()
    out: list[tuple[str, str, int]] = []
    for name in names:
        try:
            data: bytes = getxattr(path, name)
        except OSError:
            continue
        out.append((str(name), store.put(data), len(data)))
    return tuple(out)


def _windows_security_descriptor(path: Path) -> bytes | None:
    """读 Windows 安全描述符（owner/group/DACL）的自相对二进制。

    用 ctypes 直接调 ``GetNamedSecurityInfoW``：pywin32 不是依赖，而 ``icacls``
    每个文件起一个进程在大仓库上不可接受。任何失败都返回 ``None`` —— ACL 是
    增强项，不能因为它让建点失败。
    """
    if os.name != "nt":
        return None
    import ctypes
    from ctypes import wintypes

    advapi32 = ctypes.WinDLL("advapi32", use_last_error=True)
    kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)
    se_file_object = 1
    info = 0x00000001 | 0x00000002 | 0x00000004  # OWNER | GROUP | DACL
    sd = ctypes.c_void_p()
    advapi32.GetNamedSecurityInfoW.restype = wintypes.DWORD
    advapi32.GetNamedSecurityInfoW.argtypes = [
        wintypes.LPCWSTR, ctypes.c_int, wintypes.DWORD,
        ctypes.c_void_p, ctypes.c_void_p, ctypes.c_void_p, ctypes.c_void_p,
        ctypes.POINTER(ctypes.c_void_p),
    ]
    advapi32.GetSecurityDescriptorLength.restype = wintypes.ULONG
    advapi32.GetSecurityDescriptorLength.argtypes = [ctypes.c_void_p]
    kernel32.LocalFree.argtypes = [ctypes.c_void_p]
    try:
        code = advapi32.GetNamedSecurityInfoW(
            str(path), se_file_object, info, None, None, None, None, ctypes.byref(sd)
        )
        if code != 0 or not sd.value:
            return None
        length = int(advapi32.GetSecurityDescriptorLength(sd))
        if length <= 0 or length > 64 * 1024:
            return None
        return ctypes.string_at(sd, length)
    except OSError:
        return None
    finally:
        if sd.value:
            kernel32.LocalFree(sd)


def _read_acl_bytes(path: Path) -> bytes | None:
    """读 ACL 的原始字节（Windows 安全描述符 / POSIX ACL xattr）。"""
    sd = _windows_security_descriptor(path)
    if sd is not None:
        return sd
    getxattr = getattr(os, "getxattr", None)
    if getxattr is not None:
        for name in ("system.posix_acl_access", "system.posix_acl_default"):
            try:
                data: bytes = getxattr(path, name)
            except OSError:
                continue
            if data:
                return data
    return None


def _apply_acl_bytes(path: Path, data: bytes) -> None:
    """把 ACL 字节写回；不支持的平台/无权限时抛 OSError（由调用方记录）。"""
    if os.name == "nt":
        import ctypes
        from ctypes import wintypes

        advapi32 = ctypes.WinDLL("advapi32", use_last_error=True)
        info = 0x00000001 | 0x00000002 | 0x00000004
        advapi32.SetFileSecurityW.restype = wintypes.BOOL
        advapi32.SetFileSecurityW.argtypes = [
            wintypes.LPCWSTR, wintypes.DWORD, ctypes.c_void_p,
        ]
        buffer = ctypes.create_string_buffer(data, len(data))
        if not advapi32.SetFileSecurityW(str(path), info, ctypes.cast(buffer, ctypes.c_void_p)):
            raise OSError(ctypes.get_last_error(), "SetFileSecurityW failed")
        return
    if hasattr(os, "setxattr"):
        os.setxattr(path, "system.posix_acl_access", data)
        return
    raise OSError("ACL is not supported on this platform")


def collect_fs_metadata(
    root: Path,
    paths: Iterable[str],
    *,
    tier: int = 1,
    store: UntrackedStore | None = None,
    extra_blacklist: Sequence[str] = (),
) -> list[FsMetadata]:
    """按层级采集元数据；``paths`` 是快照里实际存在的文件（项目根口径）。

    只 stat 快照内的路径，不扫描整个工作区：``node_modules`` 之类被排除的目录
    本来就不该为建点增加 I/O。
    """
    if tier <= 0:
        return []
    out: list[FsMetadata] = []
    seen: set[str] = set()
    if tier >= 1:
        for rel in _empty_dirs(root, extra_blacklist):
            if rel not in seen:
                seen.add(rel)
                out.append(FsMetadata(path=rel, kind="empty_dir"))
    if tier < 2:
        return out
    for rel in paths:
        norm = str(rel).replace(os.sep, "/")
        if not norm or norm in seen:
            continue
        target = Path(root) / norm
        try:
            st = target.stat()
        except OSError:
            continue
        if not stat.S_ISREG(st.st_mode):
            continue
        seen.add(norm)
        link_group = ""
        if tier >= 3 and getattr(st, "st_nlink", 1) > 1:
            link_group = hashlib.sha256(
                f"{st.st_dev}:{st.st_ino}".encode("ascii", errors="replace")
            ).hexdigest()[:16]
        ads = _ads_entries(target, store) if (tier >= 3 and store is not None) else ()
        acl_sha256 = ""
        if tier >= 3 and store is not None:
            acl = _read_acl_bytes(target)
            if acl:
                acl_sha256 = store.put(acl)
        out.append(FsMetadata(
            path=norm,
            kind="file",
            mode=stat.S_IMODE(st.st_mode),
            size=int(st.st_size),
            mtime_ns=int(st.st_mtime_ns),
            link_group=link_group,
            acl_sha256=acl_sha256,
            ads=ads,
        ))
    return out


def _link_replace(src: Path, dst: Path) -> None:
    """把 ``dst`` 变成 ``src`` 的硬链接，且不留下"已删除未链接"的窗口。

    先在同目录建临时硬链接，再 ``os.replace`` 覆盖目标；链接失败时目标保持原样。
    """
    tmp = dst.with_name(dst.name + ".chiron-link")
    try:
        tmp.unlink()
    except FileNotFoundError:
        pass
    os.link(src, tmp)
    try:
        os.replace(tmp, dst)
    except BaseException:
        try:
            os.unlink(tmp)
        except OSError:
            pass
        raise


def apply_fs_metadata(
    root: Path,
    entries: Sequence[FsMetadata],
    *,
    store: UntrackedStore | None = None,
    affected: set[str] | None = None,
) -> tuple[list[str], list[tuple[str, str]]]:
    """恢复空目录、mtime、硬链接分组与 ADS；逐项 best-effort。

    ``affected`` 非空时只处理这些路径的文件元数据：没被回滚改动的文件不该被
    改 mtime（用户可能刚保存过它）。空目录不受此限制 —— 它们不在快照文件集里。
    """
    root = Path(root)
    dirs: list[str] = []
    failed: list[tuple[str, str]] = []

    def want(path: str) -> bool:
        return affected is None or path in affected

    # 空目录按深度升序创建（父目录先于子目录）。
    for item in sorted(entries, key=lambda e: e.path.count("/")):
        if item.kind != "empty_dir":
            continue
        try:
            (root / item.path).mkdir(parents=True, exist_ok=True)
            dirs.append(item.path)
        except OSError as exc:
            failed.append((item.path, str(exc)))

    # 硬链接：同一 link_group 里找一个存在的代表，其余用链接指向它。
    # 这里**不按 affected 过滤**：链接关系本身可能在回滚之外被打断，而内容相同
    # 时重新链接不改变任何字节。内容不同的路径已被 restore 写回快照版本，
    # 所以"存在的快照文件"必然与快照一致。
    groups: dict[str, list[str]] = {}
    for item in entries:
        if item.kind == "file" and item.link_group:
            if (root / item.path).is_file():
                groups.setdefault(item.link_group, []).append(item.path)
    for members in groups.values():
        if len(members) < 2:
            continue
        rep = members[0]
        for other in members[1:]:
            try:
                _link_replace(root / rep, root / other)
            except OSError as exc:
                failed.append((other, str(exc)))

    for item in entries:
        if item.kind != "file" or not want(item.path):
            continue
        target = root / item.path
        if not target.is_file():
            continue
        if item.mtime_ns is not None:
            try:
                os.utime(target, ns=(item.mtime_ns, item.mtime_ns))
            except OSError as exc:
                failed.append((item.path, str(exc)))
        if item.acl_sha256 and store is not None:
            try:
                _apply_acl_bytes(target, store.get(item.acl_sha256))
            except (OSError, GitError) as exc:
                failed.append((item.path, str(exc)))
        for name, digest, _size in item.ads:
            if store is None:
                continue
            setxattr = getattr(os, "setxattr", None)
            if setxattr is None:
                continue
            try:
                setxattr(target, name, store.get(digest))
            except (OSError, GitError) as exc:
                failed.append((item.path, str(exc)))
    return dirs, failed


@_guarded_git
def restore(
    root: Path,
    *,
    target: Snapshot,
    store_root: Path | None = None,
    paths: Sequence[str] | None = None,
    allow_delete: bool | None = None,
    settings: Mapping[str, object] | None = None,
    trust_filters: bool | None = None,
    protected: Sequence[str] | None = None,
    index_file: Path | None = None,
    fs_metadata: Sequence[FsMetadata] = (),
    precheck: bool = False,
) -> RestoreResult:
    """把 ``paths``（默认全部）恢复成 ``target`` 的样子。

    **两阶段**：先把所有内容取到临时目录并全部成功，再逐个落地。
    失败被压缩到第二阶段，而且逐文件报告 —— 绝不"改一半还说成功"。

    ``allow_delete`` 默认 ``None`` = 从 ``settings`` 解析，而解析不出来时
    **禁止删除**（D5：可自定义，但默认禁止）。``removed`` 类路径只报告不动作。
    显式传 ``True``/``False`` 时以它为准（内部 API 用）。

    ``precheck=True`` 时在动任何文件**之前**做逐路径冲突预检，结果写进
    :attr:`RestoreResult.verdicts` / :attr:`RestoreResult.coverage`。
    默认 ``False``：既有调用方拿到的返回值与之前**完全一样**（空元组 +
    ``coverage='none'``），不需要为一个纯诊断字段改契约。预检**不阻断**恢复 ——
    它的用途是把"这次会覆盖你哪几处手改"说清楚，决定权仍在用户手里。
    """
    root = Path(root)
    guard = tuple(protected) if protected is not None else PROTECTED_GLOBS

    if allow_delete is None:
        allow_delete = RollbackPolicy.from_settings(settings).allow_delete
    if trust_filters is None:
        trust_filters = bool(_as_bool((settings or {}).get("trust_filters")))
    filter_overrides, neutralized = filter_override_args(root, trust_all=bool(trust_filters))

    if store_root is None:
        if index_file is None:
            raise ValueError("restore() 需要 store_root 或 index_file 之一来确定 CAS 位置")
        store_root = Path(index_file).parent / "untracked"
    store = UntrackedStore(Path(store_root))

    # 用来观察"当前状态"的临时 index。**绝不复用调用方的 index**：
    # 那是快照热态缓存（179 ms 的来源），被回滚顺手覆盖会在下一次检查点
    # 触发一次无谓的全量重建。这里派生一个同目录的兄弟文件，位置仍满足
    # "index 必须在工作区之外"。
    if index_file is not None:
        probe_index = Path(index_file).with_name(Path(index_file).name + ".restore")
    else:
        probe_index = Path(store_root).parent / "restore.idx"

    current = snapshot(
        root,
        index_file=probe_index,
        store_root=Path(store_root),
        untracked_mode=target.mode,
    )
    plan = merge_raw_plan(
        root,
        diff(root, current=current, target=target, protected=guard),
        target.raw,
    )

    wanted = set(paths) if paths is not None else None
    todo = [p for p in (*plan.restored, *plan.added) if wanted is None or p in wanted]

    try:
        mode_prefix = resolve_layout(root).prefix
    except GitError:
        mode_prefix = ""
    # sparse-checkout：cone 外的目标路径不写。写了也会被 ``sparse-checkout
    # reapply`` 删掉 —— 用户会看到"回滚成功"而文件仍不在。提前挑出来报告。
    #
    # 必须在**预检之前**筛：否则预检会把一条根本不会写的路径报成 risky，
    # 用户看到的冲突清单里混着几个文件、而那几处手改其实完好无损。
    outside = cone_outside(root, todo, prefix=mode_prefix)
    sparse_skipped = tuple(p for p in todo if p in outside)
    if outside:
        todo = [p for p in todo if p not in outside]

    # 预检必须在**写任何文件之前**跑：那一刻的 ``current`` 快照才代表用户的原始
    # 工作区。放到落地之后跑，判定的就是"我们自己写过的文件"，永远 untouched。
    verdicts: tuple[PathVerdict, ...] = ()
    coverage: CoverageLevel = COVERAGE_NONE
    if precheck:
        try:
            verdicts = precheck_restore(
                root,
                target.tree,
                current.tree,
                paths=todo,
                target_untracked=target.untracked,
                current_untracked=current.untracked,
            )
            # 目标里的 gitlink / 非常规条目既不在树里、也写不出来，预检对它们
            # 说不出话 —— 只要非空，覆盖度就只能报 partial。
            coverage = precheck_coverage(verdicts, unverifiable=plan.unsupported)
        except (GitError, OSError):
            # 预检是**诊断**，不是恢复的前置条件：它失败不能连累回滚本身。
            # 如实报 ``coverage='partial'`` + 零判定，让调用方知道"这次没说清"。
            logger.warning("restore precheck failed root=%s", root, exc_info=True)
            verdicts = ()
            coverage = COVERAGE_PARTIAL

    # 目标树的文件模式：新文件默认 0644，回滚 0755 脚本时必须显式 chmod。
    target_modes = _tree_modes(root, target.tree, prefix=mode_prefix)
    target_modes.update(target.raw_modes)

    # ---- 阶段 1：全部内容先取到临时目录 ----
    stage = Path(tempfile.mkdtemp(prefix="chiron-restore-"))
    staged: list[tuple[str, Path]] = []
    failed: list[tuple[str, str]] = []
    lfs_fetched: list[str] = []
    try:
        for i, path in enumerate(todo):
            try:
                if path in target.raw:
                    data = store.get(target.raw[path])
                elif path in target.untracked:
                    data = store.get(target.untracked[path])
                else:
                    try:
                        data = _read_blob(
                            root,
                            target.tree,
                            path,
                            attr_source=target.tree,
                            config=target.git_config,
                            filter_overrides=filter_overrides,
                        )
                    except GitError:
                        # LFS 对象可能只在远端：本机优先，缺失时 lazy fetch 一次。
                        recovered = _retry_after_lfs_fetch(
                            root,
                            target.tree,
                            path,
                            attr_source=target.tree,
                            config=target.git_config,
                            filter_overrides=filter_overrides,
                        )
                        if recovered is None:
                            raise
                        data = recovered
                        lfs_fetched.append(path)
            except (GitError, OSError) as exc:
                failed.append((path, str(exc)))
                continue
            blob = stage / f"{i}.bin"
            blob.write_bytes(data)
            staged.append((path, blob))

        # ---- 阶段 2：逐个落地 ----
        written: list[str] = []
        added: list[str] = []
        written_real: set[str] = set()
        for path, blob in staged:
            try:
                dest = _restore_destination(root, path)
                existed = dest.exists()
                data = blob.read_bytes()
                # 在目标同卷写临时文件再 os.replace：跨盘时 shutil.move 会退化成
                # copy2 直接写目标，崩溃会留下截断文件；os.replace 是原子的。
                fd, tmp_name = tempfile.mkstemp(dir=str(dest.parent), prefix=".chiron-restore-")
                try:
                    with os.fdopen(fd, "wb") as fh:
                        fh.write(data)
                    # Windows 只读目标会让 os.replace 直接失败；先清只读位。
                    if existed and dest.is_file():
                        try:
                            os.chmod(dest, stat.S_IWRITE | stat.S_IREAD)
                        except OSError:
                            pass
                    os.replace(tmp_name, dest)
                except BaseException:
                    try:
                        os.unlink(tmp_name)
                    except OSError:
                        pass
                    raise
                mode = target_modes.get(path)
                if mode == "100755":
                    os.chmod(dest, 0o755)
                elif mode == "100644":
                    os.chmod(dest, 0o644)
                (written if existed else added).append(path)
                try:
                    written_real.add(os.path.normcase(str(dest.resolve())))
                except OSError:
                    pass
            except (OSError, GitError) as exc:
                failed.append((path, str(exc)))
    finally:
        shutil.rmtree(stage, ignore_errors=True)

    deleted: list[str] = []
    skipped: list[str] = []
    pruned: list[str] = []
    if allow_delete:
        for path in plan.removed:
            if wanted is not None and path not in wanted:
                continue
            try:
                target_path = _restore_delete_target(root, path)
                # Windows 大小写不敏感：若这个"待删除"路径物理上就是刚恢复的
                # 文件（Foo.ts / foo.ts），删除会把恢复结果毁掉。跳过并如实
                # 列进 skipped，用户至少知道它没被删。
                try:
                    key = os.path.normcase(str(target_path.resolve()))
                except OSError:
                    key = ""
                if key and key in written_real:
                    skipped.append(path)
                    continue
                target_path.unlink()
                deleted.append(path)
            except FileNotFoundError:
                continue
            except (OSError, GitError) as exc:
                failed.append((path, str(exc)))
        # 删完再收空目录：先收会出现"目录非空所以留着"的中间态。
        pruned = _prune_empty_dirs(root, deleted)
    else:
        skipped = list(plan.removed)

    # 元数据最后应用：硬链接需要文件已落地，mtime 需要在写完之后设。
    # 只对本次真正写过的路径设 mtime/链接，避免改动用户没被回滚的文件。
    metadata_dirs, metadata_failed = apply_fs_metadata(
        root,
        fs_metadata,
        store=store,
        affected=set(written) | set(added),
    )

    return RestoreResult(
        written=tuple(written),
        added=tuple(added),
        deleted=tuple(deleted),
        pruned_dirs=tuple(pruned),
        failed=tuple(failed),
        skipped_removed=tuple(skipped),
        protected_removed=tuple(plan.protected_removed),
        sparse_skipped=sparse_skipped,
        filters_neutralized=tuple(neutralized),
        lfs_fetched=tuple(lfs_fetched),
        metadata_dirs=tuple(metadata_dirs),
        metadata_failed=tuple(metadata_failed),
        unsupported=plan.unsupported,
        verdicts=verdicts,
        coverage=coverage,
    )


# 回滚意图（intent + compensation）

#: intent 记录的目录名（位于 ``state_dir`` 下）。与 ``snap-*.idx`` / ``untracked/``
#: / ``shadow/`` 同目录：这些文件必须一起存亡，否则"blob 还在但索引没了"这类
#: 半截状态会出现。
RESTORE_INTENT_DIR = "restore-intent"

#: 一条 intent 记录的文件名。
RESTORE_INTENT_FILENAME = "pending.json"

#: intent 记录格式版本。改动字段语义时递增，让旧文件能被识别而不是被误读。
RESTORE_INTENT_SCHEMA = 1


@dataclass(frozen=True)
class RestoreIntent:
    """一次**尚未确认完成**的回滚。

    为什么需要它：回滚是"先取内容、再逐个落地、最后删多余文件"的多步写入，
    中途崩溃（断电、OOM、用户杀进程）会留下"一半旧一半新"的工作区，而进程
    已死、没有任何内存态能说明这件事发生过。下次启动时上层只有靠这条落盘的
    记录才能判定"有个未完成回滚"，进而提示用户或自动补救。

    记录里**只放判定所需的最小信息**：写多了等于把用户工作区内容再抄一份；
    写少了（比如不记 ``started_head``）就没法回答"回滚期间 HEAD 是否被换过"。
    """

    #: 上层数据库里的检查点 id（字符串；``None`` 表示调用方没有这个概念）。
    checkpoint_id: str | None
    #: 回滚开始时的 HEAD sha；空仓库/非 git 仓库为空串。
    started_head: str
    #: UTC Unix 时间戳（秒，float）。用时间戳而不是格式化字符串是为了排序与
    #: 计算"卡了多久"，展示时再格式化。
    started_at: float
    #: 记录写入的 UTC 时间（ISO 8601）。仅供人看与跨工具对齐。
    created_at: str = ""
    #: 项目根（绝对路径）。启动探测时据此判断"这条 intent 是不是我这个项目的"。
    root: str = ""
    #: 目标树 sha（有的话）。用于事后核对"到底想回到哪份内容"。
    target_tree: str = ""
    #: 记录格式版本。
    schema: int = RESTORE_INTENT_SCHEMA

    @property
    def age_seconds(self) -> float:
        """这条 intent 已经存在多久（秒）。时钟回拨时钳到 0，不返回负数。"""
        return max(0.0, time.time() - self.started_at)

    def to_json(self) -> dict[str, object]:
        return {
            "schema": self.schema,
            "checkpoint_id": self.checkpoint_id,
            "started_head": self.started_head,
            "started_at": self.started_at,
            "created_at": self.created_at,
            "root": self.root,
            "target_tree": self.target_tree,
        }

    @classmethod
    def from_json(cls, raw: object) -> RestoreIntent | None:
        """从落盘 JSON 还原；任何不合理的数据都返回 ``None``（**不抛**）。

        宁可当作"没有未完成回滚"也不能让一个损坏的记录把引擎启动路径炸掉 ——
        这条记录本来就是崩溃之后的产物，它损坏的概率并不低。
        """
        if not isinstance(raw, dict):
            return None
        schema = raw.get("schema")
        if not isinstance(schema, int) or schema < 1:
            return None
        started_at = raw.get("started_at")
        if isinstance(started_at, bool) or not isinstance(started_at, (int, float)):
            return None
        cid = raw.get("checkpoint_id")
        return cls(
            checkpoint_id=str(cid) if cid not in (None, "") else None,
            started_head=str(raw.get("started_head") or ""),
            started_at=float(started_at),
            created_at=str(raw.get("created_at") or ""),
            root=str(raw.get("root") or ""),
            target_tree=str(raw.get("target_tree") or ""),
            schema=schema,
        )


def restore_intent_path(state_dir: Path) -> Path:
    """intent 文件位置：``<state_dir>/restore-intent/pending.json``。

    只放**一条** —— 同一时刻只应有一次回滚在跑。并发回滚各自写同一个文件会
    互相覆盖，但那种并发本身就不该发生（回滚是独占操作），而"最后写的那个
    才是真的"比"堆一堆谁也不知道哪条有效"更可判定。
    """
    return Path(state_dir) / RESTORE_INTENT_DIR / RESTORE_INTENT_FILENAME


def _write_json_atomic(path: Path, payload: Mapping[str, object]) -> None:
    """临时文件 + ``os.replace`` 写 JSON。

    必须原子：崩溃恰好落在"写了一半"时，留下的半截 JSON 会让下次启动的探测
    读到语法错误 —— 于是**真的有未完成回滚**却被判成"没有"。临时文件与目标同目录
    （同卷），``os.replace`` 才是原子的；跨盘会退化成拷贝。
    """
    path = Path(path)
    path.parent.mkdir(parents=True, exist_ok=True)
    fd, tmp_name = tempfile.mkstemp(dir=str(path.parent), prefix=".intent-", suffix=".tmp")
    try:
        with os.fdopen(fd, "w", encoding="utf-8") as fh:
            json.dump(payload, fh, ensure_ascii=False, indent=2, sort_keys=True)
            fh.write("\n")
            fh.flush()
            os.fsync(fh.fileno())
        os.replace(tmp_name, path)
    except BaseException:
        try:
            os.unlink(tmp_name)
        except OSError:
            pass
        raise


def begin_restore_intent(
    state_dir: Path,
    *,
    checkpoint_id: str | None = None,
    started_head: str = "",
    root: Path | str = "",
    target_tree: str = "",
) -> RestoreIntent:
    """回滚开始**之前**写下 intent 记录，返回它。

    顺序是刻意的：先落盘再动文件。反过来（先动文件后写记录）在最需要它的时候
    恰好没有记录 —— 崩溃窗口正是"动了几个文件之后"。

    写失败会抛 ``OSError``：这**不是** fail-open 场景。调用方若认为回滚可以不带
    补偿记录继续，自行 try/except；但静默吞掉会让"回滚中途崩溃"永久不可检测。
    """
    intent = RestoreIntent(
        checkpoint_id=str(checkpoint_id) if checkpoint_id not in (None, "") else None,
        started_head=started_head,
        started_at=time.time(),
        created_at=datetime.now(UTC).isoformat(),
        root=str(root),
        target_tree=target_tree,
    )
    _write_json_atomic(restore_intent_path(state_dir), intent.to_json())
    return intent


def finish_restore_intent(state_dir: Path, *, completed: bool = True) -> bool:
    """回滚结束后清掉 intent 记录；返回是否真的删掉了东西。

    ``completed=True`` 与 ``completed=False`` 都删：失败的回滚同样"结束了"，
    留着它会让每次启动都提示一次早就过去的失败。要区分成功/失败请用日志与
    :attr:`RestoreResult.failed` —— 那条信息属于**这次**回滚，不属于磁盘。
    参数保留是为了让调用点的意图可读。
    """
    del completed
    path = restore_intent_path(state_dir)
    try:
        path.unlink()
        return True
    except FileNotFoundError:
        return False


def pending_restore_intent(state_dir: Path) -> RestoreIntent | None:
    """探测"有没有未完成的回滚"；没有、读不出、或记录损坏都返回 ``None``。

    供上层在**启动时**调用一次（引擎启动 / 项目打开）。返回非 ``None`` 意味着
    上次回滚没有走到收尾：工作区可能一半旧一半新，应当提示用户核对，而不是
    当作什么都没发生继续干活。

    刻意不抛异常：这条路径在所有启动路径上，任何异常都会变成"引擎起不来"，
    而它保护的只是一个诊断能力。
    """
    path = restore_intent_path(state_dir)
    try:
        raw = path.read_text(encoding="utf-8")
    except (OSError, ValueError):
        return None
    try:
        payload = json.loads(raw)
    except ValueError:
        logger.warning("restore intent record is corrupt: %s", path)
        return None
    return RestoreIntent.from_json(payload)


# ---------------------------------------------------------------------------
# 提交与 ref（供 P1 使用，P0.5 只保证纯函数可测）
# ---------------------------------------------------------------------------


@_guarded_git
def commit_tree(
    root: Path,
    *,
    tree: str,
    parent: str | None = None,
    message: str = "chiron checkpoint",
    head_sha: str | None = None,
    index_file: Path | None = None,
) -> str:
    """把 tree 包成 commit，返回 commit sha。

    **父提交是上一个检查点，不是 HEAD**。用 HEAD 做父会让检查点链
    与用户的分支历史纠缠：用户 rebase/amend 之后，检查点的祖先关系就代表不了
    "会话的时间顺序"。t当时的 HEAD 记在 trailer 里，仅供审计。
    实测对照：``-p HEAD`` 得到 ``CHAIN_BROKEN``，``-p <prev_cp>`` 得到 ``CHAIN_INTACT``。

    **monorepo 子目录的 commit 也写父仓库的对象库**（既定设计）：树本身就放在那
    个库里，写别处会让 ``git gc`` 立刻把它当垃圾回收掉；ref 命名不变
    （``refs/chiron/checkpoints/<session>/...``），因此子目录项目与仓库顶层项目
    共用同一个 ref 命名空间 —— 会话 id 唯一，不会撞号。
    """
    body = message
    if head_sha:
        body += f"\n\nChiron-Head: {head_sha}"
    args = ["commit-tree", tree, "-m", body]
    if parent:
        args += ["-p", parent]
    proc = _run_git(root, *args, env=_git_env(index_file))
    return _must(proc, "commit-tree").decode("ascii").strip()


def checkpoint_ref_prefix(session_id: str) -> str:
    """某个会话所有检查点 ref 的前缀（``refs/chiron/checkpoints/<session>/``）。"""
    return f"refs/chiron/checkpoints/{session_id}/"


@_guarded_git
def list_checkpoint_refs(root: Path, session_id: str, *, index_file: Path | None = None) -> list[str]:
    """列出该会话**已存在**的检查点 ref 名（完整 refname）。

    **必须走 `for-each-ref`，不能遍历 `.git/refs/...` 目录** —— 这一点是实测换来的：

    * `git gc` 默认带 `pack-refs --all --prune`（松散对象超阈值时自动触发）。打包后
      松散文件消失、ref 只留在 `.git/packed-refs` 里。按目录枚举会读到"一个都没有"，
      于是序号回退到 1，而 `write_ref` 的 CAS（旧值必须为空）必然失败 ——
      **每次检查点创建都静默失败**（fail-open 让对话照常，用户只看到时间线不再增长）。
    * git worktree / submodule 下 `.git` 是**文件**而不是目录，`iterdir()` 直接抛
      `OSError`，同样恒回退到 1。

    `for-each-ref` 同时覆盖松散与打包 ref，也不关心 `.git` 是目录还是文件。
    命令失败时返回空列表（调用方据此从 1 开始）—— 与"没有检查点"同义，且不抛。

    **monorepo 子目录同样要读父仓库的 ref**：ref 命名不变（既定设计），
    子目录项目的检查点 ref 就落在父仓库的 `refs/chiron/**` 下。此前这里返回空，
    导致子目录项目的序号恒为 1、`write_ref` 的 CAS 必然失败 —— 时间线永远不增长。
    不相关的会话因为 ref 名里带 session_id 而天然隔离，不会互相影响序号。
    """
    prefix = checkpoint_ref_prefix(session_id)
    try:
        resolve_layout(root)
    except GitError:
        return []
    proc = _run_git(
        root,
        "for-each-ref",
        "--format=%(refname)",
        prefix,
        env=_git_env(index_file),
    )
    if proc.returncode != 0:
        return []
    out: list[str] = []
    for line in proc.stdout.decode("utf-8", errors="replace").splitlines():
        name = line.strip()
        # `for-each-ref <prefix>` 已经过滤过，这里再校验一次前缀：
        # 任何非本会话的 ref 都不该参与序号计算（否则会跳号或撞号）。
        if name.startswith(prefix):
            out.append(name)
    return out


def next_checkpoint_seq(root: Path, session_id: str, *, index_file: Path | None = None) -> int:
    """该会话下一个可用序号：已有 ref 的最大序号 + 1；一个都没有时从 1 开始。

    只认 ``<seq:06d>-<kind>`` 里那串数字（见 :func:`checkpoint_ref`）。
    """
    best = 0
    for ref in list_checkpoint_refs(root, session_id, index_file=index_file):
        tail = ref[len(checkpoint_ref_prefix(session_id)):]
        head, _, _kind = tail.partition("-")
        if head.isdigit():
            best = max(best, int(head))
    return best + 1


def checkpoint_ref(session_id: str, seq: int, kind: str) -> str:
    """检查点 ref 名。

    用真实 ref（而不是只存 sha）是为了让 ``git gc`` 认它 —— 实测 ``SURVIVED_GC``。
    但它在 ``refs/chiron/**`` 下，``git branch`` 不会列出，用户的分类面板不会多出噪音。
    """
    return f"refs/chiron/checkpoints/{session_id}/{seq:06d}-{kind}"


@_guarded_git
def write_ref(root: Path, ref: str, sha: str, *, index_file: Path | None = None) -> None:
    """CAS 写入 ref：旧值必须是"空"，因此**物理上不可能覆盖**已有检查点。

    自定义命名空间**没有 reflog**（实测 ``core.logAllRefUpdates=true`` 不覆盖它们），
    所以外部改写被发现后只能靠 DB 的 ``commit_sha`` 重建，不能靠 reflog 回溯。
    """
    proc = _run_git(root, "update-ref", ref, sha, "", env=_git_env(index_file))
    _must(proc, f"update-ref {ref}")


@_guarded_git
def read_ref(root: Path, ref: str, *, index_file: Path | None = None) -> str | None:
    """读 ref 指向的 sha；不存在返回 None（不抛异常 —— ref 缺失是**正常**的修复场景）。"""
    proc = _run_git(root, "rev-parse", "--verify", "--quiet", ref, env=_git_env(index_file))
    if proc.returncode != 0:
        return None
    value = proc.stdout.decode("ascii", errors="replace").strip()
    return value or None
