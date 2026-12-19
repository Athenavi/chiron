"""设备浏览器后端的 tab_id 透传与请求形状。

设备端（Electron 的 WebContentsView）一次只解析一个活动视图；工具层传入的
``tab_id`` 必须交给设备端先切换标签，不能在后端里被丢弃。
"""

from __future__ import annotations

import asyncio

from app.tools import browser_device


def test_with_tab_id_ignores_absent_and_non_positive_values():
    assert browser_device._with_tab_id({}, None) == {}
    assert browser_device._with_tab_id({}, 0) == {}
    assert browser_device._with_tab_id({}, -3) == {}
    assert browser_device._with_tab_id({"url": "https://example.com"}, 2) == {
        "url": "https://example.com",
        "tab_id": 2,
    }


def _capture_calls(monkeypatch):
    calls: list[tuple[str, dict, dict]] = []

    class FakeResponse:
        status_code = 200

        def json(self):
            return {"data": {"result": {"ok": True}, "events": []}}

    class FakeClient:
        def __init__(self, *args, **kwargs):
            pass

        async def __aenter__(self):
            return self

        async def __aexit__(self, *args):
            return None

        async def post(self, url, json=None, headers=None):
            calls.append((url, json, headers))
            return FakeResponse()

    import httpx

    monkeypatch.setattr(httpx, "AsyncClient", FakeClient)
    return calls


def test_backend_methods_forward_tab_id(monkeypatch):
    calls = _capture_calls(monkeypatch)
    backend = browser_device.DeviceBrowserBackend("http://gw/", "tok", "proj-1")

    async def scenario():
        await backend.navigate("u", "https://example.com", tab_id=3)
        await backend.click("u", "#go", tab_id=3)
        await backend.type_text("u", "#q", "hi", tab_id=3, press_enter=True)
        await backend.read("u", "body", tab_id=3)
        await backend.screenshot("u", full_page=True, tab_id=3)
        await backend.scroll("u", "down", 500, tab_id=3)
        await backend.state("u", tab_id=3)

    asyncio.run(scenario())
    expected = [
        ("navigate", {"url": "https://example.com", "tab_id": 3}),
        ("click", {"selector": "#go", "tab_id": 3}),
        ("type", {"selector": "#q", "text": "hi", "press_enter": True, "tab_id": 3}),
        ("read", {"selector": "body", "tab_id": 3}),
        ("screenshot", {"fullPage": True, "tab_id": 3}),
        ("scroll", {"direction": "down", "amount": 500, "tab_id": 3}),
        ("get_state", {"tab_id": 3}),
    ]
    assert [(call[1]["op"], call[1]["params"]) for call in calls] == expected
    assert calls[0][0] == "http://gw/v1/device-browser/proj-1"
    assert calls[0][2] == {"X-Internal-Token": "tok"}


def test_backend_omits_tab_id_when_not_requested(monkeypatch):
    calls = _capture_calls(monkeypatch)
    backend = browser_device.DeviceBrowserBackend("http://gw", "tok", "proj-1")
    asyncio.run(backend.navigate("u", "https://example.com"))
    assert calls[0][1]["params"] == {"url": "https://example.com"}
