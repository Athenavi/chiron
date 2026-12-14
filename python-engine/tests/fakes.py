"""测试共享假件（in-memory doubles）。

这些 fake 与真实持久层的**方法签名一一对应**，因此在测试里可以替换 asyncpg /
Milvus 实现而不改被测代码：``MemoryService`` 只依赖 ``ProfileStore`` 与
``SummaryStore`` 的方法契约，不依赖它们的具体实现。

此前 ``InMemoryProfileStore`` 在 ``test_memory_profile.py`` 与 ``test_memory_l3.py``
各写了一份（逐字相同），``InMemorySummaryStore`` 亦然。两份副本一旦漂移，
同一段被测逻辑会在两个文件里得到不同的结论 —— 所以集中到这里。

注意：``FakeEmbedder`` **不**放在这里 —— 各测试对「未映射文本」的期望不同
（有的要 fail-soft 存 NULL，有的要默认向量），强行合并会把测试意图藏进一个布尔开关。
"""

from __future__ import annotations

from datetime import UTC, datetime, timedelta

from app.memory.profile import EvictionRow


class InMemorySummaryStore:
    """``app.memory.summaries.SummaryStore`` 的内存实现（方法签名一致）。"""

    def __init__(self) -> None:
        self.by_id: dict[str, object] = {}

    def _active(self, tenant_id, user_id):
        return [
            e for e in self.by_id.values()
            if e.tenant_id == tenant_id and e.user_id == user_id and e.status == "active"
        ]

    async def insert(self, entry, embedding=None):
        from app.memory.summaries import compute_hash

        ch = entry.content_hash or compute_hash(
            entry.tenant_id, entry.user_id, entry.content
        )
        entry.content_hash = ch
        # 精确去重：同一 (tenant, user, content) 只保留一条
        for existing in self.by_id.values():
            if (
                existing.tenant_id == entry.tenant_id
                and existing.user_id == entry.user_id
                and existing.content_hash == ch
            ):
                return existing
        entry.created_at = datetime.now(UTC)
        if embedding:
            entry.embedding = embedding
        self.by_id[entry.id] = entry
        return entry

    async def get_by_id(self, tenant_id, user_id, summary_id):
        e = self.by_id.get(summary_id)
        return e if e and e.tenant_id == tenant_id and e.user_id == user_id else None

    async def get_by_hash(self, tenant_id, user_id, content_hash):
        for e in self.by_id.values():
            if (
                e.tenant_id == tenant_id
                and e.user_id == user_id
                and e.content_hash == content_hash
            ):
                return e
        return None

    async def list_active(self, tenant_id, user_id, limit=50, *, with_embedding=False):
        items = self._active(tenant_id, user_id)
        items.sort(
            key=lambda e: e.created_at or datetime.min.replace(tzinfo=UTC),
            reverse=True,
        )
        return items[:limit]

    async def touch(self, summary_id):
        e = self.by_id.get(summary_id)
        if e:
            e.access_count += 1
            e.last_accessed_at = datetime.now(UTC)

    async def archive(self, summary_id):
        e = self.by_id.get(summary_id)
        if e and e.status == "active":
            e.status = "archived"
            return True
        return False

    async def archive_expired(self, tenant_id, user_id, days):
        count = 0
        for e in self._active(tenant_id, user_id):
            ref = e.last_accessed_at or e.created_at
            if ref and (datetime.now(UTC) - ref).days > days:
                e.status = "archived"
                count += 1
        return count

    async def count_by_topic(self, tenant_id, user_id, topic):
        return len([e for e in self._active(tenant_id, user_id) if topic in e.topics])

    async def delete_all(self, tenant_id, user_id):
        ids = [
            k for k, v in self.by_id.items()
            if v.tenant_id == tenant_id and v.user_id == user_id
        ]
        for i in ids:
            del self.by_id[i]
        return len(ids)


def _project_of(entry: object) -> str:
    """条目的项目维（C3）：旧测试数据可能没有该属性 → 视为"未分组"。"""
    return str(getattr(entry, "project", "") or "")


class InMemoryProfileStore:
    """``app.memory.profile.ProfileStore`` 的内存实现（方法签名一致）。

    C3：所有方法都接受 `project`（空 = 未分组），语义与真实 store 一致 —— 它是**去重键**
    的一部分，且过滤发生在读取侧。
    """

    def __init__(self) -> None:
        self.by_key: dict[tuple, object] = {}
        self.by_id: dict[str, object] = {}

    def _key(self, tenant_id, user_id, slot, item_key, project=""):
        return (tenant_id, user_id, project, slot, item_key)

    async def list(
        self, tenant_id, user_id, include_archived=False, slot=None, project="",
        include_global=False,
    ):
        """列出条目。``include_global`` 与真实 store 同义：具名项目下并入全局条目。"""
        out = [
            e for e in self.by_key.values()
            if e.tenant_id == tenant_id
            and e.user_id == user_id
            and (
                _project_of(e) == project
                or (include_global and project and _project_of(e) == "")
            )
            and e.status != "deleted"
            and (include_archived or e.status == "active")
            and (slot is None or e.slot == slot)
        ]
        out.sort(
            key=lambda e: (
                e.slot,
                e.updated_at or datetime.min.replace(tzinfo=UTC),
            )
        )
        return out

    async def get_by_id(self, tenant_id, user_id, entry_id, project=""):
        e = self.by_id.get(entry_id)
        if e and e.tenant_id == tenant_id and e.user_id == user_id:
            return e if _project_of(e) == project else None
        return None

    async def get_any(self, tenant_id, user_id, entry_id):
        """不限 project 的按 id 取 —— 只给范围迁移用（见真实 store 同名方法）。"""
        e = self.by_id.get(entry_id)
        if e and e.tenant_id == tenant_id and e.user_id == user_id:
            return e
        return None

    async def move_scope(self, tenant_id, user_id, entry_id, from_project, to_project):
        """与真实 store 同义：有条件地换范围，唯一键冲突时抛 ValueError。"""
        e = self.by_id.get(entry_id)
        if e is None or e.tenant_id != tenant_id or e.user_id != user_id:
            return None
        if _project_of(e) != from_project:
            return None
        clash = self.by_key.get(
            self._key(tenant_id, user_id, e.slot, e.item_key, to_project)
        )
        if clash is not None and clash is not e:
            raise ValueError("duplicate key in target scope")
        self.by_key.pop(
            self._key(tenant_id, user_id, e.slot, e.item_key, _project_of(e)), None
        )
        e.project = to_project
        e.updated_at = datetime.now(UTC)
        self.by_key[
            self._key(tenant_id, user_id, e.slot, e.item_key, to_project)
        ] = e
        return e

    async def list_evictable(self, tenant_id, user_id, project=""):
        """与真实 `ProfileStore.list_evictable` 同形：只给淘汰要的四个字段。"""
        rows = [
            e for e in self.by_key.values()
            if e.tenant_id == tenant_id
            and e.user_id == user_id
            and _project_of(e) == project
            and e.status == "active"
        ]
        rows.sort(
            key=lambda e: (
                e.slot,
                e.updated_at or datetime.min.replace(tzinfo=UTC),
            )
        )
        return [
            EvictionRow(
                id=e.id,
                confidence=int(e.confidence),
                source=e.source,
                last_accessed_at=e.last_accessed_at,
            )
            for e in rows
        ]

    async def get_by_key(self, tenant_id, user_id, slot, item_key, project=""):
        return self.by_key.get(self._key(tenant_id, user_id, slot, item_key, project))

    async def count(self, tenant_id, user_id, project=""):
        return len([
            e for e in self.by_key.values()
            if e.tenant_id == tenant_id
            and e.user_id == user_id
            and _project_of(e) == project
            and e.status == "active"
        ])

    async def insert(self, entry):
        existing = self.by_key.get(
            self._key(
                entry.tenant_id,
                entry.user_id,
                entry.slot,
                entry.item_key,
                _project_of(entry),
            )
        )
        if existing is not None:
            # upsert 语义：保留原 id / 创建时间 / 访问计数
            entry.id = existing.id
            entry.access_count = existing.access_count
            entry.created_at = existing.created_at
            del self.by_id[existing.id]
        entry.updated_at = datetime.now(UTC)
        if entry.created_at is None:
            entry.created_at = entry.updated_at
        self.by_key[
            self._key(
                entry.tenant_id,
                entry.user_id,
                entry.slot,
                entry.item_key,
                _project_of(entry),
            )
        ] = entry
        self.by_id[entry.id] = entry
        return entry

    async def upsert_protected(self, entry):
        """与真实 `ProfileStore.upsert_protected` **同一组语义**（守卫 + 三个返回值）。

        真实实现把"派生值盖不掉用户确认值"的判定放进 SQL（`ON CONFLICT … WHERE`）；
        这里用等价的 Python 判定。两份必须同步：`MemoryService.upsert` 的冲突登记、
        `created` 与返回的 `entry` 全依赖这三个值 —— 假件少了守卫，测试就测不到这条不变量。
        """
        from app.memory.profile import UpsertResult

        existing = self.by_key.get(
            self._key(
                entry.tenant_id,
                entry.user_id,
                entry.slot,
                entry.item_key,
                _project_of(entry),
            )
        )
        old_source = str(getattr(existing, "source", "") or "") if existing else ""
        guarded = (
            existing is not None
            and getattr(existing, "status", "active") != "deleted"
            and old_source == "user_confirmed"
            and str(entry.source or "") != "user_confirmed"
        )
        if guarded:
            return UpsertResult(entry=existing, inserted=False, protected=True)
        row = await self.insert(entry)
        return UpsertResult(entry=row, inserted=existing is None, protected=False)

    async def update(
        self,
        tenant_id,
        user_id,
        entry_id,
        *,
        project="",
        item_key=None,
        item_value=None,
        confidence=None,
        source=None,
        embedding=None,
        embedding_set=False,
    ):
        e = self.by_id.get(entry_id)
        if e is None or e.tenant_id != tenant_id or e.user_id != user_id:
            return None
        if _project_of(e) != project:
            return None
        if item_key is not None:
            del self.by_key[
                self._key(e.tenant_id, e.user_id, e.slot, e.item_key, _project_of(e))
            ]
            e.item_key = item_key
            self.by_key[
                self._key(e.tenant_id, e.user_id, e.slot, e.item_key, _project_of(e))
            ] = e
        if item_value is not None:
            e.item_value = item_value
        if confidence is not None:
            e.confidence = confidence
        if source is not None:
            e.source = source
        if embedding_set:
            e.embedding = embedding
        e.updated_at = datetime.now(UTC)
        return e

    async def set_embedding(self, entry_id, embedding):
        e = self.by_id.get(entry_id)
        if e is None:
            return False
        e.embedding = embedding
        return True

    async def delete(self, tenant_id, user_id, entry_id, project=""):
        e = self.by_id.get(entry_id)
        if e is None or e.tenant_id != tenant_id or e.user_id != user_id:
            return False
        if _project_of(e) != project:
            return False
        del self.by_id[entry_id]
        self.by_key.pop(
            self._key(e.tenant_id, e.user_id, e.slot, e.item_key, _project_of(e)), None
        )
        return True

    async def delete_by_key(self, tenant_id, user_id, item_key, slot=None, project=""):
        targets = [
            e for e in self.by_key.values()
            if e.tenant_id == tenant_id
            and e.user_id == user_id
            and _project_of(e) == project
            and e.item_key == item_key
            and (slot is None or e.slot == slot)
        ]
        for e in targets:
            await self.delete(tenant_id, user_id, e.id, project)
        return len(targets)

    async def delete_all(self, tenant_id, user_id, project=""):
        targets = [
            e for e in self.by_key.values()
            if e.tenant_id == tenant_id
            and e.user_id == user_id
            and _project_of(e) == project
        ]
        for e in targets:
            await self.delete(tenant_id, user_id, e.id, project)
        return len(targets)

    # ── N10：软删 / 清除 ──────────────────────────────

    async def soft_delete(self, tenant_id, user_id, entry_id, project="", retention_days=30):
        e = self.by_id.get(entry_id)
        if (
            e is None
            or e.tenant_id != tenant_id
            or e.user_id != user_id
            or _project_of(e) != project
            or e.status == "deleted"
        ):
            return None
        now = datetime.now(UTC)
        e.status = "deleted"
        e.deleted_at = now
        e.purge_after = now + timedelta(days=max(0, int(retention_days)))
        e.updated_at = now
        return e.purge_after

    async def soft_delete_by_key(
        self, tenant_id, user_id, item_key, slot=None, project="", retention_days=30
    ):
        targets = [
            e for e in self.by_key.values()
            if e.tenant_id == tenant_id
            and e.user_id == user_id
            and _project_of(e) == project
            and e.item_key == item_key
            and (slot is None or e.slot == slot)
            and e.status != "deleted"
        ]
        for e in targets:
            await self.soft_delete(
                tenant_id, user_id, e.id, project, retention_days=retention_days
            )
        return len(targets)

    async def soft_delete_all(self, tenant_id, user_id, project="", retention_days=30):
        targets = [
            e for e in self.by_key.values()
            if e.tenant_id == tenant_id
            and e.user_id == user_id
            and _project_of(e) == project
            and e.status != "deleted"
        ]
        for e in targets:
            await self.soft_delete(
                tenant_id, user_id, e.id, project, retention_days=retention_days
            )
        return len(targets)

    async def purge(self, tenant_id, user_id, entry_id, project=""):
        e = self.by_id.get(entry_id)
        if (
            e is None
            or e.tenant_id != tenant_id
            or e.user_id != user_id
            or _project_of(e) != project
            or e.status != "deleted"
        ):
            return False
        await self.delete(tenant_id, user_id, entry_id, project)
        return True

    async def purge_expired(self, tenant_id, user_id, project=""):
        now = datetime.now(UTC)
        targets = [
            e for e in list(self.by_id.values())
            if e.tenant_id == tenant_id
            and e.user_id == user_id
            and _project_of(e) == project
            and e.status == "deleted"
            and getattr(e, "purge_after", None) is not None
            and e.purge_after <= now
        ]
        for e in targets:
            await self.delete(tenant_id, user_id, e.id, project)
        return len(targets)

    async def count_deleted(self, tenant_id, user_id, project=""):
        return len([
            e for e in self.by_key.values()
            if e.tenant_id == tenant_id
            and e.user_id == user_id
            and _project_of(e) == project
            and e.status == "deleted"
        ])

    async def count_by_id(self, tenant_id, user_id, entry_id):
        e = self.by_id.get(entry_id)
        if e and e.tenant_id == tenant_id and e.user_id == user_id:
            return 1
        return 0

    async def audit_deletion(self, tenant_id, user_id, action, entry_id, details):
        self.audit_events = getattr(self, "audit_events", [])
        self.audit_events.append(
            {
                "tenant_id": tenant_id,
                "user_id": user_id,
                "action": action,
                "entry_id": entry_id,
                "details": details,
            }
        )

    async def archive(self, entry_id):
        e = self.by_id.get(entry_id)
        if e is None or e.status != "active":
            return False
        e.status = "archived"
        return True

    async def touch(self, entry_ids):
        for eid in entry_ids:
            e = self.by_id.get(eid)
            if e:
                e.access_count += 1
                e.last_accessed_at = datetime.now(UTC)


class InMemoryConflictManager:
    """``ConflictManager`` 的内存替身（实现同一份共享存储契约）。

    核心用途是验证「一个副本登记的冲突，另一个副本能看到并裁决」—— 让两个
    ``MemoryService`` 共享同一个实例即可模拟 Redis 共享存储。
    """

    def __init__(self) -> None:
        self.by_id: dict[str, dict] = {}

    async def register_conflict(self, conflict) -> bool:
        self.by_id[conflict.conflict_id] = {
            "conflict_id": conflict.conflict_id,
            "slot": conflict.slot.value,
            "item_key": conflict.item_key,
            "old_value": conflict.old_value,
            "new_value": conflict.new_value,
            "source": conflict.source.value,
            "tenant_id": conflict.tenant_id,
            "user_id": conflict.user_id,
            "created_at": conflict.created_at,
            "project": conflict.project,
        }
        return True

    def _as_conflict(self, d: dict):
        from app.memory.layers import MemoryConflict, SlotType, SourceType

        return MemoryConflict(
            conflict_id=d["conflict_id"],
            slot=SlotType(d["slot"]),
            item_key=d["item_key"],
            old_value=d["old_value"],
            new_value=d["new_value"],
            source=SourceType(d["source"]),
            tenant_id=d["tenant_id"],
            user_id=d["user_id"],
            created_at=d["created_at"],
            project=d.get("project", ""),
        )

    async def get_pending_conflicts(self, tenant_id, user_id):
        return [
            self._as_conflict(d)
            for d in self.by_id.values()
            if d["tenant_id"] == tenant_id and d["user_id"] == user_id
        ]

    async def get_conflict(self, conflict_id, tenant_id, user_id):
        d = self.by_id.get(conflict_id)
        if d is None or d["tenant_id"] != tenant_id or d["user_id"] != user_id:
            return None
        return self._as_conflict(d)

    async def resolve_conflict(
        self, conflict_id, tenant_id, user_id, resolution, manual_value=None
    ):
        d = self.by_id.get(conflict_id)
        if d is None or d["tenant_id"] != tenant_id or d["user_id"] != user_id:
            return False, None
        self.by_id.pop(conflict_id, None)
        return True, {"conflict_id": conflict_id, "resolution": resolution}

    async def delete_conflict(self, conflict_id, tenant_id, user_id) -> bool:
        d = self.by_id.get(conflict_id)
        if d is None or d["tenant_id"] != tenant_id or d["user_id"] != user_id:
            return False
        return self.by_id.pop(conflict_id, None) is not None
