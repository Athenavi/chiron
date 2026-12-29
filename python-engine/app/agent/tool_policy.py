"""工具动作分级与参数归一化 —— 权限边界与循环检测的共同基础。

**为什么需要它**

"是否需要人工确认""是否需要二次校验""是否必须经服务端分发"，本质上取决于**动作的语义**，
而不是工具名：`shell_exec` 既能 `ls` 也能 `rm -rf`。而工具名会随插件 / Profile 变化，
用固定名单表达策略必然漂移 —— 现状 `guards.py` 里 `WRITE_TOOLS` 与 `DANGEROUS_TOOLS`
两套并列名单已经彼此不一致（例如 `browser_screenshot` 只在后者里）。

**分级**

| 级别 | 含义 | 处置 |
|---|---|---|
| ``read`` | 只读，无副作用 | 放行 |
| ``write`` | 本地副作用，可回滚（配合文件快照） | 人工确认 |
| ``delete`` | 破坏性 / 不可逆 | 人工确认 **+ 二次校验** |
| ``external`` | 触达外部业务系统 | 人工确认 **+ 二次校验**（P2 起改由 Tool Broker 分发） |

**fail-closed**

未声明级别的工具一律按 :data:`WRITE` 处理 —— 漏登记的后果是"多一次确认"，而不是"少一次"。
同理，命令类工具（`shell_exec` 等）本身能读能写能删，一律先按 :data:`DELETE` 起步，
只有明确判定为无害命令时才降级。
"""

from __future__ import annotations

import hashlib
import json
import sys
from typing import Any

READ = "read"
WRITE = "write"
DELETE = "delete"
EXTERNAL = "external"

VALID_LEVELS: frozenset[str] = frozenset({READ, WRITE, DELETE, EXTERNAL})

# ── 分级表 ────────────────────────────────────────────────────────────────

# ⚠️ 本表与 Go 侧 `internal/api/tool_policy.go` **必须同构**（语言不同、无法共享代码）：
#    **权威判定在 Go**，本表是给前端展示级别 + 本地快速拒绝的**保守镜像**。
#    该不变量由 `scripts/check_tool_policy_parity.py` 逐级别比对（漂移即失败）；改动其一必须同步另一个。
#    表里保留少量**当前注册表里没有的历史名**（read 侧 `knowledge`/`stderr_drain`/`tool`、
#    delete 侧 `kb_delete`、命令类 `execute_command`）：它们不是"漏删的死代码"，
#    而是**保守兜底** —— 旧客户端或兼容层按这些名字调用时仍按原级别处置，而不是 fail-closed 到 write。

#: 只读：不产生副作用（本地读取 + 受控检索 + 走自家 provider 的分析类）
_READ_TOOLS: frozenset[str] = frozenset(
    {
        "read_file", "read_image", "ls", "glob_files", "grep_files", "search_files", "file_analyzer",
        "git_status", "git_log", "git_diff",
        "kb_list", "kb_search", "knowledge",
        "memory_search", "recall",
        "skill_list", "skill_discover", "skill_run",
        # 压缩上下文：只改本 run 的 messages（被裁原文进 result_store 可召回），
        # 不碰文件、不触外部 ⇒ read 级。放 write 会让模型每次整理都要人点确认，
        # 而它本就是"给上下文腾地方"的低风险动作。
        "compact_conversation",
        # 图/工作流：与 Go 权威表同构（部分工具当前由工作流适配层按需注册，
        # 名字必须先在镜像里挂号，否则未注册的调用会 fail-closed 到 write）。
        "graph_templates",
        "read_subagent_result", "read_tool_result", "read_archive", "list_subagent_runs", "job_output", "job_list", "stderr_drain",
        # LSP 查询（G23）：只读工作区文件、不写盘、不连外网 ⇒ read 级。
        # 不登记就会被 fail-closed 到 write，每跳一次定义都要人确认。
        "lsp_definition", "lsp_diagnostics",
        "requirement_validate", "task_decompose", "tech_design", "prd_generate",
        "vision_analyze", "speech_to_text", "video_analyze",
        "tool",
    }
)

#: 本地写：产生副作用但**可回滚**（P1 的文件快照覆盖文件类；记忆/图/会话是本地状态）
_WRITE_TOOLS: frozenset[str] = frozenset(
    {
        "write_file", "edit_file", "replace_in_files",
        "git_commit", "git_branch",
        "remember", "media_create",
        "image_generate", "text_to_speech", "skill_generate",
        # 委派类：它们内部会执行任意工具（子 Agent 有自己的栅栏），因此在父层至少要确认一次
        "subagent", "workflow_run", "graph_run",
        "graph_create",
        # 重跑也是"再派一个作业"（会消耗 token 并复用原来的写权限），与 subagent 同级
        "rerun_subagent",
        # R5(b)：续跑/分叉同理（再派作业 + 沿原 run 的写权限，只能收紧不能放宽）
        "resume_subagent",
    }
)

#: 破坏性：不可逆（删除/终止/清除）
_DELETE_TOOLS: frozenset[str] = frozenset({"job_kill", "forget", "delete_file", "kb_delete"})

#: 触达外部系统（浏览器 / 网络 / 外部技能包）
_EXTERNAL_TOOLS: frozenset[str] = frozenset({"web_fetch", "web_search", "skill_install"})

#: 前缀规则：工具名随 action 变化（如 browser_navigate / browser_click）时用前缀兜底。
#: 规则先于精确表生效，避免"新增一个 browser_xxx 就漏登记"。
_PREFIX_LEVELS: tuple[tuple[str, str], ...] = (
    ("browser", EXTERNAL),
    ("computer", EXTERNAL),
    # cua-driver 内置 MCP 插件工具（`cua-driver_<tool>`）：完整桌面控制 = external。
    ("cua-driver", EXTERNAL),
    ("web_", EXTERNAL),
    ("mcp_", EXTERNAL),
)

_TOOL_LEVELS: dict[str, str] = {}
for _names, _level in (
    (_READ_TOOLS, READ),
    (_WRITE_TOOLS, WRITE),
    (_DELETE_TOOLS, DELETE),
    (_EXTERNAL_TOOLS, EXTERNAL),
):
    for _name in _names:
        _TOOL_LEVELS[_name] = _level

#: 命令类工具：级别取决于**命令内容**，先按最严起步，再按内容判定
COMMAND_TOOLS: frozenset[str] = frozenset(
    {"shell_exec", "execute_command", "persistent_shell", "execute_python", "run_code", "run_in_background"}
)

#: Only a parsed, single read-only invocation may be downgraded. A matching prefix is not evidence.
#:
#: 这些名字**不是**"前缀放行名单"：`tool_level` 要求整条命令解析后恰好是**一条**简单命令
#: （无操作符、无分组、无异步、无重定向、无环境赋值），并且文本没有命中沙箱的逃逸模式
#: （绝对路径 / `..` / 换行 / `$()` / 反引号 …），否则一律停在 delete（要人工 + 二次校验）。
_SAFE_SIMPLE_EXECUTABLES = frozenset(
    {"ls", "dir", "cat", "type", "head", "tail", "wc", "pwd", "echo", "which", "where", "whoami"}
)
_SAFE_VERSION_ARGV = frozenset(
    {
        ("python", "--version"), ("python3", "--version"), ("go", "version"),
        ("node", "--version"), ("npm", "--version"),
    }
)

_COMMAND_ARG_KEYS = ("command", "cmd", "script", "code", "source")


def tool_level(name: str, args: dict[str, Any] | None = None) -> str:
    """工具 + 参数 → 动作级别。

    未声明的工具返回 :data:`WRITE`（fail-closed）。命令类工具按**内容**判定：
    破坏性命令升级为 :data:`DELETE`，无害命令降为 :data:`WRITE`，其余保持 :data:`DELETE`。
    """
    base = _declared_level(name)
    if name in COMMAND_TOOLS:
        command = _command_text(args)
        if name in {"execute_python", "run_code"}:
            return DELETE
        dialect = _shell_dialect(name)
        # 普通空格分隔的简单安全命令走快速正向判定（与完整解析+文本逃逸+内联代码检查等价，
        # 不命中则回退原路径，fail-closed 语义不变）。
        if command and _is_plain_safe_simple_command(command):
            return WRITE
        # 内联代码（`python -c` / `node -e` / `deno eval` / `cmd /c` / `find -exec …`）
        # **永不降级**：它对位的是 `run_code` 那条路径 —— 代码藏在 argv 里，绕过
        # `_SAFE_SIMPLE_EXECUTABLES` 的"只读命令"口径。执行层已按 fail-closed 拒绝，
        # 这里同步把动作级别钉在 DELETE，保证需要人工确认 + 二次校验，而不是
        # 靠"恰好不在安全白名单里"这一个间接原因。
        if command:
            # 一次解析同时供内联代码与安全简单命令判定复用；语法错误按 fail-closed 留在 DELETE。
            from app.tools.sandbox import parse_shell_program

            try:
                program = parse_shell_program(command, dialect=dialect)
            except ValueError:
                return DELETE
            if _carries_inline_code(command, dialect, _program=program):
                return DELETE
            if _is_safe_simple_shell_command(command, dialect=dialect, _program=program):
                return WRITE
            # 受控工具链 / 工作区脚本：按解析后路径确认全在 workspace 内，且源码 /
            # 离线 / 内联检查与执行准入共用同一判定后，才降为 write。
            if _is_controlled_workspace_command(command, dialect, _program=program):
                return WRITE
        return DELETE
    return base


def _is_controlled_workspace_command(
        command: str, dialect: str, *, _program: Any | None = None
) -> bool:
    from app.tools.sandbox import controlled_workspace_command

    return controlled_workspace_command(command, dialect, _program=_program)


def _carries_inline_code(command: str, dialect: str, *, _program: Any | None = None) -> bool:
    """命令是否携带内联代码（判不出来也按携带处理，见 ``InlineCodeVerdict``）。"""
    from app.tools.terminal import analyse_inline_code, command_carries_inline_code

    if _program is not None:
        return analyse_inline_code(command, dialect=dialect, _program=_program).carries
    return command_carries_inline_code(command, dialect=dialect)


def _shell_dialect(tool_name: str) -> str:
    """命令类工具真正会用的 shell 方言。

    `persistent_shell` 只在 **Windows** 上走 cmd.exe；POSIX 部署（生产镜像 alpine）上它
    仍是 `/bin/sh`。此前按工具名硬编码成 `cmd`，于是 POSIX 上 `echo ok\\nrm -rf x`
    这类文本会被 cmd 词法器当成"一条命令 + 若干参数"——换行在 POSIX 是**命令分隔符**。
    """
    if tool_name == "persistent_shell" and sys.platform == "win32":
        return "cmd"
    return "posix"


_PLAIN_SAFE_CHARS = frozenset(
    "abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789_.- \t"
)


def _is_plain_safe_simple_command(command: str) -> bool:
    """可证明与原完整路径等价的普通安全命令快速判定。

    仅接受纯 ASCII 字母数字、`_ . -` 与空白且全小写的文本：不会含引号、运算符、
    重定向、赋值、路径分隔符、`$`/反引号/换行等；``split`` 结果就是单条命令的 argv。
    命中安全可执行名（或版本查询）即可直接降为 ``WRITE``；其余返回 False 回退原路径。
    """
    if not command or command != command.lower():
        return False
    if any(ch not in _PLAIN_SAFE_CHARS for ch in command):
        return False
    argv = tuple(command.split())
    if not argv:
        return False
    exe = argv[0]
    if exe in _SAFE_SIMPLE_EXECUTABLES:
        return True
    if argv in _SAFE_VERSION_ARGV:
        return True
    return exe == "git" and len(argv) == 2 and argv[1] in {"status", "log", "diff", "show"}


def _is_safe_simple_shell_command(
        command: str,
        dialect: str,
        *,
        _program: Any | None = None,
) -> bool:
    from app.tools.sandbox import parse_shell_program, text_escape_reason

    # 文本级逃逸（绝对路径 / `..` / 换行 / `$(...)` / 反引号 / UNC…）命中即**不再**降级：
    # "解析成单条命令"只说明结构简单，不说明目标在沙箱内。执行侧本来就拒这些文本，
    # 分级侧必须同样拒 —— 否则 auto 模式下它们会先被免确认放行。
    if text_escape_reason(command):
        return False
    if _program is not None:
        program = _program
    else:
        try:
            program = parse_shell_program(command, dialect=dialect)
        except ValueError:
            return False
    if program.operators or program.grouped or program.asynchronous or len(program.commands) != 1:
        return False
    parsed = program.commands[0]
    if parsed.assignments or parsed.redirections or not parsed.argv:
        return False
    argv = tuple(arg.lower() for arg in parsed.argv)
    exe = argv[0]
    if "/" in exe or "\\" in exe:
        return False
    if exe in _SAFE_SIMPLE_EXECUTABLES:
        return True
    if argv in _SAFE_VERSION_ARGV:
        return True
    return exe == "git" and len(argv) == 2 and argv[1] in {"status", "log", "diff", "show"}


def _declared_level(name: str) -> str:
    level = _TOOL_LEVELS.get(name)
    if level is not None:
        return level
    for prefix, prefixed_level in _PREFIX_LEVELS:
        if name.startswith(prefix):
            return prefixed_level
    return WRITE


def _command_text(args: dict[str, Any] | None) -> str:
    if not isinstance(args, dict):
        return ""
    for key in _COMMAND_ARG_KEYS:
        value = args.get(key)
        if isinstance(value, str) and value.strip():
            return value
    return ""


def requires_confirmation(level: str, mode: str) -> bool:
    """按会话授权模式决定是否需要人工确认。

    - ``ask``：write / delete / external 都要确认；
    - ``auto``：只有 delete / external（"仅危险工具"）—— 与改造前 `DANGEROUS_TOOLS` 等价；
    - ``yolo``：都不确认（用户显式选择跳过），但参数级硬拦截与二次校验仍然生效。

    注：命令类工具在 :func:`tool_level` 里不会低于 ``write``，所以 auto 下也会被确认 ——
    这与改造前把 `shell_exec` 放进 `DANGEROUS_TOOLS` 的行为一致。
    """
    if mode == "yolo":
        return False
    if mode == "ask":
        return level in {WRITE, DELETE, EXTERNAL}
    # auto（含未知模式：保守按 auto 处理）
    return level in {DELETE, EXTERNAL}


def requires_second_check(level: str) -> bool:
    """是否需要**二次校验**（票据绑定 + 执行前复核）。

    只有不可逆（delete）与外部触达（external）需要 —— write 有文件快照可回滚，
    给每个写操作都加一道票据校验只会让正常流程变脆。
    """
    return level in {DELETE, EXTERNAL}


#: 无论会话模式（包括 yolo）都必须人工确认的工具。
#: git_commit 在项目绑定会话里会同步影子到真实仓库、提交并用已保存的 Git 凭据推送——
#: 影响真实远端历史与凭据，不能由全自动模式静默跳过确认。与
#: internal/api/tool_policy.go 的 alwaysConfirmTools 同构。
ALWAYS_CONFIRM_TOOLS: frozenset[str] = frozenset({"git_commit"})


def requires_confirmation_for(tool_name: str, level: str, mode: str) -> bool:
    """按工具名 + 级别 + 模式判定是否需要人工确认（保留旧函数语义）。"""
    if tool_name in ALWAYS_CONFIRM_TOOLS:
        return True
    return requires_confirmation(level, mode)


def requires_second_check_for(tool_name: str, level: str) -> bool:
    """按工具名 + 级别判定是否需要服务端二次校验（票据绑定）。"""
    if tool_name in ALWAYS_CONFIRM_TOOLS:
        return True
    return requires_second_check(level)


# ── 参数归一化与哈希（票据绑定 + 重复检测共用同一份实现）────────────────────

#: 值是路径的参数键：需要规范化，否则 `./a.txt` 与 `a.txt` 会被当成两次不同的调用
_PATH_ARG_KEYS: frozenset[str] = frozenset(
    {"path", "file", "filepath", "filename", "dir", "directory", "root", "cwd", "target", "dest", "source"}
)


def _normalize_path(value: str) -> str:
    path = value.replace("\\", "/")
    while path.startswith("./"):
        path = path[2:]
    return path.rstrip("/") or path


def canonical_args(name: str, args: dict[str, Any] | None) -> dict[str, Any]:
    """归一化参数：键排序 + 字符串去空白 + 路径规范化。

    目的是让"同一个意图的不同写法"得到同一个哈希 —— 否则重复检测与票据校验都能被
    改写一下参数就绕开（`{"path":"./a.txt"}` vs `{"path":"a.txt"}`）。
    """
    if not isinstance(args, dict):
        return {}
    out: dict[str, Any] = {}
    for key in sorted(args):
        value = args[key]
        if isinstance(value, str):
            value = value.strip()
            if key.lower() in _PATH_ARG_KEYS:
                value = _normalize_path(value)
        out[key] = value
    return out


def args_hash(name: str, args: dict[str, Any] | None) -> str:
    """(工具名, 归一化参数) 的稳定短哈希 —— 票据绑定与重复检测的判据。"""
    payload = json.dumps(
        {"name": name, "args": canonical_args(name, args)},
        ensure_ascii=False,
        sort_keys=True,
        default=str,
    )
    return hashlib.sha256(payload.encode("utf-8")).hexdigest()[:32]
