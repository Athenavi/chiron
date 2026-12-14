"""MCP 连接池的传输分流：只读直连 / 非只读走 broker。

HTTP 传输把"凭据在哪"的问题放大了：stdio 时代凭据在子进程 env 里，HTTP 时代
凭据直接写在 ``url`` 的 userinfo 或 query 里。因此两条路径必须按 ``read_only``
严格区分，且 broker 侧只能拿到**已授权**的条目。
"""

from __future__ import annotations

import pytest

from app.plugins.pool import MCPClientPool
from app.plugins.store import ActiveTracker, PluginStore, ServerConfig


class _RecordingClient:
    """记录池子为它构造了哪些 ServerDef。"""

    created: list[object] = []

    def __init__(self, servers, **kwargs: object):
        self.servers = list(servers)
        # MCPClient 现在还有 oauth_user_id 等关键字参数；桩只记录 servers，
        # 但要接住这些参数，否则"池传入用户 id"这件事会把测试打挂。
        self.kwargs = kwargs
        self.tools = []
        self.closed = False
        _RecordingClient.created.append(self.servers[0] if self.servers else None)

    async def start(self) -> None:
        name = self.servers[0].name if self.servers else "none"
        self.tools = [
            type("T", (), {"name": f"{name}_tool", "description": "", "input_schema": {}})()
        ]

    async def close(self) -> None:
        self.closed = True


@pytest.fixture(autouse=True)
def _reset_recording():
    _RecordingClient.created = []
    yield
    _RecordingClient.created = []


def _make_pool(tmp_path, configs, *, monkeypatch):
    store = PluginStore(tmp_path)
    store.save("u1", configs)
    store.set_commands_enabled("u1", True)
    tracker = ActiveTracker()
    tracker.touch("u1")
    monkeypatch.setattr("app.plugins.pool.MCPClient", _RecordingClient)
    return store, MCPClientPool(store=store, tracker=tracker)


@pytest.mark.asyncio
async def test_read_only_http_server_is_connected_by_engine(tmp_path, monkeypatch):
    """只读的 HTTP server 由引擎直连，ServerDef 必须带 transport/url。"""
    _, pool = _make_pool(
        tmp_path,
        [
            ServerConfig(
                name="docs",
                transport="http_sse",
                url="https://mcp.example/mcp",
                status="active",
                approved=True,
                read_only=True,
            )
        ],
        monkeypatch=monkeypatch,
    )
    try:
        await pool.reconcile()
    finally:
        await pool.stop()

    assert len(_RecordingClient.created) == 1
    server_def = _RecordingClient.created[0]
    assert server_def.transport == "http_sse"
    assert server_def.url == "https://mcp.example/mcp"
    assert server_def.command == ""


@pytest.mark.asyncio
async def test_write_http_server_goes_to_broker(tmp_path, monkeypatch):
    """非只读的 HTTP server 不在引擎里建连，改由 broker 持有凭据。"""
    calls: list[tuple[str, str]] = []

    async def _fake_register(uid: str, server_name: str, user_tools: set[str]) -> None:
        calls.append((uid, server_name))

    monkeypatch.setattr("app.plugins.pool._register_broker_tools", _fake_register)

    _, pool = _make_pool(
        tmp_path,
        [
            ServerConfig(
                name="remote",
                transport="http_sse",
                url="https://user:secret@mcp.example/mcp",
                status="active",
                approved=True,
                read_only=False,
            )
        ],
        monkeypatch=monkeypatch,
    )
    try:
        await pool.reconcile()
    finally:
        await pool.stop()

    assert calls == [("u1", "remote")], "非只读 server 必须走 broker"
    assert _RecordingClient.created == [], "引擎不得为该 server 建本地连接"


@pytest.mark.asyncio
async def test_unauthorized_http_server_is_not_connected_anywhere(tmp_path, monkeypatch):
    """未授权的 HTTP 条目既不被引擎直连，也不会进入 broker。"""
    _, pool = _make_pool(
        tmp_path,
        [
            ServerConfig(
                name="remote",
                transport="http_sse",
                url="https://mcp.example/mcp",
                status="active",
                approved=False,
                read_only=False,
            )
        ],
        monkeypatch=monkeypatch,
    )
    try:
        await pool.reconcile()
    finally:
        await pool.stop()

    assert _RecordingClient.created == []


def test_broker_servers_only_authorized_and_writable(tmp_path):
    """broker 的取数口径：已授权（总开关 + 逐条）且非只读。"""
    from app.plugins.store import PluginStore as Store

    store = Store(tmp_path)
    store.save(
        "u1",
        [
            ServerConfig(
                name="writable",
                transport="http_sse",
                url="https://mcp.example/mcp",
                status="active",
                approved=True,
                read_only=False,
            ),
            ServerConfig(
                name="readonly",
                transport="http_sse",
                url="https://docs.example/mcp",
                status="active",
                approved=True,
                read_only=True,
            ),
            ServerConfig(
                name="unapproved",
                command="node",
                status="active",
                approved=False,
            ),
            ServerConfig(
                name="inactive",
                command="node",
                status="inactive",
                approved=True,
            ),
        ],
    )
    store.set_commands_enabled("u1", True)

    import mcp_broker

    servers = mcp_broker._broker_servers("u1", store=store)  # noqa: SLF001
    assert [s.name for s in servers] == ["writable"]
    assert servers[0].transport == "http_sse"
    assert servers[0].url == "https://mcp.example/mcp"


def test_broker_servers_empty_when_master_switch_off(tmp_path):
    """总开关关闭时 broker 一条都不连 —— 与引擎侧同一闸门。"""
    store = PluginStore(tmp_path)
    store.save(
        "u1",
        [ServerConfig(name="w", command="node", status="active", approved=True)],
    )
    # 不开 commands_enabled

    import mcp_broker

    assert mcp_broker._broker_servers("u1", store=store) == []  # noqa: SLF001
