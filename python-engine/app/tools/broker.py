"""Tool Broker 客户端 —— 危险工具（delete / external）的**服务端授权**。

引擎侧的 ToolGuard 与工具执行跑在处理不可信内容的**同一进程**里：判定与执行同处一个信任域。
所以危险工具在真正执行前，必须向服务端的 Broker 要一次授权 —— 服务端按**自己的**策略
（`internal/api/tool_policy.go`）判定级别、决定要不要人工确认与二次校验，并留下审计。

**服务端的判定是权威的**：它可以收紧引擎上报的模式（例如会话选了 yolo，服务端仍要求
"不可逆操作必须确认"），引擎必须照办。

**fail-closed**：Broker 不可用时**拒绝执行**危险工具。这一层存在的意义就是"判定不依赖引擎
自述" —— 它挂掉时按引擎自己的判定放行，等于把这一层抹掉。
"""

from __future__ import annotations

import asyncio
import logging
from typing import Any

logger = logging.getLogger(__name__)

#: 单次授权请求的超时（秒）。危险工具执行前的同步等待，不宜长。
AUTHORIZE_TIMEOUT_SECONDS = 5.0

#: 每个 event loop 的共享连接池上限（总连接数 / 单 host）。
_BROKER_CONNECTION_LIMIT = 64
#: 进程内最多保留的 loop 级 transport 数量；正常只有一个事件循环。
_MAX_TRACKED_LOOPS = 8
#: loop id -> (loop, aiohttp.ClientSession)。只在同一 loop 内复用，不跨 loop。
_SESSIONS: dict[int, tuple[asyncio.AbstractEventLoop, Any]] = {}


def _new_broker_session() -> Any:
    """创建 Broker 专用的 aiohttp 会话。

    - 不保留 Cookie：服务端响应头不能影响后续授权请求；
    - 不读取环境代理：保持原有 ClientSession 默认行为；
    - 超时仍在每个请求上显式传入，连接池只负责复用。
    """
    import aiohttp

    return aiohttp.ClientSession(
        connector=aiohttp.TCPConnector(
            limit=_BROKER_CONNECTION_LIMIT,
            limit_per_host=_BROKER_CONNECTION_LIMIT,
        ),
        timeout=aiohttp.ClientTimeout(total=AUTHORIZE_TIMEOUT_SECONDS),
        cookie_jar=aiohttp.DummyCookieJar(),
        trust_env=False,
    )


def _shared_session_for_loop() -> Any | None:
    """取得当前 event loop 的共享会话；超过跟踪上限时返回 None 走单次会话。

    函数内没有 await，单线程事件循环下检查与创建之间不会与其它任务交错。
    旧 loop 或已关闭会话绝不会被复用。
    """
    loop = asyncio.get_running_loop()
    key = id(loop)
    entry = _SESSIONS.get(key)
    if entry is not None:
        owner, session = entry
        if owner is loop and not session.closed:
            return session
        _SESSIONS.pop(key, None)

    for stale_key, (owner, session) in list(_SESSIONS.items()):
        if owner.is_closed() or session.closed:
            _SESSIONS.pop(stale_key, None)

    if len(_SESSIONS) >= _MAX_TRACKED_LOOPS:
        return None

    session = _new_broker_session()
    _SESSIONS[key] = (loop, session)
    return session


async def aclose_broker_sessions() -> None:
    """关闭当前 event loop 上缓存的 Broker 会话（在应用 shutdown / 测试收尾调用）。"""
    loop = asyncio.get_running_loop()
    for key, (owner, session) in list(_SESSIONS.items()):
        if owner is loop:
            _SESSIONS.pop(key, None)
            if not session.closed:
                await session.close()
        elif owner.is_closed():
            _SESSIONS.pop(key, None)


async def _request_authorization(
        client: Any,
        *,
        base: str,
        token: str,
        payload: dict[str, Any],
) -> dict[str, Any]:
    import aiohttp

    async with client.post(
            f"{base}/v1/internal/tool-authorize",
            json=payload,
            headers={"X-Internal-Token": token},
            timeout=aiohttp.ClientTimeout(total=AUTHORIZE_TIMEOUT_SECONDS),
    ) as resp:
        if resp.status != 200:
            # 带上响应体：只报 "HTTP 400" 时运维无从下手。
            detail = (await resp.text())[:500]
            raise RuntimeError(f"tool broker HTTP {resp.status}: {detail}".rstrip(": "))
        data = await resp.json()

    # 网关的统一外壳 {"success": true, "data": {...}}
    body = data.get("data") if isinstance(data, dict) and "data" in data else data
    if not isinstance(body, dict) or "allowed" not in body:
        raise RuntimeError("tool broker returned an unexpected payload")
    return body


async def authorize(
    tool_name: str,
    args: dict[str, Any] | None,
    *,
    tenant_id: int,
    user_id: str,
    session_id: str,
    tool_call_id: str,
    tools_mode: str,
    plan_phase: str = "",
    plan_epoch: int = 0,
) -> dict[str, Any]:
    """向服务端 Broker 请求授权。

    返回服务端的判定：``{allowed, level, requires_user_approval, requires_second_check,
    rollback, enforced, reason}``。

    ``plan_phase`` / ``plan_epoch`` 是本回合**持有的**计划凭据（P3）。引擎只上报自己
    拿到的值 —— 它不知道最新 epoch，也不该去读存储。是否 stale 由服务端比对，
    因为判定权在 host（与 P2 的 plan 门同一口径）。

    **不吞异常**：网络失败、非 200、载荷异常一律抛出，由调用方 fail-closed（拒绝执行）。
    """
    from app.config import settings

    base = (settings.gateway_internal_url or "").rstrip("/")
    token = settings.internal_token or ""
    if not base or not token:
        raise RuntimeError("tool broker not configured (gateway_internal_url / internal_token)")

    payload = {
        # **必须是字符串**：Go 侧 `toolAuthorizeRequest.TenantID` 是 `string`（与
        # `internal/api/tenant.go: tenantStr` 的仓内契约一致）。发 JSON number 会让
        # `json.Decode` 直接失败 ⇒ 400 ⇒ 引擎 fail-closed 拒绝执行所有危险工具，
        # 报错还只是"HTTP 400"，看不出是类型问题。
        "tenant_id": str(tenant_id),
        "user_id": user_id,
        "session_id": session_id,
        "tool_call_id": tool_call_id,
        "tool_name": tool_name,
        "arguments": args or {},
        "tools_mode": tools_mode,
        # 计划凭据：服务端据此判 stale epoch（P3）。空值/0 表示"本回合没有已批准的计划"，
        # 服务端只在 executing 阶段校验，其余阶段忽略。
        "plan_phase": plan_phase,
        "plan_epoch": plan_epoch,
    }
    shared = _shared_session_for_loop()
    if shared is not None:
        return await _request_authorization(
            shared,
            base=base,
            token=token,
            payload=payload,
        )

    # 超过 loop 跟踪上限时退回单次会话，保持有界且不共享任何状态。
    single = _new_broker_session()
    try:
        return await _request_authorization(
            single,
            base=base,
            token=token,
            payload=payload,
        )
    finally:
        await single.close()
