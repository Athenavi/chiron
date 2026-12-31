//! Store-side Chat attachment coverage: v18 schema, real bytes in a temporary attachment root,
//! per-user / per-tenant / per-session isolation, validation & sniffing, read-time integrity,
//! atomic message + attachment binding, immutability, limits, deletion and orphan cleanup.
//!
//! Everything runs in local temporary directories and temporary SQLite files; no network,
//! no production data or paths.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use chiron_store::{
    ATTACHMENT_MAX_BYTES, ATTACHMENTS_MAX_PER_MESSAGE, ATTACHMENTS_MAX_TOTAL_BYTES,
    AttachmentError, AttachmentVault, NewAttachment, NewMessage, NewSession, SCHEMA_VERSION,
    SessionScope, SqliteStore,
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
            "chiron-store-attachments-{label}-{}-{nanos}-{seq}",
            std::process::id()
        ));
        fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }

    fn db_path(&self) -> PathBuf {
        self.path.join("store.sqlite3")
    }

    fn attachment_root(&self) -> PathBuf {
        self.path.join("attachments")
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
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
    vault: AttachmentVault,
    root: PathBuf,
    db_path: PathBuf,
}

fn fixture(label: &str) -> Fixture {
    let dir = TempDir::new(label);
    let db_path = dir.db_path();
    let root = dir.attachment_root();
    let store = Arc::new(SqliteStore::open(&db_path).expect("open temp store"));
    assert_eq!(
        store.schema_version().expect("schema version"),
        SCHEMA_VERSION
    );
    const {
        assert!(
            SCHEMA_VERSION >= 19,
            "this test requires the v19 attachments migration to be present"
        )
    };
    let vault = AttachmentVault::open(Arc::clone(&store), &root).expect("open attachment vault");
    Fixture {
        _dir: dir,
        store,
        vault,
        root,
        db_path,
    }
}

fn alice() -> SessionScope {
    SessionScope::new("usr_alice", 1)
}

fn bob() -> SessionScope {
    SessionScope::new("usr_bob", 1)
}

fn other_tenant_alice() -> SessionScope {
    SessionScope::new("usr_alice", 2)
}

fn new_session(store: &SqliteStore, scope: &SessionScope, title: &str) -> String {
    store
        .create_session(NewSession::new(scope.clone(), title))
        .expect("create session")
        .id
}

fn upload(
    vault: &AttachmentVault,
    scope: &SessionScope,
    session_id: &str,
    filename: &str,
    media_type: &str,
    bytes: &[u8],
) -> chiron_store::AttachmentRow {
    vault
        .create(
            scope,
            session_id,
            NewAttachment::new(filename, media_type, bytes.to_vec()),
        )
        .expect("upload attachment")
}

fn metadata_for(rows: &[chiron_store::AttachmentRow]) -> String {
    let items: Vec<serde_json::Value> = rows
        .iter()
        .map(|row| {
            serde_json::json!({
                "id": row.id,
                "filename": row.filename,
                "mediaType": row.media_type,
                "size": row.size,
                "sha256": row.sha256,
            })
        })
        .collect();
    serde_json::json!({ "attachments": items }).to_string()
}

fn count_files(root: &Path) -> usize {
    fs::read_dir(root)
        .expect("read attachment root")
        .filter_map(Result::ok)
        .filter(|entry| entry.path().is_file())
        .count()
}

#[test]
fn stores_real_bytes_and_safe_metadata_with_sanitized_filename() {
    let f = fixture("roundtrip");
    let session = new_session(&f.store, &alice(), "attachments");
    let body = b"hello attachment body \xe4\xb8\xad\xe6\x96\x87";
    let row = upload(
        &f.vault,
        &alice(),
        &session,
        "..\\..\\secret/notes.txt",
        "text/plain",
        body,
    );
    assert!(row.id.starts_with("att_"), "id = {}", row.id);
    assert_eq!(row.session_id, session);
    assert_eq!(row.message_id, None);
    assert_eq!(row.state, "pending");
    assert_eq!(row.filename, "notes.txt", "path components are stripped");
    assert_eq!(row.media_type, "text/plain");
    assert_eq!(row.size, body.len() as u64);
    assert_eq!(row.sha256.len(), 64);
    assert!(
        row.sha256
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    );

    // The bytes are really on disk under the vault root with an opaque server-side key; the
    // client filename never becomes part of a path.
    let canonical_root = fs::canonicalize(&f.root).expect("canonical attachment root");
    let path = canonical_root.join(row.storage_key());
    assert!(path.is_file(), "attachment bytes must be written to disk");
    assert_eq!(fs::read(&path).expect("read stored bytes"), body);
    assert!(row.storage_key().starts_with("att_"));
    assert!(!row.storage_key().contains(['/', '\\']));
    assert!(!row.storage_key().contains("notes"));

    let got = f
        .vault
        .get(&alice(), &session, &row.id)
        .expect("get attachment")
        .expect("attachment row");
    assert_eq!(got, row);
    let rows = f.vault.list(&alice(), &session).expect("list attachments");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].id, row.id);
    let content = f
        .vault
        .read_content(&alice(), &session, &row.id)
        .expect("read attachment content")
        .expect("content row");
    assert_eq!(content.attachment, row);
    assert_eq!(content.bytes, body);

    // Metadata only: there is no content/data column and the body text does not appear in any
    // metadata column.
    let conn = rusqlite::Connection::open(&f.db_path).expect("open raw sqlite");
    let columns: Vec<String> = conn
        .prepare("PRAGMA table_info(attachments)")
        .expect("table info")
        .query_map([], |row| row.get::<_, String>(1))
        .expect("query columns")
        .collect::<Result<_, _>>()
        .expect("collect columns");
    for column in &columns {
        assert!(
            !["content", "data", "data_base64", "body", "path"].contains(&column.as_str()),
            "attachments must not store a column named {column}"
        );
    }
    let body_text = String::from_utf8(body.to_vec()).expect("utf8 body");
    let leaked: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM attachments
             WHERE filename LIKE ?1 OR media_type LIKE ?1 OR sha256 LIKE ?1 OR storage_key LIKE ?1",
            [format!("%{body_text}%")],
            |row| row.get(0),
        )
        .expect("scan metadata columns");
    assert_eq!(leaked, 0, "attachment body must not be stored in metadata");
}

#[test]
fn validates_types_and_contents_and_accepts_only_the_allow_list() {
    let f = fixture("validation");
    let session = new_session(&f.store, &alice(), "validation");
    let create = |filename: &str, media_type: &str, bytes: Vec<u8>| {
        f.vault.create(
            &alice(),
            &session,
            NewAttachment::new(filename, media_type, bytes),
        )
    };
    for (filename, media_type, bytes) in [
        ("a.txt", "text/plain", b"plain text\n".to_vec()),
        (
            "a.md",
            "text/markdown",
            b"# title\n\n<script>alert(1)</script>\n".to_vec(),
        ),
        (
            "a.json",
            "application/json",
            br#"{"a":[1,true,null]}"#.to_vec(),
        ),
        ("a.png", "image/png", tiny_png()),
        ("a.jpeg", "image/jpeg", tiny_jpeg()),
        ("a.webp", "image/webp", tiny_webp()),
        ("a.gif", "image/gif", tiny_gif()),
    ] {
        let row = create(filename, media_type, bytes)
            .unwrap_or_else(|error| panic!("{media_type} must be accepted: {error}"));
        assert_eq!(row.media_type, media_type);
        assert_eq!(row.state, "pending");
    }
    let accepted_files = count_files(&f.root);
    assert_eq!(accepted_files, 7);

    let long_name = "a".repeat(256);
    let invalid_cases: Vec<(&str, &str, Vec<u8>)> = vec![
        ("", "text/plain", b"x".to_vec()),
        ("   ", "text/plain", b"x".to_vec()),
        (".", "text/plain", b"x".to_vec()),
        ("..", "text/plain", b"x".to_vec()),
        (&long_name, "text/plain", b"x".to_vec()),
        ("x.svg", "image/svg+xml", b"<svg/>".to_vec()),
        ("x.html", "text/html", b"<html></html>".to_vec()),
        ("x.exe", "application/x-msdownload", b"MZ".to_vec()),
        ("x.txt", "text/plain", Vec::new()),
        ("x.txt", "text/plain", b"nul\0byte".to_vec()),
        ("x.txt", "text/plain", vec![0xff, 0xfe]),
        ("x.txt", "text/plain", b"<!DOCTYPE html><html>".to_vec()),
        ("x.json", "application/json", b"{not json".to_vec()),
        ("x.json", "application/json", vec![0xff]),
        ("x.md", "text/markdown", vec![0xff]),
        ("x.png", "image/png", b"not a png".to_vec()),
        ("x.jpg", "image/jpeg", tiny_png()),
        ("x.gif", "image/gif", b"GIF89a".to_vec()),
        ("x", "application/octet-stream", b"x".to_vec()),
        ("x", "text/plain; charset=utf-8", b"x".to_vec()),
    ];
    for (filename, media_type, bytes) in invalid_cases {
        let result = create(filename, media_type, bytes);
        assert!(
            matches!(result, Err(AttachmentError::Invalid(_))),
            "{filename:?} / {media_type}: {result:?}"
        );
    }
    let huge = vec![b'a'; ATTACHMENT_MAX_BYTES + 1];
    let result = create("huge.txt", "text/plain", huge);
    assert!(
        matches!(result, Err(AttachmentError::TooLarge { limit }) if limit == ATTACHMENT_MAX_BYTES),
        "{result:?}"
    );
    // Nothing was persisted or written for any rejected upload.
    assert_eq!(count_files(&f.root), accepted_files);
    assert_eq!(f.vault.list(&alice(), &session).expect("list").len(), 7);

    // Session scope is enforced before any bytes are written.
    let result = f.vault.create(
        &alice(),
        "sess_missing",
        NewAttachment::new("x.txt", "text/plain", b"x".to_vec()),
    );
    assert!(
        matches!(result, Err(AttachmentError::NotFound)),
        "{result:?}"
    );
    let result = f.vault.create(
        &bob(),
        &session,
        NewAttachment::new("x.txt", "text/plain", b"x".to_vec()),
    );
    assert!(
        matches!(result, Err(AttachmentError::NotFound)),
        "{result:?}"
    );
    assert_eq!(count_files(&f.root), accepted_files);
}

#[test]
fn scope_and_session_isolation_never_leaks_rows_or_files() {
    let f = fixture("isolation");
    let s1 = new_session(&f.store, &alice(), "one");
    let s2 = new_session(&f.store, &alice(), "two");
    let row = upload(
        &f.vault,
        &alice(),
        &s1,
        "secret.txt",
        "text/plain",
        b"alice secret",
    );

    // Another user in the same tenant: both "no row" and "session not in scope" are fail-closed.
    assert!(matches!(
        f.vault.get(&bob(), &s1, &row.id),
        Ok(None) | Err(AttachmentError::NotFound)
    ));
    assert!(matches!(
        f.vault.list(&bob(), &s1),
        Err(AttachmentError::NotFound)
    ));
    assert!(matches!(
        f.vault.read_content(&bob(), &s1, &row.id),
        Ok(None) | Err(AttachmentError::NotFound)
    ));
    assert!(!f.vault.delete(&bob(), &s1, &row.id).expect("delete as bob"));
    assert!(matches!(
        f.vault.create(
            &bob(),
            &s1,
            NewAttachment::new("x.txt", "text/plain", b"x".to_vec())
        ),
        Err(AttachmentError::NotFound)
    ));

    // Same user id in another tenant.
    assert!(matches!(
        f.vault.get(&other_tenant_alice(), &s1, &row.id),
        Ok(None) | Err(AttachmentError::NotFound)
    ));
    assert!(matches!(
        f.vault.list(&other_tenant_alice(), &s1),
        Err(AttachmentError::NotFound)
    ));
    assert!(matches!(
        f.vault.read_content(&other_tenant_alice(), &s1, &row.id),
        Ok(None) | Err(AttachmentError::NotFound)
    ));
    assert!(
        !f.vault
            .delete(&other_tenant_alice(), &s1, &row.id)
            .expect("delete as other tenant")
    );

    // Same owner, another session.
    assert_eq!(
        f.vault
            .get(&alice(), &s2, &row.id)
            .expect("get other session"),
        None
    );
    assert!(
        f.vault
            .list(&alice(), &s2)
            .expect("list other session")
            .is_empty()
    );
    assert_eq!(
        f.vault
            .read_content(&alice(), &s2, &row.id)
            .expect("read other session"),
        None
    );
    assert!(
        !f.vault
            .delete(&alice(), &s2, &row.id)
            .expect("delete other session")
    );

    // Binding an attachment that belongs to another session is rejected and writes nothing.
    let metadata = metadata_for(std::slice::from_ref(&row));
    let result = f.vault.append_message_with_attachments(
        &alice(),
        &s2,
        "msg_iso",
        "text\n\nctx",
        Some(&metadata),
        std::slice::from_ref(&row.id),
    );
    assert!(
        matches!(result, Err(AttachmentError::NotFound)),
        "{result:?}"
    );
    assert!(
        f.store
            .list_messages_for(&alice(), &s2)
            .expect("messages")
            .is_empty()
    );
    assert!(matches!(
        f.vault.append_message_with_attachments(
            &bob(),
            &s1,
            "msg_iso",
            "text\n\nctx",
            Some(&metadata),
            std::slice::from_ref(&row.id),
        ),
        Err(AttachmentError::NotFound)
    ));

    // The owner still has the attachment and its bytes; only one file exists.
    assert!(
        f.vault
            .read_content(&alice(), &s1, &row.id)
            .expect("read")
            .is_some()
    );
    assert_eq!(count_files(&f.root), 1);
}

#[test]
fn message_binding_is_atomic_and_attachments_are_immutable() {
    let f = fixture("bind");
    let session = new_session(&f.store, &alice(), "bind");
    let a = upload(
        &f.vault,
        &alice(),
        &session,
        "a.txt",
        "text/plain",
        b"alpha body",
    );
    let b = upload(
        &f.vault,
        &alice(),
        &session,
        "b.json",
        "application/json",
        br#"{"k":"v"}"#,
    );
    let metadata = metadata_for(&[a.clone(), b.clone()]);
    let content = "typed text\n\n<<<attachment context>>>";
    let message = f
        .vault
        .append_message_with_attachments(
            &alice(),
            &session,
            "msg_bind_1",
            content,
            Some(&metadata),
            &[a.id.clone(), b.id.clone()],
        )
        .expect("append message with attachments");
    assert_eq!(message.id, "msg_bind_1");
    assert_eq!(message.seq, 1);
    assert_eq!(message.role, "user");
    assert_eq!(message.content, content);
    for id in [&a.id, &b.id] {
        let bound = f
            .vault
            .get(&alice(), &session, id)
            .expect("get")
            .expect("row");
        assert_eq!(bound.message_id.as_deref(), Some("msg_bind_1"));
        assert_eq!(bound.state, "bound");
    }

    // Binding the same attachment to a second message fails and writes no second message.
    let metadata_b = metadata_for(std::slice::from_ref(&b));
    let result = f.vault.append_message_with_attachments(
        &alice(),
        &session,
        "msg_bind_2",
        "second",
        Some(&metadata_b),
        std::slice::from_ref(&b.id),
    );
    assert!(matches!(result, Err(AttachmentError::Bound)), "{result:?}");
    assert_eq!(
        f.store
            .list_messages_for(&alice(), &session)
            .expect("messages")
            .len(),
        1
    );

    // A mixed batch (one free, one bound) rolls back completely.
    let c = upload(
        &f.vault,
        &alice(),
        &session,
        "c.txt",
        "text/plain",
        b"gamma",
    );
    let metadata_bc = metadata_for(&[b.clone(), c.clone()]);
    let result = f.vault.append_message_with_attachments(
        &alice(),
        &session,
        "msg_bind_3",
        "third",
        Some(&metadata_bc),
        &[b.id.clone(), c.id.clone()],
    );
    assert!(matches!(result, Err(AttachmentError::Bound)), "{result:?}");
    assert_eq!(
        f.store
            .list_messages_for(&alice(), &session)
            .expect("messages")
            .len(),
        1
    );
    assert_eq!(
        f.vault
            .get(&alice(), &session, &c.id)
            .expect("get")
            .expect("row")
            .message_id,
        None,
        "the free attachment in a failed batch stays pending"
    );

    // Bound attachments cannot be deleted and their files remain.
    assert!(matches!(
        f.vault.delete(&alice(), &session, &a.id),
        Err(AttachmentError::Bound)
    ));
    assert_eq!(count_files(&f.root), 3);

    // Unknown / duplicate / too many ids are rejected without writing.
    let metadata_a = metadata_for(std::slice::from_ref(&a));
    assert!(matches!(
        f.vault.append_message_with_attachments(
            &alice(),
            &session,
            "msg_x",
            "x",
            Some(&metadata_a),
            &["att_missing".to_owned()],
        ),
        Err(AttachmentError::NotFound)
    ));
    let duplicate = f.vault.append_message_with_attachments(
        &alice(),
        &session,
        "msg_y",
        "y",
        Some(&metadata_a),
        &[c.id.clone(), c.id.clone()],
    );
    assert!(
        matches!(duplicate, Err(AttachmentError::Invalid(_))),
        "{duplicate:?}"
    );
    let too_many: Vec<String> = (0..=ATTACHMENTS_MAX_PER_MESSAGE)
        .map(|index| format!("att_{index:016x}"))
        .collect();
    let result = f.vault.append_message_with_attachments(
        &alice(),
        &session,
        "msg_z",
        "z",
        Some(&metadata_a),
        &too_many,
    );
    assert!(
        matches!(result, Err(AttachmentError::Invalid(_))),
        "{result:?}"
    );
    let result = f.vault.append_message_with_attachments(
        &alice(),
        &session,
        "msg_w",
        "w",
        Some(&metadata_a),
        &[],
    );
    assert!(matches!(result, Err(AttachmentError::Invalid(_))));
    assert_eq!(
        f.store
            .list_messages_for(&alice(), &session)
            .expect("messages")
            .len(),
        1
    );
}

#[test]
fn bind_to_latest_user_message_appends_context_and_refuses_to_retouch() {
    let f = fixture("latest");
    let session = new_session(&f.store, &alice(), "latest");
    let a = upload(
        &f.vault,
        &alice(),
        &session,
        "a.md",
        "text/markdown",
        b"# notes",
    );
    let metadata_a = metadata_for(std::slice::from_ref(&a));
    // No user message yet: nothing to bind to, attachment stays pending.
    let result = f.vault.bind_to_latest_user_message(
        &alice(),
        &session,
        std::slice::from_ref(&a.id),
        "\n\nCONTEXT-A",
        Some(&metadata_a),
    );
    assert!(
        matches!(result, Err(AttachmentError::NotFound)),
        "{result:?}"
    );
    assert_eq!(
        f.vault
            .get(&alice(), &session, &a.id)
            .expect("get")
            .expect("row")
            .message_id,
        None
    );

    let first = f
        .store
        .append_message_for(
            &alice(),
            &session,
            NewMessage::new("user", "first question"),
        )
        .expect("append first question");
    let updated = f
        .vault
        .bind_to_latest_user_message(
            &alice(),
            &session,
            std::slice::from_ref(&a.id),
            "\n\nCONTEXT-A",
            Some(&metadata_a),
        )
        .expect("bind to latest user message");
    assert_eq!(updated.id, first.id);
    assert_eq!(updated.seq, first.seq);
    assert_eq!(updated.content, "first question\n\nCONTEXT-A");
    assert!(
        updated
            .metadata
            .as_deref()
            .expect("metadata")
            .contains("a.md")
    );
    assert_eq!(
        f.vault
            .get(&alice(), &session, &a.id)
            .expect("get")
            .expect("row")
            .message_id
            .as_deref(),
        Some(first.id.as_str())
    );
    let stored = f
        .store
        .list_messages_for(&alice(), &session)
        .expect("messages");
    assert_eq!(stored.len(), 1);
    assert_eq!(stored[0].content, "first question\n\nCONTEXT-A");
    assert!(
        stored[0]
            .metadata
            .as_deref()
            .expect("metadata")
            .contains("a.md")
    );

    // A second attempt to attach to the same latest message conflicts cleanly.
    let b = upload(&f.vault, &alice(), &session, "b.txt", "text/plain", b"beta");
    let metadata_b = metadata_for(std::slice::from_ref(&b));
    let result = f.vault.bind_to_latest_user_message(
        &alice(),
        &session,
        std::slice::from_ref(&b.id),
        "\n\nCONTEXT-B",
        Some(&metadata_b),
    );
    assert!(
        matches!(result, Err(AttachmentError::Conflict(_))),
        "{result:?}"
    );
    assert_eq!(
        f.vault
            .get(&alice(), &session, &b.id)
            .expect("get")
            .expect("row")
            .message_id,
        None
    );
    assert_eq!(
        f.store
            .list_messages_for(&alice(), &session)
            .expect("messages")[0]
            .content,
        "first question\n\nCONTEXT-A"
    );

    // A newer user message becomes the latest target; already-bound attachments are refused.
    let second = f
        .store
        .append_message_for(
            &alice(),
            &session,
            NewMessage::new("user", "second question"),
        )
        .expect("append second question");
    assert!(matches!(
        f.vault.bind_to_latest_user_message(
            &alice(),
            &session,
            std::slice::from_ref(&a.id),
            "\n\nX",
            Some(&metadata_a),
        ),
        Err(AttachmentError::Bound)
    ));
    let updated = f
        .vault
        .bind_to_latest_user_message(
            &alice(),
            &session,
            std::slice::from_ref(&b.id),
            "\n\nCONTEXT-B",
            Some(&metadata_b),
        )
        .expect("bind to newer user message");
    assert_eq!(updated.id, second.id);
    assert_eq!(updated.content, "second question\n\nCONTEXT-B");
    let stored = f
        .store
        .list_messages_for(&alice(), &session)
        .expect("messages");
    assert_eq!(stored[0].content, "first question\n\nCONTEXT-A");
    assert_eq!(stored[1].content, "second question\n\nCONTEXT-B");
}

#[test]
fn enforces_message_count_and_total_byte_limits() {
    let f = fixture("limits");
    let session = new_session(&f.store, &alice(), "limits");
    let chunk = vec![b'a'; 400 * 1024];
    let rows: Vec<_> = (0..3)
        .map(|index| {
            upload(
                &f.vault,
                &alice(),
                &session,
                &format!("big{index}.txt"),
                "text/plain",
                &chunk,
            )
        })
        .collect();
    assert!(ATTACHMENTS_MAX_TOTAL_BYTES < chunk.len() * rows.len());
    let ids: Vec<String> = rows.iter().map(|row| row.id.clone()).collect();
    let metadata = metadata_for(&rows);
    let result = f.vault.append_message_with_attachments(
        &alice(),
        &session,
        "msg_big",
        "big",
        Some(&metadata),
        &ids,
    );
    assert!(
        matches!(result, Err(AttachmentError::TooLarge { limit }) if limit == ATTACHMENTS_MAX_TOTAL_BYTES),
        "{result:?}"
    );
    assert!(
        f.store
            .list_messages_for(&alice(), &session)
            .expect("messages")
            .is_empty()
    );
    for row in &rows {
        assert_eq!(
            f.vault
                .get(&alice(), &session, &row.id)
                .expect("get")
                .expect("row")
                .message_id,
            None
        );
    }
    // Two of them fit (800 KiB <= 1 MiB).
    let two = &rows[..2];
    let metadata_two = metadata_for(two);
    let two_ids: Vec<String> = two.iter().map(|row| row.id.clone()).collect();
    let message = f
        .vault
        .append_message_with_attachments(
            &alice(),
            &session,
            "msg_two",
            "two",
            Some(&metadata_two),
            &two_ids,
        )
        .expect("two attachments fit");
    assert_eq!(message.seq, 1);
}

#[test]
fn delete_and_orphan_cleanup_remove_real_files_only_for_the_owner() {
    let f = fixture("cleanup");
    let s1 = new_session(&f.store, &alice(), "one");
    let s2 = new_session(&f.store, &alice(), "two");
    let one = upload(&f.vault, &alice(), &s1, "one.txt", "text/plain", b"one");
    let two = upload(&f.vault, &alice(), &s1, "two.txt", "text/plain", b"two");
    let three = upload(&f.vault, &alice(), &s2, "three.txt", "text/plain", b"three");
    assert_eq!(count_files(&f.root), 3);

    // Delete one unbound attachment: its file and row are gone.
    assert!(f.vault.delete(&alice(), &s1, &one.id).expect("delete"));
    assert_eq!(count_files(&f.root), 2);
    assert_eq!(f.vault.get(&alice(), &s1, &one.id).expect("get"), None);
    assert!(
        !f.vault
            .delete(&alice(), &s1, &one.id)
            .expect("delete again")
    );
    assert!(
        !f.vault
            .delete(&bob(), &s1, &two.id)
            .expect("foreign delete")
    );
    assert_eq!(
        count_files(&f.root),
        2,
        "foreign delete must not touch files"
    );

    // delete_session removes that session's rows (cascade) and files, and nothing else.
    assert!(
        f.vault
            .delete_session(&alice(), &s1)
            .expect("delete session")
    );
    assert!(
        !f.vault
            .delete_session(&alice(), &s1)
            .expect("delete session again")
    );
    assert!(
        !f.vault
            .delete_session(&bob(), &s1)
            .expect("delete foreign session")
    );
    assert!(
        f.store
            .get_session_scoped(&alice(), &s1)
            .expect("get session")
            .is_none()
    );
    assert_eq!(count_files(&f.root), 1, "only s2's file remains");
    {
        let conn = rusqlite::Connection::open(&f.db_path).expect("open raw sqlite");
        let remaining: Vec<String> = conn
            .prepare("SELECT id FROM attachments")
            .expect("prepare")
            .query_map([], |row| row.get::<_, String>(0))
            .expect("query")
            .collect::<Result<_, _>>()
            .expect("collect");
        assert_eq!(remaining, vec![three.id.clone()]);
    }

    // Orphan files (no DB row) are purged; referenced files and foreign files stay.
    let orphan = f.root.join("att_deadbeefdeadbeef");
    fs::write(&orphan, b"stray bytes").expect("write orphan");
    let unrelated = f.root.join("keep-me.txt");
    fs::write(&unrelated, b"not an attachment").expect("write unrelated");
    assert_eq!(f.vault.purge_orphan_files().expect("purge"), 1);
    assert!(!orphan.exists());
    assert!(unrelated.exists(), "non-attachment files are left alone");
    assert!(f.root.join(three.storage_key()).is_file());
    assert_eq!(f.vault.purge_orphan_files().expect("purge again"), 0);

    // The surviving attachment still belongs to s2 and reads fine.
    assert_eq!(
        f.vault
            .read_content(&alice(), &s2, &three.id)
            .expect("read")
            .expect("content")
            .bytes,
        b"three"
    );
}

#[test]
fn reads_fail_closed_when_bytes_go_missing_or_change() {
    let f = fixture("integrity");
    let session = new_session(&f.store, &alice(), "integrity");
    let row = upload(
        &f.vault,
        &alice(),
        &session,
        "data.json",
        "application/json",
        br#"{"ok":true}"#,
    );
    let path = f.root.join(row.storage_key());
    // Same length, different content: digest mismatch.
    let mut tampered = fs::read(&path).expect("read stored bytes");
    let last = tampered.len() - 1;
    tampered[last] = if tampered[last] == b'}' { b' ' } else { b'}' };
    fs::write(&path, &tampered).expect("tamper");
    assert!(matches!(
        f.vault.read_content(&alice(), &session, &row.id),
        Err(AttachmentError::Storage(_))
    ));
    // Truncated: size mismatch.
    fs::write(&path, b"{}").expect("truncate");
    assert!(matches!(
        f.vault.read_content(&alice(), &session, &row.id),
        Err(AttachmentError::Storage(_))
    ));
    // Missing file.
    fs::remove_file(&path).expect("remove file");
    assert!(matches!(
        f.vault.read_content(&alice(), &session, &row.id),
        Err(AttachmentError::Storage(_))
    ));
    // Metadata still lists the row: content fails closed, never empties silently.
    assert_eq!(
        f.vault
            .get(&alice(), &session, &row.id)
            .expect("get")
            .expect("row")
            .id,
        row.id
    );
    // Deleting a row whose file is already gone still succeeds.
    assert!(f.vault.delete(&alice(), &session, &row.id).expect("delete"));
    assert_eq!(f.vault.get(&alice(), &session, &row.id).expect("get"), None);
}
