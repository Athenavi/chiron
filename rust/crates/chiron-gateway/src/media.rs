//! 鉴权媒体资产 HTTP API（`/v1/media`），按认证用户的 `id` + `tenant_id` 隔离。
//!
//! 第一切片能力：
//! - `GET /v1/media?limit=&offset=&media_type=`：分页列出当前用户的媒体元数据，可按真实
//!   媒体类型筛选（仅 png / jpeg / webp / gif / text/plain）；只返回安全元数据，不含
//!   `storage_key`、磁盘路径、base64 内容；
//! - `GET /v1/media/{id}`：一条元数据；不存在或属于他人 / 其它租户统一 404；
//! - `GET /v1/media/{id}/content`：真实内容，JSON `{id, mediaType, size, sha256,
//!   dataBase64}`；字节仍由 store 写入真实文件，JSON 只在响应时编码，不落库 base64；
//! - `POST /v1/media`：JSON `{filename, mediaType, dataBase64}` 上传，服务端严格校验 base64
//!   长度/规范性与解码后大小（≤ 512 KiB）、magic bytes/结构、UTF-8，并拒绝 SVG/HTML/JS 与
//!   伪装类型；返回真实资产（201）；
//! - `DELETE /v1/media/{id}`：删除当前用户的一条资产（先删文件、后删行），成功 204。
//!
//! 鉴权沿用 `rbac`：读取（列表 / 元数据 / 内容）需要 `chat:read`，上传 / 删除需要
//! `chat:write`；未知或他人的 id 一律 404，不泄漏存在性。未注入 Media 存储（例如默认内存
//! 状态或未配置媒体目录）时路由返回 500（fail-closed，不伪造空列表或成功）。内容损坏 /
//! 缺文件 / 存储键异常由 store 返回错误 → 500，不返回空内容。
//!
//! **未实现 / 不伪装**：
//! - `GET /v1/media/{id}/content` 仍返回 JSON + base64（`?download=1` 只加安全的
//!   `Content-Disposition`，不是原始二进制流）；缩略图 / 图片解码 / 转码不提供，缩略图路由
//!   在确认归属后诚实返回 501；没有分块上传；
//! - 文件夹 / 标签 / 移动 / 复制 / 属性 / 分享 token（只读、可过期、可撤销）由姊妹模块
//!   `media_complete` 提供；分享内容的公开读取 `/v1/media/share/{token}` 返回原始字节；
//! - 客户端上传目前只允许 512 KiB 以内的内联 base64；`/v1/media` 路由使用独立的请求体
//!   上限 [`MEDIA_UPLOAD_BODY_MAX_BYTES`]（512 KiB 规范 base64 + JSON 字段余量），因此默认
//!   64 KiB 的通用 `config.max_body_bytes` 不再阻断媒体允许的上限；其它路由的上限不变；
//! - 没有任何把媒体内容注入 Provider/消息的链路；`filename` 是不可信展示文本。

use std::collections::HashMap;
use std::sync::Arc;

use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse as _, Response};
use serde::{Deserialize, Serialize};

use chiron_store::{
    MEDIA_ALLOWED_TYPES, MEDIA_DEFAULT_PAGE_LIMIT, MEDIA_MAX_BYTES, MEDIA_PAGE_MAX_LIMIT,
    MediaAsset, MediaCopyConflict, MediaError, MediaFolder, MediaOwner, MediaPage, MediaQuery,
    MediaShare, MediaTag, MediaTagMode, MediaVault, NewMedia,
};

use crate::AppState;
use crate::auth::AuthUser;
use crate::config::{
    ERROR_CODE_BAD_REQUEST, ERROR_CODE_NOT_FOUND, ERROR_CODE_PAYLOAD_TOO_LARGE,
    ERROR_MESSAGE_INVALID_REQUEST_BODY, ERROR_MESSAGE_NOT_FOUND,
};
use crate::error::error_response;
use crate::rbac;
use crate::router::{
    internal_error, parse_required_body, read_json_body, require_permission, success_json,
};

pub use chiron_store::{
    MEDIA_MAX_FILENAME_CHARS, MEDIA_STORAGE_KEY_MAX_CHARS, validate_media_content,
};

/// 媒体路由前缀（固定，不开放为配置）。
pub const MEDIA_PATH: &str = "/v1/media";
/// 媒体输入非法时的错误码（HTTP 400，沿用 `bad_request`）。
pub const ERROR_MESSAGE_INVALID_MEDIA: &str = "media is invalid";
/// 媒体列表 / 查询参数非法时的文案（HTTP 400）。
pub const ERROR_MESSAGE_INVALID_MEDIA_QUERY: &str = "media query parameters are invalid";
/// 媒体内容超过上限时的文案（HTTP 413，沿用 `payload_too_large`）。
pub const ERROR_MESSAGE_MEDIA_TOO_LARGE: &str = "media exceeds the maximum allowed size";
/// 上传 JSON 中 `dataBase64` 允许的最大字符数（512 KiB 的标准 base64 长度）。
pub const MEDIA_UPLOAD_MAX_BASE64_BYTES: usize = MEDIA_MAX_BYTES.div_ceil(3) * 4;
/// `/v1/media` 路由专用的请求体上限：最大 base64 负载 + JSON 字段 / 文件名转义余量。
///
/// 只用于媒体路由的 [`RequestBodyLimitLayer`](tower_http::limit::RequestBodyLimitLayer)、
/// Content-Length 预检与上传处理器的 `read_json_body`；其它路由继续使用
/// `config.max_body_bytes`，默认 64 KiB 的全局安全语义不变。
pub const MEDIA_UPLOAD_BODY_MAX_BYTES: usize = MEDIA_UPLOAD_MAX_BASE64_BYTES + 8 * 1024;

/// 一次媒体存储操作的结果分类。
///
/// 与 [`Result`] 分开是因为路由需要区分“未找到（404）”“输入非法（400）”“过大（413）”
/// 与“存储未注入 / 失败（500）”；401 / 403 已由 `require_permission` 在调用存储前处理。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MediaOutcome<T> {
    /// 操作成功，附带结果。
    Success(T),
    /// 目标不存在，或不属于当前认证用户 + 租户；路由返回 404（不泄漏存在性）。
    NotFound,
    /// 输入不符合约束（文件名 / 类型 / 内容 / 分页 / 查询等）；路由返回 400。
    Invalid,
    /// 内容超过大小上限；路由返回 413。
    TooLarge,
    /// 名称冲突或状态冲突；路由返回 409。
    Conflict,
    /// 存储未注入、执行失败或数据损坏；路由返回 500（fail-closed）。
    Unavailable,
}

/// 读取与写入当前认证用户 + 租户的媒体资产。
///
/// 实现必须线程安全（由 [`crate::AppState`] 放进 `Arc` 并在多个请求间共享），必须自行校验
/// `user.id` 非空与 `user.tenant_id` 为正，且所有读写都只能使用传入的 `user` 作用域。
pub trait MediaStore: Send + Sync {
    /// 分页列出 / 类型筛选当前用户的媒体元数据。
    fn try_list_media(&self, user: &AuthUser, query: &MediaQuery) -> MediaOutcome<MediaPage>;

    /// 为当前用户创建媒体资产。
    fn try_create_media(&self, user: &AuthUser, new: NewMedia) -> MediaOutcome<MediaAsset>;

    /// 读取当前用户的一条媒体元数据。
    fn try_get_media(&self, user: &AuthUser, id: &str) -> MediaOutcome<MediaAsset>;

    /// 读取当前用户的一条媒体真实内容（已校验摘要 / 尺寸）。
    fn try_read_media_content(
        &self,
        user: &AuthUser,
        id: &str,
    ) -> MediaOutcome<chiron_store::MediaContent>;

    /// 删除当前用户的一条媒体资产（DB + 文件清理）。
    fn try_delete_media(&self, user: &AuthUser, id: &str) -> MediaOutcome<()>;

    // ---- 媒体库管理（v22）。默认实现返回 Unavailable，自定义 MediaStore 可按需覆盖。 ----

    /// 列出当前用户的文件夹。
    fn try_list_folders(&self, _user: &AuthUser) -> MediaOutcome<Vec<MediaFolder>> {
        MediaOutcome::Unavailable
    }

    /// 创建文件夹（父目录必须同归属；同级重名冲突）。
    fn try_create_folder(
        &self,
        _user: &AuthUser,
        _name: &str,
        _parent_id: Option<&str>,
    ) -> MediaOutcome<MediaFolder> {
        MediaOutcome::Unavailable
    }

    /// 重命名和 / 或移动文件夹。
    fn try_update_folder(
        &self,
        _user: &AuthUser,
        _id: &str,
        _name: Option<&str>,
        _set_parent: Option<Option<&str>>,
    ) -> MediaOutcome<MediaFolder> {
        MediaOutcome::Unavailable
    }

    /// 删除文件夹（空目录或级联），返回删除的媒体条数。
    fn try_delete_folder(&self, _user: &AuthUser, _id: &str, _cascade: bool) -> MediaOutcome<u64> {
        MediaOutcome::Unavailable
    }

    /// 移动媒体到目标文件夹。
    fn try_move_media(
        &self,
        _user: &AuthUser,
        _id: &str,
        _folder_id: Option<&str>,
    ) -> MediaOutcome<MediaAsset> {
        MediaOutcome::Unavailable
    }

    /// 复制媒体到目标文件夹（显式冲突策略）。
    fn try_copy_media(
        &self,
        _user: &AuthUser,
        _id: &str,
        _folder_id: Option<&str>,
        _conflict: MediaCopyConflict,
    ) -> MediaOutcome<MediaAsset> {
        MediaOutcome::Unavailable
    }

    /// 列出当前用户的标签。
    fn try_list_tags(&self, _user: &AuthUser) -> MediaOutcome<Vec<MediaTag>> {
        MediaOutcome::Unavailable
    }

    /// 创建标签。
    fn try_create_tag(&self, _user: &AuthUser, _name: &str) -> MediaOutcome<MediaTag> {
        MediaOutcome::Unavailable
    }

    /// 重命名标签。
    fn try_update_tag(&self, _user: &AuthUser, _id: &str, _name: &str) -> MediaOutcome<MediaTag> {
        MediaOutcome::Unavailable
    }

    /// 删除标签。
    fn try_delete_tag(&self, _user: &AuthUser, _id: &str) -> MediaOutcome<()> {
        MediaOutcome::Unavailable
    }

    /// 列出某个媒体关联的标签。
    fn try_list_media_tags(
        &self,
        _user: &AuthUser,
        _media_id: &str,
    ) -> MediaOutcome<Vec<MediaTag>> {
        MediaOutcome::Unavailable
    }

    /// 设置 / 增加 / 移除某个媒体的标签。
    fn try_set_media_tags(
        &self,
        _user: &AuthUser,
        _media_id: &str,
        _tags: &[String],
        _mode: MediaTagMode,
    ) -> MediaOutcome<Vec<MediaTag>> {
        MediaOutcome::Unavailable
    }

    /// 为媒体创建分享链接（只保存 token 摘要）。
    fn try_create_share(
        &self,
        _user: &AuthUser,
        _media_id: &str,
        _token_hash: &str,
        _ttl_ms: i64,
    ) -> MediaOutcome<MediaShare> {
        MediaOutcome::Unavailable
    }

    /// 列出当前用户创建的分享。
    fn try_list_shares(&self, _user: &AuthUser) -> MediaOutcome<Vec<MediaShare>> {
        MediaOutcome::Unavailable
    }

    /// 撤销分享。
    fn try_revoke_share(&self, _user: &AuthUser, _share_id: &str) -> MediaOutcome<()> {
        MediaOutcome::Unavailable
    }

    /// 按 token 摘要读取有效分享的真实内容（公开只读能力）。
    fn try_read_shared_content(
        &self,
        _token_hash: &str,
    ) -> MediaOutcome<chiron_store::MediaContent> {
        MediaOutcome::Unavailable
    }
}

/// SQLite + 服务端媒体目录支撑的 [`MediaStore`]。
pub struct SqliteMediaStore {
    vault: Arc<MediaVault>,
}

impl SqliteMediaStore {
    /// 用已打开的媒体仓储构造。
    pub fn new(vault: Arc<MediaVault>) -> Self {
        Self { vault }
    }
}

fn outcome_from_media_error<T>(error: MediaError) -> MediaOutcome<T> {
    match error {
        MediaError::Invalid(_) => MediaOutcome::Invalid,
        MediaError::TooLarge { .. } => MediaOutcome::TooLarge,
        MediaError::Conflict(_) => MediaOutcome::Conflict,
        MediaError::NotFound(_) => MediaOutcome::NotFound,
        MediaError::Storage(_) | MediaError::Io(_) | MediaError::Database(_) => {
            MediaOutcome::Unavailable
        }
    }
}

fn owner_of(user: &AuthUser) -> MediaOwner {
    MediaOwner::new(user.id.clone(), user.tenant_id)
}

fn outcome_media<T>(result: chiron_store::MediaResult<T>) -> MediaOutcome<T> {
    match result {
        Ok(value) => MediaOutcome::Success(value),
        Err(error) => outcome_from_media_error(error),
    }
}

fn outcome_optional<T>(result: chiron_store::MediaResult<Option<T>>) -> MediaOutcome<T> {
    match result {
        Ok(Some(value)) => MediaOutcome::Success(value),
        Ok(None) => MediaOutcome::NotFound,
        Err(error) => outcome_from_media_error(error),
    }
}

fn outcome_deleted(result: chiron_store::MediaResult<bool>) -> MediaOutcome<()> {
    match result {
        Ok(true) => MediaOutcome::Success(()),
        Ok(false) => MediaOutcome::NotFound,
        Err(error) => outcome_from_media_error(error),
    }
}

impl MediaStore for SqliteMediaStore {
    fn try_list_media(&self, user: &AuthUser, query: &MediaQuery) -> MediaOutcome<MediaPage> {
        let owner = MediaOwner::new(user.id.clone(), user.tenant_id);
        match self.vault.list_media(&owner, query) {
            Ok(page) => MediaOutcome::Success(page),
            Err(error) => outcome_from_media_error(error),
        }
    }

    fn try_create_media(&self, user: &AuthUser, new: NewMedia) -> MediaOutcome<MediaAsset> {
        let owner = MediaOwner::new(user.id.clone(), user.tenant_id);
        match self.vault.create_media(&owner, new) {
            Ok(asset) => MediaOutcome::Success(asset),
            Err(error) => outcome_from_media_error(error),
        }
    }

    fn try_get_media(&self, user: &AuthUser, id: &str) -> MediaOutcome<MediaAsset> {
        let owner = MediaOwner::new(user.id.clone(), user.tenant_id);
        match self.vault.get_media(&owner, id) {
            Ok(Some(asset)) => MediaOutcome::Success(asset),
            Ok(None) => MediaOutcome::NotFound,
            Err(error) => outcome_from_media_error(error),
        }
    }

    fn try_read_media_content(
        &self,
        user: &AuthUser,
        id: &str,
    ) -> MediaOutcome<chiron_store::MediaContent> {
        let owner = MediaOwner::new(user.id.clone(), user.tenant_id);
        match self.vault.read_media_content(&owner, id) {
            Ok(Some(content)) => MediaOutcome::Success(content),
            Ok(None) => MediaOutcome::NotFound,
            Err(error) => outcome_from_media_error(error),
        }
    }

    fn try_delete_media(&self, user: &AuthUser, id: &str) -> MediaOutcome<()> {
        let owner = MediaOwner::new(user.id.clone(), user.tenant_id);
        match self.vault.delete_media(&owner, id) {
            Ok(true) => MediaOutcome::Success(()),
            Ok(false) => MediaOutcome::NotFound,
            Err(error) => outcome_from_media_error(error),
        }
    }

    fn try_list_folders(&self, user: &AuthUser) -> MediaOutcome<Vec<MediaFolder>> {
        outcome_media(self.vault.list_folders(&owner_of(user)))
    }

    fn try_create_folder(
        &self,
        user: &AuthUser,
        name: &str,
        parent_id: Option<&str>,
    ) -> MediaOutcome<MediaFolder> {
        outcome_media(self.vault.create_folder(&owner_of(user), name, parent_id))
    }

    fn try_update_folder(
        &self,
        user: &AuthUser,
        id: &str,
        name: Option<&str>,
        set_parent: Option<Option<&str>>,
    ) -> MediaOutcome<MediaFolder> {
        outcome_media(
            self.vault
                .update_folder(&owner_of(user), id, name, set_parent),
        )
    }

    fn try_delete_folder(&self, user: &AuthUser, id: &str, cascade: bool) -> MediaOutcome<u64> {
        outcome_media(self.vault.delete_folder(&owner_of(user), id, cascade))
    }

    fn try_move_media(
        &self,
        user: &AuthUser,
        id: &str,
        folder_id: Option<&str>,
    ) -> MediaOutcome<MediaAsset> {
        outcome_media(self.vault.move_media(&owner_of(user), id, folder_id))
    }

    fn try_copy_media(
        &self,
        user: &AuthUser,
        id: &str,
        folder_id: Option<&str>,
        conflict: MediaCopyConflict,
    ) -> MediaOutcome<MediaAsset> {
        outcome_media(
            self.vault
                .copy_media(&owner_of(user), id, folder_id, conflict),
        )
    }

    fn try_list_tags(&self, user: &AuthUser) -> MediaOutcome<Vec<MediaTag>> {
        outcome_media(self.vault.list_tags(&owner_of(user)))
    }

    fn try_create_tag(&self, user: &AuthUser, name: &str) -> MediaOutcome<MediaTag> {
        outcome_media(self.vault.create_tag(&owner_of(user), name))
    }

    fn try_update_tag(&self, user: &AuthUser, id: &str, name: &str) -> MediaOutcome<MediaTag> {
        outcome_media(self.vault.update_tag(&owner_of(user), id, name))
    }

    fn try_delete_tag(&self, user: &AuthUser, id: &str) -> MediaOutcome<()> {
        outcome_deleted(self.vault.delete_tag(&owner_of(user), id))
    }

    fn try_list_media_tags(&self, user: &AuthUser, media_id: &str) -> MediaOutcome<Vec<MediaTag>> {
        outcome_media(self.vault.list_media_tags(&owner_of(user), media_id))
    }

    fn try_set_media_tags(
        &self,
        user: &AuthUser,
        media_id: &str,
        tags: &[String],
        mode: MediaTagMode,
    ) -> MediaOutcome<Vec<MediaTag>> {
        outcome_media(
            self.vault
                .set_media_tags(&owner_of(user), media_id, tags, mode),
        )
    }

    fn try_create_share(
        &self,
        user: &AuthUser,
        media_id: &str,
        token_hash: &str,
        ttl_ms: i64,
    ) -> MediaOutcome<MediaShare> {
        outcome_media(
            self.vault
                .create_share(&owner_of(user), media_id, token_hash, ttl_ms),
        )
    }

    fn try_list_shares(&self, user: &AuthUser) -> MediaOutcome<Vec<MediaShare>> {
        outcome_media(self.vault.list_shares(&owner_of(user)))
    }

    fn try_revoke_share(&self, user: &AuthUser, share_id: &str) -> MediaOutcome<()> {
        outcome_deleted(self.vault.revoke_share(&owner_of(user), share_id))
    }

    fn try_read_shared_content(
        &self,
        token_hash: &str,
    ) -> MediaOutcome<chiron_store::MediaContent> {
        outcome_optional(self.vault.read_shared_content(token_hash))
    }
}

// ---------------------------------------------------------------------------
// DTOs（只含安全元数据；不包含 storage_key / 路径）
// ---------------------------------------------------------------------------

/// 一条媒体资产的安全元数据（与 store 的 `MediaAsset` 去掉 `storage_key` 后同形）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MediaMetadata {
    /// 资产 id。
    pub id: String,
    /// 展示文件名。
    pub filename: String,
    /// 媒体类型。
    pub media_type: String,
    /// 字节数。
    pub size: u64,
    /// SHA-256（64 位小写十六进制）。
    pub sha256: String,
    /// 创建时间（Unix 毫秒）。
    pub created_at: i64,
    /// 所在文件夹 id；`None` 表示根目录（未归档）。
    pub folder_id: Option<String>,
}

impl From<&MediaAsset> for MediaMetadata {
    fn from(asset: &MediaAsset) -> Self {
        Self {
            id: asset.id.clone(),
            filename: asset.filename.clone(),
            media_type: asset.media_type.clone(),
            size: asset.size,
            sha256: asset.sha256.clone(),
            created_at: asset.created_at,
            folder_id: asset.folder_id.clone(),
        }
    }
}

/// `GET /v1/media` 的分页响应。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MediaListResponse {
    /// 当前页元数据。
    pub items: Vec<MediaMetadata>,
    /// 符合筛选的总条数。
    pub total: u64,
    /// 请求的每页条数。
    pub limit: u32,
    /// 请求的偏移量。
    pub offset: u32,
}

impl From<MediaPage> for MediaListResponse {
    fn from(page: MediaPage) -> Self {
        Self {
            items: page.items.iter().map(MediaMetadata::from).collect(),
            total: page.total,
            limit: page.limit,
            offset: page.offset,
        }
    }
}

/// `GET /v1/media/{id}/content` 的响应（JSON + base64）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MediaContentResponse {
    /// 资产 id。
    pub id: String,
    /// 媒体类型。
    pub media_type: String,
    /// 原始字节数。
    pub size: u64,
    /// 原始内容 SHA-256。
    pub sha256: String,
    /// 原始字节的标准 base64 编码。
    pub data_base64: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct UploadMediaRequest {
    filename: String,
    media_type: String,
    data_base64: String,
    /// 可选目标文件夹；必须是当前归属下真实存在的文件夹。
    #[serde(default)]
    folder_id: Option<String>,
}

// ---------------------------------------------------------------------------
// base64（标准字母表 + 严格补齐；不引入新依赖）
// ---------------------------------------------------------------------------

const BASE64_ENCODE_TABLE: &[u8; 64] =
    b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

fn base64_value(byte: u8) -> Option<u8> {
    match byte {
        b'A'..=b'Z' => Some(byte - b'A'),
        b'a'..=b'z' => Some(byte - b'a' + 26),
        b'0'..=b'9' => Some(byte - b'0' + 52),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    }
}

/// 标准 base64 编码（带 `=` 补齐）。
pub(crate) fn base64_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let a = chunk[0];
        let b = chunk.get(1).copied().unwrap_or(0);
        let c = chunk.get(2).copied().unwrap_or(0);
        out.push(BASE64_ENCODE_TABLE[(a >> 2) as usize] as char);
        out.push(BASE64_ENCODE_TABLE[(((a & 0x03) << 4) | (b >> 4)) as usize] as char);
        if chunk.len() > 1 {
            out.push(BASE64_ENCODE_TABLE[(((b & 0x0F) << 2) | (c >> 6)) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(BASE64_ENCODE_TABLE[(c & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

/// 严格解码标准 base64：只接受规范长度、规范字符与规范补齐（末尾未使用位必须为 0）。
///
/// 空白、URL-safe 字母、缺失/多余补齐、非规范末尾位都返回 `None`。
pub(crate) fn base64_decode_strict(raw: &str) -> Option<Vec<u8>> {
    let bytes = raw.as_bytes();
    if !bytes.len().is_multiple_of(4) {
        return None;
    }
    let groups = bytes.len() / 4;
    let mut out = Vec::with_capacity(groups * 3);
    for (index, chunk) in bytes.as_chunks::<4>().0.iter().enumerate() {
        let is_last = index + 1 == groups;
        if chunk[0] == b'=' || chunk[1] == b'=' {
            return None;
        }
        let padding = if chunk[3] == b'=' {
            if chunk[2] == b'=' { 2 } else { 1 }
        } else {
            0
        };
        if padding > 0 && !is_last {
            return None;
        }
        let v0 = base64_value(chunk[0])?;
        let v1 = base64_value(chunk[1])?;
        match padding {
            0 => {
                let v2 = base64_value(chunk[2])?;
                let v3 = base64_value(chunk[3])?;
                out.push((v0 << 2) | (v1 >> 4));
                out.push((v1 << 4) | (v2 >> 2));
                out.push((v2 << 6) | v3);
            }
            1 => {
                let v2 = base64_value(chunk[2])?;
                if v2 & 0x03 != 0 {
                    return None;
                }
                out.push((v0 << 2) | (v1 >> 4));
                out.push((v1 << 4) | (v2 >> 2));
            }
            2 => {
                if v1 & 0x0F != 0 {
                    return None;
                }
                out.push((v0 << 2) | (v1 >> 4));
            }
            _ => return None,
        }
    }
    Some(out)
}

// ---------------------------------------------------------------------------
// 响应辅助与参数校验
// ---------------------------------------------------------------------------

fn invalid_media() -> Response {
    error_response(
        StatusCode::BAD_REQUEST,
        ERROR_CODE_BAD_REQUEST,
        ERROR_MESSAGE_INVALID_MEDIA,
    )
}

fn invalid_query() -> Response {
    error_response(
        StatusCode::BAD_REQUEST,
        ERROR_CODE_BAD_REQUEST,
        ERROR_MESSAGE_INVALID_MEDIA_QUERY,
    )
}

fn media_too_large() -> Response {
    error_response(
        StatusCode::PAYLOAD_TOO_LARGE,
        ERROR_CODE_PAYLOAD_TOO_LARGE,
        ERROR_MESSAGE_MEDIA_TOO_LARGE,
    )
}

fn media_not_found() -> Response {
    error_response(
        StatusCode::NOT_FOUND,
        ERROR_CODE_NOT_FOUND,
        ERROR_MESSAGE_NOT_FOUND,
    )
}

/// 解析 `limit` / `offset`：默认 20，`limit` 必须在 `1..=100`，`offset` 为非负整数。
fn parse_pagination(params: &HashMap<String, String>) -> Result<(u32, u32), Response> {
    let limit = match params.get("limit") {
        None => MEDIA_DEFAULT_PAGE_LIMIT,
        Some(raw) => match raw.trim().parse::<u32>() {
            Ok(value) if (1..=MEDIA_PAGE_MAX_LIMIT).contains(&value) => value,
            _ => return Err(invalid_query()),
        },
    };
    let offset = match params.get("offset") {
        None => 0,
        Some(raw) => match raw.trim().parse::<u32>() {
            Ok(value) => value,
            _ => return Err(invalid_query()),
        },
    };
    Ok((limit, offset))
}

/// 可选的 `media_type`：缺失或空白视为不过滤；其它值交由存储校验允许列表。
fn optional_media_type(params: &HashMap<String, String>) -> Option<&str> {
    params
        .get("media_type")
        .or_else(|| params.get("type"))
        .map(String::as_str)
        .filter(|raw| !raw.trim().is_empty())
}

fn query_from(params: &HashMap<String, String>) -> Result<MediaQuery, Response> {
    let (limit, offset) = parse_pagination(params)?;
    let media_type = optional_media_type(params);
    if let Some(media_type) = media_type
        && !MEDIA_ALLOWED_TYPES.contains(&media_type.trim())
    {
        return Err(invalid_query());
    }
    Ok(MediaQuery {
        limit,
        offset,
        media_type: media_type.map(str::to_owned),
        folder_id: optional_filter(params, "folder_id"),
        tag: optional_filter(params, "tag"),
        query: optional_filter(params, "query"),
    })
}

fn optional_filter(params: &HashMap<String, String>, key: &str) -> Option<String> {
    params
        .get(key)
        .map(|raw| raw.trim())
        .filter(|raw| !raw.is_empty())
        .map(str::to_owned)
}

// ---------------------------------------------------------------------------
// 处理器
// ---------------------------------------------------------------------------

/// `GET /v1/media?limit=&offset=&media_type=`：分页列出当前用户的媒体元数据（`chat:read`）。
pub(crate) async fn list_media(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let user = match require_permission(&state, &headers, rbac::PERM_CHAT_READ) {
        Ok(user) => user,
        Err(response) => return response,
    };
    let query = match query_from(&params) {
        Ok(query) => query,
        Err(response) => return response,
    };
    let Some(store) = state.media_store() else {
        return internal_error();
    };
    match store.try_list_media(&user, &query) {
        MediaOutcome::Success(page) => success_json(StatusCode::OK, MediaListResponse::from(page)),
        MediaOutcome::Invalid => invalid_query(),
        MediaOutcome::Unavailable
        | MediaOutcome::NotFound
        | MediaOutcome::TooLarge
        | MediaOutcome::Conflict => internal_error(),
    }
}

/// `GET /v1/media/{id}`：读取当前用户的一条媒体元数据（`chat:read`）。
pub(crate) async fn get_media(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    let user = match require_permission(&state, &headers, rbac::PERM_CHAT_READ) {
        Ok(user) => user,
        Err(response) => return response,
    };
    let Some(store) = state.media_store() else {
        return internal_error();
    };
    match store.try_get_media(&user, &id) {
        MediaOutcome::Success(asset) => success_json(StatusCode::OK, MediaMetadata::from(&asset)),
        MediaOutcome::NotFound => media_not_found(),
        MediaOutcome::Invalid => invalid_media(),
        MediaOutcome::Unavailable | MediaOutcome::TooLarge | MediaOutcome::Conflict => {
            internal_error()
        }
    }
}

/// `GET /v1/media/{id}/content`：返回真实内容的 JSON + base64（`chat:read`）。
pub(crate) async fn get_media_content(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let user = match require_permission(&state, &headers, rbac::PERM_CHAT_READ) {
        Ok(user) => user,
        Err(response) => return response,
    };
    let Some(store) = state.media_store() else {
        return internal_error();
    };
    match store.try_read_media_content(&user, &id) {
        MediaOutcome::Success(content) => {
            let mut response = success_json(
                StatusCode::OK,
                MediaContentResponse {
                    id: content.asset.id.clone(),
                    media_type: content.asset.media_type.clone(),
                    size: content.asset.size,
                    sha256: content.asset.sha256.clone(),
                    data_base64: base64_encode(&content.bytes),
                },
            );
            if params
                .get("download")
                .map(|raw| matches!(raw.trim(), "1" | "true" | "yes"))
                .unwrap_or(false)
            {
                attach_content_disposition(&mut response, &content.asset.filename);
            }
            response
        }
        MediaOutcome::NotFound => media_not_found(),
        MediaOutcome::Invalid => invalid_media(),
        MediaOutcome::TooLarge => media_too_large(),
        MediaOutcome::Unavailable | MediaOutcome::Conflict => internal_error(),
    }
}

/// 转义 `Content-Disposition` 的 `filename*` 值（RFC 5987 的 UTF-8 百分号编码）。
fn percent_encode_disposition(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for byte in raw.as_bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            out.push(*byte as char);
        } else {
            out.push('%');
            out.push_str(&format!("{byte:02X}"));
        }
    }
    out
}

/// 构造 `Content-Disposition` 头值；文件名只进入转义后的 `filename*`，绝不拼入裸引号或换行。
pub(crate) fn content_disposition_value(filename: &str, attachment: bool) -> HeaderValue {
    let kind = if attachment { "attachment" } else { "inline" };
    let value = format!(
        "{kind}; filename=\"download\"; filename*=UTF-8''{}",
        percent_encode_disposition(filename)
    );
    HeaderValue::from_str(&value).unwrap_or_else(|_| HeaderValue::from_static(kind))
}

/// 给响应加上 `Content-Disposition: attachment`；非法头值退化为不带文件名的 `attachment`。
pub(crate) fn attach_content_disposition(response: &mut Response, filename: &str) {
    response.headers_mut().insert(
        header::CONTENT_DISPOSITION,
        content_disposition_value(filename, true),
    );
}

/// `POST /v1/media`：严格校验 JSON 后创建真实资产（`chat:write`），成功 201。
pub(crate) async fn upload_media(
    State(state): State<AppState>,
    headers: HeaderMap,
    request: axum::extract::Request,
) -> Response {
    let user = match require_permission(&state, &headers, rbac::PERM_CHAT_WRITE) {
        Ok(user) => user,
        Err(response) => return response,
    };
    // 存储未注入时先如实返回 500，而不是先对请求体给出 400 误导调用方。
    let Some(store) = state.media_store() else {
        return internal_error();
    };
    // 媒体路由有独立的请求体上限，不能用其它路由的 64 KiB 通用上限来截断合法上传。
    let body = match read_json_body(request, state.config().media_upload_body_max_bytes).await {
        Ok(value) => value,
        Err(response) => return response,
    };
    let payload: UploadMediaRequest = match parse_required_body(body) {
        Ok(payload) => payload,
        Err(_) => {
            return error_response(
                StatusCode::BAD_REQUEST,
                ERROR_CODE_BAD_REQUEST,
                ERROR_MESSAGE_INVALID_REQUEST_BODY,
            );
        }
    };
    // 在解码前先按 base64 字符数挡住超大负载；解码后再次按原始字节数/存储校验挡住。
    if payload.data_base64.len() > MEDIA_UPLOAD_MAX_BASE64_BYTES {
        return media_too_large();
    }
    let Some(bytes) = base64_decode_strict(&payload.data_base64) else {
        return invalid_media();
    };
    if bytes.is_empty() {
        return invalid_media();
    }
    if bytes.len() > MEDIA_MAX_BYTES {
        return media_too_large();
    }
    let new = NewMedia::new(payload.filename, payload.media_type, bytes)
        .with_folder(payload.folder_id.as_deref());
    match store.try_create_media(&user, new) {
        MediaOutcome::Success(asset) => {
            success_json(StatusCode::CREATED, MediaMetadata::from(&asset))
        }
        MediaOutcome::Invalid => invalid_media(),
        MediaOutcome::TooLarge => media_too_large(),
        MediaOutcome::NotFound => media_not_found(),
        MediaOutcome::Unavailable | MediaOutcome::Conflict => internal_error(),
    }
}

/// `DELETE /v1/media/{id}`：删除当前用户的一条媒体资产（`chat:write`），成功 204。
pub(crate) async fn delete_media(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    let user = match require_permission(&state, &headers, rbac::PERM_CHAT_WRITE) {
        Ok(user) => user,
        Err(response) => return response,
    };
    let Some(store) = state.media_store() else {
        return internal_error();
    };
    match store.try_delete_media(&user, &id) {
        MediaOutcome::Success(()) => StatusCode::NO_CONTENT.into_response(),
        MediaOutcome::NotFound => media_not_found(),
        MediaOutcome::Invalid => invalid_media(),
        MediaOutcome::Unavailable | MediaOutcome::TooLarge | MediaOutcome::Conflict => {
            internal_error()
        }
    }
}

/// 供测试 / 文档引用：当前切片允许的媒体类型。
pub fn allowed_media_types() -> &'static [&'static str] {
    &MEDIA_ALLOWED_TYPES
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_round_trips_and_is_strict() {
        for bytes in [
            Vec::new(),
            vec![b'a'],
            b"ab".to_vec(),
            b"abc".to_vec(),
            "hello 媒体".as_bytes().to_vec(),
            (0u8..=255).collect::<Vec<_>>(),
        ] {
            let encoded = base64_encode(&bytes);
            assert!(!encoded.contains(char::is_whitespace));
            assert_eq!(base64_decode_strict(&encoded), Some(bytes));
        }
        assert_eq!(base64_encode(b"abc"), "YWJj");
        assert_eq!(base64_encode(b"ab"), "YWI=");
        assert_eq!(base64_encode(b"a"), "YQ==");
        assert_eq!(base64_decode_strict("YWJj"), Some(b"abc".to_vec()));
        assert_eq!(base64_decode_strict("YWI="), Some(b"ab".to_vec()));
        assert_eq!(base64_decode_strict("YQ=="), Some(b"a".to_vec()));
        for bad in [
            "abc",      // missing padding / length not multiple of 4
            "YW Jj",    // whitespace
            "YWJj\n",   // trailing newline
            "YWJ-",     // URL-safe alphabet is not accepted
            "YW=_",     // '=' in the second position
            "=WJj",     // leading padding
            "YWJj====", // extra padding
            "YWJj=AAA", // padding before the last group
            "YR==",     // non-canonical trailing bits (should be YQ==)
            "YWJ=",     // non-canonical trailing bits (should be YWI=)
        ] {
            assert!(
                base64_decode_strict(bad).is_none(),
                "{bad:?} must be rejected"
            );
        }
    }

    #[test]
    fn pagination_defaults_bounds_and_type_filter_validation() {
        let empty = HashMap::new();
        let query = query_from(&empty).expect("defaults");
        assert_eq!((query.limit, query.offset), (20, 0));
        assert!(query.media_type.is_none());

        let mut params = HashMap::new();
        params.insert("limit".to_owned(), "100".to_owned());
        params.insert("offset".to_owned(), "7".to_owned());
        params.insert("media_type".to_owned(), "text/plain".to_owned());
        let query = query_from(&params).expect("valid");
        assert_eq!((query.limit, query.offset), (100, 7));
        assert_eq!(query.media_type.as_deref(), Some("text/plain"));

        params.insert("media_type".to_owned(), "  ".to_owned());
        assert!(
            query_from(&params)
                .expect("blank filter")
                .media_type
                .is_none()
        );
        for bad in ["image/svg+xml", "text/html", "application/javascript"] {
            params.insert("media_type".to_owned(), bad.to_owned());
            assert!(query_from(&params).is_err(), "{bad}");
        }
        for (limit, offset) in [("0", "0"), ("101", "0"), ("x", "0"), ("20", "-1")] {
            let mut params = HashMap::new();
            params.insert("limit".to_owned(), limit.to_owned());
            params.insert("offset".to_owned(), offset.to_owned());
            assert!(query_from(&params).is_err(), "{limit}/{offset}");
        }
    }

    #[test]
    fn base64_upload_ceiling_matches_the_media_byte_limit() {
        assert_eq!(MEDIA_UPLOAD_MAX_BASE64_BYTES, 699_052);
        assert_eq!(MEDIA_UPLOAD_BODY_MAX_BYTES, 699_052 + 8 * 1024);
        const {
            assert!(MEDIA_UPLOAD_BODY_MAX_BYTES > MEDIA_UPLOAD_MAX_BASE64_BYTES);
        }
        let max = vec![b'a'; MEDIA_MAX_BYTES];
        assert_eq!(base64_encode(&max).len(), MEDIA_UPLOAD_MAX_BASE64_BYTES);
        const {
            assert!(MEDIA_DEFAULT_PAGE_LIMIT <= MEDIA_PAGE_MAX_LIMIT);
        }
    }
}
