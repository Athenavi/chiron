"""cua-driver 后端：开关路由、参数/结果映射、键序列翻译与错误语义。"""

from __future__ import annotations

import base64
import struct
import subprocess
from pathlib import Path
from typing import Any

import pytest

import app.main  # noqa: F401 — 初始化 app 包
from app.tools import computer, cuadriver
from app.tools.computer import ComputerUnavailableError

_WINDOWS = [
    {
        "window_id": 200,
        "pid": 42,
        "title": "Demo Editor",
        "app_name": "demo.exe",
        "bounds": {"x": 10, "y": 20, "width": 800, "height": 600},
        "is_on_screen": True,
        "minimized": False,
        "z_index": 5,
        "layer": 0,
    },
    {
        "window_id": 100,
        "pid": 7,
        "title": "Background Helper",
        "app_name": "helper.exe",
        "bounds": {"x": 0, "y": 0, "width": 100, "height": 100},
        "is_on_screen": True,
        "minimized": False,
        "z_index": 1,
        "layer": 0,
    },
]

_ELEMENTS = [
    {
        "element_index": 0,
        "element_token": "s00000001:0",
        "role": "TitleBar",
        "label": "Demo Editor",
        "value": "Demo Editor",
        "frame": {"x": 10, "y": 20, "width": 800, "height": 30},
        "actions": [],
    },
    {
        "element_index": 1,
        "element_token": "s00000001:1",
        "role": "Edit",
        "label": "Name",
        "automation_id": "nameBox",
        "value": "old",
        "frame": {"x": 20, "y": 70, "width": 200, "height": 24},
        "actions": [],
    },
]

_PNG = (
        b"\x89PNG\r\n\x1a\n"
        + struct.pack(">I", 13)
        + b"IHDR"
        + struct.pack(">II", 64, 32)
        + b"\x08\x02\x00\x00\x00"
)


def _completed(args: list[str], returncode: int, stdout: str = "", stderr: str = "") -> Any:
    return subprocess.CompletedProcess(args, returncode, stdout, stderr)


# ── computer.py 开关路由 ──────────────────────────────────────


async def test_switch_off_keeps_uiautomation(monkeypatch):
    monkeypatch.setattr(computer, "_list_windows_sync", lambda: {"windows": ["uia"]})
    monkeypatch.setattr(cuadriver, "is_enabled", lambda: False)
    monkeypatch.setattr(
        cuadriver, "list_windows", lambda: (_ for _ in ()).throw(AssertionError("not called"))
    )
    assert await computer.computer_list_windows() == {"windows": ["uia"]}


async def test_switch_on_routes_all_tools_to_cuadriver(monkeypatch):
    calls: list[tuple[str, tuple[Any, ...]]] = []

    def fake(method: str, result: dict[str, Any]) -> Any:
        def _impl(*args: Any) -> dict[str, Any]:
            calls.append((method, args))
            return result

        return _impl

    monkeypatch.setattr(cuadriver, "is_enabled", lambda: True)
    monkeypatch.setattr(cuadriver, "list_windows", fake("list_windows", {"windows": []}))
    monkeypatch.setattr(cuadriver, "get_app_state", fake("get_app_state", {"elements": []}))
    monkeypatch.setattr(cuadriver, "click", fake("click", {"ok": True}))
    monkeypatch.setattr(cuadriver, "type_text", fake("type_text", {"ok": True}))
    monkeypatch.setattr(cuadriver, "set_value", fake("set_value", {"ok": True}))
    monkeypatch.setattr(cuadriver, "key", fake("key", {"ok": True}))
    monkeypatch.setattr(cuadriver, "scroll", fake("scroll", {"ok": True}))
    monkeypatch.setattr(cuadriver, "screenshot", fake("screenshot", {"mime": "image/png"}))
    monkeypatch.setattr(
        computer, "_list_windows_sync", lambda: (_ for _ in ()).throw(AssertionError("uia"))
    )

    assert await computer.computer_list_windows() == {"windows": []}
    await computer.computer_get_app_state("Demo", 3, 10)
    await computer.computer_click(window="Demo", name="OK")
    await computer.computer_type(window="Demo", name="Name", text="hi")
    await computer.computer_set_value(name="Name", value="v")
    await computer.computer_key("{Enter}")
    await computer.computer_scroll(window="Demo", direction="up", amount=2)
    await computer.computer_screenshot()

    assert [c[0] for c in calls] == [
        "list_windows",
        "get_app_state",
        "click",
        "type_text",
        "set_value",
        "key",
        "scroll",
        "screenshot",
    ]
    assert calls[1][1] == ("Demo", 3, 10)
    assert calls[2][1] == ("Demo", "OK", "", 0, 0)
    assert calls[3][1] == ("Demo", "Name", "", "hi")
    assert calls[4][1] == ("", "Name", "", "v")
    assert calls[5][1] == ("{Enter}",)
    assert calls[6][1] == ("Demo", "up", 2)


async def test_cuadriver_error_is_unavailable(monkeypatch):
    monkeypatch.setattr(cuadriver, "is_enabled", lambda: True)

    def boom() -> dict[str, Any]:
        raise cuadriver.CuaDriverError("daemon did not start")

    monkeypatch.setattr(cuadriver, "list_windows", boom)
    with pytest.raises(ComputerUnavailableError, match="daemon did not start"):
        await computer.computer_list_windows()


async def test_switch_on_keeps_argument_validation(monkeypatch):
    monkeypatch.setattr(cuadriver, "is_enabled", lambda: True)
    assert "error" in await computer.computer_click()
    assert "error" in await computer.computer_type(text="")
    assert "error" in await computer.computer_set_value(value="")
    assert "error" in await computer.computer_key("")


# ── 二进制查找 ────────────────────────────────────────────────


def test_find_binary_precedence(monkeypatch, tmp_path):
    monkeypatch.setenv("CHIRON_CUA_DRIVER_BIN", str(tmp_path / "custom-driver"))
    monkeypatch.setenv("CHIRON_RESOURCES_DIR", str(tmp_path / "res"))
    assert cuadriver.find_binary() == str(tmp_path / "custom-driver")

    monkeypatch.delenv("CHIRON_CUA_DRIVER_BIN")
    monkeypatch.setattr(cuadriver, "_platform_key", lambda: "win32-x64")
    bundled = tmp_path / "res" / "cua-driver" / "win32-x64" / "cua-driver.exe"
    bundled.parent.mkdir(parents=True)
    bundled.write_bytes(b"x")
    assert cuadriver.find_binary() == str(bundled)

    monkeypatch.setenv("CHIRON_RESOURCES_DIR", "")
    monkeypatch.setattr(cuadriver.shutil, "which", lambda name: "/usr/bin/cua-driver")
    assert cuadriver.find_binary() == "/usr/bin/cua-driver"


def test_binary_name_by_platform():
    assert cuadriver._binary_name("win32-x64") == "cua-driver.exe"
    assert cuadriver._binary_name("darwin-arm64") == "cua-driver"
    assert cuadriver._binary_name("linux-x64") == "cua-driver"


def test_missing_binary_error(monkeypatch):
    monkeypatch.setattr(cuadriver, "find_binary", lambda: None)
    with pytest.raises(cuadriver.CuaDriverError, match="CUA_DRIVER_ENABLED"):
        cuadriver._binary_or_raise()


# ── CLI 调用与 daemon ─────────────────────────────────────────


def test_call_passes_json_and_screenshot_flag(monkeypatch):
    seen: list[list[str]] = []
    monkeypatch.setattr(cuadriver, "_binary_or_raise", lambda: "cua-driver")
    monkeypatch.setattr(cuadriver, "_ensure_daemon", lambda binary: None)

    def fake_run(binary: str, args: list[str], timeout: float) -> Any:
        seen.append([binary, *args])
        return _completed(args, 0, '{"ok": true}')

    monkeypatch.setattr(cuadriver, "_run", fake_run)
    out = cuadriver._call("get_desktop_state", {"a": 1}, screenshot_out="C:/x.png")
    assert out == {"ok": True}
    assert seen[0][:4] == ["cua-driver", "call", "get_desktop_state", '{"a": 1}']
    assert seen[0][-2:] == ["--screenshot-out-file", "C:/x.png"]


def test_call_surfaces_structured_error(monkeypatch):
    monkeypatch.setattr(cuadriver, "_binary_or_raise", lambda: "cua-driver")
    monkeypatch.setattr(cuadriver, "_ensure_daemon", lambda binary: None)
    monkeypatch.setattr(
        cuadriver,
        "_run",
        lambda binary, args, timeout: _completed(
            args, 1, '{"code": "window_target_not_found", "hint": "No window matches"}'
        ),
    )
    with pytest.raises(cuadriver.CuaDriverError) as excinfo:
        cuadriver._call("click", {"pid": 1})
    assert excinfo.value.code == "window_target_not_found"
    assert "No window matches" in str(excinfo.value)


def test_call_rejects_non_json_success(monkeypatch):
    monkeypatch.setattr(cuadriver, "_binary_or_raise", lambda: "cua-driver")
    monkeypatch.setattr(cuadriver, "_ensure_daemon", lambda binary: None)
    monkeypatch.setattr(
        cuadriver,
        "_run",
        lambda binary, args, timeout: _completed(args, 0, "not json"),
    )
    with pytest.raises(cuadriver.CuaDriverError, match="non-JSON"):
        cuadriver._call("list_windows", {})


def test_background_unavailable_escalates_once(monkeypatch):
    calls: list[dict[str, Any]] = []

    def fake_call(tool: str, args: dict[str, Any], **kwargs: Any) -> dict[str, Any]:
        calls.append(dict(args))
        if len(calls) == 1:
            raise cuadriver.CuaDriverError("blocked", code="background_unavailable")
        return {"ok": True}

    monkeypatch.setattr(cuadriver, "_call", fake_call)
    assert cuadriver._call_escalating("click", {"element_token": "s1:0"}) == {"ok": True}
    assert "delivery_mode" not in calls[0]
    assert calls[1]["delivery_mode"] == "foreground"


def test_other_errors_do_not_escalate(monkeypatch):
    calls: list[dict[str, Any]] = []

    def fake_call(tool: str, args: dict[str, Any], **kwargs: Any) -> dict[str, Any]:
        calls.append(dict(args))
        raise cuadriver.CuaDriverError("nope", code="window_target_not_found")

    monkeypatch.setattr(cuadriver, "_call", fake_call)
    with pytest.raises(cuadriver.CuaDriverError):
        cuadriver._call_escalating("click", {"element_token": "s1:0"})
    assert len(calls) == 1


def test_ensure_daemon_disables_telemetry_then_starts_serve(monkeypatch):
    events: list[Any] = []
    state = {"running": False}
    monkeypatch.setattr(cuadriver, "_telemetry_disabled", False)
    monkeypatch.setattr(cuadriver, "_daemon_owned", None)
    monkeypatch.setattr(cuadriver, "_daemon_binary", "")
    monkeypatch.setattr(cuadriver, "_atexit_registered", True)

    class FakeProc:
        def poll(self) -> None:
            return None

        def terminate(self) -> None:
            state["running"] = False

        def wait(self, timeout: float | None = None) -> int:
            return 0

    def fake_run(binary: str, args: list[str], timeout: float) -> Any:
        events.append(list(args))
        if args == ["status"]:
            text = (
                "Cua Driver daemon is running"
                if state["running"]
                else "Cua Driver daemon is not running"
            )
            return _completed(args, 0, text)
        return _completed(args, 0, "")

    def fake_popen(cmd: list[str], **kwargs: Any) -> FakeProc:
        events.append(cmd[1:])
        state["running"] = True
        return FakeProc()

    monkeypatch.setattr(cuadriver, "_run", fake_run)
    monkeypatch.setattr(cuadriver.subprocess, "Popen", fake_popen)
    cuadriver._ensure_daemon("cua-driver")
    assert ["telemetry", "disable"] in events
    assert ["serve"] in events
    assert events.index(["telemetry", "disable"]) < events.index(["serve"])


# ── 窗口 / 元素映射 ───────────────────────────────────────────


def test_list_windows_maps_records(monkeypatch):
    monkeypatch.setattr(cuadriver, "_call", lambda tool, args, **kw: {"windows": _WINDOWS})
    out = cuadriver.list_windows()
    assert out["windows"][0] == {
        "name": "Demo Editor",
        "class_name": "demo.exe",
        "automation_id": "",
        "handle": 200,
        "rect": {"x": 10, "y": 20, "width": 800, "height": 600},
        "pid": 42,
    }


def test_get_app_state_maps_elements_and_foreground(monkeypatch):
    captured: dict[str, Any] = {}

    def fake_call(tool: str, args: dict[str, Any], **kw: Any) -> dict[str, Any]:
        captured[tool] = args
        if tool == "list_windows":
            return {"windows": _WINDOWS}
        return {
            "window_title": "Demo Editor",
            "elements": _ELEMENTS,
            "elements_complete": False,
            "truncated": False,
        }

    monkeypatch.setattr(cuadriver, "_call", fake_call)
    out = cuadriver.get_app_state("", depth=3, max_elements=50)
    # 未指定窗口时取 z_index 最高的可见窗口
    assert captured["get_window_state"]["pid"] == 42
    assert captured["get_window_state"]["window_id"] == 200
    assert captured["get_window_state"]["tree_format"] == "elements"
    assert captured["get_window_state"]["max_depth"] == 3
    assert out["window"] == "Demo Editor"
    assert out["elements"][1] == {
        "role": "Edit",
        "name": "Name",
        "automation_id": "nameBox",
        "class_name": "",
        "rect": {"x": 20, "y": 70, "width": 200, "height": 24},
    }
    assert out["truncated"] is True


def test_get_app_state_matches_window_by_title(monkeypatch):
    captured: dict[str, Any] = {}

    def fake_call(tool: str, args: dict[str, Any], **kw: Any) -> dict[str, Any]:
        captured[tool] = args
        if tool == "list_windows":
            return {"windows": _WINDOWS}
        return {"window_title": "Background Helper", "elements": [], "truncated": False}

    monkeypatch.setattr(cuadriver, "_call", fake_call)
    cuadriver.get_app_state("Background Helper")
    assert captured["get_window_state"]["pid"] == 7
    assert captured["get_window_state"]["window_id"] == 100


def test_missing_window_raises(monkeypatch):
    monkeypatch.setattr(cuadriver, "_call", lambda tool, args, **kw: {"windows": _WINDOWS})
    with pytest.raises(cuadriver.CuaDriverError, match="window not found"):
        cuadriver.get_app_state("No Such Window")


def test_click_pixel_uses_desktop_scope(monkeypatch):
    seen: list[tuple[str, dict[str, Any]]] = []
    monkeypatch.setattr(
        cuadriver, "_call", lambda tool, args, **kw: (seen.append((tool, args)), {})[1]
    )
    out = cuadriver.click(x=15, y=25)
    assert out == {"ok": True, "x": 15, "y": 25}
    assert seen == [("click", {"scope": "desktop", "x": 15, "y": 25})]


def test_click_element_uses_snapshot_token(monkeypatch):
    seen: list[tuple[str, dict[str, Any]]] = []

    def fake_call(tool: str, args: dict[str, Any], **kw: Any) -> dict[str, Any]:
        seen.append((tool, args))
        if tool == "list_windows":
            return {"windows": _WINDOWS}
        if tool == "get_window_state":
            return {"elements": _ELEMENTS, "elements_complete": True}
        return {"ok": True}

    monkeypatch.setattr(cuadriver, "_call", fake_call)
    out = cuadriver.click(window="Demo Editor", name="Name")
    assert out == {"ok": True, "target": "Name"}
    click_args = [args for tool, args in seen if tool == "click"][0]
    assert click_args == {"element_token": "s00000001:1"}


def test_click_missing_control_raises(monkeypatch):
    def fake_call(tool: str, args: dict[str, Any], **kw: Any) -> dict[str, Any]:
        if tool == "list_windows":
            return {"windows": _WINDOWS}
        return {"elements": _ELEMENTS, "elements_complete": True}

    monkeypatch.setattr(cuadriver, "_call", fake_call)
    with pytest.raises(cuadriver.CuaDriverError, match="control not found"):
        cuadriver.click(window="Demo Editor", name="Nope")


def test_type_text_with_element_and_window(monkeypatch):
    seen: list[tuple[str, dict[str, Any]]] = []

    def fake_call(tool: str, args: dict[str, Any], **kw: Any) -> dict[str, Any]:
        seen.append((tool, args))
        if tool == "list_windows":
            return {"windows": _WINDOWS}
        if tool == "get_window_state":
            return {"elements": _ELEMENTS, "elements_complete": True}
        return {"ok": True}

    monkeypatch.setattr(cuadriver, "_call", fake_call)
    out = cuadriver.type_text(window="Demo Editor", name="Name", text="hello")
    assert out == {"ok": True, "text": "hello"}
    assert [a for t, a in seen if t == "type_text"][0] == {
        "element_token": "s00000001:1",
        "text": "hello",
    }

    seen.clear()
    out = cuadriver.type_text(window="Demo Editor", text="plain")
    assert out == {"ok": True, "text": "plain"}
    assert [a for t, a in seen if t == "type_text"][0] == {
        "pid": 42,
        "window_id": 200,
        "text": "plain",
    }


def test_set_value_uses_element_token(monkeypatch):
    seen: list[tuple[str, dict[str, Any]]] = []

    def fake_call(tool: str, args: dict[str, Any], **kw: Any) -> dict[str, Any]:
        seen.append((tool, args))
        if tool == "list_windows":
            return {"windows": _WINDOWS}
        if tool == "get_window_state":
            return {"elements": _ELEMENTS, "elements_complete": True}
        return {"ok": True}

    monkeypatch.setattr(cuadriver, "_call", fake_call)
    out = cuadriver.set_value(window="Demo Editor", automation_id="nameBox", value="new")
    assert out == {"ok": True, "value": "new"}
    assert [a for t, a in seen if t == "set_value"][0] == {
        "element_token": "s00000001:1",
        "value": "new",
    }
    with pytest.raises(cuadriver.CuaDriverError, match="set_value requires"):
        cuadriver.set_value(value="new")


# ── 键序列 ────────────────────────────────────────────────────


def test_key_actions_translate_sendkeys():
    assert cuadriver.key_actions("{Ctrl}a") == [("hotkey", {"keys": ["ctrl", "a"]})]
    assert cuadriver.key_actions("{Ctrl}{Shift}{Esc}") == [
        ("hotkey", {"keys": ["ctrl", "shift", "escape"]})
    ]
    assert cuadriver.key_actions("{Enter}") == [("press_key", {"key": "return"})]
    assert cuadriver.key_actions("hello") == [("type_text", {"text": "hello"})]
    assert cuadriver.key_actions("{Ctrl}s{Tab}") == [
        ("hotkey", {"keys": ["ctrl", "s"]}),
        ("press_key", {"key": "tab"}),
    ]
    with pytest.raises(cuadriver.CuaDriverError, match="modifier"):
        cuadriver.key_actions("{Ctrl}")


def test_key_executes_actions_and_types_into_foreground(monkeypatch):
    seen: list[tuple[str, dict[str, Any]]] = []

    def fake_call(tool: str, args: dict[str, Any], **kw: Any) -> dict[str, Any]:
        if tool == "list_windows":
            return {"windows": _WINDOWS}
        seen.append((tool, args))
        return {"ok": True}

    monkeypatch.setattr(cuadriver, "_call", fake_call)
    assert cuadriver.key("{Ctrl}a") == {"ok": True, "keys": "{Ctrl}a"}
    assert seen == [("hotkey", {"keys": ["ctrl", "a"]})]
    seen.clear()
    assert cuadriver.key("hi") == {"ok": True, "keys": "hi"}
    assert seen == [("type_text", {"pid": 42, "window_id": 200, "text": "hi"})]


# ── 滚动 / 截图 ───────────────────────────────────────────────


def test_scroll_clamps_and_validates_direction(monkeypatch):
    seen: list[tuple[str, dict[str, Any]]] = []

    def fake_call(tool: str, args: dict[str, Any], **kw: Any) -> dict[str, Any]:
        if tool == "list_windows":
            return {"windows": _WINDOWS}
        seen.append((tool, args))
        return {"ok": True}

    monkeypatch.setattr(cuadriver, "_call", fake_call)
    out = cuadriver.scroll(window="Demo Editor", direction="down", amount=99)
    assert out == {"ok": True, "direction": "down", "amount": 50}
    assert seen == [
        (
            "scroll",
            {"pid": 42, "window_id": 200, "direction": "down", "amount": 50, "by": "line"},
        )
    ]
    with pytest.raises(cuadriver.CuaDriverError, match="up or down"):
        cuadriver.scroll(direction="left")


def test_screenshot_reads_driver_png(monkeypatch):
    def fake_call(
            tool: str, args: dict[str, Any], *, screenshot_out: str | None = None
    ) -> dict[str, Any]:
        assert tool == "get_desktop_state"
        assert args == {"max_image_dimension": 0}
        assert screenshot_out
        Path(screenshot_out).write_bytes(_PNG)
        return {"capture_id": "capture_x"}

    monkeypatch.setattr(cuadriver, "_call", fake_call)
    out = cuadriver.screenshot()
    assert out["mime"] == "image/png"
    assert out["bytes"] == len(_PNG)
    assert (out["width"], out["height"]) == (64, 32)
    assert base64.b64decode(out["image_base64"]) == _PNG


def test_screenshot_rejects_non_png(monkeypatch):
    def fake_call(
            tool: str, args: dict[str, Any], *, screenshot_out: str | None = None
    ) -> dict[str, Any]:
        Path(screenshot_out).write_bytes(b"not a png")
        return {}

    monkeypatch.setattr(cuadriver, "_call", fake_call)
    with pytest.raises(cuadriver.CuaDriverError, match="not a PNG"):
        cuadriver.screenshot()
