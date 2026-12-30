//! Runtime-setting compare-and-swap with an atomic audit append.

use chiron_store::{AUDIT_ACTION_SETTING_UPDATED, NewAuditEvent, SettingCasOutcome, SqliteStore};
use serde_json::json;

fn audit_event(action: &str) -> NewAuditEvent {
    NewAuditEvent::new(
        1,
        "usr_admin",
        action,
        "setting",
        "chiron.runtime.v1.sample",
        json!({"revision": 1}),
    )
}

#[test]
fn cas_create_update_conflict_and_audit_are_atomic() {
    let store = SqliteStore::open_in_memory().expect("open store");
    let key = "chiron.runtime.v1.sample";
    let first = json!({"schemaVersion": 1, "revision": 1, "value": false});
    let second = json!({"schemaVersion": 1, "revision": 2, "value": true});

    let outcome = store
        .compare_and_swap_setting_with_audit(
            key,
            None,
            first.clone(),
            audit_event(AUDIT_ACTION_SETTING_UPDATED),
        )
        .expect("create setting");
    let SettingCasOutcome::Applied { setting, audit } = outcome else {
        panic!("expected create to apply");
    };
    assert_eq!(setting.value, first);
    assert_eq!(audit.action, AUDIT_ACTION_SETTING_UPDATED);
    assert_eq!(
        store
            .get_setting(key)
            .expect("read setting")
            .expect("setting")
            .value,
        first
    );

    // A stale create (expected absent) conflicts without writing an audit row.
    let conflict = store
        .compare_and_swap_setting_with_audit(
            key,
            None,
            second.clone(),
            audit_event(AUDIT_ACTION_SETTING_UPDATED),
        )
        .expect("conflict result");
    let SettingCasOutcome::Conflict { current } = conflict else {
        panic!("expected conflict");
    };
    assert_eq!(current.expect("current setting").value, first);
    assert_eq!(
        store
            .list_audit_events(1, 10, 0, None)
            .expect("audit list")
            .total,
        1,
        "conflicting CAS must not append audit"
    );

    // The correct expected value updates and appends a second audit row.
    let outcome = store
        .compare_and_swap_setting_with_audit(
            key,
            Some(&first),
            second.clone(),
            audit_event(AUDIT_ACTION_SETTING_UPDATED),
        )
        .expect("update setting");
    let SettingCasOutcome::Applied { setting, .. } = outcome else {
        panic!("expected update to apply");
    };
    assert_eq!(setting.value, second);
    assert_eq!(
        store
            .get_setting(key)
            .expect("read setting")
            .expect("setting")
            .value,
        second
    );
    assert_eq!(
        store
            .list_audit_events(1, 10, 0, None)
            .expect("audit list")
            .total,
        2
    );

    // The old expected value conflicts again; no third audit row.
    let conflict = store
        .compare_and_swap_setting_with_audit(
            key,
            Some(&first),
            first.clone(),
            audit_event(AUDIT_ACTION_SETTING_UPDATED),
        )
        .expect("conflict result");
    assert!(matches!(conflict, SettingCasOutcome::Conflict { .. }));
    assert_eq!(
        store
            .list_audit_events(1, 10, 0, None)
            .expect("audit list")
            .total,
        2
    );
}

#[test]
fn audit_validation_failure_rolls_back_the_setting_write() {
    let store = SqliteStore::open_in_memory().expect("open store");
    let key = "chiron.runtime.v1.sample";
    let value = json!({"schemaVersion": 1, "revision": 1, "value": false});
    let invalid_audit = NewAuditEvent::new(
        1,
        "usr_admin",
        AUDIT_ACTION_SETTING_UPDATED,
        "setting",
        "sample",
        json!(["not", "an", "object"]),
    );
    assert!(
        store
            .compare_and_swap_setting_with_audit(key, None, value, invalid_audit)
            .is_err()
    );
    assert!(store.get_setting(key).expect("read setting").is_none());
    assert_eq!(
        store
            .list_audit_events(1, 10, 0, None)
            .expect("audit list")
            .total,
        0
    );
}
