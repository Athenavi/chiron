//! DTOs and helpers for the authenticated media API (`/v1/media`).
//!
//! The gateway stores real bytes in a server-controlled media directory and exposes only a
//! JSON + base64 wire format for this first slice:
//! - `GET /v1/media?limit=&offset=&media_type=` lists safe metadata (never `storage_key`,
//!   disk paths, or inline bytes) for the signed-in user + tenant;
//! - `GET /v1/media/{id}` returns one metadata record;
//! - `GET /v1/media/{id}/content` returns `{id, mediaType, size, sha256, dataBase64}`;
//! - `POST /v1/media` uploads `{filename, mediaType, dataBase64}` after strict base64,
//!   size, magic-byte and UTF-8 validation;
//! - `DELETE /v1/media/{id}` removes the metadata row and the stored bytes.
//!
//! The media library management slice (folders, tags, filters, move / copy, properties,
//! downloads, shares, thumbnails) lives in [`crate::media_library`]; its methods use these
//! base types and keep the same safe-metadata contract (never storage keys or server paths).
//! The size / type limits below mirror the server so invalid input fails locally; the server
//! remains the authority and answers 400 / 413 / 404 / 409 / 501.

use serde::{Deserialize, Serialize};

/// Maximum size of one media asset in bytes (512 KiB), mirroring the gateway / store.
pub const MEDIA_MAX_BYTES: usize = 512 * 1024;
/// Maximum character length of a display filename (Unicode scalar values, trimmed).
pub const MEDIA_MAX_FILENAME_CHARS: usize = 255;
/// Default page size used by the list endpoint.
pub const MEDIA_DEFAULT_PAGE_LIMIT: u32 = 20;
/// Maximum page size accepted by the list endpoint.
pub const MEDIA_PAGE_MAX_LIMIT: u32 = 100;
/// Maximum number of base64 characters the gateway accepts in `dataBase64`.
pub const MEDIA_UPLOAD_MAX_BASE64_BYTES: usize = MEDIA_MAX_BYTES.div_ceil(3) * 4;
/// Media types accepted by this slice, in display order.
pub const MEDIA_ALLOWED_TYPES: [&str; 5] = [
    "image/png",
    "image/jpeg",
    "image/webp",
    "image/gif",
    "text/plain",
];

/// Safe media metadata returned by the gateway (no server storage key or paths).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MediaAsset {
    /// Server-generated id (`media_...`).
    pub id: String,
    /// Display filename (untrusted text; never a disk path).
    pub filename: String,
    /// Media type, one of [`MEDIA_ALLOWED_TYPES`].
    pub media_type: String,
    /// Content size in bytes (1..=[`MEDIA_MAX_BYTES`]).
    pub size: u64,
    /// Lowercase hex SHA-256 of the content.
    pub sha256: String,
    /// Creation time in Unix milliseconds.
    pub created_at: i64,
    /// Folder id, or `None` for the implicit root / unfiled bucket. Older gateways omit this
    /// field; it then parses as `None`.
    #[serde(default)]
    pub folder_id: Option<String>,
}

/// One page of media metadata from `GET /v1/media`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct MediaPage {
    /// Records on this page, newest creation first.
    #[serde(default)]
    pub items: Vec<MediaAsset>,
    /// Total records matching the filter.
    #[serde(default)]
    pub total: u64,
    /// Requested page size.
    #[serde(default)]
    pub limit: u32,
    /// Requested offset.
    #[serde(default)]
    pub offset: u32,
}

impl MediaPage {
    /// Whether another page exists after the items on this page.
    pub fn has_more(&self) -> bool {
        !self.items.is_empty() && u64::from(self.offset) + (self.items.len() as u64) < self.total
    }
}

/// Query parameters for `GET /v1/media`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaQuery {
    /// Page size (1..=[`MEDIA_PAGE_MAX_LIMIT`]).
    pub limit: u32,
    /// Non-negative offset.
    pub offset: u32,
    /// Optional real type filter; must be one of [`MEDIA_ALLOWED_TYPES`].
    pub media_type: Option<String>,
    /// Optional folder filter: a concrete folder id, or `"root"` / `"unfiled"` for unfiled
    /// assets. `None` means no folder filter.
    pub folder_id: Option<String>,
    /// Optional tag filter (normalized tag name). `None` means no tag filter.
    pub tag: Option<String>,
    /// Optional filename search keyword (1..=200 characters when set).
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
    /// Default query: 20 items, offset 0, no type filter.
    pub fn new() -> Self {
        Self::default()
    }

    /// Set pagination.
    pub fn with_pagination(mut self, limit: u32, offset: u32) -> Self {
        self.limit = limit;
        self.offset = offset;
        self
    }

    /// Set or clear the type filter.
    pub fn with_media_type(mut self, media_type: Option<&str>) -> Self {
        self.media_type = media_type.map(str::to_owned);
        self
    }

    /// Set or clear the folder filter (`Some("root")` / `Some("unfiled")` for unfiled assets).
    pub fn with_folder(mut self, folder_id: Option<&str>) -> Self {
        self.folder_id = folder_id.map(str::to_owned);
        self
    }

    /// Set or clear the tag filter (normalized tag name).
    pub fn with_tag(mut self, tag: Option<&str>) -> Self {
        self.tag = tag.map(str::to_owned);
        self
    }

    /// Set or clear the filename search keyword.
    pub fn with_query(mut self, query: Option<&str>) -> Self {
        self.query = query.map(str::to_owned);
        self
    }
}

/// Request body for `POST /v1/media`.
///
/// The wire shape is `{filename, mediaType, dataBase64, folderId?}`. Use [`UploadMediaRequest::from_bytes`]
/// to encode raw bytes (for example the text of a real text asset) without hand-writing base64.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UploadMediaRequest {
    /// Display filename; trimmed and validated before the request is sent.
    pub filename: String,
    /// Declared media type; must be one of [`MEDIA_ALLOWED_TYPES`].
    pub media_type: String,
    /// Canonical standard base64 of the real bytes.
    pub data_base64: String,
    /// Optional target folder id; `None` uploads to the implicit root.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folder_id: Option<String>,
}

impl UploadMediaRequest {
    /// Build a request from an already-encoded base64 payload.
    pub fn new(
        filename: impl Into<String>,
        media_type: impl Into<String>,
        data_base64: impl Into<String>,
    ) -> Self {
        Self {
            filename: filename.into(),
            media_type: media_type.into(),
            data_base64: data_base64.into(),
            folder_id: None,
        }
    }

    /// Build a request by base64-encoding real bytes (canonical `=` padding, no whitespace).
    pub fn from_bytes(
        filename: impl Into<String>,
        media_type: impl Into<String>,
        data: &[u8],
    ) -> Self {
        Self {
            filename: filename.into(),
            media_type: media_type.into(),
            data_base64: base64_encode(data),
            folder_id: None,
        }
    }

    /// Set or clear the target folder (`Some("folder_...")`); `None` keeps the implicit root.
    pub fn with_folder(mut self, folder_id: Option<&str>) -> Self {
        self.folder_id = folder_id.map(str::to_owned);
        self
    }
}

/// Decoded media content from `GET /v1/media/{id}/content`.
///
/// The client strictly decodes the wire `dataBase64` and verifies that the decoded length
/// matches `size`. It cannot independently verify `sha256` (no hashing dependency); the gateway
/// and store do that before answering.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaContent {
    /// Asset id.
    pub id: String,
    /// Media type.
    pub media_type: String,
    /// Decoded byte length.
    pub size: u64,
    /// SHA-256 reported by the gateway (64 lowercase hex characters).
    pub sha256: String,
    /// Decoded real bytes.
    pub data: Vec<u8>,
}

impl MediaContent {
    /// Whether this content is a `text/plain` asset.
    pub fn is_text(&self) -> bool {
        self.media_type == "text/plain"
    }

    /// UTF-8 text view for `text/plain` assets (the gateway already validated UTF-8; this
    /// re-checks locally so a malformed response never becomes a lossy string).
    pub fn text(&self) -> Option<&str> {
        self.is_text()
            .then(|| std::str::from_utf8(&self.data).ok())
            .flatten()
    }
}

// ---------------------------------------------------------------------------
// base64 (standard alphabet, canonical padding; no extra dependency)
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

/// Standard base64 encoding with `=` padding.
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

/// Strict standard base64 decoding: canonical length, alphabet and padding only.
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

#[cfg(test)]
mod tests {
    use super::{UploadMediaRequest, base64_decode_strict, base64_encode};

    #[test]
    fn base64_round_trips_and_rejects_non_canonical_input() {
        for bytes in [
            Vec::new(),
            b"a".to_vec(),
            b"ab".to_vec(),
            b"abc".to_vec(),
            "hello 媒体".as_bytes().to_vec(),
            (0u8..=255).collect::<Vec<_>>(),
        ] {
            let encoded = base64_encode(&bytes);
            assert_eq!(base64_decode_strict(&encoded), Some(bytes));
        }
        assert_eq!(base64_encode(b"abc"), "YWJj");
        assert_eq!(base64_encode(b"ab"), "YWI=");
        assert_eq!(base64_encode(b"a"), "YQ==");
        for bad in [
            "abc", "YW Jj", "YWJ-", "=WJj", "YWJj====", "YWJj=AAA", "YR==", "YWJ=",
        ] {
            assert!(base64_decode_strict(bad).is_none(), "{bad:?}");
        }
    }

    #[test]
    fn upload_request_encodes_real_bytes() {
        let request = UploadMediaRequest::from_bytes("notes.txt", "text/plain", b"hello");
        assert_eq!(request.data_base64, "aGVsbG8=");
        assert_eq!(
            base64_decode_strict(&request.data_base64),
            Some(b"hello".to_vec())
        );
    }
}
