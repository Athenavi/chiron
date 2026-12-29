"""execute_python 的 base64 包装必须能被 sandbox 静态检查正确还原。

回归：此前 execute_python 把用户代码包成 ``python -c "import base64;exec(...)"``，
sandbox 对 inline 文本直接 ``check_static``，命中的是包装器自身的 ``exec(...)`` ——
该工具 100% 返回 ``call 'exec()' is not allowed — use tools.* instead``，从未真正执行过。
"""

from app.tools.code_guard import (
    check_static,
    unwrap_execute_python_source,
    wrap_execute_python_source,
)
from app.tools.sandbox import _check_python_source, check_command_text


def test_wrapper_round_trip() -> None:
    code = "x = 1 + 1\nprint(x)\n"
    wrapped = wrap_execute_python_source(code)
    assert unwrap_execute_python_source(wrapped) == code


def test_sandbox_checks_unwrapped_user_code_not_wrapper() -> None:
    wrapped = wrap_execute_python_source("print(sum(range(10)))")
    assert _check_python_source(wrapped) is None
    assert check_command_text(f'python -c "{wrapped}"') is None


def test_dangerous_user_code_still_blocked_after_wrap() -> None:
    wrapped = wrap_execute_python_source("import os\nos.system('whoami')")
    reason = check_command_text(f'python -c "{wrapped}"')
    assert reason is not None and "not allowed" in reason


def test_non_wrapper_text_is_checked_as_is() -> None:
    assert unwrap_execute_python_source("print(1)") is None
    assert check_static(unwrap_execute_python_source("print(1)") or "print(1)") is None
    assert _check_python_source("exec('print(1)')") is not None
