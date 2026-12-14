"""shellsafe —— **静态判断一条 argv 是否携带内联代码**（不执行、不展开、不读文件）。

**这个包解决什么**

Chiron 的代码层守卫（:mod:`app.tools.code_guard`）只覆盖 ``run_code`` /
``execute_python`` 提交的代码。而 ``shell_exec("python -c 'import os; os.system(...)'")``
把同一段程序藏进了 **argv**：

* 逃逸正则（``sandbox._ESCAPE_PATTERNS``）只看绝对路径 / ``..`` / ``$()`` /
  反引号 / 换行 —— ``import os`` 一个都不命中；
* 可执行名白名单看到的是 ``python``，在白名单里；
* ``_python_source_reason`` 只在 ``shell_exec`` 的**直执**路径上跑，且会把
  ``-c`` 之后的代码交给 ``check_static`` —— 但这条路径之外（``sh -c``、``cmd /c``、
  ``pwsh -Command``、``node -e``、``deno eval``、``perl -e``、``awk`` …）
  没有任何地方回答"这条 argv 到底要不要把某段字符串当代码看"。

于是**判据本身**需要是一个可复用的单一事实来源，权限层（要不要人工确认）、
证据层（记不记 inline code）、代码检查层（送不送 ``code_guard``）必须读同一份答案。
Reasonix 的 ``internal/safety/shellsafe.ArgvCarriesInlineCode`` 就是为此从两处漂移的
副本里抽出来的；本包是它的 Python 对位实现。

**与 Reasonix 的三处差异（都是收紧，没有放宽）**

1. **三态而不是布尔**：``carries is None`` = 判不出来。Reasonix 对未登记程序一律
   返回 ``false``，"不认识"于是等于"没代码"；这里未登记程序若带强内联标志
   （``--eval`` / ``-Command`` / ``/c`` …）或有无法展开的变量，返回 ``None``，
   由 :attr:`InlineCodeVerdict.treated_as_inline` 收口成"按携带处理"。
2. **``-m`` / stdin / 脚本区分开**：``carries`` 只答"argv 里有没有代码"，
   ``program_source`` 另答"程序从哪来"。``python -m x`` 与 ``python -`` 的源码
   宿主读不到，不能因为 ``carries is False`` 就当没问题（对应 Reasonix 的
   ``ArgvTakesProgramFromStdin``）。
3. **路径与版本号归一**：``C:\\Program Files\\Python\\python.exe``、``python3.12``、
   ``pythonw``、``py`` 与前缀名同规则；Windows 路径含空格不会被误拆。

**边界（明确不做的事）**

* 不解析命令文本。argv 由调用方给 —— 通常来自
  :func:`app.tools.sandbox.parse_shell_program`；本包**不 import 任何 app 内模块**，
  因此在 ``CHIRON_TOOLS_SKIP_REGISTRY=1`` 的沙箱子进程里也能用（与 ``code_guard``
  / ``sandbox`` 同一约束）。
* 不做变量展开、不读脚本文件、不起进程、不联网。
* 嵌套只在"把**命令串**交给下一层解释器"的形态上展开（``sh -c`` / ``cmd /c`` /
  ``pwsh -Command``），最深 :data:`MAX_NESTING_DEPTH` 层。
* 不解 PowerShell 的 ``-EncodedCommand``（base64）：解出来只会让判定看起来更确定，
  但不解也**已经**判成携带 —— 缺信息不会变成放行。

**典型用法**

>>> from app.tools.sandbox import parse_shell_program
>>> from app.shellsafe import carries_inline_code, inline_code_bodies
>>> program = parse_shell_program("python -c 'import os' && ls")
>>> [cmd.argv for cmd in program.commands if carries_inline_code(cmd.argv)]
[('python', '-c', 'import os')]
>>> inline_code_bodies(["sh", "-c", "python3 -c 'import os'"])
("python3 -c 'import os'", 'import os')
"""

from app.shellsafe.inline_code import (
    MAX_NESTING_DEPTH,
    SOURCE_INLINE,
    SOURCE_MODULE,
    SOURCE_SCRIPT,
    SOURCE_STDIN,
    SOURCE_UNKNOWN,
    InlineCodeVerdict,
    argv_carries_inline_code,
    argv_takes_program_from_stdin,
    carries_inline_code,
    executable_base,
    flatten_verdicts,
    inline_code_bodies,
    is_inline_code_interpreter,
)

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
