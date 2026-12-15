//! 集成测试：用 `tower::ServiceExt::oneshot` 直接驱动路由，无需监听真实端口。

use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::http::{HeaderValue, Request, Response, StatusCode, header};
use chiron_gateway::config::{Config, DEFAULT_MAX_BODY_BYTES};
use chiron_gateway::router::router;
use http_body_util::BodyExt;
use tower::ServiceExt;

fn request(method: &str, uri: &str) -> Request<Body> {
    Request::builder()
        .method(method)
        .uri(uri)
        .body(Body::empty())
        .expect("request must build")
}

fn content_type(response: &Response<Body>) -> String {
    response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_owned()
}

async fn read_json(response: Response<Body>) -> serde_json::Value {
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("body must be collectable")
        .to_bytes();
    serde_json::from_slice(&bytes).expect("body must be valid json")
}

async fn next_frame(body: &mut Body) -> String {
    let frame = tokio::time::timeout(Duration::from_secs(2), body.frame())
        .await
        .expect("sse frame timed out")
        .expect("sse stream ended early")
        .expect("sse frame must not fail");
    let data = frame.into_data().expect("sse frame must carry data");
    String::from_utf8(data.to_vec()).expect("sse payload must be utf-8")
}

#[tokio::test]
async fn healthz_returns_ok_json() {
    let app = router(&Config::default());

    let response = app
        .oneshot(request("GET", "/healthz"))
        .await
        .expect("request must not fail");

    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(content_type(&response), "application/json");

    let body = read_json(response).await;
    assert_eq!(body["status"], "ok");
}

#[tokio::test]
async fn unknown_route_returns_json_not_found() {
    let app = router(&Config::default());

    let response = app
        .oneshot(request("GET", "/definitely/missing"))
        .await
        .expect("request must not fail");

    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    assert_eq!(content_type(&response), "application/json");

    let body = read_json(response).await;
    assert_eq!(body["code"], "not_found");
    assert!(
        body["message"].as_str().is_some_and(|m| !m.is_empty()),
        "404 must carry a message: {body}"
    );
}

#[tokio::test]
async fn events_returns_sse_with_ready_and_heartbeat() {
    let config = Config {
        sse_heartbeat_interval: Duration::from_millis(20),
        ..Config::default()
    };
    let app = router(&config);

    let response = app
        .clone()
        .oneshot(request("GET", "/v1/events"))
        .await
        .expect("request must not fail");

    assert_eq!(response.status(), StatusCode::OK);
    let content_type = content_type(&response);
    assert!(
        content_type.starts_with("text/event-stream"),
        "unexpected content-type: {content_type}"
    );

    let mut body = response.into_body();

    let ready = next_frame(&mut body).await;
    assert!(ready.contains("event: ready"), "first frame was: {ready}");
    assert!(ready.contains("data:"), "first frame was: {ready}");

    let heartbeat = next_frame(&mut body).await;
    assert!(
        heartbeat.contains("event: heartbeat"),
        "second frame was: {heartbeat}"
    );
}

#[tokio::test]
async fn auth_session_reports_not_implemented() {
    let app = router(&Config::default());

    let response = app
        .oneshot(request("POST", "/v1/auth/session"))
        .await
        .expect("request must not fail");

    assert_eq!(response.status(), StatusCode::NOT_IMPLEMENTED);
    assert_eq!(content_type(&response), "application/json");

    let body = read_json(response).await;
    assert_eq!(body["code"], "not_implemented");
}

#[tokio::test]
async fn oversized_request_body_is_rejected() {
    let config = Config::default();
    let payload = vec![b'x'; DEFAULT_MAX_BODY_BYTES + 1];
    let declared = HeaderValue::from_str(&payload.len().to_string()).expect("header value");

    let app = router(&config);
    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/auth/session")
                .header(header::CONTENT_LENGTH, declared)
                .body(Body::from(Bytes::from(payload)))
                .expect("request must build"),
        )
        .await
        .expect("request must not fail");

    assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);

    let body = read_json(response).await;
    assert_eq!(body["code"], "payload_too_large");
}

#[tokio::test]
async fn request_body_within_limit_reaches_handler() {
    let config = Config::default();
    let payload = vec![b'x'; 16];

    let app = router(&config);
    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/auth/session")
                .body(Body::from(Bytes::from(payload)))
                .expect("request must build"),
        )
        .await
        .expect("request must not fail");

    assert_eq!(response.status(), StatusCode::NOT_IMPLEMENTED);
}

#[tokio::test]
async fn cors_headers_are_absent_by_default() {
    let app = router(&Config::default());

    let response = app
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/healthz")
                .header(header::ORIGIN, "https://app.example")
                .body(Body::empty())
                .expect("request must build"),
        )
        .await
        .expect("request must not fail");

    assert!(
        response
            .headers()
            .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
            .is_none(),
        "cors must stay off unless explicitly configured"
    );
}

#[tokio::test]
async fn cors_headers_are_present_when_configured() {
    let config = Config {
        cors_origins: vec!["https://app.example".to_owned()],
        ..Config::default()
    };
    let app = router(&config);

    let response = app
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/healthz")
                .header(header::ORIGIN, "https://app.example")
                .body(Body::empty())
                .expect("request must build"),
        )
        .await
        .expect("request must not fail");

    let allowed = response
        .headers()
        .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    assert_eq!(allowed.as_deref(), Some("https://app.example"));
}

#[tokio::test]
async fn paths_come_from_config() {
    let config = Config {
        health_path: "custom/health".to_owned(),
        ..Config::default()
    };
    let app = router(&config);

    let response = app
        .oneshot(request("GET", "/custom/health"))
        .await
        .expect("request must not fail");
    assert_eq!(response.status(), StatusCode::OK);

    let app = router(&config);
    let response = app
        .oneshot(request("GET", "/healthz"))
        .await
        .expect("request must not fail");
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}
