"""background_jobs 持久化访问（BG-4）。

为什么在引擎侧：后台作业由 worker 执行并写终态，结果与状态都在这里产生；Redis 继续
承担实时索引、热缓存与 kill 标志（24h TTL），PostgreSQL 是跨重启/长期查询的来源。
所有写入都是 best-effort：DB 不可用或未迁移时只记日志，不能反过来阻塞/破坏作业执行；
查询则优先热缓存、缺失时回查此表。
"""

from __future__ import annotations

import asyncio
import logging
from typing import Any

logger = logging.getLogger(__name__)

TERMINAL_STATUSES = ("completed", "failed", "cancelled", "blocked", "discarded", "deferred")
_TERMINAL_SQL = "('completed','failed','cancelled','blocked','discarded','deferred')"
_PREVIEW_CHARS = 4096


def _get_pool() -> Any:
    from app.db import get_pool

    return get_pool()


def _as_int(value: Any, default: int = 0) -> int:
    try:
        return int(value)
    except (TypeError, ValueError):
        return default


def _ts(value: Any) -> str:
    if value is None:
        return ""
    if hasattr(value, "timestamp"):
        try:
            return str(value.timestamp())
        except Exception:  # noqa: BLE001
            return str(value)
    return str(value)


def _row_get(row: Any, key: str, default: Any = None) -> Any:
    try:
        value = row[key]
    except (KeyError, IndexError, TypeError):
        return default
    return default if value is None else value


def _row_to_job(row: Any, *, preview: bool) -> dict[str, Any]:
    exit_code = _row_get(row, "exit_code")
    created_at = _ts(_row_get(row, "created_at"))
    updated_at = _ts(_row_get(row, "updated_at")) or created_at
    output = str(_row_get(row, "output", "") or "")
    job: dict[str, Any] = {
        "job_id": str(_row_get(row, "job_id", "")),
        "command": str(_row_get(row, "command", "") or ""),
        "status": str(_row_get(row, "status", "running") or "running"),
        "exit_code": exit_code,
        "created_at": created_at,
        "updated_at": updated_at,
        "output": output,
        "output_truncated": bool(_row_get(row, "output_truncated", False)),
        "session_id": str(_row_get(row, "session_id", "") or ""),
    }
    if preview:
        stored_truncated = bool(job["output_truncated"])
        job["output"] = output[:_PREVIEW_CHARS]
        job["output_truncated"] = stored_truncated or len(output) > _PREVIEW_CHARS
    error = str(_row_get(row, "error", "") or "")
    if error:
        job["error"] = error
    return job


async def upsert_job(
        *,
        job_id: str,
        status: str,
        command: str | None = None,
        session_id: str | None = None,
        user_id: str | None = None,
        tenant_id: Any = None,
        exit_code: int | None = None,
        output: str | None = None,
        output_truncated: bool | None = None,
        error: str | None = None,
) -> None:
    """插入或推进一条作业历史；只覆盖调用方实际带来的字段。"""
    pool = _get_pool()
    terminal = status in TERMINAL_STATUSES
    await pool.execute(
        f"""
        INSERT INTO background_jobs
            (job_id, tenant_id, session_id, user_id, command, status, exit_code,
             output, output_truncated, error, finished_at)
        VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10,
                CASE WHEN $6 IN {_TERMINAL_SQL} THEN NOW() ELSE NULL END)
        ON CONFLICT (job_id) DO UPDATE SET
            tenant_id = CASE
                WHEN EXCLUDED.tenant_id <> 0 THEN EXCLUDED.tenant_id
                ELSE background_jobs.tenant_id
            END,
            session_id = CASE
                WHEN EXCLUDED.session_id <> '' THEN EXCLUDED.session_id
                ELSE background_jobs.session_id
            END,
            user_id = CASE
                WHEN EXCLUDED.user_id <> '' THEN EXCLUDED.user_id
                ELSE background_jobs.user_id
            END,
            command = CASE
                WHEN EXCLUDED.command <> '' THEN EXCLUDED.command
                ELSE background_jobs.command
            END,
            status = EXCLUDED.status,
            exit_code = COALESCE(EXCLUDED.exit_code, background_jobs.exit_code),
            output = CASE
                WHEN EXCLUDED.status IN {_TERMINAL_SQL} THEN EXCLUDED.output
                WHEN EXCLUDED.output <> '' THEN EXCLUDED.output
                ELSE background_jobs.output
            END,
            output_truncated = CASE
                WHEN EXCLUDED.status IN {_TERMINAL_SQL} THEN EXCLUDED.output_truncated
                ELSE background_jobs.output_truncated OR EXCLUDED.output_truncated
            END,
            error = CASE
                WHEN EXCLUDED.error <> '' THEN EXCLUDED.error
                ELSE background_jobs.error
            END,
            finished_at = CASE
                WHEN EXCLUDED.status IN {_TERMINAL_SQL}
                    THEN COALESCE(background_jobs.finished_at, NOW())
                ELSE background_jobs.finished_at
            END,
            updated_at = NOW()
        """,
        job_id,
        _as_int(tenant_id, 0),
        session_id or "",
        user_id or "",
        command or "",
        status,
        exit_code,
        output or "",
        bool(output_truncated) if output_truncated is not None else terminal,
        error or "",
    )


async def fetch_job(job_id: str) -> dict[str, Any] | None:
    """按 job_id 读取完整记录（含完整输出）；不存在返回 None。"""
    pool = _get_pool()
    row = await pool.fetchrow(
        """
        SELECT job_id,
               tenant_id,
               session_id,
               user_id,
               command,
               status,
               exit_code, output, output_truncated, error, created_at, updated_at, finished_at
        FROM background_jobs
        WHERE job_id = $1
        """,
        job_id,
    )
    return _row_to_job(row, preview=False) if row else None


async def find_job(job_id: str) -> dict[str, Any] | None:
    """只读归属与状态（不取输出大字段），供 kill / 鉴权查询使用。"""
    pool = _get_pool()
    row = await pool.fetchrow(
        """
        SELECT job_id, session_id, status, exit_code, updated_at, finished_at
        FROM background_jobs
        WHERE job_id = $1
        """,
        job_id,
    )
    if not row:
        return None
    return {
        "job_id": str(_row_get(row, "job_id", "")),
        "session_id": str(_row_get(row, "session_id", "") or ""),
        "status": str(_row_get(row, "status", "running") or "running"),
        "exit_code": _row_get(row, "exit_code"),
    }


async def list_jobs(session_id: str, limit: int = 20) -> list[dict[str, Any]]:
    """按会话列历史摘要（输出截 4KB），最新在前。"""
    pool = _get_pool()
    rows = await pool.fetch(
        """
        SELECT job_id,
               command,
               status,
               exit_code, LEFT (output,
               $3) AS output, (output_truncated OR length (output) >
               $3) AS output_truncated, error, created_at, updated_at, finished_at
        FROM background_jobs
        WHERE session_id = $1
        ORDER BY created_at DESC
            LIMIT $2
        """,
        session_id,
        max(1, int(limit)),
        _PREVIEW_CHARS,
    )
    return [_row_to_job(row, preview=True) for row in (rows or [])]


def _log_failure(action: str, exc: Exception) -> None:
    text = str(exc)
    if "not initialized" in text or "not configured" in text:
        logger.debug("background_jobs %s skipped: %s", action, exc)
        return
    logger.warning("background_jobs %s failed: %s", action, exc)


async def safe_upsert(**fields: Any) -> None:
    """工具运行路径调用：DB 故障不抛出，不阻塞作业执行。"""
    try:
        await asyncio.wait_for(upsert_job(**fields), timeout=3.0)
    except Exception as exc:  # noqa: BLE001
        _log_failure("persist", exc)


async def safe_fetch(job_id: str) -> dict[str, Any] | None:
    try:
        return await asyncio.wait_for(fetch_job(job_id), timeout=3.0)
    except Exception as exc:  # noqa: BLE001
        _log_failure("fetch", exc)
        return None


async def safe_find(job_id: str) -> dict[str, Any] | None:
    try:
        return await asyncio.wait_for(find_job(job_id), timeout=3.0)
    except Exception as exc:  # noqa: BLE001
        _log_failure("find", exc)
        return None


async def safe_list(session_id: str, limit: int = 20) -> list[dict[str, Any]]:
    try:
        return await asyncio.wait_for(list_jobs(session_id, limit), timeout=3.0)
    except Exception as exc:  # noqa: BLE001
        _log_failure("list", exc)
        return []
