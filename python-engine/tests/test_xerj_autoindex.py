"""xerj 会话自动索引：命令形状、去重、退避、开关与失败隔离。"""

from __future__ import annotations

import threading
import time
from types import SimpleNamespace

import pytest

from app.tools import xerj_autoindex as xa


@pytest.fixture(autouse=True)
def _isolated_state(monkeypatch):
    monkeypatch.setattr(xa, "_inflight", set())
    monkeypatch.setattr(xa, "_indexed", set())
    monkeypatch.setattr(xa, "_failed_at", {})


def test_prefix_is_stable_and_legal(tmp_path):
    a = xa._prefix_for(str(tmp_path))
    b = xa._prefix_for(str(tmp_path))
    assert a == b
    assert a.startswith("chiron-")
    assert all(ch.islower() or ch.isdigit() or ch == "-" for ch in a)
    assert xa._prefix_for(str(tmp_path / "sub")) != a


def test_normalize_root_rejects_missing_and_files(tmp_path):
    f = tmp_path / "a.txt"
    f.write_text("x", encoding="utf-8")
    assert xa._normalize_root(str(f)) == ""
    assert xa._normalize_root(str(tmp_path / "nope")) == ""
    assert xa._normalize_root("") == ""
    assert xa._normalize_root(str(tmp_path)) == str(tmp_path.resolve())


def test_run_autoindex_invokes_cli_and_marks_indexed(tmp_path, monkeypatch):
    root = tmp_path / "proj"
    root.mkdir()
    root_s = str(root.resolve())
    key = xa._state_key(root_s)
    captured = {}

    def fake_run(cmd, **kwargs):
        captured["cmd"] = cmd
        captured["kwargs"] = kwargs
        return SimpleNamespace(returncode=0, stdout="xerj-done ok", stderr="")

    monkeypatch.setattr(xa, "_xerj_command", lambda: "C:/xerj/xerj.exe")
    monkeypatch.setattr(xa, "_endpoint_reachable", lambda url: True)
    monkeypatch.setattr(xa.settings, "xerj_mcp_url", "http://127.0.0.1:9200")
    monkeypatch.setattr(xa.subprocess, "run", fake_run)

    xa._run_autoindex(root_s, key)

    cmd = captured["cmd"]
    assert cmd[:4] == ["C:/xerj/xerj.exe", "--disable-feedback", "autoindex", root_s]
    assert cmd[cmd.index("--url") + 1] == "http://127.0.0.1:9200"
    assert cmd[cmd.index("--prefix") + 1] == xa._prefix_for(root_s)
    assert "--quiet" in cmd
    assert captured["kwargs"]["env"]["XERJ_DISABLE_FEEDBACK"] == "true"
    assert key in xa._indexed
    assert key not in xa._failed_at


def test_run_autoindex_failure_is_isolated_and_cools_down(tmp_path, monkeypatch):
    root = tmp_path / "proj"
    root.mkdir()
    root_s = str(root.resolve())
    key = xa._state_key(root_s)
    monkeypatch.setattr(xa, "_xerj_command", lambda: "xerj")
    monkeypatch.setattr(xa, "_endpoint_reachable", lambda url: True)
    monkeypatch.setattr(
        xa.subprocess,
        "run",
        lambda cmd, **kw: SimpleNamespace(returncode=4, stdout='{"decision":"x"}', stderr=""),
    )

    xa._run_autoindex(root_s, key)
    assert key not in xa._indexed
    assert key in xa._failed_at
    # 冷却期内不再排程
    assert xa.maybe_schedule_autoindex(root_s) is False


def test_run_autoindex_missing_binary_or_endpoint_does_not_raise(tmp_path, monkeypatch):
    root = tmp_path / "proj"
    root.mkdir()
    root_s = str(root.resolve())
    key = xa._state_key(root_s)

    monkeypatch.setattr(xa, "_xerj_command", lambda: None)
    xa._run_autoindex(root_s, key)
    assert key in xa._failed_at

    monkeypatch.setattr(xa, "_xerj_command", lambda: "xerj")
    monkeypatch.setattr(xa, "_endpoint_reachable", lambda url: False)
    xa._run_autoindex(root_s, key)
    assert key in xa._failed_at
    assert key not in xa._indexed


def test_schedule_disabled_by_setting(tmp_path, monkeypatch):
    monkeypatch.setattr(xa.settings, "xerj_autoindex_enabled", False)
    monkeypatch.setattr(xa, "_run_autoindex", lambda *a, **k: pytest.fail("should not run"))
    assert xa.maybe_schedule_autoindex(str(tmp_path)) is False


def test_schedule_dedupes_inflight_and_after_success(tmp_path, monkeypatch):
    root = tmp_path / "proj"
    root.mkdir()
    root_s = str(root.resolve())
    calls: list[str] = []
    gate = threading.Event()

    def fake_run(root_arg, key_arg):
        calls.append(root_arg)
        gate.wait(timeout=2)

    monkeypatch.setattr(xa, "_run_autoindex", fake_run)
    assert xa.maybe_schedule_autoindex(root_s) is True
    deadline = time.monotonic() + 2
    while not calls and time.monotonic() < deadline:
        time.sleep(0.01)
    assert calls == [root_s]
    # 进行中再调不重复起线程
    assert xa.maybe_schedule_autoindex(root_s) is False
    gate.set()
    key = xa._state_key(root_s)
    deadline = time.monotonic() + 2
    while key in xa._inflight and time.monotonic() < deadline:
        time.sleep(0.01)
    # 已成功的目录不再排程
    xa._indexed.add(key)
    assert xa.maybe_schedule_autoindex(root_s) is False
    assert calls == [root_s]
