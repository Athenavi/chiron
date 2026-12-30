//! Standalone-server HTTP surface on top of the shared gateway router.
//!
//! This module owns only the server-specific additions:
//! - unauthenticated `GET /v1/meta`;
//! - authenticated `GET /v1/client/config`;
//! - explicit `501 not_implemented` stubs for the not-yet-built device bridge and device
//!   management routes (they must never mint a ticket or upgrade a WebSocket);
//! - a small outer guard that makes the local-owner passwordless bootstrap unreachable and
//!   prevents the runtime-settings API from enabling it again.
//!
//! Everything else (auth, sessions, messages, turns, SSE, admin APIs, health) is the shared
//! `chiron-gateway` router. `/v1/meta` and `/v1/client/config` are new server-only routes; they
//! are intentionally not added to the legacy Go-derived `contracts/http-routes.json` baseline
//! in this slice.

use std::sync::Arc;

use axum::{
    Json, Router,
    body::{Body, to_bytes},
    extract::{Request, State},
    http::{
        HeaderMap, HeaderValue, Method, StatusCode,
        header::{AUTHORIZATION, CONTENT_LENGTH, TRANSFER_ENCODING},
    },
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{delete, get, post},
};
use chiron_gateway::{
    AppState,
    auth::AuthUser,
    config::{
        ERROR_CODE_FORBIDDEN, ERROR_CODE_PAYLOAD_TOO_LARGE, ERROR_CODE_UNAUTHORIZED,
        ERROR_MESSAGE_CREDENTIALS_REQUIRED, ERROR_MESSAGE_UNAUTHORIZED, MESSAGE_CONTENT_MAX_BYTES,
    },
    error::error_response,
    rbac, runtime_provider_available,
};
use serde::Serialize;
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::config::TlsTermination;

/// Server-owned metadata needed by the response envelope and compatibility gates.
#[derive(Debug, Clone)]
pub(crate) struct ServerInfo {
    pub contract: String,
    pub contract_version: u32,
    pub protocol_version: u32,
    pub tls_termination: TlsTermination,
    pub public_url: Option<String>,
}

/// State used by the server-only routes. The shared gateway router has its own `AppState`.
#[derive(Clone)]
pub(crate) struct ServerState {
    pub app: AppState,
    pub info: Arc<ServerInfo>,
}

#[derive(Debug, Serialize)]
struct SuccessEnvelope<T> {
    success: bool,
    data: T,
}

/// Truthful capability flags. Anything not actually mounted and usable in this build is false.
#[derive(Debug, Clone, Serialize)]
pub struct FeatureFlags {
    // Covered by the shared gateway router in this slice.
    pub auth_password: bool,
    pub sessions: bool,
    pub messages: bool,
    pub turns: bool,
    pub approvals: bool,
    pub events_sse: bool,
    pub client_config: bool,
    // Not yet implemented or intentionally not configured.
    pub tools: bool,
    pub workspace_api: bool,
    pub device_bridge_v2: bool,
    pub cua_remote: bool,
    pub device_management: bool,
    pub postgres: bool,
    pub multi_tenant: bool,
    pub team: bool,
    pub web_ui: bool,
    pub api_key_login: bool,
    pub local_owner_bootstrap: bool,
}

fn feature_flags(app: &AppState) -> FeatureFlags {
    // A provider is "available" only when the shared gateway can actually resolve one (startup
    // agent fallback or a registered database default). Without it, turns/approvals return 503.
    let turns = runtime_provider_available(app);
    FeatureFlags {
        auth_password: true,
        sessions: true,
        messages: true,
        turns,
        approvals: turns,
        events_sse: true,
        client_config: true,
        tools: false,
        workspace_api: false,
        device_bridge_v2: false,
        cua_remote: false,
        device_management: false,
        postgres: false,
        multi_tenant: false,
        team: false,
        web_ui: false,
        api_key_login: false,
        local_owner_bootstrap: false,
    }
}

#[derive(Debug, Serialize)]
struct MetaPayload {
    server_name: &'static str,
    server_version: &'static str,
    protocol_version: u32,
    contract: String,
    contract_version: u32,
    features: FeatureFlags,
    auth: MetaAuth,
    bootstrap: BootstrapInfo,
}

#[derive(Debug, Serialize)]
struct MetaAuth {
    required: bool,
    login_methods: Vec<&'static str>,
    local_owner_bootstrap: bool,
}

#[derive(Debug, Serialize)]
struct BootstrapInfo {
    /// This server build never creates a passwordless local-owner session.
    local_owner_bootstrap: bool,
    /// The only supported initial-credential path is the local operator CLI.
    administrator_initialization: &'static str,
}

#[derive(Debug, Serialize)]
struct ClientConfigPayload {
    policy_version: u32,
    revision: String,
    auth: ClientAuthRequirements,
    features: FeatureFlags,
    limits: ClientLimits,
    cua: CuaPolicy,
    device_bridge: DeviceBridgePolicy,
    transport: TransportInfo,
    web_client: WebClientInfo,
    compat: CompatInfo,
}

#[derive(Debug, Serialize)]
struct ClientAuthRequirements {
    required: bool,
    scheme: &'static str,
    header: &'static str,
    login_methods: Vec<&'static str>,
    local_owner_bootstrap: bool,
}

#[derive(Debug, Serialize)]
struct ClientLimits {
    message_content_max_bytes: usize,
    max_body_bytes: usize,
    request_timeout_secs: u64,
    turn_timeout_secs: u64,
    sse_heartbeat_secs: u64,
}

/// Device/CUA capability policy. Both are false because the implementation is not present in
/// this slice; when they land these fields must continue to be intersected with feature flags.
#[derive(Debug, Serialize)]
struct CuaPolicy {
    enabled: bool,
    allowed_tools: Vec<&'static str>,
    allowed_scopes: Vec<&'static str>,
}

#[derive(Debug, Serialize)]
struct DeviceBridgePolicy {
    enabled: bool,
    writes_enabled: bool,
    protocol_version: Option<u32>,
}

#[derive(Debug, Serialize)]
struct TransportInfo {
    tls_termination: TlsTermination,
    public_url: Option<String>,
}

#[derive(Debug, Serialize)]
struct WebClientInfo {
    served: bool,
    csp: Option<String>,
}

#[derive(Debug, Serialize)]
struct CompatInfo {
    /// No minimum client version is enforced by this first slice.
    min_client_version: Option<String>,
    required_client_capabilities: Vec<&'static str>,
}

fn client_config_payload(state: &ServerState) -> ClientConfigPayload {
    let config = state.app.config();
    ClientConfigPayload {
        policy_version: 1,
        revision: String::new(),
        auth: ClientAuthRequirements {
            required: true,
            scheme: "bearer",
            header: "Authorization",
            login_methods: vec!["password"],
            local_owner_bootstrap: false,
        },
        features: feature_flags(&state.app),
        limits: ClientLimits {
            message_content_max_bytes: MESSAGE_CONTENT_MAX_BYTES,
            max_body_bytes: config.max_body_bytes,
            request_timeout_secs: config.request_timeout.as_secs(),
            turn_timeout_secs: config.turn_timeout.as_secs(),
            sse_heartbeat_secs: config.sse_heartbeat_interval.as_secs(),
        },
        cua: CuaPolicy {
            enabled: false,
            allowed_tools: Vec::new(),
            allowed_scopes: Vec::new(),
        },
        device_bridge: DeviceBridgePolicy {
            enabled: false,
            writes_enabled: false,
            protocol_version: None,
        },
        transport: TransportInfo {
            tls_termination: state.info.tls_termination,
            public_url: state.info.public_url.clone(),
        },
        web_client: WebClientInfo {
            served: false,
            csp: None,
        },
        compat: CompatInfo {
            min_client_version: None,
            required_client_capabilities: Vec::new(),
        },
    }
}

fn hex_encode(bytes: &[u8]) -> String {
    let mut output = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut output, "{byte:02x}");
    }
    output
}

fn with_revision(mut payload: ClientConfigPayload) -> Result<ClientConfigPayload, Response> {
    let canonical = serde_json::to_vec(&payload).map_err(|_| internal_error())?;
    payload.revision = hex_encode(&Sha256::digest(&canonical));
    Ok(payload)
}

fn ok_json<T: Serialize>(data: T) -> Response {
    (
        StatusCode::OK,
        Json(SuccessEnvelope {
            success: true,
            data,
        }),
    )
        .into_response()
}

fn internal_error() -> Response {
    error_response(
        StatusCode::INTERNAL_SERVER_ERROR,
        "internal_error",
        "internal server error",
    )
}

fn bearer_token(headers: &HeaderMap) -> Option<&str> {
    let raw = headers.get(AUTHORIZATION)?.to_str().ok()?.trim();
    let (scheme, token) = raw.split_once(' ')?;
    if !scheme.eq_ignore_ascii_case("bearer") {
        return None;
    }
    let token = token.trim();
    (!token.is_empty()).then_some(token)
}

fn unauthorized() -> Response {
    error_response(
        StatusCode::UNAUTHORIZED,
        ERROR_CODE_UNAUTHORIZED,
        ERROR_MESSAGE_UNAUTHORIZED,
    )
}

fn forbidden() -> Response {
    error_response(
        StatusCode::FORBIDDEN,
        ERROR_CODE_FORBIDDEN,
        "insufficient permissions",
    )
}

/// Resolve the Bearer session token and require at least `chat:read`. The shared gateway
/// middleware remains the authority for every existing route; the new server-only routes use
/// this helper so they cannot accidentally become anonymous.
fn require_chat_reader(state: &ServerState, headers: &HeaderMap) -> Result<AuthUser, Response> {
    let token = bearer_token(headers).ok_or_else(unauthorized)?;
    let user = state
        .app
        .auth_store()
        .resolve_token(token)
        .ok_or_else(unauthorized)?;
    if !rbac::can(&user.role, rbac::PERM_CHAT_READ) {
        return Err(forbidden());
    }
    Ok(user)
}

async fn meta(State(state): State<ServerState>) -> Json<SuccessEnvelope<MetaPayload>> {
    let payload = MetaPayload {
        server_name: crate::SERVER_NAME,
        server_version: env!("CARGO_PKG_VERSION"),
        protocol_version: state.info.protocol_version,
        contract: state.info.contract.clone(),
        contract_version: state.info.contract_version,
        features: feature_flags(&state.app),
        auth: MetaAuth {
            required: true,
            login_methods: vec!["password"],
            local_owner_bootstrap: false,
        },
        bootstrap: BootstrapInfo {
            local_owner_bootstrap: false,
            administrator_initialization: "operator_cli",
        },
    };
    Json(SuccessEnvelope {
        success: true,
        data: payload,
    })
}

async fn client_config(State(state): State<ServerState>, headers: HeaderMap) -> Response {
    if let Err(response) = require_chat_reader(&state, &headers) {
        return response;
    }
    match with_revision(client_config_payload(&state)) {
        Ok(payload) => ok_json(payload),
        Err(response) => response,
    }
}

fn not_implemented(message: &str) -> Response {
    error_response(StatusCode::NOT_IMPLEMENTED, "not_implemented", message)
}

/// `POST /v1/device-fs/ticket` is deliberately absent functionality in this slice. Authenticated
/// callers get an explicit 501 and this handler never creates a ticket or stores a binding.
async fn device_bridge_unavailable(
    State(state): State<ServerState>,
    headers: HeaderMap,
) -> Response {
    if let Err(response) = require_chat_reader(&state, &headers) {
        return response;
    }
    not_implemented("device bridge is not implemented in this server build")
}

/// `GET /v1/devices` and `DELETE /v1/devices/{id}` have no implementation yet.
async fn device_management_unavailable(
    State(state): State<ServerState>,
    headers: HeaderMap,
) -> Response {
    if let Err(response) = require_chat_reader(&state, &headers) {
        return response;
    }
    not_implemented("device management is not implemented in this server build")
}

/// Whether a login body would be treated by the shared gateway as a credential-less local-owner
/// bootstrap request. It mirrors the gateway's identifier/password distinction without changing
/// the gateway: empty bodies and objects without any non-empty identifier or password field are
/// blocked; malformed/non-object/typed-wrong bodies are left for the gateway's own 400 handler.
fn credentialless_login_body(bytes: &[u8]) -> bool {
    if bytes.iter().all(u8::is_ascii_whitespace) {
        return true;
    }
    let Ok(value) = serde_json::from_slice::<Value>(bytes) else {
        return false;
    };
    let Some(object) = value.as_object() else {
        return false;
    };
    let mut has_credential = false;
    let mut has_non_string = false;
    for key in ["identifier", "email", "username"] {
        if let Some(value) = object.get(key) {
            match value {
                Value::Null => {}
                Value::String(text) if !text.trim().is_empty() => has_credential = true,
                Value::String(_) => {}
                _ => has_non_string = true,
            }
        }
    }
    if let Some(value) = object.get("password") {
        match value {
            Value::Null => {}
            Value::String(_) => has_credential = true,
            _ => has_non_string = true,
        }
    }
    !has_credential && !has_non_string
}

/// Outer guard for server-only invariants that must hold even if persisted runtime settings or a
/// future admin UI try to weaken them:
/// - no credential-less `POST /v1/auth/session` can reach the gateway's local-owner bootstrap;
/// - `PUT /v1/admin/settings/local_bootstrap` is rejected, so the persisted switch cannot be
///   turned back on while this process is running.
///
/// The login request body is buffered only for this one path, bounded by the shared default body
/// limit, and restored before handing it to the gateway.
async fn server_guard(request: Request, next: Next) -> Response {
    let path = request.uri().path().trim_end_matches('/');
    if path == "/v1/admin/settings/local_bootstrap"
        && !matches!(*request.method(), Method::GET | Method::HEAD)
    {
        return error_response(
            StatusCode::FORBIDDEN,
            ERROR_CODE_FORBIDDEN,
            "local-owner bootstrap cannot be enabled on chiron-server",
        );
    }
    if request.method() != Method::POST || path != "/v1/auth/session" {
        return next.run(request).await;
    }

    let (mut parts, body) = request.into_parts();
    let bytes = match to_bytes(body, chiron_gateway::config::DEFAULT_MAX_BODY_BYTES).await {
        Ok(bytes) => bytes,
        Err(_) => {
            return error_response(
                StatusCode::PAYLOAD_TOO_LARGE,
                ERROR_CODE_PAYLOAD_TOO_LARGE,
                "request body is too large",
            );
        }
    };
    if credentialless_login_body(&bytes) {
        return error_response(
            StatusCode::UNAUTHORIZED,
            ERROR_CODE_UNAUTHORIZED,
            ERROR_MESSAGE_CREDENTIALS_REQUIRED,
        );
    }

    // The body was consumed to inspect it; restore it with accurate framing headers so the
    // gateway sees the same JSON bytes it would have seen without this guard.
    parts.headers.remove(CONTENT_LENGTH);
    parts.headers.remove(TRANSFER_ENCODING);
    if let Ok(value) = HeaderValue::from_str(&bytes.len().to_string()) {
        parts.headers.insert(CONTENT_LENGTH, value);
    }
    next.run(Request::from_parts(parts, Body::from(bytes)))
        .await
}

/// Build the standalone server router: server-only routes plus the full shared gateway router.
pub(crate) fn router(state: ServerState) -> Router {
    let gateway_router = chiron_gateway::router(state.app.clone());
    let server_router = Router::new()
        .route("/v1/meta", get(meta))
        .route("/v1/client/config", get(client_config))
        .route(
            crate::device_contract::DEVICE_TICKET_PATH,
            post(device_bridge_unavailable),
        )
        .route(
            crate::device_contract::DEVICES_PATH,
            get(device_management_unavailable),
        )
        .route(
            crate::device_contract::DEVICE_ITEM_PATH,
            delete(device_management_unavailable),
        )
        .route(
            crate::device_contract::DEVICE_WS_PATH,
            get(device_bridge_unavailable),
        )
        .with_state(state);

    server_router
        .merge(gateway_router)
        .layer(middleware::from_fn(server_guard))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn credentialless_login_detection_matches_gateway_bootstrap_branch() {
        assert!(credentialless_login_body(b""));
        assert!(credentialless_login_body(b"  \n\t"));
        assert!(credentialless_login_body(b"{}"));
        assert!(credentialless_login_body(
            br#"{"email":"   ","password":null}"#
        ));
        assert!(credentialless_login_body(br#"{"unknown":"value"}"#));
        assert!(credentialless_login_body(br#"{"email":null}"#));
        assert!(credentialless_login_body(br#"{"password":null}"#));

        assert!(!credentialless_login_body(
            br#"{"email":"admin@example.test","password":"pw"}"#
        ));
        assert!(!credentialless_login_body(br#"{"identifier":"admin"}"#));
        assert!(!credentialless_login_body(br#"{"password":""}"#));
        assert!(!credentialless_login_body(br#"{"email":123}"#));
        assert!(!credentialless_login_body(b"not json"));
        assert!(!credentialless_login_body(b"null"));
    }

    #[test]
    fn server_only_stub_paths_are_the_documented_contract_paths() {
        assert_eq!(
            crate::device_contract::DEVICE_TICKET_PATH,
            "/v1/device-fs/ticket"
        );
        assert_eq!(crate::device_contract::DEVICE_WS_PATH, "/ws/device-fs");
        assert_eq!(crate::device_contract::DEVICES_PATH, "/v1/devices");
        assert_eq!(crate::device_contract::DEVICE_ITEM_PATH, "/v1/devices/{id}");
    }
}
