"""桌面控制（cua-driver）的设备桥后端。

远程模式下 cua-driver 必须跑在用户自己的桌面客户端上；服务端引擎既不直接拉起
它，也不把「客户端不可用」静默降级成本地执行。这个模块做两件事：

1. 回合开始时（仅 ``project_locator.provider == "client"``）经
   ``POST /v1/device-cua/<projectID>`` 拉取桌面端 cua-driver 的 ``tools/list``，
   以隐藏来源 ``SOURCE_MCP`` 注册为全局代理工具；
2. 每次工具调用都重新读取当前工具上下文里的 ``project_locator``，把
   ``tools/call`` 转发给该 client 项目的设备。非 client 上下文一律拒绝，绝不
   落到服务端进程。
"""

from __future__ import annotations

import asyncio
import logging
import threading
import time
from typing import Any

logger = logging.getLogger(__name__)

#: 单条 HTTP 请求上限。Go 侧 tools/list 10s / tools/call 60s（外加 2s 余量），留出网络余量。
_HTTP_TIMEOUT = 70.0
#: tools/list 的等待上限。Go 侧 tools/list 只等 10s（外加 2s 余量）；发现工具清单
#: 不能把回合卡在 70s 的 HTTP 超时上。
_LIST_TIMEOUT = 15.0
#: 工具 handler 总超时，略高于 Go tools/call 的 60s + 2s。
_TOOL_TIMEOUT = 68.0
_SYNC_COOLDOWN_S = 30.0
_CUA_PREFIX = "cua-driver_"


class DeviceCuaUnavailableError(RuntimeError):
    """桌面客户端不可用（离线 / 非设备项目 / 设备桥未配置）。"""


class DeviceCuaBackend:
    """经网关把 cua-driver MCP 请求转给用户桌面客户端。"""

    def __init__(self, base_url: str, internal_token: str, project_id: str) -> None:
        self._base = (base_url or "").rstrip("/")
        self._token = internal_token or ""
        self._project = project_id or ""

    def _endpoint(self) -> str:
        return f"{self._base}/v1/device-cua/{self._project}"

    async def _call(self, method: str, params: dict[str, Any] | None = None) -> dict[str, Any]:
        import httpx

        payload = {"method": method, "params": params or {}}
        headers = {"X-Internal-Token": self._token}
        try:
            async with httpx.AsyncClient(timeout=_HTTP_TIMEOUT) as client:
                resp = await client.post(self._endpoint(), json=payload, headers=headers)
        except Exception as exc:  # noqa: BLE001 — 网络层失败统一翻译
            raise DeviceCuaUnavailableError(f"device cua-driver unreachable: {exc}") from exc

        try:
            body = resp.json()
        except Exception:  # noqa: BLE001
            raise DeviceCuaUnavailableError(
                f"device cua-driver returned non-JSON (HTTP {resp.status_code})"
            ) from None

        if resp.status_code != 200:
            code = str(body.get("error_code") or "")
            message = str(body.get("error") or body.get("message") or "")
            raise DeviceCuaUnavailableError(
                f"{code or 'device_cua_failed'}: {message} (HTTP {resp.status_code})"
            )

        data = body.get("data")
        if not isinstance(data, dict):
            raise DeviceCuaUnavailableError("device cua-driver returned an invalid payload")
        return data

    async def list_tools(self) -> list[dict[str, Any]]:
        data = await self._call("tools/list")
        raw = data.get("tools")
        if not isinstance(raw, list):
            return []
        return [item for item in raw if isinstance(item, dict) and item.get("name")]

    async def call_tool(self, local_name: str, arguments: dict[str, Any] | None = None) -> dict[str, Any]:
        return await self._call(
            "tools/call",
            {"name": local_name, "arguments": dict(arguments or {})},
        )


_DEVICE_PROXY_REGISTERED = False
#: 上一次成功同步的设备范围（``project_id:device_id``）。只缓存这一个范围：换项目 /
#: 换设备时必须重新拉 tools/list，否则新设备上独有的工具永远不会出现在清单里。
_SYNCED_SCOPE = ""
_REGISTERED_TOOLS: set[str] = set()
_LAST_ATTEMPT: dict[str, float] = {}
#: 进程级注册状态的互斥锁：多个会话 / 项目可能并发 ensure_device_cua_tools；
#: 网络发现必须放在锁外，锁只保护状态读写与 registry 对齐。
_STATE_LOCK = threading.RLock()
#: 范围代际：每次卸载 / 切换范围 / 重置递增。发现请求在锁外 await，回来时若代际
#: 已变（项目切回 server、换绑设备等）则丢弃这次结果，避免把旧设备清单装回去。
_STATE_GENERATION = 0


def _unregister_device_proxy_tools() -> int:
    """卸载由设备同步注册的代理工具，返回移除数量。

    只删本模块注册并打过标记的工具：本地直连模式（CHIRON_DESKTOP_LOCAL）自带的同名
    cua-driver 工具不在 ``_REGISTERED_TOOLS`` 中，不能被一并清掉。
    """
    from app.tools.registry import registry

    with _STATE_LOCK:
        removed = 0
        for name in list(_REGISTERED_TOOLS):
            tool = registry.get(name)
            if tool is not None and getattr(tool.handler, "_device_cua_proxy", False):
                registry.unregister(name)
                removed += 1
        _REGISTERED_TOOLS.clear()
        return removed


def reset_device_cua_state() -> None:
    """测试钩子 / 清理入口：清空缓存与已注册记录，并卸载设备代理工具。"""
    global _DEVICE_PROXY_REGISTERED, _SYNCED_SCOPE, _STATE_GENERATION
    with _STATE_LOCK:
        _unregister_device_proxy_tools()
        _DEVICE_PROXY_REGISTERED = False
        _SYNCED_SCOPE = ""
        _LAST_ATTEMPT.clear()
        _STATE_GENERATION += 1


def _backend_config() -> tuple[str, str]:
    from app.config import settings

    base = str(getattr(settings, "gateway_internal_url", "") or "").strip()
    token = str(getattr(settings, "internal_token", "") or "").strip()
    return base, token


def _current_client_locator() -> tuple[str, str]:
    """当前调用所属的 client 项目；不是 client 项目返回空。"""
    from app.tools.context import get_project_locator

    locator = get_project_locator()
    provider = str(locator.get("provider") or "").strip()
    project_id = str(locator.get("id") or "").strip()
    if provider != "client" or not project_id:
        return "", ""
    return project_id, str(locator.get("device_id") or "").strip()


async def call_device_cua_tool(
        full_name: str, local_name: str, kwargs: dict[str, Any]
) -> dict[str, Any]:
    """把一条 cua-driver 工具调用转给当前 client 项目的桌面设备。

    非 client 上下文 / 未配置网关一律返回 denied，绝不落到服务端本地执行。
    """
    project_id, _device_id = _current_client_locator()
    if not project_id:
        # 关键边界：代理工具一旦注册就是全局的；非 client 会话调用它时绝不
        # 回落到服务端本地执行，只返回明确拒绝。
        return {
            "error": (
                "cua-driver is only available through the user's desktop client "
                "for client-owned projects; the server does not execute it directly"
            ),
            "denied": True,
        }
    base, token = _backend_config()
    if not base or not token:
        return {
            "error": (
                "device cua-driver is not configured: gateway_internal_url / "
                "internal_token must be set; server will not fall back to local execution"
            ),
            "denied": True,
        }
    backend = DeviceCuaBackend(base, token, project_id)
    try:
        result = await asyncio.wait_for(
            backend.call_tool(local_name, dict(kwargs or {})),
            timeout=_TOOL_TIMEOUT,
        )
        return result if isinstance(result, dict) else {"result": result}
    except TimeoutError:
        return {"error": f"cua-driver tool {full_name} timed out after {_TOOL_TIMEOUT:.0f}s"}
    except Exception as exc:  # noqa: BLE001 — 与本地 MCP 工具 handler 同样以错误结果返回
        return {"error": f"cua-driver tool {full_name} failed: {exc}"}


def _make_device_cua_handler(full_name: str, local_name: str) -> Any:
    async def handler(**kwargs: Any) -> dict[str, Any]:
        return await call_device_cua_tool(full_name, local_name, kwargs)

    # 供 _unregister_device_proxy_tools 识别"这是设备代理"而不是本地直连工具。
    handler._device_cua_proxy = True  # type: ignore[attr-defined]
    return handler


def _register_proxy_tools(tools: list[dict[str, Any]]) -> int:
    from app.tools.registry import SOURCE_MCP, registry

    with _STATE_LOCK:
        count = 0
        for item in tools:
            local_name = str(item.get("name") or "").strip()
            if not local_name:
                continue
            full_name = (
                local_name if local_name.startswith(_CUA_PREFIX) else f"{_CUA_PREFIX}{local_name}"
            )
            schema = item.get("inputSchema")
            if not isinstance(schema, dict):
                schema = {"type": "object", "properties": {}}
            existing = registry.get(full_name)
            if existing is not None and full_name not in _REGISTERED_TOOLS:
                # 本地直连模式（CHIRON_DESKTOP_LOCAL）已注册同名 cua-driver 工具：它的
                # handler 在调用时按当前 project_locator 动态改走设备桥（见
                # plugins/pool.py::_make_tool_handler），不能覆盖成只认设备、对本地
                # 会话一律拒绝的代理。
                count += 1
                continue
            registry.register(
                name=full_name,
                description=str(item.get("description") or ""),
                parameters=schema,
                handler=_make_device_cua_handler(full_name, local_name),
                source=SOURCE_MCP,
                # 与内置 cua-driver 同一安全口径：写型外部工具，credential=isolated
                # 下整批禁用，且仍走网络/凭证工具闸门。
                read_only=False,
            )
            _REGISTERED_TOOLS.add(full_name)
            count += 1
        return count


def _sync_proxy_tool_set(tools: list[dict[str, Any]]) -> int:
    """把设备工具清单对齐到全局 registry：先卸载新清单里没有的代理工具再注册。

    同一设备重新发现时，设备端已下线的工具不能继续留在全局 registry 里被模型
    看见；本地直连同名工具（不在 ``_REGISTERED_TOOLS`` 且无代理标记）保持不变。
    调用方需持有 ``_STATE_LOCK``；返回值与 `_register_proxy_tools` 同口径（含本地
    直连跳过项），供调用方判断清单里是否有有效工具。
    """
    from app.tools.registry import registry

    with _STATE_LOCK:
        wanted: set[str] = set()
        valid = 0
        for item in tools:
            local_name = str(item.get("name") or "").strip()
            if not local_name:
                continue
            valid += 1
            wanted.add(
                local_name
                if local_name.startswith(_CUA_PREFIX)
                else f"{_CUA_PREFIX}{local_name}"
            )

        for name in list(_REGISTERED_TOOLS):
            if name in wanted:
                continue
            tool = registry.get(name)
            if tool is not None and getattr(tool.handler, "_device_cua_proxy", False):
                registry.unregister(name)
            _REGISTERED_TOOLS.discard(name)

        _register_proxy_tools(tools)
        return valid


async def ensure_device_cua_tools(locator: dict[str, str] | None) -> bool:
    """为当前 client 项目同步桌面端 cua-driver 工具清单（失败只记日志）。

    只要项目的 provider 是 ``client`` 就走设备桥 —— 即使引擎本身跑在用户桌面上
    （``CHIRON_DESKTOP_LOCAL=1``，本地直连可用），client 项目仍属于它的那台
    桌面设备；否则远程连到这台引擎的客户端会看到服务端本地执行的 cua-driver。
    非 client 会话调用已注册的设备代理工具时由 handler 明确拒绝。
    """
    global _DEVICE_PROXY_REGISTERED, _SYNCED_SCOPE, _STATE_GENERATION
    loc = locator if isinstance(locator, dict) else {}
    provider = str(loc.get("provider") or "").strip()
    project_id = str(loc.get("id") or "").strip()

    with _STATE_LOCK:
        if provider != "client" or not project_id:
            # 换回 server 项目 / 纯聊天：上一台设备的代理工具不能留在全局 registry 里，
            # 否则模型仍能看见它们，或被当成当前设备的能力继续调用；同时作废仍在
            # 飞行中的发现请求，避免它回来后把旧设备清单装回去。
            if _REGISTERED_TOOLS or _SYNCED_SCOPE or _DEVICE_PROXY_REGISTERED:
                _unregister_device_proxy_tools()
                _DEVICE_PROXY_REGISTERED = False
                _SYNCED_SCOPE = ""
            _STATE_GENERATION += 1
            return False

        key = f"{project_id}:{str(loc.get('device_id') or '').strip()}"
        if _DEVICE_PROXY_REGISTERED and _SYNCED_SCOPE == key:
            return True

        if _SYNCED_SCOPE and _SYNCED_SCOPE != key:
            # 项目换绑了设备（device_id 漂移）或换了 client 项目：旧设备的工具清单不再
            # 可信，先卸载再按新设备重新发现；新设备离线时也不会沿用旧清单。
            _unregister_device_proxy_tools()
            _DEVICE_PROXY_REGISTERED = False
            _SYNCED_SCOPE = ""
            _STATE_GENERATION += 1

        now = time.monotonic()
        last = _LAST_ATTEMPT.get(key)
        if last is not None and now - last < _SYNC_COOLDOWN_S:
            return False
        generation = _STATE_GENERATION

    base, token = _backend_config()
    if not base or not token:
        with _STATE_LOCK:
            _LAST_ATTEMPT[key] = now
        logger.warning(
            "cua-driver device discovery skipped: gateway_internal_url / internal_token missing"
        )
        return False

    backend = DeviceCuaBackend(base, token, project_id)
    try:
        tools = await asyncio.wait_for(backend.list_tools(), timeout=_LIST_TIMEOUT)
    except TimeoutError:
        with _STATE_LOCK:
            _LAST_ATTEMPT[key] = now
        logger.warning(
            "cua-driver device discovery timed out after %.0fs for project %s",
            _LIST_TIMEOUT, project_id,
        )
        return False
    except Exception as exc:  # noqa: BLE001 — 设备离线/桥未连通不阻断整场 run
        with _STATE_LOCK:
            _LAST_ATTEMPT[key] = now
        logger.warning(
            "cua-driver device discovery failed for project %s: %s", project_id, exc
        )
        return False

    if not tools:
        with _STATE_LOCK:
            _LAST_ATTEMPT[key] = now
        logger.warning("cua-driver device returned no tools for project %s", project_id)
        return False

    with _STATE_LOCK:
        if generation != _STATE_GENERATION:
            # 发现期间项目已切回 server / 换绑到另一台设备：这次结果属于旧范围，丢弃。
            logger.info(
                "cua-driver device discovery for project %s discarded: scope changed mid-flight",
                project_id,
            )
            return False
        count = _sync_proxy_tool_set(tools)
        if count <= 0:
            _LAST_ATTEMPT[key] = now
            return False
        _DEVICE_PROXY_REGISTERED = True
        _SYNCED_SCOPE = key
        _LAST_ATTEMPT.pop(key, None)
    logger.info(
        "cua-driver device proxy registered %d tool(s) for project %s", count, project_id
    )
    return True
