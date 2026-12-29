"""BG-4：后台作业历史持久化、Redis 回退与跨重启查询。"""
from __future__ import annotations

import json

import pytest

from app.tools import job_runner, job_store, jobs


class _FakePool:
    def __init__(self, *, rows=None, row=None) -> None:
        self.rows = rows or []
        self.row = row
        self.executed: list[tuple[str, tuple]] = []

    async def execute(self, sql, *args):  # noqa: ANN001
        self.executed.append((sql, args))
        return "INSERT 0 1"

    async def fetchrow(self, sql, *args):  # noqa: ANN001
        self.queries = getattr(self, "queries", []) + [(sql, args)]
        return self.row

    async def fetch(self, sql, *args):  # noqa: ANN001
        self.queries = getattr(self, "queries", []) + [(sql, args)]
        return self.rows


@pytest.mark.asyncio
async def test_upsert_job_uses_conflict_patch_and_terminal_guard(monkeypatch) -> None:
    pool = _FakePool()
    monkeypatch.setattr(job_store, "_get_pool", lambda: pool)
    await job_store.upsert_job(
        job_id="job_1", status="running", command="echo hi", session_id="s1",
        user_id="u1", tenant_id=7,
    )
    await job_store.upsert_job(
        job_id="job_1", status="completed", exit_code=0, output="hi",
    )
    assert len(pool.executed) == 2
    sql, args = pool.executed[0]
    assert "ON CONFLICT (job_id) DO UPDATE" in sql
    assert args[:6] == ("job_1", 7, "s1", "u1", "echo hi", "running")
    sql2, args2 = pool.executed[1]
    assert "'completed'" in sql2 and "finished_at" in sql2
    assert args2[0] == "job_1" and args2[5] == "completed" and args2[7] == "hi"


@pytest.mark.asyncio
async def test_list_jobs_previews_output(monkeypatch) -> None:
    row = {
        "job_id": "job_long", "command": "cat big", "status": "completed",
        "exit_code": 0, "output": "x" * 5000, "output_truncated": False,
        "error": "", "created_at": 1700000000, "updated_at": 1700000001,
    }
    pool = _FakePool(rows=[row])
    monkeypatch.setattr(job_store, "_get_pool", lambda: pool)
    out = await job_store.list_jobs("s1", 20)
    assert len(out) == 1
    assert len(out[0]["output"]) == 4096
    assert out[0]["output_truncated"] is True
    sql, args = pool.queries[0]
    assert "session_id = $1" in sql and args == ("s1", 20, 4096)


@pytest.mark.asyncio
async def test_job_list_merges_pg_history_and_prefers_redis(monkeypatch) -> None:
    class _Redis:
        async def zrevrange(self, *_a):
            return [b"job_redis"]

        async def hgetall(self, *_a):
            return {b"status": b"completed", b"command": b"echo redis", b"created_at": b"200"}

        async def get(self, *_a):
            return json.dumps({"status": "completed", "output": "from redis", "exit_code": 0}).encode()

    async def _get_redis():
        return _Redis()

    async def _safe_list(_sid, _limit):
        return [
            {"job_id": "job_redis", "status": "failed", "command": "stale", "created_at": "200"},
            {"job_id": "job_db", "status": "completed", "command": "echo history",
             "created_at": "100", "output": "old", "output_truncated": False},
        ]

    monkeypatch.setattr(jobs, "_get_redis", _get_redis)
    monkeypatch.setattr(job_store, "safe_list", _safe_list)
    monkeypatch.setattr(jobs, "_jobs", {})
    monkeypatch.setattr(jobs, "_job_sessions", {})
    out = await jobs._list_jobs("hist-s", 10)
    by_id = {j["job_id"]: j for j in out["jobs"]}
    assert [j["job_id"] for j in out["jobs"]] == ["job_redis", "job_db"]
    assert by_id["job_redis"]["output"] == "from redis"
    assert by_id["job_redis"]["status"] == "completed"
    assert by_id["job_db"]["command"] == "echo history"


@pytest.mark.asyncio
async def test_job_session_and_output_fall_back_to_pg(monkeypatch) -> None:
    async def _no_redis():
        return None

    persisted = {
        "job_id": "job_pg", "session_id": "s-pg", "command": "echo pg",
        "status": "completed", "exit_code": 0, "output": "persisted-output",
        "created_at": "100", "updated_at": "101", "output_truncated": False,
    }

    async def _safe_fetch(_job_id):
        return persisted

    async def _safe_find(_job_id):
        return persisted

    monkeypatch.setattr(jobs, "_get_redis", _no_redis)
    monkeypatch.setattr(job_store, "safe_fetch", _safe_fetch)
    monkeypatch.setattr(job_store, "safe_find", _safe_find)
    assert await jobs.job_session_id("job_pg") == "s-pg"
    out = await jobs.job_output("job_pg")
    assert out["status"] == "completed"
    assert out["output"] == "persisted-output"
    assert out["command"] == "echo pg"


@pytest.mark.asyncio
async def test_runner_writes_pg_even_without_redis(monkeypatch) -> None:
    calls: list[dict] = []

    async def _persist(**fields):
        calls.append(fields)

    monkeypatch.setattr(job_runner, "_persist_job", _persist)
    await job_runner._write_meta(None, "job_x", "running", "echo x", "s1")
    await job_runner._write_result(None, "job_x", "completed", "x", 0)
    assert [c["status"] for c in calls] == ["running", "completed"]
    assert calls[0]["command"] == "echo x" and calls[0]["session_id"] == "s1"
    assert calls[1]["output"] == "x" and calls[1]["exit_code"] == 0


@pytest.mark.asyncio
async def test_safe_upsert_swallows_db_errors(monkeypatch) -> None:
    async def _boom(**_kw):
        raise RuntimeError("db down")

    monkeypatch.setattr(job_store, "upsert_job", _boom)
    await job_store.safe_upsert(job_id="job_bad", status="running")
    out = await job_store.safe_list("s1")
    assert out == []
