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
import time
from typing import Any

logger = logging.getLogger(__name__)

#: 单条请求上限。Go 侧 tools/list 10s / tools/call 65s，留出网络余量。
_HTTP_TIMEOUT = 70.0
#: 工具 handler 总超时，略高于 Go tools/call 65s。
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
_REGISTERED_TOOLS: set[str] = set()
_LAST_ATTEMPT: dict[str, float] = {}


def reset_device_cua_state() -> None:
    """测试钩子：清空进程级缓存与已注册记录（不卸载 registry 里的工具）。"""
    global _DEVICE_PROXY_REGISTERED
    _DEVICE_PROXY_REGISTERED = False
    _REGISTERED_TOOLS.clear()
    _LAST_ATTEMPT.clear()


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


def _make_device_cua_handler(full_name: str, local_name: str) -> Any:
    async def handler(**kwargs: Any) -> dict[str, Any]:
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
                backend.call_tool(local_name, kwargs),
                timeout=_TOOL_TIMEOUT,
            )
            return result if isinstance(result, dict) else {"result": result}
        except TimeoutError:
            return {"error": f"cua-driver tool {full_name} timed out after {_TOOL_TIMEOUT:.0f}s"}
        except Exception as exc:  # noqa: BLE001 — 与本地 MCP 工具 handler 同样以错误结果返回
            return {"error": f"cua-driver tool {full_name} failed: {exc}"}

    return handler


def _register_proxy_tools(tools: list[dict[str, Any]]) -> int:
    from app.tools.registry import SOURCE_MCP, registry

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


async def ensure_device_cua_tools(locator: dict[str, str] | None) -> bool:
    """为当前 client 项目同步桌面端 cua-driver 工具清单（失败只记日志）。"""
    global _DEVICE_PROXY_REGISTERED
    loc = locator if isinstance(locator, dict) else {}
    provider = str(loc.get("provider") or "").strip()
    project_id = str(loc.get("id") or "").strip()
    if provider != "client" or not project_id:
        return False

    from app.plugins.builtin import cua_driver_direct_allowed

    if cua_driver_direct_allowed():
        # 本地桌面引擎：cua-driver 已由内置插件在用户本机直接装载。
        return False
    if _DEVICE_PROXY_REGISTERED:
        return True

    key = f"{project_id}:{str(loc.get('device_id') or '').strip()}"
    now = time.monotonic()
    last = _LAST_ATTEMPT.get(key)
    if last is not None and now - last < _SYNC_COOLDOWN_S:
        return False

    base, token = _backend_config()
    if not base or not token:
        _LAST_ATTEMPT[key] = now
        logger.warning(
            "cua-driver device discovery skipped: gateway_internal_url / internal_token missing"
        )
        return False

    backend = DeviceCuaBackend(base, token, project_id)
    try:
        tools = await backend.list_tools()
    except Exception as exc:  # noqa: BLE001 — 设备离线/桥未连通不阻断整场 run
        _LAST_ATTEMPT[key] = now
        logger.warning(
            "cua-driver device discovery failed for project %s: %s", project_id, exc
        )
        return False

    if not tools:
        _LAST_ATTEMPT[key] = now
        logger.warning("cua-driver device returned no tools for project %s", project_id)
        return False

    count = _register_proxy_tools(tools)
    if count <= 0:
        _LAST_ATTEMPT[key] = now
        return False
    _DEVICE_PROXY_REGISTERED = True
    _LAST_ATTEMPT.pop(key, None)
    logger.info(
        "cua-driver device proxy registered %d tool(s) for project %s", count, project_id
    )
    return True
