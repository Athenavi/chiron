//! `/v1/workspace/*` 集成测试：鉴权顺序、真实文件树/预览/保存、路径逃逸、符号链接逃逸、
//! 大小/文本限制、未配置工作区与角色权限。测试只使用临时工作区，不接触真实数据。

use std::fs;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use axum::Router;
use axum::body::Body;
use axum::extract::connect_info::MockConnectInfo;
use axum::http::{HeaderValue, Request, StatusCode, header};
use chiron_engine::workspace::{
    GIT_MAX_DIFF_BYTES, READ_FILE_MAX_BYTES, SEARCH_MAX_QUERY_BYTES,
    WORKSPACE_MUTATION_MAX_PATH_BYTES, WORKSPACE_MUTATION_MAX_SEGMENTS, WRITE_FILE_MAX_BYTES,
    Workspace,
};
use chiron_gateway::AppState;
use chiron_gateway::auth::NewUser;
use chiron_gateway::config::{
    Config, ERROR_CODE_BAD_REQUEST, ERROR_CODE_FILE_NOT_TEXT, ERROR_CODE_FILE_TOO_LARGE,
    ERROR_CODE_INVALID_WORKSPACE_PATH, ERROR_CODE_NOT_FOUND, ERROR_CODE_PAYLOAD_TOO_LARGE,
    ERROR_CODE_WORKSPACE_UNAVAILABLE, ROLE_READONLY,
};
use chiron_gateway::router::router;
use chiron_gateway::workspace::{
    ERROR_CODE_ALREADY_EXISTS, ERROR_CODE_GIT_UNAVAILABLE, ERROR_CODE_NOT_A_GIT_REPOSITORY,
    ERROR_CODE_NOT_EMPTY,
};
use http_body_util::BodyExt;
use serde_json::Value;
use tower::ServiceExt;

const LOOPBACK_PEER: &str = "127.0.0.1:50000";

/// 带清理的临时目录树。
struct TempTree {
    path: PathBuf,
}

impl TempTree {
    fn new(label: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|elapsed| elapsed.as_nanos())
            .unwrap_or(0);
        let path = std::env::temp_dir().join(format!(
            "chiron-gateway-workspace-{label}-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&path).expect("create temp root");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempTree {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

/// 在临时目录中准备一个真实工作区根与若干文件。
fn fixture(label: &str) -> (TempTree, PathBuf, Arc<Workspace>) {
    let tree = TempTree::new(label);
    let root = tree.path().join("workspace");
    fs::create_dir_all(root.join("src")).expect("create workspace src");
    fs::create_dir_all(root.join("empty-dir")).expect("create empty dir");
    fs::write(root.join("README.md"), "# Chiron fixture\n").expect("write README");
    fs::write(root.join("src").join("main.rs"), "fn main() {}\n").expect("write main.rs");
    fs::write(root.join("src").join("lib.rs"), "pub fn lib() {}\n").expect("write lib.rs");
    fs::write(root.join("big.txt"), vec![b'a'; READ_FILE_MAX_BYTES + 1])
        .expect("write oversized file");
    fs::write(root.join("binary.dat"), b"abc\0def").expect("write binary file");
    fs::write(root.join("invalid-utf8.txt"), [0xff, 0xfe]).expect("write invalid utf8 file");
    let workspace = Arc::new(Workspace::open_existing(&root).expect("open workspace fixture"));
    (tree, root, workspace)
}

fn router_for(state: AppState) -> Router {
    let addr: SocketAddr = LOOPBACK_PEER.parse().expect("loopback peer");
    router(state).layer(MockConnectInfo(addr))
}

fn request(method: &str, uri: &str) -> Request<Body> {
    Request::builder()
        .method(method)
        .uri(uri)
        .body(Body::empty())
        .expect("request builds")
}

fn with_token(mut request: Request<Body>, token: &str) -> Request<Body> {
    request.headers_mut().insert(
        header::AUTHORIZATION,
        HeaderValue::from_str(&format!("Bearer {token}")).expect("bearer header"),
    );
    request
}

fn user(email: &str, role: &str) -> NewUser {
    NewUser {
        email: email.to_owned(),
        username: String::new(),
        name: String::new(),
        role: role.to_owned(),
        password: None,
    }
}

async fn get(app: &Router, token: Option<&str>, uri: &str) -> (StatusCode, Value, String) {
    let mut request = request("GET", uri);
    if let Some(token) = token {
        request = with_token(request, token);
    }
    let response = app.clone().oneshot(request).await.expect("request");
    let status = response.status();
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("body collectable")
        .to_bytes();
    let text = String::from_utf8_lossy(&bytes).into_owned();
    let value: Value = serde_json::from_slice(&bytes).expect("body is JSON");
    (status, value, text)
}

/// Send a raw JSON body with `PUT`; `body` is used verbatim so tests can also send invalid UTF-8.
async fn put_bytes(
    app: &Router,
    token: Option<&str>,
    uri: &str,
    body: Vec<u8>,
) -> (StatusCode, Value, String) {
    let mut request = Request::builder()
        .method("PUT")
        .uri(uri)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body))
        .expect("request builds");
    if let Some(token) = token {
        request = with_token(request, token);
    }
    let response = app.clone().oneshot(request).await.expect("request");
    let status = response.status();
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("body collectable")
        .to_bytes();
    let text = String::from_utf8_lossy(&bytes).into_owned();
    let value: Value = serde_json::from_slice(&bytes).expect("body is JSON");
    (status, value, text)
}

async fn put_json(
    app: &Router,
    token: Option<&str>,
    uri: &str,
    content: &str,
) -> (StatusCode, Value, String) {
    put_bytes(
        app,
        token,
        uri,
        serde_json::to_vec(&serde_json::json!({ "content": content })).expect("encode body"),
    )
    .await
}

/// Send an arbitrary body with any method; used for the workbench create/rename/delete routes.
async fn send_body(
    app: &Router,
    method: &str,
    token: Option<&str>,
    uri: &str,
    body: Vec<u8>,
) -> (StatusCode, Value, String) {
    let mut request = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body))
        .expect("request builds");
    if let Some(token) = token {
        request = with_token(request, token);
    }
    let response = app.clone().oneshot(request).await.expect("request");
    let status = response.status();
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("body collectable")
        .to_bytes();
    let text = String::from_utf8_lossy(&bytes).into_owned();
    let value: Value = serde_json::from_slice(&bytes).expect("body is JSON");
    (status, value, text)
}

/// `POST` a JSON value.
async fn post_value(
    app: &Router,
    token: Option<&str>,
    uri: &str,
    body: Value,
) -> (StatusCode, Value, String) {
    send_body(
        app,
        "POST",
        token,
        uri,
        serde_json::to_vec(&body).expect("encode POST body"),
    )
    .await
}

/// `POST` the text-file create body `{"content": ...}`.
async fn post_content(
    app: &Router,
    token: Option<&str>,
    uri: &str,
    content: &str,
) -> (StatusCode, Value, String) {
    post_value(app, token, uri, serde_json::json!({ "content": content })).await
}

/// `POST` with no body (directory creation).
async fn post_empty(app: &Router, token: Option<&str>, uri: &str) -> (StatusCode, Value, String) {
    send_body(app, "POST", token, uri, Vec::new()).await
}

fn file_uri(path: &str) -> String {
    format!("/v1/workspace/file?path={}", encode_query_value(path))
}

fn directory_uri(path: &str) -> String {
    format!("/v1/workspace/directory?path={}", encode_query_value(path))
}

/// 直接通过认证存储创建用户并签发令牌，避免每个路由用例都做一次口令哈希。
struct Tokens {
    alice: String,
    guest: String,
    reader: String,
}

fn add_users(state: &AppState) -> Tokens {
    let alice_user = state
        .auth_store()
        .create_user(user("alice@example.com", "member"))
        .expect("create alice");
    let guest_user = state
        .auth_store()
        .create_user(user("guest@example.com", "guest"))
        .expect("create guest");
    let reader_user = state
        .auth_store()
        .create_user(user("reader@example.com", ROLE_READONLY))
        .expect("create readonly reader");
    Tokens {
        alice: state.auth_store().issue_token(&alice_user),
        guest: state.auth_store().issue_token(&guest_user),
        reader: state.auth_store().issue_token(&reader_user),
    }
}

/// 做最小百分号编码，只保留 RFC 3986 unreserved 字符；用于把临时绝对路径放进 query。
fn encode_query_value(value: &str) -> String {
    let mut encoded = String::new();
    for byte in value.as_bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                encoded.push(*byte as char);
            }
            _ => encoded.push_str(&format!("%{byte:02X}")),
        }
    }
    encoded
}

#[test]
fn workspace_api_requires_authentication_and_a_configured_root() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("test runtime");

    runtime.block_on(async {
        // 未配置工作区：未认证仍先 401；已认证返回明确的 503，不回退任何目录。
        let bare = AppState::new(Config::default());
        let bare_tokens = add_users(&bare);
        let app_without_workspace = router_for(bare);
        let (status, body, text) = get(&app_without_workspace, None, "/v1/workspace/tree").await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(body["code"], "unauthorized");
        let _ = text;

        let alice = bare_tokens.alice.as_str();
        for uri in [
            "/v1/workspace/tree",
            "/v1/workspace/tree?path=..%2F..%2Foutside&depth=99",
            "/v1/workspace/file?path=README.md",
        ] {
            let (status, body, _) = get(&app_without_workspace, Some(alice), uri).await;
            assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{uri}");
            assert_eq!(
                body["code"], ERROR_CODE_WORKSPACE_UNAVAILABLE,
                "{uri}: the endpoint must explain that no workspace is configured"
            );
            assert_eq!(body["success"], false);
        }

        // 配置了工作区：未认证/坏令牌 401，无 chat:read 的角色 403，成员与只读角色可读。
        let (_tree, _root, workspace) = fixture("auth");
        let state = AppState::new(Config::default()).with_workspace(workspace);
        let tokens = add_users(&state);
        let app = router_for(state);

        let (status, body, _) = get(&app, None, "/v1/workspace/tree").await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(body["code"], "unauthorized");
        let (status, body, _) = get(&app, Some("not-a-real-token"), "/v1/workspace/tree").await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(body["code"], "unauthorized");

        let guest = tokens.guest.as_str();
        let (status, body, _) = get(&app, Some(guest), "/v1/workspace/tree").await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(body["code"], "forbidden");
        let (status, _, _) = get(&app, Some(guest), "/v1/workspace/file?path=README.md").await;
        assert_eq!(status, StatusCode::FORBIDDEN);

        let alice = tokens.alice.as_str();
        let (status, body, _) = get(&app, Some(alice), "/v1/workspace/tree").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["success"], true);
        assert_eq!(body["data"]["path"], ".");

        let reader = tokens.reader.as_str();
        let (status, body, _) = get(&app, Some(reader), "/v1/workspace/file?path=README.md").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["data"]["content"], "# Chiron fixture\n");

        // 工作区路由路径是固定协议契约，不能由配置改名。
        let (_tree, _root, workspace) = fixture("fixed-path");
        let state = AppState::new(Config::default()).with_workspace(workspace);
        let tokens = add_users(&state);
        let app = router_for(state);
        let alice = tokens.alice.as_str();
        let (status, _, _) = get(&app, Some(alice), "/v1/workbench/tree").await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, _, _) = get(&app, Some(alice), "/v1/workspace/tree").await;
        assert_eq!(status, StatusCode::OK);
    });
}

#[test]
fn workspace_tree_and_preview_are_real_and_bounded() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("test runtime");

    runtime.block_on(async {
        let (_tree, root, workspace) = fixture("read");
        let host_root = workspace.root().to_string_lossy().into_owned();
        let normalized_root = root.to_string_lossy().into_owned();
        let state = AppState::new(Config::default()).with_workspace(workspace);
        let tokens = add_users(&state);
        let app = router_for(state);
        let alice = tokens.alice.as_str();

        // 根目录：真实条目、类型与大小，按名称排序。
        let (status, body, text) = get(&app, Some(alice), "/v1/workspace/tree").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["data"]["path"], ".");
        assert_eq!(body["data"]["depth"], 1);
        assert_eq!(body["data"]["limit"], 100);
        let names: Vec<&str> = body["data"]["entries"]
            .as_array()
            .expect("entries array")
            .iter()
            .map(|entry| entry["name"].as_str().expect("entry name"))
            .collect();
        assert_eq!(
            names,
            [
                "README.md",
                "big.txt",
                "binary.dat",
                "empty-dir",
                "invalid-utf8.txt",
                "src",
            ]
        );
        let readme = &body["data"]["entries"][0];
        assert_eq!(readme["type"], "file");
        assert_eq!(readme["path"], "README.md");
        assert_eq!(readme["size"], "# Chiron fixture\n".len() as u64);
        let src = &body["data"]["entries"][5];
        assert_eq!(src["type"], "directory");
        assert!(src.get("size").is_none());
        assert!(
            !text.contains(&host_root),
            "host absolute root must not leak"
        );
        assert!(!text.contains(&normalized_root));

        // 真实子目录与深度列举。
        let (status, body, _) = get(&app, Some(alice), "/v1/workspace/tree?path=src").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["data"]["path"], "src");
        assert_eq!(body["data"]["entries"][0]["path"], "src/lib.rs");
        assert_eq!(body["data"]["entries"][1]["path"], "src/main.rs");
        let (status, body, _) = get(&app, Some(alice), "/v1/workspace/tree?path=.%2Fsrc").await;
        assert_eq!(status, StatusCode::OK, "a benign ./ prefix is normalized");
        assert_eq!(body["data"]["path"], "src");
        let (status, body, _) = get(
            &app,
            Some(alice),
            "/v1/workspace/tree?path=.&depth=2&limit=200",
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["data"]["depth"], 2);
        assert!(
            body["data"]["entries"]
                .as_array()
                .expect("entries")
                .iter()
                .any(|entry| entry["path"] == "src/main.rs"),
            "depth 2 must include nested files"
        );

        // 真实文本预览。
        let (status, body, text) =
            get(&app, Some(alice), "/v1/workspace/file?path=src%2Fmain.rs").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["data"]["content"], "fn main() {}\n");
        assert_eq!(body["data"]["path"], "src/main.rs");
        assert_eq!(body["data"]["bytes"], "fn main() {}\n".len());
        assert_eq!(body["data"]["limit"], READ_FILE_MAX_BYTES);
        assert!(!text.contains(&host_root));

        // 非法查询参数。
        for (uri, expected_code) in [
            ("/v1/workspace/tree?depth=0", ERROR_CODE_BAD_REQUEST),
            ("/v1/workspace/tree?depth=4", ERROR_CODE_BAD_REQUEST),
            ("/v1/workspace/tree?depth=abc", ERROR_CODE_BAD_REQUEST),
            ("/v1/workspace/tree?limit=0", ERROR_CODE_BAD_REQUEST),
            ("/v1/workspace/tree?limit=501", ERROR_CODE_BAD_REQUEST),
            (
                "/v1/workspace/tree?path=",
                ERROR_CODE_INVALID_WORKSPACE_PATH,
            ),
            ("/v1/workspace/file", ERROR_CODE_BAD_REQUEST),
            ("/v1/workspace/file?path=", ERROR_CODE_BAD_REQUEST),
        ] {
            let (status, body, _) = get(&app, Some(alice), uri).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{uri}");
            assert_eq!(body["code"], expected_code, "{uri}");
        }

        // 路径逃逸（父目录、绝对路径、NUL）一律 400，且不包含工作区外内容。
        let absolute = encode_query_value(&root.join("README.md").to_string_lossy());
        for uri in [
            "/v1/workspace/tree?path=..%2Foutside".to_owned(),
            "/v1/workspace/tree?path=src%2F..%2F..%2Foutside".to_owned(),
            format!("/v1/workspace/tree?path={absolute}"),
            "/v1/workspace/file?path=..%2Foutside%2Fsecret.txt".to_owned(),
            format!("/v1/workspace/file?path={absolute}"),
            "/v1/workspace/file?path=a%00b".to_owned(),
        ] {
            let (status, body, text) = get(&app, Some(alice), &uri).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{uri}");
            assert_eq!(body["code"], ERROR_CODE_INVALID_WORKSPACE_PATH, "{uri}");
            assert!(!text.contains(&host_root), "{uri}: host path leaked");
        }

        // 不存在 / 目标类型不符。
        for (uri, status_code, code) in [
            (
                "/v1/workspace/tree?path=missing",
                StatusCode::NOT_FOUND,
                ERROR_CODE_NOT_FOUND,
            ),
            (
                "/v1/workspace/file?path=missing.md",
                StatusCode::NOT_FOUND,
                ERROR_CODE_NOT_FOUND,
            ),
            (
                "/v1/workspace/tree?path=README.md",
                StatusCode::BAD_REQUEST,
                ERROR_CODE_INVALID_WORKSPACE_PATH,
            ),
        ] {
            let (status, body, _) = get(&app, Some(alice), uri).await;
            assert_eq!(status, status_code, "{uri}");
            assert_eq!(body["code"], code, "{uri}");
        }

        // 大小与文本限制是真实的引擎上限，而不是假成功。
        let (status, body, _) = get(&app, Some(alice), "/v1/workspace/file?path=big.txt").await;
        assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
        assert_eq!(body["code"], ERROR_CODE_FILE_TOO_LARGE);
        for uri in [
            "/v1/workspace/file?path=binary.dat",
            "/v1/workspace/file?path=invalid-utf8.txt",
            "/v1/workspace/file?path=src",
        ] {
            let (status, body, _) = get(&app, Some(alice), uri).await;
            assert_eq!(status, StatusCode::UNSUPPORTED_MEDIA_TYPE, "{uri}");
            assert_eq!(body["code"], ERROR_CODE_FILE_NOT_TEXT, "{uri}");
        }

        // 工作区文件没有被读取操作修改。
        assert_eq!(
            fs::read_to_string(root.join("README.md")).expect("read fixture README"),
            "# Chiron fixture\n"
        );

        // 写入必须携带完整请求体；空体或缺少 content 不是成功的保存。
        let (status, body, _) = put_bytes(
            &app,
            Some(alice),
            "/v1/workspace/file?path=README.md",
            Vec::new(),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["code"], ERROR_CODE_BAD_REQUEST);
    });
}

#[test]
fn workspace_write_requires_chat_write_and_a_configured_workspace() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("test runtime");

    runtime.block_on(async {
        let (_tree, root, workspace) = fixture("write-auth");
        let state = AppState::new(Config::default()).with_workspace(workspace);
        let tokens = add_users(&state);
        let owner = state
            .auth_store()
            .create_user(user("owner-write@example.com", "owner"))
            .expect("create owner");
        let owner_token = state.auth_store().issue_token(&owner);
        let admin = state
            .auth_store()
            .create_user(user("admin-write@example.com", "admin"))
            .expect("create admin");
        let admin_token = state.auth_store().issue_token(&admin);
        let app = router_for(state);
        let uri = "/v1/workspace/file?path=README.md";
        let original = fs::read_to_string(root.join("README.md")).expect("read original");

        // 未认证 / 坏令牌：401，且不修改文件。
        for token in [None, Some("not-a-real-token")] {
            let (status, body, text) = put_json(&app, token, uri, "should not be written").await;
            assert_eq!(status, StatusCode::UNAUTHORIZED);
            assert_eq!(body["code"], "unauthorized");
            assert!(!text.contains("should not be written"));
        }

        // 缺少 chat:write 的 guest 与只读账号：403。
        for token in [tokens.guest.as_str(), tokens.reader.as_str()] {
            let (status, body, _) = put_json(&app, Some(token), uri, "forbidden write").await;
            assert_eq!(status, StatusCode::FORBIDDEN);
            assert_eq!(body["code"], "forbidden");
        }
        assert_eq!(
            fs::read_to_string(root.join("README.md")).expect("read unchanged"),
            original,
            "401/403 writes must not change the workspace"
        );

        // owner / admin / member 都拥有 chat:write，写入真实落盘。
        for (label, token) in [
            ("owner", owner_token.as_str()),
            ("admin", admin_token.as_str()),
            ("member", tokens.alice.as_str()),
        ] {
            let content = format!("# saved by {label}\n");
            let (status, body, _) = put_json(&app, Some(token), uri, &content).await;
            assert_eq!(status, StatusCode::OK, "{label}");
            assert_eq!(body["success"], true, "{label}");
            assert_eq!(body["data"]["path"], "README.md", "{label}");
            assert_eq!(body["data"]["content"], content, "{label}");
            assert_eq!(body["data"]["bytes"], content.len(), "{label}");
            assert_eq!(
                fs::read_to_string(root.join("README.md")).expect("read saved"),
                content,
                "{label}"
            );
        }

        // 未配置工作区：已认证且有 chat:write 也返回 503；未认证仍先 401。
        let bare = AppState::new(Config::default());
        let bare_tokens = add_users(&bare);
        let bare_app = router_for(bare);
        let (status, body, _) = put_json(
            &bare_app,
            Some(bare_tokens.alice.as_str()),
            uri,
            "no workspace",
        )
        .await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(body["code"], ERROR_CODE_WORKSPACE_UNAVAILABLE);
        let (status, body, _) = put_json(&bare_app, None, uri, "no token").await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(body["code"], "unauthorized");
    });
}

#[test]
fn workspace_write_is_real_atomic_text_and_bounded() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("test runtime");

    runtime.block_on(async {
        let (_tree, root, workspace) = fixture("write");
        let host_root = workspace.root().to_string_lossy().into_owned();
        // 提高网关请求体上限，直接验证引擎的 256 KiB 写入上限，而不是只验证 64 KiB 的默认层。
        let state = AppState::new(Config {
            max_body_bytes: 512 * 1024,
            ..Config::default()
        })
        .with_workspace(workspace.clone());
        let tokens = add_users(&state);
        let app = router_for(state);
        let alice = tokens.alice.as_str();
        let uri = "/v1/workspace/file?path=README.md";

        // 成功写入：返回重新读取的真实文件，磁盘上的内容也真实改变。
        let updated = "# 更新\nline 2\n";
        let (status, body, text) = put_json(&app, Some(alice), uri, updated).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["success"], true);
        assert_eq!(body["data"]["path"], "README.md");
        assert_eq!(body["data"]["content"], updated);
        assert_eq!(body["data"]["bytes"], updated.len());
        assert_eq!(body["data"]["limit"], READ_FILE_MAX_BYTES);
        assert!(!text.contains(&host_root), "host root must not leak");
        assert_eq!(
            fs::read_to_string(root.join("README.md")).expect("read saved README"),
            updated
        );
        let leftover = fs::read_dir(&root)
            .expect("read workspace root")
            .filter_map(Result::ok)
            .filter(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with(".README.md.tmp-")
            })
            .count();
        assert_eq!(leftover, 0, "atomic write must clean its temporary file");
        let (status, body, _) = get(&app, Some(alice), "/v1/workspace/file?path=README.md").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["data"]["content"], updated);

        // 请求体契约：未知字段、缺少 content、非法 UTF-8 都是 400，且不改文件。
        let (status, body, _) = put_bytes(
            &app,
            Some(alice),
            uri,
            br#"{"content":"x","path":"../escape.txt"}"#.to_vec(),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["code"], ERROR_CODE_BAD_REQUEST);
        let (status, body, _) = put_bytes(&app, Some(alice), uri, br#"{}"#.to_vec()).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["code"], ERROR_CODE_BAD_REQUEST);
        let (status, body, _) = put_bytes(&app, Some(alice), uri, vec![0xff, 0xfe]).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["code"], ERROR_CODE_BAD_REQUEST);
        assert_eq!(
            fs::read_to_string(root.join("README.md")).expect("read README"),
            updated
        );

        // 目标不存在 / 非文本目标 / 内容含 NUL：都不是成功写入。
        let (status, body, _) = put_json(
            &app,
            Some(alice),
            "/v1/workspace/file?path=missing.md",
            "new file",
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body["code"], ERROR_CODE_NOT_FOUND);
        let (status, body, _) = put_json(
            &app,
            Some(alice),
            "/v1/workspace/file?path=binary.dat",
            "text over binary",
        )
        .await;
        assert_eq!(status, StatusCode::UNSUPPORTED_MEDIA_TYPE);
        assert_eq!(body["code"], ERROR_CODE_FILE_NOT_TEXT);
        assert_eq!(
            fs::read(root.join("binary.dat")).expect("read binary fixture"),
            b"abc\0def"
        );
        let (status, body, _) = put_json(&app, Some(alice), uri, "a\0b").await;
        assert_eq!(status, StatusCode::UNSUPPORTED_MEDIA_TYPE);
        assert_eq!(body["code"], ERROR_CODE_FILE_NOT_TEXT);
        assert_eq!(
            fs::read_to_string(root.join("README.md")).expect("read README"),
            updated
        );
        let (status, body, _) =
            put_json(&app, Some(alice), "/v1/workspace/file?path=src", "x").await;
        assert_eq!(status, StatusCode::UNSUPPORTED_MEDIA_TYPE);
        assert_eq!(body["code"], ERROR_CODE_FILE_NOT_TEXT);

        // 超过引擎写入上限（256 KiB）：413 file_too_large，原文件保持原样。
        let oversized = "x".repeat(WRITE_FILE_MAX_BYTES + 1);
        let (status, body, _) = put_json(&app, Some(alice), uri, &oversized).await;
        assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
        assert_eq!(body["code"], ERROR_CODE_FILE_TOO_LARGE);
        assert_eq!(
            fs::read_to_string(root.join("README.md")).expect("read README"),
            updated
        );

        // 恰好上限：真实写入并完整重新读取。
        fs::write(root.join("exact.txt"), "old").expect("write exact fixture");
        let exact = "z".repeat(WRITE_FILE_MAX_BYTES);
        let (status, body, _) = put_json(
            &app,
            Some(alice),
            "/v1/workspace/file?path=exact.txt",
            &exact,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["data"]["bytes"], WRITE_FILE_MAX_BYTES);
        assert_eq!(body["data"]["content"], exact);
        assert_eq!(
            fs::read(root.join("exact.txt")).expect("read exact file"),
            exact.as_bytes()
        );

        // 默认 64 KiB 请求体上限仍先拦截：超过时是通用的 payload_too_large。
        let default_state = AppState::new(Config::default()).with_workspace(workspace);
        let default_tokens = add_users(&default_state);
        let default_app = router_for(default_state);
        let (status, body, _) = put_json(
            &default_app,
            Some(default_tokens.alice.as_str()),
            "/v1/workspace/file?path=exact.txt",
            &"y".repeat(64 * 1024),
        )
        .await;
        assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
        assert_eq!(body["code"], ERROR_CODE_PAYLOAD_TOO_LARGE);
        assert_eq!(
            fs::read(root.join("exact.txt")).expect("read exact file"),
            exact.as_bytes()
        );

        // 允许用空内容清空一个文本文件，返回的仍是真实空文件。
        let (status, body, _) = put_json(&app, Some(alice), uri, "").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["data"]["content"], "");
        assert_eq!(body["data"]["bytes"], 0);
        assert_eq!(
            fs::read_to_string(root.join("README.md")).expect("read emptied README"),
            ""
        );
    });
}

#[cfg(not(windows))]
fn create_file_link(original: &Path, link: &Path) -> bool {
    std::os::unix::fs::symlink(original, link).is_ok()
}

#[cfg(windows)]
fn create_file_link(original: &Path, link: &Path) -> bool {
    std::os::windows::fs::symlink_file(original, link).is_ok()
}

#[cfg(not(windows))]
fn create_dir_link(target: &Path, link: &Path) -> bool {
    std::os::unix::fs::symlink(target, link).is_ok()
}

#[cfg(windows)]
fn create_dir_link(target: &Path, link: &Path) -> bool {
    if std::os::windows::fs::symlink_dir(target, link).is_ok() {
        return true;
    }
    // 目录联接（junction）不需要管理员权限，用来验证同样的逃逸边界。
    let status = std::process::Command::new("cmd")
        .args(["/C", "mklink", "/J"])
        .arg(link)
        .arg(target)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
    matches!(status, Ok(status) if status.success()) && link.exists()
}

#[test]
fn workspace_api_does_not_follow_links_out_of_the_configured_root() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("test runtime");

    runtime.block_on(async {
        let (tree, root, workspace) = fixture("links");
        let outside = tree.path().join("outside");
        fs::create_dir_all(&outside).expect("create outside dir");
        fs::write(outside.join("secret.txt"), "OUTSIDE-SECRET-MARKER").expect("write secret");

        let file_link = root.join("escape-file.txt");
        let file_linked = create_file_link(&outside.join("secret.txt"), &file_link);
        let dir_link = root.join("escape-dir");
        let dir_linked = create_dir_link(&outside, &dir_link);
        if !file_linked && !dir_linked {
            eprintln!("skipping link assertions: this host cannot create symlinks or junctions");
            return;
        }

        let state = AppState::new(Config::default()).with_workspace(workspace);
        let tokens = add_users(&state);
        let app = router_for(state);
        let alice = tokens.alice.as_str();

        // 列举根目录：链接仍作为条目出现，但绝不向下进入。
        let (status, body, text) = get(&app, Some(alice), "/v1/workspace/tree?depth=3").await;
        assert_eq!(status, StatusCode::OK);
        assert!(!text.contains("OUTSIDE-SECRET-MARKER"));
        assert!(!text.contains("secret.txt"));
        if file_linked {
            let entry = body["data"]["entries"]
                .as_array()
                .expect("entries")
                .iter()
                .find(|entry| entry["name"] == "escape-file.txt")
                .expect("file symlink listed");
            assert_eq!(entry["type"], "symlink");
            assert!(entry.get("size").is_none());
        }

        if file_linked {
            let (status, body, text) =
                get(&app, Some(alice), "/v1/workspace/file?path=escape-file.txt").await;
            assert_eq!(status, StatusCode::BAD_REQUEST);
            assert_eq!(body["code"], ERROR_CODE_INVALID_WORKSPACE_PATH);
            assert!(!text.contains("OUTSIDE-SECRET-MARKER"));
        }
        if dir_linked {
            for uri in [
                "/v1/workspace/tree?path=escape-dir",
                "/v1/workspace/file?path=escape-dir%2Fsecret.txt",
            ] {
                let (status, body, text) = get(&app, Some(alice), uri).await;
                assert_eq!(status, StatusCode::BAD_REQUEST, "{uri}");
                assert_eq!(body["code"], ERROR_CODE_INVALID_WORKSPACE_PATH, "{uri}");
                assert!(!text.contains("OUTSIDE-SECRET-MARKER"), "{uri}");
            }
        }

        // 搜索同样不跟随链接：遍历时跳过，显式指向链接目标时 400，且不回显工作区外内容。
        let (status, body, text) = get(
            &app,
            Some(alice),
            "/v1/workspace/search?query=OUTSIDE-SECRET",
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert!(
            body["data"]["matches"]
                .as_array()
                .expect("matches")
                .is_empty(),
            "search must not follow links: {body}"
        );
        assert!(
            !text.contains("OUTSIDE-SECRET-MARKER"),
            "search leaked outside content: {text}"
        );
        let mut search_link_uris = Vec::new();
        if file_linked {
            search_link_uris.push("/v1/workspace/search?query=outside&path=escape-file.txt");
        }
        if dir_linked {
            search_link_uris.push("/v1/workspace/search?query=outside&path=escape-dir");
            search_link_uris
                .push("/v1/workspace/search?query=outside&path=escape-dir%2Fsecret.txt");
        }
        for uri in search_link_uris {
            let (status, body, text) = get(&app, Some(alice), uri).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{uri}");
            assert_eq!(body["code"], ERROR_CODE_INVALID_WORKSPACE_PATH, "{uri}");
            assert!(!text.contains("OUTSIDE-SECRET-MARKER"), "{uri}");
        }

        // 工作区内部正常文件仍可读取。
        let (status, body, _) = get(&app, Some(alice), "/v1/workspace/file?path=README.md").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["data"]["content"], "# Chiron fixture\n");
    });
}

#[test]
fn workspace_reads_lists_and_puts_reject_sensitive_paths_without_modification() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("test runtime");

    runtime.block_on(async {
        let (_tree, root, workspace) = fixture("sensitive-put");
        let host_root = workspace.root().to_string_lossy().into_owned();
        let sensitive = [
            (".git/config", "GIT-CONFIG-SECRET-MARKER"),
            (".env", "ENV-SECRET-MARKER"),
            (".ssh/id_rsa", "SSH-SECRET-MARKER"),
            ("secrets.json", "SECRETS-SECRET-MARKER"),
            ("foo.pem", "PEM-SECRET-MARKER"),
            ("notes/.env", "NESTED-ENV-SECRET-MARKER"),
        ];
        for &(path, marker) in &sensitive {
            let target = root.join(path);
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent).expect("create sensitive parent");
            }
            fs::write(&target, marker).expect("write sensitive fixture");
        }
        let state = AppState::new(Config::default()).with_workspace(workspace);
        let tokens = add_users(&state);
        let app = router_for(state);
        let alice = tokens.alice.as_str();

        // 目录树隐藏全部敏感目录与文件；普通文件仍可列出。
        let (status, body, text) =
            get(&app, Some(alice), "/v1/workspace/tree?depth=3&limit=200").await;
        assert_eq!(status, StatusCode::OK, "{text}");
        assert_eq!(body["success"], true);
        let paths: Vec<&str> = body["data"]["entries"]
            .as_array()
            .expect("entries array")
            .iter()
            .filter_map(|entry| entry["path"].as_str())
            .collect();
        assert!(paths.contains(&"README.md"), "{paths:?}");
        assert!(paths.contains(&"src/main.rs"), "{paths:?}");
        assert!(!text.contains(&host_root), "host root leaked: {text}");
        for &(path, marker) in &sensitive {
            assert!(!text.contains(path), "{path} leaked in tree: {text}");
            assert!(!text.contains(marker), "sensitive content leaked in tree");
        }

        // 显式列举敏感目录同样被拒绝，不回显敏感内容或宿主路径。
        for path in [".git", ".ssh"] {
            let uri = format!("/v1/workspace/tree?path={}", encode_query_value(path));
            let (status, body, text) = get(&app, Some(alice), &uri).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{path}: {text}");
            assert_eq!(
                body["code"], ERROR_CODE_INVALID_WORKSPACE_PATH,
                "{path}: {text}"
            );
            assert!(!text.contains(&host_root), "{path}: {text}");
            assert!(!text.contains("SECRET-MARKER"), "{path}: {text}");
        }

        // GET 读取与 PUT 写入对同一组敏感文件都必须 400，文件内容保持不变。
        for &(path, marker) in &sensitive {
            let uri = file_uri(path);
            let (status, body, text) = get(&app, Some(alice), &uri).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{path}: {text}");
            assert_eq!(
                body["code"], ERROR_CODE_INVALID_WORKSPACE_PATH,
                "{path}: {text}"
            );
            assert!(!text.contains(&host_root), "{path}: {text}");
            assert!(!text.contains(marker), "{path}: {text}");

            let replacement = format!("PUT-OVERWRITE-{marker}");
            let (status, body, text) = put_json(&app, Some(alice), &uri, &replacement).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{path}: {text}");
            assert_eq!(
                body["code"], ERROR_CODE_INVALID_WORKSPACE_PATH,
                "{path}: {text}"
            );
            assert!(!text.contains(&host_root), "{path}: {text}");
            assert!(!text.contains(marker), "{path}: {text}");
            assert!(!text.contains(&replacement), "{path}: {text}");
            assert_eq!(
                fs::read_to_string(root.join(path)).expect("read sensitive fixture"),
                marker,
                "{path} must not be modified by PUT"
            );
        }

        // 普通文件读取与 PUT 仍然正常。
        let (status, body, _) = get(&app, Some(alice), "/v1/workspace/file?path=README.md").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["data"]["content"], "# Chiron fixture\n");
        let (status, body, _) = put_json(
            &app,
            Some(alice),
            "/v1/workspace/file?path=README.md",
            "# ordinary update\n",
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["data"]["content"], "# ordinary update\n");
        assert_eq!(
            fs::read_to_string(root.join("README.md")).expect("read ordinary file"),
            "# ordinary update\n"
        );
    });
}

#[test]
fn workspace_write_never_follows_links_or_escapes_the_root() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("test runtime");

    runtime.block_on(async {
        let (tree, root, workspace) = fixture("write-links");
        let outside = tree.path().join("outside");
        fs::create_dir_all(&outside).expect("create outside dir");
        let outside_file = outside.join("secret.txt");
        fs::write(&outside_file, "OUTSIDE-SECRET-MARKER").expect("write secret");

        let file_link = root.join("escape-file.txt");
        let file_linked = create_file_link(&outside_file, &file_link);
        let internal_link = root.join("internal-link.txt");
        let internal_linked = create_file_link(&root.join("README.md"), &internal_link);
        let dir_link = root.join("escape-dir");
        let dir_linked = create_dir_link(&outside, &dir_link);

        let state = AppState::new(Config::default()).with_workspace(workspace);
        let tokens = add_users(&state);
        let app = router_for(state);
        let alice = tokens.alice.as_str();
        let original_readme = fs::read_to_string(root.join("README.md")).expect("read README");

        // 相对逃逸、绝对路径、NUL 与 Windows 保留名：一律 400，不触碰工作区外文件。
        let absolute = root.join("README.md").to_string_lossy().into_owned();
        for path in [
            "../outside.txt".to_owned(),
            "src/../../outside/secret.txt".to_owned(),
            "..\\outside.txt".to_owned(),
            absolute,
            "a\0b".to_owned(),
            "CON".to_owned(),
            "src/COM1.txt".to_owned(),
        ] {
            let uri = format!("/v1/workspace/file?path={}", encode_query_value(&path));
            let (status, body, text) = put_json(&app, Some(alice), &uri, "escaped write").await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{path:?}");
            assert_eq!(body["code"], ERROR_CODE_INVALID_WORKSPACE_PATH, "{path:?}");
            assert!(!text.contains("escaped write"), "{path:?}");
            assert!(!text.contains("OUTSIDE-SECRET-MARKER"), "{path:?}");
        }
        assert_eq!(
            fs::read_to_string(&outside_file).expect("read secret"),
            "OUTSIDE-SECRET-MARKER"
        );
        assert!(!outside.join("outside.txt").exists());
        assert_eq!(
            fs::read_to_string(root.join("README.md")).expect("read README"),
            original_readme
        );

        // 工作区内的链接（即使指向工作区内）也拒绝作为写入目标。
        if file_linked {
            let (status, body, text) = put_json(
                &app,
                Some(alice),
                "/v1/workspace/file?path=escape-file.txt",
                "pwned",
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST);
            assert_eq!(body["code"], ERROR_CODE_INVALID_WORKSPACE_PATH);
            assert!(!text.contains("OUTSIDE-SECRET-MARKER"));
            assert_eq!(
                fs::read_to_string(&outside_file).expect("read secret"),
                "OUTSIDE-SECRET-MARKER"
            );
            assert!(
                fs::symlink_metadata(&file_link)
                    .expect("file link metadata")
                    .file_type()
                    .is_symlink(),
                "the link itself must not be replaced"
            );
        }
        if internal_linked {
            let (status, body, _) = put_json(
                &app,
                Some(alice),
                "/v1/workspace/file?path=internal-link.txt",
                "through internal link",
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST);
            assert_eq!(body["code"], ERROR_CODE_INVALID_WORKSPACE_PATH);
            assert_eq!(
                fs::read_to_string(root.join("README.md")).expect("read README"),
                original_readme,
                "writes must not go through an internal symlink either"
            );
        }
        if dir_linked {
            let (status, body, text) = put_json(
                &app,
                Some(alice),
                "/v1/workspace/file?path=escape-dir%2Fsecret.txt",
                "pwned",
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST);
            assert_eq!(body["code"], ERROR_CODE_INVALID_WORKSPACE_PATH);
            assert!(!text.contains("OUTSIDE-SECRET-MARKER"));
            assert_eq!(
                fs::read_to_string(&outside_file).expect("read secret"),
                "OUTSIDE-SECRET-MARKER"
            );
        }

        if !file_linked && !dir_linked && !internal_linked {
            eprintln!(
                "skipping link write assertions: this host cannot create symlinks or junctions"
            );
        }

        // 普通工作区文件仍可正常保存。
        let (status, body, _) = put_json(
            &app,
            Some(alice),
            "/v1/workspace/file?path=README.md",
            "# still editable\n",
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["data"]["content"], "# still editable\n");
        assert_eq!(
            fs::read_to_string(root.join("README.md")).expect("read README"),
            "# still editable\n"
        );
    });
}

/// 读取宿主机上 git 是否可用（不修改测试进程环境）。
fn git_available() -> bool {
    Command::new("git")
        .arg("--version")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", null_device())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

fn null_device() -> &'static str {
    if cfg!(windows) { "NUL" } else { "/dev/null" }
}

/// 在测试用临时仓库中运行 git；隔离全局/系统配置与外部 Git 环境。
fn git(root: &Path, args: &[&str]) -> bool {
    Command::new("git")
        .arg("-C")
        .arg(root)
        .args(args)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", null_device())
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

fn init_git_repo(root: &Path) -> bool {
    git(root, &["init", "-q"])
        && git(root, &["config", "user.name", "Chiron Test"])
        && git(
            root,
            &["config", "user.email", "chiron-test@example.invalid"],
        )
        && git(root, &["config", "commit.gpgsign", "false"])
        && git(root, &["config", "core.autocrlf", "false"])
}

#[test]
fn workspace_search_requires_read_auth_and_hides_sensitive_matches() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("test runtime");

    runtime.block_on(async {
        // 未配置工作区：未认证先 401，已认证后 503，不回退到任何目录。
        let bare = AppState::new(Config::default());
        let bare_tokens = add_users(&bare);
        let bare_app = router_for(bare);
        let (status, body, _) = get(&bare_app, None, "/v1/workspace/search?query=needle").await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(body["code"], "unauthorized");
        let (status, body, _) = get(
            &bare_app,
            Some(bare_tokens.alice.as_str()),
            "/v1/workspace/search?query=needle",
        )
        .await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(body["code"], ERROR_CODE_WORKSPACE_UNAVAILABLE);

        let (_tree, root, workspace) = fixture("search");
        let host_root = workspace.root().to_string_lossy().into_owned();
        fs::write(
            root.join("src").join("main.rs"),
            "fn main() {\n    let Needle = 1;\n}\n",
        )
        .expect("write source");
        fs::create_dir_all(root.join("notes")).expect("create notes dir");
        fs::write(
            root.join("notes").join("search-me.txt"),
            "needle-content-marker\n",
        )
        .expect("write notes");
        // 敏感路径：内容同样命中查询，但文件名与内容都不得进入响应。
        fs::write(root.join(".env"), "API_TOKEN=needle-secret-value\n").expect("write env");
        fs::create_dir_all(root.join(".git")).expect("create .git dir");
        fs::write(
            root.join(".git").join("config"),
            "[core]\n\tmarker = needle-in-git\n",
        )
        .expect("write git config");
        fs::create_dir_all(root.join(".ssh")).expect("create .ssh dir");
        fs::write(root.join(".ssh").join("id_rsa"), "needle-in-ssh\n").expect("write key");
        fs::create_dir_all(root.join("keys")).expect("create keys dir");
        fs::write(root.join("keys").join("server.key"), "needle-in-key\n").expect("write key");
        fs::write(root.join("credentials.json"), "needle-creds\n").expect("write creds");

        let state = AppState::new(Config::default()).with_workspace(workspace);
        let tokens = add_users(&state);
        let app = router_for(state);
        let alice = tokens.alice.as_str();

        // 认证/RBAC：未认证/坏令牌 401，无 chat:read 403；只读角色可搜索。
        for token in [None, Some("not-a-real-token")] {
            let (status, body, _) = get(&app, token, "/v1/workspace/search?query=needle").await;
            assert_eq!(status, StatusCode::UNAUTHORIZED);
            assert_eq!(body["code"], "unauthorized");
        }
        let (status, body, _) = get(
            &app,
            Some(tokens.guest.as_str()),
            "/v1/workspace/search?query=needle",
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(body["code"], "forbidden");

        let (status, body, text) = get(
            &app,
            Some(tokens.reader.as_str()),
            "/v1/workspace/search?query=needle",
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{text}");
        assert_eq!(body["success"], true);
        assert_eq!(body["data"]["query"], "needle");
        assert_eq!(body["data"]["path"], ".");
        assert_eq!(body["data"]["case_sensitive"], false);
        assert_eq!(body["data"]["truncated"], false);
        assert!(
            body["data"]["files_scanned"]
                .as_u64()
                .expect("files scanned")
                >= 2,
            "{body}"
        );
        let matches = body["data"]["matches"].as_array().expect("matches array");
        let source = matches
            .iter()
            .find(|item| item["path"] == "src/main.rs")
            .unwrap_or_else(|| panic!("missing source content match: {body}"));
        assert_eq!(source["kind"], "content");
        assert_eq!(source["line"], 2);
        assert!(
            source["text"]
                .as_str()
                .expect("matched line")
                .contains("let Needle")
        );
        let notes = matches
            .iter()
            .find(|item| item["path"] == "notes/search-me.txt")
            .unwrap_or_else(|| panic!("missing notes content match: {body}"));
        assert_eq!(notes["kind"], "content");
        assert_eq!(notes["line"], 1);
        assert!(
            notes["text"]
                .as_str()
                .expect("matched line")
                .contains("needle-content-marker")
        );
        assert!(!text.contains(&host_root), "host path leaked: {text}");
        for forbidden in [
            "needle-secret-value",
            "needle-in-git",
            "needle-in-ssh",
            "needle-in-key",
            "needle-creds",
            ".env",
            ".git/",
            ".ssh/",
            "id_rsa",
            "server.key",
            "credentials.json",
            "binary.dat",
            "invalid-utf8.txt",
            "huge.txt",
        ] {
            assert!(!text.contains(forbidden), "leaked {forbidden:?}: {text}");
        }
        // 搜索只读：文件内容保持不变。
        assert_eq!(
            fs::read_to_string(root.join("notes").join("search-me.txt")).expect("read notes"),
            "needle-content-marker\n"
        );

        // 大小写敏感、深度与数量限制。
        let (status, body, _) = get(
            &app,
            Some(alice),
            "/v1/workspace/search?query=Needle&case_sensitive=true",
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["data"]["case_sensitive"], true);
        let exact = body["data"]["matches"].as_array().expect("matches");
        assert_eq!(exact.len(), 1, "{body}");
        assert_eq!(exact[0]["path"], "src/main.rs");

        let (status, body, _) = get(
            &app,
            Some(alice),
            "/v1/workspace/search?query=needle&depth=0",
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert!(
            body["data"]["matches"]
                .as_array()
                .expect("matches")
                .is_empty(),
            "depth 0 must only scan direct files in the workspace root: {body}"
        );
        let (status, body, _) = get(
            &app,
            Some(alice),
            "/v1/workspace/search?query=needle&limit=1",
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            body["data"]["matches"].as_array().expect("matches").len(),
            1
        );
        assert_eq!(body["data"]["truncated"], true);

        // 非法查询/参数：400，不触碰文件系统。
        let too_long = "q".repeat(SEARCH_MAX_QUERY_BYTES + 1);
        for uri in [
            "/v1/workspace/search".to_owned(),
            "/v1/workspace/search?query=".to_owned(),
            "/v1/workspace/search?query=x&depth=17".to_owned(),
            "/v1/workspace/search?query=x&limit=0".to_owned(),
            "/v1/workspace/search?query=x&limit=201".to_owned(),
            "/v1/workspace/search?query=x&case_sensitive=yes".to_owned(),
            "/v1/workspace/search?query=x%0Ay".to_owned(),
            format!("/v1/workspace/search?query={too_long}"),
        ] {
            let (status, body, _) = get(&app, Some(alice), &uri).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{uri}");
            assert_eq!(body["code"], ERROR_CODE_BAD_REQUEST, "{uri}");
        }

        // 越界路径与敏感路径：400 invalid_workspace_path，响应不回显路径或敏感内容。
        let absolute = encode_query_value(&root.join("README.md").to_string_lossy().into_owned());
        let sensitive_uris = [
            "/v1/workspace/search?query=needle&path=.env".to_owned(),
            "/v1/workspace/search?query=needle&path=.git".to_owned(),
            "/v1/workspace/search?query=needle&path=.git%2Fconfig".to_owned(),
            "/v1/workspace/search?query=needle&path=.ssh%2Fid_rsa".to_owned(),
            "/v1/workspace/search?query=needle&path=keys%2Fserver.key".to_owned(),
            "/v1/workspace/search?query=needle&path=credentials.json".to_owned(),
            "/v1/workspace/search?query=needle&path=..%2Foutside".to_owned(),
            "/v1/workspace/search?query=needle&path=src%2F..%2F..%2Foutside".to_owned(),
            format!("/v1/workspace/search?query=needle&path={absolute}"),
            "/v1/workspace/search?query=needle&path=".to_owned(),
        ];
        for uri in sensitive_uris {
            let (status, body, text) = get(&app, Some(alice), &uri).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{uri}");
            assert_eq!(body["code"], ERROR_CODE_INVALID_WORKSPACE_PATH, "{uri}");
            assert!(!text.contains(&host_root), "{uri}: host path leaked");
            for secret in [
                "needle-secret-value",
                "needle-in-git",
                "needle-in-ssh",
                "needle-in-key",
                "needle-creds",
            ] {
                assert!(!text.contains(secret), "{uri}: leaked {secret}");
            }
        }

        // 不存在的起点是 404，而不是空结果。
        let (status, body, text) = get(
            &app,
            Some(alice),
            "/v1/workspace/search?query=needle&path=missing",
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{text}");
        assert_eq!(body["code"], ERROR_CODE_NOT_FOUND);
        assert!(!text.contains(&host_root));
    });
}

#[test]
fn workspace_git_routes_require_read_auth_and_return_real_status_and_diff() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("test runtime");

    runtime.block_on(async {
        // 未配置工作区：未认证先 401，已认证后 503，不假成功。
        let bare = AppState::new(Config::default());
        let bare_tokens = add_users(&bare);
        let bare_app = router_for(bare);
        for uri in [
            "/v1/workspace/git/status",
            "/v1/workspace/git/diff",
            "/v1/workspace/git/diff?staged=true",
        ] {
            let (status, body, _) = get(&bare_app, None, uri).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{uri}");
            assert_eq!(body["code"], "unauthorized", "{uri}");
            let (status, body, _) = get(&bare_app, Some(bare_tokens.alice.as_str()), uri).await;
            assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{uri}");
            assert_eq!(body["code"], ERROR_CODE_WORKSPACE_UNAVAILABLE, "{uri}");
        }

        let git_present = git_available();

        // 非仓库：有 git 时 409 not_a_git_repository；没有 git 时 503 git_unavailable。
        let (_plain_tree, _plain_root, plain_workspace) = fixture("git-nonrepo");
        let plain_host_root = plain_workspace.root().to_string_lossy().into_owned();
        let state = AppState::new(Config::default()).with_workspace(plain_workspace);
        let tokens = add_users(&state);
        let app = router_for(state);
        let alice = tokens.alice.as_str();
        for uri in ["/v1/workspace/git/status", "/v1/workspace/git/diff"] {
            let (status, body, text) = get(&app, Some(alice), uri).await;
            if git_present {
                assert_eq!(status, StatusCode::CONFLICT, "{uri}: {text}");
                assert_eq!(body["code"], ERROR_CODE_NOT_A_GIT_REPOSITORY, "{uri}");
            } else {
                assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{uri}: {text}");
                assert_eq!(body["code"], ERROR_CODE_GIT_UNAVAILABLE, "{uri}");
            }
            assert_eq!(body["success"], false, "{uri}");
            assert!(!text.contains(&plain_host_root), "{uri}: host path leaked");
        }
        // 无权限与非仓库的错误顺序：认证/RBAC 先于仓库状态。
        let (status, body, _) = get(
            &app,
            Some(tokens.guest.as_str()),
            "/v1/workspace/git/status",
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(body["code"], "forbidden");
        let (status, body, _) =
            get(&app, Some("not-a-real-token"), "/v1/workspace/git/status").await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(body["code"], "unauthorized");
        if !git_present {
            eprintln!("skipping real git repository assertions: git is not available on this host");
            return;
        }

        // 真实仓库：真实 init/add/commit，随后真实修改、暂存与新增未跟踪文件。
        let tree = TempTree::new("git-routes");
        let root = tree.path().join("workspace");
        fs::create_dir_all(root.join("src")).expect("create git workspace");
        fs::write(root.join("tracked.txt"), "line one\nline two\nline three\n")
            .expect("write tracked file");
        fs::write(root.join("src").join("lib.rs"), "pub fn lib() {}\n").expect("write lib file");
        assert!(init_git_repo(&root), "git init must succeed");
        assert!(git(&root, &["add", "--", "tracked.txt", "src/lib.rs"]));
        assert!(git(&root, &["commit", "-q", "-m", "initial"]));
        let workspace = Arc::new(Workspace::open_existing(&root).expect("open git workspace"));
        let host_root = workspace.root().to_string_lossy().into_owned();
        let state = AppState::new(Config::default()).with_workspace(workspace);
        let tokens = add_users(&state);
        let app = router_for(state);
        let alice = tokens.alice.as_str();
        let reader = tokens.reader.as_str();

        for uri in ["/v1/workspace/git/status", "/v1/workspace/git/diff"] {
            let (status, _, _) = get(&app, None, uri).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{uri}");
            let (status, _, _) = get(&app, Some("not-a-real-token"), uri).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{uri}");
            let (status, body, _) = get(&app, Some(tokens.guest.as_str()), uri).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{uri}");
            assert_eq!(body["code"], "forbidden", "{uri}");
        }

        // 只读角色拥有 chat:read，可以读取干净状态与空 diff。
        let (status, clean_status, text) =
            get(&app, Some(reader), "/v1/workspace/git/status").await;
        assert_eq!(status, StatusCode::OK, "{text}");
        assert_eq!(clean_status["success"], true);
        assert_eq!(clean_status["data"]["clean"], true);
        assert!(
            clean_status["data"]["entries"]
                .as_array()
                .expect("entries")
                .is_empty()
        );
        assert_eq!(clean_status["data"]["detached"], false);
        assert_eq!(clean_status["data"]["truncated"], false);
        assert!(
            clean_status["data"]["branch"]
                .as_str()
                .is_some_and(|branch| !branch.is_empty()),
            "{clean_status}"
        );
        let head = clean_status["data"]["head"]
            .as_str()
            .expect("HEAD after commit");
        assert_eq!(head.len(), 40, "{head}");
        assert!(head.chars().all(|c| c.is_ascii_hexdigit()), "{head}");
        assert!(!text.contains(&host_root), "host path leaked: {text}");
        for token in [alice, reader] {
            let (status, body, text) = get(&app, Some(token), "/v1/workspace/git/diff").await;
            assert_eq!(status, StatusCode::OK, "{text}");
            assert_eq!(body["data"]["staged"], false);
            assert_eq!(body["data"]["diff"], "");
            assert_eq!(body["data"]["bytes"], 0);
            assert_eq!(body["data"]["limit"], GIT_MAX_DIFF_BYTES);
            assert!(!text.contains(&host_root), "host path leaked: {text}");
        }

        // 修改已跟踪文件、暂存一个新文件、再留一个未跟踪文件。
        fs::write(
            root.join("tracked.txt"),
            "line one\nline two changed\nline three\n",
        )
        .expect("modify tracked file");
        fs::write(root.join("staged.txt"), "staged content\n").expect("write staged file");
        assert!(git(&root, &["add", "--", "staged.txt"]));
        fs::write(root.join("new.txt"), "untracked content\n").expect("write untracked file");

        let (status, dirty_status, text) = get(&app, Some(alice), "/v1/workspace/git/status").await;
        assert_eq!(status, StatusCode::OK, "{text}");
        assert_eq!(dirty_status["data"]["clean"], false);
        assert_eq!(dirty_status["data"]["truncated"], false);
        let entries = dirty_status["data"]["entries"]
            .as_array()
            .expect("entries array");
        let entry = |path: &str| {
            entries
                .iter()
                .find(|entry| entry["path"] == path)
                .unwrap_or_else(|| panic!("missing status entry {path}: {dirty_status}"))
        };
        assert_eq!(entry("tracked.txt")["status"], ".M");
        assert_eq!(entry("tracked.txt")["untracked"], false);
        assert_eq!(entry("tracked.txt")["conflicted"], false);
        assert_eq!(entry("staged.txt")["status"], "A.");
        assert_eq!(entry("staged.txt")["untracked"], false);
        assert_eq!(entry("new.txt")["status"], "??");
        assert_eq!(entry("new.txt")["untracked"], true);
        assert!(!text.contains(&host_root), "host path leaked: {text}");

        let (status, unstaged, text) = get(&app, Some(alice), "/v1/workspace/git/diff").await;
        assert_eq!(status, StatusCode::OK, "{text}");
        assert_eq!(unstaged["data"]["staged"], false);
        let diff = unstaged["data"]["diff"].as_str().expect("unstaged diff");
        assert!(
            diff.contains("diff --git a/tracked.txt b/tracked.txt"),
            "{diff}"
        );
        assert!(diff.contains("-line two\n"), "{diff}");
        assert!(diff.contains("+line two changed\n"), "{diff}");
        assert!(
            !diff.contains("staged content"),
            "staged file leaked into unstaged diff: {diff}"
        );
        assert!(
            !diff.contains("untracked content"),
            "untracked file leaked into diff: {diff}"
        );
        assert_eq!(unstaged["data"]["bytes"].as_u64(), Some(diff.len() as u64));
        assert_eq!(unstaged["data"]["limit"], GIT_MAX_DIFF_BYTES);
        assert!(!text.contains(&host_root), "host path leaked: {text}");

        let (status, staged, text) =
            get(&app, Some(reader), "/v1/workspace/git/diff?staged=true").await;
        assert_eq!(status, StatusCode::OK, "{text}");
        assert_eq!(staged["data"]["staged"], true);
        let diff = staged["data"]["diff"].as_str().expect("staged diff");
        assert!(
            diff.contains("diff --git a/staged.txt b/staged.txt"),
            "{diff}"
        );
        assert!(diff.contains("+staged content\n"), "{diff}");
        assert!(
            !diff.contains("line two changed"),
            "worktree change leaked into staged diff: {diff}"
        );
        assert!(!text.contains(&host_root), "host path leaked: {text}");

        // `staged` 只接受 true/false；其他值一律 400。
        for uri in [
            "/v1/workspace/git/diff?staged=1",
            "/v1/workspace/git/diff?staged=TRUE",
            "/v1/workspace/git/diff?staged=yes",
            "/v1/workspace/git/diff?staged=",
        ] {
            let (status, body, _) = get(&app, Some(alice), uri).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{uri}");
            assert_eq!(body["code"], ERROR_CODE_BAD_REQUEST, "{uri}");
        }

        // 只读：状态/diff 查询前后，工作树与再查询到的状态完全一致。
        let tracked_before = fs::read(root.join("tracked.txt")).expect("read tracked file");
        let (status, status_again, _) = get(&app, Some(alice), "/v1/workspace/git/status").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(status_again["data"], dirty_status["data"]);
        assert_eq!(
            fs::read(root.join("tracked.txt")).expect("read tracked file"),
            tracked_before
        );
    });
}

#[test]
fn workspace_git_routes_omit_sensitive_files_from_status_and_diff() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("test runtime");

    runtime.block_on(async {
        if !git_available() {
            eprintln!("skipping git sensitive-route test: git is not available on this host");
            return;
        }
        let tree = TempTree::new("git-sensitive");
        let root = tree.path().join("workspace");
        fs::create_dir_all(root.join("src")).expect("create git workspace");
        fs::write(root.join("src").join("keep.txt"), "keep old\n").expect("write ordinary file");
        let sensitive = [
            (".env", "ENV-GIT-SECRET-1\n", "ENV-GIT-SECRET-2\n"),
            (".ssh/id_rsa", "SSH-GIT-SECRET-1\n", "SSH-GIT-SECRET-2\n"),
            (
                "secrets.json",
                "SECRETS-GIT-SECRET-1\n",
                "SECRETS-GIT-SECRET-2\n",
            ),
            ("foo.pem", "PEM-GIT-SECRET-1\n", "PEM-GIT-SECRET-2\n"),
        ];
        for &(path, before, _) in &sensitive {
            let target = root.join(path);
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent).expect("create sensitive parent");
            }
            fs::write(&target, before).expect("write sensitive git fixture");
        }
        assert!(init_git_repo(&root), "git init must succeed");
        assert!(git(&root, &["add", "-A"]), "git add must succeed");
        assert!(git(&root, &["commit", "-q", "-m", "initial"]));
        assert!(git(
            &root,
            &["config", "chiron.testMarker", "GIT-CONFIG-SECRET"]
        ));

        fs::write(root.join("src").join("keep.txt"), "keep new\n").expect("modify ordinary file");
        for &(path, _, after) in &sensitive {
            fs::write(root.join(path), after).expect("modify sensitive file");
        }

        let workspace = Arc::new(Workspace::open_existing(&root).expect("open git workspace"));
        let host_root = workspace.root().to_string_lossy().into_owned();
        let state = AppState::new(Config::default()).with_workspace(workspace);
        let tokens = add_users(&state);
        let app = router_for(state);
        let alice = tokens.alice.as_str();

        let (status, body, text) = get(&app, Some(alice), "/v1/workspace/git/status").await;
        assert_eq!(status, StatusCode::OK, "{text}");
        assert_eq!(body["data"]["clean"], false, "{body}");
        assert_eq!(body["data"]["truncated"], true, "{body}");
        let entries = body["data"]["entries"].as_array().expect("entries array");
        assert_eq!(entries.len(), 1, "{body}");
        assert_eq!(entries[0]["path"], "src/keep.txt");
        assert!(!text.contains(&host_root), "host root leaked: {text}");
        assert!(
            !text.contains("GIT-CONFIG-SECRET"),
            "git config content leaked: {text}"
        );
        for &(path, _, after) in &sensitive {
            assert!(!text.contains(path), "{path} leaked in status: {text}");
            assert!(
                !text.contains(after),
                "sensitive content leaked in status: {text}"
            );
        }

        let (status, body, text) = get(&app, Some(alice), "/v1/workspace/git/diff").await;
        assert_eq!(status, StatusCode::OK, "{text}");
        let diff = body["data"]["diff"].as_str().expect("unstaged diff");
        assert!(
            diff.contains("diff --git a/src/keep.txt b/src/keep.txt"),
            "{diff}"
        );
        assert!(diff.contains("+keep new"), "{diff}");
        assert_eq!(body["data"]["bytes"].as_u64(), Some(diff.len() as u64));
        assert!(!text.contains(&host_root), "host root leaked: {text}");
        assert!(
            !text.contains("GIT-CONFIG-SECRET"),
            "git config content leaked in diff: {text}"
        );
        for &(path, _, after) in &sensitive {
            assert!(!text.contains(path), "{path} leaked in diff: {text}");
            assert!(
                !text.contains(after),
                "sensitive content leaked in diff: {text}"
            );
        }

        assert!(git(&root, &["add", "-A"]), "git add must succeed");
        let (status, body, text) =
            get(&app, Some(alice), "/v1/workspace/git/diff?staged=true").await;
        assert_eq!(status, StatusCode::OK, "{text}");
        let diff = body["data"]["diff"].as_str().expect("staged diff");
        assert!(
            diff.contains("diff --git a/src/keep.txt b/src/keep.txt"),
            "{diff}"
        );
        assert!(!text.contains(&host_root), "host root leaked: {text}");
        assert!(!text.contains("GIT-CONFIG-SECRET"));
        for &(path, _, after) in &sensitive {
            assert!(!text.contains(path), "{path} leaked in staged diff: {text}");
            assert!(
                !text.contains(after),
                "sensitive content leaked in staged diff: {text}"
            );
        }
    });
}

#[test]
fn workspace_entry_routes_require_write_auth_and_a_configured_root() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("test runtime");

    runtime.block_on(async {
        let (_tree, root, workspace) = fixture("manage-auth");
        let state = AppState::new(Config::default()).with_workspace(workspace);
        let tokens = add_users(&state);
        let owner = state
            .auth_store()
            .create_user(user("owner-entry@example.com", "owner"))
            .expect("create owner");
        let owner_token = state.auth_store().issue_token(&owner);
        let admin = state
            .auth_store()
            .create_user(user("admin-entry@example.com", "admin"))
            .expect("create admin");
        let admin_token = state.auth_store().issue_token(&admin);
        let app = router_for(state);
        let original_readme = fs::read_to_string(root.join("README.md")).expect("read README");
        let operations = vec![
            (
                file_uri("auth-created.txt"),
                serde_json::json!({ "content": "should not be written" }),
            ),
            (directory_uri("auth-created-dir"), serde_json::json!({})),
            (
                "/v1/workspace/rename".to_owned(),
                serde_json::json!({ "from": "README.md", "to": "auth-moved.md" }),
            ),
            (
                "/v1/workspace/delete".to_owned(),
                serde_json::json!({ "path": "README.md" }),
            ),
        ];

        // 未认证 / 坏令牌：所有新写路由都是 401，且不产生副作用。
        for (uri, body) in &operations {
            for token in [None, Some("not-a-real-token")] {
                let (status, response, text) = post_value(&app, token, uri, body.clone()).await;
                assert_eq!(status, StatusCode::UNAUTHORIZED, "{uri}: {text}");
                assert_eq!(response["success"], false, "{uri}");
                assert_eq!(response["code"], "unauthorized", "{uri}");
                assert!(!text.contains("should not be written"), "{uri}: {text}");
            }
        }

        // 缺少 chat:write 的 guest 与只读账号：403，且不产生副作用。
        for (uri, body) in &operations {
            for token in [tokens.guest.as_str(), tokens.reader.as_str()] {
                let (status, response, text) =
                    post_value(&app, Some(token), uri, body.clone()).await;
                assert_eq!(status, StatusCode::FORBIDDEN, "{uri}: {text}");
                assert_eq!(response["code"], "forbidden", "{uri}");
            }
        }
        assert_eq!(
            fs::read_to_string(root.join("README.md")).expect("read README"),
            original_readme,
            "401/403 requests must not modify the workspace"
        );
        assert!(!root.join("auth-created.txt").exists());
        assert!(!root.join("auth-created-dir").exists());
        assert!(!root.join("auth-moved.md").exists());

        // owner / admin / member 都拥有 chat:write，创建真实落盘。
        for (label, token) in [
            ("owner", owner_token.as_str()),
            ("admin", admin_token.as_str()),
            ("member", tokens.alice.as_str()),
        ] {
            let path = format!("created-by-{label}.txt");
            let (status, response, text) =
                post_content(&app, Some(token), &file_uri(&path), label).await;
            assert_eq!(status, StatusCode::CREATED, "{label}: {text}");
            assert_eq!(response["success"], true, "{label}");
            assert_eq!(response["data"]["path"], path.as_str(), "{label}");
            assert_eq!(response["data"]["content"], label, "{label}");
            assert_eq!(
                fs::read_to_string(root.join(&path)).expect("read created file"),
                label,
                "{label}"
            );
        }

        // 未配置工作区：已认证且有 chat:write 也返回 503；未认证仍先 401。
        let bare = AppState::new(Config::default());
        let bare_tokens = add_users(&bare);
        let bare_app = router_for(bare);
        for (uri, body) in &operations {
            let (status, response, _) = post_value(
                &bare_app,
                Some(bare_tokens.alice.as_str()),
                uri,
                body.clone(),
            )
            .await;
            assert_eq!(
                status,
                StatusCode::SERVICE_UNAVAILABLE,
                "{uri} without a workspace"
            );
            assert_eq!(response["code"], ERROR_CODE_WORKSPACE_UNAVAILABLE, "{uri}");
            let (status, response, _) = post_value(&bare_app, None, uri, body.clone()).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{uri}");
            assert_eq!(response["code"], "unauthorized", "{uri}");
        }
    });
}

#[test]
fn workspace_entry_routes_create_rename_and_delete_real_entries() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("test runtime");

    runtime.block_on(async {
        let (_tree, root, workspace) = fixture("manage-flow");
        let host_root = workspace.root().to_string_lossy().into_owned();
        // 提高请求体上限，直接验证引擎的 256 KiB 创建上限。
        let state = AppState::new(Config {
            max_body_bytes: 512 * 1024,
            ..Config::default()
        })
        .with_workspace(workspace);
        let tokens = add_users(&state);
        let app = router_for(state);
        let alice = tokens.alice.as_str();

        // 创建目录：真实落盘，201；重复创建 409；父目录不递归创建。
        let (status, body, text) = post_empty(&app, Some(alice), &directory_uri("docs")).await;
        assert_eq!(status, StatusCode::CREATED, "{text}");
        assert_eq!(body["success"], true);
        assert_eq!(body["data"]["name"], "docs");
        assert_eq!(body["data"]["path"], "docs");
        assert_eq!(body["data"]["type"], "directory");
        assert!(root.join("docs").is_dir());
        assert!(!text.contains(&host_root), "host root leaked: {text}");
        let (status, body, _) = post_empty(&app, Some(alice), &directory_uri("docs")).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(body["code"], ERROR_CODE_ALREADY_EXISTS);
        let (status, body, _) = post_empty(&app, Some(alice), &directory_uri("docs/nested")).await;
        assert_eq!(status, StatusCode::CREATED);
        assert_eq!(body["data"]["name"], "nested");
        assert_eq!(body["data"]["path"], "docs/nested");
        assert!(root.join("docs/nested").is_dir());
        let (status, body, text) =
            post_empty(&app, Some(alice), &directory_uri("missing-child/child")).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{text}");
        assert_eq!(body["code"], ERROR_CODE_NOT_FOUND);
        assert!(!root.join("missing-child").exists());
        let (status, body, _) = post_empty(&app, Some(alice), &directory_uri("README.md")).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(body["code"], ERROR_CODE_ALREADY_EXISTS);

        // 创建文本文件：201 返回真实重新读取的内容；空串创建空文件；重复 409 不改内容。
        let (status, body, text) =
            post_content(&app, Some(alice), &file_uri("empty.txt"), "").await;
        assert_eq!(status, StatusCode::CREATED, "{text}");
        assert_eq!(body["success"], true);
        assert_eq!(body["data"]["path"], "empty.txt");
        assert_eq!(body["data"]["content"], "");
        assert_eq!(body["data"]["bytes"], 0);
        assert_eq!(body["data"]["limit"], READ_FILE_MAX_BYTES);
        assert_eq!(fs::metadata(root.join("empty.txt")).unwrap().len(), 0);
        let content = "工作台\nline 2\n";
        let (status, body, text) =
            post_content(&app, Some(alice), &file_uri("docs/new.md"), content).await;
        assert_eq!(status, StatusCode::CREATED, "{text}");
        assert_eq!(body["data"]["path"], "docs/new.md");
        assert_eq!(body["data"]["content"], content);
        assert_eq!(body["data"]["bytes"], content.len());
        assert_eq!(body["data"]["limit"], READ_FILE_MAX_BYTES);
        assert_eq!(
            fs::read_to_string(root.join("docs/new.md")).unwrap(),
            content
        );
        assert!(!text.contains(&host_root), "host root leaked: {text}");
        let (status, body, _) =
            post_content(&app, Some(alice), &file_uri("docs/new.md"), "overwrite?").await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(body["code"], ERROR_CODE_ALREADY_EXISTS);
        assert_eq!(
            fs::read_to_string(root.join("docs/new.md")).unwrap(),
            content
        );
        let (status, body, _) =
            post_content(&app, Some(alice), &file_uri("missing-parent/new.md"), "x").await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body["code"], ERROR_CODE_NOT_FOUND);
        assert!(!root.join("missing-parent").exists());
        for path in ["src", "README.md"] {
            let (status, body, _) = post_content(&app, Some(alice), &file_uri(path), "x").await;
            assert_eq!(status, StatusCode::CONFLICT, "{path}");
            assert_eq!(body["code"], ERROR_CODE_ALREADY_EXISTS, "{path}");
        }

        // 请求体与内容限制。
        let (status, body, _) = send_body(
            &app,
            "POST",
            Some(alice),
            &file_uri("invalid-body.txt"),
            br#"{"content":"x","path":"../escape.txt"}"#.to_vec(),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["code"], ERROR_CODE_BAD_REQUEST);
        assert!(!root.join("invalid-body.txt").exists());
        let (status, body, _) = post_value(
            &app,
            Some(alice),
            &file_uri("invalid-body.txt"),
            serde_json::json!({}),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["code"], ERROR_CODE_BAD_REQUEST);
        assert!(!root.join("invalid-body.txt").exists());
        let oversized = "x".repeat(WRITE_FILE_MAX_BYTES + 1);
        let (status, body, _) =
            post_content(&app, Some(alice), &file_uri("too-big.txt"), &oversized).await;
        assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
        assert_eq!(body["code"], ERROR_CODE_FILE_TOO_LARGE);
        assert!(!root.join("too-big.txt").exists());
        let (status, body, _) =
            post_content(&app, Some(alice), &file_uri("binary.txt"), "a\0b").await;
        assert_eq!(status, StatusCode::UNSUPPORTED_MEDIA_TYPE);
        assert_eq!(body["code"], ERROR_CODE_FILE_NOT_TEXT);
        assert!(!root.join("binary.txt").exists());

        // 重命名/移动普通文件，跨目录真实生效。
        let (status, body, text) = post_value(
            &app,
            Some(alice),
            "/v1/workspace/rename",
            serde_json::json!({ "from": "docs/new.md", "to": "docs/renamed.md" }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{text}");
        assert_eq!(body["success"], true);
        assert_eq!(body["data"]["from"], "docs/new.md");
        assert_eq!(body["data"]["to"], "docs/renamed.md");
        assert_eq!(body["data"]["type"], "file");
        assert!(!root.join("docs/new.md").exists());
        assert_eq!(
            fs::read_to_string(root.join("docs/renamed.md")).unwrap(),
            content
        );
        assert!(!text.contains(&host_root), "host root leaked: {text}");
        let (status, body, _) = post_value(
            &app,
            Some(alice),
            "/v1/workspace/rename",
            serde_json::json!({ "from": "docs/renamed.md", "to": "empty-dir/moved.md" }),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["data"]["to"], "empty-dir/moved.md");
        assert!(!root.join("docs/renamed.md").exists());
        assert_eq!(
            fs::read_to_string(root.join("empty-dir/moved.md")).unwrap(),
            content
        );

        // 重命名目录（含子项）真实移动。
        let (status, _, _) = post_empty(&app, Some(alice), &directory_uri("tree")).await;
        assert_eq!(status, StatusCode::CREATED);
        let (status, _, _) =
            post_content(&app, Some(alice), &file_uri("tree/child.txt"), "child").await;
        assert_eq!(status, StatusCode::CREATED);
        let (status, body, text) = post_value(
            &app,
            Some(alice),
            "/v1/workspace/rename",
            serde_json::json!({ "from": "tree", "to": "docs/tree" }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{text}");
        assert_eq!(body["data"]["type"], "directory");
        assert_eq!(body["data"]["from"], "tree");
        assert_eq!(body["data"]["to"], "docs/tree");
        assert!(!root.join("tree").exists());
        assert_eq!(
            fs::read_to_string(root.join("docs/tree/child.txt")).unwrap(),
            "child"
        );

        // 重命名拒绝覆盖、缺失父目录、缺失源、目录移入自身与根路径。
        let (status, _, _) =
            post_content(&app, Some(alice), &file_uri("conflict.txt"), "conflict").await;
        assert_eq!(status, StatusCode::CREATED);
        let (status, body, text) = post_value(
            &app,
            Some(alice),
            "/v1/workspace/rename",
            serde_json::json!({ "from": "empty-dir/moved.md", "to": "conflict.txt" }),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{text}");
        assert_eq!(body["code"], ERROR_CODE_ALREADY_EXISTS);
        assert_eq!(
            fs::read_to_string(root.join("empty-dir/moved.md")).unwrap(),
            content
        );
        assert_eq!(
            fs::read_to_string(root.join("conflict.txt")).unwrap(),
            "conflict"
        );
        let (status, body, _) = post_value(
            &app,
            Some(alice),
            "/v1/workspace/rename",
            serde_json::json!({ "from": "empty-dir/moved.md", "to": "missing-target/moved.md" }),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body["code"], ERROR_CODE_NOT_FOUND);
        assert_eq!(
            fs::read_to_string(root.join("empty-dir/moved.md")).unwrap(),
            content
        );
        let (status, body, _) = post_value(
            &app,
            Some(alice),
            "/v1/workspace/rename",
            serde_json::json!({ "from": "no-such-source.txt", "to": "target.txt" }),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body["code"], ERROR_CODE_NOT_FOUND);
        for (from, to) in [
            ("docs/tree", "docs/tree/tree"),
            (".", "moved-root"),
            ("conflict.txt", "."),
        ] {
            let (status, body, text) = post_value(
                &app,
                Some(alice),
                "/v1/workspace/rename",
                serde_json::json!({ "from": from, "to": to }),
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{from}->{to}: {text}");
            assert_eq!(
                body["code"], ERROR_CODE_INVALID_WORKSPACE_PATH,
                "{from}->{to}: {text}"
            );
        }
        assert!(root.join("docs/tree/child.txt").exists());
        assert!(root.join("conflict.txt").exists());
        assert!(!root.join("moved-root").exists());
        let (status, body, _) = post_value(
            &app,
            Some(alice),
            "/v1/workspace/rename",
            serde_json::json!({ "from": "README.md", "to": "x.md", "extra": 1 }),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["code"], ERROR_CODE_BAD_REQUEST);
        assert!(root.join("README.md").exists());
        assert!(!root.join("x.md").exists());

        // 删除：非空目录 409，普通文件与之后为空的目录真实删除，缺失/根路径拒绝。
        let (status, body, text) = post_value(
            &app,
            Some(alice),
            "/v1/workspace/delete",
            serde_json::json!({ "path": "docs/tree" }),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{text}");
        assert_eq!(body["code"], ERROR_CODE_NOT_EMPTY);
        assert_eq!(
            fs::read_to_string(root.join("docs/tree/child.txt")).unwrap(),
            "child"
        );
        let (status, body, text) = post_value(
            &app,
            Some(alice),
            "/v1/workspace/delete",
            serde_json::json!({ "path": "docs/tree/child.txt" }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{text}");
        assert_eq!(body["success"], true);
        assert_eq!(body["data"]["path"], "docs/tree/child.txt");
        assert_eq!(body["data"]["type"], "file");
        assert_eq!(body["data"]["deleted"], true);
        assert!(!root.join("docs/tree/child.txt").exists());
        assert!(!text.contains(&host_root), "host root leaked: {text}");
        let (status, body, text) = post_value(
            &app,
            Some(alice),
            "/v1/workspace/delete",
            serde_json::json!({ "path": "docs/tree" }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{text}");
        assert_eq!(body["data"]["path"], "docs/tree");
        assert_eq!(body["data"]["type"], "directory");
        assert_eq!(body["data"]["deleted"], true);
        assert!(!root.join("docs/tree").exists());
        let (status, body, _) = post_value(
            &app,
            Some(alice),
            "/v1/workspace/delete",
            serde_json::json!({ "path": "docs/tree" }),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body["code"], ERROR_CODE_NOT_FOUND);
        let (status, body, _) = post_value(
            &app,
            Some(alice),
            "/v1/workspace/delete",
            serde_json::json!({ "path": "." }),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["code"], ERROR_CODE_INVALID_WORKSPACE_PATH);
        assert!(root.exists());
        for body in [
            serde_json::json!({ "path": "conflict.txt", "extra": true }),
            serde_json::json!({}),
        ] {
            let (status, response, _) =
                post_value(&app, Some(alice), "/v1/workspace/delete", body).await;
            assert_eq!(status, StatusCode::BAD_REQUEST);
            assert_eq!(response["code"], ERROR_CODE_BAD_REQUEST);
        }
        let (status, _, _) = post_value(
            &app,
            Some(alice),
            "/v1/workspace/delete",
            serde_json::json!({ "path": "conflict.txt" }),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert!(!root.join("conflict.txt").exists());
        assert!(root.join("README.md").exists());
    });
}

#[test]
fn workspace_entry_routes_reject_invalid_names_sensitive_paths_and_links() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("test runtime");

    runtime.block_on(async {
        let (tree, root, workspace) = fixture("manage-boundaries");
        let host_root = workspace.root().to_string_lossy().into_owned();
        let outside = tree.path().join("outside");
        fs::create_dir_all(&outside).expect("create outside dir");
        fs::write(outside.join("secret.txt"), "OUTSIDE-SECRET-MARKER")
            .expect("write outside secret");
        fs::write(root.join(".env"), "ENV-SECRET-MARKER").expect("write .env fixture");
        fs::create_dir_all(root.join(".ssh")).expect("create .ssh");
        fs::write(root.join(".ssh").join("id_rsa"), "PRIVATE-KEY-MARKER")
            .expect("write private key fixture");
        fs::create_dir_all(root.join(".git")).expect("create .git");
        fs::write(root.join(".git").join("config"), "GIT-SECRET-MARKER")
            .expect("write git config fixture");
        fs::create_dir_all(root.join("keys")).expect("create keys dir");
        fs::write(root.join("keys").join("server.key"), "KEY-SECRET-MARKER")
            .expect("write key fixture");
        fs::write(root.join("credentials.json"), "CREDENTIAL-SECRET-MARKER")
            .expect("write credentials fixture");
        let state = AppState::new(Config::default()).with_workspace(workspace);
        let tokens = add_users(&state);
        let app = router_for(state);
        let alice = tokens.alice.as_str();

        // 非法名称/越界路径：所有写路由 400 invalid_workspace_path，且无副作用。
        let absolute = outside
            .join("absolute-escape.txt")
            .to_string_lossy()
            .into_owned();
        let long_name = "a".repeat(WORKSPACE_MUTATION_MAX_PATH_BYTES + 1);
        let deep = std::iter::repeat_n("deep", WORKSPACE_MUTATION_MAX_SEGMENTS + 1)
            .collect::<Vec<_>>()
            .join("/");
        let invalid_paths: Vec<String> = vec![
            "../outside.txt".to_owned(),
            "src/../../outside.txt".to_owned(),
            absolute.clone(),
            "C:\\Windows\\chiron.txt".to_owned(),
            "\\\\server\\share\\chiron.txt".to_owned(),
            "CON".to_owned(),
            "aux.txt".to_owned(),
            "trailing.".to_owned(),
            "trailing ".to_owned(),
            "a:stream".to_owned(),
            "bad?name.txt".to_owned(),
            "a\0b".to_owned(),
            long_name,
            deep,
        ];
        for path in &invalid_paths {
            let responses = [
                post_content(&app, Some(alice), &file_uri(path), "x").await,
                post_empty(&app, Some(alice), &directory_uri(path)).await,
                post_value(
                    &app,
                    Some(alice),
                    "/v1/workspace/rename",
                    serde_json::json!({ "from": path, "to": "safe-target.txt" }),
                )
                .await,
                post_value(
                    &app,
                    Some(alice),
                    "/v1/workspace/rename",
                    serde_json::json!({ "from": "README.md", "to": path }),
                )
                .await,
                post_value(
                    &app,
                    Some(alice),
                    "/v1/workspace/delete",
                    serde_json::json!({ "path": path }),
                )
                .await,
            ];
            for (status, body, text) in responses {
                assert_eq!(status, StatusCode::BAD_REQUEST, "{path:?}: {text}");
                assert_eq!(
                    body["code"], ERROR_CODE_INVALID_WORKSPACE_PATH,
                    "{path:?}: {text}"
                );
                assert!(!text.contains(&host_root), "{path:?}: {text}");
                assert!(!text.contains("SECRET-MARKER"), "{path:?}: {text}");
            }
        }
        assert!(!outside.join("absolute-escape.txt").exists());
        assert!(!root.join("safe-target.txt").exists());
        assert!(!root.join("trailing.").exists());
        assert!(!root.join("trailing ").exists());
        assert!(root.join("README.md").exists());
        let (status, body, _) =
            post_content(&app, Some(alice), "/v1/workspace/file?path=", "x").await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["code"], ERROR_CODE_BAD_REQUEST);
        let (status, body, _) = post_empty(&app, Some(alice), "/v1/workspace/directory").await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["code"], ERROR_CODE_BAD_REQUEST);

        // 敏感路径：创建/重命名/删除全部 400，已有内容保持不变且不回显。
        let sensitive = [
            ".env",
            ".ssh",
            ".ssh/id_rsa",
            ".git",
            ".git/config",
            "keys/server.key",
            "credentials.json",
        ];
        for path in sensitive {
            let responses = [
                post_content(&app, Some(alice), &file_uri(path), "x").await,
                post_empty(&app, Some(alice), &directory_uri(path)).await,
                post_value(
                    &app,
                    Some(alice),
                    "/v1/workspace/rename",
                    serde_json::json!({ "from": path, "to": "leaked.txt" }),
                )
                .await,
                post_value(
                    &app,
                    Some(alice),
                    "/v1/workspace/rename",
                    serde_json::json!({ "from": "README.md", "to": path }),
                )
                .await,
                post_value(
                    &app,
                    Some(alice),
                    "/v1/workspace/delete",
                    serde_json::json!({ "path": path }),
                )
                .await,
            ];
            for (status, body, text) in responses {
                assert_eq!(status, StatusCode::BAD_REQUEST, "{path}: {text}");
                assert_eq!(
                    body["code"], ERROR_CODE_INVALID_WORKSPACE_PATH,
                    "{path}: {text}"
                );
                assert!(!text.contains(&host_root), "{path}: {text}");
                assert!(!text.contains("SECRET-MARKER"), "{path}: {text}");
            }
            assert!(root.join(path).exists(), "{path} must survive");
        }
        assert!(!root.join("leaked.txt").exists());
        assert_eq!(
            fs::read_to_string(root.join(".env")).unwrap(),
            "ENV-SECRET-MARKER"
        );
        assert_eq!(
            fs::read_to_string(root.join(".ssh").join("id_rsa")).unwrap(),
            "PRIVATE-KEY-MARKER"
        );
        assert_eq!(
            fs::read_to_string(root.join("credentials.json")).unwrap(),
            "CREDENTIAL-SECRET-MARKER"
        );

        // 符号链接/目录联接：不跟随、不作为删除目标。
        let file_link = root.join("escape-file.txt");
        let dir_link = root.join("escape-dir");
        let file_linked = create_file_link(&outside.join("secret.txt"), &file_link);
        let dir_linked = create_dir_link(&outside, &dir_link);
        if !file_linked && !dir_linked {
            eprintln!("skipping link assertions: this host cannot create symlinks or junctions");
            return;
        }
        let mut link_responses: Vec<(StatusCode, Value, String)> = Vec::new();
        if dir_linked {
            link_responses.push(
                post_content(&app, Some(alice), &file_uri("escape-dir/created.txt"), "x").await,
            );
            link_responses.push(
                post_empty(&app, Some(alice), &directory_uri("escape-dir/created-dir")).await,
            );
            link_responses.push(
                post_value(
                    &app,
                    Some(alice),
                    "/v1/workspace/rename",
                    serde_json::json!({ "from": "README.md", "to": "escape-dir/moved.md" }),
                )
                .await,
            );
            link_responses.push(
                post_value(
                    &app,
                    Some(alice),
                    "/v1/workspace/rename",
                    serde_json::json!({ "from": "escape-dir", "to": "moved-dir" }),
                )
                .await,
            );
            link_responses.push(
                post_value(
                    &app,
                    Some(alice),
                    "/v1/workspace/delete",
                    serde_json::json!({ "path": "escape-dir" }),
                )
                .await,
            );
            link_responses.push(
                post_value(
                    &app,
                    Some(alice),
                    "/v1/workspace/delete",
                    serde_json::json!({ "path": "escape-dir/secret.txt" }),
                )
                .await,
            );
        }
        if file_linked {
            link_responses
                .push(post_content(&app, Some(alice), &file_uri("escape-file.txt"), "x").await);
            link_responses.push(
                post_value(
                    &app,
                    Some(alice),
                    "/v1/workspace/rename",
                    serde_json::json!({ "from": "escape-file.txt", "to": "moved-link.txt" }),
                )
                .await,
            );
            link_responses.push(
                post_value(
                    &app,
                    Some(alice),
                    "/v1/workspace/rename",
                    serde_json::json!({ "from": "README.md", "to": "escape-file.txt" }),
                )
                .await,
            );
            link_responses.push(
                post_value(
                    &app,
                    Some(alice),
                    "/v1/workspace/delete",
                    serde_json::json!({ "path": "escape-file.txt" }),
                )
                .await,
            );
        }
        for (status, body, text) in link_responses {
            assert_eq!(status, StatusCode::BAD_REQUEST, "{text}");
            assert_eq!(body["code"], ERROR_CODE_INVALID_WORKSPACE_PATH, "{text}");
            assert!(!text.contains(&host_root), "{text}");
            assert!(!text.contains("OUTSIDE-SECRET-MARKER"), "{text}");
        }
        if dir_linked {
            assert!(!outside.join("created.txt").exists());
            assert!(!outside.join("created-dir").exists());
            assert!(!outside.join("moved.md").exists());
            assert!(!root.join("moved-dir").exists());
            assert!(fs::symlink_metadata(&dir_link).is_ok());
        }
        if file_linked {
            assert!(!root.join("moved-link.txt").exists());
            assert!(fs::symlink_metadata(&file_link).is_ok());
        }
        assert_eq!(
            fs::read_to_string(outside.join("secret.txt")).unwrap(),
            "OUTSIDE-SECRET-MARKER"
        );
        assert!(root.join("README.md").exists());
    });
}

#[test]
fn workspace_entry_routes_handle_concurrent_and_repeated_creates() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("test runtime");

    runtime.block_on(async {
        let (_tree, root, workspace) = fixture("manage-race");
        let state = AppState::new(Config::default()).with_workspace(workspace);
        let tokens = add_users(&state);
        let app = router_for(state);
        let alice = tokens.alice.as_str();

        // 两个并发创建同名文件：恰好一个 201，另一个 409；落盘内容等于胜者返回的内容。
        let uri = file_uri("race.txt");
        let ((first_status, first_body, first_text), (second_status, second_body, second_text)) =
            tokio::join!(
                post_content(&app, Some(alice), &uri, "first"),
                post_content(&app, Some(alice), &uri, "second"),
            );
        let created = [first_status, second_status]
            .iter()
            .filter(|status| **status == StatusCode::CREATED)
            .count();
        let conflicts = [first_status, second_status]
            .iter()
            .filter(|status| **status == StatusCode::CONFLICT)
            .count();
        assert_eq!(created, 1, "{first_text} / {second_text}");
        assert_eq!(conflicts, 1, "{first_text} / {second_text}");
        let (winner_body, conflict_body) = if first_status == StatusCode::CREATED {
            (&first_body, &second_body)
        } else {
            (&second_body, &first_body)
        };
        assert_eq!(conflict_body["code"], ERROR_CODE_ALREADY_EXISTS);
        let winner = winner_body["data"]["content"]
            .as_str()
            .expect("winning content");
        assert!(winner == "first" || winner == "second", "{winner}");
        assert_eq!(
            fs::read_to_string(root.join("race.txt")).unwrap(),
            winner,
            "the file must contain the winning request's content"
        );
        // 重复创建仍然 409 且不覆盖。
        let (status, body, _) = post_content(&app, Some(alice), &uri, "third").await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(body["code"], ERROR_CODE_ALREADY_EXISTS);
        assert_eq!(fs::read_to_string(root.join("race.txt")).unwrap(), winner);

        // 两个并发 mkdir 同名目录：同样恰好一个成功。
        let dir_uri = directory_uri("race-dir");
        let ((s1, b1, _), (s2, b2, _)) = tokio::join!(
            post_empty(&app, Some(alice), &dir_uri),
            post_empty(&app, Some(alice), &dir_uri),
        );
        assert_eq!(
            [s1, s2].iter().filter(|s| **s == StatusCode::CREATED).count(),
            1
        );
        assert_eq!(
            [s1, s2].iter().filter(|s| **s == StatusCode::CONFLICT).count(),
            1
        );
        let conflict = if s1 == StatusCode::CREATED { &b2 } else { &b1 };
        assert_eq!(conflict["code"], ERROR_CODE_ALREADY_EXISTS);
        assert!(root.join("race-dir").is_dir());
    });
}
