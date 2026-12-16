"""进程级共享 httpx.AsyncClient —— 连接池复用（P1 修复）。

此前多处 `async with httpx.AsyncClient(...) as client:` 每次调用都新建连接池，
每个请求都要重做 TCP + TLS 握手。`shared_client()` 是一个**上下文管理器**：
它 yield 一个按 (timeout, follow_redirects) 缓存的进程级 client，退出时**不**关闭它，
从而让 keep-alive 连接真正跨请求复用。

用法（把 `httpx.AsyncClient(...)` 换成 `shared_client(...)`，块体与缩进不变）：

    from app.http_client import shared_client

    async with shared_client(timeout=settings.http_timeout_web, follow_redirects=True) as client:
        resp = await client.get(url)

注意：本模块只管**短生命周期调用**的复用。长期持有的 client（如 `self._client = ...`）
保持原样。进程退出时由 `aclose_all()` 统一关闭（见 app.main 的 lifespan shutdown）。
"""

from __future__ import annotations

from collections.abc import AsyncIterator
from contextlib import asynccontextmanager

import httpx

#: httpx 的默认超时（httpx.Timeout(5.0)），用于保持 `httpx.AsyncClient()` 无参调用的原语义。
_DEFAULT_TIMEOUT = 5.0

#: 按 (timeout 秒 | None, follow_redirects) 缓存的共享 client。
_clients: dict[tuple[float | None, bool], httpx.AsyncClient] = {}
#: 同一份缓存，但**不装** SSRF 连接级钉住，仅供运维配置的内部服务地址使用。
_internal_clients: dict[tuple[float | None, bool], httpx.AsyncClient] = {}


def _new_client(
        timeout: float | None, follow_redirects: bool, *, harden: bool
) -> httpx.AsyncClient:
    client = httpx.AsyncClient(
        timeout=timeout,
        follow_redirects=follow_redirects,
        limits=httpx.Limits(max_connections=100, max_keepalive_connections=20),
    )
    if harden:
        # 共享 client 在**构造时**就装上连接级 IP 钉住：否则任何直接调
        # `client.get/post`（如 web search）的路径都不经过 fetch_url_safe 的加固，
        # DNS rebinding 防护对它们静默失效。失败时 fail-closed，不返回裸 client。
        from app.tools.ssrf import harden_async_client

        harden_async_client(client)
    return client


def get_shared_client(
        timeout: float | None = _DEFAULT_TIMEOUT, *, follow_redirects: bool = False
) -> httpx.AsyncClient:
    """返回（并按需创建）**已装 SSRF 连接级钉住**的共享 client。调用方**不得**关闭它。"""
    key: tuple[float | None, bool] = (timeout, bool(follow_redirects))
    client = _clients.get(key)
    if client is None or client.is_closed:
        client = _new_client(timeout, bool(follow_redirects), harden=True)
        _clients[key] = client
    return client


def get_internal_client(
        timeout: float | None = _DEFAULT_TIMEOUT, *, follow_redirects: bool = False
) -> httpx.AsyncClient:
    """返回（并按需创建）**不加 SSRF 钉住**的内部服务共享 client。

    仅供引擎 → 网关（`gateway_internal_url`）/ 沙箱服务（`sandbox_service_url`）/
    集群内远端引擎 / 审计发货等**运维配置的内部服务地址**（默认就是
    `127.0.0.1` 或 `sandbox-service` 这类内网地址）。这些目标不是用户输入，
    若被连接级 SSRF 钉住当作内网探测拦下，本地栈与集群内网会整体断联。

    禁止用于用户可控 URL（`web_fetch` / `web_search` / `skill_install` / 媒体附件等
    仍使用 `shared_client()` + `fetch_url_safe()` 的加固路径）。
    """
    key: tuple[float | None, bool] = (timeout, bool(follow_redirects))
    client = _internal_clients.get(key)
    if client is None or client.is_closed:
        client = _new_client(timeout, bool(follow_redirects), harden=False)
        _internal_clients[key] = client
    return client


#: 模块加载时的原始 httpx.AsyncClient，用于检测"被测试替换成 mock"。
_ORIGINAL_ASYNC_CLIENT = httpx.AsyncClient


@asynccontextmanager
async def shared_client(
    timeout: float | None = _DEFAULT_TIMEOUT, *, follow_redirects: bool = False
) -> AsyncIterator[httpx.AsyncClient]:
    """上下文管理器形式：yield 共享 client，退出时**不**关闭它。

    若检测到 `httpx.AsyncClient` 已被替换（测试 monkeypatch 打桩），则**不走缓存**、
    每次直接构造并交给替换实现 —— 否则缓存命中会让 monkeypatch 失效（跨测试污染：
    前一个测试建立的 client 被后一个测试复用，打桩形同虚设）。
    """
    if httpx.AsyncClient is not _ORIGINAL_ASYNC_CLIENT:
        async with httpx.AsyncClient(
            timeout=timeout, follow_redirects=follow_redirects
        ) as client:
            yield client
        return
    yield get_shared_client(timeout, follow_redirects=follow_redirects)


@asynccontextmanager
async def internal_client(
        timeout: float | None = _DEFAULT_TIMEOUT, *, follow_redirects: bool = False
) -> AsyncIterator[httpx.AsyncClient]:
    """上下文管理器形式：yield 内部服务共享 client（不加 SSRF 连接级钉住）。

    与 :func:`shared_client` 一样，若 `httpx.AsyncClient` 被测试 monkeypatch
    替换，则不走缓存、每次直接构造，避免缓存命中让打桩失效。
    """
    if httpx.AsyncClient is not _ORIGINAL_ASYNC_CLIENT:
        async with httpx.AsyncClient(
                timeout=timeout, follow_redirects=follow_redirects
        ) as client:
            yield client
        return
    yield get_internal_client(timeout, follow_redirects=follow_redirects)


async def aclose_all() -> None:
    """关闭全部共享 client（应用关闭时调用）。"""
    for cache in (_clients, _internal_clients):
        for client in list(cache.values()):
            try:
                await client.aclose()
            except Exception:  # noqa: BLE001 — 关闭失败不应阻塞进程退出
                pass
        cache.clear()
