//! Store-side coverage for the v22 media library: folder hierarchy / conflicts / cycles /
//! cross-owner isolation, normalized tags and filters, move / copy with real bytes, explicit
//! copy conflict policies, cascade delete cleanup, and hashed expiring / revocable shares.
//!
//! Everything uses temporary directories and SQLite files; no network and no production paths.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use chiron_store::{
    MEDIA_MAX_TAGS_PER_ASSET, MediaCopyConflict, MediaError, MediaOwner, MediaQuery, MediaTagMode,
    MediaVault, NewMedia, SCHEMA_VERSION, SqliteStore,
};

static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|elapsed| elapsed.as_nanos())
            .unwrap_or(0);
        let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "chiron-store-media-library-{label}-{}-{nanos}-{seq}",
            std::process::id()
        ));
        std::fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

struct Fixture {
    _dir: TempDir,
    vault: MediaVault,
    media_root: PathBuf,
    db_path: PathBuf,
}

fn fixture(label: &str) -> Fixture {
    let dir = TempDir::new(label);
    let db_path = dir.path.join("store.sqlite3");
    let media_root = dir.path.join("media-root");
    let store = Arc::new(SqliteStore::open(&db_path).expect("open temp store"));
    let vault = MediaVault::open(Arc::clone(&store), &media_root).expect("open media vault");
    Fixture {
        _dir: dir,
        vault,
        media_root,
        db_path,
    }
}

fn alice() -> MediaOwner {
    MediaOwner::new("usr_alice", 1)
}

fn bob() -> MediaOwner {
    MediaOwner::new("usr_bob", 1)
}

fn other_tenant_alice() -> MediaOwner {
    MediaOwner::new("usr_alice", 2)
}

fn upload(vault: &MediaVault, owner: &MediaOwner, filename: &str, text: &[u8]) -> String {
    vault
        .create_media(owner, NewMedia::new(filename, "text/plain", text.to_vec()))
        .expect("create media")
        .id
}

fn blob_files(root: &Path) -> Vec<PathBuf> {
    std::fs::read_dir(root)
        .map(|entries| {
            entries
                .filter_map(Result::ok)
                .filter(|entry| {
                    entry
                        .file_type()
                        .map(|kind| kind.is_file())
                        .unwrap_or(false)
                })
                .map(|entry| entry.path())
                .collect()
        })
        .unwrap_or_default()
}

fn assert_no_temp_entries(root: &Path) {
    let mut leftovers = Vec::new();
    for entry in std::fs::read_dir(root).expect("read media root") {
        let entry = entry.expect("media root entry");
        if entry
            .file_name()
            .to_string_lossy()
            .starts_with(".blob-staging-")
        {
            leftovers.push(entry.file_name());
        }
    }
    assert!(
        leftovers.is_empty(),
        "temporary media entries were not cleaned: {leftovers:?}"
    );
}

/// Deferred foreign-key violation makes SQLite fail at COMMIT, after file staging.
fn install_forced_commit_failure(db_path: &Path) {
    let conn = rusqlite::Connection::open(db_path).expect("open raw db");
    conn.execute_batch(
        "PRAGMA foreign_keys = ON;
         CREATE TABLE media_commit_guard (
             media_id TEXT NOT NULL
                 REFERENCES media_assets (id) DEFERRABLE INITIALLY DEFERRED
         );
         CREATE TRIGGER media_force_commit_failure
         AFTER DELETE ON media_assets
         BEGIN
             INSERT INTO media_commit_guard (media_id)
             VALUES ('media_commit_failure_sentinel');
         END;",
    )
    .expect("install deferred commit failure");
}

fn remove_forced_commit_failure(db_path: &Path) {
    let conn = rusqlite::Connection::open(db_path).expect("open raw db");
    conn.execute_batch(
        "DROP TRIGGER media_force_commit_failure;
         DROP TABLE media_commit_guard;",
    )
    .expect("remove commit failure trigger");
}

#[test]
fn folders_form_a_tenant_scoped_hierarchy_with_conflicts_and_cycles() {
    let fixture = fixture("folders");
    let vault = &fixture.vault;

    let docs = vault
        .create_folder(&alice(), "Docs", None)
        .expect("create root folder");
    assert_eq!(docs.parent_id, None);
    let sub = vault
        .create_folder(&alice(), "Sub", Some(&docs.id))
        .expect("create nested folder");
    assert_eq!(sub.parent_id.as_deref(), Some(docs.id.as_str()));
    vault
        .create_folder(&alice(), "Archive", None)
        .expect("create second root");

    let folders = vault.list_folders(&alice()).expect("list folders");
    assert_eq!(folders.len(), 3);
    assert!(
        folders
            .iter()
            .all(|folder| folder.name != "docs" || folder.id != docs.id)
    );

    // Same parent, same name (case-insensitive) → conflict; same name at another level is fine.
    assert!(matches!(
        vault.create_folder(&alice(), "docs", None),
        Err(MediaError::Conflict(_))
    ));
    assert!(matches!(
        vault.create_folder(&alice(), "SUB", Some(&docs.id)),
        Err(MediaError::Conflict(_))
    ));
    let root_sub = vault
        .create_folder(&alice(), "Sub", None)
        .expect("same name at root is allowed");
    vault
        .delete_folder(&alice(), &root_sub.id, false)
        .expect("remove the temporary root-level Sub");

    // Bob has his own namespace and cannot see or mutate alice's folders.
    assert!(vault.list_folders(&bob()).expect("bob folders").is_empty());
    let bob_folder = vault
        .create_folder(&bob(), "Docs", None)
        .expect("bob creates his own Docs folder");
    assert!(matches!(
        vault.create_folder(&alice(), "Child", Some(&bob_folder.id)),
        Err(MediaError::NotFound(_))
    ));
    assert!(vault.get_folder(&bob(), &docs.id).expect("get").is_none());
    assert!(matches!(
        vault.update_folder(&bob(), &docs.id, Some("Hijacked"), None),
        Err(MediaError::NotFound(_))
    ));
    assert!(matches!(
        vault.delete_folder(&bob(), &docs.id, false),
        Err(MediaError::NotFound(_))
    ));

    // Cross-tenant isolation is by tenant_id too.
    assert!(
        vault
            .list_folders(&other_tenant_alice())
            .expect("tenant 2 folders")
            .is_empty()
    );
    assert!(matches!(
        vault.create_folder(&other_tenant_alice(), "Tenant2", Some(&docs.id)),
        Err(MediaError::NotFound(_))
    ));

    // Cannot move a folder into itself or one of its descendants.
    assert!(matches!(
        vault.update_folder(&alice(), &docs.id, None, Some(Some(&docs.id))),
        Err(MediaError::Invalid(_))
    ));
    assert!(matches!(
        vault.update_folder(&alice(), &docs.id, None, Some(Some(&sub.id))),
        Err(MediaError::Invalid(_))
    ));
    assert!(matches!(
        vault.update_folder(&alice(), &docs.id, None, Some(Some("folder_missing"))),
        Err(MediaError::NotFound(_))
    ));

    // Rename + move to root; a sibling with the same name conflicts.
    let renamed = vault
        .update_folder(&alice(), &docs.id, Some("Documents"), None)
        .expect("rename folder");
    assert_eq!(renamed.name, "Documents");
    assert_eq!(renamed.parent_id, None);
    let moved = vault
        .update_folder(&alice(), &sub.id, None, Some(None))
        .expect("move child to root");
    assert_eq!(moved.parent_id, None);
    assert!(matches!(
        vault.update_folder(&alice(), &sub.id, Some("documents"), None),
        Err(MediaError::Conflict(_))
    ));

    // Move the child back under Documents so the parent is non-empty.
    vault
        .update_folder(&alice(), &sub.id, None, Some(Some(&docs.id)))
        .expect("move child back");

    // Non-empty folder cannot be deleted without an explicit cascade.
    assert!(matches!(
        vault.delete_folder(&alice(), &docs.id, false),
        Err(MediaError::Conflict(_))
    ));
    vault
        .delete_folder(&alice(), &docs.id, false)
        .expect_err("folder with children is not empty");
    assert!(vault.get_folder(&alice(), &docs.id).unwrap().is_some());

    // Delete leaf-first.
    assert_eq!(
        vault
            .delete_folder(&alice(), &sub.id, false)
            .expect("delete empty leaf"),
        0
    );
    vault
        .delete_folder(&alice(), &docs.id, false)
        .expect("delete now-empty parent");
    let remaining = vault.list_folders(&alice()).expect("remaining folders");
    assert_eq!(remaining.len(), 1, "only Archive remains");
}

#[test]
fn tags_are_normalized_isolated_and_drive_list_filters() {
    let fixture = fixture("tags");
    let vault = &fixture.vault;

    let work = vault
        .create_tag(&alice(), "  #Work  ")
        .expect("create normalized tag");
    assert_eq!(work.name, "work");
    assert!(matches!(
        vault.create_tag(&alice(), "WORK"),
        Err(MediaError::Conflict(_))
    ));
    assert!(matches!(
        vault.create_tag(&alice(), "   "),
        Err(MediaError::Invalid(_))
    ));
    assert!(matches!(
        vault.create_tag(&alice(), &"x".repeat(33)),
        Err(MediaError::Invalid(_))
    ));
    let urgent = vault
        .create_tag(&alice(), "Urgent")
        .expect("create second tag");

    let first = upload(vault, &alice(), "hello.txt", b"hello");
    let second = upload(vault, &alice(), "notes.txt", b"notes");
    let percent = upload(vault, &alice(), "100%.txt", b"percent");

    // Replace sets exactly the normalized, de-duplicated set.
    let tags = vault
        .set_media_tags(
            &alice(),
            &first,
            &[
                "Work".to_owned(),
                "  #work ".to_owned(),
                "URGENT".to_owned(),
            ],
            MediaTagMode::Replace,
        )
        .expect("replace tags");
    assert_eq!(
        tags.iter().map(|tag| tag.name.as_str()).collect::<Vec<_>>(),
        vec!["urgent", "work"]
    );
    // Add is idempotent for already linked tags; remove only unlinks.
    let tags = vault
        .set_media_tags(&alice(), &first, &["work".to_owned()], MediaTagMode::Add)
        .expect("add existing tag");
    assert_eq!(tags.len(), 2);
    let tags = vault
        .set_media_tags(
            &alice(),
            &first,
            &["urgent".to_owned()],
            MediaTagMode::Remove,
        )
        .expect("remove tag link");
    assert_eq!(
        tags.iter().map(|tag| tag.name.as_str()).collect::<Vec<_>>(),
        vec!["work"]
    );

    // Filter by normalized tag, by type and by literal filename search with pagination.
    let by_tag = vault
        .list_media(&alice(), &MediaQuery::new().with_tag(Some("WORK")))
        .expect("filter by tag");
    assert_eq!(by_tag.total, 1);
    assert_eq!(by_tag.items[0].id, first);
    assert_eq!(
        vault
            .list_media(&alice(), &MediaQuery::new().with_tag(Some("missing")))
            .expect("unknown tag filter")
            .total,
        0
    );
    let by_query = vault
        .list_media(&alice(), &MediaQuery::new().with_query(Some("100%")))
        .expect("literal percent search");
    assert_eq!(by_query.total, 1);
    assert_eq!(by_query.items[0].id, percent);
    assert_eq!(
        vault
            .list_media(&alice(), &MediaQuery::new().with_query(Some("_")))
            .expect("literal underscore search")
            .total,
        0,
        "underscore must not act as a wildcard"
    );
    let page = vault
        .list_media(
            &alice(),
            &MediaQuery::new()
                .with_media_type(Some("text/plain"))
                .with_pagination(2, 1),
        )
        .expect("filtered pagination");
    assert_eq!(page.total, 3);
    assert_eq!(page.items.len(), 2);

    // Tag rows are per owner; bob cannot read or write alice's asset tags.
    let bob_tag = vault
        .create_tag(&bob(), "work")
        .expect("bob has his own tag namespace");
    assert_eq!(bob_tag.name, "work");
    assert_eq!(vault.list_tags(&bob()).expect("bob tags").len(), 1);
    assert!(matches!(
        vault.list_media_tags(&bob(), &first),
        Err(MediaError::NotFound(_))
    ));
    assert!(matches!(
        vault.set_media_tags(&bob(), &first, &["x".to_owned()], MediaTagMode::Add),
        Err(MediaError::NotFound(_))
    ));
    assert!(matches!(vault.delete_tag(&bob(), &work.id), Ok(false)));
    // Tenant isolation too.
    assert!(matches!(
        vault.set_media_tags(
            &other_tenant_alice(),
            &first,
            &["x".to_owned()],
            MediaTagMode::Add
        ),
        Err(MediaError::NotFound(_))
    ));

    // Rename propagates to the asset's tag list; delete removes links.
    let renamed = vault
        .update_tag(&alice(), &work.id, "Priority")
        .expect("rename tag");
    assert_eq!(renamed.name, "priority");
    let tags = vault
        .list_media_tags(&alice(), &first)
        .expect("tags after rename");
    assert_eq!(tags[0].name, "priority");
    assert!(vault.delete_tag(&alice(), &work.id).expect("delete tag"));
    assert!(
        vault
            .list_media_tags(&alice(), &first)
            .expect("tags after delete")
            .is_empty()
    );
    assert!(
        vault
            .list_tags(&alice())
            .expect("tags")
            .iter()
            .all(|tag| tag.name != "priority")
    );
    // A tag that is no longer linked still exists until deleted (urgent was only unlinked).
    assert!(
        vault
            .list_tags(&alice())
            .expect("tags")
            .iter()
            .any(|tag| tag.id == urgent.id)
    );
    assert!(matches!(
        vault.update_tag(&alice(), "tag_missing", "x"),
        Err(MediaError::NotFound(_))
    ));

    // The per-asset tag cap is enforced atomically.
    let too_many: Vec<String> = (0..=MEDIA_MAX_TAGS_PER_ASSET)
        .map(|index| format!("t{index}"))
        .collect();
    assert!(matches!(
        vault.set_media_tags(&alice(), &second, &too_many, MediaTagMode::Replace),
        Err(MediaError::Invalid(_))
    ));
    assert!(
        vault
            .list_media_tags(&alice(), &second)
            .expect("second tags")
            .is_empty(),
        "a rejected replace must not leave partial links"
    );
}

#[test]
fn move_copy_conflict_policies_and_cascade_delete_touch_real_bytes() {
    let fixture = fixture("move-copy");
    let vault = &fixture.vault;
    let folder_a = vault.create_folder(&alice(), "A", None).expect("folder A");
    let folder_b = vault.create_folder(&alice(), "B", None).expect("folder B");
    let source_id = upload(vault, &alice(), "note.txt", b"version one");
    let original = vault
        .read_media_content(&alice(), &source_id)
        .expect("read source")
        .expect("source exists");
    assert_eq!(blob_files(&fixture.media_root).len(), 1);

    // Copy into the same root folder (source is at root): rename policy makes a new id/name.
    let copy_root = vault
        .copy_media(&alice(), &source_id, None, MediaCopyConflict::Rename)
        .expect("copy to root with rename");
    assert_ne!(copy_root.id, source_id);
    assert_eq!(copy_root.filename, "note (1).txt");
    // Copy into B with rename → first copy keeps the original name.
    let copy_b = vault
        .copy_media(
            &alice(),
            &source_id,
            Some(&folder_b.id),
            MediaCopyConflict::Rename,
        )
        .expect("copy into B");
    assert_eq!(copy_b.folder_id.as_deref(), Some(folder_b.id.as_str()));
    assert_eq!(copy_b.filename, "note.txt");
    let copy_b2 = vault
        .copy_media(
            &alice(),
            &source_id,
            Some(&folder_b.id),
            MediaCopyConflict::Rename,
        )
        .expect("second copy into B");
    assert_eq!(copy_b2.filename, "note (1).txt");
    // Real bytes were copied, not linked.
    for copy in [&copy_root, &copy_b, &copy_b2] {
        let content = vault
            .read_media_content(&alice(), &copy.id)
            .expect("read copy")
            .expect("copy exists");
        assert_eq!(content.bytes, b"version one");
        assert_eq!(content.asset.sha256, original.asset.sha256);
    }
    assert_eq!(blob_files(&fixture.media_root).len(), 4);

    // Fail policy: no implicit overwrite and existing assets untouched.
    assert!(matches!(
        vault.copy_media(
            &alice(),
            &source_id,
            Some(&folder_b.id),
            MediaCopyConflict::Fail
        ),
        Err(MediaError::Conflict(_))
    ));
    assert_eq!(blob_files(&fixture.media_root).len(), 4);

    // Overwrite policy: replaces only the same-named asset in the target folder (new id).
    let overwritten = vault
        .copy_media(
            &alice(),
            &source_id,
            Some(&folder_b.id),
            MediaCopyConflict::Overwrite,
        )
        .expect("overwrite in B");
    assert_ne!(overwritten.id, copy_b.id);
    assert_eq!(overwritten.filename, "note.txt");
    assert_eq!(overwritten.folder_id.as_deref(), Some(folder_b.id.as_str()));
    assert!(
        vault
            .get_media(&alice(), &copy_b.id)
            .expect("old B copy lookup")
            .is_none(),
        "overwritten asset row must be removed"
    );
    assert_eq!(
        blob_files(&fixture.media_root).len(),
        4,
        "old blob replaced"
    );
    // The source and B's renamed second copy are untouched.
    assert!(vault.get_media(&alice(), &source_id).unwrap().is_some());
    assert!(vault.get_media(&alice(), &copy_b2.id).unwrap().is_some());

    // Move validates the target folder and leaves bytes alone.
    assert!(matches!(
        vault.move_media(&alice(), &source_id, Some("folder_missing")),
        Err(MediaError::NotFound(_))
    ));
    let moved = vault
        .move_media(&alice(), &source_id, Some(&folder_a.id))
        .expect("move to A");
    assert_eq!(moved.folder_id.as_deref(), Some(folder_a.id.as_str()));
    assert_eq!(blob_files(&fixture.media_root).len(), 4);
    let in_a = vault
        .list_media(&alice(), &MediaQuery::new().with_folder(Some(&folder_a.id)))
        .expect("list A");
    assert_eq!(in_a.total, 1);
    assert_eq!(in_a.items[0].id, source_id);
    let unfiled = vault
        .list_media(&alice(), &MediaQuery::new().with_folder(Some("root")))
        .expect("list unfiled");
    assert_eq!(unfiled.total, 1, "only copy_root stays at root");
    assert_eq!(unfiled.items[0].id, copy_root.id);

    // Bob / tenant 2 cannot copy, move or delete alice's assets even with valid-looking ids.
    assert!(matches!(
        vault.copy_media(
            &bob(),
            &source_id,
            Some(&folder_b.id),
            MediaCopyConflict::Rename
        ),
        Err(MediaError::NotFound(_))
    ));
    assert!(matches!(
        vault.move_media(&bob(), &source_id, Some(&folder_b.id)),
        Err(MediaError::NotFound(_))
    ));
    assert!(matches!(
        vault.copy_media(
            &other_tenant_alice(),
            &source_id,
            Some(&folder_b.id),
            MediaCopyConflict::Rename
        ),
        Err(MediaError::NotFound(_))
    ));

    // Nested folder: cascade delete removes every blob in the subtree, then rows.
    let nested = vault
        .create_folder(&alice(), "Nested", Some(&folder_a.id))
        .expect("nested folder");
    vault
        .move_media(&alice(), &source_id, Some(&nested.id))
        .expect("move into nested folder");
    assert!(matches!(
        vault.delete_folder(&alice(), &folder_a.id, false),
        Err(MediaError::Conflict(_))
    ));
    let deleted = vault
        .delete_folder(&alice(), &folder_a.id, true)
        .expect("cascade delete A");
    assert_eq!(deleted, 1);
    assert!(vault.get_media(&alice(), &source_id).unwrap().is_none());
    assert!(vault.get_folder(&alice(), &folder_a.id).unwrap().is_none());
    assert!(vault.get_folder(&alice(), &nested.id).unwrap().is_none());
    assert_eq!(
        blob_files(&fixture.media_root).len(),
        3,
        "source blob removed"
    );
    let b_assets = vault
        .list_media(&alice(), &MediaQuery::new().with_folder(Some(&folder_b.id)))
        .expect("list B after cascade");
    assert_eq!(b_assets.total, 2, "B's copies are untouched");

    // Deleting individual media still removes its real blob.
    vault
        .delete_media(&alice(), &copy_b2.id)
        .expect("delete copy_b2");
    assert_eq!(blob_files(&fixture.media_root).len(), 2);
}

#[test]
fn shares_store_only_hashes_and_are_expiring_read_only_and_revocable() {
    let fixture = fixture("shares");
    let vault = &fixture.vault;
    let media_id = upload(vault, &alice(), "shared.txt", b"shared content");
    let token_hash = "a".repeat(64);

    // TTL bounds are enforced.
    assert!(matches!(
        vault.create_share(&alice(), &media_id, &token_hash, 0),
        Err(MediaError::Invalid(_))
    ));
    assert!(matches!(
        vault.create_share(&alice(), &media_id, &"zz", 60_000),
        Err(MediaError::Invalid(_))
    ));
    assert!(matches!(
        vault.create_share(&bob(), &media_id, &token_hash, 60_000),
        Err(MediaError::NotFound(_))
    ));

    let share = vault
        .create_share(&alice(), &media_id, &token_hash, 60_000)
        .expect("create share");
    assert_eq!(share.media_id, media_id);
    assert!(share.revoked_at.is_none());
    assert!(share.expires_at > share.created_at);

    // Only the digest is persisted; the plaintext token never appears in the schema.
    let connection = rusqlite::Connection::open(&fixture.db_path).expect("open raw db");
    let stored_hash: String = connection
        .query_row(
            "SELECT token_hash FROM media_shares WHERE id = ?1",
            [&share.id],
            |row| row.get(0),
        )
        .expect("stored hash");
    assert_eq!(stored_hash, token_hash);
    let columns: Vec<String> = {
        let mut stmt = connection
            .prepare("PRAGMA table_info(media_shares)")
            .expect("table_info");
        let rows = stmt
            .query_map([], |row| row.get::<_, String>(1))
            .expect("columns");
        rows.map(|row| row.expect("column")).collect()
    };
    assert!(columns.iter().any(|column| column == "token_hash"));
    assert!(!columns.iter().any(|column| column == "token"));
    drop(connection);

    // Valid digest reads real content; unknown digest is honestly absent.
    let content = vault
        .read_shared_content(&token_hash)
        .expect("read share")
        .expect("valid share");
    assert_eq!(content.asset.id, media_id);
    assert_eq!(content.bytes, b"shared content");
    assert!(
        vault
            .read_shared_content(&"b".repeat(64))
            .expect("unknown share")
            .is_none()
    );

    // Cross-owner listing / revoking never touches alice's share.
    assert!(vault.list_shares(&bob()).expect("bob shares").is_empty());
    assert!(!vault.revoke_share(&bob(), &share.id).expect("bob revoke"));
    assert!(vault.read_shared_content(&token_hash).unwrap().is_some());

    // Share content is read-only: nothing in the read path mutates the media.
    assert_eq!(
        vault.get_media(&alice(), &media_id).unwrap().unwrap().size,
        b"shared content".len() as u64
    );

    // Expiry: back-date expires_at to just after creation; reads now return None.
    std::thread::sleep(Duration::from_millis(5));
    let connection = rusqlite::Connection::open(&fixture.db_path).expect("open raw db");
    connection
        .execute(
            "UPDATE media_shares SET expires_at = created_at + 1 WHERE id = ?1",
            [&share.id],
        )
        .expect("expire share");
    drop(connection);
    assert!(
        vault
            .read_shared_content(&token_hash)
            .expect("expired share read")
            .is_none()
    );

    // Revocation is idempotent and visible in the owner's list.
    let second = vault
        .create_share(&alice(), &media_id, &"c".repeat(64), 60_000)
        .expect("second share");
    assert!(vault.revoke_share(&alice(), &second.id).expect("revoke"));
    assert!(
        vault
            .revoke_share(&alice(), &second.id)
            .expect("idempotent revoke")
    );
    assert!(
        vault
            .read_shared_content(&"c".repeat(64))
            .expect("revoked read")
            .is_none()
    );
    let shares = vault.list_shares(&alice()).expect("list shares");
    assert_eq!(shares.len(), 2);
    let revoked = shares
        .iter()
        .find(|candidate| candidate.id == second.id)
        .expect("revoked share listed");
    assert!(revoked.revoked_at.is_some());

    // Deleting the media cascades its share rows and invalidates the digest.
    assert!(
        vault
            .delete_media(&alice(), &media_id)
            .expect("delete media")
    );
    assert!(
        vault
            .read_shared_content(&"c".repeat(64))
            .expect("share after delete")
            .is_none()
    );
    let connection = rusqlite::Connection::open(&fixture.db_path).expect("open raw db");
    let remaining: i64 = connection
        .query_row("SELECT COUNT(*) FROM media_shares", [], |row| row.get(0))
        .expect("count shares");
    drop(connection);
    assert_eq!(remaining, 0, "media deletion cascades shares");
}

#[test]
fn schema_version_is_v23_and_media_upload_can_target_a_folder() {
    assert_eq!(SCHEMA_VERSION, 23);
    let fixture = fixture("upload-folder");
    let vault = &fixture.vault;
    let folder = vault
        .create_folder(&alice(), "Inbox", None)
        .expect("folder");
    let asset = vault
        .create_media(
            &alice(),
            NewMedia::new("inbox.txt", "text/plain", b"inbox".to_vec())
                .with_folder(Some(&folder.id)),
        )
        .expect("create into folder");
    assert_eq!(asset.folder_id.as_deref(), Some(folder.id.as_str()));
    assert!(matches!(
        vault.create_media(
            &alice(),
            NewMedia::new("x.txt", "text/plain", b"x".to_vec()).with_folder(Some("folder_missing"))
        ),
        Err(MediaError::NotFound(_))
    ));
    // Bogus folder ids from another user are 404 (NotFound), never silently root.
    assert!(matches!(
        vault.create_media(
            &bob(),
            NewMedia::new("x.txt", "text/plain", b"x".to_vec()).with_folder(Some(&folder.id))
        ),
        Err(MediaError::NotFound(_))
    ));
    // No orphan blob was left behind by the rejected uploads.
    assert_eq!(blob_files(&fixture.media_root).len(), 1);
}

#[test]
fn copy_and_move_fail_closed_when_the_source_blob_is_missing() {
    let fixture = fixture("missing-blob");
    let vault = &fixture.vault;
    let folder = vault.create_folder(&alice(), "A", None).expect("folder");
    let id = upload(vault, &alice(), "gone.txt", b"gone");
    let blob = blob_files(&fixture.media_root)
        .into_iter()
        .next()
        .expect("one blob");
    std::fs::remove_file(&blob).expect("remove blob");

    // Metadata still exists, but move / copy refuse to pretend the bytes are there.
    assert!(vault.get_media(&alice(), &id).unwrap().is_some());
    assert!(matches!(
        vault.copy_media(&alice(), &id, Some(&folder.id), MediaCopyConflict::Rename),
        Err(MediaError::Storage(_))
    ));
    assert!(matches!(
        vault.move_media(&alice(), &id, Some(&folder.id)),
        Err(MediaError::Storage(_))
    ));
    let asset = vault.get_media(&alice(), &id).unwrap().unwrap();
    assert!(
        asset.folder_id.is_none(),
        "failed move must not change folder"
    );
    assert_eq!(blob_files(&fixture.media_root).len(), 0);
    // Deleting the damaged row still cleans the database row.
    assert!(vault.delete_media(&alice(), &id).expect("delete row"));
    assert!(vault.get_media(&alice(), &id).unwrap().is_none());
}

#[test]
fn copy_overwrite_restores_the_old_blob_on_commit_failure_and_deletes_it_on_success() {
    let fixture = fixture("copy-overwrite-rollback");
    let vault = &fixture.vault;
    let folder = vault
        .create_folder(&alice(), "A", None)
        .expect("create target folder");
    let source_id = upload(vault, &alice(), "note.txt", b"new version");
    let old = vault
        .create_media(
            &alice(),
            NewMedia::new("note.txt", "text/plain", b"old version".to_vec())
                .with_folder(Some(&folder.id)),
        )
        .expect("old target");
    let old_blob = vault.root().join(old.storage_key());
    assert_eq!(
        std::fs::read(&old_blob).expect("old blob before copy"),
        b"old version"
    );
    assert_eq!(blob_files(&fixture.media_root).len(), 2);

    install_forced_commit_failure(&fixture.db_path);
    let error = vault
        .copy_media(
            &alice(),
            &source_id,
            Some(&folder.id),
            MediaCopyConflict::Overwrite,
        )
        .expect_err("deferred commit failure");
    assert!(matches!(&error, MediaError::Database(_)), "{error:?}");

    // The failed transaction left the old row and bytes readable, and removed the new copy.
    assert_eq!(
        vault
            .get_media(&alice(), &old.id)
            .expect("old row lookup")
            .expect("old row remains")
            .storage_key(),
        old.storage_key()
    );
    assert_eq!(
        std::fs::read(&old_blob).expect("old blob restored"),
        b"old version"
    );
    assert_eq!(
        vault
            .read_media_content(&alice(), &old.id)
            .expect("read restored target")
            .expect("old target exists")
            .bytes,
        b"old version"
    );
    assert_eq!(
        vault
            .read_media_content(&alice(), &source_id)
            .expect("read source")
            .expect("source exists")
            .bytes,
        b"new version"
    );
    assert_eq!(blob_files(&fixture.media_root).len(), 2);
    assert_no_temp_entries(&fixture.media_root);
    assert_eq!(
        vault
            .list_media(&alice(), &MediaQuery::new().with_folder(Some(&folder.id)))
            .expect("list target folder")
            .total,
        1,
        "failed copy must not insert a second row"
    );

    remove_forced_commit_failure(&fixture.db_path);
    let overwritten = vault
        .copy_media(
            &alice(),
            &source_id,
            Some(&folder.id),
            MediaCopyConflict::Overwrite,
        )
        .expect("retry overwrite");
    assert_ne!(overwritten.id, old.id);
    assert_eq!(overwritten.filename, "note.txt");
    assert!(
        vault
            .get_media(&alice(), &old.id)
            .expect("old lookup")
            .is_none()
    );
    assert!(!old_blob.exists(), "old blob must be deleted after commit");
    assert_eq!(
        std::fs::read(vault.root().join(overwritten.storage_key())).expect("new blob"),
        b"new version"
    );
    assert_eq!(blob_files(&fixture.media_root).len(), 2);
    assert_no_temp_entries(&fixture.media_root);
}

#[test]
fn cascade_commit_failure_restores_all_blobs_and_success_cleans_them() {
    let fixture = fixture("cascade-rollback");
    let vault = &fixture.vault;
    let folder_a = vault.create_folder(&alice(), "A", None).expect("create A");
    let nested = vault
        .create_folder(&alice(), "Nested", Some(&folder_a.id))
        .expect("create nested folder");
    let first = vault
        .create_media(
            &alice(),
            NewMedia::new("first.txt", "text/plain", b"first".to_vec())
                .with_folder(Some(&folder_a.id)),
        )
        .expect("first asset");
    let second = vault
        .create_media(
            &alice(),
            NewMedia::new("second.txt", "text/plain", b"second".to_vec())
                .with_folder(Some(&nested.id)),
        )
        .expect("second asset");
    let outside = upload(vault, &alice(), "keep.txt", b"keep");
    let first_blob = vault.root().join(first.storage_key());
    let second_blob = vault.root().join(second.storage_key());
    assert_eq!(blob_files(&fixture.media_root).len(), 3);

    install_forced_commit_failure(&fixture.db_path);
    let error = vault
        .delete_folder(&alice(), &folder_a.id, true)
        .expect_err("deferred commit failure");
    assert!(matches!(&error, MediaError::Database(_)), "{error:?}");

    for (id, path, expected) in [
        (first.id.as_str(), first_blob.as_path(), &b"first"[..]),
        (second.id.as_str(), second_blob.as_path(), &b"second"[..]),
    ] {
        assert!(
            vault
                .get_media(&alice(), id)
                .expect("old row lookup")
                .is_some(),
            "cascade failure must roll back the media row"
        );
        assert_eq!(std::fs::read(path).expect("staged blob restored"), expected);
        assert_eq!(
            vault
                .read_media_content(&alice(), id)
                .expect("read restored media")
                .expect("restored media exists")
                .bytes,
            expected
        );
    }
    assert!(
        vault
            .get_folder(&alice(), &folder_a.id)
            .expect("get A")
            .is_some()
    );
    assert!(
        vault
            .get_folder(&alice(), &nested.id)
            .expect("get nested")
            .is_some()
    );
    assert_eq!(blob_files(&fixture.media_root).len(), 3);
    assert_no_temp_entries(&fixture.media_root);
    assert_eq!(
        vault
            .read_media_content(&alice(), &outside)
            .expect("read outside asset")
            .expect("outside asset exists")
            .bytes,
        b"keep"
    );

    remove_forced_commit_failure(&fixture.db_path);
    assert_eq!(
        vault
            .delete_folder(&alice(), &folder_a.id, true)
            .expect("cascade succeeds"),
        2
    );
    assert!(
        vault
            .get_media(&alice(), &first.id)
            .expect("first lookup")
            .is_none()
    );
    assert!(
        vault
            .get_media(&alice(), &second.id)
            .expect("second lookup")
            .is_none()
    );
    assert!(
        vault
            .get_folder(&alice(), &folder_a.id)
            .expect("A lookup")
            .is_none()
    );
    assert!(
        vault
            .get_folder(&alice(), &nested.id)
            .expect("nested lookup")
            .is_none()
    );
    assert!(!first_blob.exists());
    assert!(!second_blob.exists());
    assert_eq!(blob_files(&fixture.media_root).len(), 1);
    assert_no_temp_entries(&fixture.media_root);
    assert_eq!(
        vault
            .read_media_content(&alice(), &outside)
            .expect("read surviving asset")
            .expect("outside asset survives")
            .bytes,
        b"keep"
    );
}

#[test]
fn single_delete_restores_the_blob_when_commit_fails() {
    let fixture = fixture("single-delete-rollback");
    let vault = &fixture.vault;
    let id = upload(vault, &alice(), "only.txt", b"only bytes");
    let asset = vault
        .get_media(&alice(), &id)
        .expect("lookup")
        .expect("asset exists");
    let blob = vault.root().join(asset.storage_key());

    install_forced_commit_failure(&fixture.db_path);
    let error = vault
        .delete_media(&alice(), &id)
        .expect_err("deferred commit failure");
    assert!(matches!(&error, MediaError::Database(_)), "{error:?}");
    assert!(
        vault
            .get_media(&alice(), &id)
            .expect("row lookup")
            .is_some()
    );
    assert_eq!(std::fs::read(&blob).expect("blob restored"), b"only bytes");
    assert_eq!(
        vault
            .read_media_content(&alice(), &id)
            .expect("read restored media")
            .expect("restored media exists")
            .bytes,
        b"only bytes"
    );
    assert_eq!(blob_files(&fixture.media_root).len(), 1);
    assert_no_temp_entries(&fixture.media_root);

    remove_forced_commit_failure(&fixture.db_path);
    assert!(vault.delete_media(&alice(), &id).expect("retry delete"));
    assert!(
        vault
            .get_media(&alice(), &id)
            .expect("row lookup")
            .is_none()
    );
    assert!(!blob.exists());
    assert_eq!(blob_files(&fixture.media_root).len(), 0);
    assert_no_temp_entries(&fixture.media_root);
}

#[test]
fn non_regular_blobs_fail_closed_without_touching_other_assets() {
    let fixture = fixture("non-regular-blob");
    let vault = &fixture.vault;
    let folder = vault
        .create_folder(&alice(), "A", None)
        .expect("create folder");
    let bad = vault
        .create_media(
            &alice(),
            NewMedia::new("note.txt", "text/plain", b"old target".to_vec())
                .with_folder(Some(&folder.id)),
        )
        .expect("target asset");
    let source = upload(vault, &alice(), "note.txt", b"new source");
    let keep = upload(vault, &alice(), "keep.txt", b"keep");
    let bad_blob = vault.root().join(bad.storage_key());
    std::fs::remove_file(&bad_blob).expect("remove target blob");
    std::fs::create_dir(&bad_blob).expect("replace blob with directory");
    assert_eq!(blob_files(&fixture.media_root).len(), 2);

    let error = vault
        .delete_media(&alice(), &bad.id)
        .expect_err("directory blob must fail deletion");
    assert!(matches!(&error, MediaError::Storage(_)), "{error:?}");
    assert!(bad_blob.is_dir(), "non-regular path must be untouched");
    assert!(
        vault
            .get_media(&alice(), &bad.id)
            .expect("row lookup")
            .is_some()
    );

    let error = vault
        .delete_folder(&alice(), &folder.id, true)
        .expect_err("directory blob must fail cascade");
    assert!(matches!(&error, MediaError::Storage(_)), "{error:?}");
    assert!(
        vault
            .get_folder(&alice(), &folder.id)
            .expect("folder lookup")
            .is_some()
    );
    assert!(
        vault
            .get_media(&alice(), &bad.id)
            .expect("row lookup")
            .is_some()
    );
    assert!(bad_blob.is_dir(), "cascade must not remove the directory");

    let error = vault
        .copy_media(
            &alice(),
            &source,
            Some(&folder.id),
            MediaCopyConflict::Overwrite,
        )
        .expect_err("directory blob must fail overwrite");
    assert!(matches!(&error, MediaError::Storage(_)), "{error:?}");
    assert!(
        vault
            .get_media(&alice(), &bad.id)
            .expect("row lookup")
            .is_some()
    );
    assert!(
        vault
            .get_media(&alice(), &source)
            .expect("row lookup")
            .is_some()
    );
    assert!(bad_blob.is_dir(), "overwrite must not remove the directory");
    assert_eq!(blob_files(&fixture.media_root).len(), 2);
    assert_no_temp_entries(&fixture.media_root);
    for (id, expected) in [
        (source.as_str(), &b"new source"[..]),
        (keep.as_str(), &b"keep"[..]),
    ] {
        assert_eq!(
            vault
                .read_media_content(&alice(), id)
                .expect("read unrelated asset")
                .expect("unrelated asset exists")
                .bytes,
            expected
        );
    }
}
