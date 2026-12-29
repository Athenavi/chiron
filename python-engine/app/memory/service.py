"""Memory Service 门面 — 四层记忆架构统一入口。

分层与数据源：

- **L1 SessionMetaStore**：会话级簿记（``session_meta_store``，进程内存）。
- **L2 store（``user_memory_entries``）**：用户长期记忆条目，记忆页管理的对象。
  由 ``ProfileStore`` 提供；字段含 embedding / access_count / status，因此支持语义检索、
  命中即引用记账与归档。
- **L2 profile_card（``user_memory_profile``）**：用户个性化设置（提示词档案卡）。
  与记忆条目职责不同：前者是引擎提炼的偏好，后者是用户显式管理的长期记忆。
- **L3 summary_store + consolidator**：对话摘要与巩固 pipeline。

冲突裁决、智能整理与语义检索都在本层实现 —— 这几件事需要同时读 L2 条目与 L3 摘要，
放在 API 层会让「记忆页」与「引擎注入」两条链路各写一套口径。
"""

from __future__ import annotations

import asyncio
import logging
import secrets
import time
from dataclasses import dataclass, field
from datetime import UTC, datetime
from typing import Any, cast

from app.config import settings
from app.memory.layers import (
    SLOT_LABELS,
    CosineScorer,
    EntryChannel,
    MemoryConflict,
    ProfileItem,
    ProfileUpdateResult,
    RecalledItem,
    RecallResult,
    Scope,
    SessionContext,
    SlotType,
    SourceType,
    as_utc_datetime,
    dot_product,
    recency_decay,
    rerank_score,
    unit_vector,
)
from app.memory.profile import new_entry_id
from app.memory.profile_card import ProfileCard
from app.memory.session_meta import SessionMetaStore
from app.memory.vector_backend import (
    active_embedding_model,
    report_space_mismatch,
    same_vector_space,
)

logger = logging.getLogger(__name__)

# 来源展示名。与前端 frontend-vue/src/api/memory.ts 的 source 取值一一对应。
SOURCE_LABELS: dict[str, str] = {
    "user_confirmed": "用户确认",
    "derived": "对话提炼",
    "tool_written": "工具写入",
}

# 语义检索的相似度下限。低于此值的命中是噪声 —— 宁可返回空，也不要「什么都能搜到」。
SIMILARITY_THRESHOLD = 0.25

# 近重复判定阈值：超过即认为两条记忆说的是同一件事。
NEAR_DUPLICATE_THRESHOLD = 0.95


def _iso(value: Any) -> str | None:
    """把 datetime / 时间戳统一成 ISO 字符串。

    前端直接对时间字段做 ``.slice(0, 10)`` 取日期，传 float 时间戳会在浏览器里抛
    TypeError —— 本模块所有出口统一走这里，就是为了不再出现这类"接口能返回但页面
    渲染即崩"的字段。
    """
    if value is None:
        return None
    if isinstance(value, datetime):
        if value.tzinfo is None:
            value = value.replace(tzinfo=UTC)
        iso: str = value.isoformat()
        return iso
    if isinstance(value, (int, float)):
        return datetime.fromtimestamp(value, tz=UTC).isoformat()
    return str(value)


def _slot_value(slot: Any) -> str:
    return slot.value if isinstance(slot, SlotType) else str(slot)


def _source_value(source: Any) -> str:
    return source.value if isinstance(source, SourceType) else str(source)


@dataclass
class OrganizeResult:
    """一次智能整理的产出统计。"""

    backfilled: int = 0  # 补齐向量
    merged: int = 0  # 近重复合并
    archived: int = 0  # 陈旧归档
    evicted: int = 0  # 超限淘汰
    errors: list[str] = field(default_factory=list)


class MemoryService:
    """四层记忆架构门面类。

    ``store`` / ``embedder`` 是 L2 记忆条目的读写与向量化入口；``profile_card``
    仅用于个性化设置的档案卡（``update_profile`` / ``forget``）。两者都可缺省 ——
    引擎在 PostgreSQL 或 Redis 不可用时会构造一个「只有部分能力」的实例，
    此时相关方法显式失败（fail loud），而不是静默返回空结果。
    """

    def __init__(
        self,
        store: Any = None,
        embedder: Any = None,
        summary_store: Any = None,
        consolidator: Any = None,
        session_meta_store: SessionMetaStore | None = None,
        producer: Any = None,
        profile_card: ProfileCard | None = None,
        conflict_manager: Any = None,
    ) -> None:
        self._store = store
        self._embedder = embedder
        self._summary_store = summary_store
        self._consolidator = consolidator
        self._session_meta = session_meta_store
        self._producer = producer
        self._profile_card = profile_card
        self._conflict_manager = conflict_manager or getattr(
            profile_card, "_conflict_manager", None
        )
        # 待裁决冲突：冲突是「用户确认过的值被派生值覆盖」的待办事项，生命周期短
        # （要么被裁决要么被否认），进程内保存足够。多副本下各实例只看见自己产生的
        # 冲突 —— 裁决入口本就由产生它的那次请求所属实例服务。
        self._conflicts: dict[str, dict[str, Any]] = {}
        # 整理任务的单飞行状态：同一 (tenant, user, **project**) 不允许并发整理（C3：按项目分组）
        self._organize_state: dict[tuple[int, str, str], dict[str, Any]] = {}
        self._organize_tasks: dict[tuple[int, str, str], asyncio.Task[Any]] = {}
        # C5：自动整理的记账（每 (tenant, user, project) 一条）——
        # `turns` 累积自上次触发以来的回合数，`last_at` 是上次**触发**时间。
        # 进程内保存足够：它只用来决定"要不要现在整理"，多副本各自判断的代价是
        # 偶尔多整理一次，而 `organize_now` 是幂等的（补向量 / 合并重复 / 归档 / 淘汰都幂等）。
        self._organize_meta: dict[tuple[int, str, str], dict[str, Any]] = {}

    # ── 生命周期钩子 ──────────────────────────────────────────────────

    async def on_session_start(
        self,
        session_id: str,
        tenant_id: int,
        user_id: str,
        entry_channel: EntryChannel = "web",
        mode: str = "agent",
    ) -> SessionContext:
        """会话开始时调用：建 L1 簿记 + 预取 L2 个性化档案卡。"""
        meta = None
        if self._session_meta is not None:
            meta = self._session_meta.create(
                session_id=session_id,
                tenant_id=tenant_id,
                user_id=user_id,
                entry_channel=entry_channel,
                mode=mode,
            )

        profile_cached = False
        if self._profile_card is not None:
            try:
                items = await self._profile_card.get_profile(tenant_id, user_id)
                profile_cached = len(items) > 0
            except Exception as e:  # 档案卡不可用不该阻断会话建立
                logger.warning("L2 profile prefetch failed: %s", e)

        logger.info(
            "Session started: %s (user=%s, tenant=%s, profile_cached=%s)",
            session_id,
            user_id,
            tenant_id,
            profile_cached,
        )
        return SessionContext(
            meta=meta,
            profile_cached=profile_cached,
            summaries_prefetched=0,
        )

    async def on_turn_complete(
        self,
        session_id: str,
        tokens_in: int = 0,
        tokens_out: int = 0,
        total_tokens: int = 0,
        max_tokens: int = 8192,
        project: str = "",
    ) -> None:
        """回合完成时调用：L1 记账 + token 预算检测 + L3 异步入队 + C5 自动整理判定。"""
        store = self._session_meta
        meta = store.get(session_id) if store else None
        if meta and store is not None:
            meta.mark_turn_complete(tokens_in, tokens_out)
            store.update(session_id)

        if meta and total_tokens > 0 and max_tokens > 0:
            usage_ratio = total_tokens / max_tokens
            if usage_ratio >= 0.8:
                logger.info(
                    "Token budget reached %.0f%%, triggering compaction for session=%s",
                    usage_ratio * 100,
                    session_id,
                )
                meta.mark_degraded("compaction_triggered")
                if store is not None:
                    store.update(session_id)

        # 攒批节拍。此前**每回合**都入队一次巩固，而 `memory_consolidate_batch=32`
        # 全库无人引用 —— 配置的"攒批"意图从没生效过。每回合同步整段会话的代价有两层：
        # 队列里绝大多数任务是重复劳动，而接了生成式摘要之后它是**每回合一次 LLM 调用**
        #（成本随会话长度 × 回合数增长）。会话末尾的 rollup 仍然覆盖不足一批的尾巴。
        batch = int(settings.memory_consolidate_batch or 0)
        if meta and self._producer and (batch <= 1 or meta.turn_count % batch == 0):
            await self._enqueue_consolidate(
                tenant_id=meta.tenant_id,
                user_id=meta.user_id,
                session_id=session_id,
                turn_count=meta.turn_count,
            )

        # C5：自动整理（阈值判定 + 单飞行）。放在最后：它是"顺带做的事"，
        # 既不该抢在记账与 L3 入队之前，也不该因为它失败而影响上面两件。
        if meta:
            try:
                await self.maybe_schedule_organize(
                    meta.tenant_id, meta.user_id, project
                )
            except Exception as e:
                logger.warning("organize scheduler failed (non-blocking): %s", e)

        logger.debug(
            "Turn completed: session=%s, tokens_in=%d, tokens_out=%d",
            session_id,
            tokens_in,
            tokens_out,
        )

    async def stop_periodic_session_cleanup(self) -> None:
        """停止 L1 的周期清理任务（N1 的收尾）。

        停机时不该留一个悬着的周期 task —— 它现在会回调本服务的 `on_session_end`
        （见 `main.py` 的装配），把一个正在关闭的服务叫起来做入队是没有意义的。
        """
        if self._session_meta is not None:
            await self._session_meta.stop_periodic_cleanup()

    async def on_session_end(self, session_id: str) -> None:
        """会话结束时调用：L3 会话级 rollup 入队 + 丢弃 L1 簿记。"""
        meta = self._session_meta.get(session_id) if self._session_meta else None
        if meta and self._producer:
            await self._enqueue_rollup(
                tenant_id=meta.tenant_id,
                user_id=meta.user_id,
                session_id=session_id,
            )
        if self._session_meta is not None:
            self._session_meta.delete(session_id)
        logger.info("Session ended: %s", session_id)

    # ── L2 记忆条目 ──────────────────────────────────────────────────

    def _require_store(self) -> Any:
        if self._store is None:
            raise RuntimeError("L2 memory store unavailable (PostgreSQL required)")
        return self._store

    def _require_profile_card(self) -> Any:
        if self._profile_card is None:
            raise RuntimeError("L2 profile card unavailable (PostgreSQL required)")
        return self._profile_card

    async def _embed(self, text: str) -> list[float] | None:
        """生成向量，失败返回 None（fail-soft）。

        向量只影响检索排序，不该因为嵌入服务抖动就阻断写入 —— 条目照样入库，
        整理时再补齐（见 ``organize_now`` 的 backfilled）。
        """
        if self._embedder is None or not text.strip():
            return None
        try:
            embedding: list[float] | None = await self._embedder(text)
            return embedding
        except Exception as e:
            logger.warning("embed failed (entry saved without vector): %s", e)
            return None

    @staticmethod
    def _entry_dict(entry: Any) -> dict[str, Any]:
        """MemoryEntry → API 契约（字段名与前端 MemoryEntry 类型一一对应）。

        ``scope`` 是**由 project 推出的展示口径**，不落库：
        ``global`` = 所有项目通用（project 空），``project`` = 某个项目专属。
        前端据此把全局条目在项目视图里渲染成只读 —— 改它会波及所有项目。
        """
        slot = _slot_value(entry.slot)
        source = _source_value(entry.source)
        project = str(getattr(entry, "project", "") or "")
        return {
            "id": entry.id,
            "slot": slot,
            "slot_label": SLOT_LABELS.get(slot, slot),
            "key": entry.item_key,
            "value": entry.item_value,
            "confidence": entry.confidence,
            "source": source,
            "source_label": SOURCE_LABELS.get(source, source),
            "has_embedding": entry.embedding is not None,
            "access_count": entry.access_count,
            "last_accessed_at": _iso(entry.last_accessed_at),
            "status": entry.status,
            "created_at": _iso(entry.created_at),
            "updated_at": _iso(entry.updated_at),
            "project": project,
            "scope": "project" if project else "global",
        }

    async def list_entries(
        self,
        tenant_id: int,
        user_id: str,
        include_archived: bool = False,
        slot: str | None = None,
        project: str = "",
    ) -> dict[str, Any]:
        """列出记忆条目，并按槽位给出计数（前端 tab 计数依赖 counts）。

        C3：`project` 空串 = **全局**（所有项目通用的条目）；具名项目下**并入全局条目**，
        这样用户在项目里既看得到本项目专属的记忆，也看得到所有项目通用的偏好。
        两类条目在返回里用 ``scope`` 区分（``global`` / ``project``），前端据此把全局
        条目渲染成只读 —— 改它会波及所有项目，入口收在「全局」视图里。
        """
        store = self._require_store()
        # 机会式清除：用户下次打开记忆页时，顺手把已过反悔窗口的 tombstone 物理删掉。
        # 失败不阻断读 —— 清除是后台职责，不能把列表变成 500。
        try:
            await store.purge_expired(tenant_id, user_id, project=project)
        except Exception as e:  # noqa: BLE001
            logger.warning("memory tombstone purge failed: %s", e)
        items = await store.list(
            tenant_id,
            user_id,
            include_archived=include_archived,
            slot=slot,
            project=project,
            # 全局视图（project 空）下这个开关没有意义：过滤条件本就是 project=''
            include_global=bool(project),
        )
        counts: dict[str, int] = {s: 0 for s in SLOT_LABELS}
        for item in items:
            key = _slot_value(item.slot)
            counts[key] = counts.get(key, 0) + 1
        pending = 0
        try:
            pending = await store.count_deleted(tenant_id, user_id, project=project)
        except Exception as e:  # noqa: BLE001
            logger.warning("memory tombstone count failed: %s", e)
        return {
            "entries": [self._entry_dict(i) for i in items],
            "counts": counts,
            "total": len(items),
            "pending_purge": pending,
        }

    async def upsert(
        self,
        tenant_id: int,
        user_id: str,
        slot: str,
        key: str,
        value: str,
        confidence: int = 50,
        source: str = "user_confirmed",
        project: str = "",
    ) -> dict[str, Any]:
        """创建 / 更新一条 L2 记忆条目。

        C3：`project` 空串 = **未分组**。它是去重键的一部分 —— 同一 key 在两个项目里是
        **两条独立记忆**（不会互相覆盖），冲突登记与近重复检测也只在项目内进行。

        返回 ``{created, entry, conflict?, evicted?, duplicate_of?}``：

        - ``conflict``：旧值是经用户确认的、而这次来的是派生值 —— **不覆盖旧值**，
          只登记待裁决（返回的 ``entry`` 就是那条没被改动的旧值）。
          用户确认后走 ``resolve_conflict``（keep_old / adopt_new / manual）。
        - ``evicted``：触达条目上限时淘汰的低价值条目数。
        - ``duplicate_of``：命中的近重复条目（仅提示，不自动合并；合并交给智能整理）。
        """
        try:
            slot_val = SlotType(slot).value
        except ValueError:
            raise ValueError(f"invalid slot: {slot}") from None
        try:
            source_val = SourceType(source).value
        except ValueError:
            raise ValueError(f"invalid source: {source}") from None

        item_key = (key or "").strip()
        if not item_key:
            raise ValueError("key required")
        item_value = "" if value is None else str(value)
        if not item_value.strip():
            raise ValueError("value required")
        confidence = max(0, min(100, int(confidence)))

        store = self._require_store()
        embedding = await self._embed(f"{item_key}: {item_value}")

        # 近重复提示：写之前先找一次，避免同一件事被记两遍。
        duplicate_of = None
        if embedding:
            duplicate_of = await self._find_near_duplicate(
                tenant_id,
                user_id,
                embedding,
                exclude_key=item_key,
                slot=slot_val,
                project=project,
            )

        # 写入与"是否覆盖用户确认值"的判定在**同一条语句**里完成（ProfileStore.upsert_protected）。
        # 此前是 get_by_key → 判冲突 → insert：两个并发写各自读到"没有旧行"，
        # 于是既不登记冲突、又把用户确认过的值盖掉 —— 与下面这段承诺正好相反。
        result = await store.upsert_protected(
            _new_memory_entry(
                tenant_id=tenant_id,
                user_id=user_id,
                slot=slot_val,
                key=item_key,
                value=item_value,
                confidence=confidence,
                source=source_val,
                embedding=embedding,
                project=project,
            )
        )

        # 冲突：派生值没能推翻用户确认的值，登记待裁决（keep_old / adopt_new / manual）。
        conflict: dict[str, Any] | None = None
        if result.protected:
            conflict = await self._register_conflict(
                tenant_id=tenant_id,
                user_id=user_id,
                slot=slot_val,
                key=item_key,
                old_value=result.entry.item_value,
                new_value=item_value,
                source=source_val,
                project=project,
            )

        resp: dict[str, Any] = {
            "created": result.inserted,
            "entry": self._entry_dict(result.entry),
        }
        if conflict is not None:
            resp["conflict"] = conflict
        if duplicate_of is not None:
            resp["duplicate_of"] = self._entry_dict(duplicate_of)

        evicted = await self._evict_over_limit(tenant_id, user_id, project=project)
        if evicted:
            resp["evicted"] = evicted

        return resp

    async def ingest_candidates(
        self,
        tenant_id: int,
        user_id: str,
        candidates: list[Any],
        project: str = "",
    ) -> dict[str, int]:
        """C6：把自动提炼的候选**低置信**入库（去重后）。返回计数。

        与 `upsert` 的差别全在"更谨慎"这一边：

        * 置信度封顶 `MAX_CANDIDATE_CONFIDENCE`（自动沉淀不该压倒用户确认过的值）；
        * `source="derived"` —— 整理淘汰时这类条目**先走**（见 `_evict_over_limit` 的排序）；
        * **已存在同名 key 就跳过**，不登记冲突：候选值比人工值更不值得讨论，真要覆盖得走
          人写的路径（`upsert` 的冲突裁决）。
        """
        from app.memory.distill import MAX_CANDIDATE_CONFIDENCE

        store = self._require_store()
        stats = {"added": 0, "skipped_existing": 0, "skipped_invalid": 0}

        for candidate in candidates or []:
            try:
                slot_val = SlotType(str(getattr(candidate, "slot", "") or "")).value
            except ValueError:
                stats["skipped_invalid"] += 1
                continue
            key = str(getattr(candidate, "key", "") or "").strip()
            value = str(getattr(candidate, "value", "") or "").strip()
            if not key or not value:
                stats["skipped_invalid"] += 1
                continue

            if await store.get_by_key(tenant_id, user_id, slot_val, key, project=project):
                stats["skipped_existing"] += 1
                continue

            embedding = await self._embed(f"{key}: {value}")
            # 与 `upsert` 同一条守卫写入：上面的 get_by_key 只是"同名就跳过"的快速路径，
            # 并发下候选值若直接用 `insert`，会把用户确认过的值盖掉（派生候选最不该如此）。
            await store.upsert_protected(
                _new_memory_entry(
                    tenant_id=tenant_id,
                    user_id=user_id,
                    slot=slot_val,
                    key=key,
                    value=value,
                    confidence=min(
                        MAX_CANDIDATE_CONFIDENCE,
                        int(getattr(candidate, "confidence", 0) or 0),
                    ),
                    source="derived",
                    embedding=embedding,
                    project=project,
                )
            )
            stats["added"] += 1

        if stats["added"]:
            # 入库后立刻受上限约束：自动条目最该被淘汰
            await self._evict_over_limit(tenant_id, user_id, project=project)
        return stats

    async def update_entry(
        self,
        tenant_id: int,
        user_id: str,
        entry_id: str,
        key: str | None = None,
        value: str | None = None,
        confidence: int | None = None,
        source: str | None = None,
        project: str = "",
    ) -> Any | None:
        """按 id 局部更新（仅更新显式传入的字段）。C3：project 参与过滤。"""
        store = self._require_store()
        source_val = None
        if source is not None:
            try:
                source_val = SourceType(source).value
            except ValueError:
                raise ValueError(f"invalid source: {source}") from None
        if confidence is not None:
            confidence = max(0, min(100, int(confidence)))

        # 内容变了必须重算向量，否则检索会拿旧向量去匹配新文本。
        embedding_set = False
        embedding = None
        if value is not None:
            target = await store.get_by_id(tenant_id, user_id, entry_id, project=project)
            if target is None:
                return None
            embedding = await self._embed(f"{key or target.item_key}: {value}")
            embedding_set = True

        return await store.update(
            tenant_id,
            user_id,
            entry_id,
            project=project,
            item_key=key,
            item_value=value,
            confidence=confidence,
            source=source_val,
            embedding=embedding,
            embedding_set=embedding_set,
        )

    async def soft_delete_entry(
        self, tenant_id: int, user_id: str, entry_id: str, project: str = ""
    ) -> dict[str, Any] | None:
        """按 id 软删单条（N10）：立即退出列表/检索，保留反悔窗口。

        C3：project 参与过滤 —— 拿别的项目的 id 删不动。返回 None 表示没删到
        （不存在、不在当前范围、或已经是 tombstone）。
        """
        store = self._require_store()
        purge_after = await store.soft_delete(
            tenant_id,
            user_id,
            entry_id,
            project=project,
            retention_days=settings.memory_tombstone_days,
        )
        if purge_after is None:
            return None
        await store.audit_deletion(
            tenant_id,
            user_id,
            "memory.delete",
            entry_id,
            {"project": project, "purge_after": _iso(purge_after)},
        )
        return {"id": entry_id, "purge_after": _iso(purge_after)}

    async def delete_entry(
        self, tenant_id: int, user_id: str, entry_id: str, project: str = ""
    ) -> bool:
        """向后兼容的布尔入口；语义已是软删（见 `soft_delete_entry`）。"""
        return bool(
            await self.soft_delete_entry(
                tenant_id, user_id, entry_id, project=project
            )
        )

    async def purge_entry(
        self, tenant_id: int, user_id: str, entry_id: str, project: str = ""
    ) -> dict[str, Any]:
        """立即物理清除一条 tombstone，并回读剩余行数作为可验证证据。"""
        store = self._require_store()
        purged = await store.purge(tenant_id, user_id, entry_id, project=project)
        remaining = await store.count_by_id(tenant_id, user_id, entry_id)
        await store.audit_deletion(
            tenant_id,
            user_id,
            "memory.purge",
            entry_id,
            {"project": project, "purged": purged, "remaining": remaining},
        )
        return {"purged": purged, "remaining": remaining}

    async def purge_expired(self, tenant_id: int, user_id: str, project: str = "") -> dict[str, Any]:
        store = self._require_store()
        purged = await store.purge_expired(tenant_id, user_id, project=project)
        remaining = await store.count_deleted(tenant_id, user_id, project=project)
        await store.audit_deletion(
            tenant_id,
            user_id,
            "memory.purge_expired",
            "",
            {"project": project, "purged": purged, "remaining": remaining},
        )
        return {"purged": purged, "remaining": remaining}

    async def pending_purge(self, tenant_id: int, user_id: str, project: str = "") -> int:
        return int(await self._require_store().count_deleted(tenant_id, user_id, project=project))

    async def move_entry_scope(
        self,
        tenant_id: int,
        user_id: str,
        entry_id: str,
        from_project: str = "",
        to_project: str = "",
    ) -> Any | None:
        """把一条记忆在「全局 ↔ 某个项目」之间切换（空串 = 全局）。

        `from_project` 是**调用方当前所在的范围**，同时就是权限边界：只有在当前范围
        里看得见的条目才允许迁移 —— 项目视图里动不了全局条目（它属于所有项目，
        改动入口收在全局视图），与"项目视图里全局条目只读"是同一套口径。

        返回 None 表示条目不存在、或不在调用方的当前范围。

        目标范围已有同 (slot, key) 的条目时抛 ``ValueError``：静默覆盖会凭空丢掉一条
        用户看得见的记忆，而"该留哪条"是置信度与来源的取舍，属于智能整理的职责，
        不该在一次范围切换里替用户决定。
        """
        store = self._require_store()
        entry = await store.get_any(tenant_id, user_id, entry_id)
        if entry is None:
            return None
        current = str(getattr(entry, "project", "") or "")
        if current != (from_project or ""):
            return None
        target = (to_project or "").strip()
        if target == current:
            return entry

        slot = _slot_value(entry.slot)
        if await store.get_by_key(
            tenant_id, user_id, slot, entry.item_key, project=target
        ):
            raise ValueError(
                f"target scope already has a memory with key '{entry.item_key}'"
            )
        try:
            return await store.move_scope(tenant_id, user_id, entry_id, current, target)
        except Exception as e:
            # 并发下唯一约束可能在"查重"之后才被顶住：转成可读的业务错误。
            # 其它异常（连接失败等）原样抛出 —— 别把基础设施问题说成用户输入有误。
            if "unique" in type(e).__name__.lower():
                raise ValueError(
                    f"target scope already has a memory with key '{entry.item_key}'"
                ) from None
            raise

    async def forget_by_key(
        self,
        tenant_id: int,
        user_id: str,
        item_key: str,
        slot: str | None = None,
        project: str = "",
    ) -> int:
        """按 key 删除（可限定槽位）；返回删除条数。C3：project 参与过滤。"""
        removed: int = await self._require_store().soft_delete_by_key(
            tenant_id,
            user_id,
            item_key,
            slot,
            project=project,
            retention_days=settings.memory_tombstone_days,
        )
        return removed

    async def clear_all(self, tenant_id: int, user_id: str, project: str = "") -> int:
        """清空**某项目**的全部记忆（隐私出口；project 空 = 只清"未分组"）。"""
        removed: int = await self._require_store().soft_delete_all(
            tenant_id,
            user_id,
            project=project,
            retention_days=settings.memory_tombstone_days,
        )
        return removed

    async def search(
        self,
        tenant_id: int,
        user_id: str,
        query: str,
        top_k: int = 10,
        slot: str | None = None,
        project: str = "",
    ) -> dict[str, Any]:
        """检索记忆：L2 条目 + L3 摘要两个独立结果区。

        ``results`` 是 L2 记忆条目（优先语义匹配，嵌入不可用时降级关键词）；
        ``summaries`` 是同一 query 在对话摘要里的命中。``mode`` 让前端如实标注
        本次是语义还是关键词匹配 —— 两者结果质量差别很大，不该让用户以为一直是
        语义检索。``count`` 只计 L2 命中（``summary_count`` 单列 L3）。
        """
        q = (query or "").strip()
        if not q:
            raise ValueError("query is required")
        store = self._require_store()
        # 项目视图下并入全局条目：用户搜"编辑器偏好"时，所有项目通用的那条也该命中。
        items = await store.list(
            tenant_id, user_id, slot=slot, project=project,
            include_global=bool(project),
        )

        qvec = await self._embed(q)
        hits: list[tuple[Any, float, float]] = []
        mode = "keyword"

        if qvec:
            scorer = CosineScorer(qvec)
            needle = q.lower()
            for item in items:
                if not item.embedding:
                    # 写入时嵌入失败（_embed fail-soft 返回 None）的条目没有向量：
                    # 语义模式此前直接跳过，导致 remember 写入的条目搜不到。
                    # 对这类条目做一次关键词子串兜底（低分排在最后）。
                    hay = f"{item.item_key} {item.item_value}".lower()
                    if needle in hay:
                        hits.append((item, 0.0, float(item.confidence)))
                    continue
                sim = scorer.score(item.embedding)
                if sim < SIMILARITY_THRESHOLD:
                    continue
                score = rerank_score(
                    sim,
                    item.confidence,
                    item.last_accessed_at,
                    item.status != "active",
                )
                hits.append((item, sim, score))
            if hits:
                mode = "semantic"
                hits.sort(key=lambda t: -t[2])
            else:
                # 有向量但没有任何条目过阈值 ⇒ 退回关键词，避免"有嵌入却整片空结果"。
                mode = "keyword"
                for item in items:
                    hay = f"{item.item_key} {item.item_value}".lower()
                    if needle in hay:
                        hits.append((item, 0.0, float(item.confidence)))
        else:
            needle = q.lower()
            for item in items:
                hay = f"{item.item_key} {item.item_value}".lower()
                if needle in hay:
                    hits.append((item, 0.0, float(item.confidence)))

        hits = hits[: max(1, int(top_k))]

        # 命中即引用：被检索到的条目记账，供整理判断「哪些记忆真的有用」。
        hit_ids = [h[0].id for h in hits]
        if hit_ids:
            try:
                await store.touch(hit_ids)
            except Exception as e:  # 记账失败不影响本次结果
                logger.warning("memory touch failed: %s", e)

        results = []
        for item, sim, score in hits:
            payload = self._entry_dict(item)
            payload["similarity"] = round(float(sim), 4)
            payload["score"] = round(float(score), 4)
            results.append(payload)

        # L3 区：「我记下的条目」与「历史对话片段」是两种东西，混在一个列表里
        # 用户无法判断某条到底来自哪里，也就无从决定该编辑还是该忽略。
        summaries: list[dict[str, Any]] = []
        # L3 的检索模式**如实透出**（M22）：`recall_summaries` 已经算好了
        # `semantic` / `recent` / `keyword` / `empty`，但这里过去只取 `summaries`、
        # 把 `mode` 丢掉 —— 前端因此回答不了"这批摘要是怎么被选出来的"。
        #
        # 它与上面那个 `mode`（L2 的检索模式）**不是一回事**，所以用独立字段
        # `summary_mode`，既不合并也不覆盖：两条链路的模式可以同时不同（例如 L2 走了
        # 关键词、L3 走了向量）。L3 失败时保持 `empty` —— 那是"没拿到"，不是"最近"。
        summary_mode = "empty"
        if self._summary_store is not None:
            try:
                data = await self.recall_summaries(tenant_id, user_id, q, top_k=top_k)
                summaries = data["summaries"]
                summary_mode = str(data.get("mode") or "empty")
            except Exception as e:  # L3 是增强项，失败不该让整个检索失败
                logger.warning("L3 search failed (fail-soft): %s", e)

        return {
            "query": q,
            "mode": mode,
            "count": len(results),
            "results": results,
            "summaries": summaries,
            "summary_count": len(summaries),
            "summary_mode": summary_mode,
        }

    # ── L2 个性化设置档案卡（user_memory_profile）───────────────────

    async def update_profile(
        self,
        tenant_id: int,
        user_id: str,
        slot: SlotType,
        item_key: str,
        item_value: Any,
        confidence: int = 50,
        source: SourceType = SourceType.DERIVED,
    ) -> ProfileUpdateResult:
        """更新用户个性化设置（档案卡）。"""
        card = self._require_profile_card()
        result: ProfileUpdateResult = await card.upsert_item(
            tenant_id=tenant_id,
            user_id=user_id,
            slot=slot,
            item_key=item_key,
            item_value=item_value,
            confidence=confidence,
            source=source,
        )
        return result

    async def forget(
        self,
        tenant_id: int,
        user_id: str,
        slot: SlotType,
        item_key: str,
    ) -> bool:
        """删除个性化设置条目。"""
        card = self._require_profile_card()
        removed: bool = await card.delete_item(
            tenant_id=tenant_id,
            user_id=user_id,
            slot=slot,
            item_key=item_key,
        )
        return removed

    # ── L3 摘要 ─────────────────────────────────────────────────────

    async def save_summary(
        self,
        tenant_id: int,
        user_id: str,
        session_id: str,
        messages: list[dict[str, Any]],
        turn_start: int = 0,
        turn_end: int = 0,
    ) -> dict[str, Any]:
        """把一批消息巩固为一条 L3 摘要。

        没有 consolidator 时 **fail loud**：静默丢弃摘要会让「记忆为什么没生效」
        变成一个查不出来的问题（此前装配串位时正是如此）。
        """
        if self._consolidator is None:
            raise RuntimeError("consolidator not bound; cannot save summary")
        result = await self._consolidator.consolidate(
            tenant_id, user_id, session_id, messages, turn_start, turn_end
        )
        return {
            "error": result.error or None,
            "summary": result.summary.to_dict() if result.summary else None,
            "deduplicated": result.deduplicated,
            "skipped": result.skipped,
        }

    async def list_summaries(
        self,
        tenant_id: int,
        user_id: str,
        limit: int = 50,
    ) -> dict[str, Any]:
        """列出 L3 摘要（记忆页「摘要」区）。"""
        if self._summary_store is None:
            return {"summaries": [], "count": 0}
        items = await self._summary_store.list_active(tenant_id, user_id, limit)
        return {
            "summaries": [s.to_dict() for s in items],
            "count": len(items),
        }

    async def recall_summaries(
        self,
        tenant_id: int,
        user_id: str,
        query: str,
        top_k: int = 5,
    ) -> dict[str, Any]:
        """在 L3 摘要中做语义检索。

        优先委托摘要库自己的 ``recall``（真实实现带查询缓存与向量检索）；实现没有
        这个能力时（例如内存替身）退化为「取最近 + 本层算相似度」。两条路径返回同一
        形状，调用方不必区分自己拿到的是哪一种。
        """
        store = self._summary_store
        if store is None:
            return {"summaries": [], "count": 0, "mode": "empty"}

        q = (query or "").strip()

        delegated = getattr(store, "recall", None)
        if delegated is not None:
            scope = Scope(tenant_id=tenant_id, user_id=user_id, session_id="")
            raw = await delegated(scope=scope, query=q, top_k=top_k)
            if not raw:
                return {"summaries": [], "count": 0, "mode": "empty"}

            def _as_dict(item: Any) -> dict[str, Any]:
                """RecalledItem → 与 ``SummaryEntry.to_dict`` 同形的字典。

                A4 修复：必须带上 `score` —— 此前这里漏了它，而 `recall` 又硬编码
                `score=0.0`，两处叠加导致注入 prompt 的 `(score 0.00)` **恒为 0**
                （`SummaryStore.recall` 明明算出了 final_score）。
                """
                return {
                    "id": getattr(item, "id", ""),
                    "session_id": getattr(item, "session_id", ""),
                    "content": getattr(item, "content", ""),
                    "topics": list(getattr(item, "topics", None) or []),
                    "entities": dict(getattr(item, "entities", None) or {}),
                    "turn_range": list(getattr(item, "turn_range", (0, 0))),
                    "access_count": getattr(item, "access_count", 0),
                    "last_accessed_at": getattr(item, "last_accessed_at", None),
                    "created_at": getattr(item, "created_at", 0.0),
                    "score": float(getattr(item, "score", 0.0) or 0.0),
                    "has_embedding": getattr(item, "embedding", None) is not None,
                    "status": getattr(item, "status", "active"),
                }

            # mode 如实：只有"按查询向量筛过"的条目才算 semantic。
            # 过去这条分支无论后端有没有真的做语义检索都报 semantic —— 而 L3 的向量当时
            # 既不在 PG 里、Milvus 又默认不启动，前端因此一直显示"语义模式"。
            sources = {getattr(i, "source", "recent") for i in raw}
            mode = "semantic" if "vector" in sources else "recent"

            return {
                "summaries": [_as_dict(i) for i in raw],
                "count": len(raw),
                "mode": mode,
            }

        ordered: list[Any] = []
        if not q:
            # 「取最近」一条向量都用不上，没必要为此拉满 200 行再切片。
            items = await store.list_active(tenant_id, user_id, max(1, int(top_k)))
            if not items:
                return {"summaries": [], "count": 0, "mode": "empty"}
            ordered = list(items)
            mode = "recent"
        else:
            items = await store.list_active(
                tenant_id, user_id, 200, with_embedding=True
            )
            if not items:
                return {"summaries": [], "count": 0, "mode": "empty"}
            qvec = await self._embed(q)
            if qvec:
                mode = "semantic"
                # 同口径才可比：这条是 Redis 不可用时才走到的退化分支，跨模型/跨维度的
                # 余弦会给出一个看着合理却没有意义的排名（迁移 0020 的理由）。
                model_tag = active_embedding_model()
                scorer = CosineScorer(qvec)
                scored = []
                skipped: list[Any] = []
                for item in items:
                    if not item.embedding:
                        continue
                    recorded = (item.embedding_model, item.embedding_dim)
                    if not same_vector_space(*recorded, model=model_tag, dim=len(qvec)):
                        skipped.append(recorded)
                        continue
                    sim = scorer.score(item.embedding)
                    # 阈值走 L3 自己的配置（`memory_summary_min_cosine`），不是 L2 那条
                    # `SIMILARITY_THRESHOLD`：走到这一支只是因为 Redis 不可用，摘要召回的
                    # 松紧不该因此悄悄变一档。
                    if sim < float(settings.memory_summary_min_cosine):
                        continue
                    scored.append((item, sim))
                report_space_mismatch(skipped, model=model_tag, dim=len(qvec))
                scored.sort(key=lambda t: -t[1])
                ordered = [s[0] for s in scored[:top_k]]
            else:
                mode = "keyword"
                needle = q.lower()
                ordered = [
                    i for i in items
                    if needle in f"{i.content} {' '.join(i.topics or [])}".lower()
                ][:top_k]

        summaries = [item.to_dict() for item in ordered]
        if ordered:
            try:
                for item in ordered:
                    await self._summary_store.touch(item.id)
            except Exception as e:
                logger.warning("summary touch failed: %s", e)
        return {"summaries": summaries, "count": len(summaries), "mode": mode}

    async def recall(
        self,
        tenant_id: int,
        user_id: str,
        query: str = "",
        top_k: int = 5,
        exclude_turn_range: tuple[int, int] | None = None,
        slots: list[str] | None = None,
        project: str = "",
    ) -> RecallResult:
        """召回记忆（L2 条目 + L3 摘要），供提示词注入。

        L2 与 L3 都 fail-soft：记忆是增强项，不该因为它挂掉就阻断整轮对话。

        C3：L2 按 `project` 隔离（空 = 全局）；具名项目下**并入全局条目**——全局记忆
        是"所有项目通用"的，项目里当然要注入。L3 是**会话级**摘要，不受 project 影响。
        """
        # ── L2 ──
        profile_items: list[Any] = []
        try:
            if self._store is not None:
                profile_items = await self._store.list(
                    tenant_id, user_id, project=project,
                    include_global=bool(project),
                )
                if slots:
                    # 按分类收窄：用户在对话里显式表达了「只带上偏好」这类意图
                    wanted = {str(s) for s in slots}
                    profile_items = [
                        i for i in profile_items if _slot_value(i.slot) in wanted
                    ]
        except Exception as e:
            logger.warning("L2 recall failed: %s", e)

        # 个性化设置（user_memory_profile）与长期记忆（user_memory_entries）都要参与
        # 注入：前者是引擎提炼的稳定偏好，后者是用户显式管理的记忆，对一轮对话的
        # 价值是同等的。ProfileItem 与 MemoryEntry 的字段名一致（slot / item_key /
        # item_value / confidence / source），因此可以共用同一个序列化器。
        if self._profile_card is not None:
            try:
                profile_items += await self._profile_card.get_profile(
                    tenant_id, user_id
                )
            except Exception as e:
                logger.warning("L2 profile-card recall failed: %s", e)

        profile_block = self._serialize_entries(profile_items)

        # ── L3 ──
        summary_items: list[RecalledItem] = []
        if self._summary_store is not None and query:
            try:
                data = await self.recall_summaries(
                    tenant_id, user_id, query, top_k=top_k
                )
                for raw in data["summaries"]:
                    turn_range = cast(
                        tuple[int, int], tuple(raw.get("turn_range") or (0, 0))
                    )
                    if exclude_turn_range and self._is_turn_range_overlap(
                        turn_range, exclude_turn_range
                    ):
                        continue
                    summary_items.append(
                        RecalledItem(
                            id=raw.get("id", ""),
                            content=raw.get("content", ""),
                            topics=list(raw.get("topics") or []),
                            entities=dict(raw.get("entities") or {}),
                            turn_range=turn_range,
                            session_id=raw.get("session_id", ""),
                            access_count=raw.get("access_count", 0),
                            last_accessed_at=raw.get("last_accessed_at") or 0.0,
                            created_at=raw.get("created_at") or 0.0,
                            # A4 修复：此前硬编码 0.0，把上游算好的 final_score 丢掉，
                            # 于是注入 prompt 的 `(score 0.00)` 恒为 0。
                            score=float(raw.get("score") or 0.0),
                        )
                    )
            except Exception as e:
                logger.warning("L3 recall failed (fail-soft, empty L3): %s", e)
                summary_items = []

        return RecallResult(
            profile_block=profile_block,
            summary_items=summary_items,
        )

    @staticmethod
    def _is_turn_range_overlap(
        range_a: tuple[int, int],
        range_b: tuple[int, int],
    ) -> bool:
        """判断两个 turn_range 是否重叠。"""
        start_a, end_a = range_a
        start_b, end_b = range_b
        return start_a <= end_b and start_b <= end_a

    # ── 冲突裁决 ─────────────────────────────────────────────────────

    async def _register_conflict(
        self,
        tenant_id: int,
        user_id: str,
        slot: str,
        key: str,
        old_value: Any,
        new_value: Any,
        source: str,
        conflict_id: str | None = None,
        project: str = "",
    ) -> dict[str, Any]:
        """登记待裁决冲突：先落 Redis（多副本共享），失败则只留进程内。

        进程内那份不是缓存，而是**降级路径** —— Redis 不可用或未配置时，
        当前实例至少仍能看见并裁决自己产生的冲突，而不是整块能力消失。
        """
        # 冲突 ID 必须跨副本唯一且不可预测；显式 ID 仅用于迁移兼容和测试。
        cid = conflict_id or f"cfl_{secrets.token_urlsafe(32)}"
        record = {
            "conflict_id": cid,
            "slot": slot,
            "key": key,
            "old_value": old_value,
            "new_value": new_value,
            "source": source,
            "status": "pending",
            "tenant_id": tenant_id,
            "user_id": user_id,
            # C3：冲突也带项目维 —— 裁决时要定位回**同一个项目**的那条记忆
            "project": project,
            "created_at": time.time(),
        }
        self._conflicts[cid] = record
        # persisted=False 表示「只存在于本副本」（Redis 未配置或写失败）。
        # 它是 list_conflicts_shared 判断「本地这份要不要补进结果」的依据 ——
        # 已落盘的以 Redis 为准，否则别的副本裁决后本副本仍会当作待办展示。
        record["persisted"] = False
        if self._conflict_manager is not None:
            try:
                persisted = await self._conflict_manager.register_conflict(
                    MemoryConflict(
                        conflict_id=cid,
                        slot=SlotType(slot),
                        item_key=key,
                        old_value=old_value,
                        new_value=new_value,
                        source=SourceType(source),
                        tenant_id=tenant_id,
                        user_id=user_id,
                        created_at=record["created_at"],
                        project=project,
                    )
                )
                record["persisted"] = bool(persisted)
            except Exception as e:
                logger.warning(
                    "Failed to persist conflict %s to Redis (in-process only): %s",
                    cid,
                    e,
                )
        return record

    async def list_conflicts_shared(
        self,
        tenant_id: int,
        user_id: str,
    ) -> list[dict[str, Any]]:
        """待裁决冲突的**跨副本**视图：以 Redis 为准，并入本地未落盘的部分。

        ``list_conflicts`` 保持同步（纯读进程内视图）；需要跨副本一致性的调用方
        （API 层，本身就是 async）用这个方法。
        """
        if self._conflict_manager is None:
            return self.list_conflicts(tenant_id, user_id)
        try:
            remote = await self._conflict_manager.get_pending_conflicts(
                tenant_id, user_id
            )
        except Exception as e:
            logger.warning(
                "Redis conflict list failed, falling back to local view: %s", e
            )
            return self.list_conflicts(tenant_id, user_id)

        merged: dict[str, dict[str, Any]] = {}
        for conflict in remote:
            if (
                conflict.tenant_id != tenant_id
                or conflict.user_id != user_id
            ):
                continue
            merged[conflict.conflict_id] = {
                "conflict_id": conflict.conflict_id,
                "slot": conflict.slot.value,
                "key": conflict.item_key,
                "old_value": conflict.old_value,
                "new_value": conflict.new_value,
                "source": conflict.source.value,
                "status": "pending",
                "tenant_id": conflict.tenant_id,
                "user_id": conflict.user_id,
                "project": str(getattr(conflict, "project", "") or ""),
                "created_at": conflict.created_at,
            }
        # 只补「没能落到共享存储」的那些（persisted=False）。已落盘的一律以 Redis
        # 为准 —— 否则别的副本裁决/忽略之后，本副本仍会把它当作待办展示，
        # 而用户在该副本上无论怎么点都不会让它消失。
        for local in self.list_conflicts(tenant_id, user_id):
            if not local.get("persisted"):
                merged.setdefault(local["conflict_id"], local)
        return list(merged.values())

    async def _load_conflict(
        self, conflict_id: str, tenant_id: int, user_id: str
    ) -> dict[str, Any] | None:
        """从 Redis 取回调用者 scope 内的冲突（可能是其他副本登记的）。"""
        if self._conflict_manager is None:
            return None
        try:
            c = await self._conflict_manager.get_conflict(
                conflict_id, tenant_id, user_id
            )
        except Exception as e:
            logger.warning("Failed to load conflict %s from Redis: %s", conflict_id, e)
            return None
        if (
            c is None
            or c.conflict_id != conflict_id
            or c.tenant_id != tenant_id
            or c.user_id != user_id
        ):
            return None
        return {
            "conflict_id": c.conflict_id,
            "slot": c.slot.value,
            "key": c.item_key,
            "old_value": c.old_value,
            "new_value": c.new_value,
            "source": c.source.value,
            "status": "pending",
            "tenant_id": c.tenant_id,
            "user_id": c.user_id,
            "project": str(getattr(c, "project", "") or ""),
            "created_at": c.created_at,
        }

    def list_conflicts(
        self,
        tenant_id: int,
        user_id: str,
    ) -> list[dict[str, Any]]:
        """列出待裁决的记忆冲突（按租户/用户隔离）。

        同步方法：冲突存在进程内的映射里，没有任何 IO 可等待。写成 async 只会让
        调用方多写一个 await —— 漏掉时得到的是「coroutine 没有 len()」这种与语义
        毫不相干的报错。
        """
        return [
            c for c in self._conflicts.values()
            if c["status"] == "pending"
            and c["tenant_id"] == tenant_id
            and c["user_id"] == user_id
        ]

    @staticmethod
    def _conflict_matches_scope(
        record: dict[str, Any] | None, conflict_id: str, tenant_id: int, user_id: str
    ) -> bool:
        return (
            record is not None
            and tenant_id is not None
            and bool(user_id)
            and record.get("conflict_id") == conflict_id
            and record.get("tenant_id") == tenant_id
            and record.get("user_id") == user_id
        )

    async def resolve_conflict(
        self,
        conflict_id: str,
        tenant_id: int,
        user_id: str,
        resolution: str,
        manual_value: Any = None,
    ) -> dict[str, Any]:
        """在调用者 scope 内裁决冲突：keep_old / adopt_new / manual。

        裁决后把结果写回 L2，并把该值提升为「用户确认」。
        """
        # 兼容两种命名：早期 API 用 adopt_new，前端曾用 use_new。
        if resolution == "use_new":
            resolution = "adopt_new"
        if resolution not in ("keep_old", "adopt_new", "manual"):
            raise ValueError("invalid resolution: must be keep_old, adopt_new or manual")

        record = self._conflicts.get(conflict_id)
        if record is None and self._conflict_manager is not None:
            # 可能是别的副本登记的 —— 取回来，否则用户在这个副本上裁决不了
            record = await self._load_conflict(conflict_id, tenant_id, user_id)
        if not self._conflict_matches_scope(record, conflict_id, tenant_id, user_id):
            raise ValueError(f"conflict not found: {conflict_id}")
        # `_conflict_matches_scope` 只做布尔判定，不负责类型收窄；到这里 record
        # 必然非 None（否则匹配函数会返回 False），显式断言给 mypy 看。
        assert record is not None

        store = self._require_store()
        if resolution == "keep_old":
            resolved_value = record["old_value"]
        elif resolution == "adopt_new":
            resolved_value = record["new_value"]
        else:
            resolved_value = manual_value

        target = await store.get_by_key(
            record["tenant_id"],
            record["user_id"],
            record["slot"],
            record["key"],
            project=str(record.get("project") or ""),
        )
        if target is not None:
            embedding = await self._embed(f"{record['key']}: {resolved_value}")
            await store.update(
                record["tenant_id"],
                record["user_id"],
                target.id,
                project=str(record.get("project") or ""),
                item_value=resolved_value,
                confidence=100,
                source="user_confirmed",
                embedding=embedding,
                embedding_set=True,
            )

        record["status"] = "resolved"
        record["resolution"] = resolution
        record["resolved_value"] = resolved_value
        self._conflicts.pop(conflict_id, None)

        # 从共享存储摘除，否则其他副本仍会把它当作待裁决项返回。
        # ConflictManager 只认 keep_old / use_new / manual（它没有 adopt_new）。
        if self._conflict_manager is not None:
            try:
                await self._conflict_manager.resolve_conflict(
                    conflict_id,
                    tenant_id,
                    user_id,
                    "use_new" if resolution == "adopt_new" else resolution,
                    manual_value,
                )
            except Exception as e:
                logger.warning(
                    "Failed to drop conflict %s from Redis: %s", conflict_id, e
                )

        logger.info("Conflict %s resolved: %s", conflict_id, resolution)
        return {
            "conflict_id": conflict_id,
            "status": "resolved",
            "resolution": resolution,
            "resolved_value": resolved_value,
            "slot": record["slot"],
            "key": record["key"],
        }

    async def delete_conflict(
        self, conflict_id: str, tenant_id: int, user_id: str
    ) -> bool:
        """在调用者 scope 内否认冲突（不改变记忆内容）。"""
        record = self._conflicts.get(conflict_id)
        if record is None and self._conflict_manager is not None:
            record = await self._load_conflict(conflict_id, tenant_id, user_id)
        if not self._conflict_matches_scope(record, conflict_id, tenant_id, user_id):
            return False

        local = self._conflicts.pop(conflict_id, None) is not None
        if self._conflict_manager is not None:
            try:
                remote = await self._conflict_manager.delete_conflict(
                    conflict_id, tenant_id, user_id
                )
                return bool(remote or local)
            except Exception as e:
                logger.warning(
                    "Failed to drop conflict %s from Redis: %s", conflict_id, e
                )
        return local

    # ── 智能整理 ─────────────────────────────────────────────────────

    async def maybe_schedule_organize(
        self, tenant_id: int, user_id: str, project: str = ""
    ) -> bool:
        """C5：按阈值决定**是否现在**触发一次整理（三个条件任一满足）。

        * 条目数 ≥ `memory_organize_min_entries`；
        * 距上次触发 ≥ `memory_organize_interval_seconds`；
        * 自上次触发以来的累积回合数 ≥ `memory_organize_min_turns`。

        走 `start_organize` 的**单飞行**：并发调用只有一个真正起任务，其余拿到
        `already_running` —— 此时**不重置记账**，否则阈值会被"看起来触发了"抹掉。

        空 project（未分组）与具名项目同等对待：它也会累积条目与回合。
        """
        if not settings.memory_organize_auto or self._store is None:
            return False

        key = (tenant_id, user_id, project)
        meta = self._organize_meta.setdefault(key, {"turns": 0, "last_at": 0.0})
        meta["turns"] = int(meta.get("turns", 0)) + 1

        try:
            entries = await self._store.count(tenant_id, user_id, project=project)
        except Exception as e:  # 计数失败不该打断回合收尾
            logger.warning("organize scheduler: count failed: %s", e)
            return False

        interval = int(getattr(settings, "memory_organize_interval_seconds", 0) or 0)
        last_at = float(meta.get("last_at") or 0.0)
        due = (
            entries >= int(settings.memory_organize_min_entries)
            or meta["turns"] >= int(settings.memory_organize_min_turns)
            or (interval > 0 and last_at > 0 and (time.time() - last_at) >= interval)
        )
        if not due:
            return False

        result = await self.start_organize(tenant_id, user_id, project)
        if not result.get("started"):
            return False

        meta["turns"] = 0
        meta["last_at"] = time.time()
        logger.info(
            "organize scheduled automatically: tenant=%s user=%s project=%r entries=%d",
            tenant_id,
            user_id,
            project,
            entries,
        )
        return True

    async def organize_now(
        self, tenant_id: int, user_id: str, project: str = ""
    ) -> OrganizeResult:
        """同步执行一次整理：补向量 → 合并近重复 → 归档陈旧 → 淘汰超限。

        顺序有意如此：先补向量，近重复才可能被识别出来（无向量的条目无法比较）。

        C3：整理**作用在单个项目内**（`project` 空 = 未分组）—— 不按项目分组会把 A 项目的
        条目当成 B 项目的重复项合并掉。
        """
        store = self._require_store()
        result = OrganizeResult()
        items = await store.list(
            tenant_id, user_id, include_archived=False, project=project
        )

        # ① 补向量
        for item in items:
            if item.embedding:
                continue
            vec = await self._embed(f"{item.item_key}: {item.item_value}")
            if vec is None:
                continue
            try:
                await store.update(
                    tenant_id, user_id, item.id,
                    project=project,
                    embedding=vec, embedding_set=True,
                )
                item.embedding = vec
                result.backfilled += 1
            except Exception as e:
                result.errors.append(f"backfill {item.id}: {e}")

        # ② 合并近重复：保留置信度高的那条。
        # 比较是纯 CPU（最坏 N²/2 次 1536 维点积，N = memory_profile_max_items），
        # 且内层一个 await 都没有 —— 实测 N=200 时在事件循环上要连续阻塞约 2 秒，
        # 那期间**同一个 worker 上所有并发请求都停在原地**（整理是后台任务，
        # 但它卡的是前台）。所以计划放线程里算，删除回到 loop 上执行
        # （存储层不保证线程安全）。
        victims, survivors = await asyncio.to_thread(_plan_near_duplicate_merge, items)
        for victim in victims:
            try:
                await store.delete(tenant_id, user_id, victim.id, project=project)
                result.merged += 1
            except Exception as e:
                result.errors.append(f"merge {victim.id}: {e}")

        # ③ 归档陈旧低置信条目
        now = datetime.now(UTC)
        for item in survivors:
            if item.confidence >= 60:
                continue
            ref = item.last_accessed_at or item.updated_at or item.created_at
            if not isinstance(ref, datetime):
                continue
            if ref.tzinfo is None:
                ref = ref.replace(tzinfo=UTC)
            if (now - ref).days <= settings.memory_archive_days:
                continue
            try:
                await store.archive(item.id)
                result.archived += 1
            except Exception as e:
                result.errors.append(f"archive {item.id}: {e}")

        # ④ 淘汰超限
        result.evicted = await self._evict_over_limit(
            tenant_id, user_id, project=project
        )
        return result

    async def start_organize(
        self,
        tenant_id: int,
        user_id: str,
        project: str = "",
    ) -> dict[str, Any]:
        """异步触发整理（单飞行：**同一项目**并发触发时返回 already_running）。

        C3：单飞行的键含 `project` —— 否则 A 项目在整理时，B 项目会被误判成"已在运行"
        而永远排不上队。
        """
        key = (tenant_id, user_id, project)
        task = self._organize_tasks.get(key)
        if task is not None and not task.done():
            return {
                "started": False,
                "reason": "already_running",
                "status": self.organize_status(tenant_id, user_id, project),
            }

        self._organize_state[key] = {
            "running": True,
            "started_at": time.time(),
            "finished_at": None,
            "result": None,
            "error": None,
        }
        self._organize_tasks[key] = asyncio.create_task(
            self._run_organize(tenant_id, user_id, project)
        )
        return {
            "started": True,
            "status": self.organize_status(tenant_id, user_id, project),
        }

    async def _run_organize(
        self, tenant_id: int, user_id: str, project: str = ""
    ) -> None:
        key = (tenant_id, user_id, project)
        state = self._organize_state.setdefault(key, {})
        try:
            result = await self.organize_now(tenant_id, user_id, project=project)
            state.update(
                {
                    "running": False,
                    "finished_at": time.time(),
                    "result": {
                        "backfilled": result.backfilled,
                        "merged": result.merged,
                        "archived": result.archived,
                        "evicted": result.evicted,
                        "errors": result.errors,
                    },
                }
            )
        except Exception as e:
            logger.error("organize failed: %s", e)
            state.update(
                {"running": False, "finished_at": time.time(), "error": str(e)}
            )

    def organize_status(
        self, tenant_id: int, user_id: str, project: str = ""
    ) -> dict[str, Any]:
        """整理任务状态（从未运行过时返回空态）。C3：按项目分别记账。"""
        state = self._organize_state.get((tenant_id, user_id, project), {})
        return {
            "running": bool(state.get("running", False)),
            "started_at": state.get("started_at"),
            "finished_at": state.get("finished_at"),
            "result": state.get("result"),
            "error": state.get("error"),
        }

    # ── 辅助 ─────────────────────────────────────────────────────────

    async def _find_near_duplicate(
        self,
        tenant_id: int,
        user_id: str,
        embedding: list[float],
        exclude_key: str | None = None,
        slot: str | None = None,
        project: str = "",
    ) -> Any | None:
        """在**同一项目内**查找近重复（cosine > NEAR_DUPLICATE_THRESHOLD）。

        C3：跨项目比较会把"另一个项目里的相似条目"误报成本项目的重复项。
        """
        try:
            items = await self._require_store().list(
                tenant_id, user_id, include_archived=False, slot=slot, project=project
            )
        except Exception:
            return None
        scorer = CosineScorer(embedding)
        for item in items:
            if exclude_key is not None and item.item_key == exclude_key:
                continue
            if not item.embedding:
                continue
            if scorer.score(item.embedding) > NEAR_DUPLICATE_THRESHOLD:
                return item
        return None

    async def _evict_over_limit(
        self, tenant_id: int, user_id: str, project: str = ""
    ) -> int:
        """超过条目上限时淘汰：优先淘汰「派生 + 低置信 + 久未引用」的条目。

        用户确认过的条目（source=user_confirmed）最后才动 —— 它们是人明确要求记住的。
        C3：**上限按项目计**（否则一个项目的条目会把另一个项目的额度挤掉）。

        走 `list_evictable` 而不是 `list`：这里只用到 id/置信度/来源/最近引用时间，
        而 `list` 会把每条的 1536 维 JSONB 向量反序列化一遍 —— 这个路径**每次写入
        都要跑一次**（`upsert` 收尾），白解析 200 条向量是纯浪费。
        """
        store = self._require_store()
        limit = int(getattr(settings, "memory_profile_max_items", 0) or 0)
        if limit <= 0:
            return 0
        items = await store.list_evictable(tenant_id, user_id, project=project)
        overflow = len(items) - limit
        if overflow <= 0:
            return 0

        def eviction_rank(item: Any) -> tuple[Any, ...]:
            confirmed = 1 if _source_value(item.source) == "user_confirmed" else 0
            return (
                confirmed,                              # 确认过的排最后
                item.confidence,                        # 低置信的先走
                recency_decay(item.last_accessed_at),   # 久未引用的先走
            )

        victims = sorted(items, key=eviction_rank)[:overflow]
        evicted = 0
        for victim in victims:
            try:
                await store.delete(tenant_id, user_id, victim.id, project=project)
                evicted += 1
            except Exception as e:
                logger.warning("evict failed for %s: %s", victim.id, e)
        return evicted

    #: L2 记忆注入块的字节预算（超出即按优先级略过，并显式告知条数）
    _PROFILE_BLOCK_MAX_BYTES = 1500

    @staticmethod
    def _injection_rank(item: Any) -> tuple[int, int, float]:
        """注入优先级（越小越先注入）。

        与 `eviction_rank`（本类 `_evict_overflow` 内）**同源、方向相反**：淘汰时
        "最后走"的条目，注入时"最先给"。三级依据：
        1. `user_confirmed` 优先（用户显式确认过的最可信）；
        2. 置信度降序；
        3. 最近被引用（`last_accessed_at`）降序。
        """
        confirmed = (
            0 if _source_value(getattr(item, "source", "")) == "user_confirmed" else 1
        )
        confidence = int(getattr(item, "confidence", 0) or 0)
        # 此前这里直接 float(last_accessed_at)：PG timestamptz 回来的是 datetime，
        # 只要有任何一条 L2 条目就会在 _serialize_entries 里抛 TypeError，整个 recall 失败。
        last_used_dt = as_utc_datetime(getattr(item, "last_accessed_at", None))
        last_used = last_used_dt.timestamp() if last_used_dt is not None else 0.0
        return (confirmed, -confidence, -last_used)

    @classmethod
    def _serialize_entries(cls, items: list[Any]) -> str:
        """把 L2 记忆条目序列化为紧凑文本（≤ 字节预算），供提示词注入。

        A4 修复：此前是"全量拼接 + 超限**整段截断**" —— 截断线之后的条目（包括刚刚
        `remember` 写入的）会被无声丢掉。现在改为：**先按注入优先级排序，再按预算逐条
        挑选**，被略过的条目显式告知条数，让模型知道"还有记忆没给，可以检索"。
        """
        if not items:
            return "暂无用户档案信息"
        parts: list[str] = []
        used = 0
        omitted = 0
        for item in sorted(items, key=cls._injection_rank):
            slot = _slot_value(item.slot)
            source = _source_value(item.source)
            tag = "✓" if source == "user_confirmed" else "◇"
            line = (
                f"- {tag} [{slot}] {item.item_key}: {item.item_value} "
                f"(置信度:{item.confidence}%)"
            )
            size = len(line.encode("utf-8")) + 1  # +1：换行符
            if used + size > cls._PROFILE_BLOCK_MAX_BYTES:
                omitted += 1
                continue
            parts.append(line)
            used += size
        text = "\n".join(parts)
        if omitted:
            logger.info("Profile block budget reached, %d entries omitted", omitted)
            text += f"\n... (另有 {omitted} 条记忆未注入，可用 memory_search 检索)"
        return text

    @staticmethod
    def _serialize_profile(items: list[ProfileItem]) -> str:
        """把个性化设置档案卡序列化为紧凑文本（保留旧调用方）。"""
        if not items:
            return "暂无用户档案信息"
        parts = []
        for item in items:
            source_tag = "✓" if item.source == SourceType.USER_CONFIRMED else "◇"
            confirmed_tag = " [已确认]" if item.confirmed_at else ""
            parts.append(
                f"- {source_tag} [{item.slot.value}] {item.item_key}: {item.item_value} "
                f"(置信度:{item.confidence}%){confirmed_tag}"
            )
        text = "\n".join(parts)
        if len(text.encode("utf-8")) > 1500:
            text = text[:1400] + "\n... (已截断)"
        return text

    # ── 异步队列集成 ──────────────────────────────────────────────────

    async def _enqueue_consolidate(
        self,
        tenant_id: int,
        user_id: str,
        session_id: str,
        turn_count: int,
    ) -> None:
        """入队巩固任务（每回合完成后调用）。"""
        if not self._producer:
            return
        try:
            await self._producer.enqueue(
                task_type="memory_consolidate",
                tenant_id=tenant_id,
                payload={
                    "session_id": session_id,
                    "user_id": user_id,
                    "turn_count": turn_count,
                    "trigger": "turn_complete",
                },
                priority=0,
            )
        except Exception as e:
            logger.warning("Failed to enqueue consolidate task: %s", e)

    async def _enqueue_rollup(
        self,
        tenant_id: int,
        user_id: str,
        session_id: str,
    ) -> None:
        """入队 rollup 任务（会话结束时调用）。"""
        if not self._producer:
            return
        try:
            await self._producer.enqueue(
                task_type="memory_rollup",
                tenant_id=tenant_id,
                payload={
                    "session_id": session_id,
                    "user_id": user_id,
                    "trigger": "session_end",
                },
                priority=1,
            )
        except Exception as e:
            logger.warning("Failed to enqueue rollup task: %s", e)


def _new_memory_entry(
    tenant_id: int,
    user_id: str,
    slot: str,
    key: str,
    value: str,
    confidence: int,
    source: str,
    embedding: list[float] | None,
    project: str = "",
) -> Any:
    """构造 L2 条目（延迟导入，避免模块级循环依赖）。project 空 = 未分组（C3）。"""
    from app.memory.layers import MemoryEntry

    return MemoryEntry(
        id=new_entry_id(),
        tenant_id=tenant_id,
        user_id=user_id,
        slot=slot,
        item_key=key,
        item_value=value,
        confidence=confidence,
        source=source,
        embedding=embedding,
        access_count=0,
        last_accessed_at=None,
        status="active",
        created_at=None,
        updated_at=None,
        project=project,
    )


def _plan_near_duplicate_merge(items: list[Any]) -> tuple[list[Any], list[Any]]:
    """纯 CPU：把「近重复合并」算成 ``(该删的条目, 存活的条目)``，不做任何 IO。

    判定口径与阈值沿用原实现（``> NEAR_DUPLICATE_THRESHOLD`` 即视为同一件事，
    置信度高的留下、并列时留先入库的那条），区别只有两处：

    1. **每个向量只单位化一次**，内层做点积。余弦是尺度不变的，所以结论一致，
       但省掉了"每对比较都重算两遍模长 + 两次开方"—— 成对比较里同一个存活向量
       会被反复比 N 次，这部分原本是纯浪费。
    2. 删除失败时，被并入的那条**继续留在 survivors 里**参与后续归档/淘汰。
       原实现只在这种"库里没删掉"的情况下把新条目从 survivors 里漏掉，于是那条
       既没被删、也没被记账，要到下一轮整理才重新露面。

    放在线程里跑（见 `organize_now` ②），因为它内层没有任何 await。
    """
    units = [unit_vector(item.embedding) if item.embedding else None for item in items]
    survivors: list[int] = []
    victims: list[Any] = []

    for idx, item in enumerate(items):
        unit = units[idx]
        if unit is None:
            survivors.append(idx)
            continue
        duplicate_pos: int | None = None
        for kept_pos in survivors:
            kept_unit = units[kept_pos]
            if kept_unit is None:
                continue
            if dot_product(unit, kept_unit) <= NEAR_DUPLICATE_THRESHOLD:
                continue
            duplicate_pos = kept_pos
            break
        if duplicate_pos is None:
            survivors.append(idx)
            continue
        if item.confidence > items[duplicate_pos].confidence:
            victims.append(items[duplicate_pos])
            survivors = [p for p in survivors if p != duplicate_pos]
            survivors.append(idx)
        else:
            victims.append(item)

    return victims, [items[p] for p in survivors]


# ── 全局单例工厂 ──────────────────────────────────────────────────────────

_memory_service_instance: MemoryService | None = None

#: 装配失败的原因（`None` = 装配成功或还没走到装配）。
#:
#: 为什么需要它：`_start_memory_service()` 整段包在 `try/except` 里，任何一步失败
#: （缺连接池、缺表、嵌入链路不可用……）都只留一行 warning，于是
#: `get_service()` 恒为 `None`，而 runtime 里五处 `self._memory is not None` 守卫
#: 全部静默为假 —— 用户看到的是"记忆功能好像不存在"，日志里只有一句
#: "Memory service not available"。把原因记下来，健康检查与记忆 API 才能
#: 如实回答"为什么没有记忆"，而不是笼统的 503。
_memory_init_error: str | None = None


def set_memory_init_error(reason: str | None) -> None:
    """记录（或清除）记忆服务装配失败的原因。"""
    global _memory_init_error
    _memory_init_error = reason


def get_memory_init_error() -> str | None:
    """返回记忆服务装配失败的原因；`None` 表示没有失败记录。"""
    return _memory_init_error


def set_memory_service(svc: MemoryService) -> None:
    """设置全局 MemoryService 实例（应用启动时调用）。"""
    global _memory_service_instance
    _memory_service_instance = svc
    logger.info("MemoryService instance set globally")


def get_memory_service() -> MemoryService | None:
    """获取全局 MemoryService 实例。"""
    return _memory_service_instance


def get_service() -> MemoryService | None:
    """获取全局 MemoryService 实例（API 层便捷别名）。"""
    return _memory_service_instance


def create_memory_service(redis: Any = None, pool: Any = None) -> MemoryService:
    """创建 MemoryService 实例（便捷工厂函数）。"""
    store = None
    profile_card = None
    if pool is not None:
        from app.memory.profile import ProfileStore

        store = ProfileStore(pool)
    if redis is not None:
        profile_card = ProfileCard(redis)
    return MemoryService(
        store=store,
        profile_card=profile_card,
        session_meta_store=SessionMetaStore(),
    )
