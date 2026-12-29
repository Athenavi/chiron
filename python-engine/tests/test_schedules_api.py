"""BG-3 调度内部 API（/internal/schedules）测试。"""

from __future__ import annotations

from typing import Any

import pytest
from fastapi import HTTPException
from fastapi.routing import APIRoute

from app.api import schedules as api
from app.api.internal_auth import verify_gateway_key
from app.tools import scheduled_jobs as sj


@pytest.fixture
def store(monkeypatch: pytest.MonkeyPatch) -> sj.MemoryScheduleStore:
    memory = sj.MemoryScheduleStore()

    async def fake_resolve(_store: Any = None) -> sj.ScheduleStore:
        return memory

    monkeypatch.setattr(sj, "_resolve_store", fake_resolve)
    return memory


async def test_schedule_crud(store: sj.MemoryScheduleStore) -> None:
    created = await api.create_schedule(
        api.CreateScheduleBody(
            name="nightly",
            command="echo hi",
            cron="0 9 * * *",
            timezone="UTC",
            session_id="s1",
            user_id="u1",
            tenant_id=5,
        )
    )
    assert created["schedule_id"].startswith("sched_")
    assert created["session_id"] == "s1" and created["tenant_id"] == 5

    listed = await api.list_schedules()
    assert [item["schedule_id"] for item in listed["schedules"]] == [created["schedule_id"]]

    disabled = await api.set_schedule_enabled(
        created["schedule_id"], api.EnableBody(enabled=False)
    )
    assert disabled["enabled"] is False

    deleted = await api.delete_schedule(created["schedule_id"])
    assert deleted == {"deleted": True, "schedule_id": created["schedule_id"]}

    with pytest.raises(HTTPException) as exc:
        await api.delete_schedule(created["schedule_id"])
    assert exc.value.status_code == 404

    with pytest.raises(HTTPException) as exc_missing:
        await api.set_schedule_enabled("sched_missing", api.EnableBody(enabled=True))
    assert exc_missing.value.status_code == 404


async def test_invalid_schedule_returns_422(store: sj.MemoryScheduleStore) -> None:
    for body in (
        api.CreateScheduleBody(command="echo", cron="not a cron"),
        api.CreateScheduleBody(command="echo", cron="0 9 * * *", misfire_policy="bogus"),
        api.CreateScheduleBody(command="echo", cron="0 9 * * *", timezone="Not/AZone"),
    ):
        with pytest.raises(HTTPException) as exc:
            await api.create_schedule(body)
        assert exc.value.status_code == 422


def test_every_route_requires_gateway_key() -> None:
    routes = [route for route in api.router.routes if isinstance(route, APIRoute)]
    assert routes
    for route in routes:
        calls = [dep.call for dep in route.dependant.dependencies]
        assert verify_gateway_key in calls, f"{route.path} 缺少 verify_gateway_key 依赖"
