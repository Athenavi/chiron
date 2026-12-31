#![cfg(not(target_arch = "wasm32"))]

//! Workspace client coverage: URL building and envelope parsing through a scripted stub,
//! error mapping, and a real gateway + workspace round trip over HTTP.

mod support;

use std::fs;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use chiron_client::{
    ChironClient, ClientConfig, ClientError, HttpChironClient, WORKSPACE_WRITE_MAX_BYTES,
    WorkspaceEntry, WorkspaceEntryKind, WorkspaceFile, WorkspaceTree,
};
use chiron_engine::workspace::{READ_FILE_MAX_BYTES, Workspace};
use chiron_gateway::AppState;
use chiron_gateway::auth::NewUser;
use chiron_gateway::router;
use serde_json::{Value, json};
use support::{StubResponse, StubServer};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

const TOKEN: &str = "chiron_workspace_token_0123456789abcdef";
const OWNER_EMAIL: &str = "owner@local";
const PASSWORD: &str = "workspace-client-password";

fn client_for(server: &StubServer) -> HttpChironClient {
    let config = ClientConfig::new(&server.base_url()).expect("stub URL");
    HttpChironClient::new(config).expect("client initializes")
}

fn client_for_base(base: &str) -> HttpChironClient {
    let config = ClientConfig::new(base).expect("gateway URL");
    HttpChironClient::new(config).expect("client initializes")
}

fn user_json(email: &str, role: &str) -> Value {
    json!({
        "id": "usr_1",
        "email": email,
        "name": "Owner",
        "role": role,
        "tenant_id": 1,
        "password_set": false,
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

fn tree_data() -> Value {
    json!({
        "path": "src",
        "depth": 2,
        "limit": 50,
        "entries": [
            { "name": "main.rs", "path": "src/main.rs", "type": "file", "size": 12 },
            { "name": "nested", "path": "src/nested", "type": "directory" },
            { "name": "link", "path": "src/link", "type": "symlink" },
            { "name": "odd", "path": "src/odd", "type": "socket" }
        ],
        "truncated": true
    })
}

fn expected_tree() -> WorkspaceTree {
    WorkspaceTree {
        path: "src".to_owned(),
        depth: 2,
        limit: 50,
        entries: vec![
            WorkspaceEntry {
                name: "main.rs".to_owned(),
                path: "src/main.rs".to_owned(),
                kind: WorkspaceEntryKind::File,
                size: Some(12),
            },
            WorkspaceEntry {
                name: "nested".to_owned(),
                path: "src/nested".to_owned(),
                kind: WorkspaceEntryKind::Directory,
                size: None,
            },
            WorkspaceEntry {
                name: "link".to_owned(),
                path: "src/link".to_owned(),
                kind: WorkspaceEntryKind::Symlink,
                size: None,
            },
            WorkspaceEntry {
                name: "odd".to_owned(),
                path: "src/odd".to_owned(),
                kind: WorkspaceEntryKind::Other,
                size: None,
            },
        ],
        truncated: true,
    }
}

#[tokio::test]
async fn workspace_builds_encoded_urls_and_parses_responses() {
    let server = StubServer::start(vec![
        StubResponse::json(200, auth_envelope(TOKEN, OWNER_EMAIL, "owner")),
        StubResponse::json(200, envelope(tree_data())),
        StubResponse::json(
            200,
            envelope(json!({
                "path": "docs/指南 1.md",
                "content": "# 指南\n",
                "bytes": 9,
                "limit": 524288
            })),
        ),
        StubResponse::json(
            200,
            json!({
                "path": ".",
                "entries": []
            })
            .to_string(),
        ),
    ])
    .await;
    let client = client_for(&server);
    client.bootstrap_local().await.expect("bootstrap");

    let tree = client
        .list_workspace("src", 2, 50)
        .await
        .expect("workspace tree");
    assert_eq!(tree, expected_tree());

    let file = client
        .read_workspace_file("docs/指南 1.md")
        .await
        .expect("workspace file");
    assert_eq!(
        file,
        WorkspaceFile {
            path: "docs/指南 1.md".to_owned(),
            content: "# 指南\n".to_owned(),
            bytes: 9,
            limit: READ_FILE_MAX_BYTES,
        }
    );
    assert_eq!(file.content.len(), file.bytes);

    // Bare object without envelope: missing collections/truncated default safely.
    let bare = client.list_workspace(".", 1, 100).await.expect("bare tree");
    assert_eq!(
        bare,
        WorkspaceTree {
            path: ".".to_owned(),
            entries: Vec::new(),
            ..WorkspaceTree::default()
        }
    );

    let requests = server.requests();
    assert_eq!(requests.len(), 4);
    let bearer = format!("Bearer {TOKEN}");
    for (request, target) in requests[1..].iter().zip([
        "/v1/workspace/tree?path=src&depth=2&limit=50",
        "/v1/workspace/file?path=docs%2F%E6%8C%87%E5%8D%97+1.md",
        "/v1/workspace/tree?path=.&depth=1&limit=100",
    ]) {
        assert_eq!(request.method, "GET");
        assert_eq!(request.target, target);
        assert_eq!(request.header("authorization"), Some(bearer.as_str()));
        assert!(request.body.is_empty(), "workspace reads have no body");
    }
    for request in &requests {
        assert!(!request.target.contains(TOKEN));
        assert!(!request.body_text().contains(TOKEN));
    }
}

#[tokio::test]
async fn workspace_maps_errors_and_a_401_clears_the_token() {
    let server = StubServer::start(vec![
        StubResponse::json(200, auth_envelope(TOKEN, OWNER_EMAIL, "owner")),
        StubResponse::json(
            400,
            error_body(
                "invalid_workspace_path",
                "workspace path is invalid or escapes the workspace root",
            ),
        ),
        StubResponse::json(403, error_body("forbidden", "insufficient permissions")),
        StubResponse::json(404, error_body("not_found", "resource not found")),
        StubResponse::json(
            413,
            error_body("file_too_large", "file exceeds the configured size limit"),
        ),
        StubResponse::json(
            415,
            error_body("file_not_text", "file is not readable UTF-8 text"),
        ),
        StubResponse::json(
            503,
            error_body("workspace_unavailable", "workspace is not configured"),
        ),
        StubResponse::json(500, error_body("internal_error", "internal server error")),
        StubResponse::json(401, error_body("unauthorized", "authentication required")),
    ])
    .await;
    let client = client_for(&server);
    client.bootstrap_local().await.expect("bootstrap");

    for (status, code) in [
        (400, "invalid_workspace_path"),
        (403, "forbidden"),
        (404, "not_found"),
        (413, "file_too_large"),
        (415, "file_not_text"),
        (503, "workspace_unavailable"),
        (500, "internal_error"),
    ] {
        let error = client
            .read_workspace_file("../escape.txt")
            .await
            .expect_err("scripted error");
        assert!(
            matches!(
                &error,
                ClientError::HttpStatus {
                    status: got,
                    code: Some(got_code),
                    ..
                } if *got == status && got_code == code
            ),
            "expected HTTP {status} {code}, got {error}"
        );
        assert!(
            client.is_authenticated(),
            "HTTP {status} must keep the token"
        );
    }

    let unauthorized = client.list_workspace(".", 1, 100).await.expect_err("401");
    assert!(
        matches!(unauthorized, ClientError::Unauthenticated(_)),
        "{unauthorized}"
    );
    assert!(!client.is_authenticated());
    let before = server.request_count();
    let local = client
        .read_workspace_file("README.md")
        .await
        .expect_err("signed out");
    assert!(matches!(local, ClientError::Unauthenticated(_)), "{local}");
    assert_eq!(
        server.request_count(),
        before,
        "a signed-out client must not contact the gateway"
    );
}

#[tokio::test]
async fn workspace_write_builds_encoded_url_and_body_and_parses_saved_file() {
    let saved = json!({
        "path": "docs/指南 1.md",
        "content": "# 新内容\n",
        "bytes": "# 新内容\n".len(),
        "limit": READ_FILE_MAX_BYTES
    });
    let server = StubServer::start(vec![
        StubResponse::json(200, auth_envelope(TOKEN, OWNER_EMAIL, "owner")),
        StubResponse::json(200, envelope(saved)),
    ])
    .await;
    let client = client_for(&server);
    client.bootstrap_local().await.expect("bootstrap");

    let file = client
        .write_workspace_file("docs/指南 1.md", "# 新内容\n")
        .await
        .expect("workspace write");
    assert_eq!(
        file,
        WorkspaceFile {
            path: "docs/指南 1.md".to_owned(),
            content: "# 新内容\n".to_owned(),
            bytes: "# 新内容\n".len(),
            limit: READ_FILE_MAX_BYTES,
        }
    );

    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    let write = &requests[1];
    assert_eq!(write.method, "PUT");
    assert_eq!(
        write.target,
        "/v1/workspace/file?path=docs%2F%E6%8C%87%E5%8D%97+1.md"
    );
    let bearer = format!("Bearer {TOKEN}");
    assert_eq!(write.header("authorization"), Some(bearer.as_str()));
    assert_eq!(
        write.header("content-type"),
        Some("application/json"),
        "the write carries a JSON body"
    );
    assert_eq!(write.body_json(), json!({ "content": "# 新内容\n" }));
    assert!(!write.target.contains(TOKEN));
    assert!(!write.body_text().contains(TOKEN));
}

#[tokio::test]
async fn workspace_write_maps_errors_and_a_401_clears_the_token() {
    let server = StubServer::start(vec![
        StubResponse::json(200, auth_envelope(TOKEN, OWNER_EMAIL, "owner")),
        StubResponse::json(
            400,
            error_body("invalid_workspace_path", "invalid workspace path"),
        ),
        StubResponse::json(403, error_body("forbidden", "insufficient permissions")),
        StubResponse::json(404, error_body("not_found", "resource not found")),
        StubResponse::json(
            413,
            error_body("file_too_large", "file exceeds the configured size limit"),
        ),
        StubResponse::json(
            415,
            error_body("file_not_text", "file is not readable UTF-8 text"),
        ),
        StubResponse::json(
            503,
            error_body("workspace_unavailable", "workspace is not configured"),
        ),
        StubResponse::json(500, error_body("internal_error", "internal server error")),
        StubResponse::json(401, error_body("unauthorized", "authentication required")),
    ])
    .await;
    let client = client_for(&server);
    client.bootstrap_local().await.expect("bootstrap");

    for (status, code) in [
        (400, "invalid_workspace_path"),
        (403, "forbidden"),
        (404, "not_found"),
        (413, "file_too_large"),
        (415, "file_not_text"),
        (503, "workspace_unavailable"),
        (500, "internal_error"),
    ] {
        let error = client
            .write_workspace_file("README.md", "new content")
            .await
            .expect_err("scripted write error");
        assert!(
            matches!(
                &error,
                ClientError::HttpStatus {
                    status: got,
                    code: Some(got_code),
                    ..
                } if *got == status && got_code == code
            ),
            "expected HTTP {status} {code}, got {error}"
        );
        assert!(
            client.is_authenticated(),
            "HTTP {status} must keep the token"
        );
    }

    let unauthorized = client
        .write_workspace_file("README.md", "new content")
        .await
        .expect_err("401");
    assert!(
        matches!(unauthorized, ClientError::Unauthenticated(_)),
        "{unauthorized}"
    );
    assert!(!client.is_authenticated());
    let before = server.request_count();
    let local = client
        .write_workspace_file("README.md", "new content")
        .await
        .expect_err("signed out");
    assert!(matches!(local, ClientError::Unauthenticated(_)), "{local}");
    assert_eq!(
        server.request_count(),
        before,
        "a signed-out client must not contact the gateway"
    );
}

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
            "chiron-client-workspace-{label}-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&path).expect("create temp root");
        Self { path }
    }
}

impl Drop for TempTree {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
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
            .expect("serve test gateway");
    });
    (format!("http://{addr}"), shutdown_tx, server)
}

async fn stop_gateway(shutdown_tx: oneshot::Sender<()>, server: JoinHandle<()>) {
    let _ = shutdown_tx.send(());
    server.await.expect("join gateway task");
}

#[tokio::test]
async fn workspace_client_round_trip_real_gateway_and_workspace() {
    let tree = TempTree::new("gateway");
    let root = tree.path.join("workspace");
    fs::create_dir_all(root.join("src")).expect("create src");
    fs::create_dir_all(root.join("docs")).expect("create docs");
    fs::write(root.join("README.md"), "# Chiron\n").expect("write README");
    fs::write(root.join("src").join("main.rs"), "fn main() {}\n").expect("write main");
    fs::write(root.join("docs").join("指南 1.md"), "# 指南\n").expect("write unicode doc");
    fs::write(root.join("big.txt"), vec![b'a'; READ_FILE_MAX_BYTES + 1]).expect("write big");
    fs::write(root.join("binary.dat"), b"abc\0def").expect("write binary");
    let workspace = Arc::new(Workspace::open_existing(&root).expect("open workspace fixture"));
    let host_root = workspace.root().to_string_lossy().into_owned();

    // Allow a 256 KiB+ JSON body through the generic body limiter so the engine's write
    // limit is what rejects the oversized content (and returns a structured 413).
    let state = AppState::new(chiron_gateway::config::Config {
        max_body_bytes: 512 * 1024,
        ..Default::default()
    })
    .with_workspace(workspace);
    // 一个没有 chat:read 的账号，用于验证经真实 HTTP 的 403。
    state
        .auth_store()
        .create_user(NewUser {
            email: "guest@example.com".to_owned(),
            username: String::new(),
            name: String::new(),
            role: "guest".to_owned(),
            password: Some(PASSWORD.to_owned()),
        })
        .expect("create guest");
    let (base, shutdown_tx, server) = start_gateway(state).await;
    let client = client_for_base(&base);
    client.bootstrap_local().await.expect("bootstrap owner");

    // 真实树、子目录、嵌套路径与两种文本预览。
    let listing = client.list_workspace(".", 1, 100).await.expect("root tree");
    assert_eq!(listing.path, ".");
    let names: Vec<&str> = listing
        .entries
        .iter()
        .map(|entry| entry.name.as_str())
        .collect();
    assert_eq!(names, ["README.md", "big.txt", "binary.dat", "docs", "src"]);
    assert_eq!(listing.entries[0].kind, WorkspaceEntryKind::File);
    assert_eq!(listing.entries[0].size, Some("# Chiron\n".len() as u64));
    assert!(
        listing
            .entries
            .iter()
            .all(|entry| !entry.path.contains(&host_root))
    );

    let nested = client
        .list_workspace("src", 1, 10)
        .await
        .expect("nested tree");
    assert_eq!(nested.path, "src");
    assert_eq!(nested.entries[0].path, "src/main.rs");
    assert_eq!(nested.entries[0].kind, WorkspaceEntryKind::File);

    let file = client
        .read_workspace_file("src/main.rs")
        .await
        .expect("read main");
    assert_eq!(
        file,
        WorkspaceFile {
            path: "src/main.rs".to_owned(),
            content: "fn main() {}\n".to_owned(),
            bytes: "fn main() {}\n".len(),
            limit: READ_FILE_MAX_BYTES,
        }
    );
    let unicode = client
        .read_workspace_file("docs/指南 1.md")
        .await
        .expect("read unicode path");
    assert_eq!(unicode.content, "# 指南\n");

    // 真实写入往返：PUT 成功响应是保存后重新读取的文件，随后 GET 与磁盘一致。
    let updated = "# Chiron updated\n";
    let saved = client
        .write_workspace_file("README.md", updated)
        .await
        .expect("write README");
    assert_eq!(
        saved,
        WorkspaceFile {
            path: "README.md".to_owned(),
            content: updated.to_owned(),
            bytes: updated.len(),
            limit: READ_FILE_MAX_BYTES,
        }
    );
    assert_eq!(
        fs::read_to_string(root.join("README.md")).expect("read saved README"),
        updated
    );
    let reread = client
        .read_workspace_file("README.md")
        .await
        .expect("reread saved README");
    assert_eq!(reread, saved);

    let nested_saved = client
        .write_workspace_file("src/main.rs", "fn main() { let _ = 1; }\n")
        .await
        .expect("write nested file");
    assert_eq!(nested_saved.path, "src/main.rs");
    assert_eq!(nested_saved.content, "fn main() { let _ = 1; }\n");
    assert_eq!(
        fs::read_to_string(root.join("src").join("main.rs")).expect("read saved main"),
        "fn main() { let _ = 1; }\n"
    );
    let unicode_saved = client
        .write_workspace_file("docs/指南 1.md", "# 指南新版\n")
        .await
        .expect("write unicode path");
    assert_eq!(unicode_saved.content, "# 指南新版\n");
    assert_eq!(
        fs::read_to_string(root.join("docs").join("指南 1.md")).expect("read saved unicode"),
        "# 指南新版\n"
    );

    // 安全与错误语义经真实 HTTP：逃逸、绝对路径、不存在、过大、非文本、预览目录。
    let escape = client
        .list_workspace("../outside", 1, 10)
        .await
        .expect_err("path escape");
    assert!(
        matches!(
            &escape,
            ClientError::HttpStatus {
                status: 400,
                code: Some(code),
                ..
            } if code == "invalid_workspace_path"
        ),
        "{escape}"
    );
    let absolute = client
        .read_workspace_file(&root.join("README.md").to_string_lossy())
        .await
        .expect_err("absolute path");
    assert!(
        matches!(
            &absolute,
            ClientError::HttpStatus {
                status: 400,
                code: Some(code),
                ..
            } if code == "invalid_workspace_path"
        ),
        "{absolute}"
    );
    let missing = client
        .read_workspace_file("missing.md")
        .await
        .expect_err("missing file");
    assert!(
        matches!(
            &missing,
            ClientError::HttpStatus {
                status: 404,
                code: Some(code),
                ..
            } if code == "not_found"
        ),
        "{missing}"
    );
    let too_large = client
        .read_workspace_file("big.txt")
        .await
        .expect_err("oversized file");
    assert!(
        matches!(
            &too_large,
            ClientError::HttpStatus {
                status: 413,
                code: Some(code),
                ..
            } if code == "file_too_large"
        ),
        "{too_large}"
    );
    for path in ["binary.dat", "src"] {
        let not_text = client
            .read_workspace_file(path)
            .await
            .expect_err("non-text target");
        assert!(
            matches!(
                &not_text,
                ClientError::HttpStatus {
                    status: 415,
                    code: Some(code),
                    ..
                } if code == "file_not_text"
            ),
            "{path}: {not_text}"
        );
    }
    let bad_query = client
        .list_workspace(".", 0, 100)
        .await
        .expect_err("depth 0");
    assert!(
        matches!(
            &bad_query,
            ClientError::HttpStatus {
                status: 400,
                code: Some(code),
                ..
            } if code == "bad_request"
        ),
        "{bad_query}"
    );

    // 真实写入错误：路径逃逸/绝对路径 400、不存在 404、非文本目标 415、过大 413。
    let absolute_write = root.join("README.md").to_string_lossy().into_owned();
    for (path, expected) in [
        ("../outside.txt", 400),
        (absolute_write.as_str(), 400),
        ("missing.md", 404),
        ("binary.dat", 415),
    ] {
        let error = client
            .write_workspace_file(path, "must not be saved")
            .await
            .expect_err("write must fail");
        assert!(
            matches!(&error, ClientError::HttpStatus { status, .. } if *status == expected),
            "{path}: expected HTTP {expected}, got {error}"
        );
        assert!(client.is_authenticated(), "write errors keep the token");
    }
    let nul_error = client
        .write_workspace_file("README.md", "a\0b")
        .await
        .expect_err("NUL content");
    assert!(
        matches!(
            &nul_error,
            ClientError::HttpStatus {
                status: 415,
                code: Some(code),
                ..
            } if code == "file_not_text"
        ),
        "{nul_error}"
    );
    let oversized = "x".repeat(WORKSPACE_WRITE_MAX_BYTES + 1);
    let oversized_error = client
        .write_workspace_file("README.md", &oversized)
        .await
        .expect_err("oversized content");
    assert!(
        matches!(
            &oversized_error,
            ClientError::HttpStatus {
                status: 413,
                code: Some(code),
                ..
            } if code == "file_too_large"
        ),
        "{oversized_error}"
    );
    assert_eq!(
        fs::read_to_string(root.join("README.md")).expect("read README after failures"),
        updated,
        "failed writes must not change the real file"
    );

    // 真实 403：guest 登录后无 chat:read。
    let guest = client_for_base(&base);
    guest
        .login("guest@example.com", PASSWORD)
        .await
        .expect("guest login");
    let forbidden = guest
        .list_workspace(".", 1, 100)
        .await
        .expect_err("guest is forbidden");
    assert!(
        matches!(
            &forbidden,
            ClientError::HttpStatus {
                status: 403,
                code: Some(code),
                ..
            } if code == "forbidden"
        ),
        "{forbidden}"
    );
    assert!(guest.is_authenticated(), "403 keeps the token");
    let forbidden_write = guest
        .write_workspace_file("README.md", "guest write")
        .await
        .expect_err("guest cannot write");
    assert!(
        matches!(
            &forbidden_write,
            ClientError::HttpStatus {
                status: 403,
                code: Some(code),
                ..
            } if code == "forbidden"
        ),
        "{forbidden_write}"
    );
    assert!(guest.is_authenticated(), "403 write keeps the token");
    assert_eq!(
        fs::read_to_string(root.join("README.md")).expect("read README after forbidden write"),
        updated
    );

    // 登出后本地拒绝，不再发请求。
    client.logout().await.expect("logout");
    let signed_out = client
        .list_workspace(".", 1, 100)
        .await
        .expect_err("signed out");
    assert!(
        matches!(signed_out, ClientError::Unauthenticated(_)),
        "{signed_out}"
    );

    stop_gateway(shutdown_tx, server).await;

    // 真实 503：未配置工作区的部署。
    let (bare_base, bare_stop, bare_server) =
        start_gateway(AppState::new(Default::default())).await;
    let bare = client_for_base(&bare_base);
    bare.bootstrap_local().await.expect("bootstrap bare owner");
    let unavailable = bare
        .list_workspace(".", 1, 100)
        .await
        .expect_err("no workspace");
    assert!(
        matches!(
            &unavailable,
            ClientError::HttpStatus {
                status: 503,
                code: Some(code),
                ..
            } if code == "workspace_unavailable"
        ),
        "{unavailable}"
    );
    let unavailable = bare
        .read_workspace_file("README.md")
        .await
        .expect_err("no workspace file");
    assert!(
        matches!(
            &unavailable,
            ClientError::HttpStatus {
                status: 503,
                code: Some(code),
                ..
            } if code == "workspace_unavailable"
        ),
        "{unavailable}"
    );
    let unavailable_write = bare
        .write_workspace_file("README.md", "new content")
        .await
        .expect_err("no workspace write");
    assert!(
        matches!(
            &unavailable_write,
            ClientError::HttpStatus {
                status: 503,
                code: Some(code),
                ..
            } if code == "workspace_unavailable"
        ),
        "{unavailable_write}"
    );
    stop_gateway(bare_stop, bare_server).await;

    // 读写往返后磁盘上保留最后一次成功保存的真实内容。
    assert_eq!(
        fs::read_to_string(root.join("README.md")).expect("read original"),
        updated
    );
}
