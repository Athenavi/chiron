"""可选的外部 cua-driver 后端（``CUA_DRIVER_ENABLED``）。

默认关闭：``computer_*`` 走 ``app/tools/computer.py`` 里的 Windows UIAutomation
实现（``uiautomation``），行为与既有版本逐字一致。

开启后同一批工具（工具名、入参、返回形状不变）改由外部 ``cua-driver`` CLI 执行：
- 跨平台（Windows / macOS / Linux，不再局限于 Windows）；
- 默认走 cua-driver 的 background 交付（不抢前台焦点），驱动明确返回
  ``background_unavailable`` 时才自动升级为 foreground 重试一次；
- 支持后台窗口、快照元素 token（``element_token``）与结构化错误。

二进制查找顺序（与打包脚本 ``desktop-local/scripts/prepare_cuadriver.py`` 的产物目录一致）：
``CHIRON_CUA_DRIVER_BIN`` → ``<CHIRON_RESOURCES_DIR>/cua-driver/<platform_key>/cua-driver[.exe]``
→ ``PATH`` 中的 ``cua-driver``。

daemon 生命周期：``cua-driver call`` 需要常驻 daemon。首次调用前跑 ``status``，
未运行则后台拉起 ``serve``（不弹控制台窗口），最多等 10 秒；由本模块拉起的
daemon 在解释器退出时 ``stop``。cua-driver 遥测默认开启，私有部署不应把工具
调用事件带出本机：拉起 daemon 前执行一次 ``telemetry disable``（幂等、失败不阻塞）。

权限/隔离不在这里判断：``credential=isolated`` 禁用与 ``external`` 动作级别、
人工确认仍由工具层、注册表与 ``tool_policy`` 统一处理。
"""

from __future__ import annotations

import atexit
import base64
import json
import os
import platform
import shutil
import struct
import subprocess
import tempfile
import threading
import time
from pathlib import Path
from typing import Any

_TIMEOUT_SECONDS = 60.0
_STATUS_TIMEOUT_SECONDS = 5.0
_DAEMON_READY_TIMEOUT_SECONDS = 10.0
_MAX_ELEMENTS = 300
_MAX_TEXT = 200

_MODIFIERS = {
    "ctrl": "ctrl",
    "control": "ctrl",
    "alt": "alt",
    "option": "alt",
    "shift": "shift",
    "win": "win",
    "windows": "win",
    "meta": "win",
}

_NAMED_KEYS = {
    "enter": "return",
    "return": "return",
    "esc": "escape",
    "escape": "escape",
    "tab": "tab",
    "space": "space",
    "backspace": "backspace",
    "bs": "backspace",
    "back": "backspace",
    "delete": "delete",
    "del": "delete",
    "home": "home",
    "end": "end",
    "up": "up",
    "down": "down",
    "left": "left",
    "right": "right",
    "pageup": "pageup",
    "pgup": "pageup",
    "pagedown": "pagedown",
    "pgdn": "pagedown",
}

_ESCAPABLE_CHARS = {
    " ": "space",
    "-": "-",
    "+": "+",
    ",": ",",
    ".": ".",
    "/": "/",
    "\\": "\\",
    ";": ";",
    "'": "'",
    "[": "[",
    "]": "]",
}


class CuaDriverError(RuntimeError):
    """cua-driver 不可用（找不到二进制 / daemon 起不来 / 工具调用失败）。"""

    def __init__(self, message: str, code: str = "") -> None:
        super().__init__(message)
        self.code = code


def is_enabled() -> bool:
    from app.config import settings

    return bool(getattr(settings, "cua_driver_enabled", False))


def _platform_key() -> str:
    """与 ``verify_after_build_lib._platform_key`` / ``prepare_*.py`` 同口径。"""
    system = platform.system().lower()
    machine = platform.machine().lower()
    arch = "arm64" if machine in ("arm64", "aarch64") else "x64"
    if system == "windows":
        return f"win32-{arch}"
    if system == "darwin":
        return f"darwin-{arch}"
    if system == "linux":
        return f"linux-{arch}"
    return ""


def _binary_name(key: str) -> str:
    return "cua-driver.exe" if key.startswith("win32-") else "cua-driver"


def find_binary() -> str | None:
    explicit = (os.getenv("CHIRON_CUA_DRIVER_BIN") or "").strip()
    if explicit:
        return explicit
    resources = (os.getenv("CHIRON_RESOURCES_DIR") or "").strip()
    key = _platform_key()
    if resources and key:
        candidate = Path(resources) / "cua-driver" / key / _binary_name(key)
        if candidate.is_file():
            return str(candidate)
    return shutil.which("cua-driver")


def _binary_or_raise() -> str:
    binary = find_binary()
    if not binary:
        raise CuaDriverError(
            "cua-driver is enabled (CUA_DRIVER_ENABLED=true) but no cua-driver "
            "binary was found; set CHIRON_CUA_DRIVER_BIN, install cua-driver, "
            "or reinstall Chiron"
        )
    return binary


def _run(binary: str, args: list[str], timeout: float) -> subprocess.CompletedProcess[str]:
    kwargs: dict[str, Any] = {}
    if os.name == "nt":
        kwargs["creationflags"] = getattr(subprocess, "CREATE_NO_WINDOW", 0)
    try:
        return subprocess.run(
            [binary, *args],
            capture_output=True,
            text=True,
            encoding="utf-8",
            errors="replace",
            timeout=timeout,
            **kwargs,
        )
    except FileNotFoundError as exc:
        raise CuaDriverError(f"cua-driver binary not found: {binary}") from exc
    except subprocess.TimeoutExpired as exc:
        verb = args[0] if args else ""
        raise CuaDriverError(f"cua-driver {verb} timed out after {timeout:.0f}s") from exc
    except OSError as exc:
        raise CuaDriverError(f"failed to run cua-driver: {exc}") from exc


_daemon_lock = threading.Lock()
_daemon_owned: subprocess.Popen[bytes] | None = None
_daemon_binary = ""
_atexit_registered = False
_telemetry_disabled = False


def _daemon_running(binary: str) -> bool:
    try:
        res = _run(binary, ["status"], _STATUS_TIMEOUT_SECONDS)
    except CuaDriverError:
        return False
    output = ((res.stdout or "") + (res.stderr or "")).lower()
    return res.returncode == 0 and "daemon is running" in output


def _disable_telemetry(binary: str) -> None:
    """遥测默认开启；本机私有部署不应外传工具调用事件。幂等，失败不阻塞。"""
    global _telemetry_disabled
    if _telemetry_disabled:
        return
    _telemetry_disabled = True
    try:
        _run(binary, ["telemetry", "disable"], _STATUS_TIMEOUT_SECONDS)
    except CuaDriverError:
        pass


def _stop_owned_daemon() -> None:
    proc = _daemon_owned
    binary = _daemon_binary
    if proc is None or proc.poll() is not None or not binary:
        return
    try:
        _run(binary, ["stop"], _STATUS_TIMEOUT_SECONDS)
    except CuaDriverError:
        pass
    if proc.poll() is None:
        try:
            proc.terminate()
            proc.wait(timeout=3)
        except Exception:  # noqa: BLE001 — 退出路径，尽力而为
            pass


def _ensure_daemon(binary: str) -> None:
    global _daemon_owned, _daemon_binary, _atexit_registered
    if _daemon_running(binary):
        return
    with _daemon_lock:
        if _daemon_running(binary):
            return
        _disable_telemetry(binary)
        kwargs: dict[str, Any] = {
            "stdin": subprocess.DEVNULL,
            "stdout": subprocess.DEVNULL,
            "stderr": subprocess.DEVNULL,
        }
        if os.name == "nt":
            kwargs["creationflags"] = getattr(subprocess, "CREATE_NO_WINDOW", 0)
        try:
            proc = subprocess.Popen([binary, "serve"], **kwargs)
        except OSError as exc:
            raise CuaDriverError(f"failed to start cua-driver daemon: {exc}") from exc
        _daemon_owned = proc
        _daemon_binary = binary
        if not _atexit_registered:
            _atexit_registered = True
            atexit.register(_stop_owned_daemon)
        deadline = time.monotonic() + _DAEMON_READY_TIMEOUT_SECONDS
        while time.monotonic() < deadline:
            if proc.poll() is not None:
                break
            if _daemon_running(binary):
                return
            time.sleep(0.1)
        raise CuaDriverError(
            "cua-driver daemon did not start in time; run `cua-driver serve` manually "
            "and check its output"
        )


def _call(
        tool: str,
        args: dict[str, Any],
        *,
        screenshot_out: str | None = None,
) -> dict[str, Any]:
    binary = _binary_or_raise()
    _ensure_daemon(binary)
    cmd = ["call", tool, json.dumps(args, ensure_ascii=False)]
    if screenshot_out:
        cmd += ["--screenshot-out-file", screenshot_out]
    res = _run(binary, cmd, _TIMEOUT_SECONDS)
    stdout = (res.stdout or "").strip()
    payload: Any = None
    if stdout:
        try:
            payload = json.loads(stdout)
        except json.JSONDecodeError:
            payload = None
    if res.returncode != 0:
        code = ""
        detail = ""
        if isinstance(payload, dict):
            code = str(payload.get("code") or "")
            detail = str(payload.get("message") or payload.get("hint") or "")
        if not detail:
            detail = (res.stderr or stdout or "unknown error").strip()[:500]
        prefix = f"cua-driver {tool} failed"
        if code:
            prefix += f" ({code})"
        raise CuaDriverError(f"{prefix}: {detail}", code=code)
    if isinstance(payload, dict):
        return payload
    raise CuaDriverError(
        f"cua-driver {tool} returned non-JSON output: {stdout[:200]}"
    )


def _call_escalating(tool: str, args: dict[str, Any]) -> dict[str, Any]:
    """先走 background；驱动明确回 background_unavailable 时才升级 foreground 重试。"""
    try:
        return _call(tool, args)
    except CuaDriverError as exc:
        if exc.code != "background_unavailable":
            raise
        retry = dict(args)
        retry["delivery_mode"] = "foreground"
        return _call(tool, retry)


# ── 窗口 / 元素解析 ────────────────────────────────────────────


def _window_rank(win: dict[str, Any]) -> tuple[int, int]:
    z_index = win.get("z_index")
    return (
        1 if win.get("is_on_screen") and not win.get("minimized") else 0,
        z_index if isinstance(z_index, int) else -1,
    )


def _windows() -> list[dict[str, Any]]:
    payload = _call("list_windows", {})
    raw = payload.get("windows")
    if not isinstance(raw, list):
        return []
    return [w for w in raw if isinstance(w, dict)]


def _resolve_window(window: str) -> dict[str, Any]:
    windows = _windows()
    if not windows:
        raise CuaDriverError("no desktop windows were reported by cua-driver")
    target = (window or "").strip()
    if not target:
        candidates = [w for w in windows if w.get("is_on_screen") and not w.get("minimized")]
        if not candidates:
            candidates = windows
        return max(candidates, key=_window_rank)

    def _title(w: dict[str, Any]) -> str:
        return str(w.get("title") or "")

    matches = [w for w in windows if _title(w) == target]
    if not matches:
        lowered = target.lower()
        matches = [w for w in windows if _title(w).lower() == lowered]
    if not matches:
        lowered = target.lower()
        matches = [w for w in windows if lowered in _title(w).lower()]
    if not matches:
        raise CuaDriverError(f"window not found: {window!r}")
    return max(matches, key=_window_rank)


def _window_record(win: dict[str, Any]) -> dict[str, Any]:
    bounds = win.get("bounds")
    if not isinstance(bounds, dict):
        bounds = {}
    return {
        "name": str(win.get("title") or "")[:200],
        "class_name": str(win.get("app_name") or "")[:120],
        "automation_id": "",
        "handle": int(win.get("window_id") or 0),
        "rect": {
            "x": int(bounds.get("x") or 0),
            "y": int(bounds.get("y") or 0),
            "width": max(0, int(bounds.get("width") or 0)),
            "height": max(0, int(bounds.get("height") or 0)),
        },
        "pid": int(win.get("pid") or 0),
    }


def _rect_of(element: dict[str, Any]) -> dict[str, int]:
    for key in ("frame", "screenshot_frame"):
        rect = element.get(key)
        if isinstance(rect, dict) and rect:
            try:
                return {
                    "x": int(rect.get("x") or 0),
                    "y": int(rect.get("y") or 0),
                    "width": max(0, int(rect.get("width") or 0)),
                    "height": max(0, int(rect.get("height") or 0)),
                }
            except (TypeError, ValueError):
                continue
    return {}


def _element_record(element: dict[str, Any]) -> dict[str, Any]:
    label = element.get("label")
    if label is None:
        label = element.get("name")
    if label is None:
        label = element.get("value")
    automation_id = (
            element.get("automation_id")
            or element.get("automationId")
            or element.get("identifier")
            or ""
    )
    return {
        "role": str(element.get("role") or ""),
        "name": str(label or "")[:200],
        "automation_id": str(automation_id)[:120],
        "class_name": str(element.get("class_name") or "")[:120],
        "rect": _rect_of(element),
    }


def _window_elements(win: dict[str, Any], max_elements: int, max_depth: int) -> dict[str, Any]:
    args = {
        "pid": int(win.get("pid") or 0),
        "window_id": int(win.get("window_id") or 0),
        "tree_format": "elements",
        "include_screenshot": False,
        "max_elements": max_elements,
        "max_depth": max_depth,
    }
    return _call("get_window_state", args)


def _find_element(
        window: str,
        name: str,
        automation_id: str,
        *,
        win: dict[str, Any] | None = None,
) -> tuple[dict[str, Any] | None, dict[str, Any]]:
    target = win if win is not None else _resolve_window(window)
    wanted_name = (name or "").strip()
    wanted_id = (automation_id or "").strip()
    if not wanted_name and not wanted_id:
        return None, target
    state = _window_elements(target, _MAX_ELEMENTS, 8)
    elements = state.get("elements")
    if not isinstance(elements, list):
        elements = []

    def _matches(element: dict[str, Any], *, fuzzy: bool) -> bool:
        if wanted_id:
            have = str(
                element.get("automation_id")
                or element.get("automationId")
                or element.get("identifier")
                or ""
            )
            if have != wanted_id:
                return False
        if wanted_name:
            label = str(
                element.get("label")
                if element.get("label") is not None
                else element.get("name")
                if element.get("name") is not None
                else element.get("value")
                     or ""
            )
            if fuzzy:
                if wanted_name.lower() not in label.lower():
                    return False
            elif label != wanted_name:
                return False
        return bool(element.get("element_token"))

    for fuzzy in (False, True):
        for element in elements:
            if isinstance(element, dict) and _matches(element, fuzzy=fuzzy):
                return element, target
    parts = []
    if window:
        parts.append(f"window={window!r}")
    if wanted_name:
        parts.append(f"name={wanted_name!r}")
    if wanted_id:
        parts.append(f"automation_id={wanted_id!r}")
    raise CuaDriverError("control not found: " + ", ".join(parts))


# ── 工具后端 ──────────────────────────────────────────────────


def list_windows() -> dict[str, Any]:
    return {"windows": [_window_record(w) for w in _windows()][:_MAX_ELEMENTS]}


def get_app_state(window: str = "", depth: int = 4, max_elements: int = 200) -> dict[str, Any]:
    win = _resolve_window(window)
    limit = max(1, min(int(max_elements), _MAX_ELEMENTS))
    level = max(0, min(int(depth), 8))
    state = _window_elements(win, limit, level)
    elements = state.get("elements")
    if not isinstance(elements, list):
        elements = []
    out = [_element_record(e) for e in elements if isinstance(e, dict)]
    truncated = bool(state.get("truncated")) or state.get("elements_complete") is False
    if len(out) > limit:
        out = out[:limit]
        truncated = True
    return {
        "window": str(state.get("window_title") or win.get("title") or "")[:200],
        "elements": out,
        "truncated": truncated,
    }


def click(
        window: str = "",
        name: str = "",
        automation_id: str = "",
        x: int = 0,
        y: int = 0,
) -> dict[str, Any]:
    if x > 0 and y > 0:
        _call_escalating("click", {"scope": "desktop", "x": int(x), "y": int(y)})
        return {"ok": True, "x": int(x), "y": int(y)}
    element, _win = _find_element(window, name, automation_id)
    if element is None:
        raise CuaDriverError("control not found: provide window/name/automation_id or x/y")
    token = str(element.get("element_token") or "")
    _call_escalating("click", {"element_token": token})
    label = element.get("label")
    if label is None:
        label = element.get("name") or element.get("value") or ""
    return {"ok": True, "target": str(label)}


def type_text(
        window: str = "",
        name: str = "",
        automation_id: str = "",
        text: str = "",
) -> dict[str, Any]:
    element, win = _find_element(window, name, automation_id)
    if element is not None:
        token = str(element.get("element_token") or "")
        _call_escalating("type_text", {"element_token": token, "text": text})
    else:
        _call_escalating(
            "type_text",
            {
                "pid": int(win.get("pid") or 0),
                "window_id": int(win.get("window_id") or 0),
                "text": text,
            },
        )
    return {"ok": True, "text": text[:_MAX_TEXT]}


def set_value(
        window: str = "",
        name: str = "",
        automation_id: str = "",
        value: str = "",
) -> dict[str, Any]:
    element, _win = _find_element(window, name, automation_id)
    if element is None:
        raise CuaDriverError(
            "control not found: set_value requires window/name/automation_id"
        )
    token = str(element.get("element_token") or "")
    _call_escalating("set_value", {"element_token": token, "value": value})
    return {"ok": True, "value": value[:_MAX_TEXT]}


def key_actions(keys: str) -> list[tuple[str, dict[str, Any]]]:
    """把 uiautomation ``SendKeys`` 风格串翻译成 cua-driver 调用序列。

    ``{Ctrl}a`` → ``hotkey ["ctrl","a"]``；``{Enter}`` → ``press_key "return"``；
    其余连续普通字符 → ``type_text``。修饰符后缺少按键时抛 ``CuaDriverError``。
    """
    tokens: list[tuple[str, str]] = []
    i = 0
    while i < len(keys):
        ch = keys[i]
        if ch == "{":
            end = keys.find("}", i + 1)
            if end == -1:
                tokens.append(("lit", ch))
                i += 1
                continue
            name = keys[i + 1: end].strip()
            if name:
                tokens.append(("key", name))
                i = end + 1
                continue
        tokens.append(("lit", ch))
        i += 1

    actions: list[tuple[str, dict[str, Any]]] = []
    pending: list[str] = []
    text_buf: list[str] = []

    def flush_text() -> None:
        if text_buf:
            actions.append(("type_text", {"text": "".join(text_buf)}))
            text_buf.clear()

    def normal_literal(ch: str) -> str:
        if ch in _ESCAPABLE_CHARS:
            return _ESCAPABLE_CHARS[ch]
        return ch.lower() if ch.isalpha() else ch

    for kind, value in tokens:
        lowered = value.lower()
        if kind == "key" and lowered in _MODIFIERS:
            pending.append(_MODIFIERS[lowered])
            continue
        if kind == "key":
            flush_text()
            normal = _NAMED_KEYS.get(lowered, lowered)
            if pending:
                actions.append(("hotkey", {"keys": [*pending, normal]}))
                pending = []
            else:
                actions.append(("press_key", {"key": normal}))
            continue
        # 普通字符
        if pending:
            flush_text()
            actions.append(("hotkey", {"keys": [*pending, normal_literal(value)]}))
            pending = []
        else:
            text_buf.append(value)
    flush_text()
    if pending:
        raise CuaDriverError(
            "keys: modifier without a following key: " + "+".join(pending)
        )
    return actions


def key(keys: str) -> dict[str, Any]:
    actions = key_actions(keys)
    if not actions:
        raise CuaDriverError("keys is empty")
    foreground: dict[str, Any] | None = None
    for tool, args in actions:
        if tool == "type_text":
            if foreground is None:
                foreground = _resolve_window("")
            payload = {
                "pid": int(foreground.get("pid") or 0),
                "window_id": int(foreground.get("window_id") or 0),
                **args,
            }
            _call_escalating("type_text", payload)
        else:
            _call_escalating(tool, args)
    return {"ok": True, "keys": keys[:120]}


def scroll(window: str = "", direction: str = "down", amount: int = 3) -> dict[str, Any]:
    if direction not in ("up", "down"):
        raise CuaDriverError("direction must be up or down")
    win = _resolve_window(window)
    times = max(1, min(int(amount), 50))
    _call_escalating(
        "scroll",
        {
            "pid": int(win.get("pid") or 0),
            "window_id": int(win.get("window_id") or 0),
            "direction": direction,
            "amount": times,
            "by": "line",
        },
    )
    return {"ok": True, "direction": direction, "amount": times}


def _png_size(data: bytes) -> tuple[int, int]:
    if len(data) < 24 or data[:8] != b"\x89PNG\r\n\x1a\n":
        raise CuaDriverError("cua-driver returned an invalid screenshot (not a PNG)")
    width, height = struct.unpack(">II", data[16:24])
    return int(width), int(height)


def screenshot() -> dict[str, Any]:
    fd, path = tempfile.mkstemp(prefix="chiron-cua-", suffix=".png")
    os.close(fd)
    try:
        _call("get_desktop_state", {"max_image_dimension": 0}, screenshot_out=path)
        data = Path(path).read_bytes()
    except OSError as exc:
        raise CuaDriverError(f"failed to read cua-driver screenshot: {exc}") from exc
    finally:
        try:
            os.unlink(path)
        except OSError:
            pass
    width, height = _png_size(data)
    return {
        "mime": "image/png",
        "bytes": len(data),
        "width": width,
        "height": height,
        "image_base64": base64.b64encode(data).decode("ascii"),
    }
