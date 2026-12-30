//! 管理审计与租户内用户管理仓储：v11 表、租户隔离、分页、脱敏、权限与审计原子性。

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use chiron_store::{
    AUDIT_ACTION_USER_ROLE_UPDATED, AdminUserRecord, AuditEvent, NewAuditEvent, NewUser,
    RoleChangeOutcome, SqliteStore, StoreError, User,
};
use rusqlite::Connection;
use serde_json::{Value, json};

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
            "chiron-store-audit-{label}-{}-{nanos}",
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

fn audit(
    store: &SqliteStore,
    tenant_id: i64,
    actor: &str,
    action: &str,
    target_id: &str,
    details: Value,
) -> AuditEvent {
    store
        .append_audit_event(NewAuditEvent::new(
            tenant_id, actor, action, "user", target_id, details,
        ))
        .expect("append audit event")
}

fn seed_user(store: &SqliteStore, id: &str, tenant_id: i64, role: &str) -> User {
    store
        .create_user(
            NewUser::new(format!("{id}@example.com"), id)
                .with_id(id)
                .with_name(format!("Name {id}"))
                .with_role(role)
                .with_tenant_id(tenant_id)
                .with_password_hash("$argon2id$v=19$m=1,t=1,p=1$c2FsdA$c2VjcmV0LWhhc2g"),
        )
        .expect("create user")
}

fn audit_count(store: &SqliteStore, tenant_id: i64) -> i64 {
    store
        .list_audit_events(tenant_id, 100, 0, None)
        .expect("list audit")
        .total
}

#[test]
fn audit_events_are_tenant_scoped_ordered_and_paginated() {
    let store = SqliteStore::open_in_memory().expect("open store");
    for (id, tenant, created, action, target) in [
        ("evt-a", 1, 100, "admin.user.role_updated", "u1"),
        ("evt-b", 1, 200, "admin.user.role_updated", "u2"),
        ("evt-c", 1, 200, "admin.setting.updated", "s1"),
        ("evt-other", 2, 300, "admin.user.role_updated", "u9"),
    ] {
        store
            .append_audit_event(
                NewAuditEvent::new(tenant, "actor", action, "user", target, json!({"n": 1}))
                    .with_id(id)
                    .with_created_at(created),
            )
            .expect("append");
    }

    // Tenant 1, newest first; same millisecond falls back to id descending.
    let first = store.list_audit_events(1, 2, 0, None).expect("first page");
    assert_eq!(first.total, 3);
    assert_eq!(
        first
            .items
            .iter()
            .map(|event| event.id.as_str())
            .collect::<Vec<_>>(),
        ["evt-c", "evt-b"]
    );
    assert!(first.items.iter().all(|event| event.tenant_id == 1));

    let second = store.list_audit_events(1, 2, 2, None).expect("second page");
    assert_eq!(second.total, 3);
    assert_eq!(
        second
            .items
            .iter()
            .map(|event| event.id.as_str())
            .collect::<Vec<_>>(),
        ["evt-a"]
    );

    let filtered = store
        .list_audit_events(1, 50, 0, Some("admin.user.role_updated"))
        .expect("filtered page");
    assert_eq!(filtered.total, 2);
    assert_eq!(filtered.items.len(), 2);
    assert!(
        filtered
            .items
            .iter()
            .all(|event| event.action == "admin.user.role_updated")
    );

    let empty = store
        .list_audit_events(1, 50, 0, Some("admin.nothing"))
        .expect("unknown action");
    assert_eq!((empty.total, empty.items.len()), (0, 0));

    // Tenant 2 sees only its own event; tenant 3 sees nothing.
    let tenant2 = store.list_audit_events(2, 50, 0, None).expect("tenant 2");
    assert_eq!(tenant2.total, 1);
    assert_eq!(tenant2.items[0].id, "evt-other");
    assert_eq!(tenant2.items[0].tenant_id, 2);
    let tenant3 = store.list_audit_events(3, 50, 0, None).expect("tenant 3");
    assert_eq!(tenant3.total, 0);
    assert!(tenant3.items.is_empty());

    // Bounds are validated instead of being silently clamped.
    for (limit, offset) in [(0, 0), (101, 0), (-1, 0), (10, -1)] {
        let err = store
            .list_audit_events(1, limit, offset, None)
            .expect_err("invalid pagination");
        assert!(matches!(err, StoreError::InvalidInput(_)), "{err:?}");
    }
    assert!(matches!(
        store.list_audit_events(0, 10, 0, None),
        Err(StoreError::InvalidInput(_))
    ));
    let long_action = "a".repeat(101);
    assert!(matches!(
        store.list_audit_events(1, 10, 0, Some(&long_action)),
        Err(StoreError::InvalidInput(_))
    ));
}

#[test]
fn audit_details_are_sanitized_on_write_and_never_store_secrets() {
    let db = TempDb::new("sanitize");
    let store = SqliteStore::open(db.path()).expect("open store");
    let event = audit(
        &store,
        1,
        "owner-1",
        AUDIT_ACTION_USER_ROLE_UPDATED,
        "member-1",
        json!({
            "previous_role": "member",
            "new_role": "readonly",
            "password": "hunter2",
            "password_hash": "$argon2id$leak",
            "access_token": "tok-123",
            "Authorization": "Bearer abc",
            "nested": {
                "api_key": "key-456",
                "client_secret": "secret-789",
                "safe": true,
                "items": [{"token": "inner-token"}, {"visible": "kept"}],
            },
            "note": "x".repeat(600),
        }),
    );

    assert_eq!(event.details["previous_role"], "member");
    assert_eq!(event.details["new_role"], "readonly");
    assert_eq!(event.details["password"], "[redacted]");
    assert_eq!(event.details["password_hash"], "[redacted]");
    assert_eq!(event.details["access_token"], "[redacted]");
    assert_eq!(event.details["Authorization"], "[redacted]");
    assert_eq!(event.details["nested"]["api_key"], "[redacted]");
    assert_eq!(event.details["nested"]["client_secret"], "[redacted]");
    assert_eq!(event.details["nested"]["safe"], true);
    assert_eq!(event.details["nested"]["items"][0]["token"], "[redacted]");
    assert_eq!(event.details["nested"]["items"][1]["visible"], "kept");
    let note = event.details["note"].as_str().expect("note is a string");
    assert_eq!(note.chars().count(), 513, "512 chars plus ellipsis");
    assert!(note.ends_with('…'));

    // The persisted JSON must not contain any of the removed secret values.
    let listed = store
        .list_audit_events(1, 10, 0, None)
        .expect("list")
        .items
        .remove(0);
    assert_eq!(listed.details, event.details);
    let raw: String = {
        let conn = Connection::open(db.path()).expect("raw sqlite");
        conn.query_row("SELECT details FROM audit_events", [], |row| row.get(0))
            .expect("raw details")
    };
    for leaked in [
        "hunter2",
        "$argon2id$leak",
        "tok-123",
        "Bearer abc",
        "key-456",
        "secret-789",
        "inner-token",
    ] {
        assert!(
            !raw.contains(leaked),
            "secret leaked into audit_events: {leaked}"
        );
    }
    assert!(raw.contains("[redacted]"));

    // Details must be a JSON object and must stay within the 4 KiB column limit after sanitizing.
    let err = store
        .append_audit_event(NewAuditEvent::new(
            1,
            "owner-1",
            "a",
            "user",
            "u",
            json!("text"),
        ))
        .expect_err("non-object details");
    assert!(matches!(err, StoreError::InvalidInput(_)), "{err:?}");
    let err = store
        .append_audit_event(NewAuditEvent::new(
            1,
            "owner-1",
            "a",
            "user",
            "u",
            json!([1, 2]),
        ))
        .expect_err("array details");
    assert!(matches!(err, StoreError::InvalidInput(_)), "{err:?}");

    let big = json!({
        "items": (0..20)
            .map(|i| json!({"index": i, "text": "v".repeat(500)}))
            .collect::<Vec<_>>()
    });
    let err = store
        .append_audit_event(NewAuditEvent::new(1, "owner-1", "a", "user", "u", big))
        .expect_err("oversized details");
    assert!(matches!(err, StoreError::InvalidInput(_)), "{err:?}");
    assert_eq!(
        audit_count(&store, 1),
        1,
        "rejected rows must not be written"
    );
}

#[test]
fn audit_append_validates_inputs_and_writes_nothing_on_error() {
    let store = SqliteStore::open_in_memory().expect("open store");
    let cases = [
        (
            "tenant zero",
            NewAuditEvent::new(0, "actor", "a", "user", "u", json!({})),
        ),
        (
            "tenant negative",
            NewAuditEvent::new(-1, "actor", "a", "user", "u", json!({})),
        ),
        (
            "blank actor",
            NewAuditEvent::new(1, "   ", "a", "user", "u", json!({})),
        ),
        (
            "blank action",
            NewAuditEvent::new(1, "actor", " ", "user", "u", json!({})),
        ),
        (
            "blank target type",
            NewAuditEvent::new(1, "actor", "a", " ", "u", json!({})),
        ),
        (
            "long action",
            NewAuditEvent::new(1, "actor", "x".repeat(101), "user", "u", json!({})),
        ),
        (
            "long target type",
            NewAuditEvent::new(1, "actor", "a", "t".repeat(65), "u", json!({})),
        ),
        (
            "long target id",
            NewAuditEvent::new(1, "actor", "a", "user", "u".repeat(201), json!({})),
        ),
        (
            "blank explicit id",
            NewAuditEvent::new(1, "actor", "a", "user", "u", json!({})).with_id("  "),
        ),
        (
            "negative created_at",
            NewAuditEvent::new(1, "actor", "a", "user", "u", json!({})).with_created_at(-5),
        ),
    ];
    for (label, new) in cases {
        let err = store.append_audit_event(new).expect_err(label);
        assert!(
            matches!(err, StoreError::InvalidInput(_)),
            "{label}: {err:?}"
        );
    }
    assert_eq!(audit_count(&store, 1), 0);

    // Valid rows accept the documented boundary values.
    let ok_action = "a".repeat(100);
    let ok_target_type = "t".repeat(64);
    let ok_target = "u".repeat(200);
    let ok = store
        .append_audit_event(
            NewAuditEvent::new(
                1,
                "a".repeat(200),
                ok_action,
                ok_target_type,
                ok_target,
                json!({}),
            )
            .with_id("i".repeat(128))
            .with_created_at(0),
        )
        .expect("boundary row accepted");
    assert_eq!(ok.created_at, 0);
    assert_eq!(ok.id.len(), 128);

    // Explicit duplicate ids are rejected by the primary key.
    let err = store
        .append_audit_event(
            NewAuditEvent::new(1, "actor", "a", "user", "u", json!({})).with_id(ok.id.clone()),
        )
        .expect_err("duplicate audit id");
    assert!(matches!(err, StoreError::Sqlite(_)), "{err:?}");
    assert_eq!(audit_count(&store, 1), 1);
}

#[test]
fn admin_user_listing_is_tenant_scoped_searchable_and_never_exposes_hashes() {
    let store = SqliteStore::open_in_memory().expect("open store");
    seed_user(&store, "alice", 1, "member");
    seed_user(&store, "bob", 1, "readonly");
    seed_user(&store, "carol", 1, "admin");
    seed_user(&store, "dave", 2, "owner");
    // A username containing LIKE wildcards must be matched literally.
    store
        .create_user(
            NewUser::new("pct%@example.com", "100%real_user")
                .with_id("percent")
                .with_name("Percent User")
                .with_role("member")
                .with_tenant_id(1),
        )
        .expect("create wildcard user");

    let all = store.list_admin_users(1, 50, 0, None).expect("list all");
    assert_eq!(all.total, 4, "tenant 2 user must not be listed");
    assert_eq!(all.items.len(), 4);
    assert!(all.items.iter().all(|user| user.id != "dave"));
    let ids: Vec<&str> = all.items.iter().map(|user| user.id.as_str()).collect();
    for expected in ["alice", "bob", "carol", "percent"] {
        assert!(ids.contains(&expected), "missing {expected}: {ids:?}");
    }

    // The safe projection has no password_hash field and never serializes the secret.
    let json = serde_json::to_string(&all).expect("serialize page");
    assert!(!json.contains("password_hash"), "{json}");
    assert!(!json.contains("argon2id"), "{json}");
    assert!(!json.contains("secret-hash"), "{json}");
    let alice: &AdminUserRecord = all.items.iter().find(|user| user.id == "alice").unwrap();
    assert_eq!(alice.email, "alice@example.com");
    assert_eq!(alice.role, "member");
    assert!(alice.created_at > 0 && alice.updated_at >= alice.created_at);
    assert!(!alice.is_admin());
    assert!(
        all.items
            .iter()
            .find(|u| u.id == "carol")
            .unwrap()
            .is_admin()
    );

    // Case-insensitive substring search over username / name / email / role.
    for (query, expected) in [
        ("ALI", vec!["alice"]),
        ("name BO", vec!["bob"]),
        ("pct%", vec!["percent"]),
        ("admin", vec!["carol"]),
        ("readonly", vec!["bob"]),
    ] {
        let page = store
            .list_admin_users(1, 50, 0, Some(query))
            .expect("search");
        let found: Vec<&str> = page.items.iter().map(|user| user.id.as_str()).collect();
        assert_eq!(found, expected, "query {query:?}");
        assert_eq!(page.total as usize, expected.len());
    }
    // Escaped wildcards are literal: "_" must not match any single character.
    let literal = store
        .list_admin_users(1, 50, 0, Some("a_ice"))
        .expect("underscore search");
    assert_eq!(literal.total, 0);
    let literal = store
        .list_admin_users(1, 50, 0, Some("real_user"))
        .expect("underscore literal search");
    assert_eq!(literal.total, 1);
    assert_eq!(literal.items[0].id, "percent");

    // Search never crosses the tenant boundary: "dave" exists only in tenant 2.
    let none = store
        .list_admin_users(1, 50, 0, Some("dave"))
        .expect("cross tenant search");
    assert_eq!(none.total, 0);
    let tenant2 = store
        .list_admin_users(2, 50, 0, None)
        .expect("tenant 2 list");
    assert_eq!(tenant2.total, 1);
    assert_eq!(tenant2.items[0].id, "dave");

    // Pagination + validation.
    let page1 = store.list_admin_users(1, 2, 0, None).expect("page 1");
    let page2 = store.list_admin_users(1, 2, 2, None).expect("page 2");
    assert_eq!(page1.total, 4);
    assert_eq!(page1.items.len(), 2);
    assert_eq!(page2.items.len(), 2);
    let mut combined: Vec<&str> = page1
        .items
        .iter()
        .chain(page2.items.iter())
        .map(|user| user.id.as_str())
        .collect();
    combined.sort_unstable();
    assert_eq!(combined, ["alice", "bob", "carol", "percent"]);

    for (limit, offset) in [(0, 0), (101, 0), (-5, 0), (10, -1)] {
        let err = store
            .list_admin_users(1, limit, offset, None)
            .expect_err("invalid pagination");
        assert!(matches!(err, StoreError::InvalidInput(_)), "{err:?}");
    }
    assert!(matches!(
        store.list_admin_users(0, 10, 0, None),
        Err(StoreError::InvalidInput(_))
    ));
    let long_query = "q".repeat(101);
    assert!(matches!(
        store.list_admin_users(1, 10, 0, Some(&long_query)),
        Err(StoreError::InvalidInput(_))
    ));
    // Whitespace-only queries are treated as no filter.
    let blank = store
        .list_admin_users(1, 50, 0, Some("   "))
        .expect("blank query");
    assert_eq!(blank.total, 4);
}

#[test]
fn role_changes_are_authorized_audited_and_tenant_isolated() {
    let store = SqliteStore::open_in_memory().expect("open store");
    for (id, tenant, role) in [
        ("owner1", 1, "owner"),
        ("owner2", 1, "owner"),
        ("admin1", 1, "admin"),
        ("member1", 1, "member"),
        ("readonly1", 1, "readonly"),
        ("legacy1", 1, "user"),
        ("t2owner", 2, "owner"),
        ("t2member", 2, "member"),
    ] {
        seed_user(&store, id, tenant, role);
    }

    // Owner promotes a member to admin; the user row and audit row update together.
    let outcome = store
        .change_user_role_with_audit(1, "owner1", "member1", "admin")
        .expect("owner changes role");
    let RoleChangeOutcome::Updated { user, audit } = outcome else {
        panic!("expected Updated, got {outcome:?}");
    };
    assert_eq!(user.id, "member1");
    assert_eq!(user.role, "admin");
    assert_eq!(user.email, "member1@example.com");
    assert_eq!(audit.tenant_id, 1);
    assert_eq!(audit.actor_user_id, "owner1");
    assert_eq!(audit.action, AUDIT_ACTION_USER_ROLE_UPDATED);
    assert_eq!(audit.target_type, "user");
    assert_eq!(audit.target_id, "member1");
    assert_eq!(
        audit.details,
        json!({"previous_role": "member", "new_role": "admin"})
    );
    assert_eq!(
        store.get_user("member1").expect("get user").unwrap().role,
        "admin"
    );
    let events = store.list_audit_events(1, 50, 0, None).expect("list audit");
    assert_eq!(events.total, 1);
    assert_eq!(events.items[0], *audit);
    assert_eq!(
        store
            .list_audit_events(2, 50, 0, None)
            .expect("tenant 2")
            .total,
        0,
        "tenant 1 writes must not appear in tenant 2"
    );

    // Admin may demote readonly -> member and legacy "user" -> readonly, but not touch
    // owners/admins, grant admin/owner, or modify itself.
    let outcome = store
        .change_user_role_with_audit(1, "admin1", "readonly1", "member")
        .expect("admin demotes readonly");
    assert!(matches!(
        outcome,
        RoleChangeOutcome::Updated { ref user, .. } if user.role == "member"
    ));
    let outcome = store
        .change_user_role_with_audit(1, "admin1", "legacy1", "readonly")
        .expect("admin updates legacy user");
    assert!(matches!(
        outcome,
        RoleChangeOutcome::Updated { ref user, .. } if user.role == "readonly"
    ));

    let before = audit_count(&store, 1);
    let forbidden = [
        // admin cannot promote anyone to admin/owner
        ("admin1", "readonly1", "admin"),
        ("admin1", "readonly1", "owner"),
        // admin cannot modify owners or fellow admins (member1 is now admin)
        ("admin1", "owner1", "readonly"),
        ("admin1", "member1", "member"),
        // admin cannot change itself
        ("admin1", "admin1", "member"),
        // owner cannot change itself (two owners exist, so this is not LastOwner)
        ("owner1", "owner1", "readonly"),
        // cross-tenant and unknown targets are indistinguishable
        ("owner1", "t2member", "member"),
        ("owner1", "does-not-exist", "member"),
        ("t2owner", "member1", "member"),
        // an actor id that does not exist in this tenant
        ("ghost", "member1", "member"),
        // an actor without admin privileges
        ("legacy1", "readonly1", "member"),
    ];
    for (actor, target, role) in forbidden {
        let outcome = store
            .change_user_role_with_audit(1, actor, target, role)
            .expect("role change call");
        match (actor, target) {
            ("owner1", "t2member") | ("owner1", "does-not-exist") => {
                assert_eq!(outcome, RoleChangeOutcome::NotFound, "{actor} -> {target}")
            }
            // An actor from another tenant is not an admin in the scoped tenant at all.
            ("t2owner", "member1") => {
                assert_eq!(outcome, RoleChangeOutcome::Forbidden, "{actor} -> {target}")
            }
            _ => assert_eq!(outcome, RoleChangeOutcome::Forbidden, "{actor} -> {target}"),
        }
    }
    assert_eq!(
        audit_count(&store, 1),
        before,
        "rejected changes must not write audit rows"
    );
    assert_eq!(
        store.get_user("member1").expect("get").unwrap().role,
        "admin"
    );
    assert_eq!(
        store.get_user("t2member").expect("get").unwrap().role,
        "member"
    );

    // Invalid / legacy role values are rejected before touching anything.
    for bad in ["superadmin", "user", "", "OWNER", "owner "] {
        let err = store
            .change_user_role_with_audit(1, "owner1", "readonly1", bad)
            .expect_err("invalid role");
        assert!(
            matches!(err, StoreError::InvalidInput(_)),
            "{bad:?}: {err:?}"
        );
    }
    assert!(matches!(
        store.change_user_role_with_audit(0, "owner1", "readonly1", "member"),
        Err(StoreError::InvalidInput(_))
    ));
    assert!(matches!(
        store.change_user_role_with_audit(1, "  ", "readonly1", "member"),
        Err(StoreError::InvalidInput(_))
    ));
    assert_eq!(audit_count(&store, 1), before);

    // Owner can grant owner and can modify another owner when more than one remains.
    let outcome = store
        .change_user_role_with_audit(1, "owner1", "admin1", "owner")
        .expect("owner grants owner");
    assert!(matches!(
        outcome,
        RoleChangeOutcome::Updated { ref user, ref audit }
            if user.role == "owner" && audit.details["previous_role"] == "admin"
    ));
    let outcome = store
        .change_user_role_with_audit(1, "owner1", "owner2", "admin")
        .expect("owner demotes another owner");
    assert!(matches!(
        outcome,
        RoleChangeOutcome::Updated { ref user, .. } if user.role == "admin"
    ));
    let events = store.list_audit_events(1, 50, 0, None).expect("list");
    assert_eq!(events.total, before + 2);
    assert_eq!(events.items[0].target_id, "owner2");
    assert_eq!(events.items[1].target_id, "admin1");

    // Tenant 2 operates only inside tenant 2.
    let outcome = store
        .change_user_role_with_audit(2, "t2owner", "t2member", "readonly")
        .expect("tenant 2 role change");
    assert!(matches!(outcome, RoleChangeOutcome::Updated { .. }));
    assert_eq!(
        store.get_user("t2member").expect("get").unwrap().role,
        "readonly"
    );
    assert_eq!(
        store.list_audit_events(2, 50, 0, None).expect("t2").total,
        1
    );
    assert_eq!(
        store.list_audit_events(1, 50, 0, None).expect("t1").total,
        before + 2,
        "tenant 2 write must not appear in tenant 1"
    );
}

#[test]
fn last_owner_cannot_be_demoted_and_no_op_changes_are_audited() {
    let store = SqliteStore::open_in_memory().expect("open store");
    seed_user(&store, "solo", 1, "owner");
    seed_user(&store, "member1", 1, "member");
    seed_user(&store, "ownerA", 2, "owner");
    seed_user(&store, "ownerB", 2, "owner");
    seed_user(&store, "adminA", 2, "admin");

    // The only owner cannot demote itself, to either a normal or an admin role.
    for role in ["member", "readonly", "admin"] {
        let outcome = store
            .change_user_role_with_audit(1, "solo", "solo", role)
            .expect("last owner call");
        assert_eq!(outcome, RoleChangeOutcome::LastOwner, "role {role}");
    }
    assert_eq!(store.get_user("solo").expect("get").unwrap().role, "owner");
    assert_eq!(audit_count(&store, 1), 0, "no audit for rejected demotion");

    // With two owners, an owner may demote the other owner...
    let outcome = store
        .change_user_role_with_audit(2, "ownerA", "ownerB", "admin")
        .expect("demote second owner");
    assert!(matches!(
        outcome,
        RoleChangeOutcome::Updated { ref user, .. } if user.role == "admin"
    ));
    // ...and the now-only owner still cannot demote itself.
    let outcome = store
        .change_user_role_with_audit(2, "ownerA", "ownerA", "member")
        .expect("last owner call");
    assert_eq!(outcome, RoleChangeOutcome::LastOwner);
    assert_eq!(
        store.get_user("ownerA").expect("get").unwrap().role,
        "owner"
    );
    assert_eq!(audit_count(&store, 2), 1);

    // Re-promoting someone to owner restores the ability to demote, but self-demotion
    // remains forbidden when another owner exists.
    let outcome = store
        .change_user_role_with_audit(2, "ownerA", "adminA", "owner")
        .expect("promote to owner");
    assert!(matches!(
        outcome,
        RoleChangeOutcome::Updated { ref user, .. } if user.role == "owner"
    ));
    let outcome = store
        .change_user_role_with_audit(2, "ownerA", "ownerA", "member")
        .expect("self demotion with two owners");
    assert_eq!(outcome, RoleChangeOutcome::Forbidden);
    assert_eq!(
        store.get_user("ownerA").expect("get").unwrap().role,
        "owner"
    );

    // Setting the same role is a successful write and must still be audited.
    let outcome = store
        .change_user_role_with_audit(1, "solo", "member1", "member")
        .expect("no-op role change");
    let RoleChangeOutcome::Updated { user, audit } = outcome else {
        panic!("expected Updated, got {outcome:?}");
    };
    assert_eq!(user.role, "member");
    assert_eq!(
        audit.details,
        json!({"previous_role": "member", "new_role": "member"})
    );
    assert_eq!(audit_count(&store, 1), 1);
}

#[test]
fn failed_audit_write_rolls_back_the_role_change() {
    let db = TempDb::new("rollback");
    let store = SqliteStore::open(db.path()).expect("open store");
    seed_user(&store, "owner1", 1, "owner");
    seed_user(&store, "member1", 1, "member");

    // Make the audit insert fail inside the store transaction.
    {
        let raw = Connection::open(db.path()).expect("open raw sqlite");
        raw.execute_batch(
            "CREATE TRIGGER block_audit_insert BEFORE INSERT ON audit_events
             BEGIN SELECT RAISE(ABORT, 'audit write blocked'); END;",
        )
        .expect("create blocking trigger");
    }

    let err = store
        .change_user_role_with_audit(1, "owner1", "member1", "admin")
        .expect_err("audit failure must fail the change");
    assert!(matches!(err, StoreError::Sqlite(_)), "{err:?}");
    assert_eq!(
        store.get_user("member1").expect("get").unwrap().role,
        "member",
        "role update must roll back when the audit insert fails"
    );
    assert_eq!(audit_count(&store, 1), 0);

    // Removing the blocker lets the exact same change succeed atomically.
    {
        let raw = Connection::open(db.path()).expect("open raw sqlite");
        raw.execute_batch("DROP TRIGGER block_audit_insert;")
            .expect("drop blocking trigger");
    }
    let outcome = store
        .change_user_role_with_audit(1, "owner1", "member1", "admin")
        .expect("retry role change");
    assert!(matches!(
        outcome,
        RoleChangeOutcome::Updated { ref user, .. } if user.role == "admin"
    ));
    assert_eq!(
        store.get_user("member1").expect("get").unwrap().role,
        "admin"
    );
    let events = store.list_audit_events(1, 10, 0, None).expect("audit");
    assert_eq!(events.total, 1);
    assert_eq!(events.items[0].target_id, "member1");
    assert_eq!(events.items[0].details["new_role"], "admin");
}
