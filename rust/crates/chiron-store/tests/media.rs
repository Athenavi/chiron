//! Store-side media coverage: v12 migration / upgrade / rollback, per-user + per-tenant
//! isolation, real file bytes in a temporary media root, validation & sniffing, read-time
//! integrity checks, fail-closed corrupt rows, and recoverable staged delete semantics.
//!
//! Everything runs in local temporary directories and temporary SQLite files; no network,
//! no production data or paths.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use chiron_store::{
    MEDIA_ALLOWED_TYPES, MEDIA_DEFAULT_PAGE_LIMIT, MEDIA_MAX_BYTES, MEDIA_MAX_FILENAME_CHARS,
    MEDIA_PAGE_MAX_LIMIT, MediaError, MediaOwner, MediaQuery, MediaVault, NewMedia, SCHEMA_VERSION,
    SqliteStore,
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
            "chiron-store-media-{label}-{}-{nanos}-{seq}",
            std::process::id()
        ));
        std::fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }

    fn db_path(&self) -> PathBuf {
        self.path.join("store.sqlite3")
    }

    fn media_root(&self) -> PathBuf {
        self.path.join("media-root")
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

fn tiny_png() -> Vec<u8> {
    let mut bytes = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
    bytes.extend_from_slice(&[0, 0, 0, 13]);
    bytes.extend_from_slice(b"IHDR");
    bytes.extend_from_slice(&[0, 0, 0, 1, 0, 0, 0, 1, 8, 2, 0, 0, 0]);
    bytes.extend_from_slice(&[0, 0, 0, 0]);
    bytes.extend_from_slice(&[0, 0, 0, 0]);
    bytes.extend_from_slice(b"IEND");
    bytes.extend_from_slice(&[0xAE, 0x42, 0x60, 0x82]);
    bytes
}

fn tiny_jpeg() -> Vec<u8> {
    let mut bytes = vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10];
    bytes.extend_from_slice(b"JFIF\0");
    bytes.extend_from_slice(&[1, 1, 0, 0, 1, 0, 1, 0, 0]);
    bytes.extend_from_slice(&[0xFF, 0xD9]);
    bytes
}

fn tiny_webp() -> Vec<u8> {
    let mut bytes = Vec::new();
    bytes.extend_from_slice(b"RIFF");
    bytes.extend_from_slice(&22u32.to_le_bytes());
    bytes.extend_from_slice(b"WEBP");
    bytes.extend_from_slice(b"VP8X");
    bytes.extend_from_slice(&10u32.to_le_bytes());
    bytes.extend_from_slice(&[0; 10]);
    bytes
}

fn tiny_gif() -> Vec<u8> {
    let mut bytes = b"GIF89a".to_vec();
    bytes.extend_from_slice(&[1, 0, 1, 0, 0x80, 0, 0]);
    bytes.push(0x3B);
    bytes
}

struct Fixture {
    _dir: TempDir,
    store: Arc<SqliteStore>,
    vault: MediaVault,
    db_path: PathBuf,
}

fn fixture(label: &str) -> Fixture {
    let dir = TempDir::new(label);
    let db_path = dir.db_path();
    let store = Arc::new(SqliteStore::open(&db_path).expect("open temp store"));
    let vault = MediaVault::open(Arc::clone(&store), dir.media_root()).expect("open media vault");
    Fixture {
        _dir: dir,
        store,
        vault,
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

fn count_files(root: &Path) -> usize {
    std::fs::read_dir(root)
        .expect("read media root")
        .filter_map(Result::ok)
        .filter(|entry| {
            entry
                .file_type()
                .map(|kind| kind.is_file())
                .unwrap_or(false)
        })
        .count()
}

fn list_all(vault: &MediaVault, owner: &MediaOwner) -> chiron_store::MediaPage {
    vault
        .list_media(
            owner,
            &MediaQuery::new().with_pagination(MEDIA_PAGE_MAX_LIMIT, 0),
        )
        .expect("list media")
}

#[test]
fn schema_v12_upgrades_a_v11_database_idempotently_without_losing_data() {
    const {
        assert!(
            SCHEMA_VERSION >= 12,
            "this test requires the v12 media migration to be present"
        );
    }
    let dir = TempDir::new("migrate");
    let db_path = dir.db_path();
    {
        let conn = rusqlite::Connection::open(&db_path).expect("open raw v11 db");
        conn.execute_batch(include_str!("../src/schema.sql"))
            .expect("v1 schema");
        conn.execute_batch(include_str!("../src/schema_v2.sql"))
            .expect("v2 schema");
        // v3/v4 add ownership columns that later migrations' triggers depend on.
        conn.execute_batch(
            "ALTER TABLE users ADD COLUMN name TEXT NOT NULL DEFAULT '';
             ALTER TABLE users ADD COLUMN nickname TEXT NOT NULL DEFAULT '';
             ALTER TABLE users ADD COLUMN role TEXT NOT NULL DEFAULT 'member';
             ALTER TABLE users ADD COLUMN tenant_id INTEGER NOT NULL DEFAULT 1;
             ALTER TABLE users ADD COLUMN must_change_password INTEGER NOT NULL DEFAULT 0;
             ALTER TABLE sessions ADD COLUMN owner_id TEXT;
             ALTER TABLE sessions ADD COLUMN tenant_id INTEGER;",
        )
        .expect("v3/v4 ownership columns");
        // A real v11 database already contains every table introduced by v5..v10
        // (notably `memories`, which the later v23 migration rebuilds).
        for (version, script) in [
            (5, include_str!("../src/schema_v5.sql")),
            (6, include_str!("../src/schema_v6.sql")),
            (7, include_str!("../src/schema_v7.sql")),
            (8, include_str!("../src/schema_v8.sql")),
            (9, include_str!("../src/schema_v9.sql")),
            (10, include_str!("../src/schema_v10.sql")),
        ] {
            conn.execute_batch(script)
                .unwrap_or_else(|error| panic!("v{version} schema: {error}"));
        }
        conn.execute_batch(include_str!("../src/schema_v11.sql"))
            .expect("v11 schema");
        conn.execute_batch("PRAGMA user_version = 11;")
            .expect("mark v11");
        conn.execute(
            "INSERT INTO users (id, email, username, password_hash, created_at, updated_at)
             VALUES ('usr_old', 'old@example.com', '', 'hash', 1, 1)",
            [],
        )
        .expect("old user");
        conn.execute(
            "INSERT INTO settings (\"key\", value, updated_at) VALUES ('old-key', '\"old-value\"', 1)",
            [],
        )
        .expect("old setting");
        conn.execute(
            "INSERT INTO audit_events
                 (id, tenant_id, actor_user_id, action, target_type, target_id, details, created_at)
             VALUES ('audit_old', 1, 'usr_old', 'login', 'user', '', '{}', 1)",
            [],
        )
        .expect("old audit row");
    }

    let store = SqliteStore::open(&db_path).expect("open v11 db: applies v12 and later");
    assert_eq!(
        store.migrate().expect("migrate is idempotent"),
        SCHEMA_VERSION
    );

    {
        let conn = rusqlite::Connection::open(&db_path).expect("reopen raw db");
        let version: i64 = conn
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .expect("version");
        assert_eq!(version, i64::from(SCHEMA_VERSION));
        let media_table: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master
                 WHERE type = 'table' AND name = 'media_assets'",
                [],
                |row| row.get(0),
            )
            .expect("media table");
        assert_eq!(media_table, 1);
        let index_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master
                 WHERE type = 'index' AND tbl_name = 'media_assets' AND name LIKE 'idx_media_assets_%'",
                [],
                |row| row.get(0),
            )
            .expect("media indexes");
        assert_eq!(index_count, 2);

        let email: String = conn
            .query_row("SELECT email FROM users WHERE id = 'usr_old'", [], |row| {
                row.get(0)
            })
            .expect("old user survives");
        assert_eq!(email, "old@example.com");
        let setting: String = conn
            .query_row(
                "SELECT value FROM settings WHERE \"key\" = 'old-key'",
                [],
                |row| row.get(0),
            )
            .expect("old setting survives");
        assert_eq!(setting, "\"old-value\"");
        let audits: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM audit_events WHERE id = 'audit_old'",
                [],
                |row| row.get(0),
            )
            .expect("audit row survives");
        assert_eq!(audits, 1);
    }

    drop(store);
    let reopened = SqliteStore::open(&db_path).expect("second open is idempotent");
    assert_eq!(reopened.migrate().expect("second migrate"), SCHEMA_VERSION);
}

#[test]
fn failed_v12_migration_rolls_back_the_version_and_keeps_the_conflicting_table() {
    let dir = TempDir::new("rollback");
    let db_path = dir.db_path();
    {
        let conn = rusqlite::Connection::open(&db_path).expect("open raw v11 db");
        conn.execute_batch(include_str!("../src/schema.sql"))
            .expect("v1 schema");
        conn.execute_batch(include_str!("../src/schema_v2.sql"))
            .expect("v2 schema");
        conn.execute_batch("PRAGMA user_version = 11;")
            .expect("mark v11");
        // 同名但缺列的表会让 v12 的索引创建失败：整个事务必须回滚，不能留下半成品版本。
        conn.execute_batch("CREATE TABLE media_assets (x TEXT);")
            .expect("conflicting table");
    }

    assert!(SqliteStore::open(&db_path).is_err(), "v12 script must fail");

    let conn = rusqlite::Connection::open(&db_path).expect("reopen raw db");
    let version: i64 = conn
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .expect("version");
    assert_eq!(
        version, 11,
        "failed migration must not advance user_version"
    );
    let columns: Vec<String> = {
        let mut stmt = conn
            .prepare("PRAGMA table_info(media_assets)")
            .expect("table info");
        stmt.query_map([], |row| row.get::<_, String>(1))
            .expect("columns")
            .collect::<Result<Vec<_>, _>>()
            .expect("collect")
    };
    assert_eq!(columns, vec!["x".to_owned()], "conflicting table untouched");
}

#[test]
fn create_list_get_and_filter_are_isolated_per_user_and_tenant() {
    let fixture = fixture("crud");
    let vault = &fixture.vault;

    let created = vault
        .create_media(
            &alice(),
            NewMedia::new(
                "  notes.txt  ",
                "text/plain",
                "hello 媒体".as_bytes().to_vec(),
            ),
        )
        .expect("create text asset");
    assert!(created.id.starts_with("media_"));
    assert_eq!(created.filename, "notes.txt", "filename is trimmed");
    assert_eq!(created.media_type, "text/plain");
    assert_eq!(created.size, "hello 媒体".len() as u64);
    assert_eq!(
        created.sha256,
        "20957d098a89bd5aa571e3eb6fd33c71cada967603afe8e5870dbdf3a459c8aa".to_owned(),
        "sha must be a real 64-char digest"
    );
    assert!(created.storage_key().starts_with("blob_"));
    assert!(created.created_at >= 0);
    let blob = vault.root().join(created.storage_key());
    assert_eq!(
        std::fs::read(&blob).expect("blob exists"),
        "hello 媒体".as_bytes()
    );
    assert_eq!(count_files(vault.root()), 1);

    // Never expose the server storage key in the public JSON shape.
    let json = serde_json::to_value(&created).expect("serialize asset");
    assert!(json.get("storageKey").is_none(), "{json}");
    assert_eq!(json["mediaType"], "text/plain");
    assert_eq!(json["filename"], "notes.txt");

    // Same tenant, other user / same user id, other tenant: invisible everywhere.
    assert!(
        vault
            .get_media(&bob(), &created.id)
            .expect("bob get")
            .is_none()
    );
    assert!(
        vault
            .get_media(&other_tenant_alice(), &created.id)
            .expect("other tenant get")
            .is_none()
    );
    assert_eq!(list_all(vault, &bob()).total, 0);
    assert_eq!(list_all(vault, &other_tenant_alice()).total, 0);
    assert!(
        vault
            .read_media_content(&bob(), &created.id)
            .expect("bob content")
            .is_none()
    );
    assert!(!vault.delete_media(&bob(), &created.id).expect("bob delete"));
    assert!(
        !vault
            .delete_media(&other_tenant_alice(), &created.id)
            .expect("other tenant delete")
    );
    assert!(blob.exists(), "cross-user delete must not touch the file");
    assert!(
        vault
            .get_media(&alice(), &created.id)
            .expect("alice get")
            .is_some()
    );

    // Real type filter, pagination and totals.
    let png = vault
        .create_media(
            &alice(),
            NewMedia::new("pixel.png", "image/png", tiny_png()),
        )
        .expect("create png");
    let second = vault
        .create_media(
            &alice(),
            NewMedia::new("notes2.txt", "text/plain", b"second".to_vec()),
        )
        .expect("create second text");
    assert_eq!(count_files(vault.root()), 3);

    let all = list_all(vault, &alice());
    assert_eq!(all.total, 3);
    assert_eq!(all.items.len(), 3);
    assert_eq!(all.limit, MEDIA_PAGE_MAX_LIMIT);
    assert_eq!(all.offset, 0);
    let ids: Vec<_> = all.items.iter().map(|item| item.id.clone()).collect();
    assert!(ids.contains(&created.id) && ids.contains(&png.id) && ids.contains(&second.id));

    let texts = vault
        .list_media(
            &alice(),
            &MediaQuery::new().with_media_type(Some("text/plain")),
        )
        .expect("text filter");
    assert_eq!(texts.total, 2);
    assert!(
        texts
            .items
            .iter()
            .all(|item| item.media_type == "text/plain")
    );
    let pngs = vault
        .list_media(
            &alice(),
            &MediaQuery::new().with_media_type(Some("image/png")),
        )
        .expect("png filter");
    assert_eq!(pngs.total, 1);
    assert_eq!(pngs.items[0].id, png.id);
    assert_eq!(
        vault
            .list_media(
                &alice(),
                &MediaQuery::new().with_media_type(Some("image/gif"))
            )
            .expect("gif filter")
            .total,
        0
    );

    let page = vault
        .list_media(&alice(), &MediaQuery::new().with_pagination(1, 1))
        .expect("page");
    assert_eq!(page.total, 3);
    assert_eq!(page.items.len(), 1);
    assert_eq!(page.limit, 1);
    assert_eq!(page.offset, 1);
    assert!(page.has_more());

    let tail = vault
        .list_media(&alice(), &MediaQuery::new().with_pagination(1, 2))
        .expect("tail page");
    assert_eq!(tail.items.len(), 1);
    assert!(!tail.has_more());

    // Filters / limits are validated, never silently ignored.
    assert!(matches!(
        vault.list_media(
            &alice(),
            &MediaQuery::new().with_media_type(Some("image/svg+xml"))
        ),
        Err(MediaError::Invalid(_))
    ));
    assert!(matches!(
        vault.list_media(&alice(), &MediaQuery::new().with_pagination(0, 0)),
        Err(MediaError::Invalid(_))
    ));
    assert!(matches!(
        vault.list_media(
            &alice(),
            &MediaQuery::new().with_pagination(MEDIA_PAGE_MAX_LIMIT + 1, 0)
        ),
        Err(MediaError::Invalid(_))
    ));
    assert!(matches!(
        vault.get_media(&MediaOwner::new("", 1), &created.id),
        Err(MediaError::Invalid(_))
    ));
    assert!(matches!(
        vault.get_media(&MediaOwner::new("usr_alice", 0), &created.id),
        Err(MediaError::Invalid(_))
    ));
    assert!(matches!(
        vault.list_media(&alice(), &MediaQuery::default()),
        Ok(page) if page.limit == MEDIA_DEFAULT_PAGE_LIMIT && page.total == 3
    ));
}

#[test]
fn invalid_inputs_and_disguised_types_are_rejected_without_leaving_files() {
    let fixture = fixture("validation");
    let vault = &fixture.vault;
    let owner = alice();

    let bad_names = [
        "".to_owned(),
        "   ".to_owned(),
        "dir/file.txt".to_owned(),
        "dir\\file.txt".to_owned(),
        "bad\0name".to_owned(),
        "bad\nname".to_owned(),
        "a".repeat(MEDIA_MAX_FILENAME_CHARS + 1),
    ];
    for filename in bad_names {
        assert!(
            matches!(
                vault.create_media(&owner, NewMedia::new(filename, "text/plain", b"x".to_vec())),
                Err(MediaError::Invalid(_))
            ),
            "filename must be rejected"
        );
    }

    for media_type in [
        "image/svg+xml",
        "text/html",
        "application/javascript",
        "text/javascript",
        "image/bmp",
        "TEXT/PLAIN",
        "",
    ] {
        assert!(
            matches!(
                vault.create_media(&owner, NewMedia::new("x", media_type, b"x".to_vec())),
                Err(MediaError::Invalid(_))
            ),
            "type {media_type} must be rejected"
        );
    }

    assert!(matches!(
        vault.create_media(&owner, NewMedia::new("x.txt", "text/plain", Vec::new())),
        Err(MediaError::Invalid(_))
    ));
    assert!(matches!(
        vault.create_media(
            &owner,
            NewMedia::new("big.txt", "text/plain", vec![b'a'; MEDIA_MAX_BYTES + 1])
        ),
        Err(MediaError::TooLarge { limit }) if limit == MEDIA_MAX_BYTES
    ));

    // Declared type must match the real magic bytes / encoding.
    assert!(matches!(
        vault.create_media(
            &owner,
            NewMedia::new("fake.png", "image/png", b"plain text".to_vec())
        ),
        Err(MediaError::Invalid(_))
    ));
    assert!(matches!(
        vault.create_media(&owner, NewMedia::new("fake.jpg", "image/jpeg", tiny_png())),
        Err(MediaError::Invalid(_))
    ));
    assert!(matches!(
        vault.create_media(&owner, NewMedia::new("fake.webp", "image/webp", tiny_gif())),
        Err(MediaError::Invalid(_))
    ));
    assert!(matches!(
        vault.create_media(&owner, NewMedia::new("fake.gif", "image/gif", tiny_jpeg())),
        Err(MediaError::Invalid(_))
    ));
    assert!(matches!(
        vault.create_media(&owner, NewMedia::new("png.txt", "text/plain", tiny_png())),
        Err(MediaError::Invalid(_))
    ));
    assert!(matches!(
        vault.create_media(
            &owner,
            NewMedia::new("bad.txt", "text/plain", vec![0xC3, 0x28])
        ),
        Err(MediaError::Invalid(_))
    ));
    assert!(matches!(
        vault.create_media(
            &owner,
            NewMedia::new("nul.txt", "text/plain", b"a\0b".to_vec())
        ),
        Err(MediaError::Invalid(_))
    ));
    for markup in [
        b"<!doctype html><html></html>".to_vec(),
        b"<html><body></body></html>".to_vec(),
        b"<svg xmlns='http://www.w3.org/2000/svg'></svg>".to_vec(),
        b"<?xml version='1.0'?>".to_vec(),
        b"<script>alert(1)</script>".to_vec(),
    ] {
        assert!(
            matches!(
                vault.create_media(&owner, NewMedia::new("page.txt", "text/plain", markup)),
                Err(MediaError::Invalid(_))
            ),
            "markup disguised as text must be rejected"
        );
    }
    assert_eq!(
        list_all(vault, &owner).total,
        0,
        "rejections never create rows"
    );
    assert_eq!(
        count_files(vault.root()),
        0,
        "rejections never create files"
    );

    // All allow-listed real formats are accepted.
    let png = vault
        .create_media(&owner, NewMedia::new("pixel.png", "image/png", tiny_png()))
        .expect("png accepted");
    let jpeg = vault
        .create_media(
            &owner,
            NewMedia::new("pixel.jpg", "image/jpeg", tiny_jpeg()),
        )
        .expect("jpeg accepted");
    let webp = vault
        .create_media(
            &owner,
            NewMedia::new("pixel.webp", "image/webp", tiny_webp()),
        )
        .expect("webp accepted");
    let gif = vault
        .create_media(&owner, NewMedia::new("pixel.gif", "image/gif", tiny_gif()))
        .expect("gif accepted");
    let text = vault
        .create_media(
            &owner,
            NewMedia::new(
                "unicode.txt",
                "text/plain",
                "喵 text\n\tline".as_bytes().to_vec(),
            ),
        )
        .expect("utf8 text accepted");
    for (asset, bytes) in [
        (&png, tiny_png()),
        (&jpeg, tiny_jpeg()),
        (&webp, tiny_webp()),
        (&gif, tiny_gif()),
        (&text, "喵 text\n\tline".as_bytes().to_vec()),
    ] {
        let content = vault
            .read_media_content(&owner, &asset.id)
            .expect("read content")
            .expect("owned asset");
        assert_eq!(content.bytes, bytes);
        assert_eq!(content.asset, *asset);
        assert!(MEDIA_ALLOWED_TYPES.contains(&asset.media_type.as_str()));
    }
    assert_eq!(list_all(vault, &owner).total, 5);
    assert_eq!(count_files(vault.root()), 5);
}

#[test]
fn read_content_fails_closed_on_missing_corrupt_or_tampered_state() {
    let fixture = fixture("integrity");
    let vault = &fixture.vault;
    let owner = alice();
    let asset = vault
        .create_media(
            &owner,
            NewMedia::new("secret.txt", "text/plain", b"secret text".to_vec()),
        )
        .expect("create");
    let blob = vault.root().join(asset.storage_key());
    let original = std::fs::read(&blob).expect("blob");

    // Truncated / corrupt bytes are errors, never empty or partial content.
    std::fs::write(&blob, b"secret tex").expect("tamper size");
    assert!(matches!(
        vault.read_media_content(&owner, &asset.id),
        Err(MediaError::Storage(_))
    ));
    std::fs::write(&blob, b"secret TEXT").expect("tamper same size");
    assert!(matches!(
        vault.read_media_content(&owner, &asset.id),
        Err(MediaError::Storage(_))
    ));
    assert!(
        vault
            .get_media(&owner, &asset.id)
            .expect("metadata")
            .is_some(),
        "metadata survives content corruption and stays visible"
    );

    // Restoring the exact bytes makes it readable again.
    std::fs::write(&blob, &original).expect("restore");
    assert_eq!(
        vault
            .read_media_content(&owner, &asset.id)
            .expect("read")
            .expect("owned")
            .bytes,
        b"secret text"
    );

    // Missing file: read is fail-closed (error), not NotFound; delete still cleans the row.
    std::fs::remove_file(&blob).expect("remove blob");
    assert!(matches!(
        vault.read_media_content(&owner, &asset.id),
        Err(MediaError::Storage(_))
    ));
    assert!(
        vault
            .get_media(&owner, &asset.id)
            .expect("metadata")
            .is_some()
    );
    assert!(
        vault
            .delete_media(&owner, &asset.id)
            .expect("delete missing-file asset")
    );
    assert!(
        vault
            .get_media(&owner, &asset.id)
            .expect("get after delete")
            .is_none()
    );
    assert!(
        !vault
            .delete_media(&owner, &asset.id)
            .expect("second delete")
    );
    assert!(matches!(
        vault.read_media_content(&owner, &asset.id),
        Ok(None)
    ));

    // A corrupted storage_key must not escape the media root or delete an outside file.
    let second = vault
        .create_media(
            &owner,
            NewMedia::new("second.txt", "text/plain", b"second".to_vec()),
        )
        .expect("create second");
    let outside = fixture._dir.path.join("outside.txt");
    std::fs::write(&outside, b"outside").expect("outside sentinel");
    {
        let conn = rusqlite::Connection::open(&fixture.db_path).expect("raw db");
        conn.execute(
            "UPDATE media_assets SET storage_key = '../outside.txt' WHERE id = ?1",
            [&second.id],
        )
        .expect("tamper storage key");
    }
    assert!(matches!(
        vault.read_media_content(&owner, &second.id),
        Err(MediaError::Database(_))
    ));
    assert!(matches!(
        vault.delete_media(&owner, &second.id),
        Err(MediaError::Database(_))
    ));
    assert_eq!(
        std::fs::read(&outside).expect("sentinel intact"),
        b"outside"
    );
    assert!(
        matches!(
            vault.get_media(&owner, &second.id),
            Err(MediaError::Database(_))
        ),
        "the corrupted row is kept and reported, never silently ignored"
    );
    {
        let conn = rusqlite::Connection::open(&fixture.db_path).expect("raw db");
        conn.execute(
            "UPDATE media_assets SET storage_key = ?1 WHERE id = ?2",
            rusqlite::params![second.storage_key(), &second.id],
        )
        .expect("restore key");
    }
    // A directory where a file is expected is rejected, and the row is kept.
    let blob2 = vault.root().join(second.storage_key());
    std::fs::remove_file(&blob2).expect("remove real blob");
    std::fs::create_dir(&blob2).expect("replace blob with dir");
    assert!(matches!(
        vault.read_media_content(&owner, &second.id),
        Err(MediaError::Storage(_))
    ));
    assert!(matches!(
        vault.delete_media(&owner, &second.id),
        Err(MediaError::Storage(_))
    ));
    assert!(
        vault
            .get_media(&owner, &second.id)
            .expect("row kept")
            .is_some()
    );
    std::fs::remove_dir(&blob2).expect("remove dir");
    assert!(
        vault
            .delete_media(&owner, &second.id)
            .expect("delete repaired")
    );

    // Corrupt DB row fields are errors, not skipped entries or empty lists.
    let third = vault
        .create_media(
            &owner,
            NewMedia::new("third.txt", "text/plain", b"third".to_vec()),
        )
        .expect("create third");
    {
        let conn = rusqlite::Connection::open(&fixture.db_path).expect("raw db");
        conn.execute(
            "UPDATE media_assets SET filename = 'bad/name' WHERE id = ?1",
            [&third.id],
        )
        .expect("tamper filename");
    }
    assert!(matches!(
        vault.get_media(&owner, &third.id),
        Err(MediaError::Database(_))
    ));
    assert!(matches!(
        vault.list_media(&owner, &MediaQuery::default()),
        Err(MediaError::Database(_))
    ));
    // A content read sees the corrupt row first and fails before touching any file.
    assert!(matches!(
        vault.read_media_content(&owner, &third.id),
        Err(MediaError::Database(_))
    ));
    {
        let conn = rusqlite::Connection::open(&fixture.db_path).expect("raw db");
        conn.execute(
            "UPDATE media_assets SET filename = 'third.txt' WHERE id = ?1",
            [&third.id],
        )
        .expect("repair filename");
    }
    let content = vault
        .read_media_content(&owner, &third.id)
        .expect("read repaired")
        .expect("owned");
    assert_eq!(content.bytes, b"third");
    assert!(vault.delete_media(&owner, &third.id).expect("delete third"));
    assert!(!vault.root().join(third.storage_key()).exists());
}

#[test]
fn failed_database_insert_removes_the_just_written_blob() {
    let fixture = fixture("insert-failure");
    let vault = &fixture.vault;
    let owner = alice();
    {
        let conn = rusqlite::Connection::open(&fixture.db_path).expect("raw db");
        conn.execute_batch(
            "CREATE TRIGGER block_media_insert BEFORE INSERT ON media_assets
             BEGIN SELECT RAISE(ABORT, 'blocked for test'); END;",
        )
        .expect("install blocking trigger");
    }
    let error = vault
        .create_media(
            &owner,
            NewMedia::new("blocked.txt", "text/plain", b"blocked".to_vec()),
        )
        .expect_err("insert must fail");
    assert!(matches!(error, MediaError::Database(_)));
    assert_eq!(list_all(vault, &owner).total, 0);
    assert_eq!(
        count_files(vault.root()),
        0,
        "no orphan blob after failed insert"
    );
    {
        let conn = rusqlite::Connection::open(&fixture.db_path).expect("raw db");
        conn.execute_batch("DROP TRIGGER block_media_insert;")
            .expect("drop trigger");
    }
    let asset = vault
        .create_media(
            &owner,
            NewMedia::new("ok.txt", "text/plain", b"ok".to_vec()),
        )
        .expect("retry succeeds");
    assert_eq!(list_all(vault, &owner).total, 1);
    assert_eq!(count_files(vault.root()), 1);
    assert_eq!(
        vault
            .read_media_content(&owner, &asset.id)
            .expect("read")
            .expect("owned")
            .bytes,
        b"ok"
    );
    let _ = &fixture.store;
}
