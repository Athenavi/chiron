//! 存储层错误类型。

use thiserror::Error;

/// 存储层统一错误。
#[derive(Debug, Error)]
pub enum StoreError {
    /// SQLite 驱动返回的错误（约束冲突、语法错误、底层 IO 等）。
    #[error("sqlite error: {0}")]
    Sqlite(#[from] rusqlite::Error),

    /// JSON 序列化失败。
    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),

    /// 文件系统错误（例如创建数据库所在目录失败）。
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),

    /// 互斥锁中毒（持有连接的线程 panic 过）。
    #[error("store lock poisoned")]
    LockPoisoned,

    /// 请求的记录不存在。
    #[error("{entity} not found: {id}")]
    NotFound {
        /// 实体名（`session`、`turn` 等）。
        entity: &'static str,
        /// 记录 id。
        id: String,
    },

    /// 调用方传入的参数非法。
    #[error("invalid input: {0}")]
    InvalidInput(String),

    /// 与已有记录冲突（同作用域重名、超过启用数量上限等）；调用方应按冲突处理，不覆盖已有数据。
    #[error("conflict: {0}")]
    Conflict(String),

    /// 数据库中的 schema 版本高于本 crate 支持的版本。
    #[error("unsupported schema version {found} (supported up to {supported})")]
    UnsupportedSchema {
        /// 数据库中记录的版本（`PRAGMA user_version`）。
        found: u32,
        /// 本 crate 支持的最高版本。
        supported: u32,
    },
}

impl StoreError {
    /// 构造“记录不存在”错误。
    pub fn not_found(entity: &'static str, id: &str) -> Self {
        Self::NotFound {
            entity,
            id: id.to_owned(),
        }
    }
}

/// 存储层结果别名。
pub type StoreResult<T> = Result<T, StoreError>;
