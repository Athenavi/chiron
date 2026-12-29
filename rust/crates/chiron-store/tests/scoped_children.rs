//! 消息 / 回合 / 运行事件作用域 API 的集成测试：归属隔离、跨会话引用与旧无归属会话。
//!
//! 全部使用内存库或系统临时目录下的临时库，不访问真实 appdata 或网络。

use std::fmt::Debug;
use std::path::PathBuf;
use std::thread;
use std::time::Duration;

use chiron_store::{
    NewEvent, NewMessage, NewSession, NewTurn, SCHEMA_VERSION, Session, SessionScope, SqliteStore,
    StoreError, StoreResult, TurnOutcome, TurnStatus, new_id,
};
use rusqlite::Connection;
use serde_json::json;

/// 时间戳步进：大于 Windows 上 `SystemTime` 的最粗粒度（约 15.6ms），保证相邻记录时间戳不同。
const TICK: Duration = Duration::from_millis(20);
const OWNER_ID: &str = "alice";
const TENANT_ID: i64 = 1;

fn owner_scope() -> SessionScope {
    SessionScope::new(OWNER_ID, TENANT_ID)
}

fn other_owner_scope() -> SessionScope {
    SessionScope::new("bob", TENANT_ID)
}

fn other_tenant_scope() -> SessionScope {
    SessionScope::new(OWNER_ID, 2)
}

fn new_store() -> SqliteStore {
    let store = SqliteStore::open_in_memory().expect("open in-memory store");
    assert_eq!(
        store.schema_version().expect("schema version"),
        SCHEMA_VERSION
    );
    store
}

fn create_session(store: &SqliteStore, scope: &SessionScope, title: &str) -> Session {
    store
        .create_session(NewSession::new(scope.clone(), title))
        .expect("create session")
}

fn assert_not_found<T: Debug>(result: StoreResult<T>, entity: &'static str, id: &str) {
    match result {
        Err(StoreError::NotFound {
            entity: found_entity,
            id: found_id,
        }) => {
            assert_eq!(found_entity, entity, "unexpected NotFound entity");
            assert_eq!(found_id, id, "unexpected NotFound id");
        }
        other => panic!("expected NotFound({entity}, {id}), got {other:?}"),
    }
}

fn assert_invalid<T: Debug>(result: StoreResult<T>) {
    match result {
        Err(StoreError::InvalidInput(_)) => {}
        other => panic!("expected InvalidInput, got {other:?}"),
    }
}

/// 在系统临时目录下建一个唯一目录，测试结束时删除。
fn temp_dir(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("chiron-store-{label}-{}", new_id()));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

#[test]
fn scoped_children_work_within_owner_and_tenant() {
    let store = new_store();
    let scope = owner_scope();
    let session = create_session(&store, &scope, "scoped children");
    thread::sleep(TICK);

    // 同一用户 / 租户内追加并读取消息。
    let first = store
        .append_message_for(&scope, &session.id, NewMessage::new("user", "hello"))
        .expect("append first message");
    let second = store
        .append_message_for(
            &scope,
            &session.id,
            NewMessage::new("assistant", "hi").with_metadata("{\"k\":1}"),
        )
        .expect("append second message");
    assert_eq!((first.seq, second.seq), (1, 2));
    assert_eq!(first.session_id, session.id);
    assert_eq!(first.role, "user");
    assert_eq!(first.content, "hello");
    assert!(first.metadata.is_none());
    assert_eq!(second.metadata.as_deref(), Some("{\"k\":1}"));
    assert_eq!(
        store
            .list_messages_for(&scope, &session.id)
            .expect("list messages"),
        vec![first.clone(), second.clone()]
    );
    let reloaded = store
        .get_session_scoped(&scope, &session.id)
        .expect("get session")
        .expect("session exists");
    assert!(reloaded.updated_at > session.updated_at);
    assert_eq!(reloaded.updated_at, second.created_at);

    // 创建 / 结束回合并回读。
    let first_turn = store
        .create_turn_for(&scope, &session.id, NewTurn::new().with_model("m-1"))
        .expect("create first turn");
    assert_eq!(first_turn.status, TurnStatus::Running);
    assert_eq!(first_turn.model.as_deref(), Some("m-1"));
    assert_eq!(
        store
            .get_turn_for(&scope, &session.id, &first_turn.id)
            .expect("get running turn"),
        first_turn
    );
    thread::sleep(TICK);
    let finished = store
        .finish_turn_for(
            &scope,
            &session.id,
            &first_turn.id,
            TurnOutcome::completed().with_tokens(120, 34),
        )
        .expect("finish first turn");
    assert_eq!(finished.status, TurnStatus::Completed);
    assert_eq!(finished.input_tokens, Some(120));
    assert_eq!(finished.output_tokens, Some(34));
    assert!(finished.finished_at.is_some());
    assert!(finished.error.is_none());
    assert_eq!(
        store
            .get_turn_for(&scope, &session.id, &first_turn.id)
            .expect("get finished turn"),
        finished
    );
    thread::sleep(TICK);
    let second_turn = store
        .create_turn_for(&scope, &session.id, NewTurn::new())
        .expect("create second turn");
    let failed = store
        .finish_turn_for(
            &scope,
            &session.id,
            &second_turn.id,
            TurnOutcome::failed("boom"),
        )
        .expect("finish second turn");
    assert_eq!(failed.status, TurnStatus::Failed);
    assert_eq!(failed.error.as_deref(), Some("boom"));
    let turns = store
        .list_turns_for(&scope, &session.id)
        .expect("list turns");
    assert_eq!(
        turns
            .iter()
            .map(|turn| turn.id.as_str())
            .collect::<Vec<_>>(),
        vec![first_turn.id.as_str(), second_turn.id.as_str()]
    );

    // 追加事件并按 cursor 读取。
    for index in 0..5 {
        store
            .append_event_for(
                &scope,
                NewEvent::new(session.id.clone(), "run_event", json!({"index": index}))
                    .with_turn_id(first_turn.id.clone()),
            )
            .expect("append event");
    }
    let without_turn = store
        .append_event_for(
            &scope,
            NewEvent::new(session.id.clone(), "done", json!({"ok": true})),
        )
        .expect("append event without turn");
    assert!(without_turn.turn_id.is_none());

    let all = store
        .list_events_after_for(&scope, &session.id, 0, -1)
        .expect("list all events");
    assert_eq!(all.len(), 6);
    assert!(all.windows(2).all(|pair| pair[0].id < pair[1].id));
    assert_eq!(all[0].kind, "run_event");
    assert_eq!(all[0].payload, "{\"index\":0}");
    assert_eq!(all[0].turn_id.as_deref(), Some(first_turn.id.as_str()));
    assert_eq!(all[5].kind, "done");
    assert_eq!(all[5].payload, "{\"ok\":true}");

    let mut cursor = 0_i64;
    let mut seen = Vec::new();
    loop {
        let page = store
            .list_events_after_for(&scope, &session.id, cursor, 2)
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
    assert!(
        store
            .list_events_after_for(&scope, &session.id, cursor, 2)
            .expect("past end")
            .is_empty()
    );

    // 删除消息只影响消息，会话 / 回合 / 事件保留。
    assert_eq!(
        store
            .delete_messages_for(&scope, &session.id)
            .expect("delete messages"),
        2
    );
    assert!(
        store
            .list_messages_for(&scope, &session.id)
            .expect("list after delete")
            .is_empty()
    );
    assert_eq!(
        store
            .delete_messages_for(&scope, &session.id)
            .expect("delete again"),
        0
    );
    assert!(
        store
            .get_session_scoped(&scope, &session.id)
            .expect("session kept")
            .is_some()
    );
    assert_eq!(
        store
            .list_turns_for(&scope, &session.id)
            .expect("turns kept")
            .len(),
        2
    );
    assert_eq!(
        store
            .list_events_after_for(&scope, &session.id, 0, -1)
            .expect("events kept")
            .len(),
        6
    );
}

#[test]
fn foreign_owner_and_tenant_are_rejected_for_all_child_apis() {
    let store = new_store();
    let alice = owner_scope();
    let session = create_session(&store, &alice, "alice session");
    let message = store
        .append_message_for(&alice, &session.id, NewMessage::new("user", "private"))
        .expect("append owner message");
    let turn = store
        .create_turn_for(&alice, &session.id, NewTurn::new())
        .expect("create owner turn");
    let event = store
        .append_event_for(
            &alice,
            NewEvent::new(session.id.clone(), "run_event", json!({"private": true}))
                .with_turn_id(turn.id.clone()),
        )
        .expect("append owner event");
    let before = store
        .get_session_scoped(&alice, &session.id)
        .expect("get session before")
        .expect("alice session exists");

    for intruder in [other_owner_scope(), other_tenant_scope()] {
        assert_not_found(
            store.append_message_for(&intruder, &session.id, NewMessage::new("user", "hijack")),
            "session",
            &session.id,
        );
        assert_not_found(
            store.list_messages_for(&intruder, &session.id),
            "session",
            &session.id,
        );
        assert_not_found(
            store.delete_messages_for(&intruder, &session.id),
            "session",
            &session.id,
        );
        assert_not_found(
            store.create_turn_for(&intruder, &session.id, NewTurn::new()),
            "session",
            &session.id,
        );
        assert_not_found(
            store.list_turns_for(&intruder, &session.id),
            "session",
            &session.id,
        );
        assert_not_found(
            store.get_turn_for(&intruder, &session.id, &turn.id),
            "session",
            &session.id,
        );
        assert_not_found(
            store.finish_turn_for(&intruder, &session.id, &turn.id, TurnOutcome::completed()),
            "session",
            &session.id,
        );
        assert_not_found(
            store.append_event_for(
                &intruder,
                NewEvent::new(session.id.clone(), "run_event", json!({})),
            ),
            "session",
            &session.id,
        );
        assert_not_found(
            store.append_event_for(
                &intruder,
                NewEvent::new(session.id.clone(), "run_event", json!({}))
                    .with_turn_id(turn.id.clone()),
            ),
            "session",
            &session.id,
        );
        assert_not_found(
            store.list_events_after_for(&intruder, &session.id, 0, -1),
            "session",
            &session.id,
        );

        // 越权方建立自己的会话后，也不能借它引用或读取 alice 的回合 / 事件。
        let intruder_session = create_session(&store, &intruder, "intruder session");
        assert_not_found(
            store.get_turn_for(&intruder, &intruder_session.id, &turn.id),
            "turn",
            &turn.id,
        );
        assert_not_found(
            store.finish_turn_for(
                &intruder,
                &intruder_session.id,
                &turn.id,
                TurnOutcome::completed(),
            ),
            "turn",
            &turn.id,
        );
        assert_not_found(
            store.append_event_for(
                &intruder,
                NewEvent::new(intruder_session.id.clone(), "run_event", json!({}))
                    .with_turn_id(turn.id.clone()),
            ),
            "turn",
            &turn.id,
        );
        assert!(
            store
                .list_events_after_for(&intruder, &intruder_session.id, 0, -1)
                .expect("intruder events")
                .is_empty()
        );
    }

    // alice 的数据与 updated_at 均未被越权调用改变。
    let after = store
        .get_session_scoped(&alice, &session.id)
        .expect("get session after")
        .expect("alice session exists");
    assert_eq!(after, before);
    assert_eq!(
        store
            .list_messages_for(&alice, &session.id)
            .expect("alice messages"),
        vec![message]
    );
    let turns = store
        .list_turns_for(&alice, &session.id)
        .expect("alice turns");
    assert_eq!(turns.len(), 1);
    assert_eq!(turns[0], turn);
    assert_eq!(turns[0].status, TurnStatus::Running);
    assert_eq!(
        store
            .list_events_after_for(&alice, &session.id, 0, -1)
            .expect("alice events"),
        vec![event]
    );

    // 非法 scope 一律 InvalidInput（先于一切读写）。
    for invalid in [
        SessionScope::new("   ", TENANT_ID),
        SessionScope::new(OWNER_ID, 0),
        SessionScope::new(OWNER_ID, -1),
    ] {
        assert_invalid(store.append_message_for(
            &invalid,
            &session.id,
            NewMessage::new("user", "x"),
        ));
        assert_invalid(store.list_messages_for(&invalid, &session.id));
        assert_invalid(store.delete_messages_for(&invalid, &session.id));
        assert_invalid(store.create_turn_for(&invalid, &session.id, NewTurn::new()));
        assert_invalid(store.finish_turn_for(
            &invalid,
            &session.id,
            &turn.id,
            TurnOutcome::completed(),
        ));
        assert_invalid(store.get_turn_for(&invalid, &session.id, &turn.id));
        assert_invalid(store.list_turns_for(&invalid, &session.id));
        assert_invalid(store.append_event_for(
            &invalid,
            NewEvent::new(session.id.clone(), "run_event", json!({})),
        ));
        assert_invalid(store.list_events_after_for(&invalid, &session.id, 0, -1));
    }
    assert_eq!(
        store
            .get_session_scoped(&alice, &session.id)
            .expect("get session final")
            .expect("alice session exists"),
        before
    );
}

#[test]
fn turns_from_other_sessions_are_rejected() {
    let store = new_store();
    let scope = owner_scope();
    let first = create_session(&store, &scope, "first");
    let second = create_session(&store, &scope, "second");
    let turn = store
        .create_turn_for(&scope, &first.id, NewTurn::new())
        .expect("create turn in first");

    // 同一属主、租户下，回合也不能跨会话结束 / 读取。
    assert_not_found(
        store.get_turn_for(&scope, &second.id, &turn.id),
        "turn",
        &turn.id,
    );
    assert_not_found(
        store.finish_turn_for(&scope, &second.id, &turn.id, TurnOutcome::completed()),
        "turn",
        &turn.id,
    );
    assert!(
        store
            .list_turns_for(&scope, &second.id)
            .expect("second turns")
            .is_empty()
    );
    let untouched = store
        .get_turn_for(&scope, &first.id, &turn.id)
        .expect("turn still in first");
    assert_eq!(untouched.status, TurnStatus::Running);
    assert!(untouched.finished_at.is_none());

    let second_turn = store
        .create_turn_for(&scope, &second.id, NewTurn::new())
        .expect("create turn in second");
    assert_not_found(
        store.finish_turn_for(&scope, &first.id, &second_turn.id, TurnOutcome::completed()),
        "turn",
        &second_turn.id,
    );
    let second_untouched = store
        .get_turn_for(&scope, &second.id, &second_turn.id)
        .expect("second turn still running");
    assert_eq!(second_untouched.status, TurnStatus::Running);

    // 不存在的回合 / 会话一律 NotFound。
    assert_not_found(
        store.get_turn_for(&scope, &first.id, "missing-turn"),
        "turn",
        "missing-turn",
    );
    assert_not_found(
        store.finish_turn_for(&scope, &first.id, "missing-turn", TurnOutcome::completed()),
        "turn",
        "missing-turn",
    );
    assert_not_found(
        store.list_turns_for(&scope, "missing-session"),
        "session",
        "missing-session",
    );
    assert_not_found(
        store.get_turn_for(&scope, "missing-session", &turn.id),
        "session",
        "missing-session",
    );
    assert_not_found(
        store.finish_turn_for(
            &scope,
            "missing-session",
            &turn.id,
            TurnOutcome::completed(),
        ),
        "session",
        "missing-session",
    );
}

#[test]
fn cross_session_turn_references_in_events_are_rejected_without_writes() {
    let store = new_store();
    let alice = owner_scope();
    let bob = other_owner_scope();
    let first = create_session(&store, &alice, "first");
    let second = create_session(&store, &alice, "second");
    let turn = store
        .create_turn_for(&alice, &first.id, NewTurn::new())
        .expect("create turn in first");
    let before = store
        .get_session_scoped(&alice, &second.id)
        .expect("get second")
        .expect("second exists");

    // 同一属主、租户下，事件引用了其他会话的回合。
    assert_not_found(
        store.append_event_for(
            &alice,
            NewEvent::new(
                second.id.clone(),
                "run_event",
                json!({"bad": "cross-session"}),
            )
            .with_turn_id(turn.id.clone()),
        ),
        "turn",
        &turn.id,
    );
    assert!(
        store
            .list_events_after_for(&alice, &second.id, 0, -1)
            .expect("second events")
            .is_empty()
    );
    assert!(
        store
            .list_events_after_for(&alice, &first.id, 0, -1)
            .expect("first events")
            .is_empty()
    );

    assert_not_found(
        store.append_event_for(
            &alice,
            NewEvent::new(second.id.clone(), "run_event", json!({})).with_turn_id("missing-turn"),
        ),
        "turn",
        "missing-turn",
    );
    assert!(
        store
            .list_events_after_for(&alice, &second.id, 0, -1)
            .expect("second events")
            .is_empty()
    );

    // 其他属主 / 租户不能向 alice 的会话写事件。
    for intruder in [other_owner_scope(), other_tenant_scope()] {
        assert_not_found(
            store.append_event_for(
                &intruder,
                NewEvent::new(first.id.clone(), "run_event", json!({}))
                    .with_turn_id(turn.id.clone()),
            ),
            "session",
            &first.id,
        );
    }
    assert!(
        store
            .list_events_after_for(&alice, &first.id, 0, -1)
            .expect("first events")
            .is_empty()
    );

    // 越权方引用 alice 的回合写入自己的会话也必须失败。
    let bob_session = create_session(&store, &bob, "bob session");
    assert_not_found(
        store.append_event_for(
            &bob,
            NewEvent::new(bob_session.id.clone(), "run_event", json!({}))
                .with_turn_id(turn.id.clone()),
        ),
        "turn",
        &turn.id,
    );
    assert!(
        store
            .list_events_after_for(&bob, &bob_session.id, 0, -1)
            .expect("bob events")
            .is_empty()
    );

    // 合法的同会话事件可以写入，不带 turn 的事件也可写入。
    let valid = store
        .append_event_for(
            &alice,
            NewEvent::new(first.id.clone(), "run_event", json!({"ok": true}))
                .with_turn_id(turn.id.clone()),
        )
        .expect("append valid event");
    assert_eq!(valid.session_id, first.id);
    assert_eq!(valid.turn_id.as_deref(), Some(turn.id.as_str()));
    let plain = store
        .append_event_for(
            &alice,
            NewEvent::new(second.id.clone(), "done", json!({"ok": true})),
        )
        .expect("append plain event");
    assert!(plain.turn_id.is_none());
    assert_eq!(
        store
            .list_events_after_for(&alice, &first.id, 0, -1)
            .expect("first events")
            .len(),
        1
    );
    assert_eq!(
        store
            .list_events_after_for(&alice, &second.id, 0, -1)
            .expect("second events")
            .len(),
        1
    );

    // 失败的追加不改变会话 updated_at（append_event 本身也不刷新它）。
    let after = store
        .get_session_scoped(&alice, &second.id)
        .expect("get second after")
        .expect("second exists");
    assert_eq!(after.updated_at, before.updated_at);
}

#[test]
fn scoped_child_inputs_are_validated_and_writes_are_atomic() {
    let store = new_store();
    let scope = owner_scope();
    let session = create_session(&store, &scope, "validation");

    assert_invalid(store.append_message_for(&scope, &session.id, NewMessage::new("  ", "x")));
    let message = store
        .append_message_for(
            &scope,
            &session.id,
            NewMessage::new("user", "first").with_id("fixed-message"),
        )
        .expect("append fixed id message");
    assert_eq!(message.seq, 1);

    // 重复 id 的追加失败时，事务回滚，不留下消息也不刷新 updated_at。
    thread::sleep(TICK);
    let before = store
        .get_session_scoped(&scope, &session.id)
        .expect("get session")
        .expect("session exists");
    let duplicate = store.append_message_for(
        &scope,
        &session.id,
        NewMessage::new("user", "duplicate").with_id("fixed-message"),
    );
    match duplicate {
        Err(StoreError::Sqlite(_)) => {}
        other => panic!("expected Sqlite constraint error, got {other:?}"),
    }
    let after = store
        .get_session_scoped(&scope, &session.id)
        .expect("get session")
        .expect("session exists");
    assert_eq!(
        after.updated_at, before.updated_at,
        "failed append must roll back the session touch"
    );
    assert_eq!(
        store
            .list_messages_for(&scope, &session.id)
            .expect("messages")
            .len(),
        1
    );

    // 非终态 / 空白输入 / 非法分页参数。
    let turn = store
        .create_turn_for(&scope, &session.id, NewTurn::new())
        .expect("create turn");
    let not_terminal = TurnOutcome {
        status: TurnStatus::Running,
        error: None,
        input_tokens: None,
        output_tokens: None,
    };
    assert_invalid(store.finish_turn_for(&scope, &session.id, &turn.id, not_terminal));
    assert_eq!(
        store
            .get_turn_for(&scope, &session.id, &turn.id)
            .expect("still running")
            .status,
        TurnStatus::Running
    );
    assert_invalid(
        store.append_event_for(&scope, NewEvent::new(session.id.clone(), "  ", json!({}))),
    );
    assert_invalid(store.list_events_after_for(&scope, &session.id, 0, -2));
    assert!(
        store
            .list_events_after_for(&scope, &session.id, 0, -1)
            .expect("no events")
            .is_empty()
    );

    // 空白回合 id 在事件里按“不存在的回合”拒绝，不写入。
    assert_not_found(
        store.append_event_for(
            &scope,
            NewEvent::new(session.id.clone(), "run_event", json!({})).with_turn_id("  "),
        ),
        "turn",
        "  ",
    );
}

/// 在临时文件里造一个真实的 v1 数据库（旧 schema 与一条旧会话及其子记录）。
fn create_v1_database(path: &std::path::Path) {
    const V1_SCHEMA: &str = include_str!("../src/schema.sql");
    let conn = Connection::open(path).expect("create v1 database");
    conn.execute_batch(V1_SCHEMA).expect("apply v1 schema");
    conn.execute_batch(
        "INSERT INTO sessions (id, title, model, created_at, updated_at, archived)
             VALUES ('legacy', 'legacy title', 'm', 100, 200, 0);
         INSERT INTO messages (id, session_id, seq, role, content, created_at, metadata)
             VALUES ('legacy-message', 'legacy', 1, 'user', 'hello v1', 110, NULL);
         INSERT INTO turns (id, session_id, status, started_at, finished_at, error, model,
                            input_tokens, output_tokens)
             VALUES ('legacy-turn', 'legacy', 'completed', 120, 130, NULL, 'm', 5, 7);
         INSERT INTO run_events (session_id, turn_id, kind, payload, created_at)
             VALUES ('legacy', 'legacy-turn', 'run_event', '{\"legacy\":true}', 140);
         PRAGMA user_version = 1;",
    )
    .expect("seed v1 data");
}

#[test]
#[allow(deprecated)]
fn legacy_unowned_session_is_invisible_to_scoped_child_apis() {
    let dir = temp_dir("legacy-children");
    let path = dir.join("chiron.db");
    create_v1_database(&path);

    let store = SqliteStore::open(&path).expect("upgrade v1 database");
    assert_eq!(
        store.schema_version().expect("schema version"),
        SCHEMA_VERSION
    );

    for scope in [
        SessionScope::new("owner@chiron.local", 1),
        SessionScope::new("alice", 1),
        SessionScope::new("alice", 2),
    ] {
        assert_not_found(
            store.append_message_for(&scope, "legacy", NewMessage::new("user", "x")),
            "session",
            "legacy",
        );
        assert_not_found(
            store.list_messages_for(&scope, "legacy"),
            "session",
            "legacy",
        );
        assert_not_found(
            store.delete_messages_for(&scope, "legacy"),
            "session",
            "legacy",
        );
        assert_not_found(
            store.create_turn_for(&scope, "legacy", NewTurn::new()),
            "session",
            "legacy",
        );
        assert_not_found(store.list_turns_for(&scope, "legacy"), "session", "legacy");
        assert_not_found(
            store.get_turn_for(&scope, "legacy", "legacy-turn"),
            "session",
            "legacy",
        );
        assert_not_found(
            store.finish_turn_for(&scope, "legacy", "legacy-turn", TurnOutcome::completed()),
            "session",
            "legacy",
        );
        assert_not_found(
            store.append_event_for(&scope, NewEvent::new("legacy", "run_event", json!({}))),
            "session",
            "legacy",
        );
        assert_not_found(
            store.append_event_for(
                &scope,
                NewEvent::new("legacy", "run_event", json!({})).with_turn_id("legacy-turn"),
            ),
            "session",
            "legacy",
        );
        assert_not_found(
            store.list_events_after_for(&scope, "legacy", 0, -1),
            "session",
            "legacy",
        );
    }

    // 旧数据仍在未作用域兼容 API 中完整保留，未被作用域调用修改。
    let legacy = store
        .get_session("legacy")
        .expect("get legacy")
        .expect("legacy exists");
    assert_eq!((legacy.owner_id.as_deref(), legacy.tenant_id), (None, None));
    assert_eq!(legacy.updated_at, 200);
    let messages = store.list_messages("legacy").expect("legacy messages");
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0].id, "legacy-message");
    let turns = store.list_turns("legacy").expect("legacy turns");
    assert_eq!(turns.len(), 1);
    assert_eq!(turns[0].status, TurnStatus::Completed);
    let events = store
        .list_events_after("legacy", 0, -1)
        .expect("legacy events");
    assert_eq!(events.len(), 1);

    drop(store);
    let _ = std::fs::remove_dir_all(&dir);
}
