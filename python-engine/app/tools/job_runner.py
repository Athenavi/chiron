"""tool_job 执行器 —— 以独立一次性子进程运行后台命令（与 PersistentTerminal 解耦）。

设计（多引擎实例无缝扩展）：
- run_in_background 的任务经 engine:tasks 队列分发（消费组 + 全局门控），任意 worker 实例可执行；
- 结果写 Redis `job:result:{job_id}`（TTL 24h），任意实例的 job_output 都可读取（跨实例可见）；
- job_kill 置 Redis `job:kill:{job_id}` 标志，worker 的 watcher 发现后 kill 子进程 —— 可靠终止；
- 后台命令运行在独立子进程（bash -c / cmd /c），不复用同 session 的前台持久 shell，
  因此 kill 后台任务不会干扰/重置前台终端的 shell 状态；
- Redis 不可用时由 tools/jobs.py 本地降级调用 execute_tool_job(redis=None, ...)（单实例语义）。
"""
from __future__ import annotations

import asyncio
import json
import logging
import os
import sys
import time
from typing import Any

from app.redis_keys import rkey

logger = logging.getLogger(__name__)

JOB_RESULT_TTL = 24 * 3600  # 结果保留时长（秒）
JOB_KILL_TTL = 120  # 取消标志有效期（秒）；进程被 kill 后残留标志由完成路径清理
KILL_POLL_INTERVAL = 0.5  # watcher 轮询取消标志间隔（秒）
JOB_TIMEOUT = 3600  # 单条后台命令上限（与原 run_in_background timeout 一致）
# 单条后台命令的输出上限。`proc.communicate()` 会把**全部** stdout 读进内存，
# 一条 `yes` / `npm run build` 日志刷屏就能打爆副本；这里边读边丢，超限即杀进程，
# 并把"被截断"写进结果 —— 静默截断会让用户以为命令真的只输出了这些。
JOB_MAX_OUTPUT_BYTES = int(os.getenv("JOB_MAX_OUTPUT_BYTES", str(8 << 20)))


def meta_key(job_id: str) -> str:
    return rkey(f"job:meta:{job_id}")


def result_key(job_id: str) -> str:
    return rkey(f"job:result:{job_id}")


def kill_key(job_id: str) -> str:
    return rkey(f"job:kill:{job_id}")


def _shell_cmd() -> list[str]:
    if sys.platform == "win32":
        return [os.environ.get("COMSPEC", "cmd.exe"), "/c"]
    return [os.environ.get("SHELL", "/bin/bash"), "-c"]


async def _kill_proc(proc: asyncio.subprocess.Process, job: Any = None) -> None:
    """终止后台命令的**整棵进程树**。

    Windows 上 `proc.kill()` 只杀 `cmd.exe` 外壳；它拉起的真实命令（python/node/…）
    仍持有 stdout 管道，`communicate` 会一直等到子进程自然退出 —— 取消看起来
    “没生效”。`_job` 是 job_runner 给本次命令挂上的 Job Object（KILL_ON_JOB_CLOSE），
    关掉句柄即回收整棵树；Job 不可用时退回 `taskkill /T`。
    """
    if job is not None:
        try:
            job.close()
        except Exception:  # noqa: BLE001
            pass
    elif os.name == "nt" and getattr(proc, "pid", None) and proc.returncode is None:
        try:
            killer = await asyncio.create_subprocess_exec(
                "taskkill", "/PID", str(proc.pid), "/T", "/F",
                stdout=asyncio.subprocess.DEVNULL, stderr=asyncio.subprocess.DEVNULL,
            )
            try:
                from app.isolation import COMMAND_LIMITS, attach_job

                _killer_job = attach_job(killer, COMMAND_LIMITS, label="job_runner:taskkill")
            except Exception:  # noqa: BLE001
                _killer_job = None
            await asyncio.wait_for(killer.wait(), timeout=5)
            if _killer_job is not None:
                try:
                    _killer_job.close()
                except Exception:  # noqa: BLE001
                    pass
        except Exception:  # noqa: BLE001
            pass
    if proc.returncode is None:
        try:
            proc.kill()
            await asyncio.wait_for(proc.wait(), timeout=5)
        except Exception:  # noqa: BLE001
            pass


async def _communicate_capped(
        proc: asyncio.subprocess.Process, limit: int, job: Any = None
) -> tuple[bytes, bool]:
    """读取 stdout，最多保留 `limit` 字节；超限杀进程并返回 overflowed=True。

    必须**边读边丢**而不是先 communicate 再截断：后者在截断前已经吃掉了全部内存。
    stderr 已在 subprocess_exec 里并入 stdout，所以只有一条流。
    """
    stream = proc.stdout
    if stream is None:
        await proc.wait()
        return b"", False
    chunks: list[bytes] = []
    total = 0
    overflowed = False
    while True:
        chunk = await stream.read(64 * 1024)
        if not chunk:
            break
        remain = limit - total
        if remain <= 0:
            overflowed = True
            break
        if len(chunk) > remain:
            chunks.append(chunk[:remain])
            total += remain
            overflowed = True
            break
        chunks.append(chunk)
        total += len(chunk)
    if overflowed:
        if job is None:
            await _kill_proc(proc)
        else:
            await _kill_proc(proc, job)
    try:
        await proc.wait()
    except Exception:  # noqa: BLE001
        pass
    return b"".join(chunks), overflowed


async def _kill_watcher(redis: Any, job_id: str, proc: asyncio.subprocess.Process, job: Any = None) -> None:
    """轮询取消标志；发现后 kill 子进程（Redis 故障则静默退出，命令继续自然执行）。"""
    while True:
        await asyncio.sleep(KILL_POLL_INTERVAL)
        try:
            v = await redis.get(kill_key(job_id))
        except Exception:  # noqa: BLE001
            return
        if v in (b"1", "1", 1):
            logger.info("tool_job kill flag observed, killing process", extra={"job_id": job_id})
            await _kill_proc(proc, job)
            return


async def _persist_job(**fields: Any) -> None:
    """把作业状态/结果同步到 PostgreSQL（best-effort，不阻塞 Redis 路径）。"""
    try:
        from app.tools.context import get_session_id, get_tenant_id, get_user_id

        if not fields.get("session_id"):
            fields["session_id"] = get_session_id() or ""
        if not fields.get("user_id"):
            fields["user_id"] = get_user_id() or ""
        if not fields.get("tenant_id"):
            fields["tenant_id"] = get_tenant_id() or 0
    except Exception:  # noqa: BLE001
        pass
    from app.tools import job_store

    await job_store.safe_upsert(**fields)


async def _write_meta(
    redis: Any, job_id: str, status: str, command: str = "", session_id: str = ""
) -> None:
    if redis is not None:
        try:
            mapping: dict[str, str] = {
                "status": status,
                "updated_at": str(time.time()),
            }
            if command:
                mapping["command"] = command
            if session_id:
                mapping["session_id"] = session_id
            await redis.hset(meta_key(job_id), mapping=mapping)
            # created_at 只在第一次写入，避免后续状态更新把它改成"刚创建"。
            await redis.hsetnx(meta_key(job_id), "created_at", str(time.time()))
            await redis.expire(meta_key(job_id), JOB_RESULT_TTL)
        except Exception as exc:  # noqa: BLE001
            logger.warning("tool_job meta write failed: %s", exc)
    await _persist_job(
        job_id=job_id, status=status, command=command, session_id=session_id
    )


async def _write_result(redis: Any, job_id: str, status: str, output: str = "", exit_code: int = 0) -> None:
    if redis is not None:
        try:
            await redis.set(
                result_key(job_id),
                json.dumps({"job_id": job_id, "status": status, "output": output, "exit_code": exit_code},
                           ensure_ascii=False),
                ex=JOB_RESULT_TTL,
            )
            await redis.hset(
                meta_key(job_id),
                mapping={
                    "status": status,
                    "exit_code": str(exit_code),
                    "updated_at": str(time.time()),
                },
            )
            await redis.delete(kill_key(job_id))
        except Exception as exc:  # noqa: BLE001
            logger.warning("tool_job result write failed: %s", exc)
    await _persist_job(
        job_id=job_id, status=status, output=output, exit_code=exit_code
    )


def restore_job_context(payload: dict[str, Any]) -> None:
    """把**投递时随载荷带来**的身份恢复到工具上下文（队列 worker 里 contextvars 是空的）。

    为什么必须随载荷带：worker 在**另一个任务/进程**里执行 `tool_job`，租户/用户/会话都不在
    它的 context 里 —— 不恢复的话 `exec_audit` 只能记下"执行了什么"，答不出"**谁**执行的"，
    而后者正是这份审计存在的理由（见 `app/tools/exec_audit.py` 的模块说明）。
    """
    identity = {
        key: payload.get(key)
        for key in ("tenant_id", "user_id", "session_id")
        if payload.get(key)
    }
    if identity:
        from app.tools.context import set_tool_context

        set_tool_context(**identity)


def _audit_job(
    command: str,
    outcome: str,
    *,
    started: float,
    exit_code: int | None = None,
    reason: str | None = None,
) -> None:
    """把一次后台命令写进 exec_audit（与 shell_exec/run_code/persistent_shell 同一本账）。"""
    from app.tools.exec_audit import record_execution

    record_execution(
        tool="tool_job",
        command=command,
        outcome=outcome,
        exit_code=exit_code,
        reason=reason,
        duration_ms=int((time.monotonic() - started) * 1000),
    )


async def execute_tool_job(
    redis: Any,
    job_id: str,
    command: str,
    timeout: float = JOB_TIMEOUT,
) -> dict[str, Any]:
    """执行一条后台命令并写终态，返回 {job_id, status, output?, exit_code?}。

    status: completed / failed / cancelled / blocked。
    - 取消（Redis kill 标志 或 调用方 task.cancel）都会终止子进程；
    - 命令被显式 kill（exit_code<0 且 kill 标志存在）记为 cancelled。
    """
    from app.tools.exec_audit import (
        OUTCOME_BLOCKED,
        OUTCOME_CANCELLED,
        OUTCOME_ERROR,
        OUTCOME_OK,
        OUTCOME_TIMEOUT,
    )
    from app.tools.sandbox import (
        _rlimit_kwargs,
        check_shell_command,
        isolation_exec_argv,
        sandboxed_env,
        workspace_dir,
    )

    started = time.monotonic()
    from app.tools.context import get_session_id

    session_id = get_session_id() or ""

    # 准入检查：与 shell_exec / persistent_shell 同一套口径 —— 逃逸拦截 + 可执行名
    # 白名单 + python 代码静态检查。此前这里只有 `_has_escape`，于是
    # `run_in_background("curl …")` 或 `run_in_background("python -c 'import os; …'")`
    # 绕过了另外两个入口都会命中的防护，而它跑的是同一个沙箱、同一个 workspace。
    blocked_reason = await check_shell_command(command)
    if blocked_reason:
        msg = f"[blocked: {blocked_reason}] command not allowed in sandbox"
        await _write_meta(redis, job_id, "completed", command, session_id)
        await _write_result(redis, job_id, "blocked", msg, -1)
        _audit_job(command, OUTCOME_BLOCKED, started=started, reason=msg)
        return {"job_id": job_id, "status": "blocked", "output": msg, "exit_code": -1}

    await _write_meta(redis, job_id, "running", command, session_id)
    # 按档位包装：后台命令跑得比前台久得多（JOB_TIMEOUT 是 1 小时），若这里不降级，
    # 它就是绕开隔离档位最长的一条路。装不上隔离层时 fail-closed（记 blocked），
    # 不退回无隔离开启。
    try:
        exec_argv = isolation_exec_argv([*_shell_cmd(), command])
    except Exception as exc:  # noqa: BLE001
        msg = f"[blocked: isolation unavailable] {exc}"
        await _write_meta(redis, job_id, "completed", command, session_id)
        await _write_result(redis, job_id, "blocked", msg, -1)
        _audit_job(command, OUTCOME_BLOCKED, started=started, reason=msg)
        return {"job_id": job_id, "status": "blocked", "output": msg, "exit_code": -1}

    proc = await asyncio.create_subprocess_exec(
        *exec_argv,
        stdout=asyncio.subprocess.PIPE,
        stderr=asyncio.subprocess.STDOUT,
        cwd=str(workspace_dir()),
        env=sandboxed_env(),
        # S5-2：与 shell_exec / persistent_shell 共用同一份 rlimit（此前后台命令
        # 没有内存/CPU/文件大小上限，一条 `yes` 就能把副本拖死，且它跑得比前台久得多：
        # JOB_TIMEOUT 是 1 小时）。
        **_rlimit_kwargs(),
    )
    # Windows：挂进 Job Object，**这是后台命令唯一的进程树回收机制**。
    #
    # 后台命令是"最长寿"的一条路径（`JOB_TIMEOUT` = 1 小时），而此前它只做了
    # `isolation_exec_argv` 的档位包装、没有 Job Object。后果：agent 起一个
    # `npm run dev` / `python server.py`，Chiron 退出后它仍在跑 —— 用户看到的正是
    # "关掉应用，进程列表里还挂着一堆 python.exe / node.exe"。
    #
    # `KILL_ON_JOB_CLOSE` 让「引擎进程消失」等价于「整棵进程树被回收」，所以 job
    # 句柄必须持有到本轮结束，提前 GC 会立刻杀掉还在跑的命令。
    # `_job` 是刻意的 dummy 命名：我们不读它，但要保住这个引用（局部变量活到函数返回）。
    from app.isolation import COMMAND_LIMITS, attach_job

    _job = attach_job(proc, COMMAND_LIMITS, label="job_runner")
    watcher: asyncio.Task[Any] | None = None
    if redis is not None:
        watcher = asyncio.create_task(_kill_watcher(redis, job_id, proc, _job))

    status = "completed"
    exit_code = 0
    output = ""
    timed_out = False
    try:
        out_b, overflowed = await asyncio.wait_for(
            _communicate_capped(proc, JOB_MAX_OUTPUT_BYTES, _job), timeout=timeout
        )
        output = out_b.decode("utf-8", errors="replace")
        if overflowed:
            # 进程已因超限被杀：不能装作正常完成（否则用户会以为构建成功）。
            status = "failed"
            output += (
                f"\n[output exceeded {JOB_MAX_OUTPUT_BYTES} bytes; process killed]"
            )
        exit_code = proc.returncode or 0
        # 被 kill 判定：取消标志存在即取消（Windows 经 Job Object 终止的进程
        # returncode 可能是 0/正数，不能只靠 POSIX 的负退出码判断）。
        killed = False
        if redis is not None:
            try:
                killed = await redis.get(kill_key(job_id)) in (b"1", "1", 1)
            except Exception:  # noqa: BLE001
                killed = False
        if killed:
            status = "cancelled"
        elif exit_code != 0:
            status = "failed"
    except TimeoutError:
        status = "failed"
        timed_out = True
        await _kill_proc(proc, _job)
        output = f"[timed out after {timeout}s]"
        exit_code = -1
    except asyncio.CancelledError:
        status = "cancelled"
        await _kill_proc(proc, _job)
        # 取消会**向外抛**，尾部的审计写不到 —— 所以在这里先记一笔（取消 ≠ 失败）
        _audit_job(
            command, OUTCOME_CANCELLED, started=started, exit_code=-1, reason="job cancelled"
        )
        raise
    finally:
        if watcher is not None:
            watcher.cancel()
        if _job is not None:
            try:
                _job.close()
            except Exception:  # noqa: BLE001
                pass

    if status == "cancelled":
        await _write_meta(redis, job_id, "cancelled", command, session_id)
        await _write_result(redis, job_id, "cancelled", output or "", exit_code)
    else:
        await _write_meta(redis, job_id, status, command, session_id)
        await _write_result(redis, job_id, status, output, exit_code)

    # 终态审计：后台命令此前**完全没有** exec 痕迹（shell_exec/run_code/persistent_shell 有），
    # 而它恰恰是最难事后观察的一条路径（跑完就结束、只看得到 Redis 里的结果）。
    if timed_out:
        outcome = OUTCOME_TIMEOUT
    elif status == "cancelled":
        outcome = OUTCOME_CANCELLED
    elif status == "completed":
        outcome = OUTCOME_OK
    else:
        outcome = OUTCOME_ERROR
    _audit_job(
        command,
        outcome,
        started=started,
        exit_code=exit_code if isinstance(exit_code, int) else None,
        reason=(output[:200] if outcome in (OUTCOME_ERROR, OUTCOME_TIMEOUT) else None),
    )
    return {"job_id": job_id, "status": status, "output": output, "exit_code": exit_code}
