//! 系统通知（schema v6）集成测试：幂等生产者、作用域隔离、分页/未读/已读、级联与 fail-closed。

use std::path::PathBuf;

use chiron_store::{
    NewSession, NewTurn, NotificationDeleteSummary, NotificationKind, NotificationScope,
    SCHEMA_VERSION, SessionScope, SqliteStore, StoreError, Turn, TurnOutcome, TurnStatus,
};

fn scope(owner: &str, tenant: i64) -> SessionScope {
    SessionScope::new(owner, tenant)
}

fn notice_scope(owner: &str, tenant: i64) -> NotificationScope {
    NotificationScope::new(owner, tenant)
}

fn new_store() -> SqliteStore {
    let store = SqliteStore::open_in_memory().expect("open in-memory store");
    assert_eq!(
        store.schema_version().expect("schema version"),
        SCHEMA_VERSION
    );
    store
}

fn temp_dir(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "chiron-store-notifications-{label}-{}",
        chiron_store::new_id()
    ));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn failed_turn(store: &SqliteStore, owner: &SessionScope, session_id: &str, error: &str) -> Turn {
    let turn = store
        .create_turn_for(owner, session_id, NewTurn::new())
        .expect("create turn");
    store
        .finish_turn_for(owner, session_id, &turn.id, TurnOutcome::failed(error))
        .expect("finish failed turn")
}

#[test]
fn failed_turn_notifies_owner_once_and_only_for_failed_terminal() {
    let store = new_store();
    let alice = scope("alice", 1);
    let bob = scope("bob", 1);
    let session = store
        .create_session(NewSession::new(alice.clone(), "alice session"))
        .expect("create alice session");
    let bob_session = store
        .create_session(NewSession::new(bob.clone(), "bob session"))
        .expect("create bob session");

    // Provider / runtime 失败：错误详情过长时截断到上限，不会让终态写入失败。
    let long_error = format!("provider failed: {}", "e".repeat(700));
    let failed = store
        .create_turn_for(&alice, &session.id, NewTurn::new())
        .expect("create failed turn");
    let finished = store
        .finish_turn_for(
            &alice,
            &session.id,
            &failed.id,
            TurnOutcome::failed(&long_error),
        )
        .expect("finish failed turn");

    // 对同一回合重复写入 failed（例如调用方重试）仍只产生一条通知，且保留首次详情。
    store
        .finish_turn_for(
            &alice,
            &session.id,
            &failed.id,
            TurnOutcome::failed("second failure"),
        )
        .expect("finish failed turn again");

    // 完成 / 取消的回合不产生通知。
    let completed = store
        .create_turn_for(&alice, &session.id, NewTurn::new())
        .expect("create completed turn");
    store
        .finish_turn_for(&alice, &session.id, &completed.id, TurnOutcome::completed())
        .expect("finish completed turn");
    let cancelled = store
        .create_turn_for(&alice, &session.id, NewTurn::new())
        .expect("create cancelled turn");
    store
        .finish_turn_for(&alice, &session.id, &cancelled.id, TurnOutcome::cancelled())
        .expect("finish cancelled turn");

    let page = store
        .list_notifications(&notice_scope("alice", 1), 20, 0, false)
        .expect("list alice notifications");
    assert_eq!(
        page.total, 1,
        "one failed turn must produce exactly one notice"
    );
    assert_eq!(page.unread, 1);
    assert_eq!(page.items.len(), 1);
    let notice = &page.items[0];
    assert_eq!(notice.kind, NotificationKind::TurnFailed);
    assert_eq!(notice.session_id, session.id);
    assert_eq!(notice.turn_id, failed.id);
    assert_eq!(notice.read_at, None);
    assert!(notice.is_unread());
    assert!(notice.created_at > 0);
    let detail = notice.detail.as_deref().expect("failed detail is kept");
    assert_eq!(
        detail.chars().count(),
        500,
        "detail is truncated to 500 chars"
    );
    assert!(detail.starts_with("provider failed: "));
    assert!(
        notice.created_at >= finished.started_at,
        "the notice is created at the terminal transition"
    );

    // 其他会话属主、同一用户 id 的其他租户都看不到 alice 的通知。
    assert_eq!(
        store
            .list_notifications(&notice_scope("bob", 1), 20, 0, false)
            .expect("list bob notifications"),
        chiron_store::NotificationPage {
            items: Vec::new(),
            total: 0,
            unread: 0,
            limit: 20,
            offset: 0,
        }
    );
    assert_eq!(
        store
            .list_notifications(&notice_scope("alice", 2), 20, 0, false)
            .expect("list alice in tenant 2")
            .total,
        0
    );

    // bob 自己的失败回合通知只归 bob。
    let bob_failed = failed_turn(&store, &bob, &bob_session.id, "bob provider failed");
    let bob_page = store
        .list_notifications(&notice_scope("bob", 1), 20, 0, false)
        .expect("list bob notifications");
    assert_eq!(bob_page.total, 1);
    assert_eq!(bob_page.items[0].turn_id, bob_failed.id);
    assert_eq!(
        store
            .list_notifications(&notice_scope("alice", 1), 20, 0, false)
            .expect("list alice notifications")
            .total,
        1,
        "bob's failure must not appear for alice"
    );

    // 第二个失败的 alice 回合产生第二条通知；同 turn+kind 的唯一键不阻止不同回合。
    let second_failed = failed_turn(&store, &alice, &session.id, "second turn failed");
    let page = store
        .list_notifications(&notice_scope("alice", 1), 20, 0, false)
        .expect("list alice notifications");
    assert_eq!(page.total, 2);
    assert_eq!(page.unread, 2);
    let turn_ids: Vec<&str> = page
        .items
        .iter()
        .map(|item| item.turn_id.as_str())
        .collect();
    assert!(turn_ids.contains(&failed.id.as_str()));
    assert!(turn_ids.contains(&second_failed.id.as_str()));
}

#[test]
fn recovery_notifies_owners_once_and_skips_legacy_sessions_without_owner() {
    let dir = temp_dir("recovery");
    let path = dir.join("chiron.db");
    let store = SqliteStore::open(&path).expect("open file store");
    let alice = scope("alice", 1);
    let session = store
        .create_session(NewSession::new(alice.clone(), "alice session"))
        .expect("create alice session");
    let running_a = store
        .create_turn_for(&alice, &session.id, NewTurn::new())
        .expect("create running a");
    let running_b = store
        .create_turn_for(&alice, &session.id, NewTurn::new())
        .expect("create running b");
    let completed = store
        .create_turn_for(&alice, &session.id, NewTurn::new())
        .expect("create completed turn");
    store
        .finish_turn_for(&alice, &session.id, &completed.id, TurnOutcome::completed())
        .expect("finish completed turn");
    // 迁移前的旧会话（owner/tenant 为 NULL）：恢复时仍会被标记为 failed，但无法确定接收者，
    // 不产生通知，也不会让恢复整体失败。
    {
        let raw = rusqlite::Connection::open(&path).expect("open raw connection");
        raw.execute_batch(
            "INSERT INTO sessions
                 (id, title, created_at, updated_at, archived, owner_id, tenant_id)
                 VALUES ('legacy-session', 'legacy', 1, 2, 0, 'legacy-owner', 1);
             UPDATE sessions SET owner_id = NULL, tenant_id = NULL
                 WHERE id = 'legacy-session';
             INSERT INTO turns (id, session_id, status, started_at)
                 VALUES ('legacy-running', 'legacy-session', 'running', 3);",
        )
        .expect("seed legacy running turn");
    }

    assert_eq!(
        store
            .recover_running_turns("process restart")
            .expect("recover running turns"),
        3
    );
    let page = store
        .list_notifications(&notice_scope("alice", 1), 20, 0, false)
        .expect("list recovered notifications");
    assert_eq!(page.total, 2, "only turns with an owner produce notices");
    assert_eq!(page.unread, 2);
    for notice in &page.items {
        assert_eq!(notice.kind, NotificationKind::TurnInterrupted);
        assert_eq!(notice.session_id, session.id);
        assert_eq!(notice.detail.as_deref(), Some("process restart"));
        assert_eq!(notice.read_at, None);
        assert!(
            notice.turn_id == running_a.id || notice.turn_id == running_b.id,
            "unexpected turn id: {}",
            notice.turn_id
        );
    }
    // 旧回合确实被恢复为 failed（只是没有通知）。
    {
        let raw = rusqlite::Connection::open(&path).expect("open raw connection");
        let (status, error): (String, Option<String>) = raw
            .query_row(
                "SELECT status, error FROM turns WHERE id = 'legacy-running'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("legacy turn exists");
        assert_eq!(status, "failed");
        assert_eq!(error.as_deref(), Some("process restart"));
    }

    // 重复恢复不新增通知。
    assert_eq!(
        store
            .recover_running_turns("another restart")
            .expect("second recovery"),
        0
    );
    assert_eq!(
        store
            .list_notifications(&notice_scope("alice", 1), 20, 0, false)
            .expect("list after second recovery")
            .total,
        2
    );

    // 文件库重新打开后，已读状态与通知都保留。
    drop(store);
    let reopened = SqliteStore::open(&path).expect("reopen file store");
    assert_eq!(
        reopened.schema_version().expect("schema version"),
        SCHEMA_VERSION
    );
    let page = reopened
        .list_notifications(&notice_scope("alice", 1), 20, 0, false)
        .expect("list after reopen");
    assert_eq!(page.total, 2);
    assert_eq!(page.unread, 2);
    drop(reopened);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn list_paginates_filters_unread_and_validates_inputs() {
    let store = new_store();
    let alice = scope("alice", 1);
    let session = store
        .create_session(NewSession::new(alice.clone(), "alice session"))
        .expect("create session");
    let mut turns = Vec::new();
    for index in 0..5 {
        turns.push(failed_turn(
            &store,
            &alice,
            &session.id,
            &format!("failure {index}"),
        ));
    }
    let alice_notices = notice_scope("alice", 1);

    let first = store
        .list_notifications(&alice_notices, 2, 0, false)
        .expect("first page");
    assert_eq!(first.total, 5);
    assert_eq!(first.unread, 5);
    assert_eq!(first.limit, 2);
    assert_eq!(first.offset, 0);
    assert_eq!(first.items.len(), 2);
    let second = store
        .list_notifications(&alice_notices, 2, 2, false)
        .expect("second page");
    assert_eq!(second.items.len(), 2);
    let third = store
        .list_notifications(&alice_notices, 2, 4, false)
        .expect("third page");
    assert_eq!(third.items.len(), 1);
    assert_eq!(third.total, 5, "total ignores pagination");
    let mut seen: Vec<&str> = first
        .items
        .iter()
        .chain(second.items.iter())
        .chain(third.items.iter())
        .map(|item| item.id.as_str())
        .collect();
    seen.sort_unstable();
    seen.dedup();
    assert_eq!(seen.len(), 5, "pages must not overlap or skip rows");
    // created_at 降序（同毫秒按 id 降序）。
    let all = store
        .list_notifications(&alice_notices, 100, 0, false)
        .expect("all notifications");
    for pair in all.items.windows(2) {
        assert!(
            (pair[0].created_at, &pair[0].id) >= (pair[1].created_at, &pair[1].id),
            "notifications must be ordered by created_at DESC, id DESC"
        );
    }
    let offset_past_end = store
        .list_notifications(&alice_notices, 2, 99, false)
        .expect("offset past end");
    assert!(offset_past_end.items.is_empty());
    assert_eq!(offset_past_end.total, 5);

    // 标记一条已读后，未读过滤只返回未读；unread 仍是全量未读数。
    let target = all
        .items
        .iter()
        .find(|item| item.turn_id == turns[0].id)
        .expect("the first failed turn has a notification");
    let read_one = store
        .mark_notification_read(&alice_notices, &target.id)
        .expect("mark one read")
        .notification
        .expect("the notification still resolves in its own scope");
    assert_eq!(read_one.id, target.id);
    let unread_only = store
        .list_notifications(&alice_notices, 100, 0, true)
        .expect("unread only");
    assert_eq!(unread_only.total, 4);
    assert_eq!(unread_only.unread, 4);
    assert_eq!(unread_only.items.len(), 4);
    assert!(unread_only.items.iter().all(|item| item.is_unread()));
    assert!(unread_only.items.iter().all(|item| item.id != read_one.id));
    let all_after = store
        .list_notifications(&alice_notices, 100, 0, false)
        .expect("all after read");
    assert_eq!(all_after.total, 5);
    assert_eq!(all_after.unread, 4);
    assert!(
        all_after
            .items
            .iter()
            .any(|item| item.id == read_one.id && !item.is_unread())
    );

    // 作用域与参数校验。
    assert_eq!(
        store
            .list_notifications(&notice_scope("alice", 2), 100, 0, false)
            .expect("other tenant")
            .total,
        0
    );
    assert_eq!(
        store
            .list_notifications(&notice_scope("bob", 1), 100, 0, false)
            .expect("other user")
            .total,
        0
    );
    for limit in [0, 101] {
        assert!(matches!(
            store.list_notifications(&alice_notices, limit, 0, false),
            Err(StoreError::InvalidInput(_))
        ));
    }
    for bad_scope in [notice_scope("   ", 1), notice_scope("alice", 0)] {
        assert!(matches!(
            store.list_notifications(&bad_scope, 20, 0, false),
            Err(StoreError::InvalidInput(_))
        ));
        assert!(matches!(
            store.unread_notification_count(&bad_scope),
            Err(StoreError::InvalidInput(_))
        ));
    }
    assert_eq!(
        store
            .unread_notification_count(&alice_notices)
            .expect("unread count"),
        4
    );
}

#[test]
fn marking_read_is_scoped_idempotent_and_mark_all_reports_real_counts() {
    let store = new_store();
    let alice = scope("alice", 1);
    let bob = scope("bob", 1);
    let alice_session = store
        .create_session(NewSession::new(alice.clone(), "alice session"))
        .expect("create alice session");
    let bob_session = store
        .create_session(NewSession::new(bob.clone(), "bob session"))
        .expect("create bob session");
    for index in 0..3 {
        failed_turn(
            &store,
            &alice,
            &alice_session.id,
            &format!("alice failure {index}"),
        );
    }
    failed_turn(&store, &bob, &bob_session.id, "bob failure");
    let alice_notices = notice_scope("alice", 1);
    let bob_notices = notice_scope("bob", 1);
    let alice_items = store
        .list_notifications(&alice_notices, 100, 0, false)
        .expect("list alice")
        .items;
    let target = &alice_items[0];

    // 其他用户 / 其他租户 / 不存在的 id 都不能命中 alice 的通知，也不能改变其已读状态。
    for (label, scope, id) in [
        ("another user", bob_notices.clone(), target.id.as_str()),
        (
            "another tenant with the same user id",
            notice_scope("alice", 2),
            target.id.as_str(),
        ),
        ("unknown id", alice_notices.clone(), "does-not-exist"),
    ] {
        let state = store
            .mark_notification_read(&scope, id)
            .unwrap_or_else(|error| panic!("{label}: {error}"));
        assert!(state.notification.is_none(), "{label} must not resolve");
    }
    assert_eq!(
        store
            .unread_notification_count(&alice_notices)
            .expect("alice unread"),
        3,
        "foreign mark-read attempts must not change alice's notifications"
    );

    // 首次标记写入 read_at；再次标记幂等并保留首次时间。
    let first = store
        .mark_notification_read(&alice_notices, &target.id)
        .expect("mark read");
    assert_eq!(first.unread, 2);
    let marked = first.notification.expect("notification found");
    assert_eq!(marked.id, target.id);
    assert_eq!(marked.kind, NotificationKind::TurnFailed);
    let read_at = marked.read_at.expect("read_at is written");
    assert!(read_at >= marked.created_at);
    let again = store
        .mark_notification_read(&alice_notices, &target.id)
        .expect("mark read again");
    assert_eq!(again.unread, 2);
    assert_eq!(
        again.notification.expect("still found").read_at,
        Some(read_at),
        "repeated mark-read keeps the first read_at"
    );

    // 另一个用户全部已读不影响 alice。
    let bob_summary = store
        .mark_all_notifications_read(&bob_notices)
        .expect("mark bob all read");
    assert_eq!(bob_summary.updated, 1);
    assert_eq!(bob_summary.unread, 0);
    let bob_again = store
        .mark_all_notifications_read(&bob_notices)
        .expect("mark bob all read again");
    assert_eq!(bob_again.updated, 0);
    assert_eq!(bob_again.unread, 0);
    assert!(bob_again.read_at >= bob_summary.read_at);
    assert_eq!(
        store
            .unread_notification_count(&alice_notices)
            .expect("alice unread"),
        2
    );

    let summary = store
        .mark_all_notifications_read(&alice_notices)
        .expect("mark alice all read");
    assert_eq!(
        summary.updated, 2,
        "already-read notification is not re-counted"
    );
    assert_eq!(summary.unread, 0);
    assert!(summary.read_at > 0);
    let listed = store
        .list_notifications(&alice_notices, 100, 0, false)
        .expect("list after mark all");
    assert_eq!(listed.total, 3);
    assert_eq!(listed.unread, 0);
    assert!(listed.items.iter().all(|item| item.read_at.is_some()));
    assert!(
        listed
            .items
            .iter()
            .any(|item| item.id == target.id && item.read_at == Some(read_at)),
        "mark-all must not overwrite an earlier read_at"
    );
    assert_eq!(
        store
            .mark_all_notifications_read(&alice_notices)
            .expect("mark alice all read again")
            .updated,
        0
    );
    let unread_only = store
        .list_notifications(&alice_notices, 100, 0, true)
        .expect("unread only after mark all");
    assert_eq!(unread_only.items.len(), 0);
    assert_eq!(unread_only.total, 0);
    assert_eq!(unread_only.unread, 0);

    // 空白 id / 非法作用域被拒绝。
    assert!(matches!(
        store.mark_notification_read(&alice_notices, "   "),
        Err(StoreError::InvalidInput(_))
    ));
    assert!(matches!(
        store.mark_notification_read(&notice_scope("alice", 0), &target.id),
        Err(StoreError::InvalidInput(_))
    ));
    assert!(matches!(
        store.mark_all_notifications_read(&notice_scope("", 1)),
        Err(StoreError::InvalidInput(_))
    ));
}

fn notification_ids(store: &SqliteStore, scope: &NotificationScope) -> Vec<String> {
    store
        .list_notifications(scope, 100, 0, false)
        .expect("list notifications")
        .items
        .into_iter()
        .map(|item| item.id)
        .collect()
}

#[test]
fn delete_notification_is_scoped_idempotent_and_reports_real_counts() {
    let store = new_store();
    let alice = scope("alice", 1);
    let bob = scope("bob", 1);
    let alice_session = store
        .create_session(NewSession::new(alice.clone(), "alice session"))
        .expect("create alice session");
    let bob_session = store
        .create_session(NewSession::new(bob.clone(), "bob session"))
        .expect("create bob session");
    for index in 0..3 {
        failed_turn(
            &store,
            &alice,
            &alice_session.id,
            &format!("alice failure {index}"),
        );
    }
    failed_turn(&store, &bob, &bob_session.id, "bob failure");
    let alice_notices = notice_scope("alice", 1);
    let bob_notices = notice_scope("bob", 1);
    let alice_items = store
        .list_notifications(&alice_notices, 100, 0, false)
        .expect("list alice")
        .items;
    let target_unread = alice_items[0].id.clone();
    let target_read = alice_items[1].id.clone();
    store
        .mark_notification_read(&alice_notices, &target_read)
        .expect("mark one alice notification read");

    // 跨用户 / 跨租户删除一律不命中，不改变任何计数或记录。
    for (label, foreign_scope) in [
        ("another user", bob_notices.clone()),
        (
            "another tenant with the same user id",
            notice_scope("alice", 2),
        ),
    ] {
        let result = store
            .delete_notification(&foreign_scope, &target_unread)
            .unwrap_or_else(|error| panic!("{label}: {error}"));
        assert!(
            result.is_none(),
            "{label} must not delete alice's notification"
        );
    }
    let untouched = store
        .list_notifications(&alice_notices, 100, 0, false)
        .expect("list after foreign deletes");
    assert_eq!((untouched.total, untouched.unread), (3, 2));
    assert!(untouched.items.iter().any(|item| item.id == target_unread));
    assert_eq!(
        store
            .list_notifications(&bob_notices, 100, 0, false)
            .unwrap()
            .total,
        1
    );

    // 删除自己的未读通知：未读数与总数都减一，返回同一事务里的真实计数。
    let summary = store
        .delete_notification(&alice_notices, &target_unread)
        .expect("delete own unread notification")
        .expect("the notification exists");
    assert_eq!(
        summary,
        NotificationDeleteSummary {
            deleted: 1,
            unread: 1,
            total: 2,
        }
    );
    let page = store
        .list_notifications(&alice_notices, 100, 0, false)
        .expect("list after delete");
    assert_eq!((page.total, page.unread), (2, 1));
    assert!(page.items.iter().all(|item| item.id != target_unread));
    assert_eq!(
        store.unread_notification_count(&alice_notices).unwrap(),
        page.unread
    );
    let unread_page = store
        .list_notifications(&alice_notices, 100, 0, true)
        .expect("unread-only after delete");
    assert_eq!(unread_page.total, 1);
    assert_eq!(unread_page.items.len(), 1);

    // 重复删除 / 不存在的 id 都是 None（不产生第二次删除，也不改计数）。
    assert!(
        store
            .delete_notification(&alice_notices, &target_unread)
            .expect("repeat delete")
            .is_none()
    );
    assert!(
        store
            .delete_notification(&alice_notices, "missing-notification")
            .expect("delete unknown")
            .is_none()
    );
    assert_eq!(
        store
            .list_notifications(&alice_notices, 100, 0, false)
            .unwrap()
            .total,
        2
    );

    // 删除已读通知只减总数，不减未读数。
    let read_summary = store
        .delete_notification(&alice_notices, &target_read)
        .expect("delete own read notification")
        .expect("read notification exists");
    assert_eq!(
        read_summary,
        NotificationDeleteSummary {
            deleted: 1,
            unread: 1,
            total: 1,
        }
    );
    let page = store
        .list_notifications(&alice_notices, 100, 0, false)
        .expect("list after read delete");
    assert_eq!((page.total, page.unread), (1, 1));
    assert!(page.items.iter().all(|item| item.id != target_read));

    // bob 的通知完全不受影响。
    let bob_page = store
        .list_notifications(&bob_notices, 100, 0, false)
        .expect("list bob");
    assert_eq!((bob_page.total, bob_page.unread), (1, 1));

    // 空白 id 与非法作用域按调用方输入错误拒绝。
    assert!(matches!(
        store.delete_notification(&alice_notices, "   "),
        Err(StoreError::InvalidInput(_))
    ));
    assert!(matches!(
        store.delete_notification(&notice_scope("alice", 0), "any-id"),
        Err(StoreError::InvalidInput(_))
    ));
    assert!(matches!(
        store.delete_notification(&notice_scope("", 1), "any-id"),
        Err(StoreError::InvalidInput(_))
    ));
}

#[test]
fn clear_read_and_clear_all_are_scoped_and_keep_the_producer_working() {
    let store = new_store();
    let alice = scope("alice", 1);
    let bob = scope("bob", 1);
    let carol = scope("carol", 2);
    let alice_session = store
        .create_session(NewSession::new(alice.clone(), "alice session"))
        .expect("create alice session");
    let bob_session = store
        .create_session(NewSession::new(bob.clone(), "bob session"))
        .expect("create bob session");
    let carol_session = store
        .create_session(NewSession::new(carol.clone(), "carol session"))
        .expect("create carol session");
    for index in 0..3 {
        failed_turn(&store, &alice, &alice_session.id, &format!("alice {index}"));
    }
    for index in 0..2 {
        failed_turn(&store, &bob, &bob_session.id, &format!("bob {index}"));
    }
    failed_turn(&store, &carol, &carol_session.id, "carol");

    let alice_notices = notice_scope("alice", 1);
    let bob_notices = notice_scope("bob", 1);
    let carol_notices = notice_scope("carol", 2);
    let alice_ids = notification_ids(&store, &alice_notices);
    let bob_ids = notification_ids(&store, &bob_notices);
    store
        .mark_notification_read(&alice_notices, &alice_ids[0])
        .expect("mark alice read");
    store
        .mark_notification_read(&bob_notices, &bob_ids[0])
        .expect("mark bob read");

    // 清空已读：只删除 alice 自己的那 1 条已读，未读与其它作用域不动。
    let summary = store
        .clear_read_notifications(&alice_notices)
        .expect("clear alice read");
    assert_eq!(
        summary,
        NotificationDeleteSummary {
            deleted: 1,
            unread: 2,
            total: 2,
        }
    );
    let page = store
        .list_notifications(&alice_notices, 100, 0, false)
        .expect("list alice after clear-read");
    assert_eq!((page.total, page.unread), (2, 2));
    assert!(page.items.iter().all(|item| item.is_unread()));
    assert!(page.items.iter().all(|item| item.id != alice_ids[0]));

    // 重复清空已读是幂等的空操作。
    assert_eq!(
        store
            .clear_read_notifications(&alice_notices)
            .expect("repeat clear-read"),
        NotificationDeleteSummary {
            deleted: 0,
            unread: 2,
            total: 2,
        }
    );
    // bob 仍有 1 条已读 + 1 条未读；carol 的完全没被碰。
    let bob_page = store
        .list_notifications(&bob_notices, 100, 0, false)
        .expect("list bob");
    assert_eq!((bob_page.total, bob_page.unread), (2, 1));
    assert!(
        bob_page
            .items
            .iter()
            .any(|item| item.id == bob_ids[0] && !item.is_unread())
    );
    let carol_page = store
        .list_notifications(&carol_notices, 100, 0, false)
        .expect("list carol");
    assert_eq!((carol_page.total, carol_page.unread), (1, 1));

    // 清空全部：只清 alice 的 2 条，返回真实 deleted 计数；再次调用 deleted = 0。
    assert_eq!(
        store
            .clear_all_notifications(&alice_notices)
            .expect("clear alice all"),
        NotificationDeleteSummary {
            deleted: 2,
            unread: 0,
            total: 0,
        }
    );
    let cleared = store
        .list_notifications(&alice_notices, 100, 0, false)
        .expect("list alice after clear-all");
    assert_eq!((cleared.total, cleared.unread), (0, 0));
    assert!(cleared.items.is_empty());
    assert_eq!(
        store
            .unread_notification_count(&alice_notices)
            .expect("unread after clear-all"),
        0
    );
    assert_eq!(
        store
            .clear_all_notifications(&alice_notices)
            .expect("repeat clear-all"),
        NotificationDeleteSummary {
            deleted: 0,
            unread: 0,
            total: 0,
        }
    );
    assert_eq!(
        store
            .list_notifications(&bob_notices, 100, 0, false)
            .unwrap()
            .total,
        2
    );
    assert_eq!(
        store
            .list_notifications(&carol_notices, 100, 0, false)
            .unwrap()
            .total,
        1
    );

    // 清空不会破坏生产者：新的失败回合仍会为属主产生新的未读通知。
    failed_turn(&store, &alice, &alice_session.id, "after clear");
    let after = store
        .list_notifications(&alice_notices, 100, 0, false)
        .expect("list after new failure");
    assert_eq!((after.total, after.unread), (1, 1));

    // 非法作用域被拒绝。
    assert!(matches!(
        store.clear_read_notifications(&notice_scope("alice", 0)),
        Err(StoreError::InvalidInput(_))
    ));
    assert!(matches!(
        store.clear_all_notifications(&notice_scope("  ", 1)),
        Err(StoreError::InvalidInput(_))
    ));
}

#[test]
fn storage_failures_are_fail_closed_and_turn_terminal_rolls_back() {
    let dir = temp_dir("failure");
    let path = dir.join("chiron.db");
    let store = SqliteStore::open(&path).expect("open file store");
    let alice = scope("alice", 1);
    let session = store
        .create_session(NewSession::new(alice.clone(), "alice session"))
        .expect("create session");
    let failed = failed_turn(&store, &alice, &session.id, "first failure");
    let alice_notices = notice_scope("alice", 1);
    let notice_id = store
        .list_notifications(&alice_notices, 20, 0, false)
        .expect("list")
        .items[0]
        .id
        .clone();

    // 用原始连接把一条通知的 kind 改成 CHECK 不允许的值（模拟损坏/非法数据）。
    {
        let raw = rusqlite::Connection::open(&path).expect("open raw connection");
        raw.execute_batch("PRAGMA ignore_check_constraints = ON;")
            .expect("bypass check constraints for corruption simulation");
        raw.execute(
            "UPDATE notifications SET kind = 'payment_succeeded' WHERE id = ?1",
            [&notice_id],
        )
        .expect("corrupt one notification kind");
    }
    assert!(
        matches!(
            store.list_notifications(&alice_notices, 20, 0, false),
            Err(StoreError::Sqlite(_))
        ),
        "unknown kinds must fail the list instead of being skipped"
    );
    assert!(
        matches!(
            store.mark_notification_read(&alice_notices, &notice_id),
            Err(StoreError::Sqlite(_))
        ),
        "marking a corrupted row read must not report success"
    );

    // 表不可用：所有通知 API 与新的失败终态都要报错。
    {
        let raw = rusqlite::Connection::open(&path).expect("open raw connection");
        raw.execute_batch("DROP TABLE notifications;")
            .expect("drop notifications table");
    }
    assert!(matches!(
        store.list_notifications(&alice_notices, 20, 0, false),
        Err(StoreError::Sqlite(_))
    ));
    assert!(matches!(
        store.unread_notification_count(&alice_notices),
        Err(StoreError::Sqlite(_))
    ));
    assert!(matches!(
        store.mark_notification_read(&alice_notices, &notice_id),
        Err(StoreError::Sqlite(_))
    ));
    assert!(matches!(
        store.mark_all_notifications_read(&alice_notices),
        Err(StoreError::Sqlite(_))
    ));
    assert!(matches!(
        store.delete_notification(&alice_notices, &notice_id),
        Err(StoreError::Sqlite(_))
    ));
    assert!(matches!(
        store.clear_read_notifications(&alice_notices),
        Err(StoreError::Sqlite(_))
    ));
    assert!(matches!(
        store.clear_all_notifications(&alice_notices),
        Err(StoreError::Sqlite(_))
    ));

    let running = store
        .create_turn_for(&alice, &session.id, NewTurn::new())
        .expect("create running turn");
    let result = store.finish_turn_for(
        &alice,
        &session.id,
        &running.id,
        TurnOutcome::failed("should roll back"),
    );
    assert!(
        matches!(result, Err(StoreError::Sqlite(_))),
        "the terminal transition must fail when its notification cannot be written"
    );
    let unchanged = store
        .get_turn_for(&alice, &session.id, &running.id)
        .expect("read turn after failed finish");
    assert_eq!(
        unchanged.status,
        TurnStatus::Running,
        "a failed notification write must roll back the turn terminal state"
    );
    assert_eq!(unchanged.error, None);
    assert_eq!(unchanged.finished_at, None);
    assert_eq!(
        store
            .get_turn_for(&alice, &session.id, &failed.id)
            .expect("read earlier failed turn")
            .status,
        TurnStatus::Failed,
        "earlier terminal rows stay intact"
    );

    drop(store);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn deleting_a_session_cascades_its_notifications_and_leaves_other_owners_alone() {
    let store = new_store();
    let alice = scope("alice", 1);
    let bob = scope("bob", 1);
    let alice_first = store
        .create_session(NewSession::new(alice.clone(), "alice first"))
        .expect("create first session");
    let alice_second = store
        .create_session(NewSession::new(alice.clone(), "alice second"))
        .expect("create second session");
    let bob_session = store
        .create_session(NewSession::new(bob.clone(), "bob session"))
        .expect("create bob session");
    failed_turn(&store, &alice, &alice_first.id, "first");
    failed_turn(&store, &alice, &alice_second.id, "second");
    failed_turn(&store, &bob, &bob_session.id, "bob");

    assert!(
        store
            .delete_session_scoped(&alice, &alice_first.id)
            .expect("delete first session")
    );
    let page = store
        .list_notifications(&notice_scope("alice", 1), 20, 0, false)
        .expect("list alice after delete");
    assert_eq!(page.total, 1);
    assert_eq!(page.items[0].session_id, alice_second.id);
    assert_eq!(
        store
            .list_notifications(&notice_scope("bob", 1), 20, 0, false)
            .expect("list bob after alice delete")
            .total,
        1
    );

    // bob 不能删除 alice 的会话，其通知也不受影响。
    assert!(
        !store
            .delete_session_scoped(&bob, &alice_second.id)
            .expect("cross-scope delete")
    );
    assert_eq!(
        store
            .list_notifications(&notice_scope("alice", 1), 20, 0, false)
            .expect("list alice after foreign delete")
            .total,
        1
    );
}

#[test]
fn schema_v6_migration_is_idempotent_for_file_databases() {
    let dir = temp_dir("migrate");
    let path = dir.join("chiron.db");
    let store = SqliteStore::open(&path).expect("open file store");
    let alice = scope("alice", 1);
    let session = store
        .create_session(NewSession::new(alice.clone(), "kept session"))
        .expect("create session");
    failed_turn(&store, &alice, &session.id, "kept failure");
    for _ in 0..3 {
        assert_eq!(store.migrate().expect("migrate"), SCHEMA_VERSION);
    }
    assert_eq!(
        store.schema_version().expect("schema version"),
        SCHEMA_VERSION
    );
    let page = store
        .list_notifications(&notice_scope("alice", 1), 20, 0, false)
        .expect("list after re-migrate");
    assert_eq!(page.total, 1);
    assert_eq!(
        store
            .get_session_scoped(&alice, &session.id)
            .expect("session after re-migrate")
            .expect("session exists")
            .title,
        "kept session"
    );
    drop(store);
    let _ = std::fs::remove_dir_all(&dir);
}
