//! Knowledge HTTP integration tests over the real router + SQLite store.
//!
//! Covers bearer authentication, `chat:read` / `chat:write` RBAC, request validation,
//! per-user isolation (404 without existence leaks), pagination, keyword search, error
//! semantics, and fail-closed behavior when no store is injected. No external network or
//! real user data is touched; every database lives in a temporary directory.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use axum::Router;
use axum::body::Body;
use axum::extract::connect_info::MockConnectInfo;
use axum::http::{HeaderValue, Request, Response, StatusCode, header};
use chiron_gateway::AppState;
use chiron_gateway::auth::NewUser;
use chiron_gateway::config::{
    Config, DEFAULT_KNOWLEDGE_PATH, ERROR_CODE_BAD_REQUEST, ERROR_CODE_FORBIDDEN,
    ERROR_CODE_INTERNAL, ERROR_CODE_NOT_FOUND, ERROR_CODE_UNAUTHORIZED, ERROR_MESSAGE_NOT_FOUND,
};
use chiron_gateway::router::router;
use chiron_store::SqliteStore;
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;

const LOOPBACK_PEER: &str = "127.0.0.1:50000";
const PASSWORD: &str = "knowledge-test-password";

fn temp_dir(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or(0);
    let dir = std::env::temp_dir().join(format!(
        "chiron-gateway-knowledge-{label}-{}-{nanos}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn request(method: &str, uri: &str) -> Request<Body> {
    Request::builder()
        .method(method)
        .uri(uri)
        .body(Body::empty())
        .expect("request must build")
}

fn raw_request(method: &str, uri: &str, body: &str) -> Request<Body> {
    Request::builder()
        .method(method)
        .uri(uri)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_owned()))
        .expect("request must build")
}

fn json_request(method: &str, uri: &str, body: &Value) -> Request<Body> {
    raw_request(
        method,
        uri,
        &serde_json::to_string(body).expect("body must serialize"),
    )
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

async fn read_json(response: Response<Body>) -> Value {
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("body must be collectable")
        .to_bytes();
    serde_json::from_slice(&bytes).expect("body must be valid json")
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

async fn call_empty(app: &Router, request: Request<Body>) -> StatusCode {
    let response = app
        .clone()
        .oneshot(request)
        .await
        .expect("request must not fail");
    response.status()
}

async fn bootstrap_owner_token(app: &Router) -> String {
    let (status, body) = call(app, request("POST", "/v1/auth/session")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body["data"]["token"]
        .as_str()
        .expect("token must be a string")
        .to_owned()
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

fn readonly(email: &str) -> NewUser {
    NewUser {
        email: email.to_owned(),
        username: String::new(),
        name: String::new(),
        role: "readonly".to_owned(),
        password: Some(PASSWORD.to_owned()),
    }
}

fn assert_error(body: &Value, code: &str) {
    assert_eq!(body["success"], false, "{body}");
    assert_eq!(body["code"], code, "{body}");
    assert!(body["error"].is_string(), "{body}");
    assert!(body["message"].is_string(), "{body}");
}

async fn create_base(app: &Router, token: &str, body: &Value) -> (StatusCode, Value) {
    call(
        app,
        with_token(
            json_request("POST", &format!("{DEFAULT_KNOWLEDGE_PATH}/bases"), body),
            token,
        ),
    )
    .await
}

async fn create_doc(app: &Router, token: &str, kb_id: &str, body: &Value) -> (StatusCode, Value) {
    call(
        app,
        with_token(
            json_request(
                "POST",
                &format!("{DEFAULT_KNOWLEDGE_PATH}/bases/{kb_id}/documents"),
                body,
            ),
            token,
        ),
    )
    .await
}

fn doc_uri(kb_id: &str, doc_id: &str) -> String {
    format!("{DEFAULT_KNOWLEDGE_PATH}/bases/{kb_id}/documents/{doc_id}")
}

#[tokio::test]
async fn auth_validation_crud_pagination_search_and_errors_over_http() {
    let dir = temp_dir("crud");
    let path = dir.join("chiron.db");
    let store = Arc::new(SqliteStore::open(&path).expect("open store"));
    let state = AppState::with_sqlite_store(Config::default(), Arc::clone(&store));
    let app = app_from(state);
    assert_eq!(DEFAULT_KNOWLEDGE_PATH, "/v1/knowledge");

    // Unauthenticated reads and writes on every knowledge route are 401.
    let unauthenticated = [
        ("GET", format!("{DEFAULT_KNOWLEDGE_PATH}/bases")),
        ("POST", format!("{DEFAULT_KNOWLEDGE_PATH}/bases")),
        ("GET", format!("{DEFAULT_KNOWLEDGE_PATH}/bases/kb_x")),
        ("PATCH", format!("{DEFAULT_KNOWLEDGE_PATH}/bases/kb_x")),
        ("DELETE", format!("{DEFAULT_KNOWLEDGE_PATH}/bases/kb_x")),
        (
            "GET",
            format!("{DEFAULT_KNOWLEDGE_PATH}/bases/kb_x/documents"),
        ),
        (
            "POST",
            format!("{DEFAULT_KNOWLEDGE_PATH}/bases/kb_x/documents"),
        ),
        (
            "GET",
            format!("{DEFAULT_KNOWLEDGE_PATH}/bases/kb_x/documents/doc_x"),
        ),
        (
            "PATCH",
            format!("{DEFAULT_KNOWLEDGE_PATH}/bases/kb_x/documents/doc_x"),
        ),
        (
            "DELETE",
            format!("{DEFAULT_KNOWLEDGE_PATH}/bases/kb_x/documents/doc_x"),
        ),
        ("GET", format!("{DEFAULT_KNOWLEDGE_PATH}/search?q=alpha")),
    ];
    for (method, uri) in unauthenticated {
        let (status, body) = call(&app, request(method, &uri)).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{method} {uri}: {body}");
        assert_error(&body, ERROR_CODE_UNAUTHORIZED);
    }
    // A bogus bearer token is 401, not an anonymous fallback to the local owner.
    let (status, body) = call(
        &app,
        with_token(
            request("GET", &format!("{DEFAULT_KNOWLEDGE_PATH}/bases")),
            "chiron_bogus",
        ),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");

    let token = bootstrap_owner_token(&app).await;

    // Create: 201, server trims the name and stores the description; ids are server generated.
    let (status, body) = create_base(
        &app,
        &token,
        &json!({ "name": "  Handbook  ", "description": "  team notes  " }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["success"], true);
    let base = &body["data"];
    let kb_id = base["id"].as_str().expect("kb id").to_owned();
    assert!(kb_id.starts_with("kb_"), "{kb_id}");
    assert_eq!(base["name"], "Handbook");
    assert_eq!(base["description"], "team notes");
    assert!(base["createdAt"].as_i64().expect("createdAt") > 0);
    assert_eq!(base["createdAt"], base["updatedAt"]);
    assert!(base.get("tenantId").is_none(), "scope must not be exposed");
    assert!(base.get("userId").is_none(), "scope must not be exposed");

    // Create validation: blank / too long / NUL names, too long descriptions, unknown fields.
    for bad in [
        json!({ "name": "   " }),
        json!({ "name": "n".repeat(201) }),
        json!({ "name": "bad\u{0}name" }),
        json!({ "name": "ok", "description": "d".repeat(1001) }),
        json!({ "name": "ok", "description": "bad\u{0}desc" }),
    ] {
        let (status, body) = create_base(&app, &token, &bad).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{bad}: {body}");
        assert_error(&body, ERROR_CODE_BAD_REQUEST);
    }
    // Unknown fields, missing fields, wrong types and malformed JSON are 400.
    for raw in [
        r#"{"name":"ok","unknown":true}"#,
        r#"{"description":"missing name"}"#,
        r#"{"name":42}"#,
        r#"{"name":"ok" "#,
        r#"[]"#,
    ] {
        let (status, body) = call(
            &app,
            with_token(
                raw_request("POST", &format!("{DEFAULT_KNOWLEDGE_PATH}/bases"), raw),
                &token,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{raw}: {body}");
        assert_error(&body, ERROR_CODE_BAD_REQUEST);
    }
    // Only the single valid knowledge base exists after all rejected creates.
    let (status, body) = call(
        &app,
        with_token(
            request("GET", &format!("{DEFAULT_KNOWLEDGE_PATH}/bases")),
            &token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["total"], 1, "{body}");
    assert_eq!(body["data"]["limit"], 20);
    assert_eq!(body["data"]["offset"], 0);
    assert_eq!(body["data"]["items"][0]["id"], kb_id.as_str());

    // Read + 404 with a generic body that does not reveal whether the id exists.
    let (status, body) = call(
        &app,
        with_token(
            request("GET", &format!("{DEFAULT_KNOWLEDGE_PATH}/bases/{kb_id}")),
            &token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["name"], "Handbook");
    let (status, body) = call(
        &app,
        with_token(
            request("GET", &format!("{DEFAULT_KNOWLEDGE_PATH}/bases/kb_missing")),
            &token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_error(&body, ERROR_CODE_NOT_FOUND);
    assert_eq!(body["message"], ERROR_MESSAGE_NOT_FOUND);

    // Rename validation and success.
    let base_uri = format!("{DEFAULT_KNOWLEDGE_PATH}/bases/{kb_id}");
    for bad in [
        json!({ "name": "   " }),
        json!({ "name": "x".repeat(201) }),
        json!({ "name": "ok", "extra": 1 }),
        json!({ "title": "missing name" }),
        json!({}),
    ] {
        let (status, body) = call(
            &app,
            with_token(json_request("PATCH", &base_uri, &bad), &token),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{bad}: {body}");
        assert_error(&body, ERROR_CODE_BAD_REQUEST);
    }
    let (status, body) = call(
        &app,
        with_token(
            json_request("PATCH", &base_uri, &json!({ "name": "  Field guide  " })),
            &token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["name"], "Field guide");
    assert_eq!(body["data"]["description"], "team notes");
    let (status, body) = call(&app, with_token(request("GET", &base_uri), &token)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["name"], "Field guide");
    let (status, body) = call(
        &app,
        with_token(
            json_request(
                "PATCH",
                &format!("{DEFAULT_KNOWLEDGE_PATH}/bases/kb_missing"),
                &json!({ "name": "x" }),
            ),
            &token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");

    // Create documents: one with every optional field, one with defaults.
    let (status, body) = create_doc(
        &app,
        &token,
        &kb_id,
        &json!({
            "title": "  Rust notes  ",
            "content": "Ownership and the borrow checker.\nSecond line.",
            "format": "text",
            "source": "handbook",
            "tags": ["rust", " rust ", "", "notes"]
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let doc = &body["data"];
    let doc_id = doc["id"].as_str().expect("doc id").to_owned();
    assert!(doc_id.starts_with("doc_"), "{doc_id}");
    assert_eq!(doc["kbId"], kb_id.as_str());
    assert_eq!(doc["title"], "Rust notes");
    assert_eq!(
        doc["content"],
        "Ownership and the borrow checker.\nSecond line."
    );
    assert_eq!(doc["format"], "text");
    assert_eq!(doc["source"], "handbook");
    assert_eq!(doc["tags"], json!(["rust", "notes"]));
    assert_eq!(
        doc["contentBytes"],
        "Ownership and the borrow checker.\nSecond line.".len() as u64
    );

    let (status, body) = create_doc(
        &app,
        &token,
        &kb_id,
        &json!({ "title": "Shopping list", "content": "Apples and 100% cocoa" }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["data"]["format"], "markdown");
    assert_eq!(body["data"]["tags"], json!([]));
    assert!(body["data"]["source"].is_null());
    let second_id = body["data"]["id"].as_str().expect("doc id").to_owned();

    // Create validation: bad documents never write.
    let too_big = "a".repeat(32 * 1024 + 1);
    for bad in [
        json!({ "title": "  ", "content": "body" }),
        json!({ "title": "t".repeat(201), "content": "body" }),
        json!({ "title": "title", "content": "   " }),
        json!({ "title": "title", "content": "bad\u{0}body" }),
        json!({ "title": "title", "content": too_big }),
        json!({ "title": "title", "content": "body", "format": "pdf" }),
        json!({ "title": "title", "content": "body", "source": "s".repeat(301) }),
        json!({ "title": "title", "content": "body", "tags": ["t".repeat(33)] }),
        json!({ "title": "title", "content": "body", "tags": ["1","2","3","4","5","6","7","8","9"] }),
        json!({ "title": "title", "content": "body", "upload": true }),
        json!({ "content": "missing title" }),
        json!({ "title": "missing content" }),
    ] {
        let (status, body) = create_doc(&app, &token, &kb_id, &bad).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{bad}: {body}");
        assert_error(&body, ERROR_CODE_BAD_REQUEST);
    }
    // Creating a document in an unknown knowledge base is 404, not an orphan row.
    let (status, body) = create_doc(
        &app,
        &token,
        "kb_missing",
        &json!({ "title": "orphan", "content": "no base" }),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_error(&body, ERROR_CODE_NOT_FOUND);

    // Listing documents omits the content and supports q filtering + pagination.
    let docs_uri = format!("{DEFAULT_KNOWLEDGE_PATH}/bases/{kb_id}/documents");
    let (status, body) = call(&app, with_token(request("GET", &docs_uri), &token)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["total"], 2, "{body}");
    let items = body["data"]["items"].as_array().expect("items");
    assert_eq!(items.len(), 2);
    for item in items {
        assert!(
            item.get("content").is_none(),
            "list must not return full content"
        );
        assert!(item["id"].is_string());
        assert!(item["title"].is_string());
        assert!(item["contentBytes"].is_u64());
    }
    let (status, body) = call(
        &app,
        with_token(request("GET", &format!("{docs_uri}?q=cocoa")), &token),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["total"], 1, "{body}");
    assert_eq!(body["data"]["items"][0]["id"], second_id.as_str());
    let (status, body) = call(
        &app,
        with_token(
            request("GET", &format!("{docs_uri}?limit=1&offset=1")),
            &token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["total"], 2);
    assert_eq!(body["data"]["limit"], 1);
    assert_eq!(body["data"]["offset"], 1);
    assert_eq!(body["data"]["items"].as_array().expect("items").len(), 1);
    // Invalid pagination on every list / search surface is 400.
    for query in [
        "limit=0",
        "limit=101",
        "limit=abc",
        "offset=-1",
        "offset=abc",
    ] {
        for uri in [
            format!("{DEFAULT_KNOWLEDGE_PATH}/bases?{query}"),
            format!("{docs_uri}?{query}"),
            format!("{DEFAULT_KNOWLEDGE_PATH}/search?q=alpha&{query}"),
        ] {
            let (status, body) = call(&app, with_token(request("GET", &uri), &token)).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{uri}: {body}");
            assert_error(&body, ERROR_CODE_BAD_REQUEST);
        }
    }

    // Document detail returns the real full content.
    let (status, body) = call(
        &app,
        with_token(request("GET", &doc_uri(&kb_id, &doc_id)), &token),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["content"], doc["content"]);
    assert_eq!(body["data"]["title"], "Rust notes");

    // Partial update: only supplied fields change; real persistence is visible on GET.
    let doc_uri_value = doc_uri(&kb_id, &doc_id);
    let (status, body) = call(
        &app,
        with_token(
            json_request(
                "PATCH",
                &doc_uri_value,
                &json!({ "title": "  Rust ownership  " }),
            ),
            &token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["title"], "Rust ownership");
    assert_eq!(body["data"]["content"], doc["content"]);
    assert_eq!(body["data"]["format"], "text");
    assert_eq!(body["data"]["source"], "handbook");
    let (status, body) = call(
        &app,
        with_token(
            json_request(
                "PATCH",
                &doc_uri_value,
                &json!({ "content": "Updated body", "source": "", "tags": [], "format": "markdown" }),
            ),
            &token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["content"], "Updated body");
    assert_eq!(body["data"]["contentBytes"], 12);
    assert_eq!(body["data"]["format"], "markdown");
    assert!(
        body["data"]["source"].is_null(),
        "empty source clears it: {body}"
    );
    assert_eq!(body["data"]["tags"], json!([]));
    let (status, body) = call(&app, with_token(request("GET", &doc_uri_value), &token)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["content"], "Updated body");
    // Invalid updates leave the document untouched.
    for bad in [
        json!({}),
        json!({ "title": "   " }),
        json!({ "content": "z".repeat(32 * 1024 + 1) }),
        json!({ "format": "pdf" }),
        json!({ "unknown": "field" }),
        json!({ "title": null }),
    ] {
        let (status, body) = call(
            &app,
            with_token(json_request("PATCH", &doc_uri_value, &bad), &token),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{bad}: {body}");
        assert_error(&body, ERROR_CODE_BAD_REQUEST);
    }
    let (status, body) = call(&app, with_token(request("GET", &doc_uri_value), &token)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["title"], "Rust ownership");
    assert_eq!(body["data"]["content"], "Updated body");
    // Unknown ids / bases are 404 on read, update and delete.
    for (method, uri, body_opt) in [
        ("GET", doc_uri(&kb_id, "doc_missing"), None),
        (
            "PATCH",
            doc_uri(&kb_id, "doc_missing"),
            Some(json!({ "title": "x" })),
        ),
        ("DELETE", doc_uri(&kb_id, "doc_missing"), None),
        ("GET", doc_uri("kb_missing", &doc_id), None),
        (
            "PATCH",
            doc_uri("kb_missing", &doc_id),
            Some(json!({ "title": "x" })),
        ),
        ("DELETE", doc_uri("kb_missing", &doc_id), None),
    ] {
        let req = match body_opt {
            Some(body) => with_token(json_request(method, &uri, &body), &token),
            None => with_token(request(method, &uri), &token),
        };
        let (status, body) = call(&app, req).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{method} {uri}: {body}");
        assert_error(&body, ERROR_CODE_NOT_FOUND);
    }

    // Keyword search is real and reports exactly what matched, with real snippets.
    let search_uri = format!("{DEFAULT_KNOWLEDGE_PATH}/search");
    for bad_query in [
        search_uri.to_string(),
        format!("{search_uri}?q="),
        format!("{search_uri}?q=%20%20"),
    ] {
        let (status, body) = call(&app, with_token(request("GET", &bad_query), &token)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{bad_query}: {body}");
        assert_error(&body, ERROR_CODE_BAD_REQUEST);
    }
    let (status, body) = call(
        &app,
        with_token(request("GET", &format!("{search_uri}?q=updated")), &token),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["total"], 1, "{body}");
    assert_eq!(body["data"]["query"], "updated");
    let hit = &body["data"]["items"][0];
    assert_eq!(hit["document"]["id"], doc_id.as_str());
    assert_eq!(hit["document"]["kbId"], kb_id.as_str());
    assert!(
        hit["snippet"]
            .as_str()
            .expect("snippet")
            .contains("Updated body"),
        "{body}"
    );
    let (status, body) = call(
        &app,
        with_token(
            request(
                "GET",
                &format!("{search_uri}?q=RUST%20ownership&kb_id={kb_id}"),
            ),
            &token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["total"], 1, "{body}");
    assert_eq!(body["data"]["items"][0]["document"]["id"], doc_id.as_str());
    // Filtering to a KB that does not exist (for this user) is 404.
    let (status, body) = call(
        &app,
        with_token(
            request("GET", &format!("{search_uri}?q=rust&kb_id=kb_missing")),
            &token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_error(&body, ERROR_CODE_NOT_FOUND);
    let (status, body) = call(
        &app,
        with_token(
            request("GET", &format!("{search_uri}?q=nothing-matches")),
            &token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["total"], 0);
    assert_eq!(body["data"]["items"], json!([]));
    // Search pagination is real too.
    let (status, body) = call(
        &app,
        with_token(
            request("GET", &format!("{search_uri}?q=body&limit=1&offset=0")),
            &token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["limit"], 1);
    // Oversized / too-many-term / NUL queries are 400 on search and lists.
    let many_terms = (0..9)
        .map(|i| format!("t{i}"))
        .collect::<Vec<_>>()
        .join("%20");
    for query in [
        format!("q={}", "a".repeat(201)),
        format!("q={many_terms}"),
        "q=bad%00query".to_owned(),
    ] {
        for uri in [
            format!("{search_uri}?{query}"),
            format!("{DEFAULT_KNOWLEDGE_PATH}/bases?{query}"),
            format!("{docs_uri}?{query}"),
        ] {
            let (status, body) = call(&app, with_token(request("GET", &uri), &token)).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{uri}: {body}");
            assert_error(&body, ERROR_CODE_BAD_REQUEST);
        }
    }
    // A blank list filter means "no filter" and is not an error.
    let (status, body) = call(
        &app,
        with_token(request("GET", &format!("{docs_uri}?q=%20%20")), &token),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["total"], 2, "{body}");

    // Pagination over knowledge bases: create two more, then walk the pages over HTTP.
    for name in ["Second", "Third"] {
        let (status, body) = create_base(&app, &token, &json!({ "name": name })).await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
    }
    let (status, body) = call(
        &app,
        with_token(
            request(
                "GET",
                &format!("{DEFAULT_KNOWLEDGE_PATH}/bases?limit=2&offset=0"),
            ),
            &token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["total"], 3, "{body}");
    assert_eq!(body["data"]["items"].as_array().expect("items").len(), 2);
    assert_eq!(body["data"]["limit"], 2);
    let (status, body) = call(
        &app,
        with_token(
            request(
                "GET",
                &format!("{DEFAULT_KNOWLEDGE_PATH}/bases?limit=2&offset=2"),
            ),
            &token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["items"].as_array().expect("items").len(), 1);
    // The `q` filter on the list is a real keyword match over names / descriptions.
    let (status, body) = call(
        &app,
        with_token(
            request("GET", &format!("{DEFAULT_KNOWLEDGE_PATH}/bases?q=guide")),
            &token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["total"], 1, "{body}");
    assert_eq!(body["data"]["items"][0]["id"], kb_id.as_str());

    // Deleting a document is 204 with no body; the doc disappears from reads and search.
    let status = call_empty(&app, with_token(request("DELETE", &doc_uri_value), &token)).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, body) = call(&app, with_token(request("GET", &doc_uri_value), &token)).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    let (status, body) = call(
        &app,
        with_token(request("GET", &format!("{search_uri}?q=updated")), &token),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["total"], 0, "{body}");
    let (status, body) = call(&app, with_token(request("DELETE", &doc_uri_value), &token)).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");

    // Deleting a knowledge base cascades: its documents are gone and ids are 404 again.
    let status = call_empty(&app, with_token(request("DELETE", &base_uri), &token)).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    for uri in [
        base_uri.clone(),
        docs_uri.clone(),
        doc_uri(&kb_id, &second_id),
    ] {
        let (status, body) = call(&app, with_token(request("GET", &uri), &token)).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{uri}: {body}");
        assert_error(&body, ERROR_CODE_NOT_FOUND);
    }
    let (status, body) = call(
        &app,
        with_token(request("GET", &format!("{search_uri}?q=cocoa")), &token),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body["data"]["total"], 0,
        "cascaded documents must not be searchable"
    );
    let (status, body) = call(&app, with_token(request("DELETE", &base_uri), &token)).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
}

#[tokio::test]
async fn cross_user_access_is_404_and_readonly_is_403() {
    let dir = temp_dir("isolation");
    let path = dir.join("chiron.db");
    let store = Arc::new(SqliteStore::open(&path).expect("open store"));
    let state = AppState::with_sqlite_store(Config::default(), Arc::clone(&store));
    state
        .auth_store()
        .create_user(NewUser::with_password("alice@example.com", PASSWORD))
        .expect("create alice");
    state
        .auth_store()
        .create_user(NewUser::with_password("bob@example.com", PASSWORD))
        .expect("create bob");
    state
        .auth_store()
        .create_user(readonly("reader@example.com"))
        .expect("create readonly");
    let app = app_from(state);
    let alice = login_token(&app, "alice@example.com").await;
    let bob = login_token(&app, "bob@example.com").await;
    let reader = login_token(&app, "reader@example.com").await;

    // Alice owns a knowledge base with one document that contains a searchable secret.
    let (status, body) = create_base(&app, &alice, &json!({ "name": "Alice private" })).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let alice_kb = body["data"]["id"].as_str().expect("kb id").to_owned();
    let (status, body) = create_doc(
        &app,
        &alice,
        &alice_kb,
        &json!({ "title": "Secret plan", "content": "alice-only keyword zebracorn" }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let alice_doc = body["data"]["id"].as_str().expect("doc id").to_owned();
    let kb_uri = format!("{DEFAULT_KNOWLEDGE_PATH}/bases/{alice_kb}");
    let docs_uri = format!("{DEFAULT_KNOWLEDGE_PATH}/bases/{alice_kb}/documents");
    let doc_uri_value = doc_uri(&alice_kb, &alice_doc);

    // Bob (a normal member with chat:read + chat:write) can use his own space...
    let (status, body) = create_base(&app, &bob, &json!({ "name": "Bob private" })).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let bob_kb = body["data"]["id"].as_str().expect("kb id").to_owned();
    let (status, body) = call(
        &app,
        with_token(
            request("GET", &format!("{DEFAULT_KNOWLEDGE_PATH}/bases")),
            &bob,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body["data"]["total"], 1,
        "Bob must only see his own knowledge base"
    );
    assert_eq!(body["data"]["items"][0]["id"], bob_kb.as_str());

    // ... but every attempt to touch Alice's ids is 404, with the same generic body as a
    // genuinely missing id (no existence leak), and none of them modifies Alice's data.
    for (method, uri, body_opt) in [
        ("GET", kb_uri.clone(), None),
        ("PATCH", kb_uri.clone(), Some(json!({ "name": "stolen" }))),
        ("DELETE", kb_uri.clone(), None),
        ("GET", docs_uri.clone(), None),
        (
            "POST",
            docs_uri.clone(),
            Some(json!({ "title": "injected", "content": "evil" })),
        ),
        ("GET", doc_uri_value.clone(), None),
        (
            "PATCH",
            doc_uri_value.clone(),
            Some(json!({ "title": "stolen" })),
        ),
        ("DELETE", doc_uri_value.clone(), None),
    ] {
        let req = match body_opt {
            Some(body) => with_token(json_request(method, &uri, &body), &bob),
            None => with_token(request(method, &uri), &bob),
        };
        let (status, body) = call(&app, req).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{method} {uri}: {body}");
        assert_error(&body, ERROR_CODE_NOT_FOUND);
        assert_eq!(body["message"], ERROR_MESSAGE_NOT_FOUND);
    }
    for uri in [
        format!("{DEFAULT_KNOWLEDGE_PATH}/bases/kb_missing"),
        format!("{DEFAULT_KNOWLEDGE_PATH}/search?q=zebracorn&kb_id={alice_kb}"),
    ] {
        let (status, body) = call(&app, with_token(request("GET", &uri), &bob)).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{uri}: {body}");
        assert_eq!(body["message"], ERROR_MESSAGE_NOT_FOUND);
    }
    // Bob's unscoped searches never include Alice's document.
    for uri in [
        format!("{DEFAULT_KNOWLEDGE_PATH}/search?q=zebracorn"),
        format!("{DEFAULT_KNOWLEDGE_PATH}/search?q=secret"),
        format!("{DEFAULT_KNOWLEDGE_PATH}/bases?q=alice"),
    ] {
        let (status, body) = call(&app, with_token(request("GET", &uri), &bob)).await;
        assert_eq!(status, StatusCode::OK, "{uri}: {body}");
        assert_eq!(body["data"]["total"], 0, "{uri}: {body}");
    }
    // Alice's data is intact after all of Bob's rejected requests.
    let (status, body) = call(&app, with_token(request("GET", &doc_uri_value), &alice)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["title"], "Secret plan");
    assert_eq!(body["data"]["content"], "alice-only keyword zebracorn");
    let (status, body) = call(&app, with_token(request("GET", &kb_uri), &alice)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["name"], "Alice private");

    // The readonly role has chat:read but not chat:write: reads succeed, writes are 403,
    // and its read results never include other users' knowledge.
    for uri in [
        format!("{DEFAULT_KNOWLEDGE_PATH}/bases"),
        format!("{DEFAULT_KNOWLEDGE_PATH}/bases?q=alice"),
        format!("{DEFAULT_KNOWLEDGE_PATH}/search?q=zebracorn"),
    ] {
        let (status, body) = call(&app, with_token(request("GET", &uri), &reader)).await;
        assert_eq!(status, StatusCode::OK, "{uri}: {body}");
        assert_eq!(body["data"]["total"], 0, "{uri}: {body}");
    }
    for (method, uri, body_opt) in [
        (
            "POST",
            format!("{DEFAULT_KNOWLEDGE_PATH}/bases"),
            Some(json!({ "name": "reader base" })),
        ),
        (
            "PATCH",
            kb_uri.clone(),
            Some(json!({ "name": "reader rename" })),
        ),
        ("DELETE", kb_uri.clone(), None),
        (
            "POST",
            docs_uri.clone(),
            Some(json!({ "title": "reader", "content": "nope" })),
        ),
        (
            "PATCH",
            doc_uri_value.clone(),
            Some(json!({ "title": "reader" })),
        ),
        ("DELETE", doc_uri_value.clone(), None),
    ] {
        let req = match body_opt {
            Some(body) => with_token(json_request(method, &uri, &body), &reader),
            None => with_token(request(method, &uri), &reader),
        };
        let (status, body) = call(&app, req).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{method} {uri}: {body}");
        assert_error(&body, ERROR_CODE_FORBIDDEN);
    }
    // Readonly requests changed nothing.
    let (status, body) = call(&app, with_token(request("GET", &kb_uri), &alice)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["name"], "Alice private");
    let (status, body) = call(&app, with_token(request("GET", &doc_uri_value), &alice)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["title"], "Secret plan");

    // A member (Bob) still has full write access in his own scope.
    let (status, body) = create_doc(
        &app,
        &bob,
        &bob_kb,
        &json!({ "title": "Bob note", "content": "bob's own content" }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let bob_doc = body["data"]["id"].as_str().expect("doc id").to_owned();
    let (status, body) = call(
        &app,
        with_token(request("GET", &doc_uri(&bob_kb, &bob_doc)), &bob),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["content"], "bob's own content");
    // ... and Alice cannot see Bob's data either.
    for uri in [
        format!("{DEFAULT_KNOWLEDGE_PATH}/bases/{bob_kb}"),
        format!("{DEFAULT_KNOWLEDGE_PATH}/bases/{bob_kb}/documents"),
        doc_uri(&bob_kb, &bob_doc),
        format!("{DEFAULT_KNOWLEDGE_PATH}/search?q=bob%27s&kb_id={bob_kb}"),
    ] {
        let (status, body) = call(&app, with_token(request("GET", &uri), &alice)).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{uri}: {body}");
    }
    let (status, body) = call(
        &app,
        with_token(
            request("GET", &format!("{DEFAULT_KNOWLEDGE_PATH}/search?q=bob%27s")),
            &alice,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["total"], 0);
}

#[tokio::test]
async fn routes_fail_closed_without_a_knowledge_store() {
    // Default AppState has an in-memory auth/session store but no knowledge store: after
    // authenticating, every knowledge route must return 500 instead of an empty page or a
    // fabricated success.
    let app = app_from(AppState::default());
    let token = bootstrap_owner_token(&app).await;

    for (method, uri, body_opt) in [
        ("GET", format!("{DEFAULT_KNOWLEDGE_PATH}/bases"), None),
        (
            "POST",
            format!("{DEFAULT_KNOWLEDGE_PATH}/bases"),
            Some(json!({ "name": "x" })),
        ),
        ("GET", format!("{DEFAULT_KNOWLEDGE_PATH}/bases/kb_x"), None),
        (
            "PATCH",
            format!("{DEFAULT_KNOWLEDGE_PATH}/bases/kb_x"),
            Some(json!({ "name": "y" })),
        ),
        (
            "DELETE",
            format!("{DEFAULT_KNOWLEDGE_PATH}/bases/kb_x"),
            None,
        ),
        (
            "GET",
            format!("{DEFAULT_KNOWLEDGE_PATH}/bases/kb_x/documents"),
            None,
        ),
        (
            "POST",
            format!("{DEFAULT_KNOWLEDGE_PATH}/bases/kb_x/documents"),
            Some(json!({ "title": "t", "content": "c" })),
        ),
        ("GET", doc_uri("kb_x", "doc_x"), None),
        (
            "PATCH",
            doc_uri("kb_x", "doc_x"),
            Some(json!({ "title": "y" })),
        ),
        ("DELETE", doc_uri("kb_x", "doc_x"), None),
        (
            "GET",
            format!("{DEFAULT_KNOWLEDGE_PATH}/search?q=alpha"),
            None,
        ),
    ] {
        let req = match body_opt {
            Some(body) => with_token(json_request(method, &uri, &body), &token),
            None => with_token(request(method, &uri), &token),
        };
        let (status, body) = call(&app, req).await;
        assert_eq!(
            status,
            StatusCode::INTERNAL_SERVER_ERROR,
            "{method} {uri}: {body}"
        );
        assert_error(&body, ERROR_CODE_INTERNAL);
        let debug = body.to_string();
        assert!(
            !debug.contains("sqlite"),
            "internal details must not leak: {debug}"
        );
    }

    // Invalid bodies are still rejected as 400 before the missing store is consulted.
    let (status, body) = call(
        &app,
        with_token(
            raw_request("POST", &format!("{DEFAULT_KNOWLEDGE_PATH}/bases"), "{"),
            &token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
}
