"""EG-1：协作式 loopback 出网代理的行为与安全边界。

只覆盖“守规矩客户端走代理”这一协作式约束；直接 socket 连接不受此代理限制，
因此这里的断言不能被解读成强制网络隔离。
"""

from __future__ import annotations

import asyncio
import base64
import socket

import pytest

from app.isolation_policy import NETWORK_ENV_KEY, NetworkPolicy, set_policy_context
from app.tools.context import set_tool_context
from app.tools.egress import proxy as proxy_mod
from app.tools.egress.proxy import (
    EGRESS_ALLOW_ENV,
    EGRESS_DENY_ENV,
    EgressProxy,
    HostPolicy,
    offline_egress_session,
)
from app.tools.sandbox import _PROXY_ENV_KEYS, sandboxed_env


@pytest.fixture(autouse=True)
def _isolate_egress_context(tmp_path, monkeypatch):
    workspace = tmp_path / "workspace"
    workspace.mkdir()
    monkeypatch.setenv("SANDBOX_ROOT", str(tmp_path / "sandbox"))
    monkeypatch.delenv(EGRESS_ALLOW_ENV, raising=False)
    monkeypatch.delenv(EGRESS_DENY_ENV, raising=False)
    for key in (NETWORK_ENV_KEY, *_PROXY_ENV_KEYS):
        monkeypatch.delenv(key, raising=False)
    set_policy_context(None)
    set_tool_context(
        project_root="",
        shadow_root=str(workspace),
        workspace_mode="shadow",
        isolation=None,
    )
    yield
    set_policy_context(None)
    set_tool_context(project_root="", shadow_root="", workspace_mode="none", isolation=None)


async def _local_http_server(body: bytes = b"ok", seen: list[bytes] | None = None):
    async def handle(reader: asyncio.StreamReader, writer: asyncio.StreamWriter) -> None:
        try:
            raw = await reader.readuntil(b"\r\n\r\n")
            if seen is not None:
                seen.append(raw)
            writer.write(
                b"HTTP/1.1 200 OK\r\nContent-Length: "
                + str(len(body)).encode("ascii")
                + b"\r\nConnection: close\r\n\r\n"
                + body
            )
            await writer.drain()
        finally:
            writer.close()

    server = await asyncio.start_server(handle, "127.0.0.1", 0)
    port = int(server.sockets[0].getsockname()[1])
    return server, port


async def _local_echo_server():
    async def handle(reader: asyncio.StreamReader, writer: asyncio.StreamWriter) -> None:
        try:
            while True:
                data = await reader.read(4096)
                if not data:
                    break
                writer.write(data)
                await writer.drain()
        finally:
            writer.close()

    server = await asyncio.start_server(handle, "127.0.0.1", 0)
    port = int(server.sockets[0].getsockname()[1])
    return server, port


def _basic(token: str) -> str:
    return "Basic " + base64.b64encode(f"{token}:".encode()).decode()


async def _proxy_request(
        port: int,
        target: str,
        *,
        method: str = "GET",
        token: str | None = None,
        host: str = "target.invalid",
) -> bytes:
    reader, writer = await asyncio.open_connection("127.0.0.1", port)
    try:
        lines = [f"{method} {target} HTTP/1.1", f"Host: {host}", "Connection: close"]
        if token is not None:
            lines.append(f"Proxy-Authorization: {_basic(token)}")
        writer.write(("\r\n".join(lines) + "\r\n\r\n").encode("latin-1"))
        await writer.drain()
        return await reader.read()
    finally:
        writer.close()


def test_host_policy_wildcards_deny_priority_and_default_deny() -> None:
    policy = HostPolicy.from_lists(
        ["*.example.org", "api.example.org", "pypi.org"],
        ["secret.example.org"],
    )
    assert policy.permits("pypi.org")
    assert policy.permits("files.example.org")
    assert policy.permits("a.b.example.org")
    assert not policy.permits("secret.example.org")
    assert not policy.permits("example.org")
    assert not policy.permits("evilpypi.org")
    assert not HostPolicy.from_lists().permits("pypi.org")
    assert not HostPolicy.from_lists(["*.example.org"]).permits("")


async def test_missing_or_invalid_token_is_rejected_before_resolution(monkeypatch) -> None:
    async def fail_resolve(host: str, port: int):
        raise AssertionError("resolver must not run before token auth")

    monkeypatch.setattr(proxy_mod, "_resolve_host_addresses", fail_resolve)
    async with EgressProxy(policy=HostPolicy.from_lists(["allowed.example"], [])) as proxy:
        missing = (await _proxy_request(proxy.port, "http://allowed.example/")).lower()
        assert b"407 proxy authentication required" in missing
        assert b"x-proxy-error: missing-token" in missing

        invalid = (
            await _proxy_request(
                proxy.port,
                "http://allowed.example/",
                token="wrong-token",
            )
        ).lower()
        assert b"407 proxy authentication required" in invalid
        assert b"x-proxy-error: invalid-token" in invalid


async def test_disallowed_host_is_rejected_with_allowlist_header_before_resolution(monkeypatch) -> None:
    async def fail_resolve(host: str, port: int):
        raise AssertionError("resolver must not run for a host outside allowlist")

    monkeypatch.setattr(proxy_mod, "_resolve_host_addresses", fail_resolve)
    async with EgressProxy(policy=HostPolicy.from_lists(["allowed.example"], ["denied.allowed.example"])) as proxy:
        raw = await _proxy_request(
            proxy.port,
            "http://denied.allowed.example/",
            token=proxy.token,
        )
    lower = raw.lower()
    assert b"403 forbidden" in lower
    assert b"x-proxy-error: blocked-by-allowlist" in lower


async def test_loopback_target_is_rejected_by_ssrf_address_check_before_connect() -> None:
    """本机代理自身不得被当作 SSRF 跳板：允许目标主机名也仍要过 `_is_blocked`。"""
    async with EgressProxy(policy=HostPolicy.from_lists(["127.0.0.1"], [])) as proxy:
        raw = await _proxy_request(
            proxy.port,
            "http://127.0.0.1:9/",
            token=proxy.token,
        )
    lower = raw.lower()
    assert b"403 forbidden" in lower
    assert b"x-proxy-error: blocked-by-allowlist" in lower


async def test_absolute_http_forwarding_uses_upstream(monkeypatch) -> None:
    seen: list[bytes] = []
    upstream, upstream_port = await _local_http_server(b"hello-through-proxy", seen)

    async def fake_resolve(host: str, port: int):
        assert host == "allowed.example"
        assert port == upstream_port
        return [(socket.AF_INET, "127.0.0.1")]

    monkeypatch.setattr(proxy_mod, "_resolve_host_addresses", fake_resolve)
    monkeypatch.setattr(proxy_mod, "_address_is_blocked", lambda ip: False)
    try:
        async with EgressProxy(policy=HostPolicy.from_lists(["allowed.example"], [])) as proxy:
            raw = await _proxy_request(
                proxy.port,
                f"http://allowed.example:{upstream_port}/path?q=1",
                token=proxy.token,
            )
            assert b"200 OK" in raw
            assert raw.endswith(b"hello-through-proxy")
            assert seen, "upstream did not receive request"
            assert seen[0].startswith(b"GET /path?q=1 HTTP/1.1\r\n")
    finally:
        upstream.close()
        await upstream.wait_closed()


async def test_connect_tunnel_uses_upstream(monkeypatch) -> None:
    upstream, upstream_port = await _local_echo_server()

    async def fake_resolve(host: str, port: int):
        assert host == "tunnel.example"
        assert port == upstream_port
        return [(socket.AF_INET, "127.0.0.1")]

    monkeypatch.setattr(proxy_mod, "_resolve_host_addresses", fake_resolve)
    monkeypatch.setattr(proxy_mod, "_address_is_blocked", lambda ip: False)
    try:
        async with EgressProxy(policy=HostPolicy.from_lists(["tunnel.example"], [])) as proxy:
            reader, writer = await asyncio.open_connection("127.0.0.1", proxy.port)
            try:
                writer.write(
                    (
                        f"CONNECT tunnel.example:{upstream_port} HTTP/1.1\r\n"
                        f"Host: tunnel.example:{upstream_port}\r\n"
                        f"Proxy-Authorization: {_basic(proxy.token)}\r\n\r\n"
                    ).encode("latin-1")
                )
                await writer.drain()
                head = await reader.readuntil(b"\r\n\r\n")
                assert b"200 Connection Established" in head
                writer.write(b"ping")
                await writer.drain()
                assert await reader.readexactly(4) == b"ping"
            finally:
                writer.close()
                await writer.wait_closed()
    finally:
        upstream.close()
        await upstream.wait_closed()


async def test_default_policy_never_injects_proxy_env(tmp_path, monkeypatch) -> None:
    set_policy_context({"network": "default"})
    async with offline_egress_session() as proxy:
        assert proxy is None
        env = sandboxed_env()
    assert env[NETWORK_ENV_KEY] == NetworkPolicy.DEFAULT.value
    for key in ("HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY", "NO_PROXY"):
        assert key not in env


async def test_offline_session_injects_tokenized_proxy_and_cleans_up(monkeypatch) -> None:
    monkeypatch.setenv(EGRESS_ALLOW_ENV, "*.example.com")
    set_policy_context({"network": "offline"})
    async with offline_egress_session() as proxy:
        assert proxy is not None
        env = sandboxed_env()
        assert env["HTTP_PROXY"] == env["HTTPS_PROXY"] == env["ALL_PROXY"] == proxy.url
        assert env["HTTP_PROXY"].startswith(f"http://{proxy.token}@127.0.0.1:")
        assert env["NO_PROXY"] == "localhost,127.0.0.1"
        assert env[NETWORK_ENV_KEY] == NetworkPolicy.OFFLINE.value
        proxy_token = proxy.token

    after = sandboxed_env()
    for key in ("HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY", "NO_PROXY"):
        assert key not in after
    assert proxy_token not in after.get("HTTP_PROXY", "")


async def test_run_in_sandbox_uses_fresh_proxy_token_per_command(monkeypatch) -> None:
    import app.tools.sandbox as sandbox_mod

    observed: list[dict[str, str]] = []

    async def fake_impl(command: str, timeout: int = 120) -> dict[str, object]:
        observed.append(sandboxed_env())
        return {"exit_code": 0, "stdout": "", "stderr": ""}

    monkeypatch.setattr(sandbox_mod, "_run_in_sandbox_impl", fake_impl)
    monkeypatch.setenv(EGRESS_ALLOW_ENV, "example.com")
    set_policy_context({"network": "offline"})

    await sandbox_mod.run_in_sandbox("echo one")
    await sandbox_mod.run_in_sandbox("echo two")
    assert len(observed) == 2
    first = observed[0]["HTTP_PROXY"]
    second = observed[1]["HTTP_PROXY"]
    assert first.startswith("http://") and second.startswith("http://")
    assert first != second


async def test_git_environment_keeps_proxy_variables(monkeypatch) -> None:
    from app.tools.git_tools import _git_environment

    monkeypatch.setenv(EGRESS_ALLOW_ENV, "example.com")
    set_policy_context({"network": "offline"})
    async with offline_egress_session() as proxy:
        assert proxy is not None
        env = _git_environment()
        assert env["HTTP_PROXY"] == proxy.url
        assert env["HTTPS_PROXY"] == proxy.url
        assert env["NO_PROXY"] == "localhost,127.0.0.1"
