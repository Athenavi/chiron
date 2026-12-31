//! Knowledge ingestion / chunk-search HTTP integration tests over the real router + SQLite store.
//!
//! Covers bearer auth, `chat:read` / `chat:write` RBAC, real chunk persistence and offsets,
//! ingest job visibility / retry state, 415 for PDF / Office binary payloads (no parser
//! dependency, never faked), chunk-level keyword / FTS5-or-LIKE fallback / hybrid search,
//! legacy document search compatibility, validation errors, per-user and per-tenant 404
//! isolation, and fail-closed behavior without a knowledge store.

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
use chiron_gateway::knowledge_ingest::{
    ERROR_CODE_UNSUPPORTED_MEDIA_TYPE, ERROR_MESSAGE_UNSUPPORTED_MEDIA_TYPE,
};
use chiron_gateway::router::router;
use chiron_store::SqliteStore;
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;

const LOOPBACK_PEER: &str = "127.0.0.1:50000";
const PASSWORD: &str = "knowledge-ingest-test-password";

fn temp_dir(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or(0);
    let dir = std::env::temp_dir().join(format!(
        "chiron-gateway-knowledge-ingest-{label}-{}-{nanos}",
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

fn ingest_uri(doc_id: &str) -> String {
    format!("{DEFAULT_KNOWLEDGE_PATH}/documents/{doc_id}/ingest")
}

fn chunks_uri(doc_id: &str) -> String {
    format!("{DEFAULT_KNOWLEDGE_PATH}/documents/{doc_id}/chunks")
}

fn search_uri() -> String {
    format!("{DEFAULT_KNOWLEDGE_PATH}/search")
}

fn long_document() -> String {
    let mut content = String::from("# Retrieval handbook\n\n");
    for section in 0..6 {
        content.push_str(&format!(
            "## Section {section}\n\nalpha beta gamma section {section}. 知识库检索系统用于真实分块与检索。\n\
             The quick brown fox jumps over the lazy dog while machine learning evolves. \
             This paragraph repeats enough words to cross one chunk boundary cleanly. \
             Extra filler sentences keep the document realistic and long enough. {} \
             \n\n",
            "lorem ipsum dolor sit amet ".repeat(8)
        ));
    }
    content.push_str("## Final section\n\nfinal unique-token 知识库 appears here.\n");
    content
}

#[tokio::test]
async fn ingest_chunks_jobs_and_three_search_modes_over_http() {
    let dir = temp_dir("flow");
    let path = dir.join("chiron.db");
    let store = Arc::new(SqliteStore::open(&path).expect("open store"));
    let state = AppState::with_sqlite_store(Config::default(), Arc::clone(&store));
    let app = app_from(state);

    // Every new route requires a bearer token.
    for (method, uri, body_opt) in [
        (
            "POST",
            ingest_uri("doc_x"),
            Some(json!({ "content": "text", "format": "text" })),
        ),
        ("GET", ingest_uri("doc_x"), None),
        ("GET", chunks_uri("doc_x"), None),
        (
            "GET",
            format!("{DEFAULT_KNOWLEDGE_PATH}/ingest-jobs/job_x"),
            None,
        ),
        ("POST", search_uri(), Some(json!({ "query": "alpha" }))),
        ("GET", format!("{}?q=alpha&mode=chunk", search_uri()), None),
    ] {
        let req = match body_opt {
            Some(body) => json_request(method, &uri, &body),
            None => request(method, &uri),
        };
        let (status, body) = call(&app, req).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{method} {uri}: {body}");
        assert_error(&body, ERROR_CODE_UNAUTHORIZED);
    }

    let token = bootstrap_owner_token(&app).await;
    let (status, body) = create_base(&app, &token, &json!({ "name": "Handbook" })).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let kb_id = body["data"]["id"].as_str().expect("kb id").to_owned();
    let content = long_document();
    let (status, body) = create_doc(
        &app,
        &token,
        &kb_id,
        &json!({ "title": "Retrieval handbook", "content": content, "format": "markdown" }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let doc_id = body["data"]["id"].as_str().expect("doc id").to_owned();

    // Before ingestion there are no chunks and no job: no fabricated results.
    let (status, body) = call(
        &app,
        with_token(request("GET", &chunks_uri(&doc_id)), &token),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["total"], 0);
    assert_eq!(body["data"]["items"], json!([]));
    let (status, body) = call(
        &app,
        with_token(request("GET", &ingest_uri(&doc_id)), &token),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_error(&body, ERROR_CODE_NOT_FOUND);

    // Trigger ingestion with a truly empty body (no upload): chunks the stored document.
    let (status, body) = call(
        &app,
        with_token(request("POST", &ingest_uri(&doc_id)), &token),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let job = &body["data"];
    assert_eq!(job["status"], "succeeded", "{body}");
    assert_eq!(job["progress"], 100, "{body}");
    assert_eq!(job["documentId"], doc_id.as_str(), "{body}");
    assert_eq!(job["kbId"], kb_id.as_str(), "{body}");
    let total_chunks = job["totalChunks"].as_u64().expect("totalChunks");
    assert!(total_chunks > 1, "{body}");
    assert_eq!(job["processedChunks"].as_u64(), Some(total_chunks));
    assert!(job["error"].is_null(), "{body}");
    assert!(job["startedAt"].is_number(), "{body}");
    assert!(job["finishedAt"].is_number(), "{body}");
    let job_id = job["id"].as_str().expect("job id").to_owned();
    assert!(job_id.starts_with("job_"), "{job_id}");

    // Latest job and by-id job endpoints return the same real, persisted task.
    let (status, body) = call(
        &app,
        with_token(request("GET", &ingest_uri(&doc_id)), &token),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["id"], job_id.as_str());
    assert_eq!(body["data"]["status"], "succeeded");
    let job_uri = format!("{DEFAULT_KNOWLEDGE_PATH}/ingest-jobs/{job_id}");
    let (status, body) = call(&app, with_token(request("GET", &job_uri), &token)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["id"], job_id.as_str());
    // Unknown job ids are a generic 404.
    let (status, body) = call(
        &app,
        with_token(
            request(
                "GET",
                &format!("{DEFAULT_KNOWLEDGE_PATH}/ingest-jobs/job_missing"),
            ),
            &token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_error(&body, ERROR_CODE_NOT_FOUND);

    // Chunks are real slices with real offsets; pagination follows chunk_index order.
    let (status, body) = call(
        &app,
        with_token(
            request("GET", &format!("{}?limit=2", chunks_uri(&doc_id))),
            &token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["total"].as_u64(), Some(total_chunks));
    assert_eq!(body["data"]["limit"], 2);
    let first_page = body["data"]["items"].as_array().expect("items").clone();
    assert_eq!(first_page.len(), 2);
    assert_eq!(first_page[0]["chunkIndex"], 0);
    assert_eq!(first_page[0]["documentId"], doc_id.as_str());
    assert_eq!(first_page[0]["kbId"], kb_id.as_str());
    assert_eq!(first_page[0]["charOffset"], 0);
    assert_eq!(first_page[0]["byteOffset"], 0);
    assert_eq!(first_page[0]["heading"], "Retrieval handbook");
    let first_chunk_content = first_page[0]["content"]
        .as_str()
        .expect("content")
        .to_owned();
    assert!(first_chunk_content.contains("alpha"));
    assert_eq!(
        first_chunk_content.chars().count() as u64,
        first_page[0]["charCount"].as_u64().expect("charCount")
    );
    assert_eq!(
        first_chunk_content.len() as u64,
        first_page[0]["byteCount"].as_u64().expect("byteCount")
    );
    for (label, suffix) in [
        ("limit=0", "limit=0"),
        ("limit=101", "limit=101"),
        ("offset=abc", "offset=abc"),
    ] {
        let (status, body) = call(
            &app,
            with_token(
                request("GET", &format!("{}?{suffix}", chunks_uri(&doc_id))),
                &token,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{label}: {body}");
        assert_error(&body, ERROR_CODE_BAD_REQUEST);
    }
    // Fetch every chunk once to verify that search hits point at real chunk offsets.
    let (status, body) = call(
        &app,
        with_token(
            request("GET", &format!("{}?limit=100", chunks_uri(&doc_id))),
            &token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let all_chunks = body["data"]["items"].as_array().expect("items").clone();
    assert_eq!(all_chunks.len() as u64, total_chunks);
    for pair in all_chunks.windows(2) {
        let previous = &pair[0];
        let next = &pair[1];
        assert_eq!(
            next["chunkIndex"].as_u64().unwrap(),
            previous["chunkIndex"].as_u64().unwrap() + 1
        );
        assert!(next["charOffset"].as_u64().unwrap() > previous["charOffset"].as_u64().unwrap());
        assert!(
            next["charOffset"].as_u64().unwrap()
                < previous["charOffset"].as_u64().unwrap()
                    + previous["charCount"].as_u64().unwrap(),
            "adjacent chunks must overlap"
        );
        // 字符偏移 + 原文切片能精确还原 chunk 内容
        let restored: String = content
            .chars()
            .skip(next["charOffset"].as_u64().unwrap() as usize)
            .take(next["charCount"].as_u64().unwrap() as usize)
            .collect();
        assert_eq!(restored, next["content"].as_str().unwrap().to_owned());
    }

    // POST /search, keyword mode: LIKE-backed real chunk hits with offsets / score / rank.
    let (status, body) = call(
        &app,
        with_token(
            json_request(
                "POST",
                &search_uri(),
                &json!({ "query": "alpha", "mode": "keyword", "kb_id": kb_id, "doc_id": doc_id, "limit": 5 }),
            ),
            &token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let page = &body["data"];
    assert_eq!(page["mode"], "keyword", "{body}");
    assert_eq!(page["backend"], "like", "{body}");
    assert_eq!(page["query"], "alpha", "{body}");
    assert_eq!(page["limit"], 5, "{body}");
    assert_eq!(page["offset"], 0, "{body}");
    let hits = page["items"].as_array().expect("hits");
    assert!(!hits.is_empty(), "{body}");
    assert!(page["total"].as_u64().unwrap() >= hits.len() as u64);
    let first_hit = &hits[0];
    assert_eq!(first_hit["documentId"], doc_id.as_str());
    assert_eq!(first_hit["title"], "Retrieval handbook");
    assert_eq!(first_hit["rank"], 1);
    assert!(first_hit["score"].as_f64().expect("score") > 0.0);
    assert!(
        first_hit["snippet"]
            .as_str()
            .expect("snippet")
            .to_ascii_lowercase()
            .contains("alpha")
    );
    let hit_chunk_index = first_hit["chunkIndex"].as_u64().expect("chunkIndex");
    let hit_char_offset = first_hit["charOffset"].as_u64().expect("charOffset");
    let matching_chunk = all_chunks
        .iter()
        .find(|chunk| chunk["chunkIndex"].as_u64() == Some(hit_chunk_index))
        .expect("hit must reference a persisted chunk");
    assert_eq!(matching_chunk["charOffset"].as_u64(), Some(hit_char_offset));
    assert_eq!(
        matching_chunk["byteOffset"].as_u64(),
        first_hit["byteOffset"].as_u64()
    );
    assert!(
        first_hit["chunkId"]
            .as_str()
            .expect("chunk id")
            .starts_with("chk_")
    );

    // GET /search with mode=chunk: real FTS5 when available, honest LIKE fallback otherwise.
    let (status, body) = call(
        &app,
        with_token(
            request(
                "GET",
                &format!("{}?q=alpha&mode=chunk&kb_id={kb_id}&limit=3", search_uri()),
            ),
            &token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["mode"], "chunk");
    let chunk_backend = body["data"]["backend"].as_str().expect("backend");
    assert!(
        chunk_backend == "fts5" || chunk_backend == "like",
        "chunk mode must use FTS5 or fall back to LIKE, got {chunk_backend}"
    );
    assert!(body["data"]["total"].as_u64().unwrap() >= 1);
    assert!(body["data"]["items"][0]["chunkIndex"].is_number());

    // POST /search without mode defaults to hybrid.
    let (status, body) = call(
        &app,
        with_token(
            json_request(
                "POST",
                &search_uri(),
                &json!({ "query": "machine learning" }),
            ),
            &token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["mode"], "hybrid", "{body}");
    let hybrid_backend = body["data"]["backend"].as_str().expect("backend");
    assert!(
        hybrid_backend == "fts5+like" || hybrid_backend == "like",
        "hybrid must be RRF over FTS5+LIKE or LIKE-only, got {hybrid_backend}"
    );
    assert!(body["data"]["total"].as_u64().unwrap() >= 1, "{body}");

    // Chinese: unicode61 cannot substring-match CJK runs, so every mode must honestly use LIKE.
    for (method, req_body, uri_suffix) in [
        (
            "POST",
            Some(json!({ "query": "知识库检索", "mode": "chunk" })),
            "",
        ),
        (
            "POST",
            Some(json!({ "query": "知识库", "mode": "hybrid" })),
            "",
        ),
        // Percent-encoded 知识库: URIs must stay ASCII while the query is decoded to UTF-8.
        ("GET", None, "?q=%E7%9F%A5%E8%AF%86%E5%BA%93&mode=keyword"),
        ("GET", None, "?q=%E7%9F%A5%E8%AF%86%E5%BA%93&mode=hybrid"),
    ] {
        let req = match req_body {
            Some(body) => json_request(method, &search_uri(), &body),
            None => request(method, &format!("{}{uri_suffix}", search_uri())),
        };
        let (status, body) = call(&app, with_token(req, &token)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            body["data"]["backend"], "like",
            "Chinese queries must not pretend FTS5 substring support: {body}"
        );
        assert!(body["data"]["total"].as_u64().unwrap() >= 1, "{body}");
    }

    // Legacy GET /search (no mode) keeps the old document-level response shape.
    let (status, body) = call(
        &app,
        with_token(
            request("GET", &format!("{}?q=alpha&kb_id={kb_id}", search_uri())),
            &token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body["data"].get("mode").is_none(), "{body}");
    assert_eq!(body["data"]["items"][0]["document"]["id"], doc_id.as_str());
    assert_eq!(
        body["data"]["items"][0]["document"]["title"],
        "Retrieval handbook"
    );
    assert!(body["data"]["items"][0]["snippet"].is_string());
    // GET with only doc_id (no mode) is served as chunk-level keyword search.
    let (status, body) = call(
        &app,
        with_token(
            request("GET", &format!("{}?q=alpha&doc_id={doc_id}", search_uri())),
            &token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["mode"], "keyword");
    assert_eq!(body["data"]["items"][0]["documentId"], doc_id.as_str());

    // Empty / invalid queries, modes, limits and unknown filters.
    for (label, body_json, expected) in [
        (
            "empty query",
            json!({ "query": "   " }),
            StatusCode::BAD_REQUEST,
        ),
        (
            "bad mode",
            json!({ "query": "alpha", "mode": "semantic" }),
            StatusCode::BAD_REQUEST,
        ),
        (
            "limit zero",
            json!({ "query": "alpha", "limit": 0 }),
            StatusCode::BAD_REQUEST,
        ),
        (
            "limit too big",
            json!({ "query": "alpha", "limit": 101 }),
            StatusCode::BAD_REQUEST,
        ),
        (
            "negative limit",
            json!({ "query": "alpha", "limit": -1 }),
            StatusCode::BAD_REQUEST,
        ),
        (
            "too many terms",
            json!({ "query": "one two three four five six seven eight nine" }),
            StatusCode::BAD_REQUEST,
        ),
        (
            "unterminated quote",
            json!({ "query": "\"alpha beta" }),
            StatusCode::BAD_REQUEST,
        ),
        (
            "unknown field",
            json!({ "query": "alpha", "user_id": "victim" }),
            StatusCode::BAD_REQUEST,
        ),
        (
            "missing query",
            json!({ "mode": "keyword" }),
            StatusCode::BAD_REQUEST,
        ),
        (
            "unknown kb",
            json!({ "query": "alpha", "kb_id": "kb_missing" }),
            StatusCode::NOT_FOUND,
        ),
        (
            "unknown doc",
            json!({ "query": "alpha", "doc_id": "doc_missing" }),
            StatusCode::NOT_FOUND,
        ),
    ] {
        let (status, response) = call(
            &app,
            with_token(json_request("POST", &search_uri(), &body_json), &token),
        )
        .await;
        assert_eq!(status, expected, "{label}: {response}");
        if expected == StatusCode::NOT_FOUND {
            assert_error(&response, ERROR_CODE_NOT_FOUND);
            assert_eq!(response["message"], ERROR_MESSAGE_NOT_FOUND);
        } else {
            assert_error(&response, ERROR_CODE_BAD_REQUEST);
        }
    }
    let (status, body) = call(
        &app,
        with_token(
            request("GET", &format!("{}?q=alpha&mode=bogus", search_uri())),
            &token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    // No results is a successful empty page, not an error; out-of-range offsets stay empty.
    let (status, body) = call(
        &app,
        with_token(
            json_request(
                "POST",
                &search_uri(),
                &json!({ "query": "no-such-token-xyz", "mode": "hybrid" }),
            ),
            &token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["total"], 0);
    assert_eq!(body["data"]["items"], json!([]));
    let (status, body) = call(
        &app,
        with_token(
            json_request(
                "POST",
                &search_uri(),
                &json!({ "query": "alpha", "mode": "keyword", "offset": 5000 }),
            ),
            &token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["items"], json!([]));
    assert!(body["data"]["total"].as_u64().unwrap() >= 1);

    // 415: binary / Office payloads are explicitly refused, never parsed or faked.
    for payload in [
        json!({ "content": "not really a pdf", "format": "pdf" }),
        json!({ "content": "not really a docx", "format": "DOCX" }),
        json!({ "content": "%PDF-1.7 fake pdf bytes", "format": "text" }),
        json!({ "content": "PK\u{3}\u{4} zip container", "format": "text" }),
        json!({ "content": "plain", "format": "html" }),
        json!({ "filename": "quarterly-report.pdf", "format": "text" }),
        json!({ "filename": "slides.PPTX" }),
    ] {
        let (status, response) = call(
            &app,
            with_token(json_request("POST", &ingest_uri(&doc_id), &payload), &token),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "{payload}: {response}"
        );
        assert_error(&response, ERROR_CODE_UNSUPPORTED_MEDIA_TYPE);
        assert_eq!(response["message"], ERROR_MESSAGE_UNSUPPORTED_MEDIA_TYPE);
    }
    // Raw binary uploads with a document media type are refused before JSON parsing (415, not 400).
    let raw_pdf = Request::builder()
        .method("POST")
        .uri(ingest_uri(&doc_id))
        .header(header::CONTENT_TYPE, "application/pdf")
        .body(Body::from("%PDF-1.7 raw bytes"))
        .expect("request must build");
    let (status, response) = call(&app, with_token(raw_pdf, &token)).await;
    assert_eq!(status, StatusCode::UNSUPPORTED_MEDIA_TYPE, "{response}");
    assert_error(&response, ERROR_CODE_UNSUPPORTED_MEDIA_TYPE);
    let raw_docx = Request::builder()
        .method("POST")
        .uri(ingest_uri(&doc_id))
        .header(
            header::CONTENT_TYPE,
            "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        )
        .body(Body::from("PK\u{3}\u{4}"))
        .expect("request must build");
    let (status, response) = call(&app, with_token(raw_docx, &token)).await;
    assert_eq!(status, StatusCode::UNSUPPORTED_MEDIA_TYPE, "{response}");
    assert_error(&response, ERROR_CODE_UNSUPPORTED_MEDIA_TYPE);
    // The rejected requests must not create jobs or change the document / chunks.
    let (status, body) = call(
        &app,
        with_token(request("GET", &ingest_uri(&doc_id)), &token),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body["data"]["id"],
        job_id.as_str(),
        "415 requests must not create jobs"
    );
    let (status, body) = call(
        &app,
        with_token(
            request(
                "GET",
                &format!("{DEFAULT_KNOWLEDGE_PATH}/bases/{kb_id}/documents/{doc_id}"),
            ),
            &token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["content"], content.as_str());

    // Invalid (but textual) uploads are 400 and likewise leave no job behind.
    for payload in [
        json!({ "content": "   \n " }),
        json!({ "content": "text", "format": "markdown", "upload": true }),
    ] {
        let (status, response) = call(
            &app,
            with_token(json_request("POST", &ingest_uri(&doc_id), &payload), &token),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{payload}: {response}");
        assert_error(&response, ERROR_CODE_BAD_REQUEST);
    }
    let (status, body) = call(
        &app,
        with_token(request("GET", &ingest_uri(&doc_id)), &token),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["id"], job_id.as_str());

    // Uploading new UTF-8 text replaces the document content and rebuilds chunks atomically.
    let uploaded = "## Uploaded\n\nfresh-upload-token content replaces the old handbook body.";
    let (status, body) = call(
        &app,
        with_token(
            json_request(
                "POST",
                &ingest_uri(&doc_id),
                &json!({ "content": uploaded, "format": "markdown", "filename": "notes.md" }),
            ),
            &token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["status"], "succeeded");
    assert_eq!(body["data"]["totalChunks"], 1);
    assert_ne!(body["data"]["id"], job_id.as_str());
    let (status, body) = call(
        &app,
        with_token(
            request(
                "GET",
                &format!("{DEFAULT_KNOWLEDGE_PATH}/bases/{kb_id}/documents/{doc_id}"),
            ),
            &token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["content"], uploaded);
    assert_eq!(body["data"]["format"], "markdown");
    let (status, body) = call(
        &app,
        with_token(
            json_request(
                "POST",
                &search_uri(),
                &json!({ "query": "fresh-upload-token", "mode": "keyword", "doc_id": doc_id }),
            ),
            &token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["total"], 1);
    assert_eq!(body["data"]["items"][0]["title"], "Retrieval handbook");
    // The old chunk content is gone after the replacement.
    let (status, body) = call(
        &app,
        with_token(
            json_request(
                "POST",
                &search_uri(),
                &json!({ "query": "alpha", "mode": "keyword", "doc_id": doc_id }),
            ),
            &token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body["data"]["total"], 0,
        "stale chunks must not be searchable after re-ingest"
    );
    let (status, body) = call(
        &app,
        with_token(
            request("GET", &format!("{}?limit=100", chunks_uri(&doc_id))),
            &token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["total"], 1);
    assert_eq!(body["data"]["items"][0]["content"], uploaded);

    // Uploading text while keeping the stored format (no format field) works too.
    let (status, body) = call(
        &app,
        with_token(
            json_request(
                "POST",
                &ingest_uri(&doc_id),
                &json!({ "content": "plain text replacement without explicit format" }),
            ),
            &token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["status"], "succeeded");
    let (status, body) = call(
        &app,
        with_token(
            request(
                "GET",
                &format!("{DEFAULT_KNOWLEDGE_PATH}/bases/{kb_id}/documents/{doc_id}"),
            ),
            &token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body["data"]["content"],
        "plain text replacement without explicit format"
    );
    assert_eq!(
        body["data"]["format"], "markdown",
        "missing format keeps the stored format"
    );

    // Ingesting an unknown document is a generic 404.
    let (status, body) = call(
        &app,
        with_token(request("POST", &ingest_uri("doc_missing")), &token),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_error(&body, ERROR_CODE_NOT_FOUND);
    assert_eq!(body["message"], ERROR_MESSAGE_NOT_FOUND);
}

#[tokio::test]
async fn ingest_and_chunk_search_are_scoped_by_user_and_tenant_and_checked_by_rbac() {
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
        .create_user(NewUser::with_password("carol@example.com", PASSWORD))
        .expect("create carol");
    state
        .auth_store()
        .create_user(readonly("reader@example.com"))
        .expect("create readonly");
    // Carol lives in another tenant: same credentials flow, different scope.
    let raw = rusqlite::Connection::open(&path).expect("open raw sqlite");
    raw.execute(
        "UPDATE users SET tenant_id = 2 WHERE email = 'carol@example.com'",
        [],
    )
    .expect("move carol to tenant 2");
    drop(raw);
    let app = app_from(state);
    let alice = login_token(&app, "alice@example.com").await;
    let bob = login_token(&app, "bob@example.com").await;
    let carol = login_token(&app, "carol@example.com").await;
    let reader = login_token(&app, "reader@example.com").await;

    // Alice owns a knowledge base with one ingested document containing a secret keyword.
    let (status, body) = create_base(&app, &alice, &json!({ "name": "Alice private" })).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let alice_kb = body["data"]["id"].as_str().expect("kb id").to_owned();
    let (status, body) = create_doc(
        &app,
        &alice,
        &alice_kb,
        &json!({
            "title": "Alice secret plan",
            "content": "alice-only keyword zebracorn appears here. 知识库 private chinese secret."
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let alice_doc = body["data"]["id"].as_str().expect("doc id").to_owned();
    let (status, body) = call(
        &app,
        with_token(request("POST", &ingest_uri(&alice_doc)), &alice),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let alice_job = body["data"]["id"].as_str().expect("job id").to_owned();
    let alice_job_uri = format!("{DEFAULT_KNOWLEDGE_PATH}/ingest-jobs/{alice_job}");

    // Bob (same tenant, other user) and Carol (same username tenant, other user) see nothing.
    for (label, token) in [("bob", &bob), ("carol", &carol)] {
        let (status, body) = call(
            &app,
            with_token(request("POST", &ingest_uri(&alice_doc)), token),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{label} ingest: {body}");
        assert_error(&body, ERROR_CODE_NOT_FOUND);
        assert_eq!(body["message"], ERROR_MESSAGE_NOT_FOUND);
        for uri in [
            ingest_uri(&alice_doc),
            chunks_uri(&alice_doc),
            alice_job_uri.clone(),
        ] {
            let (status, body) = call(&app, with_token(request("GET", &uri), token)).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{label} GET {uri}: {body}");
            assert_error(&body, ERROR_CODE_NOT_FOUND);
            assert_eq!(body["message"], ERROR_MESSAGE_NOT_FOUND);
        }
        // Explicit alice kb / doc filters are hidden as nonexistent (404), not 403 / empty.
        for payload in [
            json!({ "query": "zebracorn", "kb_id": alice_kb }),
            json!({ "query": "zebracorn", "doc_id": alice_doc }),
            json!({ "query": "zebracorn", "kb_id": alice_kb, "doc_id": alice_doc, "mode": "hybrid" }),
        ] {
            let (status, body) = call(
                &app,
                with_token(json_request("POST", &search_uri(), &payload), token),
            )
            .await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{label} {payload}: {body}");
            assert_error(&body, ERROR_CODE_NOT_FOUND);
        }
        // Unfiltered chunk search only sees their own scope: zero hits, no titles / snippets.
        for payload in [
            json!({ "query": "zebracorn", "mode": "keyword" }),
            json!({ "query": "zebracorn", "mode": "chunk" }),
            json!({ "query": "zebracorn", "mode": "hybrid" }),
            json!({ "query": "知识库", "mode": "keyword" }),
            json!({ "query": "Alice", "mode": "keyword" }),
            json!({ "query": "secret", "mode": "hybrid" }),
        ] {
            let (status, body) = call(
                &app,
                with_token(json_request("POST", &search_uri(), &payload), token),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{label} {payload}: {body}");
            assert_eq!(body["data"]["total"], 0, "{label} {payload}: {body}");
            assert_eq!(body["data"]["items"], json!([]));
            let serialized = body.to_string();
            assert!(!serialized.contains("Alice secret plan"), "{serialized}");
            assert!(!serialized.contains("alice-only"), "{serialized}");
        }
        // The legacy document-level search is isolated as well.
        let (status, body) = call(
            &app,
            with_token(
                request("GET", &format!("{}?q=zebracorn", search_uri())),
                token,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{label} legacy: {body}");
        assert_eq!(body["data"]["total"], 0, "{label} legacy: {body}");
    }

    // The readonly role may read (its own empty scope) but never write / trigger ingest.
    for payload in [
        json!({}),
        json!({ "content": "reader attempts upload", "format": "text" }),
    ] {
        let (status, body) = call(
            &app,
            with_token(
                json_request("POST", &ingest_uri(&alice_doc), &payload),
                &reader,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{payload}: {body}");
        assert_error(&body, ERROR_CODE_FORBIDDEN);
    }
    let (status, body) = call(
        &app,
        with_token(
            json_request("POST", &search_uri(), &json!({ "query": "zebracorn" })),
            &reader,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body["data"]["total"], 0,
        "readonly search must stay inside its own scope: {body}"
    );
    let (status, body) = call(
        &app,
        with_token(request("GET", &chunks_uri(&alice_doc)), &reader),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    // Alice (owner) still sees her own chunks and job.
    let (status, body) = call(
        &app,
        with_token(
            request("GET", &format!("{}?limit=100", chunks_uri(&alice_doc))),
            &alice,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["total"], 1);
    assert_eq!(
        body["data"]["items"][0]["content"],
        "alice-only keyword zebracorn appears here. 知识库 private chinese secret."
    );
    let (status, body) = call(&app, with_token(request("GET", &alice_job_uri), &alice)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["id"], alice_job.as_str());

    // Bob's own KB / document / chunks stay invisible to Alice; filtering never crosses scopes.
    let (status, body) = create_base(&app, &bob, &json!({ "name": "Bob private" })).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let bob_kb = body["data"]["id"].as_str().expect("kb id").to_owned();
    let (status, body) = create_doc(
        &app,
        &bob,
        &bob_kb,
        &json!({
            "title": "Bob guide",
            "content": "bob-only zebracorn guide with different words and 知识库 notes"
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let bob_doc = body["data"]["id"].as_str().expect("doc id").to_owned();
    let (status, body) = call(
        &app,
        with_token(request("POST", &ingest_uri(&bob_doc)), &bob),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = call(
        &app,
        with_token(
            json_request(
                "POST",
                &search_uri(),
                &json!({ "query": "zebracorn", "mode": "hybrid" }),
            ),
            &bob,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["total"], 1, "{body}");
    assert_eq!(body["data"]["items"][0]["documentId"], bob_doc.as_str());
    assert_eq!(body["data"]["items"][0]["title"], "Bob guide");
    for token in [&alice, &carol] {
        let (status, body) = call(
            &app,
            with_token(
                json_request(
                    "POST",
                    &search_uri(),
                    &json!({ "query": "zebracorn", "kb_id": bob_kb }),
                ),
                token,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        let (status, body) = call(
            &app,
            with_token(request("GET", &chunks_uri(&bob_doc)), token),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    }
    // Alice filtering by her own doc still returns exactly her hit (not Bob's).
    let (status, body) = call(
        &app,
        with_token(
            json_request(
                "POST",
                &search_uri(),
                &json!({ "query": "zebracorn", "doc_id": alice_doc, "mode": "keyword" }),
            ),
            &alice,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["total"], 1);
    assert_eq!(body["data"]["items"][0]["documentId"], alice_doc.as_str());
    assert_eq!(body["data"]["items"][0]["title"], "Alice secret plan");
}

#[tokio::test]
async fn ingest_routes_fail_closed_without_a_knowledge_store() {
    let app = app_from(AppState::default());
    let token = bootstrap_owner_token(&app).await;

    for (method, uri, body_opt) in [
        (
            "POST",
            ingest_uri("doc_x"),
            Some(json!({ "content": "text", "format": "text" })),
        ),
        ("GET", ingest_uri("doc_x"), None),
        ("GET", chunks_uri("doc_x"), None),
        (
            "GET",
            format!("{DEFAULT_KNOWLEDGE_PATH}/ingest-jobs/job_x"),
            None,
        ),
        ("POST", search_uri(), Some(json!({ "query": "alpha" }))),
        ("GET", format!("{}?q=alpha&mode=chunk", search_uri()), None),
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
        assert!(!debug.contains("knowledge_chunks"), "{debug}");
    }

    // Body validation still happens before the missing store: binary payload is 415, bad JSON 400.
    let (status, body) = call(
        &app,
        with_token(
            json_request(
                "POST",
                &ingest_uri("doc_x"),
                &json!({ "content": "binary", "format": "pdf" }),
            ),
            &token,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::UNSUPPORTED_MEDIA_TYPE, "{body}");
    assert_error(&body, ERROR_CODE_UNSUPPORTED_MEDIA_TYPE);
    let (status, body) = call(
        &app,
        with_token(raw_request("POST", &ingest_uri("doc_x"), "{"), &token),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_error(&body, ERROR_CODE_BAD_REQUEST);
    let (status, body) = call(
        &app,
        with_token(raw_request("POST", &search_uri(), "{"), &token),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_error(&body, ERROR_CODE_BAD_REQUEST);
}
