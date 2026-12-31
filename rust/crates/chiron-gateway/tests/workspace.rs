//! `/v1/workspace/*` 集成测试：鉴权顺序、真实文件树/预览/保存、路径逃逸、符号链接逃逸、
//! 大小/文本限制、未配置工作区与角色权限。测试只使用临时工作区，不接触真实数据。

use std::fs;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use axum::Router;
use axum::body::Body;
use axum::extract::connect_info::MockConnectInfo;
use axum::http::{HeaderValue, Request, StatusCode, header};
use chiron_engine::workspace::{READ_FILE_MAX_BYTES, WRITE_FILE_MAX_BYTES, Workspace};
use chiron_gateway::AppState;
use chiron_gateway::auth::NewUser;
use chiron_gateway::config::{
    Config, ERROR_CODE_BAD_REQUEST, ERROR_CODE_FILE_NOT_TEXT, ERROR_CODE_FILE_TOO_LARGE,
    ERROR_CODE_INVALID_WORKSPACE_PATH, ERROR_CODE_NOT_FOUND, ERROR_CODE_PAYLOAD_TOO_LARGE,
    ERROR_CODE_WORKSPACE_UNAVAILABLE, ROLE_READONLY,
};
use chiron_gateway::router::router;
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

        // 工作区内部正常文件仍可读取。
        let (status, body, _) = get(&app, Some(alice), "/v1/workspace/file?path=README.md").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["data"]["content"], "# Chiron fixture\n");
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
