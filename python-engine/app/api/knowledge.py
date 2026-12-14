"""Knowledge Base API — PageIndex 驱动的知识库。

与旧实现的四处**语义变化**（前端与工具都按新语义消费）：

1. **provider 二选一**：知识库的 ``provider`` 在创建时确定，且必须与用户当前的
   ``user_knowledge_settings.provider`` 一致。不一致返回 409 —— 否则会出现"库建在自托管、
   用户却已切到 Cloud"，表现为"传了文档却永远查不到"。
2. **上传 ≠ 索引**：上传把原文写进对象存储并落 ``pending``；索引是队列任务 ``kb_index``。
   旧实现把"投递任务"当成功，检索时才发现是空库。
3. **查询返回答案 + 引用**：PageIndex 是推理式检索，没有"top-k 相似片段"这个概念。
4. **不在这里扣费**：Cloud 由 PageIndex 按页计费，自托管的成本是 LLM 用量。Chiron 侧的
   计费口径需要产品定（``credits_consumed`` 字段保留但不再自增）。
"""

from __future__ import annotations

import base64
import logging
import uuid
from datetime import UTC, datetime
from typing import Any

from fastapi import APIRouter, HTTPException, Query, Request
from pydantic import BaseModel

from app.config import DEFAULT_TENANT_ID
from app.db import get_pool
from app.kb_access import kb_access_allowed
from app.knowledge import blob, settings_store
from app.knowledge import status as kb_status
from app.knowledge.errors import KnowledgeError, ProviderUnavailableError
from app.knowledge.providers import registry
from app.knowledge.providers.base import (
    KNOWN_PROVIDERS,
    STATUS_DISABLED,
    STATUS_ERROR,
    is_known_provider,
)
from app.knowledge.service import answer_question, index_status, kb_enabled
from app.tools.context import to_tenant_int

logger = logging.getLogger(__name__)

router = APIRouter(prefix="/v1/kb", tags=["knowledge"])

#: 单次上传的原文上限（base64 解码后）。SaaS 下必须有个闸门：
#: 没有上限的上传等于把对象存储与内存交给调用方。
MAX_UPLOAD_BYTES = 64 * 1024 * 1024

#: 预览时按纯文本读取的扩展名
_TEXT_PREVIEW_SUFFIXES = {".txt", ".md", ".csv", ".json", ".html", ".htm", ".log"}

#: 预览文本上限（字符）：够看清首页内容，又不至于把响应撑成整本书
_PREVIEW_CHARS = 10000

#: 分页预览的单页上限（字符）。调用方给的 ``limit`` 会被夹在这个值以内 ——
#: 不夹的话"分页"只是个说法：一次 ``limit=10**9`` 又能把整本书拖进响应里。
_PREVIEW_PAGE_LIMIT = 5000

#: 分页模式下的全文硬上限（字符）。预览要支持"往后翻"，所以分页路径必须提取**超过**
#: ``_PREVIEW_CHARS`` 的正文；但也不能无上限 —— 一本几百兆的 PDF 全量提取会把引擎的
#: 内存交给调用方。超过此值时 ``preview_truncated`` 仍会亮起，说明"还有更多但本次不给"。
_PREVIEW_MAX_CHARS = 200_000

_ALLOWED_VISIBILITY = ("public", "private", "tenant")


def _now_naive() -> datetime:
    """当前 UTC 时间（**naive**）。

    知识库表的时间列是 ``timestamp without time zone``：asyncpg 对这类列传 aware datetime 会
    直接抛 ``can't subtract offset-naive and offset-aware datetimes``。统一按 UTC 的 naive 值落库。
    """
    return datetime.now(UTC).replace(tzinfo=None)


# ── Models ──


class KnowledgeBaseCreate(BaseModel):
    name: str
    description: str = ""
    provider: str = ""  # selfhosted | cloud（留空 = 跟随用户设置）
    visibility: str = "private"  # public | private | tenant


class KnowledgeBaseUpdate(BaseModel):
    name: str | None = None
    description: str | None = None
    visibility: str | None = None
    #: 逐库模型覆盖（P1-6）。``None`` = 不改；空串 = 清除覆盖、回落到网关注入的默认。
    #: 存进 ``knowledge_bases.config``（见 ``settings_store.save_kb_models``）。
    index_model: str | None = None
    chat_model: str | None = None


class KBEnabledUpdate(BaseModel):
    """用户开关。字段名就叫 ``enabled``，不叫 ``status`` —— 后者是索引状态机的名字
    （见 ``app/knowledge/status.py``），两条语义在本体上是正交的，请求体沿用错名字
    会让调用方以为自己在改索引状态。"""

    enabled: bool


class DocumentUpload(BaseModel):
    name: str
    file_type: str = ""
    file_size_bytes: int = 0
    content: str = ""  # base64 或纯文本


class BuildBody(BaseModel):
    #: 重建索引。增量模式会跳过已 ready 的文档 —— 升级 pageindex 后必须走它。
    force: bool = False


#: 重建范围。``failed`` = 只重试失败的文档（默认，"修一下"是绝大多数场景）；
#: ``all`` = 全库重建（换索引模型/升级 pageindex 后用）；
#: ``doc`` = 只重试**某一篇**文档（进度卡片里那行"重试本文件"）。
REINDEX_SCOPE_FAILED = "failed"
REINDEX_SCOPE_ALL = "all"
REINDEX_SCOPE_DOC = "doc"
REINDEX_SCOPES: tuple[str, ...] = (
    REINDEX_SCOPE_FAILED,
    REINDEX_SCOPE_ALL,
    REINDEX_SCOPE_DOC,
)


class ReindexBody(BaseModel):
    scope: str = REINDEX_SCOPE_FAILED
    #: ``scope='doc'`` 时必填：只把这一篇重置为 pending 后投递**增量**任务。
    doc_id: str = ""


class KBQuery(BaseModel):
    query: str
    top_k: int = 5  # 保留字段以兼容旧前端；推理式检索不使用 top-k


class UserSettingsUpdate(BaseModel):
    provider: str
    cloud_api_key: str | None = None  # 省略 = 沿用已存的 key；空串 = 清空


# ── Serialization ──

#: 知识库行的标准列集合。抽成常量而不是各处以字符串重复：``enabled`` 属于"用户开关"，
#: 一旦某处 SELECT 漏了它，序列化就只能靠回退值猜 —— 表现是界面开关永远显示"启用"，
#: 而库里其实是停用的。集中一处后新增列只改这里。
_KB_COLUMNS = (
    "id, name, COALESCE(description, '') AS description, provider, visibility, status, enabled, "
    "document_count, total_size_bytes, config, error_message, created_at, updated_at"
)


def _row_enabled(data: dict[str, Any]) -> bool:
    """行里的 ``enabled``；缺列（旧 SQL/测试桩）时按"启用"处理。

    回退 ``True`` 而不是 ``False``：``enabled`` 的语义是"用户显式停用"，缺信息时
    误判成停用会让存量库**突然查不到** —— 这是比"开关显示不对"严重得多的故障。
    """
    value = data.get("enabled")
    return True if value is None else bool(value)


def _serialize_kb(row: Any) -> dict[str, Any]:
    data = dict(row)
    # 逐库模型覆盖：显式列在顶层（而不是藏在 config 里），前端设置面板直接绑定。
    # 缺省为空串 = 沿用网关注入的默认模型（**不抄默认值**，否则管理员改默认后旧库不生效）。
    models = settings_store.kb_model_overrides(data.get("config"))
    return {
        "id": data["id"],
        "name": data["name"],
        "description": data.get("description") or "",
        "provider": data["provider"],
        "visibility": data["visibility"],
        # `status` = 索引状态（disabled/indexing/ready/error），由索引流程写；
        # `enabled` = 用户开关（能否参与检索与索引），由 PUT /{id}/status 写。
        # 两者**正交**，前端要分别展示（见 migrations/versions/0006_kb_enabled.py）。
        "status": data["status"],
        "enabled": _row_enabled(data),
        "document_count": data.get("document_count", 0),
        "total_size_bytes": data.get("total_size_bytes", 0),
        "credits_consumed": data.get("credits_consumed", 0),
        "error_message": data.get("error_message") or "",
        "index_model": models.get("index_model", ""),
        "chat_model": models.get("chat_model", ""),
        "config": _maybe_json(data.get("config")),
        "created_at": _iso(data.get("created_at")),
        "updated_at": _iso(data.get("updated_at")),
    }


def _serialize_doc(row: Any) -> dict[str, Any]:
    data = dict(row)
    return {
        "id": data["id"],
        "knowledge_base_id": data["knowledge_base_id"],
        "name": data["name"],
        "file_type": data.get("file_type") or "",
        "file_size_bytes": data.get("file_size_bytes", 0),
        "page_count": data.get("page_count", 0),
        "status": data["status"],
        "pageindex_doc_id": data.get("pageindex_doc_id") or "",
        "error_message": data.get("error_message") or "",
        "metadata": _maybe_json(data.get("metadata")),
        "created_at": _iso(data.get("created_at")),
        "updated_at": _iso(data.get("updated_at")),
    }


def _iso(value: Any) -> str:
    return value.isoformat() if isinstance(value, datetime) else (str(value) if value else "")


def _maybe_json(value: Any) -> Any:
    if isinstance(value, (dict, list)):
        return value
    if isinstance(value, str) and value:
        import json

        try:
            return json.loads(value)
        except json.JSONDecodeError:
            return None
    return None


# ── Access helpers ──


def _require_kb_access(kb_row: Any, user_id: str, tenant_id: int, *, action: str) -> None:
    """KB 可见性 gate —— 规则本体在 ``app.kb_access``，与工具层共用一份。"""
    if not kb_access_allowed(kb_row, user_id, tenant_id):
        raise HTTPException(
            status_code=403, detail=f"not authorized to {action} this knowledge base"
        )


async def _load_user_provider(user_id: str) -> str:
    """取用户**实际生效**的 provider；内置服务可用时无需先选（默认自托管）。

    未选择且没有内置服务时给出可操作的提示（400 而非 500）。
    """
    stored = await settings_store.load(user_id)
    provider = settings_store.effective_provider_name(stored)
    if not provider:
        raise HTTPException(
            status_code=400,
            detail=(
                "知识库检索服务未就绪：内置服务未启动（KNOWLEDGE_SERVICE_URL 未配置），"
                "且尚未选择 provider（自托管 / PageIndex Cloud）。请重启应用或到「知识库设置」选择"
            ),
        )
    return provider


async def _assert_provider_matches(*, user_id: str, kb_provider: str) -> None:
    current = await _load_user_provider(user_id)
    if current != kb_provider:
        raise HTTPException(
            status_code=409,
            detail=(
                f"该知识库使用 {kb_provider}，与当前设置 {current} 不一致；"
                "请先切换设置或改用一致的知识库"
            ),
        )


async def _resolve_provider_or_error(*, user_id: str, index_ref: str = "") -> Any:
    provider, _settings, health = await registry.resolve_for_user(user_id, folder_id=index_ref)
    if provider is None or not health.ok:
        raise HTTPException(
            status_code=503, detail=health.detail or "知识库 provider 不可用"
        )
    return provider


# ── Knowledge base CRUD ──


async def list_knowledge_bases(user_id: str, tenant_id: int = 0) -> dict[str, Any]:
    """列出可见知识库：自己的 + 公开的 + **同租户共享的**。

    最后一条必须同时匹配 ``tenant_id``：只写 ``visibility='tenant'`` 等于把"租户内共享"
    实现成"全站共享"。
    """
    try:
        pool = get_pool()
    except RuntimeError:
        return {"knowledge_bases": [], "count": 0}

    rows = await pool.fetch(
        f"""SELECT {_KB_COLUMNS}
             FROM knowledge_bases
            WHERE user_id = $1
               OR visibility = 'public'
               OR (visibility = 'tenant' AND tenant_id = $2)
            ORDER BY created_at DESC""",
        user_id,
        tenant_id or DEFAULT_TENANT_ID,
    )
    kbs = [_serialize_kb(row) for row in rows]
    return {"knowledge_bases": kbs, "count": len(kbs)}


async def create_knowledge_base(
    *,
    user_id: str,
    tenant_id: int,
    name: str,
    description: str = "",
    provider: str = "",
    visibility: str = "private",
) -> dict[str, Any]:
    if not name or not name.strip():
        raise HTTPException(status_code=400, detail="name must not be empty")
    if visibility not in _ALLOWED_VISIBILITY:
        raise HTTPException(
            status_code=400, detail="visibility must be 'public', 'private', or 'tenant'"
        )

    current_provider = await _load_user_provider(user_id)
    if provider and not is_known_provider(provider):
        raise HTTPException(
            status_code=400, detail=f"provider must be one of {KNOWN_PROVIDERS}"
        )
    if provider and provider != current_provider:
        raise HTTPException(
            status_code=409,
            detail=f"知识库 provider 必须与当前设置一致（当前为 {current_provider}）",
        )
    effective_provider = current_provider

    pool = get_pool()
    kb_id = str(uuid.uuid4())
    # index_ref 在首次索引时由 provider 决定（自托管=索引目录，Cloud=folder），此处留空
    await pool.execute(
        """INSERT INTO knowledge_bases
               (id, tenant_id, user_id, name, description, provider, visibility, status,
                config, created_at, updated_at)
           VALUES ($1, $2, $3, $4, $5, $6, $7, $8, '{}'::jsonb, $9, $9)""",
        kb_id,
        tenant_id or DEFAULT_TENANT_ID,
        user_id,
        name.strip(),
        description,
        effective_provider,
        visibility,
        STATUS_DISABLED,
        _now_naive(),
    )
    logger.info("knowledge base created id=%s provider=%s", kb_id, effective_provider)
    return await get_knowledge_base(kb_id, user_id, tenant_id)


async def get_knowledge_base(kb_id: str, user_id: str, tenant_id: int = 0) -> dict[str, Any]:
    """取单个知识库（可见性规则与列表**同一份**，否则会出现"列表看不到但猜到 id 能读"）。"""
    pool = get_pool()
    row = await pool.fetchrow(
        f"""SELECT {_KB_COLUMNS}
             FROM knowledge_bases
            WHERE id = $1
              AND (user_id = $2
                   OR visibility = 'public'
                   OR (visibility = 'tenant' AND tenant_id = $3))""",
        kb_id,
        user_id,
        tenant_id or DEFAULT_TENANT_ID,
    )
    if row is None:
        raise HTTPException(status_code=404, detail="knowledge base not found")
    return _serialize_kb(row)


async def update_knowledge_base(
    kb_id: str,
    user_id: str,
    name: str | None = None,
    description: str | None = None,
    visibility: str | None = None,
    index_model: str | None = None,
    chat_model: str | None = None,
) -> dict[str, Any]:
    """更新知识库（仅 owner）。provider 不可改 —— 换 provider 等于换索引，必须重建。

    模型覆盖（``index_model`` / ``chat_model``）与其它字段**分开落库**：它们存进
    ``config`` jsonb（见 ``settings_store.save_kb_models``），所以只改模型时不该报
    "no fields to update"。校验失败抛 400，而不是存一个非法模型名进去等索引时炸。
    """
    pool = get_pool()
    existing = await pool.fetchrow(
        "SELECT id, user_id FROM knowledge_bases WHERE id = $1", kb_id
    )
    if existing is None:
        raise HTTPException(status_code=404, detail="knowledge base not found")
    if existing["user_id"] != user_id:
        raise HTTPException(
            status_code=403, detail="not authorized to update this knowledge base"
        )

    models_changed = index_model is not None or chat_model is not None
    if models_changed:
        try:
            models = await settings_store.save_kb_models(
                kb_id=kb_id, index_model=index_model, chat_model=chat_model
            )
        except KnowledgeError as exc:  # 非法模型名 / 空值以外的东西
            raise HTTPException(status_code=400, detail=str(exc)) from exc
    else:
        models = settings_store.kb_model_overrides(
            await pool.fetchval("SELECT config FROM knowledge_bases WHERE id = $1", kb_id)
        )

    updates: list[str] = []
    params: list[Any] = []
    if name is not None:
        if not name.strip():
            raise HTTPException(status_code=400, detail="name must not be empty")
        params.append(name.strip())
        updates.append(f"name = ${len(params)}")
    if description is not None:
        params.append(description)
        updates.append(f"description = ${len(params)}")
    if visibility is not None:
        if visibility not in _ALLOWED_VISIBILITY:
            raise HTTPException(
                status_code=400, detail="visibility must be 'public', 'private', or 'tenant'"
            )
        params.append(visibility)
        updates.append(f"visibility = ${len(params)}")

    if not updates:
        if not models_changed:
            raise HTTPException(status_code=400, detail="no fields to update")
        # 只改了模型：config 已由 save_kb_models 落库，这里直接回结果
        return {
            "id": kb_id,
            "updated": True,
            "index_model": models.get("index_model", ""),
            "chat_model": models.get("chat_model", ""),
        }

    params.append(kb_id)
    await pool.execute(
        f"UPDATE knowledge_bases SET {', '.join(updates)}, updated_at = NOW() WHERE id = ${len(params)}",
        *params,
    )
    return {
        "id": kb_id,
        "updated": True,
        "index_model": models.get("index_model", ""),
        "chat_model": models.get("chat_model", ""),
    }


async def set_knowledge_base_enabled(
    kb_id: str, user_id: str, enabled: bool, tenant_id: int = 0
) -> dict[str, Any]:
    """启用 / 停用知识库（**真正生效**：停用后不参与检索，也不能构建索引）。

    ## 越权一律 404，不回 403

    403 等于告诉调用方"这个 id 存在，只是不归你" —— 对猜 id 的探测者这就是一次
    存在性确认。知识库 id 是 uuid，本就难以枚举，没有必要额外泄漏。因此：
    "不存在"与"存在但不可写"返回**同一个** 404。

    *可写 = 属主本人*（``user_id`` 相等）。同租户共享库（``visibility='tenant'``）与
    公开库对其他成员是**只读**的：能查不能停 —— 否则任何租户成员都能把别人的库
    停掉，那是最低成本的拒绝服务。

    **管理员也没有这条特权**：与 ``delete_knowledge_base`` 不同，"停用别人的库"
    没有对应的运维诉求（要停就直接删，或让属主自己停），而放开它等于给管理员一个
    能悄悄降低他人检索能力的开关 —— 排查时极难发现。因此这里刻意不接
    ``is_admin``，越权与非属主一样 404。

    ## 语义与 ``status`` 的关系

    只写 ``enabled``，**不碰** ``status``：停用不销毁索引（重新启用不需要重建，
    也不重复花 LLM 钱）；``status`` 归索引流程写（见 ``app/knowledge/status.py``）。
    """
    pool = get_pool()
    row = await pool.fetchrow(
        "SELECT id, user_id FROM knowledge_bases WHERE id = $1", kb_id
    )
    if row is None or str(row["user_id"] or "") != user_id:
        raise HTTPException(status_code=404, detail="knowledge base not found")

    await pool.execute(
        """UPDATE knowledge_bases
              SET enabled = $2, updated_at = NOW()
            WHERE id = $1""",
        kb_id,
        bool(enabled),
    )
    logger.info("knowledge base enabled=%s id=%s", bool(enabled), kb_id)
    return {"id": kb_id, "enabled": bool(enabled)}


async def delete_knowledge_base(
    kb_id: str, user_id: str, is_admin: bool = False
) -> dict[str, Any]:
    """删除知识库：先清 provider 侧文档与原文对象，再删库（文档随外键级联）。

    **provider 侧清理失败不阻断删除**：用户要求删除数据时必须删得掉；失败记日志，
    由离线巡检收敛（否则一个失效的 Cloud key 会让用户永远删不掉自己的库）。
    """
    pool = get_pool()
    kb = await pool.fetchrow(
        "SELECT id, user_id, tenant_id, provider, index_ref FROM knowledge_bases WHERE id = $1",
        kb_id,
    )
    if kb is None:
        raise HTTPException(status_code=404, detail="knowledge base not found")
    if not is_admin and kb["user_id"] != user_id:
        raise HTTPException(
            status_code=403, detail="not authorized to delete this knowledge base"
        )

    docs = await pool.fetch(
        """SELECT id, storage_key, pageindex_doc_id FROM knowledge_documents
            WHERE knowledge_base_id = $1""",
        kb_id,
    )

    if kb["provider"] == "cloud" or kb["provider"] == "selfhosted":
        try:
            provider, _st, health = await registry.resolve_for_user(
                str(kb["user_id"]), folder_id=str(kb["index_ref"] or "")
            )
        except Exception as exc:  # noqa: BLE001
            provider, health = None, None
            logger.warning("knowledge delete: provider resolve failed kb=%s: %s", kb_id, exc)
        if provider is not None and health is not None and health.ok:
            for doc in docs:
                pageindex_doc_id = str(doc["pageindex_doc_id"] or "")
                if not pageindex_doc_id:
                    continue
                try:
                    await provider.delete_document(
                        _context_for(kb), pageindex_doc_id=pageindex_doc_id
                    )
                except Exception as exc:  # noqa: BLE001
                    logger.warning(
                        "knowledge delete: provider delete failed kb=%s doc=%s: %s",
                        kb_id,
                        doc["id"],
                        exc,
                    )

    store = blob.get_blob_store()
    for doc in docs:
        storage_key = str(doc["storage_key"] or "")
        if not storage_key:
            continue
        try:
            store.delete(storage_key)
        except Exception as exc:  # noqa: BLE001
            logger.warning("knowledge delete: blob delete failed key=%s: %s", storage_key, exc)

    await pool.execute("DELETE FROM knowledge_bases WHERE id = $1", kb_id)
    logger.info("knowledge base deleted id=%s", kb_id)
    return {"id": kb_id, "deleted": True}


def _context_for(kb: Any) -> Any:
    from app.knowledge.providers.base import ProviderContext

    return ProviderContext(
        kb_id=str(kb["id"]),
        tenant_id=to_tenant_int(kb["tenant_id"]),
        user_id=str(kb["user_id"] or ""),
        index_ref=str(kb["index_ref"] or ""),
    )


# ── Documents ──


async def upload_document(
    *,
    kb_id: str,
    user_id: str,
    name: str,
    file_type: str = "",
    file_size_bytes: int = 0,
    content: bytes | None = None,
) -> dict[str, Any]:
    """上传原文：写对象存储 + 落 ``pending`` 行，等待 ``kb_index`` 索引。"""
    if not name or not name.strip():
        raise HTTPException(status_code=400, detail="document name must not be empty")

    pool = get_pool()
    kb = await pool.fetchrow(
        "SELECT id, tenant_id, user_id, provider, status FROM knowledge_bases WHERE id = $1",
        kb_id,
    )
    if kb is None:
        raise HTTPException(status_code=404, detail="knowledge base not found")
    if kb["user_id"] != user_id:
        raise HTTPException(
            status_code=403, detail="not authorized to upload to this knowledge base"
        )
    await _assert_provider_matches(user_id=str(user_id), kb_provider=str(kb["provider"]))

    payload = content or b""
    if len(payload) > MAX_UPLOAD_BYTES:
        raise HTTPException(
            status_code=413,
            detail=f"文件超过上限（{MAX_UPLOAD_BYTES // (1024 * 1024)} MB）",
        )

    # 类型在**上传时**就校验：等索引阶段才拒绝会让人以为"传成功了"
    provider = await _resolve_provider_or_error(user_id=str(user_id))
    if not provider.supports(name):
        raise HTTPException(
            status_code=400,
            detail=f"当前 provider 不支持该文件类型（{name.rsplit('.', 1)[-1] if '.' in name else '未知'}）",
        )

    doc_id = str(uuid.uuid4())
    storage_key = blob.build_key(to_tenant_int(kb["tenant_id"]), kb_id, doc_id, name.strip())
    store = blob.get_blob_store()
    import asyncio

    try:
        await asyncio.to_thread(store.put, storage_key, payload, _content_type(name, file_type))
    except Exception as exc:  # noqa: BLE001 — 对象存储故障是 503（可重试），不是 500
        logger.error("knowledge upload: blob put failed kb=%s: %s", kb_id, exc)
        raise HTTPException(status_code=503, detail=f"原文存储不可用: {exc}") from exc

    now = _now_naive()
    await pool.execute(
        """INSERT INTO knowledge_documents
               (id, knowledge_base_id, tenant_id, user_id, name, file_type, file_size_bytes,
                storage_key, status, created_at, updated_at)
           VALUES ($1, $2, $3, $4, $5, $6, $7, $8, 'pending', $9, $9)""",
        doc_id,
        kb_id,
        to_tenant_int(kb["tenant_id"]) or DEFAULT_TENANT_ID,
        user_id,
        name.strip(),
        (file_type or name.rsplit(".", 1)[-1]).lower(),
        file_size_bytes or len(payload),
        storage_key,
        now,
    )
    await _refresh_kb_stats(pool, kb_id)
    return await _get_document_row(pool, kb_id, doc_id)


def _content_type(name: str, file_type: str) -> str:
    suffix = (file_type or name.rsplit(".", 1)[-1] or "").lower().lstrip(".")
    return {
        "pdf": "application/pdf",
        "docx": "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        "doc": "application/msword",
        "pptx": "application/vnd.openxmlformats-officedocument.presentationml.presentation",
        "txt": "text/plain",
        "md": "text/markdown",
    }.get(suffix, "application/octet-stream")


async def list_documents(kb_id: str, user_id: str, tenant_id: int = 0) -> dict[str, Any]:
    pool = get_pool()
    kb = await pool.fetchrow(
        "SELECT id, user_id, visibility, tenant_id FROM knowledge_bases WHERE id = $1", kb_id
    )
    if kb is None:
        raise HTTPException(status_code=404, detail="knowledge base not found")
    _require_kb_access(kb, user_id, tenant_id, action="view")

    rows = await pool.fetch(
        """SELECT id, knowledge_base_id, name, file_type, file_size_bytes, page_count, status,
                  pageindex_doc_id, error_message, metadata, created_at, updated_at
             FROM knowledge_documents
            WHERE knowledge_base_id = $1
            ORDER BY created_at DESC""",
        kb_id,
    )
    docs = [_serialize_doc(row) for row in rows]
    return {"documents": docs, "count": len(docs)}


async def _get_document_row(pool: Any, kb_id: str, doc_id: str) -> dict[str, Any]:
    row = await pool.fetchrow(
        """SELECT id, knowledge_base_id, name, file_type, file_size_bytes, page_count, status,
                  pageindex_doc_id, error_message, metadata, created_at, updated_at
             FROM knowledge_documents WHERE id = $1 AND knowledge_base_id = $2""",
        doc_id,
        kb_id,
    )
    if row is None:
        raise HTTPException(status_code=404, detail="document not found")
    return _serialize_doc(row)


async def _refresh_kb_stats(pool: Any, kb_id: str) -> None:
    """重算 KB 聚合统计（上传/删除后调用）。"""
    await pool.execute(
        """UPDATE knowledge_bases
              SET document_count = (SELECT COUNT(*) FROM knowledge_documents WHERE knowledge_base_id = $1),
                  total_size_bytes = COALESCE(
                      (SELECT SUM(file_size_bytes) FROM knowledge_documents WHERE knowledge_base_id = $1), 0),
                  updated_at = NOW()
            WHERE id = $1""",
        kb_id,
    )


async def delete_document(kb_id: str, user_id: str, doc_id: str) -> dict[str, Any]:
    """删除文档：provider 侧删除 + 原文对象删除 + 行删除 + 统计重算。"""
    pool = get_pool()
    kb = await pool.fetchrow(
        "SELECT id, user_id, tenant_id, provider, index_ref FROM knowledge_bases WHERE id = $1",
        kb_id,
    )
    if kb is None:
        raise HTTPException(status_code=404, detail="knowledge base not found")
    if kb["user_id"] != user_id:
        raise HTTPException(status_code=403, detail="not authorized to delete documents")

    doc = await pool.fetchrow(
        """SELECT id, storage_key, pageindex_doc_id FROM knowledge_documents
            WHERE id = $1 AND knowledge_base_id = $2""",
        doc_id,
        kb_id,
    )
    if doc is None:
        raise HTTPException(status_code=404, detail="document not found")

    pageindex_doc_id = str(doc["pageindex_doc_id"] or "")
    if pageindex_doc_id:
        try:
            provider, _st, health = await registry.resolve_for_user(
                str(kb["user_id"]), folder_id=str(kb["index_ref"] or "")
            )
            if provider is not None and health.ok:
                await provider.delete_document(
                    _context_for(kb), pageindex_doc_id=pageindex_doc_id
                )
        except Exception as exc:  # noqa: BLE001 — 与整库删除同一条取舍
            logger.warning("knowledge delete doc: provider delete failed doc=%s: %s", doc_id, exc)

    storage_key = str(doc["storage_key"] or "")
    if storage_key:
        try:
            blob.get_blob_store().delete(storage_key)
        except Exception as exc:  # noqa: BLE001
            logger.warning("knowledge delete doc: blob delete failed key=%s: %s", storage_key, exc)

    await pool.execute(
        "DELETE FROM knowledge_documents WHERE id = $1 AND knowledge_base_id = $2", doc_id, kb_id
    )
    await _refresh_kb_stats(pool, kb_id)
    return {"id": doc_id, "knowledge_base_id": kb_id, "deleted": True}


# ── Build & Query ──


async def _enqueue_kb_index(
    *, kb_id: str, user_id: str, tenant_id: int, force: bool = False
) -> str:
    """投递 ``kb_index`` 任务。

    租户只从 KB 行反查（不接受调用方传值），与 worker 侧的约定一致。
    """
    from app.queue.producer import QueueProducer
    from app.redis_client import get_redis

    redis = await get_redis()
    try:
        producer = QueueProducer(redis)
        return await producer.enqueue(
            "kb_index",
            tenant_id=to_tenant_int(tenant_id or DEFAULT_TENANT_ID),
            payload={"kb_id": kb_id, "user_id": user_id, "force": bool(force)},
        )
    finally:
        await redis.aclose()


async def build_knowledge_base(
    kb_id: str, user_id: str, tenant_id: int = 0, force: bool = False
) -> dict[str, Any]:
    """投递索引任务（把 pending 文档交给 ``kb_index``）。

    已停用的库直接拒掉：队列里的任务会被 worker 领走并花掉真实 LLM 费用，用户明说
    "停用"之后再悄悄烧一次钱是最糟的组合。校验放在**投递前**而不是 worker 里，
    是为了让用户当场看到"去把开关打开"，而不是等一个注定被丢弃的任务超时。
    """
    pool = get_pool()
    kb = await pool.fetchrow(
        "SELECT id, user_id, provider, status, enabled, document_count FROM knowledge_bases WHERE id = $1",
        kb_id,
    )
    if kb is None:
        raise HTTPException(status_code=404, detail="knowledge base not found")
    if kb["user_id"] != user_id:
        raise HTTPException(
            status_code=403, detail="not authorized to build this knowledge base"
        )
    if not kb_enabled(kb):
        raise HTTPException(
            status_code=409,
            detail="knowledge base is disabled; enable it before building the index",
        )
    if (kb["document_count"] or 0) == 0:
        raise HTTPException(
            status_code=400, detail="cannot build knowledge base with no documents"
        )
    await _assert_provider_matches(user_id=str(user_id), kb_provider=str(kb["provider"]))
    # 先确认 provider 真的可用，再投递：否则用户会等一个注定失败的长任务。
    #
    # `_resolve_provider_or_error` 的 health 是**本地可判定部分**（地址/凭据是否齐备），
    # 不触网（见 `RemoteProvider.health` 的注释）。内置检索服务没起来时，
    # 地址仍可能非空、health 仍 ok —— 于是 build 返回"已投递"，库永久停在 indexing。
    # 这里补一次**真实探测**，把"服务不可用"在投递前说清楚。
    provider = await _resolve_provider_or_error(user_id=str(user_id))
    probe = getattr(provider, "probe", None)
    if probe is not None:
        try:
            health = await probe()
        except Exception as exc:  # noqa: BLE001 — 探测异常等价于服务不可用
            raise HTTPException(
                status_code=503, detail=f"索引服务探测失败：{exc}"
            ) from exc
        if not getattr(health, "ok", True):
            raise HTTPException(
                status_code=503,
                detail=f"索引服务不可用：{getattr(health, 'detail', '') or '未知原因'}",
            )

    # 先把库状态与 updated_at 推进到 indexing：进度聚合/看门狗都以它为"这次构建开始"的
    # 时间锚点。此前首次构建不写库，worker 没取件时界面看到的是 disabled + pending，
    # 用户会以为"点了没反应"。
    previous_status = str(kb["status"] or "")
    await pool.execute(
        """UPDATE knowledge_bases
              SET status = $2, error_message = NULL, updated_at = NOW()
            WHERE id = $1""",
        kb_id,
        kb_status.STATUS_INDEXING,
    )
    try:
        task_id = await _enqueue_kb_index(
            kb_id=kb_id, user_id=user_id, tenant_id=tenant_id, force=force
        )
    except Exception:
        # 投递失败必须回滚状态，否则界面永远"索引中"（与 reindex 同一处置）。
        await pool.execute(
            "UPDATE knowledge_bases SET status = $2, updated_at = NOW() WHERE id = $1",
            kb_id,
            previous_status or kb_status.STATUS_ERROR,
        )
        raise
    return {
        # 用统一常量而不是字面量：这个值前端要拿来对齐轮询，写死在两处必然漂移
        "status": kb_status.STATUS_INDEXING,
        "task_id": task_id,
        "provider": kb["provider"],
        "force": bool(force),
    }


#: 重建请求的并发闸门：同一知识库同时只允许一个重建请求在途。
#: 60s 足够覆盖"检查—改状态—投递"这三步；真正的长任务串行由 worker 的库级锁负责
#: （见 pageindex-service/app/index_worker.py 的 KB_LOCK_TTL），这里只防手抖连点。
REINDEX_LOCK_TTL_SECONDS = 60


async def _acquire_reindex_lock(kb_id: str) -> tuple[bool, Any]:
    """抢"同一库只允许一个重建请求"的短锁。

    返回 ``(acquired, redis)``：Redis 不可用时 **fail-open**（``True, None``）——
    和 ``desktop_infer`` 的幂等占位同一取舍：一个可选的防抖闸门不应因缓存故障
    把重建功能整个关掉；真正的串行由 worker 的库级锁兜住。
    """
    from app.redis_client import get_redis
    from app.redis_keys import rkey

    try:
        redis = await get_redis()
    except Exception as exc:  # noqa: BLE001 — 缓存故障不阻断重建
        logger.warning("reindex lock: redis unavailable (fail-open) kb=%s: %s", kb_id, exc)
        return True, None
    if redis is None:
        return True, None
    try:
        got = await redis.set(
            rkey(f"engine:kb:reindex:{kb_id}"), "1", nx=True, ex=REINDEX_LOCK_TTL_SECONDS
        )
    except Exception as exc:  # noqa: BLE001
        logger.warning("reindex lock: claim failed (fail-open) kb=%s: %s", kb_id, exc)
        return True, None
    return bool(got), redis


async def _release_reindex_lock(kb_id: str, redis: Any) -> None:
    if redis is None:
        return
    from app.redis_keys import rkey

    try:
        await redis.delete(rkey(f"engine:kb:reindex:{kb_id}"))
    except Exception:  # noqa: BLE001 — 释放失败由 TTL 兜底
        logger.debug("reindex lock: release failed kb=%s", kb_id, exc_info=True)


async def get_index_status(
    kb_id: str, user_id: str, tenant_id: int = 0
) -> dict[str, Any]:
    """索引进度：库级状态 + 逐文档状态（前端据此画进度条 / 失败原因）。

    **聚合在 service 层**（``index_status``）：pageindex-service 是**无状态**检索服务，
    没有"某库的 job 进度"端点可透传（它只有 /healthz 与 /metrics 的全局队列深度），
    真实进度只存在于数据库的文档状态里。

    读权限与 ``list_documents`` 同一道 gate：能看文档列表的人才能看进度。
    """
    pool = get_pool()
    kb = await pool.fetchrow(
        "SELECT id, user_id, visibility, tenant_id FROM knowledge_bases WHERE id = $1", kb_id
    )
    if kb is None:
        raise HTTPException(status_code=404, detail="knowledge base not found")
    _require_kb_access(kb, user_id, tenant_id, action="view")

    try:
        return await index_status(kb_id=kb_id)
    except KnowledgeError as exc:  # 读行期间库被删：与 GET /{kb_id} 同口径
        raise HTTPException(status_code=404, detail=str(exc)) from exc


async def get_knowledge_stats(
    kb_id: str, user_id: str, tenant_id: int = 0
) -> dict[str, Any]:
    """检索观测摘要（P1-6）：回答"为什么没检索到"。

    近 24h / 7d 的计数来自 Redis 小时内桶（见 ``app/knowledge/metrics.py``），
    **只对能看这个库的人开放**：统计里有"谁在用这个库"的痕迹（``mine`` 段），
    权限判定与 ``get_index_status`` 用同一道 gate。

    读不到 Redis 时返回 ``available=false`` + 全 0 —— 这是"观测暂不可读"，
    不是"没检索过"，两者在界面上必须能分开（否则用户会被引导去删库重建）。
    """
    from app.knowledge import metrics

    pool = get_pool()
    kb = await pool.fetchrow(
        "SELECT id, user_id, visibility, tenant_id FROM knowledge_bases WHERE id = $1", kb_id
    )
    if kb is None:
        raise HTTPException(status_code=404, detail="knowledge base not found")
    _require_kb_access(kb, user_id, tenant_id, action="view")
    return await metrics.summary(kb_id=kb_id, user_id=user_id)


async def reindex_knowledge_base(
    kb_id: str,
    user_id: str,
    tenant_id: int = 0,
    scope: str = REINDEX_SCOPE_FAILED,
    doc_id: str = "",
) -> dict[str, Any]:
    """重新提交索引：``failed`` = 只重试失败文档，``all`` = 全库重建，
    ``doc`` = 只重试 ``doc_id`` 那一篇。

    **单文档重试不新建索引路径**：把这一篇重置成 ``pending``，再投递**增量**任务
    （``force=False``）——worker 的增量模式本来就只取 ``status <> 'ready'`` 的文档，
    所以重跑的自然就只有这一篇。这样既不动 pageindex 的索引实现，也不会因为
    "单文件坏了"就重跑整库、把索引费用翻几倍。

    ## 幂等

    * 库正在 ``indexing`` → **不重复投递**，直接回当前状态（重复投递等于双倍 LLM 费用，
      而用户看到的只是"多点了一次"）；
    * ``scope=failed`` 但库里没有失败文档 → 不投递，回 ``reason``；
    * 同一库并发两个重建请求 → 后到的拿不到短锁，回 409（"限制并发 1"）。

    ## 为什么投递成功后立刻把库状态写成 indexing

    worker 取件前 ``status`` 还是 ``error``，前端"仅在有 indexing 时轮询"的规则会让
    进度条一动不动。这里主动写 ``indexing`` 是**事实**（任务已提交、正在执行），
    失败回滚见下面的 ``except`` 分支。
    """
    if scope not in REINDEX_SCOPES:
        raise HTTPException(status_code=400, detail=f"scope must be one of {REINDEX_SCOPES}")
    doc_id = (doc_id or "").strip()
    if scope == REINDEX_SCOPE_DOC and not doc_id:
        # 空 doc_id 会退化成"整库增量"——那与用户点的"重试本文件"不是一件事
        raise HTTPException(status_code=400, detail="scope=doc requires doc_id")

    pool = get_pool()
    kb = await pool.fetchrow(
        """SELECT id, user_id, provider, status, enabled, document_count
             FROM knowledge_bases WHERE id = $1""",
        kb_id,
    )
    if kb is None:
        raise HTTPException(status_code=404, detail="knowledge base not found")
    if kb["user_id"] != user_id:
        raise HTTPException(
            status_code=403, detail="not authorized to reindex this knowledge base"
        )
    if not kb_enabled(kb):
        raise HTTPException(
            status_code=409,
            detail="knowledge base is disabled; enable it before reindexing",
        )
    if (kb["document_count"] or 0) == 0:
        raise HTTPException(
            status_code=400, detail="cannot reindex knowledge base with no documents"
        )
    if scope == REINDEX_SCOPE_DOC:
        # 必须先确认这篇属于**这个库**：只按 doc_id 更新的话，越权者能借任意库的
        # 重建端点重置别人库里的文档（幂等更新看起来"成功"，实际是跨库写入）。
        target = await pool.fetchrow(
            """SELECT id FROM knowledge_documents
                WHERE id = $1 AND knowledge_base_id = $2""",
            doc_id,
            kb_id,
        )
        if target is None:
            raise HTTPException(
                status_code=404, detail="document not found in this knowledge base"
            )
    await _assert_provider_matches(user_id=str(user_id), kb_provider=str(kb["provider"]))
    await _resolve_provider_or_error(user_id=str(user_id))

    previous_status = str(kb["status"] or "")
    if previous_status == kb_status.STATUS_INDEXING:
        return {
            "status": kb_status.STATUS_INDEXING,
            "enqueued": False,
            "reason": "already indexing",
            "scope": scope,
            "count": 0,
            "task_id": "",
        }

    counts = await pool.fetchrow(
        """SELECT COUNT(*) FILTER (WHERE status = 'error') AS failed,
                  COUNT(*) FILTER (WHERE status <> 'ready') AS not_ready
             FROM knowledge_documents WHERE knowledge_base_id = $1""",
        kb_id,
    )
    failed_count = int((counts or {}).get("failed", 0) or 0)
    not_ready = int((counts or {}).get("not_ready", 0) or 0)
    if scope == REINDEX_SCOPE_FAILED and failed_count == 0 and not_ready == 0:
        return {
            "status": previous_status or kb_status.STATUS_READY,
            "enqueued": False,
            "reason": "no failed documents",
            "scope": scope,
            "count": 0,
            "task_id": "",
        }

    acquired, redis = await _acquire_reindex_lock(kb_id)
    if not acquired:
        raise HTTPException(
            status_code=409,
            detail="a reindex request for this knowledge base is already in flight",
        )
    try:
        if scope == REINDEX_SCOPE_FAILED:
            # 失败文档回到 pending：worker 的增量模式本来也会取 status<>'ready'，
            # 但显式重置能让进度条立刻显示"0/N 已重跑"，而不是停在旧的 error 计数上。
            await pool.execute(
                """UPDATE knowledge_documents
                      SET status = 'pending', error_message = NULL, updated_at = NOW()
                    WHERE knowledge_base_id = $1 AND status = 'error'""",
                kb_id,
            )
        elif scope == REINDEX_SCOPE_DOC:
            # 只重置这一篇（含已 ready 的：用户可能就是想让某个文件换个索引结果）。
            # 同时清掉 pageindex_doc_id 之外的一切提示字段 —— 旧错误消息会跟着进度卡片
            # 一起留在界面上，而它描述的已经是上一次尝试。
            await pool.execute(
                """UPDATE knowledge_documents
                      SET status = 'pending', error_message = NULL, updated_at = NOW()
                    WHERE id = $1 AND knowledge_base_id = $2""",
                doc_id,
                kb_id,
            )
        await pool.execute(
            """UPDATE knowledge_bases
                  SET status = $2, error_message = NULL, updated_at = NOW()
                WHERE id = $1""",
            kb_id,
            kb_status.STATUS_INDEXING,
        )
        try:
            task_id = await _enqueue_kb_index(
                kb_id=kb_id,
                user_id=user_id,
                tenant_id=tenant_id,
                force=scope == REINDEX_SCOPE_ALL,
            )
        except Exception as exc:  # noqa: BLE001 — 投递失败必须回滚状态，否则界面永远"索引中"
            await pool.execute(
                """UPDATE knowledge_bases SET status = $2, updated_at = NOW() WHERE id = $1""",
                kb_id,
                previous_status or kb_status.STATUS_ERROR,
            )
            logger.error("reindex: enqueue failed kb=%s: %s", kb_id, exc)
            raise HTTPException(status_code=503, detail=f"索引任务投递失败: {exc}") from exc
    finally:
        await _release_reindex_lock(kb_id, redis)

    logger.info(
        "reindex enqueued kb=%s scope=%s doc=%s task=%s failed=%d",
        kb_id,
        scope,
        doc_id,
        task_id,
        failed_count,
    )
    if scope == REINDEX_SCOPE_ALL:
        count = int(kb["document_count"] or 0)
    elif scope == REINDEX_SCOPE_DOC:
        count = 1
    else:
        count = max(failed_count, 0)
    return {
        "status": kb_status.STATUS_INDEXING,
        "enqueued": True,
        "scope": scope,
        # 本次实际会重跑的文档数（all = 全部，failed = 失败数，doc = 1）
        "count": count,
        "not_ready": not_ready,
        "task_id": task_id,
        "provider": kb["provider"],
        **({"doc_id": doc_id} if scope == REINDEX_SCOPE_DOC else {}),
    }


async def query_knowledge_base(
    *, kb_id: str, user_id: str, query: str, tenant_id: int = 0, top_k: int = 5
) -> dict[str, Any]:
    """在知识库内提问，返回答案与引用。"""
    if not query or not query.strip():
        raise HTTPException(status_code=400, detail="query must not be empty")

    pool = get_pool()
    kb = await pool.fetchrow(
        "SELECT id, user_id, visibility, tenant_id, provider FROM knowledge_bases WHERE id = $1",
        kb_id,
    )
    if kb is None:
        raise HTTPException(status_code=404, detail="knowledge base not found")
    _require_kb_access(kb, user_id, tenant_id, action="query")
    # 读操作也要校验 provider 一致：否则在错误的索引上"检索成功但零命中"
    await _assert_provider_matches(user_id=str(user_id), kb_provider=str(kb["provider"]))

    try:
        result, provider_name = await answer_question(
            kb_id=kb_id,
            user_id=user_id,
            question=query.strip(),
            # H77：调用者身份显式传入（此处调用者即库主本人，仍要走同一条授权判据）。
            caller_user_id=str(user_id),
            caller_tenant_id=int(tenant_id or 0),
        )
    except ProviderUnavailableError as exc:
        raise HTTPException(status_code=503, detail=str(exc)) from exc
    except KnowledgeError as exc:
        raise HTTPException(status_code=502, detail=str(exc)) from exc

    return {
        "provider": provider_name,
        "answer": result.answer,
        "citations": [
            {
                "doc_name": c.doc_name,
                "page": c.page,
                "block_id": c.block_id,
                "snippet": c.snippet,
                # 可定位坐标（P1-1）：前端据此生成 /knowledge/:kbId?doc=:docId
                "doc_id": c.doc_id,
                "kb_id": c.kb_id or kb_id,
            }
            for c in result.citations
        ],
    }


async def preview_document(
    kb_id: str,
    doc_id: str,
    user_id: str,
    tenant_id: int = 0,
    *,
    offset: int | None = None,
    limit: int | None = None,
) -> dict[str, Any]:
    """文档预览：文本类返回**一页**内容；二进制返回元信息并提示下载/引用。

    分页（G17）：``offset`` 是字符偏移，``limit`` 是本页字符数，两者都可选。

    修前会怎样：只有"一次拿整块 content"，且引擎侧硬截在 ``_PREVIEW_CHARS`` —— 第 10000
    个字符之后的内容用户永远读不到；响应里也没有 ``eof`` / ``next_offset``，前端连
    "还有没有下一页"都判断不了（只能拿"长度正好 10000"当截断证据，短文档恰好 10000 字符时
    还会误报）。

    向后兼容：**两个参数都不传**时仍走旧路径 —— 只提取前 ``_PREVIEW_CHARS`` 字符，
    ``content`` / ``preview_truncated`` 与旧版逐字节一致；``offset`` / ``next_offset`` /
    ``eof`` / ``total_chars`` 只是附带的新增字段。
    """
    pool = get_pool()
    kb = await pool.fetchrow(
        "SELECT id, user_id, visibility, tenant_id FROM knowledge_bases WHERE id = $1", kb_id
    )
    if kb is None:
        raise HTTPException(status_code=404, detail="knowledge base not found")
    _require_kb_access(kb, user_id, tenant_id, action="preview")

    row = await pool.fetchrow(
        """SELECT id, knowledge_base_id, name, file_type, file_size_bytes, page_count, status,
                  pageindex_doc_id, error_message, metadata, storage_key, created_at, updated_at
             FROM knowledge_documents WHERE id = $1 AND knowledge_base_id = $2""",
        doc_id,
        kb_id,
    )
    if row is None:
        raise HTTPException(status_code=404, detail="document not found")

    doc = _serialize_doc(row)
    doc["content"] = ""
    doc["preview_note"] = ""
    doc["preview_truncated"] = False
    # 分页字段先落"没有内容"的默认值：云端文档 / 读取失败时前端据此就知道没有下一页，
    # 不会渲染出一个点了没反应的"加载更多"。
    doc["offset"] = 0
    doc["next_offset"] = 0
    doc["eof"] = True
    doc["total_chars"] = 0
    suffix = f".{(row['file_type'] or '').lower().lstrip('.')}"
    if not row["storage_key"]:
        # 云端索引的文档只有元信息，原文不在本机对象存储里
        doc["preview_note"] = "该文档没有本机原文副本，无法内联预览。"
        return {"data": doc}

    try:
        import asyncio

        raw = await asyncio.to_thread(blob.get_blob_store().get, str(row["storage_key"]))
    except Exception as exc:  # noqa: BLE001 — 预览失败不该 500
        logger.warning("knowledge preview: read failed doc=%s: %s", doc_id, exc)
        doc["preview_note"] = f"读取原文失败：{exc}"
        return {"data": doc}

    # 分页模式要能读到第 10000 个字符之后，所以提取窗口必须放大；旧路径保持 `_PREVIEW_CHARS`
    # 不变（否则"不传参数时行为不变"这条就破了：PDF 会从"读前一页"变成"读整本书"）。
    paged = offset is not None or limit is not None
    hard_cap = _PREVIEW_MAX_CHARS if paged else _PREVIEW_CHARS
    text, note = await asyncio.to_thread(_preview_text, suffix, raw, hard_cap)
    doc["preview_note"] = note
    doc.update(_preview_window(text, offset, limit, hard_cap=hard_cap))
    return {"data": doc}


def _preview_window(
    text: str, offset: int | None, limit: int | None, *, hard_cap: int
) -> dict[str, Any]:
    """把全文切成"这一页"，并给出分页游标。

    约定（前端按这些约定实现"加载更多"）：

    - ``offset``：本页起点，已夹进 ``[0, total_chars]``；
    - ``next_offset``：本页末尾，也就是下一页的起点；
    - ``eof``：没有下一页了。**空页一律算 eof** —— 包括"offset 越界"和"翻到硬上限"两种：
      非空页判断会让前端拿着一个永远返回空串的 offset 一直点下去。
    - ``preview_truncated``：全文本身被硬上限截掉了（还有内容，但这次不给）。
    """
    total = len(text)
    if offset is None and limit is None:
        # 旧路径：一次拿走整个窗口。口径与分页路径**共用同一套判定**，不另写一份，
        # 否则"不传参数"与"offset=0&limit=10000"会悄悄给出不同答案。
        start = 0
        size = hard_cap
    else:
        start = 0 if offset is None else max(0, int(offset))
        size = (
            _PREVIEW_PAGE_LIMIT
            if limit is None
            else max(1, min(int(limit), _PREVIEW_PAGE_LIMIT))
        )

    start = min(start, total)
    end = min(start + size, total)
    content = text[start:end]
    at_cap = total >= hard_cap
    eof = not content or (end >= total and not at_cap)
    return {
        "content": content,
        "offset": start,
        "next_offset": end,
        "eof": eof,
        "total_chars": total,
        "preview_truncated": at_cap,
    }


def _preview_text(
    suffix: str, raw: bytes, max_chars: int = _PREVIEW_CHARS
) -> tuple[str, str]:
    """把原文变成可内联的文本，返回 `(content, note)`。

    自托管模式**只接受 PDF**（见 `RemoteProvider.supports`），而此前的预览只认
    纯文本后缀 —— 能上传的类型恰好是唯一不能预览的类型，用户看到的是
    "上传成功、索引成功、预览空白"。所以 PDF 必须走文本提取。

    提取失败时返回**可读的原因**而不是空串：空内容会被界面渲染成
    "文档可能还在处理"，把"扫描件无文本层"与"服务坏了"混成同一句话。

    ``max_chars`` 是提取窗口：默认 ``_PREVIEW_CHARS``（旧行为）；分页路径传更大的值，
    否则"往后翻"翻出来的还是同一段前 10000 字符。
    """
    if suffix in _TEXT_PREVIEW_SUFFIXES:
        return raw[: max_chars * 4].decode("utf-8", errors="replace")[:max_chars], ""

    if suffix != ".pdf":
        return "", f"该文件类型（{suffix.lstrip('.') or '未知'}）暂不支持文本预览，可下载查看。"

    try:
        from app.media.pdf_text import extract_text as extract_pdf_text

        text = extract_pdf_text(raw, max_chars=max_chars)
    except Exception as exc:  # noqa: BLE001 — 解析失败按"提取不出"处理
        logger.warning("knowledge preview: pdf extract failed: %s", exc)
        return "", f"PDF 文本提取失败：{exc}"

    if not text.strip():
        return "", "PDF 未提取到文本（可能是扫描件，需要 OCR 才能预览）。"
    return text, ""


async def admin_list_knowledge_bases() -> dict[str, Any]:
    """管理员视角：全部公开知识库。"""
    try:
        pool = get_pool()
    except RuntimeError:
        return {"knowledge_bases": [], "count": 0}

    rows = await pool.fetch(
        f"""SELECT {_KB_COLUMNS}
             FROM knowledge_bases
            WHERE visibility = 'public'
            ORDER BY created_at DESC""",
    )
    kbs = [_serialize_kb(row) for row in rows]
    return {"knowledge_bases": kbs, "count": len(kbs)}


# ── User settings ──


async def get_user_settings(user_id: str) -> dict[str, Any]:
    """用户知识库设置（不回传 key 明文，只给"是否已配置"+指纹）。

    ``provider`` 是**实际生效**的值（未选择时回落到内置自托管），``provider_selected``
    区分"默认"与"已选定"，``service_url`` 让用户在报错时能直接对照自己连的是哪个地址。
    """
    stored = await settings_store.load(user_id)
    system_health = registry.selfhosted_health()
    effective = settings_store.effective_provider_name(stored)
    service_url = settings_store.builtin_service_url()
    return {
        "provider": effective,
        "provider_selected": bool(stored and stored.provider),
        "default_provider": settings_store.default_provider(),
        "status": stored.status if stored else STATUS_DISABLED,
        "error_message": stored.error_message if stored else "",
        "cloud_key_configured": bool(stored and stored.cloud_api_key),
        "service_url": service_url,
        "service_ready": system_health.ok,
        "providers": [
            {
                "name": "selfhosted",
                "label": "自托管（PageIndex local）",
                "available": system_health.ok,
                "status": system_health.status,
                "detail": system_health.detail,
            },
            {
                "name": "cloud",
                "label": "PageIndex Cloud",
                "available": bool(stored and stored.cloud_api_key),
                "status": stored.status if stored and stored.provider == "cloud" else STATUS_DISABLED,
                "detail": "",
            },
        ],
    }


async def put_user_settings(
    *, user_id: str, tenant_id: int, provider: str, cloud_api_key: str | None
) -> dict[str, Any]:
    """保存 provider 选择（Cloud 时同时落密文）。"""
    if not is_known_provider(provider):
        raise HTTPException(
            status_code=400, detail=f"provider must be one of {KNOWN_PROVIDERS}"
        )
    # 已有知识库不允许随意切换 provider：库的索引在旧 provider 侧，切了就是"查不到"
    pool = get_pool()
    mismatched = await pool.fetchval(
        "SELECT COUNT(*) FROM knowledge_bases WHERE user_id = $1 AND provider <> $2",
        user_id,
        provider,
    )
    if mismatched:
        raise HTTPException(
            status_code=409,
            detail=f"还有 {mismatched} 个知识库使用其它 provider，请先删除或重建后再切换",
        )
    try:
        saved = await settings_store.save(
            user_id=user_id, tenant_id=tenant_id, provider=provider, cloud_api_key=cloud_api_key
        )
    except ProviderUnavailableError as exc:
        raise HTTPException(status_code=503, detail=str(exc)) from exc
    except KnowledgeError as exc:
        raise HTTPException(status_code=400, detail=str(exc)) from exc

    return {
        "provider": saved.provider,
        "status": saved.status,
        "cloud_key_configured": bool(saved.cloud_api_key),
    }


async def verify_user_settings(user_id: str) -> dict[str, Any]:
    """显式连通性探测（"测试连接"）：不放在启动路径上。"""
    provider, stored, health = await registry.resolve_for_user(user_id)
    if provider is None or stored is None:
        return {"ok": False, "status": health.status, "detail": health.detail}

    result = health
    # 探测方法名兼容：RemoteProvider 用 `probe`（async HTTP），旧实现用 `verify`（同步）。
    # 之前只找 `verify`，于是"测试连接"永远退回本地配置检查 —— 服务没起也会显示正常。
    import inspect

    probe = getattr(provider, "probe", None) or getattr(provider, "verify", None)
    if health.ok and callable(probe):
        try:
            if inspect.iscoroutinefunction(probe):
                result = await probe()
            else:
                import asyncio

                result = await asyncio.to_thread(probe)
        except Exception as exc:  # noqa: BLE001
            from app.knowledge.providers.base import HealthResult

            result = HealthResult(False, STATUS_ERROR, str(exc))
    await settings_store.update_status(
        user_id=user_id, status=result.status, error_message="" if result.ok else result.detail
    )
    return {"ok": result.ok, "status": result.status, "detail": result.detail}


# ── Routes ──


@router.get("")
async def list_kb(
    request: Request,
    user_id: str = Query("", alias="user_id"),
    tenant_id: int = Query(0, alias="tenant_id"),
) -> dict[str, Any]:
    if not user_id:
        raise HTTPException(status_code=401, detail="user_id required")
    return await list_knowledge_bases(user_id, tenant_id=tenant_id)


@router.post("")
async def create_kb(
    request: Request,
    body: KnowledgeBaseCreate,
    user_id: str = Query("", alias="user_id"),
    tenant_id: int = Query(0, alias="tenant_id"),
) -> dict[str, Any]:
    if not user_id:
        raise HTTPException(status_code=401, detail="user_id required")
    return await create_knowledge_base(
        user_id=user_id,
        tenant_id=tenant_id,
        name=body.name,
        description=body.description,
        provider=body.provider,
        visibility=body.visibility,
    )


# 注意顺序：``/settings`` 与 ``/admin/list`` 必须注册在 ``/{kb_id}`` 之前，
# 否则会被当成 kb_id 吃掉。
@router.get("/settings")
async def get_settings_route(
    request: Request, user_id: str = Query("", alias="user_id")
) -> dict[str, Any]:
    if not user_id:
        raise HTTPException(status_code=401, detail="user_id required")
    return await get_user_settings(user_id)


@router.put("/settings")
async def put_settings_route(
    request: Request,
    body: UserSettingsUpdate,
    user_id: str = Query("", alias="user_id"),
    tenant_id: int = Query(0, alias="tenant_id"),
) -> dict[str, Any]:
    if not user_id:
        raise HTTPException(status_code=401, detail="user_id required")
    return await put_user_settings(
        user_id=user_id,
        tenant_id=tenant_id,
        provider=body.provider,
        cloud_api_key=body.cloud_api_key,
    )


@router.post("/settings/verify")
async def verify_settings_route(
    request: Request, user_id: str = Query("", alias="user_id")
) -> dict[str, Any]:
    if not user_id:
        raise HTTPException(status_code=401, detail="user_id required")
    return await verify_user_settings(user_id)


@router.get("/admin/list")
async def admin_list_kb(request: Request) -> dict[str, Any]:
    role = request.headers.get("X-User-Role", "")
    if role not in ("admin", "owner"):
        raise HTTPException(status_code=403, detail="admin role required")
    return await admin_list_knowledge_bases()


@router.get("/{kb_id}")
async def get_kb(
    kb_id: str,
    request: Request,
    user_id: str = Query("", alias="user_id"),
    tenant_id: int = Query(0, alias="tenant_id"),
) -> dict[str, Any]:
    if not user_id:
        raise HTTPException(status_code=401, detail="user_id required")
    return await get_knowledge_base(kb_id, user_id, tenant_id=tenant_id)


@router.put("/{kb_id}")
async def update_kb(
    kb_id: str,
    request: Request,
    body: KnowledgeBaseUpdate,
    user_id: str = Query("", alias="user_id"),
) -> dict[str, Any]:
    if not user_id:
        raise HTTPException(status_code=401, detail="user_id required")
    return await update_knowledge_base(
        kb_id=kb_id,
        user_id=user_id,
        name=body.name,
        description=body.description,
        visibility=body.visibility,
        index_model=body.index_model,
        chat_model=body.chat_model,
    )


@router.delete("/{kb_id}")
async def delete_kb(
    kb_id: str,
    request: Request,
    user_id: str = Query("", alias="user_id"),
) -> dict[str, Any]:
    if not user_id:
        raise HTTPException(status_code=401, detail="user_id required")
    is_admin = request.headers.get("X-User-Role", "") in ("admin", "owner")
    return await delete_knowledge_base(kb_id, user_id, is_admin=is_admin)


@router.post("/{kb_id}/documents")
async def upload_doc(
    kb_id: str,
    request: Request,
    body: DocumentUpload,
    user_id: str = Query("", alias="user_id"),
) -> dict[str, Any]:
    if not user_id:
        raise HTTPException(status_code=401, detail="user_id required")
    payload: bytes | None = None
    if body.content:
        try:
            # validate=True：非法 base64 直接抛错，避免纯文本被静默解成垃圾字节
            payload = base64.b64decode(body.content, validate=True)
        except Exception:
            payload = body.content.encode("utf-8")
    return await upload_document(
        kb_id=kb_id,
        user_id=user_id,
        name=body.name,
        file_type=body.file_type,
        file_size_bytes=body.file_size_bytes,
        content=payload,
    )


@router.get("/{kb_id}/documents")
async def list_docs(
    kb_id: str,
    request: Request,
    user_id: str = Query("", alias="user_id"),
    tenant_id: int = Query(0, alias="tenant_id"),
) -> dict[str, Any]:
    if not user_id:
        raise HTTPException(status_code=401, detail="user_id required")
    return await list_documents(kb_id=kb_id, user_id=user_id, tenant_id=tenant_id)


@router.delete("/{kb_id}/documents")
async def delete_doc(
    kb_id: str,
    request: Request,
    user_id: str = Query("", alias="user_id"),
    doc_id: str = Query("", alias="doc_id"),
) -> dict[str, Any]:
    if not user_id:
        raise HTTPException(status_code=401, detail="user_id required")
    if not doc_id:
        raise HTTPException(status_code=400, detail="doc_id is required")
    return await delete_document(kb_id, user_id, doc_id)


@router.post("/{kb_id}/build")
async def build_kb(
    kb_id: str,
    request: Request,
    body: BuildBody | None = None,
    user_id: str = Query("", alias="user_id"),
    tenant_id: int = Query(0, alias="tenant_id"),
) -> dict[str, Any]:
    if not user_id:
        raise HTTPException(status_code=401, detail="user_id required")
    return await build_knowledge_base(
        kb_id=kb_id,
        user_id=user_id,
        tenant_id=tenant_id,
        force=bool(body and body.force),
    )


@router.post("/{kb_id}/query")
async def query_kb(
    kb_id: str,
    request: Request,
    body: KBQuery,
    user_id: str = Query("", alias="user_id"),
    tenant_id: int = Query(0, alias="tenant_id"),
) -> dict[str, Any]:
    if not user_id:
        raise HTTPException(status_code=401, detail="user_id required")
    return await query_knowledge_base(
        kb_id=kb_id,
        user_id=user_id,
        query=body.query,
        top_k=body.top_k,
        tenant_id=tenant_id,
    )


@router.get("/{kb_id}/status")
async def get_kb_status(
    kb_id: str,
    request: Request,
    user_id: str = Query("", alias="user_id"),
    tenant_id: int = Query(0, alias="tenant_id"),
) -> dict[str, Any]:
    """索引进度（只读）。与 `PUT /{kb_id}/status`（用户开关）**同路径不同方法**：
    前者读索引状态、后者写启用开关，语义本就正交（见文件头与 0006 迁移）。"""
    if not user_id:
        raise HTTPException(status_code=401, detail="user_id required")
    return await get_index_status(kb_id, user_id, tenant_id=tenant_id)


@router.get("/{kb_id}/stats")
async def get_kb_stats(
    kb_id: str,
    request: Request,
    user_id: str = Query("", alias="user_id"),
    tenant_id: int = Query(0, alias="tenant_id"),
) -> dict[str, Any]:
    """检索观测摘要（近 24h / 7d + 失败原因 Top5）。

    同时挂在 ``/v1/kb/{id}/stats`` 与 ``/v1/knowledge/{id}/stats``：后者是对外文档里
    的名字（P1-6 的需求原文），前者是本服务既有前缀。两条打到同一个 handler，
    不各写一份实现 —— 两处各写一份时，字段迟早会漂。
    """
    if not user_id:
        raise HTTPException(status_code=401, detail="user_id required")
    return await get_knowledge_stats(kb_id, user_id, tenant_id=tenant_id)


#: 对外路径别名（`GET /v1/knowledge/{kb_id}/stats`）。只注册这一个端点：
#: 其余的 kb CRUD 前缀仍是 `/v1/kb`，别名不该变成第二套 API。
public_router = APIRouter(prefix="/v1/knowledge", tags=["knowledge"])
public_router.add_api_route(
    "/{kb_id}/stats", get_kb_stats, methods=["GET"], name="get_knowledge_stats_public"
)


@router.post("/{kb_id}/reindex")
async def reindex_kb(
    kb_id: str,
    request: Request,
    body: ReindexBody | None = None,
    user_id: str = Query("", alias="user_id"),
    tenant_id: int = Query(0, alias="tenant_id"),
) -> dict[str, Any]:
    """重新提交索引（失败文档 / 全部 / 单篇），幂等且同库并发 1。"""
    if not user_id:
        raise HTTPException(status_code=401, detail="user_id required")
    return await reindex_knowledge_base(
        kb_id=kb_id,
        user_id=user_id,
        tenant_id=tenant_id,
        scope=(body.scope if body else REINDEX_SCOPE_FAILED),
        doc_id=(body.doc_id if body else ""),
    )


@router.put("/{kb_id}/status")
async def set_kb_enabled(
    kb_id: str,
    body: KBEnabledUpdate,
    user_id: str = Query("", alias="user_id"),
) -> dict[str, Any]:
    """启用 / 停用知识库：`enabled` 是用户开关，与索引状态 `status` 正交。

    路径用 `/status` 而不是 `/enabled`：前端与网关两侧都按「切换这个库的状态」
    来叫，且 `/status` 不会与将来可能出现的只读 `GET .../status` 抢语义
    （只读的那条会读索引状态，是另一件事）。
    """
    if not user_id:
        raise HTTPException(status_code=401, detail="user_id required")
    return await set_knowledge_base_enabled(kb_id, user_id, body.enabled)


@router.get("/{kb_id}/documents/{doc_id}/preview")
async def preview_doc(
    kb_id: str,
    doc_id: str,
    request: Request,
    user_id: str = Query("", alias="user_id"),
    tenant_id: int = Query(0, alias="tenant_id"),
    # G17：可选分页。**两个都缺省**时与旧版逐字节一致（老前端不加参数即可照旧工作）。
    offset: int | None = Query(None, ge=0, description="字符偏移（0 起）"),
    limit: int | None = Query(None, ge=1, description="本页字符数上限"),
) -> dict[str, Any]:
    if not user_id:
        raise HTTPException(status_code=401, detail="user_id required")
    return await preview_document(
        kb_id, doc_id, user_id, tenant_id=tenant_id, offset=offset, limit=limit
    )
