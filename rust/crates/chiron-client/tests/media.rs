#![cfg(not(target_arch = "wasm32"))]

//! Media client coverage: URL / body planning, DTO parsing, local validation, error mapping,
//! 401 token clearing, and a real SQLite + gateway + client round trip over a temporary media
//! directory (upload → list → metadata → content → delete → 404, cross-user invisibility,
//! forged MIME rejection, 413 mapping, a real 60 KiB + 512 KiB upload while the generic gateway
//! body cap stays at 64 KiB, path-like ids, real file cleanup).
//!
//! The wasm transport is compiled for wasm32 and shares every endpoint, body builder and parser
//! with the native transport through `chiron-client::protocol`; these tests run on native only.

mod support;

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use chiron_client::{
    ChironClient, ClientConfig, ClientError, HttpChironClient, MEDIA_MAX_BYTES, MediaAsset,
    MediaContent, MediaPage, MediaQuery, UploadMediaRequest,
};
use chiron_gateway::AppState;
use chiron_gateway::auth::NewUser;
use chiron_gateway::config::Config;
use chiron_gateway::router;
use chiron_store::SqliteStore;
use serde_json::{Value, json};
use support::{StubResponse, StubServer};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

const TOKEN_ONE: &str = "chiron_media_token_0123456789";
const PASSWORD: &str = "media-client-password";
const SHA: &str = "20957d098a89bd5aa571e3eb6fd33c71cada967603afe8e5870dbdf3a459c8aa";

fn client_for_base(base: &str) -> HttpChironClient {
    let config = ClientConfig::new(base).expect("valid gateway URL");
    HttpChironClient::new(config).expect("client initializes")
}

fn user_json(email: &str, role: &str) -> Value {
    json!({
        "id": "usr_1",
        "email": email,
        "name": "Owner",
        "role": role,
        "tenant_id": 1,
        "password_set": true,
        "must_change_password": false
    })
}

fn auth_envelope(token: &str, email: &str, role: &str) -> String {
    json!({
        "success": true,
        "data": { "token": token, "user": user_json(email, role) }
    })
    .to_string()
}

fn envelope(data: Value) -> String {
    json!({ "success": true, "data": data }).to_string()
}

fn error_body(code: &str, message: &str) -> String {
    json!({ "success": false, "code": code, "error": message, "message": message }).to_string()
}

fn asset_json(id: &str, filename: &str, media_type: &str, size: u64) -> Value {
    json!({
        "id": id,
        "filename": filename,
        "mediaType": media_type,
        "size": size,
        "sha256": SHA,
        "createdAt": 1_700_000_000_000_i64
    })
}

fn asset(id: &str, filename: &str, media_type: &str, size: u64) -> MediaAsset {
    MediaAsset {
        id: id.to_owned(),
        filename: filename.to_owned(),
        media_type: media_type.to_owned(),
        size,
        sha256: SHA.to_owned(),
        created_at: 1_700_000_000_000,
        folder_id: None,
    }
}

fn assert_http_status(error: ClientError, expected: u16, code: Option<&str>) {
    match error {
        ClientError::HttpStatus {
            status,
            code: actual,
            ..
        } => {
            assert_eq!(status, expected);
            if let Some(code) = code {
                assert_eq!(actual.as_deref(), Some(code));
            }
        }
        other => panic!("expected HTTP {expected}, got {other:?}"),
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

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|elapsed| elapsed.as_nanos())
            .unwrap_or(0);
        let path = std::env::temp_dir().join(format!(
            "chiron-client-media-{label}-{}-{nanos}",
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

fn member(email: &str, role: &str) -> NewUser {
    NewUser {
        email: email.to_owned(),
        username: String::new(),
        name: String::new(),
        role: role.to_owned(),
        password: Some(PASSWORD.to_owned()),
    }
}

async fn start_gateway(state: AppState) -> (String, oneshot::Sender<()>, JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind test gateway");
    let addr = listener.local_addr().expect("gateway address");
    let app = router(state).into_make_service_with_connect_info::<SocketAddr>();
    let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
    let server = tokio::spawn(async move {
        axum::serve(listener, app)
            .with_graceful_shutdown(async {
                let _ = shutdown_rx.await;
            })
            .await
            .expect("gateway serves");
    });
    (format!("http://{addr}"), shutdown_tx, server)
}

#[tokio::test]
async fn media_builds_urls_bodies_parses_payloads_and_maps_errors() {
    let page = json!({
        "items": [asset_json("media_1", "notes.txt", "text/plain", 5)],
        "total": 15,
        "limit": 5,
        "offset": 10
    });
    let content = json!({
        "id": "media_1",
        "mediaType": "text/plain",
        "size": 5,
        "sha256": SHA,
        "dataBase64": "aGVsbG8="
    });
    let server = StubServer::start(vec![
        StubResponse::json(200, auth_envelope(TOKEN_ONE, "alice@example.com", "member")),
        StubResponse::json(200, envelope(page)),
        StubResponse::json(
            200,
            envelope(asset_json("media_1", "notes.txt", "text/plain", 5)),
        ),
        StubResponse::json(200, envelope(content)),
        StubResponse::json(
            201,
            envelope(asset_json("media_2", "notes.txt", "text/plain", 5)),
        ),
        StubResponse::empty(204),
        StubResponse::json(404, error_body("not_found", "resource not found")),
        // A type outside the allow-list must be rejected, not shown.
        StubResponse::json(
            200,
            envelope(asset_json("media_bad", "bad.svg", "image/svg+xml", 5)),
        ),
        // A zero-limit page must be rejected rather than shown as an empty list.
        StubResponse::json(
            200,
            envelope(json!({ "items": [], "total": 0, "limit": 0, "offset": 0 })),
        ),
        // Content whose decoded length disagrees with the declared size must be rejected.
        StubResponse::json(
            200,
            envelope(json!({
                "id": "media_1",
                "mediaType": "text/plain",
                "size": 99,
                "sha256": SHA,
                "dataBase64": "aGVsbG8="
            })),
        ),
        StubResponse::json(401, error_body("unauthorized", "session expired")),
    ])
    .await;
    let client = client_for_base(&server.base_url());
    client
        .login("alice@example.com", PASSWORD)
        .await
        .expect("stub login");

    let query = MediaQuery::new()
        .with_media_type(Some("text/plain"))
        .with_pagination(5, 10);
    let listed = client.list_media(&query).await.expect("list media");
    assert_eq!(
        listed,
        MediaPage {
            items: vec![asset("media_1", "notes.txt", "text/plain", 5)],
            total: 15,
            limit: 5,
            offset: 10,
        }
    );
    assert!(listed.has_more());

    assert_eq!(
        client.get_media("media_1").await.expect("get media"),
        asset("media_1", "notes.txt", "text/plain", 5)
    );
    let fetched = client
        .get_media_content("media_1")
        .await
        .expect("get media content");
    assert_eq!(
        fetched,
        MediaContent {
            id: "media_1".to_owned(),
            media_type: "text/plain".to_owned(),
            size: 5,
            sha256: SHA.to_owned(),
            data: b"hello".to_vec(),
        }
    );
    assert_eq!(fetched.text(), Some("hello"));
    assert!(fetched.is_text());

    let request = UploadMediaRequest::from_bytes("notes.txt", "text/plain", b"hello");
    assert_eq!(request.data_base64, "aGVsbG8=");
    let uploaded = client.upload_media(&request).await.expect("upload media");
    assert_eq!(uploaded.id, "media_2");
    assert_eq!(uploaded.media_type, "text/plain");
    client.delete_media("media_1").await.expect("delete media");

    let missing = client.get_media("media_missing").await.expect_err("404");
    assert_http_status(missing, 404, Some("not_found"));

    let bad_asset = client
        .get_media("media_bad")
        .await
        .expect_err("svg is not an allowed type");
    assert!(matches!(bad_asset, ClientError::InvalidResponse(_)));
    let bad_page = client
        .list_media(&MediaQuery::new())
        .await
        .expect_err("zero-limit page is invalid");
    assert!(matches!(bad_page, ClientError::InvalidResponse(_)));
    let bad_content = client
        .get_media_content("media_1")
        .await
        .expect_err("size mismatch is invalid");
    assert!(matches!(bad_content, ClientError::InvalidResponse(_)));

    // A 401 on an authenticated request drops the token and maps to Unauthenticated.
    let unauthorized = client
        .get_media("media_1")
        .await
        .expect_err("401 must map to Unauthenticated");
    assert!(matches!(unauthorized, ClientError::Unauthenticated(_)));
    let after_401 = client
        .list_media(&MediaQuery::new())
        .await
        .expect_err("token was dropped");
    assert!(matches!(after_401, ClientError::Unauthenticated(_)));

    let requests = server.requests();
    assert_eq!(
        requests.len(),
        11,
        "the post-401 call must not hit the network"
    );
    assert_eq!(requests[0].method, "POST");
    assert_eq!(requests[0].target, "/v1/auth/session");
    assert_eq!(requests[1].method, "GET");
    assert_eq!(
        requests[1].target,
        "/v1/media?limit=5&offset=10&media_type=text%2Fplain"
    );
    for recorded in &requests[1..] {
        let expected = format!("Bearer {TOKEN_ONE}");
        assert_eq!(
            recorded.header("authorization"),
            Some(expected.as_str()),
            "every media request must carry the stored bearer token"
        );
    }
    assert_eq!(requests[2].target, "/v1/media/media_1");
    assert_eq!(requests[3].target, "/v1/media/media_1/content");
    assert_eq!(requests[4].method, "POST");
    assert_eq!(requests[4].target, "/v1/media");
    assert_eq!(
        requests[4].body_json(),
        json!({
            "filename": "notes.txt",
            "mediaType": "text/plain",
            "dataBase64": "aGVsbG8="
        })
    );
    assert_eq!(requests[5].method, "DELETE");
    assert_eq!(requests[5].target, "/v1/media/media_1");
}

#[tokio::test]
async fn invalid_media_requests_are_rejected_locally_without_network() {
    // Nothing listens on this port; a local Config error must be returned before any send.
    let client = client_for_base("http://127.0.0.1:9");
    let cases = [
        UploadMediaRequest::new("dir/notes.txt", "text/plain", "aGVsbG8="),
        UploadMediaRequest::new("..\\notes.txt", "text/plain", "aGVsbG8="),
        UploadMediaRequest::new("", "text/plain", "aGVsbG8="),
        UploadMediaRequest::new("a".repeat(256), "text/plain", "aGVsbG8="),
        UploadMediaRequest::new("notes.txt", "image/svg+xml", "aGVsbG8="),
        UploadMediaRequest::new("notes.txt", "text/html", "aGVsbG8="),
        UploadMediaRequest::new("notes.txt", "application/javascript", "aGVsbG8="),
        UploadMediaRequest::new("notes.txt", "text/plain", ""),
        UploadMediaRequest::new("notes.txt", "text/plain", "abc"),
        UploadMediaRequest::new("notes.txt", "text/plain", "aGVs bG8="),
        UploadMediaRequest::new("notes.txt", "text/plain", "aGVsbG8-"),
        UploadMediaRequest::new("notes.txt", "text/plain", "aGVsbG9="),
        UploadMediaRequest::new("notes.txt", "text/plain", "wyg="),
        UploadMediaRequest::from_bytes("big.txt", "text/plain", &vec![b'a'; MEDIA_MAX_BYTES + 1]),
    ];
    for request in cases {
        let error = client
            .upload_media(&request)
            .await
            .expect_err("invalid upload must not be sent");
        assert!(
            matches!(error, ClientError::Config(_)),
            "expected local Config error, got {error:?}"
        );
    }
}

#[tokio::test]
async fn media_maps_413_without_dropping_the_token() {
    let server = StubServer::start(vec![
        StubResponse::json(200, auth_envelope(TOKEN_ONE, "alice@example.com", "member")),
        StubResponse::json(
            413,
            error_body(
                "payload_too_large",
                "media exceeds the maximum allowed size",
            ),
        ),
        StubResponse::json(
            200,
            envelope(asset_json("media_1", "notes.txt", "text/plain", 5)),
        ),
    ])
    .await;
    let client = client_for_base(&server.base_url());
    client
        .login("alice@example.com", PASSWORD)
        .await
        .expect("stub login");

    assert_http_status(
        client
            .upload_media(&UploadMediaRequest::from_bytes(
                "notes.txt",
                "text/plain",
                b"hello",
            ))
            .await
            .expect_err("413 maps to HttpStatus"),
        413,
        Some("payload_too_large"),
    );
    // A 413 is not an authentication failure: the stored token survives and the next request
    // still carries it.
    let asset = client.get_media("media_1").await.expect("token kept");
    assert_eq!(asset.id, "media_1");
    let requests = server.requests();
    assert_eq!(requests.len(), 3);
    for recorded in &requests[1..] {
        let expected = format!("Bearer {TOKEN_ONE}");
        assert_eq!(recorded.header("authorization"), Some(expected.as_str()));
    }
    assert_eq!(requests[1].target, "/v1/media");
    assert_eq!(requests[2].target, "/v1/media/media_1");
}

#[tokio::test]
async fn media_round_trip_over_real_sqlite_gateway_and_client() {
    let dir = TempDir::new("roundtrip");
    let store =
        Arc::new(SqliteStore::open(dir.path.join("store.sqlite3")).expect("open temp store"));
    let media_root = dir.path.join("media-root");
    let state = AppState::with_sqlite_store(
        Config {
            media_root: Some(media_root.clone()),
            // Kept at the default 64 KiB so the gateway's generic body cap can be exercised.
            max_body_bytes: 64 * 1024,
            ..Config::default()
        },
        Arc::clone(&store),
    );
    for (email, role) in [
        ("alice@example.com", "member"),
        ("bob@example.com", "member"),
        ("reader@example.com", "readonly"),
    ] {
        state
            .auth_store()
            .create_user(member(email, role))
            .expect("create user");
    }
    let (base, shutdown, handle) = start_gateway(state).await;

    let alice = client_for_base(&base);
    alice
        .login("alice@example.com", PASSWORD)
        .await
        .expect("alice login");
    let bob = client_for_base(&base);
    bob.login("bob@example.com", PASSWORD)
        .await
        .expect("bob login");

    let text = "hello 媒体".as_bytes().to_vec();
    let uploaded = alice
        .upload_media(&UploadMediaRequest::from_bytes(
            "notes.txt",
            "text/plain",
            &text,
        ))
        .await
        .expect("upload text asset");
    assert!(uploaded.id.starts_with("media_"));
    assert_eq!(uploaded.filename, "notes.txt");
    assert_eq!(uploaded.media_type, "text/plain");
    assert_eq!(uploaded.size, text.len() as u64);
    assert_eq!(uploaded.sha256, SHA);
    assert!(uploaded.created_at > 0);
    let stored_files: Vec<_> = std::fs::read_dir(&media_root)
        .expect("media root exists")
        .filter_map(|entry| entry.ok())
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_file()))
        .map(|entry| entry.path())
        .collect();
    assert_eq!(
        stored_files.len(),
        1,
        "the gateway stores the real bytes in the configured media root"
    );
    let stored = stored_files[0].clone();
    assert_eq!(std::fs::read(&stored).expect("blob bytes"), text);
    assert!(
        stored
            .file_name()
            .and_then(|name| name.to_str())
            .expect("blob name")
            .starts_with("blob_")
    );
    assert!(
        !stored
            .file_name()
            .and_then(|name| name.to_str())
            .expect("blob name")
            .contains("notes")
    );

    let listed = alice
        .list_media(&MediaQuery::new())
        .await
        .expect("list media");
    assert_eq!(listed.total, 1);
    assert_eq!(listed.items, vec![uploaded.clone()]);
    let filtered = alice
        .list_media(
            &MediaQuery::new()
                .with_media_type(Some("text/plain"))
                .with_pagination(5, 0),
        )
        .await
        .expect("filtered list");
    assert_eq!(filtered.total, 1);
    assert_eq!(filtered.limit, 5);
    let no_png = alice
        .list_media(&MediaQuery::new().with_media_type(Some("image/png")))
        .await
        .expect("empty type filter");
    assert_eq!(no_png.total, 0);
    assert!(no_png.items.is_empty());

    assert_eq!(
        alice.get_media(&uploaded.id).await.expect("metadata"),
        uploaded
    );
    let content = alice
        .get_media_content(&uploaded.id)
        .await
        .expect("content");
    assert_eq!(content.id, uploaded.id);
    assert_eq!(content.size, text.len() as u64);
    assert_eq!(content.data, text);
    assert_eq!(content.text(), Some("hello 媒体"));
    assert_eq!(content.sha256, SHA);

    // A real PNG round-trips as bytes too; text view is not offered for binary content.
    let png_bytes = tiny_png();
    let png = alice
        .upload_media(&UploadMediaRequest::from_bytes(
            "pixel.png",
            "image/png",
            &png_bytes,
        ))
        .await
        .expect("upload png");
    assert_eq!(png.media_type, "image/png");
    let png_content = alice.get_media_content(&png.id).await.expect("png content");
    assert_eq!(png_content.data, png_bytes);
    assert_eq!(png_content.text(), None);
    assert!(!png_content.is_text());
    let png_only = alice
        .list_media(&MediaQuery::new().with_media_type(Some("image/png")))
        .await
        .expect("png filter");
    assert_eq!(png_only.total, 1);
    assert_eq!(png_only.items[0].id, png.id);

    // Pagination over two real assets.
    let second = alice
        .upload_media(&UploadMediaRequest::from_bytes(
            "second.txt",
            "text/plain",
            b"second text",
        ))
        .await
        .expect("second text");
    let all = alice.list_media(&MediaQuery::new()).await.expect("all");
    assert_eq!(all.total, 3);
    let page = alice
        .list_media(&MediaQuery::new().with_pagination(2, 1))
        .await
        .expect("page");
    assert_eq!(page.total, 3);
    assert_eq!(page.items.len(), 2);
    assert_eq!(page.limit, 2);
    assert_eq!(page.offset, 1);

    // Bob (same tenant, other user) never sees, reads, or deletes alice's assets.
    let bob_list = bob.list_media(&MediaQuery::new()).await.expect("bob list");
    assert_eq!(bob_list.total, 0, "cross-user list is empty");
    assert_http_status(
        bob.get_media(&uploaded.id)
            .await
            .expect_err("bob metadata 404"),
        404,
        Some("not_found"),
    );
    assert_http_status(
        bob.get_media_content(&uploaded.id)
            .await
            .expect_err("bob content 404"),
        404,
        Some("not_found"),
    );
    assert_http_status(
        bob.delete_media(&uploaded.id)
            .await
            .expect_err("bob delete 404"),
        404,
        Some("not_found"),
    );
    assert_eq!(
        alice
            .get_media_content(&uploaded.id)
            .await
            .expect("alice still reads")
            .data,
        text
    );

    // Forged MIME: text bytes declared as PNG are rejected by the gateway (400, not stored).
    assert_http_status(
        alice
            .upload_media(&UploadMediaRequest::from_bytes(
                "fake.png",
                "image/png",
                b"plain text",
            ))
            .await
            .expect_err("forged png must be rejected"),
        400,
        Some("bad_request"),
    );
    // Invalid filename is rejected locally before the request; a path-like id is just a 404.
    assert!(matches!(
        alice
            .upload_media(&UploadMediaRequest::from_bytes(
                "dir/evil.txt",
                "text/plain",
                b"x",
            ))
            .await,
        Err(ClientError::Config(_))
    ));
    for bad_id in ["../secret", "..%2Fsecret", "blob_../x"] {
        assert_http_status(
            alice.get_media(bad_id).await.expect_err("path-like id"),
            404,
            Some("not_found"),
        );
    }

    // Over the 512 KiB media limit: rejected locally without a request.
    assert!(matches!(
        alice
            .upload_media(&UploadMediaRequest::from_bytes(
                "huge.txt",
                "text/plain",
                &vec![b'a'; MEDIA_MAX_BYTES + 1],
            ))
            .await,
        Err(ClientError::Config(_))
    ));
    // The media route has its own body limit: with the gateway's generic 64 KiB body cap kept
    // in place, a 60 KiB asset (≈80 KiB base64 + JSON) is now really reachable and round-trips.
    let sixty_kib = vec![b'a'; 60 * 1024];
    let sixty_asset = alice
        .upload_media(&UploadMediaRequest::from_bytes(
            "sixty.txt",
            "text/plain",
            &sixty_kib,
        ))
        .await
        .expect("60 KiB upload is reachable under the media route limit");
    assert_eq!(sixty_asset.size, sixty_kib.len() as u64);
    assert_eq!(
        alice
            .get_media_content(&sixty_asset.id)
            .await
            .expect("60 KiB content")
            .data,
        sixty_kib
    );
    alice
        .delete_media(&sixty_asset.id)
        .await
        .expect("delete the 60 KiB asset");

    // Exactly 512 KiB is the real media upper bound, reachable through client + gateway + store
    // even though the generic gateway body cap is still 64 KiB.
    let max_text = vec![b'a'; MEDIA_MAX_BYTES];
    let max_asset = alice
        .upload_media(&UploadMediaRequest::from_bytes(
            "max.txt",
            "text/plain",
            &max_text,
        ))
        .await
        .expect("512 KiB upload is the real upper bound");
    assert_eq!(max_asset.size, MEDIA_MAX_BYTES as u64);
    let max_content = alice
        .get_media_content(&max_asset.id)
        .await
        .expect("512 KiB content");
    assert_eq!(max_content.data.len(), MEDIA_MAX_BYTES);
    assert_eq!(max_content.data, max_text);
    alice
        .delete_media(&max_asset.id)
        .await
        .expect("delete the 512 KiB asset");

    // Delete removes row + file; subsequent reads are 404 and the file is gone.
    alice
        .delete_media(&uploaded.id)
        .await
        .expect("delete text asset");
    assert_http_status(
        alice
            .get_media(&uploaded.id)
            .await
            .expect_err("404 after delete"),
        404,
        Some("not_found"),
    );
    assert_http_status(
        alice
            .get_media_content(&uploaded.id)
            .await
            .expect_err("content 404 after delete"),
        404,
        Some("not_found"),
    );
    assert_http_status(
        alice
            .delete_media(&uploaded.id)
            .await
            .expect_err("delete 404"),
        404,
        Some("not_found"),
    );
    let remaining = alice.list_media(&MediaQuery::new()).await.expect("list");
    assert_eq!(remaining.total, 2);
    assert!(remaining.items.iter().all(|item| item.id != uploaded.id));
    assert!(
        remaining
            .items
            .iter()
            .any(|item| item.id == png.id || item.id == second.id)
    );
    let remaining_blobs = std::fs::read_dir(&media_root)
        .expect("media root")
        .filter_map(|entry| entry.ok())
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_file()))
        .count();
    assert_eq!(remaining_blobs, 2, "delete cleaned the real blob");

    // Logout drops the stored token; the next media call is locally Unauthenticated.
    alice.logout().await.expect("logout");
    assert!(matches!(
        alice.list_media(&MediaQuery::new()).await,
        Err(ClientError::Unauthenticated(_))
    ));

    let _ = bob;
    let _ = shutdown.send(());
    handle.await.expect("gateway task joins");
    let _ = &store;
}
