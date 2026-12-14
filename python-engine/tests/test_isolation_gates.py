"""工具闸门与受控开发命令：网络/凭证策略在**执行点**真的生效。

这组用例覆盖三处此前"只有文案、没有强制"的地方：

1. ``credential=isolated`` 的**工具级**闸门（浏览器 / 未声明只读的 MCP / 能力代理）；
2. ``network=offline`` 对**必须联网的开发子命令**的拦截；
3. 受控开发命令只在存在真实工作根（项目 / 影子）时开放。
"""

from __future__ import annotations

import pytest

from app.isolation_policy import set_policy_context
from app.tools.context import set_tool_context
from app.tools.registry import registry
from app.tools.sandbox import check_command_text

#: 夹具工具名：**必须**是库里不存在的名字。用真实工具名注册再 unregister，会把真实
#: 注册项删掉（全局注册表是进程级单例），后续用例看到的是一个缺工具的世界。
PROBE_BROWSER = "browser_zz_probe"
PROBE_MCP = "zz_probe_kb_search"


@pytest.fixture(autouse=True)
def _clean_context(tmp_path):
    shadow = tmp_path / "shadow"
    shadow.mkdir(exist_ok=True)
    set_tool_context(
        project_root="", shadow_root=str(shadow), workspace_mode="shadow", isolation={}
    )
    set_policy_context(None)
    yield
    set_tool_context(project_root="", shadow_root="", workspace_mode="none", isolation={})
    set_policy_context(None)
    # 只清理本文件注册的**假名**夹具工具。绝不能用真实工具名（如 `browser_navigate`）：
    # `registry.unregister` 会把真实注册项一起删掉，后面所有用例都会缺工具。
    for name in (PROBE_BROWSER, PROBE_MCP):
        registry.unregister(name)


async def _register(name: str, *, source: str = "builtin", read_only: bool = False) -> None:
    async def handler(**_: object) -> dict[str, str]:
        return {"ok": "called"}

    registry.register(
        name=name,
        description="test fixture",
        parameters={"type": "object", "properties": {}, "required": []},
        handler=handler,
        source=source,
        read_only=read_only,
    )


async def test_registry_blocks_browser_under_isolated_credentials() -> None:
    await _register(PROBE_BROWSER)
    set_policy_context({"network": "default", "credentials": "standard"})
    assert (await registry.execute(PROBE_BROWSER, {}))["ok"] == "called"

    set_policy_context({"network": "default", "credentials": "isolated"})
    result = await registry.execute(PROBE_BROWSER, {})
    assert result["error_code"] == "isolation_credential_denied"
    assert "browser" in result["error"]


async def test_registry_allows_declared_readonly_mcp_under_isolated() -> None:
    await _register(PROBE_MCP, source="mcp", read_only=True)
    set_policy_context({"network": "default", "credentials": "isolated"})
    assert (await registry.execute(PROBE_MCP, {}))["ok"] == "called"


async def test_registry_blocks_undeclared_mcp_under_isolated() -> None:
    await _register(PROBE_MCP, source="mcp", read_only=False)
    set_policy_context({"network": "default", "credentials": "isolated"})
    result = await registry.execute(PROBE_MCP, {})
    assert result["error_code"] == "isolation_credential_denied"


def _bind_project(tmp_path) -> None:
    project = tmp_path / "project"
    project.mkdir(exist_ok=True)
    set_tool_context(project_root=str(project), shadow_root="", workspace_mode="none")


def test_dev_commands_need_a_real_workspace(tmp_path) -> None:
    """没有项目/影子时，包管理器仍按旧口径拒绝（不给无归属的下载+执行通道）。"""
    set_tool_context(project_root="", shadow_root="", workspace_mode="none")
    assert "not allowed" in str(check_command_text("npm install left-pad"))
    assert "not allowed" in str(check_command_text("pip install requests"))

    _bind_project(tmp_path)
    assert check_command_text("npm install left-pad") is None
    assert check_command_text("pip install requests") is None


def test_dev_commands_offline_blocks_install_only(tmp_path) -> None:
    _bind_project(tmp_path)
    set_policy_context({"network": "offline", "credentials": "standard"})
    blocked = check_command_text("npm install left-pad")
    assert blocked and "isolation_network_denied" in blocked
    assert "isolation_network_denied" in str(check_command_text("pip install requests"))
    assert "isolation_network_denied" in str(check_command_text("npx some-cli"))

    # 跑测试/构建不联网 ⇒ 仍然允许（否则 offline 下无法验证任何改动）
    assert check_command_text("pytest -q") is None
    assert check_command_text("npm test") is None
    assert check_command_text("npm run build") is None
    # 显式本地缓存形态也放行
    assert check_command_text("pip install --no-index requests") is None


def test_dev_commands_default_network_allows_install(tmp_path) -> None:
    _bind_project(tmp_path)
    set_policy_context({"network": "default", "credentials": "standard"})
    assert check_command_text("npm install left-pad") is None


def test_python_module_form_is_gated_too(tmp_path) -> None:
    """`python -m pip install` 的可执行文件是 python —— 不能漏过 offline 判定。

    这也是"影子能跑测试"的关键：`python -m pytest` 是最常见的测试入口，此前被
    "模块源码无法静态检查"一刀切拒绝，投影里就再也跑不了测试。
    """
    _bind_project(tmp_path)
    set_policy_context({"network": "default", "credentials": "standard"})
    assert check_command_text("python -m pytest -q") is None
    assert check_command_text("python -m pip install requests") is None

    set_policy_context({"network": "offline", "credentials": "standard"})
    blocked = check_command_text("python -m pip install requests")
    assert blocked and "isolation_network_denied" in blocked
    assert check_command_text("python -m pip install --no-index requests") is None
    assert check_command_text("python -m pytest -q") is None
    # 非开发模块仍按原口径拒绝（模块源码不可静态检查）
    assert "not" in str(check_command_text("python -m http.server 8080")).lower()


def test_shadow_git_guard_applies_to_shell_text(tmp_path) -> None:
    """持久 shell / 后台命令都过 check_command_text ⇒ 护栏必须在文本层生效。"""
    reason = check_command_text("git worktree add w2")
    assert reason and "shadow_git_denied" in reason
    assert "shadow_git_denied" in str(check_command_text("git gc --prune=now"))
    assert check_command_text("git status") is None
    set_policy_context({"network": "default", "credentials": "isolated"})
    leaked = check_command_text("git show HEAD:.env")
    assert leaked and "shadow_git_denied" in leaked
