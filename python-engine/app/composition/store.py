"""组合（Composition）持久化读取与会话选择存储 —— 「万物皆插件」S1。

为什么把 SQL 收在一个小模块里：目录端点、会话切换端点和运行时的步级快照
都要读同一份分层声明，并把「行的 id/revision 为真、JSON spec 只提供声明字段」
这条约束落在同一个转换函数上，避免三处各写一份解析漂移。

约定：
- ``compositions.spec`` 不信任其中的 id/revision（以列值为准，防止一份旧副本
  篡改版本号）；
- 坏行（JSON 不是对象、字段不在白名单、长度越界）只跳过并告警，不让一条坏声明
  拖垮整张目录；告警不带原始内容（persona 等不进日志）；
- 目录构建永远经 ``resolve_composition``，解析失败（未知引用、冲突、内核不可用）
  以诊断码返回，fail-closed。

S1 只写会话的三列（``composition_id`` / ``composition_revision`` / ``kernel``），
不改会话的 ``mode``：旧读路径在开关关闭时仍按 mode 工作。会话有两套互不同步的表：
``unified_sessions``（统一执行器）与 ``sessions``（桌面/对话会话），读写按顺序
探测两张表；``sessions`` 没有 ``mode`` 列，用 NULL 对齐返回形状。
"""

from __future__ import annotations

import json
import logging
from collections.abc import Mapping, Sequence
from dataclasses import dataclass, replace
from typing import Any

from app.composition import kernels
from app.composition.builtin import BUILTIN_IDS
from app.composition.resolver import resolve_composition
from app.composition.schema import (
    MAX_REVISION,
    CompositionError,
    CompositionSpec,
    ResolvedComposition,
    parse_composition,
)

logger = logging.getLogger(__name__)

SCOPE_DEPLOYMENT = "deployment"
SCOPE_TENANT = "tenant"
SCOPE_USER = "user"
SCOPES: tuple[str, ...] = (SCOPE_DEPLOYMENT, SCOPE_TENANT, SCOPE_USER)

_SELECT_LAYERS_SQL = (
    "SELECT id, scope, tenant_id, user_id, name, description, spec, revision "
    "FROM public.compositions "
    "WHERE enabled = true AND (scope = 'deployment' "
    "OR (scope = 'tenant' AND tenant_id = $1) "
    "OR (scope = 'user' AND tenant_id = $1 AND user_id = $2)) "
    "ORDER BY scope, id"
)

# (表名, 读取 SQL, 更新 SQL)。一个会话只会存在于其中一张表里，按先统一执行器、
# 再桌面/对话会话的顺序探测；更新影响 0 行即继续探测下一张，都 0 行才返回 False。
_SESSION_SOURCES: tuple[tuple[str, str, str], ...] = (
    (
        "unified_sessions",
        "SELECT composition_id, composition_revision, kernel, mode "
        "FROM unified_sessions WHERE id = $1 AND tenant_id = $2 AND user_id = $3",
        "UPDATE unified_sessions SET composition_id = $4, composition_revision = $5, "
        "kernel = $6, updated_at = NOW() "
        "WHERE id = $1 AND tenant_id = $2 AND user_id = $3 RETURNING id",
    ),
    (
        "sessions",
        "SELECT composition_id, composition_revision, kernel, NULL::character varying AS mode "
        "FROM sessions WHERE id = $1 AND tenant_id = $2 AND user_id = $3",
        "UPDATE sessions SET composition_id = $4, composition_revision = $5, "
        "kernel = $6, updated_at = NOW() "
        "WHERE id = $1 AND tenant_id = $2 AND user_id = $3 RETURNING id",
    ),
)


@dataclass(frozen=True)
class SessionComposition:
    """会话当前持久化的组合选择（三列可空 = 旧会话尚未选过组合）。"""

    composition_id: str | None
    composition_revision: int | None
    kernel: str | None
    mode: str | None


def _decode_json(raw: Any) -> Any:
    if isinstance(raw, str):
        return json.loads(raw)
    return raw


def spec_from_row(row: Mapping[str, Any]) -> CompositionSpec:
    """把 ``compositions`` 行转成声明记录；非法行抛 ``CompositionError``。"""
    raw = _decode_json(row.get("spec"))
    if not isinstance(raw, Mapping):
        raise CompositionError("invalid_value", "spec 必须是 JSON 对象", field="spec")
    row_id = str(row.get("id") or "")
    if not row_id:
        raise CompositionError("invalid_value", "id 为空", field="id")
    # 只剥离存储层元数据（id / revision 以列为准）；其余字段原样交给
    # parse_composition，让它按 S0 白名单拒绝任何未知字段（fail-closed）。
    payload: dict[str, Any] = {
        key: value for key, value in raw.items() if key not in ("id", "revision")
    }
    payload["id"] = row_id
    # 展示列是目录的权威值：写入时与 spec 同步，读取时列非空即覆盖 JSON 里的旧值。
    name = str(row.get("name") or "")
    if name:
        payload["name"] = name
    description = str(row.get("description") or "")
    if description:
        payload["description"] = description
    spec = parse_composition(payload)
    raw_revision = row.get("revision")
    revision = 1 if raw_revision is None else int(raw_revision)
    if revision < 1 or revision > MAX_REVISION:
        raise CompositionError("invalid_value", "revision 越界", field="revision")
    if revision != spec.revision:
        spec = replace(spec, revision=revision)
    return spec


async def load_composition_layers(
        pool: Any, *, tenant_id: int, user_id: str
) -> dict[str, tuple[CompositionSpec, ...]]:
    """读取调用者可见的三层组合声明（部署级 / 本租户 / 本用户）。"""
    buckets: dict[str, list[CompositionSpec]] = {scope: [] for scope in SCOPES}
    rows = await pool.fetch(_SELECT_LAYERS_SQL, tenant_id, user_id)
    for record in rows:
        row = dict(record)
        scope = str(row.get("scope") or "")
        if scope not in buckets:
            continue
        try:
            spec = spec_from_row(row)
        except (CompositionError, ValueError, TypeError) as exc:
            logger.warning(
                "composition record skipped (scope=%s id=%s): %s",
                scope,
                row.get("id", "?"),
                exc,
            )
            continue
        buckets[scope].append(spec)
    return {scope: tuple(items) for scope, items in buckets.items()}


def build_catalog(
        layers: Mapping[str, Sequence[CompositionSpec]],
        *,
        known_tools: frozenset[str] | None = None,
        available_kernels: frozenset[str] | None = None,
) -> list[dict[str, Any]]:
    """把分层声明解析成目录条目（内置在前，存储声明按 id 插入）。"""
    if available_kernels is None:
        available_kernels = kernels.available_kernels()
    deployment = tuple(layers.get(SCOPE_DEPLOYMENT, ()))
    tenant = tuple(layers.get(SCOPE_TENANT, ()))
    user = tuple(layers.get(SCOPE_USER, ()))
    ids: list[str] = list(BUILTIN_IDS)
    seen = set(ids)
    for specs in (deployment, tenant, user):
        for spec in specs:
            if spec.id not in seen:
                seen.add(spec.id)
                ids.append(spec.id)
    entries: list[dict[str, Any]] = []
    for cid in ids:
        resolution = resolve_composition(
            cid,
            deployment=deployment,
            tenant=tenant,
            user=user,
            available_kernels=available_kernels,
            known_tools=known_tools,
        )
        comp = resolution.composition
        entries.append(
            {
                "id": cid,
                "ok": resolution.ok,
                "name": comp.name if comp is not None else cid,
                "description": comp.description if comp is not None else "",
                "revision": comp.revision if comp is not None else 0,
                "source": comp.source if comp is not None else "",
                "kernel": comp.kernel if comp is not None else "",
                "tool_count": len(comp.tools) if comp is not None else 0,
                "outdated": resolution.outdated,
                "diagnostics": [
                    {"code": d.code, "message": d.message, "ref": d.ref}
                    for d in resolution.diagnostics
                ],
            }
        )
    return entries


async def load_session_composition(
        pool: Any, *, session_id: str, tenant_id: int, user_id: str
) -> SessionComposition | None:
    """按完整归属作用域读取会话的组合选择；不存在（或不属于调用者）返回 None。"""
    for _table, select_sql, _update_sql in _SESSION_SOURCES:
        row = await pool.fetchrow(select_sql, session_id, tenant_id, user_id)
        if row is None:
            continue
        data = dict(row)
        return SessionComposition(
            composition_id=data.get("composition_id"),
            composition_revision=data.get("composition_revision"),
            kernel=data.get("kernel"),
            mode=data.get("mode"),
        )
    return None


async def save_session_composition(
        pool: Any,
        *,
        session_id: str,
        tenant_id: int,
        user_id: str,
        composition: ResolvedComposition,
) -> bool:
    """持久化会话的组合选择；归属不匹配或会话不存在返回 False（调用方转 404）。"""
    args = (
        session_id,
        tenant_id,
        user_id,
        composition.id,
        composition.revision,
        composition.kernel,
    )
    for _table, _select_sql, update_sql in _SESSION_SOURCES:
        row = await pool.fetchrow(update_sql, *args)
        if row is not None:
            return True
    return False
