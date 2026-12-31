//! 按 `(tenant_id, user_id, session_id)` 隔离的 Chat 附件仓储（schema v18）。
//!
//! 附件由两部分组成：`attachments` 表里的安全元数据（文件名、媒体类型、字节数、SHA-256、
//! 服务端存储键、绑定消息）与服务端附件目录里的真实字节。数据库不保存 base64、附件正文或
//! 客户端文件名拼出的路径：
//! - 磁盘文件名是服务端生成的 opaque `storage_key`（`att_` + 十六进制 id），以 `create_new`
//!   独占创建；写入后落库失败会尽力删掉刚写的文件，不留“有行无文件”的成功假象；
//! - 客户端 `filename` 只作展示文本：取最后一段路径成分、去掉控制字符、trim，拒绝空白、
//!   `.` / `..` 与超过 255 字符的名字，从不参与路径拼接；
//! - 允许的类型受控（文本 / Markdown / JSON / png / jpeg / webp / gif），空文件、超限文件、
//!   声明类型与真实内容不符（magic bytes、非法 UTF-8、损坏 JSON）一律拒绝；
//! - 读取时重新核对文件是普通文件、尺寸与 SHA-256 与元数据一致；文件缺失 / 被篡改 /
//!   `storage_key` 非法都返回错误（fail-closed），绝不返回空内容；
//! - 列表 / 详情 / 内容 / 删除 / 绑定都要求同时匹配 `tenant_id`、`user_id` 与 `session_id`；
//!   跨用户、跨租户、跨会话与不存在一律返回 `NotFound` / `None`，不泄漏存在性；
//! - 已绑定的附件不能再次绑定、不能删除（[`AttachmentError::Bound`] / [`AttachmentError::Conflict`]），
//!   消息被删除时外键把 `message_id` 置空（`state` 回到 `pending`）；
//! - 一条用户消息与它的附件绑定在同一个 IMMEDIATE 事务内完成（[`AttachmentVault::append_message_with_attachments`]）；
//!   把附件补绑到最近一条用户消息（[`AttachmentVault::bind_to_latest_user_message`]）同样原子，
//!   且只在该消息尚未有任何附件时允许；
//! - 删除会话会级联删除附件行并清理对应文件；`purge_orphan_files` 回收“文件存在但数据库无行”
//!   的残留文件（例如进程在写文件与落库之间崩溃）。
//!
//! 上限：单文件 512 KiB、每条消息最多 8 个附件、每条消息附件总字节 ≤ 1 MiB。

use std::collections::HashSet;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use rusqlite::{Connection, OptionalExtension, Row, TransactionBehavior, params};
use serde::Serialize;
use thiserror::Error;

use crate::media::validate_media_content;
use crate::model::{Message, SessionScope};
use crate::store::{SqliteStore, new_id, now_ms};

/// 允许上传的附件媒体类型（受控白名单）。
pub const ATTACHMENT_ALLOWED_TYPES: [&str; 7] = [
    "text/plain",
    "text/markdown",
    "application/json",
    "image/png",
    "image/jpeg",
    "image/webp",
    "image/gif",
];
/// 单个附件的字节上限（512 KiB；schema v18 的 CHECK 使用同一数值）。
pub const ATTACHMENT_MAX_BYTES: usize = 512 * 1024;
/// 一条用户消息最多绑定的附件个数。
pub const ATTACHMENTS_MAX_PER_MESSAGE: usize = 8;
/// 一条用户消息绑定的附件原始字节总和上限（1 MiB）。
pub const ATTACHMENTS_MAX_TOTAL_BYTES: usize = 1024 * 1024;
/// 附件展示文件名允许的最大字符数（trim 后）。
pub const ATTACHMENT_MAX_FILENAME_CHARS: usize = 255;
/// 附件 `storage_key` 允许的最大字符数。
pub const ATTACHMENT_STORAGE_KEY_MAX_CHARS: usize = 64;
/// 附件 id / 会话 id / 消息 id 允许的最大字符数。
pub const ATTACHMENT_ID_MAX_CHARS: usize = 128;

/// 附件仓储错误。内部细节只用于日志/测试，网关对外只映射为固定错误码。
#[derive(Debug, Error, PartialEq, Eq)]
pub enum AttachmentError {
    /// 调用方输入非法（文件名 / 类型 / 内容 / id / 附件列表 / 归属范围）。
    #[error("invalid attachment: {0}")]
    Invalid(String),
    /// 附件或关联的会话/消息超过大小上限。
    #[error("attachments exceed the limit of {limit} bytes")]
    TooLarge {
        /// 允许的最大字节数。
        limit: usize,
    },
    /// 会话、消息或附件不存在，或不属于当前作用域（不泄漏存在性）。
    #[error("attachment not found")]
    NotFound,
    /// 附件已经绑定到消息，不能删除或再次绑定。
    #[error("attachment is already bound to a message")]
    Bound,
    /// 绑定冲突（例如最近一条用户消息已经有附件）。
    #[error("attachment conflict: {0}")]
    Conflict(String),
    /// 存储状态不可用或损坏（文件缺失、摘要不符、非法 storage_key 等）。
    #[error("attachment storage is unavailable: {0}")]
    Storage(String),
    /// 附件目录 I/O 失败（不含调用方路径信息）。
    #[error("attachment storage I/O failed ({0})")]
    Io(String),
    /// SQLite 操作失败。
    #[error("attachment database operation failed ({0})")]
    Database(String),
}

/// 附件仓储结果别名。
pub type AttachmentResult<T> = Result<T, AttachmentError>;

/// 一条附件的元数据。
///
/// `storage_key` 是服务端磁盘布局的内部键，**不**序列化到 JSON；对外 API 只暴露 id /
/// 会话 / 绑定消息 / 文件名 / 类型 / 大小 / 摘要 / 创建时间 / 状态。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AttachmentRow {
    /// 服务端生成的 id（`att_` 前缀）。
    pub id: String,
    /// 所属会话 id。
    pub session_id: String,
    /// 绑定的消息 id；`None` 表示已上传未绑定（pending，孤儿清理候选）。
    pub message_id: Option<String>,
    /// 展示用文件名（已净化的不可信文本；从不作为磁盘路径）。
    pub filename: String,
    /// 附件媒体类型（[`ATTACHMENT_ALLOWED_TYPES`] 之一）。
    pub media_type: String,
    /// 字节数（1..=[`ATTACHMENT_MAX_BYTES`]）。
    pub size: u64,
    /// 内容 SHA-256（64 位小写十六进制）。
    pub sha256: String,
    /// 创建时间（Unix 毫秒）。
    pub created_at: i64,
    /// 绑定状态：`pending`（未绑定 / 孤儿）或 `bound`（已绑定消息）；由数据库生成。
    pub state: String,
    /// 服务端生成的 opaque 存储键（仅内部使用，不序列化）。
    #[serde(skip)]
    pub(crate) storage_key: String,
}

impl AttachmentRow {
    /// 服务端内部存储键；不得用作对外 API 字段或路径输入。
    pub fn storage_key(&self) -> &str {
        &self.storage_key
    }
}

/// 创建附件的输入。字节已由网关从严格校验的 base64 解码得到。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewAttachment {
    /// 客户端展示文件名；由仓储净化与校验。
    pub filename: String,
    /// 声明媒体类型；必须与真实内容匹配。
    pub media_type: String,
    /// 真实字节内容；由仓储校验上限、类型与摘要。
    pub bytes: Vec<u8>,
}

impl NewAttachment {
    /// 以文件名、声明类型与真实字节构造创建输入。
    pub fn new(filename: impl Into<String>, media_type: impl Into<String>, bytes: Vec<u8>) -> Self {
        Self {
            filename: filename.into(),
            media_type: media_type.into(),
            bytes,
        }
    }
}

/// 一次内容读取的真实结果：元数据 + 已校验的字节。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttachmentContent {
    /// 附件元数据。
    pub attachment: AttachmentRow,
    /// 与元数据摘要、尺寸一致的原始字节。
    pub bytes: Vec<u8>,
}

const SELECT_COLUMNS: &str = "id, session_id, message_id, filename, media_type, size, sha256, \
                              storage_key, created_at, state";

/// SQLite 元数据 + 服务端附件目录组成的附件仓储。
pub struct AttachmentVault {
    store: Arc<SqliteStore>,
    root: PathBuf,
}

impl AttachmentVault {
    /// 打开（或创建）服务端附件目录并绑定已迁移的 SQLite 存储。
    ///
    /// `root` 来自部署配置（网关的 `media_root` 下的 `attachments` 子目录），不是请求输入。
    /// 目录会被 `create_dir_all` 创建并 canonicalize；空路径、非目录或不可访问返回错误。
    pub fn open(store: Arc<SqliteStore>, root: impl AsRef<Path>) -> AttachmentResult<Self> {
        let root = root.as_ref();
        if root.as_os_str().is_empty() {
            return Err(AttachmentError::Invalid(
                "attachment root must not be empty".to_owned(),
            ));
        }
        fs::create_dir_all(root).map_err(io_error)?;
        let canonical = fs::canonicalize(root).map_err(io_error)?;
        let metadata = fs::symlink_metadata(&canonical).map_err(io_error)?;
        if !metadata.is_dir() {
            return Err(AttachmentError::Storage(
                "attachment root is not a directory".to_owned(),
            ));
        }
        Ok(Self {
            store,
            root: canonical,
        })
    }

    /// canonical 化的服务端附件目录（仅测试/诊断；不得返回给 API 调用方）。
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// 在指定会话下为当前 owner 创建附件：校验 → 写入真实字节 → 落库。
    ///
    /// 会话不存在 / 不属于该 owner+租户返回 [`AttachmentError::NotFound`]，此时不会写任何
    /// 文件。文件写入失败或落库失败时不会留下元数据行 / 孤儿文件。
    pub fn create(
        &self,
        scope: &SessionScope,
        session_id: &str,
        new: NewAttachment,
    ) -> AttachmentResult<AttachmentRow> {
        validate_scope(scope)?;
        validate_id(session_id, "session id")?;
        let filename = sanitize_filename(&new.filename)?;
        let media_type = validate_attachment_type(&new.media_type)?;
        validate_attachment_content(&media_type, &new.bytes)?;
        let size = new.bytes.len() as u64;
        let size_i64 = i64::try_from(size)
            .map_err(|_| AttachmentError::Invalid("size overflow".to_owned()))?;
        let sha256 = sha256_hex(&new.bytes);
        let id = format!("att_{}", new_id());
        let created_at = now_ms().max(0);
        let mut conn = lock_connection(&self.store)?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(database_error)?;
        ensure_session_in_scope(&tx, scope, session_id)?;
        let storage_key = write_blob(&self.root, &new.bytes)?;
        let inserted = (|| -> AttachmentResult<AttachmentRow> {
            tx.execute(
                "INSERT INTO attachments
                     (id, tenant_id, user_id, session_id, message_id, filename, media_type,
                      size, sha256, storage_key, created_at)
                 VALUES (?1, ?2, ?3, ?4, NULL, ?5, ?6, ?7, ?8, ?9, ?10)",
                params![
                    id,
                    scope.tenant_id(),
                    scope.owner_id(),
                    session_id,
                    filename,
                    media_type,
                    size_i64,
                    sha256,
                    storage_key,
                    created_at,
                ],
            )
            .map_err(database_error)?;
            let row = query_attachment(&tx, scope, session_id, &id)?.ok_or_else(|| {
                AttachmentError::Storage("attachment was not persisted".to_owned())
            })?;
            tx.commit().map_err(database_error)?;
            Ok(row)
        })();
        if inserted.is_err() {
            let _ = self.remove_blob(&storage_key);
        }
        inserted
    }

    /// 列出当前 owner 在 `session_id` 下的全部附件（含已绑定与未绑定），按创建顺序排列。
    ///
    /// 会话不存在 / 不属于当前 owner+租户返回 [`AttachmentError::NotFound`]。
    pub fn list(
        &self,
        scope: &SessionScope,
        session_id: &str,
    ) -> AttachmentResult<Vec<AttachmentRow>> {
        validate_scope(scope)?;
        validate_id(session_id, "session id")?;
        let conn = lock_connection(&self.store)?;
        ensure_session_in_scope(&conn, scope, session_id)?;
        let sql = format!(
            "SELECT {SELECT_COLUMNS} FROM attachments
             WHERE tenant_id = ?1 AND user_id = ?2 AND session_id = ?3
             ORDER BY created_at ASC, rowid ASC"
        );
        let mut stmt = conn.prepare(&sql).map_err(database_error)?;
        let rows = stmt
            .query_map(
                params![scope.tenant_id(), scope.owner_id(), session_id],
                attachment_from_row,
            )
            .map_err(database_error)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(database_error)?;
        Ok(rows)
    }

    /// 读取当前 owner 在 `session_id` 下的一条附件元数据；不存在 / 越权返回 `Ok(None)`。
    pub fn get(
        &self,
        scope: &SessionScope,
        session_id: &str,
        id: &str,
    ) -> AttachmentResult<Option<AttachmentRow>> {
        validate_scope(scope)?;
        validate_id(session_id, "session id")?;
        validate_id(id, "attachment id")?;
        let conn = lock_connection(&self.store)?;
        ensure_session_in_scope(&conn, scope, session_id)?;
        query_attachment(&conn, scope, session_id, id)
    }

    /// 读取当前 owner 的真实附件内容；不存在 / 越权返回 `Ok(None)`。
    ///
    /// 行存在但文件缺失、不是普通文件、尺寸或摘要不符、`storage_key` 被篡改或内容校验失败
    /// 一律返回错误（fail-closed），不会返回空字节。
    pub fn read_content(
        &self,
        scope: &SessionScope,
        session_id: &str,
        id: &str,
    ) -> AttachmentResult<Option<AttachmentContent>> {
        let Some(attachment) = self.get(scope, session_id, id)? else {
            return Ok(None);
        };
        let path = self.blob_path(&attachment.storage_key)?;
        let metadata = match fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Err(AttachmentError::Storage(
                    "attachment content file is missing".to_owned(),
                ));
            }
            Err(error) => return Err(io_error(error)),
        };
        if !metadata.file_type().is_file() {
            return Err(AttachmentError::Storage(
                "attachment content is not a regular file".to_owned(),
            ));
        }
        if metadata.len() != attachment.size {
            return Err(AttachmentError::Storage(
                "attachment content size does not match metadata".to_owned(),
            ));
        }
        let bytes = fs::read(&path).map_err(io_error)?;
        if bytes.len() as u64 != attachment.size {
            return Err(AttachmentError::Storage(
                "attachment content size does not match metadata".to_owned(),
            ));
        }
        if sha256_hex(&bytes) != attachment.sha256 {
            return Err(AttachmentError::Storage(
                "attachment content digest does not match metadata".to_owned(),
            ));
        }
        validate_attachment_content(&attachment.media_type, &bytes).map_err(|_| {
            AttachmentError::Storage("stored attachment content is invalid".to_owned())
        })?;
        Ok(Some(AttachmentContent { attachment, bytes }))
    }

    /// 删除当前 owner 的**未绑定**附件：先删文件，再删数据库行。
    ///
    /// 返回 `Ok(false)` 表示不存在 / 越权（不触碰任何文件）；已绑定返回
    /// [`AttachmentError::Bound`] 且不删除任何东西。
    pub fn delete(
        &self,
        scope: &SessionScope,
        session_id: &str,
        id: &str,
    ) -> AttachmentResult<bool> {
        validate_scope(scope)?;
        validate_id(session_id, "session id")?;
        validate_id(id, "attachment id")?;
        let mut conn = lock_connection(&self.store)?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(database_error)?;
        let Some(row) = query_attachment(&tx, scope, session_id, id)? else {
            return Ok(false);
        };
        if row.message_id.is_some() {
            return Err(AttachmentError::Bound);
        }
        let path = self.blob_path(&row.storage_key)?;
        match fs::symlink_metadata(&path) {
            Ok(metadata) => {
                if !metadata.file_type().is_file() {
                    return Err(AttachmentError::Storage(
                        "attachment content is not a regular file".to_owned(),
                    ));
                }
                fs::remove_file(&path).map_err(io_error)?;
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(io_error(error)),
        }
        let deleted = tx
            .execute(
                "DELETE FROM attachments
                 WHERE id = ?1 AND tenant_id = ?2 AND user_id = ?3 AND session_id = ?4
                   AND message_id IS NULL",
                params![id, scope.tenant_id(), scope.owner_id(), session_id],
            )
            .map_err(database_error)?;
        tx.commit().map_err(database_error)?;
        Ok(deleted > 0)
    }

    /// 删除当前 owner 的会话，并清理该会话全部附件的磁盘文件。
    ///
    /// 行随外键级联删除；文件在事务提交后删除。返回 `false` 表示会话不存在 / 越权。
    /// 文件删除失败的残留由 [`AttachmentVault::purge_orphan_files`] 回收。
    pub fn delete_session(&self, scope: &SessionScope, session_id: &str) -> AttachmentResult<bool> {
        validate_scope(scope)?;
        validate_id(session_id, "session id")?;
        let mut conn = lock_connection(&self.store)?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(database_error)?;
        let exists: i64 = tx
            .query_row(
                "SELECT COUNT(*) FROM sessions
                 WHERE id = ?1 AND owner_id = ?2 AND tenant_id = ?3",
                params![session_id, scope.owner_id(), scope.tenant_id()],
                |row| row.get(0),
            )
            .map_err(database_error)?;
        if exists == 0 {
            return Ok(false);
        }
        let keys = {
            let mut stmt = tx
                .prepare(
                    "SELECT storage_key FROM attachments
                     WHERE tenant_id = ?1 AND user_id = ?2 AND session_id = ?3",
                )
                .map_err(database_error)?;
            let rows = stmt
                .query_map(
                    params![scope.tenant_id(), scope.owner_id(), session_id],
                    |row| row.get::<_, String>(0),
                )
                .map_err(database_error)?
                .collect::<rusqlite::Result<Vec<_>>>()
                .map_err(database_error)?;
            rows
        };
        let deleted = tx
            .execute(
                "DELETE FROM sessions WHERE id = ?1 AND owner_id = ?2 AND tenant_id = ?3",
                params![session_id, scope.owner_id(), scope.tenant_id()],
            )
            .map_err(database_error)?;
        tx.commit().map_err(database_error)?;
        for key in keys {
            if self.remove_blob(&key).is_err() {
                // 残留文件由 purge_orphan_files 兜底；这里不把已完成的会话删除报成失败。
            }
        }
        Ok(deleted > 0)
    }

    /// 回收附件目录里“文件存在但数据库没有任何行引用”的残留文件，返回删除个数。
    ///
    /// 只处理文件名以 `att_` 开头的普通文件；其它文件（例如共享目录里的无关文件）不动。
    /// 整个扫描持有存储连接锁，进程内并发的 create / delete 不会在“写文件”与“落库”之间被误删。
    pub fn purge_orphan_files(&self) -> AttachmentResult<usize> {
        let conn = lock_connection(&self.store)?;
        let mut removed = 0usize;
        let entries = match fs::read_dir(&self.root) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(0),
            Err(error) => return Err(io_error(error)),
        };
        for entry in entries {
            let entry = entry.map_err(io_error)?;
            let file_name = entry.file_name();
            let Some(name) = file_name.to_str() else {
                continue;
            };
            if !name.starts_with("att_") || validate_storage_key(name).is_err() {
                continue;
            }
            let metadata = entry.metadata().map_err(io_error)?;
            if !metadata.file_type().is_file() {
                continue;
            }
            let referenced: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM attachments WHERE storage_key = ?1",
                    params![name],
                    |row| row.get(0),
                )
                .map_err(database_error)?;
            if referenced == 0 {
                fs::remove_file(entry.path()).map_err(io_error)?;
                removed += 1;
            }
        }
        Ok(removed)
    }

    /// 原子地追加一条 `role=user` 消息并把给定附件绑定到它。
    ///
    /// `content` 是**已包含附件上下文**的最终消息正文（由网关渲染）；`metadata` 是写入
    /// `messages.metadata` 的 JSON 对象文本（携带附件元数据，供历史 DTO 投影）。事务内校验：
    /// 会话属于该 scope、附件全部属于该 scope+会话且仍未绑定、个数/总字节不超限、消息 id
    /// 不冲突；任一失败全部回滚，不留下消息或绑定。返回落库后的消息。
    pub fn append_message_with_attachments(
        &self,
        scope: &SessionScope,
        session_id: &str,
        message_id: &str,
        content: &str,
        metadata: Option<&str>,
        attachment_ids: &[String],
    ) -> AttachmentResult<Message> {
        validate_scope(scope)?;
        validate_id(session_id, "session id")?;
        validate_id(message_id, "message id")?;
        validate_attachment_ids(attachment_ids)?;
        if content.trim().is_empty() {
            return Err(AttachmentError::Invalid(
                "message content must not be blank".to_owned(),
            ));
        }
        let metadata = validate_metadata(metadata)?;
        let mut conn = lock_connection(&self.store)?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(database_error)?;
        ensure_session_in_scope(&tx, scope, session_id)?;
        let rows = load_bindable(&tx, scope, session_id, attachment_ids)?;
        let now = now_ms().max(0);
        let touched = tx
            .execute(
                "UPDATE sessions SET updated_at = ?2
                 WHERE id = ?1 AND owner_id = ?3 AND tenant_id = ?4",
                params![session_id, now, scope.owner_id(), scope.tenant_id()],
            )
            .map_err(database_error)?;
        if touched == 0 {
            return Err(AttachmentError::NotFound);
        }
        let seq: i64 = tx
            .query_row(
                "SELECT COALESCE(MAX(seq), 0) + 1 FROM messages WHERE session_id = ?1",
                params![session_id],
                |row| row.get(0),
            )
            .map_err(database_error)?;
        tx.execute(
            "INSERT INTO messages (id, session_id, seq, role, content, created_at, metadata)
             VALUES (?1, ?2, ?3, 'user', ?4, ?5, ?6)",
            params![message_id, session_id, seq, content, now, metadata],
        )
        .map_err(database_error)?;
        bind_rows(&tx, scope, session_id, message_id, &rows)?;
        tx.commit().map_err(database_error)?;
        Ok(Message {
            id: message_id.to_owned(),
            session_id: session_id.to_owned(),
            seq,
            role: "user".to_owned(),
            content: content.to_owned(),
            created_at: now,
            metadata,
        })
    }

    /// 原子地把附件绑定到会话里**最近一条 `role=user` 消息**，并把 `content_suffix` 追加到
    /// 该消息正文、把 `metadata` 合并进 `messages.metadata`。
    ///
    /// 只在该消息当前没有任何已绑定附件（且 metadata 未声明附件）时允许；否则返回
    /// [`AttachmentError::Conflict`]，不修改任何东西。保存后的消息正文就是之后发给 Provider
    /// 的历史正文，因此内容保持一致。返回更新后的消息。
    pub fn bind_to_latest_user_message(
        &self,
        scope: &SessionScope,
        session_id: &str,
        attachment_ids: &[String],
        content_suffix: &str,
        metadata: Option<&str>,
    ) -> AttachmentResult<Message> {
        validate_scope(scope)?;
        validate_id(session_id, "session id")?;
        validate_attachment_ids(attachment_ids)?;
        if content_suffix.is_empty() {
            return Err(AttachmentError::Invalid(
                "attachment context must not be empty".to_owned(),
            ));
        }
        let new_metadata = validate_metadata(metadata)?.ok_or_else(|| {
            AttachmentError::Invalid("attachment metadata must not be empty".to_owned())
        })?;
        let mut conn = lock_connection(&self.store)?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(database_error)?;
        ensure_session_in_scope(&tx, scope, session_id)?;
        let latest = tx
            .query_row(
                "SELECT id, session_id, seq, role, content, created_at, metadata
                 FROM messages
                 WHERE session_id = ?1 AND role = 'user'
                 ORDER BY seq DESC LIMIT 1",
                params![session_id],
                message_from_row,
            )
            .optional()
            .map_err(database_error)?
            .ok_or(AttachmentError::NotFound)?;
        let already_bound: i64 = tx
            .query_row(
                "SELECT COUNT(*) FROM attachments WHERE message_id = ?1",
                params![latest.id],
                |row| row.get(0),
            )
            .map_err(database_error)?;
        if already_bound > 0 {
            return Err(AttachmentError::Conflict(
                "the latest user message already has attachments".to_owned(),
            ));
        }
        if let Some(existing) = latest.metadata.as_deref()
            && let Ok(value) = serde_json::from_str::<serde_json::Value>(existing)
            && value
                .get("attachments")
                .and_then(serde_json::Value::as_array)
                .is_some_and(|items| !items.is_empty())
        {
            return Err(AttachmentError::Conflict(
                "the latest user message already has attachments".to_owned(),
            ));
        }
        let rows = load_bindable(&tx, scope, session_id, attachment_ids)?;
        let combined_content = format!("{}{}", latest.content, content_suffix);
        let combined_metadata = match latest.metadata.as_deref() {
            None => new_metadata,
            Some(old) => merge_metadata_objects(old, &new_metadata)?,
        };
        tx.execute(
            "UPDATE messages SET content = ?2, metadata = ?3 WHERE id = ?1",
            params![latest.id, combined_content, combined_metadata],
        )
        .map_err(database_error)?;
        bind_rows(&tx, scope, session_id, &latest.id, &rows)?;
        let now = now_ms().max(0);
        tx.execute(
            "UPDATE sessions SET updated_at = ?2
             WHERE id = ?1 AND owner_id = ?3 AND tenant_id = ?4",
            params![session_id, now, scope.owner_id(), scope.tenant_id()],
        )
        .map_err(database_error)?;
        tx.commit().map_err(database_error)?;
        Ok(Message {
            id: latest.id,
            session_id: latest.session_id,
            seq: latest.seq,
            role: latest.role,
            content: combined_content,
            created_at: latest.created_at,
            metadata: Some(combined_metadata),
        })
    }

    // ---------------------------------------------------------------- 内部

    fn blob_path(&self, storage_key: &str) -> AttachmentResult<PathBuf> {
        validate_storage_key(storage_key)?;
        Ok(self.root.join(storage_key))
    }

    fn remove_blob(&self, storage_key: &str) -> AttachmentResult<()> {
        let path = self.blob_path(storage_key)?;
        match fs::remove_file(&path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(io_error(error)),
        }
    }
}

// ------------------------------------------------------------------ validation

fn validate_scope(scope: &SessionScope) -> AttachmentResult<()> {
    if scope.owner_id().trim().is_empty() {
        return Err(AttachmentError::Invalid(
            "attachment owner user_id must not be blank".to_owned(),
        ));
    }
    if scope.tenant_id() <= 0 {
        return Err(AttachmentError::Invalid(format!(
            "tenant_id must be positive, got {}",
            scope.tenant_id()
        )));
    }
    Ok(())
}

fn validate_id(id: &str, label: &str) -> AttachmentResult<()> {
    if id.trim().is_empty() {
        return Err(AttachmentError::Invalid(format!(
            "{label} must not be blank"
        )));
    }
    if id.len() > ATTACHMENT_ID_MAX_CHARS {
        return Err(AttachmentError::Invalid(format!(
            "{label} exceeds {ATTACHMENT_ID_MAX_CHARS} characters"
        )));
    }
    if id.contains('\0') {
        return Err(AttachmentError::Invalid(format!(
            "{label} must not contain NUL"
        )));
    }
    Ok(())
}

fn validate_attachment_ids(attachment_ids: &[String]) -> AttachmentResult<()> {
    if attachment_ids.is_empty() {
        return Err(AttachmentError::Invalid(
            "at least one attachment id is required".to_owned(),
        ));
    }
    if attachment_ids.len() > ATTACHMENTS_MAX_PER_MESSAGE {
        return Err(AttachmentError::Invalid(format!(
            "a message may bind at most {ATTACHMENTS_MAX_PER_MESSAGE} attachments"
        )));
    }
    let mut seen = HashSet::with_capacity(attachment_ids.len());
    for id in attachment_ids {
        validate_id(id, "attachment id")?;
        if !seen.insert(id.as_str()) {
            return Err(AttachmentError::Invalid(
                "attachment ids must be unique".to_owned(),
            ));
        }
    }
    Ok(())
}

/// 净化展示文件名：只保留最后一段路径成分，去掉控制字符，trim 后校验。
fn sanitize_filename(raw: &str) -> AttachmentResult<String> {
    let base = raw.rsplit(['/', '\\']).next().unwrap_or(raw);
    let cleaned: String = base
        .chars()
        .filter(|ch| *ch != '\0' && !ch.is_control())
        .collect();
    let cleaned = cleaned.trim();
    if cleaned.is_empty() || cleaned == "." || cleaned == ".." {
        return Err(AttachmentError::Invalid(
            "attachment filename must not be blank".to_owned(),
        ));
    }
    if cleaned.chars().count() > ATTACHMENT_MAX_FILENAME_CHARS {
        return Err(AttachmentError::Invalid(format!(
            "attachment filename exceeds {ATTACHMENT_MAX_FILENAME_CHARS} characters"
        )));
    }
    Ok(cleaned.to_owned())
}

fn validate_attachment_type(raw: &str) -> AttachmentResult<String> {
    let media_type = raw.trim();
    if !ATTACHMENT_ALLOWED_TYPES.contains(&media_type) {
        return Err(AttachmentError::Invalid(
            "attachment media type is not supported".to_owned(),
        ));
    }
    Ok(media_type.to_owned())
}

fn validate_storage_key(storage_key: &str) -> AttachmentResult<()> {
    if storage_key.len() > ATTACHMENT_STORAGE_KEY_MAX_CHARS {
        return Err(AttachmentError::Storage(
            "invalid attachment storage key".to_owned(),
        ));
    }
    if !storage_key.starts_with("att_") {
        return Err(AttachmentError::Storage(
            "invalid attachment storage key".to_owned(),
        ));
    }
    if !storage_key
        .chars()
        .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '_')
    {
        return Err(AttachmentError::Storage(
            "invalid attachment storage key".to_owned(),
        ));
    }
    Ok(())
}

/// 校验真实字节是否与声明类型一致（大小、magic bytes、结构与 UTF-8 / JSON 有效性）。
///
/// 这是有限的格式哨兵，不是图片解码器或杀毒引擎：不校验像素/压缩数据是否可完整解码，
/// 也不做任何解压（声明类型之外不做内容猜测）。
pub fn validate_attachment_content(media_type: &str, bytes: &[u8]) -> AttachmentResult<()> {
    if bytes.is_empty() {
        return Err(AttachmentError::Invalid(
            "attachment content must not be empty".to_owned(),
        ));
    }
    if bytes.len() > ATTACHMENT_MAX_BYTES {
        return Err(AttachmentError::TooLarge {
            limit: ATTACHMENT_MAX_BYTES,
        });
    }
    match media_type {
        "text/markdown" => {
            if !is_safe_text(bytes) {
                return Err(AttachmentError::Invalid(
                    "attachment content is not valid UTF-8 text".to_owned(),
                ));
            }
            Ok(())
        }
        "application/json" => {
            let Ok(text) = std::str::from_utf8(bytes) else {
                return Err(AttachmentError::Invalid(
                    "JSON attachment is not valid UTF-8".to_owned(),
                ));
            };
            serde_json::from_str::<serde_json::Value>(text)
                .map(|_| ())
                .map_err(|_| {
                    AttachmentError::Invalid("attachment content is not valid JSON".to_owned())
                })
        }
        "text/plain" | "image/png" | "image/jpeg" | "image/webp" | "image/gif" => {
            validate_media_content(media_type, bytes).map_err(|error| match error {
                crate::media::MediaError::TooLarge { limit } => AttachmentError::TooLarge { limit },
                _ => AttachmentError::Invalid(
                    "attachment content does not match the declared media type".to_owned(),
                ),
            })
        }
        _ => Err(AttachmentError::Invalid(
            "attachment media type is not supported".to_owned(),
        )),
    }
}

/// 合法 UTF-8，且除 `\n` / `\r` / `\t` 外没有控制字符或 NUL。
fn is_safe_text(bytes: &[u8]) -> bool {
    let Ok(text) = std::str::from_utf8(bytes) else {
        return false;
    };
    !text
        .chars()
        .any(|ch| ch == '\0' || (ch.is_control() && ch != '\n' && ch != '\r' && ch != '\t'))
}

fn validate_metadata(metadata: Option<&str>) -> AttachmentResult<Option<String>> {
    match metadata {
        None => Ok(None),
        Some(raw) => {
            let value: serde_json::Value = serde_json::from_str(raw).map_err(|_| {
                AttachmentError::Invalid("message metadata must be valid JSON".to_owned())
            })?;
            if !value.is_object() {
                return Err(AttachmentError::Invalid(
                    "message metadata must be a JSON object".to_owned(),
                ));
            }
            Ok(Some(raw.to_owned()))
        }
    }
}

fn merge_metadata_objects(old: &str, new: &str) -> AttachmentResult<String> {
    let mut old_value: serde_json::Value = serde_json::from_str(old).map_err(|_| {
        AttachmentError::Invalid("existing message metadata is not valid JSON".to_owned())
    })?;
    let new_value: serde_json::Value = serde_json::from_str(new).map_err(|_| {
        AttachmentError::Invalid("new message metadata is not valid JSON".to_owned())
    })?;
    let (Some(old_map), Some(new_map)) = (old_value.as_object_mut(), new_value.as_object()) else {
        return Err(AttachmentError::Invalid(
            "message metadata must be a JSON object".to_owned(),
        ));
    };
    for (key, value) in new_map {
        old_map.insert(key.clone(), value.clone());
    }
    serde_json::to_string(&old_value)
        .map_err(|_| AttachmentError::Invalid("message metadata is not serializable".to_owned()))
}

// ------------------------------------------------------------------ database

fn ensure_session_in_scope(
    conn: &Connection,
    scope: &SessionScope,
    session_id: &str,
) -> AttachmentResult<()> {
    let exists: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM sessions
             WHERE id = ?1 AND owner_id = ?2 AND tenant_id = ?3",
            params![session_id, scope.owner_id(), scope.tenant_id()],
            |row| row.get(0),
        )
        .map_err(database_error)?;
    if exists == 0 {
        Err(AttachmentError::NotFound)
    } else {
        Ok(())
    }
}

fn query_attachment(
    conn: &Connection,
    scope: &SessionScope,
    session_id: &str,
    id: &str,
) -> AttachmentResult<Option<AttachmentRow>> {
    let sql = format!(
        "SELECT {SELECT_COLUMNS} FROM attachments
         WHERE id = ?1 AND tenant_id = ?2 AND user_id = ?3 AND session_id = ?4"
    );
    conn.query_row(
        &sql,
        params![id, scope.tenant_id(), scope.owner_id(), session_id],
        attachment_from_row,
    )
    .optional()
    .map_err(database_error)
}

/// 读取并校验要绑定的附件行：全部属于同一 scope+会话、全部仍未绑定、总字节不超限。
fn load_bindable(
    tx: &rusqlite::Transaction<'_>,
    scope: &SessionScope,
    session_id: &str,
    attachment_ids: &[String],
) -> AttachmentResult<Vec<AttachmentRow>> {
    let mut rows = Vec::with_capacity(attachment_ids.len());
    let mut total: u64 = 0;
    for id in attachment_ids {
        let row = query_attachment(tx, scope, session_id, id)?.ok_or(AttachmentError::NotFound)?;
        if row.message_id.is_some() {
            return Err(AttachmentError::Bound);
        }
        total = total
            .checked_add(row.size)
            .ok_or(AttachmentError::TooLarge {
                limit: ATTACHMENTS_MAX_TOTAL_BYTES,
            })?;
        rows.push(row);
    }
    if total > ATTACHMENTS_MAX_TOTAL_BYTES as u64 {
        return Err(AttachmentError::TooLarge {
            limit: ATTACHMENTS_MAX_TOTAL_BYTES,
        });
    }
    Ok(rows)
}

fn bind_rows(
    tx: &rusqlite::Transaction<'_>,
    scope: &SessionScope,
    session_id: &str,
    message_id: &str,
    rows: &[AttachmentRow],
) -> AttachmentResult<()> {
    for row in rows {
        let changed = tx
            .execute(
                "UPDATE attachments SET message_id = ?1
                 WHERE id = ?2 AND tenant_id = ?3 AND user_id = ?4 AND session_id = ?5
                   AND message_id IS NULL",
                params![
                    message_id,
                    row.id,
                    scope.tenant_id(),
                    scope.owner_id(),
                    session_id
                ],
            )
            .map_err(database_error)?;
        if changed != 1 {
            return Err(AttachmentError::Conflict(
                "attachment changed while it was being bound".to_owned(),
            ));
        }
    }
    Ok(())
}

fn attachment_from_row(row: &Row<'_>) -> rusqlite::Result<AttachmentRow> {
    let size: i64 = row.get(5)?;
    Ok(AttachmentRow {
        id: row.get(0)?,
        session_id: row.get(1)?,
        message_id: row.get(2)?,
        filename: row.get(3)?,
        media_type: row.get(4)?,
        size: u64::try_from(size).unwrap_or(0),
        sha256: row.get(6)?,
        storage_key: row.get(7)?,
        created_at: row.get(8)?,
        state: row.get(9)?,
    })
}

fn message_from_row(row: &Row<'_>) -> rusqlite::Result<Message> {
    Ok(Message {
        id: row.get(0)?,
        session_id: row.get(1)?,
        seq: row.get(2)?,
        role: row.get(3)?,
        content: row.get(4)?,
        created_at: row.get(5)?,
        metadata: row.get(6)?,
    })
}

// ------------------------------------------------------------------ blob I/O

fn write_blob(root: &Path, bytes: &[u8]) -> AttachmentResult<String> {
    for _ in 0..8 {
        let key = format!("att_{}", new_id());
        let path = root.join(&key);
        match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(mut file) => {
                if let Err(error) = file.write_all(bytes).and_then(|_| file.sync_all()) {
                    drop(file);
                    let _ = fs::remove_file(&path);
                    return Err(io_error(error));
                }
                return Ok(key);
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(io_error(error)),
        }
    }
    Err(AttachmentError::Storage(
        "could not allocate an attachment storage key".to_owned(),
    ))
}

// ------------------------------------------------------------------ sha256

const SHA256_K: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

/// 计算 SHA-256 的小写十六进制摘要（本 crate 不依赖 `sha2`，与 media 模块同一实现）。
pub(crate) fn sha256_hex(data: &[u8]) -> String {
    let mut state: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];
    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut padded = Vec::with_capacity(data.len() + 72);
    padded.extend_from_slice(data);
    padded.push(0x80);
    while padded.len() % 64 != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());
    for chunk in padded.as_chunks::<64>().0.iter() {
        let mut w = [0u32; 64];
        for (index, word) in w.iter_mut().take(16).enumerate() {
            let start = index * 4;
            *word = u32::from_be_bytes([
                chunk[start],
                chunk[start + 1],
                chunk[start + 2],
                chunk[start + 3],
            ]);
        }
        for index in 16..64 {
            let s0 = w[index - 15].rotate_right(7)
                ^ w[index - 15].rotate_right(18)
                ^ (w[index - 15] >> 3);
            let s1 = w[index - 2].rotate_right(17)
                ^ w[index - 2].rotate_right(19)
                ^ (w[index - 2] >> 10);
            w[index] = w[index - 16]
                .wrapping_add(s0)
                .wrapping_add(w[index - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = state;
        for index in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(SHA256_K[index])
                .wrapping_add(w[index]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);
            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }
        state[0] = state[0].wrapping_add(a);
        state[1] = state[1].wrapping_add(b);
        state[2] = state[2].wrapping_add(c);
        state[3] = state[3].wrapping_add(d);
        state[4] = state[4].wrapping_add(e);
        state[5] = state[5].wrapping_add(f);
        state[6] = state[6].wrapping_add(g);
        state[7] = state[7].wrapping_add(h);
    }
    let mut out = String::with_capacity(64);
    for word in state {
        out.push_str(&format!("{word:08x}"));
    }
    out
}

// ------------------------------------------------------------------ misc

fn lock_connection(store: &SqliteStore) -> AttachmentResult<std::sync::MutexGuard<'_, Connection>> {
    store.lock().map_err(|error| match error {
        crate::error::StoreError::LockPoisoned => {
            AttachmentError::Storage("attachment store lock is poisoned".to_owned())
        }
        other => database_error(other),
    })
}

fn database_error(error: impl ToString) -> AttachmentError {
    AttachmentError::Database(error.to_string())
}

fn io_error(error: io::Error) -> AttachmentError {
    AttachmentError::Io(error.kind().to_string())
}
