"""保留期清理的内部端点（`POST /v1/internal/retention/gc`，`X-Internal-Token` 保护）。

## 为什么在引擎侧

网关的定时 retention 任务（`internal/api/retention.go`）负责 PG 里的业务表；但有两样
只有引擎能删：

1. **知识库文档的原文 blob**：行在 ``knowledge_documents``，对象在 blob store
   （``app.knowledge.blob``）。``BlobStore`` 没有枚举接口，所以按行里的 ``storage_key``
   逐个删，不能自行扫桶。
2. **日志**：6 份 JSONL 审计流（exec / approval / hooks / plugin / isolation / takeover）
   与 crash/exit ``.log`` 都在引擎的 ``log_dir`` 下（``app.paths.log_dir`` /
   ``app.crash_forensics.crash_log_dir``），网关不知道这个目录在哪。

鉴权：``_verify_gateway_key``（与 ``/v1/internal/checkpoints/gc`` 同款）。网关只在
后台清理轮次调用本端点 —— 绝不能直接暴露给浏览器。

## 口径（与现有 GC 一致）

- **只按时间**：``knowledge_documents.created_at`` 早于 ``now - knowledge_days``；
  日志 JSONL 按行内 ``ts``（UTC 带时区标记）判断，crash/exit ``.log`` 按 mtime 判断。
  恰好等于边界不算过期（严格 ``<``）。JSONL 行没有/无法解析 ``ts``、或时间没有
  时区标记时**保留**（不猜它的含义）。非 JSON 行同样保留。
- **dry_run 只统计**：不删行、不删 blob、不改写/删除任何文件（默认 ``dry_run=true``）。
- **读不到数据库就不删**：知识库查询失败（或读不到对象存储）时返回 503，且本轮
  **不删任何东西**（包括日志）—— 运维看到 503 时不应有半截删除已发生。
- 删除顺序与业务删除一致（``knowledge.delete_document``）：先记录 provider 侧
  索引文档（尽力而为，失败只告警），再删 blob（失败只告警），最后删行。
  知识库按批删除，达到批次上限标 ``truncated``，下一轮继续。

## 时间列口径

``knowledge_documents.created_at`` 是 naive ``timestamp``，引擎写入方（``_now_naive``）
一律写 **UTC naive**；所以 SQL 用 naive UTC cutoff 直接比较，不经会话时区转换。
"""

from __future__ import annotations

import asyncio
import json
import logging
import os
import tempfile
from datetime import UTC, datetime, timedelta
from pathlib import Path
from typing import Any

from fastapi import APIRouter, HTTPException, Request
from pydantic import BaseModel, Field

from app.api.internal_auth import _verify_gateway_key
from app.db import get_pool
from app.knowledge.blob import get_blob_store

logger = logging.getLogger(__name__)

router = APIRouter(prefix="/v1/internal/retention", tags=["internal"])

#: 知识库清理每批删多少行 / 一轮最多删多少批（与网关的批处理口径同形）。
KNOWLEDGE_GC_BATCH_LIMIT = 1000
KNOWLEDGE_GC_MAX_BATCHES = 200

#: 引擎 ``log_dir`` 下的审计 JSONL 流（名字分别来自各写入方模块的常量；集中列在
#: 这里是为了让清理端点是唯一知道"有哪些审计流"的地方，写入方仍各自持有自己的名）。
_AUDIT_JSONL_FILES = (
    "exec_audit.jsonl",  # app/tools/exec_audit.py: EXEC_AUDIT_FILENAME
    "approval_audit.jsonl",  # app/agent/approval_audit.py: APPROVAL_AUDIT_FILENAME
    "hooks_audit.jsonl",  # app/hooks/audit.py: HOOK_AUDIT_FILENAME
    "plugin_audit.jsonl",  # app/plugins/audit.py: PLUGIN_AUDIT_FILENAME
    "isolation_audit.jsonl",  # app/isolation/__init__.py
    "takeover_audit.jsonl",  # app/queue/takeover_job.py: AUDIT_FILE
)

#: crash/exit 日志（整文件按 mtime 删；见 app/crash_forensics.py）。
_CRASH_LOG_PATTERNS = (
    "engine-crash-*.log",
    "engine-faulthandler.log",
    "engine-exit.log",
)

_SELECT_EXPIRED_DOCS_SQL = """
                           SELECT d.id::text AS id, COALESCE(d.storage_key, '') AS storage_key,
                                  COALESCE(d.pageindex_doc_id, '')  AS pageindex_doc_id,
                                  COALESCE(d.knowledge_base_id, '') AS knowledge_base_id,
                                  k.id::text AS kb_id, k.tenant_id AS kb_tenant_id,
                                  k.user_id                         AS kb_user_id,
                                  k.index_ref                       AS kb_index_ref
                           FROM knowledge_documents d
                                    LEFT JOIN knowledge_bases k ON k.id = d.knowledge_base_id
                           WHERE d.created_at < $1
                           ORDER BY d.created_at
                               LIMIT $2 \
                           """

_COUNT_EXPIRED_DOCS_SQL = "SELECT COUNT(*) FROM knowledge_documents WHERE created_at < $1"

_DELETE_DOCS_SQL = "DELETE FROM knowledge_documents WHERE id = ANY($1::text[])"


class RetentionGcRequest(BaseModel):
    knowledge_days: int = Field(365, ge=1, le=3650, description="知识库文档保留期（天）")
    log_days: int = Field(30, ge=1, le=3650, description="日志保留期（天）")
    dry_run: bool = Field(True, description="默认只统计，不删任何东西")


def _utc_cutoff(days: int, now: datetime | None) -> datetime:
    """返回 UTC aware cutoff（日志侧比较用）。"""
    current = now or datetime.now(UTC)
    if current.tzinfo is None:
        current = current.replace(tzinfo=UTC)
    return current.astimezone(UTC) - timedelta(days=days)


def _rows_affected(status: Any, fallback: int) -> int:
    """从 asyncpg ``execute`` 的 ``DELETE n`` 状态串取行数；解析不了用本批长度。"""
    try:
        return int(str(status).split()[-1])
    except (ValueError, IndexError):
        return fallback


async def _delete_provider_docs(docs: list[dict[str, Any]]) -> None:
    """尽力删除 provider 侧索引文档（与 ``knowledge.delete_document`` 同口径：失败只告警）。

    不做这一删的话，过期文档的行/blob 没了，但索引服务里仍留着可被检索到的原文。
    provider 解析依赖每个库的凭据与外部网络，所以按 ``(user_id, index_ref)`` 缓存，
    并且任何失败都只记警告、不阻断本批的行与 blob 删除。
    """
    if not any(str(d.get("pageindex_doc_id") or "") for d in docs):
        return
    try:
        from app.api.knowledge import _context_for
        from app.knowledge.providers import registry
    except Exception as exc:  # noqa: BLE001 — 尽力而为
        logger.warning("retention gc: provider delete unavailable: %s", exc)
        return

    cache: dict[tuple[str, str], tuple[Any, Any]] = {}
    for doc in docs:
        pid = str(doc.get("pageindex_doc_id") or "")
        kb_id = doc.get("kb_id")
        if not pid or not kb_id:
            continue
        user_id = str(doc.get("kb_user_id") or "")
        index_ref = str(doc.get("kb_index_ref") or "")
        key = (user_id, index_ref)
        if key not in cache:
            try:
                provider, _st, health = await registry.resolve_for_user(
                    user_id, folder_id=index_ref
                )
            except Exception as exc:  # noqa: BLE001 — 与业务删除同一条取舍
                logger.warning("retention gc: provider resolve failed user=%s: %s", user_id, exc)
                provider, health = None, None
            cache[key] = (provider, health)
        provider, health = cache[key]
        if provider is None or not getattr(health, "ok", False):
            continue
        try:
            await provider.delete_document(
                _context_for(
                    {
                        "id": kb_id,
                        "tenant_id": doc.get("kb_tenant_id"),
                        "user_id": user_id,
                        "index_ref": index_ref,
                    }
                ),
                pageindex_doc_id=pid,
            )
        except Exception as exc:  # noqa: BLE001 — 行与 blob 仍要删
            logger.warning("retention gc: provider delete failed doc=%s: %s", doc.get("id"), exc)


async def _gc_knowledge(
        days: int, dry_run: bool, *, now: datetime | None = None
) -> tuple[dict[str, Any], bool]:
    """清理过期的知识库文档行 + blob。

    返回 ``(stats, aborted)``：``aborted=True`` 表示本轮在删任何东西之前就中止了
    （调用方应返回 503）。非中止的失败写进 ``stats["error"]``，已删部分如实计数。
    """
    stats: dict[str, Any] = {
        "retention_days": days,
        "dry_run": dry_run,
        "matched": 0,
        "deleted": 0,
        "blobs_deleted": 0,
        "batches": 0,
        "truncated": False,
    }
    try:
        pool = get_pool()
    except Exception as exc:  # noqa: BLE001 — 未初始化 / 已关闭
        stats["error"] = f"数据库不可用: {exc}"
        return stats, True

    # created_at 是 UTC naive（见模块头），cutoff 也取 naive UTC。
    cutoff = _utc_cutoff(days, now).replace(tzinfo=None)

    if dry_run:
        try:
            stats["matched"] = int(await pool.fetchval(_COUNT_EXPIRED_DOCS_SQL, cutoff) or 0)
        except Exception as exc:  # noqa: BLE001
            stats["error"] = f"数据库不可用: {exc}"
            return stats, True
        return stats, False

    # 对象存储拿不到时拒绝删行：只删库会留下无法再定位的孤儿 blob。
    try:
        store = get_blob_store()
    except Exception as exc:  # noqa: BLE001
        stats["error"] = f"blob store 不可用，拒绝删除知识库文档: {exc}"
        return stats, True

    for _ in range(KNOWLEDGE_GC_MAX_BATCHES):
        try:
            rows = await pool.fetch(_SELECT_EXPIRED_DOCS_SQL, cutoff, KNOWLEDGE_GC_BATCH_LIMIT)
        except Exception as exc:  # noqa: BLE001
            if stats["deleted"] == 0:
                stats["error"] = f"数据库不可用: {exc}"
                return stats, True
            stats["error"] = f"读取过期知识库文档失败: {exc}"
            return stats, False
        if not rows:
            break
        docs = [dict(row) for row in rows]
        stats["batches"] += 1
        stats["matched"] += len(docs)

        await _delete_provider_docs(docs)

        for doc in docs:
            key = str(doc.get("storage_key") or "")
            if not key:
                continue
            try:
                store.delete(key)
                stats["blobs_deleted"] += 1
            except Exception as exc:  # noqa: BLE001 — 与业务删除同口径：失败只告警
                logger.warning(
                    "retention gc: blob delete failed doc=%s key=%s: %s",
                    doc.get("id"),
                    key,
                    exc,
                )

        ids = [str(doc["id"]) for doc in docs]
        try:
            status = await pool.execute(_DELETE_DOCS_SQL, ids)
        except Exception as exc:  # noqa: BLE001
            stats["error"] = f"删除过期知识库文档失败: {exc}"
            return stats, False
        stats["deleted"] += _rows_affected(status, len(ids))
        if len(docs) < KNOWLEDGE_GC_BATCH_LIMIT:
            break
    else:
        # 每批都满额且没 break：可能还有过期行，下一轮继续。
        stats["truncated"] = True

    return stats, False


def _parse_audit_ts(value: Any) -> datetime | None:
    """解析审计行里的 ``ts``，返回 UTC aware datetime；无法确定时返回 ``None``。

    只接受带时区标记的 ISO-8601（``utc_timestamp()`` 写的是 ``...Z``）。没有时区
    标记的时间无法与 UTC cutoff 可靠比较，返回 ``None`` 让调用方保留该行。
    """
    if not isinstance(value, str):
        return None
    text = value.strip()
    if not text:
        return None
    if text.endswith("Z"):
        text = text[:-1] + "+00:00"
    try:
        parsed = datetime.fromisoformat(text)
    except ValueError:
        return None
    if parsed.tzinfo is None:
        return None
    return parsed.astimezone(UTC)


def _is_expired_audit_line(line: str, cutoff: datetime) -> bool:
    raw = line.strip()
    if not raw:
        return False
    try:
        obj = json.loads(raw)
    except (ValueError, TypeError):
        return False
    if not isinstance(obj, dict):
        return False
    ts = _parse_audit_ts(obj.get("ts"))
    return ts is not None and ts < cutoff


def _prune_audit_jsonl(path: Path, cutoff: datetime, dry_run: bool) -> dict[str, int]:
    """过滤一份 JSONL 审计流中 ``ts < cutoff`` 的行（原子替换；没有过期行不改文件）。"""
    if dry_run:
        matched = 0
        with path.open("r", encoding="utf-8", errors="replace") as fh:
            for line in fh:
                if _is_expired_audit_line(line, cutoff):
                    matched += 1
        return {"matched": matched, "removed": 0, "freed": 0}

    old_size = path.stat().st_size
    fd, tmp_name = tempfile.mkstemp(prefix=".retention-", suffix=".tmp", dir=str(path.parent))
    matched = 0
    try:
        with os.fdopen(fd, "w", encoding="utf-8", newline="") as out:
            with path.open("r", encoding="utf-8", errors="replace") as fh:
                for line in fh:
                    if _is_expired_audit_line(line, cutoff):
                        matched += 1
                        continue
                    out.write(line)
        if matched:
            new_size = os.path.getsize(tmp_name)
            os.replace(tmp_name, path)
            tmp_name = ""
            freed = max(0, old_size - new_size)
            return {"matched": matched, "removed": matched, "freed": freed}
        os.unlink(tmp_name)
        tmp_name = ""
        return {"matched": 0, "removed": 0, "freed": 0}
    except Exception:
        if tmp_name:
            try:
                os.unlink(tmp_name)
            except OSError:  # pragma: no cover - 清理临时文件失败只能放弃
                pass
        raise


def _log_dirs() -> list[Path]:
    """审计 JSONL 与 crash/exit 日志所在目录（去重、绝对路径）。"""
    from app.config import settings
    from app.paths import log_dir

    resolved: list[Path] = []

    def add(raw: Any) -> None:
        try:
            path = Path(raw).expanduser().resolve()
        except OSError:  # pragma: no cover
            return
        if path not in resolved:
            resolved.append(path)

    try:
        add(log_dir(getattr(settings, "log_dir", ""), getattr(settings, "data_dir", "")))
    except Exception as exc:  # noqa: BLE001 — 配置不可读时仍尝试 crash 目录
        logger.warning("retention gc: resolve log_dir failed: %s", exc)
    try:
        from app.crash_forensics import crash_log_dir

        add(crash_log_dir())
    except Exception as exc:  # noqa: BLE001
        logger.warning("retention gc: resolve crash_log_dir failed: %s", exc)
    return resolved


def _path_key(path: Path) -> str:
    try:
        text = str(path.resolve())
    except OSError:  # pragma: no cover
        text = str(path)
    return text.lower() if os.name == "nt" else text


def _gc_logs(
        days: int,
        dry_run: bool,
        *,
        now: datetime | None = None,
        dirs: list[Path] | None = None,
) -> dict[str, Any]:
    """清理过期日志：JSONL 审计流按行过滤，crash/exit ``.log`` 按 mtime 整文件删除。"""
    stats: dict[str, Any] = {
        "retention_days": days,
        "dry_run": dry_run,
        "files_matched": 0,
        "files_deleted": 0,
        "lines_matched": 0,
        "lines_removed": 0,
        "freed_bytes": 0,
    }
    cutoff = _utc_cutoff(days, now)
    search_dirs = [Path(d) for d in dirs] if dirs is not None else _log_dirs()
    seen: set[str] = set()

    for directory in search_dirs:
        if not directory.is_dir():
            continue
        for name in _AUDIT_JSONL_FILES:
            path = directory / name
            if not path.is_file():
                continue
            key = _path_key(path)
            if key in seen:
                continue
            seen.add(key)
            try:
                result = _prune_audit_jsonl(path, cutoff, dry_run)
            except Exception as exc:  # noqa: BLE001 — 单个文件失败不阻断其它文件
                logger.warning("retention gc: prune %s failed: %s", path, exc)
                stats["error"] = stats.get("error") or f"{name}: {exc}"
                continue
            stats["lines_matched"] += result["matched"]
            stats["lines_removed"] += result["removed"]
            stats["freed_bytes"] += result["freed"]
            if result["matched"]:
                stats["files_matched"] += 1

        for pattern in _CRASH_LOG_PATTERNS:
            for path in directory.glob(pattern):
                key = _path_key(path)
                if key in seen or not path.is_file():
                    continue
                seen.add(key)
                try:
                    st = path.stat()
                except OSError:
                    continue
                if datetime.fromtimestamp(st.st_mtime, UTC) >= cutoff:
                    continue
                stats["files_matched"] += 1
                if dry_run:
                    continue
                try:
                    path.unlink()
                except OSError as exc:
                    logger.warning("retention gc: unlink %s failed: %s", path, exc)
                    stats["error"] = stats.get("error") or f"{path.name}: {exc}"
                    continue
                stats["files_deleted"] += 1
                stats["freed_bytes"] += st.st_size

    return stats


@router.post("/gc")
async def retention_gc(body: RetentionGcRequest, request: Request) -> dict[str, Any]:
    """一轮保留期清理：知识库文档+blob、日志。dry-run 只统计。"""
    _verify_gateway_key(request)

    knowledge, aborted = await _gc_knowledge(body.knowledge_days, body.dry_run)
    if aborted:
        # 在读库失败（或读不到 blob store）时整轮中止：503 必须意味着"什么都没删"。
        raise HTTPException(
            status_code=503,
            detail=knowledge.get("error") or "retention gc aborted: database unavailable",
        )
    logs = await asyncio.to_thread(_gc_logs, body.log_days, body.dry_run)
    return {"knowledge": knowledge, "logs": logs}
