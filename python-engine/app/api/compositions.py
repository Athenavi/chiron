"""组合（Composition）目录与会话选择端点（预览，S1）。

- ``GET  /v1/compositions``：当前用户可见的组合目录（服务端解析 + 诊断）
- ``PUT  /v1/sessions/{session_id}/composition``：为会话选择/切换组合
  （服务端解析后只落 ``composition_id`` / ``composition_revision`` / ``kernel`` 三列）

对外入口由 Go 网关代理，网关负责 JWT 校验与「会话忙碌时拒绝」（409
``composition_locked``）；本模块沿用 ``verify_gateway_key``（X-Internal-Token /
X-API-Key）。``composition_switch_enabled`` 默认关：关闭时两个端点一律 404，
不暴露新面，行为与现状一致。
"""

from __future__ import annotations

import logging
from typing import Any

from fastapi import APIRouter, HTTPException, Request
from pydantic import BaseModel, ConfigDict, Field

from app.api.internal_auth import verify_gateway_key
from app.composition import kernels, store
from app.composition.resolver import Diagnostic, Resolution, resolve_composition
from app.composition.schema import ResolvedComposition
from app.config import settings
from app.db import get_pool
from app.tools.groups import tools_covered
from app.tools.registry import registry

logger = logging.getLogger(__name__)

router = APIRouter(tags=["composition"])

_MAX_SESSION_ID = 64


class CompositionChoice(BaseModel):
    """会话切换请求体。

    只接受 ``composition_id``：客户端即使带上 ``composition_revision`` / ``kernel`` /
    ``fingerprint`` 等同名字段也一律忽略，服务端重新解析并计算（约束 K2）。
    """

    model_config = ConfigDict(extra="ignore")

    composition_id: str = Field(..., min_length=1, max_length=64)


def _require_enabled() -> None:
    if not settings.composition_switch_enabled:
        raise HTTPException(status_code=404, detail="composition switch is not enabled")


def _require_owner(request: Request) -> tuple[int, str]:
    """从已鉴权请求取 (tenant_id, user_id)：query 优先（Go 网关注入），其次中间件 state。"""
    tenant_raw = str(
        request.query_params.get("tenant_id") or getattr(request.state, "tenant_id", "") or ""
    ).strip()
    user_id = str(
        request.query_params.get("user_id") or getattr(request.state, "user_id", "") or ""
    ).strip()[:64]
    try:
        tenant_id = int(tenant_raw)
    except (TypeError, ValueError):
        tenant_id = 0
    if tenant_id <= 0 or not user_id:
        raise HTTPException(status_code=400, detail="tenant_id and user_id are required")
    return tenant_id, user_id


def _db_pool() -> Any:
    try:
        pool = get_pool()
    except Exception as exc:  # noqa: BLE001 — 池未初始化/已关闭：对外按依赖不可用处理
        raise HTTPException(status_code=503, detail="database unavailable") from exc
    if pool is None:
        raise HTTPException(status_code=503, detail="database unavailable")
    return pool


def _known_tools() -> frozenset[str]:
    """静态分组工具 + 当前已注册工具（含动态 MCP/插件工具）都算已知引用。"""
    return tools_covered() | frozenset(registry.list_names())


def _diagnostics(diagnostics: tuple[Diagnostic, ...]) -> list[dict[str, str]]:
    return [{"code": d.code, "message": d.message, "ref": d.ref} for d in diagnostics]


# 422 detail 固定为 {code, diagnostics}：code 是前端 errors.ts 的本地化键，
# 诊断只给机器可读细节，不附 message；网关透传时以 code 兜底 error 文本。
def _invalid_composition(resolution: Resolution) -> HTTPException:
    return HTTPException(
        status_code=422,
        detail={
            "code": "composition_invalid",
            "diagnostics": _diagnostics(resolution.diagnostics),
        },
    )


@router.get("/v1/compositions")
async def list_compositions(request: Request) -> dict[str, Any]:
    verify_gateway_key(request)
    _require_enabled()
    tenant_id, user_id = _require_owner(request)
    pool = _db_pool()
    try:
        layers = await store.load_composition_layers(pool, tenant_id=tenant_id, user_id=user_id)
    except Exception as exc:  # noqa: BLE001 — 读库失败不静默降级为「只有内置」
        logger.warning("composition catalog load failed: %s", exc)
        raise HTTPException(status_code=503, detail="composition catalog unavailable") from exc
    entries = store.build_catalog(
        layers,
        known_tools=_known_tools(),
        available_kernels=kernels.available_kernels(),
    )
    return {
        "compositions": entries,
        "available_kernels": sorted(kernels.available_kernels()),
    }


@router.put("/v1/sessions/{session_id}/composition")
async def set_session_composition(
        request: Request, session_id: str, payload: CompositionChoice
) -> dict[str, Any]:
    verify_gateway_key(request)
    _require_enabled()
    tenant_id, user_id = _require_owner(request)
    if not session_id.strip() or len(session_id) > _MAX_SESSION_ID:
        raise HTTPException(status_code=400, detail="invalid session_id")
    pool = _db_pool()
    try:
        session = await store.load_session_composition(
            pool, session_id=session_id, tenant_id=tenant_id, user_id=user_id
        )
    except Exception as exc:  # noqa: BLE001
        logger.warning("composition session lookup failed: %s", exc)
        raise HTTPException(status_code=503, detail="database unavailable") from exc
    if session is None:
        raise HTTPException(status_code=404, detail="session not found")
    try:
        layers = await store.load_composition_layers(pool, tenant_id=tenant_id, user_id=user_id)
    except Exception as exc:  # noqa: BLE001
        logger.warning("composition catalog load failed: %s", exc)
        raise HTTPException(status_code=503, detail="composition catalog unavailable") from exc
    resolution = resolve_composition(
        payload.composition_id,
        deployment=layers[store.SCOPE_DEPLOYMENT],
        tenant=layers[store.SCOPE_TENANT],
        user=layers[store.SCOPE_USER],
        available_kernels=kernels.available_kernels(),
        known_tools=_known_tools(),
    )
    comp: ResolvedComposition | None = resolution.composition
    if comp is None or not resolution.ok:
        raise _invalid_composition(resolution)
    try:
        updated = await store.save_session_composition(
            pool,
            session_id=session_id,
            tenant_id=tenant_id,
            user_id=user_id,
            composition=comp,
        )
    except Exception as exc:  # noqa: BLE001
        logger.warning("composition save failed: %s", exc)
        raise HTTPException(status_code=503, detail="database unavailable") from exc
    if not updated:
        raise HTTPException(status_code=404, detail="session not found")
    return {
        "ok": True,
        "session_id": session_id,
        "composition_id": comp.id,
        "composition_revision": comp.revision,
        "kernel": comp.kernel,
        "fingerprint": comp.fingerprint,
        "outdated": resolution.outdated,
    }
