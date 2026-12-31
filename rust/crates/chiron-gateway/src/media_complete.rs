//! 媒体库完整管理 HTTP 层（P1 闭环）：文件夹、标签、移动 / 复制、属性、下载头、分享。
//!
//! 所有写操作沿用与基础媒体路由相同的 Bearer 会话与 RBAC：读取（文件夹 / 标签列表、属性、
//! 媒体标签）需要 `chat:read`，写操作（创建 / 改名 / 移动 / 复制 / 打标签 / 分享 / 撤销）需要
//! `chat:write`。所有 id 都在 store 层按 `(tenant_id, user_id)` 过滤，跨用户 / 跨租户与不存在
//! 一律 404，不泄漏存在性；冲突 409，输入非法 400，超过大小 413，存储缺失 / 损坏 500。
//!
//! 分享是**能力式只读**：创建时由操作系统 CSPRNG 生成 32 字节 token，明文只在 201 响应中
//! 返回一次；数据库只保存 SHA-256 摘要。公开读取 `/v1/media/share/{token}`（别名
//! `/media/s/{token}`）不需要会话，但 token 必须存在、未过期、未撤销，且资产必须仍属于创建
//! 者；过期 / 撤销 / 未知一律 404。分享只能读取，不能写入或改变任何状态。
//!
//! 缩略图：当前构建没有引入图片解码依赖（不改 Cargo 清单），因此
//! `GET /v1/media/{id}/thumbnail` 在确认资产归属后诚实返回 501 `not_implemented`，不生成、
//! 不缓存、不伪造缩略图。

use std::collections::HashMap;

use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde::Deserialize as _;
use serde::Serialize;
use serde::de::DeserializeOwned;

use chiron_store::{
    MEDIA_SHARE_DEFAULT_TTL_MS, MediaCopyConflict, MediaFolder, MediaShare, MediaTag, MediaTagMode,
};

use crate::AppState;
use crate::auth::token_digest;
use crate::config::{
    ERROR_CODE_BAD_REQUEST, ERROR_CODE_NOT_FOUND, ERROR_CODE_NOT_IMPLEMENTED,
    ERROR_CODE_PAYLOAD_TOO_LARGE, ERROR_MESSAGE_INVALID_REQUEST_BODY, ERROR_MESSAGE_NOT_FOUND,
};
use crate::error::error_response;
use crate::id::random_hex;
use crate::media::{
    ERROR_MESSAGE_INVALID_MEDIA, ERROR_MESSAGE_INVALID_MEDIA_QUERY, ERROR_MESSAGE_MEDIA_TOO_LARGE,
    MEDIA_PATH, MediaMetadata, MediaOutcome, content_disposition_value,
};
use crate::rbac;
use crate::router::{
    internal_error, parse_required_body, read_json_body, require_permission, success_json,
};

/// 资源冲突（同名文件夹 / 标签、目标同名文件且策略为 fail）的固定错误码。
pub const ERROR_CODE_MEDIA_CONFLICT: &str = "conflict";
/// 资源冲突的固定文案。
pub const ERROR_MESSAGE_MEDIA_CONFLICT: &str = "media resource conflict";
/// 缩略图不可用时的固定文案（HTTP 501）。
pub const ERROR_MESSAGE_MEDIA_THUMBNAIL_UNSUPPORTED: &str =
    "media thumbnails are not available in this build";
/// 分享 token 的随机字节数（64 位十六进制字符串）。
pub const MEDIA_SHARE_TOKEN_BYTES: usize = 32;

// ---------------------------------------------------------------------------
// 响应 / 请求 DTO
// ---------------------------------------------------------------------------

/// 文件夹、标签、分享共用的列表响应。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
struct MediaListEnvelope<T> {
    items: Vec<T>,
    total: u64,
}

impl<T> MediaListEnvelope<T> {
    fn new(items: Vec<T>) -> Self {
        let total = items.len() as u64;
        Self { items, total }
    }
}

/// 媒体完整属性（真实 filename / mime / size / sha256 / folder / tags / created）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
struct MediaPropertiesResponse {
    id: String,
    filename: String,
    /// MIME 类型（与 `mediaType` 相同，另给 `mime` 字段方便通用客户端）。
    mime: String,
    media_type: String,
    size: u64,
    sha256: String,
    folder_id: Option<String>,
    /// 从根到所在文件夹的名称路径（根目录为空数组）。
    folder_path: Vec<String>,
    tags: Vec<MediaTag>,
    created_at: i64,
}

/// 删除文件夹后的摘要。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
struct FolderDeleteResponse {
    deleted_media: u64,
    cascade: bool,
}

/// 创建分享的响应：明文 token 只在这里返回一次。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
struct ShareCreatedResponse {
    share: MediaShare,
    token: String,
    url: String,
}

#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct CreateFolderRequest {
    name: String,
    #[serde(default)]
    parent_id: Option<String>,
}

#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct UpdateFolderRequest {
    #[serde(default)]
    name: Option<String>,
    /// 缺失表示不移动；`null` 表示移到隐式根；字符串表示目标父文件夹。
    #[serde(default, deserialize_with = "deserialize_nullable_parent_id")]
    parent_id: Option<Option<String>>,
}

/// Distinguish a missing `parentId` (leave the folder in place) from an explicit
/// `null` (move it to the implicit root). Plain `Option<Option<String>>` collapses both
/// to `None`, which silently turns a move-to-root into a no-op.
fn deserialize_nullable_parent_id<'de, D>(
    deserializer: D,
) -> Result<Option<Option<String>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(Some(Option::<String>::deserialize(deserializer)?))
}

#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct MoveMediaRequest {
    #[serde(default)]
    folder_id: Option<String>,
}

#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct CopyMediaRequest {
    #[serde(default)]
    folder_id: Option<String>,
    /// `rename`（默认）/ `overwrite` / `fail`。
    #[serde(default)]
    conflict: Option<String>,
}

#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct TagNameRequest {
    name: String,
}

#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct SetMediaTagsRequest {
    #[serde(default)]
    tags: Vec<String>,
    /// `set`（默认）/ `add` / `remove`。
    #[serde(default)]
    mode: Option<String>,
}

#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct CreateShareRequest {
    /// 有效秒数；缺省 7 天，必须在 store 的允许区间内。
    #[serde(default)]
    ttl_seconds: Option<u64>,
}

// ---------------------------------------------------------------------------
// 响应辅助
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

fn media_conflict() -> Response {
    error_response(
        StatusCode::CONFLICT,
        ERROR_CODE_MEDIA_CONFLICT,
        ERROR_MESSAGE_MEDIA_CONFLICT,
    )
}

/// 把 store 结果分类映射为固定响应；不泄漏内部错误文本。
fn unwrap_media<T>(outcome: MediaOutcome<T>) -> Result<T, Response> {
    match outcome {
        MediaOutcome::Success(value) => Ok(value),
        MediaOutcome::NotFound => Err(media_not_found()),
        MediaOutcome::Invalid => Err(invalid_media()),
        MediaOutcome::TooLarge => Err(media_too_large()),
        MediaOutcome::Conflict => Err(media_conflict()),
        MediaOutcome::Unavailable => Err(internal_error()),
    }
}

async fn read_payload<T: DeserializeOwned>(
    state: &AppState,
    request: axum::extract::Request,
) -> Result<T, Response> {
    let body = match read_json_body(request, state.config().media_upload_body_max_bytes).await {
        Ok(value) => value,
        Err(response) => return Err(response),
    };
    match parse_required_body(body) {
        Ok(payload) => Ok(payload),
        Err(_) => Err(error_response(
            StatusCode::BAD_REQUEST,
            ERROR_CODE_BAD_REQUEST,
            ERROR_MESSAGE_INVALID_REQUEST_BODY,
        )),
    }
}

fn query_flag(params: &HashMap<String, String>, key: &str) -> Result<bool, Response> {
    match params.get(key).map(|raw| raw.trim().to_ascii_lowercase()) {
        None => Ok(false),
        Some(raw) if raw.is_empty() || raw == "0" || raw == "false" => Ok(false),
        Some(raw) if raw == "1" || raw == "true" => Ok(true),
        Some(_) => Err(invalid_query()),
    }
}

fn parse_copy_conflict(raw: Option<&str>) -> Result<MediaCopyConflict, Response> {
    match raw.map(str::trim) {
        None | Some("") => Ok(MediaCopyConflict::Rename),
        Some(value) if value.eq_ignore_ascii_case("rename") => Ok(MediaCopyConflict::Rename),
        Some(value) if value.eq_ignore_ascii_case("overwrite") => Ok(MediaCopyConflict::Overwrite),
        Some(value)
            if value.eq_ignore_ascii_case("fail") || value.eq_ignore_ascii_case("reject") =>
        {
            Ok(MediaCopyConflict::Fail)
        }
        Some(_) => Err(invalid_media()),
    }
}

fn parse_tag_mode(raw: Option<&str>) -> Result<MediaTagMode, Response> {
    match raw.map(str::trim) {
        None | Some("") => Ok(MediaTagMode::Replace),
        Some(value)
            if value.eq_ignore_ascii_case("set") || value.eq_ignore_ascii_case("replace") =>
        {
            Ok(MediaTagMode::Replace)
        }
        Some(value) if value.eq_ignore_ascii_case("add") => Ok(MediaTagMode::Add),
        Some(value) if value.eq_ignore_ascii_case("remove") => Ok(MediaTagMode::Remove),
        Some(_) => Err(invalid_media()),
    }
}

// ---------------------------------------------------------------------------
// 文件夹
// ---------------------------------------------------------------------------

/// `GET /v1/media/folders`：列出当前用户的文件夹（`chat:read`）。
pub(crate) async fn list_folders(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let user = match require_permission(&state, &headers, rbac::PERM_CHAT_READ) {
        Ok(user) => user,
        Err(response) => return response,
    };
    let Some(store) = state.media_store() else {
        return internal_error();
    };
    match unwrap_media(store.try_list_folders(&user)) {
        Ok(items) => success_json(StatusCode::OK, MediaListEnvelope::new(items)),
        Err(response) => response,
    }
}

/// `POST /v1/media/folders`：创建文件夹（`chat:write`），成功 201。
pub(crate) async fn create_folder(
    State(state): State<AppState>,
    headers: HeaderMap,
    request: axum::extract::Request,
) -> Response {
    let user = match require_permission(&state, &headers, rbac::PERM_CHAT_WRITE) {
        Ok(user) => user,
        Err(response) => return response,
    };
    let Some(store) = state.media_store() else {
        return internal_error();
    };
    let payload: CreateFolderRequest = match read_payload(&state, request).await {
        Ok(payload) => payload,
        Err(response) => return response,
    };
    match unwrap_media(store.try_create_folder(&user, &payload.name, payload.parent_id.as_deref()))
    {
        Ok(folder) => success_json(StatusCode::CREATED, folder),
        Err(response) => response,
    }
}

/// `PUT /v1/media/folders/{id}`：重命名 / 移动文件夹（`chat:write`）。
pub(crate) async fn update_folder(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    request: axum::extract::Request,
) -> Response {
    let user = match require_permission(&state, &headers, rbac::PERM_CHAT_WRITE) {
        Ok(user) => user,
        Err(response) => return response,
    };
    let Some(store) = state.media_store() else {
        return internal_error();
    };
    let payload: UpdateFolderRequest = match read_payload(&state, request).await {
        Ok(payload) => payload,
        Err(response) => return response,
    };
    if payload.name.is_none() && payload.parent_id.is_none() {
        return invalid_media();
    }
    let set_parent = payload.parent_id.as_ref().map(|parent| parent.as_deref());
    match unwrap_media(store.try_update_folder(&user, &id, payload.name.as_deref(), set_parent)) {
        Ok(folder) => success_json(StatusCode::OK, folder),
        Err(response) => response,
    }
}

/// `DELETE /v1/media/folders/{id}?cascade=1`：删除空文件夹或显式级联删除（`chat:write`）。
pub(crate) async fn delete_folder(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let user = match require_permission(&state, &headers, rbac::PERM_CHAT_WRITE) {
        Ok(user) => user,
        Err(response) => return response,
    };
    let cascade = match query_flag(&params, "cascade") {
        Ok(value) => value,
        Err(response) => return response,
    };
    let Some(store) = state.media_store() else {
        return internal_error();
    };
    match unwrap_media(store.try_delete_folder(&user, &id, cascade)) {
        Ok(deleted_media) => success_json(
            StatusCode::OK,
            FolderDeleteResponse {
                deleted_media,
                cascade,
            },
        ),
        Err(response) => response,
    }
}

// ---------------------------------------------------------------------------
// 移动 / 复制
// ---------------------------------------------------------------------------

/// `POST /v1/media/{id}/move` `{folderId}`：移动到目标文件夹（`None` 为根）。
pub(crate) async fn move_media(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    request: axum::extract::Request,
) -> Response {
    let user = match require_permission(&state, &headers, rbac::PERM_CHAT_WRITE) {
        Ok(user) => user,
        Err(response) => return response,
    };
    let Some(store) = state.media_store() else {
        return internal_error();
    };
    let payload: MoveMediaRequest = match read_payload(&state, request).await {
        Ok(payload) => payload,
        Err(response) => return response,
    };
    match unwrap_media(store.try_move_media(&user, &id, payload.folder_id.as_deref())) {
        Ok(asset) => success_json(StatusCode::OK, MediaMetadata::from(&asset)),
        Err(response) => response,
    }
}

/// `POST /v1/media/{id}/copy` `{folderId, conflict}`：复制真实字节为新资产（201）。
pub(crate) async fn copy_media(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    request: axum::extract::Request,
) -> Response {
    let user = match require_permission(&state, &headers, rbac::PERM_CHAT_WRITE) {
        Ok(user) => user,
        Err(response) => return response,
    };
    let Some(store) = state.media_store() else {
        return internal_error();
    };
    let payload: CopyMediaRequest = match read_payload(&state, request).await {
        Ok(payload) => payload,
        Err(response) => return response,
    };
    let conflict = match parse_copy_conflict(payload.conflict.as_deref()) {
        Ok(conflict) => conflict,
        Err(response) => return response,
    };
    match unwrap_media(store.try_copy_media(&user, &id, payload.folder_id.as_deref(), conflict)) {
        Ok(asset) => success_json(StatusCode::CREATED, MediaMetadata::from(&asset)),
        Err(response) => response,
    }
}

// ---------------------------------------------------------------------------
// 标签
// ---------------------------------------------------------------------------

/// `GET /v1/media/tags`：列出当前用户的标签（`chat:read`）。
pub(crate) async fn list_tags(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let user = match require_permission(&state, &headers, rbac::PERM_CHAT_READ) {
        Ok(user) => user,
        Err(response) => return response,
    };
    let Some(store) = state.media_store() else {
        return internal_error();
    };
    match unwrap_media(store.try_list_tags(&user)) {
        Ok(items) => success_json(StatusCode::OK, MediaListEnvelope::new(items)),
        Err(response) => response,
    }
}

/// `POST /v1/media/tags` `{name}`：创建标签（名称规范化，重名 409）。
pub(crate) async fn create_tag(
    State(state): State<AppState>,
    headers: HeaderMap,
    request: axum::extract::Request,
) -> Response {
    let user = match require_permission(&state, &headers, rbac::PERM_CHAT_WRITE) {
        Ok(user) => user,
        Err(response) => return response,
    };
    let Some(store) = state.media_store() else {
        return internal_error();
    };
    let payload: TagNameRequest = match read_payload(&state, request).await {
        Ok(payload) => payload,
        Err(response) => return response,
    };
    match unwrap_media(store.try_create_tag(&user, &payload.name)) {
        Ok(tag) => success_json(StatusCode::CREATED, tag),
        Err(response) => response,
    }
}

/// `PUT /v1/media/tags/{id}` `{name}`：重命名标签（`chat:write`）。
pub(crate) async fn update_tag(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    request: axum::extract::Request,
) -> Response {
    let user = match require_permission(&state, &headers, rbac::PERM_CHAT_WRITE) {
        Ok(user) => user,
        Err(response) => return response,
    };
    let Some(store) = state.media_store() else {
        return internal_error();
    };
    let payload: TagNameRequest = match read_payload(&state, request).await {
        Ok(payload) => payload,
        Err(response) => return response,
    };
    match unwrap_media(store.try_update_tag(&user, &id, &payload.name)) {
        Ok(tag) => success_json(StatusCode::OK, tag),
        Err(response) => response,
    }
}

/// `DELETE /v1/media/tags/{id}`：删除标签（关联随外键级联清理，`chat:write`）。
pub(crate) async fn delete_tag(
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
    match unwrap_media(store.try_delete_tag(&user, &id)) {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(response) => response,
    }
}

/// `GET /v1/media/{id}/tags`：读取某个媒体当前关联的标签（`chat:read`）。
pub(crate) async fn get_media_tags(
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
    match unwrap_media(store.try_list_media_tags(&user, &id)) {
        Ok(items) => success_json(StatusCode::OK, MediaListEnvelope::new(items)),
        Err(response) => response,
    }
}

/// `POST /v1/media/{id}/tags` `{tags, mode}`：设置 / 增加 / 移除媒体标签（`chat:write`）。
pub(crate) async fn set_media_tags(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    request: axum::extract::Request,
) -> Response {
    let user = match require_permission(&state, &headers, rbac::PERM_CHAT_WRITE) {
        Ok(user) => user,
        Err(response) => return response,
    };
    let Some(store) = state.media_store() else {
        return internal_error();
    };
    let payload: SetMediaTagsRequest = match read_payload(&state, request).await {
        Ok(payload) => payload,
        Err(response) => return response,
    };
    let mode = match parse_tag_mode(payload.mode.as_deref()) {
        Ok(mode) => mode,
        Err(response) => return response,
    };
    match unwrap_media(store.try_set_media_tags(&user, &id, &payload.tags, mode)) {
        Ok(items) => success_json(StatusCode::OK, MediaListEnvelope::new(items)),
        Err(response) => response,
    }
}

// ---------------------------------------------------------------------------
// 属性
// ---------------------------------------------------------------------------

/// `GET /v1/media/{id}/properties`：真实属性（filename / mime / size / sha256 / folder / tags /
/// created），不含 storage key 或路径（`chat:read`）。
pub(crate) async fn get_media_properties(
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
    let asset = match unwrap_media(store.try_get_media(&user, &id)) {
        Ok(asset) => asset,
        Err(response) => return response,
    };
    let tags = match unwrap_media(store.try_list_media_tags(&user, &id)) {
        Ok(tags) => tags,
        Err(response) => return response,
    };
    let folder_path = match asset.folder_id.as_deref() {
        None => Vec::new(),
        Some(folder_id) => {
            let folders = match unwrap_media(store.try_list_folders(&user)) {
                Ok(folders) => folders,
                Err(response) => return response,
            };
            folder_path_for(&folders, folder_id)
        }
    };
    success_json(
        StatusCode::OK,
        MediaPropertiesResponse {
            id: asset.id.clone(),
            filename: asset.filename.clone(),
            mime: asset.media_type.clone(),
            media_type: asset.media_type.clone(),
            size: asset.size,
            sha256: asset.sha256.clone(),
            folder_id: asset.folder_id.clone(),
            folder_path,
            tags,
            created_at: asset.created_at,
        },
    )
}

/// 从 `folders` 的 `parent_id` 链还原某文件夹从根到叶的名称路径（带环保护）。
fn folder_path_for(folders: &[MediaFolder], folder_id: &str) -> Vec<String> {
    let mut names = Vec::new();
    let mut cursor = Some(folder_id.to_owned());
    let mut steps = 0usize;
    while let Some(id) = cursor {
        if steps >= 64 {
            break;
        }
        steps += 1;
        let Some(folder) = folders.iter().find(|folder| folder.id == id) else {
            break;
        };
        names.push(folder.name.clone());
        cursor = folder.parent_id.clone();
    }
    names.reverse();
    names
}

// ---------------------------------------------------------------------------
// 分享
// ---------------------------------------------------------------------------

/// `POST /v1/media/{id}/shares` `{ttlSeconds?}`：创建只读分享；明文 token 只返回一次。
pub(crate) async fn create_share(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    request: axum::extract::Request,
) -> Response {
    let user = match require_permission(&state, &headers, rbac::PERM_CHAT_WRITE) {
        Ok(user) => user,
        Err(response) => return response,
    };
    let Some(store) = state.media_store() else {
        return internal_error();
    };
    let payload: CreateShareRequest = match read_payload(&state, request).await {
        Ok(payload) => payload,
        Err(response) => return response,
    };
    let ttl_ms = match payload.ttl_seconds {
        None => MEDIA_SHARE_DEFAULT_TTL_MS,
        Some(seconds) => match i64::try_from(seconds)
            .ok()
            .and_then(|seconds| seconds.checked_mul(1000))
        {
            Some(ms) => ms,
            None => return invalid_media(),
        },
    };
    let token = random_hex(MEDIA_SHARE_TOKEN_BYTES);
    let token_hash = token_digest(&token);
    match unwrap_media(store.try_create_share(&user, &id, &token_hash, ttl_ms)) {
        Ok(share) => success_json(
            StatusCode::CREATED,
            ShareCreatedResponse {
                share,
                url: format!("{MEDIA_PATH}/share/{token}"),
                token,
            },
        ),
        Err(response) => response,
    }
}

/// `GET /v1/media/shares`：列出当前用户创建的分享（不含 token / 摘要，`chat:read`）。
pub(crate) async fn list_shares(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let user = match require_permission(&state, &headers, rbac::PERM_CHAT_READ) {
        Ok(user) => user,
        Err(response) => return response,
    };
    let Some(store) = state.media_store() else {
        return internal_error();
    };
    match unwrap_media(store.try_list_shares(&user)) {
        Ok(items) => success_json(StatusCode::OK, MediaListEnvelope::new(items)),
        Err(response) => response,
    }
}

/// `DELETE /v1/media/shares/{id}`：撤销分享（幂等，`chat:write`）。
pub(crate) async fn revoke_share(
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
    match unwrap_media(store.try_revoke_share(&user, &id)) {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(response) => response,
    }
}

/// 校验分享 token 形态：必须是 64 位小写十六进制（32 字节随机数）。
fn valid_share_token(token: &str) -> bool {
    token.len() == MEDIA_SHARE_TOKEN_BYTES * 2
        && token.chars().all(|c| matches!(c, '0'..='9' | 'a'..='f'))
}

/// `GET /v1/media/share/{token}`（别名 `/media/s/{token}`）：公开只读获取分享内容。
///
/// 不带会话；token 不存在 / 已过期 / 已撤销 / 资产已被删除一律 404；资产字节损坏 500。
pub(crate) async fn read_public_share(
    State(state): State<AppState>,
    Path(token): Path<String>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let Some(store) = state.media_store() else {
        return internal_error();
    };
    let token = token.trim();
    if !valid_share_token(token) {
        return media_not_found();
    }
    let download = match query_flag(&params, "download") {
        Ok(value) => value,
        Err(response) => return response,
    };
    let token_hash = token_digest(token);
    match store.try_read_shared_content(&token_hash) {
        MediaOutcome::Success(content) => {
            let mut response = axum::response::Response::new(axum::body::Body::from(content.bytes));
            *response.status_mut() = StatusCode::OK;
            let headers = response.headers_mut();
            headers.insert(
                header::CONTENT_TYPE,
                HeaderValue::from_str(&content.asset.media_type)
                    .unwrap_or_else(|_| HeaderValue::from_static("application/octet-stream")),
            );
            headers.insert(
                axum::http::HeaderName::from_static("x-content-type-options"),
                HeaderValue::from_static("nosniff"),
            );
            headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
            headers.insert(
                header::CONTENT_DISPOSITION,
                content_disposition_value(&content.asset.filename, download),
            );
            response
        }
        MediaOutcome::NotFound | MediaOutcome::Invalid => media_not_found(),
        MediaOutcome::TooLarge | MediaOutcome::Conflict | MediaOutcome::Unavailable => {
            internal_error()
        }
    }
}

// ---------------------------------------------------------------------------
// 缩略图（诚实不支持）
// ---------------------------------------------------------------------------

/// `GET /v1/media/{id}/thumbnail`：确认归属后返回 501；当前构建不生成缩略图。
pub(crate) async fn get_media_thumbnail(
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
        MediaOutcome::Success(_) => error_response(
            StatusCode::NOT_IMPLEMENTED,
            ERROR_CODE_NOT_IMPLEMENTED,
            ERROR_MESSAGE_MEDIA_THUMBNAIL_UNSUPPORTED,
        ),
        MediaOutcome::NotFound => media_not_found(),
        MediaOutcome::Invalid => invalid_media(),
        MediaOutcome::TooLarge | MediaOutcome::Conflict | MediaOutcome::Unavailable => {
            internal_error()
        }
    }
}
