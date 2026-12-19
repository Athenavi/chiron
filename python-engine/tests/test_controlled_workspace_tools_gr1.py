"""GR-1 阶段 3：按解析后路径放行受控工具链与工作区脚本（拒绝 + 审计）。

放行范围刻意收窄：
- 工作区 Python 脚本（相对、圈内绝对、规范化 `..` 后仍在圈内）且源码过静态检查；
- 受控开发工具链的**显式路径**可执行文件（`.venv/bin/pytest` 等，名字必须在白名单
  且解析后落在 workspace 内）。
普通命令的绝对路径、非受控可执行名、圈外/符号链接逃逸、内联代码与依赖脚本错误
仍按原口径拒绝；被拒命令与实际执行都留 exec_audit。
"""

from __future__ import annotations

import json
import os

import pytest

from app.agent.tool_policy import DELETE, WRITE, requires_confirmation, tool_level
from app.tools.context import set_tool_context


@pytest.fixture
def workspace(tmp_path, monkeypatch):
    monkeypatch.setenv("SANDBOX_ROOT", str(tmp_path))
    from app.tools import exec_audit, sandbox

    monkeypatch.setattr(exec_audit, "AUDIT_DIR", tmp_path / "audit")
    set_tool_context(
        session_id="s-gr1",
        user_id="u-gr1",
        tenant_id="t-gr1",
        gateway=None,
        project_root="",
        shadow_root="",
        workspace_mode="none",
    )
    ws = sandbox.workspace_dir().resolve()
    ws.mkdir(parents=True, exist_ok=True)
    return ws


def _entries(root):
    path = root
    if not path.exists():
        return []
    return [json.loads(line) for line in path.read_text(encoding="utf-8").splitlines() if line]


def _audit_entries(tmp_path):
    return _entries(tmp_path / "audit" / "exec_audit.jsonl")


def test_python_workspace_script_allowed_by_resolved_path(workspace):
    from app.tools.sandbox import check_command_text

    scripts = workspace / "scripts"
    scripts.mkdir(parents=True, exist_ok=True)
    script = scripts / "ok.py"
    script.write_text("print('ok')\n", encoding="utf-8")

    commands = [
        "python scripts/ok.py",
        f"python {script.as_posix()}",
        "python scripts/../scripts/ok.py",
    ]
    for command in commands:
        level = tool_level("shell_exec", {"command": command})
        assert level == WRITE, command
        assert requires_confirmation(level, "auto") is False
        assert check_command_text(command, dialect="posix") is None, command


def test_controlled_toolchain_path_inside_workspace_allowed(workspace):
    from app.tools.sandbox import check_command_text

    scripts = workspace / "scripts"
    scripts.mkdir(parents=True, exist_ok=True)
    script = scripts / "ok.py"
    script.write_text("print('ok')\n", encoding="utf-8")

    set_tool_context(
        session_id="s-gr1",
        project_root=str(workspace),
        shadow_root="",
        workspace_mode="none",
    )
    toolchain = workspace / ".venv" / "bin" / "pytest"
    toolchain.parent.mkdir(parents=True, exist_ok=True)
    toolchain.write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
    command = f"{toolchain.as_posix()} tests/test_a.py"
    assert tool_level("shell_exec", {"command": command}) == WRITE
    assert check_command_text(command, dialect="posix") is None

    python = workspace / ".venv" / "bin" / "python"
    python.write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
    py_command = f"{python.as_posix()} {script.as_posix()}"
    assert tool_level("shell_exec", {"command": py_command}) == WRITE
    assert check_command_text(py_command, dialect="posix") is None

    module_command = "python -m pytest tests/test_a.py"
    assert tool_level("shell_exec", {"command": module_command}) == WRITE
    assert check_command_text(module_command, dialect="posix") is None


@pytest.mark.parametrize(
    "command_maker",
    [
        lambda ws, outside: f"python {outside.as_posix()}",
        lambda ws, outside: "python ../outside.py",
        lambda ws, outside: f"{ws}/.venv/bin/pytest ../outside",
        lambda ws, outside: f"cat {ws}/readme.txt",
        lambda ws, outside: "python -m json.tool",
    ],
)
def test_non_controlled_or_outside_paths_stay_delete(
        workspace, tmp_path, command_maker
):
    from app.tools.sandbox import check_command_text

    outside = tmp_path / "outside.py"
    outside.write_text("print(1)\n", encoding="utf-8")
    readme = workspace / "readme.txt"
    readme.write_text("x\n", encoding="utf-8")
    command = command_maker(workspace, outside)
    assert tool_level("shell_exec", {"command": command}) == DELETE, command
    reason = check_command_text(command, dialect="posix")
    assert reason is not None, command


def test_non_controlled_executable_inside_workspace_still_denied(workspace):
    from app.tools.sandbox import check_command_text

    runner = workspace / "scripts" / "run.sh"
    runner.parent.mkdir(parents=True, exist_ok=True)
    runner.write_text("#!/bin/sh\necho ok\n", encoding="utf-8")
    command = "./scripts/run.sh"
    assert tool_level("shell_exec", {"command": command}) == DELETE
    reason = check_command_text(command, dialect="posix")
    assert reason is not None and "not allowed" in reason


def test_workspace_script_with_dangerous_code_stays_delete(workspace):
    from app.tools.sandbox import check_command_text

    evil = workspace / "scripts" / "evil.py"
    evil.parent.mkdir(parents=True, exist_ok=True)
    evil.write_text("import os\nos.system('id')\n", encoding="utf-8")
    command = f"python {evil.as_posix()}"
    assert tool_level("shell_exec", {"command": command}) == DELETE
    reason = check_command_text(command, dialect="posix")
    assert reason is not None and "python code rejected" in reason


def test_symlink_escape_stays_delete(workspace, tmp_path):
    from app.tools.sandbox import check_command_text

    outside = tmp_path / "outside_link.py"
    outside.write_text("print(1)\n", encoding="utf-8")
    link = workspace / "link.py"
    try:
        os.symlink(outside, link)
    except (OSError, NotImplementedError):
        pytest.skip("symlink unavailable on this platform")
    command = f"python {link.as_posix()}"
    assert tool_level("shell_exec", {"command": command}) == DELETE
    assert check_command_text(command, dialect="posix") is not None


@pytest.mark.asyncio
async def test_workspace_script_execution_and_rejection_are_audited(workspace, tmp_path):
    from app.tools.sandbox import check_shell_command, run_in_sandbox

    ok = workspace / "scripts" / "audit_ok.py"
    ok.parent.mkdir(parents=True, exist_ok=True)
    ok.write_text("print('script-ok')\n", encoding="utf-8")
    assert await check_shell_command(f"python {ok.as_posix()}") is None
    out = await run_in_sandbox(f"python {ok.as_posix()}")
    assert "script-ok" in out.get("stdout", ""), out
    entries = _audit_entries(tmp_path)
    assert entries and entries[-1]["outcome"] == "ok"
    assert "audit_ok.py" in entries[-1]["command"]

    outside = tmp_path / "outside_audit.py"
    outside.write_text("print(1)\n", encoding="utf-8")
    assert await check_shell_command(f"python {outside.as_posix()}") is not None
    blocked = await run_in_sandbox(f"python {outside.as_posix()}")
    assert "error" in blocked and "blocked" in blocked["error"], blocked
    entries = _audit_entries(tmp_path)
    assert entries[-1]["outcome"] == "blocked"
    assert "outside_audit.py" in entries[-1]["command"]
