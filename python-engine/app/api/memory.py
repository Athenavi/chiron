"""记忆管理 API — L2 档案卡（用户长期记忆）。

路由（经 Go 网关 newProxy 代理，自动追加 ?user_id=<claims.UserID>）：
- GET    /v1/memory/profile                 整卡列表（按槽位分组统计）
- POST   /v1/memory/profile                 新建/更新条目 {slot, key, value, confidence?, source?}
- PUT    /v1/memory/profile                 编辑条目 {id, key?, value?, confidence?, source?}
- DELETE /v1/memory/profile/{id}            软删单条（N10，立即停召回）
- POST   /v1/memory/profile/{id}/purge      物理清除单条 {confirm: true}
- POST   /v1/memory/purge                   清除到期 tombstone {confirm: true}
- POST   /v1/memory/profile/clear           软删全部记忆 {confirm: true}
- POST   /v1/memory/search                  语义检索（相似度 + 重排序）
- POST   /v1/memory/organize                触发异步智能整理（去重/归档/补嵌入）
- GET    /v1/memory/organize/status         整理任务状态
"""

from __future__ import annotations

import logging
from datetime import UTC, datetime, timedelta
from typing import Any

from fastapi import APIRouter, Depends, Request
from fastapi.responses import JSONResponse

from app.api.deps import require_internal_token
from app.config import settings
from app.memory.layers import SLOT_LABELS, SLOTS
from app.memory.service import get_memory_init_error, get_service

logger = logging.getLogger(__name__)

router = APIRouter(tags=["memory"])


def _scope(request: Request) -> tuple[int, str]:
    """Resolve gateway identity, preferring the tenant validated by middleware."""
    raw_tenant = getattr(request.state, "tenant_id", None)
    if raw_tenant in (None, ""):
        raw_tenant = request.query_params.get("tenant_id")
    try:
        tenant_id = int(raw_tenant) if raw_tenant not in (None, "") else 0
    except (TypeError, ValueError):
        tenant_id = 0
    user_id = str(
        getattr(request.state, "user_id", None)
        or request.query_params.get("user_id")
        or ""
    ).strip()
    return tenant_id, user_id


def _conflict_scope(request: Request) -> tuple[int, str]:
    """Require a complete scope; tenant zero must never select a fallback bucket."""
    tenant_id, user_id = _scope(request)
    if not user_id:
        raise ValueError("user_id is required")
    if tenant_id <= 0:
        raise ValueError("tenant_id is required")
    return tenant_id, user_id


def _project(request: Request) -> str:
    """项目维（C3）：从 query 读 `project`；**空 = 未分组**（缺省）。

    放在 query 而不是 body，是为了让 GET / DELETE 这些没有 body 的端点也统一 ——
    前端只需在请求 URL 上带 `?project=...`，各端点口径就完全一致。
    """
    return (request.query_params.get("project") or "").strip()


def _unavailable() -> JSONResponse:
    return JSONResponse(
        {"success": False, "error": "memory service unavailable (PostgreSQL required)"},
        status_code=503,
    )


def _bad_request(msg: str) -> JSONResponse:
    return JSONResponse({"success": False, "error": msg}, status_code=400)


@router.get("/v1/memory/status")
async def memory_status() -> Any:
    """记忆服务是否装配成功 —— 以及**没成功的话是为什么**。

    为什么不能只靠 `_unavailable()` 的 503：那条消息永远是同一句
    "PostgreSQL required"，而装配其实可能在任意一步失败（缺表、嵌入链路、
    摘要装配……）。用户与排障者需要的是具体原因。

    本端点**恒返回 200**：它报告的就是"不可用"这件事本身，
    用 503 会让前端无法区分"没记忆"和"查不到状态"。
    """
    svc = get_service()
    return {
        "success": True,
        "available": svc is not None,
        "init_error": get_memory_init_error(),
    }


@router.get("/v1/memory/profile")
async def list_profile(request: Request) -> Any:
    svc = get_service()
    if svc is None:
        return _unavailable()
    tenant_id, user_id = _scope(request)
    if not user_id:
        return _bad_request("user_id is required")
    include_archived = request.query_params.get("archived") == "true"
    project = _project(request)
    data = await svc.list_entries(
        tenant_id, user_id, include_archived=include_archived, project=project
    )
    return {
        "success": True,
        **data,
        "slots": [{"slot": s, "label": SLOT_LABELS[s]} for s in SLOTS],
        "organize": svc.organize_status(tenant_id, user_id, project),
    }


@router.post("/v1/memory/profile")
async def upsert_profile(request: Request) -> Any:
    svc = get_service()
    if svc is None:
        return _unavailable()
    tenant_id, user_id = _scope(request)
    if not user_id:
        return _bad_request("user_id is required")
    body = await request.json()
    try:
        confidence = int(body.get("confidence", 50))
        confidence = max(0, min(100, confidence))
        result = await svc.upsert(
            tenant_id=tenant_id,
            user_id=user_id,
            slot=str(body.get("slot") or "fact"),
            key=str(body.get("key") or ""),
            value=str(body.get("value") or ""),
            confidence=confidence,
            source=str(body.get("source") or "user_confirmed"),
            project=_project(request),
        )
    except ValueError as e:
        return _bad_request(str(e))
    return {"success": True, **result}


@router.put("/v1/memory/profile")
async def update_profile(request: Request) -> Any:
    svc = get_service()
    if svc is None:
        return _unavailable()
    tenant_id, user_id = _scope(request)
    if not user_id:
        return _bad_request("user_id is required")
    body = await request.json()
    entry_id = str(body.get("id") or "")
    if not entry_id:
        return _bad_request("id is required")
    try:
        confidence = body.get("confidence")
        if confidence is not None:
            confidence = max(0, min(100, int(confidence)))
        entry = await svc.update_entry(
            tenant_id,
            user_id,
            entry_id,
            key=str(body["key"]) if body.get("key") is not None else None,
            value=str(body["value"]) if body.get("value") is not None else None,
            confidence=int(confidence) if confidence is not None else None,
            source=str(body["source"]) if body.get("source") else None,
            project=_project(request),
        )
    except ValueError as e:
        return _bad_request(str(e))
    if entry is None:
        return JSONResponse(
            {"success": False, "error": "entry not found"}, status_code=404
        )
    return {"success": True, "entry": entry.to_dict()}


@router.delete("/v1/memory/profile/{entry_id}")
async def delete_profile(entry_id: str, request: Request) -> Any:
    svc = get_service()
    if svc is None:
        return _unavailable()
    tenant_id, user_id = _scope(request)
    if not user_id:
        return _bad_request("user_id is required")
    result = await svc.soft_delete_entry(
        tenant_id, user_id, entry_id, project=_project(request)
    )
    if result is None:
        return JSONResponse(
            {"success": False, "error": "entry not found"}, status_code=404
        )
    return {"success": True, "deleted": 1, "soft_deleted": True, **result}


@router.post("/v1/memory/profile/{entry_id}/purge")
async def purge_profile(entry_id: str, request: Request) -> Any:
    """立即物理清除一条 tombstone；返回 remaining 供界面确认"确实没了"。

    只接受 `confirm=true`：这是不可逆操作，与清空全量同一道闸。
    """
    svc = get_service()
    if svc is None:
        return _unavailable()
    tenant_id, user_id = _scope(request)
    if not user_id:
        return _bad_request("user_id is required")
    body = await request.json()
    if not body.get("confirm"):
        return _bad_request("confirm=true is required to purge a memory")
    result = await svc.purge_entry(
        tenant_id, user_id, entry_id, project=_project(request)
    )
    return {"success": True, **result}


@router.post("/v1/memory/purge")
async def purge_expired_memories(request: Request) -> Any:
    """清除当前范围所有已到期 tombstone；remaining 表示仍未到期的待删条数。"""
    svc = get_service()
    if svc is None:
        return _unavailable()
    tenant_id, user_id = _scope(request)
    if not user_id:
        return _bad_request("user_id is required")
    body = await request.json()
    if not body.get("confirm"):
        return _bad_request("confirm=true is required to purge memories")
    result = await svc.purge_expired(
        tenant_id, user_id, project=_project(request)
    )
    return {"success": True, **result}


@router.post("/v1/memory/profile/{entry_id}/scope")
async def move_profile_scope(entry_id: str, request: Request) -> Any:
    """把一条记忆在「全局 ↔ 某个项目」之间切换（`to_project` 空 = 全局）。

    为什么单独开端点而不是塞进 PUT /profile：PUT 的语义是"就地改内容"，它按
    `?project=` 精确匹配 —— 在项目视图里，全局条目根本匹配不上（这是"全局条目只读"
    的实现方式）。范围切换恰恰要**跨**范围动作，所以它显式声明"我当前在哪个范围"
    （`?project=`）与"要挪到哪个范围"（body `to_project`）。

    权限边界与 PUT 相同：只有在当前范围里看得见的条目才允许迁移。于是
    项目视图里动不了全局条目，必须回到「全局」视图 —— 与前端只读渲染是同一套口径。
    """
    svc = get_service()
    if svc is None:
        return _unavailable()
    tenant_id, user_id = _scope(request)
    if not user_id:
        return _bad_request("user_id is required")
    body = await request.json()
    try:
        entry = await svc.move_entry_scope(
            tenant_id,
            user_id,
            entry_id,
            from_project=_project(request),
            to_project=str(body.get("to_project") or ""),
        )
    except ValueError as e:
        # 目标范围已有同 (slot, key) 的条目：不是 400 的参数错误，是 409 的状态冲突
        return JSONResponse(
            {"success": False, "error": str(e)}, status_code=409
        )
    if entry is None:
        return JSONResponse(
            {"success": False, "error": "entry not found in this scope"},
            status_code=404,
        )
    return {"success": True, "entry": svc._entry_dict(entry)}


@router.post("/v1/memory/profile/clear")
async def clear_profile(request: Request) -> Any:
    """清空当前用户全部记忆（隐私出口）。要求 body {confirm: true} 防误触。"""
    svc = get_service()
    if svc is None:
        return _unavailable()
    tenant_id, user_id = _scope(request)
    if not user_id:
        return _bad_request("user_id is required")
    body = await request.json()
    if not body.get("confirm"):
        return _bad_request("confirm=true is required to clear all memories")
    count = await svc.clear_all(tenant_id, user_id, project=_project(request))
    purge_after = datetime.now(UTC) + timedelta(days=settings.memory_tombstone_days)
    return {
        "success": True,
        "deleted": count,
        "soft_deleted": True,
        "purge_after": purge_after.isoformat(),
    }


@router.post("/v1/memory/search")
async def search_memory(request: Request) -> Any:
    svc = get_service()
    if svc is None:
        return _unavailable()
    tenant_id, user_id = _scope(request)
    if not user_id:
        return _bad_request("user_id is required")
    body = await request.json()
    try:
        data = await svc.search(
            tenant_id,
            user_id,
            query=str(body.get("query") or ""),
            top_k=int(body.get("top_k", 10)),
            slot=str(body["slot"]) if body.get("slot") else None,
            project=_project(request),
        )
    except ValueError as e:
        return _bad_request(str(e))
    return {"success": True, **data}


@router.post("/v1/memory/organize")
async def organize_memory(request: Request) -> Any:
    svc = get_service()
    if svc is None:
        return _unavailable()
    tenant_id, user_id = _scope(request)
    if not user_id:
        return _bad_request("user_id is required")
    project = _project(request)
    result = await svc.start_organize(tenant_id, user_id, project)
    return {
        "success": True,
        **result,
        "status": svc.organize_status(tenant_id, user_id, project),
    }


@router.get("/v1/memory/organize/status")
async def organize_status(request: Request) -> Any:
    svc = get_service()
    if svc is None:
        return _unavailable()
    tenant_id, user_id = _scope(request)
    if not user_id:
        return _bad_request("user_id is required")
    return {
        "success": True,
        "status": svc.organize_status(tenant_id, user_id, _project(request)),
    }


# ── L3 摘要管理 ──────────────────────────────────────


@router.get("/v1/memory/summaries")
async def list_summaries(request: Request) -> Any:
    """列出摘要记忆（管理端审计）。"""
    svc = get_service()
    if svc is None:
        return _unavailable()
    tenant_id, user_id = _scope(request)
    if not user_id:
        return _bad_request("user_id is required")
    limit = int(request.query_params.get("limit", "50") or 50)
    # S 修复：限制上限，避免非法/超大 limit 导致 DB 无界查询
    limit = min(max(limit, 1), 200)
    data = await svc.list_summaries(tenant_id, user_id, limit)
    return {"success": True, **data}


# ── 冲突裁决 ─────────────────────────────────────────


@router.get("/v1/memory/conflicts", dependencies=[Depends(require_internal_token)])
async def list_conflicts(request: Request) -> Any:
    """列出待裁决的记忆冲突。"""
    svc = get_service()
    if svc is None:
        return _unavailable()
    try:
        tenant_id, user_id = _conflict_scope(request)
    except ValueError as e:
        return _bad_request(str(e))
    conflicts = await svc.list_conflicts_shared(tenant_id, user_id)
    return {"success": True, "conflicts": conflicts, "count": len(conflicts)}


@router.post(
    "/v1/memory/conflicts/{conflict_id}/resolve",
    dependencies=[Depends(require_internal_token)],
)
async def resolve_conflict(conflict_id: str, request: Request) -> Any:
    """裁决冲突：keep_old / adopt_new（use_new 同义）/ manual。"""
    svc = get_service()
    if svc is None:
        return _unavailable()
    try:
        tenant_id, user_id = _conflict_scope(request)
    except ValueError as e:
        return _bad_request(str(e))
    body = await request.json()
    resolution = str(body.get("resolution") or "")
    manual_value = body.get("manual_value")
    # 裁决方式的合法性交给 MemoryService 判定（它同时兼容 adopt_new / use_new 两种
    # 命名）：在路由层再维护一份白名单，只会让两处口径迟早分叉。
    try:
        result = await svc.resolve_conflict(
            conflict_id, tenant_id, user_id, resolution, manual_value
        )
    except ValueError as e:
        # 冲突不存在 → 404，裁决方式非法 → 400。两者的 ValueError 语义不同，
        # 一律返回 404 会让前端把「参数打错」误判成「冲突已不存在」。
        msg = str(e)
        status = 404 if "not found" in msg else 400
        error = "conflict not found" if status == 404 else msg
        return JSONResponse(
            status_code=status, content={"success": False, "error": error}
        )
    return {"success": True, "conflict": result}


@router.delete(
    "/v1/memory/conflicts/{conflict_id}",
    dependencies=[Depends(require_internal_token)],
)
async def delete_conflict(conflict_id: str, request: Request) -> Any:
    """删除冲突（用户否认时调用）。"""
    svc = get_service()
    if svc is None:
        return _unavailable()
    try:
        tenant_id, user_id = _conflict_scope(request)
    except ValueError as e:
        return _bad_request(str(e))
    deleted = await svc.delete_conflict(conflict_id, tenant_id, user_id)
    if not deleted:
        return JSONResponse(
            {"success": False, "error": "conflict not found"}, status_code=404
        )
    return {"success": True, "deleted": conflict_id}
