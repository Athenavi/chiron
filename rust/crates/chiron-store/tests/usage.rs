//! Token 用量聚合：按 owner + tenant 隔离、UTC 日桶、半开时间范围、空数据与 fail-closed。

use std::path::{Path, PathBuf};

use chiron_store::{
    NewSession, NewTurn, SCHEMA_VERSION, SessionScope, SqliteStore, StoreError, TurnOutcome,
    UsageQuery, UsageSummary, new_id,
};
use rusqlite::Connection;
use serde_json::json;

fn alice() -> SessionScope {
    SessionScope::new("alice", 1)
}
const JAN_1: i64 = 1_767_225_600_000;
const JAN_1_LAST_MS: i64 = 1_767_311_999_999;
const JAN_2: i64 = 1_767_312_000_000;
const JAN_3_NOON: i64 = 1_767_441_600_000;

fn temp_dir(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("chiron-store-usage-{label}-{}", new_id()));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn store_at(dir: &Path) -> (PathBuf, SqliteStore) {
    let path = dir.join("chiron.db");
    let store = SqliteStore::open(&path).expect("open file store");
    (path, store)
}

fn add_turn(
    store: &SqliteStore,
    path: &Path,
    scope: &SessionScope,
    session_id: &str,
    model: Option<&str>,
    started_at: i64,
    outcome: Option<TurnOutcome>,
) -> String {
    let request = match model {
        Some(model) => NewTurn::new().with_model(model),
        None => NewTurn::new(),
    };
    let turn = store
        .create_turn_for(scope, session_id, request)
        .expect("create turn");
    if let Some(outcome) = outcome {
        store
            .finish_turn_for(scope, session_id, &turn.id, outcome)
            .expect("finish turn");
    }
    // store 的写入使用当前时间；测试把 started_at 固定到已知 UTC 日期以验证分桶与边界。
    let raw = Connection::open(path).expect("open raw connection");
    raw.execute(
        "UPDATE turns SET started_at = ?1 WHERE id = ?2",
        rusqlite::params![started_at, turn.id],
    )
    .expect("set started_at");
    turn.id
}

fn expected_days() -> serde_json::Value {
    json!([
        {
            "date": "2026-01-01",
            "turns": 3,
            "inputTokens": 111,
            "outputTokens": 56,
            "turnsMissingTokens": 0
        },
        {
            "date": "2026-01-02",
            "turns": 1,
            "inputTokens": 7,
            "outputTokens": 0,
            "turnsMissingTokens": 1
        },
        {
            "date": "2026-01-03",
            "turns": 1,
            "inputTokens": 0,
            "outputTokens": 0,
            "turnsMissingTokens": 1
        }
    ])
}

#[test]
fn usage_is_zero_and_empty_for_a_scope_without_turns() {
    let dir = temp_dir("empty");
    let (_path, store) = store_at(&dir);

    let summary = store
        .usage_summary_for(&SessionScope::new("nobody", 1), &UsageQuery::new())
        .expect("empty usage");
    assert_eq!(summary, UsageSummary::default());
    assert_eq!(
        serde_json::to_value(&summary).expect("serialize"),
        json!({
            "from": null,
            "to": null,
            "total": {
                "turns": 0,
                "inputTokens": 0,
                "outputTokens": 0,
                "turnsMissingTokens": 0
            },
            "days": [],
            "byStatus": [],
            "byModel": []
        })
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn usage_aggregates_real_tokens_with_owner_tenant_isolation_and_archived_sessions() {
    let dir = temp_dir("aggregate");
    let (path, store) = store_at(&dir);

    let alice = alice();
    let bob = SessionScope::new("bob", 1);
    let alice_other_tenant = SessionScope::new("alice", 2);

    let main = store
        .create_session(NewSession::new(alice.clone(), "alice main"))
        .expect("create main session");
    add_turn(
        &store,
        &path,
        &alice,
        &main.id,
        Some("model-a"),
        JAN_1,
        Some(TurnOutcome::completed().with_tokens(100, 50)),
    );
    add_turn(
        &store,
        &path,
        &alice,
        &main.id,
        Some("model-a"),
        JAN_1_LAST_MS,
        Some(TurnOutcome::completed().with_tokens(10, 5)),
    );
    // 只有 input_tokens 有真实值：output 不估算，如实计为缺失。
    let mut partial = TurnOutcome::failed("upstream failed after prompt");
    partial.input_tokens = Some(7);
    add_turn(
        &store,
        &path,
        &alice,
        &main.id,
        Some("model-b"),
        JAN_2,
        Some(partial),
    );
    // 运行中的回合尚无 token 数据。
    add_turn(&store, &path, &alice, &main.id, None, JAN_3_NOON, None);

    // 已归档会话仍保留其回合与真实 token，应计入用量。
    let archived = store
        .create_session(NewSession::new(alice.clone(), "archived"))
        .expect("create archived session");
    add_turn(
        &store,
        &path,
        &alice,
        &archived.id,
        Some("model-a"),
        JAN_1 + 1,
        Some(TurnOutcome::completed().with_tokens(1, 1)),
    );
    store
        .archive_session_scoped(&alice, &archived.id, true)
        .expect("archive session");

    // 其它用户（同租户）与同用户（其它租户）的回合都不得泄漏。
    let bob_session = store
        .create_session(NewSession::new(bob.clone(), "bob main"))
        .expect("create bob session");
    add_turn(
        &store,
        &path,
        &bob,
        &bob_session.id,
        Some("model-z"),
        JAN_1,
        Some(TurnOutcome::completed().with_tokens(500, 400)),
    );
    let other_tenant_session = store
        .create_session(NewSession::new(
            alice_other_tenant.clone(),
            "alice elsewhere",
        ))
        .expect("create other-tenant session");
    add_turn(
        &store,
        &path,
        &alice_other_tenant,
        &other_tenant_session.id,
        Some("model-z"),
        JAN_1,
        Some(TurnOutcome::completed().with_tokens(1000, 1000)),
    );

    // 模拟迁移前没有归属的旧会话（owner/tenant 为 NULL）：其回合不属于任何作用域，
    // 不能出现在任何用户的用量里。
    let raw = Connection::open(&path).expect("open raw connection");
    raw.execute_batch(
        "DROP TRIGGER sessions_require_owner_insert;
         INSERT INTO sessions (id, title, model, created_at, updated_at, archived, owner_id, tenant_id)
             VALUES ('legacy-unowned', 'legacy', NULL, 1, 1, 0, NULL, NULL);
         INSERT INTO turns
             (id, session_id, status, started_at, finished_at, error, model, input_tokens, output_tokens)
             VALUES ('legacy-unowned-turn', 'legacy-unowned', 'completed', 1767225600000,
                     1767225600001, NULL, 'model-legacy', 9999, 9999);",
    )
    .expect("insert unowned legacy session and turn");

    let summary = store
        .usage_summary_for(&alice, &UsageQuery::new())
        .expect("aggregate alice usage");
    assert_eq!(
        serde_json::to_value(&summary).expect("serialize"),
        json!({
            "from": null,
            "to": null,
            "total": {
                "turns": 5,
                "inputTokens": 118,
                "outputTokens": 56,
                "turnsMissingTokens": 2
            },
            "days": expected_days(),
            "byStatus": [
                {
                    "status": "completed",
                    "turns": 3,
                    "inputTokens": 111,
                    "outputTokens": 56,
                    "turnsMissingTokens": 0
                },
                {
                    "status": "failed",
                    "turns": 1,
                    "inputTokens": 7,
                    "outputTokens": 0,
                    "turnsMissingTokens": 1
                },
                {
                    "status": "running",
                    "turns": 1,
                    "inputTokens": 0,
                    "outputTokens": 0,
                    "turnsMissingTokens": 1
                }
            ],
            "byModel": [
                {
                    "model": "model-a",
                    "turns": 3,
                    "inputTokens": 111,
                    "outputTokens": 56,
                    "turnsMissingTokens": 0
                },
                {
                    "model": "model-b",
                    "turns": 1,
                    "inputTokens": 7,
                    "outputTokens": 0,
                    "turnsMissingTokens": 1
                },
                {
                    "model": null,
                    "turns": 1,
                    "inputTokens": 0,
                    "outputTokens": 0,
                    "turnsMissingTokens": 1
                }
            ]
        })
    );

    // 删除归档会话后其回合随级联删除消失，其余统计不受影响。
    assert!(
        store
            .delete_session_scoped(&alice, &archived.id)
            .expect("delete archived session")
    );
    let after_delete = store
        .usage_summary_for(&alice, &UsageQuery::new())
        .expect("aggregate after delete");
    assert_eq!(after_delete.total.turns, 4);
    assert_eq!(after_delete.total.input_tokens, 117);
    assert_eq!(after_delete.total.output_tokens, 55);
    assert_eq!(after_delete.total.turns_missing_tokens, 2);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn usage_range_is_half_open_by_started_at_and_echoes_bounds() {
    let dir = temp_dir("range");
    let (path, store) = store_at(&dir);
    let alice = alice();
    let session = store
        .create_session(NewSession::new(alice.clone(), "range"))
        .expect("create session");
    add_turn(
        &store,
        &path,
        &alice,
        &session.id,
        Some("model-a"),
        JAN_1,
        Some(TurnOutcome::completed().with_tokens(100, 50)),
    );
    add_turn(
        &store,
        &path,
        &alice,
        &session.id,
        Some("model-a"),
        JAN_1_LAST_MS,
        Some(TurnOutcome::completed().with_tokens(10, 5)),
    );
    let mut partial = TurnOutcome::failed("boom");
    partial.input_tokens = Some(7);
    add_turn(
        &store,
        &path,
        &alice,
        &session.id,
        Some("model-b"),
        JAN_2,
        Some(partial),
    );
    add_turn(&store, &path, &alice, &session.id, None, JAN_3_NOON, None);

    let full = store
        .usage_summary_for(&alice, &UsageQuery::new())
        .expect("full range");
    assert_eq!(full.total.turns, 4);
    assert_eq!(full.total.input_tokens, 117);
    assert_eq!(full.total.output_tokens, 55);
    assert_eq!(full.total.turns_missing_tokens, 2);
    assert_eq!(full.days.len(), 3);

    // from 闭：恰好在 JAN_2 开始的回合被包含；to 开：同一边界不包含。
    let from_jan2 = store
        .usage_summary_for(
            &alice,
            &UsageQuery {
                from: Some(JAN_2),
                to: None,
            },
        )
        .expect("from jan2");
    assert_eq!(from_jan2.from, Some(JAN_2));
    assert_eq!(from_jan2.to, None);
    assert_eq!(from_jan2.total.turns, 2);
    assert_eq!(from_jan2.total.input_tokens, 7);
    assert_eq!(from_jan2.total.output_tokens, 0);
    assert_eq!(from_jan2.total.turns_missing_tokens, 2);
    assert_eq!(
        from_jan2
            .days
            .iter()
            .map(|day| day.date.as_str())
            .collect::<Vec<_>>(),
        vec!["2026-01-02", "2026-01-03"]
    );

    // 恰好落在 to 边界的 JAN_2 回合不计入；JAN_1 最后一毫秒的回合仍在范围内。
    let ends_at_jan2 = store
        .usage_summary_for(
            &alice,
            &UsageQuery {
                from: Some(JAN_1_LAST_MS),
                to: Some(JAN_2),
            },
        )
        .expect("ends at jan2");
    assert_eq!(ends_at_jan2.from, Some(JAN_1_LAST_MS));
    assert_eq!(ends_at_jan2.to, Some(JAN_2));
    assert_eq!(ends_at_jan2.total.turns, 1);
    assert_eq!(ends_at_jan2.total.input_tokens, 10);
    assert_eq!(ends_at_jan2.total.output_tokens, 5);
    assert_eq!(ends_at_jan2.total.turns_missing_tokens, 0);
    assert_eq!(
        ends_at_jan2
            .days
            .iter()
            .map(|day| day.date.as_str())
            .collect::<Vec<_>>(),
        vec!["2026-01-01"]
    );

    // to 恰好等于第一个回合的 started_at：开区间把该回合及之后的回合全部排除，返回空。
    let at_first_boundary = store
        .usage_summary_for(
            &alice,
            &UsageQuery {
                from: None,
                to: Some(JAN_1),
            },
        )
        .expect("before first");
    assert_eq!(
        at_first_boundary,
        UsageSummary {
            from: None,
            to: Some(JAN_1),
            ..UsageSummary::default()
        }
    );

    // 只给 to：JAN_1 00:00 到 JAN_2 00:00 之间的两个回合。
    let jan1_only = store
        .usage_summary_for(
            &alice,
            &UsageQuery {
                from: Some(JAN_1),
                to: Some(JAN_2),
            },
        )
        .expect("jan1 only");
    assert_eq!(jan1_only.total.turns, 2);
    assert_eq!(jan1_only.total.input_tokens, 110);
    assert_eq!(jan1_only.total.output_tokens, 55);

    // from == to 是合法空区间，仍回显边界。
    let empty = store
        .usage_summary_for(
            &alice,
            &UsageQuery {
                from: Some(JAN_2),
                to: Some(JAN_2),
            },
        )
        .expect("empty range");
    assert_eq!(
        empty,
        UsageSummary {
            from: Some(JAN_2),
            to: Some(JAN_2),
            ..UsageSummary::default()
        }
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn usage_rejects_invalid_ranges_scopes_and_corrupt_rows() {
    let dir = temp_dir("fail-closed");
    let (path, store) = store_at(&dir);
    let alice = alice();
    let session = store
        .create_session(NewSession::new(alice.clone(), "corrupt me"))
        .expect("create session");
    let turn_id = add_turn(
        &store,
        &path,
        &alice,
        &session.id,
        Some("model-a"),
        JAN_1,
        Some(TurnOutcome::completed().with_tokens(5, 6)),
    );
    let baseline = store
        .usage_summary_for(&alice, &UsageQuery::new())
        .expect("baseline");
    assert_eq!((baseline.total.turns, baseline.total.input_tokens), (1, 5));
    assert_eq!(baseline.total.output_tokens, 6);

    for invalid in [
        UsageQuery {
            from: Some(-1),
            to: None,
        },
        UsageQuery {
            from: None,
            to: Some(-1),
        },
        UsageQuery {
            from: Some(10),
            to: Some(9),
        },
    ] {
        assert!(
            matches!(
                store.usage_summary_for(&alice, &invalid),
                Err(StoreError::InvalidInput(_))
            ),
            "range must be rejected: {invalid:?}"
        );
    }
    for invalid_scope in [
        SessionScope::new("", 1),
        SessionScope::new("   ", 1),
        SessionScope::new("alice", 0),
        SessionScope::new("alice", -1),
    ] {
        assert!(matches!(
            store.usage_summary_for(&invalid_scope, &UsageQuery::new()),
            Err(StoreError::InvalidInput(_))
        ));
    }

    let raw = Connection::open(&path).expect("open raw connection");
    let corrupt = [
        ("negative input tokens", "input_tokens = -1"),
        (
            "negative output tokens",
            "input_tokens = 5, output_tokens = -2",
        ),
        ("non-integer input tokens", "input_tokens = 'oops'"),
        (
            "non-integer output tokens",
            "input_tokens = 5, output_tokens = 'oops'",
        ),
        (
            "non-text model",
            "input_tokens = 5, output_tokens = 6, model = x'00ff'",
        ),
        (
            "unrepresentable date",
            "input_tokens = 5, output_tokens = 6, started_at = 9223372036854775807",
        ),
    ];
    for (label, assignment) in corrupt {
        raw.execute_batch(&format!(
            "UPDATE turns SET {assignment} WHERE id = '{turn_id}';"
        ))
        .expect("inject corrupt value");
        let result = store.usage_summary_for(&alice, &UsageQuery::new());
        assert!(
            matches!(result, Err(StoreError::InvalidInput(_))),
            "{label} must fail closed, got {result:?}"
        );
    }

    // 未知状态需要绕过 turns 表上的 CHECK 约束注入。
    raw.execute_batch(&format!(
        "PRAGMA ignore_check_constraints = ON;
         UPDATE turns
         SET input_tokens = 5, output_tokens = 6, started_at = {JAN_1}, status = 'mystery'
         WHERE id = '{turn_id}';
         PRAGMA ignore_check_constraints = OFF;"
    ))
    .expect("inject unknown status");
    let result = store.usage_summary_for(&alice, &UsageQuery::new());
    assert!(
        matches!(result, Err(StoreError::InvalidInput(_))),
        "unknown status must fail closed, got {result:?}"
    );

    // 修复损坏值后读取恢复，且没有残留的错误状态。
    raw.execute_batch(&format!(
        "PRAGMA ignore_check_constraints = ON;
         UPDATE turns
         SET input_tokens = 5, output_tokens = 6, started_at = {JAN_1}, status = 'completed', model = 'model-a'
         WHERE id = '{turn_id}';
         PRAGMA ignore_check_constraints = OFF;"
    ))
    .expect("restore row");
    let restored = store
        .usage_summary_for(&alice, &UsageQuery::new())
        .expect("restored usage");
    assert_eq!(restored.total, baseline.total);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn usage_fails_closed_when_schema_version_is_newer_than_supported() {
    let dir = temp_dir("newer-schema");
    let path = dir.join("chiron.db");
    // 用「当前支持版本 + 1」而不是写死的版本号：后续迁移（v6 通知、v7 记忆等）增加后仍成立。
    let newer = SCHEMA_VERSION + 1;
    {
        let raw = Connection::open(&path).expect("create raw database");
        raw.execute_batch(&format!("PRAGMA user_version = {newer};"))
            .expect("set newer schema version");
    }
    let error = SqliteStore::open(&path).expect_err("schema newer than supported must be rejected");
    assert!(
        matches!(
            error,
            StoreError::UnsupportedSchema {
                found,
                supported
            } if found == newer && supported == SCHEMA_VERSION
        ),
        "{error:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
