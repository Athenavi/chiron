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
mod audit;
mod devices;
mod error;
mod knowledge;
mod media;
mod memory;
mod migrations;
mod model;
mod models;
mod plugins;
mod skills;
mod store;

pub use agents::{
    AGENT_DEFAULT_PAGE_LIMIT, AGENT_DESCRIPTION_MAX_CHARS, AGENT_INSTRUCTIONS_MAX_BYTES,
    AGENT_MODEL_MAX_CHARS, AGENT_NAME_MAX_CHARS, AGENT_PAGE_MAX_LIMIT, AGENT_SEARCH_MAX_CHARS,
    AGENT_SEARCH_MAX_TERMS, AGENT_TOOL_NAME_MAX_CHARS, AGENT_TOOLS_MAX_COUNT,
    AGENT_VISIBILITY_PRIVATE, AVAILABLE_AGENT_VISIBILITIES, AgentOwner, AgentPage, AgentProfile,
    AgentQuery, AgentUpdate, AgentVisibility, NewAgent,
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
pub use media::{
    MEDIA_ALLOWED_TYPES, MEDIA_DEFAULT_PAGE_LIMIT, MEDIA_MAX_BYTES, MEDIA_MAX_FILENAME_CHARS,
    MEDIA_PAGE_MAX_LIMIT, MEDIA_STORAGE_KEY_MAX_CHARS, MediaAsset, MediaContent, MediaError,
    MediaOwner, MediaPage, MediaQuery, MediaResult, MediaVault, NewMedia, validate_media_content,
};
pub use memory::{
    MEMORY_CONTENT_MAX_CHARS, MEMORY_DEFAULT_PAGE_LIMIT, MEMORY_MAX_PER_OWNER, MEMORY_MAX_TAGS,
    MEMORY_PAGE_MAX_LIMIT, MEMORY_SEARCH_MAX_CHARS, MEMORY_SOURCE_MANUAL, MEMORY_TAG_MAX_CHARS,
    MemoryKind, MemoryLevel, MemoryOwner, MemoryPage, MemoryPurge, MemoryQuery, MemoryRecord,
    MemoryUpdate, NewMemory,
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
