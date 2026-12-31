//! Transport-agnostic client trait and event stream alias.

use std::fmt;
use std::pin::Pin;

use chiron_contract::{AuthUser, CreateSessionRequest, SessionListResponse, SessionSummary};
use futures_core::Stream;
use serde::{Deserialize, Serialize};

use crate::agents::{
    AgentPage, AgentProfile, AgentQuery, AgentRunResult, CreateAgentRequest, UpdateAgentRequest,
};
use crate::error::ClientError;
use crate::knowledge::{
    CreateKnowledgeBaseRequest, CreateKnowledgeDocumentRequest, KnowledgeBase, KnowledgeBasePage,
    KnowledgeDocument, KnowledgeDocumentPage, KnowledgeSearchPage, KnowledgeSearchQuery,
    UpdateKnowledgeDocumentRequest,
};
use crate::market::{MarketPage, MarketQuery};
use crate::media::{MediaAsset, MediaContent, MediaPage, MediaQuery, UploadMediaRequest};
use crate::memory::{
    MemoryCreateRequest, MemoryItem, MemoryListResponse, MemoryPurgeRequest, MemoryQuery,
    MemoryUpdateRequest,
};
use crate::plugins::PluginsInfo;
use crate::runtime_settings::{RuntimeSettingView, RuntimeSettingsView};
use crate::skills::{CreateSkillRequest, Skill, SkillPage, SkillQuery, UpdateSkillRequest};
use crate::sse::SseEvent;
use crate::workspace::{WorkspaceFile, WorkspaceTree};

/// Optional encrypted-token persistence used by native desktop clients.
///
/// The implementation decides where the token lives (for example Windows DPAPI).
/// Tokens must never be written to logs, URLs, or the desktop configuration file.
/// Implementations are expected to bind the storage key to the server base URL.
pub trait TokenPersistence: Send + Sync {
    /// Load the previously saved bearer token, if any.
    fn load(&self) -> Result<Option<String>, ClientError>;
    /// Save a newly issued or refreshed bearer token.
    fn save(&self, token: &str) -> Result<(), ClientError>;
    /// Remove any saved bearer token after logout or a 401.
    fn clear(&self) -> Result<(), ClientError>;
}

/// Boxed stream of server-sent events returned by [`ChironClient::subscribe_events`] and
/// [`ChironClient::subscribe_events_for_session`].
///
/// On native targets the stream is `Send`; on wasm32 it is a plain boxed stream so the
/// same trait definition works without threads.
#[cfg(not(target_arch = "wasm32"))]
pub type EventStream = Pin<Box<dyn Stream<Item = Result<SseEvent, ClientError>> + Send + 'static>>;
/// Boxed stream of server-sent events returned by [`ChironClient::subscribe_events`] and
/// [`ChironClient::subscribe_events_for_session`].
#[cfg(target_arch = "wasm32")]
pub type EventStream = Pin<Box<dyn Stream<Item = Result<SseEvent, ClientError>> + 'static>>;

/// `chiron-light` theme wire value, matching `chiron-ui`'s `ThemeName` serialization.
pub const THEME_LIGHT: &str = "chiron-light";
/// `chiron-dark` theme wire value, matching `chiron-ui`'s `ThemeName` serialization.
pub const THEME_DARK: &str = "chiron-dark";
/// Theme values accepted by the gateway's preferences API.
pub const AVAILABLE_THEMES: [&str; 2] = [THEME_LIGHT, THEME_DARK];
/// Default theme: Chiron Dark, matching the desktop and web shell boot defaults.
pub const DEFAULT_THEME: &str = THEME_DARK;
/// `zh-CN` language wire value.
pub const LANGUAGE_ZH_CN: &str = "zh-CN";
/// `en-US` language wire value.
pub const LANGUAGE_EN_US: &str = "en-US";
/// `ar` language wire value (right-to-left).
pub const LANGUAGE_AR: &str = "ar";
/// Language values accepted by the gateway's preferences API (in settings display order).
pub const AVAILABLE_LANGUAGES: [&str; 3] = [LANGUAGE_ZH_CN, LANGUAGE_EN_US, LANGUAGE_AR];
/// Default language: Simplified Chinese, matching the desktop and web shell boot defaults.
pub const DEFAULT_LANGUAGE: &str = LANGUAGE_ZH_CN;

/// Maximum Unicode scalar count of a display name accepted by the profile API (trimmed).
pub const PROFILE_NAME_MAX_CHARS: usize = 128;

/// Request body for `PATCH /v1/auth/profile`.
///
/// Only the display name is editable in this slice. The target account is always the
/// signed-in bearer-token user; there is no id field. The gateway trims the name, writes
/// both `name` and `nickname`, and returns the updated `AuthUser`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateProfileRequest {
    /// New display name. Blank values and names over 128 characters are rejected locally by
    /// [`ChironClient::update_profile`] with [`ClientError::Config`] and by the gateway with
    /// HTTP 400.
    pub name: String,
}

impl UpdateProfileRequest {
    /// Build a display-name update request.
    pub fn new(name: impl Into<String>) -> Self {
        Self { name: name.into() }
    }
}

/// Request body for `POST /v1/auth/password` (legacy snake_case field names).
///
/// The request is sent only to the gateway and is never persisted by the client. `Debug`
/// redacts both passwords so accidental logging cannot disclose them.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct ChangePasswordRequest {
    /// Current password. It may be empty only when the signed-in account has no password yet
    /// (for example the local owner); the gateway decides from its stored hash.
    #[serde(default)]
    pub old_password: String,
    /// New password. The gateway enforces the 8–128 byte length and character policy.
    pub new_password: String,
}

impl ChangePasswordRequest {
    /// Build a password-change request from the current and replacement passwords.
    pub fn new(old_password: impl Into<String>, new_password: impl Into<String>) -> Self {
        Self {
            old_password: old_password.into(),
            new_password: new_password.into(),
        }
    }
}

impl fmt::Debug for ChangePasswordRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ChangePasswordRequest")
            .field("old_password", &"<redacted>")
            .field("new_password", &"<redacted>")
            .finish()
    }
}

/// Per-user UI preferences: the DTO of `GET /v1/preferences` and `PUT /v1/preferences`.
///
/// `Default` gives the same safe values the gateway returns when a user has never saved
/// preferences (Chiron Dark and `zh-CN`). `save_preferences` sends the struct verbatim;
/// the gateway validates it and rejects unknown values with HTTP 400.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UserPreferences {
    /// Theme wire value, one of [`AVAILABLE_THEMES`].
    pub theme: String,
    /// Language wire value, one of [`AVAILABLE_LANGUAGES`].
    pub language: String,
}

impl Default for UserPreferences {
    fn default() -> Self {
        Self {
            theme: DEFAULT_THEME.to_owned(),
            language: DEFAULT_LANGUAGE.to_owned(),
        }
    }
}

impl UserPreferences {
    /// Build preferences from a theme and language wire value.
    pub fn new(theme: impl Into<String>, language: impl Into<String>) -> Self {
        Self {
            theme: theme.into(),
            language: language.into(),
        }
    }

    /// Whether both values are ones the gateway accepts.
    pub fn is_valid(&self) -> bool {
        AVAILABLE_THEMES.contains(&self.theme.as_str())
            && AVAILABLE_LANGUAGES.contains(&self.language.as_str())
    }
}

/// Read-only provider description returned by `GET /v1/models`.
///
/// The gateway never includes credentials, auth headers, or the full provider endpoint here.
/// `endpoint_origin` is only `scheme://host[:port]`; `credentials_configured` is a boolean,
/// never a key. `provider_type` and `protocol` are the engine's stable identifiers, for
/// example `openai_compatible` / `openai_chat_completions`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelProviderInfo {
    /// Provider family, for example `openai_compatible` / `mock` / `unknown`.
    pub provider_type: String,
    /// Protocol, for example `openai_chat_completions` / `mock` / `unknown`.
    pub protocol: String,
    /// Configured model name, when known.
    #[serde(default)]
    pub model: Option<String>,
    /// Whether a credential is configured (boolean only; never the credential itself).
    pub credentials_configured: bool,
    /// Endpoint origin (`scheme://host[:port]`); never contains path, query, or userinfo.
    #[serde(default)]
    pub endpoint_origin: Option<String>,
    /// Whether the provider supports a real connectivity probe.
    pub probe_supported: bool,
}

/// The gateway's current, read-only provider configuration: the response of `GET /v1/models`.
///
/// `configured == false` means the gateway has no provider injected; that is a normal, explicit
/// state (not an error) and `provider` is `None`. A configured gateway always carries a
/// `provider` description. The client validates this consistency so the UI never has to guess.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelsInfo {
    /// Whether the gateway has a provider injected.
    pub configured: bool,
    /// Safe provider description; present exactly when [`ModelsInfo::configured`] is true.
    #[serde(default)]
    pub provider: Option<ModelProviderInfo>,
    /// Machine-readable reason when the gateway has no provider, for example
    /// `provider_not_configured`; `None` when configured.
    #[serde(default)]
    pub reason: Option<String>,
}

/// Outcome of one real provider probe: the `status` of `POST /v1/models/probe`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelProbeStatus {
    /// A real request to the upstream provider succeeded.
    Ok,
    /// A real request was made and failed; see [`ModelProbeResult::code`].
    Failed,
    /// The provider does not support a safe probe. This is neither success nor a failed
    /// connection: the configured provider was not called.
    Unsupported,
}

/// Result of one provider probe: the response of `POST /v1/models/probe`.
///
/// A probe that reaches the upstream but fails (for example the upstream rejects the
/// credential with 401 or returns 500) is returned as `Ok` at the transport level with
/// `status = Failed`; the upstream status is in [`ModelProbeResult::http_status`]. The
/// gateway's own 401/403/429/503 remain [`ClientError`] values, so callers can distinguish
/// "my gateway session is invalid" from "the upstream rejected the provider credential".
///
/// The result contains only stable status/classification fields, a boolean retry hint, the
/// optional upstream HTTP status, elapsed milliseconds, and the model name. Free-form upstream
/// error text, headers, and credentials are never included.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelProbeResult {
    /// Probe status.
    pub status: ModelProbeStatus,
    /// Stable classification code (`ok`, `upstream_unauthorized`, `probe_timeout`, ...).
    pub code: String,
    /// Whether retrying the same probe may succeed.
    #[serde(default)]
    pub retryable: bool,
    /// Upstream HTTP status code when the failure came from a non-2xx response.
    #[serde(default)]
    pub http_status: Option<u16>,
    /// Elapsed time from starting the probe to its first stream event, success, or failure.
    #[serde(default)]
    pub latency_ms: u64,
    /// Model name that was probed, when known.
    #[serde(default)]
    pub model: Option<String>,
}

impl ModelProbeResult {
    /// Whether the real upstream request succeeded.
    pub fn is_ok(&self) -> bool {
        self.status == ModelProbeStatus::Ok
    }

    /// Whether probing is unsupported for this provider.
    pub fn is_unsupported(&self) -> bool {
        self.status == ModelProbeStatus::Unsupported
    }
}

/// The only provider kind supported by the current gateway.
pub const MODEL_PROVIDER_KIND_OPENAI_COMPATIBLE: &str = "openai_compatible";

/// One persisted deployment-level model provider record.
///
/// `api_key_env` is the name of an environment variable, never the credential value.
/// `credential_configured` only says whether that variable is currently non-empty. The record
/// therefore never contains a plaintext API key.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelProviderRecord {
    /// Provider id.
    pub id: String,
    /// Display name (unique case-insensitively).
    pub name: String,
    /// Provider family (currently `openai_compatible`).
    pub kind: String,
    /// Validated API base URL (never contains embedded credentials or a query string).
    pub base_url: String,
    /// Environment variable name holding the credential, when one is referenced.
    #[serde(default)]
    pub api_key_env: Option<String>,
    /// Whether the referenced environment variable is currently non-empty. A provider without
    /// a credential reference reports `false` (it is keyless, not necessarily unusable).
    pub credential_configured: bool,
    /// Available model names.
    #[serde(default)]
    pub models: Vec<String>,
    /// Model used for runtime turns.
    pub default_model: String,
    /// Whether the provider is enabled.
    pub enabled: bool,
    /// Whether this is the current default provider.
    pub is_default: bool,
    /// Creation time (Unix milliseconds).
    #[serde(default)]
    pub created_at: i64,
    /// Last update time (Unix milliseconds).
    #[serde(default)]
    pub updated_at: i64,
}

/// Input for creating or fully updating a model provider.
///
/// The serialized body uses camelCase (`baseUrl`, `apiKeyEnv`, `defaultModel`). Only an
/// environment variable name is accepted for credentials; callers must never pass an API key.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelProviderInput {
    /// Display name.
    pub name: String,
    /// Provider family; [`MODEL_PROVIDER_KIND_OPENAI_COMPATIBLE`] is the only supported value.
    pub kind: String,
    /// API base URL.
    pub base_url: String,
    /// Environment variable name (not a credential value).
    #[serde(default)]
    pub api_key_env: Option<String>,
    /// Model names, at least one.
    #[serde(default)]
    pub models: Vec<String>,
    /// Runtime default model; when absent the gateway picks the first model.
    #[serde(default)]
    pub default_model: Option<String>,
    /// Whether the provider is enabled.
    pub enabled: bool,
}

impl ModelProviderInput {
    /// Build input for an enabled OpenAI-compatible provider.
    pub fn new(name: impl Into<String>, base_url: impl Into<String>, models: Vec<String>) -> Self {
        Self {
            name: name.into(),
            kind: MODEL_PROVIDER_KIND_OPENAI_COMPATIBLE.to_owned(),
            base_url: base_url.into(),
            api_key_env: None,
            models,
            default_model: None,
            enabled: true,
        }
    }

    /// Reference a credential environment variable (its name, not the key).
    pub fn with_api_key_env(mut self, api_key_env: impl Into<String>) -> Self {
        self.api_key_env = Some(api_key_env.into());
        self
    }

    /// Pick the runtime default model.
    pub fn with_default_model(mut self, model: impl Into<String>) -> Self {
        self.default_model = Some(model.into());
        self
    }

    /// Enable or disable the provider.
    pub fn with_enabled(mut self, enabled: bool) -> Self {
        self.enabled = enabled;
        self
    }
}

/// The provider registry listing plus the runtime's current provider source.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelProviderList {
    /// Whether the signed-in user can create/update/delete/probe providers (owner/admin).
    pub can_manage: bool,
    /// `registry`, `environment`, or `none`.
    pub effective_source: String,
    /// Id of the effective default provider when the source is `registry`.
    #[serde(default)]
    pub effective_provider_id: Option<String>,
    /// Safe description of the legacy environment-variable provider, if one is configured.
    #[serde(default)]
    pub legacy_provider: Option<ModelProviderInfo>,
    /// Persisted providers; the default provider sorts first.
    #[serde(default)]
    pub items: Vec<ModelProviderRecord>,
}

impl ModelProviderList {
    /// Whether runtime turns currently use the persisted registry default.
    pub fn uses_registry_default(&self) -> bool {
        self.effective_source == "registry"
    }
}

/// Time range for [`ChironClient::get_usage`] (Unix milliseconds): `from` inclusive, `to`
/// exclusive.
///
/// Both bounds are optional; an omitted bound leaves that side open. The gateway rejects
/// negative bounds and `from > to` with HTTP 400. `from == to` is a valid empty range that
/// returns zero totals and empty arrays.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct UsageQuery {
    /// Inclusive lower bound on `turns.started_at`, in Unix milliseconds.
    #[serde(default)]
    pub from: Option<i64>,
    /// Exclusive upper bound on `turns.started_at`, in Unix milliseconds.
    #[serde(default)]
    pub to: Option<i64>,
}

impl UsageQuery {
    /// An unbounded usage query.
    pub fn new() -> Self {
        Self::default()
    }

    /// Set the inclusive lower bound (Unix milliseconds).
    pub fn from_ms(mut self, from: i64) -> Self {
        self.from = Some(from);
        self
    }

    /// Set the exclusive upper bound (Unix milliseconds).
    pub fn to_ms(mut self, to: i64) -> Self {
        self.to = Some(to);
        self
    }
}

/// Real token totals for a usage query; missing values are never estimated.
///
/// `turns` counts every turn in range (all statuses). `input_tokens` and `output_tokens` sum
/// only stored non-null values. `turns_missing_tokens` counts turns where either token column
/// is null, so a non-zero value means the sums are incomplete.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct UsageTotals {
    /// Number of turns in range.
    #[serde(default)]
    pub turns: u64,
    /// Sum of stored input token counts.
    #[serde(default)]
    pub input_tokens: u64,
    /// Sum of stored output token counts.
    #[serde(default)]
    pub output_tokens: u64,
    /// Turns with a null input or output token value.
    #[serde(default)]
    pub turns_missing_tokens: u64,
}

/// Usage for one UTC day (`date` is `YYYY-MM-DD`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct UsageDay {
    /// UTC calendar date, `YYYY-MM-DD`.
    pub date: String,
    /// Number of turns started on this day.
    #[serde(default)]
    pub turns: u64,
    /// Sum of stored input token counts for this day.
    #[serde(default)]
    pub input_tokens: u64,
    /// Sum of stored output token counts for this day.
    #[serde(default)]
    pub output_tokens: u64,
    /// Turns on this day with a null input or output token value.
    #[serde(default)]
    pub turns_missing_tokens: u64,
}

/// Usage for one real turn status (`running`, `completed`, `failed`, or `cancelled`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct UsageStatusBucket {
    /// Stored turn status.
    pub status: String,
    /// Number of turns with this status.
    #[serde(default)]
    pub turns: u64,
    /// Sum of stored input token counts for this status.
    #[serde(default)]
    pub input_tokens: u64,
    /// Sum of stored output token counts for this status.
    #[serde(default)]
    pub output_tokens: u64,
    /// Turns with this status and a null input or output token value.
    #[serde(default)]
    pub turns_missing_tokens: u64,
}

/// Usage for one stored turn model; `model` is `None` when the turn did not record one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct UsageModelBucket {
    /// The stored model name, or `None` when no model was recorded.
    pub model: Option<String>,
    /// Number of turns for this model.
    #[serde(default)]
    pub turns: u64,
    /// Sum of stored input token counts for this model.
    #[serde(default)]
    pub input_tokens: u64,
    /// Sum of stored output token counts for this model.
    #[serde(default)]
    pub output_tokens: u64,
    /// Turns for this model with a null input or output token value.
    #[serde(default)]
    pub turns_missing_tokens: u64,
}

/// The signed-in user's real token usage: the response of `GET /v1/usage`.
///
/// Only stored `turns.input_tokens` / `turns.output_tokens` are aggregated; there are no price,
/// currency, budget, or cost fields. Bounds are echoed from the request. `days` is ordered by
/// date, `by_status` by status name, and `by_model` by model name with a missing model last.
/// A response with no matching turns carries zero totals and empty arrays.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct UsageSummary {
    /// Inclusive lower bound in Unix milliseconds, when one was requested.
    #[serde(default)]
    pub from: Option<i64>,
    /// Exclusive upper bound in Unix milliseconds, when one was requested.
    #[serde(default)]
    pub to: Option<i64>,
    /// Totals for the whole range.
    #[serde(default)]
    pub total: UsageTotals,
    /// Usage per UTC date, ascending.
    #[serde(default)]
    pub days: Vec<UsageDay>,
    /// Usage per turn status.
    #[serde(default)]
    pub by_status: Vec<UsageStatusBucket>,
    /// Usage per turn model.
    #[serde(default)]
    pub by_model: Vec<UsageModelBucket>,
}

/// Notification kind written when a turn reaches the `failed` terminal state.
pub const NOTIFICATION_KIND_TURN_FAILED: &str = "turn_failed";
/// Notification kind written by startup recovery when a leftover `running` turn is marked
/// `failed` (the turn was interrupted by a process stop / restart).
pub const NOTIFICATION_KIND_TURN_INTERRUPTED: &str = "turn_interrupted";
/// Notification kinds this client knows how to label. Unknown kinds are still returned to the
/// caller unchanged so a newer gateway is not rejected; the UI should render a generic label.
pub const AVAILABLE_NOTIFICATION_KINDS: [&str; 2] = [
    NOTIFICATION_KIND_TURN_FAILED,
    NOTIFICATION_KIND_TURN_INTERRUPTED,
];

/// One system notification from `GET /v1/notifications`.
///
/// Notifications are created only by real system events (a failed turn, or a turn marked failed
/// by startup recovery); there is no client API to create one. `session_id` / `turn_id` always
/// reference real rows and the gateway deletes notifications with their session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NotificationItem {
    /// Notification id.
    pub id: String,
    /// Notification kind: [`NOTIFICATION_KIND_TURN_FAILED`],
    /// [`NOTIFICATION_KIND_TURN_INTERRUPTED`], or an unknown future value.
    pub kind: String,
    /// Session of the turn that produced the notification.
    pub session_id: String,
    /// Turn that produced the notification.
    pub turn_id: String,
    /// Failure / interruption reason (truncated by the gateway to 500 characters).
    #[serde(default)]
    pub detail: Option<String>,
    /// Unix milliseconds when the notification was first marked read; `None` means unread.
    #[serde(default)]
    pub read_at: Option<i64>,
    /// Unix milliseconds when the notification was created.
    pub created_at: i64,
}

impl NotificationItem {
    /// Whether this notification has not been marked read yet.
    pub fn is_unread(&self) -> bool {
        self.read_at.is_none()
    }

    /// Whether [`NotificationItem::kind`] is one of the kinds this client can label.
    pub fn has_known_kind(&self) -> bool {
        AVAILABLE_NOTIFICATION_KINDS.contains(&self.kind.as_str())
    }
}

/// One page of system notifications from `GET /v1/notifications`.
///
/// `total` is the number of notifications matching the requested filter; `unread` is always the
/// full unread count for the signed-in user, independent of the filter, so it can be used
/// directly for an unread badge. `limit` / `offset` echo the request that produced the page.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct NotificationListResponse {
    /// Notifications in this page, newest first.
    #[serde(default)]
    pub items: Vec<NotificationItem>,
    /// Number of notifications matching the requested filter.
    #[serde(default)]
    pub total: u64,
    /// Full unread count for the signed-in user.
    #[serde(default)]
    pub unread: u64,
    /// Page size used for this page.
    #[serde(default)]
    pub limit: u32,
    /// Offset of this page.
    #[serde(default)]
    pub offset: u32,
}

impl NotificationListResponse {
    /// Whether more notifications exist after the items in this page.
    pub fn has_more(&self) -> bool {
        (self.offset as u64).saturating_add(self.items.len() as u64) < self.total
    }
}

/// Result of `POST /v1/notifications/{id}/read`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NotificationReadResult {
    /// The notification after the operation (already-read notifications keep their first
    /// `read_at`).
    pub notification: NotificationItem,
    /// Full unread count for the signed-in user after the operation.
    pub unread: u64,
}

/// Result of `POST /v1/notifications/read-all`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NotificationsReadAllResult {
    /// Number of notifications that changed from unread to read in this call.
    pub updated: u64,
    /// Full unread count for the signed-in user after the operation (normally 0).
    pub unread: u64,
    /// Unix milliseconds written as `read_at` for the notifications marked in this call.
    pub read_at: i64,
}

/// Result of deleting one notification or clearing read / all notifications.
///
/// Returned by `DELETE /v1/notifications/{id}`, `POST /v1/notifications/clear-read`, and
/// `POST /v1/notifications/clear-all`. `deleted` is the number of rows removed by this call
/// (1 for a successful single delete, 0 when a clear finds nothing to remove); `unread` and
/// `total` are the post-delete counts for the signed-in user and can drive an unread badge.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NotificationDeleteResult {
    /// Number of notifications removed by this call.
    pub deleted: u64,
    /// Full unread count for the signed-in user after the call.
    pub unread: u64,
    /// Total notification count for the signed-in user after the call.
    pub total: u64,
}

/// One message in a session transcript.
///
/// The gateway returns `created_at` as an RFC 3339 string; the client converts it to Unix
/// milliseconds. Serialized field names are camelCase (`sessionId`, `createdAt`), matching
/// the contract DTOs. Empty optional tool fields are omitted when serialized, so transcripts
/// without tool calls keep their original wire shape.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MessageSummary {
    /// Message id.
    pub id: String,
    /// Id of the session that owns the message.
    pub session_id: String,
    /// Position of the message within its session, starting at 1 and increasing by one.
    pub seq: i64,
    /// Message role, for example `user` or `assistant`.
    pub role: String,
    /// Message body, preserved verbatim by the gateway.
    pub content: String,
    /// Creation time as Unix milliseconds.
    pub created_at: i64,
    /// Tool calls made by this assistant message, in conversation order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_calls: Vec<MessageToolCall>,
    /// Tool call id answered by this tool-result message.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    /// Whether this tool-result message represents an error.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub is_error: Option<bool>,
}

/// One historical tool call attached to an assistant message.
///
/// `arguments` is the raw JSON string preserved verbatim by the gateway; the UI is responsible
/// for any display truncation. Serialized field names are already lower-case in camelCase.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MessageToolCall {
    /// Tool call id.
    pub id: String,
    /// Tool name.
    pub name: String,
    /// Raw JSON arguments string, preserved verbatim.
    pub arguments: String,
}

/// A session transcript, in the order returned by the gateway (ascending `seq`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MessageListResponse {
    /// Messages ordered by [`MessageSummary::seq`].
    #[serde(default)]
    pub messages: Vec<MessageSummary>,
    /// Total number of messages in the session (not just this page).
    #[serde(default)]
    pub total: usize,
}

impl MessageListResponse {
    /// Build a response for `messages` with `total` set to their count.
    pub fn new(messages: Vec<MessageSummary>) -> Self {
        let total = messages.len();
        Self { messages, total }
    }

    /// Replace the total message count reported by the server.
    pub fn with_total(mut self, total: usize) -> Self {
        self.total = total;
        self
    }
}

/// Result of one model turn started by [`ChironClient::run_turn`].
///
/// `status` is the gateway's terminal value: `completed`, `failed`, or `cancelled`.
/// `messages` holds only the assistant/tool messages generated by this turn (not the whole
/// transcript); `error` carries redacted failure detail when the gateway reported one.
/// Serialized field names are camelCase, matching the other client DTOs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TurnResult {
    /// Identifier of the turn.
    pub turn_id: String,
    /// Terminal turn status: `completed`, `failed`, or `cancelled`.
    pub status: String,
    /// Assistant and tool messages generated during the turn.
    pub messages: Vec<MessageSummary>,
    /// Number of prompt tokens consumed by the turn.
    pub input_tokens: u64,
    /// Number of completion tokens produced by the turn.
    pub output_tokens: u64,
    /// Redacted failure detail reported by the gateway, if any.
    pub error: Option<String>,
}

/// Asynchronous operations a UI or shell needs from the Chiron gateway.
///
/// The trait is transport-agnostic: every target uses `HttpChironClient`, which is
/// `reqwest`-based on native builds and Fetch/`ReadableStream`-based on wasm32. Methods
/// return `chiron-contract` DTOs, except for the client-owned [`MessageSummary`] and
/// [`MessageListResponse`] message types; session tokens stay inside the implementation
/// and are never returned to callers.
///
/// Authentication state:
/// - a successful [`login`](Self::login) or [`bootstrap_local`](Self::bootstrap_local)
///   stores the issued token and replaces any previous token;
/// - an authenticated request that receives HTTP 401 drops the token it used and returns
///   [`ClientError::Unauthenticated`]; later authenticated calls fail locally until the
///   caller signs in again;
/// - [`logout`](Self::logout) drops the local token before contacting the gateway, so the
///   client is signed out even if the request fails or is cancelled;
/// - a failed `login` / `bootstrap_local` (HTTP 401) does not discard a token that is
///   already held, because no token was sent for that request.
#[cfg_attr(not(target_arch = "wasm32"), async_trait::async_trait)]
#[cfg_attr(target_arch = "wasm32", async_trait::async_trait(?Send))]
pub trait ChironClient: Send + Sync {
    /// Local owner bootstrap: `POST /v1/auth/session` with the contract's local-mode body.
    ///
    /// Returns the owner and stores the issued token. A 401 (bootstrap disabled or local
    /// credentials required by the server) is reported as [`ClientError::Unauthenticated`].
    async fn bootstrap_local(&self) -> Result<AuthUser, ClientError>;

    /// Password login: `POST /v1/auth/session` with an identifier (email or username) and
    /// a password. The wire body is the contract `AuthSessionRequest`, whose `email` field
    /// carries the identifier for the gateway to resolve.
    ///
    /// On success the issued token replaces any previous token and the user is returned.
    /// Wrong credentials are reported as [`ClientError::Unauthenticated`] without discarding
    /// a token that is already held.
    async fn login(&self, identifier: &str, password: &str) -> Result<AuthUser, ClientError>;

    /// Read the current session: `GET /v1/auth/session` using the stored bearer token.
    ///
    /// A 401 drops the stored token. Calling this without a stored token fails locally with
    /// [`ClientError::Unauthenticated`].
    async fn current_session(&self) -> Result<AuthUser, ClientError>;

    /// Log out: drop the local token and send `DELETE /v1/auth/session` when one was held.
    ///
    /// The local token is removed before the request is sent, so the client is signed out
    /// even when the request fails or is cancelled. Without a held token this is a no-op
    /// that returns `Ok(())` without contacting the gateway.
    async fn logout(&self) -> Result<(), ClientError>;

    /// Update the signed-in user's own display name: `PATCH /v1/auth/profile` with
    /// `{"name":"..."}`. The target account comes only from the stored bearer token; this
    /// method cannot address another user. The gateway trims the name, writes both `name`
    /// and `nickname`, and returns the updated [`AuthUser`]. Session tokens are not rotated.
    ///
    /// Blank or overlong names fail locally with [`ClientError::Config`]; a gateway 400 maps
    /// to [`ClientError::HttpStatus`], a 401 drops the stored token and returns
    /// [`ClientError::Unauthenticated`], and other failures keep the token. Implementations
    /// that do not support profile updates inherit [`ClientError::Unsupported`].
    async fn update_profile(
        &self,
        request: &UpdateProfileRequest,
    ) -> Result<AuthUser, ClientError> {
        let _ = request;
        Err(ClientError::Unsupported(
            "profile updates are not supported by this client implementation".to_owned(),
        ))
    }

    /// Change the signed-in user's password: `POST /v1/auth/password` with
    /// `{"old_password":"...","new_password":"..."}`. The gateway verifies the current
    /// password for accounts that already have one, accepts a first password on accounts
    /// without a usable hash, and enforces the 8–128 byte length and character policy.
    ///
    /// On success the current bearer token remains valid, every other token for the same
    /// user is revoked, and the updated [`AuthUser`] is returned. A wrong current password or
    /// policy failure is an HTTP 400 ([`ClientError::HttpStatus`]) and does not discard the
    /// token; a 401 drops it and returns [`ClientError::Unauthenticated`]. Implementations
    /// that do not support password changes inherit [`ClientError::Unsupported`].
    async fn change_password(
        &self,
        request: &ChangePasswordRequest,
    ) -> Result<AuthUser, ClientError> {
        let _ = request;
        Err(ClientError::Unsupported(
            "password changes are not supported by this client implementation".to_owned(),
        ))
    }

    /// List sessions: `GET /v1/sessions?limit=&offset=`.
    ///
    /// Pagination bounds are enforced by the gateway and surface as
    /// [`ClientError::HttpStatus`].
    async fn list_sessions(
        &self,
        limit: u32,
        offset: u32,
    ) -> Result<SessionListResponse, ClientError>;

    /// Create a session: `POST /v1/sessions`.
    ///
    /// The returned summary reflects the server's record. The current gateway does not
    /// persist `model`, so `SessionSummary::model` is `None` even when a model was requested.
    async fn create_session(
        &self,
        request: &CreateSessionRequest,
    ) -> Result<SessionSummary, ClientError>;

    /// Read a session by id: `GET /v1/sessions/{id}`.
    ///
    /// The id is treated as one opaque path segment and percent-encoded.
    async fn get_session(&self, id: &str) -> Result<SessionSummary, ClientError>;

    /// Delete a session by id: `DELETE /v1/sessions/{id}`.
    ///
    /// The id is treated as one opaque path segment and percent-encoded.
    async fn delete_session(&self, id: &str) -> Result<(), ClientError>;

    /// Rename a session: `PATCH /v1/sessions/{id}` with `{"title":"..."}`.
    ///
    /// The gateway trims the title and enforces the session title limit; a blank, missing,
    /// or too-long title is rejected with HTTP 400 and leaves the session unchanged. The id
    /// is treated as one opaque path segment and percent-encoded. The updated session summary
    /// is returned. A 401 drops the stored token and returns [`ClientError::Unauthenticated`];
    /// other gateway failures (400, 403, 404, 500) keep the token and map to
    /// [`ClientError::HttpStatus`].
    async fn rename_session(&self, id: &str, title: &str) -> Result<SessionSummary, ClientError>;

    /// Read the signed-in user's UI preferences: `GET /v1/preferences`.
    ///
    /// Missing fields or values the client does not recognize are parsed as the safe defaults
    /// ([`UserPreferences::default`]), so a newer or older gateway cannot inject a theme the UI
    /// cannot render. A 401 drops the stored token and returns [`ClientError::Unauthenticated`];
    /// other gateway failures map to [`ClientError::HttpStatus`].
    async fn get_preferences(&self) -> Result<UserPreferences, ClientError>;

    /// Save the signed-in user's UI preferences: `PUT /v1/preferences`.
    ///
    /// The body is exactly `{"theme":"...","language":"..."}`; the gateway validates the values
    /// and rejects unknown values or fields with HTTP 400 (surfaced as
    /// [`ClientError::HttpStatus`]). The saved preferences returned by the gateway are parsed
    /// with the same fallbacks as [`ChironClient::get_preferences`]. A 401 drops the stored
    /// token and returns [`ClientError::Unauthenticated`].
    async fn save_preferences(
        &self,
        preferences: &UserPreferences,
    ) -> Result<UserPreferences, ClientError>;

    /// Read the gateway's current provider configuration: `GET /v1/models`.
    ///
    /// A gateway with no injected provider returns `Ok(ModelsInfo { configured: false, .. })`;
    /// that is an explicit "not configured" state, not an error. A 401 drops the stored token
    /// and returns [`ClientError::Unauthenticated`]; 403/500 and malformed payloads keep the
    /// token and map to [`ClientError::HttpStatus`] / [`ClientError::InvalidResponse`].
    ///
    /// Implementations that do not support this endpoint inherit a default that returns
    /// [`ClientError::Unsupported`]; the built-in native and wasm clients override it.
    async fn get_models(&self) -> Result<ModelsInfo, ClientError> {
        Err(ClientError::Unsupported(
            "model introspection is not supported by this client implementation".to_owned(),
        ))
    }

    /// Run one real, minimal provider probe: `POST /v1/models/probe`.
    ///
    /// The gateway calls the injected provider's real Chat Completions endpoint with a short
    /// prompt and bounded timeout. Provider-level failures are reported inside an
    /// `Ok(ModelProbeResult)` with [`ModelProbeStatus::Failed`] and a stable code; they are
    /// **not** mapped to gateway auth errors, so an upstream 401 does not look like the user's
    /// own session expiring. Gateway-level failures stay errors: 401 drops the token and
    /// returns [`ClientError::Unauthenticated`], 403/429/503/500 map to
    /// [`ClientError::HttpStatus`]. A provider that cannot be probed returns
    /// [`ModelProbeStatus::Unsupported`] (not success).
    ///
    /// Implementations that do not support this endpoint inherit a default that returns
    /// [`ClientError::Unsupported`]; the built-in native and wasm clients override it.
    async fn probe_models(&self) -> Result<ModelProbeResult, ClientError> {
        Err(ClientError::Unsupported(
            "model probing is not supported by this client implementation".to_owned(),
        ))
    }

    /// List deployment-level model providers: `GET /v1/models/providers`.
    ///
    /// Any signed-in user with chat access can read the list; `can_manage` says whether this
    /// account may create/update/delete/probe providers (owner/admin). The response carries only
    /// environment-variable credential references and a boolean "configured" flag — never a key.
    /// A 401 drops the stored token; 403/503/500 and malformed payloads map like other methods.
    ///
    /// Implementations without provider-registry support inherit [`ClientError::Unsupported`].
    async fn get_providers(&self) -> Result<ModelProviderList, ClientError> {
        Err(ClientError::Unsupported(
            "provider listing is not supported by this client implementation".to_owned(),
        ))
    }

    /// Create a deployment-level provider: `POST /v1/models/providers` (owner/admin only).
    ///
    /// The body carries a credential environment-variable reference, not a key. Validation
    /// failures are HTTP 400, a duplicate name is HTTP 409, and an unauthorized role is 403.
    async fn create_provider(
        &self,
        input: &ModelProviderInput,
    ) -> Result<ModelProviderRecord, ClientError> {
        let _ = input;
        Err(ClientError::Unsupported(
            "provider creation is not supported by this client implementation".to_owned(),
        ))
    }

    /// Fully update one provider: `PUT /v1/models/providers/{id}` (owner/admin only).
    ///
    /// The provider id is treated as one opaque path segment. Updating the current default
    /// provider to disabled is rejected with HTTP 409. The response is the stored record.
    async fn update_provider(
        &self,
        id: &str,
        input: &ModelProviderInput,
    ) -> Result<ModelProviderRecord, ClientError> {
        let _ = (id, input);
        Err(ClientError::Unsupported(
            "provider updates are not supported by this client implementation".to_owned(),
        ))
    }

    /// Delete one provider: `DELETE /v1/models/providers/{id}` (owner/admin only).
    ///
    /// Deleting the current default provider clears the default; runtime turns then fall back to
    /// the legacy environment-variable provider. Any 2xx response is accepted as success.
    async fn delete_provider(&self, id: &str) -> Result<(), ClientError> {
        let _ = id;
        Err(ClientError::Unsupported(
            "provider deletion is not supported by this client implementation".to_owned(),
        ))
    }

    /// Make one provider the runtime default: `POST /v1/models/providers/{id}/default`.
    ///
    /// Owner/admin only. The gateway switches new turns to this provider's `default_model`
    /// without a restart; a disabled provider is rejected with HTTP 409.
    async fn set_default_provider(&self, id: &str) -> Result<ModelProviderRecord, ClientError> {
        let _ = id;
        Err(ClientError::Unsupported(
            "default provider switching is not supported by this client implementation".to_owned(),
        ))
    }

    /// Probe one registered provider: `POST /v1/models/providers/{id}/probe`.
    ///
    /// Owner/admin only. As with [`ChironClient::probe_models`], provider-level failures and
    /// local credential/config problems are reported inside `Ok(ModelProbeResult)` with
    /// `status = Failed`; gateway auth/conflict/permission errors remain [`ClientError`] values.
    async fn probe_provider(&self, id: &str) -> Result<ModelProbeResult, ClientError> {
        let _ = id;
        Err(ClientError::Unsupported(
            "registered provider probing is not supported by this client implementation".to_owned(),
        ))
    }

    /// Read the gateway's real runtime extension inventory: `GET /v1/plugins`.
    ///
    /// A gateway with no injected agent service returns
    /// `Ok(PluginsInfo { agent_configured: false, .. })` with an empty tool list and no provider
    /// description; that is an explicit "not configured" state, not an error. When configured,
    /// `tools` contains only the tool names and descriptions actually present in the injected
    /// `ToolRegistry` (never parameter schemas), each carrying the signed-in user's persisted
    /// enabled/disabled choice (missing preference rows default to enabled), and `provider` is
    /// the same credential-free description exposed by [`ChironClient::get_models`].
    /// `capabilities` reports which backing stores are injected; it is presence only, not a
    /// health check. `capabilities.tool_preferences` says whether enable/disable can be saved.
    ///
    /// There is no install/uninstall, OAuth, or MCP operation here: those are not implemented.
    /// A 401 drops the stored token and returns [`ClientError::Unauthenticated`]; other gateway
    /// failures keep the token and map to [`ClientError::HttpStatus`], and a malformed or
    /// inconsistent payload maps to [`ClientError::InvalidResponse`].
    ///
    /// Implementations that do not support this endpoint inherit a default that returns
    /// [`ClientError::Unsupported`]; the built-in native and wasm clients override it.
    async fn get_plugins(&self) -> Result<PluginsInfo, ClientError> {
        Err(ClientError::Unsupported(
            "runtime extension inventory is not supported by this client implementation".to_owned(),
        ))
    }

    /// Enable or disable one already-registered tool for the signed-in user:
    /// `PUT /v1/plugins/tools/{name}` with `{"enabled":bool}`.
    ///
    /// The gateway only accepts tools currently present in the injected `ToolRegistry`; an
    /// unknown tool is HTTP 404 and writes nothing. Preferences are scoped to the authenticated
    /// user + tenant; the request cannot name another user. The returned [`PluginsInfo`] is the
    /// freshly merged inventory (with every registered tool's enabled state and the same safe
    /// provider/capability fields as [`ChironClient::get_plugins`]), so callers can re-render
    /// from an authoritative server response. A gateway without a preference store answers 503;
    /// without an agent service it answers 503 as well. There is no bulk, install, or MCP
    /// operation.
    ///
    /// A 401 drops the stored token and returns [`ClientError::Unauthenticated`]; other gateway
    /// failures keep the token and map to [`ClientError::HttpStatus`]; a malformed payload maps
    /// to [`ClientError::InvalidResponse`].
    ///
    /// Implementations that do not support this endpoint inherit a default that returns
    /// [`ClientError::Unsupported`]; the built-in native and wasm clients override it.
    async fn set_plugin_tool_enabled(
        &self,
        name: &str,
        enabled: bool,
    ) -> Result<PluginsInfo, ClientError> {
        let _ = (name, enabled);
        Err(ClientError::Unsupported(
            "tool enable/disable is not supported by this client implementation".to_owned(),
        ))
    }

    /// Read the signed-in user's real token usage: `GET /v1/usage` with optional `from` / `to`
    /// query parameters (Unix milliseconds, `[from, to)`).
    ///
    /// The gateway scopes the result to the authenticated user and tenant. Missing response
    /// fields parse as zero totals / empty arrays, so a gateway with no data or an older
    /// response shape yields a valid empty summary rather than an error. A 401 drops the stored
    /// token and returns [`ClientError::Unauthenticated`]; 400 (invalid range), 403, and 500
    /// keep the token and map to [`ClientError::HttpStatus`].
    ///
    /// Implementations that do not support usage queries inherit a default that returns
    /// [`ClientError::Unsupported`]; the built-in native and wasm clients override it.
    async fn get_usage(&self, query: &UsageQuery) -> Result<UsageSummary, ClientError> {
        let _ = query;
        Err(ClientError::Unsupported(
            "usage queries are not supported by this client implementation".to_owned(),
        ))
    }

    /// List one directory of the deployment-configured workspace:
    /// `GET /v1/workspace/tree?path=&depth=&limit=`.
    ///
    /// `path` is a workspace-relative path (`"."` for the root); it is sent only as a
    /// percent-encoded query value and the gateway validates it with the engine's
    /// path/symlink guards. `depth` must be within `1..=3` and `limit` within `1..=500`
    /// (the gateway rejects other values with HTTP 400). The returned paths are
    /// workspace-relative. A 401 drops the stored token and returns
    /// [`ClientError::Unauthenticated`]; 400 (invalid path/query), 403 (missing `chat:read`),
    /// 404, 413, and 503 (`workspace_unavailable` when the deployment has no configured
    /// workspace) map to [`ClientError::HttpStatus`] and keep the token.
    ///
    /// The deployment workspace is shared by every authenticated user with `chat:read`; the
    /// client never supplies or discovers a local absolute path.
    ///
    /// Implementations that do not support workspaces inherit a default that returns
    /// [`ClientError::Unsupported`]; the built-in native and wasm clients override it.
    async fn list_workspace(
        &self,
        path: &str,
        depth: u32,
        limit: u32,
    ) -> Result<WorkspaceTree, ClientError> {
        let _ = (path, depth, limit);
        Err(ClientError::Unsupported(
            "workspace listing is not supported by this client implementation".to_owned(),
        ))
    }

    /// Read a UTF-8 text file from the deployment-configured workspace:
    /// `GET /v1/workspace/file?path=`.
    ///
    /// `path` is a workspace-relative path sent only as a percent-encoded query value. The
    /// gateway rejects absolute paths, `..`, NUL, Windows reserved names, symlink/junction
    /// escapes (400), missing files (404), files over its read limit (413), and
    /// binary/non-UTF-8/non-regular files (415). A 401 drops the stored token and returns
    /// [`ClientError::Unauthenticated`]; 403/404/413/415/500/503 map to
    /// [`ClientError::HttpStatus`] and keep the token. A deployment with no configured
    /// workspace returns 503 with code `workspace_unavailable`.
    ///
    /// Implementations that do not support workspaces inherit a default that returns
    /// [`ClientError::Unsupported`]; the built-in native and wasm clients override it.
    async fn read_workspace_file(&self, path: &str) -> Result<WorkspaceFile, ClientError> {
        let _ = path;
        Err(ClientError::Unsupported(
            "workspace previews are not supported by this client implementation".to_owned(),
        ))
    }

    /// Atomically replace an existing UTF-8 text file in the deployment-configured workspace:
    /// `PUT /v1/workspace/file?path=` with the JSON body `{"content":"..."}`.
    ///
    /// `path` is a workspace-relative path sent only as a percent-encoded query value. The
    /// gateway requires `chat:write`, rejects absolute paths, `..`, symlink/junction writes
    /// (400), missing files (404), content over its write limit (413), binary targets or
    /// content containing NUL (415), and a missing workspace configuration (503). A 401
    /// drops the stored token and returns [`ClientError::Unauthenticated`]; the other
    /// failures map to [`ClientError::HttpStatus`] and keep the token. The successful
    /// response is the file re-read by the gateway after the atomic write, so its `content`
    /// and `bytes` are authoritative.
    ///
    /// Implementations that do not support workspace writes inherit a default that returns
    /// [`ClientError::Unsupported`]; the built-in native and wasm clients override it.
    async fn write_workspace_file(
        &self,
        path: &str,
        content: &str,
    ) -> Result<WorkspaceFile, ClientError> {
        let _ = (path, content);
        Err(ClientError::Unsupported(
            "workspace editing is not supported by this client implementation".to_owned(),
        ))
    }

    /// List the signed-in user's system notifications: `GET /v1/notifications` with `limit`,
    /// `offset`, and an optional `unread=true` filter.
    ///
    /// The gateway scopes the results to the authenticated user and tenant and enforces
    /// `1 <= limit <= 100`; invalid pagination surfaces as HTTP 400. The returned `unread`
    /// count is always the full unread count, even when `unread_only` is `true`. There is no
    /// client API to create notifications: they are produced only by real system events.
    ///
    /// A 401 drops the stored token and returns [`ClientError::Unauthenticated`]; other gateway
    /// failures keep the token and map to [`ClientError::HttpStatus`].
    ///
    /// Implementations that do not support notifications inherit a default that returns
    /// [`ClientError::Unsupported`]; the built-in native and wasm clients override it.
    async fn list_notifications(
        &self,
        limit: u32,
        offset: u32,
        unread_only: bool,
    ) -> Result<NotificationListResponse, ClientError> {
        let _ = (limit, offset, unread_only);
        Err(ClientError::Unsupported(
            "notification listing is not supported by this client implementation".to_owned(),
        ))
    }

    /// Mark one of the signed-in user's notifications as read:
    /// `POST /v1/notifications/{id}/read` with `{}`.
    ///
    /// The id is treated as one opaque path segment and percent-encoded. Already-read
    /// notifications are idempotent and keep their first `read_at`. An unknown id or a
    /// notification belonging to another user / tenant returns HTTP 404; that and other
    /// non-401 gateway failures keep the token and map to [`ClientError::HttpStatus`].
    ///
    /// Implementations that do not support notifications inherit a default that returns
    /// [`ClientError::Unsupported`]; the built-in native and wasm clients override it.
    async fn mark_notification_read(
        &self,
        notification_id: &str,
    ) -> Result<NotificationReadResult, ClientError> {
        let _ = notification_id;
        Err(ClientError::Unsupported(
            "marking notifications read is not supported by this client implementation".to_owned(),
        ))
    }

    /// Mark all of the signed-in user's unread notifications as read:
    /// `POST /v1/notifications/read-all` with `{}`.
    ///
    /// Only the authenticated user + tenant is affected; already-read notifications keep their
    /// first `read_at`. A 401 drops the stored token and returns [`ClientError::Unauthenticated`];
    /// other gateway failures keep the token and map to [`ClientError::HttpStatus`].
    ///
    /// Implementations that do not support notifications inherit a default that returns
    /// [`ClientError::Unsupported`]; the built-in native and wasm clients override it.
    async fn mark_all_notifications_read(&self) -> Result<NotificationsReadAllResult, ClientError> {
        Err(ClientError::Unsupported(
            "marking notifications read is not supported by this client implementation".to_owned(),
        ))
    }

    /// Delete one of the signed-in user's notifications: `DELETE /v1/notifications/{id}`.
    ///
    /// The id is treated as one opaque path segment and percent-encoded. Only the authenticated
    /// user + tenant is affected: an unknown id, an already-deleted notification, or one that
    /// belongs to another user / tenant returns HTTP 404 and keeps the token. Deleting an unread
    /// notification reduces the returned `unread` count; deleting a read one only reduces
    /// `total`. A 401 drops the stored token and returns [`ClientError::Unauthenticated`].
    ///
    /// Implementations that do not support notifications inherit a default that returns
    /// [`ClientError::Unsupported`]; the built-in native and wasm clients override it.
    async fn delete_notification(
        &self,
        notification_id: &str,
    ) -> Result<NotificationDeleteResult, ClientError> {
        let _ = notification_id;
        Err(ClientError::Unsupported(
            "deleting notifications is not supported by this client implementation".to_owned(),
        ))
    }

    /// Clear the signed-in user's read notifications:
    /// `POST /v1/notifications/clear-read` with `{}`.
    ///
    /// Unread notifications and other users / tenants are untouched. The returned `deleted`
    /// count is 0 when there was nothing read to remove. A 401 drops the stored token and
    /// returns [`ClientError::Unauthenticated`]; other gateway failures keep the token and map
    /// to [`ClientError::HttpStatus`].
    ///
    /// Implementations that do not support notifications inherit a default that returns
    /// [`ClientError::Unsupported`]; the built-in native and wasm clients override it.
    async fn clear_read_notifications(&self) -> Result<NotificationDeleteResult, ClientError> {
        Err(ClientError::Unsupported(
            "clearing read notifications is not supported by this client implementation".to_owned(),
        ))
    }

    /// Clear all of the signed-in user's notifications (read and unread):
    /// `POST /v1/notifications/clear-all` with `{}`.
    ///
    /// This is irreversible; callers must obtain explicit user confirmation before calling it.
    /// Other users / tenants are untouched. A 401 drops the stored token and returns
    /// [`ClientError::Unauthenticated`]; other gateway failures keep the token and map to
    /// [`ClientError::HttpStatus`].
    ///
    /// Implementations that do not support notifications inherit a default that returns
    /// [`ClientError::Unsupported`]; the built-in native and wasm clients override it.
    async fn clear_all_notifications(&self) -> Result<NotificationDeleteResult, ClientError> {
        Err(ClientError::Unsupported(
            "clearing notifications is not supported by this client implementation".to_owned(),
        ))
    }

    /// List the deployment-configured local Market catalog:
    /// `GET /v1/market/catalog?limit=&offset=[&q=][&kind=]`.
    ///
    /// The gateway reads a local index chosen by the deployment. Clients cannot submit a URL or
    /// filesystem path, and there is no remote-fetch endpoint. `limit` must be within `1..=100`;
    /// invalid pagination, kind, or search text returns HTTP 400. The gateway reports an
    /// unconfigured index as 503 `market_not_configured`, an unavailable file as 503
    /// `market_index_unavailable`, and malformed index data as 422 `market_index_invalid` —
    /// all as [`ClientError::HttpStatus`]. A 401 drops the stored token and returns
    /// [`ClientError::Unauthenticated`].
    ///
    /// Catalog items are validated (including checksum shape and instruction limits) before
    /// being returned; instructions are untrusted text and are never executed by the client.
    ///
    /// Implementations that do not support the catalog inherit a default that returns
    /// [`ClientError::Unsupported`]; the built-in native and wasm clients override it.
    async fn list_market_catalog(&self, query: &MarketQuery) -> Result<MarketPage, ClientError> {
        let _ = query;
        Err(ClientError::Unsupported(
            "market catalog listing is not supported by this client implementation".to_owned(),
        ))
    }

    /// Install a verified pure-data Market skill into the signed-in user's Skills store:
    /// `POST /v1/market/items/{id}/install`.
    ///
    /// The id is treated as one opaque path segment and percent-encoded. The gateway validates
    /// the local index and its `sha256:` instruction checksum, then creates a disabled personal
    /// skill for the authenticated user + tenant; an existing skill with the same name returns
    /// HTTP 409 and is never overwritten. A non-installable or unknown entry returns HTTP 400 /
    /// 404. Agent / plugin installation, downloads, upgrades, and uninstall are not implemented.
    /// A 401 drops the stored token and returns [`ClientError::Unauthenticated`].
    ///
    /// Implementations that do not support Market installation inherit a default that returns
    /// [`ClientError::Unsupported`]; the built-in native and wasm clients override it.
    async fn install_market_skill(&self, id: &str) -> Result<Skill, ClientError> {
        let _ = id;
        Err(ClientError::Unsupported(
            "market skill installation is not supported by this client implementation".to_owned(),
        ))
    }

    /// List the signed-in user's knowledge bases: `GET /v1/knowledge/bases`.
    ///
    /// `limit` must be within `1..=100` and `offset` a non-negative integer; out-of-range
    /// pagination surfaces as HTTP 400. When `search` is `Some`, the gateway filters by a
    /// **keyword** match over names and descriptions (whitespace-separated terms, all
    /// required; ASCII case-insensitive `LIKE`), never semantic search. A 401 drops the
    /// stored token and returns [`ClientError::Unauthenticated`]; other gateway failures
    /// keep the token and map to [`ClientError::HttpStatus`].
    ///
    /// Implementations that do not support knowledge inherit a default that returns
    /// [`ClientError::Unsupported`]; the built-in native and wasm clients override it.
    async fn list_knowledge_bases(
        &self,
        limit: u32,
        offset: u32,
        search: Option<&str>,
    ) -> Result<KnowledgeBasePage, ClientError> {
        let _ = (limit, offset, search);
        Err(ClientError::Unsupported(
            "knowledge base listing is not supported by this client implementation".to_owned(),
        ))
    }

    /// Create a knowledge base: `POST /v1/knowledge/bases` with `{name, description?}`.
    ///
    /// The gateway trims the name and enforces its limits; blank / too-long values are
    /// rejected with HTTP 400. The created base returned by the gateway is parsed with the
    /// same validation as [`ChironClient::list_knowledge_bases`]. A 401 drops the stored
    /// token and returns [`ClientError::Unauthenticated`].
    ///
    /// Implementations that do not support knowledge inherit a default that returns
    /// [`ClientError::Unsupported`]; the built-in native and wasm clients override it.
    async fn create_knowledge_base(
        &self,
        request: &CreateKnowledgeBaseRequest,
    ) -> Result<KnowledgeBase, ClientError> {
        let _ = request;
        Err(ClientError::Unsupported(
            "knowledge base creation is not supported by this client implementation".to_owned(),
        ))
    }

    /// Read one knowledge base: `GET /v1/knowledge/bases/{kb_id}`.
    ///
    /// The id is treated as one opaque path segment and percent-encoded. An unknown id or
    /// one belonging to another user / tenant returns HTTP 404, mapped to
    /// [`ClientError::HttpStatus`] while keeping the token. A 401 drops the token.
    ///
    /// Implementations that do not support knowledge inherit a default that returns
    /// [`ClientError::Unsupported`]; the built-in native and wasm clients override it.
    async fn get_knowledge_base(&self, kb_id: &str) -> Result<KnowledgeBase, ClientError> {
        let _ = kb_id;
        Err(ClientError::Unsupported(
            "knowledge base reads are not supported by this client implementation".to_owned(),
        ))
    }

    /// Rename a knowledge base: `PATCH /v1/knowledge/bases/{kb_id}` with `{name}`.
    ///
    /// The gateway validates and trims the name; it does not change the description or any
    /// document. Unknown / cross-user ids return HTTP 404. A 401 drops the stored token.
    ///
    /// Implementations that do not support knowledge inherit a default that returns
    /// [`ClientError::Unsupported`]; the built-in native and wasm clients override it.
    async fn rename_knowledge_base(
        &self,
        kb_id: &str,
        name: &str,
    ) -> Result<KnowledgeBase, ClientError> {
        let _ = (kb_id, name);
        Err(ClientError::Unsupported(
            "knowledge base renaming is not supported by this client implementation".to_owned(),
        ))
    }

    /// Delete a knowledge base and (on the server) all documents it contains:
    /// `DELETE /v1/knowledge/bases/{kb_id}`.
    ///
    /// Any 2xx response is accepted; the gateway normally answers 204. An unknown /
    /// cross-user id returns HTTP 404. A 401 drops the stored token.
    ///
    /// Implementations that do not support knowledge inherit a default that returns
    /// [`ClientError::Unsupported`]; the built-in native and wasm clients override it.
    async fn delete_knowledge_base(&self, kb_id: &str) -> Result<(), ClientError> {
        let _ = kb_id;
        Err(ClientError::Unsupported(
            "knowledge base deletion is not supported by this client implementation".to_owned(),
        ))
    }

    /// List document summaries in one knowledge base:
    /// `GET /v1/knowledge/bases/{kb_id}/documents`.
    ///
    /// The response omits document bodies; use [`ChironClient::get_knowledge_document`] to
    /// read one document. `search` is the same real keyword filter as the knowledge-base
    /// listing, applied to titles and bodies. An unknown / cross-user knowledge base
    /// returns HTTP 404. A 401 drops the stored token.
    ///
    /// Implementations that do not support knowledge inherit a default that returns
    /// [`ClientError::Unsupported`]; the built-in native and wasm clients override it.
    async fn list_knowledge_documents(
        &self,
        kb_id: &str,
        limit: u32,
        offset: u32,
        search: Option<&str>,
    ) -> Result<KnowledgeDocumentPage, ClientError> {
        let _ = (kb_id, limit, offset, search);
        Err(ClientError::Unsupported(
            "knowledge document listing is not supported by this client implementation".to_owned(),
        ))
    }

    /// Create a document under a knowledge base:
    /// `POST /v1/knowledge/bases/{kb_id}/documents`.
    ///
    /// Only plain UTF-8 text / Markdown bodies are accepted (no upload or attachment
    /// parsing). The gateway validates and trims the title, preserves the body verbatim,
    /// and returns the complete stored document. Blank / too-long fields return HTTP 400;
    /// an unknown / cross-user knowledge base returns HTTP 404. A 401 drops the token.
    ///
    /// Implementations that do not support knowledge inherit a default that returns
    /// [`ClientError::Unsupported`]; the built-in native and wasm clients override it.
    async fn create_knowledge_document(
        &self,
        kb_id: &str,
        request: &CreateKnowledgeDocumentRequest,
    ) -> Result<KnowledgeDocument, ClientError> {
        let _ = (kb_id, request);
        Err(ClientError::Unsupported(
            "knowledge document creation is not supported by this client implementation".to_owned(),
        ))
    }

    /// Read one document including its full body:
    /// `GET /v1/knowledge/bases/{kb_id}/documents/{doc_id}`.
    ///
    /// Unknown ids or ids belonging to another user / tenant return HTTP 404. A 401 drops
    /// the stored token.
    ///
    /// Implementations that do not support knowledge inherit a default that returns
    /// [`ClientError::Unsupported`]; the built-in native and wasm clients override it.
    async fn get_knowledge_document(
        &self,
        kb_id: &str,
        doc_id: &str,
    ) -> Result<KnowledgeDocument, ClientError> {
        let _ = (kb_id, doc_id);
        Err(ClientError::Unsupported(
            "knowledge document reads are not supported by this client implementation".to_owned(),
        ))
    }

    /// Partially update a document:
    /// `PATCH /v1/knowledge/bases/{kb_id}/documents/{doc_id}`.
    ///
    /// Only the `Some` fields are sent and changed; the gateway rejects an empty update,
    /// invalid fields, or an oversized body with HTTP 400 and leaves the document
    /// unchanged. A 401 drops the stored token; 404 means the document or base is missing
    /// or belongs to another user / tenant.
    ///
    /// Implementations that do not support knowledge inherit a default that returns
    /// [`ClientError::Unsupported`]; the built-in native and wasm clients override it.
    async fn update_knowledge_document(
        &self,
        kb_id: &str,
        doc_id: &str,
        update: &UpdateKnowledgeDocumentRequest,
    ) -> Result<KnowledgeDocument, ClientError> {
        let _ = (kb_id, doc_id, update);
        Err(ClientError::Unsupported(
            "knowledge document updates are not supported by this client implementation".to_owned(),
        ))
    }

    /// Delete a document: `DELETE /v1/knowledge/bases/{kb_id}/documents/{doc_id}`.
    ///
    /// Any 2xx response is accepted; the gateway normally answers 204. An unknown /
    /// cross-user id returns HTTP 404. A 401 drops the stored token.
    ///
    /// Implementations that do not support knowledge inherit a default that returns
    /// [`ClientError::Unsupported`]; the built-in native and wasm clients override it.
    async fn delete_knowledge_document(
        &self,
        kb_id: &str,
        doc_id: &str,
    ) -> Result<(), ClientError> {
        let _ = (kb_id, doc_id);
        Err(ClientError::Unsupported(
            "knowledge document deletion is not supported by this client implementation".to_owned(),
        ))
    }

    /// Search the signed-in user's documents with real keyword matching:
    /// `GET /v1/knowledge/search?q=&kb_id=&limit=&offset=`.
    ///
    /// Whitespace-separated terms are all required to appear in a document's title or body
    /// (SQLite `LIKE`, ASCII case-insensitive; wildcards are literal). Results are ordered
    /// by last update, not relevance, and carry a body snippet. This is **keyword search**:
    /// there is no embedding, vector, semantic or LLM-based retrieval. A blank / oversized
    /// query or invalid pagination returns HTTP 400; a `kb_id` that is missing or belongs
    /// to another user / tenant returns HTTP 404. A 401 drops the stored token.
    ///
    /// Implementations that do not support knowledge inherit a default that returns
    /// [`ClientError::Unsupported`]; the built-in native and wasm clients override it.
    async fn search_knowledge(
        &self,
        query: &KnowledgeSearchQuery,
    ) -> Result<KnowledgeSearchPage, ClientError> {
        let _ = query;
        Err(ClientError::Unsupported(
            "knowledge search is not supported by this client implementation".to_owned(),
        ))
    }

    /// List the signed-in user's manually authored memories:
    /// `GET /v1/memories?limit=&offset=&kind=&scope=&session_id=&q=`.
    ///
    /// The gateway scopes results to the authenticated user and tenant. `kind` / `scope` are
    /// validated lowercase values; `session_id` narrows to one session and `q` is a keyword
    /// filter (whitespace-separated terms, all present in content or tags), **not** semantic
    /// search. `limit` must be `1..=100`; invalid filters surface as HTTP 400.
    ///
    /// A 401 drops the stored token and returns [`ClientError::Unauthenticated`]; other gateway
    /// failures (400, 403, 500) keep the token and map to [`ClientError::HttpStatus`].
    ///
    /// Implementations that do not support memories inherit a default that returns
    /// [`ClientError::Unsupported`]; the built-in native and wasm clients override it.
    async fn list_memories(&self, query: &MemoryQuery) -> Result<MemoryListResponse, ClientError> {
        let _ = query;
        Err(ClientError::Unsupported(
            "memory listing is not supported by this client implementation".to_owned(),
        ))
    }

    /// Read one memory: `GET /v1/memories/{id}`.
    ///
    /// The id is one opaque path segment and is percent-encoded. An unknown id or an entry
    /// belonging to another user / tenant returns HTTP 404 (mapped to
    /// [`ClientError::HttpStatus`]); a 401 drops the stored token.
    ///
    /// Implementations that do not support memories inherit a default that returns
    /// [`ClientError::Unsupported`]; the built-in native and wasm clients override it.
    async fn get_memory(&self, id: &str) -> Result<MemoryItem, ClientError> {
        let _ = id;
        Err(ClientError::Unsupported(
            "memory reads are not supported by this client implementation".to_owned(),
        ))
    }

    /// Create a manual memory entry: `POST /v1/memories`.
    ///
    /// The body carries `content`, `kind`, `scope`, optional `sessionId`, and `tags`; `source`
    /// is never sent (the gateway stores `manual`). The gateway trims content and validates
    /// size, tags, scope / session ownership and per-user quotas, rejecting invalid input with
    /// HTTP 400. The returned item reflects the stored record.
    ///
    /// Implementations that do not support memories inherit a default that returns
    /// [`ClientError::Unsupported`]; the built-in native and wasm clients override it.
    async fn create_memory(
        &self,
        request: &MemoryCreateRequest,
    ) -> Result<MemoryItem, ClientError> {
        let _ = request;
        Err(ClientError::Unsupported(
            "memory creation is not supported by this client implementation".to_owned(),
        ))
    }

    /// Update a memory's content, kind, and/or tags: `PATCH /v1/memories/{id}`.
    ///
    /// At least one field must be present; `scope`, `session_id` and `source` cannot be changed
    /// through this API. The id is percent-encoded as one path segment. Invalid input returns
    /// HTTP 400, an unknown / foreign id returns HTTP 404, and a 401 drops the stored token.
    ///
    /// Implementations that do not support memories inherit a default that returns
    /// [`ClientError::Unsupported`]; the built-in native and wasm clients override it.
    async fn update_memory(
        &self,
        id: &str,
        request: &MemoryUpdateRequest,
    ) -> Result<MemoryItem, ClientError> {
        let _ = (id, request);
        Err(ClientError::Unsupported(
            "memory updates are not supported by this client implementation".to_owned(),
        ))
    }

    /// Delete one memory: `DELETE /v1/memories/{id}`.
    ///
    /// The id is percent-encoded as one path segment. An unknown / foreign id returns HTTP 404;
    /// a 401 drops the stored token.
    ///
    /// Implementations that do not support memories inherit a default that returns
    /// [`ClientError::Unsupported`]; the built-in native and wasm clients override it.
    async fn delete_memory(&self, id: &str) -> Result<(), ClientError> {
        let _ = id;
        Err(ClientError::Unsupported(
            "memory deletion is not supported by this client implementation".to_owned(),
        ))
    }

    /// Delete the signed-in user's memories matching a filter:
    /// `POST /v1/memories/purge` with `{"confirm":true,...}`.
    ///
    /// The client always sends the explicit `confirm: true` flag; the gateway rejects requests
    /// without it. `MemoryPurgeRequest::all()` purges every entry of the user + tenant. The
    /// return value is the real number of deleted rows. Only the current user + tenant is
    /// affected; a 401 drops the stored token.
    ///
    /// Implementations that do not support memories inherit a default that returns
    /// [`ClientError::Unsupported`]; the built-in native and wasm clients override it.
    async fn purge_memories(&self, request: &MemoryPurgeRequest) -> Result<u64, ClientError> {
        let _ = request;
        Err(ClientError::Unsupported(
            "memory purging is not supported by this client implementation".to_owned(),
        ))
    }

    /// List the signed-in user's skills: `GET /v1/skills?limit=&offset=[&q=][&enabled=]`.
    ///
    /// The gateway scopes results to the authenticated user and tenant and enforces
    /// `1 <= limit <= 100`. `q` is a real keyword filter (whitespace-separated terms, all
    /// present in name / description / instructions, ASCII case-insensitive `LIKE`), never
    /// semantic search. Invalid pagination or filters surface as HTTP 400; a 401 drops the
    /// stored token and returns [`ClientError::Unauthenticated`].
    ///
    /// Implementations that do not support skills inherit a default that returns
    /// [`ClientError::Unsupported`]; the built-in native and wasm clients override it.
    async fn list_skills(&self, query: &SkillQuery) -> Result<SkillPage, ClientError> {
        let _ = query;
        Err(ClientError::Unsupported(
            "skill listing is not supported by this client implementation".to_owned(),
        ))
    }

    /// Create a personal skill: `POST /v1/skills` with `{name, description?, instructions, tags?}`.
    ///
    /// New skills always start disabled. The gateway validates the limits and rejects
    /// duplicates in the same user + tenant with HTTP 409; malformed input is HTTP 400.
    /// Neither replaces an existing skill. A 401 drops the stored token.
    ///
    /// Implementations that do not support skills inherit a default that returns
    /// [`ClientError::Unsupported`]; the built-in native and wasm clients override it.
    async fn create_skill(&self, request: &CreateSkillRequest) -> Result<Skill, ClientError> {
        let _ = request;
        Err(ClientError::Unsupported(
            "skill creation is not supported by this client implementation".to_owned(),
        ))
    }

    /// Read one skill: `GET /v1/skills/{id}`.
    ///
    /// The id is treated as one opaque path segment and percent-encoded. An unknown id or
    /// one belonging to another user / tenant returns HTTP 404 (mapped to
    /// [`ClientError::HttpStatus`] while keeping the token). A 401 drops the token.
    ///
    /// Implementations that do not support skills inherit a default that returns
    /// [`ClientError::Unsupported`]; the built-in native and wasm clients override it.
    async fn get_skill(&self, id: &str) -> Result<Skill, ClientError> {
        let _ = id;
        Err(ClientError::Unsupported(
            "skill reads are not supported by this client implementation".to_owned(),
        ))
    }

    /// Partially update a skill: `PATCH /v1/skills/{id}`.
    ///
    /// `None` fields are omitted and stay unchanged. The body must contain either content
    /// fields or a lone `enabled` flag; empty updates and mixed bodies are rejected locally
    /// as [`ClientError::Config`] (the gateway also answers 400). The gateway re-validates
    /// all limits, returns HTTP 409 for a duplicate name and HTTP 404 for an unknown /
    /// cross-user id. The updated record returned by the gateway is parsed and validated.
    ///
    /// Implementations that do not support skills inherit a default that returns
    /// [`ClientError::Unsupported`]; the built-in native and wasm clients override it.
    async fn update_skill(
        &self,
        id: &str,
        request: &UpdateSkillRequest,
    ) -> Result<Skill, ClientError> {
        let _ = (id, request);
        Err(ClientError::Unsupported(
            "skill updates are not supported by this client implementation".to_owned(),
        ))
    }

    /// Enable or disable a skill: `PATCH /v1/skills/{id}` with `{"enabled":bool}`.
    ///
    /// A convenience wrapper around [`ChironClient::update_skill`]. Enabling beyond the
    /// per-user limit returns HTTP 409 and leaves the skill unchanged; re-applying the same
    /// state is idempotent. Unknown / cross-user ids return HTTP 404. A 401 drops the token.
    ///
    /// Implementations that do not support skills inherit a default that returns
    /// [`ClientError::Unsupported`]; the built-in native and wasm clients override it.
    async fn set_skill_enabled(&self, id: &str, enabled: bool) -> Result<Skill, ClientError> {
        let _ = (id, enabled);
        Err(ClientError::Unsupported(
            "skill toggling is not supported by this client implementation".to_owned(),
        ))
    }

    /// Delete a skill: `DELETE /v1/skills/{id}`.
    ///
    /// Any 2xx response is accepted; the gateway normally answers 204. An unknown /
    /// cross-user id returns HTTP 404. A 401 drops the stored token.
    ///
    /// Implementations that do not support skills inherit a default that returns
    /// [`ClientError::Unsupported`]; the built-in native and wasm clients override it.
    async fn delete_skill(&self, id: &str) -> Result<(), ClientError> {
        let _ = id;
        Err(ClientError::Unsupported(
            "skill deletion is not supported by this client implementation".to_owned(),
        ))
    }

    /// List the signed-in user's agent profiles: `GET /v1/agents`.
    ///
    /// `limit` must be within `1..=100` and `offset` non-negative; invalid pagination surfaces
    /// as HTTP 400. `search` is a real **keyword** filter over names and descriptions, and
    /// `enabled` restricts the result to enabled or disabled profiles. A 401 drops the stored
    /// token and returns [`ClientError::Unauthenticated`]; other gateway failures keep the
    /// token and map to [`ClientError::HttpStatus`].
    ///
    /// Implementations that do not support agents inherit a default that returns
    /// [`ClientError::Unsupported`]; the built-in native and wasm clients override it.
    async fn list_agents(&self, query: &AgentQuery) -> Result<AgentPage, ClientError> {
        let _ = query;
        Err(ClientError::Unsupported(
            "agent listing is not supported by this client implementation".to_owned(),
        ))
    }

    /// Create an agent profile: `POST /v1/agents`.
    ///
    /// The gateway validates all limits, rejects duplicate names in the same user + tenant with
    /// HTTP 409 and malformed input with HTTP 400. The returned record reflects the stored
    /// profile. A 401 drops the stored token.
    ///
    /// Implementations that do not support agents inherit a default that returns
    /// [`ClientError::Unsupported`]; the built-in native and wasm clients override it.
    async fn create_agent(
        &self,
        request: &CreateAgentRequest,
    ) -> Result<AgentProfile, ClientError> {
        let _ = request;
        Err(ClientError::Unsupported(
            "agent creation is not supported by this client implementation".to_owned(),
        ))
    }

    /// Read one agent profile: `GET /v1/agents/{id}`.
    ///
    /// An unknown id or one belonging to another user / tenant returns HTTP 404, mapped to
    /// [`ClientError::HttpStatus`] while keeping the token. A 401 drops the token.
    ///
    /// Implementations that do not support agents inherit a default that returns
    /// [`ClientError::Unsupported`]; the built-in native and wasm clients override it.
    async fn get_agent(&self, id: &str) -> Result<AgentProfile, ClientError> {
        let _ = id;
        Err(ClientError::Unsupported(
            "agent reads are not supported by this client implementation".to_owned(),
        ))
    }

    /// Partially update an agent profile: `PATCH /v1/agents/{id}`.
    ///
    /// `None` fields are omitted and stay unchanged. Empty updates and unsupported visibility
    /// values are rejected locally as [`ClientError::Config`]; the gateway also answers 400.
    /// The gateway re-validates all limits, returns HTTP 409 for a duplicate name and HTTP 404
    /// for an unknown / cross-user id. A 401 drops the stored token.
    ///
    /// Implementations that do not support agents inherit a default that returns
    /// [`ClientError::Unsupported`]; the built-in native and wasm clients override it.
    async fn update_agent(
        &self,
        id: &str,
        request: &UpdateAgentRequest,
    ) -> Result<AgentProfile, ClientError> {
        let _ = (id, request);
        Err(ClientError::Unsupported(
            "agent updates are not supported by this client implementation".to_owned(),
        ))
    }

    /// Enable or disable an agent profile: `PATCH /v1/agents/{id}` with `{"enabled":bool}`.
    ///
    /// A convenience wrapper around [`ChironClient::update_agent`]. Re-applying the same state
    /// is idempotent; unknown / cross-user ids return HTTP 404. A 401 drops the stored token.
    ///
    /// Implementations that do not support agents inherit a default that returns
    /// [`ClientError::Unsupported`]; the built-in native and wasm clients override it.
    async fn set_agent_enabled(
        &self,
        id: &str,
        enabled: bool,
    ) -> Result<AgentProfile, ClientError> {
        let _ = (id, enabled);
        Err(ClientError::Unsupported(
            "agent toggling is not supported by this client implementation".to_owned(),
        ))
    }

    /// Delete an agent profile: `DELETE /v1/agents/{id}`.
    ///
    /// Any 2xx response is accepted; the gateway normally answers 204. An unknown / cross-user
    /// id returns HTTP 404. A 401 drops the stored token.
    ///
    /// Implementations that do not support agents inherit a default that returns
    /// [`ClientError::Unsupported`]; the built-in native and wasm clients override it.
    async fn delete_agent(&self, id: &str) -> Result<(), ClientError> {
        let _ = id;
        Err(ClientError::Unsupported(
            "agent deletion is not supported by this client implementation".to_owned(),
        ))
    }

    /// Run one real, synchronous agent turn with the caller's own enabled profile:
    /// `POST /v1/agents/{id}/run` with `{"message":"..."}`.
    ///
    /// The gateway creates a new session owned by the caller, appends the user message, and
    /// executes one turn whose temporary system message is the profile's `instructions`. The
    /// returned [`AgentRunResult`] carries the new session id and the real terminal turn
    /// result; a provider failure is reported inside `turn.status` (`failed`) rather than as a
    /// gateway error. Gateway-level failures stay errors: 401 drops the token, 400/403/404/409
    /// (`agent_disabled`)/413/500/503 map to [`ClientError::HttpStatus`].
    ///
    /// This is also a blocking turn request and uses the configured turn timeout (330 seconds
    /// by default), not the finite-request timeout. Messages over the shared 48 KiB limit are
    /// rejected locally as [`ClientError::Config`] before the request is sent.
    ///
    /// This is one-shot: the profile is not bound to the new session, so later Chat turns in
    /// that session do not receive the profile's instructions. There is no asynchronous run,
    /// cancellation, or run-history endpoint.
    ///
    /// Implementations that do not support agents inherit a default that returns
    /// [`ClientError::Unsupported`]; the built-in native and wasm clients override it.
    async fn run_agent(&self, id: &str, message: &str) -> Result<AgentRunResult, ClientError> {
        let _ = (id, message);
        Err(ClientError::Unsupported(
            "agent runs are not supported by this client implementation".to_owned(),
        ))
    }

    /// List the signed-in user's media metadata: `GET /v1/media?limit=&offset=&media_type=`.
    ///
    /// Only safe metadata is returned (no server storage key, paths, or inline bytes). A 401
    /// drops the stored token and returns [`ClientError::Unauthenticated`]; other gateway
    /// failures keep the token and map to [`ClientError::HttpStatus`] (404/403/400/413/500 are
    /// preserved as their HTTP status). Malformed responses are [`ClientError::InvalidResponse`].
    ///
    /// Implementations that do not support media inherit a default that returns
    /// [`ClientError::Unsupported`]; the built-in native and wasm clients override it.
    async fn list_media(&self, query: &MediaQuery) -> Result<MediaPage, ClientError> {
        let _ = query;
        Err(ClientError::Unsupported(
            "media listing is not supported by this client implementation".to_owned(),
        ))
    }

    /// Read one media metadata record: `GET /v1/media/{id}`.
    ///
    /// An unknown id or one belonging to another user / tenant returns HTTP 404, mapped to
    /// [`ClientError::HttpStatus`] while keeping the token. A 401 drops the token.
    ///
    /// Implementations that do not support media inherit a default that returns
    /// [`ClientError::Unsupported`]; the built-in native and wasm clients override it.
    async fn get_media(&self, id: &str) -> Result<MediaAsset, ClientError> {
        let _ = id;
        Err(ClientError::Unsupported(
            "media reads are not supported by this client implementation".to_owned(),
        ))
    }

    /// Read one media asset's real content: `GET /v1/media/{id}/content`.
    ///
    /// The wire format is JSON with `dataBase64`; the client strictly decodes it into
    /// [`MediaContent::data`] and checks that the decoded length equals `size`. The client
    /// does not verify `sha256` itself; the gateway / store do that before answering.
    /// Missing or cross-user ids return 404 as [`ClientError::HttpStatus`]; a 401 drops the
    /// token; a corrupted / missing server file maps to 500.
    ///
    /// Implementations that do not support media inherit a default that returns
    /// [`ClientError::Unsupported`]; the built-in native and wasm clients override it.
    async fn get_media_content(&self, id: &str) -> Result<MediaContent, ClientError> {
        let _ = id;
        Err(ClientError::Unsupported(
            "media content reads are not supported by this client implementation".to_owned(),
        ))
    }

    /// Upload one media asset: `POST /v1/media` with `{filename, mediaType, dataBase64}`.
    ///
    /// [`UploadMediaRequest::from_bytes`] base64-encodes real bytes. Invalid filenames, types
    /// outside the allow-list, non-canonical / empty / oversized base64, invalid UTF-8 for
    /// `text/plain`, and payloads over 512 KiB are rejected locally as [`ClientError::Config`]
    /// and no request is sent. The gateway re-validates magic bytes and limits, answering 400
    /// for invalid content and 413 for an over-limit request; both map to
    /// [`ClientError::HttpStatus`]. A 401 drops the stored token; the token is kept otherwise.
    ///
    /// Implementations that do not support media inherit a default that returns
    /// [`ClientError::Unsupported`]; the built-in native and wasm clients override it.
    async fn upload_media(&self, request: &UploadMediaRequest) -> Result<MediaAsset, ClientError> {
        let _ = request;
        Err(ClientError::Unsupported(
            "media uploads are not supported by this client implementation".to_owned(),
        ))
    }

    /// Delete one media asset: `DELETE /v1/media/{id}`.
    ///
    /// Any 2xx response is accepted; the gateway normally answers 204. An unknown / cross-user
    /// id returns HTTP 404. A 401 drops the stored token; the token is kept otherwise.
    ///
    /// Implementations that do not support media inherit a default that returns
    /// [`ClientError::Unsupported`]; the built-in native and wasm clients override it.
    async fn delete_media(&self, id: &str) -> Result<(), ClientError> {
        let _ = id;
        Err(ClientError::Unsupported(
            "media deletion is not supported by this client implementation".to_owned(),
        ))
    }

    /// Read a session's messages: `GET /v1/sessions/{id}/messages`.
    ///
    /// The messages are returned in the gateway's order (ascending `seq`), with RFC 3339
    /// timestamps converted to Unix milliseconds. The id is treated as one opaque path
    /// segment and percent-encoded. A 401 drops the stored token and returns
    /// [`ClientError::Unauthenticated`].
    async fn list_messages(&self, session_id: &str) -> Result<MessageListResponse, ClientError>;

    /// Append a user message: `POST /v1/sessions/{id}/messages` with `{"content":"..."}`.
    ///
    /// The gateway validates and stores the content verbatim, and the returned summary is
    /// the message record the server created. Content over the shared 48 KiB message limit
    /// is rejected locally with [`ClientError::Config`] before a request is sent; the
    /// gateway re-validates the same limit and remains the authority. The id is treated as
    /// one opaque path segment and percent-encoded. A 401 drops the stored token and returns
    /// [`ClientError::Unauthenticated`].
    async fn send_message(
        &self,
        session_id: &str,
        content: &str,
    ) -> Result<MessageSummary, ClientError>;

    /// Run one agent turn: `POST /v1/sessions/{id}/turns` with `{}`.
    ///
    /// The gateway executes the stored session transcript (model, tools, approvals) and
    /// returns the completed, failed, or cancelled turn with the assistant/tool messages it
    /// produced. This blocking request uses the configured turn timeout (by default 330
    /// seconds, covering the gateway's 300-second Agent budget plus margin), not the shorter
    /// finite-request timeout. The id is treated as one opaque path segment and
    /// percent-encoded. A 401 drops the stored token and returns
    /// [`ClientError::Unauthenticated`]; gateway failures such as 404 or 503 keep the token
    /// and map to [`ClientError::HttpStatus`].
    async fn run_turn(&self, session_id: &str) -> Result<TurnResult, ClientError>;

    /// Request cancellation of a session's running turn:
    /// `POST /v1/sessions/{id}/cancel` with `{}`.
    ///
    /// The id is treated as one opaque path segment and percent-encoded. Any 2xx response
    /// (normally 200) is accepted as "cancellation requested"; the response payload is
    /// neither interpreted nor returned. A 401 drops the stored token and returns
    /// [`ClientError::Unauthenticated`]; gateway failures such as 404 (unknown session) or
    /// 409 (no running turn) keep the token and map to [`ClientError::HttpStatus`] with the
    /// same redacted code/message as every other request.
    async fn cancel_turn(&self, session_id: &str) -> Result<(), ClientError>;

    /// Answer a pending tool approval:
    /// `POST /v1/sessions/{id}/approvals/{tool_call_id}`.
    ///
    /// `decision` must be one of `approve`, `reject`, or `edit`; any other value is rejected
    /// locally with [`ClientError::Config`] before a request is sent (the gateway validates
    /// it again). Both ids are treated as single opaque path segments and percent-encoded,
    /// so characters such as `/`, spaces, `?`, and `#` cannot change the request target.
    ///
    /// The JSON body always carries `"decision"`. `arguments` is included only when it is
    /// `Some` and is sent verbatim (including an explicit JSON `null`); `reason` is included
    /// only when it is `Some`. Any 2xx response is accepted and its payload is neither
    /// interpreted nor returned. A 401 drops the stored token and returns
    /// [`ClientError::Unauthenticated`]; gateway failures such as 400 (invalid decision or
    /// arguments), 404 (unknown session or tool call), or 409 (approval no longer pending)
    /// keep the token and map to [`ClientError::HttpStatus`] with the same redacted
    /// code/message as every other request.
    async fn respond_approval(
        &self,
        session_id: &str,
        tool_call_id: &str,
        decision: &str,
        arguments: Option<serde_json::Value>,
        reason: Option<&str>,
    ) -> Result<(), ClientError>;

    /// Open the gateway event stream: `GET /v1/events` (`text/event-stream`).
    ///
    /// When a token is held it is sent as `Authorization: Bearer` (the gateway is adding
    /// `chat:read` protection to this endpoint). The call resolves once the response headers
    /// have arrived; HTTP and connection errors are returned directly. A clean server-side
    /// EOF, a transient transport/read failure, or an idle timeout reconnects with bounded
    /// exponential backoff and jitter, sending `Last-Event-ID` when an event id was seen. A
    /// valid server `retry:` field overrides the base delay within the client's bounds;
    /// `ClientTransportPolicy::sse_idle_timeout` bounds the time between any bytes, including
    /// comments/heartbeats. Authentication and protocol/size errors are terminal; exhausted
    /// reconnect attempts yield the last error once and end the stream. A 401 while
    /// connecting or reconnecting drops the token and yields
    /// [`ClientError::Unauthenticated`]. Dropping the stream closes the connection (on
    /// wasm32 it aborts the active fetch).
    async fn subscribe_events(&self) -> Result<EventStream, ClientError>;

    /// Open the gateway event stream scoped to one session:
    /// `GET /v1/events?session_id=<percent-encoded>` (`text/event-stream`).
    ///
    /// The session id is sent as a single query value using form-url encoding, never as a
    /// path segment or raw query text, so characters such as `/`, `?`, `&`, and `#` cannot
    /// change the request target. Transport, authentication, SSE parsing, clean-EOF
    /// reconnection, and `Last-Event-ID` behavior are identical to
    /// [`subscribe_events`](Self::subscribe_events), except that reconnects keep the same
    /// `session_id` query value. A 401 while connecting or reconnecting drops the token and
    /// yields [`ClientError::Unauthenticated`]. Dropping the stream closes the connection.
    ///
    /// The gateway filters session-scoped bus events to this session while still delivering
    /// tenant- and user-level events visible to the authenticated user. Each event's `data`
    /// is a complete `RunEvent` JSON payload (for example
    /// `{"id":"turn_1:1","seq":1,"type":"text","data":{"content":"delta"}}`).
    async fn subscribe_events_for_session(
        &self,
        session_id: &str,
    ) -> Result<EventStream, ClientError>;

    /// Read the standalone server's unauthenticated discovery document: `GET /v1/meta`.
    ///
    /// The returned [`ServerMeta`](crate::ServerMeta) is the server's truthful capability
    /// advertisement; hosts should reject a response whose [`ServerMeta::compatibility_error`]
    /// is set instead of guessing support from a successful HTTP status. Implementations that
    /// do not speak this endpoint inherit [`ClientError::Unsupported`].
    async fn server_meta(&self) -> Result<crate::ServerMeta, ClientError> {
        Err(ClientError::Unsupported(
            "server metadata is not supported by this client implementation".to_owned(),
        ))
    }

    /// Whether this client currently holds a session token.
    ///
    /// This is a local check only; it does not prove that the token is still valid on the
    /// gateway.
    fn is_authenticated(&self) -> bool;

    /// List users in the signed-in admin's tenant: `GET /v1/admin/users?limit=&offset=&q=`.
    ///
    /// The gateway requires an owner / admin role (`users:manage`). Unauthenticated calls
    /// return [`ClientError::Unauthenticated`] after dropping the stored token; a member /
    /// readonly caller gets [`ClientError::HttpStatus`] with `status = 403`. The response is
    /// the gateway's safe projection and never contains password hashes or tokens.
    ///
    /// Implementations that do not support admin APIs inherit a default that returns
    /// [`ClientError::Unsupported`]; the built-in native and wasm clients override it.
    async fn list_admin_users(
        &self,
        query: &crate::admin::AdminUserQuery,
    ) -> Result<crate::admin::AdminUserPage, ClientError> {
        let _ = query;
        Err(ClientError::Unsupported(
            "admin user listing is not supported by this client implementation".to_owned(),
        ))
    }

    /// Change a user's role: `PATCH /v1/admin/users/{id}` with `{"role":"..."}`.
    ///
    /// The gateway enforces owner / admin RBAC and the last-owner, self-change, and
    /// admin-scope rules. Errors are preserved as real statuses: 400 invalid role, 403
    /// forbidden, 404 unknown or cross-tenant user, 409 last owner, 500 storage failure.
    /// A 401 drops the stored token and returns [`ClientError::Unauthenticated`]. Success
    /// returns the updated safe user projection; every success is audited by the gateway.
    ///
    /// Implementations that do not support admin APIs inherit a default that returns
    /// [`ClientError::Unsupported`]; the built-in native and wasm clients override it.
    async fn change_admin_user_role(
        &self,
        user_id: &str,
        role: &str,
    ) -> Result<crate::admin::AdminUser, ClientError> {
        let _ = (user_id, role);
        Err(ClientError::Unsupported(
            "admin user role changes are not supported by this client implementation".to_owned(),
        ))
    }

    /// List audit events for the signed-in admin's tenant: `GET /v1/admin/audit`.
    ///
    /// The gateway requires an owner / admin role (`audit:read`). Unauthenticated calls
    /// return [`ClientError::Unauthenticated`] after dropping the stored token; a member /
    /// readonly caller gets [`ClientError::HttpStatus`] with `status = 403`. Event details
    /// are already redacted and contain no password hash, token, or secret.
    ///
    /// Implementations that do not support admin APIs inherit a default that returns
    /// [`ClientError::Unsupported`]; the built-in native and wasm clients override it.
    async fn list_admin_audit(
        &self,
        query: &crate::admin::AuditQuery,
    ) -> Result<crate::admin::AuditPage, ClientError> {
        let _ = query;
        Err(ClientError::Unsupported(
            "admin audit listing is not supported by this client implementation".to_owned(),
        ))
    }

    /// Read all typed runtime settings: `GET /v1/admin/settings`.
    ///
    /// The gateway owns the key whitelist and returns each key's effective, stored, default,
    /// source, restart, pending, and revision fields. It requires `admin:read` (owner/admin);
    /// a 401 drops the stored token and returns [`ClientError::Unauthenticated`], while a 403
    /// stays [`ClientError::HttpStatus`]. Implementations that do not support this endpoint
    /// inherit [`ClientError::Unsupported`].
    async fn get_runtime_settings(&self) -> Result<RuntimeSettingsView, ClientError> {
        Err(ClientError::Unsupported(
            "runtime settings reads are not supported by this client implementation".to_owned(),
        ))
    }

    /// Update one typed runtime setting: `PUT /v1/admin/settings/{key}` with
    /// `{"value": ..., "expectedRevision": ...}`.
    ///
    /// The gateway validates the key and typed value (400), enforces compare-and-swap against
    /// `expected_revision` (409), and requires `admin:write` (403). A 401 drops the stored
    /// token and returns [`ClientError::Unauthenticated`]; other HTTP failures preserve the
    /// token and surface as [`ClientError::HttpStatus`] with their real status. The returned
    /// view is the gateway's post-update state. Implementations that do not support this
    /// endpoint inherit [`ClientError::Unsupported`].
    async fn update_runtime_setting(
        &self,
        key: &str,
        value: serde_json::Value,
        expected_revision: u64,
    ) -> Result<RuntimeSettingView, ClientError> {
        let _ = (key, value, expected_revision);
        Err(ClientError::Unsupported(
            "runtime setting updates are not supported by this client implementation".to_owned(),
        ))
    }
}

/// Convenience wrapper around [`ChironClient::subscribe_events_for_session`].
///
/// The returned stream has the same handshake, reconnect, `Last-Event-ID`, 401, and drop
/// semantics as the trait method.
pub async fn subscribe_events_for_session(
    client: &dyn ChironClient,
    session_id: &str,
) -> Result<EventStream, ClientError> {
    client.subscribe_events_for_session(session_id).await
}
