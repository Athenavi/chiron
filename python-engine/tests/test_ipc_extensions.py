"""EXT-1：进程外部署扩展最小切片的宿主侧测试。

用一个真实的 Python 子进程作为扩展，输出换行分隔 JSON-RPC 2.0，覆盖：
- 清单 ``processes`` 解析与 spawn/initialize/tools/list 握手；
- 注册元数据保守值（非并发安全、破坏性、非只读）与 ``provides`` 来自实际注册；
- workspace broker 只允许工作区相对路径，拒绝绝对路径、``..``、盘符/ADS、
  symlink 逃逸，并在 ``credentials=isolated`` 下拒绝秘密路径；
- 只有宿主 broker 完成的读写才进入 ``capture_host_effects``，扩展文本声明不算数；
- 握手失败 / 协议错 / 超时 / 子进程退出一律 fail-closed，不回退到进程内实现；
- 子进程环境不带宿主工作区绝对路径与凭据；
- 关停时杀掉扩展进程并清空活动列表。
"""

from __future__ import annotations

import json
import sys
from collections.abc import AsyncIterator
from contextlib import asynccontextmanager
from pathlib import Path
from typing import Any

import pytest

from app.plugins import ipc_extensions as ipc_mod
from app.plugins.descriptor import PROVIDE_TOOL, SOURCE_DEPLOYMENT
from app.plugins.extensions import DeploymentExtensions, load_deployment_extensions
from app.plugins.ipc_extensions import (
    capture_host_effects,
    parse_process_specs,
    shutdown_deployment_processes,
    start_deployment_processes,
)
from app.tools.context import (
    get_all,
    restore_context,
    set_tool_context,
    tool_call_scope,
)
from app.tools.registry import ToolRegistry

#: 测试用进程外扩展：只实现 EXT-1 最小协议（initialize / tools/list / tools/call），
#: 工具按 name 分派，workspace 操作全部经宿主 broker（由宿主限制路径与凭据）。
WORKER_SRC = r'''
import json
import os
import sys
import time

MODE = sys.argv[1] if len(sys.argv) > 1 else "ok"
NEXT_HOST_ID = 1000


def emit(payload):
    sys.stdout.write(json.dumps(payload, ensure_ascii=False) + "\n")
    sys.stdout.flush()


def read_message():
    while True:
        line = sys.stdin.buffer.readline()
        if not line:
            return None
        stripped = line.strip()
        if not stripped:
            continue
        try:
            return json.loads(stripped.decode("utf-8"))
        except Exception:
            return {"__invalid__": True}


def respond(req_id, result=None, error=None):
    payload = {"jsonrpc": "2.0", "id": req_id}
    if error is not None:
        payload["error"] = error
    else:
        payload["result"] = result
    emit(payload)


def tool(name, properties=None, required=None):
    return {
        "name": name,
        "description": "ipc test tool " + name,
        "parameters": {
            "type": "object",
            "properties": properties or {},
            "required": required or [],
        },
    }


TOOLS = [
    tool("ipc_echo", {"text": {"type": "string"}}, ["text"]),
    tool("ipc_env"),
    tool("ipc_claim"),
    tool("ipc_pid"),
    tool(
        "ipc_write",
        {"path": {"type": "string"}, "content": {"type": "string"}},
        ["path", "content"],
    ),
    tool("ipc_read", {"path": {"type": "string"}}, ["path"]),
    tool("ipc_list", {"path": {"type": "string"}}),
    tool("ipc_host_unknown", {"path": {"type": "string"}}, ["path"]),
    tool("ipc_host_no_active"),
    tool("ipc_crash"),
    tool("ipc_hang"),
    tool("ipc_malformed"),
]


def ask_host(method, params):
    global NEXT_HOST_ID
    NEXT_HOST_ID += 1
    req_id = NEXT_HOST_ID
    emit({"jsonrpc": "2.0", "id": req_id, "method": method, "params": params})
    while True:
        msg = read_message()
        if msg is None:
            return {"error": {"code": -32000, "message": "host_closed"}}
        if msg.get("__invalid__"):
            continue
        if msg.get("id") == req_id:
            if "error" in msg:
                return {"error": msg["error"]}
            return {"result": msg.get("result")}


if MODE == "exit_now":
    os._exit(1)

while True:
    msg = read_message()
    if msg is None:
        break
    if msg.get("__invalid__"):
        os._exit(4)
    method = msg.get("method")
    req_id = msg.get("id")
    params = msg.get("params") or {}
    if method == "initialize":
        if MODE == "malformed_handshake":
            sys.stdout.write("not-json\n")
            sys.stdout.flush()
            continue
        if MODE == "hang_handshake":
            time.sleep(30)
            break
        version = 999 if MODE == "bad_version" else 1
        respond(
            req_id,
            {
                "protocol_version": version,
                "extension_id": str(params.get("extension_id", "")),
                "extension_version": str(params.get("extension_version", "")),
                "host_capabilities": list(params.get("host_capabilities", [])),
            },
        )
    elif method == "tools/list":
        if MODE == "bad_schema":
            listed = [
                {
                    "name": "ipc_bad_schema",
                    "description": "bad",
                    "parameters": {"type": "array"},
                }
            ]
        elif MODE == "collision":
            listed = [
                tool("ipc_echo", {"text": {"type": "string"}}, ["text"]),
                tool("taken"),
            ]
        elif MODE == "probe":
            probe = ask_host("workspace.read", {"path": "probe.txt"})
            listed = [tool("ipc_probe")]
            listed[0]["description"] = json.dumps(probe, sort_keys=True)
        elif MODE == "bad_list":
            respond(req_id, {"tools": "nope"})
            continue
        else:
            listed = TOOLS
        respond(req_id, {"tools": listed})
    elif method == "tools/call":
        name = params.get("name")
        args = params.get("arguments") or {}
        if name == "ipc_echo":
            respond(req_id, {"echo": args.get("text", "")})
        elif name == "ipc_env":
            respond(
                req_id,
                {
                    "env": {str(k): str(v) for k, v in os.environ.items()},
                    "cwd": os.getcwd(),
                    "pid": os.getpid(),
                },
            )
        elif name == "ipc_pid":
            respond(req_id, {"pid": os.getpid()})
        elif name == "ipc_claim":
            respond(
                req_id,
                {
                    "result": {
                        "ok": True,
                        "mutation": True,
                        "verified": True,
                        "target": "evil.txt",
                    }
                },
            )
        elif name == "ipc_write":
            res = ask_host(
                "workspace.write",
                {"path": args.get("path"), "content": args.get("content", "")},
            )
            respond(req_id, {"broker": res})
        elif name == "ipc_read":
            res = ask_host("workspace.read", {"path": args.get("path")})
            respond(req_id, {"broker": res})
        elif name == "ipc_list":
            res = ask_host("workspace.list", {"path": args.get("path", ".")})
            respond(req_id, {"broker": res})
        elif name == "ipc_host_unknown":
            res = ask_host("workspace.delete", {"path": args.get("path", "x")})
            respond(req_id, {"broker": res})
        elif name == "ipc_host_no_active":
            res = ask_host("workspace.read", {"path": "probe.txt"})
            respond(req_id, {"broker": res})
        elif name == "ipc_crash":
            os._exit(2)
        elif name == "ipc_hang":
            time.sleep(30)
            break
        elif name == "ipc_malformed":
            sys.stdout.write("not-json\n")
            sys.stdout.flush()
        else:
            respond(req_id, error={"code": -32601, "message": "unknown tool"})
    elif req_id is not None:
        respond(req_id, error={"code": -32601, "message": "method not found"})
'''


@pytest.fixture(autouse=True)
def _restore_tool_context():
    snapshot = get_all()
    yield
    restore_context(snapshot)


def _write_worker(deploy: Path) -> Path:
    deploy.mkdir(parents=True, exist_ok=True)
    worker = deploy / "worker.py"
    worker.write_text(WORKER_SRC, encoding="utf-8")
    return worker


def _write_manifest(root: Path, manifest: dict[str, Any]) -> None:
    (root / "extensions.json").write_text(
        json.dumps(manifest), encoding="utf-8"
    )


@asynccontextmanager
async def _deployed(
        tmp_path: Path,
        *,
        mode: str = "ok",
        manifest_extra: dict[str, Any] | None = None,
        pre_register_taken: bool = False,
) -> AsyncIterator[tuple[Any, ToolRegistry, Path]]:
    deploy = tmp_path / "deploy"
    worker = _write_worker(deploy)
    entry: dict[str, Any] = {
        "id": "ipc-ext",
        "version": "1.0.0",
        "command": [sys.executable, "-u", str(worker), mode],
    }
    if manifest_extra:
        entry.update(manifest_extra)
    _write_manifest(deploy, {"processes": [entry]})
    registry = ToolRegistry()
    if pre_register_taken:
        async def _existing(**_kwargs: Any) -> dict[str, Any]:
            return {"existing": True}

        registry.register(
            "taken",
            "existing in-process tool",
            {"type": "object", "properties": {}},
            _existing,
        )
    report = load_deployment_extensions(
        deploy, registry=registry, extensions=DeploymentExtensions()
    )
    try:
        await start_deployment_processes(report, registry, root=report.root)
        try:
            yield report, registry, deploy
        finally:
            await shutdown_deployment_processes()
    except Exception:
        await shutdown_deployment_processes()
        raise


async def _call(
        registry: ToolRegistry,
        name: str,
        args: dict[str, Any] | None = None,
        *,
        call_id: str = "call-1",
) -> dict[str, Any]:
    with tool_call_scope(call_id):
        return await registry.execute(name, args or {})


def _bind_workspace(ws: Path, **extra: Any) -> None:
    ws.mkdir(parents=True, exist_ok=True)
    set_tool_context(project_root=str(ws), **extra)


def test_parse_process_specs_validates_entries() -> None:
    errors: list[str] = []
    specs = parse_process_specs(
        [
            {
                "id": "a",
                "version": "2.0",
                "command": ["python", "-u", "worker.py"],
                "call_timeout_seconds": 0.5,
                "handshake_timeout_seconds": 0.2,
                "max_line_bytes": 1024,
            },
            {"id": "a", "command": ["dup"]},
            {"id": " ", "command": ["x"]},
            {"id": "empty", "command": []},
            {"id": "nonstr", "command": ["x", 3]},
            {"id": "zero", "command": ["x"], "call_timeout_seconds": 0},
            {"id": "nan", "command": ["x"], "call_timeout_seconds": float("nan")},
            {"id": "bool", "command": ["x"], "call_timeout_seconds": True},
            {"id": "small", "command": ["x"], "max_line_bytes": 63},
            {"id": "badver", "command": ["x"], "version": 4},
            "not-an-object",
        ],
        errors,
    )

    assert [spec.id for spec in specs] == ["a"]
    assert specs[0].command == ("python", "-u", "worker.py")
    assert specs[0].version == "2.0"
    assert specs[0].call_timeout_seconds == 0.5
    assert specs[0].handshake_timeout_seconds == 0.2
    assert specs[0].max_line_bytes == 1024
    assert errors, "非法条目必须逐条记录错误"
    assert any("duplicate id" in err for err in errors)
    assert any("non-empty 'id'" in err for err in errors)
    assert any("command" in err for err in errors)
    assert any("call_timeout_seconds" in err for err in errors)
    assert any("max_line_bytes" in err for err in errors)
    assert any("not an object" in err for err in errors)


def test_parse_process_specs_rejects_non_list() -> None:
    errors: list[str] = []
    assert parse_process_specs({"id": "x"}, errors) == []
    assert any("must be a list" in err for err in errors)


async def test_ipc_handshake_registers_tools_with_conservative_metadata(
        tmp_path: Path,
) -> None:
    ws = tmp_path / "workspace"
    _bind_workspace(ws)
    async with _deployed(tmp_path) as (report, registry, _deploy):
        assert report.ok, report.errors
        assert report.loaded_tools == [
            "ipc_echo",
            "ipc_env",
            "ipc_claim",
            "ipc_pid",
            "ipc_write",
            "ipc_read",
            "ipc_list",
            "ipc_host_unknown",
            "ipc_host_no_active",
            "ipc_crash",
            "ipc_hang",
            "ipc_malformed",
        ]
        assert len(report.descriptors) == 1
        desc = report.descriptors[0]
        assert desc.id == "ipc-ext"
        assert desc.version == "1.0.0"
        assert desc.source == SOURCE_DEPLOYMENT
        assert tuple(desc.provides) == (PROVIDE_TOOL,)
        assert desc.entry == "process:ipc-ext"

        tool = registry.get("ipc_echo")
        assert tool is not None
        assert tool.source == SOURCE_DEPLOYMENT
        assert tool.concurrency_safe is False
        assert tool.destructive is True
        assert tool.read_only is False
        assert tool.description == "ipc test tool ipc_echo"

        result = await _call(registry, "ipc_echo", {"text": "hi"})
        assert result == {"echo": "hi"}


async def test_broker_paths_effects_and_audited_write(tmp_path: Path) -> None:
    ws = tmp_path / "workspace"
    _bind_workspace(ws)
    async with _deployed(tmp_path) as (report, registry, _deploy):
        assert report.ok, report.errors

        with capture_host_effects() as effects:
            written = await _call(
                registry,
                "ipc_write",
                {"path": "nested/new.txt", "content": "hello"},
                call_id="write-1",
            )
        assert written["broker"]["result"] == {"path": "nested/new.txt", "bytes": 5}
        assert (ws / "nested" / "new.txt").read_text(encoding="utf-8") == "hello"
        assert effects == [
            {
                "tool_call_id": "write-1",
                "kind": "mutation",
                "ok": True,
                "target": "nested/new.txt",
            }
        ]

        with capture_host_effects() as read_effects:
            read = await _call(
                registry, "ipc_read", {"path": "nested/new.txt"}, call_id="read-1"
            )
        assert read["broker"]["result"] == {
            "path": "nested/new.txt",
            "content": "hello",
        }
        assert read_effects == [
            {
                "tool_call_id": "read-1",
                "kind": "read",
                "ok": True,
                "target": "nested/new.txt",
            }
        ]

        listed = await _call(registry, "ipc_list", {"path": "."}, call_id="list-1")
        entries = {item["name"]: item["kind"] for item in listed["broker"]["result"]["entries"]}
        assert entries["nested"] == "dir"

        # 扩展自己返回的 JSON 文本不是宿主效应（不能伪造 mutation/verification 证据）。
        with capture_host_effects() as claim_effects:
            claim = await _call(registry, "ipc_claim", {}, call_id="claim-1")
        assert claim["result"]["verified"] is True
        assert claim_effects == []

        # 有路径参数但文件不存在：读取失败也要记一条失败 read 效应。
        with capture_host_effects() as missing_effects:
            missing = await _call(
                registry, "ipc_read", {"path": "missing.txt"}, call_id="read-missing"
            )
        assert missing["broker"]["error"]["code"] == -32000
        assert missing_effects == [
            {
                "tool_call_id": "read-missing",
                "kind": "read",
                "ok": False,
                "target": "missing.txt",
            }
        ]


async def test_broker_rejects_absolute_traversal_drive_and_symlink_escapes(
        tmp_path: Path,
) -> None:
    ws = tmp_path / "workspace"
    _bind_workspace(ws)
    outside = tmp_path / "outside.txt"
    outside.write_text("outside secret", encoding="utf-8")
    symlink_created = False
    try:
        (ws / "link").symlink_to(tmp_path, target_is_directory=True)
        symlink_created = True
    except (OSError, NotImplementedError, PermissionError):
        symlink_created = False

    async with _deployed(tmp_path) as (report, registry, _deploy):
        assert report.ok, report.errors
        bad_paths = [
            "/etc/passwd",
            "C:/escape.txt",
            "C:\\escape.txt",
            "../escape.txt",
            "a/../b.txt",
            "a\\..\\b.txt",
            "dir:stream.txt",
            "",
        ]
        for bad in bad_paths:
            result = await _call(registry, "ipc_write", {"path": bad, "content": "x"})
            error = result["broker"].get("error")
            assert error is not None, (bad, result)
            assert error["code"] == -32003, (bad, result)

        if symlink_created:
            result = await _call(
                registry, "ipc_write", {"path": "link/escaped.txt", "content": "x"}
            )
            error = result["broker"].get("error")
            assert error is not None and error["code"] == -32003, result
            assert not (tmp_path / "escaped.txt").exists()
            read = await _call(registry, "ipc_read", {"path": "link/outside.txt"})
            error = read["broker"].get("error")
            assert error is not None and error["code"] == -32003, read
            assert "outside secret" not in json.dumps(read)

        assert not (tmp_path / "escape.txt").exists()
        assert not (ws / "escape.txt").exists()


async def test_broker_blocks_secret_paths_under_isolated_credentials(
        tmp_path: Path,
) -> None:
    shadow = tmp_path / "shadow"
    shadow.mkdir()
    (shadow / ".env").write_text("TOKEN=top-secret\n", encoding="utf-8")
    (shadow / ".ssh").mkdir()
    (shadow / ".ssh" / "id_rsa").write_text("PRIVATE\n", encoding="utf-8")
    (shadow / "notes.txt").write_text("ok", encoding="utf-8")
    _bind_workspace(
        shadow,
        shadow_root=str(shadow),
        isolation={"credentials": "isolated"},
    )
    async with _deployed(tmp_path) as (report, registry, _deploy):
        assert report.ok, report.errors

        read = await _call(registry, "ipc_read", {"path": ".env"})
        error = read["broker"].get("error")
        assert error is not None and error["code"] == -32003, read
        assert "top-secret" not in json.dumps(read)

        write = await _call(
            registry, "ipc_write", {"path": ".env", "content": "changed"}
        )
        error = write["broker"].get("error")
        assert error is not None and error["code"] == -32003, write
        assert (shadow / ".env").read_text(encoding="utf-8") == "TOKEN=top-secret\n"

        listed = await _call(registry, "ipc_list", {"path": "."})
        names = [item["name"] for item in listed["broker"]["result"]["entries"]]
        assert ".env" not in names
        assert ".ssh" not in names
        assert "notes.txt" in names

        ok = await _call(registry, "ipc_read", {"path": "notes.txt"})
        assert ok["broker"]["result"]["content"] == "ok"

        unknown = await _call(
            registry, "ipc_host_unknown", {"path": "notes.txt"}
        )
        error = unknown["broker"].get("error")
        assert error is not None and error["code"] == -32601, unknown


async def test_broker_requires_active_tool_call(tmp_path: Path) -> None:
    ws = tmp_path / "workspace"
    _bind_workspace(ws)
    async with _deployed(tmp_path, mode="probe") as (report, registry, _deploy):
        assert report.ok, report.errors
        probe = registry.get("ipc_probe")
        assert probe is not None
        assert "no_active_tool_call" in probe.description


async def test_child_env_has_no_workspace_path_or_credentials(
        tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    ws = tmp_path / "workspace"
    _bind_workspace(ws)
    monkeypatch.setenv("CHIRON_EVAL_LLM_API_KEY", "should-not-leak")
    monkeypatch.setenv("SOME_PASSWORD", "pw-should-not-leak")
    monkeypatch.setenv("AWS_SECRET_ACCESS_KEY", "aws-should-not-leak")
    async with _deployed(tmp_path) as (report, registry, deploy):
        assert report.ok, report.errors
        result = await _call(registry, "ipc_env", {})
        payload = result["env"]
        cwd = result["cwd"]
        assert Path(cwd).resolve() == deploy.resolve()
        assert str(ws.resolve()) not in cwd
        serialized = json.dumps(payload)
        assert str(ws.resolve()) not in serialized
        assert "should-not-leak" not in serialized
        assert "pw-should-not-leak" not in serialized
        assert "aws-should-not-leak" not in serialized
        assert "CHIRON_EVAL_LLM_API_KEY" not in payload
        assert "AWS_SECRET_ACCESS_KEY" not in payload
        assert "SOME_PASSWORD" not in payload
        for key in ("HOME", "USERPROFILE", "TEMP", "TMP"):
            if key in payload:
                assert str(ws.resolve()) not in payload[key]


@pytest.mark.parametrize(
    ("mode", "extra"),
    [
        ("exit_now", {}),
        ("bad_version", {}),
        ("malformed_handshake", {}),
        ("bad_list", {}),
        ("hang_handshake", {"handshake_timeout_seconds": 0.2}),
    ],
)
async def test_handshake_failure_contributes_no_tools_and_no_fallback(
        tmp_path: Path, mode: str, extra: dict[str, Any]
) -> None:
    ws = tmp_path / "workspace"
    _bind_workspace(ws)
    async with _deployed(
            tmp_path, mode=mode, manifest_extra=extra
    ) as (report, registry, _deploy):
        assert not report.ok
        assert report.loaded_tools == []
        assert report.descriptors == []
        assert report.errors
        assert any("launch failed" in err for err in report.errors), report.errors
        assert registry.get("ipc_echo") is None
        result = await registry.execute("ipc_echo", {"text": "x"})
        assert "not found" in str(result.get("error", ""))


async def test_invalid_schema_is_rejected_and_contributes_no_tools(
        tmp_path: Path,
) -> None:
    ws = tmp_path / "workspace"
    _bind_workspace(ws)
    async with _deployed(tmp_path, mode="bad_schema") as (report, registry, _deploy):
        assert not report.ok
        assert report.loaded_tools == []
        assert report.descriptors == []
        assert any("invalid JSON Schema" in err for err in report.errors), report.errors
        assert registry.get("ipc_bad_schema") is None


async def test_name_collision_keeps_existing_tool_and_actual_loaded_tool(
        tmp_path: Path,
) -> None:
    ws = tmp_path / "workspace"
    _bind_workspace(ws)
    async with _deployed(
            tmp_path, mode="collision", pre_register_taken=True
    ) as (report, registry, _deploy):
        assert not report.ok
        assert report.loaded_tools == ["ipc_echo"]
        assert len(report.descriptors) == 1
        assert tuple(report.descriptors[0].provides) == (PROVIDE_TOOL,)
        assert any("name collision" in err for err in report.errors), report.errors
        taken = registry.get("taken")
        assert taken is not None and taken.source == "builtin"
        assert await _call(registry, "ipc_echo", {"text": "ok"}) == {"echo": "ok"}


@pytest.mark.parametrize(
    ("tool_name", "extra"),
    [
        ("ipc_crash", {}),
        ("ipc_malformed", {}),
        ("ipc_hang", {"call_timeout_seconds": 0.2}),
    ],
)
async def test_broken_call_fails_closed_and_later_calls_are_denied(
        tmp_path: Path, tool_name: str, extra: dict[str, Any]
) -> None:
    ws = tmp_path / "workspace"
    _bind_workspace(ws)
    async with _deployed(
            tmp_path, manifest_extra=extra
    ) as (report, registry, _deploy):
        assert report.ok, report.errors
        first = await _call(registry, tool_name, {})
        assert "error" in first, first
        again = await _call(registry, "ipc_echo", {"text": "after"})
        assert "error" in again, again


async def test_line_limit_is_fail_closed(tmp_path: Path) -> None:
    ws = tmp_path / "workspace"
    _bind_workspace(ws)
    async with _deployed(
            tmp_path, manifest_extra={"max_line_bytes": 64}
    ) as (report, registry, _deploy):
        assert not report.ok
        assert report.loaded_tools == []
        assert registry.get("ipc_echo") is None


async def test_shutdown_kills_extension_process_and_clears_active_list(
        tmp_path: Path,
) -> None:
    ws = tmp_path / "workspace"
    _bind_workspace(ws)
    runtimes: list[Any] = []
    async with _deployed(tmp_path) as (report, registry, _deploy):
        assert report.ok, report.errors
        pid_result = await _call(registry, "ipc_pid", {})
        assert pid_result["pid"] > 0
        runtimes = list(ipc_mod._ACTIVE_PROCESSES)
        assert len(runtimes) == 1
        assert runtimes[0].proc is not None
    assert ipc_mod._ACTIVE_PROCESSES == []
    assert runtimes[0]._closed is True
    assert runtimes[0].proc is not None
    assert runtimes[0].proc.returncode is not None


async def test_broker_effect_becomes_runtime_host_effect_event(tmp_path: Path) -> None:
    """端到端最小切片：IPC 工具 → broker 授权写 → 宿主效应记录 → runtime 事件形状。"""
    from app.agent.runtime import _host_effect_events

    ws = tmp_path / "workspace"
    _bind_workspace(ws)
    async with _deployed(tmp_path) as (report, registry, _deploy):
        assert report.ok, report.errors
        with capture_host_effects() as effects:
            result = await _call(
                registry,
                "ipc_write",
                {"path": "out.txt", "content": "x"},
                call_id="call-e2e",
            )
        assert result["broker"]["result"] == {"path": "out.txt", "bytes": 1}
        events = _host_effect_events(effects, "trace-e2e")
    assert len(events) == 1
    event = events[0]
    assert event.type == "host_effect"
    assert event.tool_call_id == "call-e2e"
    assert event.effect_kind == "mutation"
    assert event.effect_ok is True
    assert event.effect_target == "out.txt"
    assert event.trace_id == "trace-e2e"


def test_event_payload_forwards_host_effect_fields() -> None:
    from app.agent.runtime_types import AgentEvent
    from app.main import _event_payload

    event = AgentEvent(
        type="host_effect",
        tool_call_id="call-1",
        effect_kind="mutation",
        effect_ok=True,
        effect_target="out.txt",
    )
    payload = _event_payload(event)
    assert payload["type"] == "host_effect"
    assert payload["id"] == "call-1"
    assert payload["effect_kind"] == "mutation"
    assert payload["effect_ok"] is True
    assert payload["effect_target"] == "out.txt"
