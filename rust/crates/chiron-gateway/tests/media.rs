//! Media HTTP integration tests over the real router + SQLite store + temporary media root.
//!
//! Covers bearer auth, `chat:read` / `chat:write` RBAC, honest 500 without a media store,
//! strict base64 / magic-byte / UTF-8 validation, type allow-list and size limits, real
//! upload → list → metadata → content → delete round trips, per-user isolation (404), path-like
//! ids, and fail-closed behavior for missing or corrupted files. Everything uses local temp
//! directories; no network and no production paths are touched.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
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
    Config, ENV_MEDIA_ROOT, ERROR_CODE_BAD_REQUEST, ERROR_CODE_FORBIDDEN, ERROR_CODE_INTERNAL,
    ERROR_CODE_NOT_FOUND, ERROR_CODE_PAYLOAD_TOO_LARGE, ERROR_CODE_UNAUTHORIZED,
};
use chiron_gateway::media::{
    MEDIA_PATH, MEDIA_UPLOAD_BODY_MAX_BYTES, MEDIA_UPLOAD_MAX_BASE64_BYTES,
};
use chiron_gateway::router::router;
use chiron_store::{MEDIA_MAX_BYTES, SqliteStore};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;

const LOOPBACK_PEER: &str = "127.0.0.1:50001";
const PASSWORD: &str = "media-gateway-password";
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
            "chiron-gateway-media-{label}-{}-{nanos}-{seq}",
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

fn media_files(root: &Path) -> Vec<PathBuf> {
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

fn live(label: &str, max_body_bytes: usize, with_media: bool) -> Live {
    let dir = TempDir::new(label);
    let store = Arc::new(SqliteStore::open(dir.path.join("store.sqlite3")).expect("open store"));
    let media_root = dir.path.join("media-root");
    let config = Config {
        media_root: with_media.then(|| media_root.clone()),
        max_body_bytes,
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

#[tokio::test]
async fn media_requires_auth_enforces_rbac_and_fails_closed_without_a_store() {
    // Default in-memory state: no media store → honest 500, never an empty list.
    let memory = app_from(AppState::new(Config::default()));
    let (status, body) = call(&memory, request("POST", "/v1/auth/session")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let memory_token = body["data"]["token"].as_str().expect("token").to_owned();
    for (method, path) in [
        ("GET", MEDIA_PATH.to_owned()),
        ("POST", MEDIA_PATH.to_owned()),
        ("GET", format!("{MEDIA_PATH}/media_x")),
        ("GET", format!("{MEDIA_PATH}/media_x/content")),
        ("DELETE", format!("{MEDIA_PATH}/media_x")),
    ] {
        let (status, body) = call(&memory, with_token(request(method, &path), &memory_token)).await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{path}: {body}");
        assert_error(&body, ERROR_CODE_INTERNAL);
    }

    // A SQLite-backed state with a media table but no configured media root behaves the same.
    let no_store = authenticate(live("no-store", 2 * 1024 * 1024, false)).await;
    let (status, body) = call(
        &no_store.app,
        with_token(request("GET", MEDIA_PATH), &no_store.alice),
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    assert_error(&body, ERROR_CODE_INTERNAL);

    let live = authenticate(live("rbac", 2 * 1024 * 1024, true)).await;
    let app = &live.app;

    // 401 before any storage access.
    for (method, path) in [
        ("GET", MEDIA_PATH.to_owned()),
        ("POST", MEDIA_PATH.to_owned()),
        ("GET", format!("{MEDIA_PATH}/media_x")),
        ("GET", format!("{MEDIA_PATH}/media_x/content")),
        ("DELETE", format!("{MEDIA_PATH}/media_x")),
    ] {
        let (status, body) = call(app, request(method, &path)).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{path}: {body}");
        assert_error(&body, ERROR_CODE_UNAUTHORIZED);
    }

    // Seed one real asset as alice.
    let (status, body) = upload(app, &live.alice, "seed.txt", "text/plain", b"seed").await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let id = body["data"]["id"].as_str().expect("id").to_owned();

    // readonly may read list/metadata/content, but never upload or delete.
    let (status, body) = call(app, with_token(request("GET", MEDIA_PATH), &live.reader)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body["data"]["total"], 0,
        "readonly sees only its own (empty) scope"
    );
    let (status, body) = call(
        app,
        with_token(request("GET", &format!("{MEDIA_PATH}/{id}")), &live.reader),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    let (status, body) = call(
        app,
        with_token(
            json_request(
                "POST",
                MEDIA_PATH,
                &upload_body("r.txt", "text/plain", b"r"),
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
            request("DELETE", &format!("{MEDIA_PATH}/{id}")),
            &live.reader,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_error(&body, ERROR_CODE_FORBIDDEN);
    assert_eq!(
        media_files(&live.media_root).len(),
        1,
        "forbidden delete touched nothing"
    );

    // Owner reads succeed; metadata/content never leak storage_key or server paths.
    let (status, body) = call(
        app,
        with_token(request("GET", &format!("{MEDIA_PATH}/{id}")), &live.alice),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let text = body.to_string();
    assert!(
        !text.contains("storageKey") && !text.contains("storage_key"),
        "{text}"
    );
    assert!(
        !text.contains(&live.media_root.display().to_string()),
        "{text}"
    );
    let (status, body) = call(
        app,
        with_token(
            request("GET", &format!("{MEDIA_PATH}/{id}/content")),
            &live.alice,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        decode_b64(body["data"]["dataBase64"].as_str().unwrap()),
        b"seed"
    );
}

#[tokio::test]
async fn upload_list_content_delete_round_trip_and_cross_user_isolation() {
    let live = authenticate(live("roundtrip", 2 * 1024 * 1024, true)).await;
    let app = &live.app;
    let text = "hello 媒体".as_bytes().to_vec();
    let text2 = b"second text".to_vec();

    // Upload real text, real PNG and a second text asset.
    let (status, body) = upload(app, &live.alice, "notes.txt", "text/plain", &text).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let text_id = body["data"]["id"].as_str().expect("id").to_owned();
    assert_eq!(body["data"]["filename"], "notes.txt");
    assert_eq!(body["data"]["mediaType"], "text/plain");
    assert_eq!(body["data"]["size"], text.len() as u64);
    assert_eq!(
        body["data"]["sha256"],
        "20957d098a89bd5aa571e3eb6fd33c71cada967603afe8e5870dbdf3a459c8aa"
    );
    assert!(body["data"]["createdAt"].as_i64().is_some());
    let serialized = body.to_string();
    assert!(!serialized.contains("storageKey") && !serialized.contains("storage_key"));
    assert!(!serialized.contains(&live.media_root.display().to_string()));
    let files = media_files(&live.media_root);
    assert_eq!(
        files.len(),
        1,
        "real bytes are stored in the configured media root"
    );
    let blob_name = files[0]
        .file_name()
        .and_then(|name| name.to_str())
        .expect("blob name");
    assert!(
        blob_name.starts_with("blob_"),
        "server-generated opaque key: {blob_name}"
    );
    assert!(
        !blob_name.contains("notes"),
        "client filename never becomes a path"
    );
    assert_eq!(std::fs::read(&files[0]).expect("blob content"), text);

    let (status, body) = upload(app, &live.alice, "pixel.png", "image/png", &tiny_png()).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let png_id = body["data"]["id"].as_str().expect("id").to_owned();
    let (status, body) = upload(app, &live.alice, "notes2.txt", "text/plain", &text2).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let text2_id = body["data"]["id"].as_str().expect("id").to_owned();
    assert_eq!(media_files(&live.media_root).len(), 3);

    // List: real metadata only, pagination, type filter.
    let (status, body) = call(app, with_token(request("GET", MEDIA_PATH), &live.alice)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["total"], 3);
    assert_eq!(body["data"]["limit"], 20);
    assert_eq!(body["data"]["offset"], 0);
    assert_eq!(body["data"]["items"].as_array().expect("items").len(), 3);
    for item in body["data"]["items"].as_array().expect("items") {
        assert!(item.get("storageKey").is_none(), "{item}");
        assert!(item["id"].is_string() && item["filename"].is_string());
        assert!(item["mediaType"].is_string() && item["sha256"].is_string());
    }
    let (status, body) = call(
        app,
        with_token(
            request("GET", &format!("{MEDIA_PATH}?limit=2&offset=0")),
            &live.alice,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["items"].as_array().expect("items").len(), 2);
    assert_eq!(body["data"]["total"], 3);
    let (status, body) = call(
        app,
        with_token(
            request("GET", &format!("{MEDIA_PATH}?limit=2&offset=2")),
            &live.alice,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["items"].as_array().expect("items").len(), 1);
    let (status, body) = call(
        app,
        with_token(
            request("GET", &format!("{MEDIA_PATH}?media_type=text/plain")),
            &live.alice,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["total"], 2);
    assert!(
        body["data"]["items"]
            .as_array()
            .expect("items")
            .iter()
            .all(|item| item["mediaType"] == "text/plain")
    );
    let (status, body) = call(
        app,
        with_token(
            request("GET", &format!("{MEDIA_PATH}?media_type=image/png")),
            &live.alice,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["total"], 1);
    assert_eq!(body["data"]["items"][0]["id"], png_id.as_str());
    for bad in [
        format!("{MEDIA_PATH}?media_type=image/svg+xml"),
        format!("{MEDIA_PATH}?media_type=text/html"),
        format!("{MEDIA_PATH}?limit=0"),
        format!("{MEDIA_PATH}?limit=101"),
        format!("{MEDIA_PATH}?offset=x"),
    ] {
        let (status, body) = call(app, with_token(request("GET", &bad), &live.alice)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{bad}: {body}");
        assert_error(&body, ERROR_CODE_BAD_REQUEST);
    }

    // Metadata + real content for text and PNG.
    let (status, body) = call(
        app,
        with_token(
            request("GET", &format!("{MEDIA_PATH}/{text_id}")),
            &live.alice,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["id"], text_id.as_str());
    assert_eq!(body["data"]["sha256"].as_str().unwrap().len(), 64);

    let (status, body) = call(
        app,
        with_token(
            request("GET", &format!("{MEDIA_PATH}/{text_id}/content")),
            &live.alice,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["mediaType"], "text/plain");
    assert_eq!(body["data"]["size"], text.len() as u64);
    assert_eq!(
        decode_b64(body["data"]["dataBase64"].as_str().unwrap()),
        text
    );
    let serialized = body.to_string();
    assert!(!serialized.contains("storageKey") && !serialized.contains("storage_key"));
    assert!(!serialized.contains(&live.media_root.display().to_string()));

    let (status, body) = call(
        app,
        with_token(
            request("GET", &format!("{MEDIA_PATH}/{png_id}/content")),
            &live.alice,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        decode_b64(body["data"]["dataBase64"].as_str().unwrap()),
        tiny_png()
    );

    // Bob (same tenant, other user) sees nothing and cannot read or delete alice's assets.
    let (status, body) = call(app, with_token(request("GET", MEDIA_PATH), &live.bob)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["total"], 0, "cross-user list stays empty");
    for path in [
        format!("{MEDIA_PATH}/{text_id}"),
        format!("{MEDIA_PATH}/{text_id}/content"),
    ] {
        let (status, body) = call(app, with_token(request("GET", &path), &live.bob)).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{path}: {body}");
        assert_error(&body, ERROR_CODE_NOT_FOUND);
    }
    let (status, body) = call(
        app,
        with_token(
            request("DELETE", &format!("{MEDIA_PATH}/{text_id}")),
            &live.bob,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_error(&body, ERROR_CODE_NOT_FOUND);
    assert_eq!(
        media_files(&live.media_root).len(),
        3,
        "cross-user delete touched nothing"
    );

    // Path-like ids are ordinary unknown ids (never filesystem paths).
    for path in [
        format!("{MEDIA_PATH}/..%2F..%2Fsecret"),
        format!("{MEDIA_PATH}/..%2F..%2Fsecret/content"),
    ] {
        let (status, body) = call(app, with_token(request("GET", &path), &live.alice)).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{path}: {body}");
        assert_error(&body, ERROR_CODE_NOT_FOUND);
    }

    // Delete removes both the row and the real file; subsequent reads are 404.
    let before = media_files(&live.media_root).len();
    let status = call_status(
        app,
        with_token(
            request("DELETE", &format!("{MEDIA_PATH}/{text_id}")),
            &live.alice,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert_eq!(media_files(&live.media_root).len(), before - 1);
    for path in [
        format!("{MEDIA_PATH}/{text_id}"),
        format!("{MEDIA_PATH}/{text_id}/content"),
    ] {
        let (status, body) = call(app, with_token(request("GET", &path), &live.alice)).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{path}: {body}");
        assert_error(&body, ERROR_CODE_NOT_FOUND);
    }
    let (status, body) = call(
        app,
        with_token(
            request("DELETE", &format!("{MEDIA_PATH}/{text_id}")),
            &live.alice,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    let (status, body) = call(app, with_token(request("GET", MEDIA_PATH), &live.alice)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["total"], 2);
    let ids: Vec<&str> = body["data"]["items"]
        .as_array()
        .expect("items")
        .iter()
        .map(|item| item["id"].as_str().expect("id"))
        .collect();
    assert!(ids.contains(&png_id.as_str()) && ids.contains(&text2_id.as_str()));
    assert!(!ids.contains(&text_id.as_str()));
}

#[tokio::test]
async fn validation_sniffing_size_limits_and_honest_errors() {
    let validation = authenticate(live("validation", 2 * 1024 * 1024, true)).await;
    let app = &validation.app;

    // Malformed JSON / shape / unknown fields are 400 and never create files.
    let malformed = [
        json!({ "filename": "a.txt", "mediaType": "text/plain" }),
        json!({ "filename": "a.txt", "mediaType": "text/plain", "dataBase64": "YQ==", "extra": 1 }),
        json!({ "filename": "a.txt", "mediaType": "text/plain", "dataBase64": 7 }),
        json!({ "filename": "a.txt", "mediaType": "text/plain", "dataBase64": "" }),
        json!({ "filename": "a.txt", "mediaType": "text/plain", "dataBase64": "abc" }),
        json!({ "filename": "a.txt", "mediaType": "text/plain", "dataBase64": "YW Jj" }),
        json!({ "filename": "a.txt", "mediaType": "text/plain", "dataBase64": "YWJ-" }),
        json!({ "filename": "a.txt", "mediaType": "text/plain", "dataBase64": "YR==" }),
        json!({ "filename": "a.txt", "mediaType": "text/plain", "dataBase64": "YWJ=" }),
    ];
    for body in malformed {
        let (status, response) = call(
            app,
            with_token(json_request("POST", MEDIA_PATH, &body), &validation.alice),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body} -> {response}");
        assert_eq!(response["success"], false, "{response}");
    }
    let (status, body) = call(
        app,
        with_token(
            Request::builder()
                .method("POST")
                .uri(MEDIA_PATH)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from("{not json"))
                .expect("request"),
            &validation.alice,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");

    // Disguised / disallowed types and bad filenames.
    let invalid_cases: Vec<(Value, &str)> = vec![
        (
            upload_body("text_as_png.png", "image/png", b"plain text"),
            "text declared as png",
        ),
        (
            upload_body("png_as_jpeg.jpg", "image/jpeg", &tiny_png()),
            "png declared as jpeg",
        ),
        (
            upload_body("png_as_text.txt", "text/plain", &tiny_png()),
            "png declared as text",
        ),
        (upload_body("x.svg", "image/svg+xml", b"<svg/>"), "svg type"),
        (
            upload_body("x.html", "text/html", b"<html></html>"),
            "html type",
        ),
        (
            upload_body("x.js", "application/javascript", b"alert(1)"),
            "js type",
        ),
        (
            upload_body("x.txt", "text/plain", b"<!doctype html><html></html>"),
            "html content as text",
        ),
        (
            upload_body("x.txt", "text/plain", b"<svg xmlns='x'></svg>"),
            "svg content as text",
        ),
        (
            upload_body("x.txt", "text/plain", &[0xC3, 0x28]),
            "invalid utf-8",
        ),
        (
            upload_body("x.txt", "text/plain", b"nul\0byte"),
            "nul in text",
        ),
        (upload_body("", "text/plain", b"x"), "empty filename"),
        (upload_body("a/b.txt", "text/plain", b"x"), "slash filename"),
        (
            upload_body("..\\evil.txt", "text/plain", b"x"),
            "backslash filename",
        ),
        (
            upload_body(&"a".repeat(256), "text/plain", b"x"),
            "long filename",
        ),
    ];
    for (body, label) in invalid_cases {
        let (status, response) = call(
            app,
            with_token(json_request("POST", MEDIA_PATH, &body), &validation.alice),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{label}: {response}");
        assert_eq!(response["success"], false, "{label}: {response}");
    }
    assert_eq!(
        media_files(&validation.media_root).len(),
        0,
        "invalid uploads leave no files"
    );

    // Decoded size over the 512 KiB media limit: 413 with a fixed message (never over-large JSON).
    let huge = vec![b'a'; MEDIA_MAX_BYTES + 1];
    let (status, body) = call(
        app,
        with_token(
            json_request(
                "POST",
                MEDIA_PATH,
                &upload_body("huge.txt", "text/plain", &huge),
            ),
            &validation.alice,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE, "{body}");
    assert_error(&body, ERROR_CODE_PAYLOAD_TOO_LARGE);
    assert_eq!(media_files(&validation.media_root).len(), 0);
    // 524289 bytes still encode to exactly the base64 ceiling (the last group is padded);
    // the decoded-length check in the handler is what rejects it as 413.
    assert_eq!(
        b64(&huge).len(),
        MEDIA_UPLOAD_MAX_BASE64_BYTES,
        "oversize decoded length is detected after strict base64 decoding"
    );

    // A valid PNG still uploads and round-trips after all rejected attempts.
    let (status, body) = upload(
        app,
        &validation.alice,
        "pixel.png",
        "image/png",
        &tiny_png(),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let id = body["data"]["id"].as_str().expect("id");
    let (status, body) = call(
        app,
        with_token(
            request("GET", &format!("{MEDIA_PATH}/{id}/content")),
            &validation.alice,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        decode_b64(body["data"]["dataBase64"].as_str().unwrap()),
        tiny_png()
    );

    // `/v1/media` has its own body limit: the full 512 KiB raw media size (≈699 KiB as
    // base64 + JSON) is reachable even with the generic 64 KiB default body cap, while other
    // routes keep that 64 KiB cap.
    let limited = authenticate(live("body-limit", 64 * 1024, true)).await;
    let sixty_kib = vec![b'a'; 60 * 1024];
    assert!(b64(&sixty_kib).len() > 64 * 1024);
    let (status, body) = call(
        &limited.app,
        with_token(
            json_request(
                "POST",
                MEDIA_PATH,
                &upload_body("sixty.txt", "text/plain", &sixty_kib),
            ),
            &limited.alice,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["data"]["size"], sixty_kib.len() as u64);
    assert_eq!(media_files(&limited.media_root).len(), 1);

    // Exactly 512 KiB of valid text is the real upper bound: body is under the media route
    // limit, the asset is stored, and the content round-trips byte-for-byte.
    let max_text = vec![b'a'; MEDIA_MAX_BYTES];
    let max_encoded = b64(&max_text);
    assert_eq!(max_encoded.len(), MEDIA_UPLOAD_MAX_BASE64_BYTES);
    assert!(
        max_encoded.len() + 256 < MEDIA_UPLOAD_BODY_MAX_BYTES,
        "JSON envelope headroom must leave the maximum base64 payload reachable"
    );
    let (status, body) = upload(
        &limited.app,
        &limited.alice,
        "max.txt",
        "text/plain",
        &max_text,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["data"]["size"], MEDIA_MAX_BYTES as u64);
    let max_id = body["data"]["id"].as_str().expect("max id").to_owned();
    let (status, body) = call(
        &limited.app,
        with_token(
            request("GET", &format!("{MEDIA_PATH}/{max_id}/content")),
            &limited.alice,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        decode_b64(body["data"]["dataBase64"].as_str().unwrap()),
        max_text
    );
    assert_eq!(media_files(&limited.media_root).len(), 2);

    // 512 KiB + 1 decoded byte still fits the route body cap but is rejected by the media
    // size check with 413 and the media-specific error.
    let over = vec![b'a'; MEDIA_MAX_BYTES + 1];
    let (status, body) = upload(
        &limited.app,
        &limited.alice,
        "over.txt",
        "text/plain",
        &over,
    )
    .await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE, "{body}");
    assert_error(&body, ERROR_CODE_PAYLOAD_TOO_LARGE);
    assert_eq!(media_files(&limited.media_root).len(), 2);

    // A body beyond the media route limit (600 KiB raw → ~800 KiB base64) is rejected at the
    // route layer with 413 before any decoding or storage.
    let way_over = vec![b'a'; 600 * 1024];
    assert!(b64(&way_over).len() > MEDIA_UPLOAD_BODY_MAX_BYTES);
    let (status, body) = upload(
        &limited.app,
        &limited.alice,
        "way-over.txt",
        "text/plain",
        &way_over,
    )
    .await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE, "{body}");
    assert_eq!(media_files(&limited.media_root).len(), 2);

    // Other routes still enforce the generic 64 KiB body cap (no accidental global relaxation).
    let oversized_agent = json!({
        "name": "too-big",
        "instructions": "a".repeat(70 * 1024),
    });
    let (status, body) = call(
        &limited.app,
        with_token(
            json_request("POST", "/v1/agents", &oversized_agent),
            &limited.alice,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE, "{body}");
    assert_error(&body, ERROR_CODE_PAYLOAD_TOO_LARGE);
}

#[tokio::test]
async fn missing_or_corrupt_files_fail_closed_and_delete_cleans_up() {
    let live = authenticate(live("integrity", 2 * 1024 * 1024, true)).await;
    let app = &live.app;
    let original = b"integrity matters".to_vec();
    let (status, body) = upload(app, &live.alice, "integrity.txt", "text/plain", &original).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let id = body["data"]["id"].as_str().expect("id").to_owned();
    let files = media_files(&live.media_root);
    assert_eq!(files.len(), 1);

    // Missing file: metadata/list stay readable, content is a real 500 (never empty/404).
    std::fs::remove_file(&files[0]).expect("remove blob");
    let (status, body) = call(
        app,
        with_token(
            request("GET", &format!("{MEDIA_PATH}/{id}/content")),
            &live.alice,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    assert_error(&body, ERROR_CODE_INTERNAL);
    assert!(
        !body
            .to_string()
            .contains(&live.media_root.display().to_string())
    );
    let (status, body) = call(
        app,
        with_token(request("GET", &format!("{MEDIA_PATH}/{id}")), &live.alice),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["id"], id.as_str());
    let (status, body) = call(app, with_token(request("GET", MEDIA_PATH), &live.alice)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["total"], 1);

    // Deleting a row whose file is already gone still cleans up the database row.
    let status = call_status(
        app,
        with_token(
            request("DELETE", &format!("{MEDIA_PATH}/{id}")),
            &live.alice,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, body) = call(
        app,
        with_token(request("GET", &format!("{MEDIA_PATH}/{id}")), &live.alice),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");

    // Corruption with the same file size is detected by the content digest.
    let (status, body) = upload(app, &live.alice, "integrity.txt", "text/plain", &original).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let id = body["data"]["id"].as_str().expect("id").to_owned();
    let files = media_files(&live.media_root);
    assert_eq!(files.len(), 1);
    let mut tampered = original.clone();
    tampered[0] ^= 0xFF;
    std::fs::write(&files[0], tampered).expect("tamper blob");
    let (status, body) = call(
        app,
        with_token(
            request("GET", &format!("{MEDIA_PATH}/{id}/content")),
            &live.alice,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    assert_error(&body, ERROR_CODE_INTERNAL);
    let status = call_status(
        app,
        with_token(
            request("DELETE", &format!("{MEDIA_PATH}/{id}")),
            &live.alice,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert_eq!(media_files(&live.media_root).len(), 0);
}

#[test]
fn media_root_configuration_requires_an_absolute_path() {
    let absolute = std::env::temp_dir().join("chiron-media-config-test");
    let absolute_text = absolute.to_string_lossy().to_string();
    let config = Config::from_lookup(|key| (key == ENV_MEDIA_ROOT).then(|| absolute_text.clone()))
        .expect("absolute media root parses");
    assert_eq!(config.media_root.as_deref(), Some(absolute.as_path()));
    assert!(
        Config::from_lookup(|key| (key == ENV_MEDIA_ROOT).then(|| "relative/media".to_owned()))
            .is_err()
    );
    assert!(
        Config::from_lookup(|key| (key == ENV_MEDIA_ROOT).then(String::new)).is_err(),
        "an explicitly empty media root is rejected, not silently treated as unset"
    );
    assert!(
        Config::from_lookup(|_| None)
            .expect("unset media root is valid")
            .media_root
            .is_none()
    );
}
