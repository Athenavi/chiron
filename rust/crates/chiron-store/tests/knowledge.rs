//! Knowledge store integration coverage: schema v8 migration, idempotency, owner/tenant
//! isolation, KB/document CRUD, cascading delete, pagination, real keyword search,
//! size limits, and fail-closed handling of corrupted rows. SQLite databases live in
//! temporary directories; nothing here touches the network or real user data.

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use chiron_store::{
    KNOWLEDGE_DOCUMENT_CONTENT_MAX_BYTES, KNOWLEDGE_SNIPPET_MAX_CHARS, KnowledgeBase,
    KnowledgeDocument, KnowledgeDocumentUpdate, KnowledgeOwner, NewKnowledgeBase,
    NewKnowledgeDocument, NewSession, PreferenceScope, SCHEMA_VERSION, SessionScope, SqliteStore,
    StoreError, UserPreferences,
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
            "chiron-store-knowledge-{label}-{}-{nanos}",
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

fn owner(id: &str, tenant_id: i64) -> KnowledgeOwner {
    KnowledgeOwner::new(id, tenant_id)
}

fn create_base(store: &SqliteStore, owner: &KnowledgeOwner, name: &str) -> KnowledgeBase {
    store
        .create_knowledge_base(owner, NewKnowledgeBase::new(name))
        .expect("create knowledge base")
}

fn create_doc(
    store: &SqliteStore,
    owner: &KnowledgeOwner,
    kb_id: &str,
    title: &str,
    content: &str,
) -> KnowledgeDocument {
    store
        .create_knowledge_document(owner, kb_id, NewKnowledgeDocument::new(title, content))
        .expect("create document")
        .expect("knowledge base exists")
}

#[test]
fn schema_v8_migration_is_idempotent_and_preserves_v7_data() {
    let db = TempDb::new("migration");
    {
        let store = SqliteStore::open(db.path()).expect("open store");
        assert_eq!(store.schema_version().expect("version"), SCHEMA_VERSION);
        const {
            assert!(
                SCHEMA_VERSION >= 8,
                "Knowledge uses schema v8 on top of Memory's v7"
            );
        }

        // Data that belongs to earlier schema versions and must survive the v7 -> v8 upgrade.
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
                "knowledge-migration-setting",
                serde_json::json!({"kept": true}),
            )
            .expect("save setting");

        // v8 tables are usable before the simulated downgrade.
        let kb = create_base(&store, &owner("owner-1", 1), "Existing");
        create_doc(&store, &owner("owner-1", 1), &kb.id, "Existing doc", "body");
    }

    // Simulate a database that stopped at schema v7: drop only the two v8 tables and reset
    // user_version, leaving every earlier table and row untouched.
    {
        let conn = Connection::open(db.path()).expect("open raw sqlite");
        conn.execute_batch(
            "DROP TABLE IF EXISTS knowledge_chunks;
             DROP TABLE IF EXISTS ingest_jobs;
             DROP TABLE knowledge_documents;
             DROP TABLE knowledge_bases;
             PRAGMA user_version = 7;",
        )
        .expect("simulate v7 database");
    }

    let store = SqliteStore::open(db.path()).expect("reopen and migrate to v8");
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
            .get_setting("knowledge-migration-setting")
            .expect("setting")
            .expect("kept setting")
            .value,
        serde_json::json!({"kept": true})
    );

    // The recreated v8 tables start empty and work after the migration.
    let owner = owner("owner-1", 1);
    let page = store
        .list_knowledge_bases(&owner, 20, 0, None)
        .expect("list knowledge bases");
    assert_eq!(page.total, 0);
    let kb = create_base(&store, &owner, "After upgrade");
    let doc = create_doc(&store, &owner, &kb.id, "After upgrade doc", "fresh body");
    assert_eq!(doc.content, "fresh body");

    // Data persists across a clean reopen.
    drop(store);
    let reopened = SqliteStore::open(db.path()).expect("reopen");
    assert_eq!(reopened.schema_version().expect("version"), SCHEMA_VERSION);
    let bases = reopened
        .list_knowledge_bases(&owner, 20, 0, None)
        .expect("list after reopen");
    assert_eq!(bases.total, 1);
    assert_eq!(bases.items[0].name, "After upgrade");
    assert_eq!(
        reopened
            .get_knowledge_document(&owner, &kb.id, &doc.summary.id)
            .expect("get doc")
            .expect("doc persists")
            .content,
        "fresh body"
    );

    // Unknown future schema versions are still rejected instead of being downgraded.
    drop(reopened);
    let _ = std::fs::remove_file(db.path());
    {
        let conn = Connection::open(db.path()).expect("open raw sqlite");
        conn.execute_batch("PRAGMA user_version = 99;")
            .expect("set future version");
    }
    assert!(matches!(
        SqliteStore::open(db.path()),
        Err(StoreError::UnsupportedSchema { found: 99, .. })
    ));
}

#[test]
fn knowledge_bases_are_isolated_and_support_crud() {
    let store = SqliteStore::open_in_memory().expect("open store");
    let alice = owner("alice", 1);
    let bob = owner("bob", 1);
    let alice_other_tenant = owner("alice", 2);

    let created = store
        .create_knowledge_base(
            &alice,
            NewKnowledgeBase::new("  Notes  ").with_description("  my desc  "),
        )
        .expect("create base");
    assert!(created.id.starts_with("kb_"), "{}", created.id);
    assert_eq!(created.name, "Notes");
    assert_eq!(created.description, "my desc");
    assert_eq!(created.created_at, created.updated_at);

    assert_eq!(
        store
            .get_knowledge_base(&alice, &created.id)
            .expect("get base"),
        Some(created.clone())
    );
    // Other users / tenants cannot see, rename, or delete it.
    for other in [&bob, &alice_other_tenant] {
        assert_eq!(
            store
                .get_knowledge_base(other, &created.id)
                .expect("get other"),
            None
        );
        assert_eq!(
            store
                .rename_knowledge_base(other, &created.id, "stolen")
                .expect("rename other"),
            None
        );
        assert!(
            !store
                .delete_knowledge_base(other, &created.id)
                .expect("delete other")
        );
        assert_eq!(
            store
                .list_knowledge_bases(other, 20, 0, None)
                .expect("list other")
                .total,
            0
        );
    }
    assert_eq!(
        store
            .get_knowledge_base(&alice, "kb_missing")
            .expect("missing base"),
        None
    );

    let renamed = store
        .rename_knowledge_base(&alice, &created.id, "  Renamed  ")
        .expect("rename")
        .expect("exists");
    assert_eq!(renamed.name, "Renamed");
    assert_eq!(
        renamed.description, "my desc",
        "rename keeps the description"
    );
    assert!(
        renamed.updated_at > created.updated_at,
        "rename bumps updated_at"
    );
    assert_eq!(renamed.created_at, created.created_at);
    assert_eq!(
        store
            .get_knowledge_base(&alice, &created.id)
            .expect("get renamed"),
        Some(renamed)
    );

    assert!(
        store
            .delete_knowledge_base(&alice, &created.id)
            .expect("delete base")
    );
    assert_eq!(
        store
            .get_knowledge_base(&alice, &created.id)
            .expect("get deleted"),
        None
    );
    assert!(
        !store
            .delete_knowledge_base(&alice, &created.id)
            .expect("delete again")
    );
}

#[test]
fn documents_are_scoped_to_owner_kb_and_support_crud() {
    let store = SqliteStore::open_in_memory().expect("open store");
    let alice = owner("alice", 1);
    let bob = owner("bob", 1);
    let tenant_two = owner("alice", 2);
    let kb = create_base(&store, &alice, "Docs");
    let bob_kb = create_base(&store, &bob, "Bob docs");

    let new_doc = NewKnowledgeDocument::new("  Title  ", "  body with spaces  ")
        .with_format("text")
        .with_source("  wiki  ")
        .with_tags([" rust ", "", "rust", "notes"]);
    let created = store
        .create_knowledge_document(&alice, &kb.id, new_doc)
        .expect("create doc")
        .expect("kb exists");
    assert!(
        created.summary.id.starts_with("doc_"),
        "{}",
        created.summary.id
    );
    assert_eq!(created.summary.kb_id, kb.id);
    assert_eq!(created.summary.title, "Title");
    assert_eq!(
        created.content, "  body with spaces  ",
        "content is stored verbatim"
    );
    assert_eq!(created.summary.content_bytes, created.content.len() as u64);
    assert_eq!(created.summary.format, "text");
    assert_eq!(created.summary.source.as_deref(), Some("wiki"));
    assert_eq!(created.summary.tags, vec!["rust", "notes"]);
    assert_eq!(created.summary.created_at, created.summary.updated_at);

    // Same owner, different KB: the doc id is not visible (it belongs to kb).
    assert_eq!(
        store
            .get_knowledge_document(&alice, &bob_kb.id, &created.summary.id)
            .expect("wrong kb"),
        None
    );
    // Other users / tenants cannot create, list, read, update or delete it.
    for other in [&bob, &tenant_two] {
        assert_eq!(
            store
                .create_knowledge_document(other, &kb.id, NewKnowledgeDocument::new("x", "y"))
                .expect("create other"),
            None,
            "creating in someone else's KB must report not found"
        );
        assert_eq!(
            store
                .list_knowledge_documents(other, &kb.id, 20, 0, None)
                .expect("list other"),
            None
        );
        assert_eq!(
            store
                .get_knowledge_document(other, &kb.id, &created.summary.id)
                .expect("get other"),
            None
        );
        assert_eq!(
            store
                .update_knowledge_document(
                    other,
                    &kb.id,
                    &created.summary.id,
                    KnowledgeDocumentUpdate::new().with_title("stolen"),
                )
                .expect("update other"),
            None
        );
        assert!(
            !store
                .delete_knowledge_document(other, &kb.id, &created.summary.id)
                .expect("delete other")
        );
    }
    // The owner still reads the original untouched by the failed cross-scope calls.
    let fetched = store
        .get_knowledge_document(&alice, &kb.id, &created.summary.id)
        .expect("get")
        .expect("exists");
    assert_eq!(fetched, created);

    // Create requires an existing scoped knowledge base.
    assert_eq!(
        store
            .create_knowledge_document(&alice, "kb_missing", NewKnowledgeDocument::new("x", "y"))
            .expect("missing kb"),
        None
    );
    assert_eq!(
        store
            .create_knowledge_document(&alice, &bob_kb.id, NewKnowledgeDocument::new("x", "y"))
            .expect("foreign kb"),
        None
    );
    assert_eq!(
        store
            .list_knowledge_documents(&alice, "kb_missing", 20, 0, None)
            .expect("missing kb"),
        None
    );

    // Partial update: title only keeps content and source/tags; source empty clears; tags empty clears.
    let updated = store
        .update_knowledge_document(
            &alice,
            &kb.id,
            &created.summary.id,
            KnowledgeDocumentUpdate::new().with_title("  New title  "),
        )
        .expect("update title")
        .expect("exists");
    assert_eq!(updated.summary.title, "New title");
    assert_eq!(updated.content, created.content);
    assert_eq!(updated.summary.source, created.summary.source);
    assert_eq!(updated.summary.tags, created.summary.tags);
    assert_eq!(updated.summary.format, "text");
    assert_eq!(updated.summary.created_at, created.summary.created_at);
    assert!(updated.summary.updated_at > created.summary.updated_at);

    let updated = store
        .update_knowledge_document(
            &alice,
            &kb.id,
            &created.summary.id,
            KnowledgeDocumentUpdate::new()
                .with_content("new body")
                .with_format("markdown")
                .with_source("")
                .with_tags(Vec::<String>::new()),
        )
        .expect("update fields")
        .expect("exists");
    assert_eq!(updated.content, "new body");
    assert_eq!(updated.summary.content_bytes, 8);
    assert_eq!(updated.summary.format, "markdown");
    assert_eq!(updated.summary.source, None, "empty source clears it");
    assert!(updated.summary.tags.is_empty(), "empty tag list clears it");

    // Empty update is rejected and changes nothing.
    assert!(matches!(
        store.update_knowledge_document(
            &alice,
            &kb.id,
            &created.summary.id,
            KnowledgeDocumentUpdate::new()
        ),
        Err(StoreError::InvalidInput(_))
    ));
    // An invalid change is rejected without partially applying other fields.
    assert!(matches!(
        store.update_knowledge_document(
            &alice,
            &kb.id,
            &created.summary.id,
            KnowledgeDocumentUpdate::new()
                .with_title("should not stick")
                .with_format("pdf")
        ),
        Err(StoreError::InvalidInput(_))
    ));
    let unchanged = store
        .get_knowledge_document(&alice, &kb.id, &created.summary.id)
        .expect("get")
        .expect("exists");
    assert_eq!(unchanged.summary.title, "New title");
    assert_eq!(unchanged.content, "new body");

    // List documents by kb, and verify the list omits content.
    let page = store
        .list_knowledge_documents(&alice, &kb.id, 20, 0, None)
        .expect("list")
        .expect("kb exists");
    assert_eq!(page.total, 1);
    assert_eq!(page.items[0], unchanged.summary);
    let json = serde_json::to_value(&page).expect("serialize page");
    assert!(json["items"][0].get("content").is_none());
    assert_eq!(json["items"][0]["kbId"], kb.id);

    assert!(
        store
            .delete_knowledge_document(&alice, &kb.id, &created.summary.id)
            .expect("delete")
    );
    assert_eq!(
        store
            .get_knowledge_document(&alice, &kb.id, &created.summary.id)
            .expect("get deleted"),
        None
    );
    assert!(
        !store
            .delete_knowledge_document(&alice, &kb.id, &created.summary.id)
            .expect("delete again")
    );
}

#[test]
fn deleting_a_knowledge_base_cascades_to_documents() {
    let db = TempDb::new("cascade");
    let store = SqliteStore::open(db.path()).expect("open store");
    let alice = owner("alice", 1);
    let bob = owner("bob", 2);
    let kb = create_base(&store, &alice, "Cascade");
    let bob_kb = create_base(&store, &bob, "Bob");
    let first = create_doc(&store, &alice, &kb.id, "First", "alpha content");
    let second = create_doc(&store, &alice, &kb.id, "Second", "beta content");
    let bob_doc = create_doc(&store, &bob, &bob_kb.id, "Bob doc", "alpha elsewhere");

    assert!(store.delete_knowledge_base(&alice, &kb.id).expect("delete"));
    assert_eq!(
        store
            .get_knowledge_document(&alice, &kb.id, &first.summary.id)
            .expect("get"),
        None
    );
    assert_eq!(
        store
            .get_knowledge_document(&alice, &kb.id, &second.summary.id)
            .expect("get"),
        None
    );
    let hits = store
        .search_knowledge_documents(&alice, "alpha", None, 20, 0)
        .expect("search")
        .expect("search all");
    assert_eq!(
        hits.total, 0,
        "deleted documents must not remain searchable"
    );
    // Bob's document in another KB/tenant is untouched.
    assert_eq!(
        store
            .get_knowledge_document(&bob, &bob_kb.id, &bob_doc.summary.id)
            .expect("bob doc"),
        Some(bob_doc)
    );

    // Verify the cascade at the SQL level, not only through the scoped API.
    drop(store);
    let conn = Connection::open(db.path()).expect("raw sqlite");
    let remaining: i64 = conn
        .query_row(
            "SELECT (SELECT COUNT(*) FROM knowledge_bases) + (SELECT COUNT(*) FROM knowledge_documents)",
            [],
            |row| row.get(0),
        )
        .expect("count rows");
    assert_eq!(
        remaining, 2,
        "only Bob's knowledge base and document remain"
    );
}

#[test]
fn pagination_and_ordering_cover_bases_documents_and_search() {
    let store = SqliteStore::open_in_memory().expect("open store");
    let alice = owner("alice", 1);
    for name in ["First", "Second", "Third"] {
        create_base(&store, &alice, name);
    }
    let first_page = store
        .list_knowledge_bases(&alice, 2, 0, None)
        .expect("page one");
    assert_eq!(first_page.total, 3);
    assert_eq!(first_page.items.len(), 2);
    assert_eq!(first_page.limit, 2);
    assert_eq!(first_page.offset, 0);
    assert!(first_page.has_more());
    assert_eq!(first_page.items[0].name, "Third");
    assert_eq!(first_page.items[1].name, "Second");
    let second_page = store
        .list_knowledge_bases(&alice, 2, 2, None)
        .expect("page two");
    assert_eq!(second_page.items.len(), 1);
    assert_eq!(second_page.items[0].name, "First");
    assert!(!second_page.has_more());
    let beyond = store
        .list_knowledge_bases(&alice, 2, 10, None)
        .expect("beyond");
    assert!(beyond.items.is_empty());
    assert_eq!(beyond.total, 3);
    assert!(!beyond.has_more());

    let kb = create_base(&store, &alice, "Docs");
    for index in 0..3 {
        create_doc(
            &store,
            &alice,
            &kb.id,
            &format!("Doc {index}"),
            &format!("common keyword in document {index}"),
        );
    }
    let docs_page = store
        .list_knowledge_documents(&alice, &kb.id, 2, 0, None)
        .expect("list")
        .expect("kb exists");
    assert_eq!(docs_page.total, 3);
    assert_eq!(docs_page.items.len(), 2);
    assert!(docs_page.has_more());
    assert_eq!(docs_page.items[0].title, "Doc 2");
    let docs_page_two = store
        .list_knowledge_documents(&alice, &kb.id, 2, 2, None)
        .expect("list")
        .expect("kb exists");
    assert_eq!(docs_page_two.items.len(), 1);
    assert_eq!(docs_page_two.items[0].title, "Doc 0");
    assert!(!docs_page_two.has_more());

    // Search paginates over matching documents in the same deterministic order.
    let search_page = store
        .search_knowledge_documents(&alice, "common", None, 2, 0)
        .expect("search")
        .expect("all bases");
    assert_eq!(search_page.total, 3);
    assert_eq!(search_page.items.len(), 2);
    assert!(search_page.has_more());
    assert_eq!(search_page.query, "common");
    assert_eq!(search_page.items[0].document.title, "Doc 2");
    let search_page_two = store
        .search_knowledge_documents(&alice, "common", None, 2, 2)
        .expect("search")
        .expect("all bases");
    assert_eq!(search_page_two.items.len(), 1);
    assert_eq!(search_page_two.items[0].document.title, "Doc 0");
    assert!(!search_page_two.has_more());

    // Filtering by a query on the list endpoints is the same real keyword match.
    let filtered_bases = store
        .list_knowledge_bases(&alice, 20, 0, Some("docs"))
        .expect("filter bases");
    assert_eq!(filtered_bases.total, 1);
    assert_eq!(filtered_bases.items[0].name, "Docs");
    let filtered_docs = store
        .list_knowledge_documents(&alice, &kb.id, 20, 0, Some("document 1"))
        .expect("filter docs")
        .expect("kb exists");
    assert_eq!(filtered_docs.total, 1);
    assert_eq!(filtered_docs.items[0].title, "Doc 1");
}

#[test]
fn keyword_search_is_real_scoped_and_escapes_wildcards() {
    let store = SqliteStore::open_in_memory().expect("open store");
    let alice = owner("alice", 1);
    let bob = owner("bob", 1);
    let kb = create_base(&store, &alice, "Main");
    let other_kb = create_base(&store, &alice, "Other");
    let bob_kb = create_base(&store, &bob, "Bob");

    let ownership = create_doc(
        &store,
        &alice,
        &kb.id,
        "Rust ownership",
        "Borrow checker rules and lifetimes.",
    );
    let cooking = create_doc(
        &store,
        &alice,
        &kb.id,
        "Cooking",
        "Use 100% cocoa and café crème.",
    );
    let paths = create_doc(
        &store,
        &alice,
        &kb.id,
        "Release notes",
        "Path C:\\temp\\file_name with 100% match_rate.",
    );
    let second = create_doc(
        &store,
        &alice,
        &other_kb.id,
        "Second rust doc",
        "Rust in another knowledge base.",
    );
    let bob_doc = create_doc(
        &store,
        &bob,
        &bob_kb.id,
        "Rust secret",
        "Rust must stay private.",
    );

    let search = |query: &str, kb_filter: Option<&str>| {
        store
            .search_knowledge_documents(&alice, query, kb_filter, 20, 0)
            .expect("search")
            .expect("scoped knowledge base exists")
    };
    let ids = |page: &chiron_store::KnowledgeSearchPage| -> Vec<String> {
        page.items
            .iter()
            .map(|hit| hit.document.id.clone())
            .collect()
    };

    // Case-insensitive (ASCII) keyword match on title and body.
    assert_eq!(
        ids(&search("rust", None)),
        vec![second.summary.id.clone(), ownership.summary.id.clone()]
    );
    assert_eq!(
        ids(&search("OWNERSHIP", None)),
        vec![ownership.summary.id.clone()]
    );
    // Every whitespace-separated term must match somewhere in the document (AND).
    assert_eq!(
        ids(&search("rust borrow", None)),
        vec![ownership.summary.id.clone()]
    );
    assert_eq!(ids(&search("rust cooking", None)).len(), 0);
    // Multiple terms find documents whose terms are split across a title and body.
    assert_eq!(
        ids(&search("notes match_rate", None)),
        vec![paths.summary.id.clone()]
    );

    // kb_id filters to one scoped KB and refuses another owner's KB as not found.
    assert_eq!(
        ids(&search("rust", Some(&kb.id))),
        vec![ownership.summary.id.clone()]
    );
    assert_eq!(
        ids(&search("rust", Some(&other_kb.id))),
        vec![second.summary.id.clone()]
    );
    assert_eq!(
        store
            .search_knowledge_documents(&alice, "rust", Some(&bob_kb.id), 20, 0)
            .expect("foreign kb"),
        None
    );
    // Bob's document never leaks into Alice's search, with or without a kb filter.
    for page in [search("rust", None), search("secret", None)] {
        assert!(
            page.items
                .iter()
                .all(|hit| hit.document.id != bob_doc.summary.id),
            "another owner's document must never be returned"
        );
    }
    assert_eq!(search("secret", None).total, 0);
    // Alice's tenant-scoped search never sees Bob's data.
    let bob_hits = store
        .search_knowledge_documents(&bob, "rust", None, 20, 0)
        .expect("bob search")
        .expect("all bases");
    assert_eq!(ids(&bob_hits), vec![bob_doc.summary.id.clone()]);

    // LIKE wildcards are literal characters.
    assert_eq!(
        ids(&search("100%", None)),
        vec![paths.summary.id.clone(), cooking.summary.id.clone()]
    );
    assert_eq!(ids(&search("100", None)).len(), 2);
    assert_eq!(ids(&search("%", None)).len(), 2);
    assert_eq!(ids(&search("100X", None)).len(), 0);
    assert_eq!(
        ids(&search("match_rate", None)),
        vec![paths.summary.id.clone()]
    );
    assert_eq!(ids(&search("matchXrate", None)).len(), 0);
    // Backslashes in a query are literal too.
    assert_eq!(
        ids(&search("c:\\temp", None)),
        vec![paths.summary.id.clone()]
    );

    // Unicode text matches exactly as stored (SQLite LIKE only folds ASCII case).
    assert_eq!(ids(&search("café", None)), vec![cooking.summary.id.clone()]);
    assert_eq!(ids(&search("CAFÉ", None)).len(), 0);

    // Empty result is an honest empty page, not an error and not a fabricated hit.
    let empty = search("nothing-matches-this", None);
    assert!(empty.items.is_empty());
    assert_eq!(empty.total, 0);
    assert!(!empty.has_more());
    assert_eq!(empty.query, "nothing-matches-this");

    // Deleting a document removes it from search hits immediately.
    assert!(
        store
            .delete_knowledge_document(&alice, &kb.id, &ownership.summary.id)
            .expect("delete")
    );
    assert_eq!(ids(&search("rust", None)), vec![second.summary.id]);

    // A search result carries the real summary and a body snippet.
    let hit = &search("cocoa", None).items[0];
    assert_eq!(hit.document.id, cooking.summary.id);
    assert_eq!(hit.document.kb_id, kb.id);
    assert_eq!(hit.document.tags, cooking.summary.tags);
    assert!(hit.snippet.contains("cocoa"), "{}", hit.snippet);
}

#[test]
fn search_snippets_are_bounded_and_fall_back_to_the_body_start() {
    let store = SqliteStore::open_in_memory().expect("open store");
    let alice = owner("alice", 1);
    let kb = create_base(&store, &alice, "Snippets");

    let filler = "x".repeat(400);
    let content = format!("{filler} needle {filler}");
    let buried = create_doc(&store, &alice, &kb.id, "Plain title", &content);
    let title_only = create_doc(
        &store,
        &alice,
        &kb.id,
        "Unique headline",
        "Body that does not mention the headline word.",
    );

    let hits = store
        .search_knowledge_documents(&alice, "needle", None, 20, 0)
        .expect("search")
        .expect("all bases");
    assert_eq!(hits.items.len(), 1);
    let hit = &hits.items[0];
    assert_eq!(hit.document.id, buried.summary.id);
    assert!(hit.snippet.contains("needle"));
    let chars = hit.snippet.chars().count();
    assert!(
        (KNOWLEDGE_SNIPPET_MAX_CHARS..=KNOWLEDGE_SNIPPET_MAX_CHARS + 2).contains(&chars),
        "snippet should be bounded to {KNOWLEDGE_SNIPPET_MAX_CHARS} chars plus ellipses, got {chars}"
    );
    assert!(hit.snippet.starts_with('…') && hit.snippet.ends_with('…'));

    let hits = store
        .search_knowledge_documents(&alice, "headline", None, 20, 0)
        .expect("search")
        .expect("all bases");
    let hit = &hits.items[0];
    assert_eq!(hit.document.id, title_only.summary.id);
    // Only the title matched, so the snippet is taken from the start of the body.
    assert!(
        hit.snippet.starts_with("Body that does not mention"),
        "{}",
        hit.snippet
    );
    assert!(hit.snippet.chars().count() <= KNOWLEDGE_SNIPPET_MAX_CHARS + 2);
}

#[test]
fn validation_rejects_invalid_input_without_writing() {
    let store = SqliteStore::open_in_memory().expect("open store");
    let alice = owner("alice", 1);
    let blank_owner = owner("   ", 1);
    let zero_tenant = owner("alice", 0);

    let bad_bases = [
        NewKnowledgeBase::new("   "),
        NewKnowledgeBase::new("n".repeat(201)),
        NewKnowledgeBase::new("bad\0name"),
        NewKnowledgeBase::new("ok").with_description("d".repeat(1001)),
        NewKnowledgeBase::new("ok").with_description("bad\0desc"),
    ];
    for new in bad_bases {
        assert!(
            matches!(
                store.create_knowledge_base(&alice, new.clone()),
                Err(StoreError::InvalidInput(_))
            ),
            "should reject {new:?}"
        );
    }
    for bad_owner in [&blank_owner, &zero_tenant] {
        assert!(matches!(
            store.list_knowledge_bases(bad_owner, 20, 0, None),
            Err(StoreError::InvalidInput(_))
        ));
        assert!(matches!(
            store.create_knowledge_base(bad_owner, NewKnowledgeBase::new("x")),
            Err(StoreError::InvalidInput(_))
        ));
    }
    let kb = create_base(&store, &alice, "Valid");
    let too_big = "a".repeat(KNOWLEDGE_DOCUMENT_CONTENT_MAX_BYTES + 1);
    let bad_docs = [
        NewKnowledgeDocument::new("   ", "body"),
        NewKnowledgeDocument::new("t".repeat(201), "body"),
        NewKnowledgeDocument::new("bad\0title", "body"),
        NewKnowledgeDocument::new("title", "   "),
        NewKnowledgeDocument::new("title", "bad\0body"),
        NewKnowledgeDocument::new("title", too_big),
        NewKnowledgeDocument::new("title", "body").with_format("pdf"),
        NewKnowledgeDocument::new("title", "body").with_source("s".repeat(301)),
        NewKnowledgeDocument::new("title", "body").with_tags(["t".repeat(33)]),
        NewKnowledgeDocument::new("title", "body").with_tags(
            (0..9)
                .map(|index| format!("tag{index}"))
                .collect::<Vec<_>>(),
        ),
    ];
    for new in bad_docs {
        assert!(
            matches!(
                store.create_knowledge_document(&alice, &kb.id, new.clone()),
                Err(StoreError::InvalidInput(_))
            ),
            "should reject {new:?}"
        );
    }
    // Nothing was written by any rejected call.
    let page = store
        .list_knowledge_documents(&alice, &kb.id, 20, 0, None)
        .expect("list")
        .expect("kb exists");
    assert_eq!(page.total, 0);

    for (limit, offset) in [(0, 0), (101, 0), (20, 0)] {
        let result = store.list_knowledge_bases(&alice, limit, offset, None);
        if limit == 20 {
            assert!(result.is_ok());
        } else {
            assert!(matches!(result, Err(StoreError::InvalidInput(_))));
        }
        let docs = store.list_knowledge_documents(&alice, &kb.id, limit, offset, None);
        if limit == 20 {
            assert!(docs.is_ok());
        } else {
            assert!(matches!(docs, Err(StoreError::InvalidInput(_))));
        }
        let search = store.search_knowledge_documents(&alice, "body", None, limit, offset);
        if limit == 20 {
            assert!(search.is_ok());
        } else {
            assert!(matches!(search, Err(StoreError::InvalidInput(_))));
        }
    }

    // Blank list filters are treated as "no filter" (an honest unfiltered list) ...
    for blank in ["", "   "] {
        assert!(
            store
                .list_knowledge_documents(&alice, &kb.id, 20, 0, Some(blank))
                .expect("blank filter lists all")
                .is_some()
        );
        assert!(
            store
                .list_knowledge_bases(&alice, 20, 0, Some(blank))
                .expect("blank filter lists all")
                .total
                >= 1
        );
    }
    // ... while the real search endpoint and invalid list filters are rejected.
    let too_many_terms = (0..9)
        .map(|i| format!("t{i}"))
        .collect::<Vec<_>>()
        .join(" ");
    for query in [String::new(), "   ".to_owned(), "q".repeat(201)] {
        assert!(
            matches!(
                store.search_knowledge_documents(&alice, &query, None, 20, 0),
                Err(StoreError::InvalidInput(_))
            ),
            "search should reject {query:?}"
        );
    }
    for query in ["q".repeat(201), "bad\0query".to_owned(), too_many_terms] {
        assert!(
            matches!(
                store.search_knowledge_documents(&alice, &query, None, 20, 0),
                Err(StoreError::InvalidInput(_))
            ),
            "search should reject {query:?}"
        );
        assert!(
            matches!(
                store.list_knowledge_documents(&alice, &kb.id, 20, 0, Some(&query)),
                Err(StoreError::InvalidInput(_))
            ),
            "document list filter should reject {query:?}"
        );
        assert!(
            matches!(
                store.list_knowledge_bases(&alice, 20, 0, Some(&query)),
                Err(StoreError::InvalidInput(_))
            ),
            "knowledge base list filter should reject {query:?}"
        );
    }

    // Blank ids are invalid input, not a lookup that happens to miss.
    assert!(matches!(
        store.get_knowledge_base(&alice, "  "),
        Err(StoreError::InvalidInput(_))
    ));
    assert!(matches!(
        store.get_knowledge_document(&alice, &kb.id, ""),
        Err(StoreError::InvalidInput(_))
    ));
    assert!(matches!(
        store.create_knowledge_document(&alice, " ", NewKnowledgeDocument::new("t", "b")),
        Err(StoreError::InvalidInput(_))
    ));
}

#[test]
fn content_size_limit_is_measured_in_utf8_bytes() {
    let store = SqliteStore::open_in_memory().expect("open store");
    let alice = owner("alice", 1);
    let kb = create_base(&store, &alice, "Sizes");

    // Exactly 32 KiB is accepted, for ASCII and mixed multi-byte content.
    let exact_ascii = "a".repeat(KNOWLEDGE_DOCUMENT_CONTENT_MAX_BYTES);
    let doc = create_doc(&store, &alice, &kb.id, "ascii exact", &exact_ascii);
    assert_eq!(
        doc.summary.content_bytes,
        KNOWLEDGE_DOCUMENT_CONTENT_MAX_BYTES as u64
    );
    let exact_mixed = format!("{}中", "a".repeat(KNOWLEDGE_DOCUMENT_CONTENT_MAX_BYTES - 3));
    assert_eq!(exact_mixed.len(), KNOWLEDGE_DOCUMENT_CONTENT_MAX_BYTES);
    let doc = create_doc(&store, &alice, &kb.id, "mixed exact", &exact_mixed);
    assert_eq!(
        doc.summary.content_bytes,
        KNOWLEDGE_DOCUMENT_CONTENT_MAX_BYTES as u64
    );

    // One byte over is rejected, and a character-count limit would have let it through.
    let one_over = "a".repeat(KNOWLEDGE_DOCUMENT_CONTENT_MAX_BYTES + 1);
    assert!(matches!(
        store.create_knowledge_document(
            &alice,
            &kb.id,
            NewKnowledgeDocument::new("one over", one_over)
        ),
        Err(StoreError::InvalidInput(_))
    ));
    // 10922 CJK chars = 32766 bytes (accepted); 10923 = 32769 bytes (rejected even though
    // fewer than 32768 *characters*).
    let cjk_ok = "中".repeat(10_922);
    assert_eq!(cjk_ok.len(), 32_766);
    let doc = create_doc(&store, &alice, &kb.id, "cjk ok", &cjk_ok);
    assert_eq!(doc.summary.content_bytes, 32_766);
    let cjk_too_big = "中".repeat(10_923);
    assert!(cjk_too_big.chars().count() < KNOWLEDGE_DOCUMENT_CONTENT_MAX_BYTES);
    assert!(cjk_too_big.len() > KNOWLEDGE_DOCUMENT_CONTENT_MAX_BYTES);
    assert!(matches!(
        store.create_knowledge_document(
            &alice,
            &kb.id,
            NewKnowledgeDocument::new("cjk too big", cjk_too_big)
        ),
        Err(StoreError::InvalidInput(_))
    ));

    // Updates enforce the same limit and leave the original document untouched.
    assert!(matches!(
        store.update_knowledge_document(
            &alice,
            &kb.id,
            &doc.summary.id,
            KnowledgeDocumentUpdate::new()
                .with_content("z".repeat(KNOWLEDGE_DOCUMENT_CONTENT_MAX_BYTES + 1))
        ),
        Err(StoreError::InvalidInput(_))
    ));
    assert_eq!(
        store
            .get_knowledge_document(&alice, &kb.id, &doc.summary.id)
            .expect("get")
            .expect("exists")
            .content,
        cjk_ok
    );
}

#[test]
fn corrupted_rows_fail_closed_instead_of_being_skipped() {
    let db = TempDb::new("corrupt");
    let store = SqliteStore::open(db.path()).expect("open store");
    let alice = owner("alice", 1);
    let kb = create_base(&store, &alice, "Corrupt");
    let doc = create_doc(&store, &alice, &kb.id, "Original", "alpha beta gamma");

    // A bypass connection writes rows that violate the CHECK constraints, simulating
    // on-disk corruption / manual tampering.
    let raw = Connection::open(db.path()).expect("raw sqlite");
    raw.execute_batch("PRAGMA ignore_check_constraints = ON;")
        .expect("allow writing corrupt rows");

    raw.execute(
        "UPDATE knowledge_documents SET tags = 'not-json' WHERE id = ?1",
        [&doc.summary.id],
    )
    .expect("corrupt tags");
    assert!(
        store
            .list_knowledge_documents(&alice, &kb.id, 20, 0, None)
            .is_err()
    );
    assert!(
        store
            .get_knowledge_document(&alice, &kb.id, &doc.summary.id)
            .is_err()
    );
    assert!(
        store
            .search_knowledge_documents(&alice, "alpha", None, 20, 0)
            .is_err()
    );

    raw.execute(
        "UPDATE knowledge_documents SET tags = '[]', format = 'pdf' WHERE id = ?1",
        [&doc.summary.id],
    )
    .expect("corrupt format");
    assert!(
        store
            .list_knowledge_documents(&alice, &kb.id, 20, 0, None)
            .is_err()
    );
    assert!(
        store
            .search_knowledge_documents(&alice, "alpha", None, 20, 0)
            .is_err()
    );

    // A BLOB with invalid UTF-8 in the text column is not accepted as a document.
    raw.execute(
        "UPDATE knowledge_documents SET format = 'text', content = X'FF' WHERE id = ?1",
        [&doc.summary.id],
    )
    .expect("corrupt content type");
    assert!(
        store
            .get_knowledge_document(&alice, &kb.id, &doc.summary.id)
            .is_err()
    );

    // Empty content (bypassing the non-blank CHECK) is rejected on full reads.
    raw.execute(
        "UPDATE knowledge_documents SET content = '' WHERE id = ?1",
        [&doc.summary.id],
    )
    .expect("corrupt empty content");
    assert!(
        store
            .get_knowledge_document(&alice, &kb.id, &doc.summary.id)
            .is_err()
    );

    // Restoring valid data makes the same calls succeed again.
    raw.execute(
        "UPDATE knowledge_documents SET content = 'alpha beta gamma' WHERE id = ?1",
        [&doc.summary.id],
    )
    .expect("restore content");
    let restored = store
        .get_knowledge_document(&alice, &kb.id, &doc.summary.id)
        .expect("get restored")
        .expect("doc exists");
    assert_eq!(restored.content, "alpha beta gamma");
    assert_eq!(
        store
            .search_knowledge_documents(&alice, "alpha", None, 20, 0)
            .expect("search restored")
            .expect("all bases")
            .total,
        1
    );
}
