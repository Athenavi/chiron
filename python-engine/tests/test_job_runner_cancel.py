"""后台命令取消：终止整棵进程树（Windows Job Object）与 kill watcher 接线。"""
from __future__ import annotations

import pytest

from app.tools import job_runner


class _FakeJob:
    def __init__(self) -> None:
        self.closed = 0

    def close(self) -> None:
        self.closed += 1


class _FakeProc:
    def __init__(self) -> None:
        self.returncode: int | None = None
        self.pid = 42424
        self.killed = False
        self.waited = False

    def kill(self) -> None:
        self.killed = True
        self.returncode = 0

    async def wait(self) -> int | None:
        self.waited = True
        return self.returncode


class _FakeRedis:
    def __init__(self) -> None:
        self.reads = 0

    async def get(self, _key: str) -> bytes:
        self.reads += 1
        return b"1"


@pytest.mark.asyncio
async def test_kill_proc_closes_job_and_kills_direct_child() -> None:
    proc = _FakeProc()
    job = _FakeJob()
    await job_runner._kill_proc(proc, job)
    assert job.closed == 1
    assert proc.killed is True
    assert proc.waited is True


@pytest.mark.asyncio
async def test_kill_watcher_passes_job_to_kill_proc(monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setattr(job_runner, "KILL_POLL_INTERVAL", 0)
    proc = _FakeProc()
    job = _FakeJob()
    await job_runner._kill_watcher(_FakeRedis(), "job_cancel", proc, job)
    assert job.closed == 1
    assert proc.killed is True
