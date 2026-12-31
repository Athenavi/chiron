//! Transport-agnostic client trait and event stream alias.

use std::fmt;
use std::pin::Pin;

use chiron_contract::{AuthUser, CreateSessionRequest, SessionListResponse, SessionSummary};
use futures_core::Stream;
use serde::{Deserialize, Serialize};

use crate::agents::{
    AgentPage, AgentProfile, AgentQuery, AgentRunResult, CreateAgentRequest, UpdateAgentRequest,
};
use crate::attachments::{Attachment, AttachmentList, MessageAttachment, UploadAttachmentRequest};
use crate::error::ClientError;
use crate::knowledge::{
    CreateKnowledgeBaseRequest, CreateKnowledgeDocumentRequest, KnowledgeBase, KnowledgeBasePage,
    KnowledgeChunkPage, KnowledgeChunkSearchPage, KnowledgeChunkSearchQuery, KnowledgeDocument,
    KnowledgeDocumentPage, KnowledgeIngestJob, KnowledgeSearchPage, KnowledgeSearchQuery,
    UpdateKnowledgeDocumentRequest,
};
use crate::market::{MarketPage, MarketQuery};
use crate::mcp_plugins::{
    McpServer, McpServerInput, McpServerList, McpServerStatus, McpServerTools,
};
use crate::media::{MediaAsset, MediaContent, MediaPage, MediaQuery, UploadMediaRequest};
use crate::media_library::{
    MediaCopyConflict, MediaFolder, MediaFolderDeleted, MediaFolderUpdate, MediaProperties,
    MediaShare, MediaShareCreated, MediaTag, MediaTagMode,
};
use crate::memory::{
    MemoryCreateRequest, MemoryItem, MemoryListResponse, MemoryPurgeRequest, MemoryQuery,
    MemoryUpdateRequest,
};
use crate::plugins::PluginsInfo;
use crate::runtime_settings::{RuntimeSettingView, RuntimeSettingsView};
use crate::skills::{CreateSkillRequest, Skill, SkillPage, SkillQuery, UpdateSkillRequest};
use crate::sse::SseEvent;
use crate::workspace::{
    WorkspaceDeletion, WorkspaceEntry, WorkspaceFile, WorkspaceGitDiff, WorkspaceGitStatus,
    WorkspaceRename, WorkspaceSearchQuery, WorkspaceSearchResults, WorkspaceTree,
};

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
    /// Attachment metadata of this message. The gateway only exposes metadata for user
    /// messages; other roles never carry attachments. Empty for messages without attachments,
    /// and omitted from serialized output in that case so the legacy wire shape is unchanged.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<MessageAttachment>,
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

    /// Password login with an explicit second factor: `POST /v1/auth/session` with the same
    /// identifier/password fields plus `code` (a 6-digit TOTP or a one-time recovery code).
    ///
    /// Accounts without 2FA can keep using [`login`](Self::login); sending a code to such an
    /// account is harmless because the gateway ignores it. On success the issued token
    /// replaces any previous token. A wrong password stays [`ClientError::Unauthenticated`],
    /// while a rejected second factor (wrong, expired, or replayed) is
    /// [`ClientError::HttpStatus`] with status 401 and the stable code
    /// [`TWO_FACTOR_INVALID_CODE`](crate::TWO_FACTOR_INVALID_CODE) or
    /// [`TWO_FACTOR_REPLAYED_CODE`](crate::TWO_FACTOR_REPLAYED_CODE). A 503
    /// `two_factor_key_unavailable` response is surfaced with its real status. No failure
    /// clears a token that is already held: login requests never send a bearer token.
    /// Implementations that do not support a second factor inherit
    /// [`ClientError::Unsupported`].
    async fn login_with_second_factor(
        &self,
        identifier: &str,
        password: &str,
        code: &str,
    ) -> Result<AuthUser, ClientError> {
        let _ = (identifier, password, code);
        Err(ClientError::Unsupported(
            "second-factor login is not supported by this client implementation".to_owned(),
        ))
    }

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

    /// Read the signed-in user's two-factor state: `GET /v1/auth/two-factor`.
    ///
    /// The target user comes only from the stored bearer token; the response contains no
    /// secret material. Login 2FA challenges (401 `two_factor_required`) do **not** affect
    /// [`login`](Self::login), which returns the challenge as a structured
    /// [`ClientError::HttpStatus`] with status 401 and that code. A 401 from this
    /// authenticated endpoint drops the stored token and returns
    /// [`ClientError::Unauthenticated`]; a valid API key is refused by the gateway with 403
    /// and keeps the token. Every response field is required, and a malformed payload is
    /// [`ClientError::InvalidResponse`], never a fabricated "disabled" state.
    ///
    /// Implementations that do not support 2FA inherit [`ClientError::Unsupported`];
    /// the built-in native and wasm clients override it.
    async fn two_factor_status(&self) -> Result<crate::TwoFactorStatus, ClientError> {
        Err(ClientError::Unsupported(
            "two-factor status is not supported by this client implementation".to_owned(),
        ))
    }

    /// Start enabling 2FA: `POST /v1/auth/two-factor/setup`, returning the pending secret
    /// and `otpauth://` URI to enroll an authenticator. This does not enable 2FA; the
    /// account stays unprotected until [`enable_two_factor`](Self::enable_two_factor)
    /// succeeds. Callers should show the secret only to the signed-in user and should not
    /// copy it automatically.
    ///
    /// A 409 means the account is already enabled or local passwordless bootstrap is active
    /// (`local_bootstrap_two_factor_forbidden`); 503 `two_factor_key_unavailable` means the
    /// deployment cannot encrypt a new secret. A 401 drops the stored token. Malformed
    /// responses are [`ClientError::InvalidResponse`].
    async fn setup_two_factor(&self) -> Result<crate::TwoFactorSetup, ClientError> {
        Err(ClientError::Unsupported(
            "two-factor setup is not supported by this client implementation".to_owned(),
        ))
    }

    /// Enable 2FA: `POST /v1/auth/two-factor/enable` with a 6-digit TOTP for the pending
    /// setup. A code that is not exactly six ASCII digits fails locally with
    /// [`ClientError::Config`] and sends no request.
    ///
    /// Success returns the new one-time plaintext recovery codes. They are returned by the
    /// gateway only in this response; callers must display them once and must not cache,
    /// persist, or log them. The gateway answers 400 `two_factor_invalid` for a wrong or
    /// expired code, 409 for an already-enabled account or missing pending setup, 409 with
    /// `local_bootstrap_two_factor_forbidden` when passwordless local bootstrap is active,
    /// and 503 when the key is unavailable. A 401 drops the stored token.
    async fn enable_two_factor(
        &self,
        code: &str,
    ) -> Result<crate::TwoFactorRecoveryCodes, ClientError> {
        let _ = code;
        Err(ClientError::Unsupported(
            "enabling two-factor authentication is not supported by this client implementation"
                .to_owned(),
        ))
    }

    /// Disable 2FA: `POST /v1/auth/two-factor/disable`, clearing the secret, TOTP step, and
    /// recovery codes. The account keeps its current session.
    ///
    /// Accounts with a password must include the current password in `password`; omission
    /// or a wrong value is 400 `invalid_current_password` and changes nothing. Passwordless
    /// accounts pass `None` (the gateway skips re-authentication for them). The gateway
    /// returns the disabled status; a 401 drops the stored token and other failures keep
    /// it with their real status and redacted message. Disabling does not require the TOTP
    /// key to be decryptable, so it remains available during a key outage.
    async fn disable_two_factor(
        &self,
        password: Option<&str>,
    ) -> Result<crate::TwoFactorStatus, ClientError> {
        let _ = password;
        Err(ClientError::Unsupported(
            "disabling two-factor authentication is not supported by this client implementation"
                .to_owned(),
        ))
    }

    /// Regenerate recovery codes: `POST /v1/auth/two-factor/recovery-codes/regenerate`.
    ///
    /// The same password re-authentication rule as [`disable_two_factor`](Self::disable_two_factor)
    /// applies. Success invalidates every old recovery code immediately and returns the new
    /// one-time plaintext list, which callers must show once and not retain. A 409
    /// `two_factor_not_enabled` means there is nothing to regenerate; a 401 drops the stored
    /// token; other failures keep it with their real status and redacted message.
    async fn regenerate_two_factor_recovery_codes(
        &self,
        password: Option<&str>,
    ) -> Result<crate::TwoFactorRecoveryCodes, ClientError> {
        let _ = password;
        Err(ClientError::Unsupported(
            "regenerating two-factor recovery codes is not supported by this client implementation"
                .to_owned(),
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
    /// There is no install/uninstall or OAuth operation here. MCP server management is a
    /// separate admin API (`/v1/plugins/mcp`, see [`ChironClient::list_mcp_servers`] and
    /// friends); this inventory only reports the `use_mcp` proxy tool when it is registered.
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
    /// without an agent service it answers 503 as well. There is no bulk or install operation;
    /// MCP server management is the separate admin `/v1/plugins/mcp` API. Tool names are
    /// treated as one opaque path segment, so `use_mcp` and `mcp:<server>/<tool>` preference
    /// keys are percent-encoded and routed unchanged.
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

    /// List the tenant's real MCP server configurations: `GET /v1/plugins/mcp`.
    ///
    /// Admin only: the gateway requires an interactive session with `admin:write`; an API key
    /// or insufficient role is HTTP 403, which keeps the token. A 401 drops the stored token
    /// and returns [`ClientError::Unauthenticated`]. Other failures map to
    /// [`ClientError::HttpStatus`] (503 `mcp_store_unavailable` when the gateway has no MCP
    /// store injected). Unknown/missing response fields or duplicate server ids map to
    /// [`ClientError::InvalidResponse`]. `env` contains environment variable names only;
    /// values are never returned by the gateway.
    ///
    /// Implementations that do not support this endpoint inherit a default that returns
    /// [`ClientError::Unsupported`]; the built-in native and wasm clients override it.
    async fn list_mcp_servers(&self) -> Result<McpServerList, ClientError> {
        Err(ClientError::Unsupported(
            "MCP server management is not supported by this client implementation".to_owned(),
        ))
    }

    /// Create one MCP server configuration: `POST /v1/plugins/mcp`.
    ///
    /// [`McpServerInput::id`] is required (a missing id is rejected locally with
    /// [`ClientError::Config`] without sending a request). The gateway answers 201 with the
    /// stored view, 400 for invalid configuration (for example a relative `program`, a script
    /// extension, malformed env/tool names, out-of-range limits, or an env name that does not
    /// exist in the gateway process), 409 for a duplicate id or the per-tenant limit, 403 for
    /// non-admin / API-key callers and 503 without a store. The gateway stores the approval
    /// policy as `require_for_all`; `env` must list variable names, never values.
    async fn create_mcp_server(&self, input: &McpServerInput) -> Result<McpServer, ClientError> {
        let _ = input;
        Err(ClientError::Unsupported(
            "MCP server management is not supported by this client implementation".to_owned(),
        ))
    }

    /// Read one MCP server configuration: `GET /v1/plugins/mcp/{id}`.
    ///
    /// A missing server (or one owned by another tenant) answers 404 `not_found`.
    async fn get_mcp_server(&self, id: &str) -> Result<McpServer, ClientError> {
        let _ = id;
        Err(ClientError::Unsupported(
            "MCP server management is not supported by this client implementation".to_owned(),
        ))
    }

    /// Replace one MCP server configuration: `PUT /v1/plugins/mcp/{id}`.
    ///
    /// The body is a full replacement. When [`McpServerInput::id`] is present it must equal
    /// `id` (a mismatch is rejected locally with [`ClientError::Config`] and sends nothing);
    /// when equal it is omitted from the wire body. Errors follow
    /// [`ChironClient::create_mcp_server`]; an unknown `id` answers 404.
    async fn update_mcp_server(
        &self,
        id: &str,
        input: &McpServerInput,
    ) -> Result<McpServer, ClientError> {
        let _ = (id, input);
        Err(ClientError::Unsupported(
            "MCP server management is not supported by this client implementation".to_owned(),
        ))
    }

    /// Delete one MCP server configuration: `DELETE /v1/plugins/mcp/{id}`.
    ///
    /// The gateway answers 204 (real irreversible delete, audited); an unknown `id` answers
    /// 404. A non-204 success payload is not interpreted.
    async fn delete_mcp_server(&self, id: &str) -> Result<(), ClientError> {
        let _ = id;
        Err(ClientError::Unsupported(
            "MCP server management is not supported by this client implementation".to_owned(),
        ))
    }

    /// Read the real MCP server status snapshot: `GET /v1/plugins/mcp/{id}/status`.
    ///
    /// This does **not** trigger a connection: an enabled server reports `idle` (or the
    /// engine's real last phase) and a disabled one reports `disabled`. `phase` is never
    /// guessed; unknown phase strings are preserved in `McpServerPhase::Unknown`.
    async fn get_mcp_server_status(&self, id: &str) -> Result<McpServerStatus, ClientError> {
        let _ = id;
        Err(ClientError::Unsupported(
            "MCP server management is not supported by this client implementation".to_owned(),
        ))
    }

    /// Trigger one real MCP server health check: `GET /v1/plugins/mcp/{id}/health`.
    ///
    /// The gateway launches the configured program once, runs lazy discovery, returns the
    /// real phase/error (`unavailable` plus a redacted `error` when the server cannot start
    /// or discovery fails) and shuts the child process down before answering. A failed
    /// server is still HTTP 200 with `phase = unavailable`; only auth/not-found/store
    /// failures are [`ClientError::HttpStatus`].
    async fn check_mcp_server_health(&self, id: &str) -> Result<McpServerStatus, ClientError> {
        let _ = id;
        Err(ClientError::Unsupported(
            "MCP server management is not supported by this client implementation".to_owned(),
        ))
    }

    /// Discover the real tools of one MCP server: `GET /v1/plugins/mcp/{id}/tools`.
    ///
    /// The gateway triggers real `list_capabilities`, returns the allowed/discovered tools
    /// (name, capability `mcp:<server>/<tool>`, description, JSON input schema, advisory
    /// read-only/destructive hints, and whether approval is required) together with the
    /// phase/error observed afterwards, then shuts the child process down. An unavailable
    /// server is still HTTP 200 with `phase = unavailable`, an error and an empty tool list.
    async fn list_mcp_server_tools(&self, id: &str) -> Result<McpServerTools, ClientError> {
        let _ = id;
        Err(ClientError::Unsupported(
            "MCP server management is not supported by this client implementation".to_owned(),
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

    /// Create a new UTF-8 text file in the deployment-configured workspace:
    /// `POST /v1/workspace/file?path=` with the JSON body `{"content":"..."}`.
    ///
    /// `path` is a workspace-relative path sent only as a percent-encoded query value. The
    /// gateway requires `chat:write`, never overwrites an existing entry, and requires the
    /// parent directory to exist. It rejects invalid, escaping, symlink or sensitive paths
    /// (400 `invalid_workspace_path`), missing parents (404 `not_found`), existing entries
    /// (409 `already_exists`), content over 256 KiB (413 `file_too_large`), and NUL content
    /// (415 `file_not_text`); a deployment with no configured workspace answers 503
    /// `workspace_unavailable`. A 401 drops the stored token and returns
    /// [`ClientError::Unauthenticated`]; every other failure keeps the token and maps to
    /// [`ClientError::HttpStatus`].
    ///
    /// The success payload (HTTP 201) is the newly created file re-read by the gateway; the
    /// client requires all of `path`, `content`, `bytes` and `limit`, a workspace-relative
    /// path, and `bytes == content.len()`, and otherwise returns
    /// [`ClientError::InvalidResponse`] instead of reporting a successful creation.
    ///
    /// Implementations that do not support workspace writes inherit a default that returns
    /// [`ClientError::Unsupported`]; the built-in native and wasm clients override it.
    async fn create_workspace_file(
        &self,
        path: &str,
        content: &str,
    ) -> Result<WorkspaceFile, ClientError> {
        let _ = (path, content);
        Err(ClientError::Unsupported(
            "workspace file creation is not supported by this client implementation".to_owned(),
        ))
    }

    /// Create one new directory in the deployment-configured workspace (no recursive parents):
    /// `POST /v1/workspace/directory?path=`.
    ///
    /// The gateway requires `chat:write`, never overwrites an existing entry, and requires the
    /// parent directory to exist. Errors: 400 `invalid_workspace_path`, 401, 403, 404
    /// `not_found` (missing parent), 409 `already_exists`, 503 `workspace_unavailable`. A 401
    /// drops the stored token and returns [`ClientError::Unauthenticated`]; other failures
    /// keep it and map to [`ClientError::HttpStatus`].
    ///
    /// The success payload (HTTP 201) must describe a directory with a non-empty
    /// workspace-relative path whose final segment equals `name` and no file size; malformed
    /// payloads are rejected with [`ClientError::InvalidResponse`].
    ///
    /// Implementations that do not support workspace writes inherit a default that returns
    /// [`ClientError::Unsupported`]; the built-in native and wasm clients override it.
    async fn create_workspace_directory(&self, path: &str) -> Result<WorkspaceEntry, ClientError> {
        let _ = path;
        Err(ClientError::Unsupported(
            "workspace directory creation is not supported by this client implementation"
                .to_owned(),
        ))
    }

    /// Rename or move a regular file or directory inside the deployment-configured workspace:
    /// `POST /v1/workspace/rename` with the JSON body `{"from":"...","to":"..."}`.
    ///
    /// Both paths are workspace-relative. The gateway requires `chat:write`, never overwrites
    /// an existing target, refuses symlinks/junctions, special files, sensitive paths and a
    /// directory moved into itself, and requires the target parent to exist. Errors: 400
    /// `invalid_workspace_path` (or 400 `bad_request` for a malformed body), 401, 403, 404
    /// `not_found`, 409 `already_exists`, 503 `workspace_unavailable`. A 401 drops the stored
    /// token and returns [`ClientError::Unauthenticated`]; other failures keep it and map to
    /// [`ClientError::HttpStatus`].
    ///
    /// The success payload must carry distinct workspace-relative `from`/`to` paths and a
    /// `type` of `file` or `directory`; anything else is [`ClientError::InvalidResponse`].
    ///
    /// Implementations that do not support workspace writes inherit a default that returns
    /// [`ClientError::Unsupported`]; the built-in native and wasm clients override it.
    async fn rename_workspace_entry(
        &self,
        from: &str,
        to: &str,
    ) -> Result<WorkspaceRename, ClientError> {
        let _ = (from, to);
        Err(ClientError::Unsupported(
            "workspace rename is not supported by this client implementation".to_owned(),
        ))
    }

    /// Permanently delete a regular file or an empty directory from the deployment-configured
    /// workspace: `POST /v1/workspace/delete` with the JSON body `{"path":"..."}`.
    ///
    /// This is a real permanent deletion with no recycle bin, checkpoint or undo. The gateway
    /// requires `chat:write`, refuses the workspace root, sensitive paths, symlinks/junctions
    /// and other entry types (400 `invalid_workspace_path`), and refuses non-empty directories
    /// with 409 `not_empty`. Other errors: 401, 403, 404 `not_found` (or 400 `bad_request` for
    /// a malformed body), 503 `workspace_unavailable`. A 401 drops the stored token and
    /// returns [`ClientError::Unauthenticated`]; other failures keep it and map to
    /// [`ClientError::HttpStatus`].
    ///
    /// A successful response must confirm `deleted: true` with a workspace-relative `path` and
    /// a `type` of `file` or `directory`; the client never infers success from an HTTP status
    /// or a payload that does not confirm the deletion.
    ///
    /// Implementations that do not support workspace writes inherit a default that returns
    /// [`ClientError::Unsupported`]; the built-in native and wasm clients override it.
    async fn delete_workspace_entry(&self, path: &str) -> Result<WorkspaceDeletion, ClientError> {
        let _ = path;
        Err(ClientError::Unsupported(
            "workspace deletion is not supported by this client implementation".to_owned(),
        ))
    }

    /// Search file names and UTF-8 text content inside the deployment-configured
    /// workspace: `GET /v1/workspace/search?query=&path=&depth=&limit=&case_sensitive=`.
    ///
    /// `query` is a literal substring (not a regex); the query and path are sent only as
    /// percent-encoded query values. The gateway validates the query (non-empty, at most
    /// 1024 bytes, no NUL or line breaks), the workspace-relative starting path, `depth`
    /// (`0..=16`), `limit` (`1..=200`) and the boolean case flag, rejecting bad input with
    /// HTTP 400 (`bad_request` or `invalid_workspace_path`). The returned matches carry
    /// workspace-relative paths and, for content matches, a 1-based line and clipped line
    /// text. Binary/non-UTF-8/oversized files are skipped for content, sensitive paths are
    /// skipped entirely, and symlinks/junctions are never followed. The client rejects
    /// malformed or out-of-bounds success payloads with [`ClientError::InvalidResponse`].
    ///
    /// A 401 drops the stored token and returns [`ClientError::Unauthenticated`]; 400, 403,
    /// 404, 413 (`file_too_large` when results cannot fit the size limit), 500 and 503
    /// (`workspace_unavailable`) keep the token and map to [`ClientError::HttpStatus`].
    ///
    /// Implementations that do not support workspace search inherit a default that returns
    /// [`ClientError::Unsupported`]; the built-in native and wasm clients override it.
    async fn search_workspace(
        &self,
        query: &WorkspaceSearchQuery,
    ) -> Result<WorkspaceSearchResults, ClientError> {
        let _ = query;
        Err(ClientError::Unsupported(
            "workspace search is not supported by this client implementation".to_owned(),
        ))
    }

    /// Read the deployment-configured workspace's Git branch, HEAD and changes:
    /// `GET /v1/workspace/git/status`.
    ///
    /// The gateway only reads the repository whose top level is the workspace root; it
    /// never follows an enclosing repository or accepts a `core.worktree` elsewhere. The
    /// response contains `branch`, `head`, `detached`, `clean`, workspace-relative
    /// `entries` (`status`, `path`, optional `orig_path`, `untracked`, `conflicted`) and
    /// `truncated`. The client rejects malformed or inconsistent payloads with
    /// [`ClientError::InvalidResponse`]. There is no client API to stage, commit, restore,
    /// switch branches or otherwise write to the repository.
    ///
    /// Error mapping: 409 `not_a_git_repository` when the workspace is not a Git top level;
    /// 503 `git_unavailable` when Git is missing or cannot inspect the repository; 504
    /// `git_timeout`; 413 `file_too_large` when Git output exceeds the limit; 503
    /// `workspace_unavailable` when the deployment has no configured workspace; 403 when
    /// `chat:read` is missing. All keep the token and map to [`ClientError::HttpStatus`].
    /// A 401 drops the stored token and returns [`ClientError::Unauthenticated`].
    ///
    /// Implementations that do not support Git status inherit a default that returns
    /// [`ClientError::Unsupported`]; the built-in native and wasm clients override it.
    async fn workspace_git_status(&self) -> Result<WorkspaceGitStatus, ClientError> {
        Err(ClientError::Unsupported(
            "workspace git status is not supported by this client implementation".to_owned(),
        ))
    }

    /// Read a read-only unified diff from the deployment-configured workspace repository:
    /// `GET /v1/workspace/git/diff?staged=true|false`.
    ///
    /// `staged = true` returns the diff between the index and HEAD; `staged = false`
    /// returns the diff between the working tree and the index. The gateway disables
    /// external diff/textconv programs and colors, and answers 413 (`file_too_large`)
    /// instead of returning a truncated patch when the diff is over 512 KiB. The client
    /// rejects a payload whose `bytes` does not equal the diff length, whose `bytes`
    /// exceed `limit`, or whose `limit` is outside `1..=512 KiB` with
    /// [`ClientError::InvalidResponse`].
    ///
    /// Error mapping matches [`ChironClient::workspace_git_status`]: 409, 503
    /// (`git_unavailable` or `workspace_unavailable`), 504, 413, 403 and 400 keep the
    /// token and map to [`ClientError::HttpStatus`]; a 401 drops the token and returns
    /// [`ClientError::Unauthenticated`].
    ///
    /// Implementations that do not support Git diffs inherit a default that returns
    /// [`ClientError::Unsupported`]; the built-in native and wasm clients override it.
    async fn workspace_git_diff(&self, staged: bool) -> Result<WorkspaceGitDiff, ClientError> {
        let _ = staged;
        Err(ClientError::Unsupported(
            "workspace git diff is not supported by this client implementation".to_owned(),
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

    /// Ingest, or re-ingest, one document into real text chunks:
    /// `POST /v1/knowledge/documents/{doc_id}/ingest`.
    ///
    /// With no upload fields the gateway chunks the document's current stored body. Supplying
    /// `content` replaces the document body first (atomically with the chunk replacement) and
    /// may be paired with `format` (`text`, `markdown` or `json`; omitted means keep the
    /// current format, and `json` is chunked as plain text) and `filename` (used only to
    /// reject unsupported binary extensions). PDF / Office / binary content, or an
    /// unsupported format, returns HTTP 415 `unsupported_media_type`. The endpoint runs
    /// synchronously and normally answers with the final `succeeded` job; if chunking fails
    /// it may answer HTTP 500 while still persisting a `failed` job that
    /// [`ChironClient::get_latest_ingest_job`] or [`ChironClient::get_ingest_job`] can read
    /// for retry. A 401 drops the stored token and returns [`ClientError::Unauthenticated`].
    ///
    /// Implementations that do not support knowledge inherit a default that returns
    /// [`ClientError::Unsupported`]; the built-in native and wasm clients override it.
    async fn ingest_document(
        &self,
        doc_id: &str,
        content: Option<&str>,
        format: Option<&str>,
        filename: Option<&str>,
    ) -> Result<KnowledgeIngestJob, ClientError> {
        let _ = (doc_id, content, format, filename);
        Err(ClientError::Unsupported(
            "knowledge document ingestion is not supported by this client implementation"
                .to_owned(),
        ))
    }

    /// Read the most recent ingest job for one document:
    /// `GET /v1/knowledge/documents/{doc_id}/ingest`.
    ///
    /// A document that was never ingested returns HTTP 404, mapped to
    /// [`ClientError::HttpStatus`] while keeping the token. A 401 drops the stored token and
    /// returns [`ClientError::Unauthenticated`].
    ///
    /// Implementations that do not support knowledge inherit a default that returns
    /// [`ClientError::Unsupported`]; the built-in native and wasm clients override it.
    async fn get_latest_ingest_job(&self, doc_id: &str) -> Result<KnowledgeIngestJob, ClientError> {
        let _ = doc_id;
        Err(ClientError::Unsupported(
            "knowledge ingest job reads are not supported by this client implementation".to_owned(),
        ))
    }

    /// Read one ingest job by id: `GET /v1/knowledge/ingest-jobs/{job_id}`.
    ///
    /// Unknown jobs, and jobs owned by another user / tenant, return HTTP 404. A 401 drops
    /// the stored token.
    ///
    /// Implementations that do not support knowledge inherit a default that returns
    /// [`ClientError::Unsupported`]; the built-in native and wasm clients override it.
    async fn get_ingest_job(&self, job_id: &str) -> Result<KnowledgeIngestJob, ClientError> {
        let _ = job_id;
        Err(ClientError::Unsupported(
            "knowledge ingest job reads are not supported by this client implementation".to_owned(),
        ))
    }

    /// List one page of a document's persisted chunks:
    /// `GET /v1/knowledge/documents/{doc_id}/chunks?limit=&offset=`.
    ///
    /// Chunks are ordered by `chunk_index`; a document that has never been ingested returns a
    /// successful empty page. `limit` must be within `1..=100`. A 401 drops the stored token.
    ///
    /// Implementations that do not support knowledge inherit a default that returns
    /// [`ClientError::Unsupported`]; the built-in native and wasm clients override it.
    async fn list_document_chunks(
        &self,
        doc_id: &str,
        limit: u32,
        offset: u32,
    ) -> Result<KnowledgeChunkPage, ClientError> {
        let _ = (doc_id, limit, offset);
        Err(ClientError::Unsupported(
            "knowledge chunk listing is not supported by this client implementation".to_owned(),
        ))
    }

    /// Search **ingested chunks** (not whole documents):
    /// `POST /v1/knowledge/search` with
    /// `{query, mode, kb_id?, doc_id?, limit?, offset?}`.
    ///
    /// `keyword` uses SQLite `LIKE`, `chunk` uses FTS5 when the build and query support it
    /// (otherwise `LIKE`), and `hybrid` fuses both with reciprocal-rank fusion. The response
    /// echoes the mode and the backend actually used (`like`, `fts5` or `fts5+like`); the
    /// client validates that they agree. Only ingested documents participate, and documents
    /// that have not been ingested simply produce no hits. This is **not** embedding,
    /// vector or semantic search. Blank queries, unknown modes and invalid pagination return
    /// HTTP 400; a missing `kb_id` / `doc_id` returns HTTP 404. A 401 drops the stored token.
    ///
    /// Implementations that do not support knowledge inherit a default that returns
    /// [`ClientError::Unsupported`]; the built-in native and wasm clients override it.
    async fn search_knowledge_chunks(
        &self,
        query: &KnowledgeChunkSearchQuery,
    ) -> Result<KnowledgeChunkSearchPage, ClientError> {
        let _ = query;
        Err(ClientError::Unsupported(
            "chunk-level knowledge search is not supported by this client implementation"
                .to_owned(),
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

    /// List the signed-in user's media folders: `GET /v1/media/folders`.
    ///
    /// The response `{items, total}` must be internally consistent (no duplicate ids, every
    /// folder valid). A 401 drops the stored token; other failures keep it and map to
    /// [`ClientError::HttpStatus`].
    ///
    /// Implementations that do not support media inherit a default that returns
    /// [`ClientError::Unsupported`]; the built-in native and wasm clients override it.
    async fn list_folders(&self) -> Result<Vec<MediaFolder>, ClientError> {
        Err(ClientError::Unsupported(
            "media folder listing is not supported by this client implementation".to_owned(),
        ))
    }

    /// Create a media folder: `POST /v1/media/folders` with `{name, parentId?}`.
    ///
    /// `parent_id = None` creates a folder directly under the root. Duplicate sibling names
    /// answer 409, invalid names 400, and a missing parent 404. A 401 drops the stored token.
    ///
    /// Implementations that do not support media inherit a default that returns
    /// [`ClientError::Unsupported`]; the built-in native and wasm clients override it.
    async fn create_folder(
        &self,
        name: &str,
        parent_id: Option<&str>,
    ) -> Result<MediaFolder, ClientError> {
        let _ = (name, parent_id);
        Err(ClientError::Unsupported(
            "media folder creation is not supported by this client implementation".to_owned(),
        ))
    }

    /// Rename / move a media folder: `PUT /v1/media/folders/{id}`.
    ///
    /// Omitted update fields stay unchanged; `parent_id = Some(None)` moves the folder to the
    /// root. Conflicts (duplicate sibling name, cycle) answer 409; invalid input 400.
    ///
    /// Implementations that do not support media inherit a default that returns
    /// [`ClientError::Unsupported`]; the built-in native and wasm clients override it.
    async fn update_folder(
        &self,
        id: &str,
        update: &MediaFolderUpdate,
    ) -> Result<MediaFolder, ClientError> {
        let _ = (id, update);
        Err(ClientError::Unsupported(
            "media folder updates are not supported by this client implementation".to_owned(),
        ))
    }

    /// Delete one media folder: `DELETE /v1/media/folders/{id}[?cascade=1]`.
    ///
    /// Without `cascade` a non-empty folder answers 409. With `cascade = true` the server
    /// deletes the folder, its subfolders and all contained assets, and reports the real
    /// number of deleted assets; callers must obtain explicit user confirmation first.
    ///
    /// Implementations that do not support media inherit a default that returns
    /// [`ClientError::Unsupported`]; the built-in native and wasm clients override it.
    async fn delete_folder(
        &self,
        id: &str,
        cascade: bool,
    ) -> Result<MediaFolderDeleted, ClientError> {
        let _ = (id, cascade);
        Err(ClientError::Unsupported(
            "media folder deletion is not supported by this client implementation".to_owned(),
        ))
    }

    /// List the signed-in user's tags: `GET /v1/media/tags`.
    ///
    /// Implementations that do not support media inherit a default that returns
    /// [`ClientError::Unsupported`]; the built-in native and wasm clients override it.
    async fn list_tags(&self) -> Result<Vec<MediaTag>, ClientError> {
        Err(ClientError::Unsupported(
            "media tag listing is not supported by this client implementation".to_owned(),
        ))
    }

    /// Create a tag: `POST /v1/media/tags` with `{name}` (the server normalizes the name and
    /// answers 409 for a duplicate).
    ///
    /// Implementations that do not support media inherit a default that returns
    /// [`ClientError::Unsupported`]; the built-in native and wasm clients override it.
    async fn create_tag(&self, name: &str) -> Result<MediaTag, ClientError> {
        let _ = name;
        Err(ClientError::Unsupported(
            "media tag creation is not supported by this client implementation".to_owned(),
        ))
    }

    /// Rename a tag: `PUT /v1/media/tags/{id}` with `{name}`.
    ///
    /// Implementations that do not support media inherit a default that returns
    /// [`ClientError::Unsupported`]; the built-in native and wasm clients override it.
    async fn update_tag(&self, id: &str, name: &str) -> Result<MediaTag, ClientError> {
        let _ = (id, name);
        Err(ClientError::Unsupported(
            "media tag updates are not supported by this client implementation".to_owned(),
        ))
    }

    /// Delete a tag: `DELETE /v1/media/tags/{id}` (associations are removed with it, 204).
    ///
    /// Implementations that do not support media inherit a default that returns
    /// [`ClientError::Unsupported`]; the built-in native and wasm clients override it.
    async fn delete_tag(&self, id: &str) -> Result<(), ClientError> {
        let _ = id;
        Err(ClientError::Unsupported(
            "media tag deletion is not supported by this client implementation".to_owned(),
        ))
    }

    /// Read the tags currently attached to one asset: `GET /v1/media/{id}/tags`.
    ///
    /// Implementations that do not support media inherit a default that returns
    /// [`ClientError::Unsupported`]; the built-in native and wasm clients override it.
    async fn get_media_tags(&self, id: &str) -> Result<Vec<MediaTag>, ClientError> {
        let _ = id;
        Err(ClientError::Unsupported(
            "media tag reads are not supported by this client implementation".to_owned(),
        ))
    }

    /// Set / add / remove tags on one asset: `POST /v1/media/{id}/tags` with `{tags, mode}`.
    ///
    /// Returns the asset's complete tag list after the change. Unknown names in `remove` mode
    /// are ignored; other modes create missing tags. More than 50 tags answer 400.
    ///
    /// Implementations that do not support media inherit a default that returns
    /// [`ClientError::Unsupported`]; the built-in native and wasm clients override it.
    async fn set_media_tags(
        &self,
        id: &str,
        tags: &[String],
        mode: MediaTagMode,
    ) -> Result<Vec<MediaTag>, ClientError> {
        let _ = (id, tags, mode);
        Err(ClientError::Unsupported(
            "media tag updates are not supported by this client implementation".to_owned(),
        ))
    }

    /// Read one asset's safe properties: `GET /v1/media/{id}/properties`.
    ///
    /// Returns filename, MIME / media type, size, SHA-256, folder id + display path, tags and
    /// creation time; never the storage key or a server path. Unknown / foreign ids answer 404.
    ///
    /// Implementations that do not support media inherit a default that returns
    /// [`ClientError::Unsupported`]; the built-in native and wasm clients override it.
    async fn get_media_properties(&self, id: &str) -> Result<MediaProperties, ClientError> {
        let _ = id;
        Err(ClientError::Unsupported(
            "media properties are not supported by this client implementation".to_owned(),
        ))
    }

    /// Download one asset's real content: `GET /v1/media/{id}/content?download=1`.
    ///
    /// The gateway answers JSON + canonical base64 even with `download=1` (the query only adds
    /// `Content-Disposition: attachment`); the client strictly decodes it into
    /// [`MediaContent::data`] and checks the decoded size. Missing / foreign ids answer 404; a
    /// 401 drops the stored token.
    ///
    /// Implementations that do not support media inherit a default that returns
    /// [`ClientError::Unsupported`]; the built-in native and wasm clients override it.
    async fn download_media(&self, id: &str) -> Result<MediaContent, ClientError> {
        let _ = id;
        Err(ClientError::Unsupported(
            "media downloads are not supported by this client implementation".to_owned(),
        ))
    }

    /// Move one asset: `POST /v1/media/{id}/move` with `{folderId}` (`None` = root).
    ///
    /// Returns the updated asset metadata (with its new `folderId`). A missing target folder
    /// answers 404; no asset bytes are copied.
    ///
    /// Implementations that do not support media inherit a default that returns
    /// [`ClientError::Unsupported`]; the built-in native and wasm clients override it.
    async fn move_media(
        &self,
        id: &str,
        folder_id: Option<&str>,
    ) -> Result<MediaAsset, ClientError> {
        let _ = (id, folder_id);
        Err(ClientError::Unsupported(
            "media moves are not supported by this client implementation".to_owned(),
        ))
    }

    /// Copy one asset as a new asset: `POST /v1/media/{id}/copy` with `{folderId?, conflict}`.
    ///
    /// The server copies the real bytes. `conflict = Fail` answers 409 for a same-named asset
    /// in the target folder; `Rename` produces `stem (1).ext`; `Overwrite` deletes the
    /// same-named asset in the target folder and must be explicitly confirmed by the caller.
    ///
    /// Implementations that do not support media inherit a default that returns
    /// [`ClientError::Unsupported`]; the built-in native and wasm clients override it.
    async fn copy_media(
        &self,
        id: &str,
        folder_id: Option<&str>,
        conflict: MediaCopyConflict,
    ) -> Result<MediaAsset, ClientError> {
        let _ = (id, folder_id, conflict);
        Err(ClientError::Unsupported(
            "media copies are not supported by this client implementation".to_owned(),
        ))
    }

    /// Create a read-only share: `POST /v1/media/{id}/shares` with `{ttlSeconds?}`.
    ///
    /// The returned [`MediaShareCreated`] carries the plaintext token / URL exactly once; list
    /// calls never expose them. TTL defaults to 7 days and must be within 60 seconds and 30
    /// days (the gateway answers 400 / 404 otherwise).
    ///
    /// Implementations that do not support media inherit a default that returns
    /// [`ClientError::Unsupported`]; the built-in native and wasm clients override it.
    async fn create_share(
        &self,
        id: &str,
        ttl_seconds: Option<u64>,
    ) -> Result<MediaShareCreated, ClientError> {
        let _ = (id, ttl_seconds);
        Err(ClientError::Unsupported(
            "media shares are not supported by this client implementation".to_owned(),
        ))
    }

    /// List the signed-in user's shares: `GET /v1/media/shares` (never contains tokens).
    ///
    /// Implementations that do not support media inherit a default that returns
    /// [`ClientError::Unsupported`]; the built-in native and wasm clients override it.
    async fn list_shares(&self) -> Result<Vec<MediaShare>, ClientError> {
        Err(ClientError::Unsupported(
            "media share listing is not supported by this client implementation".to_owned(),
        ))
    }

    /// Revoke a share: `DELETE /v1/media/shares/{id}` (idempotent, 204).
    ///
    /// Implementations that do not support media inherit a default that returns
    /// [`ClientError::Unsupported`]; the built-in native and wasm clients override it.
    async fn revoke_share(&self, id: &str) -> Result<(), ClientError> {
        let _ = id;
        Err(ClientError::Unsupported(
            "media share revocation is not supported by this client implementation".to_owned(),
        ))
    }

    /// Fetch a thumbnail: `GET /v1/media/{id}/thumbnail`.
    ///
    /// The current gateway answers 501 `not_implemented`; callers must show that the server
    /// does not support thumbnails instead of fabricating an image. If a future gateway returns
    /// raw image bytes, they are returned verbatim. A 401 drops the stored token; missing /
    /// foreign ids answer 404.
    ///
    /// Implementations that do not support media inherit a default that returns
    /// [`ClientError::Unsupported`]; the built-in native and wasm clients override it.
    async fn get_media_thumbnail(&self, id: &str) -> Result<Vec<u8>, ClientError> {
        let _ = id;
        Err(ClientError::Unsupported(
            "media thumbnails are not supported by this client implementation".to_owned(),
        ))
    }

    /// Upload one Chat attachment: `POST /v1/sessions/{session_id}/attachments`.
    ///
    /// The wire body is `{filename, mediaType, dataBase64}`; build it with
    /// [`UploadAttachmentRequest::from_bytes`] for real bytes or
    /// [`UploadAttachmentRequest::new`] for an already-encoded payload. Before any request is
    /// sent, the client sanitizes and bounds the filename, checks the media type against
    /// [`ATTACHMENT_ALLOWED_TYPES`](crate::ATTACHMENT_ALLOWED_TYPES), strictly decodes the
    /// base64, enforces the 512 KiB / non-empty limits and checks the real content structure
    /// (UTF-8 / JSON / image sentinels). Failures are [`ClientError::Config`] and send nothing.
    ///
    /// The session id is one opaque percent-encoded path segment. Success returns the safe
    /// metadata of the pending attachment (the gateway answers 201). A 401 drops the stored
    /// token and returns [`ClientError::Unauthenticated`]; 400 / 404 / 409 / 413 / 500 keep
    /// the token and map to [`ClientError::HttpStatus`] with a redacted code and message.
    /// Malformed success payloads are [`ClientError::InvalidResponse`].
    ///
    /// Implementations that do not support attachments inherit a default that returns
    /// [`ClientError::Unsupported`]; the built-in native and wasm clients override it.
    async fn upload_attachment(
        &self,
        session_id: &str,
        request: &UploadAttachmentRequest,
    ) -> Result<Attachment, ClientError> {
        let _ = (session_id, request);
        Err(ClientError::Unsupported(
            "attachment uploads are not supported by this client implementation".to_owned(),
        ))
    }

    /// List a session's attachment metadata: `GET /v1/sessions/{session_id}/attachments`.
    ///
    /// Only safe metadata is returned (id, session, binding message, filename, type, size,
    /// SHA-256, creation time, state); never storage keys, paths or inline bytes. Every
    /// record must belong to `session_id`; duplicates or malformed records make the whole
    /// response [`ClientError::InvalidResponse`]. A 401 drops the stored token; 404 (unknown
    /// or foreign session) keeps it and maps to [`ClientError::HttpStatus`].
    ///
    /// Implementations that do not support attachments inherit a default that returns
    /// [`ClientError::Unsupported`]; the built-in native and wasm clients override it.
    async fn list_session_attachments(
        &self,
        session_id: &str,
    ) -> Result<AttachmentList, ClientError> {
        let _ = session_id;
        Err(ClientError::Unsupported(
            "attachment listing is not supported by this client implementation".to_owned(),
        ))
    }

    /// Read one attachment's metadata:
    /// `GET /v1/sessions/{session_id}/attachments/{attachment_id}`.
    ///
    /// Both ids are opaque percent-encoded path segments. A record for another session, or a
    /// malformed record, is [`ClientError::InvalidResponse`]. A 401 drops the stored token;
    /// unknown / foreign ids answer 404 and keep the token.
    ///
    /// Implementations that do not support attachments inherit a default that returns
    /// [`ClientError::Unsupported`]; the built-in native and wasm clients override it.
    async fn get_attachment(
        &self,
        session_id: &str,
        attachment_id: &str,
    ) -> Result<Attachment, ClientError> {
        let _ = (session_id, attachment_id);
        Err(ClientError::Unsupported(
            "attachment metadata reads are not supported by this client implementation".to_owned(),
        ))
    }

    /// Download one attachment's real content bytes:
    /// `GET /v1/sessions/{session_id}/attachments/{attachment_id}/content`.
    ///
    /// Unlike the media content endpoint this returns raw bytes (not JSON + base64). The
    /// gateway validates the stored digest and size before answering and sends a fixed
    /// whitelist `Content-Type`, `X-Content-Type-Options: nosniff`,
    /// `Content-Disposition: attachment` and `Cache-Control: private, no-store`. The client
    /// enforces its configured response-size limit and returns the body verbatim. A 401 drops
    /// the stored token; unknown ids answer 404; corrupted server state maps to 500.
    ///
    /// Implementations that do not support attachments inherit a default that returns
    /// [`ClientError::Unsupported`]; the built-in native and wasm clients override it.
    async fn get_attachment_content(
        &self,
        session_id: &str,
        attachment_id: &str,
    ) -> Result<Vec<u8>, ClientError> {
        let _ = (session_id, attachment_id);
        Err(ClientError::Unsupported(
            "attachment content reads are not supported by this client implementation".to_owned(),
        ))
    }

    /// Delete one unbound attachment:
    /// `DELETE /v1/sessions/{session_id}/attachments/{attachment_id}`.
    ///
    /// Any 2xx response is accepted (the gateway normally answers 204). An attachment already
    /// bound to a message answers 409 `attachment_conflict` as [`ClientError::HttpStatus`]
    /// and is kept; 404 means unknown / foreign / already deleted. A 401 drops the stored
    /// token; the token is kept otherwise.
    ///
    /// Implementations that do not support attachments inherit a default that returns
    /// [`ClientError::Unsupported`]; the built-in native and wasm clients override it.
    async fn delete_attachment(
        &self,
        session_id: &str,
        attachment_id: &str,
    ) -> Result<(), ClientError> {
        let _ = (session_id, attachment_id);
        Err(ClientError::Unsupported(
            "attachment deletion is not supported by this client implementation".to_owned(),
        ))
    }

    /// Append a user message with attachment ids:
    /// `POST /v1/sessions/{session_id}/messages` with `{"content":"...","attachmentIds":[...]}`.
    ///
    /// The attachment ids must belong to the session, be pending and unbound; the gateway
    /// renders their real bytes into the stored user message and binds them in one
    /// transaction. With ids present `content` may be empty (attachment-only message);
    /// otherwise the legacy 48 KiB content limit applies. Up to 8 unique ids and 1 MiB of
    /// combined attachment bytes are allowed; malformed / duplicate / over-count id lists are
    /// rejected locally as [`ClientError::Config`] before a request is sent. Empty ids produce
    /// the unchanged legacy body. A 401 drops the stored token; 400 (invalid / already bound /
    /// conflict) maps to [`ClientError::HttpStatus`] and keeps it.
    ///
    /// Implementations that do not support attachments inherit a default that forwards empty
    /// id lists to [`send_message`](Self::send_message) and answers [`ClientError::Unsupported`]
    /// for non-empty ids; the built-in native and wasm clients override it.
    async fn send_message_with_attachments(
        &self,
        session_id: &str,
        content: &str,
        attachment_ids: &[String],
    ) -> Result<MessageSummary, ClientError> {
        if attachment_ids.is_empty() {
            self.send_message(session_id, content).await
        } else {
            let _ = (session_id, content, attachment_ids);
            Err(ClientError::Unsupported(
                "sending attachments is not supported by this client implementation".to_owned(),
            ))
        }
    }

    /// Run one agent turn that first binds attachment ids to the session's latest user
    /// message: `POST /v1/sessions/{session_id}/turns` with `{"attachmentIds":[...]}`.
    ///
    /// The gateway requires that the latest user message currently has no attachments; the
    /// bind + rendered context is committed before the turn starts, even when the turn later
    /// fails. Use [`send_message_with_attachments`](Self::send_message_with_attachments) when
    /// the user message itself is new. Empty ids produce the unchanged legacy body `{}`.
    /// Up to 8 unique ids are validated locally. A 401 drops the stored token; 400 / 404 /
    /// 409 `attachment_conflict` / 503 keep it and map to [`ClientError::HttpStatus`].
    ///
    /// Implementations that do not support attachments inherit a default that forwards empty
    /// id lists to [`run_turn`](Self::run_turn) and answers [`ClientError::Unsupported`] for
    /// non-empty ids; the built-in native and wasm clients override it.
    async fn run_turn_with_attachments(
        &self,
        session_id: &str,
        attachment_ids: &[String],
    ) -> Result<TurnResult, ClientError> {
        if attachment_ids.is_empty() {
            self.run_turn(session_id).await
        } else {
            let _ = (session_id, attachment_ids);
            Err(ClientError::Unsupported(
                "turns with attachments are not supported by this client implementation".to_owned(),
            ))
        }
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

    /// List the signed-in user's device bindings: `GET /v1/devices`.
    ///
    /// The standalone server returns only devices owned by the authenticated user in the
    /// current tenant, including revoked records, with the server-computed `online` flag.
    /// Every response field is required; a missing or malformed field is
    /// [`ClientError::InvalidResponse`], never a fabricated empty list or offline device.
    /// Unauthenticated calls drop the stored token and return [`ClientError::Unauthenticated`];
    /// a role the server refuses gets [`ClientError::HttpStatus`] with its real status
    /// (for example 403), keeping the token. Other failures keep their status and redacted,
    /// bounded message.
    ///
    /// Implementations that do not support device management inherit a default that returns
    /// [`ClientError::Unsupported`]; the built-in native and wasm clients override it.
    async fn list_devices(&self) -> Result<crate::DeviceList, ClientError> {
        Err(ClientError::Unsupported(
            "device listing is not supported by this client implementation".to_owned(),
        ))
    }

    /// Revoke one of the signed-in user's devices: `DELETE /v1/devices/{id}`.
    ///
    /// The id is percent-encoded as a single path segment; a blank id fails locally with
    /// [`ClientError::Config`] and no request. Unknown, invalid, and cross-user ids are
    /// indistinguishable 404 responses from the server. A 401 drops the stored token and
    /// returns [`ClientError::Unauthenticated`]; any other failure preserves the real status.
    /// Success requires the server to echo the device id with `revoked = true` and a
    /// revocation timestamp. Server-side device approval is not part of this API.
    ///
    /// Implementations that do not support device management inherit a default that returns
    /// [`ClientError::Unsupported`]; the built-in native and wasm clients override it.
    async fn revoke_device(
        &self,
        device_id: &str,
    ) -> Result<crate::RevokeDeviceResult, ClientError> {
        let _ = device_id;
        Err(ClientError::Unsupported(
            "device revocation is not supported by this client implementation".to_owned(),
        ))
    }

    /// List the signed-in user's API keys: `GET /v1/api-keys`.
    ///
    /// The gateway returns every key in the current tenant owned by the signed-in user,
    /// including revoked keys, newest first. Only masked metadata is returned: responses
    /// never contain the plaintext key or its hash, and the client never asks for or stores
    /// `keyHash`. Every metadata field is required, including nullable timestamps; a missing,
    /// ill-typed, or inconsistent field is [`ClientError::InvalidResponse`], never an empty
    /// list or a fabricated default. A 401 drops the stored token and returns
    /// [`ClientError::Unauthenticated`]; other failures preserve their HTTP status, including
    /// 400/403/404/409/429/503. A valid API key is refused with 403 because key management
    /// requires an interactive session.
    ///
    /// Implementations that do not support API key management inherit a default that
    /// returns [`ClientError::Unsupported`]; the native and wasm clients override it.
    async fn list_api_keys(&self) -> Result<Vec<crate::ApiKey>, ClientError> {
        Err(ClientError::Unsupported(
            "api key listing is not supported by this client implementation".to_owned(),
        ))
    }

    /// Create a user API key: `POST /v1/api-keys` with `{"name":"...","scopes":[...]}`.
    ///
    /// The name is trimmed and must contain 1–128 characters. Scopes must be a non-empty
    /// subset of `chat:read`, `chat:write`, and `tools:execute`; the client canonicalizes
    /// duplicates and order and never offers administrative permissions. Invalid local
    /// input fails with [`ClientError::Config`] before any request.
    ///
    /// Success returns the only plaintext copy of the new key in [`CreatedApiKey::key`].
    /// Callers must show it once and then drop it; the client does not log or persist it,
    /// and the type's `Debug` output redacts it. Read-only callers can never retrieve it
    /// again. The server may answer 400 (bad input or active-key limit), 403 (requested
    /// scopes exceed the current role or an API key was used instead of a session), 429, or
    /// 503; those statuses are preserved. A 401 drops the stored token.
    ///
    /// Implementations that do not support API key management inherit a default that
    /// returns [`ClientError::Unsupported`]; the native and wasm clients override it.
    async fn create_api_key(
        &self,
        name: &str,
        scopes: &[String],
    ) -> Result<crate::CreatedApiKey, ClientError> {
        let _ = (name, scopes);
        Err(ClientError::Unsupported(
            "api key creation is not supported by this client implementation".to_owned(),
        ))
    }

    /// Read one masked API key: `GET /v1/api-keys/{id}`.
    ///
    /// The id is percent-encoded as a single path segment; a blank id fails locally with
    /// [`ClientError::Config`] before any request. Success returns only masked metadata.
    /// A 404 means the key does not exist, belongs to another user, or is not visible in the
    /// current tenant. A 401 drops the stored token; other statuses, including 400/403/404/
    /// 409/429/503, are preserved. Malformed payloads are [`ClientError::InvalidResponse`].
    ///
    /// Implementations that do not support API key management inherit a default that
    /// returns [`ClientError::Unsupported`]; the native and wasm clients override it.
    async fn get_api_key(&self, id: &str) -> Result<crate::ApiKey, ClientError> {
        let _ = id;
        Err(ClientError::Unsupported(
            "api key lookup is not supported by this client implementation".to_owned(),
        ))
    }

    /// Revoke one of the signed-in user's API keys: `DELETE /v1/api-keys/{id}`.
    ///
    /// The id is percent-encoded as a single path segment; a blank id fails locally with
    /// [`ClientError::Config`] before any request. Revocation is terminal and immediate.
    /// Success returns the server's masked revocation receipt, which must report the key as
    /// revoked with a revocation timestamp; callers should update from that receipt instead
    /// of guessing locally. Unknown, cross-user, and already-revoked ids answer 404. A 401
    /// drops the stored token; all other statuses are preserved. Malformed or non-revoked
    /// receipts are [`ClientError::InvalidResponse`].
    ///
    /// Implementations that do not support API key management inherit a default that
    /// returns [`ClientError::Unsupported`]; the native and wasm clients override it.
    async fn revoke_api_key(&self, id: &str) -> Result<crate::ApiKey, ClientError> {
        let _ = id;
        Err(ClientError::Unsupported(
            "api key revocation is not supported by this client implementation".to_owned(),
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
