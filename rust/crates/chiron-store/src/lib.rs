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

mod error;
mod migrations;
mod model;
mod store;

pub use error::{StoreError, StoreResult};
pub use migrations::SCHEMA_VERSION;
pub use model::{
    AVAILABLE_LANGUAGES, AVAILABLE_THEMES, AuthToken, DEFAULT_LANGUAGE, DEFAULT_THEME,
    DEFAULT_USER_ROLE, DEFAULT_USER_TENANT_ID, Message, NewAuthToken, NewEvent, NewMessage,
    NewSession, NewTurn, NewUser, PREFERENCES_MAX_BYTES, PreferenceScope, PreferencesRecord,
    RunEvent, Session, SessionScope, Setting, Turn, TurnOutcome, TurnStatus, User, UserPreferences,
    UserUpdate,
};
pub use store::{SqliteStore, new_id, now_ms};
