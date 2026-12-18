"""协作式出网代理（EG-1）。

只面向 ``network=offline`` 的 shell 命令：每个 ``shell_exec`` 起一个独立的
loopback HTTP 代理并生成随机 token，客户端凭 ``Proxy-Authorization`` 才能使用。

边界（必须在界面/文档里照实描述，不能说成强制隔离）：

* 只约束**守规矩**的 HTTP 客户端（读取代理环境变量的 pip/npm/curl/git/httpx）；
  命令直接 ``socket.connect()`` 仍绕得过去，这是协作式而非强制边界。
* 默认拒绝：allow 列表为空时拒绝所有目标（fail-closed）；deny 优先于 allow。
* 目标主机名先按 allow/deny 模式（支持 ``*.example.com``）判定，再解析全部地址，
  任一地址被 :func:`app.tools.ssrf._is_blocked` 判为 loopback/链路本地/元数据等
  即拒绝，避免把本机代理当成 SSRF 跳板。
* 监听地址固定为 ``127.0.0.1:0``；无 token 或 token 不匹配一律 407。
"""

from __future__ import annotations

import asyncio
import base64
import contextvars
import fnmatch
import hmac
import ipaddress
import logging
import os
import secrets
import socket
from collections.abc import AsyncIterator, Sequence
from contextlib import asynccontextmanager, suppress
from dataclasses import dataclass
from typing import Any
from urllib.parse import urlsplit

from app.tools import ssrf

logger = logging.getLogger(__name__)

#: 静态 allow/deny 列表的环境变量名（逗号或换行分隔）；也可通过工具上下文
#: ``egress_allow`` / ``egress_deny`` 覆盖（列表或字符串）。
EGRESS_ALLOW_ENV = "CHIRON_EGRESS_ALLOW"
EGRESS_DENY_ENV = "CHIRON_EGRESS_DENY"

_NO_PROXY_VALUE = "localhost,127.0.0.1"
_STREAM_LIMIT = 64 * 1024
_MAX_REQUEST_BODY = 64 * 1024 * 1024

_active_egress_env: contextvars.ContextVar[dict[str, str] | None] = contextvars.ContextVar(
    "chiron_offline_egress_env", default=None
)


def _normalize_host(host: str) -> str:
    value = str(host or "").strip().lower()
    if value.startswith("[") and value.endswith("]"):
        value = value[1:-1]
    value = value.rstrip(".")
    if not value:
        return ""
    if value.isascii():
        return value
    try:
        return value.encode("idna").decode("ascii")
    except UnicodeError:
        return value


def _split_patterns(raw: Any) -> tuple[str, ...]:
    if raw is None:
        items: list[str] = []
    elif isinstance(raw, str):
        items = raw.replace("\r", "\n").replace("\n", ",").split(",")
    elif isinstance(raw, (list, tuple, set, frozenset)):
        items = [str(item) for item in raw]
    else:
        items = []
    patterns: list[str] = []
    for item in items:
        pattern = _normalize_host(item)
        if pattern and pattern not in patterns:
            patterns.append(pattern)
    return tuple(patterns)


def _host_matches(host: str, pattern: str) -> bool:
    if pattern.startswith("*."):
        suffix = pattern[1:]
        return host.endswith(suffix) and len(host) > len(suffix)
    if "*" in pattern or "?" in pattern or "[" in pattern:
        return fnmatch.fnmatchcase(host, pattern)
    return host == pattern


@dataclass(frozen=True)
class HostPolicy:
    """静态 allow/deny 主机模式列表；deny 优先，allow 为空即拒绝全部。"""

    allow: tuple[str, ...] = ()
    deny: tuple[str, ...] = ()

    @classmethod
    def from_lists(
            cls, allow: Sequence[str] | str | None = None, deny: Sequence[str] | str | None = None
    ) -> HostPolicy:
        return cls(allow=_split_patterns(allow), deny=_split_patterns(deny))

    def permits(self, host: str) -> bool:
        normalized = _normalize_host(host)
        if not normalized:
            return False
        if any(_host_matches(normalized, pattern) for pattern in self.deny):
            return False
        return any(_host_matches(normalized, pattern) for pattern in self.allow)


def configured_host_policy() -> HostPolicy:
    """读取当前生效的静态 allow/deny 列表（工具上下文优先，其次环境变量）。"""
    from app.tools.context import get_tool_context

    raw_allow = get_tool_context("egress_allow")
    if raw_allow is None:
        raw_allow = os.environ.get(EGRESS_ALLOW_ENV, "")
    raw_deny = get_tool_context("egress_deny")
    if raw_deny is None:
        raw_deny = os.environ.get(EGRESS_DENY_ENV, "")
    return HostPolicy.from_lists(raw_allow, raw_deny)


def egress_env_overrides() -> dict[str, str]:
    """仅当当前上下文处于 ``offline_egress_session`` 时返回带 token 的代理变量。

    未进入会话（包括 ``network=default``）恒为空字典，保证 default 行为逐字节不变。
    """
    active = _active_egress_env.get()
    return dict(active) if active else {}


class _ProxyError(Exception):
    def __init__(
            self,
            status: int,
            reason: str,
            code: str,
            extra_headers: tuple[tuple[str, str], ...] = (),
    ) -> None:
        super().__init__(code)
        self.status = status
        self.reason = reason
        self.code = code
        self.extra_headers = extra_headers


@dataclass(slots=True)
class _Request:
    method: str
    target: str
    version: str
    headers: list[tuple[str, str]]

    def get(self, name: str) -> str | None:
        lowered = name.lower()
        for key, value in self.headers:
            if key.lower() == lowered:
                return value
        return None


def _parse_authority(authority: str, default_port: int) -> tuple[str, int]:
    value = authority.strip()
    if not value:
        raise ValueError("empty authority")
    if value.startswith("["):
        end = value.find("]")
        if end < 0:
            raise ValueError("unterminated IPv6 literal")
        host = value[1:end]
        rest = value[end + 1:]
        if not rest:
            port_text: str | None = None
        elif rest.startswith(":"):
            port_text = rest[1:]
        else:
            raise ValueError("invalid authority suffix")
    else:
        if value.count(":") > 1:
            raise ValueError("unbracketed IPv6 literal")
        if ":" in value:
            host, port_text = value.rsplit(":", 1)
        else:
            host, port_text = value, None
    if not host:
        raise ValueError("empty host")
    if port_text is None or port_text == "":
        port = default_port
    else:
        if not port_text.isdigit():
            raise ValueError("invalid port")
        port = int(port_text)
    if not (1 <= port <= 65535):
        raise ValueError("port out of range")
    return host, port


def _authorization_matches(raw: str | None, token: str) -> tuple[bool, bool]:
    """返回 (是否携带凭据, 是否匹配)。"""
    if not raw or not raw.strip():
        return False, False
    scheme, _, credentials = raw.strip().partition(" ")
    scheme = scheme.lower()
    credentials = credentials.strip()
    if scheme == "basic":
        try:
            decoded = base64.b64decode(credentials, validate=True).decode("utf-8")
        except (ValueError, UnicodeError):
            return True, False
        username = decoded.split(":", 1)[0] if ":" in decoded else decoded
        return True, hmac.compare_digest(username, token)
    if scheme == "bearer":
        return True, hmac.compare_digest(credentials, token)
    return True, False


async def _read_request(reader: asyncio.StreamReader) -> _Request | None:
    try:
        raw = await reader.readuntil(b"\r\n\r\n")
    except asyncio.IncompleteReadError as exc:
        if not exc.partial:
            return None
        raise _ProxyError(400, "Bad Request", "invalid-request") from exc
    except asyncio.LimitOverrunError as exc:
        raise _ProxyError(431, "Request Header Fields Too Large", "headers-too-large") from exc
    lines = raw.decode("latin-1").split("\r\n")
    parts = lines[0].split(" ")
    if len(parts) != 3 or not parts[2].startswith("HTTP/"):
        raise _ProxyError(400, "Bad Request", "invalid-request")
    headers: list[tuple[str, str]] = []
    for line in lines[1:]:
        if not line:
            continue
        if ":" not in line:
            raise _ProxyError(400, "Bad Request", "invalid-request")
        name, value = line.split(":", 1)
        name = name.strip()
        if not name:
            raise _ProxyError(400, "Bad Request", "invalid-request")
        headers.append((name, value.strip()))
    return _Request(parts[0], parts[1], parts[2], headers)


async def _send_error(writer: asyncio.StreamWriter, err: _ProxyError) -> None:
    body = f"{err.code}\n".encode("ascii")
    lines = [
        f"HTTP/1.1 {err.status} {err.reason}",
        "Content-Type: text/plain; charset=utf-8",
        f"Content-Length: {len(body)}",
        f"X-Proxy-Error: {err.code}",
        "Connection: close",
    ]
    lines.extend(f"{key}: {value}" for key, value in err.extra_headers)
    try:
        writer.write(("\r\n".join(lines) + "\r\n\r\n").encode("latin-1") + body)
        await writer.drain()
    except (ConnectionError, OSError):
        pass


async def _resolve_host_addresses(host: str, port: int) -> list[tuple[int, str]]:
    loop = asyncio.get_running_loop()
    infos = await loop.getaddrinfo(host, port, type=socket.SOCK_STREAM)
    resolved: list[tuple[int, str]] = []
    seen: set[tuple[int, str]] = set()
    for family, _socktype, _proto, _canonname, sockaddr in infos:
        address = str(sockaddr[0])
        key = (family, address)
        if key not in seen:
            seen.add(key)
            resolved.append(key)
    return resolved


def _address_is_blocked(ip: ipaddress.IPv4Address | ipaddress.IPv6Address) -> bool:
    return ssrf._is_blocked(ip)


async def _validated_addresses(host: str, port: int) -> list[tuple[int, str]]:
    try:
        resolved = await _resolve_host_addresses(host, port)
    except OSError as exc:
        raise _ProxyError(502, "Bad Gateway", "upstream-unresolvable") from exc
    if not resolved:
        raise _ProxyError(502, "Bad Gateway", "upstream-unresolvable")
    safe: list[tuple[int, str]] = []
    for family, address in resolved:
        try:
            ip = ipaddress.ip_address(address.split("%", 1)[0])
        except ValueError as exc:
            raise _ProxyError(403, "Forbidden", "blocked-by-allowlist") from exc
        if _address_is_blocked(ip):
            raise _ProxyError(403, "Forbidden", "blocked-by-allowlist")
        safe.append((family, address))
    return safe


async def _open_upstream(addresses: list[tuple[int, str]], port: int) -> tuple[
    asyncio.StreamReader, asyncio.StreamWriter]:
    last_error: BaseException | None = None
    for family, address in addresses:
        try:
            return await asyncio.open_connection(address, port, family=family, limit=_STREAM_LIMIT)
        except OSError as exc:
            last_error = exc
    raise _ProxyError(502, "Bad Gateway", "upstream-unreachable") from last_error


async def _pipe(src: asyncio.StreamReader, dst: asyncio.StreamWriter) -> None:
    try:
        while True:
            data = await src.read(64 * 1024)
            if not data:
                break
            dst.write(data)
            await dst.drain()
    except (ConnectionError, OSError):
        return
    with suppress(AttributeError, NotImplementedError, RuntimeError):
        if dst.can_write_eof():
            dst.write_eof()


async def _relay_request_body(
        reader: asyncio.StreamReader, writer: asyncio.StreamWriter, request: _Request
) -> None:
    if request.get("expect"):
        # 简化 100-continue，避免客户端等代理响应而卡住。
        writer.write(b"HTTP/1.1 100 Continue\r\n\r\n")
        await writer.drain()
    transfer_encoding = (request.get("transfer-encoding") or "").lower()
    if "chunked" in transfer_encoding:
        while True:
            line = await reader.readuntil(b"\r\n")
            writer.write(line)
            size_text = line.strip().split(b";", 1)[0]
            try:
                size = int(size_text, 16)
            except ValueError as exc:
                raise _ProxyError(400, "Bad Request", "invalid-chunked-body") from exc
            if size == 0:
                while True:
                    trailer = await reader.readuntil(b"\r\n")
                    writer.write(trailer)
                    if trailer == b"\r\n":
                        break
                await writer.drain()
                return
            remaining = size
            while remaining > 0:
                chunk = await reader.read(min(64 * 1024, remaining))
                if not chunk:
                    raise _ProxyError(400, "Bad Request", "truncated-body")
                writer.write(chunk)
                remaining -= len(chunk)
            ending = await reader.readexactly(2)
            writer.write(ending)
        # pragma: no cover - loop only returns
    content_length_text = request.get("content-length")
    if content_length_text:
        try:
            remaining = int(content_length_text)
        except ValueError as exc:
            raise _ProxyError(400, "Bad Request", "invalid-content-length") from exc
        if remaining < 0 or remaining > _MAX_REQUEST_BODY:
            raise _ProxyError(413, "Payload Too Large", "body-too-large")
        while remaining > 0:
            chunk = await reader.read(min(64 * 1024, remaining))
            if not chunk:
                raise _ProxyError(400, "Bad Request", "truncated-body")
            writer.write(chunk)
            remaining -= len(chunk)
    await writer.drain()


def _forward_headers(request: _Request, fallback_host: str) -> list[tuple[str, str]]:
    forwarded: list[tuple[str, str]] = []
    has_host = False
    for name, value in request.headers:
        lowered = name.lower()
        if lowered in {"proxy-authorization", "proxy-connection", "connection", "expect"}:
            continue
        if lowered == "host":
            has_host = True
        forwarded.append((name, value))
    if not has_host:
        forwarded.append(("Host", fallback_host))
    forwarded.append(("Connection", "close"))
    return forwarded


class EgressProxy:
    """单个 loopback 出网代理实例（一个实例对应一次 shell_exec 的 token）。"""

    def __init__(
            self,
            *,
            policy: HostPolicy | None = None,
            token: str | None = None,
            bind_host: str = "127.0.0.1",
            bind_port: int = 0,
    ) -> None:
        self._policy = policy if policy is not None else configured_host_policy()
        self._token = token if token is not None else secrets.token_urlsafe(32)
        self._bind_host = bind_host
        self._bind_port = bind_port
        self._server: asyncio.AbstractServer | None = None
        self._port = 0
        self._tasks: set[asyncio.Task[Any]] = set()

    @property
    def port(self) -> int:
        return self._port

    @property
    def token(self) -> str:
        return self._token

    @property
    def url(self) -> str:
        if not self._port:
            raise RuntimeError("egress proxy is not started")
        return f"http://{self._token}@{self._bind_host}:{self._port}"

    def env(self) -> dict[str, str]:
        url = self.url
        return {
            "HTTP_PROXY": url,
            "HTTPS_PROXY": url,
            "ALL_PROXY": url,
            "NO_PROXY": _NO_PROXY_VALUE,
        }

    async def start(self) -> None:
        if self._server is not None:
            return
        self._server = await asyncio.start_server(
            self._on_client,
            host=self._bind_host,
            port=self._bind_port,
            limit=_STREAM_LIMIT,
        )
        sockets = self._server.sockets or ()
        if not sockets:
            await self.close()
            raise RuntimeError("egress proxy did not bind a socket")
        self._port = int(sockets[0].getsockname()[1])

    async def close(self) -> None:
        server, self._server = self._server, None
        if server is not None:
            server.close()
        tasks = list(self._tasks)
        for task in tasks:
            task.cancel()
        if tasks:
            await asyncio.gather(*tasks, return_exceptions=True)
        if server is not None:
            with suppress(Exception):
                await server.wait_closed()

    async def __aenter__(self) -> EgressProxy:
        await self.start()
        return self

    async def __aexit__(self, exc_type: object, exc: object, tb: object) -> None:
        await self.close()

    async def _on_client(self, reader: asyncio.StreamReader, writer: asyncio.StreamWriter) -> None:
        task = asyncio.current_task()
        if task is not None:
            self._tasks.add(task)
        try:
            await self._handle_client(reader, writer)
        finally:
            if task is not None:
                self._tasks.discard(task)
            writer.close()
            with suppress(Exception):
                await writer.wait_closed()

    def _authorize(self, request: _Request) -> None:
        raw = request.get("proxy-authorization")
        present, matched = _authorization_matches(raw, self._token)
        if not present:
            raise _ProxyError(
                407,
                "Proxy Authentication Required",
                "missing-token",
                (("Proxy-Authenticate", 'Basic realm="chiron-egress"'),),
            )
        if not matched:
            raise _ProxyError(
                407,
                "Proxy Authentication Required",
                "invalid-token",
                (("Proxy-Authenticate", 'Basic realm="chiron-egress"'),),
            )

    async def _resolve_target(self, host: str, port: int) -> list[tuple[int, str]]:
        if not self._policy.permits(host):
            raise _ProxyError(403, "Forbidden", "blocked-by-allowlist")
        return await _validated_addresses(host, port)

    async def _handle_client(self, reader: asyncio.StreamReader, writer: asyncio.StreamWriter) -> None:
        try:
            request = await _read_request(reader)
            if request is None:
                return
            self._authorize(request)
            if request.method.upper() == "CONNECT":
                await self._handle_connect(reader, writer, request)
            else:
                await self._handle_http(reader, writer, request)
        except _ProxyError as err:
            await _send_error(writer, err)
        except (ConnectionError, OSError, asyncio.IncompleteReadError, asyncio.CancelledError):
            return
        except Exception:  # noqa: BLE001 - 代理不能因单请求异常拖垮服务
            logger.exception("egress proxy request failed")
            await _send_error(writer, _ProxyError(500, "Internal Server Error", "proxy-internal-error"))

    async def _handle_connect(
            self, reader: asyncio.StreamReader, writer: asyncio.StreamWriter, request: _Request
    ) -> None:
        try:
            host, port = _parse_authority(request.target, 443)
        except ValueError as exc:
            raise _ProxyError(400, "Bad Request", "invalid-target") from exc
        addresses = await self._resolve_target(host, port)
        upstream_reader, upstream_writer = await _open_upstream(addresses, port)
        try:
            writer.write(b"HTTP/1.1 200 Connection Established\r\n\r\n")
            await writer.drain()
            tasks = [
                asyncio.create_task(_pipe(reader, upstream_writer)),
                asyncio.create_task(_pipe(upstream_reader, writer)),
            ]
            try:
                await asyncio.gather(*tasks)
            finally:
                for task in tasks:
                    if not task.done():
                        task.cancel()
                await asyncio.gather(*tasks, return_exceptions=True)
        finally:
            upstream_writer.close()
            with suppress(Exception):
                await upstream_writer.wait_closed()

    async def _handle_http(
            self, reader: asyncio.StreamReader, writer: asyncio.StreamWriter, request: _Request
    ) -> None:
        target = request.target
        if "://" not in target:
            raise _ProxyError(400, "Bad Request", "absolute-url-required")
        parsed = urlsplit(target)
        if parsed.scheme.lower() != "http":
            raise _ProxyError(400, "Bad Request", "unsupported-scheme")
        try:
            host = parsed.hostname or ""
            port = parsed.port or 80
        except ValueError as exc:
            raise _ProxyError(400, "Bad Request", "invalid-target") from exc
        if not host:
            raise _ProxyError(400, "Bad Request", "invalid-target")
        addresses = await self._resolve_target(host, port)
        upstream_reader, upstream_writer = await _open_upstream(addresses, port)
        try:
            path = parsed.path or "/"
            if parsed.query:
                path = f"{path}?{parsed.query}"
            headers = _forward_headers(request, parsed.netloc)
            head = [f"{request.method} {path} {request.version}"]
            head.extend(f"{name}: {value}" for name, value in headers)
            upstream_writer.write(("\r\n".join(head) + "\r\n\r\n").encode("latin-1"))
            await _relay_request_body(reader, upstream_writer, request)
            try:
                while True:
                    chunk = await upstream_reader.read(64 * 1024)
                    if not chunk:
                        break
                    writer.write(chunk)
                    await writer.drain()
            except (ConnectionError, OSError):
                return
        finally:
            upstream_writer.close()
            with suppress(Exception):
                await upstream_writer.wait_closed()


@asynccontextmanager
async def offline_egress_session(
        *, allow: Sequence[str] | str | None = None, deny: Sequence[str] | str | None = None
) -> AsyncIterator[EgressProxy | None]:
    """在一次 shell_exec 范围内启用离线协作式代理，并注入带 token 的环境变量。

    ``network=default`` 时直接让出 ``None``，不启动代理也不注入任何变量，保持
    default 行为逐字节不变。每次进入都会创建新代理与新随机 token。
    """
    from app.isolation_policy import policy_from_context

    if not policy_from_context().offline:
        yield None
        return
    configured = configured_host_policy()
    policy = HostPolicy(
        allow=_split_patterns(allow) if allow is not None else configured.allow,
        deny=_split_patterns(deny) if deny is not None else configured.deny,
    )
    proxy = EgressProxy(policy=policy)
    await proxy.start()
    try:
        token = _active_egress_env.set(proxy.env())
        try:
            yield proxy
        finally:
            _active_egress_env.reset(token)
    finally:
        await proxy.close()
