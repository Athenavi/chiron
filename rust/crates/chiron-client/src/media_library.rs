//! Media library management wire types and helpers (folders, tags, move / copy, properties,
//! downloads, shares, thumbnails).
//!
//! The gateway endpoints covered here:
//! - `GET` / `POST /v1/media/folders`, `PUT` / `DELETE /v1/media/folders/{id}` (`?cascade=1`);
//! - `GET /v1/media?folder_id=&tag=&query=&media_type=`;
//! - `POST /v1/media/{id}/move` and `/copy` (`rename` / `fail` / `overwrite` conflict policy);
//! - `GET` / `POST /v1/media/tags`, `PUT` / `DELETE /v1/media/tags/{id}`,
//!   `GET` / `POST /v1/media/{id}/tags` (`set` / `add` / `remove` mode);
//! - `GET /v1/media/{id}/properties`;
//! - `GET /v1/media/{id}/content?download=1` (JSON + base64 of the real bytes);
//! - `POST /v1/media/{id}/shares`, `GET /v1/media/shares`, `DELETE /v1/media/shares/{id}`;
//! - `GET /v1/media/{id}/thumbnail` (the current gateway answers 501 `not_implemented`).
//!
//! Only safe metadata is parsed. Internal fields such as storage keys or server paths are
//! never part of these DTOs; unknown fields in a response are ignored, while missing,
//! malformed, inconsistent or duplicate records make the whole response
//! [`ClientError::InvalidResponse`]. Share plaintext tokens only exist in the create response.

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use url::Url;

use crate::config::ClientConfig;
use crate::error::ClientError;
use crate::media::{
    MEDIA_ALLOWED_TYPES, MEDIA_MAX_BYTES, MEDIA_MAX_FILENAME_CHARS, MediaQuery, UploadMediaRequest,
};
use crate::protocol::{self, serialize_request_body, unwrap_envelope};

/// Maximum character length of a folder name (mirrors the store, trimmed).
pub const MEDIA_FOLDER_NAME_MAX_CHARS: usize = 100;
/// Maximum character length of a normalized tag name.
pub const MEDIA_TAG_NAME_MAX_CHARS: usize = 32;
/// Maximum number of tags that can be attached to one asset.
pub const MEDIA_MAX_TAGS_PER_ASSET: usize = 50;
/// Maximum character length of a filename search keyword.
pub const MEDIA_SEARCH_MAX_CHARS: usize = 200;
/// Default share lifetime in seconds (7 days).
pub const MEDIA_SHARE_DEFAULT_TTL_SECONDS: u64 = 7 * 24 * 60 * 60;
/// Minimum share lifetime in seconds (60 seconds).
pub const MEDIA_SHARE_MIN_TTL_SECONDS: u64 = 60;
/// Maximum share lifetime in seconds (30 days).
pub const MEDIA_SHARE_MAX_TTL_SECONDS: u64 = 30 * 24 * 60 * 60;
/// Length of a plaintext share token (32 random bytes as lowercase hex).
pub const MEDIA_SHARE_TOKEN_HEX_CHARS: usize = 64;

// ---------------------------------------------------------------------------
// DTOs
// ---------------------------------------------------------------------------

/// A media library folder. `parent_id = None` is a direct child of the implicit root.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MediaFolder {
    /// Server-generated id (`folder_...`).
    pub id: String,
    /// Parent folder id; `None` for a folder directly under the root.
    pub parent_id: Option<String>,
    /// Display name (trimmed, 1..=100 characters).
    pub name: String,
    /// Creation time in Unix milliseconds.
    pub created_at: i64,
    /// Last modification time in Unix milliseconds.
    pub updated_at: i64,
}

/// A media tag (name already normalized by the server: no leading `#`, lowercase).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MediaTag {
    /// Server-generated id (`tag_...`).
    pub id: String,
    /// Normalized tag name (1..=32 characters).
    pub name: String,
    /// Creation time in Unix milliseconds.
    pub created_at: i64,
    /// Last modification time in Unix milliseconds.
    pub updated_at: i64,
}

/// How `POST /v1/media/{id}/tags` changes an asset's tag set.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MediaTagMode {
    /// Replace the asset's tags with exactly the given names (the gateway's default).
    #[default]
    Set,
    /// Add the given names to the existing tags.
    Add,
    /// Remove the given names; missing names are ignored and tags themselves are kept.
    Remove,
}

impl MediaTagMode {
    /// Wire value used by the gateway.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Set => "set",
            Self::Add => "add",
            Self::Remove => "remove",
        }
    }
}

/// Conflict policy for `POST /v1/media/{id}/copy`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MediaCopyConflict {
    /// Automatic rename (`note (1).txt`); the gateway's default.
    #[default]
    Rename,
    /// Answer 409 when a same-named asset already exists in the target folder.
    Fail,
    /// Delete the same-named asset in the target folder, then create the copy.
    /// Must be explicitly confirmed by the user in the UI.
    Overwrite,
}

impl MediaCopyConflict {
    /// Wire value used by the gateway.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Rename => "rename",
            Self::Fail => "fail",
            Self::Overwrite => "overwrite",
        }
    }
}

/// Partial folder update for `PUT /v1/media/folders/{id}`.
///
/// `name = None` leaves the name unchanged. `parent_id = None` leaves the parent unchanged;
/// `parent_id = Some(None)` moves the folder to the root; `parent_id = Some(Some(id))` moves it
/// under folder `id`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct MediaFolderUpdate {
    /// New display name, if renaming.
    pub name: Option<String>,
    /// New parent, if moving.
    pub parent_id: Option<Option<String>>,
}

impl MediaFolderUpdate {
    /// Rename only.
    pub fn rename(name: impl Into<String>) -> Self {
        Self {
            name: Some(name.into()),
            parent_id: None,
        }
    }

    /// Move only (`None` = root).
    pub fn move_to(parent_id: Option<&str>) -> Self {
        Self {
            name: None,
            parent_id: Some(parent_id.map(str::to_owned)),
        }
    }

    /// Set the new name.
    pub fn with_name(mut self, name: impl Into<String>) -> Self {
        self.name = Some(name.into());
        self
    }

    /// Set the new parent (`None` = root).
    pub fn with_parent(mut self, parent_id: Option<&str>) -> Self {
        self.parent_id = Some(parent_id.map(str::to_owned));
        self
    }

    /// Whether neither a name nor a parent would be sent (the gateway answers 400).
    pub fn is_empty(&self) -> bool {
        self.name.is_none() && self.parent_id.is_none()
    }
}

/// Result of `DELETE /v1/media/folders/{id}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MediaFolderDeleted {
    /// Number of assets the server really deleted with this folder.
    pub deleted_media: u64,
    /// Whether the request ran in explicit cascade mode.
    pub cascade: bool,
}

/// A read-only share link's metadata. The plaintext token is never returned by list calls.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MediaShare {
    /// Share id (`share_...`).
    pub id: String,
    /// Shared asset id (`media_...`).
    pub media_id: String,
    /// Creation time in Unix milliseconds.
    pub created_at: i64,
    /// Expiry time in Unix milliseconds.
    pub expires_at: i64,
    /// Revocation time in Unix milliseconds; `None` while not revoked.
    pub revoked_at: Option<i64>,
}

/// Response of `POST /v1/media/{id}/shares`: the only place the plaintext token is returned.
///
/// The UI must show `token` / `url` once and drop them afterwards; [`crate::ChironClient::list_shares`]
/// never contains them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MediaShareCreated {
    /// Safe share metadata.
    pub share: MediaShare,
    /// Plaintext capability token (64 lowercase hex characters).
    pub token: String,
    /// Relative public URL (`/v1/media/share/{token}`), exactly as returned by the gateway.
    pub url: String,
}

/// Full safe properties of one asset from `GET /v1/media/{id}/properties`.
///
/// Contains no storage key or server path; `folderPath` is display names from root to folder.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MediaProperties {
    /// Asset id.
    pub id: String,
    /// Display filename.
    pub filename: String,
    /// MIME type (equal to `media_type`).
    pub mime: String,
    /// Media type, one of [`MEDIA_ALLOWED_TYPES`].
    pub media_type: String,
    /// Size in bytes.
    pub size: u64,
    /// Lowercase hex SHA-256.
    pub sha256: String,
    /// Folder id, or `None` for the implicit root.
    pub folder_id: Option<String>,
    /// Folder display names from the root down to the asset's folder (empty at the root).
    pub folder_path: Vec<String>,
    /// Tags currently attached to the asset.
    pub tags: Vec<MediaTag>,
    /// Creation time in Unix milliseconds.
    pub created_at: i64,
}

// ---------------------------------------------------------------------------
// Endpoints
// ---------------------------------------------------------------------------

/// Endpoint for a media page with every supported filter
/// (`/v1/media?limit=&offset=[&media_type=][&folder_id=][&tag=][&query=]`).
pub(crate) fn list_media_endpoint(config: &ClientConfig, query: &MediaQuery) -> Url {
    let mut url = protocol::media_endpoint(config, query);
    {
        let mut pairs = url.query_pairs_mut();
        let filters = [
            ("folder_id", query.folder_id.as_deref()),
            ("tag", query.tag.as_deref()),
            ("query", query.query.as_deref()),
        ];
        for (key, value) in filters {
            if let Some(value) = value.map(str::trim).filter(|value| !value.is_empty()) {
                pairs.append_pair(key, value);
            }
        }
    }
    url
}

/// Endpoint of the folder collection (`/v1/media/folders`).
pub(crate) fn folders_endpoint(config: &ClientConfig) -> Url {
    config.endpoint_url(&["v1", "media", "folders"])
}

/// Endpoint of one folder (`/v1/media/folders/{id}`).
pub(crate) fn folder_endpoint(config: &ClientConfig, id: &str) -> Url {
    config.endpoint_url(&["v1", "media", "folders", id])
}

/// Endpoint of the tag collection (`/v1/media/tags`).
pub(crate) fn tags_endpoint(config: &ClientConfig) -> Url {
    config.endpoint_url(&["v1", "media", "tags"])
}

/// Endpoint of one tag (`/v1/media/tags/{id}`).
pub(crate) fn tag_endpoint(config: &ClientConfig, id: &str) -> Url {
    config.endpoint_url(&["v1", "media", "tags", id])
}

/// Endpoint of one asset's tags (`/v1/media/{id}/tags`).
pub(crate) fn media_tags_endpoint(config: &ClientConfig, id: &str) -> Url {
    config.endpoint_url(&["v1", "media", id, "tags"])
}

/// Endpoint of one asset's properties (`/v1/media/{id}/properties`).
pub(crate) fn media_properties_endpoint(config: &ClientConfig, id: &str) -> Url {
    config.endpoint_url(&["v1", "media", id, "properties"])
}

/// Endpoint of the move action (`/v1/media/{id}/move`).
pub(crate) fn media_move_endpoint(config: &ClientConfig, id: &str) -> Url {
    config.endpoint_url(&["v1", "media", id, "move"])
}

/// Endpoint of the copy action (`/v1/media/{id}/copy`).
pub(crate) fn media_copy_endpoint(config: &ClientConfig, id: &str) -> Url {
    config.endpoint_url(&["v1", "media", id, "copy"])
}

/// Endpoint of the thumbnail (`/v1/media/{id}/thumbnail`).
pub(crate) fn media_thumbnail_endpoint(config: &ClientConfig, id: &str) -> Url {
    config.endpoint_url(&["v1", "media", id, "thumbnail"])
}

/// Endpoint of the authenticated download (`/v1/media/{id}/content?download=1`).
pub(crate) fn media_download_endpoint(config: &ClientConfig, id: &str) -> Url {
    let mut url = protocol::media_content_endpoint(config, id);
    url.query_pairs_mut().append_pair("download", "1");
    url
}

/// Endpoint of the share collection (`/v1/media/shares`).
pub(crate) fn shares_endpoint(config: &ClientConfig) -> Url {
    config.endpoint_url(&["v1", "media", "shares"])
}

/// Endpoint of one share (`/v1/media/shares/{id}`).
pub(crate) fn share_endpoint(config: &ClientConfig, id: &str) -> Url {
    config.endpoint_url(&["v1", "media", "shares", id])
}

/// Endpoint of one asset's share creation (`/v1/media/{id}/shares`).
pub(crate) fn media_shares_endpoint(config: &ClientConfig, id: &str) -> Url {
    config.endpoint_url(&["v1", "media", id, "shares"])
}

// ---------------------------------------------------------------------------
// Request bodies
// ---------------------------------------------------------------------------

/// JSON body for `POST /v1/media/folders` (`{name, parentId?}`).
pub(crate) fn create_folder_body(
    name: &str,
    parent_id: Option<&str>,
) -> Result<Vec<u8>, ClientError> {
    #[derive(Serialize)]
    #[serde(rename_all = "camelCase")]
    struct Body<'a> {
        name: &'a str,
        #[serde(skip_serializing_if = "Option::is_none")]
        parent_id: Option<&'a str>,
    }
    serialize_request_body(&Body { name, parent_id })
}

/// JSON body for `PUT /v1/media/folders/{id}` (omitted fields stay unchanged, `parentId: null`
/// moves to the root).
pub(crate) fn update_folder_body(update: &MediaFolderUpdate) -> Result<Vec<u8>, ClientError> {
    #[derive(Serialize)]
    #[serde(rename_all = "camelCase")]
    struct Body<'a> {
        #[serde(skip_serializing_if = "Option::is_none")]
        name: Option<&'a str>,
        #[serde(skip_serializing_if = "Option::is_none")]
        parent_id: Option<Option<&'a str>>,
    }
    serialize_request_body(&Body {
        name: update.name.as_deref(),
        parent_id: update.parent_id.as_ref().map(|parent| parent.as_deref()),
    })
}

/// JSON body for `POST /v1/media/tags` and `PUT /v1/media/tags/{id}` (`{name}`).
pub(crate) fn tag_name_body(name: &str) -> Result<Vec<u8>, ClientError> {
    #[derive(Serialize)]
    struct Body<'a> {
        name: &'a str,
    }
    serialize_request_body(&Body { name })
}

/// JSON body for `POST /v1/media` (`{filename, mediaType, dataBase64, folderId?}`).
///
/// Reuses [`crate::protocol::upload_media_body`] for filename / type / base64 / size / UTF-8
/// validation, then adds `folderId` when one is selected.
pub(crate) fn upload_media_body(request: &UploadMediaRequest) -> Result<Vec<u8>, ClientError> {
    let body = protocol::upload_media_body(request)?;
    let Some(folder_id) = request.folder_id.as_deref() else {
        return Ok(body);
    };
    let folder_id = folder_id.trim();
    if folder_id.is_empty() || folder_id.contains('\0') {
        return Err(ClientError::Config("media folder id is invalid".to_owned()));
    }
    let mut value: Value = serde_json::from_slice(&body)
        .map_err(|_| ClientError::Config("media upload body could not be prepared".to_owned()))?;
    value["folderId"] = Value::String(folder_id.to_owned());
    serialize_request_body(&value)
}

/// JSON body for `POST /v1/media/{id}/move` (`{folderId}`; `null` moves to the root).
pub(crate) fn move_media_body(folder_id: Option<&str>) -> Result<Vec<u8>, ClientError> {
    #[derive(Serialize)]
    #[serde(rename_all = "camelCase")]
    struct Body<'a> {
        folder_id: Option<&'a str>,
    }
    serialize_request_body(&Body { folder_id })
}

/// JSON body for `POST /v1/media/{id}/copy` (`{folderId?, conflict}`).
pub(crate) fn copy_media_body(
    folder_id: Option<&str>,
    conflict: MediaCopyConflict,
) -> Result<Vec<u8>, ClientError> {
    #[derive(Serialize)]
    #[serde(rename_all = "camelCase")]
    struct Body<'a> {
        #[serde(skip_serializing_if = "Option::is_none")]
        folder_id: Option<&'a str>,
        conflict: &'a str,
    }
    serialize_request_body(&Body {
        folder_id,
        conflict: conflict.as_str(),
    })
}

/// JSON body for `POST /v1/media/{id}/tags` (`{tags, mode}`).
pub(crate) fn set_media_tags_body(
    tags: &[String],
    mode: MediaTagMode,
) -> Result<Vec<u8>, ClientError> {
    #[derive(Serialize)]
    struct Body<'a> {
        tags: &'a [String],
        mode: &'a str,
    }
    serialize_request_body(&Body {
        tags,
        mode: mode.as_str(),
    })
}

/// JSON body for `POST /v1/media/{id}/shares` (`{ttlSeconds?}`).
pub(crate) fn create_share_body(ttl_seconds: Option<u64>) -> Result<Vec<u8>, ClientError> {
    #[derive(Serialize)]
    #[serde(rename_all = "camelCase")]
    struct Body {
        #[serde(skip_serializing_if = "Option::is_none")]
        ttl_seconds: Option<u64>,
    }
    serialize_request_body(&Body { ttl_seconds })
}

// ---------------------------------------------------------------------------
// Parsing and validation
// ---------------------------------------------------------------------------

fn invalid() -> ClientError {
    ClientError::InvalidResponse("media library response does not match the contract".to_owned())
}

fn validate_id(raw: &str) -> bool {
    !raw.trim().is_empty() && !raw.contains('\0')
}

fn validate_timestamp(raw: i64) -> bool {
    raw >= 0
}

fn is_lower_hex_sha256(raw: &str) -> bool {
    raw.len() == 64
        && raw
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn valid_share_token(raw: &str) -> bool {
    raw.len() == MEDIA_SHARE_TOKEN_HEX_CHARS
        && raw
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn validate_folder(folder: &MediaFolder) -> Result<(), ClientError> {
    let name = folder.name.trim();
    if !validate_id(&folder.id)
        || name.is_empty()
        || folder.name.chars().count() > MEDIA_FOLDER_NAME_MAX_CHARS
        || !validate_timestamp(folder.created_at)
        || !validate_timestamp(folder.updated_at)
    {
        return Err(invalid());
    }
    if let Some(parent) = &folder.parent_id
        && (!validate_id(parent) || parent == &folder.id)
    {
        return Err(invalid());
    }
    Ok(())
}

fn validate_tag(tag: &MediaTag) -> Result<(), ClientError> {
    if !validate_id(&tag.id)
        || tag.name.trim().is_empty()
        || tag.name.chars().count() > MEDIA_TAG_NAME_MAX_CHARS
        || !validate_timestamp(tag.created_at)
        || !validate_timestamp(tag.updated_at)
    {
        return Err(invalid());
    }
    Ok(())
}

fn validate_share(share: &MediaShare) -> Result<(), ClientError> {
    if !validate_id(&share.id)
        || !validate_id(&share.media_id)
        || !validate_timestamp(share.created_at)
        || share.expires_at <= share.created_at
        || share
            .revoked_at
            .is_some_and(|revoked| !validate_timestamp(revoked))
    {
        return Err(invalid());
    }
    Ok(())
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct WireList<T> {
    items: Vec<T>,
    total: u64,
}

/// Parse a `{items, total}` envelope; every item must pass `validate`, ids must be unique and
/// `total` must equal the real item count.
fn parse_list<T: DeserializeOwned>(
    value: Value,
    id_of: impl Fn(&T) -> &str,
    validate: impl Fn(&T) -> Result<(), ClientError>,
) -> Result<Vec<T>, ClientError> {
    let payload = unwrap_envelope(value)?;
    let list: WireList<T> = serde_json::from_value(payload).map_err(|_| invalid())?;
    if list.total != list.items.len() as u64 {
        return Err(invalid());
    }
    for (index, item) in list.items.iter().enumerate() {
        validate(item)?;
        let id = id_of(item);
        if list.items[..index]
            .iter()
            .any(|previous| id_of(previous) == id)
        {
            return Err(invalid());
        }
    }
    Ok(list.items)
}

/// Parse one folder from the gateway envelope or a bare camelCase object.
pub(crate) fn parse_folder(value: Value) -> Result<MediaFolder, ClientError> {
    let payload = unwrap_envelope(value)?;
    let folder: MediaFolder = serde_json::from_value(payload).map_err(|_| invalid())?;
    validate_folder(&folder)?;
    Ok(folder)
}

/// Parse `{items, total}` of folders.
pub(crate) fn parse_folders(value: Value) -> Result<Vec<MediaFolder>, ClientError> {
    parse_list(value, |folder| folder.id.as_str(), validate_folder)
}

/// Parse a folder deletion result (`{deletedMedia, cascade}`).
pub(crate) fn parse_folder_deleted(value: Value) -> Result<MediaFolderDeleted, ClientError> {
    let payload = unwrap_envelope(value)?;
    let result: MediaFolderDeleted = serde_json::from_value(payload).map_err(|_| invalid())?;
    if !result.cascade && result.deleted_media != 0 {
        return Err(invalid());
    }
    Ok(result)
}

/// Parse one tag from the gateway envelope or a bare camelCase object.
pub(crate) fn parse_tag(value: Value) -> Result<MediaTag, ClientError> {
    let payload = unwrap_envelope(value)?;
    let tag: MediaTag = serde_json::from_value(payload).map_err(|_| invalid())?;
    validate_tag(&tag)?;
    Ok(tag)
}

/// Parse `{items, total}` of tags (library tags or one asset's tags).
pub(crate) fn parse_tags(value: Value) -> Result<Vec<MediaTag>, ClientError> {
    parse_list(value, |tag| tag.id.as_str(), validate_tag)
}

/// Parse `{items, total}` of shares (never contains tokens).
pub(crate) fn parse_shares(value: Value) -> Result<Vec<MediaShare>, ClientError> {
    parse_list(value, |share| share.id.as_str(), validate_share)
}

/// Parse the create-share response `{share, token, url}` and check token / URL consistency.
pub(crate) fn parse_share_created(value: Value) -> Result<MediaShareCreated, ClientError> {
    let payload = unwrap_envelope(value)?;
    let created: MediaShareCreated = serde_json::from_value(payload).map_err(|_| invalid())?;
    validate_share(&created.share)?;
    if !valid_share_token(&created.token)
        || created.url != format!("/v1/media/share/{}", created.token)
    {
        return Err(invalid());
    }
    Ok(created)
}

/// Parse an asset's share list (`{items, total}`); identical to [`parse_shares`].
pub(crate) fn parse_media_shares(value: Value) -> Result<Vec<MediaShare>, ClientError> {
    parse_shares(value)
}

/// Parse `GET /v1/media/{id}/properties` strictly; tags, folder path and hashes are validated.
pub(crate) fn parse_properties(value: Value) -> Result<MediaProperties, ClientError> {
    let payload = unwrap_envelope(value)?;
    let properties: MediaProperties = serde_json::from_value(payload).map_err(|_| invalid())?;
    let filename = properties.filename.trim();
    let valid_filename = !filename.is_empty()
        && properties.filename.chars().count() <= MEDIA_MAX_FILENAME_CHARS
        && !properties
            .filename
            .chars()
            .any(|ch| ch == '\0' || ch == '/' || ch == '\\' || ch.is_control());
    let valid_folder = match &properties.folder_id {
        None => properties.folder_path.is_empty(),
        Some(folder_id) => {
            validate_id(folder_id)
                && !properties.folder_path.is_empty()
                && properties.folder_path.len() <= 64
        }
    };
    if !validate_id(&properties.id)
        || !valid_filename
        || !MEDIA_ALLOWED_TYPES.contains(&properties.media_type.as_str())
        || properties.mime != properties.media_type
        || properties.size == 0
        || properties.size > MEDIA_MAX_BYTES as u64
        || !is_lower_hex_sha256(&properties.sha256)
        || !validate_timestamp(properties.created_at)
        || !valid_folder
        || properties.folder_path.iter().any(|name| {
            name.trim().is_empty() || name.chars().count() > MEDIA_FOLDER_NAME_MAX_CHARS
        })
        || properties.tags.len() > MEDIA_MAX_TAGS_PER_ASSET
    {
        return Err(invalid());
    }
    for (index, tag) in properties.tags.iter().enumerate() {
        validate_tag(tag)?;
        if properties.tags[..index]
            .iter()
            .any(|previous| previous.id == tag.id || previous.name == tag.name)
        {
            return Err(invalid());
        }
    }
    Ok(properties)
}
