"""Windows desktop control tools backed by UIAutomation.

替代 ZCode 的 ``computer-use`` MCP：ZCode 那套依赖 ``node-repl-host`` + 签名原生
addon + 权限 broker，无法在 Chiron 内直接复用。这里用 Windows UIAutomation
（``uiautomation``）提供 accessibility-first 的等价工具面：

- ``computer_list_windows`` / ``computer_get_app_state``：观察
- ``computer_click`` / ``computer_type`` / ``computer_set_value`` / ``computer_key`` /
  ``computer_scroll``：操作
- ``computer_screenshot``：像素兜底

所有动作都是 ``external`` 级（需要人工确认 + 二次校验）；``credential=isolated``
下整体禁用 —— 屏幕与桌面应用里能看到用户的凭据。

``CUA_DRIVER_ENABLED`` 开启时，同一批工具（名称、入参、返回形状不变）改由外部
``cua-driver`` CLI 执行（见 ``app/tools/cuadriver.py``）：跨平台、默认后台交付。
默认关闭，仍走本文件的 UIAutomation 实现。
"""

from __future__ import annotations

import asyncio
import base64
import io
import logging
import sys
from typing import Any

from app.tools import cuadriver
from app.tools.registry import registry

logger = logging.getLogger(__name__)

_MAX_ELEMENTS = 300


class ComputerUnavailableError(RuntimeError):
    """非 Windows / uiautomation 未安装 / 目标窗口不存在。"""


def _auto() -> Any:
    if sys.platform != "win32":
        raise ComputerUnavailableError(
            "computer-use is Windows-only; this host is " + sys.platform
        )
    try:
        import uiautomation as auto
    except ImportError as exc:  # pragma: no cover - 环境缺失
        raise ComputerUnavailableError(
            "uiautomation is not installed; install the desktop-control component "
            "(pip install uiautomation on Windows)"
        ) from exc
    return auto


def _rect(control: Any) -> dict[str, int]:
    try:
        r = control.BoundingRectangle
    except Exception:  # noqa: BLE001 — 某些控件没有 rect
        return {}
    left, top = int(r.left), int(r.top)
    return {
        "x": left,
        "y": top,
        "width": max(0, int(r.right) - left),
        "height": max(0, int(r.bottom) - top),
    }


def _describe(control: Any, depth: int, max_depth: int, out: list[dict[str, Any]]) -> None:
    if len(out) >= _MAX_ELEMENTS or depth > max_depth:
        return
    try:
        item = {
            "role": str(getattr(control, "ControlTypeName", "") or ""),
            "name": str(getattr(control, "Name", "") or "")[:200],
            "automation_id": str(getattr(control, "AutomationId", "") or "")[:120],
            "class_name": str(getattr(control, "ClassName", "") or "")[:120],
            "rect": _rect(control),
        }
    except Exception:  # noqa: BLE001 — 单元素失败不拖垮整棵树
        return
    out.append(item)
    if depth >= max_depth or len(out) >= _MAX_ELEMENTS:
        return
    try:
        children = control.GetChildren()
    except Exception:  # noqa: BLE001
        return
    for child in children:
        _describe(child, depth + 1, max_depth, out)
        if len(out) >= _MAX_ELEMENTS:
            return


def _root(auto: Any, window: str) -> Any:
    if window:
        root = auto.WindowControl(Name=window)
        if not root.Exists(0.5, 0.1):
            raise ComputerUnavailableError(f"window not found: {window!r}")
        return root
    return auto.GetForegroundControl()


def _find(
    auto: Any,
    window: str,
    *,
    name: str = "",
    automation_id: str = "",
) -> Any:
    root = _root(auto, window)
    if not name and not automation_id:
        return root
    kwargs: dict[str, Any] = {}
    if name:
        kwargs["Name"] = name
    if automation_id:
        kwargs["AutomationId"] = automation_id
    control = root.Control(searchDepth=12, searchInterval=0.2, **kwargs)
    if control is None or not control.Exists(0.2, 0.1):
        raise ComputerUnavailableError(
            "control not found: "
            + ", ".join(
                part
                for part in (
                    f"window={window!r}" if window else "",
                    f"name={name!r}" if name else "",
                    f"automation_id={automation_id!r}" if automation_id else "",
                )
                if part
            )
        )
    return control


def _list_windows_sync() -> dict[str, Any]:
    auto = _auto()
    root = auto.GetRootControl()
    windows: list[dict[str, Any]] = []
    for child in root.GetChildren():
        try:
            if str(getattr(child, "ControlTypeName", "")) != "WindowControl":
                continue
            name = str(getattr(child, "Name", "") or "")
            if not name:
                continue
            windows.append(
                {
                    "name": name[:200],
                    "class_name": str(getattr(child, "ClassName", "") or "")[:120],
                    "automation_id": str(getattr(child, "AutomationId", "") or "")[:120],
                    "handle": int(getattr(child, "NativeWindowHandle", 0) or 0),
                    "rect": _rect(child),
                }
            )
        except Exception:  # noqa: BLE001
            continue
    return {"windows": windows[:_MAX_ELEMENTS]}


def _state_sync(window: str, depth: int, max_elements: int) -> dict[str, Any]:
    auto = _auto()
    root = _root(auto, window)
    out: list[dict[str, Any]] = []
    _describe(root, 0, max(0, min(depth, 8)), out)
    return {
        "window": str(getattr(root, "Name", "") or "")[:200],
        "elements": out[:max_elements],
        "truncated": len(out) > max_elements or len(out) >= _MAX_ELEMENTS,
    }


def _click_sync(
    window: str, name: str, automation_id: str, x: int, y: int
) -> dict[str, Any]:
    auto = _auto()
    if x > 0 and y > 0:
        auto.Click(x, y, waitTime=0.1)
        return {"ok": True, "x": x, "y": y}
    control = _find(auto, window, name=name, automation_id=automation_id)
    try:
        control.Click(waitTime=0.1)
        return {"ok": True, "target": str(getattr(control, "Name", "") or "")}
    except Exception:  # noqa: BLE001 — 某些控件不支持 Invoke，退回坐标点击
        px, py, ok = control.GetClickablePoint()
        if not ok:
            raise ComputerUnavailableError("control is not clickable") from None
        auto.Click(int(px), int(py), waitTime=0.1)
        return {"ok": True, "x": int(px), "y": int(py)}


def _type_sync(window: str, name: str, automation_id: str, text: str) -> dict[str, Any]:
    auto = _auto()
    control = _find(auto, window, name=name, automation_id=automation_id)
    try:
        control.SetFocus()
    except Exception:  # noqa: BLE001 — 允许直接向焦点窗口输入
        pass
    auto.SendKeys(text, interval=0.01, waitTime=0.1)
    return {"ok": True, "text": text[:200]}


def _set_value_sync(
    window: str, name: str, automation_id: str, value: str
) -> dict[str, Any]:
    auto = _auto()
    control = _find(auto, window, name=name, automation_id=automation_id)
    try:
        control.GetValuePattern().SetValue(value)
    except Exception as exc:  # noqa: BLE001
        raise ComputerUnavailableError(
            "control does not support SetValue; use computer_type instead"
        ) from exc
    return {"ok": True, "value": value[:200]}


def _key_sync(keys: str) -> dict[str, Any]:
    auto = _auto()
    auto.SendKeys(keys, interval=0.01, waitTime=0.1)
    return {"ok": True, "keys": keys[:120]}


def _scroll_sync(window: str, direction: str, amount: int) -> dict[str, Any]:
    auto = _auto()
    root = _root(auto, window)
    try:
        root.SetFocus()
    except Exception:  # noqa: BLE001
        pass
    times = max(1, min(amount, 50))
    if direction == "down":
        auto.WheelDown(wheelTimes=times, waitTime=0.05)
    elif direction == "up":
        auto.WheelUp(wheelTimes=times, waitTime=0.05)
    else:
        raise ComputerUnavailableError("direction must be up or down")
    return {"ok": True, "direction": direction, "amount": times}


def _screenshot_sync() -> dict[str, Any]:
    if sys.platform != "win32":
        raise ComputerUnavailableError(
            "computer-use is Windows-only; this host is " + sys.platform
        )
    from PIL import ImageGrab

    image = ImageGrab.grab()
    buf = io.BytesIO()
    image.save(buf, format="PNG")
    data = buf.getvalue()
    return {
        "mime": "image/png",
        "bytes": len(data),
        "width": image.width,
        "height": image.height,
        "image_base64": base64.b64encode(data).decode("ascii"),
    }


async def _run(fn: Any, *args: Any, **kwargs: Any) -> dict[str, Any]:
    return await asyncio.to_thread(fn, *args, **kwargs)


async def _via_cuadriver(method: str, *args: Any) -> dict[str, Any]:
    try:
        return await asyncio.to_thread(getattr(cuadriver, method), *args)
    except cuadriver.CuaDriverError as exc:
        raise ComputerUnavailableError(str(exc)) from exc


# ── 工具实现 ──────────────────────────────────────────────────


async def computer_list_windows() -> dict[str, Any]:
    if cuadriver.is_enabled():
        return await _via_cuadriver("list_windows")
    return await _run(_list_windows_sync)


async def computer_get_app_state(
    window: str = "", depth: int = 4, max_elements: int = 200
) -> dict[str, Any]:
    if cuadriver.is_enabled():
        return await _via_cuadriver("get_app_state", window, depth, max_elements)
    return await _run(_state_sync, window, depth, max_elements)


async def computer_click(
    window: str = "",
    name: str = "",
    automation_id: str = "",
    x: int = 0,
    y: int = 0,
) -> dict[str, Any]:
    if not window and not name and not automation_id and not (x > 0 and y > 0):
        return {"error": "provide window/name/automation_id or x/y"}
    if cuadriver.is_enabled():
        return await _via_cuadriver("click", window, name, automation_id, x, y)
    return await _run(_click_sync, window, name, automation_id, x, y)


async def computer_type(
    window: str = "",
    name: str = "",
    automation_id: str = "",
    text: str = "",
) -> dict[str, Any]:
    if not text:
        return {"error": "text is required"}
    if cuadriver.is_enabled():
        return await _via_cuadriver("type_text", window, name, automation_id, text)
    return await _run(_type_sync, window, name, automation_id, text)


async def computer_set_value(
    window: str = "",
    name: str = "",
    automation_id: str = "",
    value: str = "",
) -> dict[str, Any]:
    if not value:
        return {"error": "value is required"}
    if cuadriver.is_enabled():
        return await _via_cuadriver("set_value", window, name, automation_id, value)
    return await _run(_set_value_sync, window, name, automation_id, value)


async def computer_key(keys: str) -> dict[str, Any]:
    if not keys:
        return {"error": "keys is required"}
    if cuadriver.is_enabled():
        return await _via_cuadriver("key", keys)
    return await _run(_key_sync, keys)


async def computer_scroll(
    window: str = "", direction: str = "down", amount: int = 3
) -> dict[str, Any]:
    if cuadriver.is_enabled():
        return await _via_cuadriver("scroll", window, direction, amount)
    return await _run(_scroll_sync, window, direction, amount)


async def computer_screenshot() -> dict[str, Any]:
    if cuadriver.is_enabled():
        return await _via_cuadriver("screenshot")
    return await _run(_screenshot_sync)


# ── 注册 ──────────────────────────────────────────────────────

_TOOL_DEFS: list[tuple[str, str, dict[str, Any], list[str], Any]] = [
    ("computer_list_windows", "List visible desktop windows", {}, [], computer_list_windows),
    (
        "computer_get_app_state",
        "Read a window's UIAutomation tree",
        {
            "window": {"type": "string", "default": ""},
            "depth": {"type": "integer", "default": 4},
            "max_elements": {"type": "integer", "default": 200},
        },
        [],
        computer_get_app_state,
    ),
    (
        "computer_click",
        "Click a UIA control or screen coordinate",
        {
            "window": {"type": "string", "default": ""},
            "name": {"type": "string", "default": ""},
            "automation_id": {"type": "string", "default": ""},
            "x": {"type": "integer", "default": 0},
            "y": {"type": "integer", "default": 0},
        },
        [],
        computer_click,
    ),
    (
        "computer_type",
        "Type text into the focused/selected control",
        {
            "window": {"type": "string", "default": ""},
            "name": {"type": "string", "default": ""},
            "automation_id": {"type": "string", "default": ""},
            "text": {"type": "string"},
        },
        ["text"],
        computer_type,
    ),
    (
        "computer_set_value",
        "Set a control's value via UIA ValuePattern",
        {
            "window": {"type": "string", "default": ""},
            "name": {"type": "string", "default": ""},
            "automation_id": {"type": "string", "default": ""},
            "value": {"type": "string"},
        },
        ["value"],
        computer_set_value,
    ),
    (
        "computer_key",
        "Send a key combination",
        {"keys": {"type": "string"}},
        ["keys"],
        computer_key,
    ),
    (
        "computer_scroll",
        "Scroll the focused window",
        {
            "window": {"type": "string", "default": ""},
            "direction": {"type": "string", "default": "down"},
            "amount": {"type": "integer", "default": 3},
        },
        [],
        computer_scroll,
    ),
    ("computer_screenshot", "Capture the desktop", {}, [], computer_screenshot),
]

for _name, _desc, _props, _required, _handler in _TOOL_DEFS:
    registry.register(
        name=_name,
        description=_desc,
        parameters={"type": "object", "properties": _props, "required": _required},
        handler=_handler,
    )
