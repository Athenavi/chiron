"""Tool Broker 客户端连接复用与 fail-closed 行为。"""

from __future__ import annotations

import asyncio
from dataclasses import dataclass, field
from typing import Any

import pytest
from aiohttp import web
from aiohttp.test_utils import TestServer

from app.tools import broker


@dataclass
class BrokerProbe:
    payloads: list[dict[str, Any]] = field(default_factory=list)
    cookies: list[str | None] = field(default_factory=list)
    ports: list[int] = field(default_factory=list)
    base_url: str = ""
    status: int = 200
    body: dict[str, Any] = field(default_factory=lambda: {"allowed": True})


@pytest.fixture
async def broker_probe(monkeypatch: pytest.MonkeyPatch):
    probe = BrokerProbe()

    async def handler(request: web.Request) -> web.Response:
        probe.payloads.append(await request.json())
        probe.cookies.append(request.headers.get("Cookie"))
        transport = request.transport
        if transport is not None:
            probe.ports.append(int(transport.get_extra_info("peername")[1]))
        if probe.status != 200:
            return web.Response(status=probe.status, text="broker rejected request")
        response = web.json_response({"success": True, "data": probe.body})
        # 如果客户端保留 Cookie，第二次请求会回传它；DummyCookieJar 必须阻止这一点。
        response.set_cookie("broker_must_not_persist", "1")
        return response

    app = web.Application()
    app.router.add_post("/v1/internal/tool-authorize", handler)
    server = TestServer(app)
    await server.start_server()
    probe.base_url = str(server.make_url("")).rstrip("/")

    from app.config import settings

    monkeypatch.setattr(settings, "gateway_internal_url", probe.base_url)
    monkeypatch.setattr(settings, "internal_token", "test-internal-token")
    await broker.aclose_broker_sessions()
    try:
        yield probe
    finally:
        await broker.aclose_broker_sessions()
        await server.close()


async def _authorize(call_id: str = "call-1", *, tool: str = "shell_exec") -> dict[str, Any]:
    return await broker.authorize(
        tool,
        {"command": "git status"},
        tenant_id=7,
        user_id="user-1",
        session_id="session-1",
        tool_call_id=call_id,
        tools_mode="yolo",
        plan_phase="executing",
        plan_epoch=3,
    )


async def test_authorize_reuses_session_and_connection(broker_probe: BrokerProbe) -> None:
    first = await _authorize("call-1")
    second = await _authorize("call-2")

    assert first == {"allowed": True}
    assert second == {"allowed": True}
    assert len(broker_probe.payloads) == 2
    assert broker_probe.payloads[0] == {
        "tenant_id": "7",
        "user_id": "user-1",
        "session_id": "session-1",
        "tool_call_id": "call-1",
        "tool_name": "shell_exec",
        "arguments": {"command": "git status"},
        "tools_mode": "yolo",
        "plan_phase": "executing",
        "plan_epoch": 3,
    }
    # 同一 loop 内共享 ClientSession 及底层 keep-alive 连接。
    assert len(broker._SESSIONS) == 1
    assert len(broker_probe.ports) == 2
    assert broker_probe.ports[0] == broker_probe.ports[1]
    # 服务端 Set-Cookie 不能跨请求残留。
    assert broker_probe.cookies == [None, None]


async def test_concurrent_authorizations_do_not_cross_talk(broker_probe: BrokerProbe) -> None:
    probe = broker_probe
    original_payloads = probe.payloads

    async def delayed_handler(request: web.Request) -> web.Response:
        body = await request.json()
        await asyncio.sleep(0.005 if body["tool_call_id"].endswith("even") else 0.001)
        original_payloads.append(body)
        return web.json_response({"data": {"allowed": True, "call": body["tool_call_id"]}})

    # 用独立 server 直接验证并发响应匹配，不改动主 fixture 的 server。
    app = web.Application()
    app.router.add_post("/v1/internal/tool-authorize", delayed_handler)
    server = TestServer(app)
    await server.start_server()
    await broker.aclose_broker_sessions()
    from app.config import settings

    old_base = settings.gateway_internal_url
    settings.gateway_internal_url = str(server.make_url("")).rstrip("/")
    try:
        results = await asyncio.gather(
            *[_authorize(f"call-{i}-{'even' if i % 2 == 0 else 'odd'}") for i in range(24)]
        )
    finally:
        settings.gateway_internal_url = old_base
        await broker.aclose_broker_sessions()
        await server.close()

    assert [item["call"] for item in results] == [
        f"call-{i}-{'even' if i % 2 == 0 else 'odd'}" for i in range(24)
    ]
    assert len(original_payloads) == 24


async def test_http_error_is_fail_closed_and_session_can_be_reused(
        broker_probe: BrokerProbe,
) -> None:
    broker_probe.status = 400
    with pytest.raises(RuntimeError, match="tool broker HTTP 400: broker rejected request"):
        await _authorize()

    broker_probe.status = 200
    assert await _authorize("call-2") == {"allowed": True}
    assert len(broker_probe.payloads) == 2
    assert len(broker._SESSIONS) == 1


async def test_unexpected_payload_is_rejected(broker_probe: BrokerProbe) -> None:
    broker_probe.body = {"level": "write"}
    with pytest.raises(RuntimeError, match="unexpected payload"):
        await _authorize()


async def test_missing_configuration_is_fail_closed(monkeypatch: pytest.MonkeyPatch) -> None:
    from app.config import settings

    monkeypatch.setattr(settings, "gateway_internal_url", "")
    monkeypatch.setattr(settings, "internal_token", "test-internal-token")
    with pytest.raises(RuntimeError, match="tool broker not configured"):
        await _authorize()
