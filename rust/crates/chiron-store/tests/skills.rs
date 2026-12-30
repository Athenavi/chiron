//! Skills store integration coverage: schema v9 upgrade / idempotency, CRUD, owner+tenant
//! isolation, case-insensitive per-owner name uniqueness, enable limit, keyword filtering,
//! pagination, size limits and fail-closed handling of corrupted rows. SQLite databases live in
//! temporary directories; nothing here touches the network or real user data.

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use chiron_store::{
    KnowledgeOwner, NewKnowledgeBase, NewSkill, SCHEMA_VERSION, SKILL_INSTRUCTIONS_MAX_BYTES,
    SKILL_MAX_ENABLED, SkillOwner, SkillQuery, SkillUpdate, SqliteStore, StoreError,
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
            "chiron-store-skills-{label}-{}-{nanos}",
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

fn owner(id: &str, tenant_id: i64) -> SkillOwner {
    SkillOwner::new(id, tenant_id)
}

fn create(
    store: &SqliteStore,
    owner: &SkillOwner,
    name: &str,
    instructions: &str,
) -> chiron_store::Skill {
    store
        .create_skill(owner, NewSkill::new(name, instructions))
        .expect("create skill")
}

#[test]
fn schema_v9_migration_is_idempotent_and_preserves_v8_data() {
    let db = TempDb::new("migration");
    {
        let store = SqliteStore::open(db.path()).expect("open store");
        assert_eq!(store.schema_version().expect("version"), SCHEMA_VERSION);
        assert!(
            store.schema_version().expect("version") >= 9,
            "Skills use schema v9 on top of Knowledge's v8"
        );
        // v8 data created through the public API must survive the v9 upgrade below.
        let knowledge_owner = KnowledgeOwner::new("owner-1", 1);
        store
            .create_knowledge_base(&knowledge_owner, NewKnowledgeBase::new("Keep me"))
            .expect("create knowledge base");
        create(&store, &owner("owner-1", 1), "Keep skill", "instructions");
        assert_eq!(store.migrate().expect("explicit migrate"), SCHEMA_VERSION);
    }

    // Simulate a database that stopped at schema v8: remove only the v9 table and reset the
    // version, leaving every earlier table and row untouched.
    {
        let conn = Connection::open(db.path()).expect("open raw sqlite");
        conn.execute_batch("DROP TABLE skills; PRAGMA user_version = 8;")
            .expect("simulate v8 database");
    }

    let store = SqliteStore::open(db.path()).expect("reopen and migrate to latest");
    assert_eq!(store.schema_version().expect("version"), SCHEMA_VERSION);
    assert_eq!(store.migrate().expect("migrate again"), SCHEMA_VERSION);
    assert_eq!(store.migrate().expect("migrate yet again"), SCHEMA_VERSION);

    // Knowledge created before the simulated downgrade is still there (with its table intact).
    let bases = store
        .list_knowledge_bases(&KnowledgeOwner::new("owner-1", 1), 20, 0, None)
        .expect("list knowledge bases");
    assert_eq!(
        bases.total, 1,
        "v8 knowledge data must survive the v9 upgrade"
    );
    assert_eq!(bases.items[0].name, "Keep me");

    // The re-applied v9 table is usable and starts empty (the dropped row is gone, not hidden).
    let page = store
        .list_skills(&owner("owner-1", 1), &SkillQuery::new())
        .expect("list skills after re-migration");
    assert_eq!(page.total, 0);
    let recreated = create(
        &store,
        &owner("owner-1", 1),
        "Keep skill",
        "instructions again",
    );
    assert!(!recreated.enabled);
}

#[test]
fn create_read_update_delete_and_real_defaults() {
    let db = TempDb::new("crud");
    let store = SqliteStore::open(db.path()).expect("open store");
    let owner = owner("user-a", 7);

    let created = store
        .create_skill(
            &owner,
            NewSkill::new(
                "  Code Review  ",
                "  Check tests first.\nThen check error paths.  ",
            )
            .with_description("  Reviews a diff  ")
            .with_tags(["rust", " rust ", "", "review"]),
        )
        .expect("create skill");
    assert!(created.id.starts_with("skill_"));
    assert_eq!(created.name, "Code Review");
    assert_eq!(created.description, "Reviews a diff");
    // Instructions are preserved verbatim as untrusted text (only validated, never executed).
    assert_eq!(
        created.instructions,
        "  Check tests first.\nThen check error paths.  "
    );
    assert_eq!(created.source, "manual");
    assert_eq!(created.tags, vec!["rust", "review"]);
    assert!(!created.enabled);
    assert_eq!(created.created_at, created.updated_at);

    let fetched = store
        .get_skill(&owner, &created.id)
        .expect("get skill")
        .expect("skill exists");
    assert_eq!(fetched, created);

    let updated = store
        .update_skill(
            &owner,
            &created.id,
            SkillUpdate::new()
                .with_name("  Review  ")
                .with_description("")
                .with_instructions("New instructions")
                .with_tags(Vec::<String>::new()),
        )
        .expect("update skill")
        .expect("skill exists");
    assert_eq!(updated.id, created.id);
    assert_eq!(updated.name, "Review");
    assert_eq!(updated.description, "");
    assert_eq!(updated.instructions, "New instructions");
    assert!(updated.tags.is_empty());
    assert!(!updated.enabled);
    assert_eq!(updated.created_at, created.created_at);
    assert!(
        updated.updated_at > created.updated_at,
        "update must bump updated_at"
    );
    assert_eq!(
        store
            .get_skill(&owner, &created.id)
            .expect("get")
            .expect("exists"),
        updated
    );

    // Updating only the description keeps every other field.
    let touched = store
        .update_skill(
            &owner,
            &created.id,
            SkillUpdate::new().with_description("Diff review"),
        )
        .expect("update description")
        .expect("exists");
    assert_eq!(touched.name, "Review");
    assert_eq!(touched.instructions, "New instructions");
    assert_eq!(touched.description, "Diff review");

    assert!(store.delete_skill(&owner, &created.id).expect("delete"));
    assert!(
        !store
            .delete_skill(&owner, &created.id)
            .expect("delete again")
    );
    assert!(store.get_skill(&owner, &created.id).expect("get").is_none());
    assert!(
        store
            .list_skills(&owner, &SkillQuery::new())
            .expect("list")
            .items
            .is_empty()
    );
}

#[test]
fn duplicate_names_are_rejected_per_scope_and_never_overwrite() {
    let db = TempDb::new("duplicate");
    let store = SqliteStore::open(db.path()).expect("open store");
    let alice = owner("alice", 1);
    let bob = owner("bob", 1);
    let other_tenant = owner("alice", 2);

    let first = create(&store, &alice, "Deploy Checklist", "original");
    let duplicate = store
        .create_skill(&alice, NewSkill::new("  deploy checklist  ", "replacement"))
        .expect_err("case-insensitive duplicate must be rejected");
    assert!(
        matches!(duplicate, StoreError::Conflict(_)),
        "got {duplicate:?}"
    );
    // The existing row is untouched and no second row was inserted.
    assert_eq!(
        store
            .get_skill(&alice, &first.id)
            .expect("get")
            .expect("exists"),
        first
    );
    assert_eq!(
        store
            .list_skills(&alice, &SkillQuery::new())
            .expect("list")
            .total,
        1
    );

    // Same name is allowed for another user and another tenant.
    let bob_skill = create(&store, &bob, "Deploy Checklist", "bob's own");
    let tenant_skill = create(&store, &other_tenant, "Deploy Checklist", "tenant two");
    assert_ne!(bob_skill.id, first.id);
    assert_ne!(tenant_skill.id, first.id);

    // Renaming onto an existing name in the same scope conflicts and leaves the row unchanged.
    let other = create(&store, &alice, "Second", "second");
    let rename = store
        .update_skill(
            &alice,
            &other.id,
            SkillUpdate::new().with_name("DEPLOY CHECKLIST"),
        )
        .expect_err("rename onto existing name must conflict");
    assert!(matches!(rename, StoreError::Conflict(_)), "got {rename:?}");
    let unchanged = store
        .get_skill(&alice, &other.id)
        .expect("get")
        .expect("exists");
    assert_eq!(unchanged.name, "Second");
    assert_eq!(unchanged.instructions, "second");

    // Renaming to a different case of its own name is allowed (not a conflict with itself).
    let renamed = store
        .update_skill(&alice, &other.id, SkillUpdate::new().with_name("SECOND"))
        .expect("rename one's own skill")
        .expect("exists");
    assert_eq!(renamed.name, "SECOND");
}

#[test]
fn owner_and_tenant_scope_is_enforced_for_every_operation() {
    let db = TempDb::new("isolation");
    let store = SqliteStore::open(db.path()).expect("open store");
    let alice = owner("alice", 1);
    let bob = owner("bob", 1);
    let alice_other_tenant = owner("alice", 2);

    let skill = create(&store, &alice, "Alice only", "private instructions");
    assert!(
        store
            .set_skill_enabled(&alice, &skill.id, true)
            .expect("enable")
            .expect("exists")
            .enabled
    );

    for intruder in [&bob, &alice_other_tenant] {
        assert!(store.get_skill(intruder, &skill.id).expect("get").is_none());
        assert!(
            store
                .update_skill(intruder, &skill.id, SkillUpdate::new().with_name("stolen"))
                .expect("update")
                .is_none()
        );
        assert!(
            store
                .set_skill_enabled(intruder, &skill.id, false)
                .expect("disable")
                .is_none()
        );
        assert!(!store.delete_skill(intruder, &skill.id).expect("delete"));
        let page = store
            .list_skills(intruder, &SkillQuery::new())
            .expect("list");
        assert_eq!(page.total, 0);
        assert!(page.items.is_empty());
        assert!(
            store
                .list_enabled_skills(intruder)
                .expect("enabled list")
                .is_empty()
        );
    }

    // The real owner still sees exactly the enabled skill; nothing was modified by intruders.
    let still_there = store
        .get_skill(&alice, &skill.id)
        .expect("get")
        .expect("exists");
    assert_eq!(still_there.name, "Alice only");
    assert!(still_there.enabled);
    let enabled = store.list_enabled_skills(&alice).expect("enabled list");
    assert_eq!(enabled, vec![still_there]);
}

#[test]
fn keyword_search_enabled_filter_and_pagination_are_real() {
    let db = TempDb::new("search");
    let store = SqliteStore::open(db.path()).expect("open store");
    let owner = owner("user-a", 1);

    let alpha = store
        .create_skill(
            &owner,
            NewSkill::new("Alpha planning", "Break the work into steps")
                .with_description("Planning helper")
                .with_tags(["planning"]),
        )
        .expect("create alpha");
    let _beta = store
        .create_skill(
            &owner,
            NewSkill::new("Beta writer", "Write release notes with ALPHA in mind")
                .with_description("Docs helper"),
        )
        .expect("create beta");
    let gamma = store
        .create_skill(
            &owner,
            NewSkill::new("50% discount", "Apply a literal 50% marker")
                .with_description("percent test"),
        )
        .expect("create gamma");
    let _disabled = store
        .create_skill(
            &owner,
            NewSkill::new("Delta disabled", "Never mention planning"),
        )
        .expect("create delta");
    store
        .set_skill_enabled(&owner, &alpha.id, true)
        .expect("enable alpha")
        .expect("exists");

    // A term matches name, description or instructions; ASCII case-insensitive.
    let planning = store
        .list_skills(&owner, &SkillQuery::new().with_search("planning"))
        .expect("search planning");
    assert_eq!(planning.total, 2, "name and description are both searched");
    assert!(planning.items.iter().any(|skill| skill.id == alpha.id));

    let instructions = store
        .list_skills(&owner, &SkillQuery::new().with_search("release alpha"))
        .expect("search two terms");
    assert_eq!(
        instructions.total, 1,
        "all whitespace-separated terms must match"
    );
    assert!(instructions.items[0].instructions.contains("ALPHA"));

    let none = store
        .list_skills(
            &owner,
            &SkillQuery::new().with_search("planning missing-term"),
        )
        .expect("search miss");
    assert_eq!(none.total, 0);
    assert!(none.items.is_empty());

    // LIKE wildcards are literal, not wildcards.
    let percent = store
        .list_skills(&owner, &SkillQuery::new().with_search("50%"))
        .expect("search percent");
    assert_eq!(percent.total, 1);
    assert_eq!(percent.items[0].id, gamma.id);
    let wildcard = store
        .list_skills(&owner, &SkillQuery::new().with_search("%"))
        .expect("search bare percent");
    assert_eq!(wildcard.total, 1);
    assert_eq!(wildcard.items[0].id, gamma.id);

    // Enabled filter is applied before pagination and reflected in the total.
    let enabled_only = store
        .list_skills(&owner, &SkillQuery::new().with_enabled(true))
        .expect("enabled only");
    assert_eq!(enabled_only.total, 1);
    assert_eq!(enabled_only.items[0].id, alpha.id);
    let disabled_only = store
        .list_skills(&owner, &SkillQuery::new().with_enabled(false))
        .expect("disabled only");
    assert_eq!(disabled_only.total, 3);
    assert!(disabled_only.items.iter().all(|skill| !skill.enabled));

    // Pagination walks the newest-updated ordering without duplicates or gaps.
    let first = store
        .list_skills(&owner, &SkillQuery::new().with_pagination(2, 0))
        .expect("page one");
    assert_eq!(first.items.len(), 2);
    assert_eq!(first.total, 4);
    assert!(first.has_more());
    let second = store
        .list_skills(&owner, &SkillQuery::new().with_pagination(2, 2))
        .expect("page two");
    assert_eq!(second.items.len(), 2);
    assert_eq!(second.total, 4);
    assert!(!second.has_more());
    let mut ids: Vec<&str> = first
        .items
        .iter()
        .chain(second.items.iter())
        .map(|skill| skill.id.as_str())
        .collect();
    ids.sort_unstable();
    ids.dedup();
    assert_eq!(ids.len(), 4);

    // An out-of-range offset returns an empty page but the real total.
    let beyond = store
        .list_skills(&owner, &SkillQuery::new().with_pagination(20, 99))
        .expect("beyond");
    assert!(beyond.items.is_empty());
    assert_eq!(beyond.total, 4);
    assert!(!beyond.has_more());
}

#[test]
fn enabled_limit_is_enforced_transactionally_and_toggles_are_idempotent() {
    let db = TempDb::new("enabled-limit");
    let store = SqliteStore::open(db.path()).expect("open store");
    let owner = owner("user-a", 1);

    let mut skills = Vec::new();
    for index in 0..SKILL_MAX_ENABLED {
        let skill = create(&store, &owner, &format!("Skill {index}"), "instructions");
        store
            .set_skill_enabled(&owner, &skill.id, true)
            .expect("enable")
            .expect("exists");
        skills.push(skill);
    }
    let ninth = create(&store, &owner, "Skill too many", "instructions");
    let rejected = store
        .set_skill_enabled(&owner, &ninth.id, true)
        .expect_err("ninth enabled skill must be rejected");
    assert!(
        matches!(rejected, StoreError::Conflict(_)),
        "got {rejected:?}"
    );
    assert!(
        !store
            .get_skill(&owner, &ninth.id)
            .expect("get")
            .expect("exists")
            .enabled
    );

    // Re-enabling an already enabled skill is an idempotent no-op, even at the limit.
    let before_noop = store
        .get_skill(&owner, &skills[0].id)
        .expect("get")
        .expect("exists");
    let already = store
        .set_skill_enabled(&owner, &skills[0].id, true)
        .expect("idempotent enable")
        .expect("exists");
    assert!(already.enabled);
    assert_eq!(
        already.updated_at, before_noop.updated_at,
        "no-op must not refresh updated_at"
    );

    // Disabling frees a slot; disabling twice is also idempotent.
    let disabled = store
        .set_skill_enabled(&owner, &skills[0].id, false)
        .expect("disable")
        .expect("exists");
    assert!(!disabled.enabled);
    let disabled_again = store
        .set_skill_enabled(&owner, &skills[0].id, false)
        .expect("disable again")
        .expect("exists");
    assert_eq!(disabled_again.updated_at, disabled.updated_at);
    let enabled_ninth = store
        .set_skill_enabled(&owner, &ninth.id, true)
        .expect("enable after freeing a slot")
        .expect("exists");
    assert!(enabled_ninth.enabled);

    // list_enabled_skills returns at most the limit, all enabled, never the disabled one.
    let enabled = store.list_enabled_skills(&owner).expect("enabled list");
    assert_eq!(enabled.len(), SKILL_MAX_ENABLED);
    assert!(enabled.iter().all(|skill| skill.enabled));
    assert!(enabled.iter().all(|skill| skill.id != skills[0].id));

    // Unknown ids are reported as missing, not as a conflict.
    assert!(
        store
            .set_skill_enabled(&owner, "skill_missing", true)
            .expect("missing id")
            .is_none()
    );
}

#[test]
fn input_limits_are_enforced_before_any_row_is_written() {
    let db = TempDb::new("limits");
    let store = SqliteStore::open(db.path()).expect("open store");
    let owner = owner("user-a", 1);

    let long_name = "n".repeat(65);
    let long_description = "d".repeat(281);
    let long_tag = "t".repeat(33);
    let too_many_tags: Vec<String> = (0..9).map(|index| format!("tag{index}")).collect();
    let over_limit_instructions = "i".repeat(SKILL_INSTRUCTIONS_MAX_BYTES + 1);

    let invalid = [
        NewSkill::new("", "instructions"),
        NewSkill::new("   ", "instructions"),
        NewSkill::new(long_name, "instructions"),
        NewSkill::new("Valid", "instructions").with_description(long_description),
        NewSkill::new("Valid", "   "),
        NewSkill::new("Valid", over_limit_instructions),
        NewSkill::new("Valid", "instr\0uctions"),
        NewSkill::new("Valid", "instructions").with_tags(too_many_tags),
        NewSkill::new("Valid", "instructions").with_tags([long_tag]),
    ];
    for candidate in invalid {
        let result = store.create_skill(&owner, candidate.clone());
        assert!(
            matches!(result, Err(StoreError::InvalidInput(_))),
            "expected invalid input for {candidate:?}, got {result:?}"
        );
    }
    assert_eq!(
        store
            .list_skills(&owner, &SkillQuery::new())
            .expect("list")
            .total,
        0
    );

    // Exactly at the limits is accepted.
    let at_limit = store
        .create_skill(
            &owner,
            NewSkill::new("n".repeat(64), "i".repeat(SKILL_INSTRUCTIONS_MAX_BYTES))
                .with_description("d".repeat(280))
                .with_tags((0..8).map(|index| format!("tag{index}"))),
        )
        .expect("exact limits are accepted");
    assert_eq!(at_limit.instructions.len(), SKILL_INSTRUCTIONS_MAX_BYTES);

    // Update validation leaves the stored row untouched.
    for update in [
        SkillUpdate::new(),
        SkillUpdate::new().with_name(" "),
        SkillUpdate::new().with_description("d".repeat(281)),
        SkillUpdate::new().with_instructions(" "),
        SkillUpdate::new().with_instructions("i".repeat(SKILL_INSTRUCTIONS_MAX_BYTES + 1)),
        SkillUpdate::new().with_tags(
            (0..9)
                .map(|index| format!("tag{index}"))
                .collect::<Vec<_>>(),
        ),
    ] {
        let result = store.update_skill(&owner, &at_limit.id, update);
        assert!(
            matches!(result, Err(StoreError::InvalidInput(_))),
            "expected invalid update, got {result:?}"
        );
    }
    assert_eq!(
        store
            .get_skill(&owner, &at_limit.id)
            .expect("get")
            .expect("exists"),
        at_limit
    );

    // Pagination / search / owner validation is fail-closed.
    for query in [
        SkillQuery::new().with_pagination(0, 0),
        SkillQuery::new().with_pagination(101, 0),
        SkillQuery::new().with_search("x".repeat(201)),
        SkillQuery::new().with_search(
            (0..9)
                .map(|i| format!("t{i}"))
                .collect::<Vec<_>>()
                .join(" "),
        ),
    ] {
        assert!(matches!(
            store.list_skills(&owner, &query),
            Err(StoreError::InvalidInput(_))
        ));
    }
    assert!(matches!(
        store.list_skills(&SkillOwner::new("  ", 1), &SkillQuery::new()),
        Err(StoreError::InvalidInput(_))
    ));
    assert!(matches!(
        store.list_skills(&SkillOwner::new("user-a", 0), &SkillQuery::new()),
        Err(StoreError::InvalidInput(_))
    ));
}

#[test]
fn invalid_input_never_reaches_the_database() {
    let db = TempDb::new("no-partial-write");
    let store = SqliteStore::open(db.path()).expect("open store");
    let owner = owner("user-a", 1);

    // Invalid description with an otherwise new name must not create a row; the same name can
    // then be created with valid input (no ghost conflict from a failed insert).
    let failed = store.create_skill(
        &owner,
        NewSkill::new("Unique name", "instructions").with_description("d".repeat(281)),
    );
    assert!(matches!(failed, Err(StoreError::InvalidInput(_))));
    let created = create(&store, &owner, "Unique name", "instructions");
    assert_eq!(created.name, "Unique name");
    assert_eq!(
        store
            .list_skills(&owner, &SkillQuery::new())
            .expect("list")
            .total,
        1
    );
}

#[test]
fn corrupted_rows_fail_closed_instead_of_being_skipped() {
    let db = TempDb::new("corrupt");
    let store = SqliteStore::open(db.path()).expect("open store");
    let owner = owner("user-a", 1);
    let skill = create(&store, &owner, "Valid", "instructions");

    {
        let conn = Connection::open(db.path()).expect("open raw sqlite");
        conn.execute_batch("PRAGMA ignore_check_constraints = ON;")
            .expect("ignore checks for corruption simulation");
        conn.execute(
            "UPDATE skills SET tags = 'not-json' WHERE id = ?1",
            rusqlite::params![skill.id],
        )
        .expect("write corrupted tags");
    }
    assert!(
        store.get_skill(&owner, &skill.id).is_err(),
        "corrupt row must not read as valid"
    );
    assert!(
        store.list_skills(&owner, &SkillQuery::new()).is_err(),
        "list must fail closed instead of skipping the corrupt row"
    );
    assert!(
        store.list_enabled_skills(&owner).is_ok(),
        "disabled row is not selected by context lookup"
    );

    // A second corruption on an enabled row also fails closed in the turn-context lookup.
    let other = create(&store, &owner, "Other", "instructions");
    store
        .set_skill_enabled(&owner, &other.id, true)
        .expect("enable")
        .expect("exists");
    {
        let conn = Connection::open(db.path()).expect("open raw sqlite");
        conn.execute_batch("PRAGMA ignore_check_constraints = ON;")
            .expect("ignore checks for corruption simulation");
        conn.execute(
            "UPDATE skills SET tags = 'not-json' WHERE id = ?1",
            rusqlite::params![other.id],
        )
        .expect("write corrupted tags on an enabled row");
    }
    assert!(store.list_enabled_skills(&owner).is_err());
    assert!(store.get_skill(&owner, &other.id).is_err());
}
