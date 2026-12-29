"""Browser tools backed by Playwright.

旧的 RPA Hub（Chrome 扩展 / `/ws/rpa`）已退役：工具名与参数保持不变，执行后端换成
Playwright。这样浏览器能力不依赖网关的 RPA 桥，桌面端和团队模式走同一套实现。

隔离边界：
- 每个 `tenant:user` 一个独立的 BrowserContext，cookie / storage 不串；
- 默认 headless；
- `CHIRON_BROWSER_CDP_URL` 连接桌面端**内嵌视图**的 CDP 端点；
- `CHIRON_BROWSER_HEADLESS=0` 可让本机调试时显示窗口。

**不提供外部浏览器后端**（系统 Chrome/Edge、用户自己的 Chrome）。它们跑在本进程
之外，隔离分区、离线 webRequest 拦截、每步高亮注入都无处落脚 —— 用上去等于让
"禁网"和"隔离"变成一句空话，而用户以为策略仍在生效。允许的只有两种：Playwright
自带 Chromium（我们启动的进程）、或指向本应用内嵌视图的 CDP。显式设置
`CHIRON_BROWSER_EXECUTABLE` 会直接报错而不是静默降级。

失败语义：Playwright 未安装、浏览器二进制缺失、CDP 连接失败都抛
``BrowserUnavailableError``；工具层不返回“假成功”。
"""

from __future__ import annotations

import asyncio
import base64
import contextvars
import json
import logging
import os
from dataclasses import dataclass
from pathlib import Path
from typing import Any, Protocol

from app.isolation_policy import (
    browser_url_denial,
    fail_closed_browser_url_denial,
    policy_from_context,
    request_url_denial,
)
from app.tools.context import get_project_locator, get_tenant_id_int, get_user_id
from app.tools.device_context import desktop_local_allowed
from app.tools.registry import registry

logger = logging.getLogger(__name__)

_MAX_TEXT = 8000
_MAX_HTML = 20000


def _read_element_js(selector: str) -> str:
    """在页面主世界定位元素并读取 text/html；不依赖 Playwright locator 的等待语义。

    读操作不该走 Playwright 的 actionability 等待：在 Electron CDP 视图上 locator 对
    普通 CSS（h1/p/div）会等到 15s 超时，而页面实际有元素。另外 ``*`` 必须读整个
    body —— ``document.querySelector('*')`` 命中 html，head 很大时会把 body 截掉。
    """
    sel = json.dumps(str(selector or ""), ensure_ascii=False)
    return f"""(() => {{
  const raw = {sel};
  const s = String(raw || '').trim();
  const find = () => {{
    if (!s) return null;
    if (s === '*' || s === 'body' || s === 'html') return document.body || document.documentElement;
    if (s.startsWith('text=')) {{
      const needle = s.slice(5).replace(/^["']|["']$/g, '');
      const all = Array.from(document.querySelectorAll('*'));
      return all.find((el) => ((el.innerText || el.textContent || '').trim().includes(needle))) || null;
    }}
    if (s.startsWith('role=')) {{
      const rest = s.slice(5);
      const i = rest.indexOf('[');
      const role = (i < 0 ? rest : rest.slice(0, i)).trim();
      const label = i < 0 ? '' : rest.slice(i + 1).replace(/\\]$/, '').replace(/^name=["']?|["']?$/g, '');
      const roleOf = (el) => {{
        const explicit = el.getAttribute && el.getAttribute('role');
        if (explicit) return explicit;
        if (el.matches && el.matches('button,input[type=button],input[type=submit]')) return 'button';
        if (el.matches && el.matches('a[href]')) return 'link';
        if (el.matches && el.matches('input,textarea')) return 'textbox';
        return '';
      }};
      const all = Array.from(document.querySelectorAll('*'));
      return all.find((el) => {{
        if (roleOf(el) !== role) return false;
        if (!label) return true;
        const name = (el.innerText || (el.getAttribute && el.getAttribute('aria-label')) || el.value || '').trim();
        return name.includes(label);
      }}) || null;
    }}
    try {{ return document.querySelector(s); }} catch (e) {{ return null; }}
  }};
  const el = find();
  if (!el) return {{ found: false }};
  return {{
    found: true,
    tag: String(el.tagName || ''),
    text: String(el.innerText || el.textContent || ''),
    html: String(el.innerHTML || ''),
  }};
}})()"""


class BrowserUnavailableError(RuntimeError):
    """浏览器后端不可用（未安装 / 无浏览器二进制 / CDP 连不上）。"""


def _refuse_external_executable(requested: str) -> BrowserUnavailableError:
    """拒绝任何"外部浏览器"作为执行后端。

    这条限制不是保守，是**能力事实**：外部浏览器（系统 Chrome/Edge、用户自己的
    Chrome）不受本进程控制。一旦把 agent 指过去，下面这些保证会**同时**失效：

    - 独立 partition / cookie 隔离：它用用户自己的 profile，带着全部登录态；
    - 离线策略的 webRequest 拦截：那是我们视图上的钩子，外部进程根本没有；
    - 每步高亮的注入：注入点在主进程的 `WebContentsView` 上；
    - 生命周期与安全基线：退出、销毁、`will-navigate` 白名单都管不到它。

    换句话说，"禁网"与"隔离"在外部浏览器上是一句空话。所以宁可报不可用，也不
    提供一条看起来能用、实际把策略绕过去的路径。

    允许的只有两种：Playwright 自带 Chromium（我们启动、参数可控），或
    `CHIRON_BROWSER_CDP_URL` 指向**本应用内嵌视图**的端点。
    """
    return BrowserUnavailableError(
        "browser backend rejected: external browsers are not supported "
        f"(requested executable: {requested}). External Chrome/Edge runs outside this "
        "process, so partition isolation, the offline webRequest gate and action "
        "highlighting cannot be enforced on it. Use the bundled Playwright Chromium "
        "(`python -m playwright install chromium`), or set CHIRON_BROWSER_CDP_URL to "
        "this app's embedded view endpoint."
    )


def browser_runtime_status() -> dict[str, object]:
    """浏览器运行时的可观测状态（不启动浏览器，只做能力探测）。

    安装包内置 Chromium 后，用户仍可能因为 PATH/权限/系统策略落到系统浏览器或
    直接不可用。状态接口把“当前会用哪一层、缺什么”说清楚，避免只报一句
    `browser launch failed`。
    """
    try:
        import playwright  # noqa: F401

        playwright_installed = True
    except ImportError:
        playwright_installed = False
    bundled = (os.getenv("PLAYWRIGHT_BROWSERS_PATH") or "").strip()
    bundled_ok = False
    if bundled:
        root = Path(bundled)
        bundled_ok = root.is_dir() and any(root.glob("chromium-*"))
    # 只认两种后端：内嵌视图的 CDP，或我们自己的 Chromium。
    # 外部浏览器（系统 Chrome/Edge）**不列为候选**：它不受本进程控制，
    # 隔离分区、离线拦截、高亮注入在它身上全都不成立（见 _refuse_external_executable）。
    cdp = (os.getenv("CHIRON_BROWSER_CDP_URL") or "").strip()
    rejected = (os.getenv("CHIRON_BROWSER_EXECUTABLE") or "").strip()
    if cdp:
        source = "cdp"
    elif bundled_ok:
        source = "bundled"
    else:
        source = "unavailable"
    available = playwright_installed and source != "unavailable"
    if available:
        hint = ""
    elif rejected:
        # 用户显式配了外部可执行文件：说清为什么不用它，而不是含糊地说"不可用"。
        hint = (
            "不支持外部浏览器（不受本进程控制，隔离与禁网都无法生效）："
            "请清除 CHIRON_BROWSER_EXECUTABLE，并重装安装包（内置 Chromium）"
        )
    else:
        hint = (
            "Playwright 未安装或内置 Chromium 缺失：请重装安装包，"
            "或执行 `python -m playwright install chromium`"
        )
    return {
        "playwright_installed": playwright_installed,
        "source": source,
        "bundled_path": bundled,
        "bundled_available": bundled_ok,
        "system_browser": "",
        "explicit_executable": rejected,
        "cdp_url": cdp,
        "available": available,
        "hint": hint,
    }


def _page_url(page: Any) -> str:
    """读取 Playwright 页面 URL；页面正在关闭时返回空串，不把旁路信息变成异常。"""
    getter = getattr(page, "url", None)
    try:
        return str(getter() or "") if callable(getter) else str(getter or "")
    except Exception:  # noqa: BLE001 — 页面销毁竞态
        return ""


def _is_view_page(page: Any, marker: str) -> bool:
    url = _page_url(page)
    return bool(url) and (url == marker or url.startswith(marker))


@dataclass
class _Tab:
    id: int
    page: Any


class BrowserManager:
    """进程内 Playwright 浏览器 + 按用户隔离的 context。"""

    def __init__(self) -> None:
        self._pw: Any = None
        self._browser: Any = None
        self._contexts: dict[str, Any] = {}
        self._tabs: dict[str, list[_Tab]] = {}
        self._active: dict[str, int] = {}
        self._next_tab = 1
        self._lock = asyncio.Lock()
        #: 当前浏览器是否为 CDP 连上来的**别人的**浏览器。决定 close 的语义：
        #: 连上来的不能 close()，那会把用户桌面端的视图一起关掉。
        self._cdp_attached = False
        #: 当前回合是否离线。**默认 True（fail-closed）**：拦截器在页面创建时就
        #: 挂上，而第一轮同步发生在 `_current()` 里；若默认放行，从建页到首次同步
        #: 之间会有一个"策略还没读到"的窗口，而页面加载恰好就发生在这个窗口里。
        self._offline = True
        #: 已挂过请求拦截的 context id。CDP 模式所有 owner 复用同一个 context，
        #: 重复 `route()` 会让拦截器叠加执行。
        self._routed: set[int] = set()

    async def _ensure_browser(self) -> Any:
        if self._browser is not None:
            return self._browser
        try:
            from playwright.async_api import async_playwright
        except ImportError as exc:  # pragma: no cover - 环境缺失
            raise BrowserUnavailableError(
                "playwright is not installed; install the browser component "
                "(pip install playwright && python -m playwright install chromium)"
            ) from exc

        self._pw = await async_playwright().start()
        cdp = os.getenv("CHIRON_BROWSER_CDP_URL", "").strip()
        headless = os.getenv("CHIRON_BROWSER_HEADLESS", "1").strip().lower() not in {
            "0",
            "false",
            "no",
        }
        # 显式要求外部浏览器时直接拒绝：放行它等于让隔离与禁网静默失效。
        # 必须在这里就失败（而不是"用了但没生效"），否则用户以为策略在保护他。
        requested = os.getenv("CHIRON_BROWSER_EXECUTABLE", "").strip()
        if requested:
            await self._pw.stop()
            self._pw = None
            raise _refuse_external_executable(requested)

        try:
            if cdp:
                # CDP 是**优先路径但不是唯一路径**：桌面端会给出内嵌视图的端点，团队
                # 模式 / 视图还没起来时端点不存在。退回自己 launch 在功能上完全等价，
                # 只是用户看不见画面。
                try:
                    self._browser = await self._pw.chromium.connect_over_cdp(cdp)
                    self._cdp_attached = True
                except Exception as cdp_exc:  # noqa: BLE001 — 降级而非失败
                    logger.warning(
                        "browser: CDP %s 连接失败，回退到内置 Chromium：%s", cdp, cdp_exc
                    )
                    cdp = ""
                    self._browser = None
            if not cdp:
                # 只用 Playwright 自带 Chromium：它是**我们启动**的进程，参数、profile、
                # 生命周期全在手里，隔离分区与 webRequest 拦截才有落脚点。
                # 刻意**不再**回落系统 Chrome/Edge —— 那是一条无法执行策略的路径。
                self._browser = await self._pw.chromium.launch(headless=headless)
        except BrowserUnavailableError:
            await self._pw.stop()
            self._pw = None
            raise
        except Exception as exc:  # noqa: BLE001 — 统一翻译成可操作错误
            await self._pw.stop()
            self._pw = None
            raise BrowserUnavailableError(
                "browser launch failed: "
                f"{exc}. The bundled Chromium is missing; run "
                "`python -m playwright install chromium`, or set "
                "CHIRON_BROWSER_CDP_URL to this app's embedded view endpoint. "
                "External Chrome/Edge is deliberately not used: policy gates cannot "
                "be enforced on a browser this process does not control."
            ) from exc
        return self._browser

    def _sync_policy(self) -> None:
        """把当前回合的 network 策略同步到实例字段。

        为什么不在拦截器里直接读 contextvar：Playwright 的 ``route`` 回调跑在它自己的
        内部任务上，**不继承**工具调用时的 contextvar —— 在那里
        ``policy_from_context()`` 会拿到默认策略（online），拦截器就永远形同虚设。
        所以在每个进入浏览器的公开方法里先把策略"抄"到实例上，回调只读实例字段。

        读取失败按离线处理：策略层故障不等于用户允许联网。
        """
        try:
            self._offline = policy_from_context().offline
        except Exception:  # noqa: BLE001 — 判定期异常按最严口径兜底
            logger.error("browser policy sync failed; assuming offline", exc_info=True)
            self._offline = True

    async def _install_request_guard(self, ctx: Any) -> None:
        """给这个 context 挂上请求级闸门（幂等）。

        工具层的入口闸门只判断 ``navigate`` 的目标 URL，管不到页面加载后自己发出的
        请求：``fetch`` / ``<img>`` / ``<script>`` / ``<iframe>`` / WebSocket 全都
        绕过 ``browser_navigate``，直接把内网数据送出去。这是 offline 模式下真正
        的数据外泄通道，必须在浏览器进程里拦。

        CDP 模式下所有 owner 复用同一个 context，重复 ``route()`` 会让拦截器叠加
        执行，因此用 ``id(ctx)`` 记账。
        """
        key = id(ctx)
        if key in self._routed:
            return
        route = getattr(ctx, "route", None)
        if route is None:
            return
        self._routed.add(key)

        async def _on_route(route_ctx: Any) -> None:
            request = getattr(route_ctx, "request", None)
            url = str(getattr(request, "url", "") or "")
            denial: str | None = None
            if self._offline:
                try:
                    denial = request_url_denial(url)
                except Exception:  # noqa: BLE001 — 判定期异常按最严口径兜底
                    logger.error("browser request gate crashed: %s", url[:200], exc_info=True)
                    denial = "isolation_network_denied: request gate failed (fails closed)"
            if denial:
                # 静默取消，不弹窗打断：被取消的请求在页面里表现为网络错误，
                # 这正是"离线"应有的样子。日志留一条便于排查"为什么这张图不显示"。
                logger.warning("offline policy blocked browser sub-request: %s", url[:200])
                await route_ctx.abort()
                return
            await route_ctx.continue_()

        try:
            await route("**/*", _on_route)
        except Exception:  # noqa: BLE001 — 老版本/特殊后端可能不支持
            logger.error("browser request guard could not be installed", exc_info=True)

        # WebSocket 是独立的出网通道，不经过 route("**/*")（Playwright 1.48+）。
        ws_route = getattr(ctx, "route_web_socket", None)
        if ws_route is not None:

            async def _on_ws(ws: Any) -> None:
                url = str(getattr(ws, "url", "") or "")
                if self._offline:
                    denial: str | None
                    try:
                        denial = request_url_denial(url)
                    except Exception:  # noqa: BLE001
                        denial = "isolation_network_denied: ws gate failed (fails closed)"
                        logger.error("browser ws gate crashed: %s", url[:200], exc_info=True)
                    if denial:
                        logger.warning("offline policy blocked browser websocket: %s", url[:200])
                        await ws.close()
                        return
                await ws.connect_to_server()

            try:
                await ws_route("**/*", _on_ws)
            except Exception:  # noqa: BLE001 — 版本差异
                logger.debug("route_web_socket unavailable", exc_info=True)

    async def _context(self, owner: str) -> Any:
        async with self._lock:
            self._sync_policy()
            browser = await self._ensure_browser()
            ctx = self._contexts.get(owner)
            if ctx is None:
                ctx = await self._adopt_or_create_context(browser)
                self._contexts[owner] = ctx
                self._tabs[owner] = []
            await self._install_request_guard(ctx)
            return ctx

    async def _adopt_or_create_context(self, browser: Any) -> Any:
        """取一个能用的 BrowserContext。

        CDP 连接（桌面端内嵌视图）时**复用**已有 context：页面已经挂在视图所在
        的分区里，新建 context 会得到一批用户看不见的隐藏页面 —— 工具照样
        "成功"，屏幕上却什么都没发生。若环境给了视图地址标记，还要优先选**含
        内嵌视图页面**的那个 context（Electron 的视图在独立 partition，未必是
        `contexts[0]`），否则网络闸门也只挂在了错误的 context 上。

        自己 launch 的浏览器则相反：每个 owner 必须新建 context（租户隔离）。
        CDP 降级到 launch 时 `_cdp_attached` 为 False，也走这条隔离路径。
        """
        existing = list(getattr(browser, "contexts", []) or [])
        if not self._cdp_attached:
            return await browser.new_context()
        view_ctx = await self._view_context(existing)
        if view_ctx is not None:
            return view_ctx
        if existing:
            return existing[0]
        return await browser.new_context()

    async def _view_context(self, contexts: list[Any]) -> Any | None:
        """在所有 CDP context 中找内嵌视图页所在的 context；找不到返回 None。

        视图可能在独立 partition（`persist:chiron-browser`），不保证是第一个
        context。判据与 `_adopt_view_page` 一致：初始 URL 标记优先，跨导航靠
        `window.__chironView`。
        """
        marker = (os.getenv("CHIRON_BROWSER_VIEW_URL") or "").strip()
        if not marker or not contexts:
            return None
        loop = asyncio.get_running_loop()
        deadline = loop.time() + 2.0
        while True:
            for ctx in contexts:
                for page in list(getattr(ctx, "pages", []) or []):
                    if _is_view_page(page, marker):
                        return ctx
            for ctx in contexts:
                for page in list(getattr(ctx, "pages", []) or []):
                    try:
                        if await page.evaluate("window.__chironView === true"):
                            return ctx
                    except Exception:  # noqa: BLE001 — 页面正在加载/销毁
                        continue
            if loop.time() >= deadline:
                return None
            await asyncio.sleep(0.1)

    async def _tabs_for(self, owner: str) -> list[_Tab]:
        ctx = await self._context(owner)
        tabs = self._tabs[owner]
        if tabs:
            return tabs
        # CDP 模式下用户眼前已经有一个视图页面。必须先认领它，而不是等到
        # `_current` 里新建 —— 新建出来的页面用户看不见，工具却会返回成功。
        page = await self._adopt_view_page(ctx)
        if page is not None:
            tab = _Tab(id=self._next_tab, page=page)
            self._next_tab += 1
            tabs.append(tab)
            self._active[owner] = tab.id
        return tabs

    async def _adopt_view_page(self, ctx: Any) -> Any | None:
        """找到桌面端的内嵌视图页面；找不到返回 None（保持原有 headless 行为）。

        两个判据，按可靠性排序：
          1. 初始 URL 标记（`CHIRON_BROWSER_VIEW_URL`）—— 视图刚建好时命中；
          2. 页面里的 `window.__chironView` —— 用户自己导航过之后，初始 URL 已经
             不在了，只有这个跨导航注入的标记还能认出它。

        只等 2 秒：页面在启动时就应该加载完成；等太久会让首次 browser_* 调用
        无谓地卡住。等不到就回落到新建页面（旧行为，至少功能可用）。
        """
        marker = (os.getenv("CHIRON_BROWSER_VIEW_URL") or "").strip()
        if not self._cdp_attached or not marker:
            return None
        loop = asyncio.get_running_loop()
        deadline = loop.time() + 2.0
        while True:
            # 同一 CDP context 下多个 owner 会共享页面：已经认领过的直接复用，
            # 避免把同一个 page 挂成两个 tab。
            for tabs in self._tabs.values():
                for tab in tabs:
                    if _is_view_page(tab.page, marker):
                        return tab.page
            pages = list(getattr(ctx, "pages", []) or [])
            for page in pages:
                if _is_view_page(page, marker):
                    return page
            for page in pages:
                try:
                    if await page.evaluate("window.__chironView === true"):
                        return page
                except Exception:  # noqa: BLE001 — 页面正在加载/销毁，下一轮再试
                    continue
            if loop.time() >= deadline:
                return None
            await asyncio.sleep(0.1)

    def _register_tab(self, owner: str, page: Any) -> _Tab:
        tab = _Tab(id=self._next_tab, page=page)
        self._next_tab += 1
        self._tabs.setdefault(owner, []).append(tab)
        self._active[owner] = tab.id
        return tab

    async def _wait_for_new_page(
            self, ctx: Any, known_ids: set[int], timeout: float = 2.0
    ) -> Any | None:
        """等 CDP context 里出现一个新 page（Electron 新标签被 CDP 发现）。"""
        loop = asyncio.get_running_loop()
        deadline = loop.time() + timeout
        while True:
            for page in list(getattr(ctx, "pages", []) or []):
                if id(page) not in known_ids:
                    return page
            if loop.time() >= deadline:
                return None
            await asyncio.sleep(0.05)

    async def _new_tab(self, owner: str, url: str = "") -> _Tab:
        ctx = await self._context(owner)
        if self._cdp_attached:
            tabs = self._tabs.get(owner) or []
            opener = tabs[-1].page if tabs else await self._adopt_view_page(ctx)
            if opener is not None:
                known = {id(page) for page in (getattr(ctx, "pages", []) or [])}
                try:
                    target_url = url or "about:blank"
                    # Electron 不支持 CDP Target.createTarget（ctx.new_page() 会报
                    # "Protocol error (Target.createTarget): Not supported"）。让已有
                    # 内嵌页面 window.open 一次，由主进程的标签管理器创建新的
                    # WebContentsView 标签，再把它认领回 Playwright 的 page 列表。
                    script = (
                            "(() => { window.open("
                            + json.dumps(target_url, ensure_ascii=False)
                            + ", '_blank'); return true; })()"
                    )
                    await opener.evaluate(script)
                    page = await self._wait_for_new_page(ctx, known)
                    if page is not None:
                        tab = self._register_tab(owner, page)
                        if url:
                            await page.goto(
                                url, wait_until="domcontentloaded", timeout=30000
                            )
                        return tab
                except Exception as exc:  # noqa: BLE001 — 回退到原生新建并给出可行动错误
                    logger.warning("CDP window.open new tab failed: %s", exc)
            try:
                page = await ctx.new_page()
            except Exception as exc:  # noqa: BLE001 — Electron 不支持 Target.createTarget
                raise BrowserUnavailableError(
                    "cannot create a browser tab in this embedded browser: the desktop "
                    "view refused CDP Target.createTarget, and no new view appeared via "
                    "window.open (reopen the browser panel or restart the session)"
                ) from exc
            tab = self._register_tab(owner, page)
            if url:
                await page.goto(url, wait_until="domcontentloaded", timeout=30000)
            return tab
        page = await ctx.new_page()
        tab = self._register_tab(owner, page)
        if url:
            await page.goto(url, wait_until="domcontentloaded", timeout=30000)
        return tab

    async def _current(self, owner: str, tab_id: int | None = None) -> _Tab:
        tabs = await self._tabs_for(owner)
        if tab_id and tab_id > 0:
            for tab in tabs:
                if tab.id == tab_id:
                    self._active[owner] = tab.id
                    return tab
            raise BrowserUnavailableError(f"tab {tab_id} not found")
        if not tabs:
            return await self._new_tab(owner)
        active = self._active.get(owner)
        for tab in tabs:
            if tab.id == active:
                return tab
        return tabs[-1]

    async def _info(self, owner: str, tab: _Tab) -> dict[str, Any]:
        try:
            title = await tab.page.title()
        except Exception:  # noqa: BLE001 — 页面可能已关闭
            title = ""
        return {
            "tab_id": tab.id,
            "url": getattr(tab.page, "url", ""),
            "title": title,
            "active": self._active.get(owner) == tab.id,
        }

    async def navigate(
        self, owner: str, url: str, tab_id: int | None = None
    ) -> dict[str, Any]:
        tab = await self._current(owner, tab_id)
        resp = await tab.page.goto(url, wait_until="domcontentloaded", timeout=30000)
        return {
            **await self._info(owner, tab),
            "status": getattr(resp, "status", 0) if resp is not None else 0,
        }

    async def click(
        self, owner: str, selector: str, tab_id: int | None = None
    ) -> dict[str, Any]:
        tab = await self._current(owner, tab_id)
        await tab.page.locator(selector).first.click(timeout=15000)
        return {"ok": True, **await self._info(owner, tab)}

    async def type_text(
            self,
            owner: str,
            selector: str,
            text: str,
            tab_id: int | None = None,
            *,
            press_enter: bool = False,
    ) -> dict[str, Any]:
        tab = await self._current(owner, tab_id)
        await tab.page.locator(selector).first.fill(text, timeout=15000)
        if press_enter:
            # 提交表单：隐藏/不存在的提交按钮点不到，Enter 才是页面真正接受的提交路径。
            await tab.page.keyboard.press("Enter")
        return {"ok": True, **await self._info(owner, tab)}

    async def read(
        self, owner: str, selector: str, tab_id: int | None = None
    ) -> dict[str, Any]:
        tab = await self._current(owner, tab_id)
        # 用页面内 JS 直接读：不依赖 Playwright locator 的等待/严格模式（Electron
        # CDP 视图上对 h1/p/div 会 15s 超时），并且 * 读取整个 body 而不是被 head
        # 占满的 documentElement。
        raw = await tab.page.evaluate(_read_element_js(selector))
        if not isinstance(raw, dict) or not raw.get("found"):
            return {
                "error": f"element not found for selector: {selector[:120]}",
                "selector": selector,
                **await self._info(owner, tab),
            }
        text = str(raw.get("text") or "")
        html = str(raw.get("html") or "")
        return {
            "text": text[:_MAX_TEXT],
            "html": html[:_MAX_HTML],
            "truncated": len(text) > _MAX_TEXT or len(html) > _MAX_HTML,
            **await self._info(owner, tab),
        }

    async def screenshot(
        self, owner: str, *, full_page: bool = False, tab_id: int | None = None
    ) -> dict[str, Any]:
        tab = await self._current(owner, tab_id)
        data = await tab.page.screenshot(full_page=full_page, type="png")
        return {
            "mime": "image/png",
            "bytes": len(data),
            "image_base64": base64.b64encode(data).decode("ascii"),
            **await self._info(owner, tab),
        }

    async def scroll(
        self,
        owner: str,
        direction: str = "down",
        amount: int = 500,
        tab_id: int | None = None,
    ) -> dict[str, Any]:
        tab = await self._current(owner, tab_id)
        dx = dy = 0
        if direction == "down":
            dy = amount
        elif direction == "up":
            dy = -amount
        elif direction == "right":
            dx = amount
        elif direction == "left":
            dx = -amount
        else:
            return {"error": "direction must be up/down/left/right"}
        await tab.page.evaluate("([x, y]) => window.scrollBy(x, y)", [dx, dy])
        return {
            "ok": True,
            "direction": direction,
            "amount": amount,
            **await self._info(owner, tab),
        }

    async def state(self, owner: str, tab_id: int | None = None) -> dict[str, Any]:
        tab = await self._current(owner, tab_id)
        try:
            text = await tab.page.locator("body").inner_text(timeout=5000)
        except Exception:  # noqa: BLE001 — 页面无 body / 已关闭
            text = ""
        return {
            "text": text[:_MAX_TEXT],
            "truncated": len(text) > _MAX_TEXT,
            **await self._info(owner, tab),
        }

    async def tab_list(self, owner: str) -> dict[str, Any]:
        tabs = self._tabs.get(owner)
        if not tabs:
            return {"tabs": []}
        return {"tabs": [await self._info(owner, tab) for tab in tabs]}

    async def tab_create(self, owner: str, url: str = "") -> dict[str, Any]:
        tab = await self._new_tab(owner, url)
        return await self._info(owner, tab)

    async def tab_switch(self, owner: str, tab_id: int) -> dict[str, Any]:
        tab = await self._current(owner, tab_id)
        try:
            await tab.page.bring_to_front()
        except Exception:  # noqa: BLE001 — headless 下可能不支持
            pass
        return await self._info(owner, tab)

    async def tab_close(self, owner: str, tab_id: int) -> dict[str, Any]:
        tabs = await self._tabs_for(owner)
        target = next((tab for tab in tabs if tab.id == tab_id), None)
        if target is None:
            raise BrowserUnavailableError(f"tab {tab_id} not found")
        if self._cdp_attached:
            # CDP 附着在桌面端的嵌入式视图上：page.close() 会连带销毁 Electron 的
            # WebContentsView（不只是关掉 Playwright 的页面），桌面端那个标签随后
            # 会变成死 host（之前只保护了“最后一个标签”，关非最后标签照样踩坑）。
            # 所以 CDP 模式下任何标签都不 close 视图：重置为空白标记页，从引擎
            # 标签列表移除；真正移除桌面视图由桌面端标签管理器负责。
            marker = (os.getenv("CHIRON_BROWSER_VIEW_URL") or "").strip() or "about:blank"
            try:
                await target.page.goto(marker, wait_until="domcontentloaded", timeout=5000)
            except Exception:  # noqa: BLE001 — 清理失败也不能吞掉 close 的结果
                logger.debug("reset embedded tab failed", exc_info=True)
        else:
            await target.page.close()
        self._tabs[owner] = [tab for tab in tabs if tab.id != tab_id]
        if self._active.get(owner) == tab_id:
            self._active[owner] = self._tabs[owner][-1].id if self._tabs[owner] else 0
        return {"closed": tab_id, "active": self._active.get(owner, 0)}


    async def close(self) -> None:
        """释放浏览器资源。**CDP 模式下只断开连接，不关浏览器。**

        这是本文件里最容易写错的一处：`Browser.close()` 在 CDP 连接下会关掉整个
        被连的浏览器 —— 对桌面端来说就是"把用户正在看的那个窗口关掉"。而断开连接
        （`Playwright.stop()`）不会。

        自己 launch 的浏览器则必须真的 close，否则进程会留在后台。
        """
        async with self._lock:
            browser = self._browser
            self._browser = None
            self._contexts.clear()
            self._tabs.clear()
            self._active.clear()
            cdp_attached = self._cdp_attached
            self._cdp_attached = False

            if browser is not None and not cdp_attached:
                try:
                    await browser.close()
                except Exception:  # noqa: BLE001 — 退出路径，关不掉也不该阻断清理
                    logger.debug("browser close failed", exc_info=True)
            if self._pw is not None:
                try:
                    # 无论是否 CDP，Playwright 自己都必须停：它会回收驱动进程。
                    await self._pw.stop()
                except Exception:  # noqa: BLE001
                    logger.debug("playwright stop failed", exc_info=True)
                self._pw = None


class BrowserBackend(Protocol):
    """浏览器后端的公开形状。

    两个实现：服务端本地 Playwright（`BrowserManager`）与转给桌面客户端的
    `DeviceBrowserBackend`。工具层只调这些方法，因此它们必须同形——
    否则“换一个后端”会在运行时才暴露为 AttributeError。
    用 Protocol 而不是抽象基类：两个实现不需要互相依赖，也不需要
    改动继承关系，结构上一致即可。
    """

    async def navigate(
        self, owner: str, url: str, tab_id: int | None = None
    ) -> dict[str, Any]: ...

    async def click(
        self, owner: str, selector: str, tab_id: int | None = None
    ) -> dict[str, Any]: ...

    async def type_text(
            self,
            owner: str,
            selector: str,
            text: str,
            tab_id: int | None = None,
            *,
            press_enter: bool = False,
    ) -> dict[str, Any]: ...

    async def read(
        self, owner: str, selector: str, tab_id: int | None = None
    ) -> dict[str, Any]: ...

    async def screenshot(
        self, owner: str, *, full_page: bool = False, tab_id: int | None = None
    ) -> dict[str, Any]: ...

    async def scroll(
        self, owner: str, direction: str = "down", amount: int = 500, tab_id: int | None = None
    ) -> dict[str, Any]: ...

    async def state(self, owner: str, tab_id: int | None = None) -> dict[str, Any]: ...

    async def tab_list(self, owner: str) -> dict[str, Any]: ...

    async def tab_create(self, owner: str, url: str = "") -> dict[str, Any]: ...

    async def tab_switch(self, owner: str, tab_id: int) -> dict[str, Any]: ...

    async def tab_close(self, owner: str, tab_id: int) -> dict[str, Any]: ...

    async def close(self) -> None: ...


_manager: BrowserManager | None = None

#: 本次运行的项目归属（由 agent 循环 / 统一链路按会话写入，见 set_device_project）。
#:
#: 为什么用 ContextVar 而不是模块级全局：工具是热路径，归属在一次 run 内稳定，不需要
#: 每次 click 查库；但入口不止一个（SSE 主循环、统一链路 SubAgent、TaskRouter），
#: 并发 run 的归属各不相同。模块级全局下，一个 server/无项目回合会顺手把另一个
#: client 回合的归属清空 —— 那个回合的 browser_* 就悄悄落到服务端 Playwright 上。
#: ContextVar 随 asyncio 任务/子代理复制；读取时优先看工具上下文里的
#: ``project_locator``（子代理、restore_context 都会带着它），其次才是这里设置的值。
_device_project: contextvars.ContextVar[str] = contextvars.ContextVar(
    "chiron_browser_device_project", default=""
)


def set_device_project(project_id: str, provider: str = "") -> None:
    """告诉浏览器工具：本次 run 的项目归属。

    空串 = 没有项目（纯聊天会话）。此时只有本机桌面模式
    （``CHIRON_DESKTOP_LOCAL=1``）才允许本地 Playwright；远程/服务端引擎直接拒绝，
    不回落服务端无头浏览器。
    ``provider`` 非空时只接受 ``client``：网关的 ``/v1/device-browser/`` 只认
    provider=client 的项目，服务端/团队项目把 id 传进来只会在网关 409。
    """
    pid = str(project_id or "").strip()
    prov = str(provider or "").strip().lower()
    if prov and prov != "client":
        pid = ""
    _device_project.set(pid)


def _current_device_project() -> str:
    """当前这次工具调用所属的桌面 client 项目；非 client 返回空串。

    工具上下文里的 ``project_locator`` 是权威来源（每次调用都重新读，不依赖
    入口是否调用过 set_device_project）；没有 locator 时回退到本任务的绑定值
    （兼容单测与未携带 locator 的调用）。
    """
    locator = get_project_locator()
    if locator:
        provider = str(locator.get("provider") or "").strip().lower()
        project_id = str(locator.get("id") or "").strip()
        return project_id if provider == "client" and project_id else ""
    return _device_project.get("")


def _mgr() -> BrowserBackend:
    """选择浏览器后端。

    三条路径的边界很清楚：

    * **桌面客户端项目**（当前归属是 provider=client 的项目）——交给用户自己的
      `WebContentsView` 执行。服务端不起 Chromium，省下 100–300MB/会话，
      而且 agent 操作的就是用户眼前那一块。
    * **本机桌面模式**（`CHIRON_DESKTOP_LOCAL=1`，Electron local-stack 起的引擎）
      且没有 client 归属（团队 Web、未归属项目、单机开发）——服务端本地 Playwright。
    * **其余**（远程/服务端引擎里的 server 项目、纯聊天）——**拒绝执行**：浏览器必须
      在用户桌面上跑，不能回落到服务端无头浏览器（`contracts.md` §1.1 第 7 条）。

    客户端不可用时**不静默回落**本地：那会让"省内存"在某些情况下
    悄悄失效，而用户以为浏览器跑在自己机器上。错误会从工具层
    原样返回，由上层提示用户打开桌面端。
    """
    global _manager
    project_id = _current_device_project()
    if project_id:
        from app.config import settings
        from app.tools.browser_device import DeviceBrowserBackend

        base = str(getattr(settings, "gateway_internal_url", "") or "")
        token = str(getattr(settings, "internal_token", "") or "")
        if base and token:
            return DeviceBrowserBackend(base, token, project_id)
        # 配置缺失不能静默降级：那会让“浏览器已下放”成为一个假象。
        raise BrowserUnavailableError(
            "device browser backend is not configured: gateway_internal_url / "
            "internal_token must be set for client-owned projects"
        )
    if not desktop_local_allowed():
        # 远程/服务端引擎没有用户桌面可跑浏览器：必须拒绝，而不是在这里启动
        # 一个服务端无头 Chromium（用户会以为操作发生在自己桌面上）。
        raise BrowserUnavailableError(
            "browser tools need a desktop (client) project: this engine is not running "
            "in local desktop mode (CHIRON_DESKTOP_LOCAL is not set) and cannot start "
            "a server-side browser; select a desktop project or use the desktop app"
        )
    if _manager is None:
        _manager = BrowserManager()
    return _manager


def _owner() -> str:
    tenant = get_tenant_id_int()
    user = get_user_id()
    return f"{tenant}:{user}" if tenant or user else "local"


def _validate_url(url: str) -> str | None:
    """只允许 http/https；阻止 file/javascript/data 等本地/脚本路径。"""
    from urllib.parse import urlparse

    if urlparse(url).scheme.lower() not in ("http", "https"):
        return "only http/https URLs are allowed"
    return None


def bind_manager(manager: BrowserManager | None) -> None:
    """测试注入点；生产使用进程内单例。"""
    global _manager
    _manager = manager


# ── 工具实现（工具名/参数保持旧契约） ─────────────────────────


def _redirect_denial(result: dict[str, Any], tool_name: str) -> dict[str, Any] | None:
    """**操作后**复查页面落点；``None`` = 落点合规。

    只守"入口 URL"是不够的：一次 ``browser_click`` 或页面里的脚本就能把标签带到外网，
    而紧接着的 ``browser_read`` / ``browser_screenshot`` 会把那个页面的内容原样送回
    模型。修前这些出口不做任何复查，于是 offline 下"内网页面上点一个外链"就是完整的
    数据外泄路径 —— 入口闸门对此完全无感。

    只判 http(s)：``about:`` / ``data:`` / ``file:`` 不产生网络出口，本地文件边界由
    路径工具与 ``_validate_url`` 负责，不该在这里被误伤（新开空白标签就是 about:blank）。
    """
    url = result.get("url")
    if not isinstance(url, str) or not url:
        return None
    scheme = url.split(":", 1)[0].strip().lower() if ":" in url else ""
    if scheme not in ("http", "https"):
        return None
    denial = _url_denial(url, tool_name)
    if not denial:
        return None
    # 关键：**不返回页面内容**。read/screenshot 的正文此刻已在内存里，
    # 回给模型就等于外泄已经发生。
    return {
        "error": denial,
        "error_code": "isolation_network_denied",
        "tool": tool_name,
        "url": url,
        "navigated": True,
        "hint": (
            "the page navigated to a restricted address after this action; "
            "its content was not returned"
        ),
    }


def _url_denial(url: str, tool_name: str) -> str | None:
    """``network=offline`` 下的地址闸门；``None`` = 放行。

    **策略层故障一律按"只允许本机/内网"兜底**（fail-closed）。曾经这里在导入或判定
    异常时返回 ``None`` 放行，理由是"策略是加固不是依赖"；但浏览器恰恰是把内网数据
    送去外网的那个出口 —— 一次导入故障就等于把"禁网"整个关掉，而故障只留下一行
    warning。导入已提到模块顶层：策略加载失败会在启动期暴露，而不是第一次点开网页时。
    """
    try:
        return browser_url_denial(url, tool_name=tool_name)
    except Exception:  # noqa: BLE001 — 判定期异常按最严口径兜底
        logger.error("browser url policy gate crashed for %s", tool_name, exc_info=True)
        return fail_closed_browser_url_denial(url, tool_name=tool_name)


# ── 每步高亮的旁路上报（P4） ─────────────────────────────────
#
# 桌面端起了一个只绑回环的高亮服务，主进程收到请求就在**用户眼前那块视图**里描边。
# 三条设计约束，缺一条都会伤到主流程：
#   1. **旁路**：高亮失败一律忽略。它只是"给人看的"，不该让 browser_click 失败；
#   2. **超时极短**：主进程可能没在、可能卡住，不能因为它拖慢每一步；
#   3. **不阻塞**：用独立短连接 + 200ms 超时，失败就当没发生。

_HIGHLIGHT_TIMEOUT = 0.2


async def _notify_highlight(action: str, *, selector: str = "", label: str = "") -> None:
    """告诉桌面端"即将发生这一步"，由它在视图里描边。失败静默。"""
    url = (os.getenv("CHIRON_BROWSER_HIGHLIGHT_URL") or "").strip()
    token = (os.getenv("CHIRON_BROWSER_HIGHLIGHT_TOKEN") or "").strip()
    if not url or not token:
        # 没有桌面端（团队模式 / 单测）：不是错误，直接跳过。
        return
    payload = json.dumps(
        {"token": token, "action": action, "selector": selector, "label": label}
    ).encode("utf-8")
    try:
        import urllib.request

        req = urllib.request.Request(
            f"{url}/highlight",
            data=payload,
            headers={"content-type": "application/json"},
            method="POST",
        )
        await asyncio.to_thread(
            urllib.request.urlopen, req, timeout=_HIGHLIGHT_TIMEOUT
        )
    except Exception:  # noqa: BLE001 — 旁路：任何失败都不影响工具结果
        logger.debug("browser highlight notify failed", exc_info=True)


async def browser_navigate(url: str, tab_id: int | None = None) -> dict[str, Any]:
    if not url:
        return {"error": "url is required"}
    invalid = _validate_url(url)
    if invalid:
        return {"error": invalid}
    # 禁网策略下浏览器仍可用，但只能去本机/内网。闸门放在这里而不是工具级：
    # "禁用浏览器"和"别把数据送出去"是两回事，用户要的是后者。
    denial = _url_denial(url, "browser_navigate")
    if denial:
        return {"error": denial, "error_code": "isolation_network_denied", "tool": "browser_navigate"}
    await _notify_highlight("navigate", label=url)
    result = await _mgr().navigate(_owner(), url, tab_id)
    # 最终落点可能已被服务端重定向带偏，按"操作后地址"再判一次。
    return _redirect_denial(result, "browser_navigate") or result


async def browser_click(selector: str, tab_id: int | None = None) -> dict[str, Any]:
    if not selector:
        return {"error": "selector is required"}
    await _notify_highlight("click", selector=selector, label="点击")
    result = await _mgr().click(_owner(), selector, tab_id)
    return _redirect_denial(result, "browser_click") or result


async def browser_type(
        selector: str,
        text: str,
        tab_id: int | None = None,
        press_enter: bool = False,
) -> dict[str, Any]:
    if not selector or not text:
        return {"error": "selector and text are required"}
    await _notify_highlight("type", selector=selector, label="输入")
    if press_enter:
        result = await _mgr().type_text(
            _owner(), selector, text, tab_id, press_enter=True
        )
    else:
        result = await _mgr().type_text(_owner(), selector, text, tab_id)
    return _redirect_denial(result, "browser_type") or result


async def browser_read(selector: str, tab_id: int | None = None) -> dict[str, Any]:
    if not selector:
        return {"error": "selector is required"}
    result = await _mgr().read(_owner(), selector, tab_id)
    # 数据出口：页面若已在外网，正文不能在"读过之后"才拦。
    return _redirect_denial(result, "browser_read") or result


async def browser_screenshot(
    tab_id: int | None = None, full_page: bool = False
) -> dict[str, Any]:
    result = await _mgr().screenshot(_owner(), full_page=full_page, tab_id=tab_id)
    return _redirect_denial(result, "browser_screenshot") or result


async def browser_scroll(
    direction: str = "down", amount: int = 500, tab_id: int | None = None
) -> dict[str, Any]:
    await _notify_highlight("scroll", label=f"滚动 {direction}")
    result = await _mgr().scroll(_owner(), direction, amount, tab_id)
    return _redirect_denial(result, "browser_scroll") or result


async def browser_get_state(tab_id: int | None = None) -> dict[str, Any]:
    result = await _mgr().state(_owner(), tab_id)
    return _redirect_denial(result, "browser_get_state") or result


async def browser_tab_list() -> dict[str, Any]:
    return await _mgr().tab_list(_owner())


async def browser_tab_create(
    url: str = "", tab_id: int | None = None
) -> dict[str, Any]:
    if url:
        invalid = _validate_url(url)
        if invalid:
            return {"error": invalid}
        denial = _url_denial(url, "browser_tab_create")
        if denial:
            return {
                "error": denial,
                "error_code": "isolation_network_denied",
                "tool": "browser_tab_create",
            }
    return await _mgr().tab_create(_owner(), url)


async def browser_tab_switch(tab_id: int) -> dict[str, Any]:
    if not tab_id or tab_id <= 0:
        return {"error": "tabId is required"}
    return await _mgr().tab_switch(_owner(), tab_id)


async def browser_tab_close(tab_id: int) -> dict[str, Any]:
    if not tab_id or tab_id <= 0:
        return {"error": "tabId is required"}
    return await _mgr().tab_close(_owner(), tab_id)


# ── 注册（11 个工具，名称/顺序与旧契约一致） ──────────────────

_TOOL_DEFS: list[tuple[str, str, dict[str, Any], list[str], Any]] = [
    (
        "browser_navigate",
        "Navigate to a URL",
        {"url": {"type": "string"}, "tab_id": {"type": "integer"}},
        ["url"],
        browser_navigate,
    ),
    (
        "browser_click",
        "Click an element by selector",
        {"selector": {"type": "string"}, "tab_id": {"type": "integer"}},
        ["selector"],
        browser_click,
    ),
    (
        "browser_type",
        "Type text into an element. Set press_enter=true to press Enter afterwards "
        "(submits the form even when the submit button is hidden or absent).",
        {
            "selector": {"type": "string"},
            "text": {"type": "string"},
            "tab_id": {"type": "integer"},
            "press_enter": {"type": "boolean", "default": False},
        },
        ["selector", "text"],
        browser_type,
    ),
    (
        "browser_read",
        "Read element text/attributes",
        {"selector": {"type": "string"}, "tab_id": {"type": "integer"}},
        ["selector"],
        browser_read,
    ),
    (
        "browser_screenshot",
        "Take a page screenshot",
        {
            "tab_id": {"type": "integer"},
            "full_page": {"type": "boolean", "default": False},
        },
        [],
        browser_screenshot,
    ),
    (
        "browser_scroll",
        "Scroll the page",
        {
            "direction": {"type": "string", "default": "down"},
            "amount": {"type": "integer", "default": 500},
            "tab_id": {"type": "integer"},
        },
        [],
        browser_scroll,
    ),
    (
        "browser_get_state",
        "Get current page state",
        {"tab_id": {"type": "integer"}},
        [],
        browser_get_state,
    ),
    ("browser_tab_list", "List open tabs", {}, [], browser_tab_list),
    (
        "browser_tab_create",
        "Create a new tab",
        {"url": {"type": "string"}},
        [],
        browser_tab_create,
    ),
    (
        "browser_tab_switch",
        "Switch to a tab",
        {"tab_id": {"type": "integer"}},
        ["tab_id"],
        browser_tab_switch,
    ),
    (
        "browser_tab_close",
        "Close a tab",
        {"tab_id": {"type": "integer"}},
        ["tab_id"],
        browser_tab_close,
    ),
]

for _name, _desc, _props, _required, _handler in _TOOL_DEFS:
    registry.register(
        name=_name,
        description=_desc,
        parameters={"type": "object", "properties": _props, "required": _required},
        handler=_handler,
    )
