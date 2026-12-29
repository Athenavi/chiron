//! Chiron 桌面本地存储（`chiron-store`）。
//!
//! 基于 SQLite 的会话 / 消息 / 回合 / 运行事件以及本地账号 / 认证令牌摘要 / 设置持久化，
//! 是桌面端的默认存储后端。
//!
//! 设计要点：
//! - 所有 SQL 使用参数绑定，不拼接调用方输入；
//! - 每个连接启用 `PRAGMA foreign_keys = ON`（删除级联依赖它），文件库尝试 WAL；
//! - schema 迁移由 `PRAGMA user_version` 驱动，[`SqliteStore::migrate`] 可重复调用；
//! - 账号口令哈希与认证令牌摘要均按不透明字符串存取，store 不实现口令算法、不保存明文令牌；
//! - 账号记录包含网关 `AuthUser` 需要的显示名、昵称、角色、租户与改密标记（schema v3）；
//! - Rust 字段为 `snake_case`，`serde` 输出 `camelCase` 以对齐旧 HTTP/IPC API。
//!
//! ```
//! use chiron_store::{NewMessage, NewSession, SqliteStore};
//!
//! let store = SqliteStore::open_in_memory().expect("open in-memory store");
//! let session = store
//!     .create_session(NewSession::new("hello"))
//!     .expect("create session");
//! let message = store
//!     .append_message(&session.id, NewMessage::new("user", "hi"))
//!     .expect("append message");
//! assert_eq!(message.seq, 1);
//! ```

mod error;
mod migrations;
mod model;
mod store;

pub use error::{StoreError, StoreResult};
pub use migrations::SCHEMA_VERSION;
pub use model::{
    AuthToken, DEFAULT_USER_ROLE, DEFAULT_USER_TENANT_ID, Message, NewAuthToken, NewEvent,
    NewMessage, NewSession, NewTurn, NewUser, RunEvent, Session, Setting, Turn, TurnOutcome,
    TurnStatus, User, UserUpdate,
};
pub use store::{SqliteStore, new_id, now_ms};
