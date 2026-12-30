//! 按用户 / 租户隔离的 UI 偏好：默认值、覆盖、隔离、持久化与 fail-closed 校验。

use std::path::PathBuf;
use std::time::Duration;

use chiron_store::{
    AVAILABLE_LANGUAGES, AVAILABLE_THEMES, DEFAULT_LANGUAGE, DEFAULT_THEME, PreferenceScope,
    SqliteStore, StoreError, UserPreferences, new_id,
};
use rusqlite::Connection;

/// 时间戳步进：大于 Windows 上 `SystemTime` 的最粗粒度（约 15.6ms），保证相邻写入时间戳不同。
const TICK: Duration = Duration::from_millis(20);

fn temp_dir(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("chiron-store-prefs-{label}-{}", new_id()));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn scope(user_id: &str, tenant_id: i64) -> PreferenceScope {
    PreferenceScope::new(user_id, tenant_id)
}

fn prefs(theme: &str, language: &str) -> UserPreferences {
    UserPreferences::new(theme, language)
}

#[test]
fn defaults_match_the_ui_values_and_are_returned_without_a_row() {
    assert_eq!(AVAILABLE_THEMES, ["chiron-light", "chiron-dark"]);
    assert_eq!(DEFAULT_THEME, "chiron-dark");
    assert_eq!(AVAILABLE_LANGUAGES, ["zh-CN", "en-US", "ar"]);
    assert_eq!(DEFAULT_LANGUAGE, "zh-CN");

    let store = SqliteStore::open_in_memory().expect("open in-memory store");
    let record = store
        .get_preferences(&scope("alice", 1))
        .expect("read defaults");
    assert_eq!(
        record.preferences,
        prefs("chiron-dark", "zh-CN"),
        "defaults must match the desktop / web boot defaults"
    );
    assert_eq!(record.preferences, UserPreferences::default());
    assert_eq!(record.updated_at, None, "defaults must not imply a write");
}

#[test]
fn save_get_overwrite_are_scoped_by_user_and_tenant() {
    let store = SqliteStore::open_in_memory().expect("open in-memory store");
    let alice = scope("alice", 1);
    let bob = scope("bob", 1);
    let alice_elsewhere = scope("alice", 2);

    let first = store
        .save_preferences(&alice, &prefs("chiron-light", "ar"))
        .expect("save alice preferences");
    assert_eq!(first.preferences, prefs("chiron-light", "ar"));
    let first_updated = first.updated_at.expect("write must carry updated_at");
    assert!(first_updated > 0);

    assert_eq!(store.get_preferences(&alice).expect("read alice"), first);
    for other in [&bob, &alice_elsewhere] {
        let record = store.get_preferences(other).expect("read other scope");
        assert_eq!(
            record.preferences,
            UserPreferences::default(),
            "another user/tenant must only see defaults"
        );
        assert_eq!(record.updated_at, None);
    }

    let bob_record = store
        .save_preferences(&bob, &prefs("chiron-dark", "en-US"))
        .expect("save bob preferences");
    assert_eq!(bob_record.preferences, prefs("chiron-dark", "en-US"));
    assert_eq!(
        store
            .get_preferences(&alice)
            .expect("read alice after bob")
            .preferences,
        prefs("chiron-light", "ar"),
        "saving bob must not touch alice"
    );

    // 同一用户 id 在不同租户下是独立记录。
    store
        .save_preferences(&alice_elsewhere, &prefs("chiron-light", "zh-CN"))
        .expect("save alice in tenant 2");
    assert_eq!(
        store
            .get_preferences(&alice_elsewhere)
            .expect("read alice in tenant 2")
            .preferences,
        prefs("chiron-light", "zh-CN")
    );
    assert_eq!(
        store
            .get_preferences(&alice)
            .expect("read alice in tenant 1")
            .preferences,
        prefs("chiron-light", "ar")
    );

    // 覆盖保存并刷新 updated_at。
    std::thread::sleep(TICK);
    let overwritten = store
        .save_preferences(&alice, &prefs("chiron-dark", "zh-CN"))
        .expect("overwrite alice preferences");
    assert_eq!(overwritten.preferences, prefs("chiron-dark", "zh-CN"));
    let second_updated = overwritten.updated_at.expect("updated_at on overwrite");
    assert!(
        second_updated > first_updated,
        "overwrite must refresh updated_at: {first_updated} -> {second_updated}"
    );
    assert_eq!(
        store.get_preferences(&alice).expect("read overwritten"),
        overwritten
    );
    assert_eq!(
        store
            .get_preferences(&bob)
            .expect("bob untouched")
            .preferences,
        prefs("chiron-dark", "en-US")
    );
    assert_eq!(
        store
            .get_preferences(&alice_elsewhere)
            .expect("tenant 2 untouched")
            .preferences,
        prefs("chiron-light", "zh-CN")
    );
}

#[test]
fn preferences_never_touch_the_global_settings_table() {
    let store = SqliteStore::open_in_memory().expect("open in-memory store");
    let alice = scope("alice", 1);
    store
        .set_setting("theme", serde_json::json!("global-value"))
        .expect("set global setting");

    store
        .save_preferences(&alice, &prefs("chiron-light", "en-US"))
        .expect("save preferences");

    let settings = store.list_settings().expect("list settings");
    assert_eq!(settings.len(), 1, "preferences must not add settings rows");
    assert_eq!(settings[0].key, "theme");
    assert_eq!(settings[0].value, serde_json::json!("global-value"));
    assert_eq!(
        store
            .get_preferences(&alice)
            .expect("read preferences")
            .preferences,
        prefs("chiron-light", "en-US")
    );

    // 删除全局设置也不影响个人偏好。
    assert!(
        store
            .delete_setting("theme")
            .expect("delete global setting")
    );
    assert_eq!(
        store
            .get_preferences(&alice)
            .expect("preferences survive setting delete")
            .preferences,
        prefs("chiron-light", "en-US")
    );
    assert!(store.list_settings().expect("list settings").is_empty());
}

#[test]
fn invalid_scopes_and_values_are_rejected_without_writing() {
    let store = SqliteStore::open_in_memory().expect("open in-memory store");
    let alice = scope("alice", 1);

    for invalid in [scope("   ", 1), scope("alice", 0), scope("alice", -1)] {
        assert!(
            matches!(
                store.get_preferences(&invalid),
                Err(StoreError::InvalidInput(_))
            ),
            "invalid scope must be rejected on read: {invalid:?}"
        );
        assert!(
            matches!(
                store.save_preferences(&invalid, &prefs("chiron-dark", "zh-CN")),
                Err(StoreError::InvalidInput(_))
            ),
            "invalid scope must be rejected on write: {invalid:?}"
        );
    }

    for invalid in [
        prefs("light", "zh-CN"),
        prefs("ChironDark", "zh-CN"),
        prefs("chiron-dark", "fr"),
        prefs("chiron-dark", "zh-cn"),
        prefs("chiron-dark", ""),
        prefs("", "zh-CN"),
    ] {
        assert!(
            matches!(
                store.save_preferences(&alice, &invalid),
                Err(StoreError::InvalidInput(_))
            ),
            "unsupported preference value must be rejected: {invalid:?}"
        );
    }

    // 失败的写入不能落库：仍然没有记录，读取仍是默认值。
    let record = store.get_preferences(&alice).expect("read after failures");
    assert_eq!(record.preferences, UserPreferences::default());
    assert_eq!(record.updated_at, None);
}

#[test]
fn corrupt_rows_fail_closed_instead_of_returning_defaults_or_partial_values() {
    let dir = temp_dir("corrupt");
    let path = dir.join("chiron.db");
    {
        let store = SqliteStore::open(&path).expect("open store");
        store
            .save_preferences(&scope("alice", 1), &prefs("chiron-light", "en-US"))
            .expect("seed valid preferences");
    }

    {
        let raw = Connection::open(&path).expect("open raw connection");
        // 未知字段能通过 schema 的 JSON / 枚举 CHECK，但仓储必须拒绝它。
        raw.execute(
            "UPDATE user_preferences
             SET value = '{\"theme\":\"chiron-light\",\"language\":\"en-US\",\"extra\":1}'
             WHERE tenant_id = 1 AND user_id = 'alice'",
            [],
        )
        .expect("write unknown field row");
    }
    let store = SqliteStore::open(&path).expect("reopen store");
    let error = store
        .get_preferences(&scope("alice", 1))
        .expect_err("unknown fields must not be silently dropped");
    assert!(
        matches!(error, StoreError::Json(_)),
        "unexpected error: {error:?}"
    );

    // 缺失字段同样不能回退成默认值。
    {
        let raw = Connection::open(&path).expect("open raw connection");
        raw.execute(
            "UPDATE user_preferences
             SET value = '{\"theme\":\"chiron-light\"}'
             WHERE tenant_id = 1 AND user_id = 'alice'",
            [],
        )
        .expect("write missing field row");
    }
    let error = store
        .get_preferences(&scope("alice", 1))
        .expect_err("missing fields must not be silently defaulted");
    assert!(
        matches!(error, StoreError::Json(_)),
        "unexpected error: {error:?}"
    );

    // 写入新值会覆盖损坏记录并恢复可用。
    store
        .save_preferences(&scope("alice", 1), &prefs("chiron-dark", "zh-CN"))
        .expect("overwrite corrupt row");
    assert_eq!(
        store
            .get_preferences(&scope("alice", 1))
            .expect("read repaired row")
            .preferences,
        prefs("chiron-dark", "zh-CN")
    );

    drop(store);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn preferences_persist_across_reopen_and_stay_isolated() {
    let dir = temp_dir("reopen");
    let path = dir.join("chiron.db");
    let alice = scope("alice", 1);
    let bob = scope("bob", 1);
    let alice_elsewhere = scope("alice", 2);
    let saved = prefs("chiron-light", "ar");
    let saved_updated_at;
    {
        let store = SqliteStore::open(&path).expect("open store");
        let record = store
            .save_preferences(&alice, &saved)
            .expect("save alice preferences");
        saved_updated_at = record.updated_at.expect("updated_at");
        store
            .save_preferences(&alice_elsewhere, &prefs("chiron-light", "zh-CN"))
            .expect("save alice in tenant 2");
        store
            .set_setting("theme", serde_json::json!("global-theme"))
            .expect("set global setting");
    }

    let reopened = SqliteStore::open(&path).expect("reopen store");
    assert_eq!(
        reopened.schema_version().expect("schema version"),
        chiron_store::SCHEMA_VERSION
    );
    let record = reopened
        .get_preferences(&alice)
        .expect("read persisted preferences");
    assert_eq!(record.preferences, saved);
    assert_eq!(record.updated_at, Some(saved_updated_at));
    assert_eq!(
        reopened
            .get_preferences(&bob)
            .expect("read bob after reopen")
            .preferences,
        UserPreferences::default()
    );
    assert_eq!(
        reopened
            .get_preferences(&alice_elsewhere)
            .expect("read tenant 2 after reopen")
            .preferences,
        prefs("chiron-light", "zh-CN")
    );
    assert_eq!(
        reopened
            .get_setting("theme")
            .expect("read global setting")
            .map(|setting| setting.value),
        Some(serde_json::json!("global-theme")),
        "global settings must be unaffected by preference persistence"
    );

    // 直接核对表结构：偏好只落在 user_preferences，不落在 settings。
    drop(reopened);
    let raw = Connection::open(&path).expect("open raw connection");
    let rows: (i64, i64) = raw
        .query_row(
            "SELECT
                 (SELECT COUNT(*) FROM user_preferences),
                 (SELECT COUNT(*) FROM settings)",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("count rows");
    assert_eq!(rows, (2, 1));
    drop(raw);
    let _ = std::fs::remove_dir_all(&dir);
}
