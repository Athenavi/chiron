"""桌面端浏览器后端：把 browser_* 转给用户自己的客户端执行（S3）。

## 为什么要有这个后端

团队模式下，服务端为每个会话起一个无头 Chromium，一个实例 100–300MB。十几个并发
就比推理还占内存，而这些浏览器绝大多数只服务"某一个人正在看着的那一次操作"。

桌面客户端里已经有一块 `WebContentsView`（agent 能看见、用户也能看见）。把操作转给
它，服务端就只剩一条 WebSocket 连接：

    引擎 ──HTTP──► /v1/device-browser/<projectID> ──► deviceHub ──► /ws/device-fs
                                                                       └─► WebContentsView

## 为什么是"另一个后端"而不是改写 BrowserManager

`BrowserManager` 的接口已经是"按 owner 分 tab、返回 dict"的形状，本地 Playwright 实现
得完整且被 24 个测试钉住。这里只做一个**同形状的替身**，由选择器决定用哪个：
两者的返回结构一致，所以工具层、隔离策略、审计全都不用改。

## 失败语义

客户端不在线 / 没打开面板时**不静默回落**到服务端无头浏览器：那会让"省内存"这个
目标在某些情况下悄悄失效，而用户以为浏览器跑在自己机器上。明确报错，由上层决定
是否提示用户打开桌面端。
"""

from __future__ import annotations

import logging
from typing import Any

logger = logging.getLogger(__name__)

#: 单条操作的上限。比 Go 侧略长：Go 有 45s，留出网络与排队余量。
_HTTP_TIMEOUT = 50.0


class DeviceBrowserUnavailableError(RuntimeError):
    """客户端不可用（离线 / 未打开面板 / 项目不是设备项目）。"""


def _with_tab_id(params: dict[str, Any], tab_id: int | None) -> dict[str, Any]:
    """把工具层的 ``tab_id`` 透传给设备端。

    设备端（Electron）只有一个活动视图；收到 ``tab_id`` 后会先切到该标签再执行
    操作。忽略它会静默操作到另一个标签上 —— 比报错更难排查。
    """
    if tab_id is not None and tab_id > 0:
        params["tab_id"] = int(tab_id)
    return params


class DeviceBrowserBackend:
    """经网关把浏览器操作转给桌面客户端。

    接口形状对齐 `BrowserManager` 的公开方法（navigate/click/type_text/read/
    screenshot/scroll/state/tab_*），因此调用方无需区分两种后端。
    """

    def __init__(self, base_url: str, internal_token: str, project_id: str) -> None:
        self._base = (base_url or "").rstrip("/")
        self._token = internal_token or ""
        self._project = project_id or ""
        #: 客户端回传的过程事件，按 owner 累积，供审计与 agent 上下文读取。
        self._traces: dict[str, list[dict[str, Any]]] = {}

    # ── 基础设施 ──────────────────────────────────────────────

    def _endpoint(self) -> str:
        return f"{self._base}/v1/device-browser/{self._project}"

    async def _call(self, owner: str, op: str, params: dict[str, Any] | None = None) -> dict[str, Any]:
        """发一条操作并解析结果。"""
        import httpx

        payload = {"op": op, "params": params or {}, "session_id": owner}
        # 网关 /v1/device-browser/ 由 internalTokenMW 保护，只认 X-Internal-Token
        # （internal/api/engine_config.go:22）。此前这里发的是 Authorization: Bearer，
        # 中间件取不到 X-Internal-Token 直接 401 —— 设备项目的 browser_* 全部不可用。
        headers = {"X-Internal-Token": self._token}
        try:
            async with httpx.AsyncClient(timeout=_HTTP_TIMEOUT) as client:
                resp = await client.post(self._endpoint(), json=payload, headers=headers)
        except Exception as exc:  # noqa: BLE001 — 网络层失败统一翻译
            raise DeviceBrowserUnavailableError(
                f"device browser unreachable: {exc}"
            ) from exc

        try:
            body = resp.json()
        except Exception:  # noqa: BLE001
            raise DeviceBrowserUnavailableError(
                f"device browser returned non-JSON (HTTP {resp.status_code})"
            ) from None

        if resp.status_code != 200:
            code = str(body.get("error_code") or "")
            message = str(body.get("error") or body.get("message") or "")
            # 这两种错误要能被上层识别：它们不是"工具坏了"，而是"换个连接方式"。
            raise DeviceBrowserUnavailableError(
                f"{code or 'device_browser_failed'}: {message} (HTTP {resp.status_code})"
            )

        data = body.get("data") or {}
        events = data.get("events") or []
        if events:
            bucket = self._traces.setdefault(owner, [])
            bucket.extend(events)
            # 只留最近 200 条：一场长会话的每一步都留会无界增长，
            # 而审计需要的是"最近发生了什么"，不是全量重放。
            del bucket[:-200]
        return dict(data.get("result") or {})

    def take_traces(self, owner: str) -> list[dict[str, Any]]:
        """取走并清空该 owner 累积的过程事件（审计写入后调用）。"""
        return self._traces.pop(owner, [])

    # ── 工具接口（形状对齐 BrowserManager） ────────────────────

    async def navigate(self, owner: str, url: str, tab_id: int | None = None) -> dict[str, Any]:
        return await self._call(owner, "navigate", _with_tab_id({"url": url}, tab_id))

    async def click(self, owner: str, selector: str, tab_id: int | None = None) -> dict[str, Any]:
        return await self._call(owner, "click", _with_tab_id({"selector": selector}, tab_id))

    async def type_text(
            self,
            owner: str,
            selector: str,
            text: str,
            tab_id: int | None = None,
            *,
            press_enter: bool = False,
    ) -> dict[str, Any]:
        params: dict[str, Any] = {"selector": selector, "text": text}
        if press_enter:
            params["press_enter"] = True
        return await self._call(owner, "type", _with_tab_id(params, tab_id))

    async def read(self, owner: str, selector: str, tab_id: int | None = None) -> dict[str, Any]:
        return await self._call(owner, "read", _with_tab_id({"selector": selector}, tab_id))

    async def screenshot(
        self, owner: str, *, full_page: bool = False, tab_id: int | None = None
    ) -> dict[str, Any]:
        return await self._call(
            owner, "screenshot", _with_tab_id({"fullPage": bool(full_page)}, tab_id)
        )

    async def scroll(
        self, owner: str, direction: str = "down", amount: int = 500, tab_id: int | None = None
    ) -> dict[str, Any]:
        return await self._call(
            owner, "scroll", _with_tab_id({"direction": direction, "amount": amount}, tab_id)
        )

    async def state(self, owner: str, tab_id: int | None = None) -> dict[str, Any]:
        return await self._call(owner, "get_state", _with_tab_id({}, tab_id))

    async def tab_list(self, owner: str) -> dict[str, Any]:
        return await self._call(owner, "tab_list")

    async def tab_create(self, owner: str, url: str = "") -> dict[str, Any]:
        return await self._call(owner, "tab_create", {"url": url})

    async def tab_switch(self, owner: str, tab_id: int) -> dict[str, Any]:
        return await self._call(owner, "tab_switch", {"tab_id": tab_id})

    async def tab_close(self, owner: str, tab_id: int) -> dict[str, Any]:
        return await self._call(owner, "tab_close", {"tab_id": tab_id})

    async def close(self) -> None:
        """没有本地资源要释放：连接归 deviceHub 管，视图归客户端管。"""
        self._traces.clear()
