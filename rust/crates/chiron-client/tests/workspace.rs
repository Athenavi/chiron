#![cfg(not(target_arch = "wasm32"))]

//! Workspace client coverage: URL building and envelope parsing through a scripted stub,
//! error mapping, and a real gateway + workspace round trip over HTTP.

mod support;

use std::fs;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use chiron_client::{
    ChironClient, ClientConfig, ClientError, HttpChironClient, WORKSPACE_GIT_MAX_DIFF_BYTES,
    WORKSPACE_SEARCH_DEFAULT_DEPTH, WORKSPACE_SEARCH_DEFAULT_LIMIT, WORKSPACE_WRITE_MAX_BYTES,
    WorkspaceDeletion, WorkspaceEntry, WorkspaceEntryKind, WorkspaceFile, WorkspaceGitDiff,
    WorkspaceGitStatus, WorkspaceGitStatusEntry, WorkspaceRename, WorkspaceSearchMatch,
    WorkspaceSearchMatchKind, WorkspaceSearchQuery, WorkspaceSearchResults, WorkspaceTree,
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
const HEAD: &str = "0123456789abcdef0123456789abcdef01234567";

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

#[tokio::test]
async fn workspace_file_ops_build_encoded_requests_and_parse_real_shapes() {
    let server = StubServer::start(vec![
        StubResponse::json(200, auth_envelope(TOKEN, OWNER_EMAIL, "owner")),
        StubResponse::json(
            201,
            envelope(json!({
                "path": "docs/new notes & #1.md",
                "content": "",
                "bytes": 0,
                "limit": READ_FILE_MAX_BYTES
            })),
        ),
        StubResponse::json(
            201,
            envelope(json!({
                "name": "新 目录",
                "path": "docs/新 目录",
                "type": "directory"
            })),
        ),
        StubResponse::json(
            200,
            envelope(json!({
                "from": "docs/new notes & #1.md",
                "to": "docs/归档 & notes.md",
                "type": "file"
            })),
        ),
        StubResponse::json(
            200,
            envelope(json!({
                "path": "docs/新 目录",
                "type": "directory",
                "deleted": true
            })),
        ),
    ])
    .await;
    let client = client_for(&server);
    client.bootstrap_local().await.expect("bootstrap");

    let created = client
        .create_workspace_file("docs/new notes & #1.md", "")
        .await
        .expect("create file");
    assert_eq!(
        created,
        WorkspaceFile {
            path: "docs/new notes & #1.md".to_owned(),
            content: String::new(),
            bytes: 0,
            limit: READ_FILE_MAX_BYTES,
        }
    );

    let directory = client
        .create_workspace_directory("docs/新 目录")
        .await
        .expect("create directory");
    assert_eq!(
        directory,
        WorkspaceEntry {
            name: "新 目录".to_owned(),
            path: "docs/新 目录".to_owned(),
            kind: WorkspaceEntryKind::Directory,
            size: None,
        }
    );

    let renamed = client
        .rename_workspace_entry("docs/new notes & #1.md", "docs/归档 & notes.md")
        .await
        .expect("rename entry");
    assert_eq!(
        renamed,
        WorkspaceRename {
            from: "docs/new notes & #1.md".to_owned(),
            to: "docs/归档 & notes.md".to_owned(),
            kind: WorkspaceEntryKind::File,
        }
    );

    let deleted = client
        .delete_workspace_entry("docs/新 目录")
        .await
        .expect("delete directory");
    assert_eq!(
        deleted,
        WorkspaceDeletion {
            path: "docs/新 目录".to_owned(),
            kind: WorkspaceEntryKind::Directory,
            deleted: true,
        }
    );

    let requests = server.requests();
    assert_eq!(requests.len(), 5);
    let bearer = format!("Bearer {TOKEN}");

    let create_file = &requests[1];
    assert_eq!(create_file.method, "POST");
    assert_eq!(
        create_file.target,
        "/v1/workspace/file?path=docs%2Fnew+notes+%26+%231.md"
    );
    assert_eq!(create_file.header("authorization"), Some(bearer.as_str()));
    assert_eq!(create_file.header("content-type"), Some("application/json"));
    assert_eq!(create_file.body_json(), json!({ "content": "" }));

    let create_directory = &requests[2];
    assert_eq!(create_directory.method, "POST");
    assert_eq!(
        create_directory.target,
        "/v1/workspace/directory?path=docs%2F%E6%96%B0+%E7%9B%AE%E5%BD%95"
    );
    assert_eq!(
        create_directory.header("authorization"),
        Some(bearer.as_str())
    );
    assert!(
        create_directory.body.is_empty(),
        "creating a directory carries no request body"
    );

    let rename = &requests[3];
    assert_eq!(rename.method, "POST");
    assert_eq!(rename.target, "/v1/workspace/rename");
    assert_eq!(rename.header("authorization"), Some(bearer.as_str()));
    assert_eq!(rename.header("content-type"), Some("application/json"));
    assert_eq!(
        rename.body_json(),
        json!({ "from": "docs/new notes & #1.md", "to": "docs/归档 & notes.md" })
    );

    let delete = &requests[4];
    assert_eq!(delete.method, "POST");
    assert_eq!(delete.target, "/v1/workspace/delete");
    assert_eq!(delete.header("authorization"), Some(bearer.as_str()));
    assert_eq!(delete.header("content-type"), Some("application/json"));
    assert_eq!(delete.body_json(), json!({ "path": "docs/新 目录" }));

    for request in &requests {
        assert!(!request.target.contains(TOKEN));
        assert!(!request.body_text().contains(TOKEN));
    }
}

#[tokio::test]
async fn workspace_file_ops_map_errors_redact_messages_and_a_401_clears_the_token() {
    let server = StubServer::start(vec![
        StubResponse::json(200, auth_envelope(TOKEN, OWNER_EMAIL, "owner")),
        StubResponse::json(
            409,
            error_body(
                "already_exists",
                "workspace entry already exists; token chiron_leak_secret_0123456789 password=hunter2",
            ),
        ),
        StubResponse::json(
            409,
            error_body("already_exists", "workspace entry already exists"),
        ),
        StubResponse::json(
            409,
            error_body("already_exists", "workspace entry already exists"),
        ),
        StubResponse::json(
            409,
            error_body("not_empty", "workspace directory is not empty"),
        ),
        StubResponse::json(403, error_body("forbidden", "insufficient permissions")),
        StubResponse::json(404, error_body("not_found", "resource not found")),
        StubResponse::json(
            400,
            error_body(
                "invalid_workspace_path",
                "workspace path is invalid or escapes the workspace root",
            ),
        ),
        StubResponse::json(400, error_body("bad_request", "request body is invalid")),
        StubResponse::json(
            413,
            error_body("file_too_large", "file exceeds the configured size limit"),
        ),
        StubResponse::json(
            415,
            error_body("file_not_text", "content must not contain NUL bytes"),
        ),
        StubResponse::json(
            503,
            error_body("workspace_unavailable", "workspace is not configured"),
        ),
        StubResponse::json(401, error_body("unauthorized", "authentication required")),
    ])
    .await;
    let client = client_for(&server);
    client.bootstrap_local().await.expect("bootstrap");

    let conflict = client
        .create_workspace_file("README.md", "new")
        .await
        .expect_err("create file conflict");
    let ClientError::HttpStatus {
        status,
        code,
        message,
    } = &conflict
    else {
        panic!("expected HTTP status, got {conflict}");
    };
    assert_eq!(*status, 409);
    assert_eq!(code.as_deref(), Some("already_exists"));
    let message = message.as_deref().expect("redacted gateway message");
    assert!(!message.contains("chiron_leak_secret_0123456789"));
    assert!(!message.contains("hunter2"));
    assert!(
        message.contains("[REDACTED]"),
        "expected redaction marker in {message}"
    );
    assert!(client.is_authenticated(), "409 must keep the stored token");

    for (error, status, code) in [
        (
            client
                .create_workspace_directory("docs")
                .await
                .expect_err("directory conflict"),
            409,
            "already_exists",
        ),
        (
            client
                .rename_workspace_entry("README.md", "docs")
                .await
                .expect_err("rename conflict"),
            409,
            "already_exists",
        ),
        (
            client
                .delete_workspace_entry("docs")
                .await
                .expect_err("non-empty directory"),
            409,
            "not_empty",
        ),
        (
            client
                .rename_workspace_entry("README.md", "RENAMED.md")
                .await
                .expect_err("rename forbidden"),
            403,
            "forbidden",
        ),
        (
            client
                .delete_workspace_entry("missing.txt")
                .await
                .expect_err("delete missing"),
            404,
            "not_found",
        ),
        (
            client
                .create_workspace_file("../outside.txt", "new")
                .await
                .expect_err("invalid create path"),
            400,
            "invalid_workspace_path",
        ),
        (
            client
                .create_workspace_directory("")
                .await
                .expect_err("missing directory path"),
            400,
            "bad_request",
        ),
        (
            client
                .create_workspace_file("README.md", &"x".repeat(WORKSPACE_WRITE_MAX_BYTES + 1))
                .await
                .expect_err("oversized create content"),
            413,
            "file_too_large",
        ),
        (
            client
                .create_workspace_file("README.md", "a\0b")
                .await
                .expect_err("NUL content"),
            415,
            "file_not_text",
        ),
        (
            client
                .create_workspace_directory("docs/new")
                .await
                .expect_err("workspace unavailable"),
            503,
            "workspace_unavailable",
        ),
    ] {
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
            "HTTP {status} must keep the stored token"
        );
    }

    let unauthorized = client
        .delete_workspace_entry("README.md")
        .await
        .expect_err("401");
    assert!(
        matches!(unauthorized, ClientError::Unauthenticated(_)),
        "{unauthorized}"
    );
    assert!(!client.is_authenticated());
    let before = server.request_count();
    for error in [
        client
            .create_workspace_file("README.md", "new")
            .await
            .expect_err("signed-out create file"),
        client
            .create_workspace_directory("docs/new")
            .await
            .expect_err("signed-out create directory"),
        client
            .rename_workspace_entry("README.md", "RENAMED.md")
            .await
            .expect_err("signed-out rename"),
        client
            .delete_workspace_entry("README.md")
            .await
            .expect_err("signed-out delete"),
    ] {
        assert!(matches!(error, ClientError::Unauthenticated(_)), "{error}");
    }
    assert_eq!(
        server.request_count(),
        before,
        "a signed-out client must not contact the gateway"
    );
}

#[tokio::test]
async fn workspace_file_ops_reject_malformed_or_unconfirmed_success_payloads() {
    let server = StubServer::start(vec![
        StubResponse::json(200, auth_envelope(TOKEN, OWNER_EMAIL, "owner")),
        StubResponse::json(
            201,
            envelope(json!({"path": "a.txt", "bytes": 0, "limit": READ_FILE_MAX_BYTES})),
        ),
        StubResponse::json(
            201,
            envelope(json!({"path": "a.txt", "content": 12, "bytes": 0, "limit": READ_FILE_MAX_BYTES})),
        ),
        StubResponse::json(
            201,
            envelope(json!({"path": "a.txt", "content": "abc", "bytes": 2, "limit": READ_FILE_MAX_BYTES})),
        ),
        StubResponse::json(
            201,
            envelope(json!({"path": "/tmp/a.txt", "content": "", "bytes": 0, "limit": READ_FILE_MAX_BYTES})),
        ),
        StubResponse::json(
            201,
            envelope(json!({"name": "docs", "path": "docs", "type": "file"})),
        ),
        StubResponse::json(201, envelope(json!({"path": "docs", "type": "directory"}))),
        StubResponse::json(
            201,
            envelope(json!({"name": "other", "path": "docs", "type": "directory"})),
        ),
        StubResponse::json(
            201,
            envelope(json!({"name": "docs", "path": "docs", "type": "directory", "size": 1})),
        ),
        StubResponse::json(200, envelope(json!({"from": "a.txt", "type": "file"}))),
        StubResponse::json(
            200,
            envelope(json!({"from": "a.txt", "to": "a.txt", "type": "file"})),
        ),
        StubResponse::json(
            200,
            envelope(json!({"from": "a.txt", "to": "b.txt", "type": "symlink"})),
        ),
        StubResponse::json(
            200,
            envelope(json!({"path": "a.txt", "type": "file", "deleted": false})),
        ),
        StubResponse::json(200, envelope(json!({"path": "a.txt", "type": "file"}))),
        StubResponse::json(
            200,
            envelope(json!({"path": "a.txt", "type": "socket", "deleted": true})),
        ),
        StubResponse::json(
            200,
            json!({
                "success": false,
                "data": {"path": "a.txt", "content": "", "bytes": 0, "limit": READ_FILE_MAX_BYTES}
            })
            .to_string(),
        ),
    ])
    .await;
    let client = client_for(&server);
    client.bootstrap_local().await.expect("bootstrap");

    let mut cases: Vec<(&str, ClientError)> = Vec::new();
    cases.push((
        "missing content",
        client
            .create_workspace_file("a.txt", "")
            .await
            .expect_err("missing content"),
    ));
    cases.push((
        "wrong content type",
        client
            .create_workspace_file("a.txt", "")
            .await
            .expect_err("wrong content type"),
    ));
    cases.push((
        "bytes mismatch",
        client
            .create_workspace_file("a.txt", "abc")
            .await
            .expect_err("bytes mismatch"),
    ));
    cases.push((
        "absolute created path",
        client
            .create_workspace_file("a.txt", "")
            .await
            .expect_err("absolute path"),
    ));
    cases.push((
        "directory reported as file",
        client
            .create_workspace_directory("docs")
            .await
            .expect_err("directory kind"),
    ));
    cases.push((
        "directory missing name",
        client
            .create_workspace_directory("docs")
            .await
            .expect_err("missing name"),
    ));
    cases.push((
        "directory name mismatch",
        client
            .create_workspace_directory("docs")
            .await
            .expect_err("name mismatch"),
    ));
    cases.push((
        "directory carries size",
        client
            .create_workspace_directory("docs")
            .await
            .expect_err("directory size"),
    ));
    cases.push((
        "rename missing target",
        client
            .rename_workspace_entry("a.txt", "b.txt")
            .await
            .expect_err("missing target"),
    ));
    cases.push((
        "rename unchanged path",
        client
            .rename_workspace_entry("a.txt", "a.txt")
            .await
            .expect_err("unchanged path"),
    ));
    cases.push((
        "rename non-regular kind",
        client
            .rename_workspace_entry("a.txt", "b.txt")
            .await
            .expect_err("non-regular kind"),
    ));
    cases.push((
        "delete not confirmed",
        client
            .delete_workspace_entry("a.txt")
            .await
            .expect_err("not confirmed"),
    ));
    cases.push((
        "delete missing confirmation flag",
        client
            .delete_workspace_entry("a.txt")
            .await
            .expect_err("missing confirmation flag"),
    ));
    cases.push((
        "delete non-regular kind",
        client
            .delete_workspace_entry("a.txt")
            .await
            .expect_err("non-regular kind"),
    ));
    cases.push((
        "success false envelope",
        client
            .create_workspace_file("a.txt", "")
            .await
            .expect_err("success false envelope"),
    ));

    for (label, error) in cases {
        assert!(
            matches!(error, ClientError::InvalidResponse(_)),
            "{label}: expected InvalidResponse, got {error}"
        );
        assert!(
            client.is_authenticated(),
            "{label}: malformed payloads keep the stored token"
        );
    }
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

fn git_entry_json(status: &str, path: &str, untracked: bool, conflicted: bool) -> Value {
    json!({
        "status": status,
        "path": path,
        "untracked": untracked,
        "conflicted": conflicted
    })
}

fn git_status_json(entries: Value, clean: bool, truncated: bool) -> Value {
    json!({
        "branch": "main",
        "head": HEAD,
        "detached": false,
        "clean": clean,
        "entries": entries,
        "truncated": truncated
    })
}

fn git_diff_json(staged: bool, diff: &str, bytes: Value, limit: Value) -> Value {
    json!({
        "staged": staged,
        "diff": diff,
        "bytes": bytes,
        "limit": limit
    })
}

#[tokio::test]
async fn workspace_search_builds_encoded_url_and_parses_name_and_content_matches() {
    let query = "main & more? #";
    let bare = json!({
        "query": "x",
        "path": ".",
        "depth": 8,
        "limit": 50,
        "case_sensitive": false,
        "matches": [],
        "truncated": false,
        "files_scanned": 0
    });
    let full = json!({
        "query": query,
        "path": "src/指南 1",
        "depth": 3,
        "limit": 10,
        "case_sensitive": true,
        "matches": [
            { "kind": "name", "path": "src/指南 1/needle-notes.txt" },
            {
                "kind": "content",
                "path": "src/指南 1/lib.rs",
                "line": 7,
                "text": "let needle = 1; // 指南"
            }
        ],
        "truncated": true,
        "files_scanned": 5
    });
    let server = StubServer::start(vec![
        StubResponse::json(200, auth_envelope(TOKEN, OWNER_EMAIL, "owner")),
        StubResponse::json(200, envelope(full)),
        StubResponse::json(200, bare.to_string()),
    ])
    .await;
    let client = client_for(&server);
    client.bootstrap_local().await.expect("bootstrap");

    let results = client
        .search_workspace(
            &WorkspaceSearchQuery::new(query)
                .path("src/指南 1")
                .depth(3)
                .limit(10)
                .case_sensitive(true),
        )
        .await
        .expect("workspace search");
    assert_eq!(
        results,
        WorkspaceSearchResults {
            query: query.to_owned(),
            path: "src/指南 1".to_owned(),
            depth: 3,
            limit: 10,
            case_sensitive: true,
            matches: vec![
                WorkspaceSearchMatch {
                    kind: WorkspaceSearchMatchKind::Name,
                    path: "src/指南 1/needle-notes.txt".to_owned(),
                    line: None,
                    text: None,
                },
                WorkspaceSearchMatch {
                    kind: WorkspaceSearchMatchKind::Content,
                    path: "src/指南 1/lib.rs".to_owned(),
                    line: Some(7),
                    text: Some("let needle = 1; // 指南".to_owned()),
                },
            ],
            truncated: true,
            files_scanned: 5,
        }
    );

    // Bare object without envelope and default query builder values.
    let defaults = client
        .search_workspace(&WorkspaceSearchQuery::new("x"))
        .await
        .expect("bare search");
    assert_eq!(
        defaults,
        WorkspaceSearchResults {
            query: "x".to_owned(),
            path: ".".to_owned(),
            depth: 8,
            limit: 50,
            case_sensitive: false,
            matches: Vec::new(),
            truncated: false,
            files_scanned: 0,
        }
    );

    let requests = server.requests();
    assert_eq!(requests.len(), 3);
    let bearer = format!("Bearer {TOKEN}");
    for (request, target) in requests[1..].iter().zip([
        "/v1/workspace/search?query=main+%26+more%3F+%23&path=src%2F%E6%8C%87%E5%8D%97+1&depth=3&limit=10&case_sensitive=true",
        "/v1/workspace/search?query=x&path=.&depth=8&limit=50&case_sensitive=false",
    ]) {
        assert_eq!(request.method, "GET");
        assert_eq!(request.target, target);
        assert_eq!(request.header("authorization"), Some(bearer.as_str()));
        assert!(request.body.is_empty(), "workspace search has no body");
        assert!(!request.target.contains(TOKEN));
    }
}

#[tokio::test]
async fn workspace_git_status_and_diff_encode_requests_and_parse_real_shapes() {
    let staged_diff = "diff --git a/README.md b/README.md\n--- a/README.md\n+++ b/README.md\n@@ -1 +1 @@\n-old\n+new\n";
    let unstaged_diff = "diff --git a/src/main.rs b/src/main.rs\n@@ -1 +1 @@\n-fn main() {}\n+fn main() { let _ = 1; }\n";
    let status = json!({
        "branch": "main",
        "head": HEAD,
        "detached": false,
        "clean": false,
        "entries": [
            { "status": ".M", "path": "src/main.rs", "untracked": false, "conflicted": false },
            {
                "status": "M.",
                "path": "README.md",
                "orig_path": "docs/README.md",
                "untracked": false,
                "conflicted": false
            },
            { "status": "A.", "path": "src/new.rs", "untracked": false, "conflicted": false },
            { "status": "??", "path": "notes.txt", "untracked": true, "conflicted": false },
            { "status": "UU", "path": "conflict.txt", "untracked": false, "conflicted": true }
        ],
        "truncated": true
    });
    let detached = json!({
        "branch": null,
        "head": HEAD,
        "detached": true,
        "clean": true,
        "entries": [],
        "truncated": false
    });
    let server = StubServer::start(vec![
        StubResponse::json(200, auth_envelope(TOKEN, OWNER_EMAIL, "owner")),
        StubResponse::json(200, envelope(status)),
        StubResponse::json(
            200,
            envelope(git_diff_json(
                true,
                staged_diff,
                json!(staged_diff.len()),
                json!(WORKSPACE_GIT_MAX_DIFF_BYTES),
            )),
        ),
        StubResponse::json(
            200,
            format!(
                "{{\"staged\":false,\"diff\":{},\"bytes\":{},\"limit\":{}}}",
                serde_json::to_string(unstaged_diff).expect("encode diff"),
                unstaged_diff.len(),
                WORKSPACE_GIT_MAX_DIFF_BYTES
            ),
        ),
        StubResponse::json(200, detached.to_string()),
    ])
    .await;
    let client = client_for(&server);
    client.bootstrap_local().await.expect("bootstrap");

    let status = client.workspace_git_status().await.expect("git status");
    assert_eq!(
        status,
        WorkspaceGitStatus {
            branch: Some("main".to_owned()),
            head: Some(HEAD.to_owned()),
            detached: false,
            clean: false,
            entries: vec![
                WorkspaceGitStatusEntry {
                    status: ".M".to_owned(),
                    path: "src/main.rs".to_owned(),
                    orig_path: None,
                    untracked: false,
                    conflicted: false,
                },
                WorkspaceGitStatusEntry {
                    status: "M.".to_owned(),
                    path: "README.md".to_owned(),
                    orig_path: Some("docs/README.md".to_owned()),
                    untracked: false,
                    conflicted: false,
                },
                WorkspaceGitStatusEntry {
                    status: "A.".to_owned(),
                    path: "src/new.rs".to_owned(),
                    orig_path: None,
                    untracked: false,
                    conflicted: false,
                },
                WorkspaceGitStatusEntry {
                    status: "??".to_owned(),
                    path: "notes.txt".to_owned(),
                    orig_path: None,
                    untracked: true,
                    conflicted: false,
                },
                WorkspaceGitStatusEntry {
                    status: "UU".to_owned(),
                    path: "conflict.txt".to_owned(),
                    orig_path: None,
                    untracked: false,
                    conflicted: true,
                },
            ],
            truncated: true,
        }
    );

    let staged = client.workspace_git_diff(true).await.expect("staged diff");
    assert_eq!(
        staged,
        WorkspaceGitDiff {
            staged: true,
            diff: staged_diff.to_owned(),
            bytes: staged_diff.len(),
            limit: WORKSPACE_GIT_MAX_DIFF_BYTES,
        }
    );
    let unstaged = client
        .workspace_git_diff(false)
        .await
        .expect("unstaged diff");
    assert_eq!(
        unstaged,
        WorkspaceGitDiff {
            staged: false,
            diff: unstaged_diff.to_owned(),
            bytes: unstaged_diff.len(),
            limit: WORKSPACE_GIT_MAX_DIFF_BYTES,
        }
    );

    let detached = client
        .workspace_git_status()
        .await
        .expect("bare detached status");
    assert_eq!(
        detached,
        WorkspaceGitStatus {
            branch: None,
            head: Some(HEAD.to_owned()),
            detached: true,
            clean: true,
            entries: Vec::new(),
            truncated: false,
        }
    );

    let requests = server.requests();
    assert_eq!(requests.len(), 5);
    let bearer = format!("Bearer {TOKEN}");
    for (request, target) in requests[1..].iter().zip([
        "/v1/workspace/git/status",
        "/v1/workspace/git/diff?staged=true",
        "/v1/workspace/git/diff?staged=false",
        "/v1/workspace/git/status",
    ]) {
        assert_eq!(request.method, "GET", "git reads are read-only");
        assert_eq!(request.target, target);
        assert_eq!(request.header("authorization"), Some(bearer.as_str()));
        assert!(request.body.is_empty(), "git reads have no body");
        assert!(!request.target.contains(TOKEN));
    }
}

#[tokio::test]
async fn workspace_search_and_git_map_errors_redact_messages_and_a_401_clears_the_token() {
    let server = StubServer::start(vec![
        StubResponse::json(200, auth_envelope(TOKEN, OWNER_EMAIL, "owner")),
        StubResponse::json(400, error_body("bad_request", "search request is invalid")),
        StubResponse::json(403, error_body("forbidden", "insufficient permissions")),
        StubResponse::json(
            413,
            error_body("file_too_large", "file exceeds the configured size limit"),
        ),
        StubResponse::json(
            503,
            error_body("workspace_unavailable", "workspace is not configured"),
        ),
        StubResponse::json(500, error_body("internal_error", "internal server error")),
        StubResponse::json(
            409,
            error_body(
                "not_a_git_repository",
                "workspace is not a git repository; token chiron_leak_secret_0123456789 password=hunter2",
            ),
        ),
        StubResponse::json(
            503,
            error_body(
                "git_unavailable",
                "git is unavailable or cannot inspect the workspace repository",
            ),
        ),
        StubResponse::json(504, error_body("git_timeout", "git command timed out")),
        StubResponse::json(
            413,
            error_body("file_too_large", "file exceeds the configured size limit"),
        ),
        StubResponse::json(403, error_body("forbidden", "insufficient permissions")),
        StubResponse::json(401, error_body("unauthorized", "authentication required")),
    ])
    .await;
    let client = client_for(&server);
    client.bootstrap_local().await.expect("bootstrap");

    for (status, code) in [
        (400, "bad_request"),
        (403, "forbidden"),
        (413, "file_too_large"),
        (503, "workspace_unavailable"),
        (500, "internal_error"),
    ] {
        let error = client
            .search_workspace(&WorkspaceSearchQuery::new("needle"))
            .await
            .expect_err("scripted search error");
        assert!(
            matches!(
                &error,
                ClientError::HttpStatus {
                    status: got,
                    code: Some(got_code),
                    ..
                } if *got == status && got_code == code
            ),
            "expected search HTTP {status} {code}, got {error}"
        );
        assert!(
            client.is_authenticated(),
            "HTTP {status} must keep the token"
        );
    }

    let not_a_repo = client
        .workspace_git_status()
        .await
        .expect_err("not a repository");
    let ClientError::HttpStatus {
        status,
        code,
        message,
    } = &not_a_repo
    else {
        panic!("expected HTTP status, got {not_a_repo}");
    };
    assert_eq!(*status, 409);
    assert_eq!(code.as_deref(), Some("not_a_git_repository"));
    let message = message.as_deref().expect("redacted gateway message");
    assert!(!message.contains("chiron_leak_secret_0123456789"));
    assert!(!message.contains("hunter2"));
    assert!(
        message.contains("[REDACTED]"),
        "expected redaction marker in {message}"
    );
    assert!(client.is_authenticated(), "409 must keep the token");

    let unavailable = client
        .workspace_git_status()
        .await
        .expect_err("git unavailable");
    assert!(
        matches!(
            &unavailable,
            ClientError::HttpStatus {
                status: 503,
                code: Some(code),
                ..
            } if code == "git_unavailable"
        ),
        "{unavailable}"
    );
    assert!(client.is_authenticated(), "503 must keep the token");

    let timeout = client
        .workspace_git_diff(false)
        .await
        .expect_err("git timeout");
    assert!(
        matches!(
            &timeout,
            ClientError::HttpStatus {
                status: 504,
                code: Some(code),
                ..
            } if code == "git_timeout"
        ),
        "{timeout}"
    );
    assert!(client.is_authenticated(), "504 must keep the token");

    for (status, code) in [(413, "file_too_large"), (403, "forbidden")] {
        let error = client
            .workspace_git_diff(true)
            .await
            .expect_err("scripted git error");
        assert!(
            matches!(
                &error,
                ClientError::HttpStatus {
                    status: got,
                    code: Some(got_code),
                    ..
                } if *got == status && got_code == code
            ),
            "expected git HTTP {status} {code}, got {error}"
        );
        assert!(
            client.is_authenticated(),
            "HTTP {status} must keep the token"
        );
    }

    let unauthorized = client.workspace_git_diff(false).await.expect_err("401");
    assert!(
        matches!(unauthorized, ClientError::Unauthenticated(_)),
        "{unauthorized}"
    );
    assert!(!client.is_authenticated());
    let before = server.request_count();
    for error in [
        client
            .search_workspace(&WorkspaceSearchQuery::new("needle"))
            .await
            .expect_err("signed-out search"),
        client
            .workspace_git_status()
            .await
            .expect_err("signed-out status"),
        client
            .workspace_git_diff(true)
            .await
            .expect_err("signed-out diff"),
    ] {
        assert!(matches!(error, ClientError::Unauthenticated(_)), "{error}");
    }
    assert_eq!(
        server.request_count(),
        before,
        "a signed-out client must not contact the gateway"
    );
}

#[tokio::test]
async fn workspace_search_rejects_malformed_or_out_of_bounds_responses() {
    let search = |matches: Value, limit: u32, depth: u32, files_scanned: u64| {
        json!({
            "query": "needle",
            "path": ".",
            "depth": depth,
            "limit": limit,
            "case_sensitive": false,
            "matches": matches,
            "truncated": false,
            "files_scanned": files_scanned
        })
    };
    let with = |base: Value, key: &str, value: Value| {
        let mut base = base;
        base[key] = value;
        base
    };
    let without = |base: Value, key: &str| {
        let mut base = base;
        base.as_object_mut().expect("object").remove(key);
        base
    };
    let valid_content = json!([{
        "kind": "content",
        "path": "src/lib.rs",
        "line": 3,
        "text": "let needle = 1;"
    }]);
    let mut cases: Vec<(&str, String)> = vec![
        (
            "response is not an object",
            envelope(json!("not an object")),
        ),
        (
            "success envelope without data",
            json!({ "success": true }).to_string(),
        ),
        (
            "success false with a success HTTP status",
            json!({ "success": false, "data": { "query": "needle" } }).to_string(),
        ),
        (
            "missing matches",
            envelope(without(search(valid_content.clone(), 50, 8, 1), "matches")),
        ),
        (
            "unknown match kind",
            envelope(search(
                json!([{ "kind": "regex", "path": "src/lib.rs" }]),
                50,
                8,
                1,
            )),
        ),
        (
            "content match without a line",
            envelope(search(
                json!([{ "kind": "content", "path": "src/lib.rs", "text": "needle" }]),
                50,
                8,
                1,
            )),
        ),
        (
            "content match with line zero",
            envelope(search(
                json!([{
                    "kind": "content",
                    "path": "src/lib.rs",
                    "line": 0,
                    "text": "needle"
                }]),
                50,
                8,
                1,
            )),
        ),
        (
            "content match without text",
            envelope(search(
                json!([{ "kind": "content", "path": "src/lib.rs", "line": 3 }]),
                50,
                8,
                1,
            )),
        ),
        (
            "name match with a line",
            envelope(search(
                json!([{ "kind": "name", "path": "needle.txt", "line": 1 }]),
                50,
                8,
                1,
            )),
        ),
        (
            "absolute match path",
            envelope(search(
                json!([{ "kind": "name", "path": "/etc/needle" }]),
                50,
                8,
                1,
            )),
        ),
        (
            "escaping match path",
            envelope(search(
                json!([{ "kind": "name", "path": "../needle.txt" }]),
                50,
                8,
                1,
            )),
        ),
        (
            "absolute search path",
            envelope(with(
                search(valid_content.clone(), 50, 8, 1),
                "path",
                json!("C:/workspace"),
            )),
        ),
        ("zero limit", envelope(search(json!([]), 0, 8, 1))),
        ("limit over maximum", envelope(search(json!([]), 201, 8, 1))),
        (
            "depth over maximum",
            envelope(search(valid_content.clone(), 50, 17, 1)),
        ),
        (
            "more matches than the limit",
            envelope(search(
                json!([
                    { "kind": "name", "path": "a.txt" },
                    { "kind": "name", "path": "b.txt" }
                ]),
                1,
                8,
                2,
            )),
        ),
        (
            "too many scanned files",
            envelope(search(json!([]), 50, 8, 5001)),
        ),
        (
            "missing files_scanned",
            envelope(without(search(json!([]), 50, 8, 0), "files_scanned")),
        ),
        (
            "negative files_scanned",
            envelope(with(
                search(json!([]), 50, 8, 0),
                "files_scanned",
                json!(-1),
            )),
        ),
        (
            "missing query",
            envelope(without(search(json!([]), 50, 8, 0), "query")),
        ),
    ];

    let mut responses = vec![StubResponse::json(
        200,
        auth_envelope(TOKEN, OWNER_EMAIL, "owner"),
    )];
    for (_, body) in &cases {
        responses.push(StubResponse::json(200, body.clone()));
    }
    let server = StubServer::start(responses).await;
    let client = client_for(&server);
    client.bootstrap_local().await.expect("bootstrap");
    for (name, _) in cases.drain(..) {
        let error = client
            .search_workspace(&WorkspaceSearchQuery::new("needle"))
            .await
            .expect_err("malformed response must fail");
        assert!(
            matches!(error, ClientError::InvalidResponse(_)),
            "{name}: expected InvalidResponse, got {error}"
        );
        assert!(
            client.is_authenticated(),
            "{name}: a malformed success response must not clear the token"
        );
    }
    assert_eq!(server.request_count(), 21);
}

#[tokio::test]
async fn workspace_git_status_rejects_malformed_or_inconsistent_responses() {
    let with = |base: Value, key: &str, value: Value| {
        let mut base = base;
        base[key] = value;
        base
    };
    let without = |base: Value, key: &str| {
        let mut base = base;
        base.as_object_mut().expect("object").remove(key);
        base
    };
    let mut cases: Vec<(&str, String)> = vec![
        ("response is not an object", envelope(json!([]))),
        (
            "missing entries",
            envelope(without(git_status_json(json!([]), true, false), "entries")),
        ),
        (
            "missing clean",
            envelope(without(git_status_json(json!([]), true, false), "clean")),
        ),
        (
            "one-character status",
            envelope(git_status_json(
                json!([git_entry_json("M", "a.rs", false, false)]),
                false,
                false,
            )),
        ),
        (
            "unknown status pair",
            envelope(git_status_json(
                json!([git_entry_json("XY", "a.rs", false, false)]),
                false,
                false,
            )),
        ),
        (
            "untracked pair marked tracked",
            envelope(git_status_json(
                json!([git_entry_json("??", "new.txt", false, false)]),
                false,
                false,
            )),
        ),
        (
            "tracked pair marked untracked",
            envelope(git_status_json(
                json!([git_entry_json(".M", "a.rs", true, false)]),
                false,
                false,
            )),
        ),
        (
            "unmerged pair marked not conflicted",
            envelope(git_status_json(
                json!([git_entry_json("UU", "conflict.txt", false, false)]),
                false,
                false,
            )),
        ),
        (
            "ordinary pair marked conflicted",
            envelope(git_status_json(
                json!([git_entry_json("M.", "a.rs", false, true)]),
                false,
                false,
            )),
        ),
        (
            "clean with entries",
            envelope(git_status_json(
                json!([git_entry_json(".M", "a.rs", false, false)]),
                true,
                false,
            )),
        ),
        (
            "not clean without entries or truncation",
            envelope(git_status_json(json!([]), false, false)),
        ),
        (
            "truncated but reported clean",
            envelope(git_status_json(json!([]), true, true)),
        ),
        (
            "entries not an array",
            envelope(git_status_json(json!({}), true, false)),
        ),
        (
            "absolute entry path",
            envelope(git_status_json(
                json!([git_entry_json(".M", "/etc/passwd", false, false)]),
                false,
                false,
            )),
        ),
        (
            "escaping entry path",
            envelope(git_status_json(
                json!([git_entry_json(".M", "../outside.rs", false, false)]),
                false,
                false,
            )),
        ),
        (
            "escaping orig_path",
            envelope(git_status_json(
                json!([{
                    "status": "R.",
                    "path": "a.rs",
                    "orig_path": "../outside.rs",
                    "untracked": false,
                    "conflicted": false
                }]),
                false,
                false,
            )),
        ),
        (
            "short head",
            envelope(with(
                git_status_json(json!([]), true, false),
                "head",
                json!("abc123"),
            )),
        ),
        (
            "non-hex head",
            envelope(with(
                git_status_json(json!([]), true, false),
                "head",
                json!("z".repeat(40)),
            )),
        ),
        (
            "empty branch",
            envelope(with(
                git_status_json(json!([]), true, false),
                "branch",
                json!(""),
            )),
        ),
        (
            "detached with a branch name",
            envelope(with(
                git_status_json(json!([]), true, false),
                "detached",
                json!(true),
            )),
        ),
        (
            "missing branch without detached",
            envelope(with(
                git_status_json(json!([]), true, false),
                "branch",
                Value::Null,
            )),
        ),
        (
            "too many entries",
            envelope(git_status_json(
                Value::Array(
                    (0..501)
                        .map(|_| git_entry_json(".M", "a.rs", false, false))
                        .collect(),
                ),
                false,
                true,
            )),
        ),
    ];

    let mut responses = vec![StubResponse::json(
        200,
        auth_envelope(TOKEN, OWNER_EMAIL, "owner"),
    )];
    for (_, body) in &cases {
        responses.push(StubResponse::json(200, body.clone()));
    }
    let server = StubServer::start(responses).await;
    let client = client_for(&server);
    client.bootstrap_local().await.expect("bootstrap");
    let total = cases.len() + 1;
    for (name, _) in cases.drain(..) {
        let error = client
            .workspace_git_status()
            .await
            .expect_err("malformed status must fail");
        assert!(
            matches!(error, ClientError::InvalidResponse(_)),
            "{name}: expected InvalidResponse, got {error}"
        );
        assert!(client.is_authenticated(), "{name}");
    }
    assert_eq!(server.request_count(), total);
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

/// 在测试临时仓库中运行 git；隔离全局/系统配置与外部 Git 环境。
fn run_git(root: &Path, args: &[&str]) -> bool {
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
    run_git(root, &["init", "-q"])
        && run_git(root, &["config", "user.name", "Chiron Test"])
        && run_git(
            root,
            &["config", "user.email", "chiron-test@example.invalid"],
        )
        && run_git(root, &["config", "commit.gpgsign", "false"])
        && run_git(root, &["config", "core.autocrlf", "false"])
}

#[tokio::test]
async fn workspace_search_client_round_trip_real_gateway_and_workspace() {
    let tree = TempTree::new("search-gateway");
    let root = tree.path.join("workspace");
    fs::create_dir_all(root.join("notes")).expect("create notes");
    fs::create_dir_all(root.join("src")).expect("create src");
    fs::create_dir_all(root.join("docs")).expect("create docs");
    fs::create_dir_all(root.join(".git")).expect("create git dir");
    fs::write(root.join("README.md"), "# Chiron\n").expect("write README");
    fs::write(root.join("notes").join("chiron-guide.md"), "needle note\n").expect("write note");
    fs::write(
        root.join("src").join("main.rs"),
        "fn main() {\n    let Needle = 1;\n}\n",
    )
    .expect("write main");
    fs::write(root.join("docs").join("指南 1.md"), "# 指南 & more\n").expect("write doc");
    fs::write(root.join(".env"), "SECRET=needle\n").expect("write env");
    fs::write(
        root.join(".git").join("config"),
        "[core]\n\tmarker = needle\n",
    )
    .expect("write git config");
    let mut big = b"needle ".to_vec();
    big.resize(READ_FILE_MAX_BYTES + 1, b'a');
    fs::write(root.join("big.txt"), big).expect("write big");
    fs::write(root.join("binary.dat"), b"needle\0binary").expect("write binary");
    let workspace = Arc::new(Workspace::open_existing(&root).expect("open workspace fixture"));
    let host_root = workspace.root().to_string_lossy().into_owned();
    let state = AppState::new(Default::default()).with_workspace(workspace);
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

    // 默认字面量、不区分大小写：文件名与内容都命中真实引擎结果。
    let results = client
        .search_workspace(&WorkspaceSearchQuery::new("chiron"))
        .await
        .expect("search chiron");
    assert_eq!(results.query, "chiron");
    assert_eq!(results.path, ".");
    assert_eq!(results.depth, WORKSPACE_SEARCH_DEFAULT_DEPTH);
    assert_eq!(results.limit, WORKSPACE_SEARCH_DEFAULT_LIMIT);
    assert!(!results.case_sensitive);
    assert!(!results.truncated);
    assert!(results.matches.iter().any(|item| {
        item.kind == WorkspaceSearchMatchKind::Name
            && item.path == "notes/chiron-guide.md"
            && item.line.is_none()
            && item.text.is_none()
    }));
    assert!(results.matches.iter().any(|item| {
        item.kind == WorkspaceSearchMatchKind::Content
            && item.path == "README.md"
            && item.line == Some(1)
            && item.text.as_deref() == Some("# Chiron")
    }));
    for item in &results.matches {
        assert!(!item.path.contains(&host_root), "host path leaked");
        assert!(!item.path.is_empty());
        assert!(!item.path.starts_with('/'));
    }

    // 区分大小写是真实查询参数，不是客户端过滤。
    let sensitive = client
        .search_workspace(&WorkspaceSearchQuery::new("Chiron").case_sensitive(true))
        .await
        .expect("case-sensitive hit");
    assert!(sensitive.case_sensitive);
    assert_eq!(
        sensitive.matches,
        vec![WorkspaceSearchMatch {
            kind: WorkspaceSearchMatchKind::Content,
            path: "README.md".to_owned(),
            line: Some(1),
            text: Some("# Chiron".to_owned()),
        }]
    );
    let no_hit = client
        .search_workspace(&WorkspaceSearchQuery::new("CHIRON").case_sensitive(true))
        .await
        .expect("case-sensitive miss");
    assert!(no_hit.matches.is_empty());
    assert!(!no_hit.truncated);

    // 字面量里的空格、& 与中文经 URL 编码后原样到达网关并命中真实行。
    let literal = client
        .search_workspace(&WorkspaceSearchQuery::new("指南 & more"))
        .await
        .expect("literal unicode search");
    assert_eq!(
        literal.matches,
        vec![WorkspaceSearchMatch {
            kind: WorkspaceSearchMatchKind::Content,
            path: "docs/指南 1.md".to_owned(),
            line: Some(1),
            text: Some("# 指南 & more".to_owned()),
        }]
    );

    // 起始路径/深度/上限被真实回显，结果限制在起始路径下。
    let scoped = client
        .search_workspace(
            &WorkspaceSearchQuery::new("Needle")
                .path("src")
                .depth(0)
                .limit(10),
        )
        .await
        .expect("scoped search");
    assert_eq!(scoped.path, "src");
    assert_eq!(scoped.depth, 0);
    assert_eq!(scoped.limit, 10);
    assert!(
        scoped
            .matches
            .iter()
            .all(|item| item.path.starts_with("src/"))
    );
    assert!(scoped.matches.iter().any(|item| {
        item.kind == WorkspaceSearchMatchKind::Content
            && item.path == "src/main.rs"
            && item.line == Some(2)
            && item.text.as_deref() == Some("    let Needle = 1;")
    }));

    // limit=1 会真实截断并标记 truncated。
    let one = client
        .search_workspace(&WorkspaceSearchQuery::new("needle").limit(1))
        .await
        .expect("limit one");
    assert_eq!(one.matches.len(), 1);
    assert!(one.truncated);
    assert!(one.files_scanned > 0);

    // 敏感路径（.env/.git）、二进制与超过读取上限的文件不会产生内容或名称命中。
    let needles = client
        .search_workspace(&WorkspaceSearchQuery::new("needle"))
        .await
        .expect("needle search");
    let mut paths: Vec<&str> = needles
        .matches
        .iter()
        .map(|item| item.path.as_str())
        .collect();
    paths.sort_unstable();
    assert_eq!(paths, ["notes/chiron-guide.md", "src/main.rs"]);
    assert!(
        needles
            .matches
            .iter()
            .all(|item| item.kind == WorkspaceSearchMatchKind::Content)
    );

    // 真实网关错误语义：400/404 保留状态与错误码，不清 token。
    let absolute = root.join("README.md").to_string_lossy().into_owned();
    for (query, expected_status, expected_code) in [
        (WorkspaceSearchQuery::new(""), 400, "bad_request"),
        (WorkspaceSearchQuery::new("line\nbreak"), 400, "bad_request"),
        (WorkspaceSearchQuery::new("x").depth(17), 400, "bad_request"),
        (WorkspaceSearchQuery::new("x").limit(0), 400, "bad_request"),
        (
            WorkspaceSearchQuery::new("x").limit(201),
            400,
            "bad_request",
        ),
        (
            WorkspaceSearchQuery::new("x").path(".git"),
            400,
            "invalid_workspace_path",
        ),
        (
            WorkspaceSearchQuery::new("x").path("../outside"),
            400,
            "invalid_workspace_path",
        ),
        (
            WorkspaceSearchQuery::new("x").path(absolute.as_str()),
            400,
            "invalid_workspace_path",
        ),
        (
            WorkspaceSearchQuery::new("x").path("missing"),
            404,
            "not_found",
        ),
    ] {
        let error = client
            .search_workspace(&query)
            .await
            .expect_err("invalid search must fail");
        assert!(
            matches!(
                &error,
                ClientError::HttpStatus {
                    status,
                    code: Some(code),
                    ..
                } if *status == expected_status && code == expected_code
            ),
            "expected {expected_status} {expected_code}, got {error}"
        );
        assert!(
            !error.to_string().contains(&host_root),
            "host path leaked: {error}"
        );
        assert!(
            client.is_authenticated(),
            "HTTP {expected_status} keeps the token"
        );
    }

    // 真实 403：guest 没有 chat:read，保持 token。
    let guest = client_for_base(&base);
    guest
        .login("guest@example.com", PASSWORD)
        .await
        .expect("guest login");
    let forbidden = guest
        .search_workspace(&WorkspaceSearchQuery::new("chiron"))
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

    stop_gateway(shutdown_tx, server).await;

    // 真实 503：未配置工作区的部署。
    let (bare_base, bare_stop, bare_server) =
        start_gateway(AppState::new(Default::default())).await;
    let bare = client_for_base(&bare_base);
    bare.bootstrap_local().await.expect("bootstrap bare owner");
    let unavailable = bare
        .search_workspace(&WorkspaceSearchQuery::new("needle"))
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
    stop_gateway(bare_stop, bare_server).await;
}

#[tokio::test]
async fn workspace_git_client_round_trip_real_repository_and_non_repository() {
    if !git_available() {
        eprintln!("skipping real git client assertions: git is not available on this host");
        return;
    }

    let tree = TempTree::new("git-gateway");
    let root = tree.path.join("workspace");
    fs::create_dir_all(root.join("src")).expect("create src");
    fs::write(root.join("README.md"), "# Chiron\n").expect("write README");
    fs::write(root.join("src").join("main.rs"), "fn main() {}\n").expect("write main");
    assert!(init_git_repo(&root), "git init/config failed");
    assert!(run_git(&root, &["add", "-A"]), "git add -A failed");
    assert!(
        run_git(&root, &["commit", "-q", "-m", "initial"]),
        "initial commit failed"
    );
    // 未暂存修改（.M）、已暂存新增（A.）与未跟踪（??）各一份。
    fs::write(
        root.join("src").join("main.rs"),
        "fn main() { let _ = 1; }\n",
    )
    .expect("modify main");
    fs::write(root.join("src").join("new.rs"), "pub fn added() {}\n").expect("add new.rs");
    assert!(
        run_git(&root, &["add", "src/new.rs"]),
        "git add staged failed"
    );
    fs::write(root.join("notes.txt"), "untracked\n").expect("write untracked");
    let workspace = Arc::new(Workspace::open_existing(&root).expect("open git fixture"));
    let host_root = workspace.root().to_string_lossy().into_owned();
    let state = AppState::new(Default::default()).with_workspace(workspace);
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

    // 真实 git status --porcelain=v2：分支、完整 HEAD、分离标记、clean 与条目。
    let status = client.workspace_git_status().await.expect("git status");
    assert!(
        status
            .branch
            .as_deref()
            .is_some_and(|branch| !branch.is_empty()),
        "expected a branch"
    );
    let head = status.head.as_deref().expect("committed HEAD");
    assert!(
        (40..=64).contains(&head.len()) && head.bytes().all(|b| b.is_ascii_hexdigit()),
        "HEAD must be a full hex object id: {head}"
    );
    assert!(!status.detached);
    assert!(!status.clean);
    assert!(!status.truncated);
    let entry = |path: &str| {
        status
            .entries
            .iter()
            .find(|entry| entry.path == path)
            .unwrap_or_else(|| panic!("missing git entry {path}: {:?}", status.entries))
    };
    let modified = entry("src/main.rs");
    assert_eq!(modified.status, ".M");
    assert!(!modified.untracked);
    assert!(!modified.conflicted);
    let added = entry("src/new.rs");
    assert_eq!(added.status, "A.");
    assert!(!added.untracked);
    let untracked = entry("notes.txt");
    assert_eq!(untracked.status, "??");
    assert!(untracked.untracked);
    assert!(!untracked.conflicted);
    assert!(
        status
            .entries
            .iter()
            .all(|entry| !entry.path.contains(&host_root))
    );

    // 未暂存差异来自工作树相对 index：包含修改的 main.rs，不包含已暂存的 new.rs。
    let unstaged = client
        .workspace_git_diff(false)
        .await
        .expect("unstaged diff");
    assert!(!unstaged.staged);
    assert_eq!(unstaged.bytes, unstaged.diff.len());
    assert_eq!(unstaged.limit, WORKSPACE_GIT_MAX_DIFF_BYTES);
    assert!(
        unstaged
            .diff
            .contains("diff --git a/src/main.rs b/src/main.rs"),
        "{}",
        unstaged.diff
    );
    assert!(
        unstaged.diff.contains("-fn main() {}\n"),
        "{}",
        unstaged.diff
    );
    assert!(
        unstaged.diff.contains("+fn main() { let _ = 1; }\n"),
        "{}",
        unstaged.diff
    );
    assert!(!unstaged.diff.contains("src/new.rs"), "{}", unstaged.diff);

    // 已暂存差异来自 index 相对 HEAD：包含新增的 new.rs，不包含未暂存的 main.rs。
    let staged = client.workspace_git_diff(true).await.expect("staged diff");
    assert!(staged.staged);
    assert_eq!(staged.bytes, staged.diff.len());
    assert_eq!(staged.limit, WORKSPACE_GIT_MAX_DIFF_BYTES);
    assert!(
        staged.diff.contains("diff --git a/src/new.rs b/src/new.rs"),
        "{}",
        staged.diff
    );
    assert!(
        staged.diff.contains("+pub fn added() {}\n"),
        "{}",
        staged.diff
    );
    assert!(!staged.diff.contains("src/main.rs"), "{}", staged.diff);

    // 全部提交后：clean、条目为空、两侧差异都为空。
    assert!(run_git(&root, &["add", "-A"]), "git add -A failed");
    assert!(
        run_git(&root, &["commit", "-q", "-m", "second"]),
        "second commit failed"
    );
    let clean = client.workspace_git_status().await.expect("clean status");
    assert!(clean.clean);
    assert!(clean.entries.is_empty());
    assert!(!clean.truncated);
    assert!(!clean.detached);
    let empty = client
        .workspace_git_diff(false)
        .await
        .expect("empty unstaged diff");
    assert_eq!(empty.diff, "");
    assert_eq!(empty.bytes, 0);
    let empty_staged = client
        .workspace_git_diff(true)
        .await
        .expect("empty staged diff");
    assert_eq!(empty_staged.diff, "");
    assert_eq!(empty_staged.bytes, 0);

    // 分离 HEAD：detached=true、branch=None，HEAD 仍可读。
    assert!(
        run_git(&root, &["checkout", "-q", "--detach", "HEAD"]),
        "git detach failed"
    );
    let detached = client
        .workspace_git_status()
        .await
        .expect("detached status");
    assert!(detached.detached);
    assert!(detached.branch.is_none());
    assert!(detached.head.is_some());
    assert!(detached.clean);

    // 真实 403：guest 可登录但没有 chat:read，不调用任何 Git。
    let guest = client_for_base(&base);
    guest
        .login("guest@example.com", PASSWORD)
        .await
        .expect("guest login");
    for error in [
        guest
            .workspace_git_status()
            .await
            .expect_err("guest cannot read status"),
        guest
            .workspace_git_diff(true)
            .await
            .expect_err("guest cannot read diff"),
    ] {
        assert!(
            matches!(
                &error,
                ClientError::HttpStatus {
                    status: 403,
                    code: Some(code),
                    ..
                } if code == "forbidden"
            ),
            "{error}"
        );
        assert!(guest.is_authenticated(), "403 keeps the token");
    }

    stop_gateway(shutdown_tx, server).await;

    // 真实 409：工作区不是仓库顶层。普通目录在工作区外层没有仓库，故必定 not_a_git_repository。
    let plain = TempTree::new("git-nonrepo-gateway");
    let plain_root = plain.path.join("workspace");
    fs::create_dir_all(&plain_root).expect("create plain workspace");
    fs::write(plain_root.join("README.md"), "# not a repository\n").expect("write plain README");
    let plain_workspace = Arc::new(Workspace::open_existing(&plain_root).expect("open plain"));
    let plain_host = plain_workspace.root().to_string_lossy().into_owned();
    let (plain_base, plain_stop, plain_server) =
        start_gateway(AppState::new(Default::default()).with_workspace(plain_workspace)).await;
    let plain_client = client_for_base(&plain_base);
    plain_client
        .bootstrap_local()
        .await
        .expect("bootstrap plain owner");
    for error in [
        plain_client
            .workspace_git_status()
            .await
            .expect_err("not a repository"),
        plain_client
            .workspace_git_diff(false)
            .await
            .expect_err("not a repository"),
    ] {
        assert!(
            matches!(
                &error,
                ClientError::HttpStatus {
                    status: 409,
                    code: Some(code),
                    ..
                } if code == "not_a_git_repository"
            ),
            "{error}"
        );
        assert!(
            !error.to_string().contains(&plain_host),
            "host path leaked: {error}"
        );
        assert!(plain_client.is_authenticated(), "409 keeps the token");
    }
    stop_gateway(plain_stop, plain_server).await;
}

#[tokio::test]
async fn workspace_git_diff_rejects_malformed_or_inconsistent_responses() {
    let with = |base: Value, key: &str, value: Value| {
        let mut base = base;
        base[key] = value;
        base
    };
    let without = |base: Value, key: &str| {
        let mut base = base;
        base.as_object_mut().expect("object").remove(key);
        base
    };
    let limit = WORKSPACE_GIT_MAX_DIFF_BYTES;
    let mut cases: Vec<(&str, String)> = vec![
        ("response is not an object", envelope(json!([]))),
        (
            "bytes do not match the diff length",
            envelope(git_diff_json(false, "abc", json!(2), json!(limit))),
        ),
        (
            "diff longer than the limit",
            envelope(git_diff_json(false, "abcdef", json!(6), json!(3))),
        ),
        (
            "zero limit",
            envelope(git_diff_json(false, "", json!(0), json!(0))),
        ),
        (
            "limit above the client maximum",
            envelope(git_diff_json(false, "", json!(0), json!(limit + 1))),
        ),
        (
            "missing diff",
            envelope(without(
                git_diff_json(false, "", json!(0), json!(limit)),
                "diff",
            )),
        ),
        (
            "missing bytes",
            envelope(without(
                git_diff_json(false, "", json!(0), json!(limit)),
                "bytes",
            )),
        ),
        (
            "non-boolean staged",
            envelope(with(
                git_diff_json(false, "", json!(0), json!(limit)),
                "staged",
                json!("yes"),
            )),
        ),
        (
            "negative bytes",
            envelope(git_diff_json(false, "", json!(-1), json!(limit))),
        ),
        (
            "string bytes",
            envelope(git_diff_json(false, "", json!("0"), json!(limit))),
        ),
    ];

    let mut responses = vec![StubResponse::json(
        200,
        auth_envelope(TOKEN, OWNER_EMAIL, "owner"),
    )];
    for (_, body) in &cases {
        responses.push(StubResponse::json(200, body.clone()));
    }
    let server = StubServer::start(responses).await;
    let client = client_for(&server);
    client.bootstrap_local().await.expect("bootstrap");
    let total = cases.len() + 1;
    for (name, _) in cases.drain(..) {
        let error = client
            .workspace_git_diff(false)
            .await
            .expect_err("malformed diff must fail");
        assert!(
            matches!(error, ClientError::InvalidResponse(_)),
            "{name}: expected InvalidResponse, got {error}"
        );
        assert!(client.is_authenticated(), "{name}");
    }
    assert_eq!(server.request_count(), total);
}
