"""工具动作分级与参数归一化（app/agent/tool_policy.py）。

回归保护：
  * 分级取代了 guards.py 里并列的 WRITE_TOOLS / DANGEROUS_TOOLS —— 那两套名单已彼此不一致
    （`browser_screenshot` 只在后者里），用工具名表达策略必然漂移；
  * 未声明工具必须 fail-closed 到 write（漏登记 = 多一次确认，而不是少一次）；
  * 命令类工具按**内容**判定：`shell_exec` 既能 `ls` 也能 `rm -rf`；
  * 参数归一化是票据绑定与重复检测的共同基础 —— 改个写法就能绕开的话，两者都等于没有。
"""
import pytest

from app.agent.tool_policy import (
    DELETE,
    EXTERNAL,
    READ,
    WRITE,
    args_hash,
    canonical_args,
    requires_confirmation,
    requires_second_check,
    tool_level,
)


def test_levels_for_representative_tools():
    assert tool_level("read_file") == READ
    assert tool_level("grep_files") == READ
    assert tool_level("write_file") == WRITE
    assert tool_level("web_fetch") == EXTERNAL
    assert tool_level("skill_install") == EXTERNAL
    assert tool_level("job_kill") == DELETE


def test_prefix_rule_covers_dynamic_tool_names():
    # 工具名随 action 变化（browser_navigate / browser_click / …）：前缀规则保证不漏
    assert tool_level("browser_click") == EXTERNAL
    assert tool_level("browser_navigate") == EXTERNAL
    assert tool_level("web_something_new") == EXTERNAL


def test_unknown_tool_is_fail_closed():
    assert tool_level("brand_new_tool_xyz") == WRITE
    # 未声明 → ask 下要确认、auto 下不拦（与 write 一致），绝不是 read
    assert requires_confirmation(tool_level("brand_new_tool_xyz"), "ask") is True


def test_command_tool_level_depends_on_content():
    assert tool_level("shell_exec", {"command": "rm -rf /tmp/x"}) == DELETE
    assert tool_level("shell_exec", {"command": "DROP TABLE users"}) == DELETE
    assert tool_level("shell_exec", {"command": "git push --force"}) == DELETE
    assert tool_level("run_code", {"code": "shutil.rmtree('x')"}) == DELETE
    assert tool_level("shell_exec", {"command": "ls -la"}) == WRITE
    assert tool_level("shell_exec", {"command": "git status"}) == WRITE
    # 无法判定（没有命令文本）时保守停在 DELETE
    assert tool_level("shell_exec", {}) == DELETE


@pytest.mark.parametrize(
    "command",
    [
        "echo ok & rm -rf victim",
        "echo ok; rm -rf victim",
        "echo ok && rm -rf victim",
        "echo ok || rm -rf victim",
        "echo ok | rm -rf victim",
        "echo ok > output.txt",
        "(rm -rf victim)",
        "{ echo ok; rm -rf victim; }",
        "FOO=bar rm -rf victim",
        "python -c \"import os; os.system('id')\"",
        "python -Bc \"import os; os.system('id')\"",
        "python script.py",
        "python -m json.tool",
        "echo ok\nrm -rf victim",
        "echo 'ok; rm -rf victim' && rm -rf victim",
    ],
)
def test_shell_prefix_cannot_downgrade_complex_or_python_commands(command):
    level = tool_level("shell_exec", {"command": command})
    assert level == DELETE
    assert requires_confirmation(level, "auto") is True
    assert requires_second_check(level) is True


@pytest.mark.parametrize("command", ["echo 'a; b'", "ls -la", "cat README.md", "git status"])
def test_provably_simple_shell_commands_remain_write(command):
    assert tool_level("shell_exec", {"command": command}) == WRITE


@pytest.mark.parametrize(
    ("tool", "key", "source"),
    [
        ("execute_python", "code", "print('hello')"),
        ("run_code", "code", "print('hello')"),
        ("execute_python", "code", "import os\nos.system('id')"),
    ],
)
def test_python_source_is_never_downgraded_by_prefix(tool, key, source):
    level = tool_level(tool, {key: source})
    assert level == DELETE
    assert requires_confirmation(level, "auto") is True


def test_confirmation_matrix():
    for mode, expected in (("ask", True), ("auto", False), ("yolo", False)):
        assert requires_confirmation(WRITE, mode) is expected, mode
    for mode, expected in (("ask", True), ("auto", True), ("yolo", False)):
        assert requires_confirmation(DELETE, mode) is expected, mode
        assert requires_confirmation(EXTERNAL, mode) is expected, mode
    assert requires_confirmation(READ, "ask") is False


def test_second_check_only_for_irreversible_and_external():
    assert requires_second_check(DELETE) is True
    assert requires_second_check(EXTERNAL) is True
    assert requires_second_check(WRITE) is False
    assert requires_second_check(READ) is False


def test_args_hash_normalizes_paths_and_ordering():
    # 同一个意图的不同写法必须同哈希
    assert args_hash("read_file", {"path": "./a.txt"}) == args_hash("read_file", {"path": "a.txt"})
    assert args_hash("read_file", {"path": "a/b/"}) == args_hash("read_file", {"path": "a/b"})
    # 键顺序无关 + 字符串去空白
    assert args_hash("write_file", {"path": "a", "content": " x "}) == args_hash(
        "write_file", {"content": "x", "path": "a"}
    )
    # 真正不同 → 不同哈希
    assert args_hash("read_file", {"path": "a"}) != args_hash("read_file", {"path": "b"})
    assert args_hash("read_file", {"path": "a"}) != args_hash("write_file", {"path": "a"})


def test_canonical_args_tolerates_bad_input():
    assert canonical_args("read_file", None) == {}
    assert canonical_args("read_file", "not-a-dict") == {}  # type: ignore[arg-type]


def test_git_commit_always_requires_confirmation():
    from app.agent.tool_policy import (
        ALWAYS_CONFIRM_TOOLS,
        requires_confirmation_for,
        requires_second_check_for,
    )

    assert "git_commit" in ALWAYS_CONFIRM_TOOLS
    for mode in ("ask", "auto", "yolo"):
        assert requires_confirmation_for("git_commit", WRITE, mode) is True, mode
    assert requires_second_check_for("git_commit", WRITE) is True
    # 其他工具保持原矩阵语义
    assert requires_confirmation_for("write_file", WRITE, "yolo") is False
    assert requires_second_check_for("write_file", WRITE) is False


def test_plain_safe_fast_path_is_equivalent_to_full_check():
    """快速正向路径命中的命令必须被原完整路径同样判为安全且不携带内联代码。"""
    from app.agent.tool_policy import _is_plain_safe_simple_command
    from app.tools.terminal import analyse_inline_code

    safe = [
        "ls -la src",
        "echo hello world",
        "pwd",
        "head -n 5 readme.md",
        "git status",
        "git log",
        "git diff",
        "git show",
        "python --version",
        "go version",
        "node --version",
        "npm --version",
    ]
    for command in safe:
        assert _is_plain_safe_simple_command(command), command
        assert tool_level("shell_exec", {"command": command}) == WRITE, command
        assert analyse_inline_code(command, "posix").carries is False, command
        assert tool_level("persistent_shell", {"command": command}) == WRITE, command

    # 非快速路径但原完整路径判为安全（大小写/含大写文件名）仍必须保持 WRITE。
    for command in ("head -n 5 README.md", "LS -la"):
        assert not _is_plain_safe_simple_command(command), command
        assert tool_level("shell_exec", {"command": command}) == WRITE, command

    unsafe = [
        "ls $(rm -rf x)",
        "ls `id`",
        "ls ../x",
        "cat /etc/passwd",
        "python -c 'print(1)'",
        "echo hi\nrm -rf x",
        "FOO=bar ls",
        "ls & rm x",
        "git push --force",
        "git diff --stat",
    ]
    for command in unsafe:
        assert not _is_plain_safe_simple_command(command), command
        assert tool_level("shell_exec", {"command": command}) == DELETE, command
