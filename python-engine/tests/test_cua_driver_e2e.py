"""BC-1：随包 cua-driver MCP 经 ``use_capability`` 的真实桌面 E2E。

与 ``test_builtin_plugins.py`` 的假 MCP client 不同，这里启动随应用分发的真实
``cua-driver.exe mcp``，经 ``MCPClientPool._start_builtin_plugins`` 把全部工具注册为
隐藏来源（``SOURCE_MCP``），再经 ``use_capability`` 或真实 ``AgentRuntime`` 回合驱动。

覆盖点：
* cua-driver 工具不出现在模型可见工具清单里，必须经 ``use_capability`` 发现/调用；
* 无参 ``use_capability`` 能列出随包 cua-driver 的真实工具（含 ``list_windows`` /
  ``get_screen_size``）；
* 真实 Agent 回合经代理调用后，工具结果能回灌到模型消息里，回合正常收尾；
* 在一个隔离的 WinForms 测试窗口（离屏、无任务栏按钮）上完成一次真实点击与输入
  （UIA 无障碍路径，不抢用户焦点），并用 cua-driver 重新观察验证结果。

标记 ``network``：会启动真实 MCP 子进程并读当前桌面，不进入零依赖稳定子集。
只在 Windows 且找到随包二进制时运行，其余平台/环境 skip（环境缺失不误报引擎失败）。
"""

from __future__ import annotations

import asyncio
import json
import os
import shutil
import subprocess
import sys
from collections.abc import AsyncIterator
from pathlib import Path
from typing import Any

import pytest

import app.main  # noqa: F401 — 初始化 app 包，避免循环导入
from app.agent.runtime import AgentRuntime, AgentTask
from app.gateway.provider import ChatResponse, ToolCall
from app.isolation_policy import set_policy_context
from app.plugins import builtin as builtin_mod
from app.plugins.pool import MCPClientPool
from app.tools.context import set_tool_context
from app.tools.registry import SOURCE_MCP, registry

pytestmark = pytest.mark.network

_REPO_ROOT = Path(__file__).resolve().parents[2]
_BUNDLED_CUA_DRIVER = (
        _REPO_ROOT / "frontend-vue" / "assets" / "cua-driver" / "win32-x64" / "cua-driver.exe"
)


def _cua_driver_binary() -> Path | None:
    explicit = (os.getenv("CHIRON_CUA_DRIVER_BIN") or "").strip()
    if explicit:
        candidate = Path(explicit)
        return candidate if candidate.is_file() else None
    return _BUNDLED_CUA_DRIVER if _BUNDLED_CUA_DRIVER.is_file() else None


def _reset_contexts() -> None:
    set_policy_context(None)
    set_tool_context(
        session_id="",
        user_id="",
        tenant_id="",
        isolation={},
        shadow_root="",
        project_root="",
    )


@pytest.fixture(autouse=True)
def _clean_contexts() -> AsyncIterator[None]:
    """每个用例前后恢复策略与工具上下文，避免污染全局状态。"""
    _reset_contexts()
    try:
        yield None
    finally:
        _reset_contexts()


@pytest.fixture
async def real_cua_driver(
        monkeypatch: pytest.MonkeyPatch,
) -> AsyncIterator[MCPClientPool]:
    """启动真实随包 cua-driver MCP 并从全局 registry 清理它注册的工具。"""
    if sys.platform != "win32":
        pytest.skip("cua-driver 桌面观察 E2E 只在 Windows 运行")
    binary = _cua_driver_binary()
    if binary is None:
        pytest.skip("未找到随包 cua-driver 可执行文件（frontend-vue/assets/cua-driver/...）")

    monkeypatch.setenv("CHIRON_CUA_DRIVER_BIN", str(binary))
    # E2E 验证的是本地桌面直连路径（远端转发由 test_cua_device.py 覆盖）。
    monkeypatch.setenv("CHIRON_DESKTOP_LOCAL", "1")
    # 测试不修改本机持久化的 telemetry 开关。
    monkeypatch.setattr(builtin_mod.BuiltinPlugin, "prepare", lambda self, command: None)
    plugin = next(
        (p for p in builtin_mod.builtin_plugins() if p.name == "cua-driver"),
        None,
    )
    assert plugin is not None, "内置插件清单缺少 cua-driver"
    monkeypatch.setattr(builtin_mod, "available_builtin_plugins", lambda: [plugin])

    before = set(registry.list_names())
    pool = MCPClientPool()
    await pool._start_builtin_plugins()  # noqa: SLF001
    registered = set(registry.list_names()) - before
    if not any(name.startswith("cua-driver_") for name in registered):
        await pool.stop()  # noqa: SLF001
        pytest.skip("随包 cua-driver 未能注册 MCP 工具（桌面会话不可用？）")
    try:
        yield pool
    finally:
        await pool.stop()  # noqa: SLF001
        for name in registered:
            registry.unregister(name)


async def test_cua_driver_is_hidden_and_discoverable_via_use_capability(
        real_cua_driver: MCPClientPool,
) -> None:
    """cua-driver 工具是隐藏来源：模型清单看不到，但 use_capability 无参发现能列出。"""
    set_policy_context({"network": "default", "credentials": "standard"})
    list_tool = registry.get("cua-driver_list_windows")
    screen_tool = registry.get("cua-driver_get_screen_size")
    assert list_tool is not None and list_tool.source == SOURCE_MCP
    assert screen_tool is not None and screen_tool.source == SOURCE_MCP
    assert list_tool.read_only is False, "cua-driver 是写型内置插件，credential=isolated 下应整批禁用"

    visible = {t["function"]["name"] for t in registry.to_openai_tools("alice")}
    assert "cua-driver_list_windows" not in visible
    assert "use_capability" in visible

    discovered = await registry.execute("use_capability", {})
    names = {c["name"] for c in discovered.get("capabilities", [])}
    assert {"cua-driver_list_windows", "cua-driver_get_screen_size"} <= names


class _ScriptedGateway:
    """按轮次吐出预置 chunk 的假网关，记录每轮看到的工具面与消息。"""

    def __init__(self, turns: list[list[ChatResponse]]) -> None:
        self._turns = list(turns)
        self.calls: list[dict[str, Any]] = []

    async def chat_stream(self, messages: Any, model: str, **kwargs: Any) -> Any:
        self.calls.append(
            {
                "messages": list(messages),
                "tool_names": [
                    t["function"]["name"] for t in (kwargs.get("tools") or [])
                ],
            }
        )
        turn = self._turns.pop(0) if self._turns else [
            ChatResponse(content="done", finish_reason="stop")
        ]
        for chunk in turn:
            yield chunk


def _call_turn(name: str, arguments: dict[str, Any], call_id: str) -> list[ChatResponse]:
    return [
        ChatResponse(
            content="",
            finish_reason="tool_calls",
            tool_calls=[
                ToolCall(
                    id=call_id,
                    name=name,
                    arguments=json.dumps(arguments, ensure_ascii=False),
                )
            ],
        )
    ]


async def test_real_agent_turn_observes_desktop_via_use_capability(
        real_cua_driver: MCPClientPool, monkeypatch: pytest.MonkeyPatch
) -> None:
    """真实 Agent 回合经 use_capability 调用 cua-driver 观察窗口与主屏信息。"""
    set_policy_context({"network": "default", "credentials": "standard"})
    set_tool_context(
        session_id="cua-e2e",
        user_id="alice",
        tenant_id=1,
        isolation={},
        shadow_root="",
        project_root="",
    )

    async def _allow(*_args: Any, **_kwargs: Any) -> dict[str, Any]:
        return {
            "allowed": True,
            "level": "read",
            "requires_user_approval": False,
            "requires_second_check": False,
        }

    # 单测环境没有网关 broker；真实部署由服务端裁定 use_capability 的授权。
    monkeypatch.setattr("app.tools.broker.authorize", _allow)

    gateway = _ScriptedGateway(
        [
            _call_turn(
                "use_capability",
                {"capability": "cua-driver_list_windows", "arguments": {}},
                "cua-1",
            ),
            _call_turn(
                "use_capability",
                {"capability": "cua-driver_get_screen_size", "arguments": {}},
                "cua-2",
            ),
            [ChatResponse(content="已观察到桌面窗口与主显示器信息。", finish_reason="stop")],
        ]
    )
    runtime = AgentRuntime(gateway=gateway)
    task = AgentTask(
        id="cua-driver-turn-e2e",
        tenant_id="1",
        user_id="alice",
        session_id="cua-e2e",
        content="用 cua-driver 看一下当前桌面窗口和主显示器的缩放",
        system_prompt="sp",
        llm_config={"mode": "normal", "tools_mode": "yolo"},
        max_turns=8,
    )
    events = [event async for event in runtime.run(task)]

    assert gateway.calls, "AgentRuntime 未调用模型"
    exposed = set(gateway.calls[0]["tool_names"])
    assert "use_capability" in exposed
    assert not any(name.startswith("cua-driver_") for name in exposed), (
        "cua-driver 是隐藏来源，不能直接进入模型可见工具清单"
    )

    called = [e.tool_name for e in events if e.type == "tool_call"]
    assert called == ["use_capability", "use_capability"]

    results = {
        e.tool_call_id: json.loads(e.content)
        for e in events
        if e.type == "tool_result"
    }
    windows = results["cua-1"]
    screen = results["cua-2"]
    assert "error" not in windows or not windows["error"], windows
    assert "error" not in screen or not screen["error"], screen

    windows_text = json.dumps(windows, ensure_ascii=False).lower()
    assert "window" in windows_text or "窗口" in windows_text, (
        f"cua-driver_list_windows 未返回窗口观察信息：{windows_text[:300]}"
    )
    screen_structured = screen.get("structuredContent")
    assert isinstance(screen_structured, dict), screen
    assert screen_structured.get("width", 0) > 0
    assert screen_structured.get("height", 0) > 0
    assert screen_structured.get("scale_factor", 0) > 0

    # 工具结果确实回灌给了下一轮模型调用（不是只发给前端）。
    later_messages = " ".join(
        str(getattr(m, "content", "") or "") for m in gateway.calls[-1]["messages"]
    ).lower()
    assert "cua-driver_list_windows" in later_messages or "window" in later_messages, (
        "cua-driver 的观察结果没有回灌到模型消息里"
    )

    done = [e for e in events if e.type in ("done", "error")]
    assert done, "回合缺少终态事件"
    assert done[-1].type == "done", f"回合异常：{done[-1].error or done[-1].content}"
    answer_text = "".join(e.content or "" for e in events if e.type in ("text", "done"))
    assert "桌面窗口" in answer_text


# 离屏、无任务栏按钮的 WinForms 测试窗口：真实控件树（Edit/Button/Edit），
# 给 cua-driver 一个可控目标，避免点击/输入落到用户当前窗口中。
_TARGET_FORM_PS1 = r"""
Add-Type -AssemblyName System.Windows.Forms
Add-Type -AssemblyName System.Drawing

$form = New-Object System.Windows.Forms.Form
$form.Text = 'Chiron CUA E2E Target'
$form.Width = 420
$form.Height = 220
$form.StartPosition = 'Manual'
$form.Location = New-Object System.Drawing.Point(-2000, -2000)
$form.ShowInTaskbar = $false

$targetBox = New-Object System.Windows.Forms.TextBox
$targetBox.Name = 'targetInput'
$targetBox.AccessibleName = 'targetInput'
$targetBox.Location = New-Object System.Drawing.Point(20, 30)
$targetBox.Width = 360
$form.Controls.Add($targetBox)

$submitButton = New-Object System.Windows.Forms.Button
$submitButton.Name = 'submitButton'
$submitButton.AccessibleName = 'submitButton'
$submitButton.Text = 'Submit'
$submitButton.Location = New-Object System.Drawing.Point(20, 75)
$submitButton.Width = 100
$form.Controls.Add($submitButton)

$resultBox = New-Object System.Windows.Forms.TextBox
$resultBox.Name = 'resultBox'
$resultBox.AccessibleName = 'resultBox'
$resultBox.ReadOnly = $true
$resultBox.Text = 'idle'
$resultBox.Location = New-Object System.Drawing.Point(20, 120)
$resultBox.Width = 360
$form.Controls.Add($resultBox)

$submitButton.Add_Click({
    $resultBox.Text = 'clicked:' + $targetBox.Text
})

[System.Windows.Forms.Application]::Run($form)
"""


async def _cua_call(capability: str, arguments: dict[str, Any]) -> dict[str, Any]:
    """经 ``use_capability`` 调用一个 cua-driver 工具并返回 structuredContent。"""
    result = await registry.execute(
        "use_capability",
        {"capability": capability, "arguments": arguments},
    )
    if isinstance(result, dict) and result.get("error"):
        raise AssertionError(f"{capability} 返回错误：{result['error']}")
    sc = result.get("structuredContent") if isinstance(result, dict) else None
    if not isinstance(sc, dict):
        raise AssertionError(f"{capability} 缺少 structuredContent：{str(result)[:500]}")
    return sc


async def test_cua_driver_real_click_and_type_on_isolated_window(
        real_cua_driver: MCPClientPool, tmp_path: Path
) -> None:
    """真实 cua-driver 观察自建窗口，完成一次点击与输入并读回结果。

    使用 UIA 无障碍路径（``element_token``）：输入走 ValuePattern，点击走 Invoke，
    全程 background 不抢前台；验证通过重新 ``get_window_state`` 读控件值完成。
    """
    assert real_cua_driver is not None
    powershell = shutil.which("powershell.exe")
    if powershell is None:
        pytest.skip("未找到 powershell.exe，无法创建 WinForms 测试窗口")
    set_policy_context({"network": "default", "credentials": "standard"})
    set_tool_context(
        session_id="cua-click-e2e",
        user_id="alice",
        tenant_id=1,
        isolation={},
        shadow_root="",
        project_root="",
    )

    script = tmp_path / "cua_target_form.ps1"
    script.write_text(_TARGET_FORM_PS1, encoding="utf-8")
    proc = subprocess.Popen(
        [
            powershell,
            "-NoProfile",
            "-STA",
            "-ExecutionPolicy",
            "Bypass",
            "-File",
            str(script),
        ],
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
        creationflags=getattr(subprocess, "CREATE_NO_WINDOW", 0),
    )
    try:
        loop = asyncio.get_running_loop()
        window_id: int | None = None
        deadline = loop.time() + 10.0
        last_result: Any = None
        while loop.time() < deadline:
            result = await registry.execute(
                "use_capability",
                {
                    "capability": "cua-driver_list_windows",
                    "arguments": {"pid": proc.pid},
                },
            )
            last_result = result
            sc = result.get("structuredContent") if isinstance(result, dict) else None
            windows = sc.get("windows") if isinstance(sc, dict) else None
            if isinstance(windows, list):
                for window in windows:
                    if isinstance(window, dict) and window.get("window_id"):
                        window_id = int(window["window_id"])
                        break
            if window_id is not None:
                break
            await asyncio.sleep(0.15)
        assert window_id is not None, f"等待 WinForms 测试窗口超时：{last_result}"

        state_args = {
            "pid": proc.pid,
            "window_id": window_id,
            "tree_format": "elements",
            "include_screenshot": False,
        }
        initial = await _cua_call("cua-driver_get_window_state", state_args)
        elements = {
            e.get("label"): e
            for e in initial.get("elements", [])
            if isinstance(e, dict) and e.get("label")
        }
        target_input = elements.get("targetInput")
        submit_button = elements.get("submitButton")
        assert target_input is not None and target_input.get("element_token"), elements
        assert submit_button is not None and submit_button.get("element_token"), elements

        expected = "Ada Lovelace"
        typed = await _cua_call(
            "cua-driver_type_text",
            {"element_token": target_input["element_token"], "text": expected},
        )
        assert typed.get("effect") == "confirmed", typed
        assert typed.get("route") == "accessibility", typed
        assert (typed.get("delivery") or {}).get("mode") == "background", typed

        clicked = await _cua_call(
            "cua-driver_click",
            {"element_token": submit_button["element_token"]},
        )
        assert clicked.get("route") == "accessibility", clicked
        assert (clicked.get("delivery") or {}).get("mode") == "background", clicked

        # UIA Invoke 不保证同步确认；点击后重新观察窗口，直到按钮事件更新结果框。
        expected_result = f"clicked:{expected}"
        deadline = loop.time() + 3.0
        after_elements: dict[str, dict[str, Any]] = {}
        while loop.time() < deadline:
            after = await _cua_call("cua-driver_get_window_state", state_args)
            after_elements = {
                e.get("label"): e
                for e in after.get("elements", [])
                if isinstance(e, dict) and e.get("label")
            }
            if (
                    (after_elements.get("targetInput") or {}).get("value") == expected
                    and (after_elements.get("resultBox") or {}).get("value") == expected_result
            ):
                break
            await asyncio.sleep(0.1)
        assert (after_elements.get("targetInput") or {}).get("value") == expected, after_elements
        assert (after_elements.get("resultBox") or {}).get("value") == expected_result, after_elements
    finally:
        if proc.poll() is None:
            proc.terminate()
            try:
                proc.wait(timeout=5)
            except subprocess.TimeoutExpired:
                proc.kill()
                proc.wait(timeout=5)
