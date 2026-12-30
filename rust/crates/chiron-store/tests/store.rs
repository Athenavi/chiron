//! `chiron-store` 集成测试：使用内存库验证仓储 API，另有一个文件库（WAL）持久化测试。

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use chiron_store::{
    NewEvent, NewMessage, NewSession, NewTurn, SCHEMA_VERSION, SessionScope, SqliteStore,
    StoreError, TurnOutcome, TurnStatus, new_id,
};
use rusqlite::Connection;
use serde_json::json;

/// 时间戳步进：大于 Windows 上 `SystemTime` 的最粗粒度（约 15.6ms），保证相邻记录时间戳不同。
const TICK: Duration = Duration::from_millis(20);
/// 大多数测试共用的归属范围。
const OWNER_ID: &str = "test-owner";
const TENANT_ID: i64 = 1;

/// 本测试文件的默认归属范围。
fn scope() -> SessionScope {
    SessionScope::new(OWNER_ID, TENANT_ID)
}

/// 以默认归属范围构造新会话输入。
fn new_session(title: impl Into<String>) -> NewSession {
    NewSession::new(scope(), title)
}

/// 建一个已完成迁移的内存库。
fn new_store() -> SqliteStore {
    let store = SqliteStore::open_in_memory().expect("open in-memory store");
    assert_eq!(
        store.schema_version().expect("schema version"),
        SCHEMA_VERSION
    );
    store
}

/// 在系统临时目录下建一个唯一目录，测试结束时删除。
fn temp_dir(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("chiron-store-{label}-{}", new_id()));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

#[test]
fn migrate_is_idempotent() {
    let store = new_store();
    for _ in 0..3 {
        assert_eq!(store.migrate().expect("migrate"), SCHEMA_VERSION);
    }
    assert_eq!(
        store.schema_version().expect("schema version"),
        SCHEMA_VERSION
    );
    // 迁移完成后即可写入
    store
        .create_session(new_session("after-migrate"))
        .expect("create session");
}

#[test]
fn session_crud_ordering_and_archiving() {
    let store = new_store();

    let alpha = store
        .create_session(new_session("alpha").with_model("m-1"))
        .expect("create alpha");
    thread::sleep(TICK);
    let beta = store
        .create_session(new_session("beta"))
        .expect("create beta");
    thread::sleep(TICK);
    let gamma = store
        .create_session(new_session("gamma"))
        .expect("create gamma");

    assert_eq!(alpha.title, "alpha");
    assert_eq!(alpha.model.as_deref(), Some("m-1"));
    assert!(!alpha.archived);
    assert_eq!(alpha.created_at, alpha.updated_at);
    assert!(alpha.created_at < beta.created_at && beta.created_at < gamma.created_at);

    // 回读一致；缺失 id 返回 None
    assert_eq!(
        store
            .get_session_scoped(&scope(), &alpha.id)
            .expect("get alpha"),
        Some(alpha.clone())
    );
    assert_eq!(
        store
            .get_session_scoped(&scope(), "missing")
            .expect("get missing"),
        None
    );

    // list_sessions 按 updated_at 降序
    let listed = store
        .list_sessions_scoped(&scope(), false, -1, 0)
        .expect("list sessions");
    assert_eq!(
        listed
            .iter()
            .map(|session| session.id.as_str())
            .collect::<Vec<_>>(),
        vec![gamma.id.as_str(), beta.id.as_str(), alpha.id.as_str()]
    );

    // rename 刷新 updated_at，并把会话顶到列表最前
    thread::sleep(TICK);
    let renamed = store
        .rename_session_scoped(&scope(), &alpha.id, "alpha-2")
        .expect("rename");
    assert_eq!(renamed.title, "alpha-2");
    assert!(renamed.updated_at > gamma.updated_at);
    let listed = store
        .list_sessions_scoped(&scope(), false, -1, 0)
        .expect("list sessions after rename");
    assert_eq!(listed[0].id, alpha.id);

    // touch 只刷新 updated_at
    thread::sleep(TICK);
    let touched_at = store
        .touch_session_scoped(&scope(), &beta.id)
        .expect("touch beta");
    let beta_after = store
        .get_session_scoped(&scope(), &beta.id)
        .expect("get beta")
        .expect("beta exists");
    assert_eq!(beta_after.updated_at, touched_at);
    assert!(touched_at > beta.updated_at);
    assert_eq!(beta_after.title, "beta");

    // 归档后默认列表不再包含，include_archived 时仍可见
    let archived = store
        .archive_session_scoped(&scope(), &beta.id, true)
        .expect("archive beta");
    assert!(archived.archived);
    let visible = store
        .list_sessions_scoped(&scope(), false, -1, 0)
        .expect("list visible");
    assert!(visible.iter().all(|session| session.id != beta.id));
    let all = store
        .list_sessions_scoped(&scope(), true, -1, 0)
        .expect("list all");
    assert_eq!(all.len(), 3);
    assert!(
        all.iter()
            .any(|session| session.id == beta.id && session.archived)
    );

    // 取消归档
    let restored = store
        .archive_session_scoped(&scope(), &beta.id, false)
        .expect("unarchive beta");
    assert!(!restored.archived);
    assert_eq!(
        store
            .list_sessions_scoped(&scope(), false, -1, 0)
            .expect("list visible again")
            .len(),
        3
    );

    // 不存在的会话一律 NotFound
    assert!(matches!(
        store.rename_session_scoped(&scope(), "missing", "x"),
        Err(StoreError::NotFound { .. })
    ));
    assert!(matches!(
        store.touch_session_scoped(&scope(), "missing"),
        Err(StoreError::NotFound { .. })
    ));
    assert!(matches!(
        store.archive_session_scoped(&scope(), "missing", true),
        Err(StoreError::NotFound { .. })
    ));
}

#[test]
fn session_pagination_is_stable() {
    let store = new_store();
    for index in 0..5 {
        thread::sleep(TICK);
        store
            .create_session(new_session(format!("s-{index}")))
            .expect("create session");
    }

    let first = store
        .list_sessions_scoped(&scope(), false, 2, 0)
        .expect("page 1");
    let second = store
        .list_sessions_scoped(&scope(), false, 2, 2)
        .expect("page 2");
    let third = store
        .list_sessions_scoped(&scope(), false, 2, 4)
        .expect("page 3");

    assert_eq!(first.len(), 2);
    assert_eq!(second.len(), 2);
    assert_eq!(third.len(), 1);
    assert_eq!(first[0].title, "s-4");
    assert_eq!(first[1].title, "s-3");
    assert_eq!(second[0].title, "s-2");
    assert_eq!(second[1].title, "s-1");
    assert_eq!(third[0].title, "s-0");

    // limit = -1 表示不限
    assert_eq!(
        store
            .list_sessions_scoped(&scope(), false, -1, 0)
            .expect("no limit")
            .len(),
        5
    );
    // offset 超过总数得到空页
    assert!(
        store
            .list_sessions_scoped(&scope(), false, 2, 10)
            .expect("past end")
            .is_empty()
    );

    // 非法分页参数被拒绝
    assert!(matches!(
        store.list_sessions_scoped(&scope(), false, -2, 0),
        Err(StoreError::InvalidInput(_))
    ));
    assert!(matches!(
        store.list_sessions_scoped(&scope(), false, 10, -1),
        Err(StoreError::InvalidInput(_))
    ));
}

#[test]
#[allow(deprecated)]
fn append_message_assigns_incrementing_seq_and_touches_session() {
    let store = new_store();
    let session = store
        .create_session(new_session("chat"))
        .expect("create session");
    thread::sleep(TICK);

    let first = store
        .append_message(&session.id, NewMessage::new("user", "hello"))
        .expect("msg 1");
    let second = store
        .append_message(&session.id, NewMessage::new("assistant", "hi"))
        .expect("msg 2");
    let third = store
        .append_message(
            &session.id,
            NewMessage::new("user", "bye").with_metadata("{\"k\":1}"),
        )
        .expect("msg 3");

    assert_eq!((first.seq, second.seq, third.seq), (1, 2, 3));
    assert_eq!(first.session_id, session.id);
    assert_eq!(first.role, "user");
    assert_eq!(first.content, "hello");
    assert!(first.metadata.is_none());
    assert_eq!(third.metadata.as_deref(), Some("{\"k\":1}"));
    assert!(first.id != second.id && second.id != third.id);

    // list_messages 按 seq 升序
    let messages = store.list_messages(&session.id).expect("list messages");
    assert_eq!(messages.len(), 3);
    assert_eq!(
        messages
            .iter()
            .map(|message| message.seq)
            .collect::<Vec<_>>(),
        vec![1, 2, 3]
    );
    assert_eq!(messages[1].content, "hi");

    // 追加消息刷新 session.updated_at，且与最后一条消息的 created_at 一致
    let reloaded = store
        .get_session_scoped(&scope(), &session.id)
        .expect("get session")
        .expect("session exists");
    assert!(reloaded.updated_at > session.updated_at);
    assert_eq!(reloaded.updated_at, third.created_at);

    // 追加到不存在的会话失败，且不留下孤儿消息
    let missing = store.append_message("missing", NewMessage::new("user", "x"));
    assert!(matches!(missing, Err(StoreError::NotFound { .. })));
    assert!(
        store
            .list_messages("missing")
            .expect("list orphan messages")
            .is_empty()
    );

    // delete_messages 只删消息，保留会话
    let deleted = store.delete_messages(&session.id).expect("delete messages");
    assert_eq!(deleted, 3);
    assert!(
        store
            .list_messages(&session.id)
            .expect("list after delete")
            .is_empty()
    );
    assert!(
        store
            .get_session_scoped(&scope(), &session.id)
            .expect("session kept")
            .is_some()
    );
}

#[test]
#[allow(deprecated)]
fn delete_session_cascades_to_children() {
    let store = new_store();
    let doomed = store
        .create_session(new_session("doomed"))
        .expect("create doomed session");
    let kept = store
        .create_session(new_session("kept"))
        .expect("create kept session");

    let turn = store
        .create_turn(&doomed.id, NewTurn::new().with_model("m"))
        .expect("create turn");
    store
        .append_message(&doomed.id, NewMessage::new("user", "hello"))
        .expect("append message");
    store
        .append_event(
            NewEvent::new(doomed.id.clone(), "run_event", json!({"n": 1}))
                .with_turn_id(turn.id.clone()),
        )
        .expect("append event");
    store
        .append_message(&kept.id, NewMessage::new("user", "keep me"))
        .expect("append kept message");

    assert!(
        store
            .delete_session_scoped(&scope(), &doomed.id)
            .expect("delete session")
    );
    // 第二次删除返回 false，不报错
    assert!(
        !store
            .delete_session_scoped(&scope(), &doomed.id)
            .expect("delete again")
    );

    assert!(
        store
            .get_session_scoped(&scope(), &doomed.id)
            .expect("get deleted session")
            .is_none()
    );
    assert!(
        store
            .list_messages(&doomed.id)
            .expect("messages after cascade")
            .is_empty()
    );
    assert!(
        store
            .list_turns(&doomed.id)
            .expect("turns after cascade")
            .is_empty()
    );
    assert!(
        store
            .list_events_after(&doomed.id, 0, -1)
            .expect("events after cascade")
            .is_empty()
    );
    assert!(
        store
            .get_turn(&turn.id)
            .expect("turn after cascade")
            .is_none()
    );

    // 其它会话不受影响
    assert_eq!(
        store.list_messages(&kept.id).expect("kept messages").len(),
        1
    );
}

#[test]
#[allow(deprecated)]
fn events_after_uses_cursor_pagination() {
    let store = new_store();
    let session = store
        .create_session(new_session("events"))
        .expect("create session");
    let other = store
        .create_session(new_session("other"))
        .expect("create other session");
    let turn = store
        .create_turn(&session.id, NewTurn::new())
        .expect("create turn");

    for index in 0..5 {
        store
            .append_event(
                NewEvent::new(session.id.clone(), "run_event", json!({"index": index}))
                    .with_turn_id(turn.id.clone()),
            )
            .expect("append event");
    }
    store
        .append_event(NewEvent::new(
            other.id.clone(),
            "run_event",
            json!({"index": 99}),
        ))
        .expect("append other event");

    let all = store
        .list_events_after(&session.id, 0, -1)
        .expect("list all events");
    assert_eq!(all.len(), 5);
    assert!(all.windows(2).all(|pair| pair[0].id < pair[1].id));
    assert_eq!(all[0].kind, "run_event");
    assert_eq!(all[0].payload, "{\"index\":0}");
    assert_eq!(all[0].turn_id.as_deref(), Some(turn.id.as_str()));
    assert_eq!(all[4].payload, "{\"index\":4}");

    // 以 id 为游标分页遍历，结果与一次性读取一致
    let mut cursor = 0_i64;
    let mut seen = Vec::new();
    loop {
        let page = store
            .list_events_after(&session.id, cursor, 2)
            .expect("events page");
        if page.is_empty() {
            break;
        }
        assert!(page.len() <= 2);
        for event in page {
            assert!(event.id > cursor);
            assert_eq!(event.session_id, session.id);
            cursor = event.id;
            seen.push(event.id);
        }
    }
    assert_eq!(seen, all.iter().map(|event| event.id).collect::<Vec<_>>());

    // 越过最后一页得到空结果
    assert!(
        store
            .list_events_after(&session.id, cursor, 2)
            .expect("past end")
            .is_empty()
    );

    // 事件按会话隔离
    assert_eq!(
        store
            .list_events_after(&other.id, 0, -1)
            .expect("other events")
            .len(),
        1
    );

    // 非法 limit
    assert!(matches!(
        store.list_events_after(&session.id, 0, -2),
        Err(StoreError::InvalidInput(_))
    ));
}

#[test]
#[allow(deprecated)]
fn turn_lifecycle_states_and_listing() {
    let store = new_store();
    let session = store
        .create_session(new_session("turns"))
        .expect("create session");

    let running = store
        .create_turn(&session.id, NewTurn::new().with_model("m-1"))
        .expect("create turn");
    assert_eq!(running.status, TurnStatus::Running);
    assert!(running.finished_at.is_none());
    assert!(running.error.is_none());
    assert!(running.input_tokens.is_none());
    assert!(running.output_tokens.is_none());
    assert_eq!(running.model.as_deref(), Some("m-1"));
    assert_eq!(
        store.get_turn(&running.id).expect("get running turn"),
        Some(running.clone())
    );

    // running 不是终态，不能用来结束回合
    let not_terminal = TurnOutcome {
        status: TurnStatus::Running,
        error: None,
        input_tokens: None,
        output_tokens: None,
    };
    assert!(matches!(
        store.finish_turn(&running.id, not_terminal),
        Err(StoreError::InvalidInput(_))
    ));

    let finished = store
        .finish_turn(&running.id, TurnOutcome::completed().with_tokens(120, 34))
        .expect("finish completed turn");
    assert_eq!(finished.status, TurnStatus::Completed);
    assert_eq!(finished.input_tokens, Some(120));
    assert_eq!(finished.output_tokens, Some(34));
    assert!(finished.finished_at.is_some());
    assert!(finished.error.is_none());
    assert_eq!(
        store.get_turn(&running.id).expect("get finished turn"),
        Some(finished.clone())
    );

    thread::sleep(TICK);
    let failed_turn = store
        .create_turn(&session.id, NewTurn::new())
        .expect("create failed turn");
    let failed = store
        .finish_turn(&failed_turn.id, TurnOutcome::failed("provider timeout"))
        .expect("finish failed turn");
    assert_eq!(failed.status, TurnStatus::Failed);
    assert_eq!(failed.error.as_deref(), Some("provider timeout"));

    thread::sleep(TICK);
    let cancelled_turn = store
        .create_turn(&session.id, NewTurn::new())
        .expect("create cancelled turn");
    let cancelled = store
        .finish_turn(&cancelled_turn.id, TurnOutcome::cancelled())
        .expect("finish cancelled turn");
    assert_eq!(cancelled.status, TurnStatus::Cancelled);

    // list_turns 按开始时间升序
    let turns = store.list_turns(&session.id).expect("list turns");
    assert_eq!(
        turns
            .iter()
            .map(|turn| turn.id.as_str())
            .collect::<Vec<_>>(),
        vec![
            running.id.as_str(),
            failed_turn.id.as_str(),
            cancelled_turn.id.as_str()
        ]
    );

    // 未知回合 / 未知会话
    assert!(matches!(
        store.finish_turn("missing", TurnOutcome::completed()),
        Err(StoreError::NotFound { .. })
    ));
    assert!(
        store
            .get_turn("missing")
            .expect("get missing turn")
            .is_none()
    );
    assert!(matches!(
        store.create_turn("missing", NewTurn::new()),
        Err(StoreError::NotFound { .. })
    ));
}

#[test]
fn recover_running_turns_fails_only_running_rows_and_is_idempotent() {
    let store = new_store();
    let session = store
        .create_session(new_session("recovery"))
        .expect("create session");
    let other_session = store
        .create_session(new_session("recovery other"))
        .expect("create other session");
    store
        .append_message_for(&scope(), &session.id, NewMessage::new("user", "keep me"))
        .expect("append message");

    let running_a = store
        .create_turn_for(
            &scope(),
            &session.id,
            NewTurn::new()
                .with_id("turn_running_a")
                .with_model("model-a"),
        )
        .expect("create running a");
    let running_b = store
        .create_turn_for(
            &scope(),
            &other_session.id,
            NewTurn::new().with_id("turn_running_b"),
        )
        .expect("create running b");
    let completed = store
        .create_turn_for(
            &scope(),
            &session.id,
            NewTurn::new().with_id("turn_completed"),
        )
        .expect("create completed turn");
    let completed = store
        .finish_turn_for(
            &scope(),
            &session.id,
            &completed.id,
            TurnOutcome::completed().with_tokens(10, 5),
        )
        .expect("finish completed turn");
    thread::sleep(TICK);
    let cancelled = store
        .create_turn_for(
            &scope(),
            &session.id,
            NewTurn::new().with_id("turn_cancelled"),
        )
        .expect("create cancelled turn");
    let cancelled = store
        .finish_turn_for(
            &scope(),
            &session.id,
            &cancelled.id,
            TurnOutcome::cancelled(),
        )
        .expect("finish cancelled turn");
    let failed = store
        .create_turn_for(&scope(), &session.id, NewTurn::new().with_id("turn_failed"))
        .expect("create failed turn");
    let failed = store
        .finish_turn_for(
            &scope(),
            &session.id,
            &failed.id,
            TurnOutcome::failed("provider timeout"),
        )
        .expect("finish failed turn");

    let recovered = store
        .recover_running_turns("process restart")
        .expect("recover running turns");
    assert_eq!(recovered, 2);
    for (expected, session_id) in [(&running_a, &session.id), (&running_b, &other_session.id)] {
        let turn = store
            .get_turn_for(&scope(), session_id, &expected.id)
            .expect("get recovered turn");
        assert_eq!(turn.id, expected.id);
        assert_eq!(turn.status, TurnStatus::Failed);
        assert_eq!(turn.error.as_deref(), Some("process restart"));
        assert!(turn.finished_at.is_some());
        assert_eq!(turn.started_at, expected.started_at);
        assert_eq!(&turn.session_id, session_id);
        assert_eq!(turn.model, expected.model);
        assert_eq!(turn.input_tokens, None);
        assert_eq!(turn.output_tokens, None);
    }

    // 已处于终态的回合保持原样（包括错误文案、时间与 token 用量）。
    assert_eq!(
        store
            .get_turn_for(&scope(), &session.id, &completed.id)
            .expect("get completed turn"),
        completed
    );
    assert_eq!(
        store
            .get_turn_for(&scope(), &session.id, &cancelled.id)
            .expect("get cancelled turn"),
        cancelled
    );
    assert_eq!(
        store
            .get_turn_for(&scope(), &session.id, &failed.id)
            .expect("get failed turn"),
        failed
    );

    // 归属关联不受影响：原作用域仍可读到会话、消息与回合，其他作用域仍不可见。
    assert!(
        store
            .get_session_scoped(&scope(), &session.id)
            .expect("get scoped session")
            .is_some()
    );
    assert_eq!(
        store
            .list_messages_for(&scope(), &session.id)
            .expect("messages after recovery")[0]
            .content,
        "keep me"
    );
    let other_scope = SessionScope::new("other-owner", TENANT_ID);
    assert!(
        store
            .get_session_scoped(&other_scope, &session.id)
            .expect("get session in other scope")
            .is_none()
    );
    assert!(matches!(
        store.list_turns_for(&other_scope, &session.id),
        Err(StoreError::NotFound { .. })
    ));

    // 重复调用幂等：不再匹配任何 running 行，也不改写已恢复回合。
    let recovered_snapshot = store
        .get_turn_for(&scope(), &session.id, &running_a.id)
        .expect("get recovered turn snapshot");
    assert_eq!(
        store
            .recover_running_turns("another restart")
            .expect("second recovery"),
        0
    );
    assert_eq!(
        store
            .recover_running_turns("another restart")
            .expect("third recovery"),
        0
    );
    assert_eq!(
        store
            .get_turn_for(&scope(), &session.id, &running_a.id)
            .expect("get recovered turn after replay"),
        recovered_snapshot
    );
}

#[test]
fn recovered_running_turns_stay_failed_across_reopen() {
    let dir = temp_dir("recovery-reopen");
    let path = dir.join("chiron.db");
    let (session_id, turn_id) = {
        let store = SqliteStore::open(&path).expect("open file store");
        store.migrate().expect("migrate file store");
        let session = store
            .create_session(new_session("reopen recovery"))
            .expect("create session");
        let turn = store
            .create_turn_for(
                &scope(),
                &session.id,
                NewTurn::new().with_id("turn_reopened"),
            )
            .expect("create running turn");
        assert_eq!(turn.status, TurnStatus::Running);
        (session.id, turn.id)
    };

    {
        let reopened = SqliteStore::open(&path).expect("reopen file store");
        reopened.migrate().expect("migrate reopened store");
        assert_eq!(
            reopened
                .get_turn_for(&scope(), &session_id, &turn_id)
                .expect("running turn after reopen")
                .status,
            TurnStatus::Running,
            "opening the store must not auto-recover running turns"
        );
        assert_eq!(
            reopened
                .recover_running_turns("process crashed")
                .expect("recover after reopen"),
            1
        );
    }

    let reopened = SqliteStore::open(&path).expect("open file store again");
    let turn = reopened
        .get_turn_for(&scope(), &session_id, &turn_id)
        .expect("recovered turn after second reopen");
    assert_eq!(turn.status, TurnStatus::Failed);
    assert_eq!(turn.error.as_deref(), Some("process crashed"));
    assert!(turn.finished_at.is_some());
    assert_eq!(turn.session_id, session_id);

    drop(reopened);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
#[allow(deprecated)]
fn rejects_blank_inputs_and_duplicate_ids() {
    let store = new_store();

    assert!(matches!(
        store.create_session(new_session("blank id").with_id(" ")),
        Err(StoreError::InvalidInput(_))
    ));

    let session = store
        .create_session(new_session("dup"))
        .expect("create session");
    // 主键冲突由 SQLite 约束拒绝
    assert!(matches!(
        store.create_session(new_session("dup").with_id(session.id.clone())),
        Err(StoreError::Sqlite(_))
    ));
    assert!(matches!(
        store.append_message(&session.id, NewMessage::new("", "x")),
        Err(StoreError::InvalidInput(_))
    ));
    assert!(matches!(
        store.append_event(NewEvent::new(session.id.clone(), " ", json!({}))),
        Err(StoreError::InvalidInput(_))
    ));
}

#[test]
#[allow(deprecated)]
fn serde_serializes_camel_case() {
    let store = new_store();
    let session = store
        .create_session(new_session("serde").with_model("gpt-test"))
        .expect("create session");
    let message = store
        .append_message(
            &session.id,
            NewMessage::new("user", "hi").with_metadata("{\"a\":1}"),
        )
        .expect("append message");
    let turn = store
        .create_turn(&session.id, NewTurn::new().with_model("gpt-test"))
        .expect("create turn");
    let turn = store
        .finish_turn(&turn.id, TurnOutcome::completed().with_tokens(10, 20))
        .expect("finish turn");
    let event = store
        .append_event(
            NewEvent::new(session.id.clone(), "run_event", json!({"ok": true}))
                .with_turn_id(turn.id.clone()),
        )
        .expect("append event");

    let session_json = serde_json::to_value(&session).expect("session json");
    assert_eq!(session_json["id"], json!(session.id));
    assert_eq!(session_json["createdAt"], json!(session.created_at));
    assert_eq!(session_json["updatedAt"], json!(session.updated_at));
    assert_eq!(session_json["archived"], json!(false));
    assert!(session_json.get("created_at").is_none());
    assert!(session_json.get("updated_at").is_none());

    let message_json = serde_json::to_value(&message).expect("message json");
    assert_eq!(message_json["sessionId"], json!(session.id));
    assert_eq!(message_json["seq"], json!(1));
    assert_eq!(message_json["metadata"], json!("{\"a\":1}"));
    assert!(message_json.get("session_id").is_none());

    let turn_json = serde_json::to_value(&turn).expect("turn json");
    assert_eq!(turn_json["status"], json!("completed"));
    assert_eq!(turn_json["startedAt"], json!(turn.started_at));
    assert_eq!(turn_json["finishedAt"], json!(turn.finished_at));
    assert_eq!(turn_json["inputTokens"], json!(10));
    assert_eq!(turn_json["outputTokens"], json!(20));
    assert!(turn_json.get("input_tokens").is_none());

    let event_json = serde_json::to_value(&event).expect("event json");
    assert_eq!(event_json["sessionId"], json!(session.id));
    assert_eq!(event_json["turnId"], json!(turn.id));
    assert_eq!(event_json["kind"], json!("run_event"));
    assert_eq!(event_json["createdAt"], json!(event.created_at));
    assert!(event_json.get("turn_id").is_none());

    // 反序列化同样接受 camelCase
    let round_trip: chiron_store::Session =
        serde_json::from_value(session_json).expect("session round trip");
    assert_eq!(round_trip, session);
}

#[test]
#[allow(deprecated)]
fn file_backed_store_persists_across_reopen() {
    let dir = temp_dir("reopen");
    let path = dir.join("chiron.db");

    {
        let store = SqliteStore::open(&path).expect("open file store");
        let session = store
            .create_session(new_session("persisted"))
            .expect("create session");
        store
            .append_message(&session.id, NewMessage::new("user", "hi"))
            .expect("append message");
        store
            .append_event(NewEvent::new(
                session.id.clone(),
                "run_event",
                json!({"ok": true}),
            ))
            .expect("append event");
        let turn = store
            .create_turn(&session.id, NewTurn::new())
            .expect("create turn");
        store
            .finish_turn(&turn.id, TurnOutcome::completed())
            .expect("finish turn");
    }

    let reopened = SqliteStore::open(&path).expect("reopen file store");
    assert_eq!(reopened.migrate().expect("migrate"), SCHEMA_VERSION);

    let sessions = reopened
        .list_sessions_scoped(&scope(), true, -1, 0)
        .expect("list sessions");
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0].title, "persisted");
    assert_eq!(
        reopened
            .list_messages(&sessions[0].id)
            .expect("list messages")
            .len(),
        1
    );
    assert_eq!(
        reopened
            .list_events_after(&sessions[0].id, 0, -1)
            .expect("list events")
            .len(),
        1
    );
    assert_eq!(
        reopened
            .list_turns(&sessions[0].id)
            .expect("list turns")
            .len(),
        1
    );

    // 重开后外键级联仍然生效（PRAGMA foreign_keys 是连接级设置）
    assert!(
        reopened
            .delete_session_scoped(&scope(), &sessions[0].id)
            .expect("delete")
    );
    assert!(
        reopened
            .list_messages(&sessions[0].id)
            .expect("messages after cascade")
            .is_empty()
    );
    assert!(
        reopened
            .list_turns(&sessions[0].id)
            .expect("turns after cascade")
            .is_empty()
    );

    drop(reopened);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
#[allow(deprecated)]
fn store_is_shareable_across_threads() {
    let dir = temp_dir("threads");
    let path = dir.join("chiron.db");
    let store = Arc::new(SqliteStore::open(&path).expect("open file store"));
    let session = store
        .create_session(new_session("threaded"))
        .expect("create session");

    let mut handles = Vec::new();
    for worker in 0..4 {
        let store = Arc::clone(&store);
        let session_id = session.id.clone();
        handles.push(thread::spawn(move || {
            for index in 0..5 {
                store
                    .append_message(
                        &session_id,
                        NewMessage::new("user", format!("w{worker}-{index}")),
                    )
                    .expect("append message from worker");
            }
        }));
    }
    for handle in handles {
        handle.join().expect("worker thread joined");
    }

    // 并发追加后 seq 连续且不重复
    let messages = store.list_messages(&session.id).expect("list messages");
    assert_eq!(messages.len(), 20);
    assert_eq!(
        messages
            .iter()
            .map(|message| message.seq)
            .collect::<Vec<_>>(),
        (1..=20).collect::<Vec<i64>>()
    );

    drop(store);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn new_id_is_unique_and_time_prefixed() {
    let ids: Vec<String> = (0..200).map(|_| new_id()).collect();
    let unique: BTreeSet<&str> = ids.iter().map(String::as_str).collect();
    assert_eq!(unique.len(), ids.len());
    assert!(ids.iter().all(|id| id.len() >= 16));
    // 时间前缀单调不减（同毫秒内按序号递增）
    assert!(ids.windows(2).all(|pair| pair[0] <= pair[1]));
}

#[test]
fn session_count_and_created_order_are_exact() {
    let store = new_store();
    let first = store
        .create_session(new_session("first"))
        .expect("create first");
    thread::sleep(TICK);
    let second = store
        .create_session(new_session("second"))
        .expect("create second");
    thread::sleep(TICK);
    let third = store
        .create_session(new_session("third"))
        .expect("create third");

    assert_eq!(
        store
            .count_sessions_scoped(&scope(), false)
            .expect("count active"),
        3
    );
    assert_eq!(
        store
            .count_sessions_scoped(&scope(), true)
            .expect("count all"),
        3
    );

    // 更新 first 会改变按 updated_at 的排序，但按创建时间的列表仍以创建先后为准。
    thread::sleep(TICK);
    store
        .rename_session_scoped(&scope(), &first.id, "first renamed")
        .expect("rename first");
    let by_updated = store
        .list_sessions_scoped(&scope(), false, -1, 0)
        .expect("by updated");
    assert_eq!(by_updated[0].id, first.id);
    let by_created = store
        .list_sessions_by_created_scoped(&scope(), false, -1, 0)
        .expect("by created");
    assert_eq!(
        by_created
            .iter()
            .map(|session| session.id.as_str())
            .collect::<Vec<_>>(),
        vec![third.id.as_str(), second.id.as_str(), first.id.as_str()]
    );
    let page = store
        .list_sessions_by_created_scoped(&scope(), false, 2, 1)
        .expect("created page");
    assert_eq!(
        page.iter()
            .map(|session| session.id.as_str())
            .collect::<Vec<_>>(),
        vec![second.id.as_str(), first.id.as_str()]
    );

    // 归档会话默认不计入，include_archived 时重新计入。
    store
        .archive_session_scoped(&scope(), &second.id, true)
        .expect("archive second");
    assert_eq!(
        store
            .count_sessions_scoped(&scope(), false)
            .expect("count active"),
        2
    );
    assert_eq!(
        store
            .count_sessions_scoped(&scope(), true)
            .expect("count all"),
        3
    );
    assert_eq!(
        store
            .list_sessions_by_created_scoped(&scope(), false, -1, 0)
            .expect("active by created")
            .len(),
        2
    );
    assert!(matches!(
        store.list_sessions_by_created_scoped(&scope(), false, -2, 0),
        Err(StoreError::InvalidInput(_))
    ));
    assert!(matches!(
        store.list_sessions_by_created_scoped(&scope(), false, 1, -1),
        Err(StoreError::InvalidInput(_))
    ));
}

#[test]
fn scoped_session_apis_isolate_users_and_tenants() {
    let store = new_store();
    let alice = SessionScope::new("alice", 1);
    let bob = SessionScope::new("bob", 1);
    let alice_tenant_two = SessionScope::new("alice", 2);

    let alice_session = store
        .create_session(NewSession::new(alice.clone(), "alice one"))
        .expect("create alice session");
    let bob_session = store
        .create_session(NewSession::new(bob.clone(), "bob one"))
        .expect("create bob session");
    let tenant_two_session = store
        .create_session(NewSession::new(
            alice_tenant_two.clone(),
            "alice tenant two",
        ))
        .expect("create tenant-two session");
    assert_eq!(alice_session.owner_id.as_deref(), Some("alice"));
    assert_eq!(alice_session.tenant_id, Some(1));
    assert_eq!(bob_session.owner_id.as_deref(), Some("bob"));
    assert_eq!(tenant_two_session.owner_id.as_deref(), Some("alice"));
    assert_eq!(tenant_two_session.tenant_id, Some(2));

    let ids = |scope: &SessionScope| {
        store
            .list_sessions_by_created_scoped(scope, true, -1, 0)
            .expect("scoped list")
            .into_iter()
            .map(|session| session.id)
            .collect::<Vec<_>>()
    };
    assert_eq!(ids(&alice), vec![alice_session.id.clone()]);
    assert_eq!(ids(&bob), vec![bob_session.id.clone()]);
    assert_eq!(ids(&alice_tenant_two), vec![tenant_two_session.id.clone()]);
    assert_eq!(store.count_sessions_scoped(&alice, true).expect("count"), 1);
    assert_eq!(store.count_sessions_scoped(&bob, true).expect("count"), 1);
    assert_eq!(
        store
            .count_sessions_scoped(&alice_tenant_two, true)
            .expect("count"),
        1
    );

    // Reads only match the full owner+tenant pair.
    assert!(
        store
            .get_session_scoped(&alice, &alice_session.id)
            .expect("alice get")
            .is_some()
    );
    for other in [&bob, &alice_tenant_two] {
        assert!(
            store
                .get_session_scoped(other, &alice_session.id)
                .expect("foreign get")
                .is_none()
        );
    }

    // A different user or tenant cannot rename/archive/delete someone else's session.
    for other in [&bob, &alice_tenant_two] {
        assert!(matches!(
            store.rename_session_scoped(other, &alice_session.id, "hijacked"),
            Err(StoreError::NotFound { .. })
        ));
        assert!(matches!(
            store.archive_session_scoped(other, &alice_session.id, true),
            Err(StoreError::NotFound { .. })
        ));
        assert!(
            !store
                .delete_session_scoped(other, &alice_session.id)
                .expect("foreign delete")
        );
    }
    let still_alice = store
        .get_session_scoped(&alice, &alice_session.id)
        .expect("alice get")
        .expect("alice session intact");
    assert_eq!(still_alice.title, "alice one");
    assert!(!still_alice.archived);

    let renamed = store
        .rename_session_scoped(&alice, &alice_session.id, "alice renamed")
        .expect("owner rename");
    assert_eq!(renamed.title, "alice renamed");
    let archived = store
        .archive_session_scoped(&alice, &alice_session.id, true)
        .expect("owner archive");
    assert!(archived.archived);
    assert!(
        store
            .list_sessions_scoped(&alice, false, -1, 0)
            .expect("visible list")
            .is_empty()
    );
    assert_eq!(
        store
            .count_sessions_scoped(&alice, false)
            .expect("active count"),
        0
    );
    assert_eq!(
        store
            .list_sessions_scoped(&alice, true, -1, 0)
            .expect("all list")
            .len(),
        1
    );
    assert!(
        store
            .touch_session_scoped(&alice, &alice_session.id)
            .is_ok()
    );
    assert!(
        store
            .delete_session_scoped(&alice, &alice_session.id)
            .expect("owner delete")
    );
    assert!(
        store
            .get_session_scoped(&alice, &alice_session.id)
            .expect("get deleted")
            .is_none()
    );
    assert_eq!(ids(&bob), vec![bob_session.id.clone()]);
    assert_eq!(ids(&alice_tenant_two), vec![tenant_two_session.id.clone()]);

    // Invalid scopes fail closed instead of falling back to an unscoped query.
    for invalid in [
        SessionScope::new("   ", 1),
        SessionScope::new("alice", 0),
        SessionScope::new("alice", -3),
    ] {
        assert!(matches!(
            store.create_session(NewSession::new(invalid.clone(), "must fail")),
            Err(StoreError::InvalidInput(_))
        ));
        assert!(matches!(
            store.list_sessions_by_created_scoped(&invalid, true, -1, 0),
            Err(StoreError::InvalidInput(_))
        ));
        assert!(matches!(
            store.get_session_scoped(&invalid, &bob_session.id),
            Err(StoreError::InvalidInput(_))
        ));
        assert!(matches!(
            store.delete_session_scoped(&invalid, &bob_session.id),
            Err(StoreError::InvalidInput(_))
        ));
    }
    assert!(
        store
            .get_session_scoped(&bob, &bob_session.id)
            .expect("bob still exists")
            .is_some()
    );
}

/// 在临时文件里造一个真实的 v3 数据库（v1 + v2 schema、v3 用户列与一条旧会话及子记录）。
fn create_v3_database(path: &std::path::Path) {
    const V1_SCHEMA: &str = include_str!("../src/schema.sql");
    const V2_SCHEMA: &str = include_str!("../src/schema_v2.sql");
    let conn = Connection::open(path).expect("create v3 database");
    conn.execute_batch(V1_SCHEMA).expect("apply v1 schema");
    conn.execute_batch(V2_SCHEMA).expect("apply v2 schema");
    conn.execute_batch(
        "ALTER TABLE users ADD COLUMN name TEXT NOT NULL DEFAULT '';
         ALTER TABLE users ADD COLUMN nickname TEXT NOT NULL DEFAULT '';
         ALTER TABLE users ADD COLUMN role TEXT NOT NULL DEFAULT 'member';
         ALTER TABLE users ADD COLUMN tenant_id INTEGER NOT NULL DEFAULT 1;
         ALTER TABLE users ADD COLUMN must_change_password INTEGER NOT NULL DEFAULT 0
             CHECK (must_change_password IN (0, 1));
         INSERT INTO sessions (id, title, model, created_at, updated_at, archived)
             VALUES ('legacy', 'legacy title', 'm', 100, 200, 0);
         INSERT INTO messages (id, session_id, seq, role, content, created_at, metadata)
             VALUES ('legacy-message', 'legacy', 1, 'user', 'hello v3', 110, NULL);
         INSERT INTO turns (id, session_id, status, started_at, finished_at, model)
             VALUES ('legacy-turn', 'legacy', 'completed', 120, 130, 'm');
         INSERT INTO run_events (session_id, turn_id, kind, payload, created_at)
             VALUES ('legacy', 'legacy-turn', 'run_event', '{\"legacy\":true}', 140);
         PRAGMA user_version = 3;",
    )
    .expect("seed v3 data");
}

#[test]
#[allow(deprecated)]
fn v3_sessions_upgrade_unowned_and_old_apis_keep_working() {
    let dir = temp_dir("v3-upgrade");
    let path = dir.join("chiron.db");
    create_v3_database(&path);

    let store = SqliteStore::open(&path).expect("upgrade v3 database");
    assert_eq!(
        store.schema_version().expect("schema version"),
        SCHEMA_VERSION
    );
    let scopes = [
        SessionScope::new("owner@chiron.local", 1),
        SessionScope::new("alice", 1),
        SessionScope::new("alice", 2),
    ];
    for scope in &scopes {
        assert_eq!(
            store
                .count_sessions_scoped(scope, true)
                .expect("scoped count"),
            0
        );
        assert!(
            store
                .list_sessions_scoped(scope, true, -1, 0)
                .expect("scoped list")
                .is_empty()
        );
        assert!(
            store
                .list_sessions_by_created_scoped(scope, true, -1, 0)
                .expect("scoped created list")
                .is_empty()
        );
        assert!(
            store
                .get_session_scoped(scope, "legacy")
                .expect("scoped get")
                .is_none()
        );
        assert!(matches!(
            store.rename_session_scoped(scope, "legacy", "hijacked"),
            Err(StoreError::NotFound { .. })
        ));
        assert!(matches!(
            store.archive_session_scoped(scope, "legacy", true),
            Err(StoreError::NotFound { .. })
        ));
        assert!(
            !store
                .delete_session_scoped(scope, "legacy")
                .expect("scoped delete")
        );
    }

    // Old data survives v4 under the unscoped compatibility APIs; it stays unowned.
    let legacy = store
        .get_session("legacy")
        .expect("legacy get")
        .expect("legacy exists");
    assert_eq!(legacy.title, "legacy title");
    assert_eq!(legacy.owner_id, None);
    assert_eq!(legacy.tenant_id, None);
    assert_eq!(store.count_sessions(true).expect("legacy count"), 1);
    assert_eq!(
        store.list_sessions(true, -1, 0).expect("legacy list").len(),
        1
    );
    assert_eq!(
        store
            .list_sessions_by_created(true, -1, 0)
            .expect("legacy created list")
            .len(),
        1
    );
    assert_eq!(store.list_messages("legacy").expect("messages").len(), 1);
    assert_eq!(store.list_turns("legacy").expect("turns").len(), 1);
    assert_eq!(
        store
            .list_events_after("legacy", 0, -1)
            .expect("events")
            .len(),
        1
    );

    let alice = &scopes[1];
    let created = store
        .create_session(NewSession::new(alice.clone(), "new owned"))
        .expect("create owned session");
    assert_eq!(created.owner_id.as_deref(), Some("alice"));
    assert_eq!(store.count_sessions_scoped(alice, true).expect("count"), 1);
    assert_eq!(
        store
            .count_sessions_scoped(&scopes[0], true)
            .expect("other scope count"),
        0
    );
    drop(store);

    let conn = Connection::open(&path).expect("open raw database");
    let ownership: (Option<String>, Option<i64>) = conn
        .query_row(
            "SELECT owner_id, tenant_id FROM sessions WHERE id = 'legacy'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("legacy ownership");
    assert_eq!(ownership, (None, None));
    let total: i64 = conn
        .query_row("SELECT COUNT(*) FROM sessions", [], |row| row.get(0))
        .expect("count rows");
    assert_eq!(total, 2);
    drop(conn);

    // Unscoped mutating APIs keep their legacy behavior for recovery/migration tools.
    let store = SqliteStore::open(&path).expect("reopen");
    let renamed = store
        .rename_session("legacy", "legacy renamed")
        .expect("unscoped rename");
    assert_eq!(renamed.title, "legacy renamed");
    let archived = store
        .archive_session("legacy", true)
        .expect("unscoped archive");
    assert!(archived.archived);
    assert!(store.delete_session("legacy").expect("unscoped delete"));
    assert!(
        store
            .get_session("legacy")
            .expect("get after delete")
            .is_none()
    );
    assert!(
        store
            .list_messages("legacy")
            .expect("messages after cascade")
            .is_empty()
    );
    assert_eq!(
        store
            .count_sessions_scoped(alice, true)
            .expect("owned session kept"),
        1
    );
    drop(store);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn schema_version_includes_notifications_migration() {
    // 迁移脚本与 PRAGMA 字面量须与常量保持一致；v6 新增系统通知表，后续领域可继续追加。
    const {
        assert!(SCHEMA_VERSION >= 6);
    }
}
