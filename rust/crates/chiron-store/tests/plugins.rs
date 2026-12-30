//! Tool preference store coverage: default-enabled semantics, per-user / per-tenant scoping,
//! upsert idempotency, ordering, and validation. No network or external state is used.

use chiron_store::{
    SCHEMA_VERSION, SqliteStore, StoreError, TOOL_PREFERENCE_NAME_MAX_CHARS, ToolPreferenceOwner,
};

fn owner(user_id: &str, tenant_id: i64) -> ToolPreferenceOwner {
    ToolPreferenceOwner::new(user_id, tenant_id)
}

#[test]
fn tool_preferences_default_enabled_and_are_isolated_by_user_and_tenant() {
    let store = SqliteStore::open_in_memory().expect("open in-memory store");
    assert_eq!(
        store.schema_version().expect("schema version"),
        SCHEMA_VERSION
    );
    const {
        assert!(SCHEMA_VERSION >= 13);
    }

    let alice = owner("alice", 1);
    let bob = owner("bob", 1);
    let alice_other_tenant = owner("alice", 2);

    // No rows: the caller treats every registered tool as enabled by default.
    for scope in [&alice, &bob, &alice_other_tenant] {
        assert!(
            store
                .list_tool_preferences(scope)
                .expect("empty preferences")
                .is_empty()
        );
    }

    // Explicit preferences are stored and returned in tool-name order.
    let zeta = store
        .set_tool_preference(&alice, "zeta_tool", false)
        .expect("disable zeta");
    assert_eq!(zeta.tool_name, "zeta_tool");
    assert!(!zeta.enabled);
    let alpha = store
        .set_tool_preference(&alice, "alpha_tool", false)
        .expect("disable alpha");
    let enabled = store
        .set_tool_preference(&alice, "enabled_tool", true)
        .expect("explicitly enabled");
    assert!(enabled.enabled);
    assert!(alpha.updated_at >= 0);
    assert!(zeta.updated_at >= 0);

    let list = store
        .list_tool_preferences(&alice)
        .expect("list alice preferences");
    let names: Vec<&str> = list.iter().map(|p| p.tool_name.as_str()).collect();
    assert_eq!(names, vec!["alpha_tool", "enabled_tool", "zeta_tool"]);
    assert!(!list[0].enabled);
    assert!(list[1].enabled);
    assert!(!list[2].enabled);

    // Another user / tenant sees no preferences and is unaffected by Alice's toggles.
    assert!(
        store
            .list_tool_preferences(&bob)
            .expect("bob preferences")
            .is_empty()
    );
    assert!(
        store
            .list_tool_preferences(&alice_other_tenant)
            .expect("alice other tenant")
            .is_empty()
    );

    store
        .set_tool_preference(&bob, "zeta_tool", false)
        .expect("bob disables zeta");
    let bob_list = store.list_tool_preferences(&bob).expect("bob list");
    assert_eq!(bob_list.len(), 1);
    assert_eq!(bob_list[0].tool_name, "zeta_tool");
    assert!(!bob_list[0].enabled);
    // Alice's own zeta preference is unchanged by Bob's write.
    let alice_zeta = store
        .list_tool_preferences(&alice)
        .expect("alice list")
        .into_iter()
        .find(|p| p.tool_name == "zeta_tool")
        .expect("alice zeta preference");
    assert!(!alice_zeta.enabled);

    // Re-enabling updates the existing row (upsert) and does not create a duplicate.
    let reenabled = store
        .set_tool_preference(&alice, "zeta_tool", true)
        .expect("re-enable zeta");
    assert!(reenabled.enabled);
    assert!(reenabled.updated_at > zeta.updated_at);
    let list = store
        .list_tool_preferences(&alice)
        .expect("list after re-enable");
    assert_eq!(list.len(), 3, "upsert must not duplicate the tool row");
    assert!(
        list.iter()
            .find(|p| p.tool_name == "zeta_tool")
            .expect("zeta row")
            .enabled
    );

    // Repeating the same state is idempotent for the row count and value.
    let repeated = store
        .set_tool_preference(&alice, "zeta_tool", true)
        .expect("repeat enable");
    assert!(repeated.enabled);
    assert_eq!(
        store
            .list_tool_preferences(&alice)
            .expect("list after repeat")
            .len(),
        3
    );
}

#[test]
fn tool_preferences_reject_invalid_scopes_names_and_values() {
    let store = SqliteStore::open_in_memory().expect("open in-memory store");

    // Invalid owner scopes are fail-closed for both read and write.
    for scope in [
        owner("", 1),
        owner("   ", 1),
        owner("alice", 0),
        owner("alice", -1),
    ] {
        assert!(matches!(
            store.list_tool_preferences(&scope),
            Err(StoreError::InvalidInput(_))
        ));
        assert!(matches!(
            store.set_tool_preference(&scope, "tool", false),
            Err(StoreError::InvalidInput(_))
        ));
    }

    let alice = owner("alice", 1);
    let too_long = "x".repeat(TOOL_PREFERENCE_NAME_MAX_CHARS + 1);
    for name in ["", "   ", "tool\0name", too_long.as_str()] {
        assert!(
            matches!(
                store.set_tool_preference(&alice, name, false),
                Err(StoreError::InvalidInput(_))
            ),
            "invalid tool name {name:?} must be rejected"
        );
    }
    assert!(
        store
            .list_tool_preferences(&alice)
            .expect("no invalid rows")
            .is_empty()
    );

    // The documented maximum length is accepted.
    let exact = "x".repeat(TOOL_PREFERENCE_NAME_MAX_CHARS);
    let saved = store
        .set_tool_preference(&alice, &exact, false)
        .expect("max-length tool name is valid");
    assert_eq!(saved.tool_name, exact);
    assert_eq!(
        saved.tool_name.chars().count(),
        TOOL_PREFERENCE_NAME_MAX_CHARS
    );
}
