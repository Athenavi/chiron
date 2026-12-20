"""部署级进程外扩展运行时（EXT-1 最小切片）：stdio JSON-RPC 2.0 与 workspace broker。

进程内部署扩展（``extensions.py``）与引擎共享失败域；本模块只新增**进程外**载体：
宿主以 ``create_subprocess_exec`` 启动清单声明的扩展进程，经 stdio 走换行分隔的
JSON-RPC 2.0（UTF-8），只支持 initialize / tools/list / tools/call 与宿主 broker。
为什么不用完整 MCP：部署扩展是部署者受信代码，不应混进用户级 MCP 的信任、配置与
采样/提示词路径。

宿主只把**实际注册成功**的工具计入报告；握手失败、协议错误、超时、进程退出一律
fail-closed 成工具错误/加载错误，绝不回退到进程内实现。workspace 访问一律经 broker
按当前 ``tool_call_id`` 授权，扩展拿不到宿主工作区路径或凭据。这是协作式能力边界
与审计，不是 OS 级隔离（严格隔离属于容器档）。
"""

from __future__ import annotations

import asyncio
import contextvars
import json
import logging
import math
import re
import shutil
import tempfile
from collections.abc import Iterator
from contextlib import contextmanager
from dataclasses import dataclass
from pathlib import Path
from typing import Any

from app.isolation_policy import is_secret_path, policy_from_context
from app.plugins.audit import record_plugin
from app.plugins.descriptor import PROVIDE_TOOL as _PROVIDE_TOOL
from app.plugins.descriptor import SOURCE_DEPLOYMENT as _SOURCE_DEPLOYMENT
from app.plugins.descriptor import ExtensionDescriptor
from app.tools.context import get_tool_call_id
from app.tools.sandbox import active_workspace_root

logger = logging.getLogger(__name__)

#: 宿主与扩展进程之间的协议版本（握手时必须一致，否则 fail-closed）。
IPC_PROTOCOL_VERSION = 1
DEFAULT_CALL_TIMEOUT_SECONDS = 10.0
DEFAULT_HANDSHAKE_TIMEOUT_SECONDS = 5.0
DEFAULT_MAX_LINE_BYTES = 256 * 1024
_MIN_LINE_BYTES = 64
_MAX_LINE_BYTES = 16 * 1024 * 1024
_MAX_TIMEOUT_SECONDS = 300.0

#: 宿主 broker 向扩展开放的工作区操作（initialize 的 host_capabilities 同源）。
_WORKSPACE_METHODS = frozenset({"workspace.read", "workspace.list", "workspace.write"})

#: 允许继承自宿主环境的基础变量；其余"看似凭据"的键在 spawn 前剔除。
_BASE_ENV_KEYS = frozenset(
    {"PATH", "SYSTEMROOT", "WINDIR", "COMSPEC", "TEMP", "TMP", "HOME", "USERPROFILE"}
)
_CREDENTIAL_KEY_MARKERS = (
    "SECRET",
    "TOKEN",
    "PASSWORD",
    "PASSWD",
    "API_KEY",
    "ACCESS_KEY",
    "PRIVATE_KEY",
    "AUTHORIZATION",
    "CREDENTIAL",
    "COOKIE",
)

#: 宿主效应捕获槽：`capture_host_effects()` 在工具调用作用域写入，broker 只向它追加
#: 自己真正完成的操作；扩展返回的 JSON 文本永远不进入这里。
_HOST_EFFECT_SINK: contextvars.ContextVar[list[dict[str, Any]] | None] = contextvars.ContextVar(
    "chiron_host_effect_sink", default=None
)


@contextmanager
def capture_host_effects() -> Iterator[list[dict[str, Any]]]:
    """在工具执行作用域内收集宿主 broker 效应记录（仅宿主代码可写）。"""
    sink: list[dict[str, Any]] = []
    token = _HOST_EFFECT_SINK.set(sink)
    try:
        yield sink
    finally:
        _HOST_EFFECT_SINK.reset(token)


@dataclass(frozen=True)
class ProcessSpec:
    """部署清单 ``processes`` 中一条进程扩展的声明（校验后的事实）。"""

    id: str
    version: str
    command: tuple[str, ...]
    call_timeout_seconds: float = DEFAULT_CALL_TIMEOUT_SECONDS
    handshake_timeout_seconds: float = DEFAULT_HANDSHAKE_TIMEOUT_SECONDS
    max_line_bytes: int = DEFAULT_MAX_LINE_BYTES


def _parse_timeout(
        value: Any,
        default: float,
        *,
        field_name: str,
        pid: str,
        errors: list[str],
) -> float | None:
    if value is None:
        return default
    if isinstance(value, bool) or not isinstance(value, (int, float)):
        errors.append(f"process {pid!r}: {field_name} must be a positive number")
        return None
    timeout = float(value)
    if not math.isfinite(timeout) or timeout <= 0 or timeout > _MAX_TIMEOUT_SECONDS:
        errors.append(
            f"process {pid!r}: {field_name} must be in (0, {_MAX_TIMEOUT_SECONDS:g}]"
        )
        return None
    return timeout


def _parse_line_limit(value: Any, *, pid: str, errors: list[str]) -> int | None:
    if value is None:
        return DEFAULT_MAX_LINE_BYTES
    if isinstance(value, bool) or not isinstance(value, int):
        errors.append(f"process {pid!r}: max_line_bytes must be an integer")
        return None
    if value < _MIN_LINE_BYTES or value > _MAX_LINE_BYTES:
        errors.append(
            f"process {pid!r}: max_line_bytes must be in [{_MIN_LINE_BYTES}, {_MAX_LINE_BYTES}]"
        )
        return None
    return value


def parse_process_specs(raw: Any, errors: list[str]) -> list[ProcessSpec]:
    """解析清单 ``processes``；单条非法只记录错误并跳过（条目级 fail-soft）。"""
    if raw is None:
        return []
    if not isinstance(raw, list):
        errors.append("deployment manifest 'processes' must be a list")
        return []
    specs: list[ProcessSpec] = []
    seen_ids: set[str] = set()
    for index, item in enumerate(raw):
        if not isinstance(item, dict):
            errors.append(f"process entry #{index} is not an object")
            continue
        raw_id = item.get("id")
        if not isinstance(raw_id, str) or not raw_id.strip():
            errors.append(f"process entry #{index} missing a non-empty 'id'")
            continue
        pid = raw_id.strip()
        if pid in seen_ids:
            errors.append(f"process {pid!r}: duplicate id")
            continue
        command_raw = item.get("command")
        if (
                not isinstance(command_raw, list)
                or not command_raw
                or not all(isinstance(arg, str) and arg for arg in command_raw)
        ):
            errors.append(f"process {pid!r}: 'command' must be a non-empty list of strings")
            continue
        version_raw = item.get("version", "")
        if version_raw is None:
            version = ""
        elif isinstance(version_raw, str):
            version = version_raw.strip()
        else:
            errors.append(f"process {pid!r}: 'version' must be a string")
            continue
        call_timeout = _parse_timeout(
            item.get("call_timeout_seconds"),
            DEFAULT_CALL_TIMEOUT_SECONDS,
            field_name="call_timeout_seconds",
            pid=pid,
            errors=errors,
        )
        handshake_timeout = _parse_timeout(
            item.get("handshake_timeout_seconds"),
            DEFAULT_HANDSHAKE_TIMEOUT_SECONDS,
            field_name="handshake_timeout_seconds",
            pid=pid,
            errors=errors,
        )
        max_line = _parse_line_limit(item.get("max_line_bytes"), pid=pid, errors=errors)
        if call_timeout is None or handshake_timeout is None or max_line is None:
            continue
        seen_ids.add(pid)
        specs.append(
            ProcessSpec(
                id=pid,
                version=version,
                command=tuple(command_raw),
                call_timeout_seconds=call_timeout,
                handshake_timeout_seconds=handshake_timeout,
                max_line_bytes=max_line,
            )
        )
    return specs


def _valid_tool_schema(schema: Any) -> bool:
    """工具声明必须是可用的对象型 JSON Schema（不做完整元模式校验，只挡明显非法）。"""
    if not isinstance(schema, dict):
        return False
    if "type" in schema and schema["type"] != "object":
        return False
    if "properties" in schema and not isinstance(schema["properties"], dict):
        return False
    required = schema.get("required")
    if required is not None and (
            not isinstance(required, list) or not all(isinstance(name, str) for name in required)
    ):
        return False
    return True


class _ProtocolError(Exception):
    """协议帧/通道错误（终止进程或拒绝该次请求，不伪造工具结果）。"""


class _RemoteError(Exception):
    """扩展在 JSON-RPC 响应里返回的 error（工具级错误，不等于协议故障）。"""


class _PathDeniedError(Exception):
    """工作区相对路径不合法或越界。"""


class _BrokerError(Exception):
    """broker 拒绝/失败；code 为 JSON-RPC 错误码，message 不得含宿主绝对路径。"""

    def __init__(self, message: str, code: int = -32000) -> None:
        super().__init__(message)
        self.code = code


@dataclass
class _ActiveCall:
    tool_call_id: str
    root: Path
    isolated_credentials: bool
    effect_sink: list[dict[str, Any]] | None


def _persistent_env() -> dict[str, str]:
    """仅保留基础变量 + 隔离/出网注入，剔除任何看似凭据的宿主环境键。

    ``sandboxed_env`` 的 HOME/TEMP 指向沙箱工作区，不能直接交给进程外扩展（会泄漏
    绝对工作区路径）；这里把四个目录变量改到宿主临时目录，并剔除凭据键。
    """
    from app.tools.sandbox import sandboxed_env

    env = dict(sandboxed_env())
    temp_dir = Path(tempfile.mkdtemp(prefix="chiron-ipc-"))
    for key in ("HOME", "USERPROFILE", "TEMP", "TMP"):
        if key in env:
            env[key] = str(temp_dir)
    for key in list(env):
        # 隔离策略与协作式出网代理自身的键需要保留（EG-1 offline 合规依赖它们）。
        if key.startswith(("CHIRON_", "isolation_")):
            continue
        upper = key.upper()
        if any(marker in upper for marker in _CREDENTIAL_KEY_MARKERS):
            env.pop(key, None)
    return env


def _ipc_child_env() -> tuple[dict[str, str], Path]:
    """构造扩展进程环境，并返回需要随进程回收的宿主临时目录。"""
    env = _persistent_env()
    temp_dir = next(Path(value) for key, value in env.items() if key == "HOME")
    return env, temp_dir


_DRIVE_RE = re.compile(r"^[A-Za-z]:")


def _resolve_workspace_rel(
        root: Path, raw: Any, *, allow_root: bool
) -> tuple[Path, str]:
    """把扩展给的路径限制为工作区相对路径；拒绝绝对路径、``..``、盘符/流后缀与逃逸。

    返回值第二项是规范化相对路径（证据 target 用它，不含宿主绝对路径）。
    """
    if not isinstance(raw, str):
        raise _PathDeniedError("path must be a string")
    if "\x00" in raw:
        raise _PathDeniedError("path contains NUL")
    normalized = raw.replace("\\", "/")
    if normalized.startswith("/") or _DRIVE_RE.match(normalized):
        raise _PathDeniedError("absolute paths are not allowed")
    parts: list[str] = []
    for part in normalized.split("/"):
        if part in ("", "."):
            continue
        if part == "..":
            raise _PathDeniedError("parent traversal is not allowed")
        if ":" in part:
            raise _PathDeniedError("drive or alternate stream names are not allowed")
        parts.append(part)
    if not parts:
        if not allow_root:
            raise _PathDeniedError("path must name a workspace entry")
        rel = "."
        candidate = root
    else:
        rel = "/".join(parts)
        candidate = root.joinpath(*parts)
    try:
        resolved = candidate.resolve()
    except OSError:
        raise _PathDeniedError("path cannot be resolved") from None
    if resolved != root and not resolved.is_relative_to(root):
        raise _PathDeniedError("path escapes the workspace")
    if resolved == root and not allow_root:
        raise _PathDeniedError("path must name a workspace entry")
    return resolved, rel


def _resolved_rel(root: Path, resolved: Path) -> str:
    """把已解析目标换回工作区相对路径（失败时退回 '.'）。"""
    if resolved == root:
        return "."
    try:
        return resolved.relative_to(root).as_posix()
    except ValueError:
        return "."


class IpcExtensionProcess:
    """一条进程外部署扩展的生命周期与 JSON-RPC 通道。"""

    def __init__(self, spec: ProcessSpec, root: Path) -> None:
        self.spec = spec
        self.root = Path(root).resolve()
        self.proc: asyncio.subprocess.Process | None = None
        self._job: Any = None
        self._temp_dir: Path | None = None
        self._reader_task: asyncio.Task[None] | None = None
        self._stderr_task: asyncio.Task[None] | None = None
        self._bg_tasks: set[asyncio.Task[None]] = set()
        self._pending: dict[int, asyncio.Future[Any]] = {}
        self._next_id = 1
        self._write_lock = asyncio.Lock()
        self._call_lock = asyncio.Lock()
        self._active: _ActiveCall | None = None
        self._closed = False
        self._broken_reason = ""

    async def launch(self) -> list[Any]:
        """spawn + initialize + tools/list；任何一步失败都 kill 并向上抛（fail-closed）。"""
        await self._spawn()
        self._reader_task = asyncio.create_task(self._read_loop())
        self._stderr_task = asyncio.create_task(self._drain_stderr())
        try:
            init = await self._request(
                "initialize",
                {
                    "protocol_version": IPC_PROTOCOL_VERSION,
                    "extension_id": self.spec.id,
                    "extension_version": self.spec.version,
                    "host_capabilities": sorted(_WORKSPACE_METHODS),
                },
                timeout=self.spec.handshake_timeout_seconds,
            )
            if not isinstance(init, dict):
                raise _ProtocolError("initialize result must be an object")
            if init.get("protocol_version") != IPC_PROTOCOL_VERSION:
                raise _ProtocolError("protocol_version mismatch")
            listed = await self._request(
                "tools/list", {}, timeout=self.spec.handshake_timeout_seconds
            )
            if not isinstance(listed, dict) or not isinstance(listed.get("tools"), list):
                raise _ProtocolError("tools/list result must contain a 'tools' list")
            return list(listed["tools"])
        except Exception:
            await self.close()
            raise

    async def _spawn(self) -> None:
        env, temp_dir = _ipc_child_env()
        self._temp_dir = temp_dir
        try:
            proc = await asyncio.create_subprocess_exec(
                *self.spec.command,
                stdin=asyncio.subprocess.PIPE,
                stdout=asyncio.subprocess.PIPE,
                stderr=asyncio.subprocess.PIPE,
                cwd=str(self.root),
                env=env,
                limit=self.spec.max_line_bytes + 2,
            )
        except Exception:
            self._release_resources()
            raise
        self.proc = proc
        try:
            from app.isolation import COMMAND_LIMITS, attach_job

            self._job = attach_job(proc, COMMAND_LIMITS, label=f"deploy-ipc:{self.spec.id}")
        except Exception as exc:
            # 隔离是增强不是前提：挂 Job 失败只告警，进程仍可运行（与 hook/MCP 一致）。
            logger.warning("deployment extension %s job attach failed: %s", self.spec.id, exc)
        logger.info(
            "deployment extension process started: id=%s pid=%s",
            self.spec.id,
            getattr(proc, "pid", None),
        )

    async def _send_frame(self, payload: dict[str, Any]) -> None:
        proc = self.proc
        if proc is None or proc.stdin is None or self._closed:
            raise _ProtocolError("extension process is not running")
        data = (
                json.dumps(payload, ensure_ascii=False, separators=(",", ":")).encode("utf-8") + b"\n"
        )
        async with self._write_lock:
            try:
                proc.stdin.write(data)
                await proc.stdin.drain()
            except (BrokenPipeError, ConnectionError, OSError):
                raise _ProtocolError("extension stdin is closed") from None

    async def _request(self, method: str, params: dict[str, Any], *, timeout: float) -> Any:
        if self._broken_reason:
            raise RuntimeError(self._broken_reason)
        proc = self.proc
        if self._closed or proc is None or proc.returncode is not None:
            raise RuntimeError("extension process is not running")
        req_id = self._next_id
        self._next_id += 1
        fut: asyncio.Future[Any] = asyncio.get_running_loop().create_future()
        self._pending[req_id] = fut
        try:
            await self._send_frame(
                {"jsonrpc": "2.0", "id": req_id, "method": method, "params": params}
            )
            return await asyncio.wait_for(fut, timeout=timeout)
        except TimeoutError:
            reason = f"extension {method} timed out after {timeout:g}s"
            await self._abort(reason)
            raise RuntimeError(reason) from None
        except _RemoteError:
            raise
        except _ProtocolError as exc:
            reason = f"extension {method} protocol error: {exc}"
            await self._abort(reason)
            raise RuntimeError(reason) from None
        except asyncio.CancelledError:
            self._broken_reason = self._broken_reason or "tool call cancelled"
            asyncio.create_task(self.close())
            raise
        finally:
            self._pending.pop(req_id, None)

    async def _read_loop(self) -> None:
        proc = self.proc
        if proc is None or proc.stdout is None:
            return
        try:
            while True:
                try:
                    raw = await proc.stdout.readuntil(b"\n")
                except asyncio.IncompleteReadError:
                    await self._on_stream_closed("extension process exited")
                    return
                except asyncio.LimitOverrunError:
                    await self._abort(
                        f"protocol line exceeds limit {self.spec.max_line_bytes} bytes"
                    )
                    return
                payload = raw[:-1]
                if payload.endswith(b"\r"):
                    payload = payload[:-1]
                if len(payload) > self.spec.max_line_bytes:
                    await self._abort(
                        f"protocol line exceeds limit {self.spec.max_line_bytes} bytes"
                    )
                    return
                if not payload.strip():
                    continue
                try:
                    msg = json.loads(payload.decode("utf-8"))
                except (UnicodeDecodeError, json.JSONDecodeError):
                    await self._abort("malformed protocol frame")
                    return
                if not isinstance(msg, dict) or msg.get("jsonrpc") != "2.0":
                    await self._abort("malformed JSON-RPC message")
                    return
                if "method" in msg:
                    method = msg.get("method")
                    if not isinstance(method, str) or not method:
                        await self._abort("malformed JSON-RPC method")
                        return
                    if "id" not in msg:
                        continue
                    task = asyncio.create_task(
                        self._handle_broker_request(msg, self._active)
                    )
                    self._bg_tasks.add(task)
                    task.add_done_callback(self._bg_tasks.discard)
                    continue
                msg_id = msg.get("id")
                if isinstance(msg_id, bool) or not isinstance(msg_id, (int, str)):
                    await self._abort("malformed JSON-RPC response id")
                    return
                fut = None
                if isinstance(msg_id, int):
                    fut = self._pending.get(msg_id)
                if fut is None or fut.done():
                    continue
                if "error" in msg:
                    err = msg.get("error")
                    message = err.get("message") if isinstance(err, dict) else None
                    fut.set_exception(
                        _RemoteError(str(message)[:500] if message else "extension error")
                    )
                elif "result" in msg:
                    fut.set_result(msg.get("result"))
                else:
                    await self._abort("malformed JSON-RPC response")
                    return
        except asyncio.CancelledError:
            raise
        except Exception as exc:
            await self._abort(f"protocol loop failed: {type(exc).__name__}")

    async def _drain_stderr(self) -> None:
        proc = self.proc
        if proc is None or proc.stderr is None:
            return
        tail = b""
        try:
            while True:
                chunk = await proc.stderr.read(4096)
                if not chunk:
                    return
                tail = (tail + chunk)[-1024:]
        except asyncio.CancelledError:
            raise
        except Exception:
            return
        finally:
            if tail:
                logger.debug(
                    "deployment extension %s stderr: %s",
                    self.spec.id,
                    tail.decode("utf-8", "replace").strip()[-500:],
                )

    async def _handle_broker_request(
            self, msg: dict[str, Any], active: _ActiveCall | None
    ) -> None:
        req_id = msg.get("id")
        method = msg.get("method")
        params = msg.get("params", {})
        response: dict[str, Any]
        if not isinstance(params, dict):
            response = {
                "jsonrpc": "2.0",
                "id": req_id,
                "error": {"code": -32602, "message": "invalid params"},
            }
        elif method not in _WORKSPACE_METHODS:
            response = {
                "jsonrpc": "2.0",
                "id": req_id,
                "error": {"code": -32601, "message": "method not found"},
            }
        elif active is None:
            response = {
                "jsonrpc": "2.0",
                "id": req_id,
                "error": {
                    "code": -32001,
                    "message": "no_active_tool_call: broker requests require an active tool call",
                },
            }
        else:
            try:
                result = await self._broker_workspace(str(method), params, active)
                response = {"jsonrpc": "2.0", "id": req_id, "result": result}
            except _BrokerError as exc:
                response = {
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "error": {"code": exc.code, "message": str(exc)},
                }
            except Exception as exc:
                logger.warning(
                    "deployment extension %s broker failure: %s", self.spec.id, type(exc).__name__
                )
                response = {
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "error": {"code": -32000, "message": "workspace operation failed"},
                }
        try:
            await self._send_frame(response)
        except _ProtocolError:
            pass

    async def _broker_workspace(
            self, method: str, params: dict[str, Any], active: _ActiveCall
    ) -> dict[str, Any]:
        raw_path = params.get("path")
        if method == "workspace.list" and raw_path is None:
            raw_path = "."
        try:
            target, rel = _resolve_workspace_rel(
                active.root, raw_path, allow_root=(method == "workspace.list")
            )
        except _PathDeniedError as exc:
            raise _BrokerError(f"workspace_path_denied: {exc}", -32003) from None
        resolved_rel = _resolved_rel(active.root, target)
        if active.isolated_credentials and (
                is_secret_path(rel) or is_secret_path(resolved_rel)
        ):
            raise _BrokerError(
                "isolation_credential_denied: project secret paths are not accessible "
                "under credential policy isolated",
                -32003,
            )
        kind = "mutation" if method == "workspace.write" else "read"
        if method == "workspace.write":
            content = params.get("content")
            if not isinstance(content, str):
                raise _BrokerError("invalid_arguments: content must be a string", -32602)
            try:
                if target.exists() and target.is_dir():
                    raise IsADirectoryError("target is a directory")
                data = content.encode("utf-8")
                target.parent.mkdir(parents=True, exist_ok=True)
                target.write_bytes(data)
            except (OSError, UnicodeError) as exc:
                self._record_effect(active, kind, False, rel)
                self._record_write_audit(rel, success=False, error=type(exc).__name__)
                raise _BrokerError(
                    "workspace_write_failed: cannot write target", -32000
                ) from None
            self._record_effect(active, kind, True, rel)
            self._record_write_audit(rel, success=True, error=None)
            return {"path": rel, "bytes": len(data)}
        if method == "workspace.read":
            try:
                if not target.is_file():
                    raise FileNotFoundError("target is not a regular file")
                text = target.read_bytes().decode("utf-8")
            except (OSError, UnicodeDecodeError):
                self._record_effect(active, kind, False, rel)
                raise _BrokerError(
                    "workspace_read_failed: cannot read target as UTF-8 text", -32000
                ) from None
            self._record_effect(active, kind, True, rel)
            return {"path": rel, "content": text}
        try:
            if not target.is_dir():
                raise NotADirectoryError("target is not a directory")
            entries: list[dict[str, str]] = []
            for child in sorted(target.iterdir(), key=lambda item: item.name):
                child_rel = child.name if rel == "." else f"{rel}/{child.name}"
                if active.isolated_credentials:
                    try:
                        child_resolved = child.resolve()
                    except OSError:
                        continue
                    if child_resolved != active.root and not child_resolved.is_relative_to(
                            active.root
                    ):
                        continue
                    if is_secret_path(child_rel) or is_secret_path(
                            _resolved_rel(active.root, child_resolved)
                    ):
                        continue
                try:
                    kind_name = "dir" if child.is_dir() else "file"
                except OSError:
                    kind_name = "file"
                entries.append({"name": child.name, "kind": kind_name})
        except OSError:
            self._record_effect(active, kind, False, rel)
            raise _BrokerError("workspace_list_failed: cannot list target", -32000) from None
        self._record_effect(active, kind, True, rel)
        return {"path": rel, "entries": entries}

    def _record_effect(self, active: _ActiveCall, kind: str, ok: bool, target: str) -> None:
        if active.effect_sink is not None:
            active.effect_sink.append(
                {
                    "tool_call_id": active.tool_call_id,
                    "kind": kind,
                    "ok": bool(ok),
                    "target": target,
                }
            )

    def _record_write_audit(self, rel: str, *, success: bool, error: str | None) -> None:
        try:
            record_plugin(
                plugin=self.spec.id,
                action="workspace.write",
                success=success,
                error=error,
                input_keys=["path", "content"],
            )
        except Exception as exc:
            logger.debug("deployment extension audit failed: %s", exc)
        logger.info(
            "deployment extension workspace.write id=%s path=%s success=%s",
            self.spec.id,
            rel,
            success,
        )

    async def call_tool(self, tool_name: str, arguments: dict[str, Any]) -> dict[str, Any]:
        """经当前进程调用一个工具；任何协议/超时/退出都返回错误字典（fail-closed）。"""
        async with self._call_lock:
            if self._closed or self._broken_reason:
                return {
                    "error": (
                        "deployment extension unavailable: "
                        f"{self._broken_reason or 'closed'}"
                    )
                }
            try:
                root = Path(active_workspace_root()).resolve()
            except Exception as exc:
                return {"error": f"workspace unavailable: {type(exc).__name__}"}
            try:
                isolated = bool(policy_from_context().isolated_credentials)
            except Exception:
                # 策略不可读时按最严凭据档处理（fail-closed）。
                isolated = True
            active = _ActiveCall(
                tool_call_id=get_tool_call_id(),
                root=root,
                isolated_credentials=isolated,
                effect_sink=_HOST_EFFECT_SINK.get(),
            )
            self._active = active
            try:
                result = await self._request(
                    "tools/call",
                    {
                        "name": tool_name,
                        "arguments": arguments if isinstance(arguments, dict) else {},
                        "tool_call_id": active.tool_call_id,
                    },
                    timeout=self.spec.call_timeout_seconds,
                )
            except _RemoteError as exc:
                return {"error": f"extension tool error: {str(exc)[:500]}"}
            except Exception as exc:
                return {"error": f"extension tool unavailable: {str(exc)[:500]}"}
            finally:
                self._active = None
            if isinstance(result, dict):
                return result
            return {"error": "extension tool returned a non-object result"}

    def _fail_all(self, reason: str) -> None:
        for fut in list(self._pending.values()):
            if not fut.done():
                fut.set_exception(RuntimeError(reason))

    async def _abort(self, reason: str) -> None:
        if not self._broken_reason:
            self._broken_reason = reason
        self._fail_all(self._broken_reason)
        logger.warning("deployment extension %s aborted: %s", self.spec.id, self._broken_reason)
        await self.close()

    async def _on_stream_closed(self, reason: str) -> None:
        if self._closed:
            return
        self._broken_reason = self._broken_reason or reason
        self._fail_all(self._broken_reason)
        logger.warning(
            "deployment extension %s stopped: %s", self.spec.id, self._broken_reason
        )
        self._cancel_bg_tasks()
        self._release_resources()

    def _cancel_bg_tasks(self) -> None:
        current = asyncio.current_task()
        for task in list(self._bg_tasks):
            if task is not current:
                task.cancel()

    def _release_resources(self) -> None:
        job, self._job = self._job, None
        if job is not None:
            try:
                job.close()
            except Exception as exc:
                logger.debug("deployment extension job close failed: %s", exc)
        temp_dir, self._temp_dir = self._temp_dir, None
        if temp_dir is not None:
            shutil.rmtree(temp_dir, ignore_errors=True)
        proc = self.proc
        if proc is not None and proc.stdin is not None:
            try:
                proc.stdin.close()
            except Exception:
                pass

    async def close(self) -> None:
        """终止扩展进程树并释放 Job/临时目录；幂等。"""
        if self._closed:
            self._fail_all(self._broken_reason or "extension process closed")
            self._release_resources()
            return
        self._closed = True
        self._broken_reason = self._broken_reason or "extension process closed"
        self._fail_all(self._broken_reason)
        proc = self.proc
        if proc is not None and proc.returncode is None:
            try:
                proc.kill()
            except (ProcessLookupError, OSError):
                pass
            try:
                await asyncio.wait_for(proc.wait(), timeout=2.0)
            except Exception:
                pass
        current = asyncio.current_task()
        waiter = self._reader_task
        tasks = [
            task
            for task in (self._stderr_task, *self._bg_tasks, waiter)
            if task is not None and task is not current
        ]
        for task in tasks:
            task.cancel()
        if tasks:
            await asyncio.gather(*tasks, return_exceptions=True)
        self._release_resources()


_ACTIVE_PROCESSES: list[IpcExtensionProcess] = []


async def shutdown_deployment_processes() -> None:
    """关闭所有进程外部署扩展（lifespan 关停段调用；幂等）。"""
    processes, _ACTIVE_PROCESSES[:] = list(_ACTIVE_PROCESSES), []
    for runtime in processes:
        try:
            await runtime.close()
        except Exception as exc:
            logger.warning(
                "deployment extension %s shutdown failed: %s", runtime.spec.id, exc
            )


def _handler_for(runtime: IpcExtensionProcess, tool_name: str) -> Any:
    async def _handler(**kwargs: Any) -> dict[str, Any]:
        return await runtime.call_tool(tool_name, kwargs)

    return _handler


async def start_deployment_processes(report: Any, registry: Any, *, root: Path) -> None:
    """启动清单声明的进程扩展，把实际注册成功的工具与描述符写回 ``report``。

    条目级失败仍 fail-soft（记录 ``report.errors``）；握手失败不会注册任何工具，
    也不会回退到进程内实现。
    """
    for spec in list(report.pending_processes):
        runtime = IpcExtensionProcess(spec, root)
        try:
            listed = await runtime.launch()
        except Exception as exc:
            report.errors.append(f"deployment process {spec.id!r}: launch failed: {exc}")
            continue
        registered: list[str] = []
        for raw in listed:
            if not isinstance(raw, dict):
                report.errors.append(f"deployment process {spec.id!r} tool entry is not an object")
                continue
            name = raw.get("name")
            if not isinstance(name, str) or not name.strip():
                report.errors.append(f"deployment process {spec.id!r}: tool entry missing 'name'")
                continue
            description_raw = raw.get("description", "")
            description = description_raw if isinstance(description_raw, str) else ""
            schema = raw.get("parameters", {"type": "object"})
            if not _valid_tool_schema(schema):
                report.errors.append(
                    f"deployment process {spec.id!r} tool {name!r}: invalid JSON Schema"
                )
                continue
            if registry.get(name) is not None:
                report.errors.append(
                    f"deployment process {spec.id!r} tool {name!r}: name collision"
                )
                continue
            registry.register(
                name,
                description,
                schema,
                _handler_for(runtime, name),
                source=_SOURCE_DEPLOYMENT,
                concurrency_safe=False,
                destructive=True,
                read_only=False,
            )
            registered.append(name)
        if not registered:
            report.errors.append(f"deployment process {spec.id!r}: no tools registered")
            await runtime.close()
            continue
        _ACTIVE_PROCESSES.append(runtime)
        report.loaded_tools.extend(registered)
        report.descriptors.append(
            ExtensionDescriptor(
                id=spec.id,
                version=spec.version,
                source=_SOURCE_DEPLOYMENT,
                provides=(_PROVIDE_TOOL,),
                entry=f"process:{spec.id}",
            )
        )
