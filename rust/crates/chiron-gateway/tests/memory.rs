//! Memory 路由集成测试：鉴权 / RBAC、CRUD、过滤 / 关键词、参数校验、跨用户 404、
//! 存储未注入 500、真实 SQLite 持久化与 purge 计数。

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
    Config, ERROR_CODE_BAD_REQUEST, ERROR_CODE_FORBIDDEN, ERROR_CODE_INTERNAL,
    ERROR_CODE_NOT_FOUND, ERROR_CODE_UNAUTHORIZED,
};
use chiron_gateway::router::router;
use chiron_store::SqliteStore;
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;

const LOOPBACK_PEER: &str = "127.0.0.1:50001";
const PASSWORD: &str = "memory-test-password";
const MEMORIES: &str = "/v1/memories";

fn temp_dir(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or(0);
    let dir = std::env::temp_dir().join(format!(
        "chiron-gateway-memory-{label}-{}-{nanos}",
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

fn raw_request(method: &str, uri: &str, body: &str) -> Request<Body> {
    Request::builder()
        .method(method)
        .uri(uri)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_owned()))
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

async fn call(app: &Router, request: Request<Body>) -> (StatusCode, Value) {
    let response = app
        .clone()
        .oneshot(request)
        .await
        .expect("request must not fail");
    let status = response.status();
    let bytes = read_body(response).await;
    let body = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).expect("body must be valid json")
    };
    (status, body)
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

async fn create_memory(app: &Router, token: &str, body: &Value) -> (StatusCode, Value) {
    call(app, with_token(json_request("POST", MEMORIES, body), token)).await
}

fn memory_body(content: &str) -> Value {
    json!({ "content": content, "kind": "fact", "scope": "user" })
}

#[tokio::test]
async fn auth_rbac_crud_and_persistence_over_http() {
    let dir = temp_dir("crud");
    let path = dir.join("chiron.db");
    let store = Arc::new(SqliteStore::open(&path).expect("open store"));
    let state = AppState::with_sqlite_store(Config::default(), Arc::clone(&store));
    let app = app_from(state);
    let token = bootstrap_owner_token(&app).await;

    // 未认证：读取 / 写入都是 401，且错误体不携带内部细节。
    for (method, uri) in [("GET", MEMORIES), ("POST", MEMORIES)] {
        let req = if method == "GET" {
            request(method, uri)
        } else {
            json_request(method, uri, &memory_body("x"))
        };
        let (status, body) = call(&app, req).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
        assert_eq!(body["code"], ERROR_CODE_UNAUTHORIZED);
    }

    // 创建 → 201，字段来自真实存储；source 恒为 manual，客户端不能指定。
    let (status, body) = create_memory(
        &app,
        &token,
        &json!({
            "content": "  prefers keyword search  ",
            "kind": "preference",
            "scope": "user",
            "tags": ["search", "#UI", "ui"]
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let created = &body["data"];
    let id = created["id"].as_str().expect("memory id").to_owned();
    assert_eq!(created["content"], "prefers keyword search");
    assert_eq!(created["kind"], "preference");
    assert_eq!(created["scope"], "user");
    assert!(created["sessionId"].is_null());
    assert_eq!(created["tags"], json!(["search", "UI"]));
    assert_eq!(created["source"], "manual");
    assert!(created["createdAt"].as_i64().expect("createdAt") > 0);
    assert_eq!(created["createdAt"], created["updatedAt"]);

    // 会话级：必须带自己拥有的 sessionId；他人的 / 不存在的 / 缺失都是 400。
    let (status, session_body) = call(
        &app,
        with_token(
            json_request(
                "POST",
                "/v1/sessions",
                &json!({ "title": "memory session" }),
            ),
            &token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{session_body}");
    let session_id = session_body["data"]["id"]
        .as_str()
        .expect("session id")
        .to_owned();
    let (status, body) = create_memory(
        &app,
        &token,
        &json!({
            "content": "decided to use SQLite LIKE",
            "kind": "summary",
            "scope": "session",
            "sessionId": session_id,
            "tags": []
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let session_memory = &body["data"];
    assert_eq!(session_memory["scope"], "session");
    assert_eq!(session_memory["sessionId"], session_id.as_str());
    let session_memory_id = session_memory["id"]
        .as_str()
        .expect("session memory id")
        .to_owned();

    for (label, payload) in [
        (
            "missing sessionId",
            json!({ "content": "x", "kind": "note", "scope": "session" }),
        ),
        (
            "unknown sessionId",
            json!({ "content": "x", "kind": "note", "scope": "session", "sessionId": "sess_missing" }),
        ),
        (
            "user scope with sessionId",
            json!({ "content": "x", "kind": "note", "scope": "user", "sessionId": session_id }),
        ),
    ] {
        let (status, body) = create_memory(&app, &token, &payload).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{label}: {body}");
        assert_eq!(body["code"], ERROR_CODE_BAD_REQUEST, "{label}: {body}");
    }

    // 列表：默认第一页 20 条、total 是真实总数；kind/scope/session/q 过滤。
    let (status, body) = call(&app, with_token(request("GET", MEMORIES), &token)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["total"], 2, "{body}");
    assert_eq!(body["data"]["limit"], 20);
    assert_eq!(body["data"]["offset"], 0);
    assert_eq!(body["data"]["items"].as_array().expect("items").len(), 2);
    let (_, body) = call(
        &app,
        with_token(
            request("GET", &format!("{MEMORIES}?kind=preference")),
            &token,
        ),
    )
    .await;
    assert_eq!(body["data"]["total"], 1);
    assert_eq!(body["data"]["items"][0]["id"], id.as_str());
    let (_, body) = call(
        &app,
        with_token(request("GET", &format!("{MEMORIES}?scope=session")), &token),
    )
    .await;
    assert_eq!(body["data"]["total"], 1);
    assert_eq!(body["data"]["items"][0]["id"], session_memory_id.as_str());
    let (_, body) = call(
        &app,
        with_token(
            request(
                "GET",
                &format!("{MEMORIES}?session_id={session_id}&scope=session"),
            ),
            &token,
        ),
    )
    .await;
    assert_eq!(body["data"]["total"], 1);
    let (_, body) = call(
        &app,
        with_token(request("GET", &format!("{MEMORIES}?q=sqlite")), &token),
    )
    .await;
    assert_eq!(body["data"]["total"], 1);
    assert_eq!(body["data"]["items"][0]["id"], session_memory_id.as_str());
    let (_, body) = call(
        &app,
        with_token(
            request("GET", &format!("{MEMORIES}?q=keyword%20search")),
            &token,
        ),
    )
    .await;
    assert_eq!(body["data"]["total"], 1);
    assert_eq!(body["data"]["items"][0]["id"], id.as_str());
    let (_, body) = call(
        &app,
        with_token(
            request("GET", &format!("{MEMORIES}?q=nothing-matches")),
            &token,
        ),
    )
    .await;
    assert_eq!(body["data"]["total"], 0);
    assert!(body["data"]["items"].as_array().expect("items").is_empty());
    // 分页：limit=1 两页内容不同、total 不变。
    let (_, page_one) = call(
        &app,
        with_token(
            request("GET", &format!("{MEMORIES}?limit=1&offset=0")),
            &token,
        ),
    )
    .await;
    let (_, page_two) = call(
        &app,
        with_token(
            request("GET", &format!("{MEMORIES}?limit=1&offset=1")),
            &token,
        ),
    )
    .await;
    assert_eq!(page_one["data"]["total"], 2);
    assert_ne!(
        page_one["data"]["items"][0]["id"],
        page_two["data"]["items"][0]["id"]
    );

    // 读取单条 + PATCH（content / kind / tags）返回真实更新后的记录。
    let (status, body) = call(
        &app,
        with_token(request("GET", &format!("{MEMORIES}/{id}")), &token),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["id"], id.as_str());

    let (status, body) = call(
        &app,
        with_token(
            json_request(
                "PATCH",
                &format!("{MEMORIES}/{id}"),
                &json!({ "content": "switched to postgres", "kind": "note", "tags": ["db"] }),
            ),
            &token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["content"], "switched to postgres");
    assert_eq!(body["data"]["kind"], "note");
    assert_eq!(body["data"]["tags"], json!(["db"]));
    assert_eq!(body["data"]["scope"], "user");
    assert_eq!(body["data"]["source"], "manual");
    assert!(
        body["data"]["updatedAt"].as_i64().expect("updatedAt")
            >= created["updatedAt"].as_i64().unwrap()
    );

    // 旧关键词不再命中；空 PATCH 400；未知字段 400；空白内容 400。
    let (_, body) = call(
        &app,
        with_token(request("GET", &format!("{MEMORIES}?q=keyword")), &token),
    )
    .await;
    assert_eq!(body["data"]["total"], 0);
    for (label, payload) in [
        ("empty patch", json!({})),
        (
            "unknown field",
            json!({ "content": "x", "source": "extraction" }),
        ),
        ("scope change", json!({ "scope": "session" })),
        ("blank content", json!({ "content": "   " })),
    ] {
        let (status, body) = call(
            &app,
            with_token(
                json_request("PATCH", &format!("{MEMORIES}/{id}"), &payload),
                &token,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{label}: {body}");
    }
    // 非法更新没有留下部分修改。
    let (_, body) = call(
        &app,
        with_token(request("GET", &format!("{MEMORIES}/{id}")), &token),
    )
    .await;
    assert_eq!(body["data"]["content"], "switched to postgres");

    // 删除：204 → GET 404；再删仍 404。
    let (status, body) = call(
        &app,
        with_token(request("DELETE", &format!("{MEMORIES}/{id}")), &token),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    assert!(body.is_null());
    let (status, body) = call(
        &app,
        with_token(request("GET", &format!("{MEMORIES}/{id}")), &token),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body["code"], ERROR_CODE_NOT_FOUND);
    let (status, _) = call(
        &app,
        with_token(request("DELETE", &format!("{MEMORIES}/{id}")), &token),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // 持久化：同一数据库重新打开、重建 AppState 后条目仍在（令牌也在库中）。
    drop(app);
    let reopened = Arc::new(SqliteStore::open(&path).expect("reopen store"));
    let app = app_from(AppState::with_sqlite_store(
        Config::default(),
        Arc::clone(&reopened),
    ));
    let (status, body) = call(
        &app,
        with_token(
            request("GET", &format!("{MEMORIES}/{session_memory_id}")),
            &token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["content"], "decided to use SQLite LIKE");
}

#[tokio::test]
async fn validation_errors_do_not_write_or_leak_internals() {
    let store = Arc::new(SqliteStore::open_in_memory().expect("store"));
    let app = app_from(AppState::with_sqlite_store(
        Config::default(),
        Arc::clone(&store),
    ));
    let token = bootstrap_owner_token(&app).await;

    let long_content = "x".repeat(4001);
    let too_many_tags: Vec<String> = (0..17).map(|i| format!("tag{i}")).collect();
    let long_tag = "t".repeat(49);
    let long_search = "q".repeat(101);
    let invalid_creates: Vec<(&str, Value)> = vec![
        ("blank content", json!({ "content": "   ", "kind": "fact" })),
        ("missing content", json!({ "kind": "fact" })),
        ("missing kind", json!({ "content": "x" })),
        (
            "unknown kind",
            json!({ "content": "x", "kind": "automatic" }),
        ),
        (
            "unknown scope",
            json!({ "content": "x", "kind": "fact", "scope": "global" }),
        ),
        (
            "unknown field source",
            json!({ "content": "x", "kind": "fact", "source": "manual" }),
        ),
        (
            "oversized content",
            json!({ "content": long_content, "kind": "fact" }),
        ),
        (
            "too many tags",
            json!({ "content": "x", "kind": "fact", "tags": too_many_tags }),
        ),
        (
            "oversized tag",
            json!({ "content": "x", "kind": "fact", "tags": [long_tag] }),
        ),
        (
            "blank tag",
            json!({ "content": "x", "kind": "fact", "tags": ["  "] }),
        ),
    ];
    for (label, payload) in invalid_creates {
        let (status, body) = create_memory(&app, &token, &payload).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{label}: {body}");
        assert_eq!(body["success"], false, "{label}: {body}");
        assert!(!body.to_string().contains("sqlite"), "{label}: {body}");
    }
    // 非对象 / null / 空体 / 非法 JSON 都是 400。
    for (label, req) in [
        ("null body", raw_request("POST", MEMORIES, "null")),
        ("array body", raw_request("POST", MEMORIES, "[]")),
        ("empty body", raw_request("POST", MEMORIES, "")),
        ("invalid json", raw_request("POST", MEMORIES, "{not json")),
        (
            "unknown route field",
            raw_request("POST", MEMORIES, r#"{"content":"x"}"#),
        ),
    ] {
        let (status, body) = call(&app, with_token(req, &token)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{label}: {body}");
    }

    // 非法列表查询参数。
    for (label, query) in [
        ("limit zero", "?limit=0"),
        ("limit too large", "?limit=101"),
        ("offset not a number", "?offset=-1"),
        ("unknown kind", "?kind=automatic"),
        ("unknown scope", "?scope=global"),
        ("blank session filter", "?session_id=%20%20"),
        ("user scope with session", "?scope=user&session_id=sess_1"),
        ("search too long", &format!("?q={long_search}")),
    ] {
        let (status, body) = call(
            &app,
            with_token(request("GET", &format!("{MEMORIES}{query}")), &token),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{label}: {body}");
    }

    // 失败的创建没有写入任何条目。
    let (status, body) = call(&app, with_token(request("GET", MEMORIES), &token)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["total"], 0, "{body}");

    // 先创建一条合法记忆，再验证非法 PATCH / purge 不会误删或误改。
    let (status, body) = create_memory(
        &app,
        &token,
        &json!({ "content": "kept", "kind": "fact", "tags": ["a"] }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let id = body["data"]["id"].as_str().expect("id").to_owned();
    let (status, body) = call(
        &app,
        with_token(
            json_request(
                "PATCH",
                &format!("{MEMORIES}/{id}"),
                &json!({ "content": "changed", "tags": [long_tag] }),
            ),
            &token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    let (_, body) = call(
        &app,
        with_token(request("GET", &format!("{MEMORIES}/{id}")), &token),
    )
    .await;
    assert_eq!(body["data"]["content"], "kept");
    assert_eq!(body["data"]["tags"], json!(["a"]));

    for (label, payload) in [
        ("purge without confirm", json!({})),
        ("purge confirm false", json!({ "confirm": false })),
        ("purge confirm wrong type", json!({ "confirm": "true" })),
        (
            "purge unknown field",
            json!({ "confirm": true, "user": "bob" }),
        ),
        (
            "purge user scope with session",
            json!({ "confirm": true, "scope": "user", "sessionId": "sess_1" }),
        ),
        (
            "purge blank session",
            json!({ "confirm": true, "sessionId": "   " }),
        ),
    ] {
        let (status, body) = call(
            &app,
            with_token(
                json_request("POST", &format!("{MEMORIES}/purge"), &payload),
                &token,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{label}: {body}");
    }
    let (_, body) = call(&app, with_token(request("GET", MEMORIES), &token)).await;
    assert_eq!(
        body["data"]["total"], 1,
        "failed purges must not delete anything"
    );
}

#[tokio::test]
async fn cross_user_isolation_and_readonly_rbac() {
    let store = Arc::new(SqliteStore::open_in_memory().expect("store"));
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

    let (status, body) = create_memory(
        &app,
        &alice,
        &json!({ "content": "alice secret preference", "kind": "preference", "tags": ["alice"] }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let alice_id = body["data"]["id"].as_str().expect("id").to_owned();
    let (status, body) = create_memory(
        &app,
        &bob,
        &json!({ "content": "bob note", "kind": "note" }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let bob_id = body["data"]["id"].as_str().expect("id").to_owned();

    // bob 看不到 alice 的列表 / 搜索，也不能读、改、删 alice 的 id。
    let (_, body) = call(&app, with_token(request("GET", MEMORIES), &bob)).await;
    assert_eq!(body["data"]["total"], 1, "{body}");
    assert_eq!(body["data"]["items"][0]["id"], bob_id.as_str());
    let (_, body) = call(
        &app,
        with_token(request("GET", &format!("{MEMORIES}?q=secret")), &bob),
    )
    .await;
    assert_eq!(body["data"]["total"], 0);
    let (status, body) = call(
        &app,
        with_token(request("GET", &format!("{MEMORIES}/{alice_id}")), &bob),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    let (status, body) = call(
        &app,
        with_token(
            json_request(
                "PATCH",
                &format!("{MEMORIES}/{alice_id}"),
                &json!({ "content": "stolen" }),
            ),
            &bob,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    let (status, body) = call(
        &app,
        with_token(request("DELETE", &format!("{MEMORIES}/{alice_id}")), &bob),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    // bob 的 purge 只删除自己的条目，alice 的不受影响。
    let (status, body) = call(
        &app,
        with_token(
            json_request(
                "POST",
                &format!("{MEMORIES}/purge"),
                &json!({ "confirm": true }),
            ),
            &bob,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["deleted"], 1, "{body}");
    let (_, body) = call(
        &app,
        with_token(request("GET", &format!("{MEMORIES}/{alice_id}")), &alice),
    )
    .await;
    assert_eq!(body["data"]["content"], "alice secret preference");

    // readonly 可以读（chat:read），不能写（chat:write）→ 403。
    let (status, body) = call(&app, with_token(request("GET", MEMORIES), &reader)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["total"], 0);
    let (status, body) = call(
        &app,
        with_token(request("GET", &format!("{MEMORIES}/{alice_id}")), &reader),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    for (label, req) in [
        (
            "create",
            json_request(
                "POST",
                MEMORIES,
                &json!({ "content": "should fail", "kind": "fact" }),
            ),
        ),
        (
            "update",
            json_request(
                "PATCH",
                &format!("{MEMORIES}/{alice_id}"),
                &json!({ "content": "should fail" }),
            ),
        ),
        (
            "delete",
            request("DELETE", &format!("{MEMORIES}/{alice_id}")),
        ),
        (
            "purge",
            json_request(
                "POST",
                &format!("{MEMORIES}/purge"),
                &json!({ "confirm": true }),
            ),
        ),
    ] {
        let (status, body) = call(&app, with_token(req, &reader)).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{label}: {body}");
        assert_eq!(body["code"], ERROR_CODE_FORBIDDEN, "{label}: {body}");
    }
}

#[tokio::test]
async fn purge_counts_and_filters_are_real() {
    let store = Arc::new(SqliteStore::open_in_memory().expect("store"));
    let app = app_from(AppState::with_sqlite_store(
        Config::default(),
        Arc::clone(&store),
    ));
    let token = bootstrap_owner_token(&app).await;
    for (content, kind) in [
        ("fact one", "fact"),
        ("fact two", "fact"),
        ("pref one", "preference"),
        ("note one", "note"),
    ] {
        let (status, body) =
            create_memory(&app, &token, &json!({ "content": content, "kind": kind })).await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
    }
    let (status, body) = call(
        &app,
        with_token(
            json_request(
                "POST",
                &format!("{MEMORIES}/purge"),
                &json!({ "confirm": true, "kind": "fact" }),
            ),
            &token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["deleted"], 2, "{body}");
    let (_, body) = call(&app, with_token(request("GET", MEMORIES), &token)).await;
    assert_eq!(body["data"]["total"], 2);
    let (status, body) = call(
        &app,
        with_token(
            json_request(
                "POST",
                &format!("{MEMORIES}/purge"),
                &json!({ "confirm": true }),
            ),
            &token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["deleted"], 2, "{body}");
    let (_, body) = call(&app, with_token(request("GET", MEMORIES), &token)).await;
    assert_eq!(body["data"]["total"], 0);
    // 已空时再清理返回真实 0，不是假成功。
    let (status, body) = call(
        &app,
        with_token(
            json_request(
                "POST",
                &format!("{MEMORIES}/purge"),
                &json!({ "confirm": true }),
            ),
            &token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["deleted"], 0, "{body}");
}

#[tokio::test]
async fn missing_memory_store_fails_closed_with_500() {
    // 默认内存状态没有注入 MemoryStore：读取 / 写入 / purge 都 500，不伪装成空列表或成功。
    let app = app_from(AppState::new(Config::default()));
    let token = bootstrap_owner_token(&app).await;
    for (label, req) in [
        ("list", request("GET", MEMORIES)),
        (
            "create",
            json_request("POST", MEMORIES, &json!({ "content": "x", "kind": "fact" })),
        ),
        ("get", request("GET", &format!("{MEMORIES}/mem_1"))),
        (
            "update",
            json_request(
                "PATCH",
                &format!("{MEMORIES}/mem_1"),
                &json!({ "content": "x" }),
            ),
        ),
        ("delete", request("DELETE", &format!("{MEMORIES}/mem_1"))),
        (
            "purge",
            json_request(
                "POST",
                &format!("{MEMORIES}/purge"),
                &json!({ "confirm": true }),
            ),
        ),
    ] {
        let (status, body) = call(&app, with_token(req, &token)).await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{label}: {body}");
        assert_eq!(body["code"], ERROR_CODE_INTERNAL, "{label}: {body}");
        assert!(!body.to_string().contains("sqlite"), "{label}: {body}");
    }
    // 未提供令牌时仍是 401（鉴权先于存储检查）。
    let (status, body) = call(&app, request("GET", MEMORIES)).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
}
