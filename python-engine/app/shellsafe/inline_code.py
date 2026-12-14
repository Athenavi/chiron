"""argv 层面的"内联代码"判定（纯标准库，不 import 任何 app 内模块）。

**为什么需要它**

``run_code`` / ``execute_python`` 提交的代码会被 :mod:`app.tools.code_guard` 的静态
AST 守卫拦住，但 ``shell_exec("python -c 'import os; os.system(...)'")`` 把同一段程序
藏进了 **argv**：命令文本层的逃逸正则（``sandbox._ESCAPE_PATTERNS``）只看路径与元字符，
可执行名白名单只看 ``python`` 这个名字 —— 三层防护全部通过，真正要执行的代码一次都
没被看过。判据必须收敛到**一个**函数，否则权限层与执行层各写一份、迟早漂移
（Reasonix 的 ``internal/safety/shellsafe.ArgvCarriesInlineCode`` 就是因为两份漂移才抽出来的）。

**判定口径**

* :func:`argv_carries_inline_code` 返回 :class:`InlineCodeVerdict`，**三态**：
  ``True`` 携带 / ``False`` 不携带 / ``None`` 判不出来。``None`` **不是**放行：
  消费方应当用 :attr:`InlineCodeVerdict.treated_as_inline`（或 :func:`carries_inline_code`）
  按"携带"处理 —— 这就是 fail-closed。只有 ``False`` 才允许跳过代码检查。
* ``carries`` 只回答"**argv 里**有没有代码"。程序从别处来的情形（``python -`` /
  ``python -m 模块`` / ``python 脚本.py``）由 ``program_source`` 表达，
  对应 Reasonix 的 ``ArgvTakesProgramFromStdin``。``stdin`` 与 ``module`` 两种来源
  同样意味着"宿主读不到源码"，调用方切不可当成"没有代码"。

**边界**

* 纯静态：不做变量展开、不读文件、不起进程、不连网络。
* 不解析命令文本 —— argv 由调用方给（通常来自
  ``app.tools.sandbox.parse_shell_program``）；文件系统可见性、可执行名白名单是沙箱层的事。
* 嵌套只对"把**命令串**交给解释器"的形态展开（``sh -c`` / ``cmd /c`` /
  ``pwsh -Command``），最多 :data:`MAX_NESTING_DEPTH` 层。``python -c`` 内部再拼出来的
  命令**看不到**（那是代码层的活，交给 ``code_guard``）。
* 只认**标志**，不认"代码藏在数据里"的形态：``python <<EOF`` 这类由
  ``program_source == "stdin"`` 表达，不在这里判。
"""

from __future__ import annotations

import re
import shlex
from collections.abc import Iterable, Sequence
from dataclasses import dataclass

__all__ = [
    "MAX_NESTING_DEPTH",
    "SOURCE_INLINE",
    "SOURCE_MODULE",
    "SOURCE_SCRIPT",
    "SOURCE_STDIN",
    "SOURCE_UNKNOWN",
    "InlineCodeVerdict",
    "argv_carries_inline_code",
    "argv_takes_program_from_stdin",
    "carries_inline_code",
    "executable_base",
    "flatten_verdicts",
    "inline_code_bodies",
    "is_inline_code_interpreter",
]

#: 嵌套解析层数上限。``sh -c 'sh -c "sh -c ..."'`` 可以无限套下去，
#: 超过上限按"不确定"收口（继续当携带处理），不递归到栈溢出。
MAX_NESTING_DEPTH = 4

#: ``program_source`` 取值：代码就在 argv 里（``python -c`` / ``sh -c``）。
SOURCE_INLINE = "inline"
#: 程序是已安装模块（``python -m pytest``），源码不在 argv 也不在工作区。
SOURCE_MODULE = "module"
#: 程序从标准输入读（``python -`` / 裸 ``python`` 配 here-doc），源码不可见。
SOURCE_STDIN = "stdin"
#: 程序是脚本文件（``python x.py`` / ``node index.js``），文件宿主可读。
SOURCE_SCRIPT = "script"
#: 判不出来。
SOURCE_UNKNOWN = "unknown"

#: Windows 可执行后缀（与 ``sandbox._normalize_exe`` 同一张表，避免两处口径不一）。
_WINDOWS_EXE_SUFFIXES: tuple[str, ...] = (".exe", ".cmd", ".bat", ".com")

#: POSIX shell 家族：只有一个 ``-c`` 形态，且短开关可组合（``-lc`` / ``-ec``）。
_POSIX_SHELLS = frozenset({"bash", "dash", "fish", "ksh", "mksh", "sh", "zsh"})

#: PowerShell：参数大小写不敏感，``-Command`` 有 ``-c`` 等等价拼写。
_POWERSHELLS = frozenset({"powershell", "pwsh"})

#: awk 家族：程序是**位置参数**，只有 ``-f`` / ``--file`` 才让它来自文件。
_AWK_FAMILY = frozenset({"awk", "gawk", "mawk", "nawk"})

#: 单标志解释器 → 该解释器接受的内联标志拼写。
#:
#: ``deno`` 的 ``eval`` 在 :func:`_deno_verdict` 里单独处理，这里的条目只用来
#: 让 :func:`is_inline_code_interpreter` 认得它（成员与拼写同表，见模块 docstring）。
_SIMPLE_INLINE_FLAGS: dict[str, tuple[str, ...]] = {
    "node": ("-e", "--eval", "-p", "--print"),
    "bun": ("-e", "--eval", "-p", "--print"),
    "deno": ("eval",),
    "perl": ("-e",),
    "ruby": ("-e",),
    "lua": ("-e",),
    "luajit": ("-e",),
    "r": ("-e",),
    "rscript": ("-e",),
    "osascript": ("-e",),
    "php": ("-r",),
    "python": ("-c",),
    "pypy": ("-c",),
}

#: 程序名别名：拼写不同但规则相同。
#:
#: ``py`` / ``pyw`` 是 Windows 启动器，``pythonw`` 是无控制台解释器，``nodejs``
#: 是老名字 —— 不归一会让 ``pythonw -c ...`` 整条漏过去。
_ALIASES: dict[str, str] = {
    "py": "python",
    "pyw": "python",
    "pythonw": "python",
    "nodejs": "node",
}

#: 版本后缀归一：``python3.12`` / ``python3`` / ``pypy3`` / ``perl5.36`` 与基名同规则。
#: 不归一的话 ``python3.12 -c ...`` 会整条漏过去 —— 而它比 ``python3`` 更常见。
_VERSION_SUFFIX = re.compile(r"^(python|pypy|perl|php|ruby|lua|node)(\d+(?:\.\d+)*)$")

#: 组合短开关：``-pe`` ≡ ``-p -e``（node / bun 常见写法）。
#: 只对**纯 ASCII 字母、2~3 位**的簇做组合展开，避免 ``-Werror`` 这类值被当成 ``-e``。
_FLAG_CLUSTER = re.compile(r"^-[A-Za-z]{2,3}$")

#: 无法静态确定的片段：变量展开 / 命令替换 / cmd 的 ``%VAR%`` 与延迟展开 ``!VAR!``。
#: 命中时**不能**判成"不携带"，只能报不确定。
_UNRESOLVED = re.compile(r"\$\{|\$\(|\$[A-Za-z_(]|`|%[A-Za-z_][A-Za-z0-9_]*%|![A-Za-z_][A-Za-z0-9_]*!")

#: 未知程序上出现这些标志时，足以说明"它可能在接受内联代码" ⇒ 不能判成不携带。
#:
#: **刻意不含单字母短标志**（``-c`` / ``-e`` / ``-r``）：在 ``grep -e`` /
#: ``tar -c`` / ``sort -r`` 里它们与代码毫无关系，拿它当证据只会把大量无害命令
#: 抬成"不确定"，进而让调用方误杀。长标志（``--eval`` / ``--source`` /
#: ``-command`` …）足够长、足够专指，才构成证据。
_STRONG_INLINE_HINTS: tuple[str, ...] = (
    "--eval",
    "--source",
    "--eval-file",
    "-command",
    "-encodedcommand",
    "/c",
    "/k",
    "eval",
)

#: 拆分嵌套命令串时认作"命令分隔符"的 token（``shlex`` 已保证引号内的不被拆开）。
_COMMAND_SEPARATORS = frozenset({";", ";;", "&", "&&", "|", "||"})

#: 把参数**原样当作另一条命令**执行的程序/内建：只看到它们自己，永远判不出内层
#: 程序是什么，因此一律按"携带"处理（fail-closed），而不是当成"没有代码"。
_INDIRECT_EXEC_BASES = frozenset({"eval", "source", ".", "xargs"})

#: 包装器：只是替下一个程序做前置动作（改环境、提权、忽略挂断），
#: 真正的程序在它们之后 —— 必须剥掉再判，否则 ``nohup python -c ...`` 整条漏过。
_WRAPPER_BASES = frozenset({"command", "builtin", "exec", "nohup", "sudo", "env"})

#: 包装器里"后面还要跟一个值"的开关（``sudo -u root`` / ``env -u NAME``）。
_WRAPPER_VALUE_FLAGS: dict[str, frozenset[str]] = {
    "sudo": frozenset({"-u", "-g", "-p", "-C", "-h", "-r", "-t", "-T", "-U"}),
    "env": frozenset({"-u", "--unset", "-C", "--chdir", "-P"}),
    "exec": frozenset({"-a"}),
}

#: 包装器里"不带值"的开关。不在表里的短开关一律按"无法判定"处理：
#: 猜错一个开关的语义，就等于放行一条没被看过的命令。
_WRAPPER_FLAGS: dict[str, frozenset[str]] = {
    "sudo": frozenset(
        {"-E", "-H", "-n", "-S", "-b", "-i", "-s", "-k", "-K", "-A", "-B", "-P", "-N", "-M"}
    ),
    "env": frozenset({"-i", "--ignore-environment", "-0", "--null", "-v", "--debug"}),
    "command": frozenset({"-p"}),
    "exec": frozenset({"-c", "-l"}),
    "nohup": frozenset({"--help", "--version"}),
    "builtin": frozenset(),
}

#: ``env`` 的环境赋值前缀（``A=1`` / ``PATH=/x``）。
_ENV_ASSIGNMENT = re.compile(r"^[A-Za-z_][A-Za-z0-9_]*=")

#: ``find`` 里"把 argv 交给另一个程序执行"的原语。``-ok`` / ``-okdir`` 会先问人，
#: 但问完照样执行 —— 对静态判定而言与 ``-exec`` 等价。
_FIND_EXEC_PRIMARIES = frozenset({"-exec", "-execdir", "-ok", "-okdir"})

#: CPython 里"开关 + 独立的值 token"形态：漏判会把它的值误认成脚本名
#: （与 ``sandbox._PYTHON_VALUE_OPTS`` 同口径）。
_PY_VALUE_OPTS = frozenset({"-X", "-W", "--check-hash-based-pycs"})


@dataclass(frozen=True)
class InlineCodeVerdict:
    """一次 argv 判定的结果。

    Attributes:
        carries: ``True`` 携带内联代码 / ``False`` 不携带 / ``None`` 判不出来。
            ``None`` 必须由调用方按携带处理（fail-closed），见 :attr:`treated_as_inline`。
        interpreter: 归一化后的解释器名（``argv[0]`` 的 basename，小写、去版本后缀）。
        flag: 命中的标志**原样拼写**（``-c`` / ``--eval`` / ``/c`` / ``eval`` …），
            判成不携带时为 ``None``。
        code: 该标志携带的代码字符串。缺操作数时为 ``None`` —— 那仍然是"携带"，
            只是内容不可得，不能因此当成没问题。
        program_source: 程序来源，见 :data:`SOURCE_INLINE` 等常量。
        evidence: 中文判定依据，用于审计与报错文案。
        nested: 嵌套判定（``sh -c '...'`` / ``cmd /c ...`` 里的内层 argv）。
    """

    carries: bool | None
    interpreter: str | None = None
    flag: str | None = None
    code: str | None = None
    program_source: str = SOURCE_UNKNOWN
    evidence: str = ""
    nested: tuple[InlineCodeVerdict, ...] = ()

    @property
    def certain(self) -> bool:
        """判定是否确定（``None`` 表示不确定）。"""
        return self.carries is not None

    @property
    def treated_as_inline(self) -> bool:
        """**消费口径**：只有确定不携带时才为 ``False``。

        权限层、证据层、代码检查层都应读这个属性而不是 ``carries`` —— 否则
        "判不出来"会被当成"没问题"，正是要堵的那个缺口。
        """
        return self.carries is not False


def executable_base(command: str) -> str:
    """程序名归一：去引号、取 basename、去 Windows 后缀、小写。

    路径与裸名必须归一到同一个名字，否则 ``C:\\Program Files\\Python\\python.exe``
    与 ``python`` 会分成两类，攻击者换一种写法就换一类。

    Args:
        command: 原始程序名（可能是带引号的绝对路径）。

    Returns:
        小写 basename；``command`` 为空时返回 ``""``。
    """
    name = (command or "").strip()
    if len(name) >= 2 and name[0] == name[-1] and name[0] in "\"'":
        name = name[1:-1].strip()
    cut = max(name.rfind("/"), name.rfind("\\"))
    if cut >= 0:
        name = name[cut + 1 :]
    lowered = name.strip().lower()
    for suffix in _WINDOWS_EXE_SUFFIXES:
        if lowered.endswith(suffix) and len(lowered) > len(suffix):
            return lowered[: -len(suffix)]
    return lowered


def _canonical_base(base: str) -> str:
    """把别名与版本后缀归一到表里的基名。"""
    alias = _ALIASES.get(base)
    if alias is not None:
        return alias
    matched = _VERSION_SUFFIX.match(base)
    if matched is not None:
        return matched.group(1)
    return base


def _is_known_interpreter(base: str) -> bool:
    """``base`` 是否是登记在案的内联解释器（含 ``awk`` / ``cmd`` 等特殊形态）。"""
    canonical = _canonical_base(base)
    return (
        canonical in _AWK_FAMILY
        or canonical in _POSIX_SHELLS
        or canonical in _POWERSHELLS
        or canonical == "cmd"
        or canonical in _SIMPLE_INLINE_FLAGS
    )


def is_inline_code_interpreter(program: str) -> bool:
    """``program`` 是否"运行交给它的源码"而不是"执行某个固定操作"。

    与 :func:`argv_carries_inline_code` 用同一张表：成员与拼写同源，一个程序不会
    对某个调用方是解释器、对另一个调用方是不认识的程序。
    """
    return _is_known_interpreter(executable_base(program))


def argv_carries_inline_code(argv: Sequence[str], *, _depth: int = 0) -> InlineCodeVerdict:
    """判断 ``argv`` 是否"在调用里携带了一段程序"。

    Args:
        argv: 已经 token 化的一条命令（不含 shell 操作符）；``argv[0]`` 是程序。
        _depth: 内部递归层数，调用方不要传。

    Returns:
        :class:`InlineCodeVerdict`。``carries is None`` 表示判不出来，
        调用方**必须**按携带处理（见 :attr:`InlineCodeVerdict.treated_as_inline`）。
    """
    args = [str(item) for item in argv]
    if not args:
        return InlineCodeVerdict(carries=False, evidence="argv 为空，没有可执行的程序")
    if _depth > MAX_NESTING_DEPTH:
        return InlineCodeVerdict(
            carries=None,
            evidence=f"嵌套超过 {MAX_NESTING_DEPTH} 层，不再继续静态展开，按不确定处理",
        )
    base = executable_base(args[0])
    if not base:
        return InlineCodeVerdict(carries=None, evidence="程序名为空，无法判定")

    # 单元素且本身就是一条命令行（Windows 上 `cmd /c` 的实参常长这样）：
    # 先摊平成 argv 再判。真可执行路径含空格（`C:\Program Files\...`）不会误拆 ——
    # 只有「首个 token 是登记在案的解释器」时才采纳拆分结果。
    if len(args) == 1:
        flattened, problem = _flatten_command_string(args[0])
        if problem is not None:
            return problem
        if flattened is not None:
            return argv_carries_inline_code(flattened, _depth=_depth)

    return _analyse(base, args[1:], depth=_depth)


def _flatten_command_string(text: str) -> tuple[list[str] | None, InlineCodeVerdict | None]:
    """把"一整条命令行"摊平成 argv。

    只处理 ``argv`` 只有一个元素、而那个元素本身像一条完整命令行的情形（Windows 上
    ``cmd /c`` 的实参、或者把已经拼好的命令串直接丢进来的调用方）。

    Returns:
        ``(tokens, None)`` = 拆分成立；``(None, verdict)`` = 应该直接返回该 verdict；
        ``(None, None)`` = 不是这种形态，交给常规分派。
    """
    if " " not in text and "\t" not in text:
        return None, None
    looks_like_interpreter = _is_known_interpreter(executable_base(text))
    try:
        tokens = shlex.split(text, posix=True)
    except ValueError:
        if not looks_like_interpreter:
            return None, None
        return None, InlineCodeVerdict(
            carries=None,
            evidence=f"程序名含空白且无法拆分成 argv：{text!r}，按不确定处理",
        )
    if len(tokens) >= 2 and _is_known_interpreter(executable_base(tokens[0])):
        return tokens, None
    if looks_like_interpreter and any(token.startswith("-") for token in tokens[1:]):
        # 整串的 basename 是解释器、但拆开来的首 token 不是 —— 典型是
        # 「带空格的绝对路径 + 开关」，而开关的语义取决于路径边界到底在哪。
        # 这种形状无法可靠还原 ⇒ 报不确定，不能当成"没有代码"。
        return None, InlineCodeVerdict(
            carries=None,
            evidence=(
                f"{text!r} 是含空格的程序路径或命令串，无法可靠拆分成 argv，"
                "无法确定是否携带内联代码，按携带处理"
            ),
        )
    return None, None


def _wrapper_verdict(base: str, args: list[str], *, depth: int) -> InlineCodeVerdict:
    """剥掉 ``sudo`` / ``env`` / ``command`` / ``nohup`` … 再判它们真正运行的程序。

    ``nohup python -c '…'`` 里的代码在**第二个** token 之后，只看 ``nohup`` 一个名字
    永远判成"不携带"。剥掉包装器与其开关后递归判定，才能看到真正的解释器。
    """
    canonical = _canonical_base(base)

    # `command -v` / `-V` 只报告名字如何解析，不执行任何程序（与 Reasonix 同口径）。
    if canonical == "command":
        for arg in args:
            if arg == "--" or not arg.startswith("-"):
                break
            if "v" in arg[1:] or "V" in arg[1:]:
                return InlineCodeVerdict(
                    carries=False,
                    interpreter=base,
                    evidence="command -v/-V 只查询命令解析结果，不执行程序",
                )

    index = 0
    while index < len(args):
        arg = args[index]
        if arg == "--":
            index += 1
            break
        if canonical == "env" and _ENV_ASSIGNMENT.match(arg):
            index += 1
            continue
        if not arg.startswith("-") or arg == "-":
            break
        flag = arg.split("=", 1)[0]
        if flag in _WRAPPER_VALUE_FLAGS.get(canonical, frozenset()):
            index += 2
            continue
        if flag in _WRAPPER_FLAGS.get(canonical, frozenset()):
            index += 1
            continue
        # 认不出的开关：不知道它是否吃掉了真正的程序名 ⇒ 不能判成"不携带"。
        return InlineCodeVerdict(
            carries=None,
            interpreter=base,
            evidence=f"{base} 的开关 {arg!r} 语义未知，看不到它后面真正运行的程序",
        )

    rest = args[index:]
    if not rest:
        return InlineCodeVerdict(
            carries=None,
            interpreter=base,
            evidence=f"{base} 之后没有给出要运行的程序",
        )
    nested = argv_carries_inline_code(rest, _depth=depth + 1)
    if nested.carries is False:
        return InlineCodeVerdict(
            carries=False,
            interpreter=base,
            evidence=f"{base} 包装的 {' '.join(rest)} 不携带内联代码",
        )
    return InlineCodeVerdict(
        carries=nested.carries,
        interpreter=nested.interpreter or base,
        flag=nested.flag,
        code=nested.code,
        program_source=nested.program_source,
        evidence=f"{base} 包装的命令：{nested.evidence}",
        nested=nested.nested,
    )


def _find_exec_end(args: Sequence[str], start: int) -> int:
    """``-exec`` argv 的终止符下标；找不到返回 ``-1``。

    ``find`` 在第一个 ``;`` 处收尾，在 ``+`` 处收尾的前提是它前面紧挨着 ``{}``；
    其他 ``+`` 只是普通参数。``;`` 在 shell 解析阶段会被切成命令分隔符，因此
    argv 层通常看不到它 —— 那种情形按"无法判定"处理，而不是当成没有 ``-exec``。
    """
    for index in range(start, len(args)):
        if args[index] == ";":
            return index
        if args[index] == "+" and index > start and args[index - 1] == "{}":
            return index
    return -1


def _find_verdict(base: str, args: list[str], *, depth: int) -> InlineCodeVerdict:
    """``find -exec`` / ``-execdir`` / ``-ok`` / ``-okdir`` 会把 argv 交给别的程序执行。"""
    for index, arg in enumerate(args):
        if arg not in _FIND_EXEC_PRIMARIES:
            continue
        end = _find_exec_end(args, index + 1)
        if end < 0:
            return InlineCodeVerdict(
                carries=None,
                interpreter=base,
                evidence=(
                    f"find 的 {arg} 没有可识别的终止符"
                    "（`;` 在解析阶段已被切成命令分隔符），无法判定它执行什么"
                ),
            )
        inner = args[index + 1 : end]
        if not inner:
            return InlineCodeVerdict(
                carries=None,
                interpreter=base,
                evidence=f"find 的 {arg} 后面没有程序",
            )
        nested = argv_carries_inline_code(inner, _depth=depth + 1)
        if nested.treated_as_inline:
            return InlineCodeVerdict(
                carries=nested.carries,
                interpreter=nested.interpreter or base,
                flag=nested.flag,
                code=nested.code,
                program_source=nested.program_source,
                evidence=f"find {arg} 执行：{nested.evidence}",
                nested=nested.nested,
            )
    return InlineCodeVerdict(
        carries=False,
        interpreter=base,
        evidence="find 没有把 argv 交给其他程序执行，或交给的程序不携带内联代码",
    )


def _analyse(base: str, tail: Sequence[str], *, depth: int) -> InlineCodeVerdict:
    """按解释器分派判定；末尾统一做"不确定"收口。"""
    canonical = _canonical_base(base)
    args = list(tail)

    if canonical in _INDIRECT_EXEC_BASES:
        return InlineCodeVerdict(
            carries=True,
            interpreter=base,
            evidence=f"{base!r} 把参数当作另一条命令执行，argv 里看不到真正运行的程序",
        )
    if canonical == "find":
        verdict = _find_verdict(base, args, depth=depth)
    elif canonical in _WRAPPER_BASES:
        verdict = _wrapper_verdict(base, args, depth=depth)
    elif canonical in _AWK_FAMILY:
        verdict = _awk_verdict(base, args)
    elif canonical in _POSIX_SHELLS:
        verdict = _posix_shell_verdict(base, args, depth=depth)
    elif canonical in _POWERSHELLS:
        verdict = _powershell_verdict(base, args, depth=depth)
    elif canonical == "cmd":
        verdict = _cmd_verdict(base, args, depth=depth)
    elif canonical == "deno":
        verdict = _deno_verdict(base, args, depth=depth)
    elif canonical in {"python", "pypy"}:
        verdict = _python_verdict(base, args, depth=depth)
    elif canonical in _SIMPLE_INLINE_FLAGS:
        verdict = _simple_flag_verdict(base, _SIMPLE_INLINE_FLAGS[canonical], args, depth=depth)
    else:
        verdict = _unknown_program_verdict(base, args)

    # 统一收口：只要不是**确定携带**，就得再看"程序来源本身能不能静态确定"。
    #
    # 只对"会执行参数里那个程序"的命令收口（解释器 / 包装器 / find / 间接执行）。
    # 早先无条件收口，于是 `echo %CD%`（Windows 上极常见的取当前目录写法）里的
    # `%CD%` 被当成"程序来源不确定"直接拦下 —— `echo` 只是把参数当数据打印，
    # 它后面永远不会藏着要执行的程序，收口在这里是误伤。
    if verdict.carries is not True and _takes_program_from_args(canonical):
        unresolved = _unresolved_head(args)
        if unresolved is not None:
            return InlineCodeVerdict(
                carries=None,
                interpreter=base,
                evidence=(
                    f"{unresolved!r} 含无法静态展开的片段（变量 / 命令替换 / 延迟展开），"
                    "程序来源无法确定，按携带内联代码处理"
                ),
            )
    return verdict


def _takes_program_from_args(canonical: str) -> bool:
    """该程序是否会执行**参数里给出**的程序/代码。

    只有这些程序才需要"程序来源可静态确定"的收口；``echo`` / ``grep`` / ``git``
    这类把参数当数据或固定子命令的命令，参数里的变量不构成执行风险。
    """
    return (
        canonical in _INDIRECT_EXEC_BASES
        or canonical in _WRAPPER_BASES
        or canonical == "find"
        or _is_known_interpreter(canonical)
    )


def _unresolved_head(args: Sequence[str]) -> str | None:
    """找"可能决定程序来源"的不可展开片段，命中返回该 token。

    只看 ``--`` 之前、**第一个非选项操作数为止**的区间：这个区间里的每个 token
    要么是开关、要么是程序名本身。``python $SCRIPT`` 里的 ``$SCRIPT`` 展开后可能正是
    ``-c 'import os'``，所以它必须让判定变成"不确定"；而
    ``python x.py "$DATA"`` 里的变量只是脚本的输入数据，查它只会制造噪音。
    """
    for arg in args:
        if arg == "--":
            return None
        if _UNRESOLVED.search(arg):
            return arg
        if not arg.startswith("-") or arg == "-":
            return None
    return None


def _inline_verdict(
    interpreter: str,
    flag: str,
    code: str | None,
    *,
    evidence: str,
    nested: tuple[InlineCodeVerdict, ...] = (),
) -> InlineCodeVerdict:
    """构造一个"确定携带"的判定。``code is None`` 表示标志在但操作数缺失。"""
    note = evidence if code is not None else f"{evidence}，但缺少代码操作数"
    return InlineCodeVerdict(
        carries=True,
        interpreter=interpreter,
        flag=flag,
        code=code,
        program_source=SOURCE_INLINE,
        evidence=note,
        nested=nested,
    )


def _next_value(args: Sequence[str], index: int) -> str | None:
    """取紧跟在 ``args[index]`` 之后的那个 token（没有则 ``None``）。"""
    if 0 <= index + 1 < len(args):
        return args[index + 1]
    return None


# ── POSIX shell：-c（含 -lc / -ec 等组合）与 --command ────────────────────


def _posix_shell_verdict(base: str, args: list[str], *, depth: int) -> InlineCodeVerdict:
    """``sh`` / ``bash`` / ``zsh`` … 的 ``-c``；``--`` 之后不再有选项。

    遇到第一个非选项操作数就停：POSIX shell 里它是**脚本文件**，其后的一切都是
    那个脚本的参数 —— ``sh script.sh -c foo`` 里那个 ``-c`` 传给的是脚本，
    不是要 shell 执行的内联代码。
    """
    for index, arg in enumerate(args):
        lower = arg.lower()
        if lower == "--":
            break
        if lower == "--command" or lower.startswith("--command="):
            attached = arg.partition("=")[2] if "=" in arg else ""
            code = attached or _next_value(args, index)
            return _shell_carries(base, "--command", code, depth=depth)
        if not arg.startswith("-"):
            break  # 脚本操作数，见 docstring
        if arg == "-" or arg.startswith("--"):
            # 裸 `-` 是"从 stdin 读脚本"，不是开关簇；其余长选项与 -c 无关。
            continue
        position = lower.find("c", 1)
        if position < 0:
            continue
        attached = arg[position + 1 :]
        code = attached or _next_value(args, index)
        return _shell_carries(base, arg[: position + 1], code, depth=depth)

    # 没有 -c：程序要么是脚本文件，要么从 stdin 读。
    if _takes_program_from_stdin(args):
        return InlineCodeVerdict(
            carries=False,
            interpreter=base,
            program_source=SOURCE_STDIN,
            evidence=f"{base} 没有 -c 也没有脚本操作数，程序从标准输入读取（here-doc 即 -c 的另一种写法）",
        )
    return InlineCodeVerdict(
        carries=False,
        interpreter=base,
        program_source=SOURCE_SCRIPT,
        evidence=f"{base} 运行的是脚本文件，未见 -c",
    )


def _shell_carries(base: str, flag: str, code: str | None, *, depth: int) -> InlineCodeVerdict:
    nested = _nested_verdicts(code, "posix", depth + 1) if code else ()
    return _inline_verdict(
        base,
        flag,
        code,
        evidence=f"{base} 的 {flag} 之后是一段由 shell 解释的命令串",
        nested=nested,
    )


def _takes_program_from_stdin(args: Sequence[str]) -> bool:
    """解释器的参数里有没有"给出程序来源"的操作数（对应 Reasonix 的同名判据）。"""
    for arg in args:
        if arg == "-" or arg.startswith("-"):
            continue
        return False
    return True


# ── PowerShell / pwsh：-Command / -EncodedCommand（大小写不敏感）─────────


#: PowerShell 的内联标志及其别名。``-c`` 是 ``-Command`` 的官方别名；
#: ``-enc`` / ``-ec`` / ``-e`` 指向 ``-EncodedCommand``（值是一段 base64）。
_PS_EXACT_FLAGS: dict[str, tuple[str, bool]] = {
    "-command": ("-Command", False),
    "-c": ("-c", False),
    "-encodedcommand": ("-EncodedCommand", True),
    "-enc": ("-EncodedCommand", True),
    "-ec": ("-EncodedCommand", True),
    "-e": ("-EncodedCommand", True),
}

#: PowerShell 的其它开关。列出来只为做**唯一前缀**判定 —— 否则 ``-ExecutionPolicy``
#: 会被 ``-e`` 前缀匹配吃掉，把 ``Bypass`` 当成一段 base64 命令。
_PS_OTHER_SWITCHES: tuple[str, ...] = (
    "-executionpolicy",
    "-encoding",
    "-file",
    "-help",
    "-inputformat",
    "-login",
    "-mta",
    "-noexit",
    "-nologo",
    "-noninteractive",
    "-noprofile",
    "-noprofilestandard",
    "-outputformat",
    "-settingsfile",
    "-sta",
    "-version",
    "-windowstyle",
    "-workingdirectory",
)


def _powershell_flag(arg: str) -> tuple[str, bool] | None:
    """匹配 PowerShell 的内联标志，返回 ``(拼写, 值是否为 base64 命令)``。

    先精确匹配别名表，再按 PowerShell 的**唯一前缀**语义收口（``-comm`` 即
    ``-Command``）。前缀不唯一时返回 ``None`` —— 那本来也是 PowerShell 会拒绝的写法，
    而按唯一前缀判能避免把 ``-ExecutionPolicy`` 误认成 ``-EncodedCommand``。
    """
    lowered = arg.lower()
    if not lowered.startswith("-"):
        return None
    exact = _PS_EXACT_FLAGS.get(lowered)
    if exact is not None:
        return exact
    if len(lowered) <= 2:
        return None
    matches = [name for name in _PS_EXACT_FLAGS if name.startswith(lowered)]
    matches.extend(name for name in _PS_OTHER_SWITCHES if name.startswith(lowered))
    if len(matches) != 1:
        return None
    return _PS_EXACT_FLAGS.get(matches[0])


def _powershell_verdict(base: str, args: list[str], *, depth: int) -> InlineCodeVerdict:
    for index, arg in enumerate(args):
        if arg == "--":
            break
        matched = _powershell_flag(arg)
        if matched is None:
            continue
        spelling, encoded = matched
        rest = args[index + 1 :]
        if encoded:
            code = rest[0] if rest else None
            return _inline_verdict(
                base,
                spelling,
                code,
                evidence=f"{base} 的 {spelling} 携带 base64 编码的命令（未解码，按携带处理）",
            )
        # `-Command` 之后到行尾**全部**是脚本，不是单个实操数。
        code = " ".join(rest) if rest else None
        nested = _nested_verdicts_for_tokens(rest, "posix", depth + 1) if rest else ()
        return _inline_verdict(
            base,
            spelling,
            code,
            evidence=f"{base} 的 {spelling} 之后是一段由 PowerShell 解释的命令串",
            nested=nested,
        )
    return InlineCodeVerdict(
        carries=False,
        interpreter=base,
        program_source=SOURCE_SCRIPT,
        evidence=f"{base} 未出现 -Command / -EncodedCommand，运行的是脚本文件",
    )


# ── cmd.exe：/c 与 /k 之后是一条命令串 ───────────────────────────────────


def _cmd_verdict(base: str, args: list[str], *, depth: int) -> InlineCodeVerdict:
    for index, arg in enumerate(args):
        if arg.lower() not in {"/c", "/k"}:
            continue
        rest = args[index + 1 :]
        code = " ".join(rest) if rest else None
        nested = _nested_verdicts_for_tokens(rest, "cmd", depth + 1) if rest else ()
        return _inline_verdict(
            base,
            arg,
            code,
            evidence=f"{base} {arg} 之后是一条由 cmd.exe 解释的命令串",
            nested=nested,
        )
    return InlineCodeVerdict(
        carries=False,
        interpreter=base,
        program_source=SOURCE_UNKNOWN,
        evidence=f"{base} 未出现 /c 或 /k —— 若它确实启动了 cmd，那是交互式会话，argv 里没有代码",
    )


# ── deno：eval 子命令 ───────────────────────────────────────────────────


def _deno_verdict(base: str, args: list[str], *, depth: int) -> InlineCodeVerdict:
    for index, arg in enumerate(args):
        if arg == "--":
            break
        if arg.lower() != "eval":
            continue
        code = _next_value(args, index)
        return _inline_verdict(
            base,
            "eval",
            code,
            evidence=f"{base} 的 eval 子命令在 argv 里携带代码",
        )
    return InlineCodeVerdict(
        carries=False,
        interpreter=base,
        program_source=SOURCE_SCRIPT,
        evidence=f"{base} 未使用 eval 子命令",
    )


# ── CPython / PyPy：-c / -m / - / 脚本 四种来源 ─────────────────────────


def _python_verdict(base: str, args: list[str], *, depth: int) -> InlineCodeVerdict:
    """按 CPython 的参数形态判断"要执行的代码从哪来"。

    三条口径与 ``sandbox._python_code_operand`` 一致（本包不得 import 那个模块，
    故此处自包含复刻）：

    * 紧贴与组合开关**等价** —— ``-cimport os``、``-Bc "import os"`` 都能跑；
    * 只有**第一个**非选项参数才是脚本，``-c`` / ``-m`` 之后的一切是 ``sys.argv``
      （所以 ``python parse.py -c x`` 里那个 ``-c`` 是脚本自己的参数）；
    * 带值开关（``-X`` / ``-W`` / ``--check-hash-based-pycs``）要连值一起跳过。
    """
    index = 0
    while index < len(args):
        arg = args[index]
        index += 1

        if arg == "--":
            for item in args[index:]:
                if not item.startswith("-"):
                    return InlineCodeVerdict(
                        carries=False,
                        interpreter=base,
                        program_source=SOURCE_SCRIPT,
                        evidence=f"{base} 的 -- 之后第一个操作数 {item!r} 是脚本文件",
                    )
            return InlineCodeVerdict(
                carries=False,
                interpreter=base,
                program_source=SOURCE_STDIN,
                evidence=f"{base} -- 之后没有脚本操作数，程序从标准输入读取",
            )
        if arg == "-":
            return InlineCodeVerdict(
                carries=False,
                interpreter=base,
                program_source=SOURCE_STDIN,
                evidence=f"{base} - 显式从标准输入读取程序",
            )
        if not arg.startswith("-"):
            return InlineCodeVerdict(
                carries=False,
                interpreter=base,
                program_source=SOURCE_SCRIPT,
                evidence=f"{base} 的脚本操作数是文件 {arg!r}",
            )
        if arg in _PY_VALUE_OPTS:
            index += 1  # 跳过它的值，别把 `importtime` 当成脚本名
            continue
        if arg.startswith("--"):
            continue

        flags = arg.lstrip("-")
        for position, char in enumerate(flags):
            if char not in "cm":
                continue
            attached = flags[position + 1 :]
            if attached:
                value: str | None = attached
            else:
                value = _next_value(args, index)
                if value is not None:
                    index += 1
            if char == "c":
                return _inline_verdict(
                    base,
                    arg[: position + 2],
                    value or None,
                    evidence=f"{base} 的 -c 在 argv 里携带 Python 源码",
                )
            return InlineCodeVerdict(
                carries=False,
                interpreter=base,
                flag="-m",
                code=value,
                program_source=SOURCE_MODULE,
                evidence=f"{base} -m {value} 运行的是已安装模块，源码既不在 argv 也不在工作区",
            )

    return InlineCodeVerdict(
        carries=False,
        interpreter=base,
        program_source=SOURCE_STDIN,
        evidence=f"{base} 没有任何脚本操作数，程序从标准输入读取（here-doc 即 -c 的另一种写法）",
    )


# ── 单标志解释器（node / perl / ruby / php …）───────────────────────────


def _simple_flag_verdict(
    base: str,
    candidates: Sequence[str],
    args: list[str],
    *,
    depth: int,
) -> InlineCodeVerdict:
    for index, arg in enumerate(args):
        if arg == "--":
            break
        for candidate in candidates:
            attached = _match_flag(arg, candidate)
            if attached is None:
                continue
            code = attached if attached else _next_value(args, index)
            return _inline_verdict(
                base,
                candidate,
                code or None,
                evidence=f"{base} 的 {candidate} 标志在 argv 里携带代码",
            )
    return InlineCodeVerdict(
        carries=False,
        interpreter=base,
        program_source=SOURCE_SCRIPT,
        evidence=f"{base} 未出现内联代码标志（{' / '.join(candidates)}）",
    )


def _match_flag(arg: str, candidate: str) -> str | None:
    """``arg`` 是否命中 ``candidate``；命中返回紧贴的值（无紧贴值返回 ``""``）。

    返回值用 ``None`` 区别于 ``""``：``None`` = 没命中，``""`` = 命中但没有紧贴值。
    """
    if arg == candidate:
        return ""
    if candidate.startswith("--"):
        # 长标志只认 `--opt=value` / `--opt:value`
        for sep in ("=", ":"):
            prefix = candidate + sep
            if arg.startswith(prefix):
                return arg[len(prefix) :]
        return None
    if not candidate.startswith("-"):
        return None
    if arg.startswith("--"):
        return None
    if len(candidate) == 2:
        if arg.startswith(candidate):
            return arg[2:]
        # 组合短簇：`-pe` ≡ `-p -e`。只对纯字母 2~3 位生效，避免 `-Werror` 被当成 `-e`。
        if _FLAG_CLUSTER.match(arg):
            position = arg.find(candidate[1], 1)
            if position > 0:
                return arg[position + 1 :]
        return None
    if arg.startswith(candidate + ":"):
        return arg[len(candidate) + 1 :]
    return None


# ── awk 家族：程序是位置参数 ────────────────────────────────────────────


def _awk_verdict(base: str, args: list[str]) -> InlineCodeVerdict:
    """awk 把程序当第一个操作数，只有 ``-f`` / ``--file`` 才让它来自文件。

    这里**大小写敏感**：``-F`` 是字段分隔符、``-f`` 才是程序文件，小写化会把
    ``-F:`` 误判成"程序来自文件"从而放行。

    带值的开关（``-F`` / ``-v`` / ``--field-separator`` / ``--assign``）要连值一起
    跳过，否则 ``awk -v x=1 'BEGIN{print x}'`` 会把 ``x=1`` 当成程序 —— 判定结论
    仍是对的（确实携带），但 ``code`` 取错会让代码层去检查一段赋值而不是真正的程序。
    """
    index = 0
    while index < len(args):
        arg = args[index]
        index += 1

        if arg == "--":
            for item in args[index:]:
                if not item.startswith("-"):
                    return _inline_verdict(
                        base,
                        "operand",
                        item,
                        evidence=f"{base} 的 -- 之后第一个操作数是 awk 程序",
                    )
            return InlineCodeVerdict(
                carries=False,
                interpreter=base,
                program_source=SOURCE_STDIN,
                evidence=f"{base} -- 之后没有程序操作数，程序从标准输入读取",
            )
        if arg in {"-e", "--source"} or arg.startswith("--source="):
            attached = arg.partition("=")[2] if arg.startswith("--source=") else ""
            return _inline_verdict(
                base,
                "-e",
                attached or _next_value(args, index - 1),
                evidence=f"{base} 的 -e / --source 显式在 argv 里携带程序",
            )
        if arg == "-f" or (arg.startswith("-f") and len(arg) > 2) or arg == "--file" or arg.startswith("--file="):
            return InlineCodeVerdict(
                carries=False,
                interpreter=base,
                flag="-f",
                program_source=SOURCE_SCRIPT,
                evidence=f"{base} 的程序来自 -f / --file 指定的文件",
            )
        if _awk_is_value_flag(arg):
            index += 1  # 跳过它的值（字段分隔符 / 变量赋值），别把它当成程序
            continue
        if not arg.startswith("-"):
            return _inline_verdict(
                base,
                "operand",
                arg,
                evidence=f"{base} 的第一个操作数就是 awk 程序",
            )
    return InlineCodeVerdict(
        carries=False,
        interpreter=base,
        program_source=SOURCE_STDIN,
        evidence=f"{base} 未给出程序操作数，程序从标准输入读取",
    )


#: awk 家族里"开关 + 独立的值"形态。``-F:`` 这种紧贴写法不在此列（值已经贴在开关上）。
_AWK_VALUE_FLAGS = frozenset({"-F", "-v", "--field-separator", "--assign", "--include", "-i", "-l"})


def _awk_is_value_flag(arg: str) -> bool:
    """``arg`` 是否是 awk 的"值在下一个 token"形态的开关（紧贴值不算）。"""
    return arg in _AWK_VALUE_FLAGS


# ── 未登记的程序 ────────────────────────────────────────────────────────


def _unknown_program_verdict(base: str, args: list[str]) -> InlineCodeVerdict:
    """没登记的程序：只有**确定没有**内联标志时才报"不携带"。

    这是相对 Reasonix ``ArgvCarriesInlineCode``（未知程序一律 ``false``）的收口：
    "不认识这个程序"与"这个程序不携带代码"是两件事，前者不能当放行依据。
    """
    hint = _inline_hint(args)
    if hint is not None:
        return InlineCodeVerdict(
            carries=None,
            interpreter=base,
            flag=hint,
            evidence=(
                f"{base!r} 不在内联解释器表里，但参数含内联代码标志 {hint!r}；"
                "无法证实它不携带代码，按携带处理（可用 is_inline_code_interpreter 补登记）"
            ),
        )
    return InlineCodeVerdict(
        carries=False,
        interpreter=base,
        evidence=f"{base!r} 不在内联解释器表里，参数中也未见内联代码标志",
    )


def _inline_hint(args: Sequence[str]) -> str | None:
    """在未知程序的参数里找"强内联标志"。``--`` 之后是数据，不算。"""
    for arg in args:
        if arg == "--":
            return None
        lowered = arg.lower()
        if lowered in _STRONG_INLINE_HINTS:
            return arg
        for hint in _STRONG_INLINE_HINTS:
            if lowered.startswith(hint) and hint.startswith("--"):
                return arg
    return None


# ── 嵌套：把命令串再拆成 argv 继续判 ────────────────────────────────────


def _nested_verdicts(text: str, dialect: str, depth: int) -> tuple[InlineCodeVerdict, ...]:
    """把一段**命令串**拆成若干条命令，逐条判定。拆不开就返回空（外层已判成携带）。"""
    if depth > MAX_NESTING_DEPTH or not text.strip():
        return ()
    try:
        tokens = _split_command_text(text, dialect)
    except ValueError:
        return ()
    return tuple(
        argv_carries_inline_code(group, _depth=depth)
        for group in _split_commands(tokens)
        if group
    )


def _nested_verdicts_for_tokens(
    tokens: Sequence[str], dialect: str, depth: int
) -> tuple[InlineCodeVerdict, ...]:
    """``/c`` / ``-Command`` 之后的实参。

    单个元素才可能是一条**尚未 token 化**的完整命令行（Windows 上最常见）；多元素
    说明调用方已经切好 argv 了，**不能再拼回字符串重新拆** —— 那样会把
    ``"import os"`` 这类带空格的代码体拆成两个 token，代码内容跟着失真。
    """
    if not tokens or depth > MAX_NESTING_DEPTH:
        return ()
    if len(tokens) == 1:
        return _nested_verdicts(tokens[0], dialect, depth)
    return (argv_carries_inline_code(list(tokens), _depth=depth),)


def _split_command_text(text: str, dialect: str) -> list[str]:
    """把命令串拆成 token。不做任何展开；拆不开抛 :class:`ValueError`。"""
    try:
        if dialect == "cmd":
            # cmd 的引号规则不同：posix=False 保留引号，再剥掉配对的那一对。
            return [_strip_pair_quotes(token) for token in shlex.split(text, posix=False)]
        return shlex.split(text, posix=True)
    except ValueError as exc:
        raise ValueError(f"无法拆分成 argv：{exc}") from exc


def _strip_pair_quotes(token: str) -> str:
    if len(token) >= 2 and token[0] == token[-1] and token[0] in "\"'":
        return token[1:-1]
    return token


def _split_commands(tokens: Sequence[str]) -> list[list[str]]:
    """按命令分隔符切段；引号内的分隔符已被 ``shlex`` 保护。"""
    groups: list[list[str]] = []
    current: list[str] = []
    for token in tokens:
        if token in _COMMAND_SEPARATORS:
            if current:
                groups.append(current)
                current = []
            continue
        current.append(token)
    if current:
        groups.append(current)
    return groups


# ── 便捷包装 ────────────────────────────────────────────────────────────


def carries_inline_code(argv: Sequence[str]) -> bool:
    """fail-closed 布尔版：只有**确定不携带**时才返回 ``False``。"""
    return argv_carries_inline_code(argv).treated_as_inline


def argv_takes_program_from_stdin(argv: Sequence[str]) -> bool:
    """解释器是否从标准输入读程序（``python -`` / 裸 ``python`` 配 here-doc）。

    与 ``carries`` 是**两个问题**：here-doc 的代码不在 argv 里，但仍是一段
    宿主读不到的程序 —— 交给 ``code_guard`` 无从检查，必须另行处置。
    """
    verdict = argv_carries_inline_code(argv)
    return verdict.interpreter is not None and verdict.program_source == SOURCE_STDIN


def flatten_verdicts(verdicts: Iterable[InlineCodeVerdict]) -> tuple[InlineCodeVerdict, ...]:
    """展开嵌套判定（先序深度优先），便于逐条取 ``code`` 交给代码层检查。"""
    flattened: list[InlineCodeVerdict] = []
    for verdict in verdicts:
        flattened.append(verdict)
        flattened.extend(flatten_verdicts(verdict.nested))
    return tuple(flattened)


def inline_code_bodies(argv: Sequence[str]) -> tuple[str, ...]:
    """``argv``（含嵌套）里所有取得到的代码字符串，按出现顺序。"""
    verdicts = flatten_verdicts((argv_carries_inline_code(argv),))
    return tuple(verdict.code for verdict in verdicts if verdict.code)
