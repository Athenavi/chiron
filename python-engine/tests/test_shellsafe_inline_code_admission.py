"""内联代码判定真正参与准入的回归测试。

覆盖三层，缺一层就等于"有判定、无调用方"：

* ``app.shellsafe`` 的判定本身 —— 包装器穿透、``find -exec``、间接执行，
  以及"只把参数当数据"的命令不被误判；
* ``app.tools.sandbox`` 的准入（``check_command_text`` 与 ``_run_in_sandbox_impl``）
  —— 非 Python 解释器携带的代码必须被拒绝；
* ``app.agent.tool_policy`` 的动作分级 —— 内联代码永不降级到 WRITE。
"""

from __future__ import annotations

import pytest

from app.agent.tool_policy import DELETE, WRITE, tool_level
from app.shellsafe import argv_carries_inline_code
from app.tools.sandbox import _inline_code_denial, check_command_text


def _carries(argv: list[str]) -> bool:
    return argv_carries_inline_code(argv).treated_as_inline


class TestShellsafeIndirectExecution:
    """包装器与 ``find -exec`` 不该把内层程序藏起来。"""

    @pytest.mark.parametrize(
        "argv",
        [
            ["nohup", "python", "-c", "import os"],
            ["env", "A=1", "node", "-e", "console.log(1)"],
            ["sudo", "-u", "root", "python", "-c", "print(1)"],
            ["command", "python", "-c", "print(1)"],
            ["exec", "node", "-e", "1"],
        ],
    )
    def test_wrappers_are_transparent(self, argv):
        assert _carries(argv), f"包装器后的内联代码应被判出：{argv}"

    def test_command_v_reports_without_running(self):
        """``command -v`` 只查询解析结果，不执行程序。"""
        assert not _carries(["command", "-v", "python"])

    def test_unknown_wrapper_flag_is_not_treated_as_clean(self):
        """认不出的包装器开关可能吃掉了程序名 ⇒ 必须按不确定处理。"""
        verdict = argv_carries_inline_code(["sudo", "--some-unknown-flag", "python", "-c", "1"])
        assert verdict.carries is None
        assert verdict.treated_as_inline

    @pytest.mark.parametrize(
        "argv",
        [
            ["eval", "echo hi"],
            ["source", "script.sh"],
            [".", "script.sh"],
            ["xargs", "rm", "-rf"],
        ],
    )
    def test_indirect_execution_is_always_inline(self, argv):
        assert _carries(argv), f"间接执行形态无法静态展开：{argv}"

    def test_find_exec_judged_by_the_program_it_runs(self):
        assert _carries(["find", ".", "-exec", "sh", "-c", "id", "+"])
        assert _carries(["find", ".", "-execdir", "node", "-e", "1", ";"])
        # 只跑一个不携带代码的读取程序：不算内联代码
        assert not _carries(["find", ".", "-exec", "echo", "{}", "+"])

    def test_find_exec_without_terminator_is_uncertain(self):
        """``;`` 在解析阶段已被切成命令分隔符，看不到收尾 ⇒ 不能判成干净。"""
        verdict = argv_carries_inline_code(["find", ".", "-exec", "sh", "-c", "id"])
        assert verdict.carries is None
        assert verdict.treated_as_inline

    @pytest.mark.parametrize(
        "argv",
        [
            ["echo", "%CD%"],
            ["echo", "$HOME"],
            ["grep", "-rn", "TODO", "."],
            ["git", "status"],
            ["npm", "run", "build"],
            ["ls", "-la"],
        ],
    )
    def test_data_only_commands_are_not_flagged(self, argv):
        """``echo %CD%`` 这类命令只把参数当数据，变量不是"藏起来的程序"。"""
        assert not _carries(argv), f"不应误判为内联代码：{argv}"


class TestSandboxTextAdmission:
    """``check_command_text`` 是 persistent_shell / 后台命令的准入入口。

    注意分层：``bash`` / ``awk`` / ``pwsh`` 根本不在可执行名白名单里，会被更早的
    一层拒绝；真正**能走到执行**的绕过路径是 ``node`` / ``bun`` / ``deno`` ——
    它们在"受控开发命令"白名单里（绑定项目后启用）。所以这里显式放开那一层，
    验证内联代码判定本身真的生效，而不是被白名单顺手挡住。
    """

    @pytest.fixture(autouse=True)
    def _dev_commands_on(self, monkeypatch):
        from app.tools import sandbox

        monkeypatch.setattr(sandbox, "_dev_commands_enabled", lambda: True)

    @pytest.mark.parametrize(
        "command",
        [
            'node -e "console.log(1)"',
            'bun -e "console.log(1)"',
            'find . -exec sh -c "id" +',
        ],
    )
    def test_inline_code_is_blocked_even_when_whitelisted(self, command):
        reason = check_command_text(command, dialect="posix")
        assert reason is not None, f"应被拒绝：{command}"
        assert "inline code" in reason, f"{command} 应因内联代码被拒，实际：{reason}"

    @pytest.mark.parametrize(
        "command",
        [
            'bash -c "id"',
            'awk \'BEGIN{system("id")}\'',
            'pwsh -Command "Get-Process"',
            'deno eval "console.log(1)"',
            'nohup node -e "1"',
        ],
    )
    def test_interpreters_outside_whitelist_are_still_rejected(self, command):
        """这些解释器/包装器不在白名单里 —— 拒绝理由可以更早一层，但绝不能放行。"""
        assert check_command_text(command, dialect="posix") is not None

    @pytest.mark.parametrize(
        "command",
        ["ls -la", "git status", "find . -name '*.py'", "echo %CD%"],
    )
    def test_plain_commands_still_pass(self, command):
        assert check_command_text(command, dialect="posix") is None

    def test_python_inline_code_still_uses_the_ast_guard(self):
        """Python 走 ``code_guard``，不应被新分支改写成另一套文案。"""
        reason = check_command_text('python -c "import os"', dialect="posix")
        assert reason is not None
        assert "python code rejected" in reason

    def test_inline_code_denial_helper_agrees_with_text_admission(self):
        assert _inline_code_denial(("node", "-e", "1")) is not None
        assert _inline_code_denial(("ls", "-la")) is None


class TestToolPolicyKeepsInlineCodeAtDelete:
    """审批层的级别不能因为"看起来像简单命令"被降级。"""

    @pytest.mark.parametrize(
        "command",
        [
            'node -e "console.log(1)"',
            "bash -c 'id'",
            'deno eval "console.log(1)"',
        ],
    )
    def test_inline_code_is_delete(self, command):
        assert tool_level("shell_exec", {"command": command}) == DELETE

    def test_plain_readonly_command_still_downgrades(self):
        assert tool_level("shell_exec", {"command": "ls -la"}) == WRITE


class TestSandboxExecutionBlocksInlineCode:
    """``shell_exec`` 的 direct-exec 路径（``_run_in_sandbox_impl``）必须拒绝。"""

    @pytest.mark.asyncio
    async def test_run_in_sandbox_blocks_node_eval(self, monkeypatch):
        from app.tools import sandbox

        # node 只在"有真实工作根"时进白名单；这里只验证内联代码那一层，
        # 所以直接放开白名单前提，避免测试依赖当前 cwd 是否绑定项目。
        monkeypatch.setattr(sandbox, "_dev_commands_enabled", lambda: True)
        out = await sandbox.run_in_sandbox('node -e "console.log(1)"')
        assert "error" in out
        assert "inline code" in out["error"]

    @pytest.mark.asyncio
    async def test_run_in_sandbox_blocks_find_exec_shell(self, monkeypatch):
        from app.tools import sandbox

        monkeypatch.setattr(sandbox, "_dev_commands_enabled", lambda: True)
        out = await sandbox.run_in_sandbox('find . -exec sh -c "id" +')
        assert "error" in out
        assert "inline code" in out["error"]
