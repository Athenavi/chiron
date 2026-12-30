//! Agent profile store integration coverage: schema v10 migration/idempotency, owner and
//! tenant isolation, CRUD, duplicate names, pagination and keyword search, size limits,
//! enable/disable, deletion and persistence. Temporary databases only; no network or real
//! user data.

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use chiron_store::{
    AGENT_DESCRIPTION_MAX_CHARS, AGENT_INSTRUCTIONS_MAX_BYTES, AGENT_MODEL_MAX_CHARS,
    AGENT_NAME_MAX_CHARS, AGENT_TOOL_NAME_MAX_CHARS, AGENT_TOOLS_MAX_COUNT, AgentOwner, AgentQuery,
    AgentUpdate, AgentVisibility, NewAgent, NewSession, PreferenceScope, SCHEMA_VERSION,
    SessionScope, SqliteStore, StoreError, UserPreferences,
};
use rusqlite::Connection;

struct TempDb {
    dir: PathBuf,
    path: PathBuf,
}

impl TempDb {
    fn new(label: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|elapsed| elapsed.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "chiron-store-agents-{label}-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let path = dir.join("store.sqlite3");
        Self { dir, path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDb {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn owner(id: &str, tenant_id: i64) -> AgentOwner {
    AgentOwner::new(id, tenant_id)
}

#[test]
fn schema_v10_migration_is_idempotent_and_preserves_v9_data() {
    let db = TempDb::new("migration");
    {
        let store = SqliteStore::open(db.path()).expect("open store");
        assert_eq!(store.schema_version().expect("version"), SCHEMA_VERSION);
        const {
            assert!(
                SCHEMA_VERSION >= 10,
                "Agents uses schema v10 on top of Skills' v9"
            );
        }

        // Data that belongs to earlier schema versions and must survive the v9 -> v10 upgrade.
        let session_scope = SessionScope::new("owner-1", 1);
        let _session = store
            .create_session(NewSession::new(session_scope.clone(), "keep me"))
            .expect("create session");
        store
            .save_preferences(
                &PreferenceScope::new("owner-1", 1),
                &UserPreferences::new("chiron-light", "en-US"),
            )
            .expect("save preferences");
        store
            .set_setting(
                "agents-migration-setting",
                serde_json::json!({"kept": true}),
            )
            .expect("save setting");

        // v10 tables are usable before the simulated downgrade.
        let agent = store
            .create_agent(
                &owner("owner-1", 1),
                NewAgent::new("Existing", "existing instructions"),
            )
            .expect("create agent");
        assert_eq!(agent.name, "Existing");
    }

    // Simulate a database that stopped at schema v9: drop only the v10 table and reset
    // user_version, leaving every earlier table and row untouched.
    {
        let conn = Connection::open(db.path()).expect("open raw sqlite");
        conn.execute_batch(
            "DROP TABLE agents;
             PRAGMA user_version = 9;",
        )
        .expect("simulate v9 database");
    }

    let store = SqliteStore::open(db.path()).expect("reopen and migrate to v10");
    assert_eq!(store.schema_version().expect("version"), SCHEMA_VERSION);
    assert_eq!(store.migrate().expect("explicit migrate"), SCHEMA_VERSION);
    assert_eq!(store.migrate().expect("migrate again"), SCHEMA_VERSION);

    // Earlier-version data is still there.
    let session_scope = SessionScope::new("owner-1", 1);
    assert_eq!(
        store
            .list_sessions_scoped(&session_scope, true, 20, 0)
            .expect("list sessions")
            .len(),
        1,
        "sessions created before the upgrade must be preserved"
    );
    assert_eq!(
        store
            .get_preferences(&PreferenceScope::new("owner-1", 1))
            .expect("preferences")
            .preferences,
        UserPreferences::new("chiron-light", "en-US")
    );
    assert_eq!(
        store
            .get_setting("agents-migration-setting")
            .expect("setting")
            .expect("kept setting")
            .value,
        serde_json::json!({"kept": true})
    );

    // The recreated v10 table starts empty and works after the migration.
    let owner = owner("owner-1", 1);
    let page = store
        .list_agents(&owner, &AgentQuery::new())
        .expect("list agents");
    assert_eq!(page.total, 0);
    let agent = store
        .create_agent(
            &owner,
            NewAgent::new("After upgrade", "fresh instructions")
                .with_description("fresh")
                .with_model("gpt-test")
                .with_tools(["read_file"]),
        )
        .expect("create agent after upgrade");
    assert_eq!(agent.instructions, "fresh instructions");

    // Data persists across a clean reopen.
    drop(store);
    let reopened = SqliteStore::open(db.path()).expect("reopen");
    assert_eq!(reopened.schema_version().expect("version"), SCHEMA_VERSION);
    let agents = reopened
        .list_agents(&owner, &AgentQuery::new())
        .expect("list after reopen");
    assert_eq!(agents.total, 1);
    assert_eq!(agents.items[0].name, "After upgrade");
}

#[test]
fn create_read_update_delete_roundtrip_and_persistence() {
    let db = TempDb::new("crud");
    let alice = owner("alice", 1);
    let id;
    {
        let store = SqliteStore::open(db.path()).expect("open store");
        let created = store
            .create_agent(
                &alice,
                NewAgent::new("  Code Reviewer  ", "  Review carefully.\n")
                    .with_description("  reviews pull requests  ")
                    .with_model("  gpt-test  ")
                    .with_tools([" read_file ", "", "grep", "read_file"]),
            )
            .expect("create agent");
        assert!(created.id.starts_with("agent_"));
        assert_eq!(created.name, "Code Reviewer");
        assert_eq!(created.description, "reviews pull requests");
        assert_eq!(created.instructions, "  Review carefully.\n");
        assert_eq!(created.model.as_deref(), Some("gpt-test"));
        assert_eq!(
            created.tools,
            vec!["read_file".to_owned(), "grep".to_owned()]
        );
        assert_eq!(created.visibility, AgentVisibility::Private);
        assert!(created.enabled);
        assert_eq!(created.created_at, created.updated_at);
        id = created.id.clone();

        // Reading always scopes to the owner + tenant.
        assert_eq!(
            store.get_agent(&alice, &id).expect("get").expect("exists"),
            created
        );
        assert!(
            store
                .get_agent(&owner("bob", 1), &id)
                .expect("cross-user get")
                .is_none()
        );
        assert!(
            store
                .get_agent(&owner("alice", 2), &id)
                .expect("cross-tenant get")
                .is_none()
        );

        // Partial update keeps unspecified fields; `Some(None)` clears the model.
        let updated = store
            .update_agent(
                &alice,
                &id,
                AgentUpdate::new()
                    .with_description("")
                    .clear_model()
                    .with_enabled(false),
            )
            .expect("update")
            .expect("exists");
        assert_eq!(updated.name, "Code Reviewer");
        assert_eq!(updated.description, "");
        assert_eq!(updated.instructions, "  Review carefully.\n");
        assert!(updated.model.is_none());
        assert_eq!(
            updated.tools,
            vec!["read_file".to_owned(), "grep".to_owned()]
        );
        assert!(!updated.enabled);
        assert!(updated.updated_at > created.updated_at);
        assert_eq!(updated.created_at, created.created_at);

        // Cross-user / cross-tenant updates and deletes are treated as missing.
        assert!(
            store
                .update_agent(
                    &owner("bob", 1),
                    &id,
                    AgentUpdate::new().with_name("Stolen")
                )
                .expect("scoped update")
                .is_none()
        );
        assert!(
            !store
                .delete_agent(&owner("bob", 1), &id)
                .expect("scoped delete")
        );
        assert!(store.get_agent(&alice, &id).expect("get").is_some());

        // A full update changes name, instructions and tools.
        let updated = store
            .update_agent(
                &alice,
                &id,
                AgentUpdate::new()
                    .with_name("Reviewer")
                    .with_instructions("new instructions")
                    .with_model("gpt-other")
                    .with_tools(["grep"]),
            )
            .expect("update")
            .expect("exists");
        assert_eq!(updated.name, "Reviewer");
        assert_eq!(updated.instructions, "new instructions");
        assert_eq!(updated.model.as_deref(), Some("gpt-other"));
        assert_eq!(updated.tools, vec!["grep".to_owned()]);
    }

    // Persistence across reopen.
    let reopened = SqliteStore::open(db.path()).expect("reopen");
    let agent = reopened
        .get_agent(&alice, &id)
        .expect("get after reopen")
        .expect("kept agent");
    assert_eq!(agent.name, "Reviewer");
    assert_eq!(agent.instructions, "new instructions");
    assert!(!agent.enabled);

    let deleted = reopened.delete_agent(&alice, &id).expect("delete");
    assert!(deleted);
    assert!(!reopened.delete_agent(&alice, &id).expect("delete again"));
    assert!(reopened.get_agent(&alice, &id).expect("get").is_none());
}

#[test]
fn names_are_unique_per_owner_case_insensitively_but_not_across_scopes() {
    let store = SqliteStore::open_in_memory().expect("open store");
    let alice = owner("alice", 1);
    let bob = owner("bob", 1);
    let other_tenant = owner("alice", 2);

    let first = store
        .create_agent(&alice, NewAgent::new("Reviewer", "one"))
        .expect("create first");
    let err = store
        .create_agent(&alice, NewAgent::new("  reviewer ", "two"))
        .expect_err("case-insensitive duplicate must conflict");
    assert!(
        matches!(err, StoreError::Conflict(_)),
        "unexpected error: {err:?}"
    );
    // The existing record is untouched by the rejected insert.
    assert_eq!(
        store
            .get_agent(&alice, &first.id)
            .expect("get")
            .unwrap()
            .instructions,
        "one"
    );

    let second = store
        .create_agent(&alice, NewAgent::new("reviewer", "three"))
        .expect_err("duplicate after trim must conflict");
    assert!(matches!(second, StoreError::Conflict(_)));

    // Renaming onto another existing name conflicts and leaves both rows intact.
    let writer = store
        .create_agent(&alice, NewAgent::new("Writer", "writes"))
        .expect("create writer");
    let err = store
        .update_agent(&alice, &writer.id, AgentUpdate::new().with_name("REVIEWER"))
        .expect_err("rename duplicate must conflict");
    assert!(matches!(err, StoreError::Conflict(_)));
    assert_eq!(
        store
            .get_agent(&alice, &writer.id)
            .expect("get")
            .unwrap()
            .name,
        "Writer"
    );

    // The same name is allowed for other users and other tenants.
    store
        .create_agent(&bob, NewAgent::new("Reviewer", "bob"))
        .expect("same name, other user");
    store
        .create_agent(&other_tenant, NewAgent::new("Reviewer", "tenant 2"))
        .expect("same name, other tenant");

    // Renaming to the same name (case change only) is allowed for the same row.
    let renamed = store
        .update_agent(&alice, &first.id, AgentUpdate::new().with_name("REVIEWER"))
        .expect("rename self")
        .expect("exists");
    assert_eq!(renamed.name, "REVIEWER");

    // Invalid inputs are rejected and do not create rows.
    for new in [
        NewAgent::new("", "x"),
        NewAgent::new("   ", "x"),
        NewAgent::new("x", "   "),
        NewAgent::new("x", "y").with_description("d".repeat(AGENT_DESCRIPTION_MAX_CHARS + 1)),
        NewAgent::new("x", "y").with_model("m".repeat(AGENT_MODEL_MAX_CHARS + 1)),
        NewAgent::new("x", "y").with_tools((0..=AGENT_TOOLS_MAX_COUNT).map(|i| format!("t{i}"))),
        NewAgent::new("x", "y").with_tools(["t".repeat(AGENT_TOOL_NAME_MAX_CHARS + 1)]),
        NewAgent::new("x".repeat(AGENT_NAME_MAX_CHARS + 1), "y"),
        NewAgent::new("x", "y".repeat(AGENT_INSTRUCTIONS_MAX_BYTES + 1)),
        NewAgent::new("nul\0name", "y"),
    ] {
        let result = store.create_agent(&bob, new);
        assert!(
            matches!(result, Err(StoreError::InvalidInput(_))),
            "invalid agent must be rejected: {result:?}"
        );
    }
    assert_eq!(
        store
            .list_agents(&bob, &AgentQuery::new())
            .expect("list bob")
            .total,
        1
    );

    // Boundary values are accepted.
    let boundary = store
        .create_agent(
            &bob,
            NewAgent::new(
                "b".repeat(AGENT_NAME_MAX_CHARS),
                "i".repeat(AGENT_INSTRUCTIONS_MAX_BYTES),
            )
            .with_description("d".repeat(AGENT_DESCRIPTION_MAX_CHARS))
            .with_model("m".repeat(AGENT_MODEL_MAX_CHARS))
            .with_tools((0..AGENT_TOOLS_MAX_COUNT).map(|i| format!("t{i}"))),
        )
        .expect("boundary agent must be accepted");
    assert_eq!(boundary.name.chars().count(), AGENT_NAME_MAX_CHARS);
    assert_eq!(boundary.instructions.len(), AGENT_INSTRUCTIONS_MAX_BYTES);
    assert_eq!(boundary.tools.len(), AGENT_TOOLS_MAX_COUNT);
}

#[test]
fn list_search_pagination_enabled_filter_and_scope_isolation() {
    let store = SqliteStore::open_in_memory().expect("open store");
    let alice = owner("alice", 1);
    let bob = owner("bob", 1);
    let other_tenant = owner("alice", 2);

    for (name, description, enabled) in [
        ("Alpha Reviewer", "reviews rust code", true),
        ("Beta Writer", "writes docs", false),
        ("Gamma Reviewer", "reviews SQL", true),
        ("Delta 100%_literal", "wildcards stay literal", true),
    ] {
        let mut new = NewAgent::new(name, "instructions").with_description(description);
        new.enabled = enabled;
        store.create_agent(&alice, new).expect("create alice agent");
    }
    store
        .create_agent(&bob, NewAgent::new("Alpha Reviewer", "bob"))
        .expect("create bob agent");
    store
        .create_agent(&other_tenant, NewAgent::new("Alpha Reviewer", "tenant 2"))
        .expect("create tenant 2 agent");

    let all = store
        .list_agents(&alice, &AgentQuery::new())
        .expect("list all");
    assert_eq!(all.total, 4);
    assert_eq!(all.items.len(), 4);
    assert!(!all.has_more());

    let enabled = store
        .list_agents(&alice, &AgentQuery::new().with_enabled(true))
        .expect("list enabled");
    assert_eq!(enabled.total, 3);
    assert!(enabled.items.iter().all(|agent| agent.enabled));
    let disabled = store
        .list_agents(&alice, &AgentQuery::new().with_enabled(false))
        .expect("list disabled");
    assert_eq!(disabled.total, 1);
    assert_eq!(disabled.items[0].name, "Beta Writer");

    // Keyword search: every term must match name or description, ASCII case-insensitive.
    let review = store
        .list_agents(&alice, &AgentQuery::new().with_search("reviewer RUST"))
        .expect("search");
    assert_eq!(review.total, 1);
    assert_eq!(review.items[0].name, "Alpha Reviewer");

    let reviewer = store
        .list_agents(&alice, &AgentQuery::new().with_search("REVIEWER"))
        .expect("search");
    assert_eq!(reviewer.total, 2);
    assert!(
        reviewer
            .items
            .iter()
            .all(|agent| agent.name.contains("Reviewer"))
    );

    // LIKE wildcards are treated literally, not as patterns.
    let literal = store
        .list_agents(&alice, &AgentQuery::new().with_search("100%_literal"))
        .expect("literal search");
    assert_eq!(literal.total, 1);
    assert_eq!(literal.items[0].name, "Delta 100%_literal");
    let wildcard = store
        .list_agents(&alice, &AgentQuery::new().with_search("%"))
        .expect("percent search");
    assert_eq!(
        wildcard.total, 1,
        "% must match only the literal percent sign"
    );

    // Searching instructions is not part of the documented filter.
    let not_in_instructions = store
        .list_agents(&alice, &AgentQuery::new().with_search("instructions"))
        .expect("search instructions");
    assert_eq!(not_in_instructions.total, 0);

    // Search is scoped: bob and tenant 2 never see alice's rows.
    assert_eq!(
        store
            .list_agents(&bob, &AgentQuery::new().with_search("Alpha"))
            .expect("bob search")
            .total,
        1
    );
    assert_eq!(
        store
            .list_agents(&other_tenant, &AgentQuery::new().with_search("Alpha"))
            .expect("tenant search")
            .total,
        1
    );

    // Pagination: deterministic order and matching totals.
    let first = store
        .list_agents(&alice, &AgentQuery::new().with_page(2, 0))
        .expect("page 1");
    assert_eq!(first.items.len(), 2);
    assert_eq!(first.total, 4);
    assert_eq!((first.limit, first.offset), (2, 0));
    assert!(first.has_more());
    let second = store
        .list_agents(&alice, &AgentQuery::new().with_page(2, 2))
        .expect("page 2");
    assert_eq!(second.items.len(), 2);
    assert!(!second.has_more());
    let all_ids: Vec<&str> = first
        .items
        .iter()
        .chain(second.items.iter())
        .map(|agent| agent.id.as_str())
        .collect();
    let mut unique = all_ids.clone();
    unique.sort_unstable();
    unique.dedup();
    assert_eq!(unique.len(), 4, "pages must not overlap");

    // Invalid pagination / search strings are rejected, never silently clamped.
    for query in [
        AgentQuery::new().with_page(0, 0),
        AgentQuery::new().with_page(101, 0),
        AgentQuery::new().with_search("x".repeat(201)),
        AgentQuery::new().with_search(
            (0..9)
                .map(|i| format!("t{i}"))
                .collect::<Vec<_>>()
                .join(" "),
        ),
    ] {
        let result = store.list_agents(&alice, &query);
        assert!(
            matches!(result, Err(StoreError::InvalidInput(_))),
            "invalid query must be rejected: {result:?}"
        );
    }
}

#[test]
fn enable_disable_is_idempotent_and_scoped() {
    let store = SqliteStore::open_in_memory().expect("open store");
    let alice = owner("alice", 1);
    let bob = owner("bob", 1);

    let agent = store
        .create_agent(&alice, NewAgent::new("Toggle", "x"))
        .expect("create");
    assert!(agent.enabled);

    let disabled = store
        .set_agent_enabled(&alice, &agent.id, false)
        .expect("disable")
        .expect("exists");
    assert!(!disabled.enabled);
    assert!(disabled.updated_at > agent.updated_at);

    // Idempotent repeat: no timestamp change.
    let again = store
        .set_agent_enabled(&alice, &agent.id, false)
        .expect("disable again")
        .expect("exists");
    assert_eq!(again.updated_at, disabled.updated_at);

    // Another user cannot toggle it.
    assert!(
        store
            .set_agent_enabled(&bob, &agent.id, true)
            .expect("scoped toggle")
            .is_none()
    );
    assert!(
        !store
            .get_agent(&alice, &agent.id)
            .expect("get")
            .unwrap()
            .enabled
    );

    let enabled = store
        .set_agent_enabled(&alice, &agent.id, true)
        .expect("enable")
        .expect("exists");
    assert!(enabled.enabled);
    assert!(enabled.updated_at > disabled.updated_at);

    // Invalid scope is rejected.
    assert!(matches!(
        store.set_agent_enabled(&owner("   ", 1), &agent.id, true),
        Err(StoreError::InvalidInput(_))
    ));
    assert!(matches!(
        store.set_agent_enabled(&owner("alice", 0), &agent.id, true),
        Err(StoreError::InvalidInput(_))
    ));
}
