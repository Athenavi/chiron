//! HTTP integration tests for the P1 media library closure over the real router, SQLite store
//! and a temporary media root: folder hierarchy / conflicts / isolation, tag normalization and
//! filters, move / copy with real bytes and explicit conflict policies, properties, download
//! header, 501 thumbnail honesty, hashed share tokens with public read / revoke, and the
//! 401 / 403 / 404 / 409 / 413 / 501 status matrix.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use axum::Router;
use axum::body::Body;
use axum::extract::connect_info::MockConnectInfo;
use axum::http::{HeaderValue, Request, Response, StatusCode, header};
use chiron_gateway::AppState;
use chiron_gateway::auth::NewUser;
use chiron_gateway::config::{
    Config, ERROR_CODE_BAD_REQUEST, ERROR_CODE_FORBIDDEN, ERROR_CODE_NOT_FOUND,
    ERROR_CODE_NOT_IMPLEMENTED, ERROR_CODE_PAYLOAD_TOO_LARGE, ERROR_CODE_UNAUTHORIZED,
};
use chiron_gateway::media::{MEDIA_PATH, MediaMetadata};
use chiron_gateway::media_complete::{
    ERROR_CODE_MEDIA_CONFLICT, ERROR_MESSAGE_MEDIA_THUMBNAIL_UNSUPPORTED,
};
use chiron_gateway::router::router;
use chiron_store::{MEDIA_MAX_BYTES, SqliteStore};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;

const LOOPBACK_PEER: &str = "127.0.0.1:50002";
const PASSWORD: &str = "media-library-password";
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
            "chiron-gateway-media-library-{label}-{}-{nanos}-{seq}",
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

fn b64(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let a = chunk[0];
        let b = chunk.get(1).copied().unwrap_or(0);
        let c = chunk.get(2).copied().unwrap_or(0);
        out.push(TABLE[(a >> 2) as usize] as char);
        out.push(TABLE[(((a & 0x03) << 4) | (b >> 4)) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[(((b & 0x0F) << 2) | (c >> 6)) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(c & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

fn decode_b64(raw: &str) -> Vec<u8> {
    let mut table = [255u8; 256];
    for (index, byte) in b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/"
        .iter()
        .enumerate()
    {
        table[*byte as usize] = index as u8;
    }
    let bytes: Vec<u8> = raw
        .bytes()
        .filter(|byte| *byte != b'=')
        .map(|byte| table[byte as usize])
        .collect();
    let mut out = Vec::new();
    for chunk in bytes.chunks(4) {
        let mut value = 0u32;
        for (index, part) in chunk.iter().enumerate() {
            value |= u32::from(*part) << (18 - 6 * index);
        }
        out.push((value >> 16) as u8);
        if chunk.len() > 2 {
            out.push((value >> 8) as u8);
        }
        if chunk.len() > 3 {
            out.push(value as u8);
        }
    }
    out
}

fn request(method: &str, uri: &str) -> Request<Body> {
    Request::builder()
        .method(method)
        .uri(uri)
        .body(Body::empty())
        .expect("request must build")
}

fn json_request(method: &str, uri: &str, body: &Value) -> Request<Body> {
    Request::builder()
        .method(method)
        .uri(uri)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            serde_json::to_string(body).expect("body must serialize"),
        ))
        .expect("request must build")
}

fn with_token(mut request: Request<Body>, token: &str) -> Request<Body> {
    let value =
        HeaderValue::from_str(&format!("Bearer {token}")).expect("bearer header must be valid");
    request.headers_mut().insert(header::AUTHORIZATION, value);
    request
}

fn app_from(state: AppState) -> Router {
    let addr: SocketAddr = LOOPBACK_PEER
        .parse()
        .expect("peer must be a socket address");
    router(state).layer(MockConnectInfo(addr))
}

async fn read_body(response: Response<Body>) -> Vec<u8> {
    response
        .into_body()
        .collect()
        .await
        .expect("body must be collectable")
        .to_bytes()
        .to_vec()
}

async fn read_json(response: Response<Body>) -> Value {
    serde_json::from_slice(&read_body(response).await).expect("body must be valid json")
}

async fn call(app: &Router, request: Request<Body>) -> (StatusCode, Value) {
    let response = app
        .clone()
        .oneshot(request)
        .await
        .expect("request must not fail");
    let status = response.status();
    (status, read_json(response).await)
}

async fn call_status(app: &Router, request: Request<Body>) -> StatusCode {
    app.clone()
        .oneshot(request)
        .await
        .expect("request must not fail")
        .status()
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

async fn login_token(app: &Router, email: &str) -> String {
    let (status, body) = call(
        app,
        json_request(
            "POST",
            "/v1/auth/session",
            &json!({ "email": email, "password": PASSWORD }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body["data"]["token"]
        .as_str()
        .expect("token must be a string")
        .to_owned()
}

fn assert_error(body: &Value, code: &str) {
    assert_eq!(body["success"], false, "{body}");
    assert_eq!(body["code"], code, "{body}");
    assert!(body["error"].is_string(), "{body}");
    assert!(body["message"].is_string(), "{body}");
}

fn upload_body(filename: &str, media_type: &str, bytes: &[u8]) -> Value {
    json!({
        "filename": filename,
        "mediaType": media_type,
        "dataBase64": b64(bytes),
    })
}

async fn upload(
    app: &Router,
    token: &str,
    filename: &str,
    media_type: &str,
    bytes: &[u8],
) -> (StatusCode, Value) {
    call(
        app,
        with_token(
            json_request(
                "POST",
                MEDIA_PATH,
                &upload_body(filename, media_type, bytes),
            ),
            token,
        ),
    )
    .await
}

fn media_files(root: &std::path::Path) -> Vec<PathBuf> {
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

struct Live {
    app: Router,
    media_root: PathBuf,
    alice: String,
    bob: String,
    reader: String,
    _dir: TempDir,
}

fn live(label: &str) -> Live {
    let dir = TempDir::new(label);
    let store = Arc::new(SqliteStore::open(dir.path.join("store.sqlite3")).expect("open store"));
    let media_root = dir.path.join("media-root");
    let config = Config {
        media_root: Some(media_root.clone()),
        max_body_bytes: 2 * 1024 * 1024,
        ..Config::default()
    };
    let state = AppState::with_sqlite_store(config, store);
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
    let app = app_from(state);
    Live {
        app,
        media_root,
        alice: String::new(),
        bob: String::new(),
        reader: String::new(),
        _dir: dir,
    }
}

async fn authenticate(mut live: Live) -> Live {
    live.alice = login_token(&live.app, "alice@example.com").await;
    live.bob = login_token(&live.app, "bob@example.com").await;
    live.reader = login_token(&live.app, "reader@example.com").await;
    live
}

async fn create_folder(app: &Router, token: &str, name: &str, parent: Option<&str>) -> Value {
    let body = match parent {
        Some(parent) => json!({ "name": name, "parentId": parent }),
        None => json!({ "name": name }),
    };
    let (status, response) = call(
        app,
        with_token(
            json_request("POST", &format!("{MEDIA_PATH}/folders"), &body),
            token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{response}");
    response["data"].clone()
}

fn folder_id(folder: &Value) -> String {
    folder["id"].as_str().expect("folder id").to_owned()
}

#[tokio::test]
async fn folders_tags_filters_properties_download_and_thumbnail_matrix() {
    let live = authenticate(live("folders-tags")).await;
    let app = &live.app;

    // 401 before any storage access on the new endpoints.
    for (method, path) in [
        ("GET", format!("{MEDIA_PATH}/folders")),
        ("POST", format!("{MEDIA_PATH}/folders")),
        ("PUT", format!("{MEDIA_PATH}/folders/folder_x")),
        ("DELETE", format!("{MEDIA_PATH}/folders/folder_x")),
        ("GET", format!("{MEDIA_PATH}/tags")),
        ("POST", format!("{MEDIA_PATH}/tags")),
        ("PUT", format!("{MEDIA_PATH}/tags/tag_x")),
        ("DELETE", format!("{MEDIA_PATH}/tags/tag_x")),
        ("POST", format!("{MEDIA_PATH}/media_x/move")),
        ("POST", format!("{MEDIA_PATH}/media_x/copy")),
        ("POST", format!("{MEDIA_PATH}/media_x/tags")),
        ("GET", format!("{MEDIA_PATH}/media_x/properties")),
        ("GET", format!("{MEDIA_PATH}/media_x/thumbnail")),
        ("POST", format!("{MEDIA_PATH}/media_x/shares")),
        ("GET", format!("{MEDIA_PATH}/shares")),
        ("DELETE", format!("{MEDIA_PATH}/shares/share_x")),
    ] {
        let (status, body) = call(app, request(method, &path)).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{path}: {body}");
        assert_error(&body, ERROR_CODE_UNAUTHORIZED);
    }

    // Folder hierarchy, conflicts, cycle rejection and cross-user 404s.
    let docs = create_folder(app, &live.alice, "Docs", None).await;
    let docs_id = folder_id(&docs);
    let inbox = create_folder(app, &live.alice, "Inbox", Some(&docs_id)).await;
    let inbox_id = folder_id(&inbox);
    let (status, body) = call(
        app,
        with_token(
            json_request(
                "POST",
                &format!("{MEDIA_PATH}/folders"),
                &json!({ "name": "docs" }),
            ),
            &live.alice,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_error(&body, ERROR_CODE_MEDIA_CONFLICT);
    let (status, body) = call(
        app,
        with_token(
            json_request(
                "POST",
                &format!("{MEDIA_PATH}/folders"),
                &json!({ "name": "Orphan", "parentId": "folder_missing" }),
            ),
            &live.alice,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_error(&body, ERROR_CODE_NOT_FOUND);
    // Bob can create his own "Docs" namespace but cannot mutate alice's folders.
    let bob_docs = create_folder(app, &live.bob, "Docs", None).await;
    let (status, body) = call(
        app,
        with_token(
            json_request(
                "PUT",
                &format!("{MEDIA_PATH}/folders/{docs_id}"),
                &json!({ "name": "Hijacked" }),
            ),
            &live.bob,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_error(&body, ERROR_CODE_NOT_FOUND);
    let (status, body) = call(
        app,
        with_token(
            request("DELETE", &format!("{MEDIA_PATH}/folders/{docs_id}")),
            &live.bob,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    let (status, body) = call(
        app,
        with_token(
            request("GET", &format!("{MEDIA_PATH}/folders")),
            &live.alice,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["total"], 2, "{body}");
    let (status, body) = call(
        app,
        with_token(request("GET", &format!("{MEDIA_PATH}/folders")), &live.bob),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["total"], 1, "{body}");
    assert_eq!(body["data"]["items"][0]["id"], bob_docs["id"]);
    // Moving Docs into its own child is rejected (cycle, 400); moving Inbox to root works.
    let (status, body) = call(
        app,
        with_token(
            json_request(
                "PUT",
                &format!("{MEDIA_PATH}/folders/{docs_id}"),
                &json!({ "parentId": inbox_id }),
            ),
            &live.alice,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_error(&body, ERROR_CODE_BAD_REQUEST);
    let (status, body) = call(
        app,
        with_token(
            json_request(
                "PUT",
                &format!("{MEDIA_PATH}/folders/{inbox_id}"),
                &json!({ "parentId": null }),
            ),
            &live.alice,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body["data"]["parentId"].is_null(), "{body}");

    // Readonly may list but never write.
    for (method, path) in [
        ("GET", format!("{MEDIA_PATH}/folders")),
        ("GET", format!("{MEDIA_PATH}/tags")),
        ("GET", format!("{MEDIA_PATH}/shares")),
    ] {
        let (status, body) = call(app, with_token(request(method, &path), &live.reader)).await;
        assert_eq!(status, StatusCode::OK, "{path}: {body}");
    }
    let (status, body) = call(
        app,
        with_token(
            json_request(
                "POST",
                &format!("{MEDIA_PATH}/folders"),
                &json!({ "name": "Nope" }),
            ),
            &live.reader,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_error(&body, ERROR_CODE_FORBIDDEN);

    // Tags: normalized names, 409 duplicate, 400 invalid, cross-user 404.
    let (status, body) = call(
        app,
        with_token(
            json_request(
                "POST",
                &format!("{MEDIA_PATH}/tags"),
                &json!({ "name": "  #Work  " }),
            ),
            &live.alice,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["data"]["name"], "work");
    let tag_id = body["data"]["id"].as_str().expect("tag id").to_owned();
    let (status, body) = call(
        app,
        with_token(
            json_request(
                "POST",
                &format!("{MEDIA_PATH}/tags"),
                &json!({ "name": "WORK" }),
            ),
            &live.alice,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_error(&body, ERROR_CODE_MEDIA_CONFLICT);
    let (status, body) = call(
        app,
        with_token(
            json_request(
                "POST",
                &format!("{MEDIA_PATH}/tags"),
                &json!({ "name": "   " }),
            ),
            &live.alice,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_error(&body, ERROR_CODE_BAD_REQUEST);
    // Bob has his own "work" tag.
    let (status, body) = call(
        app,
        with_token(
            json_request(
                "POST",
                &format!("{MEDIA_PATH}/tags"),
                &json!({ "name": "work" }),
            ),
            &live.bob,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");

    // Upload two real assets; tag one; filter by tag / query / folder / type.
    let (status, body) = upload(app, &live.alice, "notes.txt", "text/plain", b"hello notes").await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let first_id = body["data"]["id"].as_str().expect("id").to_owned();
    let (status, body) = upload(app, &live.alice, "report.txt", "text/plain", b"quarterly").await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let second_id = body["data"]["id"].as_str().expect("id").to_owned();

    let (status, body) = call(
        app,
        with_token(
            json_request(
                "POST",
                &format!("{MEDIA_PATH}/{first_id}/tags"),
                &json!({ "tags": ["Work", "  #Urgent"], "mode": "set" }),
            ),
            &live.alice,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let names: Vec<&str> = body["data"]["items"]
        .as_array()
        .expect("tags")
        .iter()
        .map(|tag| tag["name"].as_str().expect("name"))
        .collect();
    assert_eq!(names, vec!["urgent", "work"]);
    let (status, body) = call(
        app,
        with_token(
            request("GET", &format!("{MEDIA_PATH}/{first_id}/tags")),
            &live.alice,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["total"], 2);
    // Bob cannot tag or rename alice's asset / tag.
    let (status, body) = call(
        app,
        with_token(
            json_request(
                "POST",
                &format!("{MEDIA_PATH}/{first_id}/tags"),
                &json!({ "tags": ["x"], "mode": "add" }),
            ),
            &live.bob,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_error(&body, ERROR_CODE_NOT_FOUND);
    let (status, body) = call(
        app,
        with_token(
            request("DELETE", &format!("{MEDIA_PATH}/tags/{tag_id}")),
            &live.bob,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");

    // Move the second asset into Inbox and filter by folder.
    let (status, body) = call(
        app,
        with_token(
            json_request(
                "POST",
                &format!("{MEDIA_PATH}/{second_id}/move"),
                &json!({ "folderId": inbox_id }),
            ),
            &live.alice,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["folderId"], inbox_id.as_str());
    let (status, body) = call(
        app,
        with_token(
            request("GET", &format!("{MEDIA_PATH}?folder_id={inbox_id}")),
            &live.alice,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["total"], 1);
    assert_eq!(body["data"]["items"][0]["id"], second_id.as_str());
    let (status, body) = call(
        app,
        with_token(
            request("GET", &format!("{MEDIA_PATH}?tag=WORK&query=notes")),
            &live.alice,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["total"], 1);
    assert_eq!(body["data"]["items"][0]["id"], first_id.as_str());
    let (status, body) = call(
        app,
        with_token(request("GET", &format!("{MEDIA_PATH}?tag=work")), &live.bob),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body["data"]["total"], 0,
        "bob's tag does not match alice's asset"
    );
    let (status, body) = call(
        app,
        with_token(
            request("GET", &format!("{MEDIA_PATH}?limit=0")),
            &live.alice,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");

    // Properties expose real metadata and tags but no storage key / server path.
    let (status, body) = call(
        app,
        with_token(
            request("GET", &format!("{MEDIA_PATH}/{first_id}/properties")),
            &live.alice,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["filename"], "notes.txt");
    assert_eq!(body["data"]["mime"], "text/plain");
    assert_eq!(body["data"]["mediaType"], "text/plain");
    assert_eq!(body["data"]["size"], 11);
    assert_eq!(body["data"]["sha256"].as_str().unwrap().len(), 64);
    assert!(body["data"]["folderId"].is_null(), "{body}");
    assert_eq!(body["data"]["tags"][0]["name"], "urgent");
    assert!(body["data"]["createdAt"].as_i64().is_some());
    let serialized = body.to_string();
    assert!(!serialized.contains("storageKey") && !serialized.contains("storage_key"));
    assert!(!serialized.contains(&live.media_root.display().to_string()));
    // Bob gets 404 for alice's properties.
    let (status, body) = call(
        app,
        with_token(
            request("GET", &format!("{MEDIA_PATH}/{first_id}/properties")),
            &live.bob,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_error(&body, ERROR_CODE_NOT_FOUND);

    // Content download=1 adds a safe Content-Disposition header and still returns the real bytes.
    let response = app
        .clone()
        .oneshot(with_token(
            request(
                "GET",
                &format!("{MEDIA_PATH}/{first_id}/content?download=1"),
            ),
            &live.alice,
        ))
        .await
        .expect("download request");
    assert_eq!(response.status(), StatusCode::OK);
    let disposition = response
        .headers()
        .get(header::CONTENT_DISPOSITION)
        .and_then(|value| value.to_str().ok())
        .expect("content disposition")
        .to_owned();
    assert!(disposition.starts_with("attachment;"), "{disposition}");
    assert!(
        disposition.contains("filename*=UTF-8''notes.txt"),
        "{disposition}"
    );
    let body = read_json(response).await;
    assert_eq!(
        decode_b64(body["data"]["dataBase64"].as_str().unwrap()),
        b"hello notes"
    );

    // Thumbnails are honestly unsupported (501) for the owner and 404 for others.
    let (status, body) = call(
        app,
        with_token(
            request("GET", &format!("{MEDIA_PATH}/{first_id}/thumbnail")),
            &live.alice,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_IMPLEMENTED, "{body}");
    assert_error(&body, ERROR_CODE_NOT_IMPLEMENTED);
    assert_eq!(body["message"], ERROR_MESSAGE_MEDIA_THUMBNAIL_UNSUPPORTED);
    let (status, body) = call(
        app,
        with_token(
            request("GET", &format!("{MEDIA_PATH}/{first_id}/thumbnail")),
            &live.bob,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");

    // Folder filtering by root and tag delete cascade.
    let (status, body) = call(
        app,
        with_token(
            request("GET", &format!("{MEDIA_PATH}?folder_id=root")),
            &live.alice,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["total"], 1);
    let status = call_status(
        app,
        with_token(
            request("DELETE", &format!("{MEDIA_PATH}/tags/{tag_id}")),
            &live.alice,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, body) = call(
        app,
        with_token(
            request("GET", &format!("{MEDIA_PATH}/{first_id}/properties")),
            &live.alice,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["tags"].as_array().expect("tags").len(), 1);
}

#[tokio::test]
async fn copy_move_conflicts_cascade_delete_and_size_limit_over_http() {
    let live = authenticate(live("copy-cascade")).await;
    let app = &live.app;
    let folder_a = folder_id(&create_folder(app, &live.alice, "A", None).await);
    let folder_b = folder_id(&create_folder(app, &live.alice, "B", None).await);
    let (status, body) = upload(app, &live.alice, "note.txt", "text/plain", b"version one").await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let source_id = body["data"]["id"].as_str().expect("id").to_owned();
    assert_eq!(media_files(&live.media_root).len(), 1);

    // Move + 404 for missing target / other user.
    let (status, body) = call(
        app,
        with_token(
            json_request(
                "POST",
                &format!("{MEDIA_PATH}/{source_id}/move"),
                &json!({ "folderId": folder_a }),
            ),
            &live.alice,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["folderId"], folder_a.as_str());
    let (status, body) = call(
        app,
        with_token(
            json_request(
                "POST",
                &format!("{MEDIA_PATH}/{source_id}/move"),
                &json!({ "folderId": "folder_missing" }),
            ),
            &live.alice,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    let (status, body) = call(
        app,
        with_token(
            json_request(
                "POST",
                &format!("{MEDIA_PATH}/{source_id}/copy"),
                &json!({ "folderId": folder_b }),
            ),
            &live.bob,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_error(&body, ERROR_CODE_NOT_FOUND);

    // Copy into B, then fail-policy conflict, rename, and overwrite (only B's same-named asset).
    let (status, body) = call(
        app,
        with_token(
            json_request(
                "POST",
                &format!("{MEDIA_PATH}/{source_id}/copy"),
                &json!({ "folderId": folder_b, "conflict": "fail" }),
            ),
            &live.alice,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let first_copy = body["data"]["id"].as_str().expect("copy id").to_owned();
    assert_eq!(body["data"]["filename"], "note.txt");
    assert_eq!(body["data"]["folderId"], folder_b.as_str());
    let (status, body) = call(
        app,
        with_token(
            json_request(
                "POST",
                &format!("{MEDIA_PATH}/{source_id}/copy"),
                &json!({ "folderId": folder_b, "conflict": "fail" }),
            ),
            &live.alice,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_error(&body, ERROR_CODE_MEDIA_CONFLICT);
    let (status, body) = call(
        app,
        with_token(
            json_request(
                "POST",
                &format!("{MEDIA_PATH}/{source_id}/copy"),
                &json!({ "folderId": folder_b, "conflict": "rename" }),
            ),
            &live.alice,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["data"]["filename"], "note (1).txt");
    let renamed_copy = body["data"]["id"]
        .as_str()
        .expect("renamed copy")
        .to_owned();
    let (status, body) = call(
        app,
        with_token(
            json_request(
                "POST",
                &format!("{MEDIA_PATH}/{source_id}/copy"),
                &json!({ "folderId": folder_b, "conflict": "overwrite" }),
            ),
            &live.alice,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let overwritten = body["data"]["id"]
        .as_str()
        .expect("overwritten id")
        .to_owned();
    assert_ne!(overwritten, first_copy);
    assert_eq!(body["data"]["filename"], "note.txt");
    let (status, body) = call(
        app,
        with_token(
            request("GET", &format!("{MEDIA_PATH}/{first_copy}")),
            &live.alice,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    let (status, body) = call(
        app,
        with_token(
            json_request(
                "POST",
                &format!("{MEDIA_PATH}/{source_id}/copy"),
                &json!({ "folderId": folder_b, "conflict": "steal" }),
            ),
            &live.alice,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_error(&body, ERROR_CODE_BAD_REQUEST);

    // Copies hold real bytes, not aliases of the source blob.
    let (status, body) = call(
        app,
        with_token(
            request("GET", &format!("{MEDIA_PATH}/{overwritten}/content")),
            &live.alice,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        decode_b64(body["data"]["dataBase64"].as_str().unwrap()),
        b"version one"
    );
    let (status, body) = call(
        app,
        with_token(
            request("GET", &format!("{MEDIA_PATH}/{renamed_copy}/content")),
            &live.alice,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        decode_b64(body["data"]["dataBase64"].as_str().unwrap()),
        b"version one"
    );
    assert_eq!(media_files(&live.media_root).len(), 3);

    // A non-empty folder refuses plain delete (409) and cascades with ?cascade=1.
    let (status, body) = call(
        app,
        with_token(
            request("DELETE", &format!("{MEDIA_PATH}/folders/{folder_a}")),
            &live.alice,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_error(&body, ERROR_CODE_MEDIA_CONFLICT);
    let (status, body) = call(
        app,
        with_token(
            request(
                "DELETE",
                &format!("{MEDIA_PATH}/folders/{folder_a}?cascade=1"),
            ),
            &live.alice,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["deletedMedia"], 1);
    let (status, body) = call(
        app,
        with_token(
            request("GET", &format!("{MEDIA_PATH}/{source_id}")),
            &live.alice,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(media_files(&live.media_root).len(), 2);
    // B's two copies are untouched; bob still cannot delete alice's folder.
    let (status, body) = call(
        app,
        with_token(
            request(
                "DELETE",
                &format!("{MEDIA_PATH}/folders/{folder_b}?cascade=1"),
            ),
            &live.bob,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");

    // Size limit: 512 KiB + 1 decoded byte is 413 (route body limit still allows it).
    let oversized = vec![b'a'; MEDIA_MAX_BYTES + 1];
    let (status, body) = upload(app, &live.alice, "too-big.txt", "text/plain", &oversized).await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE, "{body}");
    assert_error(&body, ERROR_CODE_PAYLOAD_TOO_LARGE);
}

#[tokio::test]
async fn shares_are_returned_once_readable_publicly_and_revocable() {
    let live = authenticate(live("shares")).await;
    let app = &live.app;
    let (status, body) = upload(app, &live.alice, "share.txt", "text/plain", b"public bytes").await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let media_id = body["data"]["id"].as_str().expect("id").to_owned();

    // Reader cannot create shares; bob cannot share alice's asset.
    let (status, body) = call(
        app,
        with_token(
            json_request(
                "POST",
                &format!("{MEDIA_PATH}/{media_id}/shares"),
                &json!({}),
            ),
            &live.reader,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_error(&body, ERROR_CODE_FORBIDDEN);
    let (status, body) = call(
        app,
        with_token(
            json_request(
                "POST",
                &format!("{MEDIA_PATH}/{media_id}/shares"),
                &json!({}),
            ),
            &live.bob,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_error(&body, ERROR_CODE_NOT_FOUND);
    // Out-of-range TTL is 400.
    let (status, body) = call(
        app,
        with_token(
            json_request(
                "POST",
                &format!("{MEDIA_PATH}/{media_id}/shares"),
                &json!({ "ttlSeconds": 1 }),
            ),
            &live.alice,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");

    let (status, body) = call(
        app,
        with_token(
            json_request(
                "POST",
                &format!("{MEDIA_PATH}/{media_id}/shares"),
                &json!({ "ttlSeconds": 600 }),
            ),
            &live.alice,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let share_id = body["data"]["share"]["id"]
        .as_str()
        .expect("share id")
        .to_owned();
    let token = body["data"]["token"].as_str().expect("token").to_owned();
    let url = body["data"]["url"].as_str().expect("url").to_owned();
    assert_eq!(token.len(), 64, "32 random bytes as lowercase hex");
    assert!(
        token
            .chars()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
    );
    assert_eq!(url, format!("{MEDIA_PATH}/share/{token}"));
    let serialized = body.to_string();
    assert!(
        !serialized.contains("tokenHash") && !serialized.contains("token_hash"),
        "{serialized}"
    );

    // Listing never reveals the token or digest.
    let (status, body) = call(
        app,
        with_token(request("GET", &format!("{MEDIA_PATH}/shares")), &live.alice),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["total"], 1);
    assert!(body["data"]["items"][0].get("token").is_none());
    assert!(!body.to_string().contains(&token));
    let (status, body) = call(
        app,
        with_token(request("GET", &format!("{MEDIA_PATH}/shares")), &live.bob),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["total"], 0);

    // Public read needs no bearer; alias route works; bytes are real and read-only.
    for path in [url.clone(), format!("/media/s/{token}")] {
        let response = app
            .clone()
            .oneshot(request("GET", &path))
            .await
            .expect("public share request");
        assert_eq!(response.status(), StatusCode::OK, "{path}");
        assert_eq!(
            response
                .headers()
                .get(header::CONTENT_TYPE)
                .and_then(|value| value.to_str().ok()),
            Some("text/plain")
        );
        assert_eq!(
            response
                .headers()
                .get("x-content-type-options")
                .and_then(|value| value.to_str().ok()),
            Some("nosniff")
        );
        assert_eq!(
            response
                .headers()
                .get(header::CACHE_CONTROL)
                .and_then(|value| value.to_str().ok()),
            Some("no-store")
        );
        assert_eq!(read_body(response).await, b"public bytes");
    }
    // Unknown / malformed tokens are indistinguishable 404s.
    for path in [
        format!("{MEDIA_PATH}/share/{}", "0".repeat(64)),
        format!("{MEDIA_PATH}/share/not-a-token"),
    ] {
        let (status, body) = call(app, request("GET", &path)).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{path}: {body}");
        assert_error(&body, ERROR_CODE_NOT_FOUND);
    }

    // Revocation: bob's attempt is 404; alice's 204; public read then 404.
    let (status, body) = call(
        app,
        with_token(
            request("DELETE", &format!("{MEDIA_PATH}/shares/{share_id}")),
            &live.bob,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    let status = call_status(
        app,
        with_token(
            request("DELETE", &format!("{MEDIA_PATH}/shares/{share_id}")),
            &live.alice,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, body) = call(app, request("GET", &url)).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    let (status, body) = call(
        app,
        with_token(request("GET", &format!("{MEDIA_PATH}/shares")), &live.alice),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body["data"]["items"][0]["revokedAt"].as_i64().is_some());

    // Deleting the media invalidates remaining shares (cascade) and their public reads.
    let (status, body) = call(
        app,
        with_token(
            json_request(
                "POST",
                &format!("{MEDIA_PATH}/{media_id}/shares"),
                &json!({}),
            ),
            &live.alice,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let second_token = body["data"]["token"].as_str().expect("token").to_owned();
    let second_url = format!("{MEDIA_PATH}/share/{second_token}");
    let response = app
        .clone()
        .oneshot(request("GET", &second_url))
        .await
        .expect("public share request");
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(read_body(response).await, b"public bytes");
    let status = call_status(
        app,
        with_token(
            request("DELETE", &format!("{MEDIA_PATH}/{media_id}")),
            &live.alice,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, body) = call(app, request("GET", &second_url)).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
}

// Keep the shared metadata DTO referenced so this test file fails to compile if the gateway
// ever drops the `folderId` field expected by the new media UI wiring.
#[allow(dead_code)]
fn metadata_has_folder_field(metadata: &MediaMetadata) -> Option<&str> {
    metadata.folder_id.as_deref()
}
