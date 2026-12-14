"""C1 批 2 回归：run 现场 checkpoint 的**形状**与**落盘语义**。

批 2 只写不读，因此这里验证的是：
1. 快照形状符合三条约定（尾部窗口 + 下限、done_tools、TTL 两档判定）；
2. 落盘**失败不改变对话行为**（只降级恢复粒度）；
3. 状态迁移的活跃集合与唯一索引谓词一致。

真实 SQL 由 `integration` 用例覆盖（需要 PG）；这里用替身池验证**调用契约**。
"""
from __future__ import annotations

import json
from typing import Any

import pytest

from app.agent import checkpoint as cp


class _FakePool:
    """替身池：记录调用并模拟 asyncpg 的 `UPDATE n` 状态串。"""

    def __init__(
        self, *, update_rowcount: int = 1, insert_rowcount: int = 1, raise_on: str = ""
    ) -> None:
        self.calls: list[tuple[str, tuple[Any, ...]]] = []
        self.update_rowcount = update_rowcount
        self.insert_rowcount = insert_rowcount
        self.raise_on = raise_on

    async def execute(self, sql: str, *args: Any) -> str:
        self.calls.append((sql, args))
        if self.raise_on and self.raise_on in sql:
            raise RuntimeError("db down")
        if sql.strip().startswith("UPDATE"):
            return f"UPDATE {self.update_rowcount}"
        return f"INSERT 0 {self.insert_rowcount}"

    async def fetchrow(self, sql: str, *args: Any) -> dict[str, Any] | None:
        self.calls.append((sql, args))
        return {
            "checkpoint": json.dumps({"turn_index": 2, "done_tools": ["c1"]}),
            "checkpoint_at": None,
            "status": cp.STATUS_CHECKPOINTED,
        }


@pytest.fixture
def fake_pool(monkeypatch: pytest.MonkeyPatch) -> _FakePool:
    pool = _FakePool()
    monkeypatch.setattr(cp, "_pool", lambda: pool)
    return pool


# ── 快照形状 ──────────────────────────────────────────────────────────────


def test_snapshot_keeps_tail_window():
    messages = [{"role": "user", "content": f"m{i}"} for i in range(200)]
    snapshot = cp.build_snapshot(messages=messages, turn_index=3, done_tools=["c1"])

    assert snapshot["turn_index"] == 3
    assert snapshot["done_tools"] == ["c1"]
    # 尾部窗口：最后一条必须在，且不是整段
    assert snapshot["messages"][-1]["content"] == "m199"
    assert len(snapshot["messages"]) < len(messages)


def test_merge_turn_ids_dedupes_and_keeps_order():
    """M19：一条 run 链的网关回合集合 —— 去重、保序、空值忽略。"""
    merged, truncated = cp.merge_turn_ids(["t1", "t2", "t1", ""], "t3")

    assert merged == ["t1", "t2", "t3"]
    assert truncated is False


def test_merge_turn_ids_truncation_is_sticky():
    """超上限只保留最近 N 条；截断标记一旦置上就不会被后续合并洗掉。

    对账依赖这份集合是**完整的**：少一条历史 turn 就会把已计费的回合再补一遍。
    """
    existing = [f"t{i}" for i in range(cp.MAX_TRACKED_TURN_IDS + 5)]

    merged, truncated = cp.merge_turn_ids(existing, "t-new", already_truncated=True)
    again, still_truncated = cp.merge_turn_ids(merged, "t-next", already_truncated=truncated)

    assert len(merged) == cp.MAX_TRACKED_TURN_IDS
    assert merged[-1] == "t-new", "保最近的回合（更早的可能已被 turns 保留期清掉）"
    assert truncated is True
    assert still_truncated is True


def test_merge_turn_ids_keeps_truncation_flag_without_new_overflow():
    """已截断的集合再合并**不会**变回完整（哪怕这次没有新溢出）。

    这条独立于上一条：上一条靠"新合并又超上限"顺带把标记置上，掩盖了
    `already_truncated` 是否真的被保留。
    """
    merged, truncated = cp.merge_turn_ids(["t1"], "t2", already_truncated=True)

    assert merged == ["t1", "t2"]
    assert truncated is True


def test_snapshot_carries_turn_ids():
    snapshot = cp.build_snapshot(
        messages=[{"role": "user", "content": "hi"}],
        turn_index=1,
        turn_id="turn-1",
        turn_ids=["turn-0", "turn-1"],
    )

    assert snapshot["turn_id"] == "turn-1"
    assert snapshot["turn_ids"] == ["turn-0", "turn-1"]
    assert snapshot["turn_ids_truncated"] is False


def test_snapshot_respects_min_tail_messages():
    """下限保证最近若干条完整保留 —— 否则 `assistant(tool_calls)`/`tool` 配对待断在快照边上。"""
    messages = [
        {"role": "assistant", "content": "x" * 200_000, "tool_calls": [{"id": "c1"}]},
        {"role": "tool", "content": "r", "tool_call_id": "c1"},
        {"role": "assistant", "content": "done"},
    ]
    snapshot = cp.build_snapshot(messages=messages, turn_index=1, min_tail_messages=2)

    contents = [m.get("content") for m in snapshot["messages"]]
    assert "done" in contents, "最近一条必须保留"
    assert any(m.get("tool_call_id") == "c1" for m in snapshot["messages"]), (
        "配对中的 tool 结果不能被切掉"
    )


def test_resume_window_three_tiers():
    import time

    def at(seconds_ago: float) -> dict[str, Any]:
        stamp = time.strftime(
            "%Y-%m-%dT%H:%M:%SZ", time.gmtime(time.time() - seconds_ago)
        )
        return {"saved_at": stamp}

    assert cp.resume_window(at(60)) == "hot"
    assert cp.resume_window(at(cp.HOT_RESUME_WINDOW_SECONDS + 60)) == "cold"
    assert cp.resume_window(at(cp.COLD_RESUME_WINDOW_SECONDS + 60)) == "abandoned"
    # 缺失/非法时间戳 → 保守按 cold（不承诺事件补齐）
    assert cp.resume_window({}) == "cold"
    assert cp.resume_window({"saved_at": "not-a-timestamp"}) == "cold"


# ── 落盘语义 ──────────────────────────────────────────────────────────────


@pytest.mark.asyncio
async def test_save_updates_active_row(fake_pool: _FakePool):
    ok = await cp.save(
        tenant_id=1,
        session_id="s1",
        checkpoint=cp.build_snapshot(messages=[{"role": "user", "content": "hi"}], turn_index=1),
    )
    assert ok is True
    assert len(fake_pool.calls) == 1
    sql, args = fake_pool.calls[0]
    assert sql.strip().startswith("UPDATE")
    assert args[0] == "s1" and args[1] == 1


@pytest.mark.asyncio
async def test_save_inserts_when_no_active_row(monkeypatch: pytest.MonkeyPatch):
    pool = _FakePool(update_rowcount=0)
    monkeypatch.setattr(cp, "_pool", lambda: pool)

    ok = await cp.save(
        tenant_id=1,
        session_id="s1",
        checkpoint=cp.build_snapshot(messages=[{"role": "user", "content": "hi"}], turn_index=1),
    )
    assert ok is True
    assert len(pool.calls) == 2, "UPDATE 未命中后应回落到 INSERT"
    assert pool.calls[1][0].strip().startswith("INSERT")


@pytest.mark.asyncio
async def test_save_failure_does_not_raise(fake_pool: _FakePool, monkeypatch: pytest.MonkeyPatch):
    """落盘失败**只降级恢复粒度**，绝不影响对话本身（与 workflow 的同一语义）。"""
    monkeypatch.setattr(cp, "_pool", lambda: _FakePool(raise_on="UPDATE"))

    ok = await cp.save(
        tenant_id=1,
        session_id="s1",
        checkpoint=cp.build_snapshot(messages=[{"role": "user", "content": "hi"}], turn_index=1),
    )
    assert ok is False


@pytest.mark.asyncio
async def test_save_skips_without_session_id(fake_pool: _FakePool):
    assert await cp.save(tenant_id=1, session_id="", checkpoint={}) is False
    assert fake_pool.calls == []


@pytest.mark.asyncio
async def test_load_parses_checkpoint(fake_pool: _FakePool):
    loaded = await cp.load(tenant_id=1, session_id="s1")
    assert loaded is not None
    assert loaded["turn_index"] == 2
    assert loaded["done_tools"] == ["c1"]
    sql, _ = fake_pool.calls[0]
    assert "status IN ('running', 'checkpointed', 'resuming')" in sql, (
        "A4：恢复路径只认活跃行 —— 终态（completed/failed/cancelled/abandoned）的"
        "陈旧快照不得被下一次提交捡走续跑"
    )


@pytest.mark.asyncio
async def test_mark_with_run_token_adds_ownership_guard(fake_pool: _FakePool):
    """A4 防踩踏：带 run_token 的终态写入必须校验归属，避免旧 run 标掉新 run 的行。"""
    ok = await cp.mark(
        tenant_id=1, session_id="s1", status=cp.STATUS_COMPLETED, run_token="rt-1", generation=3
    )
    assert ok is True
    sql, args = fake_pool.calls[0]
    assert "AND ($4 = '' OR (run_token = $4 AND COALESCE((checkpoint->>'generation')::int, 0) = $5))" in sql
    assert args[3] == "rt-1"
    assert args[4] == 3


@pytest.mark.asyncio
async def test_mark_without_run_token_keeps_legacy_semantics(fake_pool: _FakePool):
    """reconciler/abandoned 等旁观者路径不带 token：条件应短路放行（$4=''）。"""
    ok = await cp.mark(tenant_id=1, session_id="s1", status=cp.STATUS_ABANDONED)
    assert ok is True
    _, args = fake_pool.calls[0]
    assert args[3] == ""
    assert args[4] == 0


@pytest.mark.asyncio
async def test_fenced_save_rejects_stale_worker_without_insert(fake_pool: _FakePool):
    fake_pool.update_rowcount = 0

    ok = await cp.save(
        tenant_id=1,
        session_id="s1",
        checkpoint=cp.build_snapshot(messages=[], turn_index=1, generation=1),
        run_token="rt-old",
        generation=1,
    )

    assert ok is False
    assert len(fake_pool.calls) == 1
    sql, args = fake_pool.calls[0]
    assert "run_token = $5" in sql
    assert "COALESCE((checkpoint->>'generation')::int, 0) = $7" in sql
    assert args[4] == "rt-old" and args[6] == 1


@pytest.mark.asyncio
async def test_save_resolves_generation_from_bound_context(fake_pool: _FakePool):
    from app import run_registry

    token = run_registry.activate_run_fence(run_registry.bind_run_fence("rt-context", 4))
    try:
        assert await cp.save(
            tenant_id=1,
            session_id="s1",
            checkpoint=cp.build_snapshot(messages=[], turn_index=1),
            run_token="rt-context",
        )
    finally:
        run_registry.deactivate_run_fence(token)
    assert fake_pool.calls[0][1][6] == 4


@pytest.mark.asyncio
async def test_fenced_save_rejects_unknown_generation(fake_pool: _FakePool):
    assert await cp.save(
        tenant_id=1,
        session_id="s1",
        checkpoint={},
        run_token="rt-unbound",
    ) is False
    assert fake_pool.calls == []


@pytest.mark.asyncio
async def test_claim_advances_generation_and_binds_new_fence(fake_pool: _FakePool):
    from app import run_registry

    assert await cp.claim(
        tenant_id=1,
        session_id="s1",
        expected_run_token="rt-old",
        expected_generation=2,
        new_run_token="rt-new",
    )
    sql, args = fake_pool.calls[0]
    assert "run_token = $3" in sql
    assert "COALESCE((checkpoint->>'generation')::int, 0) = $4" in sql
    assert "jsonb_set" in sql
    assert args[2:7] == ("rt-old", 2, cp.STATUS_RESUMING, "rt-new", 3)
    assert run_registry.resolve_run_fence("rt-new") == run_registry.RunFence("rt-new", 3)


@pytest.mark.asyncio
async def test_claim_rejects_stale_generation(fake_pool: _FakePool):
    from app import run_registry

    run_registry._FENCES.pop("rt-new", None)
    fake_pool.update_rowcount = 0
    assert await cp.claim(
        tenant_id=1,
        session_id="s1",
        expected_run_token="rt-old",
        expected_generation=1,
        new_run_token="rt-new",
    ) is False
    assert run_registry.resolve_run_fence("rt-new") is None


@pytest.mark.asyncio
async def test_claim_new_creates_owned_row(fake_pool: _FakePool):
    assert await cp.claim_new(
        tenant_id=1, session_id="s1", run_token="rt-new", generation=1
    )
    sql, args = fake_pool.calls[0]
    assert sql.strip().startswith("INSERT")
    assert args[3] == "rt-new" and args[4] == 1


@pytest.mark.asyncio
async def test_claim_new_rejects_foreign_owner_without_binding_fence(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    from app import run_registry

    pool = _FakePool(insert_rowcount=0)
    monkeypatch.setattr(cp, "_pool", lambda: pool)
    run_registry._FENCES.pop("rt-conflict", None)

    assert await cp.claim_new(
        tenant_id=1, session_id="s1", run_token="rt-conflict", generation=1
    ) is False
    assert run_registry.resolve_run_fence("rt-conflict") is None


@pytest.mark.asyncio
async def test_adopt_rewrites_stale_row_and_binds_fence(fake_pool: _FakePool):
    """入口接管：撞上"旧主已死"的活跃行时，把它改写成自己并保留快照。

    这条路径是"会话永久卡死"的唯一出口 —— `claim_new` 的冲突分支只放行同一 run
    幂等重入，新 run 永远撞不进去。终点必须是 `running`（不是在跑的交接中间态
    `resuming`），否则巡检会把刚接管的行当成"交接进程已死"直接 abandon。
    """
    from app import run_registry

    run_registry._FENCES.pop("rt-adopt-new", None)

    ok = await cp.adopt(
        tenant_id=1,
        session_id="s1",
        expected_run_token="rt-adopt-old",
        expected_generation=1,
        new_run_token="rt-adopt-new",
        new_generation=1,
    )

    assert ok is True
    sql, args = fake_pool.calls[0]
    assert "SET status = 'running'" in sql, "接管后必须马上可跑，不能停在 resuming"
    assert "checkpoint = jsonb_set(" in sql, "快照必须保留：那是上回合没画句号的现场"
    assert "COALESCE(run_token, '') = $3" in sql, (
        "必须用 COALESCE：迁移前的活跃行 token 可能是 NULL，`NULL = ''` 永不成立，"
        "那行就永远接管不了"
    )
    assert args[2:6] == ("rt-adopt-old", 1, "rt-adopt-new", 1)
    fence = run_registry.resolve_run_fence("rt-adopt-new")
    assert fence is not None and fence.generation == 1, (
        "generation 必须与本次 run 的 fence 一致（1），否则 runtime 收尾的 mark() 0 命中，"
        "行又会永久停在 running"
    )


@pytest.mark.asyncio
async def test_adopt_returns_false_when_cas_misses(monkeypatch: pytest.MonkeyPatch):
    """别人先抢到了：CAS 0 命中 ⇒ 返回 False，且不得留下 fence。"""
    from app import run_registry

    pool = _FakePool(update_rowcount=0)
    monkeypatch.setattr(cp, "_pool", lambda: pool)
    run_registry._FENCES.pop("rt-adopt-lost", None)

    assert await cp.adopt(
        tenant_id=1,
        session_id="s1",
        expected_run_token="rt-adopt-old",
        expected_generation=1,
        new_run_token="rt-adopt-lost",
        new_generation=1,
    ) is False
    assert run_registry.resolve_run_fence("rt-adopt-lost") is None


@pytest.mark.asyncio
async def test_adopt_rejects_invalid_generation(fake_pool: _FakePool):
    """generation 非法时不碰数据库（调用方传错比"改坏一行"便宜得多）。"""
    assert await cp.adopt(
        tenant_id=1,
        session_id="s1",
        expected_run_token="rt-old",
        expected_generation=1,
        new_run_token="rt-new",
        new_generation=0,
    ) is False
    assert fake_pool.calls == []


@pytest.mark.asyncio
async def test_adopt_allows_null_token_legacy_row(fake_pool: _FakePool):
    """迁移前的活跃行 run_token 为 NULL：空串参与 CAS 也必须能被接管。"""
    assert await cp.adopt(
        tenant_id=1,
        session_id="s1",
        expected_run_token="",
        expected_generation=0,
        new_run_token="rt-legacy",
        new_generation=1,
    ) is True
    _, args = fake_pool.calls[0]
    assert args[2] == "" and args[3] == 0


@pytest.mark.asyncio
async def test_active_row_reports_owner_and_status(monkeypatch: pytest.MonkeyPatch):
    """`active_row` 要同时给出"谁占着、什么状态" —— 调用方靠它分辨活人与尸体。"""

    class _RowPool:
        async def fetchrow(self, _sql: str, *_args: Any) -> dict[str, Any]:
            return {"status": cp.STATUS_RUNNING, "run_token": "rt-owner", "generation": 3}

    monkeypatch.setattr(cp, "_pool", lambda: _RowPool())

    row = await cp.active_row(tenant_id=1, session_id="s1")
    assert row == {"status": "running", "run_token": "rt-owner", "generation": 3}


@pytest.mark.asyncio
async def test_active_row_is_none_without_active_row(monkeypatch: pytest.MonkeyPatch):
    class _EmptyPool:
        async def fetchrow(self, _sql: str, *_args: Any) -> None:
            return None

    monkeypatch.setattr(cp, "_pool", lambda: _EmptyPool())
    assert await cp.active_row(tenant_id=1, session_id="s1") is None


@pytest.mark.asyncio
async def test_release_awaiting_requires_token_and_generation(fake_pool: _FakePool):
    assert await cp.release_awaiting(
        tenant_id=1,
        session_id="s-awaiting",
        run_token="rt-awaiting",
        generation=5,
    )
    sql, args = fake_pool.calls[0]
    assert "run_token = $3" in sql
    assert "COALESCE((checkpoint->>'generation')::int, 0) = $4" in sql
    assert args[2:] == ("rt-awaiting", 5)


@pytest.mark.asyncio
async def test_claim_awaiting_advances_generation_and_binds_fence(fake_pool: _FakePool):
    from app import run_registry

    assert await cp.claim_awaiting(
        tenant_id=1,
        session_id="s-awaiting",
        expected_run_token="rt-old",
        expected_generation=5,
        new_run_token="rt-awaiting",
    )
    sql, args = fake_pool.calls[0]
    assert "run_token = $3" in sql
    assert "COALESCE((checkpoint->>'generation')::int, 0) = $4" in sql
    assert args[2:] == ("rt-old", 5, "rt-awaiting", 6)
    assert run_registry.resolve_run_fence("rt-awaiting") == run_registry.RunFence(
        "rt-awaiting", 6
    )


@pytest.mark.asyncio
async def test_mark_moves_row_out_of_active_set(fake_pool: _FakePool):
    ok = await cp.mark(tenant_id=1, session_id="s1", status=cp.STATUS_COMPLETED)
    assert ok is True
    sql, args = fake_pool.calls[0]
    assert "status IN ('running', 'checkpointed', 'resuming')" in sql, (
        "状态迁移必须只作用于活跃行，否则会改到历史行"
    )
    assert args[2] == cp.STATUS_COMPLETED


def test_active_statuses_match_index_predicate():
    """活跃集合必须与唯一索引 `ux_agent_runs_session_active` 的谓词一致。"""
    assert set(cp.ACTIVE_STATUSES) == {"running", "checkpointed", "resuming"}


def _stub_sweep_dependencies(monkeypatch: pytest.MonkeyPatch, rows: list[dict[str, Any]]) -> None:
    from app.agent import interactions, resume

    class _ScanPool:
        async def fetch(self, _sql: str, *_args: Any) -> list[dict[str, Any]]:
            return rows

    async def _noop() -> int:
        return 0

    async def _unlocked(_session_id: str) -> bool:
        return False

    monkeypatch.setattr(cp, "_pool", lambda: _ScanPool())
    monkeypatch.setattr(cp, "abandon_stale_awaiting", _noop)
    monkeypatch.setattr(interactions, "expire_stale", _noop)
    monkeypatch.setattr(resume, "_lock_is_held", _unlocked)


@pytest.mark.asyncio
@pytest.mark.parametrize(
    ("status", "expected_status"),
    [(cp.STATUS_RUNNING, cp.STATUS_CHECKPOINTED), (cp.STATUS_RESUMING, cp.STATUS_ABANDONED)],
)
async def test_reconciler_marks_only_the_scanned_fence(
    monkeypatch: pytest.MonkeyPatch, status: str, expected_status: str
) -> None:
    from app.agent import resume

    snapshot = cp.build_snapshot(messages=[{"role": "user", "content": "hi"}], turn_index=1)
    row = {
        "session_id": "s-scan",
        "tenant_id": 1,
        "status": status,
        "checkpoint": snapshot,
        "run_token": "rt-scanned",
        "generation": 7,
    }
    _stub_sweep_dependencies(monkeypatch, [row])
    marked: list[dict[str, Any]] = []

    async def _mark(**kwargs: Any) -> bool:
        marked.append(kwargs)
        return True

    monkeypatch.setattr(cp, "mark", _mark)
    monkeypatch.setattr(resume, "_auto_resume_enabled", lambda: False)

    await resume.sweep_once()

    assert marked == [{
        "tenant_id": 1,
        "session_id": "s-scan",
        "status": expected_status,
        "run_token": "rt-scanned",
        "generation": 7,
    }]


@pytest.mark.asyncio
async def test_reconciler_rebuild_failure_releases_only_its_claimed_fence(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    from app.agent import resume

    snapshot = cp.build_snapshot(messages=[{"role": "user", "content": "hi"}], turn_index=1)
    row = {
        "session_id": "s-rebuild",
        "tenant_id": 1,
        "status": cp.STATUS_RUNNING,
        "checkpoint": snapshot,
        "run_token": "rt-old",
        "generation": 3,
    }
    _stub_sweep_dependencies(monkeypatch, [row])
    claimed: dict[str, Any] = {}
    marked: list[dict[str, Any]] = []

    async def _claim(**kwargs: Any) -> bool:
        claimed.update(kwargs)
        return True

    async def _mark(**kwargs: Any) -> bool:
        marked.append(kwargs)
        return True

    monkeypatch.setattr(cp, "claim", _claim)
    monkeypatch.setattr(cp, "mark", _mark)
    monkeypatch.setattr(resume, "rebuild_task", lambda **_kwargs: None)
    monkeypatch.setattr(resume, "_auto_resume_enabled", lambda: True)

    await resume.sweep_once(runner=object())

    assert marked == [{
        "tenant_id": 1,
        "session_id": "s-rebuild",
        "status": cp.STATUS_CHECKPOINTED,
        "run_token": claimed["new_run_token"],
        "generation": 4,
    }]


# ── runtime 接线 ──────────────────────────────────────────────────────────


@pytest.mark.asyncio
async def test_runtime_writes_checkpoint_at_turn_end(monkeypatch: pytest.MonkeyPatch):
    """回合末（有工具调用的分支）必须落一次 checkpoint。"""
    from unittest.mock import MagicMock

    from app.agent.runtime import AgentRuntime, AgentTask
    from app.gateway.provider import ChatResponse, ToolCall
    from app.tools.context import set_tool_context

    saved: list[dict[str, Any]] = []

    async def fake_save(**kwargs: Any) -> bool:
        saved.append(kwargs)
        return True

    monkeypatch.setattr(cp, "save", fake_save)
    set_tool_context(session_id="s-cp")

    gateway = MagicMock()
    first = True

    async def fake_stream(**kwargs: Any):
        nonlocal first
        if first:
            first = False
            # 一轮里发一个工具调用，逼出"有工具调用的分支"。
            # 用真实 `ToolCall`（而不是 MagicMock）：runtime 会把工具名与参数序列化进
            # side-effect 账本与 trace，MagicMock 在那一步就会炸。
            yield ChatResponse(
                content="",
                finish_reason="tool_calls",
                tool_calls=[
                    ToolCall(id="c1", name="read_file", arguments='{"path": "nope.txt"}')
                ],
            )
        else:
            yield ChatResponse(content="done", finish_reason="stop")

    gateway.chat_stream = fake_stream

    runtime = AgentRuntime(gateway=gateway)
    task = AgentTask(
        id="t",
        tenant_id=1,
        user_id="u1",
        session_id="s-cp",
        content="hi",
        turn_id="turn-1",
        system_prompt="sp",
        llm_config={"mode": "normal", "tools_mode": "yolo"},
        max_turns=3,
    )
    _ = [event async for event in runtime.run(task)]

    assert saved, "回合末未落 checkpoint"
    assert saved[0]["session_id"] == "s-cp"
    assert saved[0]["checkpoint"]["turn_index"] >= 1
    # M19：run 与网关回合的对应关系必须随快照落盘，否则对账无从知道哪些回合已计费
    assert saved[0]["checkpoint"]["turn_id"] == "turn-1"
    assert saved[0]["checkpoint"]["turn_ids"] == ["turn-1"]
    assert saved[0]["checkpoint"]["turn_ids_truncated"] is False


@pytest.mark.asyncio
async def test_runtime_merges_inherited_turn_ids(monkeypatch: pytest.MonkeyPatch):
    """续跑段必须把上一段的网关回合带下来。

    只写当前 turn = 丢掉历史集合 ⇒ 网关对账把已计费的回合再补一遍（多收）。
    """
    from unittest.mock import MagicMock

    from app.agent.resume import ResumeState
    from app.agent.runtime import AgentRuntime, AgentTask
    from app.tools.context import set_tool_context

    captured: dict[str, Any] = {}

    def fake_build(**kwargs: Any) -> dict[str, Any]:
        captured.update(kwargs)
        return {}

    async def fake_save(**kwargs: Any) -> bool:
        return True

    monkeypatch.setattr(cp, "build_snapshot", fake_build)
    monkeypatch.setattr(cp, "save", fake_save)
    set_tool_context(turn_id="turn-1")

    runtime = AgentRuntime(gateway=MagicMock())
    runtime._resumed_from_checkpoint = ResumeState(turn_ids=("turn-0",))
    task = AgentTask(id="t", tenant_id=1, user_id="u1", session_id="s1", content="hi")
    await runtime._save_checkpoint(
        task, [{"role": "user", "content": "hi"}], turn_index=1, done_tools=[], usage={}
    )

    assert captured["turn_ids"] == ["turn-0", "turn-1"]
    assert captured["turn_ids_truncated"] is False


# ── pre_turn 接线的先后顺序 ───────────────────────────────────────────────


async def _run_one_turn(
    runtime: Any, *, session_id: str, workbench_context: dict[str, Any]
) -> None:
    """让 `runtime.run()` 跑完一个无工具调用的回合（一次 LLM 往返即收尾）。"""
    from unittest.mock import MagicMock

    from app.agent.runtime import AgentTask
    from app.gateway.provider import ChatResponse

    gateway = MagicMock()

    async def fake_stream(**kwargs: Any):
        yield ChatResponse(content="done", finish_reason="stop")

    gateway.chat_stream = fake_stream
    runtime._gateway = gateway

    task = AgentTask(
        id=f"task-{session_id}",
        tenant_id=1,
        user_id="u1",
        session_id=session_id,
        content="hi",
        turn_id="turn-1",
        system_prompt="sp",
        llm_config={"mode": "normal", "tools_mode": "yolo"},
        max_turns=2,
        workbench_context=workbench_context,
    )
    _ = [event async for event in runtime.run(task)]


@pytest.mark.asyncio
async def test_pre_turn_hook_sees_tool_context(monkeypatch: pytest.MonkeyPatch, tmp_path: Any):
    """`pre_turn` 钩子执行时工具上下文必须已就绪。

    钩子从 contextvar 读 `session_id` / `project_root`，任一为空就直接返回 None。
    旧实现里完整的 `set_tool_context(...)` 在「0.5 设置工具执行上下文」那一段才跑，
    **晚于**回合起点检查点 —— 于是 `pre_turn` 从来没被创建过，时间线上只剩
    `post_turn`。「回滚到这一轮开始之前」是这个功能的核心语义，它因此完全不成立。
    """
    from app.agent import checkpoint_hooks
    from app.agent.runtime import AgentRuntime
    from app.tools.context import get_tool_context

    captured: list[tuple[str, str, str]] = []

    def fake_record(kind: str, *, state_dir: Any) -> None:
        captured.append(
            (kind, get_tool_context("session_id"), get_tool_context("project_root"))
        )
        return None

    monkeypatch.setattr(checkpoint_hooks, "turn_checkpoint_record", fake_record)

    root = tmp_path / "repo"
    root.mkdir()
    await _run_one_turn(
        AgentRuntime(gateway=None), session_id="s-pre", workbench_context={"root_path": str(root)}
    )

    pre = [c for c in captured if c[0] == "pre_turn"]
    assert pre, "pre_turn 钩子一次都没被调用"
    _, sid, project = pre[0]
    assert sid == "s-pre", f"进入钩子时 session_id 尚未就绪: {sid!r}"
    assert project == str(root), f"进入钩子时 project_root 尚未就绪: {project!r}"


@pytest.mark.asyncio
async def test_pre_turn_context_does_not_leak_between_turns(
    monkeypatch: pytest.MonkeyPatch, tmp_path: Any
):
    """上一轮的项目根**不能**漏进这一轮。

    `set_tool_context` 是合并语义：省略 `project_root` 会保留上一轮的值，而 Agent
    实例是**每会话复用**的。所以预置时必须显式传空串 —— 否则用户从项目会话切到
    画布会话后，引擎仍在往上一个项目的目录里写还原点。
    """
    from app.agent import checkpoint_hooks
    from app.agent.runtime import AgentRuntime
    from app.tools.context import get_tool_context

    captured: list[tuple[str, str, str]] = []

    def fake_record(kind: str, *, state_dir: Any) -> None:
        captured.append(
            (kind, get_tool_context("session_id"), get_tool_context("project_root"))
        )
        return None

    monkeypatch.setattr(checkpoint_hooks, "turn_checkpoint_record", fake_record)

    root = tmp_path / "repo"
    root.mkdir()
    runtime = AgentRuntime(gateway=None)
    await _run_one_turn(runtime, session_id="s1", workbench_context={"root_path": str(root)})
    await _run_one_turn(runtime, session_id="s2", workbench_context={})

    last = [c for c in captured if c[0] == "pre_turn"][-1]
    assert last[0] == "pre_turn"
    assert last[1] == "s2"
    assert last[2] == "", f"上一轮的项目根泄漏到了这一轮: {last[2]!r}"
