"""周期后台任务调度（BG-3）。

`run_in_background` 只负责立即执行一次；本模块提供 cron 语义的周期定时：

- cron 表达式为 5 字段（分 时 日 月 周），支持 `*`、列表、范围、步长；周日 0/7，
  日与周同时受限时按标准 cron 语义取 OR。
- 时区：IANA 名称（默认 UTC），用 zoneinfo 计算下一次触发；DST 跳变导致不存在的
  本地时间直接跳过，不重复补跑。
- 持久化：调度定义存 Redis hash（`scheduler:schedules`），跨重启/多实例共享；
  Redis 不可用时降级进程内存（单实例语义，与 jobs 的降级策略一致）。
- 错过补偿：`misfire_policy` 为 `fire_once`（默认，合并成一次补跑）或 `skip`
  （只推进到下一个未来触发点并累计 `misfired_runs`）。判定标准：距上次计划触发
  点已晚过一个以上周期。
- 并发策略：`concurrency_policy` 为 `skip`（默认，上一轮 job 仍在运行则跳过本轮并
  累计 `skipped_runs`）或 `parallel`。

调度器执行时没有请求上下文：身份（session/user/tenant）随调度定义保存，投递时
显式传给 `jobs.submit_background_job`，不依赖 contextvar。
"""
from __future__ import annotations

import asyncio
import json
import logging
import uuid
from collections.abc import Awaitable, Callable
from datetime import UTC, datetime, timedelta, tzinfo
from typing import Any, Protocol
from zoneinfo import ZoneInfo, ZoneInfoNotFoundError

from app.redis_keys import rkey

logger = logging.getLogger(__name__)

SCHEDULE_KEY = rkey("scheduler:schedules")
LEASE_KEY = rkey("scheduler:lease")

MISFIRE_POLICIES = frozenset({"fire_once", "skip"})
CONCURRENCY_POLICIES = frozenset({"skip", "parallel"})

_MAX_SEARCH_STEPS = 100_000
_MAX_MISSED_COUNT = 1000


# ── cron 表达式 ──────────────────────────────────────────────────


def _parse_field(raw: str, lo: int, hi: int, *, is_dow: bool = False) -> frozenset[int]:
    text = raw.strip()
    if not text:
        raise ValueError("cron 字段为空")
    out: set[int] = set()
    for part in text.split(","):
        part = part.strip()
        if not part:
            raise ValueError(f"cron 字段含空项: {raw!r}")
        has_step = "/" in part
        step = 1
        if has_step:
            base, _, step_s = part.partition("/")
            try:
                step = int(step_s)
            except ValueError as exc:
                raise ValueError(f"cron 步长非法: {raw!r}") from exc
            if step <= 0:
                raise ValueError(f"cron 步长必须为正: {raw!r}")
        else:
            base = part
        if base == "*":
            start, end = lo, hi
        elif "-" in base:
            a_s, _, b_s = base.partition("-")
            try:
                start, end = int(a_s), int(b_s)
            except ValueError as exc:
                raise ValueError(f"cron 范围非法: {raw!r}") from exc
        else:
            try:
                start = int(base)
            except ValueError as exc:
                raise ValueError(f"cron 取值非法: {raw!r}") from exc
            # `5/15` 表示从 5 起步进到字段上限；单个数字只匹配该值。
            end = hi if has_step else start
        if start < lo or end > hi or start > end:
            raise ValueError(f"cron 取值越界: {raw!r}")
        out.update(range(start, end + 1, step))
    if is_dow and 7 in out:
        out.discard(7)
        out.add(0)
    if not out:
        raise ValueError(f"cron 字段无匹配值: {raw!r}")
    return frozenset(out)


def _first_of_next_month(dt: datetime) -> datetime:
    nxt = dt.replace(day=1, hour=0, minute=0) + timedelta(days=32)
    return nxt.replace(day=1, hour=0, minute=0)


class CronExpr:
    """5 字段 cron 表达式（分 时 日 月 周）。"""

    __slots__ = ("raw", "minutes", "hours", "days", "months", "dows", "dom_star", "dow_star")

    def __init__(
        self,
        raw: str,
        minutes: frozenset[int],
        hours: frozenset[int],
        days: frozenset[int],
        months: frozenset[int],
        dows: frozenset[int],
        *,
        dom_star: bool,
        dow_star: bool,
    ) -> None:
        self.raw = raw
        self.minutes = minutes
        self.hours = hours
        self.days = days
        self.months = months
        self.dows = dows
        self.dom_star = dom_star
        self.dow_star = dow_star

    @classmethod
    def parse(cls, raw: str) -> CronExpr:
        parts = str(raw or "").split()
        if len(parts) != 5:
            raise ValueError(f"cron 表达式必须是 5 个字段（分 时 日 月 周）: {raw!r}")
        return cls(
            " ".join(parts),
            _parse_field(parts[0], 0, 59),
            _parse_field(parts[1], 0, 23),
            _parse_field(parts[2], 1, 31),
            _parse_field(parts[3], 1, 12),
            _parse_field(parts[4], 0, 7, is_dow=True),
            dom_star=parts[2].strip() == "*",
            dow_star=parts[4].strip() == "*",
        )

    def _day_matches(self, dt: datetime) -> bool:
        dom_ok = dt.day in self.days
        dow_ok = (dt.isoweekday() % 7) in self.dows
        if self.dom_star or self.dow_star:
            return dom_ok and dow_ok
        return dom_ok or dow_ok

    def matches(self, dt: datetime) -> bool:
        return (
            dt.minute in self.minutes
            and dt.hour in self.hours
            and dt.month in self.months
            and self._day_matches(dt)
        )

    def next_after(self, after: datetime, tz: tzinfo) -> datetime:
        """返回 *after* 之后（严格大于，分钟粒度）在 *tz* 下的下一次触发时间。"""
        base = after if after.tzinfo is not None else after.replace(tzinfo=UTC)
        local = base.astimezone(tz).replace(second=0, microsecond=0)
        naive = local.replace(tzinfo=None) + timedelta(minutes=1)
        for _ in range(_MAX_SEARCH_STEPS):
            if naive.month not in self.months:
                naive = _first_of_next_month(naive)
                continue
            if not self._day_matches(naive):
                naive = (naive + timedelta(days=1)).replace(hour=0, minute=0)
                continue
            if naive.hour not in self.hours:
                naive = (naive + timedelta(hours=1)).replace(minute=0)
                continue
            if naive.minute not in self.minutes:
                naive += timedelta(minutes=1)
                continue
            candidate = naive.replace(tzinfo=tz)
            # DST 跳变：本地时间不存在（round-trip 后墙上时间不同）时跳过。
            if candidate.astimezone(UTC).astimezone(tz).replace(tzinfo=None) != naive:
                naive += timedelta(minutes=1)
                continue
            return candidate
        raise ValueError(f"cron 表达式在可搜索范围内无触发时间: {self.raw!r}")


def load_tz(name: str) -> tzinfo:
    text = (name or "").strip()
    if not text or text.upper() in {"UTC", "Z"}:
        return UTC
    try:
        return ZoneInfo(text)
    except (ZoneInfoNotFoundError, ValueError) as exc:
        raise ValueError(f"未知时区: {name!r}") from exc


# ── 存储 ─────────────────────────────────────────────────────────


class ScheduleStore(Protocol):
    async def all(self) -> list[dict[str, Any]]: ...

    async def put(self, schedule: dict[str, Any]) -> None: ...

    async def delete(self, schedule_id: str) -> bool: ...


class MemoryScheduleStore:
    """进程内降级存储（Redis 不可用时）。"""

    def __init__(self) -> None:
        self._items: dict[str, dict[str, Any]] = {}

    async def all(self) -> list[dict[str, Any]]:
        return [dict(value) for value in self._items.values()]

    async def put(self, schedule: dict[str, Any]) -> None:
        self._items[str(schedule["schedule_id"])] = dict(schedule)

    async def delete(self, schedule_id: str) -> bool:
        return self._items.pop(schedule_id, None) is not None


class RedisScheduleStore:
    def __init__(self, redis: Any) -> None:
        self._redis = redis

    async def all(self) -> list[dict[str, Any]]:
        raw = await self._redis.hgetall(SCHEDULE_KEY) or {}
        out: list[dict[str, Any]] = []
        for value in raw.values():
            text = value.decode("utf-8") if isinstance(value, bytes) else str(value)
            try:
                parsed = json.loads(text)
            except json.JSONDecodeError:
                logger.warning("scheduler: 跳过损坏的调度定义")
                continue
            if isinstance(parsed, dict):
                out.append(parsed)
        return out

    async def put(self, schedule: dict[str, Any]) -> None:
        await self._redis.hset(
            SCHEDULE_KEY,
            str(schedule["schedule_id"]),
            json.dumps(schedule, ensure_ascii=False),
        )

    async def delete(self, schedule_id: str) -> bool:
        return bool(await self._redis.hdel(SCHEDULE_KEY, schedule_id))


_memory_store = MemoryScheduleStore()


async def _resolve_store(store: ScheduleStore | None) -> ScheduleStore:
    if store is not None:
        return store
    try:
        from app.redis_client import get_redis

        redis = await get_redis()
    except Exception as exc:  # noqa: BLE001
        logger.debug("scheduler: redis unavailable, using memory store: %s", exc)
        redis = None
    if redis is None:
        return _memory_store
    return RedisScheduleStore(redis)


# ── 投递与运行态判定 ─────────────────────────────────────────────


async def _default_submit(
    command: str,
    *,
    session_id: str = "",
    user_id: str = "",
    tenant_id: int = 0,
) -> str:
    from app.tools import jobs as jobs_tool

    return await jobs_tool.submit_background_job(
        command,
        session_id=session_id,
        user_id=user_id,
        tenant_id=tenant_id,
    )


async def _default_is_running(job_id: str) -> bool:
    from app.tools import job_store

    try:
        row = await job_store.safe_fetch(job_id)
    except Exception:  # noqa: BLE001
        return False
    if not row:
        return False
    return str(row.get("status") or "running") not in job_store.TERMINAL_STATUSES


SubmitFn = Callable[..., Awaitable[str]]
RunningFn = Callable[[str], Awaitable[bool]]
NowFn = Callable[[], datetime]


def _as_utc(value: datetime) -> datetime:
    return value if value.tzinfo is not None else value.replace(tzinfo=UTC)


def _parse_iso(value: Any) -> datetime | None:
    if not value:
        return None
    try:
        parsed = datetime.fromisoformat(str(value))
    except ValueError:
        return None
    return _as_utc(parsed)


# ── 调度器 ───────────────────────────────────────────────────────


class Scheduler:
    def __init__(
        self,
        *,
        store: ScheduleStore | None = None,
        submit: SubmitFn | None = None,
        is_running: RunningFn | None = None,
        now_fn: NowFn | None = None,
    ) -> None:
        self._store = store
        self._submit = submit or _default_submit
        self._is_running = is_running or _default_is_running
        self._now_fn = now_fn or (lambda: datetime.now(UTC))

    async def _get_store(self) -> ScheduleStore:
        return await _resolve_store(self._store)

    async def create(
        self,
        *,
        name: str,
        command: str,
        cron: str,
        timezone_name: str = "UTC",
        misfire_policy: str = "fire_once",
        concurrency_policy: str = "skip",
        session_id: str = "",
        user_id: str = "",
        tenant_id: int = 0,
        enabled: bool = True,
    ) -> dict[str, Any]:
        if not str(command or "").strip():
            raise ValueError("command 不能为空")
        expr = CronExpr.parse(cron)
        tz = load_tz(timezone_name)
        if misfire_policy not in MISFIRE_POLICIES:
            raise ValueError(f"misfire_policy 必须是 {sorted(MISFIRE_POLICIES)} 之一")
        if concurrency_policy not in CONCURRENCY_POLICIES:
            raise ValueError(f"concurrency_policy 必须是 {sorted(CONCURRENCY_POLICIES)} 之一")
        now = _as_utc(self._now_fn())
        zone = (timezone_name or "").strip() or "UTC"
        schedule: dict[str, Any] = {
            "schedule_id": f"sched_{uuid.uuid4().hex[:10]}",
            "name": str(name or "").strip() or "unnamed",
            "command": command,
            "cron": expr.raw,
            "timezone": zone,
            "enabled": bool(enabled),
            "misfire_policy": misfire_policy,
            "concurrency_policy": concurrency_policy,
            "session_id": session_id or "",
            "user_id": user_id or "",
            "tenant_id": int(tenant_id or 0),
            "created_at": now.isoformat(),
            "next_run_at": expr.next_after(now, tz).isoformat(),
            "last_run_at": None,
            "last_status": "",
            "last_job_id": "",
            "last_error": "",
            "skipped_runs": 0,
            "misfired_runs": 0,
        }
        store = await self._get_store()
        await store.put(schedule)
        return schedule

    async def list_all(self) -> list[dict[str, Any]]:
        store = await self._get_store()
        items = await store.all()
        return sorted(items, key=lambda item: str(item.get("created_at") or ""))

    async def delete(self, schedule_id: str) -> bool:
        store = await self._get_store()
        return await store.delete(schedule_id)

    async def set_enabled(self, schedule_id: str, enabled: bool) -> dict[str, Any] | None:
        store = await self._get_store()
        for item in await store.all():
            if str(item.get("schedule_id") or "") != schedule_id:
                continue
            item["enabled"] = bool(enabled)
            await store.put(item)
            return item
        return None

    async def tick(self, now: datetime | None = None) -> list[dict[str, Any]]:
        """处理所有已到期调度；返回本轮处理结果（含跳过原因，便于观测）。"""
        current = _as_utc(now or self._now_fn())
        store = await self._get_store()
        results: list[dict[str, Any]] = []
        for sched in await store.all():
            if not sched.get("enabled", True):
                continue
            schedule_id = str(sched.get("schedule_id") or "")
            if not schedule_id:
                continue
            try:
                expr = CronExpr.parse(str(sched.get("cron") or ""))
                tz = load_tz(str(sched.get("timezone") or "UTC"))
            except ValueError as exc:
                logger.warning("scheduler: 调度 %s 定义非法：%s", schedule_id, exc)
                continue
            next_run = _parse_iso(sched.get("next_run_at"))
            if next_run is None:
                sched["next_run_at"] = expr.next_after(current, tz).isoformat()
                await store.put(sched)
                continue
            if next_run > current:
                continue

            # 错过补偿判定：next_run 之后到 current 之间还有多少次本应触发。
            missed_extra = 0
            cursor = next_run
            while missed_extra < _MAX_MISSED_COUNT:
                nxt = expr.next_after(cursor, tz)
                if nxt > current:
                    break
                missed_extra += 1
                cursor = nxt
            misfire = missed_extra > 0

            run = True
            status = "started"
            if misfire and sched.get("misfire_policy", "fire_once") == "skip":
                run = False
                status = "misfire_skipped"
                sched["misfired_runs"] = int(sched.get("misfired_runs") or 0) + missed_extra + 1
            if run and sched.get("concurrency_policy", "skip") == "skip":
                prev_job = str(sched.get("last_job_id") or "")
                if prev_job and await self._is_running(prev_job):
                    run = False
                    status = "skipped_running"
                    sched["skipped_runs"] = int(sched.get("skipped_runs") or 0) + 1
            if run:
                try:
                    job_id = await self._submit(
                        str(sched["command"]),
                        session_id=str(sched.get("session_id") or ""),
                        user_id=str(sched.get("user_id") or ""),
                        tenant_id=int(sched.get("tenant_id") or 0),
                    )
                except Exception as exc:  # noqa: BLE001
                    logger.warning("scheduler: 调度 %s 投递失败：%s", schedule_id, exc)
                    status = "submit_failed"
                    sched["last_error"] = str(exc)
                else:
                    sched["last_job_id"] = job_id
                    sched["last_error"] = ""
                    if misfire:
                        sched["misfired_runs"] = (
                            int(sched.get("misfired_runs") or 0) + missed_extra
                        )
            sched["last_run_at"] = current.isoformat()
            sched["last_status"] = status
            sched["next_run_at"] = expr.next_after(current, tz).isoformat()
            await store.put(sched)
            results.append(
                {
                    "schedule_id": schedule_id,
                    "status": status,
                    "missed": missed_extra,
                    "next_run_at": sched["next_run_at"],
                }
            )
        return results


# ── 模块级便捷入口（网关/内部 API 用） ───────────────────────────


async def create_schedule(**kwargs: Any) -> dict[str, Any]:
    return await Scheduler().create(**kwargs)


async def list_schedules() -> list[dict[str, Any]]:
    return await Scheduler().list_all()


async def delete_schedule(schedule_id: str) -> bool:
    return await Scheduler().delete(schedule_id)


async def set_schedule_enabled(schedule_id: str, enabled: bool) -> dict[str, Any] | None:
    return await Scheduler().set_enabled(schedule_id, enabled)


async def run_forever(interval_seconds: float = 30.0) -> None:
    """引擎 lifespan 常驻循环；Redis 可用时用 SET NX 租约避免多实例重复投递。"""
    scheduler = Scheduler()
    interval = max(1.0, float(interval_seconds))
    while True:
        try:
            acquired = True
            redis: Any = None
            try:
                from app.redis_client import get_redis

                redis = await get_redis()
            except Exception:  # noqa: BLE001
                redis = None
            if redis is not None:
                acquired = bool(
                    await redis.set(LEASE_KEY, uuid.uuid4().hex, nx=True, ex=int(interval) + 5)
                )
            if acquired:
                await scheduler.tick()
        except asyncio.CancelledError:
            raise
        except Exception as exc:  # noqa: BLE001
            logger.warning("scheduler: tick 失败：%s", exc)
        await asyncio.sleep(interval)
