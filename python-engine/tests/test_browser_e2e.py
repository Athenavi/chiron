"""BC-1 第一阶段：真实 Playwright Chromium 端到端测试。

与 ``test_browser_tools.py`` 里的 FakeManager 不同，这里启动**真实 Chromium** 与本地
HTTP 测试页，验证 ``browser_*`` 工具从入口闸门到页面动作的真实执行链：

* navigate / read / type / click / scroll / screenshot / get_state / tab 全链路；
* 不同 ``tenant:user`` 各自独立 BrowserContext（cookie、页面状态不串）；
* ``network=offline`` 下公网导航与页面子请求被拦，本机页面仍可用；
* ``credential=isolated`` 下浏览器工具在**启动浏览器之前**就被 registry 拒绝。

标记 ``network``：会起本地监听端口与浏览器子进程，不进入零依赖稳定子集。
浏览器二进制不可用时 skip（环境缺失，不应误报引擎失败）。
"""

from __future__ import annotations

import asyncio
import base64
import json
import os
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from typing import Any
from urllib.parse import urlparse

import pytest

import app.main  # noqa: F401 — 初始化 app 包，避免循环导入
from app.agent.runtime import AgentRuntime, AgentTask
from app.gateway.provider import ChatResponse, ToolCall
from app.isolation_policy import set_policy_context
from app.tools import browser
from app.tools.context import set_tool_context
from app.tools.registry import registry

pytestmark = pytest.mark.network


@pytest.fixture(autouse=True)
def _local_desktop_mode(monkeypatch: pytest.MonkeyPatch) -> None:
    """这些用例启动本机 Playwright，属于本机桌面模式，显式打开开关。"""
    monkeypatch.setenv("CHIRON_DESKTOP_LOCAL", "1")

_REPO_ROOT = Path(__file__).resolve().parents[2]
_BUNDLED_BROWSERS = (
        _REPO_ROOT / "frontend-vue" / "assets" / "playwright-browsers" / "win32-x64"
)

_HOME_HTML = """<!doctype html>
<html lang="zh-CN">
<head><meta charset="utf-8"><title>Chiron E2E Home</title>
<style>html,body{margin:0} body{min-height:2400px;font-family:sans-serif}</style></head>
<body>
<h1 id="title">Browser E2E Home</h1>
<a id="next" href="/second">go second</a>
<input id="name" aria-label="name">
<button id="submit" onclick="document.getElementById('result').textContent='hello '+document.getElementById('name').value">Submit</button>
<div id="result">empty</div>
<button id="set-cookie" onclick="document.cookie='chiron_e2e=alice; path=/'; document.getElementById('cookies').textContent=document.cookie">set cookie</button>
<div id="cookies">no-cookie</div>
<p id="bottom" style="margin-top:2000px">bottom-marker</p>
</body></html>"""

_SECOND_HTML = """<!doctype html>
<html lang="zh-CN">
<head><meta charset="utf-8"><title>Chiron E2E Second</title></head>
<body><h1 id="title">Second Page</h1><p id="note">navigated second</p></body></html>"""

_OFFLINE_HTML = """<!doctype html>
<html lang="zh-CN">
<head><meta charset="utf-8"><title>Chiron E2E Offline</title></head>
<body>
<h1 id="title">Offline E2E Page</h1>
<img id="remote-pixel" src="https://example.com/pixel.png"
     onerror="document.getElementById('remote-state').textContent='blocked'"
     onload="document.getElementById('remote-state').textContent='loaded'">
<div id="remote-state">pending</div>
</body></html>"""

_PAGES = {
    "/": _HOME_HTML,
    "/second": _SECOND_HTML,
    "/offline": _OFFLINE_HTML,
}


class _Handler(BaseHTTPRequestHandler):
    def do_GET(self) -> None:  # noqa: N802 — BaseHTTPRequestHandler 约定方法名
        path = urlparse(self.path).path
        self.server.requests.append(path)  # type: ignore[attr-defined]
        if path == "/favicon.ico":
            self.send_response(204)
            self.end_headers()
            return
        html = _PAGES.get(path)
        if html is None:
            self.send_response(404)
            self.end_headers()
            return
        body = html.encode("utf-8")
        self.send_response(200)
        self.send_header("Content-Type", "text/html; charset=utf-8")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def log_message(self, format: str, *args: object) -> None:  # noqa: A002
        return


@pytest.fixture(autouse=True)
def _clean_browser_context():
    """每个用例前后重置策略与工具上下文，避免 contextvar 跨用例残留。"""
    set_policy_context(None)
    set_tool_context(
        session_id="", user_id="", tenant_id="", isolation={},
        shadow_root="", project_root="",
    )
    yield
    set_policy_context(None)
    set_tool_context(
        session_id="", user_id="", tenant_id="", isolation={},
        shadow_root="", project_root="",
    )


@pytest.fixture
def http_site():
    """本地 HTTP 测试站点，返回 (server, base_url)。"""
    server = ThreadingHTTPServer(("127.0.0.1", 0), _Handler)
    server.daemon_threads = True
    server.requests = []  # type: ignore[attr-defined]
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    try:
        yield server, f"http://127.0.0.1:{server.server_address[1]}"
    finally:
        server.shutdown()
        server.server_close()
        thread.join(timeout=5)


@pytest.fixture
async def real_browser(monkeypatch):
    """启动真实 Chromium，并把 BrowserManager 绑定为工具层单例。"""
    monkeypatch.delenv("CHIRON_BROWSER_CDP_URL", raising=False)
    monkeypatch.delenv("CHIRON_BROWSER_EXECUTABLE", raising=False)
    monkeypatch.delenv("CHIRON_BROWSER_VIEW_URL", raising=False)
    monkeypatch.delenv("CHIRON_BROWSER_HIGHLIGHT_URL", raising=False)
    monkeypatch.setenv("CHIRON_BROWSER_HEADLESS", "1")

    original_browsers_path = os.environ.get("PLAYWRIGHT_BROWSERS_PATH")
    if _BUNDLED_BROWSERS.is_dir():
        monkeypatch.setenv("PLAYWRIGHT_BROWSERS_PATH", str(_BUNDLED_BROWSERS))

    manager = browser.BrowserManager()
    browser.bind_manager(manager)
    try:
        try:
            await manager._ensure_browser()
        except browser.BrowserUnavailableError:
            # 仓库内置浏览器版本与当前 playwright 不匹配时，退回本机默认缓存再试一次。
            if _BUNDLED_BROWSERS.is_dir():
                if original_browsers_path is not None:
                    monkeypatch.setenv("PLAYWRIGHT_BROWSERS_PATH", original_browsers_path)
                else:
                    monkeypatch.delenv("PLAYWRIGHT_BROWSERS_PATH", raising=False)
                await manager._ensure_browser()
            else:
                raise
    except browser.BrowserUnavailableError as exc:  # pragma: no cover - 环境缺失
        await manager.close()
        browser.bind_manager(None)
        pytest.skip(f"真实 Chromium 不可用：{exc}")
    try:
        yield manager
    finally:
        await manager.close()
        browser.bind_manager(None)


def _as_alice() -> None:
    set_tool_context(
        tenant_id="1", user_id="alice", session_id="e2e",
        isolation={}, shadow_root="", project_root="",
    )


def _as_bob() -> None:
    set_tool_context(
        tenant_id="1", user_id="bob", session_id="e2e",
        isolation={}, shadow_root="", project_root="",
    )


async def test_offline_and_isolated_gates_refuse_before_launching_browser(
        tmp_path: Path, monkeypatch: pytest.MonkeyPatch,
) -> None:
    """两个闸门必须在 registry 层、浏览器启动之前生效。

    未启动浏览器是可断言的副作用：一旦闸门漏过，``_ensure_browser`` 会创建 ``_pw``
    并拉起 Chromium 进程 —— 这里用未 launch 的 BrowserManager 钉住“没有发生”。
    """
    manager = browser.BrowserManager()
    monkeypatch.setattr(browser, "_manager", manager)
    _as_alice()

    set_policy_context({"network": "offline", "credentials": "standard"})
    offline = await registry.execute("browser_navigate", {"url": "https://example.com/"})
    assert offline.get("error_code") == "isolation_network_denied"
    assert manager._browser is None and manager._pw is None

    shadow = tmp_path / "shadow"
    shadow.mkdir()
    set_tool_context(shadow_root=str(shadow))
    set_policy_context({"network": "default", "credentials": "isolated"})
    isolated = await registry.execute("browser_navigate", {"url": "http://127.0.0.1:9/"})
    assert isolated.get("error_code") == "isolation_credential_denied"
    assert manager._browser is None and manager._pw is None


async def test_real_browser_full_tool_chain(http_site, real_browser) -> None:
    """真实 Chromium 上跑通 navigate/read/type/click/scroll/screenshot/state/tab。"""
    server, base = http_site
    _as_alice()
    set_policy_context({"network": "default", "credentials": "standard"})

    nav = await registry.execute("browser_navigate", {"url": base + "/"})
    assert nav.get("error") is None, nav
    assert nav["status"] == 200
    assert "Chiron E2E Home" in nav["title"]
    assert "/" in server.requests

    title = await browser.browser_read("#title")
    assert "Browser E2E Home" in title["text"]

    typed = await browser.browser_type("#name", "Ada Lovelace")
    assert typed["ok"] is True
    clicked = await browser.browser_click("#submit")
    assert clicked["ok"] is True
    result = await browser.browser_read("#result")
    assert result["text"].strip() == "hello Ada Lovelace"

    whole = await browser.browser_read("*")
    assert "bottom-marker" in whole["text"]
    assert "Browser E2E Home" in whole["text"]

    scrolled = await browser.browser_scroll("down", 700)
    assert scrolled["ok"] is True and scrolled["direction"] == "down"
    page = real_browser._tabs["1:alice"][0].page
    assert await page.evaluate("window.scrollY") > 0

    shot = await browser.browser_screenshot()
    assert shot["mime"] == "image/png"
    raw = base64.b64decode(shot["image_base64"])
    assert raw.startswith(b"\x89PNG\r\n\x1a\n")
    assert shot["bytes"] == len(raw)
    assert len(raw) > 1000

    state = await browser.browser_get_state()
    assert "Browser E2E Home" in state["text"]

    first_tab = nav["tab_id"]
    second = await browser.browser_tab_create(base + "/second")
    assert second["tab_id"] != first_tab
    assert second["url"].endswith("/second")
    listed = await browser.browser_tab_list()
    assert {tab["tab_id"] for tab in listed["tabs"]} == {first_tab, second["tab_id"]}

    switched = await browser.browser_tab_switch(first_tab)
    assert switched["active"] is True
    assert "Browser E2E Home" in (await browser.browser_read("#title"))["text"]

    closed = await browser.browser_tab_close(second["tab_id"])
    assert closed["closed"] == second["tab_id"]
    remaining = await browser.browser_tab_list()
    assert [tab["tab_id"] for tab in remaining["tabs"]] == [first_tab]


async def test_owner_contexts_are_isolated(http_site, real_browser) -> None:
    """不同 tenant:user 各自独立 BrowserContext：页面状态与 cookie 都不串。"""
    _, base = http_site
    set_policy_context({"network": "default", "credentials": "standard"})

    _as_alice()
    await browser.browser_navigate(base + "/")
    await browser.browser_type("#name", "alice-secret")
    await browser.browser_click("#submit")
    assert "alice-secret" in (await browser.browser_read("#result"))["text"]
    await browser.browser_click("#set-cookie")
    alice_cookies = (await browser.browser_read("#cookies"))["text"]
    assert "chiron_e2e=alice" in alice_cookies

    _as_bob()
    await browser.browser_navigate(base + "/")
    bob_result = (await browser.browser_read("#result"))["text"].strip()
    assert bob_result == "empty", "bob 不应看到 alice 的页面状态"
    bob_cookies = (await browser.browser_read("#cookies"))["text"]
    assert "chiron_e2e=alice" not in bob_cookies

    alice_ctx = real_browser._contexts.get("1:alice")
    bob_ctx = real_browser._contexts.get("1:bob")
    assert alice_ctx is not None and bob_ctx is not None
    assert alice_ctx is not bob_ctx


async def test_offline_blocks_public_navigation_and_subrequests(
        http_site, real_browser,
) -> None:
    """offline 下：公网导航被拒，本机页面可开，但页内公网子请求也拦下。"""
    _, base = http_site
    _as_alice()
    set_policy_context({"network": "offline", "credentials": "standard"})

    denied = await registry.execute("browser_navigate", {"url": "https://example.com/"})
    assert denied.get("error_code") == "isolation_network_denied"

    local = await browser.browser_navigate(base + "/offline")
    assert local.get("error") is None, local
    assert local["status"] == 200
    title = await browser.browser_read("#title")
    assert "Offline E2E Page" in title["text"]

    # 页面内 <img src="https://example.com/pixel.png"> 由 route 闸门 abort，触发 onerror。
    state = ""
    for _ in range(40):
        state = (await browser.browser_read("#remote-state"))["text"].strip()
        if state == "blocked":
            break
        await asyncio.sleep(0.1)
    assert state == "blocked", f"公网子请求未被拦截（onerror 未触发）：{state!r}"


class _ScriptedGateway:
    """按轮次吐出预置 chunk 的假网关，用于驱动真实 AgentRuntime 回合。"""

    def __init__(self, turns: list[list[ChatResponse]]) -> None:
        self._turns = list(turns)
        self.calls: list[dict[str, Any]] = []

    async def chat_stream(self, messages: Any, model: str, **kwargs: Any) -> Any:
        self.calls.append(
            {
                "roles": [m.role for m in messages],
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


async def test_real_agent_turn_drives_browser_tools(
        http_site, real_browser, monkeypatch: pytest.MonkeyPatch
) -> None:
    """真实 AgentRuntime 回合经 registry 顺序执行浏览器工具，直到模型收尾。"""
    _, base = http_site
    set_policy_context({"network": "default", "credentials": "standard"})

    async def _allow(*_args: Any, **_kwargs: Any) -> dict[str, Any]:
        return {
            "allowed": True,
            "level": "read",
            "requires_user_approval": False,
            "requires_second_check": False,
        }

    # 单测里没有网关 broker；浏览器工具的授权在真实部署里由服务端裁定。
    monkeypatch.setattr("app.tools.broker.authorize", _allow)
    gateway = _ScriptedGateway(
        [
            _call_turn("browser_navigate", {"url": base + "/"}, "c1"),
            _call_turn(
                "browser_type", {"selector": "#name", "text": "Ada Lovelace"}, "c2"
            ),
            _call_turn("browser_click", {"selector": "#submit"}, "c3"),
            _call_turn("browser_read", {"selector": "#result"}, "c4"),
            _call_turn("browser_screenshot", {}, "c5"),
            [ChatResponse(content="已提交：hello Ada Lovelace", finish_reason="stop")],
        ]
    )
    runtime = AgentRuntime(gateway=gateway)
    task = AgentTask(
        id="browser-turn-e2e",
        tenant_id="1",
        user_id="alice",
        session_id="browser-turn-e2e",
        content="打开页面，输入 Ada Lovelace，点击提交并截图",
        system_prompt="sp",
        llm_config={"mode": "normal", "tools_mode": "yolo"},
        max_turns=10,
    )
    events = [event async for event in runtime.run(task)]

    # 模型确实看到了 browser_* 工具面
    assert gateway.calls, "AgentRuntime 未调用模型"
    exposed = set(gateway.calls[0]["tool_names"])
    assert {
               "browser_navigate",
               "browser_type",
               "browser_click",
               "browser_read",
               "browser_screenshot",
           } <= exposed

    called = [e.tool_name for e in events if e.type == "tool_call"]
    assert called == [
        "browser_navigate",
        "browser_type",
        "browser_click",
        "browser_read",
        "browser_screenshot",
    ]

    results = {e.tool_name: json.loads(e.content) for e in events if e.type == "tool_result"}
    assert results["browser_navigate"].get("error") is None
    assert results["browser_type"].get("ok") is True
    assert results["browser_read"]["text"].strip() == "hello Ada Lovelace"
    shot = results["browser_screenshot"]
    assert shot["mime"] == "image/png"
    raw = base64.b64decode(shot["image_base64"])
    assert raw.startswith(b"\x89PNG\r\n\x1a\n")

    done = [e for e in events if e.type in ("done", "error")]
    assert done, "回合缺少终态事件"
    assert done[-1].type == "done", f"回合异常：{done[-1].error or done[-1].content}"
    answer_text = "".join(e.content or "" for e in events if e.type in ("text", "done"))
    assert "hello Ada Lovelace" in answer_text, "最终回答应包含浏览器页面读回的结果"
