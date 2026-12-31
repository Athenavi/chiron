//! Client layer between Chiron UIs / shells and the `chiron-gateway` HTTP API.
//!
//! The crate exposes one transport-agnostic async trait, [`ChironClient`], and one HTTP/SSE
//! implementation, [`HttpChironClient`], on every target:
//!
//! - native builds use `reqwest` for HTTP and SSE, with a separate connect timeout, no
//!   redirects, and no system proxy;
//! - wasm32 builds use the browser Fetch API with an `AbortController` total timeout and
//!   `ReadableStream` bodies for finite responses and SSE (never `EventSource`, so the
//!   bearer token stays in the `Authorization` header). Browser fetch has no separate
//!   connect timeout or proxy control, and the gateway must allow the web origin through
//!   CORS for `Authorization` (plus `Cache-Control` and `Last-Event-ID` for SSE).
//!
//! Public data types are reused from `chiron-contract` ([`AuthUser`], [`SessionSummary`],
//! [`SessionListResponse`], [`CreateSessionRequest`]) and re-exported here so UI crates do
//! not need a direct dependency on the contract crate. Message DTOs ([`MessageSummary`],
//! [`MessageListResponse`]) and the turn DTO ([`TurnResult`]) are owned by this crate and
//! re-exported from the crate root.
//! The client speaks the gateway's current wire format internally:
//! `{ "success": true, "data": ... }` envelopes, the contract login body (its `email`
//! field carries the identifier, which the gateway resolves as email or username), and
//! `items`/RFC 3339 session and message records. Bare contract-shaped payloads (camelCase
//! fields and millisecond timestamps) are accepted as well, which keeps the client usable
//! while the gateway converges on the contract DTOs.
//!
//! `POST /v1/sessions/{id}/turns` starts one agent turn for the stored transcript and
//! returns a [`TurnResult`] containing the assistant/tool messages the turn produced. It is
//! a blocking request until the turn reaches a terminal state; [`ChironClient::subscribe_events_for_session`]
//! opens a session-scoped `GET /v1/events?session_id=...` SSE stream whose `data` frames are
//! complete `RunEvent` JSON objects, so a UI can render `type = "text"` deltas while
//! `run_turn` is still in flight and reconcile with the persisted messages when it returns.
//! [`ChironClient::subscribe_events`] keeps the original unscoped `/v1/events` behavior.
//!
//! `GET /v1/usage` (via [`ChironClient::get_usage`]) reads the signed-in user's real turn token
//! usage for an optional half-open `[from, to)` Unix-millisecond range. The response
//! ([`UsageSummary`]) carries totals plus UTC-day, status, and model buckets; missing token
//! counts are reported as missing and never estimated. It contains no price, currency, budget,
//! or cost fields.
//!
//! Chat attachments (`POST`/`GET`/`DELETE /v1/sessions/{id}/attachments*`) are uploaded as
//! canonical base64 of real bytes (text, Markdown, JSON, PNG/JPEG/WebP/GIF; 512 KiB each, at
//! most 8 per message and 1 MiB combined). The client validates names, types, base64, sizes
//! and content structure locally, strictly parses safe metadata, downloads content as raw
//! bytes, and binds pending attachments through
//! [`ChironClient::send_message_with_attachments`] or
//! [`ChironClient::run_turn_with_attachments`] while the legacy send / turn methods keep their
//! original wire shape. User-message history exposes only attachment metadata; the attachment
//! context rendered into the stored message body is not treated as user-visible text by the UI.
//!
//! `GET /v1/workspace/tree` and `GET`/`PUT /v1/workspace/file` (via
//! [`ChironClient::list_workspace`] / [`ChironClient::read_workspace_file`] /
//! [`ChironClient::write_workspace_file`]) read and edit the deployment-configured
//! workspace: directory listings and UTF-8 text previews/writes with workspace-relative
//! paths only. The gateway requires authentication (writes additionally require
//! `chat:write`), enforces path and symlink guards, size limits, and rejects binary content;
//! a deployment without a configured workspace answers 503 `workspace_unavailable`. The
//! workspace is a shared deployment resource, not a per-user project selector.
//!
//! File management (via [`ChironClient::create_workspace_file`],
//! [`ChironClient::create_workspace_directory`], [`ChironClient::rename_workspace_entry`]
//! and [`ChironClient::delete_workspace_entry`]) creates new UTF-8 text files and
//! directories, renames/moves regular files or directories, and permanently deletes a
//! regular file or an empty directory. Creation and rename never overwrite an existing
//! entry (409 `already_exists`); deleting a non-empty directory answers 409 `not_empty`.
//! Deletion is real and irreversible: there is no recycle bin, checkpoint or undo route.
//! Success payloads are parsed strictly and a mismatched receipt is rejected with
//! [`ClientError::InvalidResponse`]; 401 responses clear the stored token.
//!
//! `GET /v1/workspace/search` (via [`ChironClient::search_workspace`]) searches file names
//! and UTF-8 text literally. `GET /v1/workspace/git/status` and `GET /v1/workspace/git/diff`
//! (via [`ChironClient::workspace_git_status`] / [`ChironClient::workspace_git_diff`])
//! expose read-only Git state: branch, HEAD and change entries, and staged/unstaged unified
//! diffs. Successful payloads are validated against the documented bounds and rejected as
//! [`ClientError::InvalidResponse`] when malformed. There are no workspace Git write
//! operations (stage, commit, restore or branch switch) in the client.
//!
//! Security properties of the transport:
//!
//! - session tokens are held privately, never placed in URLs, and redacted from `Debug`;
//! - the bearer token is only sent in the `Authorization` header of the configured gateway;
//! - base URLs are validated (`http`/`https`, no userinfo, query, or fragment); non-loopback
//!   plain `http` requires an explicit `allow_insecure_http` opt-in and TLS verification is
//!   never disabled;
//! - finite requests and blocking turns have separate total timeouts (native builds also
//!   apply a connect timeout); response/error bodies and SSE events have separate size
//!   limits, SSE streams have an idle/heartbeat timeout and bounded reconnect backoff,
//!   redirects are not followed, and the browser transport rejects opaque or redirected
//!   responses;
//! - server error messages are redacted (known secrets plus token-like substrings) and
//!   truncated before becoming part of [`ClientError::HttpStatus`] or
//!   [`ClientError::Unauthenticated`].
//!
//! ```no_run
//! use chiron_client::{ChironClient, ClientConfig, CreateSessionRequest, HttpChironClient};
//!
//! # async fn demo() -> Result<(), chiron_client::ClientError> {
//! let config = ClientConfig::new("http://127.0.0.1:8787")?;
//! let client = HttpChironClient::new(config)?;
//! let owner = client.bootstrap_local().await?;
//! let summary = client.create_session(&CreateSessionRequest::new("hello")).await?;
//! let _ = (owner, summary);
//! # Ok(())
//! # }
//! ```

#![forbid(unsafe_code)]
#![warn(missing_docs)]

mod admin;
mod agents;
mod api_keys;
mod attachments;
mod client;
mod config;
mod devices;
mod error;
mod knowledge;
mod market;
mod mcp_plugins;
mod media;
mod media_library;
mod memory;
mod plugins;
mod protocol;
mod runtime_settings;
mod server_meta;
mod skills;
mod sse;
mod two_factor;
mod workspace;

#[cfg(not(target_arch = "wasm32"))]
mod http;
#[cfg(not(target_arch = "wasm32"))]
mod native_sse;
#[cfg(target_arch = "wasm32")]
mod wasm;

pub use chiron_contract::{AuthUser, CreateSessionRequest, SessionListResponse, SessionSummary};

pub use crate::admin::{
    ADMIN_ASSIGNABLE_ROLES, ADMIN_AUDIT_DEFAULT_LIMIT, ADMIN_AUDIT_MAX_LIMIT, ADMIN_ROLE_ADMIN,
    ADMIN_ROLE_LEGACY_USER, ADMIN_ROLE_MEMBER, ADMIN_ROLE_OWNER, ADMIN_ROLE_READONLY,
    ADMIN_USERS_DEFAULT_LIMIT, ADMIN_USERS_MAX_LIMIT, ADMIN_USERS_SEARCH_MAX_CHARS, AdminUser,
    AdminUserPage, AdminUserQuery, AuditEvent, AuditPage, AuditQuery, ChangeAdminRoleRequest,
};
pub use crate::agents::{
    AGENT_DEFAULT_PAGE_LIMIT, AGENT_DESCRIPTION_MAX_CHARS, AGENT_INSTRUCTIONS_MAX_BYTES,
    AGENT_MODEL_MAX_CHARS, AGENT_NAME_MAX_CHARS, AGENT_PAGE_MAX_LIMIT, AGENT_RUN_MESSAGE_MAX_BYTES,
    AGENT_SEARCH_MAX_CHARS, AGENT_SEARCH_MAX_TERMS, AGENT_TOOL_NAME_MAX_CHARS,
    AGENT_TOOLS_MAX_COUNT, AGENT_VISIBILITY_PRIVATE, AVAILABLE_AGENT_VISIBILITIES, AgentPage,
    AgentProfile, AgentQuery, AgentRunResult, CreateAgentRequest, UpdateAgentRequest,
};
pub use crate::api_keys::{
    API_KEY_ALLOWED_SCOPES, API_KEY_DEFAULT_SCOPE, API_KEY_NAME_MAX_CHARS, ApiKey, CreatedApiKey,
};
pub use crate::attachments::{
    ATTACHMENT_ALLOWED_TYPES, ATTACHMENT_ID_MAX_CHARS, ATTACHMENT_MAX_BYTES,
    ATTACHMENT_MAX_FILENAME_CHARS, ATTACHMENT_STATE_BOUND, ATTACHMENT_STATE_PENDING,
    ATTACHMENT_UPLOAD_MAX_BASE64_BYTES, ATTACHMENTS_MAX_PER_MESSAGE, ATTACHMENTS_MAX_TOTAL_BYTES,
    Attachment, AttachmentList, MessageAttachment, UploadAttachmentRequest,
    attachment_bytes_match_media_type,
};
pub use crate::client::{
    AVAILABLE_LANGUAGES, AVAILABLE_NOTIFICATION_KINDS, AVAILABLE_THEMES, ChangePasswordRequest,
    ChironClient, DEFAULT_LANGUAGE, DEFAULT_THEME, EventStream, LANGUAGE_AR, LANGUAGE_EN_US,
    LANGUAGE_ZH_CN, MODEL_PROVIDER_KIND_OPENAI_COMPATIBLE, MessageListResponse, MessageSummary,
    MessageToolCall, ModelProbeResult, ModelProbeStatus, ModelProviderInfo, ModelProviderInput,
    ModelProviderList, ModelProviderRecord, ModelsInfo, NOTIFICATION_KIND_TURN_FAILED,
    NOTIFICATION_KIND_TURN_INTERRUPTED, NotificationDeleteResult, NotificationItem,
    NotificationListResponse, NotificationReadResult, NotificationsReadAllResult,
    PROFILE_NAME_MAX_CHARS, THEME_DARK, THEME_LIGHT, TokenPersistence, TurnResult,
    UpdateProfileRequest, UsageDay, UsageModelBucket, UsageQuery, UsageStatusBucket, UsageSummary,
    UsageTotals, UserPreferences, subscribe_events_for_session,
};
pub use crate::config::{
    ClientConfig, ClientEndpoint, ClientTransportPolicy, DEFAULT_CONNECT_TIMEOUT,
    DEFAULT_MAX_ERROR_BYTES, DEFAULT_MAX_RESPONSE_BYTES, DEFAULT_MAX_SSE_EVENT_BYTES,
    DEFAULT_REQUEST_TIMEOUT, DEFAULT_SSE_IDLE_TIMEOUT, DEFAULT_SSE_RECONNECT_DELAY,
    DEFAULT_SSE_RECONNECT_MAX_ATTEMPTS, DEFAULT_SSE_RECONNECT_MAX_DELAY, DEFAULT_TURN_TIMEOUT,
};
pub use crate::devices::{Device, DeviceList, RevokeDeviceResult};
pub use crate::error::{ClientError, TransportErrorKind};
pub use crate::knowledge::{
    AVAILABLE_KNOWLEDGE_FORMATS, AVAILABLE_KNOWLEDGE_INGEST_FORMATS, CreateKnowledgeBaseRequest,
    CreateKnowledgeDocumentRequest, KNOWLEDGE_CHUNK_MAX_CHARS, KNOWLEDGE_CHUNK_MAX_PER_DOCUMENT,
    KNOWLEDGE_CHUNK_OVERLAP_CHARS, KNOWLEDGE_DEFAULT_PAGE_LIMIT, KNOWLEDGE_DESCRIPTION_MAX_CHARS,
    KNOWLEDGE_DOCUMENT_CONTENT_MAX_BYTES, KNOWLEDGE_FORMAT_JSON, KNOWLEDGE_FORMAT_MARKDOWN,
    KNOWLEDGE_FORMAT_TEXT, KNOWLEDGE_HEADING_MAX_CHARS, KNOWLEDGE_INGEST_ERROR_MAX_CHARS,
    KNOWLEDGE_INGEST_STATUS_FAILED, KNOWLEDGE_INGEST_STATUS_QUEUED,
    KNOWLEDGE_INGEST_STATUS_RUNNING, KNOWLEDGE_INGEST_STATUS_SUCCEEDED, KNOWLEDGE_NAME_MAX_CHARS,
    KNOWLEDGE_PAGE_MAX_LIMIT, KNOWLEDGE_SEARCH_BACKEND_FTS5, KNOWLEDGE_SEARCH_BACKEND_FTS5_LIKE,
    KNOWLEDGE_SEARCH_BACKEND_LIKE, KNOWLEDGE_SEARCH_MAX_CHARS, KNOWLEDGE_SEARCH_MAX_TERMS,
    KNOWLEDGE_SEARCH_MODE_CHUNK, KNOWLEDGE_SEARCH_MODE_HYBRID, KNOWLEDGE_SEARCH_MODE_KEYWORD,
    KNOWLEDGE_SNIPPET_MAX_CHARS, KNOWLEDGE_SOURCE_MAX_CHARS, KNOWLEDGE_TAG_MAX_CHARS,
    KNOWLEDGE_TAGS_MAX_COUNT, KNOWLEDGE_TITLE_MAX_CHARS, KnowledgeBase, KnowledgeBasePage,
    KnowledgeChunk, KnowledgeChunkPage, KnowledgeChunkSearchHit, KnowledgeChunkSearchPage,
    KnowledgeChunkSearchQuery, KnowledgeDocument, KnowledgeDocumentPage, KnowledgeDocumentSummary,
    KnowledgeIngestJob, KnowledgeSearchHit, KnowledgeSearchMode, KnowledgeSearchPage,
    KnowledgeSearchQuery, UpdateKnowledgeDocumentRequest,
};
pub use crate::market::{
    MARKET_CHECKSUM_HEX_CHARS, MARKET_CHECKSUM_PREFIX, MARKET_DEFAULT_PAGE_LIMIT,
    MARKET_DESCRIPTION_MAX_CHARS, MARKET_ID_MAX_CHARS, MARKET_INSTRUCTIONS_MAX_BYTES,
    MARKET_NAME_MAX_CHARS, MARKET_PAGE_MAX_LIMIT, MARKET_SEARCH_MAX_CHARS, MARKET_TAG_MAX_CHARS,
    MARKET_TAGS_MAX_COUNT, MARKET_VERSION_MAX_CHARS, MarketEntry, MarketKind, MarketPage,
    MarketQuery,
};
pub use crate::mcp_plugins::{
    MCP_APPROVAL_LEGACY_ALLOW_ANNOTATED_READ_ONLY, MCP_APPROVAL_REQUIRE_FOR_ALL,
    MCP_ENV_NAME_MAX_CHARS, MCP_PLUGINS_PATH, MCP_PROGRAM_MAX_CHARS, MCP_SERVER_ID_MAX_CHARS,
    MCP_TOOL_NAME_MAX_CHARS, McpApprovalPolicy, McpServer, McpServerInput, McpServerList,
    McpServerPhase, McpServerStatus, McpServerTools, McpTool, is_valid_mcp_env_name,
    is_valid_mcp_server_id, is_valid_mcp_tool_name,
};
pub use crate::media::{
    MEDIA_ALLOWED_TYPES, MEDIA_DEFAULT_PAGE_LIMIT, MEDIA_MAX_BYTES, MEDIA_MAX_FILENAME_CHARS,
    MEDIA_PAGE_MAX_LIMIT, MEDIA_UPLOAD_MAX_BASE64_BYTES, MediaAsset, MediaContent, MediaPage,
    MediaQuery, UploadMediaRequest,
};
pub use crate::media_library::{
    MEDIA_FOLDER_NAME_MAX_CHARS, MEDIA_MAX_TAGS_PER_ASSET, MEDIA_SEARCH_MAX_CHARS,
    MEDIA_SHARE_DEFAULT_TTL_SECONDS, MEDIA_SHARE_MAX_TTL_SECONDS, MEDIA_SHARE_MIN_TTL_SECONDS,
    MEDIA_SHARE_TOKEN_HEX_CHARS, MEDIA_TAG_NAME_MAX_CHARS, MediaCopyConflict, MediaFolder,
    MediaFolderDeleted, MediaFolderUpdate, MediaProperties, MediaShare, MediaShareCreated,
    MediaTag, MediaTagMode,
};
pub use crate::memory::{
    MEMORY_CONTENT_MAX_CHARS, MEMORY_DEFAULT_PAGE_LIMIT, MEMORY_MAX_TAGS, MEMORY_PAGE_MAX_LIMIT,
    MEMORY_TAG_MAX_CHARS, MemoryCreateRequest, MemoryItem, MemoryKind, MemoryListResponse,
    MemoryPurgeRequest, MemoryQuery, MemoryScope, MemoryUpdateRequest,
};
pub use crate::plugins::{PluginsInfo, RuntimeCapabilities, RuntimeToolInfo};
pub use crate::runtime_settings::{
    RUNTIME_SETTINGS_SCHEMA_VERSION, RuntimeSettingView, RuntimeSettingsView,
    UpdateRuntimeSettingRequest,
};
pub use crate::server_meta::{
    SERVER_NAME, SERVER_PROTOCOL_VERSION, ServerAuthInfo, ServerBootstrapInfo, ServerFeatures,
    ServerMeta,
};
pub use crate::skills::{
    CreateSkillRequest, SKILL_DEFAULT_PAGE_LIMIT, SKILL_DESCRIPTION_MAX_CHARS,
    SKILL_INSTRUCTIONS_MAX_BYTES, SKILL_MAX_ENABLED, SKILL_NAME_MAX_CHARS, SKILL_PAGE_MAX_LIMIT,
    SKILL_SEARCH_MAX_CHARS, SKILL_SEARCH_MAX_TERMS, SKILL_SOURCE_MANUAL, SKILL_SOURCE_MAX_CHARS,
    SKILL_TAG_MAX_CHARS, SKILL_TAGS_MAX_COUNT, Skill, SkillPage, SkillQuery, UpdateSkillRequest,
};
pub use crate::sse::SseEvent;
pub use crate::two_factor::{
    TWO_FACTOR_ALREADY_ENABLED_CODE, TWO_FACTOR_INVALID_CODE, TWO_FACTOR_KEY_UNAVAILABLE_CODE,
    TWO_FACTOR_LOCAL_BOOTSTRAP_CODE, TWO_FACTOR_NOT_ENABLED_CODE, TWO_FACTOR_REPLAYED_CODE,
    TWO_FACTOR_REQUIRED_CODE, TWO_FACTOR_SETUP_REQUIRED_CODE, TWO_FACTOR_UNAVAILABLE_CODE,
    TwoFactorRecoveryCodes, TwoFactorSetup, TwoFactorStatus, http_error_code,
    is_second_factor_required,
};
pub use crate::workspace::{
    WORKSPACE_GIT_MAX_DIFF_BYTES, WORKSPACE_GIT_MAX_STATUS_ENTRIES, WORKSPACE_SEARCH_DEFAULT_DEPTH,
    WORKSPACE_SEARCH_DEFAULT_LIMIT, WORKSPACE_SEARCH_MAX_DEPTH, WORKSPACE_SEARCH_MAX_FILES,
    WORKSPACE_SEARCH_MAX_LIMIT, WORKSPACE_SEARCH_MAX_QUERY_BYTES, WORKSPACE_TREE_DEFAULT_DEPTH,
    WORKSPACE_TREE_DEFAULT_LIMIT, WORKSPACE_TREE_MAX_DEPTH, WORKSPACE_TREE_MAX_LIMIT,
    WORKSPACE_WRITE_MAX_BYTES, WorkspaceDeleteRequest, WorkspaceDeletion, WorkspaceEntry,
    WorkspaceEntryKind, WorkspaceFile, WorkspaceGitDiff, WorkspaceGitStatus,
    WorkspaceGitStatusEntry, WorkspaceRename, WorkspaceRenameRequest, WorkspaceSearchMatch,
    WorkspaceSearchMatchKind, WorkspaceSearchQuery, WorkspaceSearchResults, WorkspaceTree,
    WorkspaceWriteRequest,
};

#[cfg(not(target_arch = "wasm32"))]
pub use crate::http::HttpChironClient;
#[cfg(target_arch = "wasm32")]
pub use crate::wasm::HttpChironClient;
