//! Chiron 桌面本地存储（`chiron-store`）。
//!
//! 基于 SQLite 的会话 / 消息 / 回合 / 运行事件以及本地账号 / 认证令牌摘要 / 设置 /
//! 按用户与租户隔离的 UI 偏好持久化，是桌面端的默认存储后端。
//!
//! 设计要点：
//! - 所有 SQL 使用参数绑定，不拼接调用方输入；
//! - 每个连接启用 `PRAGMA foreign_keys = ON`（删除级联依赖它），文件库尝试 WAL；
//! - schema 迁移由 `PRAGMA user_version` 驱动，[`SqliteStore::migrate`] 可重复调用；
//! - 账号口令哈希与认证令牌摘要均按不透明字符串存取，store 不实现口令算法、不保存明文令牌；
//! - 账号记录包含网关 `AuthUser` 需要的显示名、昵称、角色、租户与改密标记（schema v3）；
//! - 会话包含属主与租户归属（schema v4）；会话 `_scoped` 与消息 / 回合 / 运行事件 `_for`
//!   作用域 API 都只读写同时匹配属主与租户的记录，迁移前没有归属的旧会话对所有作用域不可见，
//!   旧数据仍由未作用域的兼容 API（已标记 `deprecated`）保留；
//! - 个人偏好按 `(tenant_id, user_id)` 存在独立的 `user_preferences` 表（schema v5），与
//!   全局无作用域的 `settings` 表分开；没有记录时读取返回默认偏好（Chiron Dark + zh-CN）；
//! - 消息的 `metadata`（JSON 文本）由上层按需读写，store 不解释其内容；
//! - 遗留 `running` 回合不会自动恢复：[`SqliteStore::recover_running_turns`] 是显式的维护 API，
//!   [`SqliteStore::open`] 与迁移都不会调用它；
//! - Rust 字段为 `snake_case`，`serde` 输出 `camelCase` 以对齐旧 HTTP/IPC API。
//!
//! ```
//! use chiron_store::{NewMessage, NewSession, SessionScope, SqliteStore};
//!
//! let store = SqliteStore::open_in_memory().expect("open in-memory store");
//! let scope = SessionScope::new("local-user", 1);
//! let session = store
//!     .create_session(NewSession::new(scope.clone(), "hello"))
//!     .expect("create session");
//! let message = store
//!     .append_message_for(&scope, &session.id, NewMessage::new("user", "hi"))
//!     .expect("append message");
//! assert_eq!(message.seq, 1);
//! assert!(store.get_session_scoped(&scope, &session.id).unwrap().is_some());
//! ```

mod agents;
mod api_keys;
mod approval_recovery;
mod attachments;
mod audit;
mod devices;
mod diagnostics;
mod error;
mod knowledge;
mod knowledge_ingest;
mod mcp_plugins;
mod media;
mod memory;
mod memory_automation;
mod migrations;
mod model;
mod models;
mod plugins;
mod skills;
mod store;
mod two_factor;

pub use agents::{
    AGENT_DEFAULT_PAGE_LIMIT, AGENT_DESCRIPTION_MAX_CHARS, AGENT_INSTRUCTIONS_MAX_BYTES,
    AGENT_MODEL_MAX_CHARS, AGENT_NAME_MAX_CHARS, AGENT_PAGE_MAX_LIMIT, AGENT_SEARCH_MAX_CHARS,
    AGENT_SEARCH_MAX_TERMS, AGENT_TOOL_NAME_MAX_CHARS, AGENT_TOOLS_MAX_COUNT,
    AGENT_VISIBILITY_PRIVATE, AVAILABLE_AGENT_VISIBILITIES, AgentOwner, AgentPage, AgentProfile,
    AgentQuery, AgentUpdate, AgentVisibility, NewAgent,
};
pub use api_keys::{
    API_KEY_ALLOWED_SCOPES, API_KEY_HASH_CHARS, API_KEY_ID_MAX_CHARS, API_KEY_MAX_ACTIVE_PER_USER,
    API_KEY_NAME_MAX_CHARS, API_KEY_PREFIX_MAX_CHARS, API_KEY_SCOPE_CHAT_READ,
    API_KEY_SCOPE_CHAT_WRITE, API_KEY_SCOPE_TOOLS_EXECUTE, API_KEY_SUFFIX_MAX_CHARS,
    AUDIT_ACTION_API_KEY_CREATED, AUDIT_ACTION_API_KEY_REVOKED, AUDIT_TARGET_API_KEY,
    ApiKeyCreateOutcome, ApiKeyRecord, ApiKeyRevokeOutcome, NewApiKey,
};
pub use approval_recovery::{
    APPROVAL_ARGUMENTS_MAX_BYTES, APPROVAL_DECISION_APPROVE, APPROVAL_DECISION_EDIT,
    APPROVAL_DECISION_REJECT, APPROVAL_EXPIRED_WAIT_REASON, APPROVAL_ID_MAX_CHARS,
    APPROVAL_PENDING_LIST_LIMIT, APPROVAL_REASON_MAX_CHARS, APPROVAL_RECOVERY_POLICY_EXPIRE,
    APPROVAL_RECOVERY_REASON_MAX_CHARS, APPROVAL_STATUS_CANCELLED, APPROVAL_STATUS_COMPLETED,
    APPROVAL_STATUS_EXPIRED, APPROVAL_STATUS_FAILED, APPROVAL_STATUS_RUNNING,
    APPROVAL_STATUS_WAITING, ApprovalDecisionOutcome, ApprovalTurnOutcome, NewTurnApproval,
    TurnApprovalRecord,
};
pub use attachments::{
    ATTACHMENT_ALLOWED_TYPES, ATTACHMENT_ID_MAX_CHARS, ATTACHMENT_MAX_BYTES,
    ATTACHMENT_MAX_FILENAME_CHARS, ATTACHMENT_STORAGE_KEY_MAX_CHARS, ATTACHMENTS_MAX_PER_MESSAGE,
    ATTACHMENTS_MAX_TOTAL_BYTES, AttachmentContent, AttachmentError, AttachmentResult,
    AttachmentRow, AttachmentVault, NewAttachment, validate_attachment_content,
};
pub use audit::{
    ADMIN_USER_DEFAULT_PAGE_LIMIT, ADMIN_USER_PAGE_MAX_LIMIT, ADMIN_USER_SEARCH_MAX_CHARS,
    ASSIGNABLE_ROLES, AUDIT_ACTION_SETTING_UPDATED, AUDIT_ACTION_USER_ROLE_UPDATED,
    AUDIT_DEFAULT_PAGE_LIMIT, AUDIT_DETAILS_MAX_BYTES, AUDIT_DETAILS_MAX_STRING_CHARS,
    AUDIT_FIELD_MAX_CHARS, AUDIT_PAGE_MAX_LIMIT, AUDIT_TARGET_SETTING, AUDIT_TARGET_USER,
    AdminUserPage, AdminUserRecord, AuditEvent, AuditPage, NewAuditEvent, ROLE_ADMIN,
    ROLE_LEGACY_USER, ROLE_MEMBER, ROLE_OWNER, ROLE_READONLY, RoleChangeOutcome, SettingCasOutcome,
    is_admin_role, is_assignable_role, sanitize_audit_details, validate_admin_user_pagination,
    validate_audit_pagination,
};
pub use devices::{
    DEVICE_ALGORITHM_ED25519, DEVICE_ID_MAX_CHARS, DEVICE_KEY_ID_CHARS, DEVICE_NONCE_HASH_CHARS,
    DEVICE_PUBLIC_KEY_MAX_CHARS, DeviceBindOutcome, DeviceRecord, DeviceRevokeOutcome,
};
pub use diagnostics::{
    DatabaseDiagnostics, STORE_VERSION, StoreDiagnostics, TenantDiagnostics, TenantTableCounts,
};
pub use error::{StoreError, StoreResult};
pub use knowledge::{
    AVAILABLE_KNOWLEDGE_FORMATS, KNOWLEDGE_DEFAULT_PAGE_LIMIT, KNOWLEDGE_DESCRIPTION_MAX_CHARS,
    KNOWLEDGE_DOCUMENT_CONTENT_MAX_BYTES, KNOWLEDGE_FORMAT_MARKDOWN, KNOWLEDGE_FORMAT_TEXT,
    KNOWLEDGE_NAME_MAX_CHARS, KNOWLEDGE_PAGE_MAX_LIMIT, KNOWLEDGE_SEARCH_MAX_CHARS,
    KNOWLEDGE_SEARCH_MAX_TERMS, KNOWLEDGE_SNIPPET_MAX_CHARS, KNOWLEDGE_SOURCE_MAX_CHARS,
    KNOWLEDGE_TAG_MAX_CHARS, KNOWLEDGE_TAGS_MAX_COUNT, KNOWLEDGE_TITLE_MAX_CHARS, KnowledgeBase,
    KnowledgeBasePage, KnowledgeDocument, KnowledgeDocumentPage, KnowledgeDocumentSummary,
    KnowledgeDocumentUpdate, KnowledgeOwner, KnowledgeSearchHit, KnowledgeSearchPage,
    NewKnowledgeBase, NewKnowledgeDocument,
};
pub use knowledge_ingest::{
    KNOWLEDGE_CHUNK_MAX_CHARS, KNOWLEDGE_CHUNK_MAX_PER_DOCUMENT, KNOWLEDGE_CHUNK_OVERLAP_CHARS,
    KNOWLEDGE_HEADING_MAX_CHARS, KNOWLEDGE_HYBRID_CANDIDATE_LIMIT,
    KNOWLEDGE_INGEST_ERROR_MAX_CHARS, KNOWLEDGE_INGEST_STATUS_FAILED,
    KNOWLEDGE_INGEST_STATUS_QUEUED, KNOWLEDGE_INGEST_STATUS_RUNNING,
    KNOWLEDGE_INGEST_STATUS_SUCCEEDED, KNOWLEDGE_UNSUPPORTED_BINARY_EXTENSIONS,
    KNOWLEDGE_UNSUPPORTED_BINARY_FORMATS, KnowledgeChunk, KnowledgeChunkPage,
    KnowledgeChunkSearchHit, KnowledgeChunkSearchPage, KnowledgeIngestContent, KnowledgeIngestJob,
    KnowledgeSearchMode, KnowledgeTextChunk, chunk_knowledge_content,
    is_unsupported_binary_filename, is_unsupported_binary_format, looks_like_binary_document,
};
pub use mcp_plugins::{
    AUDIT_ACTION_MCP_SERVER_CREATED, AUDIT_ACTION_MCP_SERVER_DELETED,
    AUDIT_ACTION_MCP_SERVER_UPDATED, AUDIT_TARGET_MCP_SERVER,
    MCP_APPROVAL_ALLOW_ANNOTATED_READ_ONLY, MCP_APPROVAL_REQUIRE_FOR_ALL, MCP_ARG_MAX_CHARS,
    MCP_ARGS_MAX_BYTES, MCP_ARGS_MAX_COUNT, MCP_CALL_TIMEOUT_MS_MAX, MCP_CALL_TIMEOUT_MS_MIN,
    MCP_ENV_MAX_COUNT, MCP_ENV_NAME_MAX_CHARS, MCP_MAX_FRAME_BYTES_MAX, MCP_MAX_FRAME_BYTES_MIN,
    MCP_MAX_IN_FLIGHT_MAX, MCP_MAX_IN_FLIGHT_MIN, MCP_MAX_RESULT_CHARS_MAX,
    MCP_MAX_RESULT_CHARS_MIN, MCP_MAX_TOOLS_LIST_PAGES_MAX, MCP_MAX_TOOLS_LIST_PAGES_MIN,
    MCP_MAX_TOOLS_MAX, MCP_MAX_TOOLS_MIN, MCP_MAX_TOTAL_OUTPUT_BYTES_MAX,
    MCP_MAX_TOTAL_OUTPUT_BYTES_MIN, MCP_PROGRAM_MAX_CHARS, MCP_REQUEST_TIMEOUT_MS_MAX,
    MCP_REQUEST_TIMEOUT_MS_MIN, MCP_SERVER_ID_MAX_CHARS, MCP_SERVERS_MAX_PER_TENANT,
    MCP_SHUTDOWN_TIMEOUT_MS_MAX, MCP_SHUTDOWN_TIMEOUT_MS_MIN, MCP_TOOL_NAME_MAX_CHARS,
    MCP_TOOLS_MAX_BYTES, MCP_TOOLS_MAX_COUNT, McpServerInput, McpServerRecord, is_valid_env_name,
    is_valid_mcp_server_id, is_valid_mcp_tool_name, validate_mcp_server_input,
};
pub use media::{
    MEDIA_ALLOWED_TYPES, MEDIA_DEFAULT_PAGE_LIMIT, MEDIA_FOLDER_NAME_MAX_CHARS, MEDIA_MAX_BYTES,
    MEDIA_MAX_FILENAME_CHARS, MEDIA_MAX_TAGS_PER_ASSET, MEDIA_PAGE_MAX_LIMIT,
    MEDIA_SEARCH_MAX_CHARS, MEDIA_SHARE_DEFAULT_TTL_MS, MEDIA_SHARE_MAX_TTL_MS,
    MEDIA_SHARE_MIN_TTL_MS, MEDIA_STORAGE_KEY_MAX_CHARS, MEDIA_TAG_NAME_MAX_CHARS, MediaAsset,
    MediaContent, MediaCopyConflict, MediaError, MediaFolder, MediaOwner, MediaPage, MediaQuery,
    MediaResult, MediaShare, MediaTag, MediaTagMode, MediaVault, NewMedia, normalize_media_tag,
    validate_media_content,
};
pub use memory::{
    MEMORY_CONTENT_MAX_CHARS, MEMORY_DEFAULT_PAGE_LIMIT, MEMORY_MAX_PER_OWNER, MEMORY_MAX_TAGS,
    MEMORY_PAGE_MAX_LIMIT, MEMORY_SEARCH_MAX_CHARS, MEMORY_SOURCE_MANUAL, MEMORY_TAG_MAX_CHARS,
    MemoryKind, MemoryLevel, MemoryOwner, MemoryPage, MemoryPurge, MemoryQuery, MemoryRecord,
    MemoryUpdate, NewMemory,
};
pub use memory_automation::{
    MEMORY_CANDIDATE_ACCEPTED, MEMORY_CANDIDATE_CONTENT_MAX_CHARS,
    MEMORY_CANDIDATE_CONTENT_MIN_CHARS, MEMORY_CANDIDATE_PAGE_DEFAULT_LIMIT,
    MEMORY_CANDIDATE_PAGE_MAX_LIMIT, MEMORY_CANDIDATE_PENDING,
    MEMORY_CANDIDATE_REJECT_REASON_MAX_CHARS, MEMORY_CANDIDATE_REJECTED, MEMORY_CANDIDATE_TTL_MS,
    MEMORY_EXPORT_DEFAULT_LIMIT, MEMORY_EXPORT_FORMAT, MEMORY_EXPORT_MAX_LIMIT,
    MEMORY_EXPORT_VERSION, MEMORY_EXTRACT_DEFAULT_MESSAGES, MEMORY_EXTRACT_MAX_CANDIDATES,
    MEMORY_EXTRACT_MAX_MESSAGES, MEMORY_EXTRACT_MAX_PER_MESSAGE, MEMORY_EXTRACTION_ALGORITHM,
    MEMORY_IMPORT_MAX_ITEMS, MEMORY_SESSION_ID_MAX_CHARS, MEMORY_SOURCE_EXCERPT_MAX_CHARS,
    MEMORY_SOURCE_EXTRACTION, MEMORY_SOURCE_IMPORT, MEMORY_SOURCE_MAX_ATTACHMENTS_PER_MESSAGE,
    MemoryCandidateAcceptance, MemoryCandidatePage, MemoryCandidateQuery, MemoryCandidateRecord,
    MemoryConsolidationGroup, MemoryConsolidationRequest, MemoryConsolidationResult, MemoryExport,
    MemoryExtractionRequest, MemoryExtractionResult, MemoryImportItem, MemoryImportRequest,
    MemoryImportResult, MemoryRetentionRequest, MemoryRetentionResult, MemorySourceRecord,
};
pub use migrations::SCHEMA_VERSION;
pub use model::{
    AVAILABLE_LANGUAGES, AVAILABLE_THEMES, AuthToken, DEFAULT_LANGUAGE, DEFAULT_THEME,
    DEFAULT_USER_ROLE, DEFAULT_USER_TENANT_ID, Message, NOTIFICATION_DETAIL_MAX_CHARS,
    NOTIFICATION_PAGE_MAX_LIMIT, NewAuthToken, NewEvent, NewMessage, NewSession, NewTurn, NewUser,
    NotificationDeleteSummary, NotificationKind, NotificationPage, NotificationReadState,
    NotificationReadSummary, NotificationRecord, NotificationScope, PREFERENCES_MAX_BYTES,
    PreferenceScope, PreferencesRecord, RunEvent, Session, SessionScope, Setting, Turn,
    TurnOutcome, TurnStatus, UsageDay, UsageModelBucket, UsageQuery, UsageStatusBucket,
    UsageSummary, UsageTotals, User, UserPreferences, UserUpdate,
};
pub use models::{
    NewProvider, PROVIDER_API_KEY_ENV_MAX_CHARS, PROVIDER_BASE_URL_MAX_CHARS,
    PROVIDER_KIND_OPENAI_COMPATIBLE, PROVIDER_MODEL_MAX_CHARS, PROVIDER_MODELS_JSON_MAX_BYTES,
    PROVIDER_MODELS_MAX_COUNT, PROVIDER_NAME_MAX_CHARS, ProviderKind, ProviderRecord,
    ProviderUpdate,
};
pub use plugins::{TOOL_PREFERENCE_NAME_MAX_CHARS, ToolPreference, ToolPreferenceOwner};
pub use skills::{
    NewSkill, SKILL_DEFAULT_PAGE_LIMIT, SKILL_DESCRIPTION_MAX_CHARS, SKILL_INSTRUCTIONS_MAX_BYTES,
    SKILL_MAX_ENABLED, SKILL_NAME_MAX_CHARS, SKILL_PAGE_MAX_LIMIT, SKILL_SEARCH_MAX_CHARS,
    SKILL_SEARCH_MAX_TERMS, SKILL_SOURCE_MANUAL, SKILL_SOURCE_MAX_CHARS, SKILL_TAG_MAX_CHARS,
    SKILL_TAGS_MAX_COUNT, Skill, SkillOwner, SkillPage, SkillQuery, SkillUpdate,
};
pub use store::{SqliteStore, new_id, now_ms};
pub use two_factor::{
    AUDIT_ACTION_TWO_FACTOR_DISABLED, AUDIT_ACTION_TWO_FACTOR_ENABLED,
    AUDIT_ACTION_TWO_FACTOR_LOGIN_VERIFIED, AUDIT_ACTION_TWO_FACTOR_RECOVERY_CODE_USED,
    AUDIT_ACTION_TWO_FACTOR_RECOVERY_CODES_REGENERATED, AUDIT_ACTION_TWO_FACTOR_SETUP_STARTED,
    TWO_FACTOR_CIPHERTEXT_MAX_BYTES, TWO_FACTOR_CIPHERTEXT_MIN_BYTES,
    TWO_FACTOR_CODE_HASH_MAX_CHARS, TWO_FACTOR_CODE_HASH_MIN_CHARS, TWO_FACTOR_RECOVERY_CODES_MAX,
    TWO_FACTOR_USER_ID_MAX_CHARS, TwoFactorActivationOutcome, TwoFactorDisableOutcome,
    TwoFactorRecord, TwoFactorRecoveryOutcome, TwoFactorRecoveryReplaceOutcome,
    TwoFactorSetupOutcome, TwoFactorStepOutcome,
};
