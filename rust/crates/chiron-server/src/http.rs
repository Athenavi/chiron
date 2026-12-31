//! Standalone-server HTTP surface on top of the shared gateway router.
//!
//! This module owns the server-specific additions:
//! - unauthenticated `GET /v1/meta` and authenticated `GET /v1/client/config`;
//! - the device-bridge v2 control plane: one-time ticket issuance
//!   (`POST /v1/device-fs/ticket`), the authenticated WebSocket endpoint
//!   (`GET /ws/device-fs`), device listing/revocation (`GET /v1/devices`,
//!   `DELETE /v1/devices/{id}`), and the operation relays
//!   `POST /v1/devices/{id}/fs/list`, `fs/read`, `cua/list`, and `cua/call`;
//! - a small outer guard that makes the local-owner passwordless bootstrap unreachable and
//!   prevents the runtime-settings API from enabling it again.
//!
//! Everything else (auth, sessions, messages, turns, SSE, admin APIs, health) is the shared
//! `chiron-gateway` router. `/v1/meta` and `/v1/client/config` are server-only routes.
//!
//! Device-bridge truth in this slice: identity binding, ticket issuance, WebSocket
//! hello/ready, heartbeat/read timeout, replacement, revocation, and the four server-side
//! operation relays (`fs.list`, `fs.read`, `cua.list`, `cua.call`) are real and covered by
//! tests with a real WebSocket fake device. `hello.capabilities` advertises exactly those
//! operations, and `/v1/meta` reports `cua_remote=true` **for this server proxy** — the
//! desktop device client and its cua-driver host are not part of this crate. The server never
//! reads local files: file reads are relayed to the authenticated user's device, which must
//! re-validate the opaque root, canonical path containment, size, and local consent itself.
//! Each relay requires an authenticated session that owns the device (404 for unknown or
//! other users' devices), dispatches through the per-connection hub, and maps dispatch
//! failures to stable codes; timeouts and disconnects are never replayed.

use std::sync::Arc;

use axum::{
    Json, Router,
    body::{Body, Bytes, to_bytes},
    extract::{
        Path, Request, State,
        ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade},
    },
    http::{
        HeaderMap, HeaderValue, Method, StatusCode, Uri,
        header::{AUTHORIZATION, CONTENT_LENGTH, HOST, SEC_WEBSOCKET_PROTOCOL, TRANSFER_ENCODING},
    },
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{delete, get, post},
};
use chiron_gateway::{
    AppState, AuthUser,
    config::{
        ERROR_CODE_BAD_REQUEST, ERROR_CODE_FORBIDDEN, ERROR_CODE_NOT_FOUND,
        ERROR_CODE_PAYLOAD_TOO_LARGE, ERROR_CODE_UNAUTHORIZED, ERROR_MESSAGE_CREDENTIALS_REQUIRED,
        ERROR_MESSAGE_INVALID_REQUEST_BODY, ERROR_MESSAGE_PAYLOAD_TOO_LARGE,
        ERROR_MESSAGE_UNAUTHORIZED, MESSAGE_CONTENT_MAX_BYTES,
    },
    error::error_response,
    rbac, runtime_provider_available,
};
use chiron_store::{
    DeviceBindOutcome, DeviceRecord, DeviceRevokeOutcome, NewAuditEvent, SqliteStore,
};
use futures_util::stream::{SplitSink, SplitStream};
use futures_util::{SinkExt, StreamExt};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::sync::mpsc;
use tokio::time::MissedTickBehavior;

use crate::config::TlsTermination;
use crate::device::{
    DeviceDispatchError, DeviceHubKey, DeviceOperationRequest, DeviceService, HubCommand,
    TicketClaims, TicketRecord, VerifiedProof, audience_and_host_match,
};
use crate::device_contract::{
    CUA_REMOTE_IMPLEMENTED, DEVICE_BRIDGE_CAPABILITIES, DEVICE_BRIDGE_IMPLEMENTED,
    DEVICE_BRIDGE_PROTOCOL_VERSION, DEVICE_CUA_ARGUMENTS_MAX_BYTES, DEVICE_CUA_TOOL_MAX_CHARS,
    DEVICE_ERROR_APPROVAL_REQUIRED, DEVICE_ERROR_BUSY, DEVICE_ERROR_CONNECTION_LOST,
    DEVICE_ERROR_DEVICE_REVOKED, DEVICE_ERROR_INVALID_REQUEST, DEVICE_ERROR_KEY_MISMATCH,
    DEVICE_ERROR_OFFLINE, DEVICE_ERROR_PAYLOAD_TOO_LARGE, DEVICE_ERROR_PROJECT_MISMATCH,
    DEVICE_ERROR_PROOF_INVALID, DEVICE_ERROR_PROTOCOL, DEVICE_ERROR_REPLACED, DEVICE_ERROR_REVOKED,
    DEVICE_ERROR_TICKET_INVALID, DEVICE_ERROR_TIMEOUT, DEVICE_FS_LIST_DEFAULT_LIMIT,
    DEVICE_FS_LIST_MAX_LIMIT, DEVICE_FS_READ_MAX_BYTES, DEVICE_ID_MAX_CHARS,
    DEVICE_MANAGEMENT_IMPLEMENTED, DEVICE_MAX_MESSAGE_BYTES, DEVICE_OP_BODY_MAX_BYTES,
    DEVICE_PROJECT_ID_MAX_CHARS, DEVICE_ROOT_ID_MAX_CHARS, DEVICE_WS_CLOSE_DEVICE_REVOKED,
    DEVICE_WS_CLOSE_HEARTBEAT_TIMEOUT, DEVICE_WS_CLOSE_PROTOCOL_ERROR,
    DEVICE_WS_CLOSE_READY_TIMEOUT, DEVICE_WS_CLOSE_REPLACED, DEVICE_WS_CLOSE_TOKEN_REVOKED,
    DEVICE_WS_SUBPROTOCOL, DeviceOp, DeviceReadyFrame, DeviceResponseFrame, DeviceTicketRequestV2,
    DeviceTicketResponseV2, arguments_sha256, canonical_json_string, device_error_message,
    valid_relative_path,
};

/// Server-owned metadata needed by the response envelope and compatibility gates.
#[derive(Debug, Clone)]
pub(crate) struct ServerInfo {
    pub contract: String,
    pub contract_version: u32,
    pub protocol_version: u32,
    pub tls_termination: TlsTermination,
    pub public_url: Option<String>,
    /// Canonical API base URL used as the device-proof audience.
    pub audience: String,
}

/// State used by the server-only routes. The shared gateway router has its own `AppState`.
#[derive(Clone)]
pub(crate) struct ServerState {
    pub app: AppState,
    pub info: Arc<ServerInfo>,
    pub store: Arc<SqliteStore>,
    pub devices: Arc<DeviceService>,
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
    // Implemented by this server build: device identity/ticket/WS lifecycle plus the
    // `fs.list`/`fs.read`/`cua.list`/`cua.call` relays. `cua_remote` covers the server-side
    // proxy only; the desktop device client/cua-driver host is not part of this crate.
    pub device_bridge_v2: bool,
    pub device_management: bool,
    // Not yet implemented or intentionally not configured.
    pub tools: bool,
    pub workspace_api: bool,
    pub cua_remote: bool,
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
        device_bridge_v2: DEVICE_BRIDGE_IMPLEMENTED,
        device_management: DEVICE_MANAGEMENT_IMPLEMENTED,
        tools: false,
        workspace_api: false,
        cua_remote: CUA_REMOTE_IMPLEMENTED,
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

/// Device/CUA capability policy. `cua.enabled` is the *local* CUA policy switch and stays false:
/// this server build has no local CUA host, consent UI, or cua-driver, so it must not tell a
/// client that local CUA is allowed. The server-side remote proxy is reported separately as
/// `features.cua_remote`. Device bridge v2 covers the lifecycle and read-only relay operations
/// actually implemented; writes stay disabled.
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
            // No local CUA host/ConsentGate is implemented in this crate; remote proxying is
            // reported by `features.cua_remote` instead.
            enabled: false,
            allowed_tools: Vec::new(),
            allowed_scopes: Vec::new(),
        },
        device_bridge: DeviceBridgePolicy {
            enabled: DEVICE_BRIDGE_IMPLEMENTED,
            writes_enabled: false,
            protocol_version: DEVICE_BRIDGE_IMPLEMENTED.then_some(DEVICE_BRIDGE_PROTOCOL_VERSION),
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

/// The same revision `/v1/client/config` would report, without mutating the payload.
fn client_policy_revision(state: &ServerState) -> String {
    serde_json::to_vec(&client_config_payload(state))
        .map(|bytes| hex_encode(&Sha256::digest(&bytes)))
        .unwrap_or_default()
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

fn invalid_request(message: &'static str) -> Response {
    error_response(StatusCode::BAD_REQUEST, ERROR_CODE_BAD_REQUEST, message)
}

fn device_proof_invalid() -> Response {
    error_response(
        StatusCode::UNAUTHORIZED,
        DEVICE_ERROR_PROOF_INVALID,
        "invalid or expired device proof",
    )
}

fn device_ticket_invalid() -> Response {
    error_response(
        StatusCode::UNAUTHORIZED,
        DEVICE_ERROR_TICKET_INVALID,
        "invalid or expired device ticket",
    )
}

fn device_revoked() -> Response {
    error_response(
        StatusCode::FORBIDDEN,
        DEVICE_ERROR_DEVICE_REVOKED,
        "device has been revoked",
    )
}

fn device_key_mismatch() -> Response {
    error_response(
        StatusCode::FORBIDDEN,
        DEVICE_ERROR_KEY_MISMATCH,
        "device is bound to a different key",
    )
}

fn device_not_found() -> Response {
    error_response(
        StatusCode::NOT_FOUND,
        ERROR_CODE_NOT_FOUND,
        "device not found",
    )
}

/// Resolve the Bearer session token and require at least `chat:read`. Returns the user and the
/// raw token (the ticket handler hashes it immediately and never stores or logs the raw value).
fn require_chat_session(
    state: &ServerState,
    headers: &HeaderMap,
) -> Result<(AuthUser, String), Response> {
    let token = bearer_token(headers).ok_or_else(unauthorized)?;
    let user = state
        .app
        .auth_store()
        .resolve_token(token)
        .ok_or_else(unauthorized)?;
    if !rbac::can(&user.role, rbac::PERM_CHAT_READ) {
        return Err(forbidden());
    }
    Ok((user, token.to_owned()))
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
    if let Err(response) = require_chat_session(&state, &headers) {
        return response;
    }
    match with_revision(client_config_payload(&state)) {
        Ok(payload) => ok_json(payload),
        Err(response) => response,
    }
}

/// Parse a JSON body bounded by the configured request-body limit, returning the shared error
/// envelope instead of Axum's plain-text rejections.
async fn read_json_body<T: DeserializeOwned>(body: Body, max_bytes: usize) -> Result<T, Response> {
    let bytes = to_bytes(body, max_bytes).await.map_err(|_| {
        error_response(
            StatusCode::PAYLOAD_TOO_LARGE,
            ERROR_CODE_PAYLOAD_TOO_LARGE,
            ERROR_MESSAGE_PAYLOAD_TOO_LARGE,
        )
    })?;
    serde_json::from_slice(&bytes).map_err(|_| {
        error_response(
            StatusCode::BAD_REQUEST,
            ERROR_CODE_BAD_REQUEST,
            ERROR_MESSAGE_INVALID_REQUEST_BODY,
        )
    })
}

fn audit_target(device_id: &str) -> &str {
    if crate::device::valid_identifier(device_id, DEVICE_ID_MAX_CHARS) {
        device_id
    } else {
        ""
    }
}

fn audit_ticket_rejected(
    state: &ServerState,
    user: &AuthUser,
    device_id: &str,
    reason: &'static str,
) {
    let event = NewAuditEvent::new(
        user.tenant_id,
        user.id.clone(),
        "device.ticket.rejected",
        "device",
        audit_target(device_id),
        json!({ "reason": reason }),
    );
    if let Err(error) = state.store.append_audit_event(event) {
        tracing::warn!(%error, reason, "failed to append device ticket rejection audit");
    }
}

fn audit_device_event(
    state: &ServerState,
    user: &AuthUser,
    action: &'static str,
    device_id: &str,
    details: Value,
) -> Result<(), chiron_store::StoreError> {
    state.store.append_audit_event(NewAuditEvent::new(
        user.tenant_id,
        user.id.clone(),
        action,
        "device",
        audit_target(device_id),
        details,
    ))?;
    Ok(())
}

/// Issue a ticket after verifying/retaining the proof and binding the device identity.
fn issue_device_ticket(
    state: &ServerState,
    user: &AuthUser,
    session_token: &str,
    request: DeviceTicketRequestV2,
    now: i64,
) -> Result<crate::device::IssuedTicket, Response> {
    let project_ok = request.project_id.as_deref().is_none_or(|project| {
        crate::device::valid_identifier(project, DEVICE_PROJECT_ID_MAX_CHARS)
    });
    let shape_ok = request.bridge_version == DEVICE_BRIDGE_PROTOCOL_VERSION
        && crate::device::valid_identifier(&request.device_id, DEVICE_ID_MAX_CHARS)
        && project_ok
        && request.proof.device_id == request.device_id
        && request.proof.version == crate::device_contract::DEVICE_PROOF_VERSION;
    if !shape_ok {
        audit_ticket_rejected(state, user, &request.device_id, "invalid_request");
        return Err(invalid_request(
            "request does not match the v2 device contract",
        ));
    }

    let max_skew_ms = i64::try_from(state.devices.options().proof_max_skew.as_millis()).unwrap_or(
        i64::try_from(crate::device_contract::DEVICE_PROOF_WINDOW_SECS * 1000).unwrap_or(300_000),
    );
    let verified: VerifiedProof = match crate::device::verify_device_proof(
        &request.proof,
        &request.device_id,
        &state.info.audience,
        now,
        max_skew_ms,
    ) {
        Ok(verified) => verified,
        Err(reason) => {
            audit_ticket_rejected(state, user, &request.device_id, reason);
            return Err(device_proof_invalid());
        }
    };

    // The proof nonce is single-use across all users and server restarts. The row outlives the
    // proof's entire validity window (past or future issued_at plus the clock skew).
    let nonce_expires = now
        .saturating_add(max_skew_ms.saturating_mul(2))
        .saturating_add(60_000);
    match state.store.consume_proof_nonce(
        &crate::device::sha256_hex(verified.nonce.as_bytes()),
        now,
        nonce_expires,
    ) {
        Ok(true) => {}
        Ok(false) => {
            audit_ticket_rejected(state, user, &request.device_id, "proof_replayed");
            return Err(device_proof_invalid());
        }
        Err(error) => {
            tracing::error!(%error, "failed to record device proof nonce");
            return Err(internal_error());
        }
    }

    let record: DeviceRecord = match state.store.bind_device(
        user.tenant_id,
        &user.id,
        &request.device_id,
        &verified.key_id,
        &verified.public_key,
        now,
    ) {
        Ok(DeviceBindOutcome::Created(record)) => {
            if let Err(error) = audit_device_event(
                state,
                user,
                "device.bound",
                &record.device_id,
                json!({ "key_id": record.key_id, "algorithm": record.algorithm }),
            ) {
                tracing::warn!(%error, "failed to append device binding audit");
            }
            record
        }
        Ok(DeviceBindOutcome::AlreadyBound(record)) => record,
        Ok(DeviceBindOutcome::KeyMismatch(_)) => {
            audit_ticket_rejected(state, user, &request.device_id, "key_mismatch");
            return Err(device_key_mismatch());
        }
        Ok(DeviceBindOutcome::Revoked(_)) => {
            audit_ticket_rejected(state, user, &request.device_id, "device_revoked");
            return Err(device_revoked());
        }
        Ok(DeviceBindOutcome::DeviceOwnedByAnotherUser) => {
            audit_ticket_rejected(
                state,
                user,
                &request.device_id,
                "device_owned_by_another_user",
            );
            return Err(device_proof_invalid());
        }
        Err(error) => {
            tracing::error!(%error, "failed to bind device identity");
            return Err(internal_error());
        }
    };

    let claims = TicketClaims {
        tenant_id: user.tenant_id,
        user_id: user.id.clone(),
        device_id: request.device_id.clone(),
        project_id: request.project_id.clone(),
        audience: state.info.audience.clone(),
        key_id: record.key_id.clone(),
        token_digest: crate::device::sha256_hex(session_token.as_bytes()),
    };
    let issued = match state.devices.issue_ticket(claims, now) {
        Ok(issued) => issued,
        Err(_) => {
            tracing::error!("failed to generate a device ticket from the OS CSPRNG");
            return Err(internal_error());
        }
    };
    if let Err(error) = audit_device_event(
        state,
        user,
        "device.ticket.issued",
        &record.device_id,
        json!({
            "key_id": record.key_id,
            "project_bound": request.project_id.is_some(),
        }),
    ) {
        // Do not hand out a ticket whose issuance was not audited.
        state.devices.discard_ticket(&issued.ticket);
        tracing::error!(%error, "failed to append device ticket issuance audit");
        return Err(internal_error());
    }
    Ok(issued)
}

/// `POST /v1/device-fs/ticket` — authenticate the user session, verify the device's Ed25519
/// proof, TOFU-bind its public key, and mint a single-use ticket bound to this user, device,
/// optional project, server audience, and session-token digest.
async fn device_ticket(
    State(state): State<ServerState>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let (user, session_token) = match require_chat_session(&state, &headers) {
        Ok(value) => value,
        Err(response) => return response,
    };
    let max_body_bytes = state.app.config().max_body_bytes;
    let request: DeviceTicketRequestV2 = match read_json_body(body, max_body_bytes).await {
        Ok(request) => request,
        Err(response) => return response,
    };
    let now = crate::device::now_ms();
    match issue_device_ticket(&state, &user, &session_token, request, now) {
        Ok(issued) => ok_json(DeviceTicketResponseV2 {
            ticket: issued.ticket,
            expires_in: issued.expires_in,
            protocol: DEVICE_BRIDGE_PROTOCOL_VERSION,
        }),
        Err(response) => response,
    }
}

#[derive(Debug, Serialize)]
struct DeviceListItem {
    device_id: String,
    key_id: String,
    algorithm: String,
    created_at: i64,
    updated_at: i64,
    last_seen_at: Option<i64>,
    revoked_at: Option<i64>,
    online: bool,
}

impl DeviceListItem {
    fn from_record(devices: &DeviceService, record: &DeviceRecord) -> Self {
        Self {
            device_id: record.device_id.clone(),
            key_id: record.key_id.clone(),
            algorithm: record.algorithm.clone(),
            created_at: record.created_at,
            updated_at: record.updated_at,
            last_seen_at: record.last_seen_at,
            revoked_at: record.revoked_at,
            online: devices.is_online(&DeviceHubKey::from_record(record)),
        }
    }
}

/// `GET /v1/devices` — list only the authenticated user's devices in the current tenant,
/// including revoked records (so the UI can show terminal state), with truthful online flags.
async fn list_devices(State(state): State<ServerState>, headers: HeaderMap) -> Response {
    let (user, _) = match require_chat_session(&state, &headers) {
        Ok(value) => value,
        Err(response) => return response,
    };
    let records = match state.store.list_devices(user.tenant_id, &user.id) {
        Ok(records) => records,
        Err(error) => {
            tracing::error!(%error, "failed to list devices");
            return internal_error();
        }
    };
    let devices: Vec<DeviceListItem> = records
        .iter()
        .map(|record| DeviceListItem::from_record(&state.devices, record))
        .collect();
    ok_json(json!({ "devices": devices }))
}

/// `DELETE /v1/devices/{id}` — revoke only a device owned by the authenticated user in the
/// current tenant. Unknown and cross-user ids both return 404 without revealing existence.
async fn revoke_device(
    State(state): State<ServerState>,
    headers: HeaderMap,
    Path(device_id): Path<String>,
) -> Response {
    let (user, _) = match require_chat_session(&state, &headers) {
        Ok(value) => value,
        Err(response) => return response,
    };
    if !crate::device::valid_identifier(&device_id, DEVICE_ID_MAX_CHARS) {
        return device_not_found();
    }
    let now = crate::device::now_ms();
    match state
        .store
        .revoke_device(user.tenant_id, &user.id, &device_id, &user.id, now)
    {
        Ok(Some(outcome)) => {
            let (record, newly_revoked) = match outcome {
                DeviceRevokeOutcome::Revoked(record) => (record, true),
                DeviceRevokeOutcome::AlreadyRevoked(record) => (record, false),
            };
            // Drop any live connection immediately; it receives close code 4403. If the device
            // was not connected this is a harmless no-op.
            state
                .devices
                .disconnect_device(&DeviceHubKey::from_record(&record));
            if newly_revoked
                && let Err(error) = audit_device_event(
                    &state,
                    &user,
                    "device.revoked",
                    &record.device_id,
                    json!({ "key_id": record.key_id }),
                )
            {
                tracing::error!(%error, "failed to append device revocation audit");
            }
            ok_json(json!({
                "device_id": record.device_id,
                "revoked": true,
                "revoked_at": record.revoked_at,
            }))
        }
        Ok(None) => device_not_found(),
        Err(error) => {
            tracing::error!(%error, "failed to revoke device");
            internal_error()
        }
    }
}

/// Resolve the Bearer session token and require `chat:read` plus `tools:execute` (device
/// operations execute tools on a user's machine; readonly roles must not dispatch them).
fn require_tool_session(state: &ServerState, headers: &HeaderMap) -> Result<AuthUser, Response> {
    let (user, _) = require_chat_session(state, headers)?;
    if !rbac::can(&user.role, rbac::PERM_TOOLS_EXECUTE) {
        return Err(forbidden());
    }
    Ok(user)
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct FsListRequest {
    #[serde(default)]
    project_id: Option<String>,
    root_id: String,
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    limit: Option<u64>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct FsReadRequest {
    #[serde(default)]
    project_id: Option<String>,
    root_id: String,
    path: String,
    #[serde(default)]
    max_bytes: Option<u64>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct CuaListRequest {
    #[serde(default)]
    project_id: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct CuaApprovalRequest {
    scope: String,
    tool: String,
    arguments_sha256: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct CuaCallRequest {
    #[serde(default)]
    project_id: Option<String>,
    tool: String,
    arguments: Value,
    #[serde(default)]
    approval: Option<CuaApprovalRequest>,
}

fn fs_invalid_path() -> Response {
    error_response(
        StatusCode::BAD_REQUEST,
        "fs.invalid_path",
        "path must be a relative path inside the approved root",
    )
}

fn cua_approval_required() -> Response {
    error_response(
        StatusCode::FORBIDDEN,
        DEVICE_ERROR_APPROVAL_REQUIRED,
        "cua.call requires an explicit once-scope approval marker bound to the tool and arguments",
    )
}

fn validate_project_id(project_id: Option<String>) -> Result<Option<String>, Response> {
    match project_id {
        Some(project_id)
            if !crate::device::valid_identifier(&project_id, DEVICE_PROJECT_ID_MAX_CHARS) =>
        {
            Err(invalid_request(
                "project_id must be 1..=128 ASCII identifier characters",
            ))
        }
        other => Ok(other),
    }
}

fn validate_root_id(root_id: &str) -> Result<(), Response> {
    if crate::device::valid_identifier(root_id, DEVICE_ROOT_ID_MAX_CHARS) {
        Ok(())
    } else {
        Err(invalid_request(
            "root_id must be 1..=128 ASCII identifier characters",
        ))
    }
}

/// Validate one operation body against its boundary rules and build the hub request. Every
/// failure here happens before a request id exists or a frame is sent.
fn build_operation_request(op: DeviceOp, value: Value) -> Result<DeviceOperationRequest, Response> {
    let parse_error = || invalid_request(ERROR_MESSAGE_INVALID_REQUEST_BODY);
    match op {
        DeviceOp::FsList => {
            let request: FsListRequest =
                serde_json::from_value(value).map_err(|_| parse_error())?;
            let project_id = validate_project_id(request.project_id)?;
            validate_root_id(&request.root_id)?;
            let path = match request.path.as_deref() {
                None => ".".to_owned(),
                Some(path) if valid_relative_path(path, true) => path.to_owned(),
                Some(_) => return Err(fs_invalid_path()),
            };
            let limit = match request.limit {
                None => u64::from(DEVICE_FS_LIST_DEFAULT_LIMIT),
                Some(limit) if (1..=u64::from(DEVICE_FS_LIST_MAX_LIMIT)).contains(&limit) => limit,
                Some(_) => return Err(invalid_request("limit must be within 1..=500")),
            };
            Ok(DeviceOperationRequest {
                op,
                project_id,
                root_id: Some(request.root_id),
                params: json!({ "path": path, "limit": limit }),
            })
        }
        DeviceOp::FsRead => {
            let request: FsReadRequest =
                serde_json::from_value(value).map_err(|_| parse_error())?;
            let project_id = validate_project_id(request.project_id)?;
            validate_root_id(&request.root_id)?;
            if !valid_relative_path(&request.path, false) {
                return Err(fs_invalid_path());
            }
            let max_bytes = match request.max_bytes {
                None => DEVICE_FS_READ_MAX_BYTES,
                Some(max_bytes) if (1..=DEVICE_FS_READ_MAX_BYTES).contains(&max_bytes) => max_bytes,
                Some(_) => return Err(invalid_request("max_bytes must be within 1..=524288")),
            };
            Ok(DeviceOperationRequest {
                op,
                project_id,
                root_id: Some(request.root_id),
                params: json!({ "path": request.path, "max_bytes": max_bytes }),
            })
        }
        DeviceOp::CuaList => {
            let request: CuaListRequest =
                serde_json::from_value(value).map_err(|_| parse_error())?;
            let project_id = validate_project_id(request.project_id)?;
            Ok(DeviceOperationRequest {
                op,
                project_id,
                root_id: None,
                params: json!({}),
            })
        }
        DeviceOp::CuaCall => {
            let request: CuaCallRequest =
                serde_json::from_value(value).map_err(|_| parse_error())?;
            let project_id = validate_project_id(request.project_id)?;
            let tool = request.tool;
            if tool.is_empty()
                || tool.chars().count() > DEVICE_CUA_TOOL_MAX_CHARS
                || tool.chars().any(char::is_control)
            {
                return Err(invalid_request(
                    "tool must be a control-free name of 1..=128 characters",
                ));
            }
            let arguments = request.arguments;
            if !arguments.is_object() {
                return Err(invalid_request("arguments must be a JSON object"));
            }
            if canonical_json_string(&arguments).len() > DEVICE_CUA_ARGUMENTS_MAX_BYTES {
                return Err(error_response(
                    StatusCode::PAYLOAD_TOO_LARGE,
                    DEVICE_ERROR_PAYLOAD_TOO_LARGE,
                    "cua arguments exceed the 64 KiB limit",
                ));
            }
            let expected_hash = arguments_sha256(&arguments);
            let Some(approval) = request.approval else {
                return Err(cua_approval_required());
            };
            if approval.scope != "once"
                || approval.tool != tool
                || approval.arguments_sha256 != expected_hash
            {
                return Err(cua_approval_required());
            }
            // The server marker is an audit/UX gate only. `consent.required` tells the device
            // that its own local approval for this exact tool and argument hash is still
            // mandatory; the server never approves on the device's behalf.
            Ok(DeviceOperationRequest {
                op,
                project_id,
                root_id: None,
                params: json!({
                    "tool": &tool,
                    "arguments": &arguments,
                    "consent": {
                        "required": true,
                        "scope": "once",
                        "tool": &tool,
                        "arguments_sha256": &expected_hash,
                    },
                }),
            })
        }
    }
}

/// Non-sensitive metadata for the audit record: identifiers and hashes only, never file content,
/// screen data, or raw CUA arguments.
fn operation_audit_details(
    op: DeviceOp,
    request: &DeviceOperationRequest,
) -> serde_json::Map<String, Value> {
    let mut details = serde_json::Map::new();
    details.insert("op".to_owned(), json!(op.as_str()));
    if let Some(project_id) = &request.project_id {
        details.insert("project_id".to_owned(), json!(project_id));
    }
    match op {
        DeviceOp::FsList => {
            if let Some(root_id) = &request.root_id {
                details.insert("root_id".to_owned(), json!(root_id));
            }
            details.insert(
                "path".to_owned(),
                json!(
                    request
                        .params
                        .get("path")
                        .and_then(Value::as_str)
                        .unwrap_or(".")
                ),
            );
            details.insert(
                "limit".to_owned(),
                request
                    .params
                    .get("limit")
                    .cloned()
                    .unwrap_or_else(|| json!(DEVICE_FS_LIST_DEFAULT_LIMIT)),
            );
        }
        DeviceOp::FsRead => {
            if let Some(root_id) = &request.root_id {
                details.insert("root_id".to_owned(), json!(root_id));
            }
            details.insert(
                "path".to_owned(),
                json!(
                    request
                        .params
                        .get("path")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                ),
            );
            details.insert(
                "max_bytes".to_owned(),
                request
                    .params
                    .get("max_bytes")
                    .cloned()
                    .unwrap_or_else(|| json!(DEVICE_FS_READ_MAX_BYTES)),
            );
        }
        DeviceOp::CuaList => {}
        DeviceOp::CuaCall => {
            details.insert(
                "tool".to_owned(),
                json!(
                    request
                        .params
                        .get("tool")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                ),
            );
            if let Some(consent) = request.params.get("consent").and_then(Value::as_object) {
                if let Some(scope) = consent.get("scope").and_then(Value::as_str) {
                    details.insert("approval_scope".to_owned(), json!(scope));
                }
                if let Some(hash) = consent.get("arguments_sha256").and_then(Value::as_str) {
                    details.insert("arguments_sha256".to_owned(), json!(hash));
                }
            }
        }
    }
    details
}

fn audit_device_operation(
    state: &ServerState,
    user: &AuthUser,
    device_id: &str,
    op: DeviceOp,
    details: Value,
) {
    let action = format!("device.{}", op.as_str());
    if let Err(error) = state.store.append_audit_event(NewAuditEvent::new(
        user.tenant_id,
        user.id.clone(),
        action,
        "device",
        audit_target(device_id),
        details,
    )) {
        // The operation may already have run on the device; a failed audit write is logged but
        // cannot roll it back.
        tracing::warn!(%error, op = op.as_str(), "failed to append device operation audit");
    }
}

fn dispatch_error_response(error: &DeviceDispatchError) -> Response {
    use DeviceDispatchError as E;
    match error {
        E::Offline => error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            DEVICE_ERROR_OFFLINE,
            "device is offline",
        ),
        E::Busy => error_response(
            StatusCode::CONFLICT,
            DEVICE_ERROR_BUSY,
            "device is busy with another operation",
        ),
        E::ProjectMismatch => error_response(
            StatusCode::CONFLICT,
            DEVICE_ERROR_PROJECT_MISMATCH,
            "device connection is bound to a different project",
        ),
        E::TooLarge => error_response(
            StatusCode::PAYLOAD_TOO_LARGE,
            DEVICE_ERROR_PAYLOAD_TOO_LARGE,
            "device request exceeds the message limit",
        ),
        E::InvalidRequest => error_response(
            StatusCode::BAD_REQUEST,
            DEVICE_ERROR_INVALID_REQUEST,
            "invalid device operation request",
        ),
        E::Timeout => error_response(
            StatusCode::GATEWAY_TIMEOUT,
            DEVICE_ERROR_TIMEOUT,
            "device did not respond before the deadline; the result is unknown",
        ),
        E::ConnectionLost => error_response(
            StatusCode::BAD_GATEWAY,
            DEVICE_ERROR_CONNECTION_LOST,
            "device connection was lost; the result is unknown",
        ),
        E::Replaced => error_response(
            StatusCode::BAD_GATEWAY,
            DEVICE_ERROR_REPLACED,
            "device connection was replaced; the result is unknown",
        ),
        E::Revoked => error_response(
            StatusCode::BAD_GATEWAY,
            DEVICE_ERROR_REVOKED,
            "device was revoked; the result is unknown",
        ),
        E::Protocol => error_response(
            StatusCode::BAD_GATEWAY,
            DEVICE_ERROR_PROTOCOL,
            "device sent an invalid response",
        ),
        E::Internal => internal_error(),
        E::Device { code } => {
            let status = match code.as_str() {
                "fs.not_found" => StatusCode::NOT_FOUND,
                "fs.outside_root" | "fs.denied" | "cua.consent_denied" => StatusCode::FORBIDDEN,
                "fs.too_large" => StatusCode::PAYLOAD_TOO_LARGE,
                "fs.invalid_path" => StatusCode::BAD_REQUEST,
                "cua.timeout" => StatusCode::GATEWAY_TIMEOUT,
                "cua.unavailable" => StatusCode::SERVICE_UNAVAILABLE,
                "cua.result_unknown" => StatusCode::BAD_GATEWAY,
                "op.unsupported" => StatusCode::NOT_IMPLEMENTED,
                _ => StatusCode::BAD_GATEWAY,
            };
            error_response(status, code, device_error_message(code))
        }
    }
}

/// Shared implementation of the four device operation relays: authenticate, require a device
/// owned by this user/tenant (404 for unknown or foreign ids), validate the body, dispatch
/// through the hub, and audit the outcome metadata.
async fn device_operation(
    state: &ServerState,
    headers: &HeaderMap,
    device_id: &str,
    op: DeviceOp,
    body: Body,
) -> Response {
    let user = match require_tool_session(state, headers) {
        Ok(user) => user,
        Err(response) => return response,
    };
    if !crate::device::valid_identifier(device_id, DEVICE_ID_MAX_CHARS) {
        return device_not_found();
    }
    let record = match state.store.get_device(user.tenant_id, &user.id, device_id) {
        Ok(Some(record)) => record,
        Ok(None) => return device_not_found(),
        Err(error) => {
            tracing::error!(%error, "failed to load device for operation");
            return internal_error();
        }
    };
    if record.is_revoked() {
        let details = json!({ "op": op.as_str(), "outcome": "device_revoked" });
        audit_device_operation(state, &user, device_id, op, details);
        return device_revoked();
    }
    let value: Value = match read_json_body(body, DEVICE_OP_BODY_MAX_BYTES).await {
        Ok(value) => value,
        Err(response) => return response,
    };
    let request = match build_operation_request(op, value) {
        Ok(request) => request,
        Err(response) => return response,
    };
    let mut details = operation_audit_details(op, &request);
    let started = tokio::time::Instant::now();
    let key = DeviceHubKey::new(user.tenant_id, user.id.clone(), device_id.to_owned());
    let result = state.devices.dispatch(&key, request).await;
    let outcome = match &result {
        Ok(value) => {
            details.insert("result_bytes".to_owned(), json!(value.to_string().len()));
            "ok".to_owned()
        }
        Err(error) => error.code().to_owned(),
    };
    details.insert("outcome".to_owned(), json!(outcome));
    details.insert(
        "duration_ms".to_owned(),
        json!(u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)),
    );
    audit_device_operation(state, &user, device_id, op, Value::Object(details));
    match result {
        Ok(result) => ok_json(json!({
            "device_id": device_id,
            "op": op.as_str(),
            "result": result,
        })),
        Err(error) => dispatch_error_response(&error),
    }
}

async fn device_fs_list(
    State(state): State<ServerState>,
    headers: HeaderMap,
    Path(device_id): Path<String>,
    body: Body,
) -> Response {
    device_operation(&state, &headers, &device_id, DeviceOp::FsList, body).await
}

async fn device_fs_read(
    State(state): State<ServerState>,
    headers: HeaderMap,
    Path(device_id): Path<String>,
    body: Body,
) -> Response {
    device_operation(&state, &headers, &device_id, DeviceOp::FsRead, body).await
}

async fn device_cua_list(
    State(state): State<ServerState>,
    headers: HeaderMap,
    Path(device_id): Path<String>,
    body: Body,
) -> Response {
    device_operation(&state, &headers, &device_id, DeviceOp::CuaList, body).await
}

async fn device_cua_call(
    State(state): State<ServerState>,
    headers: HeaderMap,
    Path(device_id): Path<String>,
    body: Body,
) -> Response {
    device_operation(&state, &headers, &device_id, DeviceOp::CuaCall, body).await
}

type WsSink = SplitSink<WebSocket, Message>;
type WsStream = SplitStream<WebSocket>;

async fn send_ws_json(sink: &mut WsSink, value: &Value) -> bool {
    let Ok(text) = serde_json::to_string(value) else {
        return false;
    };
    sink.send(Message::Text(text.into())).await.is_ok()
}

async fn close_ws(sink: &mut WsSink, code: u16, reason: &'static str) {
    let _ = sink
        .send(Message::Close(Some(CloseFrame {
            code,
            reason: reason.into(),
        })))
        .await;
}

fn parse_ready(raw: &str, ticket: &TicketRecord) -> Result<(), (u16, &'static str)> {
    let ready: DeviceReadyFrame = serde_json::from_str(raw)
        .map_err(|_| (DEVICE_WS_CLOSE_PROTOCOL_ERROR, "invalid ready frame"))?;
    if ready.v != DEVICE_BRIDGE_PROTOCOL_VERSION
        || ready.protocol != DEVICE_BRIDGE_PROTOCOL_VERSION
        || ready.frame_type != "ready"
    {
        return Err((
            DEVICE_WS_CLOSE_PROTOCOL_ERROR,
            "unsupported protocol version",
        ));
    }
    if ready.device_id != ticket.device_id || ready.project_id != ticket.project_id {
        return Err((DEVICE_WS_CLOSE_DEVICE_REVOKED, "device binding mismatch"));
    }
    if ready.client_version.trim().is_empty()
        || ready.client_version.chars().count() > 128
        || ready.client_version.chars().any(char::is_control)
    {
        return Err((DEVICE_WS_CLOSE_PROTOCOL_ERROR, "invalid client version"));
    }
    if ready.capabilities.len() > 64
        || ready.capabilities.iter().any(|cap| {
            cap.is_empty() || cap.chars().count() > 64 || cap.chars().any(char::is_control)
        })
    {
        return Err((DEVICE_WS_CLOSE_PROTOCOL_ERROR, "invalid capabilities"));
    }
    Ok(())
}

/// Wait for the first valid `ready` frame, bounding the whole handshake by `ready_timeout`.
async fn wait_for_ready(
    sink: &mut WsSink,
    stream: &mut WsStream,
    state: &ServerState,
    ticket: &TicketRecord,
) -> bool {
    let deadline = tokio::time::sleep(state.devices.options().ready_timeout);
    tokio::pin!(deadline);
    loop {
        tokio::select! {
            _ = &mut deadline => {
                close_ws(sink, DEVICE_WS_CLOSE_READY_TIMEOUT, "ready timeout").await;
                return false;
            }
            message = stream.next() => {
                match message {
                    Some(Ok(Message::Text(text))) => {
                        if text.len() as u64 > DEVICE_MAX_MESSAGE_BYTES {
                            close_ws(sink, 1009, "message too large").await;
                            return false;
                        }
                        if let Err((code, reason)) = parse_ready(text.as_str(), ticket) {
                            close_ws(sink, code, reason).await;
                            return false;
                        }
                        return true;
                    }
                    Some(Ok(Message::Binary(_))) => {
                        close_ws(sink, 1003, "binary frames are not supported").await;
                        return false;
                    }
                    Some(Ok(Message::Ping(_))) | Some(Ok(Message::Pong(_))) => {}
                    Some(Ok(Message::Close(_))) | None | Some(Err(_)) => return false,
                }
            }
        }
    }
}

/// Handle one inbound text frame after `ready`.
///
/// `response` frames are validated and complete the matching pending waiter on this connection
/// (late/unknown ids are ignored). `event` frames are accepted and ignored (there is no event
/// consumer in this slice). Anything else is a protocol violation: the caller closes the
/// connection and fails every in-flight request.
fn handle_device_frame(
    raw: &str,
    pending: &crate::device::PendingTable,
) -> Result<(), &'static str> {
    let value: Value = serde_json::from_str(raw).map_err(|_| "invalid json frame")?;
    if value.get("v").and_then(Value::as_u64) != Some(u64::from(DEVICE_BRIDGE_PROTOCOL_VERSION)) {
        return Err("unsupported protocol version");
    }
    match value.get("type").and_then(Value::as_str) {
        Some("event") => Ok(()),
        Some("response") => {
            let response: DeviceResponseFrame =
                serde_json::from_value(value).map_err(|_| "invalid response frame")?;
            let reply = response.validate()?;
            pending.complete(&response.id, reply);
            Ok(())
        }
        _ => Err("unexpected frame after ready"),
    }
}

/// Drive an authenticated device connection: maintain the lifecycle (heartbeat, replacement,
/// revocation), write dispatched request/cancel frames, and route validated `response` frames
/// to the pending waiter with the same id. Whatever ends the loop fails every in-flight request
/// on this connection with the matching stable code; nothing is retried on another connection.
async fn handle_device_socket(
    socket: WebSocket,
    state: ServerState,
    ticket: TicketRecord,
    hello: Value,
) {
    let (mut sink, mut stream) = socket.split();
    if !send_ws_json(&mut sink, &hello).await {
        return;
    }
    if !wait_for_ready(&mut sink, &mut stream, &state, &ticket).await {
        return;
    }
    if !state
        .app
        .auth_store()
        .is_token_digest_active(&ticket.token_digest)
    {
        close_ws(
            &mut sink,
            DEVICE_WS_CLOSE_TOKEN_REVOKED,
            "session token revoked",
        )
        .await;
        return;
    }
    if crate::device::device_is_revoked(
        &state.store,
        ticket.tenant_id,
        &ticket.user_id,
        &ticket.device_id,
    ) {
        close_ws(&mut sink, DEVICE_WS_CLOSE_DEVICE_REVOKED, "device revoked").await;
        return;
    }

    let key = DeviceHubKey::new(
        ticket.tenant_id,
        ticket.user_id.clone(),
        ticket.device_id.clone(),
    );
    let (command_tx, mut command_rx) = mpsc::unbounded_channel();
    let (registration, replaced) =
        state
            .devices
            .register_connection(key.clone(), command_tx, ticket.project_id.clone());
    if let Some(replaced) = replaced {
        let _ = replaced.send(HubCommand::Replaced);
    }
    // Close the revoke-vs-register race: if the revoke handler ran between the pre-register
    // check and this insertion it found no hub entry to notify. Re-checking now (while the
    // entry exists) means any later revoke will always find this connection and signal it.
    if crate::device::device_is_revoked(
        &state.store,
        ticket.tenant_id,
        &ticket.user_id,
        &ticket.device_id,
    ) {
        registration.pending.fail_all(DeviceDispatchError::Revoked);
        close_ws(&mut sink, DEVICE_WS_CLOSE_DEVICE_REVOKED, "device revoked").await;
        state
            .devices
            .remove_connection_if_current(&key, registration.connection_id);
        return;
    }
    tracing::info!(
        tenant_id = ticket.tenant_id,
        user_id = %ticket.user_id,
        device_id = %ticket.device_id,
        "device websocket ready"
    );

    let heartbeat = state.devices.options().heartbeat_interval;
    let read_timeout = state.devices.options().read_timeout;
    let mut ticker = tokio::time::interval_at(tokio::time::Instant::now() + heartbeat, heartbeat);
    ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut last_inbound = tokio::time::Instant::now();
    let mut close: Option<(u16, &'static str)> = None;

    loop {
        tokio::select! {
            _ = ticker.tick() => {
                if last_inbound.elapsed() >= read_timeout {
                    close = Some((DEVICE_WS_CLOSE_HEARTBEAT_TIMEOUT, "heartbeat timeout"));
                    break;
                }
                if !state
                    .app
                    .auth_store()
                    .is_token_digest_active(&ticket.token_digest)
                {
                    close = Some((DEVICE_WS_CLOSE_TOKEN_REVOKED, "session token revoked"));
                    break;
                }
                if crate::device::device_is_revoked(
                    &state.store,
                    ticket.tenant_id,
                    &ticket.user_id,
                    &ticket.device_id,
                ) {
                    close = Some((DEVICE_WS_CLOSE_DEVICE_REVOKED, "device revoked"));
                    break;
                }
                if sink.send(Message::Ping(Bytes::new())).await.is_err() {
                    break;
                }
            }
            command = command_rx.recv() => {
                match command {
                    Some(HubCommand::Replaced) => {
                        close = Some((DEVICE_WS_CLOSE_REPLACED, "connection replaced"));
                        break;
                    }
                    Some(HubCommand::DeviceRevoked) => {
                        close = Some((DEVICE_WS_CLOSE_DEVICE_REVOKED, "device revoked"));
                        break;
                    }
                    Some(HubCommand::Frame(text)) => {
                        if sink.send(Message::Text(text.into())).await.is_err() {
                            break;
                        }
                    }
                    None => break,
                }
            }
            message = stream.next() => {
                last_inbound = tokio::time::Instant::now();
                match message {
                    Some(Ok(Message::Text(text))) => {
                        if text.len() as u64 > DEVICE_MAX_MESSAGE_BYTES {
                            close = Some((1009, "message too large"));
                            break;
                        }
                        if let Err(reason) =
                            handle_device_frame(text.as_str(), &registration.pending)
                        {
                            close = Some((DEVICE_WS_CLOSE_PROTOCOL_ERROR, reason));
                            break;
                        }
                    }
                    Some(Ok(Message::Binary(_))) => {
                        close = Some((1003, "binary frames are not supported"));
                        break;
                    }
                    Some(Ok(Message::Ping(_))) | Some(Ok(Message::Pong(_))) => {}
                    Some(Ok(Message::Close(_))) | None | Some(Err(_)) => break,
                }
            }
        }
    }

    let pending_error = match close {
        Some((DEVICE_WS_CLOSE_REPLACED, _)) => DeviceDispatchError::Replaced,
        Some((DEVICE_WS_CLOSE_DEVICE_REVOKED, _)) => DeviceDispatchError::Revoked,
        Some((DEVICE_WS_CLOSE_PROTOCOL_ERROR, _)) => DeviceDispatchError::Protocol,
        _ => DeviceDispatchError::ConnectionLost,
    };
    registration.pending.fail_all(pending_error);
    if let Some((code, reason)) = close {
        close_ws(&mut sink, code, reason).await;
    }
    state
        .devices
        .remove_connection_if_current(&key, registration.connection_id);
}

/// `GET /ws/device-fs` — ticket-authenticated WebSocket upgrade.
///
/// Contract checks (all before the ticket is consumed): no URL query (credentials never go in
/// the URL), `Sec-WebSocket-Protocol` offers `chiron-device.v2`, `Host` matches the configured
/// audience. The ticket is then consumed atomically (one use even if later checks fail),
/// checked against the bound device's key/revocation state and the issuing session's current
/// validity, and only then upgraded. Invalid/expired/used tickets all get the same 401 body.
async fn device_websocket(
    State(state): State<ServerState>,
    headers: HeaderMap,
    uri: Uri,
    ws: WebSocketUpgrade,
) -> Response {
    if uri.query().is_some() {
        return invalid_request("credentials must not be sent in the websocket URL");
    }
    let offered_subprotocol = headers
        .get_all(SEC_WEBSOCKET_PROTOCOL)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .any(|protocol| protocol.trim() == DEVICE_WS_SUBPROTOCOL);
    if !offered_subprotocol {
        return invalid_request("Sec-WebSocket-Protocol chiron-device.v2 is required");
    }
    let Some(ticket) = bearer_token(&headers) else {
        return unauthorized();
    };
    let host = headers.get(HOST).and_then(|value| value.to_str().ok());
    if !host.is_some_and(|host| crate::device::host_matches_audience(&state.info.audience, host)) {
        return device_ticket_invalid();
    }

    let now = crate::device::now_ms();
    let Some(record) = state.devices.consume_ticket(ticket, now) else {
        return device_ticket_invalid();
    };
    if !audience_and_host_match(&state.info.audience, &record.audience, host) {
        return device_ticket_invalid();
    }
    let device = match state
        .store
        .get_device(record.tenant_id, &record.user_id, &record.device_id)
    {
        Ok(Some(device)) => device,
        Ok(None) => return device_ticket_invalid(),
        Err(error) => {
            tracing::error!(%error, "failed to load device for websocket handshake");
            return internal_error();
        }
    };
    if device.is_revoked() {
        return device_revoked();
    }
    if !device.key_id.eq_ignore_ascii_case(&record.key_id) {
        return device_ticket_invalid();
    }
    if !state
        .app
        .auth_store()
        .is_token_digest_active(&record.token_digest)
    {
        return device_ticket_invalid();
    }

    let hello = json!({
        "v": DEVICE_BRIDGE_PROTOCOL_VERSION,
        "type": "hello",
        "protocol": DEVICE_BRIDGE_PROTOCOL_VERSION,
        "device_id": record.device_id.clone(),
        "project_id": record.project_id.clone(),
        "heartbeat_ms": state.devices.options().heartbeat_ms(),
        "max_message_bytes": DEVICE_MAX_MESSAGE_BYTES,
        "policy_revision": client_policy_revision(&state),
        "capabilities": DEVICE_BRIDGE_CAPABILITIES,
    });
    ws.protocols([DEVICE_WS_SUBPROTOCOL])
        .max_message_size(DEVICE_MAX_MESSAGE_BYTES as usize)
        .max_frame_size(DEVICE_MAX_MESSAGE_BYTES as usize)
        .on_upgrade(move |socket| handle_device_socket(socket, state, record, hello))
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
            post(device_ticket),
        )
        .route(crate::device_contract::DEVICES_PATH, get(list_devices))
        .route(
            crate::device_contract::DEVICE_ITEM_PATH,
            delete(revoke_device),
        )
        .route(
            crate::device_contract::DEVICE_FS_LIST_PATH,
            post(device_fs_list),
        )
        .route(
            crate::device_contract::DEVICE_FS_READ_PATH,
            post(device_fs_read),
        )
        .route(
            crate::device_contract::DEVICE_CUA_LIST_PATH,
            post(device_cua_list),
        )
        .route(
            crate::device_contract::DEVICE_CUA_CALL_PATH,
            post(device_cua_call),
        )
        .route(
            crate::device_contract::DEVICE_WS_PATH,
            get(device_websocket),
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
    fn device_paths_are_the_documented_contract_paths() {
        assert_eq!(
            crate::device_contract::DEVICE_TICKET_PATH,
            "/v1/device-fs/ticket"
        );
        assert_eq!(crate::device_contract::DEVICE_WS_PATH, "/ws/device-fs");
        assert_eq!(crate::device_contract::DEVICES_PATH, "/v1/devices");
        assert_eq!(crate::device_contract::DEVICE_ITEM_PATH, "/v1/devices/{id}");
        assert_eq!(
            crate::device_contract::DEVICE_WS_SUBPROTOCOL,
            "chiron-device.v2"
        );
        assert_eq!(
            crate::device_contract::DEVICE_FS_LIST_PATH,
            "/v1/devices/{id}/fs/list"
        );
        assert_eq!(
            crate::device_contract::DEVICE_FS_READ_PATH,
            "/v1/devices/{id}/fs/read"
        );
        assert_eq!(
            crate::device_contract::DEVICE_CUA_LIST_PATH,
            "/v1/devices/{id}/cua/list"
        );
        assert_eq!(
            crate::device_contract::DEVICE_CUA_CALL_PATH,
            "/v1/devices/{id}/cua/call"
        );
    }

    #[test]
    fn operation_request_builder_applies_boundaries_and_approval_binding() {
        let list = build_operation_request(DeviceOp::FsList, json!({ "root_id": "root-1" }))
            .expect("list");
        assert_eq!(list.project_id, None);
        assert_eq!(list.root_id.as_deref(), Some("root-1"));
        assert_eq!(list.params, json!({ "path": ".", "limit": 200 }));

        let read = build_operation_request(
            DeviceOp::FsRead,
            json!({ "root_id": "root-1", "path": "docs/a.txt", "max_bytes": 16 }),
        )
        .expect("read");
        assert_eq!(
            read.params,
            json!({ "path": "docs/a.txt", "max_bytes": 16 })
        );

        let hash = arguments_sha256(&json!({ "y": 2, "x": 1 }));
        let call = build_operation_request(
            DeviceOp::CuaCall,
            json!({
                "tool": "click",
                "arguments": { "x": 1, "y": 2 },
                "approval": { "scope": "once", "tool": "click", "arguments_sha256": hash }
            }),
        )
        .expect("approved call");
        assert_eq!(call.params["tool"], "click");
        assert_eq!(call.params["consent"]["required"], true);
        assert_eq!(call.params["consent"]["scope"], "once");
        assert_eq!(call.params["consent"]["tool"], "click");
        assert_eq!(call.params["consent"]["arguments_sha256"], hash);

        let oversized_arguments = "x".repeat(DEVICE_CUA_ARGUMENTS_MAX_BYTES + 1);
        for (op, body) in [
            (
                DeviceOp::FsList,
                json!({ "root_id": "root-1", "path": "../escape" }),
            ),
            (
                DeviceOp::FsList,
                json!({ "root_id": "root-1", "path": "/abs" }),
            ),
            (
                DeviceOp::FsList,
                json!({ "root_id": "root-1", "path": "a\\b" }),
            ),
            (DeviceOp::FsList, json!({ "root_id": "root-1", "limit": 0 })),
            (
                DeviceOp::FsList,
                json!({ "root_id": "root-1", "limit": 501 }),
            ),
            (DeviceOp::FsList, json!({ "root_id": "" })),
            (
                DeviceOp::FsList,
                json!({ "root_id": "root-1", "project_id": "bad project" }),
            ),
            (
                DeviceOp::FsList,
                json!({ "root_id": "root-1", "unexpected": true }),
            ),
            (
                DeviceOp::FsRead,
                json!({ "root_id": "root-1", "path": "C:/x" }),
            ),
            (
                DeviceOp::FsRead,
                json!({ "root_id": "root-1", "path": "a\u{0}b" }),
            ),
            (
                DeviceOp::FsRead,
                json!({ "root_id": "root-1", "path": "a.txt", "max_bytes": 0 }),
            ),
            (
                DeviceOp::FsRead,
                json!({ "root_id": "root-1", "path": "a.txt", "max_bytes": 524289 }),
            ),
            (DeviceOp::CuaList, json!({ "project_id": "bad/id" })),
            (
                DeviceOp::CuaCall,
                json!({ "tool": "click", "arguments": { "x": 1 } }),
            ),
            (
                DeviceOp::CuaCall,
                json!({
                    "tool": "click",
                    "arguments": { "x": 1 },
                    "approval": { "scope": "session", "tool": "click", "arguments_sha256": hash }
                }),
            ),
            (
                DeviceOp::CuaCall,
                json!({
                    "tool": "other",
                    "arguments": { "x": 1 },
                    "approval": { "scope": "once", "tool": "click", "arguments_sha256": hash }
                }),
            ),
            (
                DeviceOp::CuaCall,
                json!({
                    "tool": "click",
                    "arguments": { "x": 2 },
                    "approval": { "scope": "once", "tool": "click", "arguments_sha256": hash }
                }),
            ),
            (
                DeviceOp::CuaCall,
                json!({
                    "tool": "click",
                    "arguments": [1, 2],
                    "approval": { "scope": "once", "tool": "click", "arguments_sha256": hash }
                }),
            ),
            (
                DeviceOp::CuaCall,
                json!({
                    "tool": "click",
                    "arguments": { "text": oversized_arguments },
                    "approval": { "scope": "once", "tool": "click", "arguments_sha256": hash }
                }),
            ),
        ] {
            assert!(
                build_operation_request(op, body).is_err(),
                "invalid request accepted for {op:?}"
            );
        }
    }

    #[test]
    fn dispatch_errors_map_to_stable_http_statuses() {
        use crate::device::DeviceDispatchError as E;
        for (error, status) in [
            (E::Offline, StatusCode::SERVICE_UNAVAILABLE),
            (E::Busy, StatusCode::CONFLICT),
            (E::ProjectMismatch, StatusCode::CONFLICT),
            (E::TooLarge, StatusCode::PAYLOAD_TOO_LARGE),
            (E::InvalidRequest, StatusCode::BAD_REQUEST),
            (E::Timeout, StatusCode::GATEWAY_TIMEOUT),
            (E::ConnectionLost, StatusCode::BAD_GATEWAY),
            (E::Replaced, StatusCode::BAD_GATEWAY),
            (E::Revoked, StatusCode::BAD_GATEWAY),
            (E::Protocol, StatusCode::BAD_GATEWAY),
            (E::Internal, StatusCode::INTERNAL_SERVER_ERROR),
            (
                E::Device {
                    code: "fs.not_found".to_owned(),
                },
                StatusCode::NOT_FOUND,
            ),
            (
                E::Device {
                    code: "cua.consent_denied".to_owned(),
                },
                StatusCode::FORBIDDEN,
            ),
            (
                E::Device {
                    code: "op.unsupported".to_owned(),
                },
                StatusCode::NOT_IMPLEMENTED,
            ),
            (
                E::Device {
                    code: "weird.code".to_owned(),
                },
                StatusCode::BAD_GATEWAY,
            ),
        ] {
            assert_eq!(
                dispatch_error_response(&error).status(),
                status,
                "{error:?}"
            );
        }
    }

    #[test]
    fn device_list_item_does_not_leak_public_key_or_user_scope() {
        let record = DeviceRecord {
            tenant_id: 9,
            user_id: "user-secret".to_owned(),
            device_id: "device-1".to_owned(),
            algorithm: "ed25519".to_owned(),
            key_id: "0123456789abcdef0123456789abcdef".to_owned(),
            public_key: "public-key-material".to_owned(),
            created_at: 1,
            updated_at: 2,
            last_seen_at: Some(3),
            revoked_at: None,
            revoked_by: None,
        };
        let service = DeviceService::new(crate::device::DeviceBridgeOptions::default());
        let item = DeviceListItem::from_record(&service, &record);
        let json = serde_json::to_value(&item).expect("serialize device item");
        let object = json.as_object().expect("object");
        assert!(object.contains_key("device_id"));
        assert!(object.contains_key("key_id"));
        assert!(object.contains_key("online"));
        assert!(!object.contains_key("public_key"));
        assert!(!object.contains_key("tenant_id"));
        assert!(!object.contains_key("user_id"));
        assert_eq!(object.get("online"), Some(&Value::Bool(false)));
    }
}
