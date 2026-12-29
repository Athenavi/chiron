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
    monkeypatch.setattr(xa, "_dirty", set())
    monkeypatch.setattr(xa, "_failed_at", {})
    monkeypatch.setattr(xa, "_epoch", {})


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
    xa._dirty.add(key)

    xa._run_autoindex(root_s, key)

    cmd = captured["cmd"]
    assert cmd[:4] == ["C:/xerj/xerj.exe", "--disable-feedback", "autoindex", root_s]
    assert cmd[cmd.index("--url") + 1] == "http://127.0.0.1:9200"
    assert cmd[cmd.index("--prefix") + 1] == xa._prefix_for(root_s)
    assert "--quiet" in cmd
    assert captured["kwargs"]["env"]["XERJ_DISABLE_FEEDBACK"] == "true"
    assert key in xa._indexed
    assert key not in xa._dirty
    assert key not in xa._failed_at
    assert xa.is_index_ready(root_s) is True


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

    def fake_run(root_arg, key_arg, *, epoch=None):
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


def _wait_until(predicate, timeout: float = 5.0) -> bool:
    deadline = time.monotonic() + timeout
    while not predicate() and time.monotonic() < deadline:
        time.sleep(0.01)
    return bool(predicate())


def test_mark_dirty_demotes_indexed_root_and_reschedules(tmp_path, monkeypatch):
    root = tmp_path / "proj"
    root.mkdir()
    root_s = str(root.resolve())
    key = xa._state_key(root_s)
    calls: list[str] = []
    done = threading.Event()

    def fake_run(root_arg, key_arg, *, epoch=None):
        calls.append(root_arg)
        done.set()

    monkeypatch.setattr(xa, "_run_autoindex", fake_run)
    # 未跟踪的根写文件不应该顺手起索引
    assert xa.mark_dirty(root_s) is False
    assert calls == []

    xa._indexed.add(key)
    assert xa.is_index_ready(root_s) is True
    assert xa.mark_dirty(root_s) is True
    assert done.wait(5)
    # 等 worker 收尾（finally 里才决定是否重排），否则断言会与后台重排竞态。
    assert _wait_until(lambda: key not in xa._inflight)
    assert calls == [root_s]
    assert xa.is_index_ready(root_s) is False
    assert key not in xa._dirty


def test_mark_dirty_during_build_reschedules_once(tmp_path, monkeypatch):
    root = tmp_path / "proj"
    root.mkdir()
    root_s = str(root.resolve())
    key = xa._state_key(root_s)
    calls: list[str] = []
    started = threading.Event()
    release = threading.Event()

    def fake_run(root_arg, key_arg, *, epoch=None):
        calls.append(root_arg)
        if len(calls) == 1:
            started.set()
            release.wait(5)

    monkeypatch.setattr(xa, "_run_autoindex", fake_run)
    xa._indexed.add(key)
    assert xa.mark_dirty(root_s) is True
    assert started.wait(5)
    # 第一轮构建进行中又发生写入：worker 正在跑，本次只标脏、不再起线程。
    assert xa.mark_dirty(root_s) is False
    release.set()
    assert _wait_until(lambda: len(calls) == 2)
    assert _wait_until(lambda: key not in xa._inflight)
    # 恰好补跑一次且不会无限重排。
    assert calls == [root_s, root_s]
    assert key not in xa._dirty


def test_forget_root_clears_index_state_even_after_dir_removed(tmp_path):
    root = tmp_path / "proj"
    root.mkdir()
    root_s = str(root.resolve())
    key = xa._state_key(root_s)
    xa._indexed.add(key)
    xa._dirty.add(key)
    xa._failed_at[key] = 0.0

    assert xa.forget_root(root_s, remove_remote=False) is True
    assert key not in xa._indexed
    assert key not in xa._dirty
    assert key not in xa._failed_at
    assert xa.is_index_ready(root_s) is False
    assert xa._epoch[key] == 1

    # 影子目录已删掉时仍要能清理（路径按绝对路径哈希，不能因不存在而放弃）。
    root.rmdir()
    assert xa.forget_root(root_s, remove_remote=False) is True
    assert xa._epoch[key] == 2


def test_lazy_shadow_skips_schedule(tmp_path, monkeypatch):
    root = tmp_path / "shadow"
    root.mkdir()
    monkeypatch.setattr(xa, "_is_lazy_shadow_root", lambda: True)
    monkeypatch.setattr(xa, "_run_autoindex", lambda *a, **k: pytest.fail("should not run"))
    assert xa.maybe_schedule_autoindex(str(root)) is False


def test_stale_worker_after_forget_does_not_mark_indexed(tmp_path, monkeypatch):
    root = tmp_path / "proj"
    root.mkdir()
    root_s = str(root.resolve())
    key = xa._state_key(root_s)
    monkeypatch.setattr(xa, "_xerj_command", lambda: "C:/xerj/xerj.exe")
    monkeypatch.setattr(xa, "_endpoint_reachable", lambda url: True)
    monkeypatch.setattr(xa.settings, "xerj_mcp_url", "http://127.0.0.1:9200")
    monkeypatch.setattr(
        xa.subprocess,
        "run",
        lambda cmd, **kw: SimpleNamespace(returncode=0, stdout="", stderr=""),
    )

    # 模拟旧线程拿到 epoch=0 时，forget_root 已经把它推进到 epoch=1。
    xa.forget_root(root_s, remove_remote=False)
    xa._run_autoindex(root_s, key, epoch=0)
    assert key not in xa._indexed
    assert xa.is_index_ready(root_s) is False
