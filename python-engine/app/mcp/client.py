"""Multi-server MCP client for stdio and HTTP SSE transports."""

from __future__ import annotations

import asyncio
import inspect
import ipaddress
import json
import logging
import socket
from collections.abc import Callable, Coroutine
from dataclasses import dataclass, field
from typing import Any, TypeGuard, cast

import httpx

#: 本端 initialize 首选的规范版本。2025-06-18 起 accrues elicitation / structured output，
#: 但握手形状与 2025-03-26 相同，所以协商失败也不会退化成另一套消息格式。
MCP_PROTOCOL_VERSION = "2025-06-18"
#: 本端能读的全部版本（新→旧）。server 回其中任何一个都继续跑那个版本。
SUPPORTED_PROTOCOL_VERSIONS = (MCP_PROTOCOL_VERSION, "2025-03-26", "2024-11-05")
#: server 完全不答 protocolVersion 时的落点：早于该字段的老 server，按最老可读规范跑。
MCP_FALLBACK_PROTOCOL_VERSION = SUPPORTED_PROTOCOL_VERSIONS[-1]
#: 单次列举最多翻多少页（server 给坏 cursor 时不至于无限循环）。
MCP_MAX_LIST_PAGES = 50
MCP_REQUEST_TIMEOUT = 30.0
MCP_CANCEL_TIMEOUT = 1.0
#: stdio 子进程 stdout/stderr 单行读取上限（字节）。asyncio 默认 64 KiB：
#: ``tools/list`` 这类单行 JSON 很容易超过它（cua-driver 的清单就远超 64 KiB），
#: 触发 ``LimitOverrunError`` 后整条连接直接失败，工具一个都注册不上。
#: 8 MiB 足够容纳大工具清单，同时仍为失控 server 保留上限。
MCP_STDIO_LINE_LIMIT = 8 * 1024 * 1024
#: 反向请求方法名（server → client）。
SAMPLING_METHOD = "sampling/createMessage"
ELICITATION_METHOD = "elicitation/create"
RequestId = int | str
MessageHandler = Callable[[dict[str, Any]], Any]

logger = logging.getLogger(__name__)


class MCPProtocolError(RuntimeError):
    """The peer violated the JSON-RPC/MCP message contract."""


class MCPError(RuntimeError):
    """A JSON-RPC error response with its wire identity preserved."""

    def __init__(self, error: dict[str, Any], request_id: RequestId):
        self.code = error.get("code")
        self.data = error.get("data")
        self.request_id = request_id
        super().__init__(f"MCP error {self.code}: {error.get('message', 'unknown')}")


class MCPRequestCancelledError(RuntimeError):
    """The MCP server cancelled a pending client request."""


class MCPElicitationUnavailableError(RuntimeError):
    """没有人能回答一次 ``elicitation/create``。

    声明了 ``elicitation`` 能力，但宿主侧（GUI/CLI 的表单、或经网关转发的提问通道）
    没有接上：本端回一个**合法的** ``{"action": "decline"}`` 而不是 -32601。理由：
    协议里 decline 是 server 必须处理的一个正常结果（它可以退化成用默认值继续），
    而 method-not-found 意味着"客户端不支持这个能力" —— 那与我们声明的能力自相矛盾。
    """


def _valid_request_id(value: Any) -> TypeGuard[RequestId]:
    return type(value) in (int, str)


def _result_dict(value: Any) -> dict[str, Any]:
    if not isinstance(value, dict):
        raise MCPProtocolError("MCP response result must be an object")
    return value


def negotiate_protocol_version(reply: Any) -> str:
    """读 server 的 initialize 答复，返回本次会话实际使用的版本。

    三条分支各有其理由：

    * **空/缺字段** = 早于 ``protocolVersion`` 的老 server。协议要求客户端按自己
      能读的最老规范继续，而不是把一个能用的连接掐掉 —— 老 server 恰恰是最不
      该被拒绝的那一类（它们不会因为版本号而改变消息形状）。
    * **在支持列表里** = 双方达成了共识，原样采用（老版本 server 继续用它的）。
    * **别的字符串** = 双方对消息格式没有共识。这里仍按协议断开：猜一个版本去读
      一个自称不懂的消息，比连不上更难排查。
    """
    if reply is None or reply == "":
        return MCP_FALLBACK_PROTOCOL_VERSION
    if not isinstance(reply, str):
        raise MCPProtocolError(f"Unsupported MCP protocol version: {reply!r}")
    if reply in SUPPORTED_PROTOCOL_VERSIONS:
        return reply
    raise MCPProtocolError(f"Unsupported MCP protocol version: {reply!r}")


def _is_private_ip(host: str) -> bool:
    """Check if a host resolves to a private/reserved IP address (SSRF protection)."""
    try:
        addr = ipaddress.ip_address(host)
        return addr.is_private or addr.is_loopback or addr.is_link_local
    except ValueError:
        pass
    try:
        addrinfos = socket.getaddrinfo(host, None, socket.AI_ADDRCONFIG)
        for family, _, _, _, sockaddr in addrinfos:
            ip_str = sockaddr[0] if family in (socket.AF_INET, socket.AF_INET6) else None
            if ip_str:
                try:
                    addr = ipaddress.ip_address(ip_str)
                    if addr.is_private or addr.is_loopback or addr.is_link_local:
                        return True
                except ValueError:
                    continue
    except (socket.gaierror, OSError):
        pass
    return False


@dataclass
class ServerDef:
    """MCP server configuration."""

    name: str
    command: str
    args: list[str] = field(default_factory=list)
    env: dict[str, str] = field(default_factory=dict)
    transport: str = "stdio"  # "stdio" | "http_sse"
    url: str = ""  # HTTP SSE endpoint URL (used when transport="http_sse")
    #: Engine-direct connections require an explicit read-only declaration.
    read_only: bool = False
    #: Server-local tool names excluded at both registration and call time.
    deny_tools: frozenset[str] = frozenset()
    #: Trusted built-ins skip the user command allowlist, not path validation.
    builtin: bool = False


def assert_server_connectable(server: ServerDef, *, role: str = "engine") -> None:
    """Only the isolated broker role may connect directly to a non-read-only server."""
    from app.isolation_policy import policy_from_context

    policy = policy_from_context()
    if policy.offline:
        raise PermissionError(
            f"MCP server '{server.name}' is blocked because the session network policy "
            f"is {policy.network.value} (source={policy.source_network})."
        )
    # 凭证隔离：非只读 server 握着用户配置的凭据（API key / 外部账号），
    # 而 `credential=isolated` 的承诺就是"Agent 不接触用户凭据"。
    # broker 是凭据的持有者，放行（它本来就不把凭据交给 Agent）。
    if role == "broker":
        return
    # 部署者受信的内置插件（app/plugins/builtin.py 的静态清单：随包/本机安装，env 不含
    # 用户凭据）允许引擎直连。写型内置插件（cua-driver）在 credential=isolated 下仍由
    # `credential_tool_denial` 按 source=mcp + read_only=False 整批禁用，不依赖这里。
    if server.builtin:
        return
    if policy.isolated_credentials and not server.read_only:
        raise PermissionError(
            f"MCP server '{server.name}' is not declared read-only — blocked because the "
            f"session credential policy is {policy.credentials.value} "
            f"(source={policy.source_credentials})."
        )
    if server.read_only:
        return
    raise PermissionError(
        f"MCP server '{server.name}' is not declared read-only — refusing to connect from "
        "the engine. Credentials for write/external tools must not live in agent reach; "
        'declare "read_only": true in the plugin config if this server only reads.'
    )


@dataclass
class MCPResource:
    """A readable resource exposed by an MCP server (``resources/list``)."""

    server_name: str
    uri: str
    name: str
    description: str = ""
    mime_type: str = ""


@dataclass
class MCPResourceTemplate:
    """A templated resource uri (``resources/templates/list``)."""

    server_name: str
    uri_template: str
    name: str
    description: str = ""
    mime_type: str = ""


@dataclass
class MCPPrompt:
    """A prompt template exposed by an MCP server (``prompts/list``)."""

    #: Namespaced: ``{server_name}__{prompt_name}`` — 与工具同为「不可撞名」口径。
    name: str
    server_name: str
    #: 原始 prompt 名（``prompts/get`` 要的是这个）。
    local_name: str
    description: str = ""
    #: 声明的参数（``{name, description, required}``），保持 server 的顺序。
    arguments: list[dict[str, Any]] = field(default_factory=list)


@dataclass
class MCPTool:
    """A tool provided by an MCP server."""

    name: str  # Namespaced: {server_name}_{tool_name}
    description: str
    input_schema: dict[str, Any]
    server_name: str
    local_name: str  # Original tool name on the server
    #: Raw MCP annotations are retained so call-time policy can inspect every hint.
    annotations: dict[str, Any] = field(default_factory=dict)


def is_tool_denied(server: ServerDef, local_name: str) -> bool:
    """Match deny rules against both bare and server-prefixed local names."""
    prefix = f"{server.name}_"
    bare = local_name[len(prefix) :] if local_name.startswith(prefix) else local_name
    return local_name in server.deny_tools or bare in server.deny_tools


def is_tool_destructive(tool: MCPTool) -> bool:
    """Missing, malformed, or contradictory safety hints are destructive."""
    annotations = tool.annotations or {}
    if annotations.get("destructiveHint") is True:
        return True
    if annotations.get("readOnlyHint") is True:
        return False
    return True


class HTTPSSEConnection:
    """Connection to an MCP server over HTTP SSE transport."""

    def __init__(self, url: str, name: str, *, access_token: str = ""):
        self.url = url.rstrip("/")
        self.name = name
        #: OAuth 的 bearer token（为空表示该 server 不需要授权）。
        #: 由 `_connect_http_sse` 从 `app.mcp.oauth` 取来注入，本类不碰存储。
        self._access_token = access_token
        self.protocol_version: str | None = None
        #: server 在 initialize 里自述的能力（见 _server_capabilities）。
        self.server_capabilities: dict[str, Any] = {}
        self._req_id = 0
        self._lock = asyncio.Lock()
        self._client = httpx.AsyncClient(timeout=MCP_REQUEST_TIMEOUT)
        self._session_id: str | None = None
        self._closed = False

        from urllib.parse import urlparse

        parsed = urlparse(url)
        host = parsed.hostname
        if host and _is_private_ip(host):
            raise ValueError(
                f"SSRF protection: connecting to private/restricted IP is forbidden "
                f"(host={host}, server={name})"
            )

    def _headers(self) -> dict[str, str]:
        headers = {"Content-Type": "application/json"}
        if self._access_token:
            # 就绪即带：每次请求都重读 self._access_token，刷新后无需重建连接。
            headers["Authorization"] = f"Bearer {self._access_token}"
        if self._session_id:
            headers["Mcp-Session-Id"] = self._session_id
        return headers

    async def _post(self, message: dict[str, Any]) -> httpx.Response:
        if self._closed:
            raise ConnectionError(f"MCP server {self.name} is closed")
        async with self._lock:
            response = await self._client.post(
                f"{self.url}/messages", json=message, headers=self._headers()
            )
            response.raise_for_status()
            session_id = response.headers.get("Mcp-Session-Id")
            if session_id:
                self._session_id = session_id
            return response

    async def send_notification(
        self, method: str, params: dict[str, Any] | None = None
    ) -> None:
        message: dict[str, Any] = {"jsonrpc": "2.0", "method": method}
        if params is not None:
            message["params"] = params
        await self._post(message)

    async def send_jsonrpc(
        self,
        method: str,
        params: dict[str, Any] | None = None,
        *,
        timeout: float = MCP_REQUEST_TIMEOUT,
    ) -> dict[str, Any]:
        """Send a JSON-RPC request via HTTP POST and validate its response identity."""
        if timeout <= 0:
            raise ValueError("timeout must be positive")
        self._req_id += 1
        request_id = self._req_id
        request = {
            "jsonrpc": "2.0",
            "id": request_id,
            "method": method,
            "params": params or {},
        }
        reason = "cancelled"
        try:
            response = await asyncio.wait_for(self._post(request), timeout=timeout)
            data = response.json()
        except TimeoutError:
            reason = "timeout"
            await self._cancel(request_id, reason)
            raise
        except asyncio.CancelledError:
            await self._cancel(request_id, reason)
            raise
        except Exception:
            await self._cancel(request_id, reason)
            raise

        if not isinstance(data, dict) or not _valid_request_id(data.get("id")):
            raise MCPProtocolError("MCP HTTP response has an invalid request id")
        if data["id"] != request_id:
            raise MCPProtocolError(
                f"MCP HTTP response id {data['id']!r} does not match request {request_id}"
            )
        if ("result" in data) == ("error" in data):
            raise MCPProtocolError("MCP HTTP response must contain exactly one of result/error")
        if "error" in data:
            error = data["error"]
            if not isinstance(error, dict):
                raise MCPProtocolError("MCP HTTP error must be an object")
            raise MCPError(error, request_id)
        return _result_dict(data["result"])

    async def _cancel(self, request_id: RequestId, reason: str) -> None:
        try:
            await asyncio.wait_for(
                asyncio.shield(
                    self.send_notification(
                        "notifications/cancelled", {"requestId": request_id, "reason": reason}
                    )
                ),
                timeout=MCP_CANCEL_TIMEOUT,
            )
        except Exception as exc:  # noqa: BLE001 - cancellation must preserve the original failure
            logger.warning("MCP %s: failed to send cancellation: %s", self.name, type(exc).__name__)

    async def close(self) -> None:
        self._closed = True
        await self._client.aclose()


class ServerConnection:
    """A single stdio MCP process with one reader and ID-keyed pending requests."""

    def __init__(
        self,
        proc: asyncio.subprocess.Process,
        name: str,
        job: Any = None,
        *,
        notification_handler: MessageHandler | None = None,
        request_handler: MessageHandler | None = None,
        elicitation_handler: MessageHandler | None = None,
    ):
        self.proc = proc
        self.name = name
        self.protocol_version: str | None = None
        #: server 在 initialize 里自述的能力（见 _server_capabilities）。
        self.server_capabilities: dict[str, Any] = {}
        self._job = job
        self._req_id = 0
        self._lock = asyncio.Lock()
        self._stdin = cast("asyncio.StreamWriter", proc.stdin)
        self._stdout = cast("asyncio.StreamReader", proc.stdout)
        self._stderr = cast("asyncio.StreamReader", proc.stderr)
        self._notification_handler = notification_handler
        self._request_handler = request_handler
        #: 可选的 ``elicitation/create`` 专用处理器：接了它就表明宿主真能把表单
        #: 举到人面前（GUI / CLI / 经网关的提问通道）。未接时回 ``decline``（见
        #: `MCPElicitationUnavailable`）。
        self._elicitation_handler = elicitation_handler
        self._pending: dict[RequestId, asyncio.Future[dict[str, Any]]] = {}
        self._handler_tasks: set[asyncio.Task[None]] = set()
        self._closed = False
        self._reader_task = asyncio.create_task(self._read_stdout())
        self._stderr_task = asyncio.create_task(self._read_stderr())

    async def _read_stderr(self) -> None:
        try:
            async for line in self._stderr:
                if line.strip():
                    logger.warning("MCP stderr [%s]: %s", self.name, line.decode().rstrip())
        except (asyncio.CancelledError, ConnectionError):
            raise
        except Exception:
            pass

    def _ensure_open(self) -> None:
        if self._closed or self._reader_task.done():
            raise ConnectionError(f"MCP server {self.name} is closed")

    def _fail_pending(self, error: BaseException) -> None:
        pending, self._pending = self._pending, {}
        for future in pending.values():
            if not future.done():
                future.set_exception(error)

    def _spawn_handler(self, coroutine: Coroutine[Any, Any, None]) -> None:
        task = asyncio.create_task(coroutine)
        self._handler_tasks.add(task)
        task.add_done_callback(self._handler_tasks.discard)

    async def _read_stdout(self) -> None:
        try:
            while line := await self._stdout.readline():
                try:
                    message = json.loads(line)
                except (json.JSONDecodeError, UnicodeDecodeError):
                    logger.warning("MCP %s: ignoring malformed stdout JSON", self.name)
                    continue
                self._dispatch(message)
        except asyncio.CancelledError:
            raise
        except Exception as exc:  # noqa: BLE001 - every waiter needs the transport failure
            self._fail_pending(ConnectionError(f"MCP server {self.name} stdout failed: {exc}"))
        finally:
            self._fail_pending(ConnectionError(f"No response from MCP server {self.name}"))

    def _dispatch(self, message: Any) -> None:
        if not isinstance(message, dict) or message.get("jsonrpc") != "2.0":
            logger.warning("MCP %s: ignoring invalid JSON-RPC message", self.name)
            return
        method = message.get("method")
        if isinstance(method, str):
            if "id" in message:
                if _valid_request_id(message["id"]):
                    self._spawn_handler(self._handle_server_request(message))
                else:
                    logger.warning("MCP %s: ignoring server request with invalid id", self.name)
            elif method == "notifications/cancelled":
                self._handle_server_cancellation(message.get("params"))
                self._spawn_handler(self._handle_notification(message))
            else:
                self._spawn_handler(self._handle_notification(message))
            return

        request_id = message.get("id")
        if not _valid_request_id(request_id):
            logger.warning("MCP %s: ignoring response with invalid id", self.name)
            return
        future = self._pending.pop(request_id, None)
        if future is None or future.done():
            logger.debug("MCP %s: ignoring unknown or late response id=%r", self.name, request_id)
            return
        if ("result" in message) == ("error" in message):
            future.set_exception(
                MCPProtocolError("MCP response must contain exactly one of result/error")
            )
        elif "error" in message:
            error = message["error"]
            if isinstance(error, dict):
                future.set_exception(MCPError(error, request_id))
            else:
                future.set_exception(MCPProtocolError("MCP error response must be an object"))
        else:
            try:
                future.set_result(_result_dict(message["result"]))
            except MCPProtocolError as exc:
                future.set_exception(exc)

    async def _handle_notification(self, message: dict[str, Any]) -> None:
        try:
            if self._notification_handler is not None:
                result = self._notification_handler(message)
                if inspect.isawaitable(result):
                    await result
            elif message.get("method") == "notifications/progress":
                logger.debug("MCP %s progress: %s", self.name, message.get("params"))
        except Exception:  # noqa: BLE001 - observer failures must not break request routing
            logger.exception("MCP %s notification handler failed", self.name)

    def _handle_server_cancellation(self, params: Any) -> None:
        if not isinstance(params, dict):
            return
        request_id = params.get("requestId")
        if not _valid_request_id(request_id):
            return
        future = self._pending.pop(request_id, None)
        if future is not None and not future.done():
            reason = params.get("reason", "cancelled")
            future.set_exception(MCPRequestCancelledError(f"Request {request_id} cancelled by MCP server: {reason}"))

    async def _handle_server_request(self, message: dict[str, Any]) -> None:
        request_id = cast("RequestId", message["id"])
        response: dict[str, Any] = {"jsonrpc": "2.0", "id": request_id}
        try:
            if message.get("method") == ELICITATION_METHOD and self._elicitation_handler is not None:
                result = self._elicitation_handler(message)
                if inspect.isawaitable(result):
                    result = await result
                response["result"] = _result_dict(result)
            elif self._request_handler is None:
                response["error"] = {"code": -32601, "message": "Method not found"}
            else:
                result = self._request_handler(message)
                if inspect.isawaitable(result):
                    result = await result
                response["result"] = _result_dict(result)
        except MCPElicitationUnavailableError as exc:
            # 声明了 elicitation 却没人能回答：回一个**合法**的 decline，而不是错误。
            # server 据此能用默认值继续（协议允许的正常结果），method-not-found 则不能。
            logger.info("MCP %s: elicitation declined (%s)", self.name, exc)
            response.pop("result", None)
            response["result"] = {"action": "decline"}
        except Exception as exc:  # noqa: BLE001 - peer receives an error, reader keeps running
            logger.warning("MCP %s server request handler failed: %s", self.name, type(exc).__name__)
            response.pop("result", None)
            response["error"] = {"code": -32603, "message": "Internal error"}
        try:
            await self._write_message(response)
        except (ConnectionError, OSError):
            pass

    async def _write_message(self, message: dict[str, Any]) -> None:
        self._ensure_open()
        async with self._lock:
            self._stdin.write((json.dumps(message) + "\n").encode())
            await self._stdin.drain()

    async def send_notification(
        self, method: str, params: dict[str, Any] | None = None
    ) -> None:
        if not isinstance(method, str) or not method:
            raise ValueError("method must be a non-empty string")
        message: dict[str, Any] = {"jsonrpc": "2.0", "method": method}
        if params is not None:
            message["params"] = params
        await self._write_message(message)

    async def send_jsonrpc(
        self,
        method: str,
        params: dict[str, Any] | None = None,
        *,
        timeout: float = MCP_REQUEST_TIMEOUT,
    ) -> dict[str, Any]:
        """Send one request; notifications and other responses never consume its result."""
        if timeout <= 0:
            raise ValueError("timeout must be positive")
        self._ensure_open()
        self._req_id += 1
        request_id = self._req_id
        future: asyncio.Future[dict[str, Any]] = asyncio.get_running_loop().create_future()
        self._pending[request_id] = future
        request = {"jsonrpc": "2.0", "id": request_id, "method": method, "params": params}
        try:
            await self._write_message(request)
            return await asyncio.wait_for(asyncio.shield(future), timeout=timeout)
        except asyncio.CancelledError:
            await self._cancel(request_id, "cancelled")
            raise
        except TimeoutError:
            await self._cancel(request_id, "timeout")
            raise
        except BaseException:
            self._pending.pop(request_id, None)
            future.cancel()
            raise

    async def _cancel(self, request_id: RequestId, reason: str) -> None:
        future = self._pending.pop(request_id, None)
        if future is None:
            return
        if not future.done():
            future.cancel()
        if self._closed:
            return
        try:
            await asyncio.wait_for(
                asyncio.shield(
                    self.send_notification(
                        "notifications/cancelled", {"requestId": request_id, "reason": reason}
                    )
                ),
                timeout=MCP_CANCEL_TIMEOUT,
            )
        except Exception as exc:  # noqa: BLE001 - preserve timeout/cancellation as the primary error
            logger.warning("MCP %s: failed to send cancellation: %s", self.name, type(exc).__name__)

    async def initialize(self, *, timeout: float = MCP_REQUEST_TIMEOUT) -> str:
        return await _initialize_connection(self, timeout=timeout)

    async def close(self) -> None:
        if self._closed:
            return
        self._closed = True
        self._fail_pending(ConnectionError(f"MCP server {self.name} is closed"))
        tasks = [self._reader_task, self._stderr_task, *self._handler_tasks]
        for task in tasks:
            task.cancel()
        await asyncio.gather(*tasks, return_exceptions=True)
        if self.proc and self.proc.returncode is None:
            try:
                self.proc.terminate()
                await asyncio.wait_for(self.proc.wait(), timeout=5.0)
            except (TimeoutError, ProcessLookupError):
                self.proc.kill()
        if self._job is not None:
            try:
                self._job.close()
            except Exception as exc:  # noqa: BLE001
                logger.warning("MCP %s: job object close failed: %s", self.name, exc)
            self._job = None


async def _initialize_connection(
    conn: ServerConnection | HTTPSSEConnection, *, timeout: float = MCP_REQUEST_TIMEOUT
) -> str:
    if conn.protocol_version is not None:
        raise MCPProtocolError("MCP connection is already initialized")
    result = await conn.send_jsonrpc(
        "initialize",
        {
            "protocolVersion": MCP_PROTOCOL_VERSION,
            "clientInfo": {"name": "chiron-python", "version": "3.0.0"},
            "capabilities": client_capabilities(conn),
        },
        timeout=timeout,
    )
    version = negotiate_protocol_version(result.get("protocolVersion"))
    conn.protocol_version = version
    # server 自述的能力：prompts/resources 「有才问」的判据（见 _negotiate_server_capabilities）。
    conn.server_capabilities = _server_capabilities(result.get("capabilities"))
    await conn.send_notification("notifications/initialized")
    return version


def client_capabilities(conn: ServerConnection | HTTPSSEConnection) -> dict[str, Any]:
    """本端在 ``initialize`` 里声明的能力。

    只声明**真的接得住**的那几项：

    * ``sampling`` / ``elicitation`` 都是 server → client 的反向请求。它们只有在
      这条连接确实挂了 ``request_handler`` 时才有意义 —— 声明了却回 -32601，比不声明
      更糟（server 会按声明去用，然后拿到一个它无法处理的错误）。HTTP SSE 传输没有
      反向请求通道（服务端只能同步回响应），所以那种连接上永远不声明这两项。
    * ``roots`` 同理：Chiron 没有向 server 公布工作区根的实现，声明一个空的 roots
      列表会让 server 以为"客户端有根但都没给"。
    * ``elicitation`` 的形态跟随 2025-06-18：``{"form": {}}`` 表示支持表单式提问；
      ``url`` 模式需要宿主能开浏览器并回跳，本端还没有，所以不声明。

    协议版本的差异（2025-06-18 之后 ``elicitation`` 才存在）由 server 侧自行忽略未知
    能力键 —— initialize 的能力表是"我支持什么"，不是"必须使用什么"。
    """
    capabilities: dict[str, Any] = {}
    if isinstance(conn, ServerConnection) and conn._request_handler is not None:  # noqa: SLF001
        capabilities["sampling"] = {}
        capabilities["elicitation"] = {"form": {}}
    return capabilities


def _server_capabilities(raw: Any) -> dict[str, Any]:
    """规范化 server 在 initialize 答复里的 ``capabilities``（坏形状按"没声明"处理）。

    按"没声明就当作不支持"处理是唯一安全的方向：据此决定**要不要**发
    ``prompts/list`` / ``resources/list``。反过来（当作支持去问）会在只有工具的
    server 上得到 -32601，那属于自找的噪音。
    """
    if not isinstance(raw, dict):
        return {}
    return {str(k): v for k, v in raw.items() if isinstance(k, str)}


class MCPClient:
    """Manages connections to multiple MCP servers and their tools."""

    def __init__(
        self,
        servers: list[ServerDef],
        *,
        role: str = "engine",
        notification_handler: MessageHandler | None = None,
        request_handler: MessageHandler | None = None,
        elicitation_handler: MessageHandler | None = None,
        oauth_user_id: str = "",
    ):
        self._role = role
        self._servers = servers
        #: 读 OAuth token 归谁（空 = 不查 OAuth，HTTP server 只能靠 URL 里的凭据）。
        #: 故意做成构造参数而不是全局：同一个进程会给多个用户连同一个 server，
        #: 凭据必须按用户隔离，不能靠"当前上下文"猜。
        self._oauth_user_id = oauth_user_id
        self._conns: dict[str, ServerConnection | HTTPSSEConnection] = {}
        self._tools: list[MCPTool] = []
        self._resources: list[MCPResource] = []
        self._resource_templates: list[MCPResourceTemplate] = []
        self._prompts: list[MCPPrompt] = []
        self._notification_handler = notification_handler
        self._request_handler = request_handler
        self._elicitation_handler = elicitation_handler

    async def start(self) -> None:
        """Connect to all configured MCP servers and discover their tools."""
        for server in self._servers:
            try:
                from app.mcp.credential_projection import collect_secrets, register_secrets

                register_secrets(collect_secrets(server))
                await self._connect_server(server)
            except Exception as e:
                # Connection errors can contain credentials from URLs or environment values.
                from app.mcp.credential_projection import collect_secrets, redact, safe_label

                logger.error(
                    "MCP connect %s failed: %s",
                    safe_label(server),
                    redact(str(e), collect_secrets(server)),
                )
                raise

    async def _connect_server(self, server: ServerDef) -> None:
        """Apply the direct-connection guard before selecting a transport."""
        assert_server_connectable(server, role=self._role)
        if server.transport == "http_sse":
            await self._connect_http_sse(server)
        elif server.transport == "stdio":
            await self._connect_stdio(server)
        else:
            raise ValueError(f"Unsupported MCP transport: {server.transport}")

    async def _connect_http_sse(self, server: ServerDef) -> None:
        """Connect to an MCP server via HTTP SSE."""
        if not server.url:
            raise ValueError("HTTP SSE transport requires 'url' in ServerDef")
        # OAuth：有授权就带 Bearer。取不到 token 不是错误 —— 不带 Authorization
        # 让 server 回 401，用户据 WWW-Authenticate 去授权；直接失败会把
        # "还没授权"和"server 挂了"混成同一个错误。
        token = ""
        if self._oauth_user_id:
            from app.mcp.oauth import access_token

            try:
                token = access_token(self._oauth_user_id, server.name)
            except Exception as e:  # noqa: BLE001 — 取 token 失败不该阻断连接
                logger.warning("MCP OAuth: 读取 %s 的 token 失败: %s", server.name, e)
        conn = HTTPSSEConnection(server.url, server.name, access_token=token)
        self._conns[server.name] = conn
        try:
            await _initialize_connection(conn)
            tools_result = await conn.send_jsonrpc("tools/list", None)
        except BaseException:
            self._conns.pop(server.name, None)
            await conn.close()
            raise
        raw_tools = tools_result.get("tools", [])
        self._register_tools(server, raw_tools)
        await self._discover_prompts_and_resources(server, conn)
        logger.info("MCP server %s connected (HTTP SSE): %d tools", server.name, len(raw_tools))

    async def _connect_stdio(self, server: ServerDef) -> None:
        """Connect to an MCP server via stdio (subprocess)."""
        # User-configured commands require the administrator allowlist.
        from app.tools.ssrf import _command_path_ok, command_allowed

        if server.builtin:
            if not _command_path_ok(server.command):
                raise PermissionError(
                    f"内置插件命令 {server.command!r} 不是裸 basename 或绝对路径"
                )
        elif not command_allowed(server.command):
            raise PermissionError(
                f"MCP server command {server.command!r} not allowed: add its basename to the "
                "plugin command allowlist in admin settings (takes effect immediately, no restart)"
            )
        # Never inherit engine credentials into a third-party stdio process.
        from app.mcp.credential_projection import project_stdio_env
        from app.tools.sandbox import sandboxed_env

        env = project_stdio_env(server, sandboxed_env())

        from app.plugins.audit import record_plugin

        try:
            proc = await asyncio.create_subprocess_exec(
                server.command,
                *server.args,
                stdin=asyncio.subprocess.PIPE,
                stdout=asyncio.subprocess.PIPE,
                stderr=asyncio.subprocess.PIPE,
                env=env,
                limit=MCP_STDIO_LINE_LIMIT,
            )
        except OSError as exc:
            # 拉起插件进程失败同样要留痕（谁、哪个插件、哪个命令、为什么失败）
            record_plugin(plugin=server.name, action="spawn", success=False, error=str(exc))
            raise
        # The connection owns the Job Object so process-tree cleanup survives until close.
        from app.isolation import COMMAND_LIMITS, attach_job

        job = attach_job(proc, COMMAND_LIMITS, label=f"mcp:{server.name}")
        # 成功拉起：这是"某租户在某会话里让宿主机起了一个插件进程"的事实记录
        record_plugin(plugin=server.name, action="spawn", success=True)
        conn = ServerConnection(
            proc,
            server.name,
            job=job,
            notification_handler=self._notification_handler,
            request_handler=self._request_handler,
        )
        self._conns[server.name] = conn
        try:
            await conn.initialize()
            result = await conn.send_jsonrpc("tools/list", None)
        except BaseException:
            self._conns.pop(server.name, None)
            await conn.close()
            raise
        raw_tools = result.get("tools", [])
        self._register_tools(server, raw_tools)
        await self._discover_prompts_and_resources(server, conn)
        logger.info("MCP server %s connected (stdio): %d tools", server.name, len(raw_tools))

    def _register_tools(self, server: ServerDef, raw_tools: list[dict[str, Any]]) -> None:
        """Register non-denied tools, preserving local names and raw annotations."""
        prefix = f"{server.name}_"
        for i, t in enumerate(raw_tools):
            local_name = t.get("name", f"unnamed_{i}")
            if is_tool_denied(server, local_name):
                logger.info(
                    "MCP tool skipped: %s (denied by %s policy)", local_name, server.name
                )
                continue
            namespaced = local_name if local_name.startswith(prefix) else f"{prefix}{local_name}"
            raw_annotations = t.get("annotations")
            tool = MCPTool(
                name=namespaced,
                description=t.get("description", ""),
                input_schema=t.get("inputSchema", {}),
                server_name=server.name,
                local_name=local_name,
                annotations=raw_annotations if isinstance(raw_annotations, dict) else {},
            )
            self._tools.append(tool)
            logger.info("MCP tool discovered: %s (%s)", tool.name, server.name)

    async def _discover_prompts_and_resources(
        self, server: ServerDef, conn: ServerConnection | HTTPSSEConnection
    ) -> None:
        """按 server 自述的能力补拉 prompts / resources（没声明就不问）。

        为什么单独一步、而不是塞进 ``tools/list`` 之后：这三类能力各有自己的 list
        方法，协议里也没有「一次拿全」的调用。统一放在这里调度，好处是**只有一处**
        决定「什么条件下问哪一条」—— 否则 HTTP SSE 与 stdio 两条连接路径会各自漂移，
        实际就发生过：stdio 分支根本没调它，于是 stdio 插件永远看不到自己的 prompt
        与资源。

        **失败一律降级，不断连**：能力表说「我有 prompts」，真去问仍可能拿到
        ``-32601``（实现不全的 server）或超时。只要工具能用，它仍是可用的 server；
        为一条辅助能力把整条连接拆掉得不偿失 —— 记一条 warning 继续。

        判据是 server 在 ``initialize`` 答复里**自述**的能力（见
        :func:`_server_capabilities`），不是"猜它应该有"：对只提供工具的 server
        发 ``prompts/list`` 只会换回一个 -32601，那属于自找的噪音。
        """
        caps = getattr(conn, "server_capabilities", None) or {}
        if "prompts" in caps:
            try:
                result = await conn.send_jsonrpc("prompts/list", None)
                self._register_prompts(server, list(_result_dict(result).get("prompts") or []))
            except Exception as exc:  # noqa: BLE001 - 辅助能力失败不该拆掉已建立的工具连接
                logger.warning("MCP %s: prompts/list failed: %s", server.name, exc)
        if "resources" in caps:
            try:
                result = await conn.send_jsonrpc("resources/list", None)
                self._register_resources(server, list(_result_dict(result).get("resources") or []))
            except Exception as exc:  # noqa: BLE001
                logger.warning("MCP %s: resources/list failed: %s", server.name, exc)
            try:
                result = await conn.send_jsonrpc("resources/templates/list", None)
                self._register_resource_templates(
                    server, list(_result_dict(result).get("resourceTemplates") or [])
                )
            except Exception as exc:  # noqa: BLE001 - 模板是可选的，老 server 常常没有
                logger.debug("MCP %s: resources/templates/list failed: %s", server.name, exc)

    def _register_prompts(self, server: ServerDef, raw: list[Any]) -> None:
        """登记 prompt 模板。

        命名用 ``{server}__{prompt}``（双下划线）与工具的单下划线区分开：工具名要按
        provider 的 ``^[a-zA-Z0-9_-]{1,64}$`` 规则走，prompt 没有这个限制，用双下划线
        可以让「这个名字是 prompt 还是 tool」一眼可辨。
        """
        for i, p in enumerate(raw):
            if not isinstance(p, dict):
                continue
            local = str(p.get("name") or f"unnamed_{i}")
            raw_args = p.get("arguments")
            args = [a for a in raw_args if isinstance(a, dict)] if isinstance(raw_args, list) else []
            prompt = MCPPrompt(
                name=f"{server.name}__{local}",
                server_name=server.name,
                local_name=local,
                description=str(p.get("description") or ""),
                arguments=args,
            )
            self._prompts.append(prompt)
            logger.info("MCP prompt discovered: %s (%s)", prompt.name, server.name)

    def _register_resources(self, server: ServerDef, raw: list[Any]) -> None:
        """登记可读资源（``resources/list``）。"""
        for i, r in enumerate(raw):
            if not isinstance(r, dict):
                continue
            uri = str(r.get("uri") or "")
            if not uri:
                # 没有 uri 的资源无法读，登记了也只是个点不动的条目。
                continue
            resource = MCPResource(
                server_name=server.name,
                uri=uri,
                name=str(r.get("name") or f"unnamed_{i}"),
                description=str(r.get("description") or ""),
                mime_type=str(r.get("mimeType") or ""),
            )
            self._resources.append(resource)
            logger.info("MCP resource discovered: %s (%s)", resource.uri, server.name)

    def _register_resource_templates(self, server: ServerDef, raw: list[Any]) -> None:
        """登记资源模板（``resources/templates/list``）。

        模板不是"现在就能读的资源"，而是"按 uri 填参数后能读"。所以单独一栏，
        不和 :attr:`_resources` 混在一起 —— 混在一起会让调用方以为可以直接 ``read``
        一个还带着 ``{path}`` 占位符的 uri。
        """
        for i, r in enumerate(raw):
            if not isinstance(r, dict):
                continue
            uri_template = str(r.get("uriTemplate") or "")
            if not uri_template:
                continue
            template = MCPResourceTemplate(
                server_name=server.name,
                uri_template=uri_template,
                name=str(r.get("name") or f"unnamed_{i}"),
                description=str(r.get("description") or ""),
                mime_type=str(r.get("mimeType") or ""),
            )
            self._resource_templates.append(template)
            logger.info(
                "MCP resource template discovered: %s (%s)", template.uri_template, server.name
            )

    async def read_resource(self, uri: str, *, timeout: float = MCP_REQUEST_TIMEOUT) -> dict[str, Any]:
        """读一个资源（``resources/read``）。

        按 uri 找到所属 server 再发请求：资源 uri 是 server 域内的标识，本端拿到的
        只是个字符串，不带 server 名（与工具不同，工具在登记时就被加了前缀）。
        """
        for resource in self._resources:
            if resource.uri != uri:
                continue
            conn = self._conns.get(resource.server_name)
            if conn is None:
                return {"error": f"MCP server {resource.server_name} is not connected"}
            try:
                return _result_dict(await conn.send_jsonrpc("resources/read", {"uri": uri}, timeout=timeout))
            except Exception as exc:  # noqa: BLE001 - 上层要拿到可判定的错误而不是异常栈
                return {"error": f"resources/read failed: {exc}"}
        return {"error": f"unknown MCP resource: {uri}"}

    async def get_prompt(
        self,
        name: str,
        arguments: dict[str, str] | None = None,
        *,
        timeout: float = MCP_REQUEST_TIMEOUT,
    ) -> dict[str, Any]:
        """取一个 prompt 模板（``prompts/get``），``name`` 用**带前缀**的本地名。"""
        for prompt in self._prompts:
            if prompt.name != name:
                continue
            conn = self._conns.get(prompt.server_name)
            if conn is None:
                return {"error": f"MCP server {prompt.server_name} is not connected"}
            params: dict[str, Any] = {"name": prompt.local_name}
            if arguments:
                params["arguments"] = arguments
            try:
                return _result_dict(await conn.send_jsonrpc("prompts/get", params, timeout=timeout))
            except Exception as exc:  # noqa: BLE001
                return {"error": f"prompts/get failed: {exc}"}
        return {"error": f"unknown MCP prompt: {name}"}

    @property
    def prompts(self) -> list[MCPPrompt]:
        return self._prompts

    @property
    def resources(self) -> list[MCPResource]:
        return self._resources

    @property
    def resource_templates(self) -> list[MCPResourceTemplate]:
        return self._resource_templates

    @property
    def tools(self) -> list[MCPTool]:
        return self._tools

    async def call_tool(
        self,
        tool_name: str,
        arguments: dict[str, Any],
        *,
        timeout: float = MCP_REQUEST_TIMEOUT,
    ) -> dict[str, Any]:
        """Recheck deny/destructive policy at call time, then propagate timeout/cancellation."""
        for tool in self._tools:
            if tool.name != tool_name:
                continue
            server = next((s for s in self._servers if s.name == tool.server_name), None)
            if server is None:
                return {"error": f"MCP server {tool.server_name} not configured"}

            # 第二道：deny 策略复查（配置可能在注册之后改严）
            if is_tool_denied(server, tool.local_name):
                logger.warning(
                    "MCP tool call refused: %s (denied by %s policy)", tool.local_name, server.name
                )
                return {
                    "error": f"Tool {tool_name} is denied by the {server.name} policy",
                    "denied": True,
                }

            # 第二道：只读 server 与破坏性自述矛盾 ⇒ 拒绝并留痕
            if server.read_only and is_tool_destructive(tool):
                annotations = tool.annotations or {}
                if annotations.get("destructiveHint") is True:
                    logger.error(
                        "MCP tool call refused: %s declares destructiveHint but server %s "
                        "is declared read-only — contradictory declarations",
                        tool.local_name,
                        server.name,
                    )
                    return {
                        "error": (
                            f"Tool {tool_name} declares destructiveHint but server "
                            f"'{server.name}' is declared read-only; refusing to call"
                        ),
                        "denied": True,
                    }
                # 只是"没说"，不是"说会写"：放行但标注，交上游处置
                logger.info(
                    "MCP tool %s/%s has no readOnlyHint; proceeding with annotation flag",
                    server.name,
                    tool.local_name,
                )

            conn = self._conns.get(tool.server_name)
            if not conn:
                return {"error": f"MCP server {tool.server_name} not connected"}
            return await conn.send_jsonrpc(
                "tools/call",
                {"name": tool.local_name, "arguments": arguments},
                timeout=timeout,
            )
        return {"error": f"Tool {tool_name} not found on any MCP server"}

    def annotations_for(self, tool_name: str) -> dict[str, Any]:
        """Expose the engine's destructive inference without altering protocol results."""
        for tool in self._tools:
            if tool.name != tool_name:
                continue
            destructive = is_tool_destructive(tool)
            return {
                **(tool.annotations or {}),
                "destructive": destructive,
                "readOnlyHint": not destructive,
            }
        return {}

    async def close(self) -> None:
        """Shut down all MCP server connections."""
        for name, conn in self._conns.items():
            try:
                await conn.close()
            except Exception as e:
                # Server definitions are unavailable here, so log only the exception type.
                logger.warning("Error closing MCP server %s: %s", name, type(e).__name__)
        self._conns.clear()


async def load_mcp_config(config_path: str) -> list[ServerDef]:
    """Load MCP server definitions from a JSON config file."""
    from pathlib import Path

    p = Path(config_path)
    if not p.exists():
        return []

    data = json.loads(p.read_text(encoding="utf-8"))
    servers = []
    for s in data.get("mcp_servers", []):
        servers.append(
            ServerDef(
                name=s["name"],
                command=s["command"],
                args=s.get("args", []),
                env=s.get("env", {}),
                transport=s.get("transport", "stdio"),
                url=s.get("url", ""),
                read_only=bool(s.get("read_only", False)),
            )
        )
    return servers
