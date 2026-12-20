"""jobs — 后台任务（对应 deepseek-harness dsh-tool-jobs）

run_in_background 将命令作为 tool_job 投递到 engine:tasks 队列（跨实例消费组），
立即返回 job_id；任意引擎实例的 worker 执行（job_runner.execute_tool_job），
结果写 Redis，job_output 跨实例可查，job_kill 可靠终止子进程。

多实例语义：任务执行/结果/取消均不依赖发起实例（Redis 共享）；Redis 不可用时
降级为本进程 asyncio task（单实例语义，兼容旧行为）。
"""
from __future__ import annotations

import asyncio
import json
import logging
import time
import uuid
from typing import Any

from app.redis_keys import rkey
from app.tools.context import get_session_id
from app.tools.registry import registry

logger = logging.getLogger(__name__)

TASK_STREAM = rkey("engine:tasks")
_JOB_TTL_HOURS = 24

# 本地降级路径（Redis 不可用）用
_jobs: dict[str, asyncio.Task[Any]] = {}
_job_created_at: dict[str, float] = {}
#: 本地作业的会话/命令：Redis 不可用时 job_list 仍能按会话恢复列表。
_job_sessions: dict[str, str] = {}
_job_commands: dict[str, str] = {}
_cleanup_started = False


def index_key(session_id: str) -> str:
    """会话 → 作业索引（Redis ZSET，score=创建时间）。"""
    return rkey(f"job:index:{session_id or 'default'}")


async def _index_job(redis: Any, job_id: str, session_id: str, command: str) -> None:
    """把作业写进会话索引与 meta；失败只记日志，不影响命令执行。"""
    from app.tools.job_runner import JOB_RESULT_TTL, meta_key

    now = time.time()
    try:
        await redis.zadd(index_key(session_id), {job_id: now})
        await redis.expire(index_key(session_id), JOB_RESULT_TTL)
        await redis.hset(
            meta_key(job_id),
            mapping={
                "status": "running",
                "command": command,
                "session_id": session_id or "",
                "created_at": str(now),
                "updated_at": str(now),
            },
        )
        await redis.expire(meta_key(job_id), JOB_RESULT_TTL)
    except Exception as exc:  # noqa: BLE001
        logger.warning("tool_job index/meta write failed: %s", exc)


async def _persist_created(
    job_id: str,
    command: str,
    session_id: str,
    *,
    user_id: str | None = None,
    tenant_id: int | None = None,
) -> None:
    """作业创建时先落一条历史（best-effort）；写失败不改变作业启动结果。

    `user_id`/`tenant_id` 由调度器显式传入（请求上下文之外没有 contextvar）。
    """
    from app.tools import job_store

    if user_id is None or tenant_id is None:
        from app.tools.context import get_tenant_id, get_user_id

        if user_id is None:
            try:
                user_id = get_user_id() or ""
            except Exception:  # noqa: BLE001
                user_id = ""
        if tenant_id is None:
            try:
                tenant_id = int(get_tenant_id() or 0)
            except Exception:  # noqa: BLE001
                tenant_id = 0
    await job_store.safe_upsert(
        job_id=job_id,
        status="running",
        command=command,
        session_id=session_id,
        user_id=user_id,
        tenant_id=tenant_id,
    )


async def _get_redis() -> Any:
    from app.redis_client import get_redis

    return await get_redis()


# ── 远程（队列）路径 ─────────────────────────────────────────────

def _job_id() -> str:
    return f"job_{uuid.uuid4().hex[:10]}"


async def _enqueue_tool_job(
    job_id: str,
    command: str,
    shell_key: str,
    *,
    identity: dict[str, Any] | None = None,
) -> bool:
    """投递 tool_job 到 engine:tasks；Redis 不可用/失败返回 False（调用方降级本地执行）。"""
    # 身份随载荷一起投递：队列 worker 在**另一个任务**里执行，contextvars 不会跟过去 ——
    # 不带上就永远答不出"谁发起的这条后台命令"，而那正是 exec_audit 存在的理由。
    # 调度器（周期任务）不在请求上下文里，显式传入 identity。
    if identity is None:
        from app.tools.context import get_session_id, get_tenant_id, get_user_id

        identity = {
            "tenant_id": get_tenant_id() or "",
            "user_id": get_user_id() or "",
            "session_id": get_session_id() or "",
        }
    try:
        redis = await _get_redis()
    except Exception as exc:  # noqa: BLE001
        logger.info("tool_job redis unavailable, local fallback: %s", exc)
        redis = None
    if redis is None:
        return False
    msg = {
        "task_id": job_id,
        "task_type": "tool_job",
        "tenant_id": identity["tenant_id"],
        "payload": json.dumps(
            {"job_id": job_id, "command": command, "shell_key": shell_key, **identity},
            ensure_ascii=False,
        ),
        "created_at": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
        "retry_count": "0",
        "trace_id": "",
        "priority": "0",
        # 幂等键 = job_id:命令执行成功后重投同一 job 不再重复执行(副作用幂等);
        # 失败仍可重试(claim 只拒绝 completed)。
        "idempotency_key": f"tool_job:{job_id}",
        "deadline": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime(time.time() + 3600)),
    }
    try:
        await redis.xadd(TASK_STREAM, msg, maxlen=100000)
        # meta + 会话索引：job_output 区分 running/unknown，job_list 恢复列表。
        await _index_job(redis, job_id, shell_key, command)
        return True
    except Exception as exc:  # noqa: BLE001
        logger.warning("tool_job enqueue failed, falling back to local: %s", exc)
        return False


async def _local_run(
    job_id: str, command: str, session_id: str = ""
) -> asyncio.Task[Any]:
    """Redis 不可用时的本地降级执行（单实例语义）。"""
    from app.tools.job_runner import execute_tool_job

    task = asyncio.create_task(execute_tool_job(None, job_id, command))
    _jobs[job_id] = task
    _job_created_at[job_id] = time.monotonic()
    _job_sessions[job_id] = session_id or "default"
    _job_commands[job_id] = command
    _ensure_cleanup_started()
    return task


# ── 工具接口 ─────────────────────────────────────────────────────

async def run_in_background(command: str) -> dict[str, Any]:
    """Run *command* in the background; returns a job id.

    **no_retention 下拒绝**：结果要写 Redis（24h）并经 followup 回注会话，这两步都会把
    命令输出留存下来 —— 隐私位是请求作用域的 contextvar，队列 worker 在另一个任务里
    看不到它，旧实现因此**静默绕过**了"不落库"的合规承诺。宁可明确拒绝、让用户改前台
    执行，也不做一半（把输出写进库再声称没留存）。
    """
    if not command.strip():
        return {"error": "command is required"}
    from app.middleware.privacy_middleware import is_no_retention

    if is_no_retention():
        return {
            "error": (
                "run_in_background is unavailable in no_retention privacy mode: "
                "its output would be retained in Redis and replayed into the session. "
                "Run the command in the foreground instead."
            )
        }
    from app.tools.context import get_tenant_id, get_user_id

    return {
        "job_id": await submit_background_job(
            command,
            session_id=get_session_id() or "",
            user_id=get_user_id() or "",
            tenant_id=int(get_tenant_id() or 0),
        ),
        "status": "started",
        "note": "check with job_output(job_id)",
    }


async def submit_background_job(
    command: str,
    *,
    session_id: str = "",
    user_id: str = "",
    tenant_id: int = 0,
) -> str:
    """以显式身份投递后台任务并返回 job_id（调度器等无请求上下文的调用方使用）。"""
    job_id = _job_id()
    raw_session_id = session_id or ""
    shell_key = raw_session_id or "default"
    # PostgreSQL 长期历史从这里开始；Redis 仍负责热缓存与实时索引。
    await _persist_created(
        job_id, command, raw_session_id, user_id=user_id, tenant_id=tenant_id
    )
    identity = {
        "tenant_id": str(tenant_id or ""),
        "user_id": user_id or "",
        "session_id": raw_session_id,
    }
    ok = await _enqueue_tool_job(job_id, command, shell_key, identity=identity)
    if not ok:
        # 队列/Redis 不可达：本进程执行（与旧版一致；job_output/job_kill 走本地表）
        await _local_run(job_id, command, shell_key)
    return job_id


async def job_output(job_id: str) -> dict[str, Any]:
    """Return the background job's result if finished, or its status.

    优先读 Redis 结果/元数据（跨实例可见）；Redis 不可用回查本地降级任务。
    """
    # 1) 远程（Redis）结果
    try:
        redis = await _get_redis()
    except Exception:  # noqa: BLE001
        redis = None
    if redis is not None:
        try:
            from app.tools.job_runner import meta_key, result_key

            rv = await redis.get(result_key(job_id))
            if rv:
                try:
                    data = json.loads(rv)
                except ValueError:
                    data = {}
                return {"job_id": job_id, "status": data.get("status", "completed"),
                        "output": data.get("output", ""), "exit_code": data.get("exit_code", 0)}
            mv = await redis.hget(meta_key(job_id), "status")
            if mv in (b"running", "running"):
                return {"job_id": job_id, "status": "running"}
        except Exception as exc:  # noqa: BLE001
            logger.warning("job_output redis query failed: %s", exc)

    # 2) PostgreSQL 历史（Redis 已过期/重启或缓存未命中）
    from app.tools import job_store

    persisted = await job_store.safe_fetch(job_id)
    if persisted:
        if persisted.get("status") == "running" and persisted.get("exit_code") is None:
            return {
                "job_id": job_id,
                "status": "running",
                "command": persisted.get("command", ""),
            }
        out = {
            "job_id": job_id,
            "status": persisted.get("status", "running"),
            "output": persisted.get("output", ""),
            "exit_code": persisted.get("exit_code") if persisted.get("exit_code") is not None else 0,
            "command": persisted.get("command", ""),
            "created_at": persisted.get("created_at", ""),
            "updated_at": persisted.get("updated_at", ""),
        }
        if persisted.get("error"):
            out["error"] = persisted["error"]
        return out

    # 3) 本地降级任务
    task = _jobs.get(job_id)
    if task is None:
        return {"error": f"unknown job: {job_id}"}
    if task.done():
        # 保留到 TTL 清理：job_list / UI 需要能回看刚结束的作业；
        # 这里 pop 会让"轮询一次 job_output 后作业就从列表里消失"。
        try:
            result = task.result()
        except asyncio.CancelledError:
            return {"job_id": job_id, "status": "cancelled"}
        except Exception as e:  # noqa: BLE001
            return {"job_id": job_id, "status": "failed", "error": str(e)}
        status = result.get("status", "completed")
        if status in ("completed", "failed", "cancelled", "blocked"):
            return {"job_id": job_id, "status": status,
                    "output": result.get("output", ""), "exit_code": result.get("exit_code", 0)}
        return {"job_id": job_id, "status": status, **result}
    return {"job_id": job_id, "status": "running"}


async def job_kill(job_id: str) -> dict[str, Any]:
    """Cancel a running background job（可靠终止其子进程）。"""
    # 1) 本地降级任务：直接 cancel（execute_tool_job 捕获 CancelledError 会 kill 子进程）
    task = _jobs.get(job_id)
    if task is not None:
        if task.done():
            # 已完成的任务不能被“取消”：返回明确错误，而不是伪造一个 cancelled 终态。
            return {"error": f"job already finished: {job_id}"}
        task.cancel()
        # 同样保留到 TTL：取消后 job_list/job_output 仍应看到 cancelled 终态。
        return {"job_id": job_id, "status": "cancelled"}

    # 2) 远程任务：置 Redis kill 标志，worker watcher 轮询后 kill 子进程
    try:
        redis = await _get_redis()
    except Exception:  # noqa: BLE001
        redis = None
    if redis is not None:
        from app.tools.job_runner import JOB_KILL_TTL, kill_key, meta_key, result_key

        # 先确认这个 job 真的存在。少了这一步，任意 job_id 都会走到下面、写一个 kill 标志
        # 然后返回 "cancelled" —— 调用方（和模型）会以为取消成功了，实际只是往一个没人读的
        # key 写了 1。job 是否存在以 job:meta:{id} 为准（worker 起任务时写入，
        # 见 job_runner._write_meta）。
        try:
            if not await redis.exists(meta_key(job_id)):
                return {"error": f"unknown job: {job_id}"}
            # 终态作业再写 kill 标志只会留下一个没人读的 key；明确拒绝，避免
            # 调用方把“已经完成”误读成“刚刚取消成功”。
            if await redis.exists(result_key(job_id)):
                return {"error": f"job already finished: {job_id}"}
            meta_status = _decode(await redis.hget(meta_key(job_id), "status"))
            if meta_status in ("completed", "failed", "cancelled", "blocked", "discarded"):
                return {"error": f"job already finished: {job_id}"}
        except Exception as exc:  # noqa: BLE001 - 查不通存在性时不敢假装成功
            logger.warning("job_kill existence check failed: %s", exc)
            return {"error": f"kill failed: {exc}"}

        try:
            await redis.set(kill_key(job_id), "1", ex=JOB_KILL_TTL)
            return {"job_id": job_id, "status": "cancelled"}
        except Exception as exc:  # noqa: BLE001
            logger.warning("job_kill flag write failed: %s", exc)
            return {"error": f"kill failed: {exc}"}

    # 3) Redis 不可用/元数据已过期：回查 PostgreSQL 区分“已完成”与“已不在当前 worker”。
    from app.tools import job_store

    persisted = await job_store.safe_find(job_id)
    if persisted:
        if persisted.get("status") in job_store.TERMINAL_STATUSES:
            return {"error": f"job already finished: {job_id}"}
        return {"error": f"kill failed: job is not active: {job_id}"}
    return {"error": f"unknown job: {job_id}"}


def _decode(value: Any) -> str:
    if isinstance(value, bytes):
        return value.decode("utf-8", "replace")
    return "" if value is None else str(value)


async def job_session_id(job_id: str) -> str:
    """作业归属的会话 id；查不到返回空串（内部 API 用它做归属校验）。"""
    local = _job_sessions.get(job_id)
    if local:
        return local
    try:
        redis = await _get_redis()
    except Exception:  # noqa: BLE001
        redis = None
    if redis is not None:
        try:
            from app.tools.job_runner import meta_key

            sid = _decode(await redis.hget(meta_key(job_id), "session_id"))
            if sid:
                return sid
        except Exception as exc:  # noqa: BLE001
            logger.warning("job_session_id redis query failed: %s", exc)
    from app.tools import job_store

    persisted = await job_store.safe_find(job_id)
    return str(persisted.get("session_id") or "") if persisted else ""


async def _list_jobs(session_id: str, limit: int = 20) -> dict[str, Any]:
    """列出某会话的后台作业（最新在前）。

    优先走 Redis 索引；Redis 不可用时回退本地降级表。返回的是**摘要**：
    输出截到 4KB，避免一个 `yes` 作业把列表接口打爆；完整输出仍由 job_output 取。
    """
    limit = max(1, min(int(limit or 20), 100))
    sid = session_id or "default"
    by_id: dict[str, dict[str, Any]] = {}

    redis = None
    try:
        redis = await _get_redis()
    except Exception:  # noqa: BLE001
        redis = None
    if redis is not None:
        try:
            from app.tools.job_runner import meta_key, result_key

            ids = await redis.zrevrange(index_key(sid), 0, limit - 1)
            for raw in ids:
                job_id = _decode(raw)
                if not job_id:
                    continue
                meta = await redis.hgetall(meta_key(job_id)) or {}
                meta = {_decode(k): _decode(v) for k, v in meta.items()}
                result: dict[str, Any] = {}
                raw_result = await redis.get(result_key(job_id))
                if raw_result:
                    try:
                        parsed = json.loads(_decode(raw_result))
                        result = parsed if isinstance(parsed, dict) else {}
                    except ValueError:
                        result = {}
                output = str(result.get("output") or "")
                status = str(result.get("status") or meta.get("status") or "running")
                by_id[job_id] = {
                    "job_id": job_id,
                    "command": meta.get("command", ""),
                    "status": status,
                    "exit_code": result.get("exit_code", meta.get("exit_code")),
                    "created_at": meta.get("created_at", ""),
                    "updated_at": meta.get("updated_at", meta.get("created_at", "")),
                    "output": output[:4096],
                    "output_truncated": len(output) > 4096,
                }
        except Exception as exc:  # noqa: BLE001
            logger.warning("job_list redis query failed: %s", exc)

    # 本地降级任务（Redis 不可用时仅本进程可见，仍保留 24h 内存窗口）
    for job_id, task in list(_jobs.items()):
        if _job_sessions.get(job_id) != sid or job_id in by_id:
            continue
        status = "running"
        output = ""
        exit_code = None
        if task.done():
            try:
                result = task.result()
                status = str(result.get("status") or "completed")
                output = str(result.get("output") or "")
                exit_code = result.get("exit_code")
            except asyncio.CancelledError:
                status = "cancelled"
            except Exception as exc:  # noqa: BLE001
                status = "failed"
                output = str(exc)
        by_id[job_id] = {
            "job_id": job_id,
            "command": _job_commands.get(job_id, ""),
            "status": status,
            "exit_code": exit_code,
            "created_at": "",
            "updated_at": "",
            "output": output[:4096],
            "output_truncated": len(output) > 4096,
        }

    # PostgreSQL 长期历史：补齐 Redis 热缓存/本地降级里没有的条目；同一作业仍以热缓存为准。
    from app.tools import job_store

    persisted = await job_store.safe_list(sid, limit)
    for item in persisted:
        job_id = str(item.get("job_id") or "")
        if job_id and job_id not in by_id:
            by_id[job_id] = item

    def _sort_key(item: dict[str, Any]) -> float:
        try:
            return float(item.get("created_at") or 0)
        except (TypeError, ValueError):
            return 0.0

    jobs = sorted(by_id.values(), key=_sort_key, reverse=True)[:limit]
    return {"jobs": jobs, "count": len(jobs), "session_id": sid}


async def job_list(limit: int = 20) -> dict[str, Any]:
    """List background jobs started in the current session, newest first."""
    return await _list_jobs(get_session_id() or "default", limit)


# ── 本地降级任务的清理循环（仅本进程 _jobs；远程任务由 Redis TTL 回收）──

async def _start_cleanup_loop() -> None:
    """Periodically remove stale completed local tasks to prevent memory leaks."""
    global _cleanup_started
    if _cleanup_started:
        return
    _cleanup_started = True
    while True:
        await asyncio.sleep(3600)  # every hour
        now = time.monotonic()
        stale_ids = []
        for job_id, task in list(_jobs.items()):
            created = _job_created_at.get(job_id, now)
            age_hours = (now - created) / 3600
            if task.done() and age_hours > _JOB_TTL_HOURS:
                try:
                    task.result()
                except Exception:  # noqa: BLE001
                    pass
                stale_ids.append(job_id)
            elif not task.done() and age_hours > 48:
                task.cancel()
                stale_ids.append(job_id)
        for job_id in stale_ids:
            _jobs.pop(job_id, None)
            _job_created_at.pop(job_id, None)
            _job_sessions.pop(job_id, None)
            _job_commands.pop(job_id, None)
        if stale_ids:
            logger.info("cleaned up %d stale local background jobs", len(stale_ids))


def _ensure_cleanup_started() -> None:
    asyncio.create_task(_start_cleanup_loop())


registry.register(
    name="run_in_background",
    description="Run a command in the background and get a job id immediately. Poll with job_output, stop with job_kill.",
    parameters={
        "type": "object",
        "properties": {"command": {"type": "string"}},
        "required": ["command"],
    },
    handler=run_in_background,
)

registry.register(
    name="job_output",
    description="Fetch a background job's result (completed) or its status (running).",
    parameters={
        "type": "object",
        "properties": {"job_id": {"type": "string"}},
        "required": ["job_id"],
    },
    handler=job_output,
    # G15：只读作业缓冲；job_kill 有副作用，故不声明。
    concurrency_safe=True,
)

registry.register(
    name="job_kill",
    description="Cancel a running background job.",
    parameters={
        "type": "object",
        "properties": {"job_id": {"type": "string"}},
        "required": ["job_id"],
    },
    handler=job_kill,
)

registry.register(
    name="job_list",
    description=(
        "List background jobs started in this session (newest first), including status, "
        "exit code and an output preview. Use this to recover job ids after a long task "
        "or to check what is still running."
    ),
    parameters={
        "type": "object",
        "properties": {
            "limit": {
                "type": "integer",
                "description": "Max jobs to return (default 20, max 100)",
                "default": 20,
            }
        },
        "required": [],
    },
    handler=job_list,
    concurrency_safe=True,
)
