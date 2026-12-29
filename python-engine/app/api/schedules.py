"""周期后台任务调度内部 API（BG-3，网关代理用）。

与 `/internal/jobs` 相同：只接受 `X-Internal-Token`，认证与会话归属由网关负责。
时间语义、错过补偿与并发策略见 `app.tools.scheduled_jobs`。
"""

from __future__ import annotations

from typing import Any

from fastapi import APIRouter, Depends, HTTPException
from pydantic import BaseModel, Field

from app.api.internal_auth import verify_gateway_key
from app.tools import scheduled_jobs as sj

router = APIRouter(prefix="/internal/schedules", tags=["internal"])


class CreateScheduleBody(BaseModel):
    name: str = ""
    command: str = Field(..., min_length=1)
    cron: str = Field(..., min_length=1)
    timezone: str = "UTC"
    misfire_policy: str = "fire_once"
    concurrency_policy: str = "skip"
    session_id: str = ""
    user_id: str = ""
    tenant_id: int = 0
    enabled: bool = True


class EnableBody(BaseModel):
    enabled: bool


@router.get("", dependencies=[Depends(verify_gateway_key)])
async def list_schedules() -> dict[str, Any]:
    return {"schedules": await sj.list_schedules()}


@router.post("", dependencies=[Depends(verify_gateway_key)])
async def create_schedule(body: CreateScheduleBody) -> dict[str, Any]:
    try:
        return await sj.create_schedule(
            name=body.name,
            command=body.command,
            cron=body.cron,
            timezone_name=body.timezone,
            misfire_policy=body.misfire_policy,
            concurrency_policy=body.concurrency_policy,
            session_id=body.session_id,
            user_id=body.user_id,
            tenant_id=body.tenant_id,
            enabled=body.enabled,
        )
    except ValueError as exc:
        raise HTTPException(status_code=422, detail=str(exc)) from exc


@router.post("/{schedule_id}/enabled", dependencies=[Depends(verify_gateway_key)])
async def set_schedule_enabled(schedule_id: str, body: EnableBody) -> dict[str, Any]:
    updated = await sj.set_schedule_enabled(schedule_id, body.enabled)
    if updated is None:
        raise HTTPException(status_code=404, detail="schedule not found")
    return updated


@router.delete("/{schedule_id}", dependencies=[Depends(verify_gateway_key)])
async def delete_schedule(schedule_id: str) -> dict[str, Any]:
    deleted = await sj.delete_schedule(schedule_id)
    if not deleted:
        raise HTTPException(status_code=404, detail="schedule not found")
    return {"deleted": True, "schedule_id": schedule_id}
