"""内部后台作业 API（网关代理用）。

网关侧 `/v1/jobs*` 负责认证与会话归属校验；本路由只接受 `X-Internal-Token`，
用 session_id 过滤/复核，避免一个网关漏洞就变成跨会话读取或终止他人作业。
"""

from __future__ import annotations

from typing import Any

from fastapi import APIRouter, Depends, HTTPException, Query

from app.api.internal_auth import verify_gateway_key
from app.tools import jobs as jobs_tool

router = APIRouter(prefix="/internal/jobs", tags=["internal"])


@router.get("", dependencies=[Depends(verify_gateway_key)])
async def list_jobs(
    session_id: str = Query(..., min_length=1, max_length=128),
    limit: int = Query(20, ge=1, le=100),
) -> dict[str, Any]:
    return await jobs_tool._list_jobs(session_id, limit)


@router.get("/{job_id}", dependencies=[Depends(verify_gateway_key)])
async def get_job(
    job_id: str,
    session_id: str = Query(..., min_length=1, max_length=128),
) -> dict[str, Any]:
    owner = await jobs_tool.job_session_id(job_id)
    if owner and owner != session_id:
        raise HTTPException(status_code=404, detail=f"job {job_id} not found")
    out = await jobs_tool.job_output(job_id)
    if out.get("error"):
        raise HTTPException(status_code=404, detail=str(out["error"]))
    return out


@router.post("/{job_id}/kill", dependencies=[Depends(verify_gateway_key)])
async def kill_job(
    job_id: str,
    session_id: str = Query(..., min_length=1, max_length=128),
) -> dict[str, Any]:
    owner = await jobs_tool.job_session_id(job_id)
    if owner and owner != session_id:
        raise HTTPException(status_code=404, detail=f"job {job_id} not found")
    out = await jobs_tool.job_kill(job_id)
    err = str(out.get("error") or "")
    if err:
        # 已完成不是“取消成功”；让调用方拿到可区分的状态而不是 200+error。
        status = 404 if "unknown job" in err else 409 if "already finished" in err else 500
        raise HTTPException(status_code=status, detail=err)
    return out
