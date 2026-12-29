"""BG-3 周期后台任务调度（cron/时区/错过补偿/并发策略/持久化）测试。"""

from __future__ import annotations

from datetime import UTC, datetime
from typing import Any

import pytest

from app.tools import scheduled_jobs as sj


def _utc(*args: int) -> datetime:
    return datetime(*args, tzinfo=UTC)


class _FakeRedis:
    def __init__(self) -> None:
        self._hash: dict[str, bytes] = {}

    async def hgetall(self, _key: str) -> dict[str, bytes]:
        return dict(self._hash)

    async def hset(self, _key: str, field: str, value: str) -> int:
        self._hash[field] = value.encode("utf-8")
        return 1

    async def hdel(self, _key: str, field: str) -> int:
        return 1 if self._hash.pop(field, None) is not None else 0


def _scheduler(
    *,
    now: datetime,
    submit: Any = None,
    is_running: Any = None,
) -> tuple[sj.Scheduler, sj.MemoryScheduleStore, list[dict[str, Any]]]:
    store = sj.MemoryScheduleStore()
    calls: list[dict[str, Any]] = []

    async def default_submit(command: str, **kwargs: Any) -> str:
        calls.append({"command": command, **kwargs})
        return f"job_{len(calls)}"

    sched = sj.Scheduler(
        store=store,
        submit=submit or default_submit,
        is_running=is_running,
        now_fn=lambda: now,
    )
    return sched, store, calls


# ── cron 表达式 ──────────────────────────────────────────────────


def test_cron_next_after_steps_and_weekdays() -> None:
    every15 = sj.CronExpr.parse("*/15 * * * *")
    assert every15.next_after(_utc(2026, 1, 1, 12, 7), UTC) == _utc(2026, 1, 1, 12, 15)

    weekdays = sj.CronExpr.parse("0 9 * * 1-5")
    # 2026-01-03 是周六，下一次应落到周一 09:00。
    assert weekdays.next_after(_utc(2026, 1, 3, 12, 0), UTC) == _utc(2026, 1, 5, 9, 0)

    sunday = sj.CronExpr.parse("0 8 * * 7")
    assert sunday.next_after(_utc(2026, 1, 5, 9, 0), UTC) == _utc(2026, 1, 11, 8, 0)


def test_cron_dom_dow_or_semantics() -> None:
    expr = sj.CronExpr.parse("0 0 13 * 5")
    # 2026-01-01 是周四：下一次是 1/2（周五）而不是 1/13。
    assert expr.next_after(_utc(2026, 1, 1, 0, 0), UTC) == _utc(2026, 1, 2, 0, 0)


def test_cron_leap_day_and_invalid() -> None:
    leap = sj.CronExpr.parse("0 0 29 2 *")
    assert leap.next_after(_utc(2026, 3, 1, 0, 0), UTC) == _utc(2028, 2, 29, 0, 0)

    for bad in ("* * * *", "60 * * * *", "* * * * 8", "*/0 * * * *", "a * * * *"):
        with pytest.raises(ValueError):
            sj.CronExpr.parse(bad)


def test_cron_timezone_and_dst_gap() -> None:
    try:
        shanghai = sj.load_tz("Asia/Shanghai")
        new_york = sj.load_tz("America/New_York")
    except ValueError:
        pytest.skip("zoneinfo tzdata unavailable")
    expr = sj.CronExpr.parse("0 9 * * *")
    # 00:30 UTC = 08:30 CST，下一次 09:00 CST = 01:00 UTC。
    assert expr.next_after(_utc(2026, 1, 1, 0, 30), shanghai) == _utc(2026, 1, 1, 1, 0)

    dst_gap = sj.CronExpr.parse("30 2 * * *")
    # 2026-03-08 02:30 在纽约不存在（DST 跳变），应跳过到 03-09 02:30 EDT。
    nxt = dst_gap.next_after(_utc(2026, 3, 7, 12, 0), new_york)
    assert nxt == _utc(2026, 3, 9, 6, 30)

    with pytest.raises(ValueError):
        sj.load_tz("Not/AZone")


# ── 创建与存储 ───────────────────────────────────────────────────


async def test_create_validates_and_computes_next_run() -> None:
    now = _utc(2026, 1, 1, 8, 0)
    sched, store, _ = _scheduler(now=now)
    created = await sched.create(
        name="nightly",
        command="echo hi",
        cron="0 9 * * *",
        timezone_name="UTC",
        session_id="s1",
        user_id="u1",
        tenant_id=7,
    )
    assert created["schedule_id"].startswith("sched_")
    assert datetime.fromisoformat(created["next_run_at"]) == _utc(2026, 1, 1, 9, 0)
    assert len(await store.all()) == 1

    for kwargs in (
        {"command": " ", "cron": "0 9 * * *"},
        {"command": "echo", "cron": "bad"},
        {"command": "echo", "cron": "0 9 * * *", "misfire_policy": "nope"},
        {"command": "echo", "cron": "0 9 * * *", "concurrency_policy": "nope"},
        {"command": "echo", "cron": "0 9 * * *", "timezone_name": "Not/AZone"},
    ):
        with pytest.raises(ValueError):
            await sched.create(name="x", **kwargs)


async def test_redis_store_roundtrip() -> None:
    store = sj.RedisScheduleStore(_FakeRedis())
    assert await store.all() == []
    await store.put({"schedule_id": "sched_a", "cron": "0 9 * * *"})
    items = await store.all()
    assert len(items) == 1 and items[0]["schedule_id"] == "sched_a"
    assert await store.delete("sched_a") is True
    assert await store.delete("sched_a") is False


# ── tick：到期执行 / 错过补偿 / 并发策略 ─────────────────────────


async def test_tick_runs_due_once_and_advances() -> None:
    now = _utc(2026, 1, 1, 8, 0)
    sched, store, calls = _scheduler(now=now)
    created = await sched.create(
        name="daily",
        command="echo daily",
        cron="0 9 * * *",
        session_id="sess-1",
        user_id="user-1",
        tenant_id=3,
    )
    assert await sched.tick() == []

    # 到期：09:00:10 触发一次，身份随调度显式传递。
    results = await sched.tick(_utc(2026, 1, 1, 9, 0, 10))
    assert len(results) == 1 and results[0]["status"] == "started"
    assert calls == [
        {
            "command": "echo daily",
            "session_id": "sess-1",
            "user_id": "user-1",
            "tenant_id": 3,
        }
    ]
    stored = (await store.all())[0]
    assert stored["last_status"] == "started"
    assert stored["last_job_id"] == "job_1"
    assert datetime.fromisoformat(stored["next_run_at"]) == _utc(2026, 1, 2, 9, 0)
    # 同一分钟内再次 tick 不会重复触发。
    assert await sched.tick(_utc(2026, 1, 1, 9, 0, 30)) == []
    assert created["schedule_id"] == stored["schedule_id"]


async def test_tick_disabled_schedule_is_skipped() -> None:
    now = _utc(2026, 1, 1, 8, 0)
    sched, store, calls = _scheduler(now=now)
    created = await sched.create(name="off", command="echo", cron="0 9 * * *", enabled=False)
    await sched.tick(_utc(2026, 1, 1, 10, 0))
    assert calls == []
    assert (await store.all())[0]["next_run_at"] == created["next_run_at"]

    reset = await sched.set_enabled(created["schedule_id"], True)
    assert reset is not None and reset["enabled"] is True
    assert await sched.delete(created["schedule_id"]) is True
    assert await store.all() == []


async def test_misfire_policies() -> None:
    now = _utc(2026, 1, 5, 12, 0)
    sched, store, calls = _scheduler(now=now)
    base = {
        "name": "m",
        "command": "echo m",
        "cron": "0 9 * * *",
        "misfire_policy": "fire_once",
    }
    fire_once = await sched.create(**base)
    skip = await sched.create(**{**base, "misfire_policy": "skip"})
    # 把 next_run_at 拨回 3 天前（已错过 3 个完整周期）。
    old = (_utc(2026, 1, 2, 9, 0)).isoformat()
    for schedule_id in (fire_once["schedule_id"], skip["schedule_id"]):
        for item in await store.all():
            if item["schedule_id"] == schedule_id:
                item["next_run_at"] = old
                await store.put(item)

    results = await sched.tick(now)
    by_id = {r["schedule_id"]: r for r in results}
    assert by_id[fire_once["schedule_id"]]["status"] == "started"
    assert by_id[skip["schedule_id"]]["status"] == "misfire_skipped"
    assert len(calls) == 1 and calls[0]["command"] == "echo m"

    updated = {item["schedule_id"]: item for item in await store.all()}
    assert updated[fire_once["schedule_id"]]["misfired_runs"] == 3
    assert updated[skip["schedule_id"]]["misfired_runs"] == 4
    assert updated[skip["schedule_id"]]["last_job_id"] == ""
    for item in updated.values():
        assert datetime.fromisoformat(item["next_run_at"]) > now


async def test_concurrency_policy_skip_and_parallel() -> None:
    now = _utc(2026, 1, 1, 12, 0, 30)
    running = {True}

    async def is_running(job_id: str) -> bool:
        return job_id == "job_prev" and bool(running)

    sched, store, calls = _scheduler(now=now, is_running=is_running)
    skip = await sched.create(name="s", command="echo s", cron="* * * * *")
    par = await sched.create(
        name="p", command="echo p", cron="* * * * *", concurrency_policy="parallel"
    )
    due = _utc(2026, 1, 1, 12, 0).isoformat()
    for item in await store.all():
        item["next_run_at"] = due
        item["last_job_id"] = "job_prev"
        await store.put(item)

    results = await sched.tick(now)
    by_id = {r["schedule_id"]: r for r in results}
    assert by_id[skip["schedule_id"]]["status"] == "skipped_running"
    assert by_id[par["schedule_id"]]["status"] == "started"
    assert [call["command"] for call in calls] == ["echo p"]
    stored = {item["schedule_id"]: item for item in await store.all()}
    assert stored[skip["schedule_id"]]["skipped_runs"] == 1

    # 上一轮结束后，skip 策略恢复正常投递。
    running.clear()
    for item in await store.all():
        if item["schedule_id"] == skip["schedule_id"]:
            item["next_run_at"] = due
            await store.put(item)
    results = await sched.tick(now)
    assert results[0]["status"] == "started"


async def test_submit_failure_recorded_and_advances() -> None:
    now = _utc(2026, 1, 1, 12, 0, 30)

    async def failing_submit(_command: str, **_kwargs: Any) -> str:
        raise RuntimeError("queue down")

    sched, store, _ = _scheduler(now=now, submit=failing_submit)
    created = await sched.create(name="f", command="echo f", cron="* * * * *")
    item = (await store.all())[0]
    item["next_run_at"] = _utc(2026, 1, 1, 12, 0).isoformat()
    await store.put(item)

    results = await sched.tick(now)
    assert results[0]["status"] == "submit_failed"
    stored = (await store.all())[0]
    assert stored["last_error"] == "queue down"
    assert datetime.fromisoformat(stored["next_run_at"]) > now
    assert stored["schedule_id"] == created["schedule_id"]
    # 默认 next_run 以 now 起算，确保没有 misfire 统计。
    assert stored["misfired_runs"] == 0


async def test_tick_compensates_missing_next_run() -> None:
    now = _utc(2026, 1, 1, 8, 0)
    sched, store, _ = _scheduler(now=now)
    await sched.create(name="n", command="echo n", cron="0 9 * * *")
    item = (await store.all())[0]
    item["next_run_at"] = None
    await store.put(item)
    assert await sched.tick() == []
    repaired = (await store.all())[0]
    assert datetime.fromisoformat(repaired["next_run_at"]) == _utc(2026, 1, 1, 9, 0)
    assert repaired["next_run_at"] != now.isoformat()
