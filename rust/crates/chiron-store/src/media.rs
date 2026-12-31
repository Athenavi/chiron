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
//! - 删除顺序是**先在同一存储根内原子备份旧字节、再在事务内删数据库行、提交成功后才清理
//!   备份**：提交前任一步失败都会回滚数据库并恢复旧字节；缺失文件视为已清理，非普通文件 /
//!   重命名失败等存储异常 fail-closed，且不误删其它资产；不存在的 / 他人的 id 不触碰任何文件；
//! - 仓库只校验与持久化，不做图片解码/转码、缩略图或缩略图缓存；
//! - SQLite 行读回时会重新校验字段，损坏行按错误处理而不是跳过或当成空列表。
//!
//! 上限：单文件 512 KiB、文件名 255 字符、列表每页 1..=100。
//!
//! 版本 22 扩展（媒体库管理闭环）：
//! - 文件夹：隐式根下不设固定层数，但禁止成环；同级同名（大小写不敏感）冲突返回
//!   [`MediaError::Conflict`]；父目录必须属于同一 `(tenant_id, user_id)`；删除空目录或显式
//!   级联删除（在同一事务内先备份子树内全部真实字节，再删行；提交成功后才清理备份，
//!   失败恢复旧字节；标签关联 / 分享随外键级联）；
//! - 标签：名称经 `trim`、去前导 `#`、折叠空白、转小写规范化，长度 1..=32，同一归属下唯一；
//!   每个媒体最多 50 个标签；标签与媒体的关联只能同归属；
//! - 移动只改 `folder_id`；复制读取并重新校验源字节，写入新的 opaque blob 与新 id；目标同名
//!   冲突必须由调用方显式选择 `rename` / `overwrite` / `fail`，绝不隐式覆盖；覆盖旧目标时
//!   同样先备份旧字节，事务提交成功后才清理；
//! - 分享：只存随机 token 的 SHA-256 摘要，带必填过期时间与撤销；解析过期 / 撤销 / 不存在的
//!   摘要一律返回 `None`，读取时仍走与普通读取相同的摘要 / 尺寸 / 类型校验。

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
/// 文件夹名称允许的最大字符数（Unicode 标量值，trim 后）。
pub const MEDIA_FOLDER_NAME_MAX_CHARS: usize = 100;
/// 标签名称规范化后允许的最大字符数。
pub const MEDIA_TAG_NAME_MAX_CHARS: usize = 32;
/// 单个媒体资产最多关联的标签数。
pub const MEDIA_MAX_TAGS_PER_ASSET: usize = 50;
/// 搜索关键字允许的最大字符数。
pub const MEDIA_SEARCH_MAX_CHARS: usize = 200;
/// 分享默认有效期：7 天（毫秒）。
pub const MEDIA_SHARE_DEFAULT_TTL_MS: i64 = 7 * 24 * 60 * 60 * 1000;
/// 分享最短有效期：60 秒（毫秒）。
pub const MEDIA_SHARE_MIN_TTL_MS: i64 = 60 * 1000;
/// 分享最长有效期：30 天（毫秒）。
pub const MEDIA_SHARE_MAX_TTL_MS: i64 = 30 * 24 * 60 * 60 * 1000;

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
    /// 所在文件夹；`None` 表示隐式根目录（未归档）。
    pub folder_id: Option<String>,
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
    /// 可选目标文件夹；`None` 表示根目录。必须是当前归属下真实存在的文件夹。
    pub folder_id: Option<String>,
}

impl NewMedia {
    /// 以文件名、声明类型与真实字节构造创建输入。
    pub fn new(filename: impl Into<String>, media_type: impl Into<String>, bytes: Vec<u8>) -> Self {
        Self {
            filename: filename.into(),
            media_type: media_type.into(),
            bytes,
            folder_id: None,
        }
    }

    /// 指定上传目标的文件夹（`None` 为根目录）。
    pub fn with_folder(mut self, folder_id: Option<&str>) -> Self {
        self.folder_id = folder_id.map(str::to_owned);
        self
    }
}

/// 媒体库文件夹（隐式根下的一层；`parent_id = None` 表示根目录的直接子文件夹）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MediaFolder {
    /// 服务端生成的 id（`folder_` 前缀）。
    pub id: String,
    /// 父文件夹；`None` 表示根目录。
    pub parent_id: Option<String>,
    /// 展示名称（trim 后 1..=100 字符；同级大小写不敏感唯一）。
    pub name: String,
    /// 创建时间（Unix 毫秒）。
    pub created_at: i64,
    /// 最后修改时间（Unix 毫秒）。
    pub updated_at: i64,
}

/// 媒体标签（名称已规范化，同一归属下唯一）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MediaTag {
    /// 服务端生成的 id（`tag_` 前缀）。
    pub id: String,
    /// 规范化后的标签名（去前导 `#`、折叠空白、小写，1..=32 字符）。
    pub name: String,
    /// 创建时间（Unix 毫秒）。
    pub created_at: i64,
    /// 最后修改时间（Unix 毫秒）。
    pub updated_at: i64,
}

/// 一次标签更新的模式。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaTagMode {
    /// 用给定标签集合整体替换媒体当前标签（缺失的标签会被创建）。
    Replace,
    /// 在现有标签上追加（缺失的标签会被创建）。
    Add,
    /// 仅移除给定名称的标签；不存在的标签名忽略，不删除标签本身。
    Remove,
}

/// 复制媒体时遇到目标文件夹同名资产的处理策略。
///
/// 必须由调用方显式选择；没有任何隐式覆盖。[`MediaCopyConflict::Overwrite`] 只在当前归属
/// 的目标文件夹内删除与源文件名相同（大小写不敏感）的资产（同一事务内先备份其真实字节，再删
/// 行，提交成功后才清理备份），然后创建新的复制资产；绝不会触碰其它用户 / 租户的资产。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MediaCopyConflict {
    /// 自动改名：`stem (1).ext`、`stem (2).ext`……；默认策略。
    #[default]
    Rename,
    /// 覆盖目标文件夹内的同名资产。
    Overwrite,
    /// 存在同名资产时返回 [`MediaError::Conflict`]。
    Fail,
}

/// 一条媒体分享链接的元数据（不包含 token 或其摘要）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MediaShare {
    /// 分享 id（`share_` 前缀）。
    pub id: String,
    /// 被分享的媒体 id。
    pub media_id: String,
    /// 创建时间（Unix 毫秒）。
    pub created_at: i64,
    /// 过期时间（Unix 毫秒，必填）。
    pub expires_at: i64,
    /// 撤销时间；`None` 表示未撤销。
    pub revoked_at: Option<i64>,
}

/// 列表查询：分页 + 可选的真实媒体类型 / 文件夹 / 标签 / 文件名关键字筛选。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaQuery {
    /// 每页数量（1..=100）。
    pub limit: u32,
    /// 跳过的条数（非负）。
    pub offset: u32,
    /// 可选筛选：必须是 [`MEDIA_ALLOWED_TYPES`] 之一。
    pub media_type: Option<String>,
    /// 可选文件夹筛选：具体文件夹 id；`"root"` 或 `"unfiled"` 表示未归档（`folder_id IS NULL`）。
    pub folder_id: Option<String>,
    /// 可选标签筛选（按规范化后的标签名）；不存在的标签得到空列表。
    pub tag: Option<String>,
    /// 可选文件名搜索关键字（trim 后 1..=200 字符；`%` / `_` 按字面量匹配）。
    pub query: Option<String>,
}

impl Default for MediaQuery {
    fn default() -> Self {
        Self {
            limit: MEDIA_DEFAULT_PAGE_LIMIT,
            offset: 0,
            media_type: None,
            folder_id: None,
            tag: None,
            query: None,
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

    /// 设置文件夹筛选（`None` / 空白表示不过滤；`"root"` / `"unfiled"` 表示根目录）。
    pub fn with_folder(mut self, folder_id: Option<&str>) -> Self {
        self.folder_id = folder_id.map(str::to_owned);
        self
    }

    /// 设置标签筛选（按规范化后的标签名；`None` / 空白表示不过滤）。
    pub fn with_tag(mut self, tag: Option<&str>) -> Self {
        self.tag = tag.map(str::to_owned);
        self
    }

    /// 设置文件名搜索关键字（`None` / 空白表示不过滤）。
    pub fn with_query(mut self, query: Option<&str>) -> Self {
        self.query = query.map(str::to_owned);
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
    /// 目标已存在或操作与当前状态冲突（HTTP 409）。
    #[error("media conflict: {0}")]
    Conflict(String),
    /// 目标文件夹 / 媒体 / 标签 / 分享不存在或不属于当前归属（HTTP 404）。
    #[error("media resource not found: {0}")]
    NotFound(String),
    /// SQLite 操作失败。
    #[error("media database operation failed ({0})")]
    Database(String),
}

/// 媒体仓储结果别名。
pub type MediaResult<T> = Result<T, MediaError>;

const SELECT_COLUMNS: &str =
    "id, filename, media_type, size, sha256, storage_key, created_at, folder_id";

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
        if let Some(folder_id) = &new.folder_id {
            validate_id(folder_id, "folder id")?;
            if self.get_folder(owner, folder_id)?.is_none() {
                return Err(MediaError::NotFound(
                    "media folder does not exist".to_owned(),
                ));
            }
        }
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
            new.folder_id.as_deref(),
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
        let mut filter = String::new();
        let mut args: Vec<Value> = vec![
            Value::Integer(owner.tenant_id()),
            Value::Text(owner.user_id().to_owned()),
        ];
        if let Some(raw) = query
            .media_type
            .as_deref()
            .map(str::trim)
            .filter(|raw| !raw.is_empty())
        {
            filter.push_str(" AND media_type = ?");
            args.push(Value::Text(validate_media_type(raw)?));
        }
        if let Some(raw) = query
            .folder_id
            .as_deref()
            .map(str::trim)
            .filter(|raw| !raw.is_empty())
        {
            if raw.eq_ignore_ascii_case("root") || raw.eq_ignore_ascii_case("unfiled") {
                filter.push_str(" AND folder_id IS NULL");
            } else {
                validate_id(raw, "folder id")?;
                filter.push_str(" AND folder_id = ?");
                args.push(Value::Text(raw.to_owned()));
            }
        }
        if let Some(raw) = query
            .tag
            .as_deref()
            .map(str::trim)
            .filter(|raw| !raw.is_empty())
        {
            let tag = normalize_media_tag(raw)?;
            filter.push_str(
                " AND EXISTS (
                     SELECT 1 FROM media_asset_tags mat
                     JOIN media_tags t ON t.id = mat.tag_id
                     WHERE mat.media_id = media_assets.id
                       AND mat.tenant_id = ?
                       AND mat.user_id = ?
                       AND t.tenant_id = media_assets.tenant_id
                       AND t.user_id = media_assets.user_id
                       AND t.name = ?
                 )",
            );
            args.push(Value::Integer(owner.tenant_id()));
            args.push(Value::Text(owner.user_id().to_owned()));
            args.push(Value::Text(tag));
        }
        if let Some(raw) = query
            .query
            .as_deref()
            .map(str::trim)
            .filter(|raw| !raw.is_empty())
        {
            if raw.chars().count() > MEDIA_SEARCH_MAX_CHARS {
                return Err(MediaError::Invalid(format!(
                    "media query exceeds {MEDIA_SEARCH_MAX_CHARS} characters"
                )));
            }
            filter.push_str(" AND filename LIKE ? ESCAPE '\\'");
            args.push(Value::Text(format!("%{}%", escape_like_pattern(raw))));
        }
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

    /// 删除当前 owner 的媒体资产：先在存储根内原子备份真实字节，再在事务内删除数据库行，
    /// 提交成功后才清理备份；提交前失败会回滚并恢复旧字节。
    ///
    /// 返回是否删除了一行；不存在 / 他人 / 其它租户的 id 返回 `Ok(false)` 且不触碰任何
    /// 文件。非普通文件 / 重命名失败等存储异常返回错误并保留行与真实字节；文件已缺失视为
    /// 已清理，不阻止删除行。失败语义见模块文档。
    pub fn delete_media(&self, owner: &MediaOwner, id: &str) -> MediaResult<bool> {
        validate_owner(owner)?;
        validate_id(id, "media id")?;
        let mut conn = lock_connection(&self.store)?;
        let tx = conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(database_error)?;
        let Some(asset) = query_asset(&tx, owner, id)? else {
            return Ok(false);
        };
        let mut staged = StagedBlobs::new();
        if let Err(error) = self.stage_blob(&mut staged, &asset.storage_key) {
            drop(tx);
            return Err(staged.rollback(error));
        }
        let deleted = match tx.execute(
            "DELETE FROM media_assets WHERE id = ?1 AND tenant_id = ?2 AND user_id = ?3",
            params![id, owner.tenant_id(), owner.user_id()],
        ) {
            Ok(deleted) => deleted,
            Err(error) => {
                drop(tx);
                return Err(staged.rollback(database_error(error)));
            }
        };
        if deleted != 1 {
            drop(tx);
            return Err(staged.rollback(MediaError::Storage(
                "media asset was not deleted".to_owned(),
            )));
        }
        if let Err(error) = tx.commit() {
            return Err(staged.rollback(database_error(error)));
        }
        // DB commit is authoritative; a failed backup unlink must not turn it into a reported
        // operation failure (the backup is unreferenced, and Drop retries the cleanup).
        let _ = staged.finish();
        Ok(true)
    }

    // ---------------------------------------------------------------- 文件夹

    /// 列出当前归属的全部文件夹（按名称排序；层级由 `parent_id` 表达）。
    pub fn list_folders(&self, owner: &MediaOwner) -> MediaResult<Vec<MediaFolder>> {
        validate_owner(owner)?;
        let conn = lock_connection(&self.store)?;
        let mut stmt = conn
            .prepare(
                "SELECT id, parent_id, name, created_at, updated_at FROM media_folders
                 WHERE tenant_id = ?1 AND user_id = ?2
                 ORDER BY name COLLATE NOCASE ASC, id ASC",
            )
            .map_err(database_error)?;
        let rows = stmt
            .query_map(params![owner.tenant_id(), owner.user_id()], folder_from_row)
            .map_err(database_error)?;
        let mut folders = Vec::new();
        for row in rows {
            folders.push(row.map_err(database_error)?);
        }
        Ok(folders)
    }

    /// 读取当前归属下的一个文件夹；不存在或跨归属返回 `None`。
    pub fn get_folder(&self, owner: &MediaOwner, id: &str) -> MediaResult<Option<MediaFolder>> {
        validate_owner(owner)?;
        validate_id(id, "folder id")?;
        let conn = lock_connection(&self.store)?;
        query_folder(&conn, owner, id)
    }

    /// 创建文件夹；父目录必须属于同一归属，同一父目录下同名（大小写不敏感）返回
    /// [`MediaError::Conflict`]。
    pub fn create_folder(
        &self,
        owner: &MediaOwner,
        name: &str,
        parent_id: Option<&str>,
    ) -> MediaResult<MediaFolder> {
        validate_owner(owner)?;
        let name = validate_folder_name(name)?;
        if let Some(parent_id) = parent_id {
            validate_id(parent_id, "parent folder id")?;
        }
        let mut conn = lock_connection(&self.store)?;
        let tx = conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(database_error)?;
        if let Some(parent_id) = parent_id
            && query_folder(&tx, owner, parent_id)?.is_none()
        {
            return Err(MediaError::NotFound(
                "parent folder does not exist".to_owned(),
            ));
        }
        let id = format!("folder_{}", new_id());
        let now = now_ms().max(0);
        tx.execute(
            "INSERT INTO media_folders
                 (id, tenant_id, user_id, parent_id, name, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6)",
            params![id, owner.tenant_id(), owner.user_id(), parent_id, name, now],
        )
        .map_err(folder_conflict)?;
        let folder = query_folder(&tx, owner, &id)?
            .ok_or_else(|| MediaError::Storage("media folder was not persisted".to_owned()))?;
        tx.commit().map_err(database_error)?;
        Ok(folder)
    }

    /// 重命名和 / 或移动文件夹。
    ///
    /// `name = None` 表示不改名；`set_parent = None` 表示不移动，`Some(None)` 表示移到根目录，
    /// `Some(Some(id))` 表示移到指定父目录。父目录必须同归属；不允许移到自身或自身后代；
    /// 同级重名（大小写不敏感）返回 [`MediaError::Conflict`]。
    pub fn update_folder(
        &self,
        owner: &MediaOwner,
        id: &str,
        name: Option<&str>,
        set_parent: Option<Option<&str>>,
    ) -> MediaResult<MediaFolder> {
        validate_owner(owner)?;
        validate_id(id, "folder id")?;
        let new_name = match name {
            Some(raw) => Some(validate_folder_name(raw)?),
            None => None,
        };
        if let Some(Some(parent_id)) = set_parent {
            validate_id(parent_id, "parent folder id")?;
        }
        let mut conn = lock_connection(&self.store)?;
        let tx = conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(database_error)?;
        let current = query_folder(&tx, owner, id)?
            .ok_or_else(|| MediaError::NotFound("media folder does not exist".to_owned()))?;
        let target_name = new_name.as_deref().unwrap_or(&current.name);
        let target_parent: Option<&str> = match set_parent {
            Some(parent) => parent,
            None => current.parent_id.as_deref(),
        };
        if let Some(parent_id) = target_parent {
            if parent_id == id {
                return Err(MediaError::Invalid(
                    "folder cannot be its own parent".to_owned(),
                ));
            }
            if query_folder(&tx, owner, parent_id)?.is_none() {
                return Err(MediaError::NotFound(
                    "parent folder does not exist".to_owned(),
                ));
            }
            // 从目标父目录向上走：若遇到当前文件夹，说明目标在自身子树内。
            let is_descendant: i64 = tx
                .query_row(
                    "WITH RECURSIVE ancestors(id, parent_id) AS (
                         SELECT id, parent_id FROM media_folders
                         WHERE id = ?1 AND tenant_id = ?2 AND user_id = ?3
                         UNION ALL
                         SELECT f.id, f.parent_id FROM media_folders f
                         JOIN ancestors a ON f.id = a.parent_id
                         WHERE f.tenant_id = ?2 AND f.user_id = ?3
                     )
                     SELECT COUNT(*) FROM ancestors WHERE id = ?4",
                    params![parent_id, owner.tenant_id(), owner.user_id(), id],
                    |row| row.get(0),
                )
                .map_err(database_error)?;
            if is_descendant > 0 {
                return Err(MediaError::Invalid(
                    "folder cannot be moved into its own descendant".to_owned(),
                ));
            }
        }
        let duplicate: i64 = tx
            .query_row(
                "SELECT COUNT(*) FROM media_folders
                 WHERE tenant_id = ?1 AND user_id = ?2
                   AND COALESCE(parent_id, '') = COALESCE(?3, '')
                   AND name = ?4 COLLATE NOCASE
                   AND id <> ?5",
                params![
                    owner.tenant_id(),
                    owner.user_id(),
                    target_parent,
                    target_name,
                    id
                ],
                |row| row.get(0),
            )
            .map_err(database_error)?;
        if duplicate > 0 {
            return Err(MediaError::Conflict(
                "a folder with this name already exists".to_owned(),
            ));
        }
        let now = now_ms().max(current.updated_at);
        tx.execute(
            "UPDATE media_folders SET name = ?1, parent_id = ?2, updated_at = ?3
             WHERE id = ?4 AND tenant_id = ?5 AND user_id = ?6",
            params![
                target_name,
                target_parent,
                now,
                id,
                owner.tenant_id(),
                owner.user_id()
            ],
        )
        .map_err(folder_conflict)?;
        let folder = query_folder(&tx, owner, id)?
            .ok_or_else(|| MediaError::Storage("media folder was not persisted".to_owned()))?;
        tx.commit().map_err(database_error)?;
        Ok(folder)
    }

    /// 删除文件夹，返回随文件夹一起删除的媒体条数。
    ///
    /// `cascade = false` 时只允许删除空文件夹（没有子文件夹、没有媒体），否则返回
    /// [`MediaError::Conflict`]；`cascade = true` 时删除整棵子树：在同一事务内先原子备份
    /// 子树内全部真实媒体字节，再删除媒体行（标签关联 / 分享随外键级联）与文件夹行；
    /// 提交成功后才清理备份，提交前失败会回滚并恢复旧字节。不存在的 / 他人的文件夹返回
    /// [`MediaError::NotFound`]。
    pub fn delete_folder(&self, owner: &MediaOwner, id: &str, cascade: bool) -> MediaResult<u64> {
        validate_owner(owner)?;
        validate_id(id, "folder id")?;
        let mut conn = lock_connection(&self.store)?;
        let tx = conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(database_error)?;
        if query_folder(&tx, owner, id)?.is_none() {
            return Err(MediaError::NotFound(
                "media folder does not exist".to_owned(),
            ));
        }
        if !cascade {
            let child_folders: i64 = tx
                .query_row(
                    "SELECT COUNT(*) FROM media_folders
                     WHERE tenant_id = ?1 AND user_id = ?2 AND parent_id = ?3",
                    params![owner.tenant_id(), owner.user_id(), id],
                    |row| row.get(0),
                )
                .map_err(database_error)?;
            let child_media: i64 = tx
                .query_row(
                    "SELECT COUNT(*) FROM media_assets
                     WHERE tenant_id = ?1 AND user_id = ?2 AND folder_id = ?3",
                    params![owner.tenant_id(), owner.user_id(), id],
                    |row| row.get(0),
                )
                .map_err(database_error)?;
            if child_folders > 0 || child_media > 0 {
                return Err(MediaError::Conflict("media folder is not empty".to_owned()));
            }
            tx.execute(
                "DELETE FROM media_folders WHERE id = ?1 AND tenant_id = ?2 AND user_id = ?3",
                params![id, owner.tenant_id(), owner.user_id()],
            )
            .map_err(database_error)?;
            tx.commit().map_err(database_error)?;
            return Ok(0);
        }
        let storage_keys: Vec<String> = {
            let mut stmt = tx
                .prepare(
                    "WITH RECURSIVE subtree(id) AS (
                         SELECT id FROM media_folders
                         WHERE id = ?1 AND tenant_id = ?2 AND user_id = ?3
                         UNION ALL
                         SELECT f.id FROM media_folders f
                         JOIN subtree s ON f.parent_id = s.id
                         WHERE f.tenant_id = ?2 AND f.user_id = ?3
                     )
                     SELECT m.storage_key FROM media_assets m
                     WHERE m.tenant_id = ?2 AND m.user_id = ?3
                       AND m.folder_id IN (SELECT id FROM subtree)",
                )
                .map_err(database_error)?;
            let rows = stmt
                .query_map(params![id, owner.tenant_id(), owner.user_id()], |row| {
                    row.get::<_, String>(0)
                })
                .map_err(database_error)?;
            let mut keys = Vec::new();
            for row in rows {
                keys.push(row.map_err(database_error)?);
            }
            keys
        };
        let mut staged = StagedBlobs::new();
        for storage_key in &storage_keys {
            if let Err(error) = self.stage_blob(&mut staged, storage_key) {
                drop(tx);
                return Err(staged.rollback(error));
            }
        }
        let deleted_media = match tx.execute(
            "WITH RECURSIVE subtree(id) AS (
                     SELECT id FROM media_folders
                     WHERE id = ?1 AND tenant_id = ?2 AND user_id = ?3
                     UNION ALL
                     SELECT f.id FROM media_folders f
                     JOIN subtree s ON f.parent_id = s.id
                     WHERE f.tenant_id = ?2 AND f.user_id = ?3
                 )
                 DELETE FROM media_assets
                 WHERE tenant_id = ?2 AND user_id = ?3
                   AND folder_id IN (SELECT id FROM subtree)",
            params![id, owner.tenant_id(), owner.user_id()],
        ) {
            Ok(deleted) => deleted as u64,
            Err(error) => {
                drop(tx);
                return Err(staged.rollback(database_error(error)));
            }
        };
        if deleted_media != storage_keys.len() as u64 {
            drop(tx);
            return Err(staged.rollback(MediaError::Storage(
                "media folder subtree was not fully deleted".to_owned(),
            )));
        }
        let deleted_folder = match tx.execute(
            "DELETE FROM media_folders WHERE id = ?1 AND tenant_id = ?2 AND user_id = ?3",
            params![id, owner.tenant_id(), owner.user_id()],
        ) {
            Ok(deleted) => deleted,
            Err(error) => {
                drop(tx);
                return Err(staged.rollback(database_error(error)));
            }
        };
        if deleted_folder != 1 {
            drop(tx);
            return Err(staged.rollback(MediaError::Storage(
                "media folder was not deleted".to_owned(),
            )));
        }
        if let Err(error) = tx.commit() {
            return Err(staged.rollback(database_error(error)));
        }
        let _ = staged.finish();
        Ok(deleted_media)
    }

    // ---------------------------------------------------------------- 移动 / 复制

    /// 把媒体移动到目标文件夹（`None` 为根目录）；只改 `folder_id`，不改字节或名称。
    ///
    /// 目标文件夹必须同归属；移动前校验真实 blob 存在且尺寸与元数据一致，缺失 / 非普通文件
    /// 时返回 [`MediaError::Storage`]，不会把损坏资产移入新目录。
    pub fn move_media(
        &self,
        owner: &MediaOwner,
        id: &str,
        folder_id: Option<&str>,
    ) -> MediaResult<MediaAsset> {
        validate_owner(owner)?;
        validate_id(id, "media id")?;
        if let Some(folder_id) = folder_id {
            validate_id(folder_id, "folder id")?;
        }
        let mut conn = lock_connection(&self.store)?;
        let tx = conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(database_error)?;
        let asset = query_asset(&tx, owner, id)?
            .ok_or_else(|| MediaError::NotFound("media asset does not exist".to_owned()))?;
        if let Some(folder_id) = folder_id
            && query_folder(&tx, owner, folder_id)?.is_none()
        {
            return Err(MediaError::NotFound(
                "target folder does not exist".to_owned(),
            ));
        }
        self.verify_blob_exists(&asset)?;
        tx.execute(
            "UPDATE media_assets SET folder_id = ?1
             WHERE id = ?2 AND tenant_id = ?3 AND user_id = ?4",
            params![folder_id, id, owner.tenant_id(), owner.user_id()],
        )
        .map_err(database_error)?;
        let moved = query_asset(&tx, owner, id)?
            .ok_or_else(|| MediaError::Storage("media asset was not persisted".to_owned()))?;
        tx.commit().map_err(database_error)?;
        Ok(moved)
    }

    /// 复制媒体到目标文件夹：读取并校验源字节，写入新的 opaque blob 与新 id。
    ///
    /// 目标同名冲突（同一文件夹内文件名大小写不敏感相同）必须由 `conflict` 显式选择：
    /// 改名 / 覆盖 / 失败。覆盖只作用于当前归属的目标文件夹，并在同一事务内先备份旧目标
    /// 字节、删除旧行、写入新行；提交成功后才清理旧字节，失败会恢复旧字节。返回新资产；
    /// 源资产不变（覆盖命中的同名旧目标除外）。
    pub fn copy_media(
        &self,
        owner: &MediaOwner,
        id: &str,
        target_folder: Option<&str>,
        conflict: MediaCopyConflict,
    ) -> MediaResult<MediaAsset> {
        validate_owner(owner)?;
        validate_id(id, "media id")?;
        if let Some(folder_id) = target_folder {
            validate_id(folder_id, "folder id")?;
        }
        let source = self
            .read_media_content(owner, id)?
            .ok_or_else(|| MediaError::NotFound("media asset does not exist".to_owned()))?;
        let mut conn = lock_connection(&self.store)?;
        let tx = conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(database_error)?;
        if let Some(folder_id) = target_folder
            && query_folder(&tx, owner, folder_id)?.is_none()
        {
            return Err(MediaError::NotFound(
                "target folder does not exist".to_owned(),
            ));
        }
        let source_name = source.asset.filename.clone();
        let conflicts = query_folder_assets_by_filename(&tx, owner, target_folder, &source_name)?;
        let mut overwrite_targets: Vec<MediaAsset> = Vec::new();
        let destination_name = if conflicts.is_empty() {
            source_name.clone()
        } else {
            match conflict {
                MediaCopyConflict::Fail => {
                    return Err(MediaError::Conflict(
                        "a file with this name already exists in the target folder".to_owned(),
                    ));
                }
                MediaCopyConflict::Overwrite => {
                    overwrite_targets = conflicts;
                    source_name.clone()
                }
                MediaCopyConflict::Rename => {
                    let mut chosen = None;
                    for attempt in 1..=999u32 {
                        let candidate = numbered_filename(&source_name, attempt);
                        if query_folder_assets_by_filename(&tx, owner, target_folder, &candidate)?
                            .is_empty()
                        {
                            chosen = Some(candidate);
                            break;
                        }
                    }
                    let candidate = match chosen {
                        Some(candidate) => candidate,
                        None => {
                            // 极端兜底：带随机序号，仍限制在合法展示文件名长度内。
                            let fallback = numbered_filename(&source_name, new_id());
                            if query_folder_assets_by_filename(
                                &tx,
                                owner,
                                target_folder,
                                &fallback,
                            )?
                            .is_empty()
                            {
                                fallback
                            } else {
                                return Err(MediaError::Conflict(
                                    "could not allocate a unique filename".to_owned(),
                                ));
                            }
                        }
                    };
                    candidate
                }
            }
        };
        // 目标文件名必须仍是合法展示名（不参与路径拼接）。
        let filename = validate_filename(&destination_name)?;
        let media_type = source.asset.media_type.clone();
        validate_media_content(&media_type, &source.bytes)?;
        let size = source.bytes.len() as u64;
        let sha256 = sha256_hex(&source.bytes);
        let new_asset_id = format!("media_{}", new_id());
        let created_at = now_ms().max(0);
        let size = i64::try_from(size)
            .map_err(|_| MediaError::Invalid("media size is too large".to_owned()))?;
        // 先写新 blob，再备份旧目标，避免新字节写失败时误删旧资产。
        let storage_key = self.write_blob(&source.bytes)?;
        let mut staged = StagedBlobs::new();
        for existing in &overwrite_targets {
            if let Err(error) = self.stage_blob(&mut staged, &existing.storage_key) {
                let _ = self.remove_blob(&storage_key);
                drop(tx);
                return Err(staged.rollback(error));
            }
        }
        for existing in &overwrite_targets {
            let deleted = match tx.execute(
                "DELETE FROM media_assets WHERE id = ?1 AND tenant_id = ?2 AND user_id = ?3",
                params![existing.id, owner.tenant_id(), owner.user_id()],
            ) {
                Ok(deleted) => deleted,
                Err(error) => {
                    let _ = self.remove_blob(&storage_key);
                    drop(tx);
                    return Err(staged.rollback(database_error(error)));
                }
            };
            if deleted != 1 {
                let _ = self.remove_blob(&storage_key);
                drop(tx);
                return Err(staged.rollback(MediaError::Storage(
                    "media overwrite target was not deleted".to_owned(),
                )));
            }
        }
        let inserted = match tx.execute(
            "INSERT INTO media_assets
                 (id, tenant_id, user_id, filename, media_type, size, sha256, storage_key,
                  created_at, folder_id)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            params![
                new_asset_id,
                owner.tenant_id(),
                owner.user_id(),
                filename,
                media_type,
                size,
                sha256,
                storage_key,
                created_at,
                target_folder
            ],
        ) {
            Ok(inserted) => inserted,
            Err(error) => {
                let _ = self.remove_blob(&storage_key);
                drop(tx);
                return Err(staged.rollback(database_error(error)));
            }
        };
        if inserted != 1 {
            let _ = self.remove_blob(&storage_key);
            drop(tx);
            return Err(staged.rollback(MediaError::Storage(
                "media copy was not persisted".to_owned(),
            )));
        }
        let asset = match query_asset(&tx, owner, &new_asset_id) {
            Ok(Some(asset)) => asset,
            Ok(None) => {
                let _ = self.remove_blob(&storage_key);
                drop(tx);
                return Err(staged.rollback(MediaError::Storage(
                    "media asset was not persisted".to_owned(),
                )));
            }
            Err(error) => {
                let _ = self.remove_blob(&storage_key);
                drop(tx);
                return Err(staged.rollback(error));
            }
        };
        if let Err(error) = tx.commit() {
            let _ = self.remove_blob(&storage_key);
            return Err(staged.rollback(database_error(error)));
        }
        let _ = staged.finish();
        Ok(asset)
    }

    // ---------------------------------------------------------------- 标签

    /// 列出当前归属下的全部标签（按规范化名称排序）。
    pub fn list_tags(&self, owner: &MediaOwner) -> MediaResult<Vec<MediaTag>> {
        validate_owner(owner)?;
        let conn = lock_connection(&self.store)?;
        query_rows(
            &conn,
            "SELECT id, name, created_at, updated_at FROM media_tags
             WHERE tenant_id = ?1 AND user_id = ?2
             ORDER BY name ASC, id ASC",
            &[
                Value::Integer(owner.tenant_id()),
                Value::Text(owner.user_id().to_owned()),
            ],
            tag_from_row,
        )
    }

    /// 创建标签；名称先规范化，同一归属下同名返回 [`MediaError::Conflict`]。
    pub fn create_tag(&self, owner: &MediaOwner, name: &str) -> MediaResult<MediaTag> {
        validate_owner(owner)?;
        let name = normalize_media_tag(name)?;
        let mut conn = lock_connection(&self.store)?;
        let tx = conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(database_error)?;
        if query_tag_by_name(&tx, owner, &name)?.is_some() {
            return Err(MediaError::Conflict(
                "a tag with this name already exists".to_owned(),
            ));
        }
        let id = format!("tag_{}", new_id());
        let now = now_ms().max(0);
        tx.execute(
            "INSERT INTO media_tags (id, tenant_id, user_id, name, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?5)",
            params![id, owner.tenant_id(), owner.user_id(), name, now],
        )
        .map_err(tag_conflict)?;
        let tag = query_tag(&tx, owner, &id)?
            .ok_or_else(|| MediaError::Storage("media tag was not persisted".to_owned()))?;
        tx.commit().map_err(database_error)?;
        Ok(tag)
    }

    /// 重命名标签；不存在 / 跨归属返回 [`MediaError::NotFound`]，重名返回
    /// [`MediaError::Conflict`]。
    pub fn update_tag(&self, owner: &MediaOwner, id: &str, name: &str) -> MediaResult<MediaTag> {
        validate_owner(owner)?;
        validate_id(id, "tag id")?;
        let name = normalize_media_tag(name)?;
        let mut conn = lock_connection(&self.store)?;
        let tx = conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(database_error)?;
        let current = query_tag(&tx, owner, id)?
            .ok_or_else(|| MediaError::NotFound("media tag does not exist".to_owned()))?;
        let duplicate: i64 = tx
            .query_row(
                "SELECT COUNT(*) FROM media_tags
                 WHERE tenant_id = ?1 AND user_id = ?2 AND name = ?3 AND id <> ?4",
                params![owner.tenant_id(), owner.user_id(), name, id],
                |row| row.get(0),
            )
            .map_err(database_error)?;
        if duplicate > 0 {
            return Err(MediaError::Conflict(
                "a tag with this name already exists".to_owned(),
            ));
        }
        let now = now_ms().max(current.updated_at);
        tx.execute(
            "UPDATE media_tags SET name = ?1, updated_at = ?2
             WHERE id = ?3 AND tenant_id = ?4 AND user_id = ?5",
            params![name, now, id, owner.tenant_id(), owner.user_id()],
        )
        .map_err(tag_conflict)?;
        let tag = query_tag(&tx, owner, id)?
            .ok_or_else(|| MediaError::Storage("media tag was not persisted".to_owned()))?;
        tx.commit().map_err(database_error)?;
        Ok(tag)
    }

    /// 删除标签（媒体关联随外键级联删除）；不存在 / 跨归属返回 `Ok(false)`。
    pub fn delete_tag(&self, owner: &MediaOwner, id: &str) -> MediaResult<bool> {
        validate_owner(owner)?;
        validate_id(id, "tag id")?;
        let conn = lock_connection(&self.store)?;
        let deleted = conn
            .execute(
                "DELETE FROM media_tags WHERE id = ?1 AND tenant_id = ?2 AND user_id = ?3",
                params![id, owner.tenant_id(), owner.user_id()],
            )
            .map_err(database_error)?;
        Ok(deleted > 0)
    }

    /// 列出某个媒体当前关联的标签（按名称排序）；媒体不存在 / 跨归属返回
    /// [`MediaError::NotFound`]。
    pub fn list_media_tags(
        &self,
        owner: &MediaOwner,
        media_id: &str,
    ) -> MediaResult<Vec<MediaTag>> {
        validate_owner(owner)?;
        validate_id(media_id, "media id")?;
        let conn = lock_connection(&self.store)?;
        if query_asset(&conn, owner, media_id)?.is_none() {
            return Err(MediaError::NotFound(
                "media asset does not exist".to_owned(),
            ));
        }
        query_asset_tags(&conn, owner, media_id)
    }

    /// 设置 / 增加 / 移除某个媒体的标签，返回更新后的标签列表。
    ///
    /// 名称按 [`normalize_media_tag`] 规范化并去重；媒体不存在 / 跨归属返回
    /// [`MediaError::NotFound`]；单个媒体超过 [`MEDIA_MAX_TAGS_PER_ASSET`] 个标签则整次操作
    /// 回滚并返回 [`MediaError::Invalid`]。`Remove` 只删除关联，不删除标签本身。
    pub fn set_media_tags(
        &self,
        owner: &MediaOwner,
        media_id: &str,
        tags: &[String],
        mode: MediaTagMode,
    ) -> MediaResult<Vec<MediaTag>> {
        validate_owner(owner)?;
        validate_id(media_id, "media id")?;
        let mut normalized: Vec<String> = Vec::new();
        for raw in tags {
            let name = normalize_media_tag(raw)?;
            if !normalized.iter().any(|existing| existing == &name) {
                normalized.push(name);
            }
        }
        if mode != MediaTagMode::Remove && normalized.len() > MEDIA_MAX_TAGS_PER_ASSET {
            return Err(MediaError::Invalid(format!(
                "at most {MEDIA_MAX_TAGS_PER_ASSET} tags may be assigned to one media asset"
            )));
        }
        let mut conn = lock_connection(&self.store)?;
        let tx = conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(database_error)?;
        if query_asset(&tx, owner, media_id)?.is_none() {
            return Err(MediaError::NotFound(
                "media asset does not exist".to_owned(),
            ));
        }
        let now = now_ms().max(0);
        match mode {
            MediaTagMode::Replace | MediaTagMode::Add => {
                if mode == MediaTagMode::Replace {
                    tx.execute(
                        "DELETE FROM media_asset_tags
                         WHERE media_id = ?1 AND tenant_id = ?2 AND user_id = ?3",
                        params![media_id, owner.tenant_id(), owner.user_id()],
                    )
                    .map_err(database_error)?;
                }
                for name in &normalized {
                    let tag_id = ensure_tag(&tx, owner, name, now)?;
                    tx.execute(
                        "INSERT OR IGNORE INTO media_asset_tags
                             (media_id, tag_id, tenant_id, user_id, created_at)
                         VALUES (?1, ?2, ?3, ?4, ?5)",
                        params![media_id, tag_id, owner.tenant_id(), owner.user_id(), now],
                    )
                    .map_err(database_error)?;
                }
                if mode == MediaTagMode::Add {
                    let count: i64 = tx
                        .query_row(
                            "SELECT COUNT(*) FROM media_asset_tags
                             WHERE media_id = ?1 AND tenant_id = ?2 AND user_id = ?3",
                            params![media_id, owner.tenant_id(), owner.user_id()],
                            |row| row.get(0),
                        )
                        .map_err(database_error)?;
                    if count > MEDIA_MAX_TAGS_PER_ASSET as i64 {
                        return Err(MediaError::Invalid(format!(
                            "at most {MEDIA_MAX_TAGS_PER_ASSET} tags may be assigned to one media asset"
                        )));
                    }
                }
            }
            MediaTagMode::Remove => {
                for name in &normalized {
                    tx.execute(
                        "DELETE FROM media_asset_tags
                         WHERE media_id = ?1 AND tenant_id = ?2 AND user_id = ?3
                           AND tag_id IN (
                               SELECT id FROM media_tags
                               WHERE tenant_id = ?2 AND user_id = ?3 AND name = ?4
                           )",
                        params![media_id, owner.tenant_id(), owner.user_id(), name],
                    )
                    .map_err(database_error)?;
                }
            }
        }
        let result = query_asset_tags(&tx, owner, media_id)?;
        tx.commit().map_err(database_error)?;
        Ok(result)
    }

    // ---------------------------------------------------------------- 分享

    /// 为媒体创建分享链接（只接收 token 的 SHA-256 摘要，明文 token 由网关生成并只返回一次）。
    ///
    /// `ttl_ms` 必须在 [`MEDIA_SHARE_MIN_TTL_MS`]..=[`MEDIA_SHARE_MAX_TTL_MS`] 内；媒体不存在 /
    /// 跨归属返回 [`MediaError::NotFound`]。
    pub fn create_share(
        &self,
        owner: &MediaOwner,
        media_id: &str,
        token_hash: &str,
        ttl_ms: i64,
    ) -> MediaResult<MediaShare> {
        validate_owner(owner)?;
        validate_id(media_id, "media id")?;
        validate_token_hash(token_hash)?;
        if !(MEDIA_SHARE_MIN_TTL_MS..=MEDIA_SHARE_MAX_TTL_MS).contains(&ttl_ms) {
            return Err(MediaError::Invalid(format!(
                "share ttl must be within {MEDIA_SHARE_MIN_TTL_MS}..={MEDIA_SHARE_MAX_TTL_MS} ms"
            )));
        }
        let mut conn = lock_connection(&self.store)?;
        let tx = conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(database_error)?;
        if query_asset(&tx, owner, media_id)?.is_none() {
            return Err(MediaError::NotFound(
                "media asset does not exist".to_owned(),
            ));
        }
        let id = format!("share_{}", new_id());
        let created_at = now_ms().max(0);
        let expires_at = created_at
            .checked_add(ttl_ms)
            .ok_or_else(|| MediaError::Invalid("share expiry is out of range".to_owned()))?;
        tx.execute(
            "INSERT INTO media_shares
                 (id, token_hash, media_id, tenant_id, user_id, created_at, expires_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                id,
                token_hash,
                media_id,
                owner.tenant_id(),
                owner.user_id(),
                created_at,
                expires_at
            ],
        )
        .map_err(|error| {
            if is_unique_violation(&error) {
                MediaError::Conflict("share token is not unique".to_owned())
            } else {
                database_error(error)
            }
        })?;
        let share = query_share(&tx, owner, &id)?
            .ok_or_else(|| MediaError::Storage("media share was not persisted".to_owned()))?;
        tx.commit().map_err(database_error)?;
        Ok(share)
    }

    /// 列出当前归属创建的全部分享（含已过期 / 已撤销，客户端可按字段判断）。
    pub fn list_shares(&self, owner: &MediaOwner) -> MediaResult<Vec<MediaShare>> {
        validate_owner(owner)?;
        let conn = lock_connection(&self.store)?;
        query_rows(
            &conn,
            "SELECT id, media_id, created_at, expires_at, revoked_at
             FROM media_shares
             WHERE tenant_id = ?1 AND user_id = ?2
             ORDER BY created_at DESC, id DESC",
            &[
                Value::Integer(owner.tenant_id()),
                Value::Text(owner.user_id().to_owned()),
            ],
            share_from_row,
        )
    }

    /// 撤销分享（幂等）；不存在 / 跨归属返回 `Ok(false)`。
    pub fn revoke_share(&self, owner: &MediaOwner, share_id: &str) -> MediaResult<bool> {
        validate_owner(owner)?;
        validate_id(share_id, "share id")?;
        let conn = lock_connection(&self.store)?;
        let now = now_ms().max(0);
        let updated = conn
            .execute(
                "UPDATE media_shares SET revoked_at = COALESCE(revoked_at, ?1)
                 WHERE id = ?2 AND tenant_id = ?3 AND user_id = ?4 AND revoked_at IS NULL",
                params![now, share_id, owner.tenant_id(), owner.user_id()],
            )
            .map_err(database_error)?;
        if updated > 0 {
            return Ok(true);
        }
        let exists: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM media_shares
                 WHERE id = ?1 AND tenant_id = ?2 AND user_id = ?3",
                params![share_id, owner.tenant_id(), owner.user_id()],
                |row| row.get(0),
            )
            .map_err(database_error)?;
        Ok(exists > 0)
    }

    /// 按 token 摘要读取有效（未过期、未撤销）分享的真实媒体内容。
    ///
    /// 摘要不存在 / 已过期 / 已撤销返回 `Ok(None)`；资产字节仍做与普通读取相同的完整性校验。
    pub fn read_shared_content(&self, token_hash: &str) -> MediaResult<Option<MediaContent>> {
        validate_token_hash(token_hash)?;
        let now = now_ms().max(0);
        let found = {
            let conn = lock_connection(&self.store)?;
            conn.query_row(
                "SELECT media_id, tenant_id, user_id FROM media_shares
                 WHERE token_hash = ?1 AND revoked_at IS NULL AND expires_at > ?2",
                params![token_hash, now],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, i64>(1)?,
                        row.get::<_, String>(2)?,
                    ))
                },
            )
            .optional()
            .map_err(database_error)?
        };
        let Some((media_id, tenant_id, user_id)) = found else {
            return Ok(None);
        };
        let owner = MediaOwner::new(user_id, tenant_id);
        self.read_media_content(&owner, &media_id)
    }

    // ---------------------------------------------------------------- 内部

    fn blob_path(&self, storage_key: &str) -> MediaResult<PathBuf> {
        validate_storage_key(storage_key)?;
        Ok(self.root.join(storage_key))
    }

    /// 校验资产对应的真实 blob 存在、是普通文件且尺寸与元数据一致。
    fn verify_blob_exists(&self, asset: &MediaAsset) -> MediaResult<()> {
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
        Ok(())
    }

    /// 把旧 blob 原子移入隔离备份目录；已缺失视为没有字节需要保护。
    ///
    /// 非普通文件、非法存储键或重命名失败都返回错误且不改变旧 blob；调用方负责回滚事务并
    /// 恢复此前已备份的其它资产。
    fn stage_blob(&self, staged: &mut StagedBlobs, storage_key: &str) -> MediaResult<()> {
        let original = self.blob_path(storage_key)?;
        match fs::symlink_metadata(&original) {
            Ok(metadata) if metadata.file_type().is_file() => {}
            Ok(_) => {
                return Err(MediaError::Storage(
                    "media content is not a regular file".to_owned(),
                ));
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(io_error(error)),
        }
        let backup = staged.ensure_dir(&self.root)?.join(storage_key);
        fs::rename(&original, &backup).map_err(io_error)?;
        staged.entries.push(StagedBlob { original, backup });
        Ok(())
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
        folder_id: Option<&str>,
    ) -> MediaResult<MediaAsset> {
        let mut conn = lock_connection(&self.store)?;
        let tx = conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(database_error)?;
        tx.execute(
            "INSERT INTO media_assets
                 (id, tenant_id, user_id, filename, media_type, size, sha256, storage_key,
                  created_at, folder_id)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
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
                created_at,
                folder_id
            ],
        )
        .map_err(database_error)?;
        let asset = query_asset(&tx, owner, id)?
            .ok_or_else(|| MediaError::Storage("media asset was not persisted".to_owned()))?;
        tx.commit().map_err(database_error)?;
        Ok(asset)
    }
}

struct StagedBlob {
    original: PathBuf,
    backup: PathBuf,
}

/// 事务提交前保存旧 blob 的隔离备份；提交前失败恢复旧文件，提交成功后只清理备份。
struct StagedBlobs {
    dir: Option<PathBuf>,
    entries: Vec<StagedBlob>,
    committed: bool,
}

impl StagedBlobs {
    fn new() -> Self {
        Self {
            dir: None,
            entries: Vec::new(),
            committed: false,
        }
    }

    fn ensure_dir(&mut self, root: &Path) -> MediaResult<&Path> {
        if self.dir.is_none() {
            for _ in 0..8 {
                let dir = root.join(format!(".blob-staging-{}", new_id()));
                match fs::create_dir(&dir) {
                    Ok(()) => {
                        self.dir = Some(dir);
                        break;
                    }
                    Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                    Err(error) => return Err(io_error(error)),
                }
            }
        }
        self.dir.as_deref().ok_or_else(|| {
            MediaError::Storage("could not allocate a media backup directory".to_owned())
        })
    }

    /// 事务失败：把备份移回原键；任何一步失败都保留备份供 Drop 重试，绝不覆盖已有路径。
    fn restore(&mut self) -> MediaResult<()> {
        let mut first_error = None;
        let mut leftovers = Vec::new();
        while let Some(entry) = self.entries.pop() {
            match fs::symlink_metadata(&entry.original) {
                Ok(_) => {
                    first_error.get_or_insert_with(|| {
                        MediaError::Storage("media restore target already exists".to_owned())
                    });
                    leftovers.push(entry);
                    continue;
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => {
                    first_error.get_or_insert_with(|| io_error(error));
                    leftovers.push(entry);
                    continue;
                }
            }
            match fs::rename(&entry.backup, &entry.original) {
                Ok(()) => {}
                Err(error) => {
                    first_error.get_or_insert_with(|| io_error(error));
                    leftovers.push(entry);
                }
            }
        }
        self.entries = leftovers;
        if self.entries.is_empty()
            && let Err(error) = self.remove_dir()
        {
            first_error.get_or_insert(error);
        }
        match first_error {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }

    /// 提交成功：旧行已不可见，只删除备份；失败的清理由 Drop 再试一次。
    fn finish(&mut self) -> MediaResult<()> {
        self.committed = true;
        self.cleanup_backups()
    }

    fn cleanup_backups(&mut self) -> MediaResult<()> {
        let mut first_error = None;
        let mut leftovers = Vec::new();
        while let Some(entry) = self.entries.pop() {
            match fs::remove_file(&entry.backup) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => {
                    first_error.get_or_insert_with(|| io_error(error));
                    leftovers.push(entry);
                }
            }
        }
        self.entries = leftovers;
        if self.entries.is_empty()
            && let Err(error) = self.remove_dir()
        {
            first_error.get_or_insert(error);
        }
        match first_error {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }

    fn remove_dir(&mut self) -> MediaResult<()> {
        let Some(dir) = self.dir.take() else {
            return Ok(());
        };
        match fs::remove_dir(&dir) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => {
                self.dir = Some(dir);
                Err(io_error(error))
            }
        }
    }

    fn rollback(mut self, cause: MediaError) -> MediaError {
        match self.restore() {
            Ok(()) => cause,
            Err(error) => error,
        }
    }
}

impl Drop for StagedBlobs {
    fn drop(&mut self) {
        if self.committed {
            let _ = self.cleanup_backups();
        } else {
            let _ = self.restore();
        }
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

/// 校验文件夹展示名称：trim 后 1..=100 字符，拒绝路径分隔符、控制字符与 `.` / `..`。
fn validate_folder_name(raw: &str) -> MediaResult<String> {
    let name = raw.trim();
    if name.is_empty() {
        return Err(MediaError::Invalid(
            "folder name must not be blank".to_owned(),
        ));
    }
    if name.chars().count() > MEDIA_FOLDER_NAME_MAX_CHARS {
        return Err(MediaError::Invalid(format!(
            "folder name exceeds {MEDIA_FOLDER_NAME_MAX_CHARS} characters"
        )));
    }
    if name
        .chars()
        .any(|c| c == '\0' || c == '/' || c == '\\' || c.is_control())
        || name == "."
        || name == ".."
    {
        return Err(MediaError::Invalid(
            "folder name must not contain path separators, control characters or be '.' / '..'"
                .to_owned(),
        ));
    }
    Ok(name.to_owned())
}

/// 规范化媒体标签名：trim、去掉前导 `#`、折叠空白、转小写；长度 1..=32，拒绝控制字符。
///
/// 这是标签唯一的规范化入口：创建、重命名、设置关联与列表过滤都调用它。
pub fn normalize_media_tag(raw: &str) -> MediaResult<String> {
    let mut out = String::new();
    let mut pending_space = false;
    for ch in raw.trim().trim_start_matches('#').trim().chars() {
        if ch == '\0' || ch.is_control() {
            return Err(MediaError::Invalid(
                "tag name must not contain control characters".to_owned(),
            ));
        }
        if ch.is_whitespace() {
            pending_space = !out.is_empty();
            continue;
        }
        if pending_space {
            out.push(' ');
            pending_space = false;
        }
        for lower in ch.to_lowercase() {
            out.push(lower);
        }
    }
    let out = out.trim().to_owned();
    if out.is_empty() {
        return Err(MediaError::Invalid("tag name must not be blank".to_owned()));
    }
    if out.chars().count() > MEDIA_TAG_NAME_MAX_CHARS {
        return Err(MediaError::Invalid(format!(
            "tag name exceeds {MEDIA_TAG_NAME_MAX_CHARS} characters"
        )));
    }
    Ok(out)
}

/// 转义 `LIKE` 模式中的 `%` / `_` / `\`，让搜索关键字按字面量匹配。
fn escape_like_pattern(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        if matches!(ch, '\\' | '%' | '_') {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

fn is_unique_violation(error: &rusqlite::Error) -> bool {
    matches!(
        error,
        rusqlite::Error::SqliteFailure(code, _)
            if code.code == rusqlite::ErrorCode::ConstraintViolation
                && (code.extended_code == 2067 || code.extended_code == 1555)
    )
}

fn folder_conflict(error: rusqlite::Error) -> MediaError {
    if is_unique_violation(&error) {
        MediaError::Conflict("a folder with this name already exists".to_owned())
    } else {
        database_error(error)
    }
}

fn tag_conflict(error: rusqlite::Error) -> MediaError {
    if is_unique_violation(&error) {
        MediaError::Conflict("a tag with this name already exists".to_owned())
    } else {
        database_error(error)
    }
}

fn validate_token_hash(token_hash: &str) -> MediaResult<()> {
    if token_hash.len() != 64
        || !token_hash
            .chars()
            .all(|c| matches!(c, '0'..='9' | 'a'..='f'))
    {
        return Err(MediaError::Invalid(
            "share token hash is invalid".to_owned(),
        ));
    }
    Ok(())
}

/// 把 `name.ext` 拆成 stem 与扩展名（扩展名含前导 `.`）；无扩展名时 ext 为空。
fn split_stem_ext(filename: &str) -> (&str, &str) {
    match filename.rfind('.') {
        Some(index) if index > 0 => (&filename[..index], &filename[index..]),
        _ => (filename, ""),
    }
}

/// 在长度上限内拼出 `stem + suffix + ext`；超出时优先截断 stem，必要时丢弃扩展名。
fn compose_numbered_filename(stem: &str, ext: &str, suffix: &str) -> String {
    let candidate = format!("{stem}{suffix}{ext}");
    if candidate.chars().count() <= MEDIA_MAX_FILENAME_CHARS {
        return candidate;
    }
    let fixed = suffix.chars().count() + ext.chars().count();
    if fixed >= MEDIA_MAX_FILENAME_CHARS {
        return format!("file{suffix}");
    }
    let budget = MEDIA_MAX_FILENAME_CHARS - fixed;
    let stem: String = stem.chars().take(budget).collect();
    let stem = stem.trim_end();
    let stem = if stem.is_empty() { "f" } else { stem };
    format!("{stem}{suffix}{ext}")
}

/// `name.ext` 的第 `suffix` 个变体：`stem (suffix).ext`。
fn numbered_filename(filename: &str, suffix: impl std::fmt::Display) -> String {
    let (stem, ext) = split_stem_ext(filename);
    compose_numbered_filename(stem, ext, &format!(" ({suffix})"))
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
    let folder_id: Option<String> = row.get(7)?;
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
    if let Some(folder_id) = &folder_id {
        if validate_id(folder_id, "folder id").is_err() {
            return Err(corrupt(7, "media folder id is invalid"));
        }
    }
    Ok(MediaAsset {
        id,
        filename,
        media_type,
        size,
        sha256,
        storage_key,
        created_at,
        folder_id,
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

fn folder_from_row(row: &Row<'_>) -> rusqlite::Result<MediaFolder> {
    let id: String = row.get(0)?;
    let parent_id: Option<String> = row.get(1)?;
    let name: String = row.get(2)?;
    let created_at: i64 = row.get(3)?;
    let updated_at: i64 = row.get(4)?;
    if validate_id(&id, "folder id").is_err() {
        return Err(corrupt(0, "folder id is invalid"));
    }
    if let Some(parent_id) = &parent_id
        && validate_id(parent_id, "folder parent id").is_err()
    {
        return Err(corrupt(1, "folder parent id is invalid"));
    }
    if validate_folder_name(&name).is_err() || name != name.trim() {
        return Err(corrupt(2, "folder name is invalid"));
    }
    if created_at < 0 {
        return Err(corrupt(3, "folder created_at is negative"));
    }
    if updated_at < created_at {
        return Err(corrupt(4, "folder updated_at precedes created_at"));
    }
    Ok(MediaFolder {
        id,
        parent_id,
        name,
        created_at,
        updated_at,
    })
}

fn tag_from_row(row: &Row<'_>) -> rusqlite::Result<MediaTag> {
    let id: String = row.get(0)?;
    let name: String = row.get(1)?;
    let created_at: i64 = row.get(2)?;
    let updated_at: i64 = row.get(3)?;
    if validate_id(&id, "tag id").is_err() {
        return Err(corrupt(0, "tag id is invalid"));
    }
    match normalize_media_tag(&name) {
        Ok(normalized) if normalized == name => {}
        _ => return Err(corrupt(1, "tag name is not normalized")),
    }
    if created_at < 0 {
        return Err(corrupt(2, "tag created_at is negative"));
    }
    if updated_at < created_at {
        return Err(corrupt(3, "tag updated_at precedes created_at"));
    }
    Ok(MediaTag {
        id,
        name,
        created_at,
        updated_at,
    })
}

fn share_from_row(row: &Row<'_>) -> rusqlite::Result<MediaShare> {
    let id: String = row.get(0)?;
    let media_id: String = row.get(1)?;
    let created_at: i64 = row.get(2)?;
    let expires_at: i64 = row.get(3)?;
    let revoked_at: Option<i64> = row.get(4)?;
    if validate_id(&id, "share id").is_err() {
        return Err(corrupt(0, "share id is invalid"));
    }
    if validate_id(&media_id, "media id").is_err() {
        return Err(corrupt(1, "share media id is invalid"));
    }
    if created_at < 0 {
        return Err(corrupt(2, "share created_at is negative"));
    }
    if expires_at <= created_at {
        return Err(corrupt(3, "share expires_at does not follow created_at"));
    }
    if let Some(revoked_at) = revoked_at
        && revoked_at < created_at
    {
        return Err(corrupt(4, "share revoked_at precedes created_at"));
    }
    Ok(MediaShare {
        id,
        media_id,
        created_at,
        expires_at,
        revoked_at,
    })
}

fn query_folder(
    conn: &Connection,
    owner: &MediaOwner,
    id: &str,
) -> MediaResult<Option<MediaFolder>> {
    conn.query_row(
        "SELECT id, parent_id, name, created_at, updated_at FROM media_folders
         WHERE id = ?1 AND tenant_id = ?2 AND user_id = ?3",
        params![id, owner.tenant_id(), owner.user_id()],
        folder_from_row,
    )
    .optional()
    .map_err(database_error)
}

fn query_tag(conn: &Connection, owner: &MediaOwner, id: &str) -> MediaResult<Option<MediaTag>> {
    conn.query_row(
        "SELECT id, name, created_at, updated_at FROM media_tags
         WHERE id = ?1 AND tenant_id = ?2 AND user_id = ?3",
        params![id, owner.tenant_id(), owner.user_id()],
        tag_from_row,
    )
    .optional()
    .map_err(database_error)
}

fn query_tag_by_name(
    conn: &Connection,
    owner: &MediaOwner,
    name: &str,
) -> MediaResult<Option<MediaTag>> {
    conn.query_row(
        "SELECT id, name, created_at, updated_at FROM media_tags
         WHERE name = ?1 AND tenant_id = ?2 AND user_id = ?3",
        params![name, owner.tenant_id(), owner.user_id()],
        tag_from_row,
    )
    .optional()
    .map_err(database_error)
}

fn query_share(conn: &Connection, owner: &MediaOwner, id: &str) -> MediaResult<Option<MediaShare>> {
    conn.query_row(
        "SELECT id, media_id, created_at, expires_at, revoked_at FROM media_shares
         WHERE id = ?1 AND tenant_id = ?2 AND user_id = ?3",
        params![id, owner.tenant_id(), owner.user_id()],
        share_from_row,
    )
    .optional()
    .map_err(database_error)
}

fn query_asset_tags(
    conn: &Connection,
    owner: &MediaOwner,
    media_id: &str,
) -> MediaResult<Vec<MediaTag>> {
    query_rows(
        conn,
        "SELECT t.id, t.name, t.created_at, t.updated_at
         FROM media_asset_tags mat
         JOIN media_tags t ON t.id = mat.tag_id
         WHERE mat.media_id = ?1 AND mat.tenant_id = ?2 AND mat.user_id = ?3
           AND t.tenant_id = ?2 AND t.user_id = ?3
         ORDER BY t.name ASC, t.id ASC",
        &[
            Value::Text(media_id.to_owned()),
            Value::Integer(owner.tenant_id()),
            Value::Text(owner.user_id().to_owned()),
        ],
        tag_from_row,
    )
}

fn ensure_tag(conn: &Connection, owner: &MediaOwner, name: &str, now: i64) -> MediaResult<String> {
    if let Some(tag) = query_tag_by_name(conn, owner, name)? {
        return Ok(tag.id);
    }
    let id = format!("tag_{}", new_id());
    conn.execute(
        "INSERT INTO media_tags (id, tenant_id, user_id, name, created_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?5)",
        params![id, owner.tenant_id(), owner.user_id(), name, now],
    )
    .map_err(tag_conflict)?;
    Ok(id)
}

/// 目标文件夹内与给定文件名相同（大小写不敏感）的资产。
fn query_folder_assets_by_filename(
    conn: &Connection,
    owner: &MediaOwner,
    folder_id: Option<&str>,
    filename: &str,
) -> MediaResult<Vec<MediaAsset>> {
    let (sql, args): (String, Vec<Value>) = match folder_id {
        Some(folder_id) => (
            format!(
                "SELECT {SELECT_COLUMNS} FROM media_assets
                 WHERE tenant_id = ?1 AND user_id = ?2 AND folder_id = ?3
                   AND filename = ?4 COLLATE NOCASE
                 ORDER BY created_at ASC, id ASC"
            ),
            vec![
                Value::Integer(owner.tenant_id()),
                Value::Text(owner.user_id().to_owned()),
                Value::Text(folder_id.to_owned()),
                Value::Text(filename.to_owned()),
            ],
        ),
        None => (
            format!(
                "SELECT {SELECT_COLUMNS} FROM media_assets
                 WHERE tenant_id = ?1 AND user_id = ?2 AND folder_id IS NULL
                   AND filename = ?3 COLLATE NOCASE
                 ORDER BY created_at ASC, id ASC"
            ),
            vec![
                Value::Integer(owner.tenant_id()),
                Value::Text(owner.user_id().to_owned()),
                Value::Text(filename.to_owned()),
            ],
        ),
    };
    query_rows(conn, &sql, &args, media_from_row)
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
