"""``POST /v1/internal/retention/gc`` 契约测试（OPS-2）。

钉住四件事：

1. 日志清理只按时间：JSONL 过期的行被移除、没有/无法解析/无时区 ``ts`` 的行原样保留、
   非 JSON 行保留；crash/exit ``.log`` 按 mtime 整文件删；
2. dry_run 只统计：不改文件、不删文件、不删行、不删 blob；
3. 知识库清理按批删行并删对应 blob，blob 删除失败不阻断行删除（与业务删除同口径）；
4. 读不到库 / 读不到 blob store 时 503，且**什么都没删**（也不是"删到一半报 503"）。
"""

from __future__ import annotations

import json
import os
from datetime import UTC, datetime, timedelta
from pathlib import Path
from typing import Any

import pytest
from fastapi import HTTPException

from app.api import internal_retention

NOW = datetime(2026, 6, 1, 12, 0, tzinfo=UTC)


class _FakeBlobStore:
    def __init__(self, raise_on: set[str] | None = None) -> None:
        self.deleted: list[str] = []
        self._raise_on = raise_on or set()

    def delete(self, key: str) -> None:
        if key in self._raise_on:
            raise OSError("boom")
        self.deleted.append(key)


class _FakePool:
    """只实现知识库 GC 用到的 ``fetch`` / ``fetchval`` / ``execute``。"""

    def __init__(
            self,
            rows: list[dict[str, Any]] | None = None,
            *,
            fetch_error: Exception | None = None,
            count: int | None = None,
    ) -> None:
        self.rows = list(rows or [])
        self.fetch_error = fetch_error
        self.count = len(self.rows) if count is None else count
        self.fetch_calls = 0
        self.executed: list[list[str]] = []

    async def fetch(self, query: str, *args: Any) -> list[dict[str, Any]]:
        self.fetch_calls += 1
        if self.fetch_error is not None:
            raise self.fetch_error
        limit = int(args[-1])
        return self.rows[:limit]

    async def fetchval(self, query: str, *args: Any) -> int:
        if self.fetch_error is not None:
            raise self.fetch_error
        return self.count

    async def execute(self, query: str, ids: list[str]) -> str:
        wanted = set(ids)
        removed = [r for r in self.rows if r["id"] in wanted]
        self.rows = [r for r in self.rows if r["id"] not in wanted]
        self.executed.append(list(ids))
        return f"DELETE {len(removed)}"


def _doc(i: int) -> dict[str, Any]:
    return {
        "id": f"doc-{i}",
        "storage_key": f"tenant/kb/doc-{i}/file.txt",
        "pageindex_doc_id": "",
        "knowledge_base_id": "kb-1",
        "kb_id": "kb-1",
        "kb_tenant_id": 1,
        "kb_user_id": "u1",
        "kb_index_ref": "",
    }


# ── 日志 ──


def _write_lines(path: Path, lines: list[str]) -> Path:
    path.write_text("\n".join(lines) + "\n", encoding="utf-8")
    return path


def test_logs_gc_dry_run_counts_and_leaves_files_untouched(tmp_path: Path) -> None:
    old_ts = (NOW - timedelta(days=40)).strftime("%Y-%m-%dT%H:%M:%S.000Z")
    new_ts = (NOW - timedelta(days=1)).strftime("%Y-%m-%dT%H:%M:%S.000Z")
    audit = _write_lines(
        tmp_path / "exec_audit.jsonl",
        [
            json.dumps({"ts": old_ts, "action": "old"}),
            json.dumps({"ts": new_ts, "action": "new"}),
            json.dumps({"action": "no-ts"}),
            "not-json",
            json.dumps({"ts": "2020-01-01T00:00:00"}),  # 无时区标记 → 保留
        ],
    )
    old_crash = tmp_path / "engine-crash-20260101.log"
    old_crash.write_text("boom", encoding="utf-8")
    old_stamp = NOW.timestamp() - 40 * 86400
    os.utime(old_crash, (old_stamp, old_stamp))
    recent_crash = tmp_path / "engine-exit.log"
    recent_crash.write_text("ok", encoding="utf-8")
    recent_stamp = NOW.timestamp() - 86400
    os.utime(recent_crash, (recent_stamp, recent_stamp))

    before = audit.read_text(encoding="utf-8")
    dry = internal_retention._gc_logs(30, True, now=NOW, dirs=[tmp_path])

    assert dry["dry_run"] is True and dry["retention_days"] == 30
    assert dry["lines_matched"] == 1 and dry["lines_removed"] == 0
    assert dry["files_matched"] == 2  # exec_audit.jsonl 有命中 + 过期 crash 日志
    assert dry["files_deleted"] == 0 and dry["freed_bytes"] == 0
    assert audit.read_text(encoding="utf-8") == before
    assert old_crash.exists() and recent_crash.exists()


def test_logs_gc_removes_only_expired_lines_and_old_crash_logs(tmp_path: Path) -> None:
    old_ts = (NOW - timedelta(days=40)).strftime("%Y-%m-%dT%H:%M:%S.000Z")
    new_ts = (NOW - timedelta(days=1)).strftime("%Y-%m-%dT%H:%M:%S.000Z")
    audit = _write_lines(
        tmp_path / "exec_audit.jsonl",
        [
            json.dumps({"ts": old_ts, "action": "old"}),
            json.dumps({"ts": new_ts, "action": "new"}),
            json.dumps({"action": "no-ts"}),
            "not-json",
            json.dumps({"ts": "2020-01-01T00:00:00"}),
        ],
    )
    old_crash = tmp_path / "engine-crash-20260101.log"
    old_crash.write_text("boom", encoding="utf-8")
    old_stamp = NOW.timestamp() - 40 * 86400
    os.utime(old_crash, (old_stamp, old_stamp))
    recent_crash = tmp_path / "engine-exit.log"
    recent_crash.write_text("ok", encoding="utf-8")
    recent_stamp = NOW.timestamp() - 86400
    os.utime(recent_crash, (recent_stamp, recent_stamp))
    unrelated = tmp_path / "other.log"
    unrelated.write_text("keep", encoding="utf-8")
    os.utime(unrelated, (old_stamp, old_stamp))

    real = internal_retention._gc_logs(30, False, now=NOW, dirs=[tmp_path])

    assert real["lines_matched"] == 1 and real["lines_removed"] == 1
    assert real["files_matched"] == 2 and real["files_deleted"] == 1
    assert real["freed_bytes"] > 0
    assert not old_crash.exists()
    assert recent_crash.exists() and unrelated.exists()

    kept = audit.read_text(encoding="utf-8").splitlines()
    assert len(kept) == 4
    assert json.loads(kept[0])["action"] == "new"
    assert json.loads(kept[1]) == {"action": "no-ts"}
    assert kept[2] == "not-json"
    assert json.loads(kept[3]) == {"ts": "2020-01-01T00:00:00"}

    # 幂等：再跑一次没有任何命中，也不删文件
    again = internal_retention._gc_logs(30, False, now=NOW, dirs=[tmp_path])
    assert again["lines_matched"] == 0 and again["files_deleted"] == 0


# ── 知识库 ──


async def test_knowledge_gc_dry_run_counts_without_deleting(monkeypatch) -> None:
    pool = _FakePool([_doc(1), _doc(2)], count=7)
    store = _FakeBlobStore()

    async def _boom() -> Any:
        raise AssertionError("dry-run 不应读取 blob store")

    monkeypatch.setattr(internal_retention, "get_pool", lambda: pool)
    monkeypatch.setattr(internal_retention, "get_blob_store", _boom)

    stats, aborted = await internal_retention._gc_knowledge(365, True, now=NOW)

    assert aborted is False
    assert stats["dry_run"] is True and stats["retention_days"] == 365
    assert stats["matched"] == 7
    assert stats["deleted"] == 0 and stats["blobs_deleted"] == 0
    assert pool.fetch_calls == 0 and pool.executed == []
    assert store.deleted == []


async def test_knowledge_gc_deletes_in_batches_with_blobs(monkeypatch) -> None:
    pool = _FakePool([_doc(1), _doc(2), _doc(3)])
    store = _FakeBlobStore()
    monkeypatch.setattr(internal_retention, "get_pool", lambda: pool)
    monkeypatch.setattr(internal_retention, "get_blob_store", lambda: store)
    monkeypatch.setattr(internal_retention, "KNOWLEDGE_GC_BATCH_LIMIT", 2)

    stats, aborted = await internal_retention._gc_knowledge(365, False, now=NOW)

    assert aborted is False
    assert stats["matched"] == 3 and stats["deleted"] == 3
    assert stats["blobs_deleted"] == 3 and stats["batches"] == 2
    assert stats["truncated"] is False
    assert store.deleted == [_doc(i)["storage_key"] for i in (1, 2, 3)]
    assert pool.executed == [["doc-1", "doc-2"], ["doc-3"]]
    assert pool.rows == []


async def test_knowledge_gc_marks_truncated_at_batch_cap(monkeypatch) -> None:
    pool = _FakePool([_doc(1), _doc(2)])
    store = _FakeBlobStore()
    monkeypatch.setattr(internal_retention, "get_pool", lambda: pool)
    monkeypatch.setattr(internal_retention, "get_blob_store", lambda: store)
    monkeypatch.setattr(internal_retention, "KNOWLEDGE_GC_BATCH_LIMIT", 1)
    monkeypatch.setattr(internal_retention, "KNOWLEDGE_GC_MAX_BATCHES", 1)

    stats, aborted = await internal_retention._gc_knowledge(365, False, now=NOW)

    assert aborted is False
    assert stats["deleted"] == 1 and stats["truncated"] is True
    assert len(pool.rows) == 1  # 剩下的下一轮继续


async def test_knowledge_gc_blob_failure_does_not_block_row_delete(monkeypatch) -> None:
    docs = [_doc(1), _doc(2)]
    pool = _FakePool(docs)
    store = _FakeBlobStore(raise_on={docs[1]["storage_key"]})
    monkeypatch.setattr(internal_retention, "get_pool", lambda: pool)
    monkeypatch.setattr(internal_retention, "get_blob_store", lambda: store)

    stats, aborted = await internal_retention._gc_knowledge(365, False, now=NOW)

    assert aborted is False
    assert stats["blobs_deleted"] == 1 and stats["deleted"] == 2
    assert pool.rows == []


async def test_knowledge_gc_refuses_to_delete_rows_without_blob_store(monkeypatch) -> None:
    pool = _FakePool([_doc(1)])

    def _no_store() -> Any:
        raise RuntimeError("s3 bucket missing")

    monkeypatch.setattr(internal_retention, "get_pool", lambda: pool)
    monkeypatch.setattr(internal_retention, "get_blob_store", _no_store)

    stats, aborted = await internal_retention._gc_knowledge(365, False, now=NOW)

    assert aborted is True
    assert "blob store" in stats["error"]
    assert stats["deleted"] == 0 and pool.executed == [] and len(pool.rows) == 1


async def test_knowledge_gc_aborts_on_initial_db_error(monkeypatch) -> None:
    pool = _FakePool([_doc(1)], fetch_error=RuntimeError("db down"))
    monkeypatch.setattr(internal_retention, "get_pool", lambda: pool)
    monkeypatch.setattr(internal_retention, "get_blob_store", lambda: _FakeBlobStore())

    stats, aborted = await internal_retention._gc_knowledge(365, False, now=NOW)

    assert aborted is True
    assert "数据库不可用" in stats["error"]
    assert stats["deleted"] == 0 and pool.executed == []


# ── 端点 ──


async def test_endpoint_returns_both_sections(monkeypatch, tmp_path: Path) -> None:
    monkeypatch.setattr(internal_retention, "get_pool", lambda: _FakePool([]))
    monkeypatch.setattr(internal_retention, "get_blob_store", lambda: _FakeBlobStore())
    monkeypatch.setattr(internal_retention, "_log_dirs", lambda: [tmp_path])
    monkeypatch.setattr(internal_retention, "_verify_gateway_key", lambda request: None)

    body = internal_retention.RetentionGcRequest(dry_run=True)
    out = await internal_retention.retention_gc(body, object())  # type: ignore[arg-type]

    assert set(out) == {"knowledge", "logs"}
    assert out["knowledge"]["dry_run"] is True
    assert out["knowledge"]["retention_days"] == 365
    assert out["logs"]["dry_run"] is True
    assert out["logs"]["retention_days"] == 30


async def test_endpoint_returns_503_on_initial_db_failure(monkeypatch, tmp_path: Path) -> None:
    pool = _FakePool([_doc(1)], fetch_error=RuntimeError("db down"))
    old_crash = tmp_path / "engine-crash-old.log"
    old_crash.write_text("boom", encoding="utf-8")
    old_stamp = NOW.timestamp() - 400 * 86400
    os.utime(old_crash, (old_stamp, old_stamp))
    monkeypatch.setattr(internal_retention, "get_pool", lambda: pool)
    monkeypatch.setattr(internal_retention, "get_blob_store", lambda: _FakeBlobStore())
    monkeypatch.setattr(internal_retention, "_log_dirs", lambda: [tmp_path])
    monkeypatch.setattr(internal_retention, "_verify_gateway_key", lambda request: None)

    body = internal_retention.RetentionGcRequest(knowledge_days=365, log_days=30, dry_run=False)
    with pytest.raises(HTTPException) as exc_info:
        await internal_retention.retention_gc(body, object())  # type: ignore[arg-type]

    assert exc_info.value.status_code == 503
    # 503 意味着整轮没删任何东西：日志也没被动过
    assert old_crash.exists()
    assert pool.executed == []
