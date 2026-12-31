//! Wire protocol shared by the native and browser transports.
//!
//! Everything here is transport-agnostic and compiled for every target: auth state, request
//! planning (endpoints and JSON bodies), envelope unwrapping, session DTO conversion,
//! error redaction, and RFC 3339 parsing. Platform transports only move bytes and map
//! runtime errors; they never parse gateway payloads on their own.

use std::fmt;
use std::sync::{Arc, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard};

use chiron_contract::{
    AuthSessionRequest, AuthUser, CreateSessionRequest, MESSAGE_CONTENT_MAX_BYTES,
    SessionListResponse, SessionSummary,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use url::Url;

use crate::admin::{
    ADMIN_AUDIT_MAX_LIMIT, ADMIN_USERS_MAX_LIMIT, AdminUser, AdminUserPage, AdminUserQuery,
    AuditEvent, AuditPage, AuditQuery, ChangeAdminRoleRequest,
};
use crate::agents::{
    AGENT_DESCRIPTION_MAX_CHARS, AGENT_INSTRUCTIONS_MAX_BYTES, AGENT_MODEL_MAX_CHARS,
    AGENT_NAME_MAX_CHARS, AGENT_PAGE_MAX_LIMIT, AGENT_RUN_MESSAGE_MAX_BYTES,
    AGENT_TOOL_NAME_MAX_CHARS, AGENT_TOOLS_MAX_COUNT, AGENT_VISIBILITY_PRIVATE,
    AVAILABLE_AGENT_VISIBILITIES, AgentPage, AgentProfile, AgentQuery, AgentRunResult,
    CreateAgentRequest, UpdateAgentRequest,
};
use crate::attachments::{
    ATTACHMENT_MAX_BYTES, ATTACHMENT_UPLOAD_MAX_BASE64_BYTES, Attachment, AttachmentList,
    MessageAttachment, UploadAttachmentRequest, sanitize_attachment_filename,
    validate_attachment_bytes, validate_attachment_ids, validate_attachment_media_type,
    validate_attachment_record, validate_message_attachment,
};
use crate::client::{
    AVAILABLE_LANGUAGES, AVAILABLE_THEMES, ChangePasswordRequest, DEFAULT_LANGUAGE, DEFAULT_THEME,
    MessageListResponse, MessageSummary, MessageToolCall, ModelProbeResult, ModelProbeStatus,
    ModelProviderInfo, ModelProviderInput, ModelProviderList, ModelProviderRecord, ModelsInfo,
    NotificationDeleteResult, NotificationListResponse, NotificationReadResult,
    NotificationsReadAllResult, PROFILE_NAME_MAX_CHARS, TurnResult, UpdateProfileRequest,
    UsageQuery, UsageSummary, UserPreferences,
};
use crate::config::ClientConfig;
use crate::devices::{Device, DeviceList, RevokeDeviceResult};
use crate::error::ClientError;
use crate::knowledge::{
    AVAILABLE_KNOWLEDGE_FORMATS, CreateKnowledgeBaseRequest, CreateKnowledgeDocumentRequest,
    KNOWLEDGE_CHUNK_MAX_CHARS, KNOWLEDGE_CHUNK_MAX_PER_DOCUMENT, KNOWLEDGE_DESCRIPTION_MAX_CHARS,
    KNOWLEDGE_DOCUMENT_CONTENT_MAX_BYTES, KNOWLEDGE_HEADING_MAX_CHARS,
    KNOWLEDGE_INGEST_ERROR_MAX_CHARS, KNOWLEDGE_INGEST_STATUS_FAILED,
    KNOWLEDGE_INGEST_STATUS_QUEUED, KNOWLEDGE_INGEST_STATUS_RUNNING,
    KNOWLEDGE_INGEST_STATUS_SUCCEEDED, KNOWLEDGE_NAME_MAX_CHARS, KNOWLEDGE_PAGE_MAX_LIMIT,
    KNOWLEDGE_SEARCH_BACKEND_FTS5, KNOWLEDGE_SEARCH_BACKEND_FTS5_LIKE,
    KNOWLEDGE_SEARCH_BACKEND_LIKE, KNOWLEDGE_SEARCH_MAX_CHARS, KNOWLEDGE_SEARCH_MODE_CHUNK,
    KNOWLEDGE_SEARCH_MODE_HYBRID, KNOWLEDGE_SEARCH_MODE_KEYWORD, KNOWLEDGE_SNIPPET_MAX_CHARS,
    KNOWLEDGE_SOURCE_MAX_CHARS, KNOWLEDGE_TAG_MAX_CHARS, KNOWLEDGE_TAGS_MAX_COUNT,
    KNOWLEDGE_TITLE_MAX_CHARS, KnowledgeBase, KnowledgeBasePage, KnowledgeChunk,
    KnowledgeChunkPage, KnowledgeChunkSearchHit, KnowledgeChunkSearchPage,
    KnowledgeChunkSearchQuery, KnowledgeDocument, KnowledgeDocumentPage, KnowledgeDocumentSummary,
    KnowledgeIngestJob, KnowledgeSearchMode, KnowledgeSearchPage, KnowledgeSearchQuery,
    UpdateKnowledgeDocumentRequest,
};
use crate::market::{
    MARKET_CHECKSUM_HEX_CHARS, MARKET_CHECKSUM_PREFIX, MARKET_DESCRIPTION_MAX_CHARS,
    MARKET_ID_MAX_CHARS, MARKET_INSTRUCTIONS_MAX_BYTES, MARKET_NAME_MAX_CHARS,
    MARKET_PAGE_MAX_LIMIT, MARKET_TAG_MAX_CHARS, MARKET_TAGS_MAX_COUNT, MARKET_VERSION_MAX_CHARS,
    MarketEntry, MarketKind, MarketPage, MarketQuery,
};
use crate::media::{
    MEDIA_ALLOWED_TYPES, MEDIA_MAX_BYTES, MEDIA_MAX_FILENAME_CHARS, MEDIA_PAGE_MAX_LIMIT,
    MEDIA_UPLOAD_MAX_BASE64_BYTES, MediaAsset, MediaContent, MediaPage, MediaQuery,
    UploadMediaRequest, base64_decode_strict,
};
use crate::memory::{
    MemoryCreateRequest, MemoryItem, MemoryKind, MemoryListResponse, MemoryPurgeRequest,
    MemoryQuery, MemoryScope, MemoryUpdateRequest,
};
use crate::server_meta::ServerMeta;
use crate::skills::{
    CreateSkillRequest, SKILL_DESCRIPTION_MAX_CHARS, SKILL_INSTRUCTIONS_MAX_BYTES,
    SKILL_NAME_MAX_CHARS, SKILL_PAGE_MAX_LIMIT, SKILL_SOURCE_MAX_CHARS, SKILL_TAG_MAX_CHARS,
    SKILL_TAGS_MAX_COUNT, Skill, SkillPage, SkillQuery, UpdateSkillRequest,
};
use crate::workspace::{
    WORKSPACE_GIT_MAX_DIFF_BYTES, WORKSPACE_GIT_MAX_STATUS_ENTRIES, WORKSPACE_SEARCH_MAX_DEPTH,
    WORKSPACE_SEARCH_MAX_FILES, WORKSPACE_SEARCH_MAX_LIMIT, WORKSPACE_SEARCH_MAX_QUERY_BYTES,
    WorkspaceFile, WorkspaceGitDiff, WorkspaceGitStatus, WorkspaceSearchMatchKind,
    WorkspaceSearchQuery, WorkspaceSearchResults, WorkspaceTree,
};

/// Path of the auth session endpoint.
pub(crate) const AUTH_SESSION_PATH: [&str; 3] = ["v1", "auth", "session"];
/// Path of the unauthenticated server discovery endpoint.
pub(crate) const SERVER_META_PATH: [&str; 2] = ["v1", "meta"];
/// Path of the current user's profile endpoint.
pub(crate) const AUTH_PROFILE_PATH: [&str; 3] = ["v1", "auth", "profile"];
/// Path of the current user's password endpoint.
pub(crate) const AUTH_PASSWORD_PATH: [&str; 3] = ["v1", "auth", "password"];
/// Path of the session collection endpoint.
pub(crate) const SESSIONS_PATH: [&str; 2] = ["v1", "sessions"];
/// Path of the current-user preferences endpoint.
pub(crate) const PREFERENCES_PATH: [&str; 2] = ["v1", "preferences"];
/// Path of the current-user token usage endpoint.
pub(crate) const USAGE_PATH: [&str; 2] = ["v1", "usage"];
/// Path of the current-user system notifications endpoint.
pub(crate) const NOTIFICATIONS_PATH: [&str; 2] = ["v1", "notifications"];
/// Path of the current-user manual memory endpoint.
pub(crate) const MEMORIES_PATH: [&str; 2] = ["v1", "memories"];
/// Path of the read-only Models endpoint.
pub(crate) const MODELS_PATH: [&str; 2] = ["v1", "models"];
/// Path of the deployment-level provider registry.
pub(crate) const MODELS_PROVIDERS_PATH: [&str; 3] = ["v1", "models", "providers"];
/// Path of the current user's agent profiles endpoint.
pub(crate) const AGENTS_PATH: [&str; 2] = ["v1", "agents"];
/// Path of the current user's media assets endpoint.
pub(crate) const MEDIA_PATH: [&str; 2] = ["v1", "media"];
/// Path of the SSE endpoint.
pub(crate) const EVENTS_PATH: [&str; 2] = ["v1", "events"];
/// MIME type required for an SSE response.
pub(crate) const EVENT_STREAM_MIME: &str = "text/event-stream";
/// Header used to resume an SSE stream after a clean EOF.
pub(crate) const LAST_EVENT_ID_HEADER: &str = "last-event-id";
const MAX_SERVER_MESSAGE_CHARS: usize = 240;
const MAX_ERROR_CODE_CHARS: usize = 64;
const REDACTED: &str = "[REDACTED]";
/// Lower-case prefixes of well-known credential formats, plus the gateway's own tokens.
const TOKEN_PREFIXES: [&str; 15] = [
    "chiron_",
    "sk-",
    "pk-",
    "ghp_",
    "gho_",
    "ghu_",
    "ghs_",
    "ghr_",
    "github_pat_",
    "xoxb-",
    "xoxp-",
    "xoxa-",
    "xoxr-",
    "akia",
    "asia",
];

/// A session token. `Debug` never reveals its value.
#[derive(Clone)]
pub(crate) struct Token(String);

impl Token {
    /// Wrap an already validated token.
    pub(crate) fn new(value: String) -> Self {
        Self(value)
    }

    /// A token must be non-empty visible ASCII: it is placed in an HTTP header value.
    pub(crate) fn is_valid(value: &str) -> bool {
        !value.is_empty() && value.bytes().all(|byte| (0x21..=0x7E).contains(&byte))
    }

    /// The raw token value, for the `Authorization` header only.
    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }

    /// The `Authorization` header value that carries this token.
    pub(crate) fn bearer_value(&self) -> String {
        format!("Bearer {}", self.0)
    }
}

impl fmt::Debug for Token {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(REDACTED)
    }
}

/// Session token storage shared by clones of a client, on every target.
#[derive(Clone, Default)]
pub(crate) struct AuthState {
    token: Arc<RwLock<Option<Token>>>,
    persistence: Option<Arc<dyn crate::TokenPersistence>>,
}

impl AuthState {
    /// An empty auth state (no token held).
    #[cfg(any(target_arch = "wasm32", test))]
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Build auth state backed by optional encrypted token persistence.
    pub(crate) fn with_persistence(
        persistence: Option<Arc<dyn crate::TokenPersistence>>,
    ) -> Result<Self, ClientError> {
        let state = Self {
            persistence,
            ..Self::default()
        };
        if let Some(persistence) = &state.persistence
            && let Some(raw) = persistence.load()?
        {
            if raw.is_empty() {
                return Err(ClientError::InvalidResponse(
                    "persisted session token is empty".to_owned(),
                ));
            }
            *state.write() = Some(Token::new(raw));
        }
        Ok(state)
    }

    fn persist_save(&self, token: &Token) {
        if let Some(persistence) = &self.persistence {
            let _ = persistence.save(token.as_str());
        }
    }

    fn persist_clear(&self) {
        if let Some(persistence) = &self.persistence {
            let _ = persistence.clear();
        }
    }

    fn read(&self) -> RwLockReadGuard<'_, Option<Token>> {
        self.token.read().unwrap_or_else(PoisonError::into_inner)
    }

    fn write(&self) -> RwLockWriteGuard<'_, Option<Token>> {
        self.token.write().unwrap_or_else(PoisonError::into_inner)
    }

    /// Clone the currently held token, if any.
    pub(crate) fn token(&self) -> Option<Token> {
        self.read().clone()
    }

    /// Replace the held token.
    pub(crate) fn set(&self, token: Token) {
        self.persist_save(&token);
        *self.write() = Some(token);
    }

    /// Remove and return the held token.
    pub(crate) fn take(&self) -> Option<Token> {
        let taken = self.write().take();
        if taken.is_some() {
            self.persist_clear();
        }
        taken
    }

    /// Drop the stored token only if it is still the token a failed request used.
    pub(crate) fn clear_if(&self, used: &Token) {
        let mut guard = self.write();
        if guard.as_ref().is_some_and(|current| current.0 == used.0) {
            *guard = None;
            drop(guard);
            self.persist_clear();
        }
    }

    /// Whether a token is currently held (local check only).
    pub(crate) fn is_authenticated(&self) -> bool {
        self.read().is_some()
    }

    /// Store the token issued by a successful login/bootstrap and return the user.
    ///
    /// An empty token is rejected without changing the held token.
    pub(crate) fn store_issued_token(
        &self,
        token: String,
        user: AuthUser,
    ) -> Result<AuthUser, ClientError> {
        if token.is_empty() {
            return Err(ClientError::InvalidResponse(
                "auth response is missing a token".to_owned(),
            ));
        }
        self.set(Token::new(token));
        Ok(user)
    }

    /// Map a non-success HTTP status and its bounded error body to [`ClientError`].
    ///
    /// A 401 clears the token only when it is the token the request used, so a rejected
    /// login or a stale concurrent request never discards a newer session. Only redacted,
    /// truncated error text and a sanitized code leave this function.
    pub(crate) fn map_http_error(
        &self,
        status: u16,
        body: Option<&[u8]>,
        used_token: Option<&Token>,
        extra_secrets: &[&str],
    ) -> ClientError {
        let current = self.token();
        let mut secrets: Vec<&str> = Vec::new();
        if let Some(token) = current.as_ref() {
            secrets.push(token.as_str());
        }
        if let Some(token) = used_token
            && !secrets.contains(&token.as_str())
        {
            secrets.push(token.as_str());
        }
        secrets.extend_from_slice(extra_secrets);

        let (code, message) = match body {
            Some(body) => parse_error_body(body, &secrets),
            None => (None, None),
        };

        if status == 401 {
            if let Some(token) = used_token {
                self.clear_if(token);
            }
            return ClientError::Unauthenticated(
                message.unwrap_or_else(|| "authentication required".to_owned()),
            );
        }
        ClientError::HttpStatus {
            status,
            code,
            message,
        }
    }

    /// Map a non-success response to a login request (which never sends a bearer token).
    ///
    /// A 401 carrying a stable `two_factor_*` login code is returned as
    /// [`ClientError::HttpStatus`] so callers can ask for the second factor or explain why
    /// it was rejected. Other 401s keep the historical [`ClientError::Unauthenticated`]
    /// mapping. No token is ever cleared here: login requests carry no token, so a failed
    /// login must leave an already-held session untouched.
    pub(crate) fn map_login_http_error(
        &self,
        status: u16,
        body: Option<&[u8]>,
        extra_secrets: &[&str],
    ) -> ClientError {
        if status == 401 {
            let current = self.token();
            let mut secrets: Vec<&str> = Vec::new();
            if let Some(token) = current.as_ref() {
                secrets.push(token.as_str());
            }
            secrets.extend_from_slice(extra_secrets);
            if let Some(error) =
                crate::two_factor::second_factor_login_error(status, body, &secrets)
            {
                return error;
            }
        }
        self.map_http_error(status, body, None, extra_secrets)
    }
}

/// How a request obtains its bearer token.
#[derive(Clone, Copy)]
pub(crate) enum RequestAuth<'a> {
    /// Send no `Authorization` header (local bootstrap and server discovery).
    None,
    /// Send no `Authorization` header for password login. A 401 keeps its stable
    /// `two_factor_*` code as [`ClientError::HttpStatus`] and never clears a held token.
    Login,
    /// Use the token currently held by the client, failing locally if there is none.
    Stored,
    /// Use a specific token (logout, after taking it out of the shared state).
    Token(&'a Token),
}

impl RequestAuth<'_> {
    /// Resolve this request's auth mode against the shared token state.
    pub(crate) fn resolve(self, auth: &AuthState) -> Result<Option<Token>, ClientError> {
        match self {
            Self::None | Self::Login => Ok(None),
            Self::Stored => match auth.token() {
                Some(token) => Ok(Some(token)),
                None => Err(ClientError::Unauthenticated(
                    "no session token is held".to_owned(),
                )),
            },
            Self::Token(token) => Ok(Some(token.clone())),
        }
    }
}

/// Endpoint URL for auth session operations (`/v1/auth/session`).
pub(crate) fn auth_endpoint(config: &ClientConfig) -> Url {
    config.endpoint_url(&AUTH_SESSION_PATH)
}

/// Endpoint URL for unauthenticated server discovery (`/v1/meta`).
pub(crate) fn server_meta_endpoint(config: &ClientConfig) -> Url {
    config.endpoint_url(&SERVER_META_PATH)
}

/// Endpoint URL for the current user's profile (`/v1/auth/profile`).
pub(crate) fn profile_endpoint(config: &ClientConfig) -> Url {
    config.endpoint_url(&AUTH_PROFILE_PATH)
}

/// Endpoint URL for the current user's password (`/v1/auth/password`).
pub(crate) fn password_endpoint(config: &ClientConfig) -> Url {
    config.endpoint_url(&AUTH_PASSWORD_PATH)
}

/// Endpoint URL for the session collection (`/v1/sessions`).
pub(crate) fn sessions_endpoint(config: &ClientConfig) -> Url {
    config.endpoint_url(&SESSIONS_PATH)
}

/// Endpoint URL for one session (`/v1/sessions/{id}`, id percent-encoded).
pub(crate) fn session_endpoint(config: &ClientConfig, id: &str) -> Url {
    config.endpoint_url(&["v1", "sessions", id])
}

/// Endpoint URL for the current user's preferences (`/v1/preferences`).
pub(crate) fn preferences_endpoint(config: &ClientConfig) -> Url {
    config.endpoint_url(&PREFERENCES_PATH)
}

/// Endpoint URL for the current user's token usage (`/v1/usage?from=&to=`).
///
/// Only the requested bounds are appended, using form-url encoding; with no bounds the URL
/// carries no query string at all.
pub(crate) fn usage_endpoint(config: &ClientConfig, query: &UsageQuery) -> Url {
    let mut url = config.endpoint_url(&USAGE_PATH);
    if query.from.is_some() || query.to.is_some() {
        let mut pairs = url.query_pairs_mut();
        if let Some(from) = query.from {
            pairs.append_pair("from", &from.to_string());
        }
        if let Some(to) = query.to {
            pairs.append_pair("to", &to.to_string());
        }
    }
    url
}

/// Endpoint URL for the gateway's read-only provider configuration (`/v1/models`).
pub(crate) fn models_endpoint(config: &ClientConfig) -> Url {
    config.endpoint_url(&MODELS_PATH)
}

/// Endpoint URL for a real provider probe (`/v1/models/probe`).
pub(crate) fn models_probe_endpoint(config: &ClientConfig) -> Url {
    config.endpoint_url(&["v1", "models", "probe"])
}

/// JSON body of `POST /v1/models/probe`; the gateway currently ignores the body, and an empty
/// object keeps the request shape explicit and valid JSON.
pub(crate) fn probe_models_body() -> Result<Vec<u8>, ClientError> {
    Ok(b"{}".to_vec())
}

/// Endpoint URL for the deployment-level provider registry (`/v1/models/providers`).
pub(crate) fn providers_endpoint(config: &ClientConfig) -> Url {
    config.endpoint_url(&MODELS_PROVIDERS_PATH)
}

/// Endpoint URL for one provider (`/v1/models/providers/{id}`, id percent-encoded).
pub(crate) fn provider_endpoint(config: &ClientConfig, id: &str) -> Url {
    config.endpoint_url(&["v1", "models", "providers", id])
}

/// Endpoint URL for setting one provider as default (`.../{id}/default`).
pub(crate) fn provider_default_endpoint(config: &ClientConfig, id: &str) -> Url {
    config.endpoint_url(&["v1", "models", "providers", id, "default"])
}

/// Endpoint URL for probing one registered provider (`.../{id}/probe`).
pub(crate) fn provider_probe_endpoint(config: &ClientConfig, id: &str) -> Url {
    config.endpoint_url(&["v1", "models", "providers", id, "probe"])
}

/// JSON body for creating / updating a registered provider.
pub(crate) fn provider_body(input: &ModelProviderInput) -> Result<Vec<u8>, ClientError> {
    serialize_request_body(input)
}

/// Endpoint URL for the signed-in user's notifications
/// (`/v1/notifications?limit=&offset=[&unread=true]`).
///
/// `limit` and `offset` are always sent; `unread=true` is appended only when the unread filter
/// is requested, so a request without the filter has no `unread` query parameter at all.
pub(crate) fn notifications_page_endpoint(
    config: &ClientConfig,
    limit: u32,
    offset: u32,
    unread_only: bool,
) -> Url {
    let mut url = config.endpoint_url(&NOTIFICATIONS_PATH);
    {
        let mut pairs = url.query_pairs_mut();
        pairs
            .append_pair("limit", &limit.to_string())
            .append_pair("offset", &offset.to_string());
        if unread_only {
            pairs.append_pair("unread", "true");
        }
    }
    url
}

/// Endpoint URL for marking one notification read
/// (`/v1/notifications/{id}/read`, id percent-encoded as one path segment).
pub(crate) fn notification_read_endpoint(config: &ClientConfig, notification_id: &str) -> Url {
    config.endpoint_url(&["v1", "notifications", notification_id, "read"])
}

/// Endpoint URL for marking all notifications read (`/v1/notifications/read-all`).
pub(crate) fn notifications_read_all_endpoint(config: &ClientConfig) -> Url {
    config.endpoint_url(&["v1", "notifications", "read-all"])
}

/// Endpoint URL for deleting one notification
/// (`/v1/notifications/{id}`, id percent-encoded as one path segment).
pub(crate) fn notification_item_endpoint(config: &ClientConfig, notification_id: &str) -> Url {
    config.endpoint_url(&["v1", "notifications", notification_id])
}

/// Endpoint URL for clearing the signed-in user's read notifications
/// (`/v1/notifications/clear-read`).
pub(crate) fn notifications_clear_read_endpoint(config: &ClientConfig) -> Url {
    config.endpoint_url(&["v1", "notifications", "clear-read"])
}

/// Endpoint URL for clearing all of the signed-in user's notifications
/// (`/v1/notifications/clear-all`).
pub(crate) fn notifications_clear_all_endpoint(config: &ClientConfig) -> Url {
    config.endpoint_url(&["v1", "notifications", "clear-all"])
}

/// Endpoint URL for the current user's memory page:
/// `(/v1/memories?limit=&offset=[&kind=][&scope=][&session_id=][&q=])`.
///
/// `limit` and `offset` are always sent; other filters only when present. Every value is
/// percent-encoded through `query_pairs_mut`. A blank keyword is omitted.
pub(crate) fn memories_endpoint(config: &ClientConfig, query: &MemoryQuery) -> Url {
    let mut url = config.endpoint_url(&MEMORIES_PATH);
    {
        let mut pairs = url.query_pairs_mut();
        pairs
            .append_pair("limit", &query.limit.to_string())
            .append_pair("offset", &query.offset.to_string());
        if let Some(kind) = query.kind {
            pairs.append_pair("kind", kind.as_str());
        }
        if let Some(scope) = query.scope {
            pairs.append_pair("scope", scope.as_str());
        }
        if let Some(session_id) = &query.session_id {
            pairs.append_pair("session_id", session_id);
        }
        if let Some(search) = query
            .search
            .as_deref()
            .map(str::trim)
            .filter(|search| !search.is_empty())
        {
            pairs.append_pair("q", search);
        }
    }
    url
}

/// Endpoint URL for one memory (`/v1/memories/{id}`, id percent-encoded as one segment).
pub(crate) fn memory_endpoint(config: &ClientConfig, id: &str) -> Url {
    config.endpoint_url(&["v1", "memories", id])
}

/// Endpoint URL for the memory collection without query parameters (`POST /v1/memories`).
pub(crate) fn memories_collection_endpoint(config: &ClientConfig) -> Url {
    config.endpoint_url(&MEMORIES_PATH)
}

/// Endpoint URL for purging the current user's memories (`/v1/memories/purge`).
pub(crate) fn memories_purge_endpoint(config: &ClientConfig) -> Url {
    config.endpoint_url(&["v1", "memories", "purge"])
}

/// Endpoint URL for a page of the signed-in user's skills
/// (`/v1/skills?limit=&offset=[&q=][&enabled=true|false]`).
pub(crate) fn skills_endpoint(config: &ClientConfig, query: &SkillQuery) -> Url {
    let mut url = skills_collection_endpoint(config);
    {
        let mut pairs = url.query_pairs_mut();
        pairs
            .append_pair("limit", &query.limit.to_string())
            .append_pair("offset", &query.offset.to_string());
        if let Some(search) = query
            .search
            .as_deref()
            .filter(|value| !value.trim().is_empty())
        {
            pairs.append_pair("q", search);
        }
        if let Some(enabled) = query.enabled {
            pairs.append_pair("enabled", if enabled { "true" } else { "false" });
        }
    }
    url
}

/// Endpoint URL of the skills collection (`/v1/skills`).
pub(crate) fn skills_collection_endpoint(config: &ClientConfig) -> Url {
    config.endpoint_url(&["v1", "skills"])
}

/// Endpoint URL of one skill (`/v1/skills/{id}`, id percent-encoded).
pub(crate) fn skill_endpoint(config: &ClientConfig, id: &str) -> Url {
    config.endpoint_url(&["v1", "skills", id])
}

/// Endpoint URL for one page of the deployment-configured local Market catalog
/// (`/v1/market/catalog?limit=&offset=[&q=][&kind=]`).
pub(crate) fn market_catalog_endpoint(config: &ClientConfig, query: &MarketQuery) -> Url {
    let mut url = config.endpoint_url(&["v1", "market", "catalog"]);
    {
        let mut pairs = url.query_pairs_mut();
        pairs
            .append_pair("limit", &query.limit.to_string())
            .append_pair("offset", &query.offset.to_string());
        if let Some(search) = query
            .search
            .as_deref()
            .map(str::trim)
            .filter(|search| !search.is_empty())
        {
            pairs.append_pair("q", search);
        }
        if let Some(kind) = query.kind {
            pairs.append_pair("kind", kind.as_str());
        }
    }
    url
}

/// Endpoint URL for installing one Market entry (`/v1/market/items/{id}/install`).
pub(crate) fn market_install_endpoint(config: &ClientConfig, id: &str) -> Url {
    config.endpoint_url(&["v1", "market", "items", id, "install"])
}

/// JSON body for `POST /v1/market/items/{id}/install`; installation takes its data from the
/// gateway's configured index and accepts no client-supplied fields.
pub(crate) fn install_market_item_body() -> Result<Vec<u8>, ClientError> {
    Ok(b"{}".to_vec())
}

/// Endpoint URL for a page of the signed-in user's agent profiles
/// (`/v1/agents?limit=&offset=[&q=][&enabled=true|false]`).
pub(crate) fn agents_endpoint(config: &ClientConfig, query: &AgentQuery) -> Url {
    let mut url = agents_collection_endpoint(config);
    {
        let mut pairs = url.query_pairs_mut();
        pairs
            .append_pair("limit", &query.limit.to_string())
            .append_pair("offset", &query.offset.to_string());
        if let Some(search) = query
            .search
            .as_deref()
            .filter(|value| !value.trim().is_empty())
        {
            pairs.append_pair("q", search);
        }
        if let Some(enabled) = query.enabled {
            pairs.append_pair("enabled", if enabled { "true" } else { "false" });
        }
    }
    url
}

/// Endpoint URL of the agents collection (`/v1/agents`).
pub(crate) fn agents_collection_endpoint(config: &ClientConfig) -> Url {
    config.endpoint_url(&AGENTS_PATH)
}

/// Endpoint URL of one agent profile (`/v1/agents/{id}`, id percent-encoded).
pub(crate) fn agent_endpoint(config: &ClientConfig, id: &str) -> Url {
    config.endpoint_url(&["v1", "agents", id])
}

/// Endpoint URL for a one-shot agent run (`/v1/agents/{id}/run`).
pub(crate) fn agent_run_endpoint(config: &ClientConfig, id: &str) -> Url {
    config.endpoint_url(&["v1", "agents", id, "run"])
}

/// Endpoint URL for a page of the signed-in user's media metadata
/// (`/v1/media?limit=&offset=[&media_type=...]`).
pub(crate) fn media_endpoint(config: &ClientConfig, query: &MediaQuery) -> Url {
    let mut url = media_collection_endpoint(config);
    {
        let mut pairs = url.query_pairs_mut();
        pairs
            .append_pair("limit", &query.limit.to_string())
            .append_pair("offset", &query.offset.to_string());
        if let Some(media_type) = query
            .media_type
            .as_deref()
            .filter(|value| !value.trim().is_empty())
        {
            pairs.append_pair("media_type", media_type);
        }
    }
    url
}

/// Endpoint URL of the media collection (`/v1/media`).
pub(crate) fn media_collection_endpoint(config: &ClientConfig) -> Url {
    config.endpoint_url(&MEDIA_PATH)
}

/// Endpoint URL of one media asset (`/v1/media/{id}`, id percent-encoded).
pub(crate) fn media_item_endpoint(config: &ClientConfig, id: &str) -> Url {
    config.endpoint_url(&["v1", "media", id])
}

/// Endpoint URL for one media asset's content (`/v1/media/{id}/content`, id percent-encoded).
pub(crate) fn media_content_endpoint(config: &ClientConfig, id: &str) -> Url {
    config.endpoint_url(&["v1", "media", id, "content"])
}

/// Endpoint URL for a page of tenant users (`/v1/admin/users?limit=&offset=[&q=]`).
///
/// The search string is sent as a form-url-encoded `q` only when it is non-blank; the rest
/// of the search string is trimmed. Pagination is always sent.
pub(crate) fn admin_users_endpoint(config: &ClientConfig, query: &AdminUserQuery) -> Url {
    let mut url = admin_users_collection_endpoint(config);
    {
        let mut pairs = url.query_pairs_mut();
        pairs
            .append_pair("limit", &query.limit.to_string())
            .append_pair("offset", &query.offset.to_string());
        if let Some(search) = query
            .search
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            pairs.append_pair("q", search);
        }
    }
    url
}

/// Endpoint URL of the admin users collection (`/v1/admin/users`).
pub(crate) fn admin_users_collection_endpoint(config: &ClientConfig) -> Url {
    config.endpoint_url(&["v1", "admin", "users"])
}

/// Endpoint URL of one admin-managed user (`/v1/admin/users/{id}`, id percent-encoded).
pub(crate) fn admin_user_endpoint(config: &ClientConfig, id: &str) -> Url {
    config.endpoint_url(&["v1", "admin", "users", id])
}

/// Endpoint URL for a page of the tenant audit log (`/v1/admin/audit?limit=&offset=`).
pub(crate) fn admin_audit_endpoint(config: &ClientConfig, query: &AuditQuery) -> Url {
    let mut url = admin_audit_collection_endpoint(config);
    {
        let mut pairs = url.query_pairs_mut();
        pairs
            .append_pair("limit", &query.limit.to_string())
            .append_pair("offset", &query.offset.to_string());
    }
    url
}

/// Endpoint URL of the tenant audit collection (`/v1/admin/audit`).
pub(crate) fn admin_audit_collection_endpoint(config: &ClientConfig) -> Url {
    config.endpoint_url(&["v1", "admin", "audit"])
}

/// JSON body for `PATCH /v1/admin/users/{id}`: exactly `{"role":"..."}`.
///
/// The role is trimmed; an empty role is not sent (the gateway rejects it with 400).
pub(crate) fn change_admin_role_body(role: &str) -> Result<Vec<u8>, ClientError> {
    let trimmed = role.trim();
    if trimmed.is_empty() {
        return Err(ClientError::Config(
            "admin role must not be empty".to_owned(),
        ));
    }
    serialize_request_body(&ChangeAdminRoleRequest::new(trimmed))
}

/// Endpoint URL of the signed-in user's devices (`/v1/devices`).
pub(crate) fn devices_endpoint(config: &ClientConfig) -> Url {
    config.endpoint_url(&["v1", "devices"])
}

/// Endpoint URL of one device (`/v1/devices/{id}`, id percent-encoded as one path segment).
pub(crate) fn device_endpoint(config: &ClientConfig, id: &str) -> Url {
    config.endpoint_url(&["v1", "devices", id])
}

/// Reject a blank device id locally; every other value is encoded and decided by the server.
pub(crate) fn ensure_device_id(device_id: &str) -> Result<(), ClientError> {
    if device_id.trim().is_empty() {
        return Err(ClientError::Config(
            "device id must not be empty".to_owned(),
        ));
    }
    Ok(())
}

/// Endpoint URL for a page of the signed-in user's knowledge bases
/// (`/v1/knowledge/bases?limit=&offset=[&q=]`).
pub(crate) fn knowledge_bases_endpoint(
    config: &ClientConfig,
    limit: u32,
    offset: u32,
    search: Option<&str>,
) -> Url {
    let mut url = knowledge_bases_collection_endpoint(config);
    {
        let mut pairs = url.query_pairs_mut();
        pairs
            .append_pair("limit", &limit.to_string())
            .append_pair("offset", &offset.to_string());
        if let Some(search) = search.filter(|value| !value.trim().is_empty()) {
            pairs.append_pair("q", search);
        }
    }
    url
}

/// Endpoint URL of the knowledge base collection (`/v1/knowledge/bases`).
pub(crate) fn knowledge_bases_collection_endpoint(config: &ClientConfig) -> Url {
    config.endpoint_url(&["v1", "knowledge", "bases"])
}

/// Endpoint URL of one knowledge base (`/v1/knowledge/bases/{kb_id}`, id percent-encoded).
pub(crate) fn knowledge_base_endpoint(config: &ClientConfig, kb_id: &str) -> Url {
    config.endpoint_url(&["v1", "knowledge", "bases", kb_id])
}

/// Endpoint URL for a page of document summaries in one knowledge base
/// (`/v1/knowledge/bases/{kb_id}/documents?limit=&offset=[&q=]`).
pub(crate) fn knowledge_documents_endpoint(
    config: &ClientConfig,
    kb_id: &str,
    limit: u32,
    offset: u32,
    search: Option<&str>,
) -> Url {
    let mut url = config.endpoint_url(&["v1", "knowledge", "bases", kb_id, "documents"]);
    {
        let mut pairs = url.query_pairs_mut();
        pairs
            .append_pair("limit", &limit.to_string())
            .append_pair("offset", &offset.to_string());
        if let Some(search) = search.filter(|value| !value.trim().is_empty()) {
            pairs.append_pair("q", search);
        }
    }
    url
}

/// Endpoint URL of the document collection under one knowledge base
/// (`/v1/knowledge/bases/{kb_id}/documents`, kb id percent-encoded).
pub(crate) fn knowledge_documents_collection_endpoint(config: &ClientConfig, kb_id: &str) -> Url {
    config.endpoint_url(&["v1", "knowledge", "bases", kb_id, "documents"])
}

/// Endpoint URL of one document (`/v1/knowledge/bases/{kb_id}/documents/{doc_id}`).
pub(crate) fn knowledge_document_endpoint(config: &ClientConfig, kb_id: &str, doc_id: &str) -> Url {
    config.endpoint_url(&["v1", "knowledge", "bases", kb_id, "documents", doc_id])
}

/// Endpoint URL for ingesting / reading the latest ingest job of one document
/// (`/v1/knowledge/documents/{doc_id}/ingest`).
pub(crate) fn knowledge_document_ingest_endpoint(config: &ClientConfig, doc_id: &str) -> Url {
    config.endpoint_url(&["v1", "knowledge", "documents", doc_id, "ingest"])
}

/// Endpoint URL for one ingest job (`/v1/knowledge/ingest-jobs/{job_id}`).
pub(crate) fn knowledge_ingest_job_endpoint(config: &ClientConfig, job_id: &str) -> Url {
    config.endpoint_url(&["v1", "knowledge", "ingest-jobs", job_id])
}

/// Endpoint URL for one page of a document's chunks
/// (`/v1/knowledge/documents/{doc_id}/chunks?limit=&offset=`).
pub(crate) fn knowledge_document_chunks_endpoint(
    config: &ClientConfig,
    doc_id: &str,
    limit: u32,
    offset: u32,
) -> Url {
    let mut url = config.endpoint_url(&["v1", "knowledge", "documents", doc_id, "chunks"]);
    url.query_pairs_mut()
        .append_pair("limit", &limit.to_string())
        .append_pair("offset", &offset.to_string());
    url
}

/// Endpoint URL for chunk-level search (`/v1/knowledge/search`).
pub(crate) fn knowledge_chunk_search_endpoint(config: &ClientConfig) -> Url {
    config.endpoint_url(&["v1", "knowledge", "search"])
}

/// Endpoint URL for keyword search
/// (`/v1/knowledge/search?q=&limit=&offset=[&kb_id=]`).
pub(crate) fn knowledge_search_endpoint(
    config: &ClientConfig,
    query: &KnowledgeSearchQuery,
) -> Url {
    let mut url = config.endpoint_url(&["v1", "knowledge", "search"]);
    {
        let mut pairs = url.query_pairs_mut();
        pairs.append_pair("q", &query.query);
        if let Some(kb_id) = query
            .kb_id
            .as_deref()
            .filter(|value| !value.trim().is_empty())
        {
            pairs.append_pair("kb_id", kb_id);
        }
        pairs
            .append_pair("limit", &query.limit.to_string())
            .append_pair("offset", &query.offset.to_string());
    }
    url
}

/// Endpoint URL for a workspace directory listing
/// (`/v1/workspace/tree?path=&depth=&limit=`).
///
/// The relative path is appended as a single percent-encoded query value, so it can neither
/// add path segments nor inject additional query parameters.
pub(crate) fn workspace_tree_endpoint(
    config: &ClientConfig,
    path: &str,
    depth: u32,
    limit: u32,
) -> Url {
    let mut url = config.endpoint_url(&["v1", "workspace", "tree"]);
    url.query_pairs_mut()
        .append_pair("path", path)
        .append_pair("depth", &depth.to_string())
        .append_pair("limit", &limit.to_string());
    url
}

/// Endpoint URL for a workspace text preview (`/v1/workspace/file?path=`).
///
/// The relative path is appended as a single percent-encoded query value.
pub(crate) fn workspace_file_endpoint(config: &ClientConfig, path: &str) -> Url {
    let mut url = config.endpoint_url(&["v1", "workspace", "file"]);
    url.query_pairs_mut().append_pair("path", path);
    url
}

/// Endpoint URL for a workspace search
/// (`/v1/workspace/search?query=&path=&depth=&limit=&case_sensitive=`).
///
/// Every value is appended with `query_pairs_mut`, so the literal query and relative path
/// are percent-encoded as single values and cannot inject extra parameters or path
/// segments.
pub(crate) fn workspace_search_endpoint(
    config: &ClientConfig,
    query: &WorkspaceSearchQuery,
) -> Url {
    let mut url = config.endpoint_url(&["v1", "workspace", "search"]);
    url.query_pairs_mut()
        .append_pair("query", &query.query)
        .append_pair("path", &query.path)
        .append_pair("depth", &query.depth.to_string())
        .append_pair("limit", &query.limit.to_string())
        .append_pair(
            "case_sensitive",
            if query.case_sensitive {
                "true"
            } else {
                "false"
            },
        );
    url
}

/// Endpoint URL for read-only Git status (`/v1/workspace/git/status`).
pub(crate) fn workspace_git_status_endpoint(config: &ClientConfig) -> Url {
    config.endpoint_url(&["v1", "workspace", "git", "status"])
}

/// Endpoint URL for a read-only Git diff (`/v1/workspace/git/diff?staged=`).
pub(crate) fn workspace_git_diff_endpoint(config: &ClientConfig, staged: bool) -> Url {
    let mut url = config.endpoint_url(&["v1", "workspace", "git", "diff"]);
    url.query_pairs_mut()
        .append_pair("staged", if staged { "true" } else { "false" });
    url
}

/// Endpoint URL for a session's messages (`/v1/sessions/{id}/messages`, id percent-encoded).
pub(crate) fn messages_endpoint(config: &ClientConfig, session_id: &str) -> Url {
    config.endpoint_url(&["v1", "sessions", session_id, "messages"])
}

/// Endpoint URL for starting a turn (`/v1/sessions/{id}/turns`, id percent-encoded).
pub(crate) fn turns_endpoint(config: &ClientConfig, session_id: &str) -> Url {
    config.endpoint_url(&["v1", "sessions", session_id, "turns"])
}

/// Endpoint URL of a session's attachment collection
/// (`/v1/sessions/{id}/attachments`, session id percent-encoded as one segment).
pub(crate) fn attachments_endpoint(config: &ClientConfig, session_id: &str) -> Url {
    config.endpoint_url(&["v1", "sessions", session_id, "attachments"])
}

/// Endpoint URL of one attachment's metadata
/// (`/v1/sessions/{id}/attachments/{attachment_id}`, both ids percent-encoded).
pub(crate) fn attachment_endpoint(
    config: &ClientConfig,
    session_id: &str,
    attachment_id: &str,
) -> Url {
    config.endpoint_url(&["v1", "sessions", session_id, "attachments", attachment_id])
}

/// Endpoint URL of one attachment's real content bytes
/// (`/v1/sessions/{id}/attachments/{attachment_id}/content`).
pub(crate) fn attachment_content_endpoint(
    config: &ClientConfig,
    session_id: &str,
    attachment_id: &str,
) -> Url {
    config.endpoint_url(&[
        "v1",
        "sessions",
        session_id,
        "attachments",
        attachment_id,
        "content",
    ])
}

/// Endpoint URL for a paginated session list (`/v1/sessions?limit=&offset=`).
pub(crate) fn sessions_page_endpoint(config: &ClientConfig, limit: u32, offset: u32) -> Url {
    let mut url = config.endpoint_url(&SESSIONS_PATH);
    url.query_pairs_mut()
        .append_pair("limit", &limit.to_string())
        .append_pair("offset", &offset.to_string());
    url
}

/// Endpoint URL for the SSE stream (`/v1/events`).
pub(crate) fn events_endpoint(config: &ClientConfig) -> Url {
    config.endpoint_url(&EVENTS_PATH)
}

/// Endpoint URL for one session's SSE stream (`/v1/events?session_id=<encoded>`).
///
/// The session id is appended with `query_pairs_mut`, which percent-encodes it as a single
/// query value; it can neither add path segments nor inject extra query parameters.
pub(crate) fn events_for_session_endpoint(config: &ClientConfig, session_id: &str) -> Url {
    let mut url = events_endpoint(config);
    url.query_pairs_mut().append_pair("session_id", session_id);
    url
}

/// Serialize a request body to JSON, mapping failures to [`ClientError::Config`].
pub(crate) fn serialize_request_body<T: Serialize + ?Sized>(
    body: &T,
) -> Result<Vec<u8>, ClientError> {
    serde_json::to_vec(body)
        .map_err(|error| ClientError::Config(format!("failed to serialize request body: {error}")))
}

/// JSON body for local owner bootstrap (`{"mode":"local"}`).
pub(crate) fn bootstrap_local_body() -> Result<Vec<u8>, ClientError> {
    serialize_request_body(&AuthSessionRequest::local())
}

/// JSON body for password login (the contract `email` field carries the identifier).
pub(crate) fn password_login_body(
    identifier: &str,
    password: &str,
) -> Result<Vec<u8>, ClientError> {
    serialize_request_body(&AuthSessionRequest::password(Some(identifier), password))
}

/// Body of `POST /v1/auth/session` with an explicit second factor.
///
/// The contract DTO has no second-factor field, so this keeps the same password-login shape
/// (`email` carries the identifier, `mode` is `password`) and adds `code`, which the gateway
/// accepts as a 6-digit TOTP or a one-time recovery code. The code is trimmed but otherwise
/// passed through; the gateway is the authority on its validity.
#[derive(Serialize)]
struct SecondFactorLoginBody<'a> {
    email: &'a str,
    password: &'a str,
    mode: &'a str,
    code: &'a str,
}

/// JSON body for password login with a second factor.
pub(crate) fn second_factor_login_body(
    identifier: &str,
    password: &str,
    code: &str,
) -> Result<Vec<u8>, ClientError> {
    let code = code.trim();
    if code.is_empty() {
        return Err(ClientError::Config(
            "two-factor verification code must not be empty".to_owned(),
        ));
    }
    serialize_request_body(&SecondFactorLoginBody {
        email: identifier,
        password,
        mode: chiron_contract::AUTH_MODE_PASSWORD,
        code,
    })
}

/// Body of `PATCH /v1/auth/profile`; only the trimmed display name is sent.
#[derive(Serialize)]
struct UpdateProfileBody<'a> {
    name: &'a str,
}

/// JSON body for updating the current user's display name.
///
/// Blank or overlong names are rejected locally so obvious invalid input never reaches the
/// network; the gateway re-validates the same limit.
pub(crate) fn update_profile_body(request: &UpdateProfileRequest) -> Result<Vec<u8>, ClientError> {
    let name = request.name.trim();
    if name.is_empty() || name.chars().count() > PROFILE_NAME_MAX_CHARS {
        return Err(ClientError::Config(format!(
            "display name must be 1-{PROFILE_NAME_MAX_CHARS} characters"
        )));
    }
    serialize_request_body(&UpdateProfileBody { name })
}

/// Body of `POST /v1/auth/password`; field names follow the legacy contract.
#[derive(Serialize)]
struct ChangePasswordBody<'a> {
    old_password: &'a str,
    new_password: &'a str,
}

/// JSON body for changing the current user's password.
///
/// Password strength is validated by the gateway (the authority), so the client does not
/// duplicate that policy. The returned bytes are only passed to the transport; they are not
/// logged or cached.
pub(crate) fn change_password_body(
    request: &ChangePasswordRequest,
) -> Result<Vec<u8>, ClientError> {
    serialize_request_body(&ChangePasswordBody {
        old_password: &request.old_password,
        new_password: &request.new_password,
    })
}

/// JSON body for session creation.
pub(crate) fn create_session_body(request: &CreateSessionRequest) -> Result<Vec<u8>, ClientError> {
    serialize_request_body(request)
}

/// Body of `PATCH /v1/sessions/{id}`; the gateway rejects unknown fields.
#[derive(Serialize)]
struct RenameSessionBody<'a> {
    title: &'a str,
}

/// JSON body for renaming a session (`{"title":"..."}`).
pub(crate) fn rename_session_body(title: &str) -> Result<Vec<u8>, ClientError> {
    serialize_request_body(&RenameSessionBody { title })
}

/// Body of `PUT /v1/preferences`; the gateway rejects unknown or missing fields.
#[derive(Serialize)]
struct SavePreferencesBody<'a> {
    theme: &'a str,
    language: &'a str,
}

/// JSON body for saving preferences (`{"theme":"...","language":"..."}`).
pub(crate) fn save_preferences_body(preferences: &UserPreferences) -> Result<Vec<u8>, ClientError> {
    serialize_request_body(&SavePreferencesBody {
        theme: &preferences.theme,
        language: &preferences.language,
    })
}

/// Body of `POST /v1/sessions/{id}/messages`; the gateway rejects unknown fields.
#[derive(Serialize)]
struct SendMessageBody<'a> {
    content: &'a str,
}

/// JSON body for appending a user message (`{"content":"..."}`).
pub(crate) fn send_message_body(content: &str) -> Result<Vec<u8>, ClientError> {
    if content.len() > MESSAGE_CONTENT_MAX_BYTES {
        return Err(ClientError::Config(format!(
            "message content must be at most {MESSAGE_CONTENT_MAX_BYTES} bytes"
        )));
    }
    serialize_request_body(&SendMessageBody { content })
}

/// Body of `POST /v1/sessions/{id}/messages` with attachments.
#[derive(Serialize)]
struct SendMessageWithAttachmentsBody<'a> {
    content: &'a str,
    #[serde(rename = "attachmentIds")]
    attachment_ids: &'a [String],
}

/// JSON body for appending a user message with attachment ids.
///
/// An empty id list produces the unchanged legacy body (`{"content":"..."}`), so callers can
/// use this for every message. Non-empty lists are validated locally (1..=8 unique ids of at
/// most 128 characters) and serialized as `attachmentIds`. With ids present the content may be
/// empty (attachment-only message) or up to `MESSAGE_CONTENT_MAX_BYTES` UTF-8 bytes.
pub(crate) fn send_message_with_attachments_body(
    content: &str,
    attachment_ids: &[String],
) -> Result<Vec<u8>, ClientError> {
    if attachment_ids.is_empty() {
        return send_message_body(content);
    }
    validate_attachment_ids(attachment_ids)?;
    if content.len() > MESSAGE_CONTENT_MAX_BYTES {
        return Err(ClientError::Config(format!(
            "message content must be at most {MESSAGE_CONTENT_MAX_BYTES} bytes"
        )));
    }
    serialize_request_body(&SendMessageWithAttachmentsBody {
        content,
        attachment_ids,
    })
}

/// Body of `POST /v1/sessions/{id}/turns`; the gateway rejects unknown fields.
#[derive(Serialize)]
struct RunTurnBody {}

/// JSON body for starting a turn (`{}`).
pub(crate) fn run_turn_body() -> Result<Vec<u8>, ClientError> {
    serialize_request_body(&RunTurnBody {})
}

/// Body of `POST /v1/sessions/{id}/turns` with attachment ids.
#[derive(Serialize)]
struct RunTurnWithAttachmentsBody<'a> {
    #[serde(rename = "attachmentIds")]
    attachment_ids: &'a [String],
}

/// JSON body for starting a turn that binds pending attachments to the latest user message.
///
/// An empty id list produces the unchanged legacy body (`{}`). Non-empty lists are validated
/// locally (1..=8 unique ids) and serialized as `attachmentIds`; the gateway binds them to the
/// session's latest user message before running the turn.
pub(crate) fn run_turn_with_attachments_body(
    attachment_ids: &[String],
) -> Result<Vec<u8>, ClientError> {
    if attachment_ids.is_empty() {
        return run_turn_body();
    }
    validate_attachment_ids(attachment_ids)?;
    serialize_request_body(&RunTurnWithAttachmentsBody { attachment_ids })
}

/// Endpoint URL for cancelling a session's running turn
/// (`/v1/sessions/{id}/cancel`, id percent-encoded).
pub(crate) fn cancel_turn_endpoint(config: &ClientConfig, session_id: &str) -> Url {
    config.endpoint_url(&["v1", "sessions", session_id, "cancel"])
}

/// Endpoint URL for answering a tool approval
/// (`/v1/sessions/{id}/approvals/{tool_call_id}`, both ids percent-encoded as one segment).
pub(crate) fn approval_endpoint(
    config: &ClientConfig,
    session_id: &str,
    tool_call_id: &str,
) -> Url {
    config.endpoint_url(&["v1", "sessions", session_id, "approvals", tool_call_id])
}

/// Body of `POST /v1/sessions/{id}/cancel`; the gateway rejects unknown fields.
#[derive(Serialize)]
struct CancelTurnBody {}

/// JSON body for cancelling a running turn (`{}`).
pub(crate) fn cancel_turn_body() -> Result<Vec<u8>, ClientError> {
    serialize_request_body(&CancelTurnBody {})
}

/// Body of `POST /v1/notifications/{id}/read` and `POST /v1/notifications/read-all`; the
/// gateway accepts only an empty JSON object.
#[derive(Serialize)]
struct NotificationActionBody {}

/// JSON body for notification read actions (`{}`).
pub(crate) fn notification_action_body() -> Result<Vec<u8>, ClientError> {
    serialize_request_body(&NotificationActionBody {})
}

/// JSON body for `POST /v1/knowledge/bases`.
pub(crate) fn create_knowledge_base_body(
    request: &CreateKnowledgeBaseRequest,
) -> Result<Vec<u8>, ClientError> {
    serialize_request_body(request)
}

/// Body of `PATCH /v1/knowledge/bases/{kb_id}`; the gateway rejects unknown fields.
#[derive(Serialize)]
struct RenameKnowledgeBaseBody<'a> {
    name: &'a str,
}

/// JSON body for `PATCH /v1/knowledge/bases/{kb_id}` (`{"name":"..."}`).
pub(crate) fn rename_knowledge_base_body(name: &str) -> Result<Vec<u8>, ClientError> {
    serialize_request_body(&RenameKnowledgeBaseBody { name })
}

/// JSON body for `POST /v1/knowledge/bases/{kb_id}/documents`.
pub(crate) fn create_knowledge_document_body(
    request: &CreateKnowledgeDocumentRequest,
) -> Result<Vec<u8>, ClientError> {
    serialize_request_body(request)
}

/// JSON body for `PATCH /v1/knowledge/bases/{kb_id}/documents/{doc_id}`.
///
/// An empty update is rejected locally: the gateway would answer 400, and avoiding the
/// request makes the mistake clear to callers.
pub(crate) fn update_knowledge_document_body(
    request: &UpdateKnowledgeDocumentRequest,
) -> Result<Vec<u8>, ClientError> {
    if request.is_empty() {
        return Err(ClientError::Config(
            "knowledge document update must include at least one field".to_owned(),
        ));
    }
    serialize_request_body(request)
}

/// Body of `POST /v1/knowledge/documents/{doc_id}/ingest`; absent fields are omitted.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct IngestKnowledgeDocumentBody<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    content: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    format: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    filename: Option<&'a str>,
}

/// JSON body for ingesting a document (`{}` when no upload fields are supplied).
pub(crate) fn ingest_knowledge_document_body(
    content: Option<&str>,
    format: Option<&str>,
    filename: Option<&str>,
) -> Result<Vec<u8>, ClientError> {
    serialize_request_body(&IngestKnowledgeDocumentBody {
        content,
        format,
        filename,
    })
}

/// Body of `POST /v1/knowledge/search`; blank id filters are omitted.
#[derive(Serialize)]
struct SearchKnowledgeChunksBody<'a> {
    query: &'a str,
    mode: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    kb_id: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    doc_id: Option<&'a str>,
    limit: u32,
    offset: u32,
}

/// JSON body for chunk-level knowledge search.
pub(crate) fn search_knowledge_chunks_body(
    query: &KnowledgeChunkSearchQuery,
) -> Result<Vec<u8>, ClientError> {
    serialize_request_body(&SearchKnowledgeChunksBody {
        query: &query.query,
        mode: query.mode.as_str(),
        kb_id: query
            .kb_id
            .as_deref()
            .filter(|value| !value.trim().is_empty()),
        doc_id: query
            .doc_id
            .as_deref()
            .filter(|value| !value.trim().is_empty()),
        limit: query.limit,
        offset: query.offset,
    })
}

/// JSON body for `POST /v1/memories` (`content`, `kind`, `scope`, optional `sessionId`,
/// `tags`; `source` is never sent).
pub(crate) fn create_memory_body(request: &MemoryCreateRequest) -> Result<Vec<u8>, ClientError> {
    serialize_request_body(request)
}

/// JSON body for `PATCH /v1/memories/{id}`; absent fields are omitted (not sent as `null`).
pub(crate) fn update_memory_body(request: &MemoryUpdateRequest) -> Result<Vec<u8>, ClientError> {
    serialize_request_body(request)
}

/// Body of `POST /v1/memories/purge`; `confirm` is always `true` and filters are optional.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct PurgeMemoriesBody<'a> {
    confirm: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    kind: Option<MemoryKind>,
    #[serde(skip_serializing_if = "Option::is_none")]
    scope: Option<MemoryScope>,
    #[serde(skip_serializing_if = "Option::is_none")]
    session_id: Option<&'a str>,
}

/// JSON body for `POST /v1/memories/purge`.
pub(crate) fn purge_memories_body(request: &MemoryPurgeRequest) -> Result<Vec<u8>, ClientError> {
    serialize_request_body(&PurgeMemoriesBody {
        confirm: true,
        kind: request.kind,
        scope: request.scope,
        session_id: request.session_id.as_deref(),
    })
}

/// JSON body for `POST /v1/skills`; new skills always start disabled on the gateway.
pub(crate) fn create_skill_body(request: &CreateSkillRequest) -> Result<Vec<u8>, ClientError> {
    serialize_request_body(request)
}

/// JSON body for `PATCH /v1/skills/{id}`.
///
/// Empty updates and updates that mix `enabled` with content fields are rejected locally:
/// the gateway answers 400 for both, and avoiding the request makes the mistake clear to
/// callers without risking a half-applied edit.
pub(crate) fn update_skill_body(request: &UpdateSkillRequest) -> Result<Vec<u8>, ClientError> {
    if request.is_empty() {
        return Err(ClientError::Config(
            "skill update must include at least one field".to_owned(),
        ));
    }
    if request.enabled.is_some() && request.has_content_fields() {
        return Err(ClientError::Config(
            "skill update must not combine enabled with content fields".to_owned(),
        ));
    }
    serialize_request_body(request)
}

/// JSON body for `POST /v1/agents`.
pub(crate) fn create_agent_body(request: &CreateAgentRequest) -> Result<Vec<u8>, ClientError> {
    serialize_request_body(request)
}

/// JSON body for `PATCH /v1/agents/{id}`.
///
/// Empty updates and unsupported visibility values are rejected locally; the gateway also
/// answers 400. `Some(None)` for `model` is serialized as an explicit JSON `null` to clear the
/// saved model reference, while `None` omits the field and leaves it unchanged.
pub(crate) fn update_agent_body(request: &UpdateAgentRequest) -> Result<Vec<u8>, ClientError> {
    if request.is_empty() {
        return Err(ClientError::Config(
            "agent update must include at least one field".to_owned(),
        ));
    }
    if let Some(visibility) = &request.visibility
        && !AVAILABLE_AGENT_VISIBILITIES.contains(&visibility.as_str())
    {
        return Err(ClientError::Config(
            "agent visibility must be private".to_owned(),
        ));
    }
    serialize_request_body(request)
}

/// JSON body for `POST /v1/agents/{id}/run`: `{"message":"..."}`.
pub(crate) fn run_agent_body(message: &str) -> Result<Vec<u8>, ClientError> {
    if message.trim().is_empty() {
        return Err(ClientError::Config(
            "agent run message must not be blank".to_owned(),
        ));
    }
    if message.len() > AGENT_RUN_MESSAGE_MAX_BYTES {
        return Err(ClientError::Config(format!(
            "agent run message must be at most {AGENT_RUN_MESSAGE_MAX_BYTES} bytes"
        )));
    }
    #[derive(Serialize)]
    struct RunAgentBody<'a> {
        message: &'a str,
    }
    serialize_request_body(&RunAgentBody { message })
}

/// JSON body for `POST /v1/media`.
///
/// Invalid filenames / types, non-canonical base64, empty payloads, payloads over 512 KiB and
/// invalid UTF-8 for `text/plain` are rejected locally as [`ClientError::Config`]; no request
/// is sent. The gateway re-validates everything (including magic bytes) and answers 400 / 413.
pub(crate) fn upload_media_body(request: &UploadMediaRequest) -> Result<Vec<u8>, ClientError> {
    let filename = request.filename.trim();
    if filename.is_empty()
        || filename.chars().count() > MEDIA_MAX_FILENAME_CHARS
        || filename
            .chars()
            .any(|ch| ch == '\0' || ch == '/' || ch == '\\' || ch.is_control())
    {
        return Err(ClientError::Config("media filename is invalid".to_owned()));
    }
    let media_type = request.media_type.trim();
    if !MEDIA_ALLOWED_TYPES.contains(&media_type) {
        return Err(ClientError::Config(
            "media type is not supported by this slice".to_owned(),
        ));
    }
    if request.data_base64.len() > MEDIA_UPLOAD_MAX_BASE64_BYTES {
        return Err(ClientError::Config(
            "media upload exceeds the maximum allowed size".to_owned(),
        ));
    }
    let Some(bytes) = base64_decode_strict(&request.data_base64) else {
        return Err(ClientError::Config(
            "media upload data must be canonical base64".to_owned(),
        ));
    };
    if bytes.is_empty() {
        return Err(ClientError::Config(
            "media upload data must not be empty".to_owned(),
        ));
    }
    if bytes.len() > MEDIA_MAX_BYTES {
        return Err(ClientError::Config(
            "media upload exceeds the maximum allowed size".to_owned(),
        ));
    }
    if media_type == "text/plain" && std::str::from_utf8(&bytes).is_err() {
        return Err(ClientError::Config(
            "text/plain media must be valid UTF-8".to_owned(),
        ));
    }
    #[derive(Serialize)]
    #[serde(rename_all = "camelCase")]
    struct UploadMediaBody<'a> {
        filename: &'a str,
        media_type: &'a str,
        data_base64: &'a str,
    }
    serialize_request_body(&UploadMediaBody {
        filename,
        media_type,
        data_base64: &request.data_base64,
    })
}

/// JSON body for `POST /v1/sessions/{id}/attachments`.
///
/// The filename is sanitized exactly like the store does, the type must be in the gateway
/// allow-list, `dataBase64` must be canonical standard base64 of 1..=512 KiB, and the decoded
/// bytes must structurally match the declared type (UTF-8 / JSON / image sentinels). Any
/// failure is [`ClientError::Config`] and no request is sent. The gateway re-validates
/// everything and answers 400 / 413 as the authority.
pub(crate) fn upload_attachment_body(
    request: &UploadAttachmentRequest,
) -> Result<Vec<u8>, ClientError> {
    let filename = sanitize_attachment_filename(&request.filename)?;
    let media_type = validate_attachment_media_type(&request.media_type)?;
    if request.data_base64.len() > ATTACHMENT_UPLOAD_MAX_BASE64_BYTES {
        return Err(ClientError::Config(format!(
            "attachment upload must be at most {ATTACHMENT_MAX_BYTES} bytes"
        )));
    }
    let Some(bytes) = base64_decode_strict(&request.data_base64) else {
        return Err(ClientError::Config(
            "attachment upload data must be canonical base64".to_owned(),
        ));
    };
    validate_attachment_bytes(&media_type, &bytes)?;
    #[derive(Serialize)]
    #[serde(rename_all = "camelCase")]
    struct UploadAttachmentBody<'a> {
        filename: &'a str,
        media_type: &'a str,
        data_base64: &'a str,
    }
    serialize_request_body(&UploadAttachmentBody {
        filename: &filename,
        media_type: &media_type,
        data_base64: &request.data_base64,
    })
}

/// Approval decisions accepted locally before the request is sent to the gateway.
pub(crate) const APPROVAL_DECISIONS: [&str; 3] = ["approve", "reject", "edit"];

/// Validate an approval decision against the three values the gateway accepts.
///
/// Invalid input is a local request-construction error ([`ClientError::Config`]) and no
/// request is sent; the gateway still validates the decision and every other field.
pub(crate) fn validate_approval_decision(decision: &str) -> Result<(), ClientError> {
    if APPROVAL_DECISIONS.contains(&decision) {
        Ok(())
    } else {
        Err(ClientError::Config(
            "approval decision must be one of `approve`, `reject`, or `edit`".to_owned(),
        ))
    }
}

/// Body of `POST /v1/sessions/{id}/approvals/{tool_call_id}`.
///
/// `arguments` and `reason` are omitted entirely when absent; a present value is serialized
/// unchanged (including an explicit JSON `null`).
#[derive(Serialize)]
struct RespondApprovalBody<'a> {
    decision: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    arguments: Option<&'a Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<&'a str>,
}

/// JSON body for answering a tool approval (`{"decision":...}` plus optional fields).
///
/// The decision is validated locally; `arguments` and `reason` are only serialized when
/// they are `Some`, and `arguments` is preserved verbatim.
pub(crate) fn respond_approval_body(
    decision: &str,
    arguments: Option<&Value>,
    reason: Option<&str>,
) -> Result<Vec<u8>, ClientError> {
    validate_approval_decision(decision)?;
    serialize_request_body(&RespondApprovalBody {
        decision,
        arguments,
        reason,
    })
}

/// Decode a gateway JSON body without echoing its contents on failure.
pub(crate) fn parse_json_body(bytes: &[u8]) -> Result<Value, ClientError> {
    serde_json::from_slice(bytes)
        .map_err(|_| ClientError::InvalidResponse("response body is not valid JSON".to_owned()))
}

/// Parse a `GET /v1/meta` response into the discovery DTO.
pub(crate) fn parse_server_meta(value: Value) -> Result<ServerMeta, ClientError> {
    let payload = unwrap_envelope(value)?;
    serde_json::from_value(payload).map_err(|_| {
        ClientError::InvalidResponse(
            "server metadata response does not match the protocol".to_owned(),
        )
    })
}

/// Whether `value` can be placed verbatim in an HTTP header value.
///
/// Accepts visible ASCII and horizontal tab, matching the native `HeaderValue` parser for
/// the header values the client generates itself.
pub(crate) fn is_valid_header_value(value: &str) -> bool {
    value
        .bytes()
        .all(|byte| byte == b'\t' || (0x20..=0x7E).contains(&byte))
}

/// Validate an SSE event id before it is sent back as `Last-Event-ID`.
pub(crate) fn validate_last_event_id(value: &str) -> Result<(), ClientError> {
    if is_valid_header_value(value) {
        Ok(())
    } else {
        Err(ClientError::InvalidResponse(
            "event id cannot be sent as a Last-Event-ID header".to_owned(),
        ))
    }
}

/// Extract and sanitize `code` / `message` from a gateway error body.
///
/// Non-JSON bodies, and JSON error bodies whose message is not a string, contribute nothing.
pub(crate) fn parse_error_body(body: &[u8], secrets: &[&str]) -> (Option<String>, Option<String>) {
    let Ok(value) = serde_json::from_slice::<Value>(body) else {
        return (None, None);
    };
    let code = value
        .get("code")
        .and_then(Value::as_str)
        .map(|raw| sanitize_error_code(raw, secrets))
        .filter(|code| !code.is_empty());
    let message = value
        .get("message")
        .and_then(Value::as_str)
        .or_else(|| value.get("error").and_then(Value::as_str))
        .map(|raw| sanitize_server_message(raw, secrets))
        .filter(|message| !message.is_empty());
    (code, message)
}

fn sanitize_error_code(raw: &str, secrets: &[&str]) -> String {
    let redacted = sanitize_server_message(raw, secrets);
    redacted
        .chars()
        .filter(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '.'))
        .take(MAX_ERROR_CODE_CHARS)
        .collect()
}

/// Redact known secrets and token-like substrings, collapse whitespace, and truncate.
///
/// Used for server-provided error text and transport messages. The result is bounded to
/// [`MAX_SERVER_MESSAGE_CHARS`] characters plus an ellipsis when truncation happened.
pub(crate) fn sanitize_server_message(raw: &str, secrets: &[&str]) -> String {
    let mut text = raw.to_owned();
    for secret in secrets {
        if !secret.is_empty() {
            text = text.replace(secret, REDACTED);
        }
    }
    let text = redact_token_patterns(&text);
    let text = redact_sensitive_values(&text);

    let mut cleaned = String::with_capacity(text.len());
    let mut pending_space = false;
    for ch in text.chars() {
        if ch.is_whitespace() || ch.is_control() {
            if !cleaned.is_empty() {
                pending_space = true;
            }
        } else {
            if pending_space {
                cleaned.push(' ');
                pending_space = false;
            }
            cleaned.push(ch);
        }
    }

    if cleaned.chars().count() > MAX_SERVER_MESSAGE_CHARS {
        let mut truncated: String = cleaned.chars().take(MAX_SERVER_MESSAGE_CHARS).collect();
        truncated.push('…');
        truncated
    } else {
        cleaned
    }
}

/// Replace token-like runs (`chiron_…`, `sk-…`, `Bearer …`, long digit-bearing runs,
/// and 64-character SHA-256 hex digests).
fn redact_token_patterns(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut output = String::with_capacity(text.len());
    let mut index = 0usize;
    while index < bytes.len() {
        if starts_with_ignore_ascii_case(&bytes[index..], b"bearer")
            && (index == 0 || !is_token_char(bytes[index - 1]))
        {
            let mut cursor = index + b"bearer".len();
            if cursor < bytes.len() && bytes[cursor].is_ascii_whitespace() {
                while cursor < bytes.len() && bytes[cursor].is_ascii_whitespace() {
                    cursor += 1;
                }
                let token_start = cursor;
                while cursor < bytes.len()
                    && !bytes[cursor].is_ascii_whitespace()
                    && !matches!(
                        bytes[cursor],
                        b',' | b';' | b'"' | b'\'' | b')' | b']' | b'}'
                    )
                {
                    cursor += 1;
                }
                if cursor > token_start {
                    output.push_str(REDACTED);
                    index = cursor;
                    continue;
                }
            }
        }
        if is_token_char(bytes[index]) {
            let start = index;
            let mut end = index;
            while end < bytes.len() && is_token_char(bytes[end]) {
                end += 1;
            }
            let run = &text[start..end];
            if should_redact_run(run) {
                output.push_str(REDACTED);
            } else {
                output.push_str(run);
            }
            index = end;
            continue;
        }
        let Some(ch) = text[index..].chars().next() else {
            break;
        };
        output.push(ch);
        index += ch.len_utf8();
    }
    output
}

fn starts_with_ignore_ascii_case(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.len() >= needle.len() && haystack[..needle.len()].eq_ignore_ascii_case(needle)
}

fn is_token_char(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.')
}

fn should_redact_run(run: &str) -> bool {
    let lower = run.to_ascii_lowercase();
    if TOKEN_PREFIXES.iter().any(|prefix| {
        lower
            .strip_prefix(prefix)
            .is_some_and(|rest| rest.len() >= 4)
    }) {
        return true;
    }
    if lower.starts_with("eyj") {
        return run.len() >= 16;
    }
    if run.len() == 64 && run.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return true;
    }
    run.len() >= 24 && run.bytes().any(|byte| byte.is_ascii_digit())
}

/// Redact the value of `key=value` / `key: value` pairs whose key looks sensitive.
///
/// This catches short secrets that do not match a token prefix or a long random run, for
/// example `api_key=abc123` or `"client_secret": "s3cr3t"`. Authorization headers are
/// redacted to the end of the line because their value may contain spaces (`Basic …`).
fn redact_sensitive_values(text: &str) -> String {
    const SENSITIVE_KEYS: [&str; 18] = [
        "proxy-authorization",
        "authorization",
        "client_secret",
        "client-secret",
        "access_token",
        "access-token",
        "refresh_token",
        "refresh-token",
        "private_key",
        "private-key",
        "passphrase",
        "api_key",
        "api-key",
        "apikey",
        "password",
        "passwd",
        "secret",
        "token",
    ];

    let bytes = text.as_bytes();
    let mut output = String::with_capacity(text.len());
    let mut index = 0usize;
    'scan: while index < bytes.len() {
        for key in SENSITIVE_KEYS {
            let key_bytes = key.as_bytes();
            if !starts_with_ignore_ascii_case(&bytes[index..], key_bytes) {
                continue;
            }
            if index > 0 && is_key_run_byte(bytes[index - 1]) {
                continue;
            }
            let after_key = index + key_bytes.len();
            if after_key < bytes.len() && is_key_run_byte(bytes[after_key]) {
                continue;
            }
            let mut cursor = after_key;
            while cursor < bytes.len() && matches!(bytes[cursor], b' ' | b'\t') {
                cursor += 1;
            }
            // A quoted key such as `"token": "…"` has its closing quote before the separator.
            if cursor < bytes.len() && matches!(bytes[cursor], b'"' | b'\'') {
                cursor += 1;
                while cursor < bytes.len() && matches!(bytes[cursor], b' ' | b'\t') {
                    cursor += 1;
                }
            }
            if cursor >= bytes.len() || !matches!(bytes[cursor], b'=' | b':') {
                continue;
            }
            let separator = cursor;
            output.push_str(&text[index..=separator]);
            index = separator + 1;
            if key.contains("authorization") {
                while index < bytes.len() && !matches!(bytes[index], b'\n' | b'\r') {
                    index += 1;
                }
                output.push_str(REDACTED);
                continue 'scan;
            }
            while index < bytes.len() && matches!(bytes[index], b' ' | b'\t') {
                output.push(' ');
                index += 1;
            }
            let quote = if index < bytes.len() && matches!(bytes[index], b'"' | b'\'') {
                let quote = bytes[index];
                output.push(quote as char);
                index += 1;
                Some(quote)
            } else {
                None
            };
            let value_start = index;
            while index < bytes.len() {
                let byte = bytes[index];
                if let Some(quote) = quote {
                    if byte == quote {
                        break;
                    }
                } else if byte.is_ascii_whitespace()
                    || matches!(byte, b'&' | b',' | b';' | b'"' | b'\'' | b'<' | b'>')
                {
                    break;
                }
                index += 1;
            }
            if index > value_start {
                output.push_str(REDACTED);
            }
            if let Some(quote) = quote
                && index < bytes.len()
                && bytes[index] == quote
            {
                output.push(quote as char);
                index += 1;
            }
            continue 'scan;
        }
        let Some(ch) = text[index..].chars().next() else {
            break;
        };
        output.push(ch);
        index += ch.len_utf8();
    }
    output
}

fn is_key_run_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_'
}

/// The fields an auth payload must have after envelope removal.
#[derive(Deserialize)]
struct AuthPayload {
    #[serde(default)]
    token: String,
    user: AuthUser,
}

/// The fields a profile/password update response must have after envelope removal.
#[derive(Deserialize)]
struct ProfilePayload {
    user: AuthUser,
}

/// A session record in either the gateway's snake_case/RFC 3339 shape or the contract's
/// camelCase/millisecond shape.
#[derive(Deserialize)]
struct WireSession {
    id: String,
    title: String,
    #[serde(default)]
    model: Option<String>,
    #[serde(default, rename = "created_at", alias = "createdAt")]
    created_at: Option<WireTimestamp>,
    #[serde(default, rename = "updated_at", alias = "updatedAt")]
    updated_at: Option<WireTimestamp>,
}

/// A timestamp that is either Unix milliseconds (contract) or an RFC 3339 string (gateway).
#[derive(Deserialize)]
#[serde(untagged)]
enum WireTimestamp {
    Millis(i64),
    Text(String),
}

impl WireSession {
    fn into_summary(self) -> Result<SessionSummary, ClientError> {
        Ok(SessionSummary {
            id: self.id,
            title: self.title,
            model: self.model,
            created_at: wire_timestamp_to_millis(self.created_at, "session")?,
            updated_at: wire_timestamp_to_millis(self.updated_at, "session")?,
        })
    }
}

fn wire_timestamp_to_millis(
    value: Option<WireTimestamp>,
    record: &str,
) -> Result<i64, ClientError> {
    match value {
        None => Ok(0),
        Some(WireTimestamp::Millis(millis)) => Ok(millis),
        Some(WireTimestamp::Text(text)) => parse_rfc3339_millis(&text).ok_or_else(|| {
            ClientError::InvalidResponse(format!(
                "{record} timestamp is not a valid RFC 3339 instant"
            ))
        }),
    }
}

/// A message record in either the gateway's snake_case/RFC 3339 shape or the contract's
/// camelCase/millisecond shape.
#[derive(Deserialize)]
struct WireMessage {
    id: String,
    #[serde(rename = "session_id", alias = "sessionId")]
    session_id: String,
    seq: i64,
    role: String,
    content: String,
    #[serde(default, rename = "created_at", alias = "createdAt")]
    created_at: Option<WireTimestamp>,
    #[serde(default, rename = "tool_calls", alias = "toolCalls")]
    tool_calls: Vec<WireMessageToolCall>,
    #[serde(default, rename = "tool_call_id", alias = "toolCallId")]
    tool_call_id: Option<String>,
    #[serde(default, rename = "is_error", alias = "isError")]
    is_error: Option<bool>,
    #[serde(default)]
    attachments: Vec<MessageAttachment>,
}

/// One historical tool call in either wire naming convention. Its fields have the same
/// spelling in snake_case and camelCase.
#[derive(Deserialize)]
struct WireMessageToolCall {
    id: String,
    name: String,
    arguments: String,
}

impl WireMessage {
    fn into_summary(self) -> Result<MessageSummary, ClientError> {
        // Only user messages may carry attachment metadata. Other roles drop any stray
        // entries, but every entry of a user message is validated strictly.
        let attachments = if self.role.eq_ignore_ascii_case("user") {
            let mut seen = std::collections::HashSet::with_capacity(self.attachments.len());
            for attachment in &self.attachments {
                validate_message_attachment(attachment)?;
                if !seen.insert(attachment.id.as_str()) {
                    return Err(invalid_message());
                }
            }
            self.attachments
        } else {
            Vec::new()
        };
        Ok(MessageSummary {
            id: self.id,
            session_id: self.session_id,
            seq: self.seq,
            role: self.role,
            content: self.content,
            created_at: wire_timestamp_to_millis(self.created_at, "message")?,
            tool_calls: self
                .tool_calls
                .into_iter()
                .map(|call| MessageToolCall {
                    id: call.id,
                    name: call.name,
                    arguments: call.arguments,
                })
                .collect(),
            tool_call_id: self.tool_call_id,
            is_error: self.is_error,
            attachments,
        })
    }
}

/// A message page in either the gateway's `items` shape or the contract's `messages` shape.
#[derive(Deserialize)]
struct WireMessagePage {
    #[serde(alias = "messages")]
    items: Vec<WireMessage>,
    #[serde(default)]
    total: Option<u64>,
}

/// The current gateway's paginated session list (`items` / `total`).
#[derive(Deserialize)]
struct GatewaySessionPage {
    items: Vec<WireSession>,
    #[serde(default)]
    total: Option<u64>,
}

/// The contract-shaped session list (`sessions` / `total` / `nextCursor`).
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ContractSessionPage {
    sessions: Vec<WireSession>,
    #[serde(default)]
    total: Option<u64>,
    #[serde(default)]
    next_cursor: Option<String>,
}

fn invalid_auth() -> ClientError {
    ClientError::InvalidResponse("auth response does not match the contract".to_owned())
}

fn invalid_profile_response() -> ClientError {
    ClientError::InvalidResponse("profile response does not match the contract".to_owned())
}

fn invalid_session() -> ClientError {
    ClientError::InvalidResponse("session response does not match the contract".to_owned())
}

fn invalid_session_list() -> ClientError {
    ClientError::InvalidResponse("session list response does not match the contract".to_owned())
}

fn invalid_preferences() -> ClientError {
    ClientError::InvalidResponse("preferences response does not match the contract".to_owned())
}

fn invalid_usage() -> ClientError {
    ClientError::InvalidResponse("usage response does not match the contract".to_owned())
}

fn invalid_models() -> ClientError {
    ClientError::InvalidResponse("models response does not match the contract".to_owned())
}

fn invalid_model_probe() -> ClientError {
    ClientError::InvalidResponse("model probe response does not match the contract".to_owned())
}

fn invalid_model_provider() -> ClientError {
    ClientError::InvalidResponse("model provider response does not match the contract".to_owned())
}

fn invalid_model_provider_list() -> ClientError {
    ClientError::InvalidResponse(
        "model provider list response does not match the contract".to_owned(),
    )
}

fn invalid_workspace_tree() -> ClientError {
    ClientError::InvalidResponse("workspace tree response does not match the contract".to_owned())
}

fn invalid_workspace_file() -> ClientError {
    ClientError::InvalidResponse("workspace file response does not match the contract".to_owned())
}

fn invalid_workspace_search() -> ClientError {
    ClientError::InvalidResponse("workspace search response does not match the contract".to_owned())
}

fn invalid_workspace_git_status() -> ClientError {
    ClientError::InvalidResponse(
        "workspace git status response does not match the contract".to_owned(),
    )
}

fn invalid_workspace_git_diff() -> ClientError {
    ClientError::InvalidResponse(
        "workspace git diff response does not match the contract".to_owned(),
    )
}

fn invalid_message() -> ClientError {
    ClientError::InvalidResponse("message response does not match the contract".to_owned())
}

fn invalid_message_list() -> ClientError {
    ClientError::InvalidResponse("message list response does not match the contract".to_owned())
}

fn invalid_turn() -> ClientError {
    ClientError::InvalidResponse("turn response does not match the contract".to_owned())
}

/// Remove the optional gateway `{ "success": true, "data": ... }` envelope.
pub(crate) fn unwrap_envelope(value: Value) -> Result<Value, ClientError> {
    match value.get("success").and_then(Value::as_bool) {
        Some(true) => value.get("data").cloned().ok_or_else(|| {
            ClientError::InvalidResponse("gateway success envelope is missing `data`".to_owned())
        }),
        Some(false) => Err(ClientError::InvalidResponse(
            "gateway reported `success: false` with a success HTTP status".to_owned(),
        )),
        None => Ok(value),
    }
}

/// Parse an auth payload into its issued token (possibly empty) and user.
pub(crate) fn parse_auth_payload(value: Value) -> Result<(String, AuthUser), ClientError> {
    let payload = unwrap_envelope(value)?;
    let auth: AuthPayload = serde_json::from_value(payload).map_err(|_| invalid_auth())?;
    if !auth.token.is_empty() && !Token::is_valid(&auth.token) {
        return Err(ClientError::InvalidResponse(
            "auth response contains an invalid token".to_owned(),
        ));
    }
    Ok((auth.token, auth.user))
}

/// Parse a profile or password update response (`{"user": AuthUser}`).
pub(crate) fn parse_profile_payload(value: Value) -> Result<AuthUser, ClientError> {
    let payload = unwrap_envelope(value)?;
    let profile: ProfilePayload =
        serde_json::from_value(payload).map_err(|_| invalid_profile_response())?;
    Ok(profile.user)
}

/// Parse one session payload, in either gateway or contract shape.
pub(crate) fn parse_session(value: Value) -> Result<SessionSummary, ClientError> {
    let payload = unwrap_envelope(value)?;
    let wire: WireSession = serde_json::from_value(payload).map_err(|_| invalid_session())?;
    wire.into_summary()
}

/// Parse either the gateway's `items` page or the contract's `sessions` page.
pub(crate) fn parse_session_list(value: Value) -> Result<SessionListResponse, ClientError> {
    let payload = unwrap_envelope(value)?;
    let Some(object) = payload.as_object() else {
        return Err(invalid_session_list());
    };
    if object.contains_key("items") {
        let page: GatewaySessionPage =
            serde_json::from_value(payload).map_err(|_| invalid_session_list())?;
        let sessions = page
            .items
            .into_iter()
            .map(WireSession::into_summary)
            .collect::<Result<Vec<_>, _>>()?;
        Ok(SessionListResponse {
            sessions,
            total: page.total,
            next_cursor: None,
        })
    } else if object.contains_key("sessions") {
        let page: ContractSessionPage =
            serde_json::from_value(payload).map_err(|_| invalid_session_list())?;
        let sessions = page
            .sessions
            .into_iter()
            .map(WireSession::into_summary)
            .collect::<Result<Vec<_>, _>>()?;
        Ok(SessionListResponse {
            sessions,
            total: page.total,
            next_cursor: page.next_cursor,
        })
    } else {
        Err(invalid_session_list())
    }
}

/// Preferences wire shape; both fields are optional so missing data falls back to defaults.
#[derive(Deserialize)]
struct WirePreferences {
    #[serde(default)]
    theme: Option<String>,
    #[serde(default)]
    language: Option<String>,
}

/// Parse a preferences payload from the gateway envelope or a bare camelCase object.
///
/// Missing fields, wrong value strings, and values the client does not know fall back to the
/// safe defaults ([`DEFAULT_THEME`] / [`DEFAULT_LANGUAGE`]) rather than being handed to the
/// UI. A payload that is not a JSON object, or has a non-string field, is an invalid response.
pub(crate) fn parse_preferences(value: Value) -> Result<UserPreferences, ClientError> {
    let payload = unwrap_envelope(value)?;
    if !payload.is_object() {
        return Err(invalid_preferences());
    }
    let wire: WirePreferences =
        serde_json::from_value(payload).map_err(|_| invalid_preferences())?;
    let theme = wire
        .theme
        .filter(|theme| AVAILABLE_THEMES.contains(&theme.as_str()))
        .unwrap_or_else(|| DEFAULT_THEME.to_owned());
    let language = wire
        .language
        .filter(|language| AVAILABLE_LANGUAGES.contains(&language.as_str()))
        .unwrap_or_else(|| DEFAULT_LANGUAGE.to_owned());
    Ok(UserPreferences { theme, language })
}

/// Parse a usage payload from the gateway envelope or a bare camelCase object.
///
/// Every field except `days` members is optional and defaults to zero / `None` / an empty
/// list, so a missing or empty response body parses as a valid empty summary. Wrong types
/// (for example negative or fractional token counts) are rejected as an invalid response.
pub(crate) fn parse_usage(value: Value) -> Result<UsageSummary, ClientError> {
    let payload = unwrap_envelope(value)?;
    let usage: UsageSummary = serde_json::from_value(payload).map_err(|_| invalid_usage())?;
    if usage.from.is_some_and(|from| from < 0) || usage.to.is_some_and(|to| to < 0) {
        return Err(invalid_usage());
    }
    Ok(usage)
}

/// Parse the read-only Models payload from the gateway envelope or a bare camelCase object.
///
/// The configured/provider relationship must be consistent, and `endpointOrigin` must be a
/// bare `http(s)://host[:port]` origin: anything with userinfo, a path, query, or fragment is
/// rejected instead of being handed to the UI.
pub(crate) fn parse_models(value: Value) -> Result<ModelsInfo, ClientError> {
    let payload = unwrap_envelope(value)?;
    let info: ModelsInfo = serde_json::from_value(payload).map_err(|_| invalid_models())?;
    match (&info.configured, &info.provider) {
        (true, Some(provider)) => {
            if provider.provider_type.trim().is_empty() || provider.protocol.trim().is_empty() {
                return Err(invalid_models());
            }
            if provider
                .endpoint_origin
                .as_deref()
                .is_some_and(|origin| !is_safe_origin(origin))
            {
                return Err(invalid_models());
            }
        }
        (true, None) | (false, Some(_)) => return Err(invalid_models()),
        (false, None) => {}
    }
    Ok(info)
}

/// Parse one probe result from the gateway envelope or a bare camelCase object.
///
/// `status = ok` must agree with `code = ok`; any other combination is a contract violation
/// and is rejected rather than letting the UI show a successful probe with a failure code.
pub(crate) fn parse_model_probe(value: Value) -> Result<ModelProbeResult, ClientError> {
    let payload = unwrap_envelope(value)?;
    let result: ModelProbeResult =
        serde_json::from_value(payload).map_err(|_| invalid_model_probe())?;
    if result.code.trim().is_empty()
        || (result.status == ModelProbeStatus::Ok) != (result.code == "ok")
    {
        return Err(invalid_model_probe());
    }
    Ok(result)
}

/// Parse one persisted provider record.
pub(crate) fn parse_provider_record(value: Value) -> Result<ModelProviderRecord, ClientError> {
    let payload = unwrap_envelope(value)?;
    let record: ModelProviderRecord =
        serde_json::from_value(payload).map_err(|_| invalid_model_provider())?;
    validate_provider_record(&record)?;
    Ok(record)
}

/// Parse the provider registry listing and validate its runtime-source invariants.
///
/// `effectiveSource = registry` requires exactly one matching default item; `environment` and
/// `none` must not carry an effective provider id. The response may include the safe legacy
/// provider description in either the registry or environment case.
pub(crate) fn parse_provider_list(value: Value) -> Result<ModelProviderList, ClientError> {
    let payload = unwrap_envelope(value)?;
    let list: ModelProviderList =
        serde_json::from_value(payload).map_err(|_| invalid_model_provider_list())?;
    for record in &list.items {
        validate_provider_record(record)?;
    }
    let default_count = list.items.iter().filter(|record| record.is_default).count();
    if default_count > 1 {
        return Err(invalid_model_provider_list());
    }
    match list.effective_source.as_str() {
        "registry" => {
            let Some(id) = list.effective_provider_id.as_deref() else {
                return Err(invalid_model_provider_list());
            };
            let matching = list
                .items
                .iter()
                .filter(|record| record.id == id && record.is_default && record.enabled)
                .count();
            if matching != 1 || default_count != 1 {
                return Err(invalid_model_provider_list());
            }
        }
        "environment" => {
            if list.effective_provider_id.is_some() || list.legacy_provider.is_none() {
                return Err(invalid_model_provider_list());
            }
        }
        "none" => {
            if list.effective_provider_id.is_some() || list.legacy_provider.is_some() {
                return Err(invalid_model_provider_list());
            }
        }
        _ => return Err(invalid_model_provider_list()),
    }
    if default_count == 1 && list.effective_source != "registry" {
        return Err(invalid_model_provider_list());
    }
    if let Some(provider) = &list.legacy_provider {
        validate_model_provider_info(provider).map_err(|_| invalid_model_provider_list())?;
    }
    Ok(list)
}

fn validate_provider_record(record: &ModelProviderRecord) -> Result<(), ClientError> {
    if record.id.trim().is_empty()
        || record.name.trim().is_empty()
        || record.kind.trim().is_empty()
        || record.default_model.trim().is_empty()
        || !is_safe_base_url(&record.base_url)
        || record.models.is_empty()
        || !record
            .models
            .iter()
            .any(|model| model == &record.default_model)
        || record
            .api_key_env
            .as_deref()
            .is_some_and(|name| name.trim().is_empty())
    {
        return Err(invalid_model_provider());
    }
    Ok(())
}

fn validate_model_provider_info(provider: &ModelProviderInfo) -> Result<(), ClientError> {
    if provider.provider_type.trim().is_empty() || provider.protocol.trim().is_empty() {
        return Err(invalid_model_provider());
    }
    if provider
        .endpoint_origin
        .as_deref()
        .is_some_and(|origin| !is_safe_origin(origin))
    {
        return Err(invalid_model_provider());
    }
    Ok(())
}

/// Whether `value` is a usable API base URL: http(s), host present, no userinfo/query/fragment,
/// and no whitespace/control characters. Paths are allowed (for example `/v1`).
fn is_safe_base_url(value: &str) -> bool {
    if value.trim() != value
        || value
            .chars()
            .any(|ch| ch.is_whitespace() || ch.is_control())
    {
        return false;
    }
    let Ok(url) = Url::parse(value) else {
        return false;
    };
    matches!(url.scheme(), "http" | "https")
        && url.host_str().is_some()
        && url.username().is_empty()
        && url.password().is_none()
        && url.query().is_none()
        && url.fragment().is_none()
}

/// Whether `value` is exactly an `http(s)://host[:port]` origin.
fn is_safe_origin(value: &str) -> bool {
    let Ok(url) = Url::parse(value) else {
        return false;
    };
    matches!(url.scheme(), "http" | "https") && url.origin().ascii_serialization() == value
}

fn invalid_notification_list() -> ClientError {
    ClientError::InvalidResponse(
        "notification list response does not match the contract".to_owned(),
    )
}

fn invalid_notification_read() -> ClientError {
    ClientError::InvalidResponse(
        "notification read response does not match the contract".to_owned(),
    )
}

/// Parse a notification page from the gateway envelope or a bare camelCase object.
///
/// Missing optional counters and `items` default to zero / empty so an older gateway yields an
/// empty page; wrong types are rejected. An item without an id or a session / turn reference is
/// rejected as an invalid response rather than handed to the UI as a dead link.
pub(crate) fn parse_notification_list(
    value: Value,
) -> Result<NotificationListResponse, ClientError> {
    let payload = unwrap_envelope(value)?;
    let page: NotificationListResponse =
        serde_json::from_value(payload).map_err(|_| invalid_notification_list())?;
    if page.items.iter().any(|item| {
        item.id.trim().is_empty()
            || item.turn_id.trim().is_empty()
            || item.session_id.trim().is_empty()
    }) {
        return Err(invalid_notification_list());
    }
    Ok(page)
}

/// Parse the result of marking one notification read (`{"notification":{...},"unread":N}`).
pub(crate) fn parse_notification_read(value: Value) -> Result<NotificationReadResult, ClientError> {
    let payload = unwrap_envelope(value)?;
    let result: NotificationReadResult =
        serde_json::from_value(payload).map_err(|_| invalid_notification_read())?;
    if result.notification.id.trim().is_empty() {
        return Err(invalid_notification_read());
    }
    Ok(result)
}

/// Parse the result of marking all notifications read
/// (`{"updated":N,"unread":N,"readAt":<unix ms>}`).
pub(crate) fn parse_notifications_read_all(
    value: Value,
) -> Result<NotificationsReadAllResult, ClientError> {
    let payload = unwrap_envelope(value)?;
    serde_json::from_value(payload).map_err(|_| invalid_notification_read())
}

fn invalid_notification_delete() -> ClientError {
    ClientError::InvalidResponse(
        "notification delete response does not match the contract".to_owned(),
    )
}

/// Parse the result of deleting one notification or clearing read / all notifications
/// (`{"deleted":N,"unread":N,"total":N}`), from the gateway envelope or a bare camelCase object.
pub(crate) fn parse_notification_delete(
    value: Value,
) -> Result<NotificationDeleteResult, ClientError> {
    let payload = unwrap_envelope(value)?;
    serde_json::from_value(payload).map_err(|_| invalid_notification_delete())
}

fn invalid_memory() -> ClientError {
    ClientError::InvalidResponse("memory response does not match the contract".to_owned())
}

fn invalid_skill() -> ClientError {
    ClientError::InvalidResponse("skill response does not match the contract".to_owned())
}

fn validate_skill(skill: &Skill) -> Result<(), ClientError> {
    if skill.id.trim().is_empty()
        || skill.name.trim().is_empty()
        || skill.name.chars().count() > SKILL_NAME_MAX_CHARS
        || skill.description.chars().count() > SKILL_DESCRIPTION_MAX_CHARS
        || skill.instructions.trim().is_empty()
        || skill.instructions.len() > SKILL_INSTRUCTIONS_MAX_BYTES
        || skill.instructions.contains('\0')
        || skill.source.trim().is_empty()
        || skill.source.chars().count() > SKILL_SOURCE_MAX_CHARS
        || skill.tags.len() > SKILL_TAGS_MAX_COUNT
        || skill
            .tags
            .iter()
            .any(|tag| tag.trim().is_empty() || tag.chars().count() > SKILL_TAG_MAX_CHARS)
        || skill.updated_at < skill.created_at
    {
        return Err(invalid_skill());
    }
    Ok(())
}

/// Parse one skill from the gateway envelope or a bare camelCase object.
///
/// The instructions are returned verbatim (they are untrusted text); only structural limits
/// are validated so a malformed record is rejected instead of being shown as a usable skill.
pub(crate) fn parse_skill(value: Value) -> Result<Skill, ClientError> {
    let payload = unwrap_envelope(value)?;
    let skill: Skill = serde_json::from_value(payload).map_err(|_| invalid_skill())?;
    validate_skill(&skill)?;
    Ok(skill)
}

/// Parse a page of skills; validates every item and the page counters.
pub(crate) fn parse_skill_page(value: Value) -> Result<SkillPage, ClientError> {
    let payload = unwrap_envelope(value)?;
    let page: SkillPage = serde_json::from_value(payload).map_err(|_| invalid_skill())?;
    if page.limit == 0 || page.limit > SKILL_PAGE_MAX_LIMIT || page.total < page.items.len() as u64
    {
        return Err(invalid_skill());
    }
    for skill in &page.items {
        validate_skill(skill)?;
    }
    Ok(page)
}

fn invalid_market() -> ClientError {
    ClientError::InvalidResponse("market response does not match the contract".to_owned())
}

fn safe_market_text(raw: &str, max_chars: usize, allow_newlines: bool) -> bool {
    raw.chars().count() <= max_chars
        && !raw.chars().any(|ch| matches!(ch, '<' | '>' | '\0'))
        && !raw
            .chars()
            .any(|ch| ch.is_control() && !(allow_newlines && matches!(ch, '\n' | '\t')))
}

fn valid_market_checksum(raw: &str) -> bool {
    raw.strip_prefix(MARKET_CHECKSUM_PREFIX).is_some_and(|hex| {
        hex.len() == MARKET_CHECKSUM_HEX_CHARS
            && hex
                .chars()
                .all(|ch| ch.is_ascii_hexdigit() && !ch.is_ascii_uppercase())
    })
}

fn validate_market_entry(entry: &MarketEntry) -> bool {
    let valid_id = !entry.id.is_empty()
        && entry.id.len() <= MARKET_ID_MAX_CHARS
        && entry.id.as_bytes()[0].is_ascii_alphanumeric()
        && !entry.id.as_bytes()[0].is_ascii_uppercase()
        && entry.id.bytes().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'.' | b'_' | b'-')
        });
    if !valid_id
        || entry.name.trim().is_empty()
        || !safe_market_text(&entry.name, MARKET_NAME_MAX_CHARS, false)
        || !safe_market_text(&entry.description, MARKET_DESCRIPTION_MAX_CHARS, true)
        || entry.version.is_empty()
        || entry.version.len() > MARKET_VERSION_MAX_CHARS
        || !entry
            .version
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'+' | b'-'))
        || entry.tags.len() > MARKET_TAGS_MAX_COUNT
    {
        return false;
    }
    let mut previous_tags: Vec<&str> = Vec::with_capacity(entry.tags.len());
    for tag in &entry.tags {
        if tag.trim().is_empty()
            || !safe_market_text(tag, MARKET_TAG_MAX_CHARS, false)
            || previous_tags.contains(&tag.as_str())
        {
            return false;
        }
        previous_tags.push(tag.as_str());
    }
    if let Some(instructions) = entry.instructions.as_deref()
        && (instructions.trim().is_empty()
            || instructions.len() > MARKET_INSTRUCTIONS_MAX_BYTES
            || !safe_market_text(instructions, MARKET_INSTRUCTIONS_MAX_BYTES, true))
    {
        return false;
    }
    if let Some(checksum) = entry.checksum.as_deref()
        && (!valid_market_checksum(checksum) || entry.instructions.is_none())
    {
        return false;
    }
    !(entry.installable
        && (entry.kind != MarketKind::Skill
            || entry.instructions.is_none()
            || entry.checksum.is_none()))
}

/// Parse a catalog page from the gateway envelope or a bare camelCase object.
///
/// Every entry is validated structurally (ids, safe text, limits, checksum shape) so a malformed
/// record is rejected instead of being shown as installable. The client cannot verify the
/// SHA-256 digest itself; the gateway verifies it again before installation.
pub(crate) fn parse_market_page(value: Value) -> Result<MarketPage, ClientError> {
    let payload = unwrap_envelope(value)?;
    let page: MarketPage = serde_json::from_value(payload).map_err(|_| invalid_market())?;
    if page.limit == 0
        || page.limit > MARKET_PAGE_MAX_LIMIT
        || page.items.len() > page.limit as usize
        || u64::from(page.offset) + page.items.len() as u64 > page.total
    {
        return Err(invalid_market());
    }
    for (index, entry) in page.items.iter().enumerate() {
        if !validate_market_entry(entry)
            || page.items[..index]
                .iter()
                .any(|previous| previous.id == entry.id)
        {
            return Err(invalid_market());
        }
    }
    Ok(page)
}

fn invalid_agent() -> ClientError {
    ClientError::InvalidResponse("agent response does not match the contract".to_owned())
}

fn invalid_agent_run() -> ClientError {
    ClientError::InvalidResponse("agent run response does not match the contract".to_owned())
}

fn validate_agent(profile: &AgentProfile) -> Result<(), ClientError> {
    if profile.id.trim().is_empty()
        || profile.name.trim().is_empty()
        || profile.name.chars().count() > AGENT_NAME_MAX_CHARS
        || profile.description.chars().count() > AGENT_DESCRIPTION_MAX_CHARS
        || profile.instructions.trim().is_empty()
        || profile.instructions.len() > AGENT_INSTRUCTIONS_MAX_BYTES
        || profile.instructions.contains('\0')
        || profile.visibility != AGENT_VISIBILITY_PRIVATE
        || profile.updated_at < profile.created_at
    {
        return Err(invalid_agent());
    }
    if let Some(model) = &profile.model
        && (model.trim().is_empty()
            || model.chars().count() > AGENT_MODEL_MAX_CHARS
            || model.contains('\0')
            || model != model.trim())
    {
        return Err(invalid_agent());
    }
    if profile.tools.len() > AGENT_TOOLS_MAX_COUNT
        || profile.tools.iter().any(|tool| {
            tool.trim().is_empty()
                || tool.chars().count() > AGENT_TOOL_NAME_MAX_CHARS
                || tool.contains('\0')
        })
    {
        return Err(invalid_agent());
    }
    Ok(())
}

/// Parse one agent profile from the gateway envelope or a bare camelCase object.
pub(crate) fn parse_agent(value: Value) -> Result<AgentProfile, ClientError> {
    let payload = unwrap_envelope(value)?;
    let profile: AgentProfile = serde_json::from_value(payload).map_err(|_| invalid_agent())?;
    validate_agent(&profile)?;
    Ok(profile)
}

/// Parse a page of agent profiles; validates every item and the page counters.
pub(crate) fn parse_agent_page(value: Value) -> Result<AgentPage, ClientError> {
    let payload = unwrap_envelope(value)?;
    let page: AgentPage = serde_json::from_value(payload).map_err(|_| invalid_agent())?;
    if page.limit == 0 || page.limit > AGENT_PAGE_MAX_LIMIT || page.total < page.items.len() as u64
    {
        return Err(invalid_agent());
    }
    for profile in &page.items {
        validate_agent(profile)?;
    }
    Ok(page)
}

fn invalid_admin_user() -> ClientError {
    ClientError::InvalidResponse("admin user response does not match the contract".to_owned())
}

fn invalid_admin_audit() -> ClientError {
    ClientError::InvalidResponse("admin audit response does not match the contract".to_owned())
}

fn validate_admin_user(user: &AdminUser) -> Result<(), ClientError> {
    if user.id.trim().is_empty()
        || user.role.trim().is_empty()
        || user.created_at < 0
        || user.updated_at < user.created_at
    {
        return Err(invalid_admin_user());
    }
    Ok(())
}

/// Parse one safe user projection from the gateway envelope or a bare camelCase object.
pub(crate) fn parse_admin_user(value: Value) -> Result<AdminUser, ClientError> {
    let payload = unwrap_envelope(value)?;
    let user: AdminUser = serde_json::from_value(payload).map_err(|_| invalid_admin_user())?;
    validate_admin_user(&user)?;
    Ok(user)
}

/// Parse a page of safe user projections; validates page counters and every item.
pub(crate) fn parse_admin_user_page(value: Value) -> Result<AdminUserPage, ClientError> {
    let payload = unwrap_envelope(value)?;
    let page: AdminUserPage = serde_json::from_value(payload).map_err(|_| invalid_admin_user())?;
    if page.limit == 0 || page.limit > ADMIN_USERS_MAX_LIMIT || page.total < page.items.len() as u64
    {
        return Err(invalid_admin_user());
    }
    for user in &page.items {
        validate_admin_user(user)?;
    }
    Ok(page)
}

fn validate_audit_event(event: &AuditEvent) -> Result<(), ClientError> {
    if event.id.trim().is_empty()
        || event.actor_user_id.trim().is_empty()
        || event.action.trim().is_empty()
        || event.target_type.trim().is_empty()
        || event.tenant_id <= 0
        || event.created_at < 0
        || !event.details.is_object()
    {
        return Err(invalid_admin_audit());
    }
    Ok(())
}

/// Parse a page of audit events; validates page counters and every item's required fields.
///
/// The event `details` value must be a JSON object (the gateway always returns the redacted
/// object it stored); a malformed page is rejected rather than rendered with invented data.
pub(crate) fn parse_admin_audit_page(value: Value) -> Result<AuditPage, ClientError> {
    let payload = unwrap_envelope(value)?;
    let page: AuditPage = serde_json::from_value(payload).map_err(|_| invalid_admin_audit())?;
    if page.limit == 0 || page.limit > ADMIN_AUDIT_MAX_LIMIT || page.total < page.items.len() as u64
    {
        return Err(invalid_admin_audit());
    }
    for event in &page.items {
        validate_audit_event(event)?;
    }
    Ok(page)
}

fn invalid_device() -> ClientError {
    ClientError::InvalidResponse("device response does not match the contract".to_owned())
}

fn invalid_device_revoke() -> ClientError {
    ClientError::InvalidResponse(
        "device revocation response does not match the contract".to_owned(),
    )
}

fn validate_device(device: &Device) -> Result<(), ClientError> {
    if device.device_id.trim().is_empty()
        || device.key_id.trim().is_empty()
        || device.algorithm.trim().is_empty()
        || device.created_at < 0
        || device.updated_at < device.created_at
        || device.last_seen_at.is_some_and(|seen| seen < 0)
        || device.revoked_at.is_some_and(|revoked| revoked < 0)
    {
        return Err(invalid_device());
    }
    Ok(())
}

/// Fields every device object must carry. Serde alone would accept a missing `Option` field
/// as `None`, which would silently turn "never seen" / "not revoked" into a client default.
const REQUIRED_DEVICE_FIELDS: [&str; 8] = [
    "device_id",
    "key_id",
    "algorithm",
    "created_at",
    "updated_at",
    "last_seen_at",
    "revoked_at",
    "online",
];

/// Parse `GET /v1/devices`; every item must carry all server fields, including `online`.
///
/// The `online` flag is kept exactly as returned. A malformed payload is rejected instead of
/// being rendered as an empty or offline device list.
pub(crate) fn parse_device_list(value: Value) -> Result<DeviceList, ClientError> {
    let payload = unwrap_envelope(value)?;
    let raw_devices = payload
        .get("devices")
        .and_then(Value::as_array)
        .ok_or_else(invalid_device)?;
    for raw in raw_devices {
        let Some(object) = raw.as_object() else {
            return Err(invalid_device());
        };
        if !REQUIRED_DEVICE_FIELDS
            .iter()
            .all(|field| object.contains_key(*field))
        {
            return Err(invalid_device());
        }
    }
    let list: DeviceList = serde_json::from_value(payload).map_err(|_| invalid_device())?;
    for device in &list.devices {
        validate_device(device)?;
    }
    Ok(list)
}

/// Parse `DELETE /v1/devices/{id}`; the server must confirm the revocation with a timestamp.
pub(crate) fn parse_revoke_device_result(value: Value) -> Result<RevokeDeviceResult, ClientError> {
    let payload = unwrap_envelope(value)?;
    let result: RevokeDeviceResult =
        serde_json::from_value(payload).map_err(|_| invalid_device_revoke())?;
    if result.device_id.trim().is_empty()
        || !result.revoked
        || result.revoked_at.is_none_or(|revoked| revoked < 0)
    {
        return Err(invalid_device_revoke());
    }
    Ok(result)
}

#[derive(Deserialize)]
struct WireAgentRun {
    #[serde(rename = "sessionId", alias = "session_id")]
    session_id: String,
    #[serde(rename = "agentId", alias = "agent_id")]
    agent_id: String,
    #[serde(rename = "agentName", alias = "agent_name")]
    agent_name: String,
    turn: Value,
}

/// Parse the result of `POST /v1/agents/{id}/run`.
///
/// The wrapper fields are camelCase; the nested turn keeps the existing turn wire shape and is
/// parsed with the same strict terminal-status validation as [`parse_turn_result`].
pub(crate) fn parse_agent_run_result(value: Value) -> Result<AgentRunResult, ClientError> {
    let payload = unwrap_envelope(value)?;
    let wire: WireAgentRun = serde_json::from_value(payload).map_err(|_| invalid_agent_run())?;
    if wire.session_id.trim().is_empty()
        || wire.agent_id.trim().is_empty()
        || wire.agent_name.trim().is_empty()
    {
        return Err(invalid_agent_run());
    }
    let turn = parse_turn_result(wire.turn).map_err(|_| invalid_agent_run())?;
    Ok(AgentRunResult {
        session_id: wire.session_id,
        agent_id: wire.agent_id,
        agent_name: wire.agent_name,
        turn,
    })
}

fn invalid_attachment() -> ClientError {
    ClientError::InvalidResponse("attachment response does not match the contract".to_owned())
}

/// Parse one attachment metadata record from the gateway envelope or a bare camelCase object.
///
/// The record must belong to `expected_session_id`, must carry all safe fields and its
/// `state` must agree with `messageId` (`pending` without a message, `bound` with one).
/// Storage keys, paths and bytes are never part of this DTO.
pub(crate) fn parse_attachment(
    value: Value,
    expected_session_id: &str,
) -> Result<Attachment, ClientError> {
    let payload = unwrap_envelope(value)?;
    if !payload.is_object() {
        return Err(invalid_attachment());
    }
    let record: Attachment = serde_json::from_value(payload).map_err(|_| invalid_attachment())?;
    validate_attachment_record(&record, expected_session_id)?;
    Ok(record)
}

/// Parse the attachment list of one session from the gateway envelope.
///
/// Validates exact counters (`total == items.len()`), every record and duplicate ids; every
/// record must belong to `expected_session_id`.
pub(crate) fn parse_attachment_list(
    value: Value,
    expected_session_id: &str,
) -> Result<AttachmentList, ClientError> {
    let payload = unwrap_envelope(value)?;
    if !payload.is_object() {
        return Err(invalid_attachment());
    }
    let list: AttachmentList = serde_json::from_value(payload).map_err(|_| invalid_attachment())?;
    if list.total != list.items.len() {
        return Err(invalid_attachment());
    }
    let mut seen = std::collections::HashSet::with_capacity(list.items.len());
    for item in &list.items {
        validate_attachment_record(item, expected_session_id)?;
        if !seen.insert(item.id.as_str()) {
            return Err(invalid_attachment());
        }
    }
    Ok(list)
}

fn invalid_media() -> ClientError {
    ClientError::InvalidResponse("media response does not match the contract".to_owned())
}

fn is_lower_hex_sha256(raw: &str) -> bool {
    raw.len() == 64
        && raw
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn validate_media_asset(asset: &MediaAsset) -> Result<(), ClientError> {
    let filename = asset.filename.trim();
    if asset.id.trim().is_empty()
        || asset.id.contains('\0')
        || filename.is_empty()
        || asset.filename.chars().count() > MEDIA_MAX_FILENAME_CHARS
        || asset
            .filename
            .chars()
            .any(|ch| ch == '\0' || ch == '/' || ch == '\\' || ch.is_control())
        || !MEDIA_ALLOWED_TYPES.contains(&asset.media_type.as_str())
        || asset.size == 0
        || asset.size > MEDIA_MAX_BYTES as u64
        || !is_lower_hex_sha256(&asset.sha256)
        || asset.created_at < 0
    {
        return Err(invalid_media());
    }
    Ok(())
}

/// Parse one media metadata record from the gateway envelope or a bare camelCase object.
pub(crate) fn parse_media_asset(value: Value) -> Result<MediaAsset, ClientError> {
    let payload = unwrap_envelope(value)?;
    let asset: MediaAsset = serde_json::from_value(payload).map_err(|_| invalid_media())?;
    validate_media_asset(&asset)?;
    Ok(asset)
}

/// Parse a page of media metadata; validates the page counters, every item and duplicate ids.
pub(crate) fn parse_media_page(value: Value) -> Result<MediaPage, ClientError> {
    let payload = unwrap_envelope(value)?;
    let page: MediaPage = serde_json::from_value(payload).map_err(|_| invalid_media())?;
    if page.limit == 0 || page.limit > MEDIA_PAGE_MAX_LIMIT || page.total < page.items.len() as u64
    {
        return Err(invalid_media());
    }
    for (index, asset) in page.items.iter().enumerate() {
        validate_media_asset(asset)?;
        if page.items[..index]
            .iter()
            .any(|previous| previous.id == asset.id)
        {
            return Err(invalid_media());
        }
    }
    Ok(page)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct WireMediaContent {
    id: String,
    media_type: String,
    size: u64,
    sha256: String,
    data_base64: String,
}

/// Parse `GET /v1/media/{id}/content`: strict base64, exact size, and UTF-8 for text.
pub(crate) fn parse_media_content(value: Value) -> Result<MediaContent, ClientError> {
    let payload = unwrap_envelope(value)?;
    let wire: WireMediaContent = serde_json::from_value(payload).map_err(|_| invalid_media())?;
    if wire.id.trim().is_empty()
        || wire.id.contains('\0')
        || !MEDIA_ALLOWED_TYPES.contains(&wire.media_type.as_str())
        || wire.size == 0
        || wire.size > MEDIA_MAX_BYTES as u64
        || !is_lower_hex_sha256(&wire.sha256)
        || wire.data_base64.len() > MEDIA_UPLOAD_MAX_BASE64_BYTES
    {
        return Err(invalid_media());
    }
    let Some(data) = base64_decode_strict(&wire.data_base64) else {
        return Err(invalid_media());
    };
    if data.len() as u64 != wire.size {
        return Err(invalid_media());
    }
    if wire.media_type == "text/plain" && std::str::from_utf8(&data).is_err() {
        return Err(invalid_media());
    }
    Ok(MediaContent {
        id: wire.id,
        media_type: wire.media_type,
        size: wire.size,
        sha256: wire.sha256,
        data,
    })
}

/// Parse one memory entry from the gateway envelope or a bare camelCase object.
///
/// An empty / missing id is rejected as an invalid response; a server record with an empty
/// content string is passed through so the UI can show what the store actually returned.
pub(crate) fn parse_memory(value: Value) -> Result<MemoryItem, ClientError> {
    let payload = unwrap_envelope(value)?;
    let item: MemoryItem = serde_json::from_value(payload).map_err(|_| invalid_memory())?;
    if item.id.trim().is_empty() {
        return Err(invalid_memory());
    }
    Ok(item)
}

/// Parse a memory page from the gateway envelope or a bare camelCase object.
///
/// Missing counters / `items` default to zero / empty; items with empty ids are rejected.
pub(crate) fn parse_memory_list(value: Value) -> Result<MemoryListResponse, ClientError> {
    let payload = unwrap_envelope(value)?;
    let page: MemoryListResponse = serde_json::from_value(payload).map_err(|_| invalid_memory())?;
    if page.items.iter().any(|item| item.id.trim().is_empty()) {
        return Err(invalid_memory());
    }
    Ok(page)
}

/// Parse `{"deleted": N}` from a purge response.
pub(crate) fn parse_memory_purge(value: Value) -> Result<u64, ClientError> {
    let payload = unwrap_envelope(value)?;
    payload
        .get("deleted")
        .and_then(Value::as_u64)
        .ok_or_else(invalid_memory)
}

fn invalid_knowledge_base() -> ClientError {
    ClientError::InvalidResponse("knowledge base response does not match the contract".to_owned())
}

fn invalid_knowledge_document() -> ClientError {
    ClientError::InvalidResponse(
        "knowledge document response does not match the contract".to_owned(),
    )
}

fn invalid_knowledge_page() -> ClientError {
    ClientError::InvalidResponse("knowledge page response does not match the contract".to_owned())
}

fn invalid_knowledge_search() -> ClientError {
    ClientError::InvalidResponse("knowledge search response does not match the contract".to_owned())
}

fn validate_knowledge_base(base: &KnowledgeBase) -> Result<(), ClientError> {
    if base.id.trim().is_empty()
        || base.name.trim().is_empty()
        || base.name.chars().count() > KNOWLEDGE_NAME_MAX_CHARS
        || base.description.chars().count() > KNOWLEDGE_DESCRIPTION_MAX_CHARS
        || base.updated_at < base.created_at
    {
        return Err(invalid_knowledge_base());
    }
    Ok(())
}

fn validate_knowledge_summary(summary: &KnowledgeDocumentSummary) -> Result<(), ClientError> {
    if summary.id.trim().is_empty()
        || summary.kb_id.trim().is_empty()
        || summary.title.trim().is_empty()
        || summary.title.chars().count() > KNOWLEDGE_TITLE_MAX_CHARS
        || !AVAILABLE_KNOWLEDGE_FORMATS.contains(&summary.format.as_str())
        || summary.content_bytes > KNOWLEDGE_DOCUMENT_CONTENT_MAX_BYTES as u64
        || summary.tags.len() > KNOWLEDGE_TAGS_MAX_COUNT
        || summary
            .tags
            .iter()
            .any(|tag| tag.trim().is_empty() || tag.chars().count() > KNOWLEDGE_TAG_MAX_CHARS)
        || summary.source.as_deref().is_some_and(|source| {
            source.trim().is_empty() || source.chars().count() > KNOWLEDGE_SOURCE_MAX_CHARS
        })
        || summary.updated_at < summary.created_at
    {
        return Err(invalid_knowledge_document());
    }
    Ok(())
}

fn validate_knowledge_document(document: &KnowledgeDocument) -> Result<(), ClientError> {
    validate_knowledge_summary(&document.summary)?;
    if document.content.trim().is_empty()
        || document.content.len() > KNOWLEDGE_DOCUMENT_CONTENT_MAX_BYTES
        || document.content.contains('\0')
        || document.content.len() as u64 != document.summary.content_bytes
    {
        return Err(invalid_knowledge_document());
    }
    Ok(())
}

fn validate_knowledge_page(limit: u32, total: u64, item_count: usize) -> bool {
    limit != 0 && limit <= KNOWLEDGE_PAGE_MAX_LIMIT && total >= item_count as u64
}

/// Parse one knowledge base from the gateway envelope or a bare camelCase object.
pub(crate) fn parse_knowledge_base(value: Value) -> Result<KnowledgeBase, ClientError> {
    let payload = unwrap_envelope(value)?;
    let base: KnowledgeBase =
        serde_json::from_value(payload).map_err(|_| invalid_knowledge_base())?;
    validate_knowledge_base(&base)?;
    Ok(base)
}

/// Parse a page of knowledge bases; validates ids, names and the page counters.
pub(crate) fn parse_knowledge_base_page(value: Value) -> Result<KnowledgeBasePage, ClientError> {
    let payload = unwrap_envelope(value)?;
    let page: KnowledgeBasePage =
        serde_json::from_value(payload).map_err(|_| invalid_knowledge_page())?;
    if !validate_knowledge_page(page.limit, page.total, page.items.len()) {
        return Err(invalid_knowledge_page());
    }
    for base in &page.items {
        validate_knowledge_base(base)?;
    }
    Ok(page)
}

/// Parse one full document; requires the stored byte count to match the returned body.
pub(crate) fn parse_knowledge_document(value: Value) -> Result<KnowledgeDocument, ClientError> {
    let payload = unwrap_envelope(value)?;
    let document: KnowledgeDocument =
        serde_json::from_value(payload).map_err(|_| invalid_knowledge_document())?;
    validate_knowledge_document(&document)?;
    Ok(document)
}

/// Parse a page of document summaries (no bodies returned).
pub(crate) fn parse_knowledge_document_page(
    value: Value,
) -> Result<KnowledgeDocumentPage, ClientError> {
    let payload = unwrap_envelope(value)?;
    let page: KnowledgeDocumentPage =
        serde_json::from_value(payload).map_err(|_| invalid_knowledge_page())?;
    if !validate_knowledge_page(page.limit, page.total, page.items.len()) {
        return Err(invalid_knowledge_page());
    }
    for summary in &page.items {
        validate_knowledge_summary(summary)?;
    }
    Ok(page)
}

/// Parse a page of keyword-search hits; the query must echo as a valid non-blank query.
pub(crate) fn parse_knowledge_search_page(
    value: Value,
) -> Result<KnowledgeSearchPage, ClientError> {
    let payload = unwrap_envelope(value)?;
    let page: KnowledgeSearchPage =
        serde_json::from_value(payload).map_err(|_| invalid_knowledge_search())?;
    if page.query.trim().is_empty()
        || page.query.chars().count() > KNOWLEDGE_SEARCH_MAX_CHARS
        || !validate_knowledge_page(page.limit, page.total, page.items.len())
    {
        return Err(invalid_knowledge_search());
    }
    for hit in &page.items {
        validate_knowledge_summary(&hit.document).map_err(|_| invalid_knowledge_search())?;
        if hit.snippet.chars().count() > KNOWLEDGE_SNIPPET_MAX_CHARS + 2 {
            return Err(invalid_knowledge_search());
        }
    }
    Ok(page)
}

fn invalid_knowledge_ingest_job() -> ClientError {
    ClientError::InvalidResponse(
        "knowledge ingest job response does not match the contract".to_owned(),
    )
}

fn invalid_knowledge_chunk() -> ClientError {
    ClientError::InvalidResponse("knowledge chunk response does not match the contract".to_owned())
}

fn invalid_knowledge_chunk_page() -> ClientError {
    ClientError::InvalidResponse(
        "knowledge chunk page response does not match the contract".to_owned(),
    )
}

fn invalid_knowledge_chunk_search() -> ClientError {
    ClientError::InvalidResponse(
        "chunk-level knowledge search response does not match the contract".to_owned(),
    )
}

fn knowledge_id_is_valid(value: &str) -> bool {
    !value.trim().is_empty()
}

fn knowledge_heading_is_valid(heading: &str) -> bool {
    !heading.trim().is_empty()
        && heading.chars().count() <= KNOWLEDGE_HEADING_MAX_CHARS
        && !heading.contains(['\0', '\n', '\r'])
}

fn knowledge_error_text_is_valid(error: &str) -> bool {
    !error.trim().is_empty()
        && error.chars().count() <= KNOWLEDGE_INGEST_ERROR_MAX_CHARS
        && !error.contains('\0')
}

fn knowledge_chunk_hash_is_valid(hash: &str) -> bool {
    hash.len() == 16 && hash.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn validate_knowledge_ingest_job(job: &KnowledgeIngestJob) -> bool {
    if !knowledge_id_is_valid(&job.id)
        || !knowledge_id_is_valid(&job.document_id)
        || !knowledge_id_is_valid(&job.kb_id)
        || job.progress > 100
        || job.processed_chunks > job.total_chunks
        || job.created_at < 0
        || job.updated_at < job.created_at
    {
        return false;
    }
    if job
        .started_at
        .is_some_and(|started| started < job.created_at)
    {
        return false;
    }
    if job
        .finished_at
        .is_some_and(|finished| job.started_at.is_none_or(|started| finished < started))
    {
        return false;
    }
    match job.status.as_str() {
        KNOWLEDGE_INGEST_STATUS_QUEUED => {
            job.started_at.is_none()
                && job.finished_at.is_none()
                && job.progress == 0
                && job.total_chunks == 0
                && job.processed_chunks == 0
                && job.error.is_none()
        }
        KNOWLEDGE_INGEST_STATUS_RUNNING => {
            job.started_at.is_some() && job.finished_at.is_none() && job.error.is_none()
        }
        KNOWLEDGE_INGEST_STATUS_SUCCEEDED => {
            job.started_at.is_some()
                && job.finished_at.is_some()
                && job.progress == 100
                && job.total_chunks > 0
                && job.processed_chunks == job.total_chunks
                && job.error.is_none()
        }
        KNOWLEDGE_INGEST_STATUS_FAILED => {
            job.started_at.is_some()
                && job.finished_at.is_some()
                && job.progress == 0
                && job.total_chunks == 0
                && job.processed_chunks == 0
                && job
                    .error
                    .as_deref()
                    .is_some_and(knowledge_error_text_is_valid)
        }
        _ => false,
    }
}

/// Parse and validate one ingest job (from the latest-job, by-id or ingest endpoint).
pub(crate) fn parse_knowledge_ingest_job(value: Value) -> Result<KnowledgeIngestJob, ClientError> {
    let payload = unwrap_envelope(value)?;
    let job: KnowledgeIngestJob =
        serde_json::from_value(payload).map_err(|_| invalid_knowledge_ingest_job())?;
    if !validate_knowledge_ingest_job(&job) {
        return Err(invalid_knowledge_ingest_job());
    }
    Ok(job)
}

fn validate_knowledge_chunk(chunk: &KnowledgeChunk) -> bool {
    if !knowledge_id_is_valid(&chunk.id)
        || !knowledge_id_is_valid(&chunk.document_id)
        || !knowledge_id_is_valid(&chunk.kb_id)
        || (chunk.chunk_index as usize) >= KNOWLEDGE_CHUNK_MAX_PER_DOCUMENT
        || chunk.content.is_empty()
        || chunk.content.contains('\0')
        || chunk.created_at < 0
        || !knowledge_chunk_hash_is_valid(&chunk.content_hash)
    {
        return false;
    }
    if chunk
        .heading
        .as_deref()
        .is_some_and(|heading| !knowledge_heading_is_valid(heading))
    {
        return false;
    }
    let char_count = chunk.content.chars().count();
    if char_count == 0
        || char_count > KNOWLEDGE_CHUNK_MAX_CHARS
        || char_count != chunk.char_count as usize
        || chunk.content.len() != chunk.byte_count as usize
    {
        return false;
    }
    let char_end = u64::from(chunk.char_offset) + u64::from(chunk.char_count);
    let byte_end = u64::from(chunk.byte_offset) + u64::from(chunk.byte_count);
    let document_limit = KNOWLEDGE_DOCUMENT_CONTENT_MAX_BYTES as u64;
    if char_end > document_limit || byte_end > document_limit {
        return false;
    }
    true
}

fn validate_knowledge_page_shape(limit: u32, total: u64, offset: u32, item_count: usize) -> bool {
    (1..=KNOWLEDGE_PAGE_MAX_LIMIT).contains(&limit)
        && item_count <= limit as usize
        && u64::from(offset).saturating_add(item_count as u64) <= total
}

/// Parse and validate one page of chunks ordered by strictly increasing `chunk_index`.
pub(crate) fn parse_knowledge_chunk_page(value: Value) -> Result<KnowledgeChunkPage, ClientError> {
    let payload = unwrap_envelope(value)?;
    let page: KnowledgeChunkPage =
        serde_json::from_value(payload).map_err(|_| invalid_knowledge_chunk_page())?;
    if !validate_knowledge_page_shape(page.limit, page.total, page.offset, page.items.len()) {
        return Err(invalid_knowledge_chunk_page());
    }
    let mut previous_index = None;
    for chunk in &page.items {
        if !validate_knowledge_chunk(chunk) {
            return Err(invalid_knowledge_chunk());
        }
        if previous_index.is_some_and(|previous| chunk.chunk_index <= previous) {
            return Err(invalid_knowledge_chunk_page());
        }
        previous_index = Some(chunk.chunk_index);
    }
    Ok(page)
}

fn validate_knowledge_chunk_search_hit(hit: &KnowledgeChunkSearchHit) -> bool {
    let offsets_ok = hit.offset == hit.char_offset
        && hit.char_offset < KNOWLEDGE_DOCUMENT_CONTENT_MAX_BYTES as u32
        && hit.byte_offset < KNOWLEDGE_DOCUMENT_CONTENT_MAX_BYTES as u32;
    let snippet_ok = !hit.snippet.is_empty()
        && hit.snippet.chars().count() <= KNOWLEDGE_SNIPPET_MAX_CHARS + 2
        && !hit.snippet.contains('\0');
    let score_ok = hit.score.is_finite() && hit.score >= 0.0;
    let heading_ok = hit
        .heading
        .as_deref()
        .is_none_or(knowledge_heading_is_valid);
    knowledge_id_is_valid(&hit.chunk_id)
        && knowledge_id_is_valid(&hit.document_id)
        && knowledge_id_is_valid(&hit.kb_id)
        && !hit.title.trim().is_empty()
        && hit.title.chars().count() <= KNOWLEDGE_TITLE_MAX_CHARS
        && (hit.chunk_index as usize) < KNOWLEDGE_CHUNK_MAX_PER_DOCUMENT
        && heading_ok
        && snippet_ok
        && offsets_ok
        && score_ok
}

fn validate_knowledge_search_backend(mode: &str, backend: &str) -> bool {
    match mode {
        KNOWLEDGE_SEARCH_MODE_KEYWORD => backend == KNOWLEDGE_SEARCH_BACKEND_LIKE,
        KNOWLEDGE_SEARCH_MODE_CHUNK => {
            matches!(
                backend,
                KNOWLEDGE_SEARCH_BACKEND_FTS5 | KNOWLEDGE_SEARCH_BACKEND_LIKE
            )
        }
        KNOWLEDGE_SEARCH_MODE_HYBRID => {
            matches!(
                backend,
                KNOWLEDGE_SEARCH_BACKEND_FTS5_LIKE | KNOWLEDGE_SEARCH_BACKEND_LIKE
            )
        }
        _ => false,
    }
}

/// Parse and validate a chunk-level search page, including item ranks, offsets, mode/backend
/// agreement and page counters.
pub(crate) fn parse_knowledge_chunk_search_page(
    value: Value,
) -> Result<KnowledgeChunkSearchPage, ClientError> {
    let payload = unwrap_envelope(value)?;
    let page: KnowledgeChunkSearchPage =
        serde_json::from_value(payload).map_err(|_| invalid_knowledge_chunk_search())?;
    if page.query.trim().is_empty()
        || page.query.chars().count() > KNOWLEDGE_SEARCH_MAX_CHARS
        || !validate_knowledge_search_backend(&page.mode, &page.backend)
        || !validate_knowledge_page_shape(page.limit, page.total, page.offset, page.items.len())
    {
        return Err(invalid_knowledge_chunk_search());
    }
    for (position, hit) in page.items.iter().enumerate() {
        if !validate_knowledge_chunk_search_hit(hit) {
            return Err(invalid_knowledge_chunk_search());
        }
        let expected_rank = u64::from(page.offset) + position as u64 + 1;
        if hit.rank != expected_rank {
            return Err(invalid_knowledge_chunk_search());
        }
    }
    Ok(page)
}

/// Parse a workspace tree payload from the gateway envelope or a bare camelCase object.
///
/// Missing collections default to empty; a payload that is not a JSON object, or has fields of
/// the wrong type, is rejected as an invalid response. Entry paths are returned verbatim and
/// the gateway remains the authority on which paths exist inside the workspace.
pub(crate) fn parse_workspace_tree(value: Value) -> Result<WorkspaceTree, ClientError> {
    let payload = unwrap_envelope(value)?;
    serde_json::from_value(payload).map_err(|_| invalid_workspace_tree())
}

/// Parse a workspace file payload from the gateway envelope or a bare camelCase object.
///
/// Missing fields default to empty/zero; a payload that is not a JSON object, or has fields of
/// the wrong type (for example a negative byte count), is rejected as an invalid response.
pub(crate) fn parse_workspace_file(value: Value) -> Result<WorkspaceFile, ClientError> {
    let payload = unwrap_envelope(value)?;
    serde_json::from_value(payload).map_err(|_| invalid_workspace_file())
}

/// Parse and validate a workspace search payload from the gateway envelope or a bare
/// object.
///
/// The parser requires every documented field and rejects malformed values: an empty,
/// over-long or line-breaking query; a path that is not workspace-relative (absolute, drive
/// prefixed, or containing `..`); a depth above 16; a limit outside `1..=200` or smaller
/// than the returned match count; more than 5000 scanned files; unknown match kinds; content
/// matches without a 1-based line and clipped text; and name matches that unexpectedly carry
/// line/text. The gateway remains the authority on which paths exist.
pub(crate) fn parse_workspace_search_results(
    value: Value,
) -> Result<WorkspaceSearchResults, ClientError> {
    let payload = unwrap_envelope(value)?;
    let results: WorkspaceSearchResults =
        serde_json::from_value(payload).map_err(|_| invalid_workspace_search())?;
    if !validate_workspace_search_results(&results) {
        return Err(invalid_workspace_search());
    }
    Ok(results)
}

/// Parse and validate read-only Git status from the gateway envelope or a bare object.
///
/// Every documented field is required. The parser rejects workspace-escaping paths, status
/// pairs outside porcelain v2 (`??`, unmerged pairs such as `UU`, or ordinary pairs drawn
/// from `.MTADRC`), untracked/conflicted flags that contradict the status pair, a `clean`
/// flag that contradicts `entries`/`truncated`, more than 500 entries, an empty branch name,
/// a HEAD that is not a full 40- or 64-hex-object-id, and a `detached` flag that contradicts
/// the branch name. The gateway remains the authority on the repository state.
pub(crate) fn parse_workspace_git_status(value: Value) -> Result<WorkspaceGitStatus, ClientError> {
    let payload = unwrap_envelope(value)?;
    let status: WorkspaceGitStatus =
        serde_json::from_value(payload).map_err(|_| invalid_workspace_git_status())?;
    if !validate_workspace_git_status(&status) {
        return Err(invalid_workspace_git_status());
    }
    Ok(status)
}

/// Parse and validate a read-only Git diff from the gateway envelope or a bare object.
///
/// `bytes` must equal the actual diff length, must not exceed `limit`, and `limit` must be
/// within `1..=512 KiB`. Over-limit diffs are an HTTP 413 error, never a truncated patch.
pub(crate) fn parse_workspace_git_diff(value: Value) -> Result<WorkspaceGitDiff, ClientError> {
    let payload = unwrap_envelope(value)?;
    let diff: WorkspaceGitDiff =
        serde_json::from_value(payload).map_err(|_| invalid_workspace_git_diff())?;
    if !validate_workspace_git_diff(&diff) {
        return Err(invalid_workspace_git_diff());
    }
    Ok(diff)
}

/// Whether `path` is a workspace-relative path that cannot name a host location.
///
/// The root is `"."`. Absolute paths (including drive-prefixed Windows paths, `\\server`
/// and `/`), NUL/line breaks, and any `..` segment are rejected. Both `/` and `\` are
/// accepted as separators so a normalized gateway path on either platform parses.
fn is_workspace_relative_path(path: &str) -> bool {
    if path.is_empty()
        || path.starts_with('/')
        || path.starts_with('\\')
        || path.contains(['\0', '\r', '\n'])
    {
        return false;
    }
    let mut chars = path.chars();
    if matches!(
        (chars.next(), chars.next()),
        (Some(letter), Some(':')) if letter.is_ascii_alphabetic()
    ) {
        return false;
    }
    !path.split(['/', '\\']).any(|segment| segment == "..")
}

/// Whether `results` satisfies the gateway search contract and engine bounds.
fn validate_workspace_search_results(results: &WorkspaceSearchResults) -> bool {
    let query_ok = !results.query.is_empty()
        && results.query.len() <= WORKSPACE_SEARCH_MAX_QUERY_BYTES
        && !results.query.contains(['\0', '\n', '\r']);
    let bounds_ok = results.depth <= WORKSPACE_SEARCH_MAX_DEPTH
        && (1..=WORKSPACE_SEARCH_MAX_LIMIT).contains(&results.limit)
        && results.matches.len() <= results.limit as usize
        && results.files_scanned <= WORKSPACE_SEARCH_MAX_FILES
        && is_workspace_relative_path(&results.path);
    if !query_ok || !bounds_ok {
        return false;
    }
    results.matches.iter().all(|item| {
        is_workspace_relative_path(&item.path)
            && match item.kind {
                WorkspaceSearchMatchKind::Name => item.line.is_none() && item.text.is_none(),
                WorkspaceSearchMatchKind::Content => {
                    matches!(item.line, Some(line) if line >= 1) && item.text.is_some()
                }
            }
    })
}

/// Unmerged porcelain v2 status pairs (`u` records).
const GIT_UNMERGED_STATUSES: [&str; 7] = ["DD", "AU", "UD", "UA", "DU", "AA", "UU"];

/// Whether a branch name is a non-empty single-line string.
fn is_git_branch_name(branch: &str) -> bool {
    !branch.is_empty() && !branch.chars().any(|c| matches!(c, '\0' | '\n' | '\r'))
}

/// Whether a HEAD value is a full SHA-1 (40) or SHA-256 (64) hexadecimal object id.
fn is_git_oid(head: &str) -> bool {
    (40..=64).contains(&head.len()) && head.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Whether `status` is consistent with the gateway's read-only Git status contract.
fn validate_workspace_git_status(status: &WorkspaceGitStatus) -> bool {
    let branch_ok = status.branch.as_deref().map_or(true, is_git_branch_name);
    let head_ok = status.head.as_deref().map_or(true, is_git_oid);
    let flags_ok = status.detached == status.branch.is_none();
    let clean_ok = status.clean == (status.entries.is_empty() && !status.truncated);
    if !branch_ok || !head_ok || !flags_ok || !clean_ok {
        return false;
    }
    if status.entries.len() > WORKSPACE_GIT_MAX_STATUS_ENTRIES {
        return false;
    }
    status.entries.iter().all(|entry| {
        let pair = entry.status.as_str();
        let untracked_pair = pair == "??";
        let unmerged_pair = GIT_UNMERGED_STATUSES.contains(&pair);
        let ordinary_pair = pair.len() == 2
            && pair
                .bytes()
                .all(|b| matches!(b, b'.' | b'M' | b'T' | b'A' | b'D' | b'R' | b'C'));
        (untracked_pair || unmerged_pair || ordinary_pair)
            && is_workspace_relative_path(&entry.path)
            && entry
                .orig_path
                .as_deref()
                .map_or(true, is_workspace_relative_path)
            && entry.untracked == untracked_pair
            && entry.conflicted == unmerged_pair
    })
}

/// Whether a Git diff payload is internally consistent and within the documented bounds.
fn validate_workspace_git_diff(diff: &WorkspaceGitDiff) -> bool {
    diff.limit > 0
        && diff.limit <= WORKSPACE_GIT_MAX_DIFF_BYTES
        && diff.bytes == diff.diff.len()
        && diff.bytes <= diff.limit
}

/// Parse one message payload, in either gateway or contract shape.
pub(crate) fn parse_message(value: Value) -> Result<MessageSummary, ClientError> {
    let payload = unwrap_envelope(value)?;
    let wire: WireMessage = serde_json::from_value(payload).map_err(|_| invalid_message())?;
    wire.into_summary()
}

/// Parse a message page from the gateway's `items` shape or the contract's `messages` shape.
pub(crate) fn parse_message_list(value: Value) -> Result<MessageListResponse, ClientError> {
    let payload = unwrap_envelope(value)?;
    let Some(object) = payload.as_object() else {
        return Err(invalid_message_list());
    };
    if !object.contains_key("items") && !object.contains_key("messages") {
        return Err(invalid_message_list());
    }
    let page: WireMessagePage =
        serde_json::from_value(payload).map_err(|_| invalid_message_list())?;
    let messages = page
        .items
        .into_iter()
        .map(WireMessage::into_summary)
        .collect::<Result<Vec<_>, _>>()?;
    let total = match page.total {
        Some(total) => usize::try_from(total).map_err(|_| invalid_message_list())?,
        None => messages.len(),
    };
    Ok(MessageListResponse { messages, total })
}

/// A turn record returned by `POST /v1/sessions/{id}/turns`.
///
/// The gateway sends snake_case fields and RFC 3339 message timestamps; camelCase aliases
/// let the client also read its own serialized [`TurnResult`] as a bare payload.
#[derive(Deserialize)]
struct WireTurn {
    #[serde(rename = "turn_id", alias = "turnId")]
    turn_id: String,
    status: String,
    #[serde(default)]
    messages: Vec<WireMessage>,
    #[serde(default, rename = "input_tokens", alias = "inputTokens")]
    input_tokens: u64,
    #[serde(default, rename = "output_tokens", alias = "outputTokens")]
    output_tokens: u64,
    #[serde(default)]
    error: Option<String>,
}

/// Parse a turn result from the gateway envelope or a bare camelCase payload.
///
/// Only the three terminal statuses (`completed`, `failed`, `cancelled`) are accepted.
/// Failure detail is redacted with the same token-pattern sanitizer as gateway error
/// messages; an empty detail is treated as absent.
pub(crate) fn parse_turn_result(value: Value) -> Result<TurnResult, ClientError> {
    let payload = unwrap_envelope(value)?;
    let wire: WireTurn = serde_json::from_value(payload).map_err(|_| invalid_turn())?;
    if !matches!(wire.status.as_str(), "completed" | "failed" | "cancelled") {
        return Err(invalid_turn());
    }
    let messages = wire
        .messages
        .into_iter()
        .map(WireMessage::into_summary)
        .collect::<Result<Vec<_>, _>>()?;
    let error = wire
        .error
        .map(|raw| sanitize_server_message(&raw, &[]))
        .filter(|message| !message.is_empty());
    Ok(TurnResult {
        turn_id: wire.turn_id,
        status: wire.status,
        messages,
        input_tokens: wire.input_tokens,
        output_tokens: wire.output_tokens,
        error,
    })
}

/// Parse an RFC 3339 instant with second or up to nanosecond fractional precision.
///
/// Accepts `Z`/`z` or a numeric offset (`+HH:MM` / `-HH:MM`). Fractional seconds beyond
/// milliseconds are truncated. Returns Unix milliseconds.
fn parse_rfc3339_millis(raw: &str) -> Option<i64> {
    let bytes = raw.as_bytes();
    if bytes.len() < 20 {
        return None;
    }
    if bytes[4] != b'-'
        || bytes[7] != b'-'
        || !matches!(bytes[10], b'T' | b't')
        || bytes[13] != b':'
        || bytes[16] != b':'
    {
        return None;
    }
    let year = parse_digits_i64(raw.get(0..4)?)?;
    let month = parse_digits_u32(raw.get(5..7)?)?;
    let day = parse_digits_u32(raw.get(8..10)?)?;
    let hour = parse_digits_u32(raw.get(11..13)?)?;
    let minute = parse_digits_u32(raw.get(14..16)?)?;
    let second = parse_digits_u32(raw.get(17..19)?)?;
    if !(1..=12).contains(&month)
        || day == 0
        || day > days_in_month(year, month)
        || hour > 23
        || minute > 59
        || second > 60
    {
        return None;
    }

    let mut rest = &raw[19..];
    let mut millis = 0i64;
    if let Some(fraction) = rest.strip_prefix('.') {
        let digits = fraction.bytes().take_while(u8::is_ascii_digit).count();
        if digits == 0 {
            return None;
        }
        let mut scale = 100i64;
        for byte in fraction[..digits].bytes().take(3) {
            millis += i64::from(byte - b'0') * scale;
            scale /= 10;
        }
        rest = &fraction[digits..];
    }

    let offset_seconds = if rest.eq_ignore_ascii_case("Z") {
        0i64
    } else {
        let offset = rest.as_bytes();
        if offset.len() != 6 || !matches!(offset[0], b'+' | b'-') || offset[3] != b':' {
            return None;
        }
        let hours = parse_digits_u32(rest.get(1..3)?)?;
        let minutes = parse_digits_u32(rest.get(4..6)?)?;
        if hours > 23 || minutes > 59 {
            return None;
        }
        let magnitude = i64::from(hours) * 3600 + i64::from(minutes) * 60;
        if offset[0] == b'-' {
            -magnitude
        } else {
            magnitude
        }
    };

    let days = days_from_civil(year, month, day);
    let seconds = days
        .checked_mul(86_400)?
        .checked_add(i64::from(hour) * 3600 + i64::from(minute) * 60 + i64::from(second))?
        .checked_sub(offset_seconds)?;
    seconds.checked_mul(1000)?.checked_add(millis)
}

fn parse_digits_u32(raw: &str) -> Option<u32> {
    if raw.is_empty() || !raw.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    raw.parse().ok()
}

fn parse_digits_i64(raw: &str) -> Option<i64> {
    if raw.is_empty() || !raw.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    raw.parse().ok()
}

fn is_leap_year(year: i64) -> bool {
    (year % 4 == 0 && year % 100 != 0) || year % 400 == 0
}

fn days_in_month(year: i64, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if is_leap_year(year) => 29,
        2 => 28,
        _ => 0,
    }
}

/// Days since 1970-01-01 for a proleptic Gregorian date (Howard Hinnant's algorithm).
fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = if year >= 0 { year } else { year - 399 } / 400;
    let year_of_era = year - era * 400;
    let month_index = i64::from(month) - 3;
    let shifted_month = if month_index < 0 {
        month_index + 12
    } else {
        month_index
    };
    let day_of_year = (153 * shifted_month + 2) / 5 + i64::from(day) - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

#[cfg(test)]
mod tests {
    use super::*;

    fn user_json() -> Value {
        serde_json::json!({
            "id": "usr_1",
            "email": "alice@example.com",
            "name": "Alice",
            "role": "member",
            "tenant_id": 1,
            "password_set": true,
            "must_change_password": false
        })
    }

    #[test]
    fn token_debug_is_redacted() {
        let token = Token::new("chiron_super_secret_value".to_owned());
        let debug = format!("{token:?}");
        assert!(!debug.contains("chiron_super_secret_value"));
        assert_eq!(debug, REDACTED);
        assert!(Token::is_valid("chiron_abc-123"));
        assert!(!Token::is_valid(""));
        assert!(!Token::is_valid("has space"));
        assert!(!Token::is_valid("line\nbreak"));
        assert_eq!(token.bearer_value(), "Bearer chiron_super_secret_value");
    }

    #[test]
    fn sanitizes_server_messages() {
        let secret = "chiron_supersecret_0123456789";
        let message = format!(
            " failed with token {secret}, Bearer abc.def-123, sk-live-ABCDEF0123456789, password=hunter2-secret\nnext\tline "
        );
        let sanitized = sanitize_server_message(&message, &["hunter2-secret"]);
        for leaked in [
            secret,
            "abc.def-123",
            "sk-live-ABCDEF0123456789",
            "hunter2-secret",
            "\n",
            "\t",
        ] {
            assert!(
                !sanitized.contains(leaked),
                "leaked {leaked:?}: {sanitized}"
            );
        }
        assert!(sanitized.contains(REDACTED));
        assert!(sanitized.starts_with("failed with token"));
        assert!(sanitized.contains("password=[REDACTED]"));
        assert!(!sanitized.contains("  "));
    }

    #[test]
    fn sanitizes_long_runs_and_truncates() {
        let hex = "0123456789abcdef0123456789abcdef01234567";
        let sanitized = sanitize_server_message(&format!("id {hex} done"), &[]);
        assert!(!sanitized.contains(hex));
        assert!(sanitized.contains(REDACTED));

        let long = "x".repeat(MAX_SERVER_MESSAGE_CHARS + 50);
        let sanitized = sanitize_server_message(&long, &[]);
        assert_eq!(sanitized.chars().count(), MAX_SERVER_MESSAGE_CHARS + 1);
        assert!(sanitized.ends_with('…'));

        // Ordinary prose is left intact.
        assert_eq!(
            sanitize_server_message("invalid email or password", &[]),
            "invalid email or password"
        );
        assert_eq!(sanitize_server_message("  ", &[]), "");
    }

    #[test]
    fn sanitizes_sensitive_assignments_with_short_values() {
        for (raw, secret) in [
            ("token=abc123", "abc123"),
            ("password: hunter2", "hunter2"),
            ("api_key=\"short-key\"", "short-key"),
            ("x-api-key: k-12345", "k-12345"),
            ("Authorization: Basic dXNlcjpwYXNz", "dXNlcjpwYXNz"),
            (r#"{"client_secret":"s3cr3t"}"#, "s3cr3t"),
        ] {
            let sanitized = sanitize_server_message(raw, &[]);
            assert!(
                !sanitized.contains(secret),
                "{raw} leaked {secret}: {sanitized}"
            );
            assert!(sanitized.contains(REDACTED), "{raw} -> {sanitized}");
        }
        assert_eq!(
            sanitize_server_message("invalid email or password", &[]),
            "invalid email or password"
        );
        assert_eq!(
            sanitize_server_message("token expired", &[]),
            "token expired"
        );
        assert_eq!(
            sanitize_server_message("password=[REDACTED]", &[]),
            "password=[REDACTED]"
        );
    }

    #[test]
    fn error_codes_are_filtered_and_redacted() {
        let (code, message) = parse_error_body(
            br#"{"success":false,"code":"bad<request>","message":"missing title"}"#,
            &[],
        );
        assert_eq!(code.as_deref(), Some("badrequest"));
        assert_eq!(message.as_deref(), Some("missing title"));

        let (code, message) =
            parse_error_body(br#"{"error":"invalid email or password"}"#, &["hunter2"]);
        assert_eq!(code, None);
        assert_eq!(message.as_deref(), Some("invalid email or password"));

        let (code, message) = parse_error_body(b"not json at all", &[]);
        assert_eq!((code, message), (None, None));
    }

    #[test]
    fn parses_gateway_rfc3339_timestamps() {
        assert_eq!(
            parse_rfc3339_millis("2023-11-14T22:13:20Z"),
            Some(1_700_000_000_000)
        );
        assert_eq!(parse_rfc3339_millis("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(
            parse_rfc3339_millis("2024-02-29T00:00:00Z"),
            Some(1_709_164_800_000)
        );
        assert_eq!(
            parse_rfc3339_millis("2023-11-15T00:13:20+02:00"),
            Some(1_700_000_000_000)
        );
        assert_eq!(
            parse_rfc3339_millis("2023-11-14T17:13:20-05:00"),
            Some(1_700_000_000_000)
        );
        assert_eq!(
            parse_rfc3339_millis("1970-01-01T00:00:00.123456Z"),
            Some(123)
        );
        assert_eq!(parse_rfc3339_millis("1970-01-01T00:00:00.1Z"), Some(100));

        for invalid in [
            "1700000000",
            "2023-11-14 22:13:20Z",
            "2023-13-01T00:00:00Z",
            "2023-02-30T00:00:00Z",
            "2023-11-14T24:00:00Z",
            "2023-11-14T22:13:20",
            "2023-11-14T22:13:20.Z",
            "2023-11-14T22:13:20+2:00",
            "not-a-date",
        ] {
            assert_eq!(parse_rfc3339_millis(invalid), None, "{invalid}");
        }
    }

    #[test]
    fn auth_state_401_clears_only_the_token_the_request_used() {
        let auth = AuthState::new();
        let token_a = Token::new("chiron_token_a_0123456789".to_owned());
        let token_b = Token::new("chiron_token_b_0123456789".to_owned());
        auth.set(token_a.clone());

        let error = auth.map_http_error(
            403,
            Some(br#"{"code":"forbidden","message":"denied"}"#),
            Some(&token_a),
            &[],
        );
        assert_eq!(
            error,
            ClientError::HttpStatus {
                status: 403,
                code: Some("forbidden".to_owned()),
                message: Some("denied".to_owned()),
            }
        );
        assert!(auth.is_authenticated(), "a 403 must not clear the token");

        // A stale request (used token_b) failing with 401 must not clear the newer token_a.
        let error =
            auth.map_http_error(401, Some(br#"{"message":"expired"}"#), Some(&token_b), &[]);
        assert_eq!(error, ClientError::Unauthenticated("expired".to_owned()));
        assert!(
            auth.is_authenticated(),
            "a 401 for a token that is no longer current must not clear the current token"
        );

        // A login (no token used) failing with 401 must leave an existing session intact.
        let error = auth.map_http_error(401, Some(br#"{"error":"bad password"}"#), None, &[]);
        assert_eq!(
            error,
            ClientError::Unauthenticated("bad password".to_owned())
        );
        assert!(
            auth.is_authenticated(),
            "a failed login must not clear an existing token"
        );

        let error = auth.map_http_error(401, None, Some(&token_a), &[]);
        assert_eq!(
            error,
            ClientError::Unauthenticated("authentication required".to_owned())
        );
        assert!(!auth.is_authenticated());
    }

    #[test]
    fn auth_state_redacts_tokens_and_extra_secrets_from_errors() {
        let auth = AuthState::new();
        let token = Token::new("chiron_current_secret_0123456789".to_owned());
        auth.set(token.clone());
        let body = serde_json::json!({
            "code": "unauthorized",
            "message": "token chiron_current_secret_0123456789 rejected for password=hunter2-secret",
        })
        .to_string();
        let error = auth.map_http_error(
            401,
            Some(body.as_bytes()),
            Some(&token),
            &["hunter2-secret"],
        );
        let ClientError::Unauthenticated(message) = &error else {
            panic!("expected Unauthenticated, got {error:?}");
        };
        assert!(!message.contains("chiron_current_secret_0123456789"));
        assert!(!message.contains("hunter2-secret"));
        assert!(message.contains(REDACTED), "{message}");
        assert!(!auth.is_authenticated());
    }

    #[test]
    fn request_auth_modes_resolve_against_shared_state() {
        let auth = AuthState::new();
        assert!(RequestAuth::None.resolve(&auth).expect("none").is_none());
        assert_eq!(
            RequestAuth::Stored.resolve(&auth).expect_err("no token"),
            ClientError::Unauthenticated("no session token is held".to_owned())
        );
        let token = Token::new("chiron_explicit_0123456789".to_owned());
        assert!(
            RequestAuth::Token(&token)
                .resolve(&auth)
                .expect("explicit")
                .is_some()
        );
        auth.set(token.clone());
        assert_eq!(
            RequestAuth::Stored
                .resolve(&auth)
                .expect("stored")
                .expect("token")
                .as_str(),
            token.as_str()
        );
    }

    #[test]
    fn store_issued_token_rejects_empty_without_replacing_state() {
        let auth = AuthState::new();
        let error = auth
            .store_issued_token(
                String::new(),
                serde_json::from_value(user_json()).expect("user"),
            )
            .expect_err("empty token");
        assert!(
            matches!(&error, ClientError::InvalidResponse(message) if message == "auth response is missing a token")
        );
        assert!(!auth.is_authenticated());

        let auth = AuthState::new();
        let first = auth
            .store_issued_token(
                "chiron_first_0123456789".to_owned(),
                serde_json::from_value(user_json()).expect("user"),
            )
            .expect("first");
        assert_eq!(first.email, "alice@example.com");
        assert_eq!(
            auth.token().expect("stored").as_str(),
            "chiron_first_0123456789"
        );
        let second = auth
            .store_issued_token(
                "chiron_second_0123456789".to_owned(),
                serde_json::from_value(user_json()).expect("user"),
            )
            .expect("second");
        assert_eq!(second.id, first.id);
        assert_eq!(
            auth.token().expect("replaced").as_str(),
            "chiron_second_0123456789"
        );

        let error = auth
            .store_issued_token(String::new(), second)
            .expect_err("empty token");
        assert!(matches!(error, ClientError::InvalidResponse(_)));
        assert_eq!(
            auth.token().expect("still stored").as_str(),
            "chiron_second_0123456789"
        );
    }

    #[test]
    fn parses_auth_envelopes_and_bare_contract_payloads() {
        let envelope = serde_json::json!({
            "success": true,
            "data": { "token": "chiron_abc_0123456789", "user": user_json() }
        });
        let (token, user) = parse_auth_payload(envelope).expect("envelope");
        assert_eq!(token, "chiron_abc_0123456789");
        assert_eq!(user.email, "alice@example.com");

        let bare = serde_json::json!({
            "token": "chiron_bare_0123456789",
            "user": {
                "id": "usr_2",
                "email": "bob@example.com",
                "name": "Bob",
                "role": "owner",
                "tenantId": 7,
                "passwordSet": true,
                "mustChangePassword": false
            }
        });
        let (token, user) = parse_auth_payload(bare).expect("bare contract");
        assert_eq!(token, "chiron_bare_0123456789");
        assert_eq!(user.tenant_id, Some(7));
        assert_eq!(user.password_set, Some(true));

        let (token, _) = parse_auth_payload(serde_json::json!({
            "success": true,
            "data": { "token": "", "user": user_json() }
        }))
        .expect("empty token is allowed for current_session");
        assert!(token.is_empty());

        for (payload, expected) in [
            (
                serde_json::json!({ "success": true }),
                "gateway success envelope is missing `data`",
            ),
            (
                serde_json::json!({ "success": false, "data": {} }),
                "gateway reported `success: false` with a success HTTP status",
            ),
            (
                serde_json::json!({ "success": true, "data": { "token": "bad token", "user": user_json() } }),
                "auth response contains an invalid token",
            ),
            (
                serde_json::json!({ "success": true, "data": { "token": "chiron_x" } }),
                "auth response does not match the contract",
            ),
        ] {
            let error = parse_auth_payload(payload).expect_err(expected);
            assert!(
                matches!(&error, ClientError::InvalidResponse(message) if message == expected),
                "unexpected error: {error}"
            );
        }
    }

    #[test]
    fn parses_sessions_in_gateway_and_contract_shapes() {
        let gateway = serde_json::json!({
            "success": true,
            "data": {
                "id": "sess_1",
                "title": "第一会话",
                "created_at": "2023-11-14T22:13:20Z",
                "updated_at": "2023-11-14T22:14:20Z"
            }
        });
        let summary = parse_session(gateway).expect("gateway session");
        assert_eq!(summary.id, "sess_1");
        assert_eq!(summary.title, "第一会话");
        assert_eq!(summary.model, None);
        assert_eq!(summary.created_at, 1_700_000_000_000);
        assert_eq!(summary.updated_at, 1_700_000_060_000);

        let bare = serde_json::json!({
            "id": "sess_2",
            "title": "Contract",
            "model": "m1",
            "createdAt": 11,
            "updatedAt": 22
        });
        let summary = parse_session(bare).expect("bare contract session");
        assert_eq!(summary.model.as_deref(), Some("m1"));
        assert_eq!(summary.created_at, 11);
        assert_eq!(summary.updated_at, 22);

        let missing_updated = serde_json::json!({
            "id": "sess_3",
            "title": "No updated",
            "created_at": "1970-01-01T00:00:00Z"
        });
        let summary = parse_session(missing_updated).expect("missing updated_at defaults to 0");
        assert_eq!(summary.created_at, 0);
        assert_eq!(summary.updated_at, 0);

        let bad_timestamp = serde_json::json!({
            "id": "sess_4",
            "title": "Bad",
            "created_at": "not-a-date"
        });
        let error = parse_session(bad_timestamp).expect_err("bad timestamp");
        assert!(
            matches!(&error, ClientError::InvalidResponse(message) if message == "session timestamp is not a valid RFC 3339 instant")
        );

        let wrong_shape = serde_json::json!({
            "success": true,
            "data": { "id": "s", "title": "t", "created_at": { "secret": "chiron_shape_secret" } }
        });
        let error = parse_session(wrong_shape).expect_err("wrong shape");
        assert!(
            matches!(&error, ClientError::InvalidResponse(message) if message == "session response does not match the contract")
        );
        assert!(!error.to_string().contains("chiron_shape_secret"));
    }

    #[test]
    fn parses_gateway_and_contract_session_pages() {
        let gateway = serde_json::json!({
            "success": true,
            "data": {
                "items": [
                    { "id": "a", "title": "A", "created_at": "2024-02-29T00:00:00Z", "updated_at": "2024-02-29T00:00:01Z" },
                    { "id": "b", "title": "B", "created_at": "1970-01-01T00:00:00Z", "updated_at": "1970-01-01T00:00:00Z" }
                ],
                "total": 42,
                "limit": 20,
                "offset": 40
            }
        });
        let page = parse_session_list(gateway).expect("gateway page");
        assert_eq!(page.total, Some(42));
        assert_eq!(page.next_cursor, None);
        assert_eq!(page.sessions.len(), 2);
        assert_eq!(page.sessions[0].created_at, 1_709_164_800_000);
        assert_eq!(page.sessions[0].updated_at, 1_709_164_801_000);
        assert_eq!(page.sessions[1].id, "b");

        let contract = serde_json::json!({
            "sessions": [
                { "id": "c", "title": "C", "model": "m1", "createdAt": 11, "updatedAt": 22 }
            ],
            "total": 1,
            "nextCursor": "cursor-2"
        });
        let page = parse_session_list(contract).expect("contract page");
        assert_eq!(page.total, Some(1));
        assert_eq!(page.next_cursor.as_deref(), Some("cursor-2"));
        assert_eq!(page.sessions[0].model.as_deref(), Some("m1"));
        assert_eq!(page.sessions[0].created_at, 11);

        let missing_pages = [
            serde_json::json!({ "other": [] }),
            serde_json::json!([]),
            serde_json::json!({ "items": "not-a-list" }),
            serde_json::json!({ "success": false }),
        ];
        for payload in missing_pages {
            let error = parse_session_list(payload).expect_err("invalid page");
            assert!(matches!(error, ClientError::InvalidResponse(_)), "{error}");
        }
    }

    #[test]
    fn plans_endpoints_and_request_bodies_identically_on_every_target() {
        let config = ClientConfig::new("https://gateway.example.test/api").expect("config");
        assert_eq!(
            auth_endpoint(&config).as_str(),
            "https://gateway.example.test/api/v1/auth/session"
        );
        assert_eq!(
            sessions_endpoint(&config).as_str(),
            "https://gateway.example.test/api/v1/sessions"
        );
        assert_eq!(
            events_endpoint(&config).as_str(),
            "https://gateway.example.test/api/v1/events"
        );
        assert_eq!(
            events_for_session_endpoint(&config, "sess/1 ?&x=2#frag").as_str(),
            "https://gateway.example.test/api/v1/events?session_id=sess%2F1+%3F%26x%3D2%23frag"
        );
        assert_eq!(
            session_endpoint(&config, "sess/a b?c#d").as_str(),
            "https://gateway.example.test/api/v1/sessions/sess%2Fa%20b%3Fc%23d"
        );
        assert_eq!(
            messages_endpoint(&config, "sess/a b?c#d").as_str(),
            "https://gateway.example.test/api/v1/sessions/sess%2Fa%20b%3Fc%23d/messages"
        );
        assert_eq!(
            turns_endpoint(&config, "sess/a b?c#d").as_str(),
            "https://gateway.example.test/api/v1/sessions/sess%2Fa%20b%3Fc%23d/turns"
        );
        assert_eq!(
            cancel_turn_endpoint(&config, "sess/a b?c#d").as_str(),
            "https://gateway.example.test/api/v1/sessions/sess%2Fa%20b%3Fc%23d/cancel"
        );
        assert_eq!(
            approval_endpoint(&config, "sess/a b?c#d", "call/x y?z#w").as_str(),
            "https://gateway.example.test/api/v1/sessions/sess%2Fa%20b%3Fc%23d/approvals/call%2Fx%20y%3Fz%23w"
        );
        assert_eq!(
            sessions_page_endpoint(&config, 20, 40).as_str(),
            "https://gateway.example.test/api/v1/sessions?limit=20&offset=40"
        );

        let body: Value =
            serde_json::from_slice(&bootstrap_local_body().expect("local body")).expect("json");
        assert_eq!(body, serde_json::json!({ "mode": "local" }));

        let body: Value = serde_json::from_slice(
            &password_login_body("alice@example.com", "correct horse").expect("login body"),
        )
        .expect("json");
        assert_eq!(
            body,
            serde_json::json!({
                "email": "alice@example.com",
                "password": "correct horse",
                "mode": "password"
            })
        );

        let request = CreateSessionRequest::new("第一会话").with_model("model-x");
        let body: Value =
            serde_json::from_slice(&create_session_body(&request).expect("create body"))
                .expect("json");
        assert_eq!(
            body,
            serde_json::json!({ "title": "第一会话", "model": "model-x" })
        );

        let content = "  hello <b>世界</b> & {\"json\":true}\nline two  ";
        let body: Value =
            serde_json::from_slice(&send_message_body(content).expect("send message body"))
                .expect("json");
        assert_eq!(body, serde_json::json!({ "content": content }));
        assert!(
            send_message_body(&"x".repeat(MESSAGE_CONTENT_MAX_BYTES)).is_ok(),
            "the exact 48 KiB boundary must remain valid"
        );
        let oversized = "x".repeat(MESSAGE_CONTENT_MAX_BYTES + 1);
        assert!(matches!(
            send_message_body(&oversized),
            Err(ClientError::Config(_))
        ));

        assert_eq!(
            serde_json::from_slice::<Value>(&run_turn_body().expect("run turn body"))
                .expect("json"),
            serde_json::json!({})
        );
        assert_eq!(
            serde_json::from_slice::<Value>(&cancel_turn_body().expect("cancel turn body"))
                .expect("json"),
            serde_json::json!({})
        );
        assert_eq!(
            serde_json::from_slice::<Value>(
                &respond_approval_body(
                    "edit",
                    Some(&serde_json::json!({ "path": "/tmp" })),
                    Some("why")
                )
                .expect("approval body")
            )
            .expect("json"),
            serde_json::json!({
                "decision": "edit",
                "arguments": { "path": "/tmp" },
                "reason": "why"
            })
        );
    }

    #[test]
    fn parses_messages_in_gateway_and_contract_shapes() {
        let gateway = serde_json::json!({
            "success": true,
            "data": {
                "items": [
                    {
                        "id": "msg_1",
                        "session_id": "sess_1",
                        "seq": 1,
                        "role": "user",
                        "content": "  first <b>msg</b>  ",
                        "created_at": "2024-02-29T00:00:00Z"
                    },
                    {
                        "id": "msg_2",
                        "session_id": "sess_1",
                        "seq": 2,
                        "role": "assistant",
                        "content": "第二条消息 🙂",
                        "created_at": "2024-02-29T00:00:01.250Z"
                    }
                ],
                "total": 2
            }
        });
        let page = parse_message_list(gateway).expect("gateway message page");
        assert_eq!(page.total, 2);
        assert_eq!(page.messages.len(), 2);
        assert_eq!(page.messages[0].id, "msg_1");
        assert_eq!(page.messages[0].session_id, "sess_1");
        assert_eq!(page.messages[0].seq, 1);
        assert_eq!(page.messages[0].role, "user");
        assert_eq!(page.messages[0].content, "  first <b>msg</b>  ");
        assert_eq!(page.messages[0].created_at, 1_709_164_800_000);
        assert_eq!(page.messages[1].seq, 2);
        assert_eq!(page.messages[1].content, "第二条消息 🙂");
        assert_eq!(page.messages[1].created_at, 1_709_164_801_250);

        let camel = serde_json::json!({
            "messages": [
                {
                    "id": "msg_3",
                    "sessionId": "sess_2",
                    "seq": 7,
                    "role": "assistant",
                    "content": "contract",
                    "createdAt": 11
                }
            ],
            "total": 9
        });
        let page = parse_message_list(camel).expect("contract message page");
        assert_eq!(page.total, 9);
        assert_eq!(page.messages[0].session_id, "sess_2");
        assert_eq!(page.messages[0].created_at, 11);

        let single = parse_message(serde_json::json!({
            "success": true,
            "data": {
                "id": "msg_4",
                "session_id": "sess_1",
                "seq": 3,
                "role": "user",
                "content": "raw",
                "created_at": "2023-11-14T22:13:20Z"
            }
        }))
        .expect("gateway message");
        assert_eq!(single.content, "raw");
        assert_eq!(single.created_at, 1_700_000_000_000);

        let bare = parse_message(serde_json::json!({
            "id": "msg_5",
            "sessionId": "sess_2",
            "seq": 1,
            "role": "user",
            "content": "x",
            "createdAt": 42
        }))
        .expect("contract message");
        assert_eq!(bare.created_at, 42);

        let default_total = parse_message_list(serde_json::json!({ "items": [] }))
            .expect("missing total defaults to the item count");
        assert_eq!(default_total.total, 0);
        assert!(default_total.messages.is_empty());

        let bad_timestamp = serde_json::json!({
            "items": [{
                "id": "m",
                "session_id": "s",
                "seq": 1,
                "role": "user",
                "content": "x",
                "created_at": "yesterday"
            }]
        });
        let error = parse_message_list(bad_timestamp).expect_err("bad timestamp");
        assert!(
            matches!(&error, ClientError::InvalidResponse(message) if message == "message timestamp is not a valid RFC 3339 instant"),
            "{error}"
        );

        for payload in [
            serde_json::json!({ "other": [] }),
            serde_json::json!([]),
            serde_json::json!({ "items": "not-a-list", "total": 0 }),
            serde_json::json!({ "success": false }),
        ] {
            let error = parse_message_list(payload).expect_err("invalid page");
            assert!(matches!(error, ClientError::InvalidResponse(_)), "{error}");
        }

        let wrong_shape = serde_json::json!({
            "success": true,
            "data": {
                "id": "m",
                "session_id": "s",
                "seq": 1,
                "role": "user",
                "content": "x",
                "created_at": { "secret": "chiron_message_shape_secret" }
            }
        });
        let error = parse_message(wrong_shape).expect_err("wrong shape");
        assert!(
            matches!(&error, ClientError::InvalidResponse(message) if message == "message response does not match the contract"),
            "{error}"
        );
        assert!(!error.to_string().contains("chiron_message_shape_secret"));
    }

    #[test]
    fn message_dtos_use_camel_case_and_unix_millis() {
        let summary = MessageSummary {
            id: "msg_1".to_owned(),
            session_id: "sess_1".to_owned(),
            seq: 3,
            role: "user".to_owned(),
            content: "hello".to_owned(),
            created_at: 1_700_000_000_000,
            tool_calls: Vec::new(),
            tool_call_id: None,
            is_error: None,
            attachments: Vec::new(),
        };
        let value = serde_json::to_value(&summary).expect("serialize message");
        assert_eq!(
            value,
            serde_json::json!({
                "id": "msg_1",
                "sessionId": "sess_1",
                "seq": 3,
                "role": "user",
                "content": "hello",
                "createdAt": 1_700_000_000_000i64
            })
        );
        let back: MessageSummary = serde_json::from_value(value).expect("deserialize message");
        assert_eq!(back, summary);

        let page = MessageListResponse::new(vec![summary]);
        assert_eq!(page.total, 1);
        assert_eq!(page.messages.len(), 1);
        let page = page.with_total(5);
        assert_eq!(page.total, 5);
        let value = serde_json::to_value(&page).expect("serialize page");
        assert_eq!(value["messages"][0]["sessionId"], "sess_1");
        assert_eq!(value["total"], 5);
    }

    #[test]
    fn message_tool_fields_accept_snake_case_and_camel_case_wire_names() {
        let gateway = serde_json::json!({
            "success": true,
            "data": {
                "items": [
                    {
                        "id": "msg_a",
                        "session_id": "sess_1",
                        "seq": 1,
                        "role": "assistant",
                        "content": "",
                        "created_at": "1970-01-01T00:00:00Z",
                        "tool_calls": [
                            {"id": "call_1", "name": "echo", "arguments": "{\"value\":\"original\"}"},
                            {"id": "call_2", "name": "read", "arguments": "{}"}
                        ]
                    },
                    {
                        "id": "msg_t",
                        "session_id": "sess_1",
                        "seq": 2,
                        "role": "tool",
                        "content": "tool output",
                        "created_at": "1970-01-01T00:00:01Z",
                        "tool_call_id": "call_1",
                        "is_error": true
                    }
                ],
                "total": 2
            }
        });
        let page = parse_message_list(gateway).expect("gateway snake_case tool fields");
        assert_eq!(
            page.messages[0].tool_calls,
            vec![
                MessageToolCall {
                    id: "call_1".to_owned(),
                    name: "echo".to_owned(),
                    arguments: "{\"value\":\"original\"}".to_owned(),
                },
                MessageToolCall {
                    id: "call_2".to_owned(),
                    name: "read".to_owned(),
                    arguments: "{}".to_owned(),
                },
            ]
        );
        assert_eq!(page.messages[0].tool_call_id, None);
        assert_eq!(page.messages[0].is_error, None);
        assert_eq!(page.messages[1].tool_call_id.as_deref(), Some("call_1"));
        assert_eq!(page.messages[1].is_error, Some(true));
        assert!(page.messages[1].tool_calls.is_empty());

        let camel = serde_json::json!({
            "messages": [
                {
                    "id": "msg_ac",
                    "sessionId": "sess_2",
                    "seq": 3,
                    "role": "assistant",
                    "content": "checking",
                    "createdAt": 10,
                    "toolCalls": [
                        {"id": "call_3", "name": "search", "arguments": "{\"q\":\"x\"}"}
                    ]
                },
                {
                    "id": "msg_tc",
                    "sessionId": "sess_2",
                    "seq": 4,
                    "role": "tool",
                    "content": "found",
                    "createdAt": 11,
                    "toolCallId": "call_3",
                    "isError": false
                }
            ],
            "total": 2
        });
        let page = parse_message_list(camel).expect("contract camelCase tool fields");
        assert_eq!(
            page.messages[0].tool_calls,
            vec![MessageToolCall {
                id: "call_3".to_owned(),
                name: "search".to_owned(),
                arguments: "{\"q\":\"x\"}".to_owned(),
            }]
        );
        assert_eq!(page.messages[1].tool_call_id.as_deref(), Some("call_3"));
        assert_eq!(page.messages[1].is_error, Some(false));

        let turn = parse_turn_result(serde_json::json!({
            "success": true,
            "data": {
                "turn_id": "turn_tools",
                "status": "completed",
                "messages": [{
                    "id": "msg_a",
                    "session_id": "sess_1",
                    "seq": 1,
                    "role": "assistant",
                    "content": "",
                    "created_at": "1970-01-01T00:00:00Z",
                    "toolCalls": [
                        {"id": "call_1", "name": "echo", "arguments": "{\"value\":\"original\"}"}
                    ]
                }, {
                    "id": "msg_t",
                    "sessionId": "sess_1",
                    "seq": 2,
                    "role": "tool",
                    "content": "tool output",
                    "createdAt": 1000,
                    "toolCallId": "call_1",
                    "isError": false
                }],
                "input_tokens": 1,
                "output_tokens": 2,
                "error": null
            }
        }))
        .expect("turn result carries tool fields");
        assert_eq!(turn.messages[0].tool_calls.len(), 1);
        assert_eq!(turn.messages[0].tool_calls[0].id, "call_1");
        assert_eq!(turn.messages[1].tool_call_id.as_deref(), Some("call_1"));
        assert_eq!(turn.messages[1].is_error, Some(false));
    }

    #[test]
    fn message_tool_fields_serialize_camel_case_and_old_fixtures_keep_defaults() {
        let arguments = "{\"value\":\"line1\\nline2\"}".to_owned();
        let call = MessageToolCall {
            id: "call_1".to_owned(),
            name: "echo".to_owned(),
            arguments: arguments.clone(),
        };
        let assistant = MessageSummary {
            id: "msg_a".to_owned(),
            session_id: "sess_1".to_owned(),
            seq: 1,
            role: "assistant".to_owned(),
            content: String::new(),
            created_at: 1_700_000_000_000,
            tool_calls: vec![call.clone()],
            tool_call_id: None,
            is_error: None,
            attachments: Vec::new(),
        };
        let value = serde_json::to_value(&assistant).expect("serialize assistant DTO");
        assert_eq!(
            value["toolCalls"],
            serde_json::json!([{
                "id": "call_1",
                "name": "echo",
                "arguments": "{\"value\":\"line1\\nline2\"}",
            }])
        );
        assert!(value.get("toolCallId").is_none());
        assert!(value.get("isError").is_none());
        assert_eq!(value["content"], "");
        assert_eq!(
            serde_json::from_value::<MessageSummary>(value.clone()).expect("round-trip assistant"),
            assistant
        );
        assert_eq!(
            serde_json::from_value::<MessageToolCall>(value["toolCalls"][0].clone())
                .expect("round-trip tool call"),
            call
        );

        let tool = MessageSummary {
            id: "msg_t".to_owned(),
            session_id: "sess_1".to_owned(),
            seq: 2,
            role: "tool".to_owned(),
            content: "tool output".to_owned(),
            created_at: 1_700_000_001_000,
            tool_calls: Vec::new(),
            tool_call_id: Some("call_1".to_owned()),
            is_error: Some(true),
            attachments: Vec::new(),
        };
        let value = serde_json::to_value(&tool).expect("serialize tool DTO");
        assert_eq!(value["toolCallId"], "call_1");
        assert_eq!(value["isError"], true);
        assert!(value.get("toolCalls").is_none());
        assert_eq!(
            serde_json::from_value::<MessageSummary>(value).expect("round-trip tool"),
            tool
        );

        // Old gateway / contract fixtures without any tool fields keep empty defaults.
        let legacy_gateway = parse_message(serde_json::json!({
            "id": "msg_old",
            "session_id": "sess_1",
            "seq": 1,
            "role": "assistant",
            "content": "legacy",
            "created_at": "2023-11-14T22:13:20Z"
        }))
        .expect("legacy gateway fixture");
        assert!(legacy_gateway.tool_calls.is_empty());
        assert_eq!(legacy_gateway.tool_call_id, None);
        assert_eq!(legacy_gateway.is_error, None);
        let legacy_contract: MessageSummary = serde_json::from_value(serde_json::json!({
            "id": "msg_old",
            "sessionId": "sess_1",
            "seq": 1,
            "role": "assistant",
            "content": "legacy",
            "createdAt": 1
        }))
        .expect("legacy contract fixture");
        assert!(legacy_contract.tool_calls.is_empty());
        assert_eq!(legacy_contract.tool_call_id, None);
        assert_eq!(legacy_contract.is_error, None);
    }

    #[test]
    fn validates_last_event_id_header_values() {
        for valid in ["7", "evt-42", "", "a b\tc"] {
            assert!(validate_last_event_id(valid).is_ok(), "{valid:?}");
            assert!(is_valid_header_value(valid), "{valid:?}");
        }
        for invalid in [
            "line\nbreak",
            "carriage\rreturn",
            "nul\0byte",
            "non-ascii-é",
        ] {
            let error = validate_last_event_id(invalid).expect_err(invalid);
            assert!(
                matches!(&error, ClientError::InvalidResponse(message) if message == "event id cannot be sent as a Last-Event-ID header"),
                "{invalid:?}: {error}"
            );
        }
    }

    #[test]
    fn rejects_non_json_bodies_without_echoing_them() {
        let error = parse_json_body(b"not json chiron_secret_0123456789").expect_err("invalid");
        assert!(
            matches!(&error, ClientError::InvalidResponse(message) if message == "response body is not valid JSON"),
            "{error}"
        );
        assert!(!error.to_string().contains("chiron_secret_0123456789"));
        assert_eq!(
            parse_json_body(br#"{"success":true}"#).expect("json"),
            serde_json::json!({ "success": true })
        );
    }

    #[test]
    fn parses_completed_failed_and_cancelled_turns() {
        let completed = serde_json::json!({
            "success": true,
            "data": {
                "turn_id": "turn_1",
                "status": "completed",
                "messages": [
                    {
                        "id": "msg_3",
                        "session_id": "sess_1",
                        "seq": 3,
                        "role": "assistant",
                        "content": "Done <b>now</b>",
                        "created_at": "2024-02-29T00:00:01.250Z"
                    },
                    {
                        "id": "msg_4",
                        "session_id": "sess_1",
                        "seq": 4,
                        "role": "tool",
                        "content": "tool output",
                        "created_at": "2024-02-29T00:00:02Z"
                    }
                ],
                "input_tokens": 120,
                "output_tokens": 45,
                "error": null
            }
        });
        let turn = parse_turn_result(completed).expect("completed turn");
        assert_eq!(turn.turn_id, "turn_1");
        assert_eq!(turn.status, "completed");
        assert_eq!(turn.input_tokens, 120);
        assert_eq!(turn.output_tokens, 45);
        assert_eq!(turn.error, None);
        assert_eq!(turn.messages.len(), 2);
        assert_eq!(turn.messages[0].id, "msg_3");
        assert_eq!(turn.messages[0].role, "assistant");
        assert_eq!(turn.messages[0].content, "Done <b>now</b>");
        assert_eq!(turn.messages[0].created_at, 1_709_164_801_250);
        assert_eq!(turn.messages[1].id, "msg_4");
        assert_eq!(turn.messages[1].role, "tool");
        assert_eq!(turn.messages[1].created_at, 1_709_164_802_000);

        let failed = parse_turn_result(serde_json::json!({
            "success": true,
            "data": {
                "turn_id": "turn_2",
                "status": "failed",
                "messages": [],
                "input_tokens": 10,
                "output_tokens": 0,
                "error": "provider returned 500"
            }
        }))
        .expect("failed turn");
        assert_eq!(failed.status, "failed");
        assert_eq!(failed.error.as_deref(), Some("provider returned 500"));
        assert!(failed.messages.is_empty());

        let cancelled = parse_turn_result(serde_json::json!({
            "success": true,
            "data": {
                "turn_id": "turn_3",
                "status": "cancelled",
                "messages": [],
                "input_tokens": 0,
                "output_tokens": 0,
                "error": null
            }
        }))
        .expect("cancelled turn");
        assert_eq!(cancelled.status, "cancelled");
        assert_eq!(cancelled.error, None);

        // Omitted optional fields default: no messages, zero tokens, no error.
        let minimal = parse_turn_result(serde_json::json!({
            "turn_id": "turn_4",
            "status": "completed"
        }))
        .expect("minimal bare turn");
        assert!(minimal.messages.is_empty());
        assert_eq!(minimal.input_tokens, 0);
        assert_eq!(minimal.output_tokens, 0);
        assert_eq!(minimal.error, None);

        // The camelCase shape of the public DTO is accepted and round-trips.
        let dto = TurnResult {
            turn_id: "turn_5".to_owned(),
            status: "completed".to_owned(),
            messages: vec![MessageSummary {
                id: "msg_5".to_owned(),
                session_id: "sess_2".to_owned(),
                seq: 5,
                role: "assistant".to_owned(),
                content: "hello".to_owned(),
                created_at: 42,
                tool_calls: Vec::new(),
                tool_call_id: None,
                is_error: None,
                attachments: Vec::new(),
            }],
            input_tokens: 1,
            output_tokens: 2,
            error: Some("note".to_owned()),
        };
        let value = serde_json::to_value(&dto).expect("serialize turn");
        assert_eq!(value["turnId"], "turn_5");
        assert_eq!(value["inputTokens"], 1);
        assert_eq!(value["outputTokens"], 2);
        assert_eq!(value["messages"][0]["sessionId"], "sess_2");
        assert_eq!(value["messages"][0]["createdAt"], 42);
        assert_eq!(value["error"], "note");
        assert_eq!(parse_turn_result(value).expect("bare camelCase turn"), dto);
    }

    #[test]
    fn rejects_malformed_turn_payloads_and_redacts_the_error_field() {
        for (payload, expected) in [
            (
                serde_json::json!({ "success": true, "data": {} }),
                "turn response does not match the contract",
            ),
            (
                serde_json::json!({ "turn_id": "t", "status": "running" }),
                "turn response does not match the contract",
            ),
            (
                serde_json::json!({ "turn_id": "t", "status": "completed", "input_tokens": -1 }),
                "turn response does not match the contract",
            ),
            (
                serde_json::json!({
                    "turn_id": "t",
                    "status": "completed",
                    "messages": [{
                        "id": "m",
                        "session_id": "s",
                        "seq": 1,
                        "role": "assistant",
                        "content": "x",
                        "created_at": "not-a-date"
                    }]
                }),
                "message timestamp is not a valid RFC 3339 instant",
            ),
            (
                serde_json::json!({ "success": true }),
                "gateway success envelope is missing `data`",
            ),
            (
                serde_json::json!({ "success": false, "data": {} }),
                "gateway reported `success: false` with a success HTTP status",
            ),
        ] {
            let error = parse_turn_result(payload).expect_err(expected);
            assert!(
                matches!(&error, ClientError::InvalidResponse(message) if message == expected),
                "unexpected error: {error}"
            );
        }

        let secret = "chiron_turn_secret_0123456789";
        let turn = parse_turn_result(serde_json::json!({
            "turn_id": "t",
            "status": "failed",
            "error": format!("provider rejected key sk-live-ABCDEF0123456789 for token {secret} password=hunter2"),
            "extra": secret
        }))
        .expect("turn with redacted error");
        let error = turn.error.expect("error detail");
        assert!(!error.contains(secret), "{error}");
        assert!(!error.contains("sk-live-ABCDEF0123456789"), "{error}");
        assert!(!error.contains("hunter2"), "{error}");
        assert!(error.contains(REDACTED), "{error}");

        let empty = parse_turn_result(serde_json::json!({
            "turn_id": "t",
            "status": "failed",
            "error": "   "
        }))
        .expect("blank error");
        assert_eq!(empty.error, None);
    }

    #[test]
    fn approval_bodies_cover_every_decision_and_omit_absent_fields() {
        assert_eq!(
            respond_approval_body("approve", None, None).expect("approve"),
            br#"{"decision":"approve"}"#.to_vec()
        );
        assert_eq!(
            respond_approval_body("reject", None, Some("not allowed")).expect("reject"),
            br#"{"decision":"reject","reason":"not allowed"}"#.to_vec()
        );

        let arguments = serde_json::json!({
            "path": "/tmp/out.txt",
            "nested": { "n": 1, "ok": true },
            "items": [1, "two", null]
        });
        for decision in APPROVAL_DECISIONS {
            let body = respond_approval_body(decision, Some(&arguments), Some("edited"))
                .expect("valid decision");
            let value: Value = serde_json::from_slice(&body).expect("body JSON");
            assert_eq!(value["decision"], decision);
            assert_eq!(value["arguments"], arguments, "arguments must be verbatim");
            assert_eq!(value["reason"], "edited");
            assert_eq!(
                value.as_object().map(serde_json::Map::len),
                Some(3),
                "no unexpected fields"
            );
        }

        // `Some` is always included: an explicit null arguments value and an empty reason
        // survive, while `None` removes each field entirely.
        let null_args =
            respond_approval_body("reject", Some(&Value::Null), Some("")).expect("explicit null");
        assert_eq!(
            serde_json::from_slice::<Value>(&null_args).expect("body JSON"),
            serde_json::json!({ "decision": "reject", "arguments": null, "reason": "" })
        );
        assert_eq!(
            String::from_utf8(null_args).expect("utf8"),
            r#"{"decision":"reject","arguments":null,"reason":""}"#
        );

        let string_args = respond_approval_body("edit", Some(&serde_json::json!("[1,2]")), None)
            .expect("string arguments");
        assert_eq!(
            serde_json::from_slice::<Value>(&string_args).expect("body JSON"),
            serde_json::json!({ "decision": "edit", "arguments": "[1,2]" })
        );
    }

    #[test]
    fn invalid_approval_decisions_are_rejected_locally() {
        for invalid in ["", "Approve", "approved", "approve ", "reject\n", "unknown"] {
            let error = validate_approval_decision(invalid).expect_err(invalid);
            assert!(
                matches!(
                    &error,
                    ClientError::Config(message)
                        if message == "approval decision must be one of `approve`, `reject`, or `edit`"
                ),
                "{invalid:?}: {error}"
            );
            let error =
                respond_approval_body(invalid, Some(&Value::Null), Some("why")).expect_err(invalid);
            assert!(
                matches!(error, ClientError::Config(_)),
                "{invalid:?}: {error}"
            );
        }
        for valid in APPROVAL_DECISIONS {
            assert!(validate_approval_decision(valid).is_ok(), "{valid:?}");
        }
    }
}

#[cfg(test)]
mod admin_protocol_tests {
    use super::*;
    use serde_json::json;

    fn config() -> ClientConfig {
        ClientConfig::new("https://gw.example.test/root").expect("valid config")
    }

    #[test]
    fn admin_endpoints_encode_pagination_search_and_ids() {
        let query = AdminUserQuery::new()
            .with_search("  review plan  ")
            .with_pagination(5, 10);
        assert_eq!(
            admin_users_endpoint(&config(), &query).as_str(),
            "https://gw.example.test/root/v1/admin/users?limit=5&offset=10&q=review+plan"
        );
        // Blank searches are omitted entirely; pagination is always sent.
        let blank = AdminUserQuery::new().with_search("   ");
        assert_eq!(
            admin_users_endpoint(&config(), &blank).as_str(),
            "https://gw.example.test/root/v1/admin/users?limit=50&offset=0"
        );
        let audit = AuditQuery::new().with_pagination(20, 40);
        assert_eq!(
            admin_audit_endpoint(&config(), &audit).as_str(),
            "https://gw.example.test/root/v1/admin/audit?limit=20&offset=40"
        );
        // A user id is one opaque path segment: slashes and query characters are encoded.
        assert_eq!(
            admin_user_endpoint(&config(), "usr/a b?c#d").as_str(),
            "https://gw.example.test/root/v1/admin/users/usr%2Fa%20b%3Fc%23d"
        );
    }

    #[test]
    fn change_admin_role_body_is_exact_and_rejects_blank_roles() {
        let body = change_admin_role_body("  admin  ").expect("role body");
        assert_eq!(String::from_utf8(body).unwrap(), r#"{"role":"admin"}"#);
        for blank in ["", "   ", "\t\n"] {
            let error = change_admin_role_body(blank).expect_err(blank);
            assert!(
                matches!(error, ClientError::Config(_)),
                "{blank:?}: {error}"
            );
        }
    }

    #[test]
    fn device_endpoints_encode_the_id_and_reject_blank_ids_locally() {
        let config = config();
        assert_eq!(
            devices_endpoint(&config).as_str(),
            "https://gw.example.test/root/v1/devices"
        );
        // A device id is one opaque path segment: slashes and query characters are encoded.
        assert_eq!(
            device_endpoint(&config, "dev/ice 1?x#y").as_str(),
            "https://gw.example.test/root/v1/devices/dev%2Fice%201%3Fx%23y"
        );
        for blank in ["", "   ", "\t\n"] {
            let error = ensure_device_id(blank).expect_err(blank);
            assert!(
                matches!(error, ClientError::Config(_)),
                "{blank:?}: {error}"
            );
        }
        assert!(ensure_device_id("device-1").is_ok());
        // The server rejects unusual characters; the client only encodes them.
        assert!(ensure_device_id("dev/ice").is_ok());
    }

    fn device_json() -> Value {
        json!({
            "device_id": "device-1",
            "key_id": "0123456789abcdef0123456789abcdef",
            "algorithm": "ed25519",
            "created_at": 1000,
            "updated_at": 2000,
            "last_seen_at": 3000,
            "revoked_at": null,
            "online": true
        })
    }

    #[test]
    fn device_list_and_revoke_parse_real_shapes_and_reject_untruthful_payloads() {
        let listed = json!({"success": true, "data": {"devices": [device_json()]}});
        let list = parse_device_list(listed).expect("valid list");
        assert_eq!(list.len(), 1);
        assert!(!list.is_empty());
        let device = &list.devices[0];
        assert_eq!(device.device_id, "device-1");
        assert_eq!(device.key_id, "0123456789abcdef0123456789abcdef");
        assert_eq!(device.algorithm, "ed25519");
        assert_eq!(device.created_at, 1000);
        assert_eq!(device.updated_at, 2000);
        assert_eq!(device.last_seen_at, Some(3000));
        assert_eq!(device.revoked_at, None);
        assert!(device.online);
        assert!(!device.is_revoked());

        let empty = parse_device_list(json!({"success": true, "data": {"devices": []}}))
            .expect("empty list");
        assert!(empty.is_empty());

        let mut revoked = device_json();
        revoked["revoked_at"] = json!(4000);
        revoked["online"] = json!(false);
        let revoked =
            parse_device_list(json!({"devices": [revoked]})).expect("bare object without envelope");
        assert!(revoked.devices[0].is_revoked());
        assert!(!revoked.devices[0].online);
        let serialized = serde_json::to_string(&revoked).expect("serialize");
        assert!(serialized.contains("\"online\":false"), "{serialized}");

        for (label, payload) in [
            ("missing devices key", json!({"success": true, "data": {}})),
            ("devices not an array", json!({"devices": "nope"})),
        ] {
            let error = parse_device_list(payload).expect_err(label);
            assert!(
                matches!(error, ClientError::InvalidResponse(_)),
                "{label}: {error}"
            );
        }
        for (label, mutate) in [
            ("missing online", 0),
            ("online not a bool", 1),
            ("missing last_seen_at", 2),
            ("missing revoked_at", 3),
            ("missing key_id", 4),
            ("blank device id", 5),
            ("negative created_at", 6),
            ("updated before created", 7),
            ("negative last_seen_at", 8),
            ("negative revoked_at", 9),
        ] {
            let mut device = device_json();
            match mutate {
                0 => {
                    device.as_object_mut().unwrap().remove("online");
                }
                1 => device["online"] = json!("true"),
                2 => {
                    device.as_object_mut().unwrap().remove("last_seen_at");
                }
                3 => {
                    device.as_object_mut().unwrap().remove("revoked_at");
                }
                4 => {
                    device.as_object_mut().unwrap().remove("key_id");
                }
                5 => device["device_id"] = json!("   "),
                6 => device["created_at"] = json!(-1),
                7 => device["updated_at"] = json!(999),
                8 => device["last_seen_at"] = json!(-5),
                _ => device["revoked_at"] = json!(-5),
            }
            let error = parse_device_list(json!({"devices": [device]})).expect_err(label);
            assert!(
                matches!(error, ClientError::InvalidResponse(_)),
                "{label}: {error}"
            );
        }

        let result = parse_revoke_device_result(json!({
            "success": true,
            "data": {"device_id": "device-1", "revoked": true, "revoked_at": 4000}
        }))
        .expect("valid revoke result");
        assert_eq!(
            result,
            RevokeDeviceResult {
                device_id: "device-1".to_owned(),
                revoked: true,
                revoked_at: Some(4000),
            }
        );
        for (label, payload) in [
            (
                "revoked false",
                json!({"device_id": "device-1", "revoked": false, "revoked_at": 4000}),
            ),
            (
                "missing revoked_at",
                json!({"device_id": "device-1", "revoked": true, "revoked_at": null}),
            ),
            (
                "missing device id",
                json!({"revoked": true, "revoked_at": 4000}),
            ),
            (
                "negative revoked_at",
                json!({"device_id": "device-1", "revoked": true, "revoked_at": -1}),
            ),
        ] {
            let error = parse_revoke_device_result(payload).expect_err(label);
            assert!(
                matches!(error, ClientError::InvalidResponse(_)),
                "{label}: {error}"
            );
        }
    }

    fn user_json() -> Value {
        json!({
            "id": "usr_1",
            "username": "alice",
            "name": "Alice",
            "email": "alice@example.com",
            "role": "admin",
            "createdAt": 1000,
            "updatedAt": 2000
        })
    }

    #[test]
    fn admin_user_pages_parse_envelopes_and_reject_malformed_payloads() {
        let bare = parse_admin_user(user_json()).expect("bare user object");
        assert_eq!(bare.id, "usr_1");
        assert_eq!(bare.role, "admin");
        assert_eq!(bare.created_at, 1000);
        assert_eq!(bare.updated_at, 2000);
        assert!(bare.is_admin());

        let wrapped = json!({"success": true, "data": user_json()});
        assert_eq!(parse_admin_user(wrapped).expect("wrapped user"), bare);

        let page = json!({
            "success": true,
            "data": {"items": [user_json()], "total": 3, "limit": 2, "offset": 0}
        });
        let parsed = parse_admin_user_page(page).expect("valid page");
        assert_eq!(parsed.items, vec![bare.clone()]);
        assert_eq!(parsed.total, 3);
        assert_eq!(parsed.limit, 2);
        assert!(parsed.has_more());
        let done = AdminUserPage {
            items: parsed.items.clone(),
            total: 1,
            limit: 2,
            offset: 0,
        };
        assert!(!done.has_more());

        for (label, page) in [
            (
                "limit zero",
                json!({"success": true, "data": {"items": [], "total": 0, "limit": 0, "offset": 0}}),
            ),
            (
                "limit above max",
                json!({"success": true, "data": {"items": [], "total": 0, "limit": 101, "offset": 0}}),
            ),
            (
                "total below item count",
                json!({"success": true, "data": {"items": [user_json()], "total": 0, "limit": 50, "offset": 0}}),
            ),
            (
                "missing items",
                json!({"success": true, "data": {"total": 0, "limit": 50, "offset": 0}}),
            ),
            (
                "negative createdAt",
                json!({"success": true, "data": {"items": [{ "id": "u", "role": "member", "createdAt": -1, "updatedAt": 0 }], "total": 1, "limit": 50, "offset": 0}}),
            ),
            (
                "updatedAt before createdAt",
                json!({"success": true, "data": {"items": [{ "id": "u", "role": "member", "createdAt": 5, "updatedAt": 4 }], "total": 1, "limit": 50, "offset": 0}}),
            ),
            (
                "blank id",
                json!({"success": true, "data": {"items": [{ "id": " ", "role": "member", "createdAt": 1, "updatedAt": 1 }], "total": 1, "limit": 50, "offset": 0}}),
            ),
            (
                "blank role",
                json!({"success": true, "data": {"items": [{ "id": "u", "role": "", "createdAt": 1, "updatedAt": 1 }], "total": 1, "limit": 50, "offset": 0}}),
            ),
            (
                "success false",
                json!({"success": false, "data": {"items": [], "total": 0, "limit": 50, "offset": 0}}),
            ),
        ] {
            let error = parse_admin_user_page(page).expect_err(label);
            assert!(
                matches!(error, ClientError::InvalidResponse(_)),
                "{label}: {error}"
            );
        }
        for (label, user) in [
            (
                "missing updatedAt",
                json!({"id": "u", "role": "member", "createdAt": 1}),
            ),
            (
                "wrong createdAt type",
                json!({"id": "u", "role": "member", "createdAt": "1", "updatedAt": 2}),
            ),
        ] {
            let error = parse_admin_user(user).expect_err(label);
            assert!(
                matches!(error, ClientError::InvalidResponse(_)),
                "{label}: {error}"
            );
        }
    }

    fn audit_json() -> Value {
        json!({
            "id": "audit_1",
            "tenantId": 1,
            "actorUserId": "usr_owner",
            "action": "admin.user.role_updated",
            "targetType": "user",
            "targetId": "usr_member",
            "details": {"previous_role": "member", "new_role": "admin"},
            "createdAt": 1234
        })
    }

    #[test]
    fn admin_audit_pages_validate_details_and_counters() {
        let page = json!({
            "success": true,
            "data": {"items": [audit_json()], "total": 2, "limit": 1, "offset": 0}
        });
        let parsed = parse_admin_audit_page(page).expect("valid audit page");
        assert_eq!(parsed.items.len(), 1);
        let event = &parsed.items[0];
        assert_eq!(event.id, "audit_1");
        assert_eq!(event.tenant_id, 1);
        assert_eq!(event.actor_user_id, "usr_owner");
        assert_eq!(event.action, "admin.user.role_updated");
        assert_eq!(event.target_type, "user");
        assert_eq!(event.target_id, "usr_member");
        assert_eq!(event.details["new_role"], "admin");
        assert_eq!(event.created_at, 1234);
        assert_eq!(parsed.total, 2);
        assert_eq!(parsed.limit, 1);
        assert!(parsed.has_more());

        for (label, event) in [
            (
                "details not an object",
                json!({"id": "a", "tenantId": 1, "actorUserId": "u", "action": "x", "targetType": "user", "targetId": "", "details": "secret", "createdAt": 1}),
            ),
            (
                "missing details",
                json!({"id": "a", "tenantId": 1, "actorUserId": "u", "action": "x", "targetType": "user", "targetId": "", "createdAt": 1}),
            ),
            (
                "tenant zero",
                json!({"id": "a", "tenantId": 0, "actorUserId": "u", "action": "x", "targetType": "user", "targetId": "", "details": {}, "createdAt": 1}),
            ),
            (
                "blank actor",
                json!({"id": "a", "tenantId": 1, "actorUserId": " ", "action": "x", "targetType": "user", "targetId": "", "details": {}, "createdAt": 1}),
            ),
            (
                "blank action",
                json!({"id": "a", "tenantId": 1, "actorUserId": "u", "action": "", "targetType": "user", "targetId": "", "details": {}, "createdAt": 1}),
            ),
            (
                "blank targetType",
                json!({"id": "a", "tenantId": 1, "actorUserId": "u", "action": "x", "targetType": " ", "targetId": "", "details": {}, "createdAt": 1}),
            ),
            (
                "negative createdAt",
                json!({"id": "a", "tenantId": 1, "actorUserId": "u", "action": "x", "targetType": "user", "targetId": "", "details": {}, "createdAt": -1}),
            ),
        ] {
            let page = json!({
                "success": true,
                "data": {"items": [event], "total": 1, "limit": 50, "offset": 0}
            });
            let error = parse_admin_audit_page(page).expect_err(label);
            assert!(
                matches!(error, ClientError::InvalidResponse(_)),
                "{label}: {error}"
            );
        }
        for (label, data) in [
            (
                "limit zero",
                json!({"items": [], "total": 0, "limit": 0, "offset": 0}),
            ),
            (
                "total below items",
                json!({"items": [audit_json()], "total": 0, "limit": 50, "offset": 0}),
            ),
        ] {
            let error =
                parse_admin_audit_page(json!({"success": true, "data": data})).expect_err(label);
            assert!(
                matches!(error, ClientError::InvalidResponse(_)),
                "{label}: {error}"
            );
        }
    }

    #[test]
    fn admin_http_errors_map_to_distinct_variants_and_401_clears_the_used_token() {
        let auth = AuthState::new();
        let token = Token::new("chiron_admin_token_0123456789".to_owned());
        auth.set(token.clone());

        let error = auth.map_http_error(
            403,
            Some(br#"{"success":false,"code":"forbidden","message":"insufficient permissions"}"#),
            Some(&token),
            &[],
        );
        assert!(
            matches!(error, ClientError::HttpStatus { status: 403, code: Some(ref code), .. } if code == "forbidden"),
            "{error}"
        );
        assert!(auth.token().is_some(), "403 must keep the token");

        let error = auth.map_http_error(400, Some(br#"{"success":false,"code":"bad_request","message":"role must be one of owner, admin, member, readonly"}"#), Some(&token), &[]);
        assert!(
            matches!(error, ClientError::HttpStatus { status: 400, code: Some(ref code), .. } if code == "bad_request"),
            "{error}"
        );

        let error = auth.map_http_error(
            404,
            Some(br#"{"success":false,"code":"not_found","message":"resource not found"}"#),
            Some(&token),
            &[],
        );
        assert!(
            matches!(error, ClientError::HttpStatus { status: 404, code: Some(ref code), .. } if code == "not_found"),
            "{error}"
        );

        let error = auth.map_http_error(409, Some(br#"{"success":false,"code":"conflict","message":"the last owner of the tenant cannot be demoted"}"#), Some(&token), &[]);
        assert!(
            matches!(error, ClientError::HttpStatus { status: 409, code: Some(ref code), .. } if code == "conflict"),
            "{error}"
        );

        let error = auth.map_http_error(
            500,
            Some(br#"{"success":false,"code":"internal_error","message":"internal server error"}"#),
            Some(&token),
            &[],
        );
        assert!(
            matches!(error, ClientError::HttpStatus { status: 500, code: Some(ref code), .. } if code == "internal_error"),
            "{error}"
        );
        assert!(auth.token().is_some(), "non-401 errors must keep the token");

        let error = auth.map_http_error(
            401,
            Some(br#"{"success":false,"code":"unauthorized","message":"authentication required"}"#),
            Some(&token),
            &[],
        );
        assert!(matches!(error, ClientError::Unauthenticated(_)), "{error}");
        assert!(auth.token().is_none(), "401 must clear the token it used");

        // A 401 for a stale token must not clear a newer token held by the client.
        let newer = Token::new("chiron_admin_token_newer_0123456789".to_owned());
        auth.set(newer.clone());
        let _ = auth.map_http_error(401, None, Some(&token), &[]);
        assert!(
            auth.token().is_some(),
            "stale 401 must not clear a newer token"
        );
        assert_eq!(
            auth.token().map(|t| t.as_str().to_owned()),
            Some(newer.as_str().to_owned())
        );
    }
}
