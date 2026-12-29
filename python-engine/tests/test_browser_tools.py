"""browser.py 注册契约与 Playwright 后端注入测试。

工具名/参数是模型可见契约，必须与旧版一致；执行后端已从 RPA Hub 换成 Playwright，
这里用 FakeManager 验证参数透传与 fail-loud 语义，不启动真实浏览器。
"""

from __future__ import annotations

import pytest

import app.main  # noqa: F401 — 初始化 app 包，避免循环导入
from app.tools import browser
from app.tools.registry import registry

EXPECTED_TOOLS = {
    "browser_navigate",
    "browser_click",
    "browser_type",
    "browser_read",
    "browser_screenshot",
    "browser_scroll",
    "browser_get_state",
    "browser_tab_list",
    "browser_tab_create",
    "browser_tab_switch",
    "browser_tab_close",
}


class FakeManager:
    """记录调用参数的浏览器替身。"""

    def __init__(self) -> None:
        self.calls: list[tuple[str, str, dict]] = []

    async def _record(self, method: str, owner: str, **kwargs) -> dict:
        self.calls.append((owner, method, kwargs))
        return {"ok": True, "method": method}

    async def navigate(self, owner, url, tab_id=None):
        return await self._record("navigate", owner, url=url, tab_id=tab_id)

    async def click(self, owner, selector, tab_id=None):
        return await self._record("click", owner, selector=selector, tab_id=tab_id)

    async def type_text(self, owner, selector, text, tab_id=None):
        return await self._record("type", owner, selector=selector, text=text, tab_id=tab_id)

    async def read(self, owner, selector, tab_id=None):
        return await self._record("read", owner, selector=selector, tab_id=tab_id)

    async def screenshot(self, owner, *, full_page=False, tab_id=None):
        return await self._record("screenshot", owner, full_page=full_page, tab_id=tab_id)

    async def scroll(self, owner, direction="down", amount=500, tab_id=None):
        return await self._record(
            "scroll", owner, direction=direction, amount=amount, tab_id=tab_id
        )

    async def state(self, owner, tab_id=None):
        return await self._record("state", owner, tab_id=tab_id)

    async def tab_list(self, owner):
        return await self._record("tab_list", owner)

    async def tab_create(self, owner, url=""):
        return await self._record("tab_create", owner, url=url)

    async def tab_switch(self, owner, tab_id):
        return await self._record("tab_switch", owner, tab_id=tab_id)

    async def tab_close(self, owner, tab_id):
        return await self._record("tab_close", owner, tab_id=tab_id)


@pytest.fixture
def fake_manager(monkeypatch):
    manager = FakeManager()
    # 本地 Playwright 后端只在“本机桌面模式”下允许；工具单测显式打开该开关。
    monkeypatch.setenv("CHIRON_DESKTOP_LOCAL", "1")
    monkeypatch.setattr(browser, "_manager", manager)
    return manager


def test_all_11_browser_tools_registered():
    registered = {n for n in registry.list_names() if n.startswith("browser_")}
    assert registered == EXPECTED_TOOLS


def test_browser_tool_schemas_have_required_params():
    navigate = registry.get("browser_navigate")
    assert navigate is not None
    assert "url" in navigate.parameters.get("required", [])

    click = registry.get("browser_click")
    assert click is not None
    assert "selector" in click.parameters.get("required", [])

    switch = registry.get("browser_tab_switch")
    assert switch is not None
    assert "tab_id" in switch.parameters.get("required", [])


async def test_navigate_forwards_url(fake_manager):
    result = await browser.browser_navigate("https://example.com")
    assert result["method"] == "navigate"
    assert fake_manager.calls[0][1:] == (
        "navigate",
        {"url": "https://example.com", "tab_id": None},
    )


async def test_click_forwards_selector(fake_manager):
    await browser.browser_click("#submit-btn")
    assert fake_manager.calls[0][2]["selector"] == "#submit-btn"


async def test_type_forwards_selector_and_text(fake_manager):
    await browser.browser_type("#search", "hello world")
    call = fake_manager.calls[0][2]
    assert call["selector"] == "#search"
    assert call["text"] == "hello world"


async def test_screenshot_defaults(fake_manager):
    await browser.browser_screenshot(full_page=True)
    assert fake_manager.calls[0][2]["full_page"] is True


async def test_scroll_params(fake_manager):
    await browser.browser_scroll(direction="up", amount=300)
    call = fake_manager.calls[0][2]
    assert call["direction"] == "up"
    assert call["amount"] == 300


async def test_tab_id_forwarded(fake_manager):
    await browser.browser_navigate("https://example.com", tab_id=7)
    assert fake_manager.calls[0][2]["tab_id"] == 7


async def test_navigate_empty_url_rejected(fake_manager):
    assert "error" in await browser.browser_navigate("")


async def test_navigate_rejects_non_http_scheme(fake_manager):
    for url in ("file:///etc/passwd", "javascript:alert(1)", "data:text/html,x"):
        assert "error" in await browser.browser_navigate(url), url


async def test_click_empty_selector_rejected(fake_manager):
    assert "error" in await browser.browser_click("")


async def test_type_empty_text_rejected(fake_manager):
    assert "error" in await browser.browser_type("#sel", "")


async def test_tab_switch_invalid_id_rejected(fake_manager):
    assert "error" in await browser.browser_tab_switch(0)
    assert "error" in await browser.browser_tab_switch(-1)


async def test_playwright_missing_fails_loud(monkeypatch):
    """未安装 Playwright 时必须明确报错，不返回假成功。"""
    import builtins

    real_import = builtins.__import__

    def _fake_import(name, *args, **kwargs):
        if name.startswith("playwright"):
            raise ImportError("no playwright")
        return real_import(name, *args, **kwargs)

    monkeypatch.setattr(builtins, "__import__", _fake_import)
    manager = browser.BrowserManager()
    with pytest.raises(browser.BrowserUnavailableError, match="playwright is not installed"):
        await manager._ensure_browser()


# ── CDP 接入语义（P3） ────────────────────────────────────────
#
# 桌面端把内嵌视图的 CDP 端点交给引擎，引擎连上去操作"用户眼前那个页面"。
# 这三条是连接方式换了之后**语义变了**的地方，写错的后果都不是报错而是行为错：
#   1. 新建 context ⇒ 页面出来了但用户看不见；
#   2. close() ⇒ 把用户正在看的窗口一起关掉；
#   3. CDP 连不上时直接抛错 ⇒ 团队模式浏览器工具整块不可用。


class _FakeContext:
    def __init__(self) -> None:
        self.pages: list[object] = []
        self.closed = False

    async def new_page(self):
        raise AssertionError("CDP 模式不该新建页面")


class _FakePage:
    """一个足够像 Playwright Page 的替身：URL 与跨导航标记。"""

    def __init__(self, url: str, *, marker: bool = False) -> None:
        self._url = url
        self._marker = marker

    def url(self) -> str:
        return self._url

    async def evaluate(self, _script: str):
        return self._marker


class _NewPageContext(_FakeContext):
    async def new_page(self):
        page = _FakePage("about:blank")
        self.pages.append(page)
        return page


class _FakeBrowser:
    """CDP 连上来的浏览器：已经有 context，且 close 有副作用。"""

    def __init__(self) -> None:
        self.contexts = [_FakeContext()]
        self.closed = False

    async def close(self) -> None:
        self.closed = True


class _FakePlaywright:
    class chromium:  # noqa: N801 — Playwright 的实例属性名就是 chromium，改成大写写就不是同一个入口了
        @staticmethod
        async def connect_over_cdp(url):
            raise AssertionError("测试里用注入的假实现")

    async def stop(self) -> None:
        pass


@pytest.mark.asyncio
async def test_cdp_adopts_existing_context_instead_of_creating_one():
    """CDP 模式必须复用已有 context：新建的那批页面用户看不见。"""
    manager = browser.BrowserManager()
    manager._cdp_attached = True
    existing = _FakeContext()
    fake_browser = _FakeBrowser()
    fake_browser.contexts = [existing]

    ctx = await manager._adopt_or_create_context(fake_browser)

    assert ctx is existing, "应复用连上来的 context"


@pytest.mark.asyncio
async def test_cdp_adopts_embedded_view_page_by_marker_url(monkeypatch):
    """CDP 模式必须认领桌面的内嵌视图页，否则页面用户看不见。"""
    monkeypatch.setenv("CHIRON_BROWSER_VIEW_URL", "about:blank#chiron-browser-view")
    manager = browser.BrowserManager()
    view = _FakePage("about:blank#chiron-browser-view")
    ctx = _FakeContext()
    ctx.pages = [_FakePage("http://localhost:5173/"), view]
    fake_browser = _FakeBrowser()
    fake_browser.contexts = [ctx]
    manager._browser = fake_browser
    manager._cdp_attached = True

    tabs = await manager._tabs_for("local")

    assert len(tabs) == 1
    assert tabs[0].page is view


@pytest.mark.asyncio
async def test_cdp_prefers_context_that_holds_embedded_view(monkeypatch):
    """内嵌视图在独立 Electron partition，不保证是 contexts[0]。"""
    monkeypatch.setenv("CHIRON_BROWSER_VIEW_URL", "about:blank#chiron-browser-view")
    manager = browser.BrowserManager()
    manager._cdp_attached = True
    main_ctx = _FakeContext()
    main_ctx.pages = [_FakePage("http://localhost:5173/")]
    view_ctx = _FakeContext()
    view = _FakePage("about:blank#chiron-browser-view")
    view_ctx.pages = [view]
    fake_browser = _FakeBrowser()
    fake_browser.contexts = [main_ctx, view_ctx]
    manager._browser = fake_browser

    tabs = await manager._tabs_for("local")

    assert manager._contexts["local"] is view_ctx
    assert len(tabs) == 1
    assert tabs[0].page is view


@pytest.mark.asyncio
async def test_launched_browser_isolates_context_per_owner():
    """自己 launch 的浏览器按 owner 隔离 context，第二个 owner 不能复用第一个。"""
    manager = browser.BrowserManager()

    class _Launched:
        def __init__(self) -> None:
            self.contexts: list[_FakeContext] = []
            self.created = 0

        async def new_context(self):
            self.created += 1
            ctx = _FakeContext()
            self.contexts.append(ctx)
            return ctx

    fake_browser = _Launched()
    manager._browser = fake_browser
    manager._cdp_attached = False

    first = await manager._context("tenant-a:user-1")
    second = await manager._context("tenant-a:user-2")

    assert first is not second
    assert fake_browser.created == 2


@pytest.mark.asyncio
async def test_cdp_adopts_view_page_after_user_navigation(monkeypatch):
    """用户导航后初始 URL 已消失，仍要能靠页面里的标记认领。"""
    monkeypatch.setenv("CHIRON_BROWSER_VIEW_URL", "about:blank#chiron-browser-view")
    manager = browser.BrowserManager()
    main_page = _FakePage("http://localhost:5173/")
    view = _FakePage("https://example.com/", marker=True)
    ctx = _FakeContext()
    ctx.pages = [main_page, view]
    fake_browser = _FakeBrowser()
    fake_browser.contexts = [ctx]
    manager._browser = fake_browser
    manager._cdp_attached = True

    tabs = await manager._tabs_for("local")

    assert len(tabs) == 1
    assert tabs[0].page is view


@pytest.mark.asyncio
async def test_without_view_marker_keeps_new_page_fallback(monkeypatch):
    """没有桌面视图（团队模式/headless）时行为不变：照常新建页面。"""
    monkeypatch.delenv("CHIRON_BROWSER_VIEW_URL", raising=False)
    manager = browser.BrowserManager()
    ctx = _NewPageContext()
    fake_browser = _FakeBrowser()
    fake_browser.contexts = [ctx]
    manager._browser = fake_browser
    manager._cdp_attached = True

    tab = await manager._current("local")

    assert tab.page is ctx.pages[-1], "没有标记时不应吞掉原有新建路径"


@pytest.mark.asyncio
async def test_launch_path_creates_context_when_none_exists():
    """自己 launch 的浏览器没有现成 context，必须新建，否则拿不到隔离。"""
    manager = browser.BrowserManager()
    created = _FakeContext()

    class _Bare:
        contexts: list = []

        async def new_context(self):
            return created

    ctx = await manager._adopt_or_create_context(_Bare())

    assert ctx is created


@pytest.mark.asyncio
async def test_close_detaches_from_cdp_without_closing_browser():
    """CDP 模式 close 只断开，绝不能 close() —— 那会关掉用户的窗口。"""
    manager = browser.BrowserManager()
    fake_browser = _FakeBrowser()
    manager._browser = fake_browser
    manager._cdp_attached = True
    manager._contexts["local"] = _FakeContext()

    await manager.close()

    assert fake_browser.closed is False, "CDP 连上来的浏览器不能被关掉"
    assert manager._browser is None
    assert manager._contexts == {}, "清理后不该残留 context 引用"
    assert manager._cdp_attached is False


@pytest.mark.asyncio
async def test_close_really_closes_self_launched_browser():
    """自己 launch 的浏览器必须真的关，否则进程留在后台。"""
    manager = browser.BrowserManager()
    fake_browser = _FakeBrowser()
    manager._browser = fake_browser
    manager._cdp_attached = False

    await manager.close()

    assert fake_browser.closed is True


@pytest.mark.asyncio
async def test_cdp_failure_falls_back_to_headless_launch(monkeypatch):
    """CDP 连不上时降级 launch，而不是让浏览器工具整块不可用。"""
    manager = browser.BrowserManager()
    launched: list[dict] = []
    stopped: list[bool] = []

    class _PW:
        class chromium:  # noqa: N801 — Playwright 的实例属性名就是 chromium，改成大写写就不是同一个入口了
            @staticmethod
            async def connect_over_cdp(url):
                raise RuntimeError("connection refused")

            @staticmethod
            async def launch(**kwargs):
                launched.append(kwargs)
                return _FakeBrowser()

        async def stop(self):
            stopped.append(True)

    async def _fake_start():
        return _PW()

    monkeypatch.setattr(
        "playwright.async_api.async_playwright",
        lambda: type("X", (), {"start": staticmethod(_fake_start)})(),
    )
    # 清掉可能存在的 CDP / executable，确保走降级分支
    monkeypatch.setenv("CHIRON_BROWSER_CDP_URL", "http://127.0.0.1:1")
    monkeypatch.delenv("CHIRON_BROWSER_EXECUTABLE", raising=False)

    got = await manager._ensure_browser()

    assert launched, "CDP 失败后应回落到 launch"
    assert isinstance(got, _FakeBrowser)
    assert manager._cdp_attached is False, "降级后不能标记为 CDP"


# ── 不提供外部浏览器后端 ──────────────────────────────────────
#
# 外部浏览器（系统 Chrome/Edge、用户自己的 Chrome）跑在本进程之外：隔离分区、
# 离线 webRequest 拦截、每步高亮注入在它身上**全部**失效。放行它等于让"禁网"和
# "隔离"变成空话，而用户以为策略仍在生效。所以以下三条必须恒成立。


def test_runtime_status_never_reports_system_browser(monkeypatch):
    """状态接口不该再把系统浏览器列为候选：它已不是可用后端。"""
    monkeypatch.delenv("CHIRON_BROWSER_CDP_URL", raising=False)
    monkeypatch.delenv("CHIRON_BROWSER_EXECUTABLE", raising=False)
    monkeypatch.delenv("PLAYWRIGHT_BROWSERS_PATH", raising=False)

    status = browser.browser_runtime_status()

    assert status["system_browser"] == ""
    assert status["source"] in ("bundled", "cdp", "unavailable")
    # 不可用时的提示不能再引导用户去装系统 Chrome/Edge
    hint = str(status["hint"])
    assert "系统 Chrome" not in hint or "不支持" in hint


def test_runtime_status_explains_rejected_external_executable(monkeypatch):
    """配了 CHIRON_BROWSER_EXECUTABLE 时要说明"不支持"，而不是含糊报不可用。"""
    monkeypatch.setenv("CHIRON_BROWSER_EXECUTABLE", r"C:\Program Files\Google\Chrome\chrome.exe")
    monkeypatch.delenv("CHIRON_BROWSER_CDP_URL", raising=False)
    monkeypatch.delenv("PLAYWRIGHT_BROWSERS_PATH", raising=False)

    status = browser.browser_runtime_status()
    assert status["explicit_executable"].endswith("chrome.exe")
    assert status["source"] in ("bundled", "unavailable")
    assert "不支持外部浏览器" in str(status["hint"])


@pytest.mark.asyncio
async def test_external_executable_is_refused_not_silently_used(monkeypatch):
    """显式指定外部浏览器时**直接报错**，绝不静默拿它用。

    静默放行的后果不是"少一个功能"，而是"策略看起来在保护用户、实际没有"。
    """
    manager = browser.BrowserManager()
    stopped: list[bool] = []
    launched: list[dict] = []

    class _PW:
        class chromium:  # noqa: N801 — Playwright 的实例属性名就是 chromium，改成大写写就不是同一个入口了
            @staticmethod
            async def connect_over_cdp(url):  # pragma: no cover - 不该走到
                raise AssertionError("不应尝试连接")

            @staticmethod
            async def launch(**kwargs):  # pragma: no cover - 不该走到
                launched.append(kwargs)
                return object()

        async def stop(self):
            stopped.append(True)

    async def _fake_start():
        return _PW()

    monkeypatch.setattr(
        "playwright.async_api.async_playwright",
        lambda: type("X", (), {"start": staticmethod(_fake_start)})(),
    )
    monkeypatch.setenv("CHIRON_BROWSER_EXECUTABLE", r"C:\Program Files\Google\Chrome\chrome.exe")
    monkeypatch.delenv("CHIRON_BROWSER_CDP_URL", raising=False)

    with pytest.raises(browser.BrowserUnavailableError, match="external browsers are not supported"):
        await manager._ensure_browser()

    assert launched == [], "不得启动任何浏览器"
    assert stopped, "Powerwright 必须被停掉，不能留下驱动进程"


@pytest.mark.asyncio
async def test_launch_has_no_system_browser_fallback(monkeypatch):
    """内置 Chromium 启动失败时**不许**回退系统浏览器。

    旧实现会在这里探测系统 Chrome/Edge 并重试，那正是"策略无法生效"的入口。
    """
    manager = browser.BrowserManager()
    launched: list[dict] = []

    class _PW:
        class chromium:  # noqa: N801 — Playwright 的实例属性名就是 chromium，改成大写写就不是同一个入口了
            @staticmethod
            async def launch(**kwargs):
                launched.append(kwargs)
                raise RuntimeError("bundled chromium missing")

        async def stop(self):
            pass

    async def _fake_start():
        return _PW()

    monkeypatch.setattr(
        "playwright.async_api.async_playwright",
        lambda: type("X", (), {"start": staticmethod(_fake_start)})(),
    )
    monkeypatch.delenv("CHIRON_BROWSER_CDP_URL", raising=False)
    monkeypatch.delenv("CHIRON_BROWSER_EXECUTABLE", raising=False)

    with pytest.raises(browser.BrowserUnavailableError, match="bundled Chromium is missing"):
        await manager._ensure_browser()

    # 只尝试过一次 launch，且从未带 executable_path
    assert len(launched) == 1, "不应有第二次（系统浏览器）尝试"
    assert "executable_path" not in launched[0]


def test_detect_system_browser_is_gone():
    """兜底函数必须被删除：留着它早晚会被再次接回去。"""
    assert not hasattr(browser, "_detect_system_browser")


# ── 浏览器后端路由（S3） ─────────────────────────────────────
#
# 目标很具体：**桌面客户端的项目不在服务端起 Chromium**。这条错了不会有报错，
# 只会让内存悄悄涨回去 —— 所以必须显式钉住两个方向。


def test_plain_session_uses_local_playwright_backend(monkeypatch):
    """本机桌面模式下没有项目归属（纯聊天 / 团队 Web）才走本地实现。"""
    monkeypatch.setenv("CHIRON_DESKTOP_LOCAL", "1")
    monkeypatch.setattr(browser, "_manager", None)
    browser.set_device_project("")
    try:
        assert isinstance(browser._mgr(), browser.BrowserManager)
    finally:
        browser.set_device_project("")


def test_plain_session_without_local_desktop_mode_fails_closed(monkeypatch):
    """远程/服务端引擎里没有 client 项目必须拒绝，不能起服务端无头浏览器。"""
    monkeypatch.delenv("CHIRON_DESKTOP_LOCAL", raising=False)
    monkeypatch.setattr(browser, "_manager", None)
    browser.set_device_project("")
    try:
        with pytest.raises(browser.BrowserUnavailableError, match="CHIRON_DESKTOP_LOCAL"):
            browser._mgr()
        assert browser._manager is None, "拒绝时不能实例化 BrowserManager"
    finally:
        browser.set_device_project("")


@pytest.mark.asyncio
async def test_browser_tool_refuses_without_local_desktop_mode(monkeypatch):
    """工具入口同样 fail-closed：不触碰本地 Playwright，不返回假成功。"""
    monkeypatch.delenv("CHIRON_DESKTOP_LOCAL", raising=False)
    monkeypatch.setattr(browser, "_manager", None)
    monkeypatch.setattr(browser, "_url_denial", lambda *a, **k: None)
    browser.set_device_project("")
    try:
        with pytest.raises(browser.BrowserUnavailableError, match="CHIRON_DESKTOP_LOCAL"):
            await browser.browser_navigate("https://example.com")
        assert browser._manager is None
    finally:
        browser.set_device_project("")


def test_client_project_routes_to_device_backend(monkeypatch):
    """有项目归属时走设备后端，**不**实例化 BrowserManager。

    这是省内存的核心：一旦落到 BrowserManager，一个 Chromium 就起来了。
    """
    from app.config import settings

    monkeypatch.setattr(settings, "gateway_internal_url", "http://127.0.0.1:8080", raising=False)
    monkeypatch.setattr(settings, "internal_token", "test-token", raising=False)
    browser.set_device_project("proj-1")
    try:
        mgr = browser._mgr()
        from app.tools.browser_device import DeviceBrowserBackend

        assert isinstance(mgr, DeviceBrowserBackend)
        assert not isinstance(mgr, browser.BrowserManager)
    finally:
        browser.set_device_project("")


def test_server_project_does_not_route_to_device_backend(monkeypatch):
    """provider=server 的项目即使带 project id 也不能走设备通道。

    网关 /v1/device-browser/ 只认 provider=client 的项目；本机桌面模式下
    服务端项目走本地实现，不会把服务端项目 id 传给设备桥。
    """
    from app.config import settings

    monkeypatch.setenv("CHIRON_DESKTOP_LOCAL", "1")
    monkeypatch.setattr(settings, "gateway_internal_url", "http://127.0.0.1:8080", raising=False)
    monkeypatch.setattr(settings, "internal_token", "test-token", raising=False)
    monkeypatch.setattr(browser, "_manager", None)
    browser.set_device_project("proj-server-1", "server")
    try:
        assert isinstance(browser._mgr(), browser.BrowserManager)
    finally:
        browser.set_device_project("")


def test_server_project_without_local_desktop_mode_fails_closed(monkeypatch):
    """远程/服务端引擎里的 server 项目同样不能回落到服务端 Playwright。"""
    from app.config import settings
    from app.tools.context import set_tool_context

    monkeypatch.delenv("CHIRON_DESKTOP_LOCAL", raising=False)
    monkeypatch.setattr(settings, "gateway_internal_url", "http://127.0.0.1:8080", raising=False)
    monkeypatch.setattr(settings, "internal_token", "test-token", raising=False)
    monkeypatch.setattr(browser, "_manager", None)
    browser.set_device_project("proj-server-1", "server")
    set_tool_context(project_locator={"id": "proj-server-1", "provider": "server"})
    try:
        with pytest.raises(browser.BrowserUnavailableError, match="CHIRON_DESKTOP_LOCAL"):
            browser._mgr()
        assert browser._manager is None
    finally:
        browser.set_device_project("")
        set_tool_context(project_locator={})


def test_client_provider_routes_to_device_backend(monkeypatch):
    """provider=client 时显式传给 set_device_project 也路由到设备后端。"""
    from app.config import settings

    monkeypatch.setattr(settings, "gateway_internal_url", "http://127.0.0.1:8080", raising=False)
    monkeypatch.setattr(settings, "internal_token", "test-token", raising=False)
    browser.set_device_project("proj-client-1", "client")
    try:
        from app.tools.browser_device import DeviceBrowserBackend

        assert isinstance(browser._mgr(), DeviceBrowserBackend)
    finally:
        browser.set_device_project("")


def test_client_project_without_config_fails_loud(monkeypatch):
    """配置缺失时必须报错，不能静默降级到本地 —— 那会让"已下放"变成假象。"""
    from app.config import settings

    monkeypatch.setattr(settings, "gateway_internal_url", "", raising=False)
    monkeypatch.setattr(settings, "internal_token", "", raising=False)
    browser.set_device_project("proj-2")
    try:
        with pytest.raises(browser.BrowserUnavailableError, match="device browser backend is not configured"):
            browser._mgr()
    finally:
        browser.set_device_project("")


def test_tool_context_locator_overrides_process_binding(monkeypatch):
    """工具上下文里的 project_locator 是归属权威：并发会话不会互相覆盖。

    统一链路 / 子代理会带着 project_locator 进入工具调用；一个 server 会话
    不能把另一个 client 会话的 browser_* 挤到服务端 Playwright 上。
    """
    from app.config import settings
    from app.tools.context import set_tool_context

    monkeypatch.setenv("CHIRON_DESKTOP_LOCAL", "1")
    monkeypatch.setattr(settings, "gateway_internal_url", "http://127.0.0.1:8080", raising=False)
    monkeypatch.setattr(settings, "internal_token", "test-token", raising=False)
    monkeypatch.setattr(browser, "_manager", None)
    browser.set_device_project("")
    set_tool_context(project_locator={"id": "proj-ctx", "provider": "client"})
    try:
        from app.tools.browser_device import DeviceBrowserBackend

        mgr = browser._mgr()
        assert isinstance(mgr, DeviceBrowserBackend)
        assert mgr._project == "proj-ctx"

        # 即使任务绑定还是 client，server 项目的 locator 也必须走本地实现
        browser.set_device_project("proj-stale", "client")
        set_tool_context(project_locator={"id": "proj-srv", "provider": "server"})
        assert isinstance(browser._mgr(), browser.BrowserManager)
    finally:
        browser.set_device_project("")
        set_tool_context(project_locator={})


def test_set_device_project_is_task_scoped():
    """set_device_project 不能是进程级全局：并发 run 的归属互相隔离。"""
    import asyncio
    import contextvars

    results: dict[str, bool] = {}

    async def run_client():
        browser.set_device_project("proj-a", "client")
        await asyncio.sleep(0)
        results["a"] = browser._current_device_project() == "proj-a"

    async def run_server():
        browser.set_device_project("proj-b", "server")
        await asyncio.sleep(0)
        results["b"] = browser._current_device_project() == ""

    async def main():
        # 每个任务拿到独立的 context 副本（模拟真实 asyncio 任务 / 子代理）
        await asyncio.gather(
            asyncio.create_task(run_client(), context=contextvars.copy_context()),
            asyncio.create_task(run_server(), context=contextvars.copy_context()),
        )

    asyncio.run(main())
    assert results == {"a": True, "b": True}
    # 主上下文未被污染
    assert browser._current_device_project() == ""


@pytest.mark.asyncio
async def test_device_backend_unavailable_is_not_silently_swallowed(monkeypatch):
    """客户端离线时要抛可识别错误，而不是返回一个伪造的成功结果。"""
    from app.tools.browser_device import DeviceBrowserBackend, DeviceBrowserUnavailableError

    backend = DeviceBrowserBackend("http://127.0.0.1:1", "tok", "proj-3")

    async def _boom(*a, **k):
        raise DeviceBrowserUnavailableError("browser_device_unavailable: no client")

    monkeypatch.setattr(backend, "_call", _boom)
    with pytest.raises(DeviceBrowserUnavailableError, match="no client"):
        await backend.navigate("owner", "https://example.com/")


@pytest.mark.asyncio
async def test_device_backend_sends_internal_token_header(monkeypatch):
    """网关 /v1/device-browser/ 只认 X-Internal-Token；发 Bearer 会被 401。"""
    import httpx

    from app.tools.browser_device import DeviceBrowserBackend

    captured: dict = {}

    class FakeResponse:
        status_code = 200

        def json(self):
            return {"data": {"result": {"tabs": [], "op": "tab_list"}}}

    class FakeClient:
        def __init__(self, *args, **kwargs):
            pass

        async def __aenter__(self):
            return self

        async def __aexit__(self, *args):
            return None

        async def post(self, url, json=None, headers=None):
            captured.update(url=url, json=json, headers=headers)
            return FakeResponse()

    monkeypatch.setattr(httpx, "AsyncClient", FakeClient)
    backend = DeviceBrowserBackend("http://127.0.0.1:33389", "internal-token-1", "proj-9")
    result = await backend.tab_list("owner-1")

    assert result == {"tabs": [], "op": "tab_list"}
    assert captured["url"] == "http://127.0.0.1:33389/v1/device-browser/proj-9"
    assert captured["headers"]["X-Internal-Token"] == "internal-token-1"
    assert "authorization" not in {k.lower() for k in captured["headers"]}


class RedirectManager(FakeManager):
    """操作后把标签"带到"某个地址的替身，用于验证跳转复查。"""

    def __init__(self) -> None:
        super().__init__()
        self.landing = ""

    async def _record(self, method: str, owner: str, **kwargs) -> dict:
        result = await super()._record(method, owner, **kwargs)
        if self.landing:
            result["url"] = self.landing
        return result


@pytest.fixture
def redirect_manager(monkeypatch):
    manager = RedirectManager()
    # 本地 Playwright 后端只在“本机桌面模式”下允许；工具单测显式打开该开关。
    monkeypatch.setenv("CHIRON_DESKTOP_LOCAL", "1")
    monkeypatch.setattr(browser, "_manager", manager)
    return manager


@pytest.fixture
def offline_policy():
    """把本回合策略设为禁网，结束即还原。"""
    from app.isolation_policy import set_policy_context

    set_policy_context({"network": "offline", "credentials": "standard"})
    yield
    set_policy_context(None)


async def test_click_landing_on_external_page_is_denied(redirect_manager, offline_policy):
    """点一个外链后页面到了外网 —— 必须在返回前拦，而不是"点成功了"照实回报。"""
    redirect_manager.landing = "http://93.184.216.34/loot"
    result = await browser.browser_click("#outbound-link")
    assert result["error_code"] == "isolation_network_denied"
    assert "ok" not in result
    assert result["navigated"] is True


async def test_read_after_navigation_returns_no_content(redirect_manager, offline_policy):
    """数据出口：页面已在外网时，正文一个字都不能回给模型。"""
    redirect_manager.landing = "http://93.184.216.34/loot"
    result = await browser.browser_read("body")
    assert result["error_code"] == "isolation_network_denied"
    assert "text" not in result
    assert "html" not in result


async def test_type_submit_landing_on_external_page_is_denied(
    redirect_manager, offline_policy
):
    """回车提交表单同样会导航，不能只守 click。"""
    redirect_manager.landing = "https://93.184.216.34/result"
    result = await browser.browser_type("#q", "secret")
    assert result["error_code"] == "isolation_network_denied"


async def test_internal_landing_passes_through(redirect_manager, offline_policy):
    """内网跳转不受影响：闸门只挡外网，不是把浏览器整个禁掉。"""
    redirect_manager.landing = "http://10.1.2.3/wiki"
    result = await browser.browser_click("#link")
    assert result["ok"] is True
    assert result["url"] == "http://10.1.2.3/wiki"


async def test_local_scheme_landing_is_not_mistaken_for_network(
    redirect_manager, offline_policy
):
    """about:blank / data: 不产生网络出口，不该被 URL 闸门误伤。"""
    for landing in ("about:blank", "data:text/html,<p>hi</p>"):
        redirect_manager.landing = landing
        result = await browser.browser_click("#link")
        assert result["ok"] is True, landing


async def test_external_landing_allowed_when_policy_is_online(redirect_manager):
    """默认策略下不复查跳转（闸门只在 offline 生效），避免误伤正常浏览。"""
    redirect_manager.landing = "http://93.184.216.34/"
    result = await browser.browser_click("#link")
    assert result["ok"] is True
