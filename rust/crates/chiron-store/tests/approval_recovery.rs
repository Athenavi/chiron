//! 工具审批持久记录（schema v21）的集成测试：真实落库、决定状态机、超时/启动恢复与作用域隔离。
//!
//! 全部使用内存库或系统临时目录下的临时文件库，不访问真实 appdata 或网络。

use chiron_store::{
    APPROVAL_EXPIRED_WAIT_REASON, APPROVAL_RECOVERY_POLICY_EXPIRE, APPROVAL_STATUS_CANCELLED,
    APPROVAL_STATUS_COMPLETED, APPROVAL_STATUS_EXPIRED, APPROVAL_STATUS_FAILED,
    APPROVAL_STATUS_RUNNING, APPROVAL_STATUS_WAITING, ApprovalDecisionOutcome, ApprovalTurnOutcome,
    NewSession, NewTurn, NewTurnApproval, SCHEMA_VERSION, SessionScope, SqliteStore, StoreError,
    TurnApprovalRecord, TurnStatus,
};
use rusqlite::Connection;

const TENANT: i64 = 1;

fn scope() -> SessionScope {
    SessionScope::new("alice", TENANT)
}

fn new_store() -> SqliteStore {
    let store = SqliteStore::open_in_memory().expect("open in-memory store");
    assert_eq!(
        store.schema_version().expect("schema version"),
        SCHEMA_VERSION
    );
    store
}

fn seeded(store: &SqliteStore) -> (SessionScope, String, String) {
    let scope = scope();
    let session = store
        .create_session(NewSession::new(scope.clone(), "approval recovery"))
        .expect("create session");
    let turn = store
        .create_turn_for(&scope, &session.id, NewTurn::new())
        .expect("create turn");
    (scope, session.id, turn.id)
}

fn create_turn(store: &SqliteStore, scope: &SessionScope, session_id: &str) -> String {
    store
        .create_turn_for(scope, session_id, NewTurn::new())
        .expect("create turn")
        .id
}

fn waiting(
    store: &SqliteStore,
    scope: &SessionScope,
    session_id: &str,
    turn_id: &str,
    tool_call_id: &str,
    expires_at: i64,
) -> TurnApprovalRecord {
    store
        .create_turn_approval_for(
            scope,
            NewTurnApproval::new(
                turn_id,
                session_id,
                tool_call_id,
                "guarded",
                "{\"value\":\"original\"}",
                expires_at,
            ),
        )
        .expect("create waiting approval")
}

fn temp_db_path(label: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "chiron-approval-{label}-{}",
        chiron_store::new_id()
    ));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir.join("chiron.db")
}

#[test]
fn waiting_approval_survives_store_close_and_reopen() {
    let path = temp_db_path("reopen");
    let dir = path.parent().expect("db dir").to_path_buf();
    let scope = scope();
    let session_id;
    let turn_id;
    let original_id;
    {
        let store = SqliteStore::open(&path).expect("open file store");
        let seeded_scope = seeded(&store);
        session_id = seeded_scope.1;
        turn_id = seeded_scope.2;
        let record = waiting(
            &store,
            &seeded_scope.0,
            &session_id,
            &turn_id,
            "call_1",
            chiron_store::now_ms() + 60_000,
        );
        original_id = record.id.clone();
        assert_eq!(record.status, APPROVAL_STATUS_WAITING);
        assert_eq!(record.tool_name, "guarded");
        assert_eq!(record.arguments, "{\"value\":\"original\"}");
        assert_eq!(record.recovery_policy, APPROVAL_RECOVERY_POLICY_EXPIRE);
        assert_eq!(record.tenant_id, TENANT);
        assert_eq!(record.user_id, "alice");
        assert_eq!(record.turn_id, turn_id);
        assert_eq!(record.session_id, session_id);
        assert!(record.decision.is_none());
        assert!(record.edited_arguments.is_none());
        assert!(record.decided_at.is_none());
        assert!(record.finished_at.is_none());
        assert!(record.recovery_reason.is_none());
        // 原始连接关闭（drop）；不触发启动恢复，只验证数据真实落盘。
    }

    let reopened = SqliteStore::open(&path).expect("reopen file store");
    let listed = reopened
        .list_turn_approvals_for(&scope, &session_id)
        .expect("list after reopen");
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].id, original_id);
    assert_eq!(listed[0].status, APPROVAL_STATUS_WAITING);
    assert_eq!(listed[0].tool_call_id, "call_1");
    assert_eq!(listed[0].arguments, "{\"value\":\"original\"}");
    let found = reopened
        .find_turn_approval_for(&scope, &session_id, "call_1")
        .expect("find after reopen")
        .expect("record survives reopen");
    assert_eq!(found.id, original_id);
    assert_eq!(found.status, APPROVAL_STATUS_WAITING);

    // 独立连接也读到同一行，证明不是进程内缓存。
    let raw = Connection::open(&path).expect("raw connection");
    let count: i64 = raw
        .query_row(
            "SELECT COUNT(*) FROM turn_approvals
             WHERE id = ?1 AND status = 'waiting_approval' AND turn_id = ?2",
            rusqlite::params![original_id, turn_id],
            |row| row.get(0),
        )
        .expect("count waiting rows");
    assert_eq!(count, 1);

    drop(raw);
    drop(reopened);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn decisions_are_persisted_and_single_use() {
    let store = new_store();
    let (scope, session, turn) = seeded(&store);
    let now = chiron_store::now_ms();

    // approve：waiting -> running，决定与原始参数同时可读。
    let record = waiting(
        &store,
        &scope,
        &session,
        &turn,
        "call_approve",
        now + 60_000,
    );
    let ApprovalDecisionOutcome::Decided(approved) = store
        .decide_turn_approval_for(
            &scope,
            &session,
            "call_approve",
            "approve",
            None,
            Some("looks fine"),
        )
        .expect("decide approve")
    else {
        panic!("approve must be accepted");
    };
    assert_eq!(approved.id, record.id);
    assert_eq!(approved.status, APPROVAL_STATUS_RUNNING);
    assert_eq!(approved.decision.as_deref(), Some("approve"));
    assert_eq!(approved.decision_reason.as_deref(), Some("looks fine"));
    assert!(approved.decided_at.is_some());
    assert!(approved.finished_at.is_none());
    assert_eq!(approved.arguments, "{\"value\":\"original\"}");
    assert!(approved.edited_arguments.is_none());

    // 同一票据只能消费一次：再次决定返回 NotFound 且不覆盖已有决定。
    assert_eq!(
        store
            .decide_turn_approval_for(&scope, &session, "call_approve", "reject", None, None)
            .expect("second decision"),
        ApprovalDecisionOutcome::NotFound
    );
    let unchanged = store
        .find_turn_approval_for(&scope, &session, "call_approve")
        .expect("find")
        .expect("record");
    assert_eq!(unchanged.status, APPROVAL_STATUS_RUNNING);
    assert_eq!(unchanged.decision.as_deref(), Some("approve"));

    // 工具结果把 running 收敛为 completed；重复结果不再改状态。
    assert_eq!(
        store
            .finish_turn_approval_tool_for(&scope, &session, &turn, "call_approve", false)
            .expect("tool result"),
        1
    );
    let completed = store
        .find_turn_approval_for(&scope, &session, "call_approve")
        .expect("find")
        .expect("record");
    assert_eq!(completed.status, APPROVAL_STATUS_COMPLETED);
    assert!(completed.finished_at.is_some());
    assert_eq!(
        store
            .finish_turn_approval_tool_for(&scope, &session, &turn, "call_approve", false)
            .expect("repeat tool result"),
        0
    );

    // reject：waiting -> completed，不进入 running；随后到达的错误工具结果不改变状态。
    let reject_turn = create_turn(&store, &scope, &session);
    waiting(
        &store,
        &scope,
        &session,
        &reject_turn,
        "call_reject",
        now + 60_000,
    );
    let ApprovalDecisionOutcome::Decided(rejected) = store
        .decide_turn_approval_for(
            &scope,
            &session,
            "call_reject",
            "reject",
            None,
            Some("no thanks"),
        )
        .expect("decide reject")
    else {
        panic!("reject must be accepted");
    };
    assert_eq!(rejected.status, APPROVAL_STATUS_COMPLETED);
    assert_eq!(rejected.decision.as_deref(), Some("reject"));
    assert_eq!(rejected.decision_reason.as_deref(), Some("no thanks"));
    assert!(rejected.finished_at.is_some());
    assert!(rejected.edited_arguments.is_none());
    assert_eq!(
        store
            .finish_turn_approval_tool_for(&scope, &session, &reject_turn, "call_reject", true)
            .expect("tool result after reject"),
        0
    );

    // edit：必须带编辑后的参数；原始参数保持不可变。
    let edit_turn = create_turn(&store, &scope, &session);
    waiting(
        &store,
        &scope,
        &session,
        &edit_turn,
        "call_edit",
        now + 60_000,
    );
    assert!(matches!(
        store.decide_turn_approval_for(&scope, &session, "call_edit", "edit", None, None),
        Err(StoreError::InvalidInput(_))
    ));
    assert_eq!(
        store
            .find_turn_approval_for(&scope, &session, "call_edit")
            .expect("find")
            .expect("record")
            .status,
        APPROVAL_STATUS_WAITING
    );
    assert!(matches!(
        store.decide_turn_approval_for(
            &scope,
            &session,
            "call_edit",
            "approve",
            Some("{\"value\":\"edited\"}"),
            None
        ),
        Err(StoreError::InvalidInput(_))
    ));
    let ApprovalDecisionOutcome::Decided(edited) = store
        .decide_turn_approval_for(
            &scope,
            &session,
            "call_edit",
            "edit",
            Some("{\"value\":\"edited\"}"),
            Some("adjust"),
        )
        .expect("decide edit")
    else {
        panic!("edit must be accepted");
    };
    assert_eq!(edited.status, APPROVAL_STATUS_RUNNING);
    assert_eq!(edited.decision.as_deref(), Some("edit"));
    assert_eq!(
        edited.edited_arguments.as_deref(),
        Some("{\"value\":\"edited\"}")
    );
    assert_eq!(edited.arguments, "{\"value\":\"original\"}");
    assert!(edited.decided_at.is_some());
    // 工具执行失败 -> failed，编辑后的参数仍然保留。
    assert_eq!(
        store
            .finish_turn_approval_tool_for(&scope, &session, &edit_turn, "call_edit", true)
            .expect("failed tool result"),
        1
    );
    let failed = store
        .find_turn_approval_for(&scope, &session, "call_edit")
        .expect("find")
        .expect("record");
    assert_eq!(failed.status, APPROVAL_STATUS_FAILED);
    assert_eq!(
        failed.edited_arguments.as_deref(),
        Some("{\"value\":\"edited\"}")
    );
    assert!(failed.finished_at.is_some());
}

#[test]
fn expired_waiting_approvals_are_never_decidable_and_list_reports_expired() {
    let store = new_store();
    let (scope, session, turn) = seeded(&store);
    let now = chiron_store::now_ms();

    // 创建即到期：决定必须返回 Expired，且不写决定、不进入 running。
    let due = waiting(&store, &scope, &session, &turn, "call_due", now);
    assert_eq!(due.status, APPROVAL_STATUS_WAITING);
    assert!(due.expires_at <= chiron_store::now_ms());
    assert_eq!(
        store
            .decide_turn_approval_for(&scope, &session, "call_due", "approve", None, None)
            .expect("expired decision"),
        ApprovalDecisionOutcome::Expired
    );
    let record = store
        .find_turn_approval_for(&scope, &session, "call_due")
        .expect("find")
        .expect("record");
    assert_eq!(record.status, APPROVAL_STATUS_EXPIRED);
    assert!(record.decision.is_none());
    assert!(record.edited_arguments.is_none());
    assert!(record.decided_at.is_none());
    assert!(record.finished_at.is_some());
    assert_eq!(
        record.recovery_reason.as_deref(),
        Some(APPROVAL_EXPIRED_WAIT_REASON)
    );
    // 已过期的记录再次决定仍返回 Expired（不是 NotFound），不会复活。
    assert_eq!(
        store
            .decide_turn_approval_for(&scope, &session, "call_due", "approve", None, None)
            .expect("already expired decision"),
        ApprovalDecisionOutcome::Expired
    );

    // 列表读取会把已到期的 waiting 记录惰性标成 expired，并一并返回。
    let second_turn = create_turn(&store, &scope, &session);
    waiting(
        &store,
        &scope,
        &session,
        &second_turn,
        "call_due_2",
        chiron_store::now_ms(),
    );
    let listed = store
        .list_turn_approvals_for(&scope, &session)
        .expect("list expiring");
    assert_eq!(listed.len(), 2);
    let second = listed
        .iter()
        .find(|item| item.tool_call_id == "call_due_2")
        .expect("second record listed");
    assert_eq!(second.status, APPROVAL_STATUS_EXPIRED);
    assert_eq!(
        second.recovery_reason.as_deref(),
        Some(APPROVAL_EXPIRED_WAIT_REASON)
    );

    // 未到期的 waiting 记录保持 waiting。
    let live_turn = create_turn(&store, &scope, &session);
    waiting(
        &store,
        &scope,
        &session,
        &live_turn,
        "call_live",
        chiron_store::now_ms() + 60_000,
    );
    let listed = store
        .list_turn_approvals_for(&scope, &session)
        .expect("list live");
    let live = listed
        .iter()
        .find(|item| item.tool_call_id == "call_live")
        .expect("live record listed");
    assert_eq!(live.status, APPROVAL_STATUS_WAITING);
    assert!(live.recovery_reason.is_none());
}

#[test]
fn startup_recovery_expires_leftover_waiting_and_running_and_never_replays() {
    let store = new_store();
    let (scope, session, turn) = seeded(&store);
    let now = chiron_store::now_ms();
    waiting(
        &store,
        &scope,
        &session,
        &turn,
        "call_waiting",
        now + 60_000,
    );
    waiting(
        &store,
        &scope,
        &session,
        &turn,
        "call_running",
        now + 60_000,
    );
    let ApprovalDecisionOutcome::Decided(running) = store
        .decide_turn_approval_for(&scope, &session, "call_running", "approve", None, None)
        .expect("approve before crash")
    else {
        panic!("approve must be accepted");
    };
    assert_eq!(running.status, APPROVAL_STATUS_RUNNING);

    // 网关启动入口 recover_running_turns 在同一事务里恢复回合与审批。
    assert_eq!(
        store
            .recover_running_turns("process restart")
            .expect("recover turns"),
        1
    );
    let turns = store.list_turns_for(&scope, &session).expect("turns");
    assert_eq!(turns.len(), 1);
    assert_eq!(turns[0].status, TurnStatus::Failed);

    for call in ["call_waiting", "call_running"] {
        let record = store
            .find_turn_approval_for(&scope, &session, call)
            .expect("find")
            .expect("record");
        assert_eq!(record.status, APPROVAL_STATUS_EXPIRED, "{call}");
        assert_eq!(
            record.recovery_reason.as_deref(),
            Some("process restart"),
            "{call}"
        );
        assert!(record.finished_at.is_some(), "{call}");
        assert_eq!(
            record.recovery_policy, APPROVAL_RECOVERY_POLICY_EXPIRE,
            "{call}"
        );
        // 恢复后的过期记录绝不能交付决定（更不会执行工具）。
        assert_eq!(
            store
                .decide_turn_approval_for(&scope, &session, call, "approve", None, None)
                .expect("late approval"),
            ApprovalDecisionOutcome::Expired,
            "{call}"
        );
    }

    // 重复恢复幂等；已过期的记录不再变化。
    assert_eq!(
        store
            .recover_interrupted_approvals("another restart")
            .expect("recover approvals again"),
        0
    );
    assert_eq!(
        store
            .recover_running_turns("another restart")
            .expect("recover turns again"),
        0
    );
    let listed = store
        .list_turn_approvals_for(&scope, &session)
        .expect("list after recovery");
    assert_eq!(listed.len(), 2);
    assert!(
        listed
            .iter()
            .all(|item| item.status == APPROVAL_STATUS_EXPIRED)
    );
    assert!(
        listed
            .iter()
            .all(|item| item.recovery_reason.as_deref() == Some("process restart"))
    );
}

#[test]
fn approvals_are_isolated_by_tenant_user_session_and_turn() {
    let store = new_store();
    let (scope, session, turn) = seeded(&store);
    let now = chiron_store::now_ms();
    waiting(&store, &scope, &session, &turn, "call_1", now + 60_000);

    // 同租户的其他用户：看不到记录、不能决定、列表按会话不存在处理。
    let bob = SessionScope::new("bob", TENANT);
    assert!(
        store
            .find_turn_approval_for(&bob, &session, "call_1")
            .expect("find as bob")
            .is_none()
    );
    assert_eq!(
        store
            .decide_turn_approval_for(&bob, &session, "call_1", "approve", None, None)
            .expect("decide as bob"),
        ApprovalDecisionOutcome::NotFound
    );
    assert!(matches!(
        store.list_turn_approvals_for(&bob, &session),
        Err(StoreError::NotFound { .. })
    ));

    // 同用户的其他租户同样不可见。
    let other_tenant = SessionScope::new("alice", 2);
    assert!(
        store
            .find_turn_approval_for(&other_tenant, &session, "call_1")
            .expect("find in other tenant")
            .is_none()
    );
    assert_eq!(
        store
            .decide_turn_approval_for(&other_tenant, &session, "call_1", "reject", None, None)
            .expect("decide in other tenant"),
        ApprovalDecisionOutcome::NotFound
    );

    // 错误会话 / 错误 tool_call_id 与不存在不可区分。
    assert!(
        store
            .find_turn_approval_for(&scope, "sess_missing", "call_1")
            .expect("missing session")
            .is_none()
    );
    assert!(
        store
            .find_turn_approval_for(&scope, &session, "call_missing")
            .expect("missing call")
            .is_none()
    );
    assert_eq!(
        store
            .decide_turn_approval_for(&scope, &session, "call_missing", "approve", None, None)
            .expect("decide missing"),
        ApprovalDecisionOutcome::NotFound
    );

    // 回合与会话不匹配时不能创建审批记录。
    let other_session = store
        .create_session(NewSession::new(scope.clone(), "other"))
        .expect("other session");
    let error = store
        .create_turn_approval_for(
            &scope,
            NewTurnApproval::new(
                &turn,
                &other_session.id,
                "call_x",
                "guarded",
                "{}",
                now + 60_000,
            ),
        )
        .expect_err("mismatched turn/session must be rejected");
    assert!(matches!(error, StoreError::NotFound { .. }));

    // 越权尝试没有改变原始记录。
    let record = store
        .find_turn_approval_for(&scope, &session, "call_1")
        .expect("find")
        .expect("record");
    assert_eq!(record.status, APPROVAL_STATUS_WAITING);
    assert!(record.decision.is_none());

    // 删除会话级联删除审批记录。
    assert!(
        store
            .delete_session_scoped(&scope, &session)
            .expect("delete session")
    );
    assert!(
        store
            .find_turn_approval_for(&scope, &session, "call_1")
            .expect("find after delete")
            .is_none()
    );
}

#[test]
fn turn_terminal_outcomes_converge_approval_states() {
    for (outcome, expected_waiting, expected_running, expected_reason) in [
        (
            ApprovalTurnOutcome::Completed,
            APPROVAL_STATUS_EXPIRED,
            APPROVAL_STATUS_COMPLETED,
            Some("turn completed before approval decision"),
        ),
        (
            ApprovalTurnOutcome::Failed,
            APPROVAL_STATUS_EXPIRED,
            APPROVAL_STATUS_FAILED,
            Some("turn failed before approval decision"),
        ),
        (
            ApprovalTurnOutcome::Cancelled,
            APPROVAL_STATUS_CANCELLED,
            APPROVAL_STATUS_CANCELLED,
            None,
        ),
        (
            ApprovalTurnOutcome::TimedOut,
            APPROVAL_STATUS_EXPIRED,
            APPROVAL_STATUS_CANCELLED,
            Some(APPROVAL_EXPIRED_WAIT_REASON),
        ),
    ] {
        let store = new_store();
        let (scope, session, turn) = seeded(&store);
        let now = chiron_store::now_ms();
        waiting(
            &store,
            &scope,
            &session,
            &turn,
            "call_waiting",
            now + 60_000,
        );
        waiting(
            &store,
            &scope,
            &session,
            &turn,
            "call_running",
            now + 60_000,
        );
        let ApprovalDecisionOutcome::Decided(_) = store
            .decide_turn_approval_for(&scope, &session, "call_running", "approve", None, None)
            .expect("approve")
        else {
            panic!("approve must be accepted");
        };
        assert_eq!(
            store
                .finish_turn_approvals_for(&scope, &session, &turn, outcome)
                .expect("finish approvals"),
            2,
            "{outcome:?}"
        );
        let waiting_record = store
            .find_turn_approval_for(&scope, &session, "call_waiting")
            .expect("find waiting")
            .expect("waiting record");
        assert_eq!(waiting_record.status, expected_waiting, "{outcome:?}");
        assert_eq!(
            waiting_record.recovery_reason.as_deref(),
            expected_reason,
            "{outcome:?}"
        );
        assert!(waiting_record.finished_at.is_some(), "{outcome:?}");
        let running_record = store
            .find_turn_approval_for(&scope, &session, "call_running")
            .expect("find running")
            .expect("running record");
        assert_eq!(running_record.status, expected_running, "{outcome:?}");
        assert!(running_record.finished_at.is_some(), "{outcome:?}");
        // 终态记录不再被后续终态收敛改写。
        assert_eq!(
            store
                .finish_turn_approvals_for(&scope, &session, &turn, outcome)
                .expect("repeat finish approvals"),
            0,
            "{outcome:?}"
        );
    }
}
