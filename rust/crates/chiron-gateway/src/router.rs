//! 路由装配与各接口处理器。
//!
//! 安全相关中间件：
//! - [`RequestBodyLimitLayer`]：限制流式请求体大小；
//! - 中间件 [`enforce_content_length`]：在读体之前用 `Content-Length` 直接拒绝超大请求（413）；
//! - [`TimeoutLayer`]：限制有限响应的处理时长（**不**套在 SSE 长连接上，否则会切断事件流）；
//! - [`TraceLayer`]：只记录 method / path（不含头，因此不会打印 `Authorization`）与状态码、耗时；
//! - CORS：仅当 `config.cors_origins` 非空时才安装。

use std::convert::Infallible;
use std::time::Duration;

use axum::Json;
use axum::Router;
use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderValue, Method, Request, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::Response;
use axum::response::sse::{Event, Sse};
use axum::routing::{get, post};
use futures_util::Stream;
use serde_json::json;
use tower_http::cors::{AllowOrigin, CorsLayer};
use tower_http::limit::RequestBodyLimitLayer;
use tower_http::timeout::TimeoutLayer;
use tower_http::trace::TraceLayer;
use tracing::warn;

use crate::config::{
    Config, ERROR_CODE_BAD_REQUEST, ERROR_CODE_NOT_FOUND, ERROR_CODE_NOT_IMPLEMENTED,
    ERROR_CODE_PAYLOAD_TOO_LARGE, ERROR_MESSAGE_BAD_CONTENT_LENGTH, ERROR_MESSAGE_NOT_FOUND,
    ERROR_MESSAGE_NOT_IMPLEMENTED, ERROR_MESSAGE_PAYLOAD_TOO_LARGE, HEALTH_STATUS_OK,
    SSE_BROADCAST_CAPACITY, normalize_path,
};
use crate::error::error_response;
use crate::events::{EventBus, sse_stream};

/// 路由共享状态：事件总线 + 心跳间隔。
#[derive(Clone)]
struct AppState {
    bus: EventBus,
    heartbeat: Duration,
}

/// 按配置装配网关路由。
///
/// 返回的 [`Router`] 已经是 `Router<()>`，可直接交给 `axum::serve` 或 `oneshot` 测试。
#[allow(deprecated)]
pub fn router(config: &Config) -> Router {
    let max_body_bytes = config.max_body_bytes;
    let state = AppState {
        bus: EventBus::new(SSE_BROADCAST_CAPACITY),
        heartbeat: config.effective_heartbeat_interval(),
    };

    // 有限响应的接口：套超时与 Content-Length 预检。
    let api_router = Router::new()
        .route(&normalize_path(&config.health_path), get(health))
        .route(
            &normalize_path(&config.auth_session_path),
            post(auth_session),
        )
        .layer(TimeoutLayer::new(config.request_timeout))
        .with_state(state.clone());

    // SSE 长连接：不套 TimeoutLayer，否则事件流会被整体超时切断。
    let sse_router = Router::new()
        .route(&normalize_path(&config.events_path), get(events))
        .with_state(state);

    // 跟踪层：span 只含 method 与 path，不记录任何请求头，因此不会打印 Authorization。
    let trace = TraceLayer::new_for_http()
        .make_span_with(|request: &Request<Body>| {
            tracing::info_span!(
                "http_request",
                method = %request.method(),
                path = %request.uri().path()
            )
        })
        .on_response(
            |response: &Response<Body>, latency: Duration, _span: &tracing::Span| {
                tracing::info!(
                    status = response.status().as_u16(),
                    latency_ms = u64::try_from(latency.as_millis()).unwrap_or(u64::MAX),
                    "request completed"
                );
            },
        );

    let app = Router::new()
        .merge(api_router)
        .merge(sse_router)
        .fallback(not_found)
        .layer(RequestBodyLimitLayer::new(max_body_bytes))
        .layer(middleware::from_fn(
            move |request: Request<Body>, next: Next| {
                enforce_content_length(max_body_bytes, request, next)
            },
        ))
        .layer(trace);

    match cors_layer(&config.cors_origins) {
        Some(cors) => app.layer(cors),
        None => app,
    }
}

/// 在读取请求体之前用 `Content-Length` 拦截超大请求。
///
/// [`RequestBodyLimitLayer`] 只在真正读体时才报错；本中间件让“超限”在进入处理器前
/// 就返回 413，从而对不读体的占位接口同样生效。
async fn enforce_content_length(
    max_body_bytes: usize,
    request: Request<Body>,
    next: Next,
) -> Response {
    if let Some(value) = request.headers().get(header::CONTENT_LENGTH) {
        let declared = value
            .to_str()
            .ok()
            .and_then(|raw| raw.trim().parse::<u64>().ok());
        match declared {
            Some(length) if length > max_body_bytes as u64 => {
                return error_response(
                    StatusCode::PAYLOAD_TOO_LARGE,
                    ERROR_CODE_PAYLOAD_TOO_LARGE,
                    ERROR_MESSAGE_PAYLOAD_TOO_LARGE,
                );
            }
            Some(_) => {}
            None => {
                return error_response(
                    StatusCode::BAD_REQUEST,
                    ERROR_CODE_BAD_REQUEST,
                    ERROR_MESSAGE_BAD_CONTENT_LENGTH,
                );
            }
        }
    }
    next.run(request).await
}

/// CORS 层：只在配置了允许来源时才安装。
fn cors_layer(origins: &[String]) -> Option<CorsLayer> {
    if origins.is_empty() {
        return None;
    }

    let mut allowed = Vec::with_capacity(origins.len());
    for origin in origins {
        match HeaderValue::from_str(origin) {
            Ok(value) => allowed.push(value),
            Err(_) => warn!(%origin, "ignoring invalid cors origin"),
        }
    }
    if allowed.is_empty() {
        warn!("no valid cors origin configured; cors stays disabled");
        return None;
    }

    Some(
        CorsLayer::new()
            .allow_origin(AllowOrigin::list(allowed))
            .allow_methods([Method::GET, Method::POST])
            .allow_headers([header::CONTENT_TYPE, header::AUTHORIZATION]),
    )
}

/// `GET /healthz`：始终返回 `{"status":"ok"}`。
async fn health() -> Json<serde_json::Value> {
    Json(json!({ "status": HEALTH_STATUS_OK }))
}

/// `POST /v1/auth/session`：占位接口，明确声明尚未实现，不伪造鉴权结果。
async fn auth_session() -> Response {
    error_response(
        StatusCode::NOT_IMPLEMENTED,
        ERROR_CODE_NOT_IMPLEMENTED,
        ERROR_MESSAGE_NOT_IMPLEMENTED,
    )
}

/// 未匹配路由：JSON 404。
async fn not_found() -> Response {
    error_response(
        StatusCode::NOT_FOUND,
        ERROR_CODE_NOT_FOUND,
        ERROR_MESSAGE_NOT_FOUND,
    )
}

/// `GET /v1/events`：SSE 事件流（ready + 周期心跳 + 广播转发）。
async fn events(
    State(state): State<AppState>,
) -> Sse<impl Stream<Item = Result<Event, Infallible>>> {
    let receiver = state.bus.subscribe();
    Sse::new(sse_stream(receiver, state.heartbeat))
}
