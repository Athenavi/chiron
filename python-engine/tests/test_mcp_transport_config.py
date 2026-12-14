"""MCP 传输配置面：ServerConfig / PluginStore / 池子适配。

覆盖三条容易做错的语义：

1. ``transport`` 空串必须归一化为 ``stdio``（历史配置无该字段，不能失效）；
2. ``http_sse`` 条目没有 ``command``，**不能**因此被 ``load`` 静默丢弃；
3. ``transport`` / ``url`` 必须进入配置指纹与 ``ServerDef`` —— 否则不同端点
   会共享同一条连接、或引擎仍按 stdio 去拉起空命令。
"""

from __future__ import annotations

import json

import pytest

from app.plugins.pool import _fingerprint, _server_to_def
from app.plugins.store import PluginStore, ServerConfig


def test_transport_defaults_to_stdio() -> None:
    assert ServerConfig(name="a", command="node").transport == "stdio"
    assert ServerConfig(name="a", command="node", transport="").transport == "stdio"
    assert ServerConfig(name="a", command="node", transport="   ").transport == "stdio"


def test_transport_is_stripped() -> None:
    assert ServerConfig(name="a", transport=" http_sse ").transport == "http_sse"


def test_load_parses_transport_and_url(tmp_path) -> None:
    store = PluginStore(tmp_path)
    path = tmp_path / "u1" / "plugins.json"
    path.parent.mkdir(parents=True)
    path.write_text(
        json.dumps(
            {
                "mcp_servers": [
                    {
                        "name": "remote",
                        "transport": "http_sse",
                        "url": "https://mcp.example/mcp",
                        "approved": True,
                        "read_only": True,
                    },
                    # 历史条目：无 transport / 无 url，只有 command。
                    {"name": "legacy", "command": "node", "args": ["server.js"]},
                ]
            }
        ),
        encoding="utf-8",
    )

    servers = {s.name: s for s in store.load("u1")}
    assert set(servers) == {"remote", "legacy"}, "http_sse 条目不能因缺 command 被丢弃"

    remote = servers["remote"]
    assert remote.transport == "http_sse"
    assert remote.url == "https://mcp.example/mcp"
    assert remote.command == ""
    assert remote.read_only is True

    legacy = servers["legacy"]
    assert legacy.transport == "stdio"
    assert legacy.url == ""
    assert legacy.command == "node"


def test_save_roundtrip_keeps_transport_and_url(tmp_path) -> None:
    store = PluginStore(tmp_path)
    original = ServerConfig(
        name="remote",
        transport="http_sse",
        url="https://mcp.example/mcp",
        approved=True,
    )
    store.save("u1", [original])

    # save 写的是 __dict__：字段名必须与 Go 的 plugins.json 对齐（transport/url）。
    raw = json.loads((tmp_path / "u1" / "plugins.json").read_text(encoding="utf-8"))
    entry = raw["mcp_servers"][0]
    assert entry["transport"] == "http_sse"
    assert entry["url"] == "https://mcp.example/mcp"

    reloaded = store.load("u1")[0]
    assert reloaded.transport == "http_sse"
    assert reloaded.url == "https://mcp.example/mcp"


def test_signature_tracks_transport_and_url(tmp_path) -> None:
    store = PluginStore(tmp_path)
    store.save("u1", [ServerConfig(name="a", command="node")])
    base = store.signature("u1")

    store.save("u1", [ServerConfig(name="a", transport="http_sse", url="https://x/mcp")])
    assert store.signature("u1") != base, "改变传输方式必须触发重连"

    http_base = store.signature("u1")
    store.save("u1", [ServerConfig(name="a", transport="http_sse", url="https://y/mcp")])
    assert store.signature("u1") != http_base, "改变端点必须触发重连"


def test_server_to_def_passes_transport_and_url() -> None:
    server_def = _server_to_def(
        ServerConfig(
            name="remote",
            transport="http_sse",
            url="https://mcp.example/mcp",
            read_only=True,
        )
    )
    assert server_def.transport == "http_sse"
    assert server_def.url == "https://mcp.example/mcp"
    assert server_def.read_only is True
    # http 传输没有命令，不能因此报错或塞入占位命令。
    assert server_def.command == ""


def test_server_to_def_defaults_to_stdio() -> None:
    server_def = _server_to_def(ServerConfig(name="local", command="node"))
    assert server_def.transport == "stdio"
    assert server_def.url == ""


def test_fingerprint_separates_endpoints() -> None:
    a = _fingerprint(ServerConfig(name="a", transport="http_sse", url="https://a/mcp"))
    b = _fingerprint(ServerConfig(name="a", transport="http_sse", url="https://b/mcp"))
    assert a != b, "不同端点不能共享同一条连接"

    # 相同配置（无论 transport 是否显式写出）指纹一致。
    assert _fingerprint(ServerConfig(name="a", command="node")) == _fingerprint(
        ServerConfig(name="a", command="node", transport="stdio")
    )


def test_active_servers_includes_approved_http(tmp_path) -> None:
    store = PluginStore(tmp_path)
    store.save(
        "u1",
        [
            ServerConfig(
                name="remote",
                transport="http_sse",
                url="https://mcp.example/mcp",
                approved=True,
            )
        ],
    )
    store.set_commands_enabled("u1", True)

    active = store.active_servers("u1")
    assert [s.name for s in active] == ["remote"]
    assert active[0].transport == "http_sse"


def test_unknown_transport_reaches_client_as_is() -> None:
    """归一化只处理空串：未知值不在这里猜，交给客户端明确报错。"""
    server_def = _server_to_def(ServerConfig(name="a", transport="websocket"))
    assert server_def.transport == "websocket"

    # 先过连接守卫，才能走到传输分流；那里对未知传输是显式拒绝，
    # 而不是静默退回 stdio。role="broker" 免掉 read_only 守卫。
    import asyncio

    from app.mcp.client import MCPClient

    async def _connect() -> None:
        client = MCPClient([server_def], role="broker")
        try:
            await client.start()
        finally:
            await client.close()

    with pytest.raises(ValueError, match="Unsupported MCP transport"):
        asyncio.run(_connect())
