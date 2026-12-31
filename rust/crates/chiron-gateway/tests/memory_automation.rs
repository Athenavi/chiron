//! Memory 自动化 HTTP 集成测试：真实 SQLite store + 真实 gateway 路由。
//!
//! 覆盖：规则抽取（dry-run / 幂等 / 会话与会话归属）、候选接受 / 拒绝与幂等、来源追踪、
//! 整理（dry-run / 合并 / 标签 / superseded / 来源保留）、导出 / 导入（校验 / 去重 / 上限 /
//! 原子性 / 导出回导）、保留（显式确认 / scope / olderThan / DELETE）、过期候选清扫、
//! 跨用户 / 跨租户 404、readonly RBAC、存储未注入 500、畸形输入与内容不泄漏。

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::Router;
use axum::body::Body;
use axum::extract::connect_info::MockConnectInfo;
use axum::http::{HeaderValue, Request, Response, StatusCode, header};
use chiron_gateway::AppState;
use chiron_gateway::auth::NewUser;
use chiron_gateway::config::{
    Config, ERROR_CODE_FORBIDDEN, ERROR_CODE_INTERNAL, ERROR_CODE_NOT_FOUND,
    ERROR_CODE_UNAUTHORIZED,
};
use chiron_gateway::router::router;
use chiron_store::SqliteStore;
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;

const LOOPBACK_PEER: &str = "127.0.0.1:50001";
const PASSWORD: &str = "memory-automation-password";
const MEMORIES: &str = "/v1/memories";
const EXTRACT: &str = "/v1/memories/extract";
const CANDIDATES: &str = "/v1/memories/candidates";
const CONSOLIDATE: &str = "/v1/memories/consolidate";
const EXPORT: &str = "/v1/memories/export";
const IMPORT: &str = "/v1/memories/import";
const RETENTION: &str = "/v1/memories/retention";

fn temp_dir(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or(0);
    let dir = std::env::temp_dir().join(format!(
        "chiron-gateway-memory-auto-{label}-{}-{nanos}",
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

async fn create_session(app: &Router, token: &str, title: &str) -> String {
    let (status, body) = call(
        app,
        with_token(
            json_request("POST", "/v1/sessions", &json!({ "title": title })),
            token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    body["data"]["id"].as_str().expect("session id").to_owned()
}

async fn send_message(app: &Router, token: &str, session_id: &str, content: &str) -> String {
    let (status, body) = call(
        app,
        with_token(
            json_request(
                "POST",
                &format!("/v1/sessions/{session_id}/messages"),
                &json!({ "content": content }),
            ),
            token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    body["data"]["id"].as_str().expect("message id").to_owned()
}

async fn create_memory(app: &Router, token: &str, body: &Value) -> (StatusCode, Value) {
    call(app, with_token(json_request("POST", MEMORIES, body), token)).await
}

async fn extract(app: &Router, token: &str, body: &Value) -> (StatusCode, Value) {
    call(app, with_token(json_request("POST", EXTRACT, body), token)).await
}

fn candidate_id(extracted: &Value, content: &str) -> String {
    extracted["data"]["candidates"]
        .as_array()
        .expect("candidates array")
        .iter()
        .find(|candidate| candidate["content"] == content)
        .unwrap_or_else(|| panic!("missing candidate {content:?} in {extracted}"))["id"]
        .as_str()
        .expect("candidate id")
        .to_owned()
}

fn memory_id(created: &Value) -> String {
    created["data"]["id"]
        .as_str()
        .expect("memory id")
        .to_owned()
}

fn memory_contents(list: &Value) -> Vec<String> {
    list["data"]["items"]
        .as_array()
        .expect("items array")
        .iter()
        .map(|item| item["content"].as_str().expect("content").to_owned())
        .collect()
}

#[tokio::test]
async fn extract_review_and_trace_sources_over_real_http() {
    let dir = temp_dir("extract");
    let path = dir.join("chiron.db");
    let store = Arc::new(SqliteStore::open(&path).expect("open store"));
    let app = app_from(AppState::with_sqlite_store(
        Config::default(),
        Arc::clone(&store),
    ));
    let token = bootstrap_owner_token(&app).await;

    // 未认证：401（鉴权先于请求体解析）。
    for (label, req) in [
        ("extract", json_request("POST", EXTRACT, &json!({}))),
        ("candidates", request("GET", CANDIDATES)),
        (
            "accept",
            request("POST", &format!("{CANDIDATES}/cand_x/accept")),
        ),
        (
            "reject",
            json_request("POST", &format!("{CANDIDATES}/cand_x/reject"), &json!({})),
        ),
        ("consolidate", json_request("POST", CONSOLIDATE, &json!({}))),
        ("export", request("GET", EXPORT)),
        (
            "import",
            json_request("POST", IMPORT, &json!({ "items": [] })),
        ),
        (
            "retention",
            json_request("POST", RETENTION, &json!({ "confirm": true })),
        ),
        (
            "delete retention",
            request("DELETE", &format!("{MEMORIES}?confirm=true")),
        ),
        (
            "sources",
            request("GET", &format!("{MEMORIES}/mem_x/sources")),
        ),
    ] {
        let (status, body) = call(&app, req).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{label}: {body}");
        assert_eq!(body["code"], ERROR_CODE_UNAUTHORIZED, "{label}: {body}");
    }

    let session_id = create_session(&app, &token, "memory review").await;
    let dark_message = send_message(&app, &token, &session_id, "记住：我喜欢深色模式").await;
    send_message(&app, &token, &session_id, "I prefer SQLite storage.").await;
    let todo_message = send_message(
        &app,
        &token,
        &session_id,
        "TODO: ship the memory automation tests",
    )
    .await;
    send_message(&app, &token, &session_id, "今天天气不错").await;

    // dry-run：真实规则、真实计数，不写任何候选 / 记忆。
    let (status, body) = extract(
        &app,
        &token,
        &json!({ "sessionId": session_id, "dryRun": true }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["algorithm"], "deterministic-rules-v1");
    assert_eq!(body["data"]["dryRun"], true);
    assert_eq!(body["data"]["sessionId"], session_id.as_str());
    assert_eq!(body["data"]["scannedMessages"], 4);
    assert_eq!(body["data"]["created"], 0);
    assert_eq!(body["data"]["wouldCreate"], 3);
    assert_eq!(body["data"]["deduplicated"], 0);
    assert_eq!(
        body["data"]["candidates"]
            .as_array()
            .expect("candidates")
            .len(),
        3
    );
    let preview = &body["data"]["candidates"][0];
    assert!(preview["contentHash"].as_str().expect("hash").len() == 64);
    assert_eq!(preview["status"], "pending");
    assert_eq!(preview["scope"], "session");
    assert!(preview["memoryId"].is_null());
    assert_eq!(
        call(&app, with_token(request("GET", MEMORIES), &token))
            .await
            .1["data"]["total"],
        0
    );
    assert_eq!(
        call(&app, with_token(request("GET", CANDIDATES), &token))
            .await
            .1["data"]["total"],
        0
    );

    // 使用 snake_case 别名真实抽取；候选按最新消息优先返回。
    let (status, real) = extract(
        &app,
        &token,
        &json!({ "session_id": session_id, "dry_run": false }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{real}");
    assert_eq!(real["data"]["dryRun"], false);
    assert_eq!(real["data"]["created"], 3);
    assert_eq!(real["data"]["wouldCreate"], 3);
    assert_eq!(
        real["data"]["candidates"]
            .as_array()
            .expect("candidates")
            .len(),
        3
    );
    let contents: Vec<&str> = real["data"]["candidates"]
        .as_array()
        .expect("candidates")
        .iter()
        .map(|candidate| candidate["content"].as_str().expect("content"))
        .collect();
    assert_eq!(
        contents,
        vec![
            "ship the memory automation tests",
            "I prefer SQLite storage.",
            "我喜欢深色模式"
        ]
    );
    let dark_id = candidate_id(&real, "我喜欢深色模式");
    let pref_id = candidate_id(&real, "I prefer SQLite storage.");
    let todo_id = candidate_id(&real, "ship the memory automation tests");
    let todo = real["data"]["candidates"]
        .as_array()
        .expect("candidates")
        .iter()
        .find(|candidate| candidate["id"] == todo_id.as_str())
        .expect("todo candidate");
    assert_eq!(todo["kind"], "note");
    assert_eq!(todo["tags"], json!(["todo"]));
    assert_eq!(todo["sessionId"], session_id.as_str());
    assert_eq!(todo["messageId"], todo_message.as_str());
    assert_eq!(todo["targetSessionId"], session_id.as_str());
    assert!(
        todo["confidence"].as_f64().expect("confidence") > 0.0
            && todo["confidence"].as_f64().expect("confidence") <= 1.0
    );
    assert!(
        todo["reason"]
            .as_str()
            .expect("reason")
            .starts_with("rule:")
    );
    assert!(todo["createdAt"].as_i64().expect("createdAt") > 0);
    assert!(todo["expiresAt"].as_i64().expect("expiresAt") > todo["createdAt"].as_i64().unwrap());

    // 重复抽取：幂等，不产生新候选。
    let (status, again) = extract(&app, &token, &json!({ "sessionId": session_id })).await;
    assert_eq!(status, StatusCode::OK, "{again}");
    assert_eq!(again["data"]["created"], 0);
    assert_eq!(again["data"]["wouldCreate"], 0);
    assert_eq!(again["data"]["deduplicated"], 3);
    assert_eq!(again["data"]["rejected"], 0);
    assert!(
        again["data"]["candidates"]
            .as_array()
            .expect("candidates")
            .is_empty()
    );

    // 候选列表：过滤 / 分页 / 参数校验。
    let (status, list) = call(
        &app,
        with_token(
            request(
                "GET",
                &format!("{CANDIDATES}?status=pending&session_id={session_id}"),
            ),
            &token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{list}");
    assert_eq!(list["data"]["total"], 3);
    assert_eq!(list["data"]["limit"], 20);
    assert_eq!(list["data"]["offset"], 0);
    assert_eq!(list["data"]["items"].as_array().expect("items").len(), 3);
    let (_, page) = call(
        &app,
        with_token(
            request("GET", &format!("{CANDIDATES}?limit=1&offset=1")),
            &token,
        ),
    )
    .await;
    assert_eq!(page["data"]["total"], 3);
    assert_eq!(page["data"]["items"].as_array().expect("items").len(), 1);
    for (label, query) in [
        ("unknown status", "?status=maybe"),
        ("blank session", "?session_id=%20%20"),
        ("limit zero", "?limit=0"),
        ("limit too large", "?limit=101"),
        ("offset invalid", "?offset=-1"),
    ] {
        let (status, body) = call(
            &app,
            with_token(request("GET", &format!("{CANDIDATES}{query}")), &token),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{label}: {body}");
    }

    // 接受：真实写 memories（source=extraction）、返回记忆与来源快照。
    let (status, accepted) = call(
        &app,
        with_token(
            request("POST", &format!("{CANDIDATES}/{dark_id}/accept")),
            &token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{accepted}");
    assert_eq!(accepted["data"]["candidate"]["status"], "accepted");
    assert_eq!(
        accepted["data"]["candidate"]["memoryId"],
        accepted["data"]["memory"]["id"]
    );
    assert_eq!(accepted["data"]["alreadyAccepted"], false);
    assert_eq!(accepted["data"]["deduplicated"], false);
    let memory = &accepted["data"]["memory"];
    let memory_id_value = memory["id"].as_str().expect("memory id").to_owned();
    assert_eq!(memory["content"], "我喜欢深色模式");
    assert_eq!(memory["source"], "extraction");
    assert_eq!(memory["kind"], "fact");
    assert_eq!(memory["scope"], "session");
    assert_eq!(memory["sessionId"], session_id.as_str());
    assert_eq!(memory["tags"], json!([]));
    let sources = accepted["data"]["sources"].as_array().expect("sources");
    assert_eq!(sources.len(), 1);
    assert_eq!(sources[0]["sessionId"], session_id.as_str());
    assert_eq!(sources[0]["messageId"], dark_message.as_str());
    assert_eq!(sources[0]["role"], "user");
    assert_eq!(sources[0]["memoryId"], memory_id_value.as_str());
    assert!(
        sources[0]["excerpt"]
            .as_str()
            .expect("excerpt")
            .contains("记住")
    );

    // 记忆来源端点与单条读取。
    let (status, source_view) = call(
        &app,
        with_token(
            request("GET", &format!("{MEMORIES}/{memory_id_value}/sources")),
            &token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{source_view}");
    assert_eq!(source_view["data"]["memoryId"], memory_id_value.as_str());
    assert_eq!(source_view["data"]["total"], 1);
    assert_eq!(
        source_view["data"]["items"][0]["messageId"],
        dark_message.as_str()
    );
    let (status, fetched) = call(
        &app,
        with_token(
            request("GET", &format!("{MEMORIES}/{memory_id_value}")),
            &token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{fetched}");
    assert_eq!(fetched["data"]["source"], "extraction");
    assert_eq!(
        call(&app, with_token(request("GET", MEMORIES), &token))
            .await
            .1["data"]["total"],
        1
    );

    // 重复接受幂等：不新建第二条记忆。
    let (status, repeated) = call(
        &app,
        with_token(
            request("POST", &format!("{CANDIDATES}/{dark_id}/accept")),
            &token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{repeated}");
    assert_eq!(repeated["data"]["alreadyAccepted"], true);
    assert_eq!(repeated["data"]["memory"]["id"], memory_id_value.as_str());
    assert_eq!(
        call(&app, with_token(request("GET", MEMORIES), &token))
            .await
            .1["data"]["total"],
        1
    );

    // 拒绝：带原因；已拒绝候选不能接受，已接受候选不能拒绝；拒绝幂等。
    let (status, rejected) = call(
        &app,
        with_token(
            json_request(
                "POST",
                &format!("{CANDIDATES}/{pref_id}/reject"),
                &json!({ "reason": "not now" }),
            ),
            &token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{rejected}");
    assert_eq!(rejected["data"]["status"], "rejected");
    assert_eq!(rejected["data"]["rejectedReason"], "not now");
    assert!(rejected["data"]["memoryId"].is_null());
    let rejected_again = call(
        &app,
        with_token(
            json_request(
                "POST",
                &format!("{CANDIDATES}/{pref_id}/reject"),
                &json!({ "reason": "changed my mind" }),
            ),
            &token,
        ),
    )
    .await;
    assert_eq!(rejected_again.0, StatusCode::OK, "{}", rejected_again.1);
    assert_eq!(rejected_again.1["data"]["rejectedReason"], "not now");
    let (status, body) = call(
        &app,
        with_token(
            request("POST", &format!("{CANDIDATES}/{pref_id}/accept")),
            &token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(!body.to_string().contains("SQLite storage"));
    let (status, body) = call(
        &app,
        with_token(
            json_request(
                "POST",
                &format!("{CANDIDATES}/{dark_id}/reject"),
                &json!({}),
            ),
            &token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    // 无请求体拒绝：默认原因。
    let (status, default_rejected) = call(
        &app,
        with_token(
            request("POST", &format!("{CANDIDATES}/{todo_id}/reject")),
            &token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{default_rejected}");
    assert_eq!(default_rejected["data"]["status"], "rejected");
    assert_eq!(
        default_rejected["data"]["rejectedReason"],
        "rejected by user"
    );
    assert_eq!(
        call(&app, with_token(request("GET", MEMORIES), &token))
            .await
            .1["data"]["total"],
        1
    );

    // 再抽取：已接受 / 已拒绝的 hash 都不再产生候选。
    let (_, final_extract) = extract(&app, &token, &json!({ "sessionId": session_id })).await;
    assert_eq!(final_extract["data"]["created"], 0);
    assert_eq!(final_extract["data"]["deduplicated"], 1);
    assert_eq!(final_extract["data"]["rejected"], 2);
    assert!(
        final_extract["data"]["candidates"]
            .as_array()
            .expect("candidates")
            .is_empty()
    );

    // 未知候选 / 记忆 404。
    for (label, req) in [
        (
            "accept unknown",
            request("POST", &format!("{CANDIDATES}/cand_missing/accept")),
        ),
        (
            "reject unknown",
            json_request(
                "POST",
                &format!("{CANDIDATES}/cand_missing/reject"),
                &json!({}),
            ),
        ),
        (
            "sources unknown memory",
            request("GET", &format!("{MEMORIES}/mem_missing/sources")),
        ),
    ] {
        let (status, body) = call(&app, with_token(req, &token)).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{label}: {body}");
        assert_eq!(body["code"], ERROR_CODE_NOT_FOUND, "{label}: {body}");
    }

    // 删除记忆同时删除已接受候选：之后原来的候选 id 不再存在（accept → 404）。
    let (status, body) = call(
        &app,
        with_token(
            request("DELETE", &format!("{MEMORIES}/{memory_id_value}")),
            &token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let (status, body) = call(
        &app,
        with_token(
            request("POST", &format!("{CANDIDATES}/{dark_id}/accept")),
            &token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    let (_, accepted_list) = call(
        &app,
        with_token(
            request("GET", &format!("{CANDIDATES}?status=accepted")),
            &token,
        ),
    )
    .await;
    assert_eq!(accepted_list["data"]["total"], 0);
}

#[tokio::test]
async fn consolidate_merges_dedupes_and_keeps_sources_over_http() {
    let store = Arc::new(SqliteStore::open_in_memory().expect("store"));
    let app = app_from(AppState::with_sqlite_store(
        Config::default(),
        Arc::clone(&store),
    ));
    let token = bootstrap_owner_token(&app).await;

    let (status, first) = create_memory(
        &app,
        &token,
        &json!({
            "content": "I prefer dark mode",
            "kind": "preference",
            "scope": "user",
            "tags": ["ui"]
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{first}");
    let first_id = memory_id(&first);
    thread::sleep(Duration::from_millis(2));
    let (_, second) = create_memory(
        &app,
        &token,
        &json!({
            "content": "i prefer dark mode!",
            "kind": "preference",
            "tags": ["theme", "ui"]
        }),
    )
    .await;
    let second_id = memory_id(&second);
    let (_, third) = create_memory(
        &app,
        &token,
        &json!({ "content": "I prefer  dark mode", "kind": "note", "tags": ["ui"] }),
    )
    .await;
    let third_id = memory_id(&third);
    let (_, _unrelated) = create_memory(
        &app,
        &token,
        &json!({ "content": "unrelated fact", "kind": "fact" }),
    )
    .await;
    assert_eq!(
        call(&app, with_token(request("GET", MEMORIES), &token))
            .await
            .1["data"]["total"],
        4
    );

    // dry-run 预览：不写入。
    let (status, preview) = call(
        &app,
        with_token(
            json_request("POST", CONSOLIDATE, &json!({ "dryRun": true })),
            &token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{preview}");
    assert_eq!(preview["data"]["dryRun"], true);
    assert_eq!(preview["data"]["scanned"], 4);
    assert_eq!(preview["data"]["merged"], 1);
    assert_eq!(preview["data"]["updated"], 0);
    assert_eq!(preview["data"]["superseded"], 2);
    let groups = preview["data"]["groups"].as_array().expect("groups");
    assert_eq!(groups.len(), 1);
    assert_eq!(groups[0]["keptId"], first_id.as_str());
    assert_eq!(groups[0]["scope"], "user");
    assert_eq!(groups[0]["mergedTags"], json!(["ui", "theme"]));
    let preview_superseded = groups[0]["supersededIds"].as_array().expect("superseded");
    assert_eq!(preview_superseded.len(), 2);
    assert!(preview_superseded.contains(&json!(second_id)));
    assert!(preview_superseded.contains(&json!(third_id)));
    assert!(preview_superseded.iter().all(|id| *id != json!(first_id)));
    assert_eq!(
        call(&app, with_token(request("GET", MEMORIES), &token))
            .await
            .1["data"]["total"],
        4,
        "dry-run must not change anything"
    );

    // 过滤条件：scope / tags 只缩小参与整理的范围。
    let (status, filtered) = call(
        &app,
        with_token(
            json_request(
                "POST",
                CONSOLIDATE,
                &json!({ "scope": "user", "tags": ["ui"], "dryRun": true }),
            ),
            &token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{filtered}");
    assert_eq!(filtered["data"]["scanned"], 3);
    assert_eq!(filtered["data"]["merged"], 1);
    let (status, no_match) = call(
        &app,
        with_token(
            json_request(
                "POST",
                CONSOLIDATE,
                &json!({ "tags": ["missing-tag"], "dryRun": true }),
            ),
            &token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{no_match}");
    assert_eq!(no_match["data"]["scanned"], 0);
    assert_eq!(no_match["data"]["merged"], 0);
    assert!(
        no_match["data"]["groups"]
            .as_array()
            .expect("groups")
            .is_empty()
    );

    // 真实整理。
    let (status, applied) = call(
        &app,
        with_token(
            json_request("POST", CONSOLIDATE, &json!({ "dry_run": false })),
            &token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{applied}");
    assert_eq!(applied["data"]["dryRun"], false);
    assert_eq!(applied["data"]["merged"], 1);
    assert_eq!(applied["data"]["updated"], 1);
    assert_eq!(applied["data"]["superseded"], 2);
    let (_, list) = call(&app, with_token(request("GET", MEMORIES), &token)).await;
    assert_eq!(list["data"]["total"], 2, "{list}");
    let contents = memory_contents(&list);
    assert!(contents.contains(&"I prefer dark mode".to_owned()));
    assert!(contents.contains(&"unrelated fact".to_owned()));
    let (status, kept) = call(
        &app,
        with_token(request("GET", &format!("{MEMORIES}/{first_id}")), &token),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{kept}");
    assert_eq!(kept["data"]["content"], "I prefer dark mode");
    assert_eq!(kept["data"]["tags"], json!(["ui", "theme"]));
    assert_eq!(kept["data"]["source"], "manual");
    for superseded in [&second_id, &third_id] {
        for (label, req) in [
            ("get", request("GET", &format!("{MEMORIES}/{superseded}"))),
            (
                "patch",
                json_request(
                    "PATCH",
                    &format!("{MEMORIES}/{superseded}"),
                    &json!({ "content": "rewritten" }),
                ),
            ),
            (
                "delete",
                request("DELETE", &format!("{MEMORIES}/{superseded}")),
            ),
        ] {
            let (status, body) = call(&app, with_token(req, &token)).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{label}: {body}");
        }
    }
    let (_, search) = call(
        &app,
        with_token(request("GET", &format!("{MEMORIES}?q=dark")), &token),
    )
    .await;
    assert_eq!(search["data"]["total"], 1);
    let (_, export) = call(
        &app,
        with_token(request("GET", &format!("{EXPORT}?limit=500")), &token),
    )
    .await;
    assert_eq!(export["data"]["total"], 2);
    assert!(
        export["data"]["items"]
            .as_array()
            .expect("items")
            .iter()
            .all(|item| item["id"] != json!(second_id) && item["id"] != json!(third_id))
    );

    // 幂等：再整理一次没有新分组。
    let (status, second_run) = call(
        &app,
        with_token(json_request("POST", CONSOLIDATE, &json!({})), &token),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{second_run}");
    assert_eq!(second_run["data"]["merged"], 0);
    assert_eq!(second_run["data"]["updated"], 0);
    assert_eq!(second_run["data"]["superseded"], 0);
    assert!(
        second_run["data"]["groups"]
            .as_array()
            .expect("groups")
            .is_empty()
    );

    // 来源保留：接受候选得到的会话级记忆（带来源）与后建同名手动记忆合并，
    // 保留行仍是带来源的那条，来源不丢。
    let session_id = create_session(&app, &token, "consolidate sources").await;
    send_message(&app, &token, &session_id, "记住：keep the source").await;
    let (status, extracted) = extract(&app, &token, &json!({ "sessionId": session_id })).await;
    assert_eq!(status, StatusCode::OK, "{extracted}");
    let extracted_candidate = candidate_id(&extracted, "keep the source");
    let (status, accepted) = call(
        &app,
        with_token(
            request(
                "POST",
                &format!("{CANDIDATES}/{extracted_candidate}/accept"),
            ),
            &token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{accepted}");
    let sourced_memory = accepted["data"]["memory"]["id"]
        .as_str()
        .expect("memory id")
        .to_owned();
    assert_eq!(
        accepted["data"]["sources"]
            .as_array()
            .expect("sources")
            .len(),
        1
    );
    thread::sleep(Duration::from_millis(2));
    let (status, duplicate) = create_memory(
        &app,
        &token,
        &json!({
            "content": "Keep the source",
            "kind": "fact",
            "scope": "session",
            "sessionId": session_id,
            "tags": ["ops"]
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{duplicate}");
    let duplicate_id = memory_id(&duplicate);
    let (status, merged) = call(
        &app,
        with_token(json_request("POST", CONSOLIDATE, &json!({})), &token),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{merged}");
    assert_eq!(merged["data"]["merged"], 1, "{merged}");
    let groups = merged["data"]["groups"].as_array().expect("groups");
    assert_eq!(groups.len(), 1);
    assert_eq!(groups[0]["keptId"], sourced_memory.as_str());
    assert_eq!(groups[0]["supersededIds"], json!([duplicate_id]));
    let (status, sources) = call(
        &app,
        with_token(
            request("GET", &format!("{MEMORIES}/{sourced_memory}/sources")),
            &token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{sources}");
    assert_eq!(
        sources["data"]["total"], 1,
        "sources must survive consolidation"
    );
    let (status, merged_memory) = call(
        &app,
        with_token(
            request("GET", &format!("{MEMORIES}/{sourced_memory}")),
            &token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{merged_memory}");
    assert_eq!(merged_memory["data"]["source"], "extraction");
    assert_eq!(merged_memory["data"]["tags"], json!(["ops"]));
    assert_eq!(
        call(
            &app,
            with_token(
                request("GET", &format!("{MEMORIES}/{duplicate_id}")),
                &token
            )
        )
        .await
        .0,
        StatusCode::NOT_FOUND
    );

    // 畸形请求。
    let too_many_tags: Vec<String> = (0..17).map(|index| format!("t{index}")).collect();
    for (label, body) in [
        ("unknown field", json!({ "force": true })),
        ("blank tag", json!({ "tags": ["  "] })),
        ("too many tags", json!({ "tags": too_many_tags })),
        ("array body", json!([])),
    ] {
        let (status, response) = call(
            &app,
            with_token(json_request("POST", CONSOLIDATE, &body), &token),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{label}: {response}");
    }
    let (status, body) = call(
        &app,
        with_token(raw_request("POST", CONSOLIDATE, "{not json"), &token),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
}

#[tokio::test]
async fn export_import_roundtrip_validation_and_limits_over_http() {
    let store = Arc::new(SqliteStore::open_in_memory().expect("store"));
    let app = app_from(AppState::with_sqlite_store(
        Config::default(),
        Arc::clone(&store),
    ));
    let token = bootstrap_owner_token(&app).await;
    let session_id = create_session(&app, &token, "import session").await;

    let (status, alpha) = create_memory(
        &app,
        &token,
        &json!({ "content": "alpha", "kind": "fact", "scope": "user" }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{alpha}");
    create_memory(
        &app,
        &token,
        &json!({ "content": "beta", "kind": "preference" }),
    )
    .await;
    create_memory(
        &app,
        &token,
        &json!({
            "content": "gamma",
            "kind": "note",
            "scope": "session",
            "sessionId": session_id
        }),
    )
    .await;

    // 导出：默认 limit=100，真实分页与总数。
    let (status, export) = call(&app, with_token(request("GET", EXPORT), &token)).await;
    assert_eq!(status, StatusCode::OK, "{export}");
    assert_eq!(export["data"]["format"], "chiron-memory-export");
    assert_eq!(export["data"]["version"], 1);
    assert_eq!(export["data"]["total"], 3);
    assert_eq!(export["data"]["limit"], 100);
    assert_eq!(export["data"]["offset"], 0);
    assert_eq!(export["data"]["hasMore"], false);
    assert_eq!(export["data"]["items"].as_array().expect("items").len(), 3);
    assert!(export["data"]["exportedAt"].as_i64().expect("exportedAt") > 0);
    let (_, page_one) = call(
        &app,
        with_token(
            request("GET", &format!("{EXPORT}?limit=1&offset=0")),
            &token,
        ),
    )
    .await;
    assert_eq!(page_one["data"]["total"], 3);
    assert_eq!(page_one["data"]["limit"], 1);
    assert_eq!(
        page_one["data"]["items"].as_array().expect("items").len(),
        1
    );
    assert_eq!(page_one["data"]["hasMore"], true);
    let (_, page_two) = call(
        &app,
        with_token(
            request("GET", &format!("{EXPORT}?limit=2&offset=1")),
            &token,
        ),
    )
    .await;
    assert_eq!(
        page_two["data"]["items"].as_array().expect("items").len(),
        2
    );
    assert_eq!(page_two["data"]["hasMore"], false);
    let (_, filtered) = call(
        &app,
        with_token(request("GET", &format!("{EXPORT}?kind=preference")), &token),
    )
    .await;
    assert_eq!(filtered["data"]["total"], 1);
    assert_eq!(filtered["data"]["items"][0]["content"], "beta");
    let (_, scoped) = call(
        &app,
        with_token(
            request(
                "GET",
                &format!("{EXPORT}?scope=session&session_id={session_id}"),
            ),
            &token,
        ),
    )
    .await;
    assert_eq!(scoped["data"]["total"], 1);
    assert_eq!(scoped["data"]["items"][0]["content"], "gamma");
    let (_, searched) = call(
        &app,
        with_token(request("GET", &format!("{EXPORT}?q=alpha")), &token),
    )
    .await;
    assert_eq!(searched["data"]["total"], 1);

    let long_search = "q".repeat(101);
    for (label, query) in [
        ("limit zero", "?limit=0".to_owned()),
        ("limit too large", "?limit=501".to_owned()),
        ("offset invalid", "?offset=-1".to_owned()),
        ("kind invalid", "?kind=automatic".to_owned()),
        ("scope invalid", "?scope=global".to_owned()),
        (
            "user scope with session",
            format!("?scope=user&session_id={session_id}"),
        ),
        ("blank session", "?session_id=%20%20".to_owned()),
        ("search too long", format!("?q={long_search}")),
    ] {
        let (status, body) = call(
            &app,
            with_token(request("GET", &format!("{EXPORT}{query}")), &token),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{label}: {body}");
    }

    // 导入：去重（已有记忆 + 批内先前条目）、默认 kind/scope、source=import。
    let items = json!([
        { "content": "alpha" },
        { "content": "new one", "kind": "preference", "tags": ["imported"] },
        { "content": "new two", "scope": "session", "sessionId": session_id },
        { "content": "NEW  ONE!" },
        { "content": "new three", "kind": "summary" }
    ]);
    let (status, imported) = call(
        &app,
        with_token(
            json_request("POST", IMPORT, &json!({ "items": items })),
            &token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{imported}");
    assert_eq!(imported["data"]["dryRun"], false);
    assert_eq!(imported["data"]["total"], 5);
    assert_eq!(imported["data"]["imported"], 3);
    assert_eq!(imported["data"]["wouldImport"], 3);
    assert_eq!(imported["data"]["skippedDuplicates"], 2);
    let ids = imported["data"]["ids"].as_array().expect("ids");
    assert_eq!(ids.len(), 3);
    let imported_one = ids[0].as_str().expect("id").to_owned();
    let imported_two = ids[1].as_str().expect("id").to_owned();
    let (_, one) = call(
        &app,
        with_token(
            request("GET", &format!("{MEMORIES}/{imported_one}")),
            &token,
        ),
    )
    .await;
    assert_eq!(one["data"]["content"], "new one");
    assert_eq!(one["data"]["kind"], "preference");
    assert_eq!(one["data"]["scope"], "user");
    assert_eq!(one["data"]["source"], "import");
    assert_eq!(one["data"]["tags"], json!(["imported"]));
    let (_, two) = call(
        &app,
        with_token(
            request("GET", &format!("{MEMORIES}/{imported_two}")),
            &token,
        ),
    )
    .await;
    assert_eq!(two["data"]["kind"], "note");
    assert_eq!(two["data"]["scope"], "session");
    assert_eq!(two["data"]["sessionId"], session_id.as_str());
    assert_eq!(two["data"]["source"], "import");
    let (_, list) = call(&app, with_token(request("GET", MEMORIES), &token)).await;
    assert_eq!(list["data"]["total"], 6, "{list}");

    // 重复导入 → 全部去重；dry-run → 只计数。
    let (status, repeated) = call(
        &app,
        with_token(
            json_request("POST", IMPORT, &json!({ "items": items })),
            &token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{repeated}");
    assert_eq!(repeated["data"]["imported"], 0);
    assert_eq!(repeated["data"]["skippedDuplicates"], 5);
    let (status, dry) = call(
        &app,
        with_token(
            json_request(
                "POST",
                IMPORT,
                &json!({
                    "dryRun": true,
                    "items": [
                        { "content": "preview memory" },
                        { "content": "ALPHA!" }
                    ]
                }),
            ),
            &token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{dry}");
    assert_eq!(dry["data"]["dryRun"], true);
    assert_eq!(dry["data"]["total"], 2);
    assert_eq!(dry["data"]["imported"], 0);
    assert_eq!(dry["data"]["wouldImport"], 1);
    assert_eq!(dry["data"]["skippedDuplicates"], 1);
    assert!(dry["data"]["ids"].as_array().expect("ids").is_empty());
    assert_eq!(
        call(&app, with_token(request("GET", MEMORIES), &token))
            .await
            .1["data"]["total"],
        6
    );

    // 导出后再导入导出文件本身：全部去重，证明导出条目可直接作为导入 items。
    let (_, exported) = call(
        &app,
        with_token(request("GET", &format!("{EXPORT}?limit=500")), &token),
    )
    .await;
    let exported_items = exported["data"]["items"].clone();
    let (status, roundtrip) = call(
        &app,
        with_token(
            json_request("POST", IMPORT, &json!({ "items": exported_items })),
            &token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{roundtrip}");
    assert_eq!(roundtrip["data"]["total"], 6);
    assert_eq!(roundtrip["data"]["imported"], 0);
    assert_eq!(roundtrip["data"]["skippedDuplicates"], 6);

    // 非法导入：整批 400，不留下部分写入。
    let valid = json!({ "content": "must not persist" });
    let too_many_tags: Vec<String> = (0..17).map(|index| format!("t{index}")).collect();
    for (label, body) in [
        (
            "blank content",
            json!({ "items": [valid.clone(), { "content": "   " }] }),
        ),
        (
            "oversized content",
            json!({ "items": [valid.clone(), { "content": "x".repeat(4001) }] }),
        ),
        (
            "session scope without session",
            json!({ "items": [valid.clone(), { "content": "bad", "scope": "session" }] }),
        ),
        (
            "user scope with session",
            json!({ "items": [valid.clone(), { "content": "bad", "sessionId": session_id }] }),
        ),
        (
            "too many tags",
            json!({ "items": [valid.clone(), { "content": "bad", "tags": too_many_tags }] }),
        ),
        (
            "blank tag",
            json!({ "items": [valid.clone(), { "content": "bad", "tags": ["  "] }] }),
        ),
        (
            "unknown field",
            json!({ "items": [valid, { "content": "bad", "force": true }] }),
        ),
        (
            "too many items",
            json!({ "items": (0..101).map(|i| json!({ "content": format!("bulk {i}") })).collect::<Vec<_>>() }),
        ),
        ("items missing", json!({ "dryRun": true })),
        ("items wrong type", json!({ "items": "nope" })),
        ("array body", json!([])),
    ] {
        let (status, response) = call(
            &app,
            with_token(json_request("POST", IMPORT, &body), &token),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{label}: {response}");
    }
    let (_, after_invalid) = call(
        &app,
        with_token(
            request("GET", &format!("{MEMORIES}?q=must%20not%20persist")),
            &token,
        ),
    )
    .await;
    assert_eq!(
        after_invalid["data"]["total"], 0,
        "failed imports must be atomic"
    );
    assert_eq!(
        call(&app, with_token(request("GET", MEMORIES), &token))
            .await
            .1["data"]["total"],
        6
    );

    // 未知会话 → 404，且合法条目也不写入。
    let (status, body) = call(
        &app,
        with_token(
            json_request(
                "POST",
                IMPORT,
                &json!({
                    "items": [
                        { "content": "must not persist" },
                        { "content": "bad session", "scope": "session", "sessionId": "sess_missing" }
                    ]
                }),
            ),
            &token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body["code"], ERROR_CODE_NOT_FOUND);
    assert_eq!(
        call(&app, with_token(request("GET", MEMORIES), &token))
            .await
            .1["data"]["total"],
        6
    );

    // 500 条上限：拒绝且不部分写入。
    while call(&app, with_token(request("GET", MEMORIES), &token))
        .await
        .1["data"]["total"]
        .as_u64()
        .expect("total")
        < 500
    {
        let count = call(&app, with_token(request("GET", MEMORIES), &token))
            .await
            .1["data"]["total"]
            .as_u64()
            .expect("total");
        let (status, body) = create_memory(
            &app,
            &token,
            &json!({ "content": format!("fill {count}"), "kind": "note" }),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
    }
    let (status, body) = call(
        &app,
        with_token(
            json_request(
                "POST",
                IMPORT,
                &json!({
                    "items": [
                        { "content": "over the limit one" },
                        { "content": "over the limit two" }
                    ]
                }),
            ),
            &token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    let (_, over) = call(
        &app,
        with_token(
            request("GET", &format!("{MEMORIES}?q=over%20the%20limit")),
            &token,
        ),
    )
    .await;
    assert_eq!(over["data"]["total"], 0);
    assert_eq!(
        call(&app, with_token(request("GET", MEMORIES), &token))
            .await
            .1["data"]["total"],
        500
    );
}

#[tokio::test]
async fn retention_confirmation_scopes_and_delete_over_http() {
    let dir = temp_dir("retention");
    let path = dir.join("chiron.db");
    let store = Arc::new(SqliteStore::open(&path).expect("open store"));
    let state = AppState::with_sqlite_store(Config::default(), Arc::clone(&store));
    state
        .auth_store()
        .create_user(NewUser::with_password("alice@example.com", PASSWORD))
        .expect("alice");
    state
        .auth_store()
        .create_user(NewUser::with_password("bob@example.com", PASSWORD))
        .expect("bob");
    let app = app_from(state);
    let alice = login_token(&app, "alice@example.com").await;
    let bob = login_token(&app, "bob@example.com").await;

    let session_id = create_session(&app, &alice, "retention session").await;
    let (_, old_user) = create_memory(
        &app,
        &alice,
        &json!({ "content": "old user memory", "kind": "note" }),
    )
    .await;
    let old_user_id = memory_id(&old_user);
    let (_, fresh_user) = create_memory(
        &app,
        &alice,
        &json!({ "content": "fresh user memory", "kind": "note" }),
    )
    .await;
    let fresh_user_id = memory_id(&fresh_user);
    let (_, old_session) = create_memory(
        &app,
        &alice,
        &json!({
            "content": "old session memory",
            "kind": "note",
            "scope": "session",
            "sessionId": session_id
        }),
    )
    .await;
    let old_session_id = memory_id(&old_session);
    let (_, fresh_session) = create_memory(
        &app,
        &alice,
        &json!({
            "content": "fresh session memory",
            "kind": "note",
            "scope": "session",
            "sessionId": session_id
        }),
    )
    .await;
    let fresh_session_id = memory_id(&fresh_session);
    let (_, bob_memory) = create_memory(
        &app,
        &bob,
        &json!({ "content": "bob memory", "kind": "note" }),
    )
    .await;
    let bob_memory_id = memory_id(&bob_memory);

    // 把 alice 的两条旧记忆改为 1970 年的时间戳，bob 的也改成旧时间戳用于隔离验证。
    {
        let conn = rusqlite::Connection::open(&path).expect("direct sqlite");
        for id in [&old_user_id, &old_session_id, &bob_memory_id] {
            conn.execute(
                "UPDATE memories SET created_at = 1, updated_at = 1 WHERE id = ?1",
                [id],
            )
            .expect("age memory");
        }
    }
    let cutoff = chiron_store::now_ms() - 1_000;

    // 显式确认：缺失 / false / 非法值 / 畸形字段都是 400。
    for (label, body) in [
        ("missing confirm", json!({})),
        ("confirm false", json!({ "confirm": false })),
        ("confirm wrong type", json!({ "confirm": "true" })),
        ("unknown field", json!({ "confirm": true, "user": "bob" })),
        ("olderThan zero", json!({ "confirm": true, "olderThan": 0 })),
        (
            "olderThan future",
            json!({ "confirm": true, "olderThan": chiron_store::now_ms() + 60_000 }),
        ),
        (
            "user scope with session",
            json!({ "confirm": true, "scope": "user", "sessionId": session_id }),
        ),
        (
            "blank session",
            json!({ "confirm": true, "sessionId": "   " }),
        ),
        (
            "unknown scope",
            json!({ "confirm": true, "scope": "global" }),
        ),
        (
            "unknown kind",
            json!({ "confirm": true, "kind": "automatic" }),
        ),
    ] {
        let (status, response) = call(
            &app,
            with_token(json_request("POST", RETENTION, &body), &alice),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{label}: {response}");
    }
    assert_eq!(
        call(&app, with_token(request("GET", MEMORIES), &alice))
            .await
            .1["data"]["total"],
        4,
        "failed retention requests must not delete anything"
    );

    // dry-run：计数正确、不删除；olderThan 与 older_than 均可。
    for body in [
        json!({ "confirm": true, "olderThan": cutoff, "dryRun": true }),
        json!({ "confirm": true, "older_than": cutoff, "dry_run": true }),
    ] {
        let (status, preview) = call(
            &app,
            with_token(json_request("POST", RETENTION, &body), &alice),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{preview}");
        assert_eq!(preview["data"]["dryRun"], true);
        assert_eq!(preview["data"]["memories"], 2);
        assert!(
            preview["data"]["candidates"].as_u64().is_some(),
            "candidates must be a non-negative integer"
        );
    }
    assert_eq!(
        call(&app, with_token(request("GET", MEMORIES), &alice))
            .await
            .1["data"]["total"],
        4
    );

    // 真正清理：只删 alice 的两条旧记忆，bob 的旧记忆保留。
    let (status, applied) = call(
        &app,
        with_token(
            json_request(
                "POST",
                RETENTION,
                &json!({ "confirm": true, "olderThan": cutoff }),
            ),
            &alice,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{applied}");
    assert_eq!(applied["data"]["memories"], 2);
    let (_, remaining) = call(&app, with_token(request("GET", MEMORIES), &alice)).await;
    assert_eq!(remaining["data"]["total"], 2, "{remaining}");
    let contents = memory_contents(&remaining);
    assert!(contents.contains(&"fresh user memory".to_owned()));
    assert!(contents.contains(&"fresh session memory".to_owned()));
    for id in [&old_user_id, &old_session_id] {
        assert_eq!(
            call(
                &app,
                with_token(request("GET", &format!("{MEMORIES}/{id}")), &alice)
            )
            .await
            .0,
            StatusCode::NOT_FOUND
        );
    }
    assert_eq!(
        call(&app, with_token(request("GET", MEMORIES), &bob))
            .await
            .1["data"]["total"],
        1,
        "another user's old memory must survive"
    );

    // 既有 purge 端点也支持 olderThan（复用同一清理实现）。
    {
        let conn = rusqlite::Connection::open(&path).expect("direct sqlite");
        conn.execute(
            "UPDATE memories SET created_at = 1, updated_at = 1 WHERE id = ?1",
            [&fresh_user_id],
        )
        .expect("age fresh user memory");
    }
    let (status, purged) = call(
        &app,
        with_token(
            json_request(
                "POST",
                &format!("{MEMORIES}/purge"),
                &json!({ "confirm": true, "olderThan": cutoff }),
            ),
            &alice,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{purged}");
    assert_eq!(purged["data"]["deleted"], 1, "{purged}");
    assert_eq!(
        call(&app, with_token(request("GET", MEMORIES), &alice))
            .await
            .1["data"]["total"],
        1
    );
    // 让剩下的会话级记忆变旧，验证 DELETE 的 scope + older_than 过滤。
    {
        let conn = rusqlite::Connection::open(&path).expect("direct sqlite");
        conn.execute(
            "UPDATE memories SET created_at = 1, updated_at = 1 WHERE id = ?1",
            [&fresh_session_id],
        )
        .expect("age fresh session memory");
    }

    // DELETE /v1/memories：缺少 / 错误 confirm 一律 400；confirm=true 才清理。
    for query in [
        "",
        "?confirm=false",
        "?confirm=yes",
        "?confirm=true&older_than=not-a-number",
        "?confirm=true&older_than=0",
        "?confirm=true&kind=automatic",
        "?confirm=true&scope=global",
        "?confirm=true&scope=user&session_id=sess_x",
        "?confirm=true&dry_run=maybe",
    ] {
        let (status, body) = call(
            &app,
            with_token(request("DELETE", &format!("{MEMORIES}{query}")), &alice),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{query}: {body}");
    }
    let (status, preview) = call(
        &app,
        with_token(
            request(
                "DELETE",
                &format!("{MEMORIES}?confirm=true&scope=session&older_than={cutoff}&dry_run=true"),
            ),
            &alice,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{preview}");
    assert_eq!(preview["data"]["dryRun"], true);
    assert_eq!(preview["data"]["memories"], 1, "{preview}");
    assert_eq!(
        call(&app, with_token(request("GET", MEMORIES), &alice))
            .await
            .1["data"]["total"],
        1
    );
    let (status, deleted) = call(
        &app,
        with_token(
            request(
                "DELETE",
                &format!("{MEMORIES}?confirm=true&scope=session&older_than={cutoff}"),
            ),
            &alice,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{deleted}");
    assert_eq!(deleted["data"]["dryRun"], false);
    assert_eq!(deleted["data"]["memories"], 1, "{deleted}");
    assert_eq!(
        call(&app, with_token(request("GET", MEMORIES), &alice))
            .await
            .1["data"]["total"],
        0
    );

    // bob 的 DELETE 不带过滤只清自己的记忆；alice 的数据不受影响。
    let (_, alice_keep) = create_memory(
        &app,
        &alice,
        &json!({ "content": "alice keep on bob delete", "kind": "note" }),
    )
    .await;
    let alice_keep_id = memory_id(&alice_keep);
    let (status, bob_deleted) = call(
        &app,
        with_token(request("DELETE", &format!("{MEMORIES}?confirm=true")), &bob),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{bob_deleted}");
    assert_eq!(bob_deleted["data"]["memories"], 1, "{bob_deleted}");
    assert_eq!(
        call(&app, with_token(request("GET", MEMORIES), &bob))
            .await
            .1["data"]["total"],
        0
    );
    assert_eq!(
        call(
            &app,
            with_token(
                request("GET", &format!("{MEMORIES}/{alice_keep_id}")),
                &alice
            )
        )
        .await
        .0,
        StatusCode::OK
    );
    let (status, bob_retention) = call(
        &app,
        with_token(
            json_request("POST", RETENTION, &json!({ "confirm": true })),
            &bob,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{bob_retention}");
    assert_eq!(
        call(
            &app,
            with_token(
                request("GET", &format!("{MEMORIES}/{alice_keep_id}")),
                &alice
            )
        )
        .await
        .0,
        StatusCode::OK
    );
    let (_, alice_sources) = call(
        &app,
        with_token(
            request("GET", &format!("{MEMORIES}/{alice_keep_id}/sources")),
            &alice,
        ),
    )
    .await;
    assert_eq!(
        alice_sources["data"]["total"], 0,
        "manual memory has no source rows"
    );

    // 过期候选清扫：保留策略同时删除过期待审核候选及其来源快照。
    let sweep_session = create_session(&app, &alice, "candidate sweep").await;
    send_message(
        &app,
        &alice,
        &sweep_session,
        "记住：candidate that will expire",
    )
    .await;
    let (status, extracted) = extract(&app, &alice, &json!({ "sessionId": sweep_session })).await;
    assert_eq!(status, StatusCode::OK, "{extracted}");
    let candidate = candidate_id(&extracted, "candidate that will expire");
    {
        let conn = rusqlite::Connection::open(&path).expect("direct sqlite");
        conn.execute(
            "UPDATE memory_candidates SET created_at = 1, expires_at = 2 WHERE id = ?1",
            [&candidate],
        )
        .expect("expire candidate");
    }
    let (status, preview) = call(
        &app,
        with_token(
            json_request(
                "POST",
                RETENTION,
                &json!({ "confirm": true, "dryRun": true }),
            ),
            &alice,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{preview}");
    assert_eq!(preview["data"]["candidates"], 1, "{preview}");
    assert_eq!(preview["data"]["sources"], 1, "{preview}");
    assert_eq!(
        preview["data"]["memories"], 1,
        "only the fresh alice memory matches"
    );
    let (_, sweep_preview) = call(&app, with_token(request("GET", CANDIDATES), &alice)).await;
    assert_eq!(
        sweep_preview["data"]["total"], 1,
        "dry-run keeps the candidate"
    );
    let (status, swept) = call(
        &app,
        with_token(
            json_request("POST", RETENTION, &json!({ "confirm": true })),
            &alice,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{swept}");
    assert_eq!(swept["data"]["candidates"], 1, "{swept}");
    assert_eq!(swept["data"]["sources"], 1, "{swept}");
    assert_eq!(swept["data"]["memories"], 1, "{swept}");
    assert_eq!(
        call(&app, with_token(request("GET", CANDIDATES), &alice))
            .await
            .1["data"]["total"],
        0
    );
    assert_eq!(
        call(&app, with_token(request("GET", MEMORIES), &alice))
            .await
            .1["data"]["total"],
        0
    );
}

#[tokio::test]
async fn cross_user_cross_tenant_isolation_and_readonly_rbac() {
    let dir = temp_dir("isolation");
    let path = dir.join("chiron.db");
    let store = Arc::new(SqliteStore::open(&path).expect("open store"));
    let state = AppState::with_sqlite_store(Config::default(), Arc::clone(&store));
    for email in ["alice@example.com", "bob@example.com", "carol@example.com"] {
        state
            .auth_store()
            .create_user(NewUser::with_password(email, PASSWORD))
            .expect("create user");
    }
    state
        .auth_store()
        .create_user(readonly("reader@example.com"))
        .expect("create readonly");
    // carol 属于租户 2（登录时 AuthStore 按库里的 tenant_id 生成 AuthUser）。
    {
        let conn = rusqlite::Connection::open(&path).expect("direct sqlite");
        conn.execute(
            "UPDATE users SET tenant_id = 2 WHERE email = 'carol@example.com'",
            [],
        )
        .expect("move carol to tenant 2");
    }
    let app = app_from(state);
    let alice = login_token(&app, "alice@example.com").await;
    let bob = login_token(&app, "bob@example.com").await;
    let carol = login_token(&app, "carol@example.com").await;
    let reader = login_token(&app, "reader@example.com").await;

    let session_id = create_session(&app, &alice, "alice private session").await;
    send_message(&app, &alice, &session_id, "记住：alice private fact").await;
    let (status, extracted) = extract(&app, &alice, &json!({ "sessionId": session_id })).await;
    assert_eq!(status, StatusCode::OK, "{extracted}");
    let candidate = candidate_id(&extracted, "alice private fact");
    let (status, accepted) = call(
        &app,
        with_token(
            request("POST", &format!("{CANDIDATES}/{candidate}/accept")),
            &alice,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{accepted}");
    let alice_memory = accepted["data"]["memory"]["id"]
        .as_str()
        .expect("memory id")
        .to_owned();

    // bob 与 carol（不同租户）既看不到 alice 的数据，也不能通过 id / 会话操纵它。
    for (label, token, expected_extract) in [
        ("bob", &bob, StatusCode::NOT_FOUND),
        ("carol(tenant 2)", &carol, StatusCode::NOT_FOUND),
    ] {
        let (status, body) = call(&app, with_token(request("GET", CANDIDATES), token)).await;
        assert_eq!(status, StatusCode::OK, "{label} candidates: {body}");
        assert_eq!(body["data"]["total"], 0, "{label}: {body}");
        let (status, body) = call(
            &app,
            with_token(
                request("GET", &format!("{CANDIDATES}?status=accepted")),
                token,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{label}: {body}");
        assert_eq!(body["data"]["total"], 0, "{label}: {body}");
        let (status, body) = call(
            &app,
            with_token(request("GET", &format!("{MEMORIES}/{alice_memory}")), token),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{label} memory: {body}");
        let (status, body) = call(
            &app,
            with_token(
                request("GET", &format!("{MEMORIES}/{alice_memory}/sources")),
                token,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{label} sources: {body}");
        let (status, body) = call(&app, with_token(request("GET", EXPORT), token)).await;
        assert_eq!(status, StatusCode::OK, "{label} export: {body}");
        assert_eq!(body["data"]["total"], 0, "{label}: {body}");
        assert!(body["data"]["items"].as_array().expect("items").is_empty());
        let (status, body) = extraction_attempt(&app, token, &session_id, expected_extract).await;
        assert_eq!(status, expected_extract, "{label} extract: {body}");
        assert!(!body.to_string().contains("alice private"));
        let (status, body) = call(
            &app,
            with_token(
                request("POST", &format!("{CANDIDATES}/{candidate}/accept")),
                token,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{label} accept: {body}");
        assert!(!body.to_string().contains("alice private"));
        let (status, body) = call(
            &app,
            with_token(
                json_request(
                    "POST",
                    &format!("{CANDIDATES}/{candidate}/reject"),
                    &json!({ "reason": "stolen" }),
                ),
                token,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{label} reject: {body}");
        assert!(!body.to_string().contains("alice private"));
        let (status, body) = call(
            &app,
            with_token(
                json_request(
                    "POST",
                    IMPORT,
                    &json!({
                        "items": [
                            { "content": "must not write", "scope": "session", "sessionId": session_id }
                        ]
                    }),
                ),
                token,
            ),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::NOT_FOUND,
            "{label} import foreign session: {body}"
        );
        let (status, body) = call(
            &app,
            with_token(json_request("POST", CONSOLIDATE, &json!({})), token),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{label} consolidate: {body}");
        assert_eq!(body["data"]["merged"], 0, "{label}: {body}");
        let (status, body) = call(
            &app,
            with_token(
                request("DELETE", &format!("{MEMORIES}?confirm=true")),
                token,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{label} delete: {body}");
        let (status, body) = call(
            &app,
            with_token(
                json_request("POST", RETENTION, &json!({ "confirm": true })),
                token,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{label} retention: {body}");
    }
    // 上述所有尝试之后，alice 的候选、记忆与来源仍完整。
    let (_, alice_list) = call(&app, with_token(request("GET", MEMORIES), &alice)).await;
    assert_eq!(alice_list["data"]["total"], 1, "{alice_list}");
    let (_, alice_candidates) = call(
        &app,
        with_token(
            request("GET", &format!("{CANDIDATES}?status=accepted")),
            &alice,
        ),
    )
    .await;
    assert_eq!(alice_candidates["data"]["total"], 1, "{alice_candidates}");
    let (status, alice_sources) = call(
        &app,
        with_token(
            request("GET", &format!("{MEMORIES}/{alice_memory}/sources")),
            &alice,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{alice_sources}");
    assert_eq!(alice_sources["data"]["total"], 1, "{alice_sources}");
    // 尝试写入 must not write 的导入全部失败。
    let (_, must_not) = call(
        &app,
        with_token(
            request("GET", &format!("{MEMORIES}?q=must%20not%20write")),
            &alice,
        ),
    )
    .await;
    assert_eq!(must_not["data"]["total"], 0);

    // readonly：可读（chat:read）但不可写（chat:write）→ 403；读取返回空而不是别人的数据。
    let (status, body) = call(&app, with_token(request("GET", CANDIDATES), &reader)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["total"], 0);
    let (status, body) = call(&app, with_token(request("GET", EXPORT), &reader)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["total"], 0);
    assert_eq!(
        call(
            &app,
            with_token(
                request("GET", &format!("{MEMORIES}/{alice_memory}/sources")),
                &reader
            )
        )
        .await
        .0,
        StatusCode::NOT_FOUND
    );
    for (label, req) in [
        ("extract", json_request("POST", EXTRACT, &json!({}))),
        (
            "accept",
            request("POST", &format!("{CANDIDATES}/{candidate}/accept")),
        ),
        (
            "reject",
            json_request(
                "POST",
                &format!("{CANDIDATES}/{candidate}/reject"),
                &json!({}),
            ),
        ),
        ("consolidate", json_request("POST", CONSOLIDATE, &json!({}))),
        (
            "import",
            json_request("POST", IMPORT, &json!({ "items": [] })),
        ),
        (
            "retention",
            json_request("POST", RETENTION, &json!({ "confirm": true })),
        ),
        (
            "delete retention",
            request("DELETE", &format!("{MEMORIES}?confirm=true")),
        ),
    ] {
        let (status, body) = call(&app, with_token(req, &reader)).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{label}: {body}");
        assert_eq!(body["code"], ERROR_CODE_FORBIDDEN, "{label}: {body}");
    }
    // alice 的数据仍未被 readonly 的失败写入影响。
    assert_eq!(
        call(&app, with_token(request("GET", MEMORIES), &alice))
            .await
            .1["data"]["total"],
        1
    );

    // 未知 id 的跨用户请求返回 404（不泄漏存在性）。
    for (label, req, token) in [
        (
            "bob accept known candidate",
            request("POST", &format!("{CANDIDATES}/{candidate}/accept")),
            &bob,
        ),
        (
            "bob sources",
            request("GET", &format!("{MEMORIES}/{alice_memory}/sources")),
            &bob,
        ),
    ] {
        let (status, body) = call(&app, with_token(req, token)).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{label}: {body}");
        assert_eq!(body["code"], ERROR_CODE_NOT_FOUND, "{label}: {body}");
    }
}

/// 用指定令牌尝试从某个会话抽取；未授权者应得到 404（会话不存在或不属于其作用域）。
async fn extraction_attempt(
    app: &Router,
    token: &str,
    session_id: &str,
    expected: StatusCode,
) -> (StatusCode, Value) {
    let (status, body) = extract(app, token, &json!({ "sessionId": session_id })).await;
    assert_eq!(status, expected, "extract: {body}");
    (status, body)
}

#[tokio::test]
async fn validation_errors_do_not_leak_content_and_missing_store_fails_closed() {
    let store = Arc::new(SqliteStore::open_in_memory().expect("store"));
    let app = app_from(AppState::with_sqlite_store(
        Config::default(),
        Arc::clone(&store),
    ));
    let token = bootstrap_owner_token(&app).await;
    let session_id = create_session(&app, &token, "validation").await;
    let secret = "SUPER-SECRET-MEMORY-CONTENT-42";
    send_message(&app, &token, &session_id, &format!("记住：{secret}")).await;
    let (status, extracted) = extract(&app, &token, &json!({ "sessionId": session_id })).await;
    assert_eq!(status, StatusCode::OK, "{extracted}");
    let candidate = candidate_id(&extracted, secret);
    let (_, accepted) = call(
        &app,
        with_token(
            request("POST", &format!("{CANDIDATES}/{candidate}/accept")),
            &token,
        ),
    )
    .await;
    let memory = accepted["data"]["memory"]["id"]
        .as_str()
        .expect("memory id")
        .to_owned();

    // 抽取请求体的畸形 / 越界输入 → 400，错误体不携带内容或 sqlite 细节。
    for (label, req) in [
        (
            "limit zero",
            json_request("POST", EXTRACT, &json!({ "limit": 0 })),
        ),
        (
            "limit too large",
            json_request("POST", EXTRACT, &json!({ "limit": 101 })),
        ),
        (
            "blank session",
            json_request("POST", EXTRACT, &json!({ "sessionId": "   " })),
        ),
        (
            "long session",
            json_request("POST", EXTRACT, &json!({ "sessionId": "s".repeat(201) })),
        ),
        (
            "unknown scope",
            json_request("POST", EXTRACT, &json!({ "scope": "global" })),
        ),
        (
            "wrong dryRun type",
            json_request("POST", EXTRACT, &json!({ "dryRun": "yes" })),
        ),
        (
            "unknown field",
            json_request("POST", EXTRACT, &json!({ "force": true })),
        ),
        ("array body", json_request("POST", EXTRACT, &json!([]))),
        ("malformed json", raw_request("POST", EXTRACT, "{not json")),
        (
            "reject long reason",
            json_request(
                "POST",
                &format!("{CANDIDATES}/{candidate}/reject"),
                &json!({ "reason": "r".repeat(241) }),
            ),
        ),
        (
            "reject unknown field",
            json_request(
                "POST",
                &format!("{CANDIDATES}/{candidate}/reject"),
                &json!({ "reason": "x", "force": true }),
            ),
        ),
        (
            "reject array body",
            json_request(
                "POST",
                &format!("{CANDIDATES}/{candidate}/reject"),
                &json!([]),
            ),
        ),
    ] {
        let (status, body) = call(&app, with_token(req, &token)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{label}: {body}");
        assert!(!body.to_string().contains(secret), "{label}: {body}");
        assert!(!body.to_string().contains("sqlite"), "{label}: {body}");
    }
    for (label, req) in [
        (
            "unknown accept",
            request("POST", &format!("{CANDIDATES}/cand_missing/accept")),
        ),
        (
            "blank accept",
            request("POST", &format!("{CANDIDATES}/%20%20/accept")),
        ),
        (
            "unknown reject",
            request("POST", &format!("{CANDIDATES}/cand_missing/reject")),
        ),
        (
            "unknown memory sources",
            request("GET", &format!("{MEMORIES}/mem_missing/sources")),
        ),
        (
            "blank memory sources",
            request("GET", &format!("{MEMORIES}/%20/sources")),
        ),
    ] {
        let (status, body) = call(&app, with_token(req, &token)).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{label}: {body}");
        assert!(!body.to_string().contains(secret), "{label}: {body}");
    }
    // 失败的拒绝 / 抽取没有破坏已有的候选与记忆。
    let (_, candidates) = call(
        &app,
        with_token(
            request("GET", &format!("{CANDIDATES}?status=accepted")),
            &token,
        ),
    )
    .await;
    assert_eq!(candidates["data"]["total"], 1);
    let (status, memory_view) = call(
        &app,
        with_token(request("GET", &format!("{MEMORIES}/{memory}")), &token),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{memory_view}");
    assert_eq!(memory_view["data"]["content"], secret);
    let (_, sources) = call(
        &app,
        with_token(
            request("GET", &format!("{MEMORIES}/{memory}/sources")),
            &token,
        ),
    )
    .await;
    assert_eq!(sources["data"]["total"], 1);

    // 默认内存状态没有注入记忆存储：所有新端点 500 且不泄漏内部细节。
    let app = app_from(AppState::new(Config::default()));
    let token = bootstrap_owner_token(&app).await;
    for (label, req) in [
        ("extract", json_request("POST", EXTRACT, &json!({}))),
        ("candidates", request("GET", CANDIDATES)),
        (
            "accept",
            request("POST", &format!("{CANDIDATES}/cand_x/accept")),
        ),
        (
            "reject",
            json_request("POST", &format!("{CANDIDATES}/cand_x/reject"), &json!({})),
        ),
        ("consolidate", json_request("POST", CONSOLIDATE, &json!({}))),
        ("export", request("GET", EXPORT)),
        (
            "import",
            json_request("POST", IMPORT, &json!({ "items": [] })),
        ),
        (
            "retention",
            json_request("POST", RETENTION, &json!({ "confirm": true })),
        ),
        (
            "delete retention",
            request("DELETE", &format!("{MEMORIES}?confirm=true")),
        ),
        (
            "sources",
            request("GET", &format!("{MEMORIES}/mem_x/sources")),
        ),
    ] {
        let (status, body) = call(&app, with_token(req, &token)).await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{label}: {body}");
        assert_eq!(body["code"], ERROR_CODE_INTERNAL, "{label}: {body}");
        assert!(!body.to_string().contains("sqlite"), "{label}: {body}");
        assert!(!body.to_string().contains(secret), "{label}: {body}");
    }
}
