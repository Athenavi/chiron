//! 按 `(tenant_id, user_id)` 隔离的媒体资产仓储（schema v12）。
//!
//! 第一切片把**元数据**（文件名、媒体类型、字节数、SHA-256、服务端存储键、时间）写入
//! `media_assets`，把**真实字节**写入服务端配置的媒体目录（[`MediaVault::open`] 的 root）。
//! 数据库里从不保存 base64 字符串，也从不保存客户端文件名拼出的路径：
//! - 磁盘文件名是服务端生成的 opaque `storage_key`（`blob_` + 随机十六进制），由
//!   `create_new` 独占创建、写完再落库；写文件失败不会留下元数据行；
//! - 客户端 `filename` 只作为展示文本保存（trim，1..=255 字符；拒绝 `/`、`\\`、NUL 与
//!   控制字符），从不参与路径拼接；
//! - 列表、详情、内容读取与删除 SQL 都同时匹配 `tenant_id` 与 `user_id`；跨用户 / 跨租户
//!   与不存在一律返回 `None` / `false` / `NotFound`，不泄漏存在性；
//! - 内容校验在创建时强制执行：大小 1..=512 KiB、声明类型限于 png / jpeg / webp / gif /
//!   text/plain、magic bytes 必须与声明类型一致、JPEG/WebP/GIF/PNG 校验结构标记、text/plain
//!   必须是合法 UTF-8 且不含 NUL/控制字符、拒绝明显伪装成 HTML/SVG/XML 文本的内容；
//! - 读取时重新计算 SHA-256 并与数据库比对，同时核对文件尺寸与类型；数据库行存在但文件
//!   缺失、不是普通文件（符号链接）、尺寸或摘要不符、`storage_key` 被篡改为越界路径时
//!   一律返回错误（fail-closed），绝不返回空内容或跳过；
//! - 删除顺序是**先删文件、后删数据库行**：文件删除失败则行保留并返回错误（重试安全）；
//!   文件删除成功但数据库删除失败时行仍保留，此后读取 fail-closed，重试删除即可清掉行；
//!   文件已不存在时删除仍会清掉行；不存在的 / 他人的 id 不触碰任何文件；
//! - 仓库只校验与持久化，不做图片解码/转码、缩略图或缩略图缓存；
//! - SQLite 行读回时会重新校验字段，损坏行按错误处理而不是跳过或当成空列表。
//!
//! 上限：单文件 512 KiB、文件名 255 字符、列表每页 1..=100。

use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use rusqlite::types::{Type, Value};
use rusqlite::{Connection, OptionalExtension, Row, params, params_from_iter};
use serde::Serialize;
use thiserror::Error;

use crate::store::{SqliteStore, new_id, now_ms};

/// 允许上传的媒体类型（顺序即 UI 展示顺序）。
pub const MEDIA_ALLOWED_TYPES: [&str; 5] = [
    "image/png",
    "image/jpeg",
    "image/webp",
    "image/gif",
    "text/plain",
];
/// 单个媒体资产的字节上限（512 KiB；schema v12 的 CHECK 使用同一数值）。
pub const MEDIA_MAX_BYTES: usize = 512 * 1024;
/// 文件名允许的最大字符数（Unicode 标量值，trim 后）。
pub const MEDIA_MAX_FILENAME_CHARS: usize = 255;
/// 列表分页 `limit` 的默认值。
pub const MEDIA_DEFAULT_PAGE_LIMIT: u32 = 20;
/// 列表分页 `limit` 的最大值。
pub const MEDIA_PAGE_MAX_LIMIT: u32 = 100;
/// `storage_key` 允许的最大字符数（schema v12 的 CHECK 使用同一数值）。
pub const MEDIA_STORAGE_KEY_MAX_CHARS: usize = 64;

/// 媒体资产归属范围：已认证用户的 `user_id` + `tenant_id`。
///
/// 两个字段都在仓储调用时校验：用户 id 不能为空白、租户必须为正，否则返回
/// [`MediaError::Invalid`]（fail-closed）。
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct MediaOwner {
    user_id: String,
    tenant_id: i64,
}

impl MediaOwner {
    /// 构造归属范围；实际校验发生在仓储调用时。
    pub fn new(user_id: impl Into<String>, tenant_id: i64) -> Self {
        Self {
            user_id: user_id.into(),
            tenant_id,
        }
    }

    /// 用户 id。
    pub fn user_id(&self) -> &str {
        &self.user_id
    }

    /// 租户 id。
    pub fn tenant_id(&self) -> i64 {
        self.tenant_id
    }
}

/// 一条媒体资产的元数据。
///
/// `storage_key` 是服务端磁盘布局的内部键，**不**序列化到 JSON；对外 API 只暴露 id /
/// 文件名 / 类型 / 大小 / 摘要 / 创建时间。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MediaAsset {
    /// 服务端生成的 id（`media_` 前缀）。
    pub id: String,
    /// 展示用文件名（trim 后的不可信文本；从不作为磁盘路径）。
    pub filename: String,
    /// 媒体类型（[`MEDIA_ALLOWED_TYPES`] 之一）。
    pub media_type: String,
    /// 字节数（1..=[`MEDIA_MAX_BYTES`]）。
    pub size: u64,
    /// 内容 SHA-256（64 位小写十六进制）。
    pub sha256: String,
    /// 服务端生成的 opaque 存储键（仅内部使用，不序列化）。
    #[serde(skip)]
    pub(crate) storage_key: String,
    /// 创建时间（Unix 毫秒）。
    pub created_at: i64,
}

impl MediaAsset {
    /// 服务端内部存储键；不得用作对外 API 字段或路径输入。
    pub fn storage_key(&self) -> &str {
        &self.storage_key
    }
}

/// 创建媒体资产的输入。字节已经由网关从严格校验的 base64 解码得到。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewMedia {
    /// 客户端展示文件名；由仓储 trim 与校验。
    pub filename: String,
    /// 声明媒体类型；必须与内容 sniff 一致。
    pub media_type: String,
    /// 真实字节内容；由仓储校验上限、类型与摘要。
    pub bytes: Vec<u8>,
}

impl NewMedia {
    /// 以文件名、声明类型与真实字节构造创建输入。
    pub fn new(filename: impl Into<String>, media_type: impl Into<String>, bytes: Vec<u8>) -> Self {
        Self {
            filename: filename.into(),
            media_type: media_type.into(),
            bytes,
        }
    }
}

/// 列表查询：分页 + 可选的真实媒体类型筛选。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaQuery {
    /// 每页数量（1..=100）。
    pub limit: u32,
    /// 跳过的条数（非负）。
    pub offset: u32,
    /// 可选筛选：必须是 [`MEDIA_ALLOWED_TYPES`] 之一。
    pub media_type: Option<String>,
}

impl Default for MediaQuery {
    fn default() -> Self {
        Self {
            limit: MEDIA_DEFAULT_PAGE_LIMIT,
            offset: 0,
            media_type: None,
        }
    }
}

impl MediaQuery {
    /// 默认查询（20 条、无类型筛选）。
    pub fn new() -> Self {
        Self::default()
    }

    /// 设置分页。
    pub fn with_pagination(mut self, limit: u32, offset: u32) -> Self {
        self.limit = limit;
        self.offset = offset;
        self
    }

    /// 设置媒体类型筛选（`None` 或空白视为不过滤）。
    pub fn with_media_type(mut self, media_type: Option<&str>) -> Self {
        self.media_type = media_type.map(str::to_owned);
        self
    }
}

/// 一页媒体资产（按创建时间倒序）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaPage {
    /// 当前页条目。
    pub items: Vec<MediaAsset>,
    /// 符合筛选条件的总条数。
    pub total: u64,
    /// 请求的每页数量。
    pub limit: u32,
    /// 请求的跳过条数。
    pub offset: u32,
}

impl MediaPage {
    /// 当前页之后是否还有数据。
    pub fn has_more(&self) -> bool {
        !self.items.is_empty() && u64::from(self.offset) + (self.items.len() as u64) < self.total
    }
}

/// 一次内容读取的真实结果：元数据 + 已校验的字节。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaContent {
    /// 资产元数据。
    pub asset: MediaAsset,
    /// 与元数据摘要、尺寸一致的原始字节。
    pub bytes: Vec<u8>,
}

/// 媒体仓储错误。内部细节只用于日志/测试，网关对外只映射为固定错误码。
#[derive(Debug, Error, PartialEq, Eq)]
pub enum MediaError {
    /// 调用方输入非法（文件名 / 类型 / 内容 / 分页 / 归属范围）。
    #[error("invalid media: {0}")]
    Invalid(String),
    /// 内容超过 [`MEDIA_MAX_BYTES`]。
    #[error("media exceeds the limit of {limit} bytes")]
    TooLarge {
        /// 允许的最大字节数。
        limit: usize,
    },
    /// 存储状态不可用或损坏（文件缺失、摘要不符、非法 storage_key 等）。
    #[error("media storage is unavailable: {0}")]
    Storage(String),
    /// 媒体目录 I/O 失败（不含调用方路径信息）。
    #[error("media storage I/O failed ({0})")]
    Io(String),
    /// SQLite 操作失败。
    #[error("media database operation failed ({0})")]
    Database(String),
}

/// 媒体仓储结果别名。
pub type MediaResult<T> = Result<T, MediaError>;

const SELECT_COLUMNS: &str = "id, filename, media_type, size, sha256, storage_key, created_at";

/// SQLite 元数据 + 服务端媒体目录组成的媒体仓储。
///
/// 由网关的 `AppState::with_media_store` / `with_sqlite_store` 配置媒体 root 后使用；
/// 同一个 vault 在多个请求间共享，所有文件操作只在 root 内进行。
pub struct MediaVault {
    store: Arc<SqliteStore>,
    root: PathBuf,
}

impl MediaVault {
    /// 打开（或创建）服务端媒体目录并绑定已迁移的 SQLite 存储。
    ///
    /// `root` 来自部署配置（见网关 `Config::media_root`），不是请求输入。目录会被
    /// `create_dir_all` 创建并 canonicalize；空路径、非目录或不可访问返回错误。
    pub fn open(store: Arc<SqliteStore>, root: impl AsRef<Path>) -> MediaResult<Self> {
        let root = root.as_ref();
        if root.as_os_str().is_empty() {
            return Err(MediaError::Invalid(
                "media root must not be empty".to_owned(),
            ));
        }
        fs::create_dir_all(root).map_err(io_error)?;
        let canonical = fs::canonicalize(root).map_err(io_error)?;
        let metadata = fs::symlink_metadata(&canonical).map_err(io_error)?;
        if !metadata.is_dir() {
            return Err(MediaError::Storage(
                "media root is not a directory".to_owned(),
            ));
        }
        Ok(Self {
            store,
            root: canonical,
        })
    }

    /// canonical 化的服务端媒体目录（仅测试/诊断；不得返回给 API 调用方）。
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// 创建媒体资产：校验 → 写入真实字节 → 落库。
    ///
    /// 先写 `create_new` 的 opaque 文件；数据库插入在事务内完成，失败会回滚并尽力删除
    /// 刚写入的文件，不留下“有行无文件”或“有文件无行”的成功假象。
    pub fn create_media(&self, owner: &MediaOwner, new: NewMedia) -> MediaResult<MediaAsset> {
        validate_owner(owner)?;
        let filename = validate_filename(&new.filename)?;
        let media_type = validate_media_type(&new.media_type)?;
        validate_media_content(&media_type, &new.bytes)?;
        let size = new.bytes.len() as u64;
        let sha256 = sha256_hex(&new.bytes);
        let id = format!("media_{}", new_id());
        let created_at = now_ms().max(0);
        let storage_key = self.write_blob(&new.bytes)?;
        let inserted = self.insert_asset(
            owner,
            &id,
            &filename,
            &media_type,
            size,
            &sha256,
            &storage_key,
            created_at,
        );
        match inserted {
            Ok(asset) => Ok(asset),
            Err(error) => {
                // 落库失败：元数据不存在，尽力清掉刚写入的字节，避免孤儿文件。
                let _ = self.remove_blob(&storage_key);
                Err(error)
            }
        }
    }

    /// 读取当前 owner 的一个媒体资产元数据；不存在或属于他人 / 其它租户返回 `Ok(None)`。
    pub fn get_media(&self, owner: &MediaOwner, id: &str) -> MediaResult<Option<MediaAsset>> {
        validate_owner(owner)?;
        validate_id(id, "media id")?;
        let conn = lock_connection(&self.store)?;
        query_asset(&conn, owner, id)
    }

    /// 分页列出当前 owner 的媒体资产，按 `created_at DESC, id DESC`。
    ///
    /// `limit` 必须在 `1..=100` 内；`media_type` 若存在必须是合法类型，否则返回
    /// [`MediaError::Invalid`]。
    pub fn list_media(&self, owner: &MediaOwner, query: &MediaQuery) -> MediaResult<MediaPage> {
        validate_owner(owner)?;
        validate_limit(query.limit)?;
        let media_type = match query.media_type.as_deref() {
            Some(raw) if !raw.trim().is_empty() => Some(validate_media_type(raw)?),
            _ => None,
        };
        let mut args: Vec<Value> = vec![
            Value::Integer(owner.tenant_id()),
            Value::Text(owner.user_id().to_owned()),
        ];
        let filter = if let Some(media_type) = &media_type {
            args.push(Value::Text(media_type.clone()));
            " AND media_type = ?"
        } else {
            ""
        };
        let conn = lock_connection(&self.store)?;
        let list_sql = format!(
            "SELECT {SELECT_COLUMNS} FROM media_assets
             WHERE tenant_id = ? AND user_id = ?{filter}
             ORDER BY created_at DESC, id DESC LIMIT ? OFFSET ?"
        );
        let mut list_args = args.clone();
        list_args.push(Value::Integer(i64::from(query.limit)));
        list_args.push(Value::Integer(i64::from(query.offset)));
        let items = query_rows(&conn, &list_sql, &list_args, media_from_row)?;
        let count_sql = format!(
            "SELECT COUNT(*) FROM media_assets WHERE tenant_id = ? AND user_id = ?{filter}"
        );
        let total: i64 = conn
            .query_row(&count_sql, params_from_iter(args.iter()), |row| row.get(0))
            .map_err(database_error)?;
        let total = u64::try_from(total)
            .map_err(|_| MediaError::Database("negative media count".to_owned()))?;
        Ok(MediaPage {
            items,
            total,
            limit: query.limit,
            offset: query.offset,
        })
    }

    /// 读取当前 owner 的真实媒体内容。
    ///
    /// 不存在 / 他人返回 `Ok(None)`；属于自己的行但文件缺失、尺寸或摘要不符、存储键非法
    /// 时返回错误（fail-closed），不会返回空字节。
    pub fn read_media_content(
        &self,
        owner: &MediaOwner,
        id: &str,
    ) -> MediaResult<Option<MediaContent>> {
        validate_owner(owner)?;
        validate_id(id, "media id")?;
        let Some(asset) = self.get_media(owner, id)? else {
            return Ok(None);
        };
        let path = self.blob_path(&asset.storage_key)?;
        let metadata = match fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Err(MediaError::Storage(
                    "media content file is missing".to_owned(),
                ));
            }
            Err(error) => return Err(io_error(error)),
        };
        if !metadata.file_type().is_file() {
            return Err(MediaError::Storage(
                "media content is not a regular file".to_owned(),
            ));
        }
        if metadata.len() != asset.size {
            return Err(MediaError::Storage(
                "media content size does not match metadata".to_owned(),
            ));
        }
        let bytes = fs::read(&path).map_err(io_error)?;
        if bytes.len() as u64 != asset.size {
            return Err(MediaError::Storage(
                "media content size does not match metadata".to_owned(),
            ));
        }
        if sha256_hex(&bytes) != asset.sha256 {
            return Err(MediaError::Storage(
                "media content digest does not match metadata".to_owned(),
            ));
        }
        validate_media_content(&asset.media_type, &bytes)
            .map_err(|_| MediaError::Storage("stored media content is invalid".to_owned()))?;
        Ok(Some(MediaContent { asset, bytes }))
    }

    /// 删除当前 owner 的媒体资产：先删文件，再删数据库行。
    ///
    /// 返回是否删除了一行；不存在 / 他人 / 其它租户的 id 返回 `Ok(false)` 且不触碰任何
    /// 文件。文件删除失败返回错误并保留行；数据库删除失败返回错误并保留行（字节已删，
    /// 读取将 fail-closed）；文件已缺失不阻止删除行。失败语义见模块文档。
    pub fn delete_media(&self, owner: &MediaOwner, id: &str) -> MediaResult<bool> {
        validate_owner(owner)?;
        validate_id(id, "media id")?;
        let Some(asset) = self.get_media(owner, id)? else {
            return Ok(false);
        };
        let path = self.blob_path(&asset.storage_key)?;
        match fs::symlink_metadata(&path) {
            Ok(metadata) => {
                if !metadata.file_type().is_file() {
                    return Err(MediaError::Storage(
                        "media content is not a regular file".to_owned(),
                    ));
                }
                fs::remove_file(&path).map_err(io_error)?;
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(io_error(error)),
        }
        let conn = lock_connection(&self.store)?;
        let deleted = conn
            .execute(
                "DELETE FROM media_assets WHERE id = ?1 AND tenant_id = ?2 AND user_id = ?3",
                params![id, owner.tenant_id(), owner.user_id()],
            )
            .map_err(database_error)?;
        Ok(deleted > 0)
    }

    // ---------------------------------------------------------------- 内部

    fn blob_path(&self, storage_key: &str) -> MediaResult<PathBuf> {
        validate_storage_key(storage_key)?;
        Ok(self.root.join(storage_key))
    }

    fn write_blob(&self, bytes: &[u8]) -> MediaResult<String> {
        for _ in 0..8 {
            let key = format!("blob_{}", new_id());
            let path = self.root.join(&key);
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
        Err(MediaError::Storage(
            "could not allocate a media storage key".to_owned(),
        ))
    }

    fn remove_blob(&self, storage_key: &str) -> MediaResult<()> {
        let path = self.blob_path(storage_key)?;
        match fs::remove_file(&path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(io_error(error)),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn insert_asset(
        &self,
        owner: &MediaOwner,
        id: &str,
        filename: &str,
        media_type: &str,
        size: u64,
        sha256: &str,
        storage_key: &str,
        created_at: i64,
    ) -> MediaResult<MediaAsset> {
        let mut conn = lock_connection(&self.store)?;
        let tx = conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(database_error)?;
        tx.execute(
            "INSERT INTO media_assets
                 (id, tenant_id, user_id, filename, media_type, size, sha256, storage_key,
                  created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                id,
                owner.tenant_id(),
                owner.user_id(),
                filename,
                media_type,
                i64::try_from(size)
                    .map_err(|_| MediaError::Invalid("media size is too large".to_owned()))?,
                sha256,
                storage_key,
                created_at
            ],
        )
        .map_err(database_error)?;
        let asset = query_asset(&tx, owner, id)?
            .ok_or_else(|| MediaError::Storage("media asset was not persisted".to_owned()))?;
        tx.commit().map_err(database_error)?;
        Ok(asset)
    }
}

// ------------------------------------------------------------------ validation

fn validate_owner(owner: &MediaOwner) -> MediaResult<()> {
    if owner.user_id().trim().is_empty() {
        return Err(MediaError::Invalid(
            "media owner user_id must not be blank".to_owned(),
        ));
    }
    if owner.tenant_id() <= 0 {
        return Err(MediaError::Invalid(format!(
            "tenant_id must be positive, got {}",
            owner.tenant_id()
        )));
    }
    Ok(())
}

fn validate_id(id: &str, label: &str) -> MediaResult<()> {
    if id.trim().is_empty() {
        return Err(MediaError::Invalid(format!("{label} must not be blank")));
    }
    if id.contains('\0') {
        return Err(MediaError::Invalid(format!("{label} must not contain NUL")));
    }
    Ok(())
}

fn validate_limit(limit: u32) -> MediaResult<()> {
    if limit == 0 || limit > MEDIA_PAGE_MAX_LIMIT {
        return Err(MediaError::Invalid(format!(
            "media limit must be within 1..={MEDIA_PAGE_MAX_LIMIT}, got {limit}"
        )));
    }
    Ok(())
}

/// 规范化并校验展示文件名；拒绝路径分隔符与控制字符（文件名从不用于路径拼接）。
fn validate_filename(raw: &str) -> MediaResult<String> {
    let filename = raw.trim();
    if filename.is_empty() {
        return Err(MediaError::Invalid(
            "media filename must not be blank".to_owned(),
        ));
    }
    if filename.chars().count() > MEDIA_MAX_FILENAME_CHARS {
        return Err(MediaError::Invalid(format!(
            "media filename exceeds {MEDIA_MAX_FILENAME_CHARS} characters"
        )));
    }
    if filename
        .chars()
        .any(|c| c == '\0' || c == '/' || c == '\\' || c.is_control())
    {
        return Err(MediaError::Invalid(
            "media filename must not contain path separators or control characters".to_owned(),
        ));
    }
    Ok(filename.to_owned())
}

fn validate_media_type(raw: &str) -> MediaResult<String> {
    let media_type = raw.trim();
    if !MEDIA_ALLOWED_TYPES.contains(&media_type) {
        return Err(MediaError::Invalid(
            "media type is not supported by this slice".to_owned(),
        ));
    }
    Ok(media_type.to_owned())
}

fn validate_storage_key(storage_key: &str) -> MediaResult<()> {
    if storage_key.len() > MEDIA_STORAGE_KEY_MAX_CHARS {
        return Err(MediaError::Storage("invalid media storage key".to_owned()));
    }
    if !storage_key.starts_with("blob_") {
        return Err(MediaError::Storage("invalid media storage key".to_owned()));
    }
    if !storage_key
        .chars()
        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
    {
        return Err(MediaError::Storage("invalid media storage key".to_owned()));
    }
    Ok(())
}

/// 校验真实字节是否与声明类型一致（大小、magic bytes、结构与 UTF-8）。
///
/// 这是有限的格式哨兵，不是图片解码器或杀毒引擎：不校验像素/压缩数据是否可完整解码。
pub fn validate_media_content(media_type: &str, bytes: &[u8]) -> MediaResult<()> {
    if bytes.is_empty() {
        return Err(MediaError::Invalid(
            "media content must not be empty".to_owned(),
        ));
    }
    if bytes.len() > MEDIA_MAX_BYTES {
        return Err(MediaError::TooLarge {
            limit: MEDIA_MAX_BYTES,
        });
    }
    let valid = match media_type {
        "image/png" => is_png(bytes),
        "image/jpeg" => is_jpeg(bytes),
        "image/webp" => is_webp(bytes),
        "image/gif" => is_gif(bytes),
        "text/plain" => is_plain_text(bytes),
        _ => {
            return Err(MediaError::Invalid(
                "media type is not supported by this slice".to_owned(),
            ));
        }
    };
    if valid {
        Ok(())
    } else {
        Err(MediaError::Invalid(
            "media content does not match the declared media type".to_owned(),
        ))
    }
}

fn is_png(bytes: &[u8]) -> bool {
    const SIGNATURE: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
    const IHDR_LENGTH: [u8; 4] = [0, 0, 0, 13];
    const IEND: [u8; 12] = [0, 0, 0, 0, b'I', b'E', b'N', b'D', 0xAE, 0x42, 0x60, 0x82];
    // 签名 + IHDR 块（4 长度 + 4 类型 + 13 数据 + 4 CRC）+ IEND 块。
    bytes.len() >= 45
        && bytes.starts_with(&SIGNATURE)
        && bytes[8..12] == IHDR_LENGTH
        && &bytes[12..16] == b"IHDR"
        && bytes.ends_with(&IEND)
}

fn is_jpeg(bytes: &[u8]) -> bool {
    bytes.len() >= 4 && bytes.starts_with(&[0xFF, 0xD8, 0xFF]) && bytes.ends_with(&[0xFF, 0xD9])
}

fn is_webp(bytes: &[u8]) -> bool {
    if bytes.len() < 20 || !bytes.starts_with(b"RIFF") || &bytes[8..12] != b"WEBP" {
        return false;
    }
    let declared = u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
    let actual = bytes.len() as u64 - 8;
    if u64::from(declared) != actual {
        return false;
    }
    matches!(&bytes[12..16], b"VP8 " | b"VP8L" | b"VP8X")
}

fn is_gif(bytes: &[u8]) -> bool {
    bytes.len() >= 14
        && (bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a"))
        && bytes.ends_with(&[0x3B])
}

fn is_plain_text(bytes: &[u8]) -> bool {
    let Ok(text) = std::str::from_utf8(bytes) else {
        return false;
    };
    if text
        .chars()
        .any(|c| c == '\0' || (c.is_control() && c != '\n' && c != '\r' && c != '\t'))
    {
        return false;
    }
    // 拒绝明显把 HTML/SVG/XML 当纯文本上传的伪装；普通文本不受影响。
    let trimmed = text.trim_start_matches('\u{feff}').trim_start();
    let lower = trimmed.to_ascii_lowercase();
    const MARKUP_PREFIXES: [&str; 8] = [
        "<!doctype",
        "<html",
        "<svg",
        "<?xml",
        "<script",
        "<body",
        "<head",
        "<iframe",
    ];
    !MARKUP_PREFIXES
        .iter()
        .any(|prefix| lower.starts_with(prefix))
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

/// 计算 SHA-256 的小写十六进制摘要。
///
/// 本 crate 不依赖 `sha2`（不改 Cargo 清单），这里实现标准 FIPS 180-4 算法，并由固定
/// 向量测试守护；网关与客户端不依赖此实现。
fn sha256_hex(data: &[u8]) -> String {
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
    state
        .iter()
        .map(|word| format!("{word:08x}"))
        .collect::<String>()
}

// ------------------------------------------------------------------ 行读取 / 错误

fn corrupt(index: usize, message: impl Into<String>) -> rusqlite::Error {
    rusqlite::Error::FromSqlConversionFailure(
        index,
        Type::Text,
        Box::new(io::Error::new(io::ErrorKind::InvalidData, message.into())),
    )
}

fn media_from_row(row: &Row<'_>) -> rusqlite::Result<MediaAsset> {
    let id: String = row.get(0)?;
    let filename: String = row.get(1)?;
    let media_type: String = row.get(2)?;
    let size: i64 = row.get(3)?;
    let sha256: String = row.get(4)?;
    let storage_key: String = row.get(5)?;
    let created_at: i64 = row.get(6)?;
    if id.trim().is_empty() {
        return Err(corrupt(0, "media id must not be blank"));
    }
    let Ok(filename) = validate_filename(&filename) else {
        return Err(corrupt(1, "media filename is invalid"));
    };
    let Ok(media_type) = validate_media_type(&media_type) else {
        return Err(corrupt(2, "media type is invalid"));
    };
    let Ok(size) = u64::try_from(size) else {
        return Err(corrupt(3, "media size is negative"));
    };
    if size == 0 || size > MEDIA_MAX_BYTES as u64 {
        return Err(corrupt(3, "media size is out of range"));
    }
    if sha256.len() != 64 || !sha256.chars().all(|c| matches!(c, '0'..='9' | 'a'..='f')) {
        return Err(corrupt(4, "media sha256 is invalid"));
    }
    if validate_storage_key(&storage_key).is_err() {
        return Err(corrupt(5, "media storage key is invalid"));
    }
    if created_at < 0 {
        return Err(corrupt(6, "media created_at is negative"));
    }
    Ok(MediaAsset {
        id,
        filename,
        media_type,
        size,
        sha256,
        storage_key,
        created_at,
    })
}

fn query_asset(conn: &Connection, owner: &MediaOwner, id: &str) -> MediaResult<Option<MediaAsset>> {
    conn.query_row(
        &format!(
            "SELECT {SELECT_COLUMNS} FROM media_assets
             WHERE id = ?1 AND tenant_id = ?2 AND user_id = ?3"
        ),
        params![id, owner.tenant_id(), owner.user_id()],
        media_from_row,
    )
    .optional()
    .map_err(database_error)
}

fn query_rows<T, F>(conn: &Connection, sql: &str, args: &[Value], mut map: F) -> MediaResult<Vec<T>>
where
    F: FnMut(&Row<'_>) -> rusqlite::Result<T>,
{
    let mut stmt = conn.prepare(sql).map_err(database_error)?;
    let mut rows = stmt
        .query(params_from_iter(args.iter()))
        .map_err(database_error)?;
    let mut items = Vec::new();
    while let Some(row) = rows.next().map_err(database_error)? {
        items.push(map(row).map_err(database_error)?);
    }
    Ok(items)
}

fn lock_connection(store: &SqliteStore) -> MediaResult<std::sync::MutexGuard<'_, Connection>> {
    store
        .lock()
        .map_err(|error| MediaError::Database(error.to_string()))
}

fn database_error(error: impl ToString) -> MediaError {
    MediaError::Database(error.to_string())
}

fn io_error(error: io::Error) -> MediaError {
    // 只保留错误类别，不把调用方路径或系统绝对路径带进错误文本。
    MediaError::Io(format!("{:?}", error.kind()))
}

#[cfg(test)]
mod tests {
    // 不 `use super::*`：避免与其它模块的 glob 名字冲突；只引入被测试的私有函数。
    use super::{
        MEDIA_MAX_BYTES, MediaError, is_gif, is_jpeg, is_plain_text, is_png, is_webp, sha256_hex,
        validate_media_content,
    };

    fn tiny_png() -> Vec<u8> {
        let mut bytes = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
        bytes.extend_from_slice(&[0, 0, 0, 13]);
        bytes.extend_from_slice(b"IHDR");
        bytes.extend_from_slice(&[0, 0, 0, 1, 0, 0, 0, 1, 8, 2, 0, 0, 0]);
        bytes.extend_from_slice(&[0, 0, 0, 0]);
        bytes.extend_from_slice(&[0, 0, 0, 0]);
        bytes.extend_from_slice(b"IEND");
        bytes.extend_from_slice(&[0xAE, 0x42, 0x60, 0x82]);
        bytes
    }

    fn tiny_jpeg() -> Vec<u8> {
        let mut bytes = vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10];
        bytes.extend_from_slice(b"JFIF\0");
        bytes.extend_from_slice(&[1, 1, 0, 0, 1, 0, 1, 0, 0]);
        bytes.extend_from_slice(&[0xFF, 0xD9]);
        bytes
    }

    fn tiny_webp() -> Vec<u8> {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(b"RIFF");
        bytes.extend_from_slice(&22u32.to_le_bytes());
        bytes.extend_from_slice(b"WEBP");
        bytes.extend_from_slice(b"VP8X");
        bytes.extend_from_slice(&10u32.to_le_bytes());
        bytes.extend_from_slice(&[0; 10]);
        bytes
    }

    fn tiny_gif() -> Vec<u8> {
        let mut bytes = b"GIF89a".to_vec();
        bytes.extend_from_slice(&[1, 0, 1, 0, 0x80, 0, 0]);
        bytes.push(0x3B);
        bytes
    }

    #[test]
    fn sha256_matches_known_vectors() {
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            sha256_hex(b"hello"),
            "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824"
        );
        assert_eq!(
            sha256_hex(&vec![b'a'; 1_000_000]),
            "cdc76e5c9914fb9281a1c7e284d73e67f1809a48a497200e046d39ccc7112cd0"
        );
    }

    #[test]
    fn binary_markers_are_strict() {
        let png = tiny_png();
        let jpeg = tiny_jpeg();
        let webp = tiny_webp();
        let gif = tiny_gif();
        assert!(is_png(&png));
        assert!(is_jpeg(&jpeg));
        assert!(is_webp(&webp));
        assert!(is_gif(&gif));
        assert!(!is_png(&png[..png.len() - 1]));
        assert!(!is_jpeg(&jpeg[..jpeg.len() - 1]));
        assert!(!is_gif(&gif[..gif.len() - 1]));
        for (declared, bytes) in [
            ("image/png", jpeg.as_slice()),
            ("image/jpeg", png.as_slice()),
            ("image/webp", gif.as_slice()),
            ("image/gif", webp.as_slice()),
        ] {
            assert!(
                validate_media_content(declared, bytes).is_err(),
                "{declared}"
            );
        }
    }

    #[test]
    fn plain_text_is_utf8_and_rejects_markup_disguise() {
        assert!(is_plain_text("hello 喵\nsecond line".as_bytes()));
        assert!(!is_plain_text(&[0xff, 0xfe]));
        assert!(!is_plain_text(b"nul\0inside"));
        assert!(!is_plain_text(b"<html><body>x</body></html>"));
        assert!(!is_plain_text(b"  \n<svg xmlns='x'></svg>"));
        assert!(!is_plain_text(b"<!DOCTYPE html>"));
        assert!(is_plain_text(b"plain <b>text</b>"));
        assert!(is_plain_text("\u{feff}hello".as_bytes()));
    }

    #[test]
    fn size_limit_is_enforced_before_content() {
        let oversized = vec![b'a'; MEDIA_MAX_BYTES + 1];
        assert!(matches!(
            validate_media_content("text/plain", &oversized),
            Err(MediaError::TooLarge { limit }) if limit == MEDIA_MAX_BYTES
        ));
        assert!(validate_media_content("text/plain", b"").is_err());
        assert!(validate_media_content("image/svg+xml", b"<svg/>").is_err());
    }
}
