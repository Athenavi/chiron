"""computer.py 注册契约与非 Windows 失败语义。"""

from __future__ import annotations

import pytest

import app.main  # noqa: F401 — 初始化 app 包
from app.tools import computer
from app.tools.registry import registry

EXPECTED = {
    "computer_list_windows",
    "computer_get_app_state",
    "computer_click",
    "computer_type",
    "computer_set_value",
    "computer_key",
    "computer_scroll",
    "computer_screenshot",
}


def test_computer_tools_registered():
    registered = {n for n in registry.list_names() if n.startswith("computer_")}
    assert registered == EXPECTED


def test_computer_schemas_require_inputs():
    assert "text" in registry.get("computer_type").parameters.get("required", [])
    assert "value" in registry.get("computer_set_value").parameters.get("required", [])
    assert "keys" in registry.get("computer_key").parameters.get("required", [])


async def test_click_without_target_returns_error():
    assert "error" in await computer.computer_click()


async def test_type_without_text_returns_error():
    assert "error" in await computer.computer_type(text="")


async def test_non_windows_fails_loud(monkeypatch):
    monkeypatch.setattr(computer.sys, "platform", "linux")
    with pytest.raises(computer.ComputerUnavailableError, match="Windows-only"):
        await computer.computer_list_windows()
