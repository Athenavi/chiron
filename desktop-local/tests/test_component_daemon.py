"""组件管理守护进程（stdio JSON-RPC）的回归测试。"""

from __future__ import annotations

import io
import json
from typing import Any

import pytest
from app.components import (
    ComponentError,
    ComponentManager,
    SourceUnconfiguredError,
    StartFailedError,
)
from app.components import daemon as daemon_mod
from app.config import Settings


class FakeManager:
    """只记录调用与返回固定形状，不 spawn 任何进程。"""

    def __init__(self) -> None:
        self.calls: list[tuple[str, str]] = []
        self.fail: BaseException | None = None
        self.supervisor_stopped = False
        self.stop_all_called = False

    def source_summary(self) -> dict[str, Any]:
        return {"configured": False, "kind": "", "location": "", "available": False, "detail": "未配置"}

    def list(self) -> list[dict[str, Any]]:
        self.calls.append(("list", ""))
        return [{"name": "pageindex", "installed": False, "running": False}]

    def status(self, name: str) -> dict[str, Any]:
        self.calls.append(("status", name))
        return {"name": name, "running": False}

    def install(self, name: str) -> dict[str, Any]:
        self.calls.append(("install", name))
        if self.fail is not None:
            raise self.fail
        return {"name": name, "version": "0.1.0"}

    def set_component_env(self, name: str, env: dict[str, str]) -> dict[str, str]:
        self.calls.append(("set_component_env", name))
        self.last_env = dict(env)
        return dict(env)

    def start(self, name: str) -> dict[str, Any]:
        self.calls.append(("start", name))
        if self.fail is not None:
            raise self.fail
        return {"name": name, "running": True, "port": 9000}

    def stop(self, name: str) -> dict[str, Any]:
        self.calls.append(("stop", name))
        return {"name": name, "stopped": True}

    def remove(self, name: str) -> dict[str, Any]:
        self.calls.append(("remove", name))
        return {"name": name, "removed": True}

    def stop_supervisor(self) -> None:
        self.supervisor_stopped = True

    def stop_all(self) -> list[dict[str, Any]]:
        self.stop_all_called = True
        return []


def test_list_returns_source_and_components():
    manager = FakeManager()
    resp = daemon_mod.handle_request(manager, {"id": 1, "method": "list"})
    assert resp["ok"] is True
    assert resp["id"] == 1
    assert resp["result"]["source"]["configured"] is False
    assert resp["result"]["components"][0]["name"] == "pageindex"


@pytest.mark.parametrize(
    ("method", "expected_call"),
    [
        ("status", ("status", "pageindex")),
        ("install", ("install", "pageindex")),
        ("start", ("start", "pageindex")),
        ("stop", ("stop", "pageindex")),
        ("remove", ("remove", "pageindex")),
    ],
)
def test_component_methods_dispatch(method: str, expected_call: tuple[str, str]):
    manager = FakeManager()
    resp = daemon_mod.handle_request(
        manager, {"id": 7, "method": method, "params": {"name": "pageindex"}}
    )
    assert resp["ok"] is True
    assert resp["id"] == 7
    assert manager.calls == [expected_call]


def test_missing_name_and_unknown_method_are_errors():
    manager = FakeManager()
    missing = daemon_mod.handle_request(manager, {"id": 2, "method": "start", "params": {}})
    assert missing["ok"] is False
    assert missing["error"]["code"] == "invalid_request"
    assert manager.calls == []

    unknown = daemon_mod.handle_request(manager, {"id": 3, "method": "explode"})
    assert unknown["ok"] is False
    assert unknown["error"]["code"] == "unknown_method"

    not_object = daemon_mod.handle_request(manager, ["not", "a", "dict"])
    assert not_object["ok"] is False
    assert not_object["error"]["code"] == "invalid_request"


def test_error_codes_are_aliased_and_retryable_is_preserved():
    manager = FakeManager()
    manager.fail = SourceUnconfiguredError("未配置组件源")
    resp = daemon_mod.handle_request(manager, {"id": 4, "method": "install", "params": {"name": "pageindex"}})
    assert resp["ok"] is False
    assert resp["error"]["code"] == "source_unconfigured"
    assert resp["error"]["status"] == 409
    assert resp["error"]["retryable"] is False

    manager.fail = StartFailedError("启动超时", retryable=True)
    resp = daemon_mod.handle_request(manager, {"id": 5, "method": "start", "params": {"name": "pageindex"}})
    assert resp["ok"] is False
    assert resp["error"]["code"] == "start_timeout"
    assert resp["error"]["retryable"] is True
    assert resp["error"]["status"] == 500

    manager.fail = ComponentError("普通错误")
    resp = daemon_mod.handle_request(manager, {"id": 6, "method": "start", "params": {"name": "pageindex"}})
    assert resp["error"]["code"] == "component_error"

    manager.fail = RuntimeError("boom")
    resp = daemon_mod.handle_request(manager, {"id": 8, "method": "start", "params": {"name": "pageindex"}})
    assert resp["error"]["code"] == "internal_error"
    assert "boom" in resp["error"]["message"]


def test_serve_handles_json_lines_bad_lines_and_stops_at_eof():
    manager = FakeManager()
    lines = [
        "",
        json.dumps({"id": 1, "method": "list"}),
        "not json",
        json.dumps({"id": 2, "method": "nope"}),
        json.dumps({"id": 3, "method": "stop", "params": {"name": "langextract"}}),
    ]
    stdout = io.StringIO()
    daemon_mod.serve(manager, io.StringIO("\n".join(lines) + "\n"), stdout)
    responses = [json.loads(line) for line in stdout.getvalue().splitlines() if line.strip()]
    assert [resp["id"] for resp in responses] == [1, None, 2, 3]
    assert responses[0]["ok"] is True
    assert responses[1]["error"]["code"] == "invalid_json"
    assert responses[2]["error"]["code"] == "unknown_method"
    assert responses[3]["ok"] is True
    assert manager.calls[-1] == ("stop", "langextract")


def test_real_manager_lists_components_and_reports_unconfigured_source(tmp_path, monkeypatch):
    monkeypatch.delenv("CHIRON_COMPONENT_BASE_URL", raising=False)
    monkeypatch.delenv("CHIRON_COMPONENT_BASE_URL_LOCAL", raising=False)
    settings = Settings(data_dir=tmp_path / "data", pg_enabled=False, redis_enabled=False)
    manager = ComponentManager(settings)

    listed = daemon_mod.handle_request(manager, {"id": 1, "method": "list"})
    assert listed["ok"] is True
    names = [item["name"] for item in listed["result"]["components"]]
    assert names == ["pageindex", "langextract"]
    assert all(item["installed"] is False for item in listed["result"]["components"])

    install = daemon_mod.handle_request(
        manager, {"id": 2, "method": "install", "params": {"name": "pageindex"}}
    )
    assert install["ok"] is False
    assert install["error"]["code"] == "source_unconfigured"
    assert "CHIRON_COMPONENT_BASE_URL" in install["error"]["message"]


def test_start_passes_env_to_manager():
    manager = FakeManager()
    resp = daemon_mod.handle_request(
        manager,
        {"id": 9, "method": "start", "params": {"name": "pageindex", "env": {"LOG_LEVEL": "debug"}}},
    )
    assert resp["ok"] is True
    assert ("set_component_env", "pageindex") in manager.calls
    assert manager.last_env == {"LOG_LEVEL": "debug"}


def test_start_rejects_non_object_env():
    manager = FakeManager()
    resp = daemon_mod.handle_request(
        manager,
        {"id": 10, "method": "start", "params": {"name": "pageindex", "env": ["LOG_LEVEL"]}},
    )
    assert resp["ok"] is False
    assert resp["error"]["code"] == "invalid_config"


def test_manager_component_env_validation_and_child_env(tmp_path):
    settings = Settings(data_dir=tmp_path / "data", pg_enabled=False, redis_enabled=False)
    manager = ComponentManager(settings)
    spec = manager.specs()[0]
    assert spec.name == "pageindex"
    manager.set_component_env(spec.name, {"LOG_LEVEL": "debug"})
    env = manager._child_env(spec, "0.1.0", 9123)
    assert env["LOG_LEVEL"] == "debug"
    assert env["CHIRON_DATA_DIR"] == str(settings.data_dir)

    bad_envs: list[dict[str, object]] = [
        {"CHIRON_DATA_DIR": "x"},
        {"PATH": "/evil"},
        {"NOT-A-NAME": "x"},
        {"LOG_LEVEL": {"nested": 1}},
        {"LOG_LEVEL": "x" * 5000},
        {f"K{i}": "v" for i in range(65)},
    ]
    for bad in bad_envs:
        with pytest.raises(ComponentError):
            manager.set_component_env(spec.name, bad)  # type: ignore[arg-type]

    manager.set_component_env(spec.name, {})
    assert "LOG_LEVEL" not in manager._child_env(spec, "0.1.0", 9123)
