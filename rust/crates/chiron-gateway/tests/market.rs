//! Market local-index HTTP integration tests over the real router + SQLite store.
//!
//! Every index and database lives in a temporary directory; no external network is touched.
//! Covers auth/RBAC, unconfigured/missing/invalid index distinctions, strict validation
//! outcomes, pagination/search/filter, path non-disclosure, real disabled skill installation,
//! duplicate conflicts, and per-user isolation.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::extract::connect_info::MockConnectInfo;
use axum::http::{HeaderValue, Request, Response, StatusCode, header};
use chiron_gateway::AppState;
use chiron_gateway::auth::NewUser;
use chiron_gateway::config::{
    Config, ERROR_CODE_BAD_REQUEST, ERROR_CODE_FORBIDDEN, ERROR_CODE_INTERNAL,
    ERROR_CODE_UNAUTHORIZED,
};
use chiron_gateway::market::{
    ERROR_CODE_MARKET_INDEX_INVALID, ERROR_CODE_MARKET_INDEX_UNAVAILABLE,
    ERROR_CODE_MARKET_NOT_CONFIGURED, ERROR_CODE_MARKET_NOT_FOUND,
    ERROR_CODE_MARKET_NOT_INSTALLABLE, MARKET_CATALOG_PATH, MARKET_PATH,
};
use chiron_gateway::router::router;
use chiron_store::SqliteStore;
use http_body_util::BodyExt;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tempfile::TempDir;
use tower::ServiceExt;

const LOOPBACK_PEER: &str = "127.0.0.1:50002";
const PASSWORD: &str = "market-gateway-password";
const INSTRUCTIONS: &str = "Review the change for correctness and missing tests.";
const CANARY: &str = "SECRET_INDEX_CANARY_DO_NOT_RETURN";

fn app_from(state: AppState) -> Router {
    let addr: SocketAddr = LOOPBACK_PEER.parse().expect("peer address");
    router(state).layer(MockConnectInfo(addr))
}

fn request(method: &str, uri: &str) -> Request<Body> {
    Request::builder()
        .method(method)
        .uri(uri)
        .body(Body::empty())
        .expect("request")
}

fn json_request(method: &str, uri: &str, body: &Value) -> Request<Body> {
    Request::builder()
        .method(method)
        .uri(uri)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(serde_json::to_string(body).expect("body")))
        .expect("request")
}

fn with_token(mut request: Request<Body>, token: &str) -> Request<Body> {
    let value = HeaderValue::from_str(&format!("Bearer {token}")).expect("header");
    request.headers_mut().insert(header::AUTHORIZATION, value);
    request
}

async fn read_json(response: Response<Body>) -> Value {
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("body")
        .to_bytes();
    serde_json::from_slice(&bytes).expect("json")
}

async fn call(app: &Router, request: Request<Body>) -> (StatusCode, Value) {
    let response = app.clone().oneshot(request).await.expect("request");
    let status = response.status();
    (status, read_json(response).await)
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
    body["data"]["token"].as_str().expect("token").to_owned()
}

async fn bootstrap_owner_token(app: &Router) -> String {
    let (status, body) = call(app, request("POST", "/v1/auth/session")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body["data"]["token"].as_str().expect("token").to_owned()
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

fn assert_error(body: &Value, code: &str) {
    assert_eq!(body["success"], false, "{body}");
    assert_eq!(body["code"], code, "{body}");
    assert!(body["error"].is_string(), "{body}");
    assert!(body["message"].is_string(), "{body}");
}

fn checksum(instructions: &str) -> String {
    let digest = Sha256::digest(instructions.as_bytes());
    let mut hex = String::new();
    for byte in digest {
        use std::fmt::Write as _;
        write!(&mut hex, "{byte:02x}").expect("hex");
    }
    format!("sha256:{hex}")
}

fn write_index_bytes(dir: &TempDir, name: &str, bytes: &[u8]) -> PathBuf {
    let path = dir.path().join(name);
    std::fs::write(&path, bytes).expect("write index");
    path
}

fn write_index(dir: &TempDir, name: &str, entries: Vec<Value>) -> PathBuf {
    let bytes = serde_json::to_vec(&json!({
        "formatVersion": 1,
        "entries": entries
    }))
    .expect("index json");
    write_index_bytes(dir, name, &bytes)
}

fn skill_entry(id: &str, name: &str, instructions: Option<&str>, checksum: Option<&str>) -> Value {
    let mut entry = json!({
        "id": id,
        "name": name,
        "description": "Reviews changes for correctness.",
        "version": "1.0.0",
        "kind": "skill",
        "tags": ["review", "rust"]
    });
    if let Some(instructions) = instructions {
        entry["instructions"] = json!(instructions);
    }
    if let Some(checksum) = checksum {
        entry["checksum"] = json!(checksum);
    }
    entry
}

fn agent_entry() -> Value {
    json!({
        "id": "helper-agent",
        "name": "Helper Agent",
        "description": "Catalog metadata for an agent profile.",
        "version": "2.1.0",
        "kind": "agent",
        "tags": ["assistant"]
    })
}

fn config_for(path: Option<&Path>) -> Config {
    Config {
        market_index: path.map(Path::to_path_buf),
        ..Config::default()
    }
}

#[tokio::test]
async fn catalog_requires_auth_and_distinguishes_unconfigured_missing_and_invalid_indexes() {
    // No token is rejected before any index access.
    let unconfigured = app_from(AppState::default());
    let (status, body) = call(&unconfigured, request("GET", MARKET_CATALOG_PATH)).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
    assert_error(&body, ERROR_CODE_UNAUTHORIZED);

    // No configured path: honest 503, not a fake empty catalog.
    let token = bootstrap_owner_token(&unconfigured).await;
    let (status, body) = call(
        &unconfigured,
        with_token(request("GET", MARKET_CATALOG_PATH), &token),
    )
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert_error(&body, ERROR_CODE_MARKET_NOT_CONFIGURED);
    assert!(!body.to_string().contains("market_index"));

    let temp = tempfile::tempdir().expect("temp dir");

    // A configured but missing file is distinguishable from no configuration.
    let missing = temp.path().join("missing-market-index.json");
    let app = app_from(AppState::new(config_for(Some(&missing))));
    let token = bootstrap_owner_token(&app).await;
    let (status, body) = call(
        &app,
        with_token(request("GET", MARKET_CATALOG_PATH), &token),
    )
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert_error(&body, ERROR_CODE_MARKET_INDEX_UNAVAILABLE);
    let raw = body.to_string();
    assert!(!raw.contains(&missing.display().to_string()));
    assert!(!raw.contains("missing-market-index.json"));

    // Unknown fields and seeded secrets are an invalid index; the raw JSON / path must not leak.
    let invalid_path = write_index_bytes(
        &temp,
        "invalid-with-canary.json",
        format!("{{\"formatVersion\":1,\"entries\":[],\"canary\":\"{CANARY}\"}}").as_bytes(),
    );
    let app = app_from(AppState::new(config_for(Some(&invalid_path))));
    let token = bootstrap_owner_token(&app).await;
    let (status, body) = call(
        &app,
        with_token(request("GET", MARKET_CATALOG_PATH), &token),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_error(&body, ERROR_CODE_MARKET_INDEX_INVALID);
    let raw = body.to_string();
    assert!(!raw.contains(CANARY));
    assert!(!raw.contains(&invalid_path.display().to_string()));
    assert!(!raw.contains("invalid-with-canary.json"));

    // Invalid JSON syntax is the same invalid-index category (not a 500).
    let malformed = write_index_bytes(&temp, "malformed.json", b"{not-json");
    let app = app_from(AppState::new(config_for(Some(&malformed))));
    let token = bootstrap_owner_token(&app).await;
    let (status, body) = call(
        &app,
        with_token(request("GET", MARKET_CATALOG_PATH), &token),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_error(&body, ERROR_CODE_MARKET_INDEX_INVALID);

    // A valid configured but empty index is a real 200 empty page.
    let empty_path = write_index(&temp, "empty.json", vec![]);
    let app = app_from(AppState::new(config_for(Some(&empty_path))));
    let token = bootstrap_owner_token(&app).await;
    let (status, body) = call(
        &app,
        with_token(request("GET", MARKET_CATALOG_PATH), &token),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["items"], json!([]));
    assert_eq!(body["data"]["total"], 0);
}

#[tokio::test]
async fn catalog_paginates_searches_filters_and_returns_only_safe_fields() {
    let temp = tempfile::tempdir().expect("temp dir");
    let index = write_index(
        &temp,
        "market.json",
        vec![
            skill_entry(
                "code-review",
                "Code Review",
                Some(INSTRUCTIONS),
                Some(&checksum(INSTRUCTIONS)),
            ),
            {
                let mut entry = skill_entry("writing-coach", "Writing Coach", None, None);
                entry["tags"] = json!(["writing"]);
                entry
            },
            agent_entry(),
        ],
    );
    let app = app_from(AppState::new(config_for(Some(&index))));
    let token = bootstrap_owner_token(&app).await;

    let (status, body) = call(
        &app,
        with_token(
            request("GET", &format!("{MARKET_CATALOG_PATH}?limit=2&offset=0")),
            &token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["total"], 3);
    assert_eq!(body["data"]["limit"], 2);
    assert_eq!(body["data"]["offset"], 0);
    assert_eq!(body["data"]["items"].as_array().expect("items").len(), 2);
    let first = &body["data"]["items"][0];
    assert_eq!(first["id"], "code-review");
    assert_eq!(first["kind"], "skill");
    assert_eq!(first["tags"], json!(["review", "rust"]));
    assert_eq!(first["instructions"], INSTRUCTIONS);
    assert_eq!(first["checksum"], checksum(INSTRUCTIONS));
    assert_eq!(first["installable"], true);
    let raw = serde_json::to_string(&body).expect("serialize");
    assert!(!raw.contains(&temp.path().display().to_string()));
    assert!(!raw.contains("formatVersion"));
    assert!(!raw.contains("market.json"));

    // Keyword search applies to name / description / tags / id and is case-insensitive.
    let (status, body) = call(
        &app,
        with_token(
            request("GET", &format!("{MARKET_CATALOG_PATH}?q=RUST&kind=skill")),
            &token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["total"], 1);
    assert_eq!(body["data"]["items"][0]["id"], "code-review");

    let (status, body) = call(
        &app,
        with_token(
            request("GET", &format!("{MARKET_CATALOG_PATH}?kind=agent")),
            &token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["total"], 1);
    assert_eq!(body["data"]["items"][0]["id"], "helper-agent");
    assert_eq!(body["data"]["items"][0]["installable"], false);
    assert!(body["data"]["items"][0].get("instructions").is_some());

    let (status, body) = call(
        &app,
        with_token(
            request("GET", &format!("{MARKET_CATALOG_PATH}?limit=1&offset=2")),
            &token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["items"].as_array().expect("items").len(), 1);
    assert_eq!(body["data"]["items"][0]["id"], "helper-agent");

    // No results is a real filtered empty page, not "not configured".
    let (status, body) = call(
        &app,
        with_token(
            request("GET", &format!("{MARKET_CATALOG_PATH}?q=does-not-exist")),
            &token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["items"], json!([]));
    assert_eq!(body["data"]["total"], 0);

    for uri in [
        format!("{MARKET_CATALOG_PATH}?limit=0"),
        format!("{MARKET_CATALOG_PATH}?limit=101"),
        format!("{MARKET_CATALOG_PATH}?offset=-1"),
        format!("{MARKET_CATALOG_PATH}?kind=mcp"),
        format!("{MARKET_CATALOG_PATH}?q=%3Cscript%3E"),
    ] {
        let (status, body) = call(&app, with_token(request("GET", &uri), &token)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{uri}: {body}");
        assert_error(&body, ERROR_CODE_BAD_REQUEST);
    }
}

#[tokio::test]
async fn install_really_persists_disabled_skills_isolated_by_user_and_never_overwrites() {
    let temp = tempfile::tempdir().expect("temp dir");
    let index = write_index(
        &temp,
        "market.json",
        vec![
            skill_entry(
                "code-review",
                "Code Review",
                Some(INSTRUCTIONS),
                Some(&checksum(INSTRUCTIONS)),
            ),
            skill_entry("no-checksum", "Unverified Skill", Some(INSTRUCTIONS), None),
            agent_entry(),
        ],
    );
    let store_path = temp.path().join("market.sqlite3");
    let store = Arc::new(SqliteStore::open(&store_path).expect("open store"));
    let state = AppState::with_sqlite_store(config_for(Some(&index)), Arc::clone(&store));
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
    let alice = login_token(&app, "alice@example.com").await;
    let bob = login_token(&app, "bob@example.com").await;
    let reader = login_token(&app, "reader@example.com").await;
    let install_uri = format!("{MARKET_PATH}/items/code-review/install");

    // Unauthenticated install is 401; readonly can read the catalog but cannot write.
    let (status, body) = call(&app, request("POST", &install_uri)).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
    assert_error(&body, ERROR_CODE_UNAUTHORIZED);
    let (status, body) = call(
        &app,
        with_token(request("GET", MARKET_CATALOG_PATH), &reader),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = call(&app, with_token(request("POST", &install_uri), &reader)).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_error(&body, ERROR_CODE_FORBIDDEN);

    // Alice installs a real disabled skill through the real Skills store.
    let (status, body) = call(&app, with_token(request("POST", &install_uri), &alice)).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let alice_skill_id = body["data"]["id"].as_str().expect("id").to_owned();
    assert!(alice_skill_id.starts_with("skill_"), "{body}");
    assert_eq!(body["data"]["name"], "Code Review");
    assert_eq!(
        body["data"]["description"],
        "Reviews changes for correctness."
    );
    assert_eq!(body["data"]["instructions"], INSTRUCTIONS);
    assert_eq!(body["data"]["tags"], json!(["review", "rust"]));
    assert_eq!(body["data"]["source"], "manual");
    assert_eq!(
        body["data"]["enabled"], false,
        "installed skills start disabled"
    );

    // The same gateway API that the Skills page uses reads the persisted row back.
    let (status, body) = call(&app, with_token(request("GET", "/v1/skills"), &alice)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["total"], 1);
    assert_eq!(body["data"]["items"][0]["id"], alice_skill_id);
    assert_eq!(body["data"]["items"][0]["enabled"], false);

    // Bob has no copy before he installs; Alice's row is not visible cross-user.
    let (status, body) = call(&app, with_token(request("GET", "/v1/skills"), &bob)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["total"], 0);
    let (status, body) = call(&app, with_token(request("POST", &install_uri), &bob)).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_ne!(body["data"]["id"], alice_skill_id);

    // Re-installing for Alice is a real 409 and leaves the existing skill untouched.
    let (status, body) = call(&app, with_token(request("POST", &install_uri), &alice)).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_error(&body, "conflict");
    let (status, body) = call(&app, with_token(request("GET", "/v1/skills"), &alice)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["total"], 1);
    assert_eq!(body["data"]["items"][0]["id"], alice_skill_id);

    // Non-installable kinds / missing checksum / unknown ids are distinct honest failures.
    let (status, body) = call(
        &app,
        with_token(
            request(
                "POST",
                &format!("{MARKET_PATH}/items/agent-placeholder/install"),
            ),
            &alice,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_error(&body, ERROR_CODE_MARKET_NOT_FOUND);
    let (status, body) = call(
        &app,
        with_token(
            request("POST", &format!("{MARKET_PATH}/items/helper-agent/install")),
            &alice,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_error(&body, ERROR_CODE_MARKET_NOT_INSTALLABLE);
    let (status, body) = call(
        &app,
        with_token(
            request("POST", &format!("{MARKET_PATH}/items/no-checksum/install")),
            &alice,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_error(&body, ERROR_CODE_MARKET_NOT_INSTALLABLE);

    // A real installation survives reopening the database with a fresh AppState.
    drop(app);
    let reopened = Arc::new(SqliteStore::open(&store_path).expect("reopen store"));
    let app = app_from(AppState::with_sqlite_store(
        config_for(Some(&index)),
        Arc::clone(&reopened),
    ));
    let alice = login_token(&app, "alice@example.com").await;
    let (status, body) = call(&app, with_token(request("GET", "/v1/skills"), &alice)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["total"], 1);
    assert_eq!(body["data"]["items"][0]["id"], alice_skill_id);

    // No skills store injected: install fails closed with 500, never fake success.
    let temp2 = tempfile::tempdir().expect("temp dir");
    let index2 = write_index(
        &temp2,
        "market.json",
        vec![skill_entry(
            "code-review",
            "Code Review",
            Some(INSTRUCTIONS),
            Some(&checksum(INSTRUCTIONS)),
        )],
    );
    let app = app_from(AppState::new(config_for(Some(&index2))));
    let token = bootstrap_owner_token(&app).await;
    let (status, body) = call(
        &app,
        with_token(
            request("POST", &format!("{MARKET_PATH}/items/code-review/install")),
            &token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    assert_error(&body, ERROR_CODE_INTERNAL);
}
