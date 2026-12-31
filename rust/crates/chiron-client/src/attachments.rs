//! DTOs and local validation for Chat attachments
//! (`/v1/sessions/{id}/attachments*`).
//!
//! The gateway stores real bytes in a server-controlled attachment directory and exposes:
//! - `POST /v1/sessions/{id}/attachments` with `{filename, mediaType, dataBase64}`;
//! - `GET /v1/sessions/{id}/attachments` (safe metadata list, never storage keys or paths);
//! - `GET /v1/sessions/{id}/attachments/{attachment_id}` (one metadata record);
//! - `GET /v1/sessions/{id}/attachments/{attachment_id}/content` (the real bytes);
//! - `DELETE /v1/sessions/{id}/attachments/{attachment_id}` (unbound attachments only).
//!
//! User messages may carry at most [`ATTACHMENTS_MAX_PER_MESSAGE`] attachment ids whose
//! original bytes total at most [`ATTACHMENTS_MAX_TOTAL_BYTES`]; a message may be
//! attachment-only. Message history exposes only the safe [`MessageAttachment`] metadata of
//! user messages, never the attachment context that the gateway renders into the stored
//! message body.
//!
//! The limits below mirror the gateway / store so invalid input fails locally. The server
//! remains the authority: it re-validates base64, filename, type, real content, ownership and
//! binding state, and answers 400 / 404 / 409 / 413.

use serde::{Deserialize, Serialize};

/// Maximum size of one attachment in bytes (512 KiB), mirroring the gateway / store.
pub const ATTACHMENT_MAX_BYTES: usize = 512 * 1024;
/// Maximum number of attachments bound to one user message.
pub const ATTACHMENTS_MAX_PER_MESSAGE: usize = 8;
/// Maximum total original size of attachments bound to one user message (1 MiB).
pub const ATTACHMENTS_MAX_TOTAL_BYTES: usize = 1024 * 1024;
/// Maximum character length of a sanitized display filename.
pub const ATTACHMENT_MAX_FILENAME_CHARS: usize = 255;
/// Maximum character length of an attachment / session / message id.
pub const ATTACHMENT_ID_MAX_CHARS: usize = 128;
/// Maximum number of standard base64 characters accepted for one upload payload.
pub const ATTACHMENT_UPLOAD_MAX_BASE64_BYTES: usize = ATTACHMENT_MAX_BYTES.div_ceil(3) * 4;
/// Attachment media types accepted by the gateway, in the gateway's order.
pub const ATTACHMENT_ALLOWED_TYPES: [&str; 7] = [
    "text/plain",
    "text/markdown",
    "application/json",
    "image/png",
    "image/jpeg",
    "image/webp",
    "image/gif",
];
/// `state` of an uploaded attachment that is not bound to a message yet.
pub const ATTACHMENT_STATE_PENDING: &str = "pending";
/// `state` of an attachment that is bound to a user message.
pub const ATTACHMENT_STATE_BOUND: &str = "bound";

/// Safe attachment metadata returned by the gateway (no storage key, path or bytes).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Attachment {
    /// Server-generated id (`att_...`).
    pub id: String,
    /// Id of the session that owns the attachment.
    pub session_id: String,
    /// Id of the bound message; `None` while the attachment is pending.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message_id: Option<String>,
    /// Sanitized display filename (untrusted text; never a disk path).
    pub filename: String,
    /// Media type, one of [`ATTACHMENT_ALLOWED_TYPES`].
    pub media_type: String,
    /// Original content size in bytes (1..=[`ATTACHMENT_MAX_BYTES`]).
    pub size: u64,
    /// Lowercase hex SHA-256 of the content.
    pub sha256: String,
    /// Creation time as Unix milliseconds.
    pub created_at: i64,
    /// Binding state, [`ATTACHMENT_STATE_PENDING`] or [`ATTACHMENT_STATE_BOUND`].
    pub state: String,
}

impl Attachment {
    /// Whether this attachment is bound to a message.
    pub fn is_bound(&self) -> bool {
        self.state == ATTACHMENT_STATE_BOUND
    }

    /// Whether this attachment is still pending (unbound).
    pub fn is_pending(&self) -> bool {
        self.state == ATTACHMENT_STATE_PENDING
    }

    /// Whether the declared media type is an image accepted by the gateway.
    pub fn is_image(&self) -> bool {
        attachment_is_image(&self.media_type)
    }

    /// Whether the declared media type is one of the text formats.
    pub fn is_text(&self) -> bool {
        attachment_is_text(&self.media_type)
    }
}

/// The attachment metadata carried by a user message in history or a send response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MessageAttachment {
    /// Attachment id, used to download the real content.
    pub id: String,
    /// Sanitized display filename.
    pub filename: String,
    /// Media type, one of [`ATTACHMENT_ALLOWED_TYPES`].
    pub media_type: String,
    /// Original content size in bytes.
    pub size: u64,
    /// Lowercase hex SHA-256 of the content.
    pub sha256: String,
}

impl MessageAttachment {
    /// Whether the declared media type is an image accepted by the gateway.
    pub fn is_image(&self) -> bool {
        attachment_is_image(&self.media_type)
    }

    /// Whether the declared media type is one of the text formats.
    pub fn is_text(&self) -> bool {
        attachment_is_text(&self.media_type)
    }

    /// Whether the declared media type is `application/json`.
    pub fn is_json(&self) -> bool {
        self.media_type == "application/json"
    }
}

fn attachment_is_image(media_type: &str) -> bool {
    media_type.starts_with("image/") && ATTACHMENT_ALLOWED_TYPES.contains(&media_type)
}

fn attachment_is_text(media_type: &str) -> bool {
    matches!(
        media_type,
        "text/plain" | "text/markdown" | "application/json"
    )
}

/// One page (in practice the complete list) of attachment metadata for a session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct AttachmentList {
    /// Attachment metadata, in creation order.
    #[serde(default)]
    pub items: Vec<Attachment>,
    /// Total number of attachments reported by the gateway.
    #[serde(default)]
    pub total: usize,
}

impl AttachmentList {
    /// Build a list for `items` with `total` set to their count.
    pub fn new(items: Vec<Attachment>) -> Self {
        let total = items.len();
        Self { items, total }
    }

    /// Whether this list reports or contains a pending (unbound) attachment.
    pub fn has_pending(&self) -> bool {
        self.items.iter().any(Attachment::is_pending)
    }
}

/// Request body for `POST /v1/sessions/{id}/attachments`.
///
/// The wire shape is `{filename, mediaType, dataBase64}`. Use
/// [`UploadAttachmentRequest::from_bytes`] to encode real bytes; [`new`](Self::new) accepts an
/// already-encoded standard base64 payload, which is checked locally before upload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UploadAttachmentRequest {
    /// Display filename; sanitized and validated before the request is sent.
    pub filename: String,
    /// Declared media type; must be one of [`ATTACHMENT_ALLOWED_TYPES`].
    pub media_type: String,
    /// Canonical standard base64 of the real bytes.
    pub data_base64: String,
}

impl UploadAttachmentRequest {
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
            data_base64: crate::media::base64_encode(data),
        }
    }
}

// ---------------------------------------------------------------------------
// Local validation (mirrors the store's attachment rules)
// ---------------------------------------------------------------------------

/// Sanitize a display filename the same way the store does: keep only the last path
/// component, drop control characters and NUL, trim, then reject blank / `.` / `..` / overlong
/// names. Local validation errors are [`ClientError::Config`]; no request is sent.
pub(crate) fn sanitize_attachment_filename(raw: &str) -> Result<String, crate::error::ClientError> {
    use crate::error::ClientError;

    let base = raw.rsplit(['/', '\\']).next().unwrap_or(raw);
    let cleaned: String = base
        .chars()
        .filter(|ch| *ch != '\0' && !ch.is_control())
        .collect();
    let cleaned = cleaned.trim();
    if cleaned.is_empty() || cleaned == "." || cleaned == ".." {
        return Err(ClientError::Config(
            "attachment filename must not be blank".to_owned(),
        ));
    }
    if cleaned.chars().count() > ATTACHMENT_MAX_FILENAME_CHARS {
        return Err(ClientError::Config(format!(
            "attachment filename must be at most {ATTACHMENT_MAX_FILENAME_CHARS} characters"
        )));
    }
    Ok(cleaned.to_owned())
}

/// Validate a declared attachment media type against the gateway allow-list.
pub(crate) fn validate_attachment_media_type(
    raw: &str,
) -> Result<String, crate::error::ClientError> {
    use crate::error::ClientError;

    let media_type = raw.trim();
    if !ATTACHMENT_ALLOWED_TYPES.contains(&media_type) {
        return Err(ClientError::Config(
            "attachment media type is not supported".to_owned(),
        ));
    }
    Ok(media_type.to_owned())
}

fn is_lower_hex_sha256(raw: &str) -> bool {
    raw.len() == 64
        && raw
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn is_safe_attachment_id(raw: &str) -> bool {
    !raw.trim().is_empty() && raw.len() <= ATTACHMENT_ID_MAX_CHARS && !raw.contains('\0')
}

fn valid_display_filename(raw: &str) -> bool {
    let trimmed = raw.trim();
    !trimmed.is_empty()
        && raw.chars().count() <= ATTACHMENT_MAX_FILENAME_CHARS
        && raw
            .chars()
            .all(|ch| ch != '\0' && ch != '/' && ch != '\\' && !ch.is_control())
}

fn is_safe_text(bytes: &[u8]) -> bool {
    let Ok(text) = std::str::from_utf8(bytes) else {
        return false;
    };
    !text
        .chars()
        .any(|ch| ch == '\0' || (ch.is_control() && ch != '\n' && ch != '\r' && ch != '\t'))
}

fn is_plain_text(bytes: &[u8]) -> bool {
    if !is_safe_text(bytes) {
        return false;
    }
    let text = std::str::from_utf8(bytes).unwrap_or_default();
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

fn is_png(bytes: &[u8]) -> bool {
    const SIGNATURE: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
    const IHDR_LENGTH: [u8; 4] = [0, 0, 0, 13];
    const IEND: [u8; 12] = [0, 0, 0, 0, b'I', b'E', b'N', b'D', 0xAE, 0x42, 0x60, 0x82];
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

/// Whether `bytes` really match the declared attachment media type.
///
/// This is the same limited sentinel validation the store applies (structure / magic bytes /
/// UTF-8 / JSON validity), not an image decoder or antivirus engine.
pub fn attachment_bytes_match_media_type(media_type: &str, bytes: &[u8]) -> bool {
    if bytes.is_empty() || bytes.len() > ATTACHMENT_MAX_BYTES {
        return false;
    }
    match media_type {
        "text/plain" => is_plain_text(bytes),
        "text/markdown" => is_safe_text(bytes),
        "application/json" => std::str::from_utf8(bytes)
            .ok()
            .and_then(|text| serde_json::from_str::<serde_json::Value>(text).ok())
            .is_some(),
        "image/png" => is_png(bytes),
        "image/jpeg" => is_jpeg(bytes),
        "image/webp" => is_webp(bytes),
        "image/gif" => is_gif(bytes),
        _ => false,
    }
}

/// Validate decoded attachment bytes, returning a local [`ClientError::Config`] on failure.
pub(crate) fn validate_attachment_bytes(
    media_type: &str,
    bytes: &[u8],
) -> Result<(), crate::error::ClientError> {
    use crate::error::ClientError;

    if bytes.is_empty() {
        return Err(ClientError::Config(
            "attachment content must not be empty".to_owned(),
        ));
    }
    if bytes.len() > ATTACHMENT_MAX_BYTES {
        return Err(ClientError::Config(format!(
            "attachment content must be at most {ATTACHMENT_MAX_BYTES} bytes"
        )));
    }
    if !attachment_bytes_match_media_type(media_type, bytes) {
        return Err(ClientError::Config(
            "attachment content does not match the declared media type".to_owned(),
        ));
    }
    Ok(())
}

/// Validate an attachment metadata record returned by the gateway.
pub(crate) fn validate_attachment_record(
    record: &Attachment,
    expected_session_id: &str,
) -> Result<(), crate::error::ClientError> {
    use crate::error::ClientError;

    let invalid = || {
        ClientError::InvalidResponse("attachment response does not match the contract".to_owned())
    };
    if !is_safe_attachment_id(&record.id)
        || record.session_id != expected_session_id
        || !is_safe_attachment_id(&record.session_id)
        || !valid_display_filename(&record.filename)
        || !ATTACHMENT_ALLOWED_TYPES.contains(&record.media_type.as_str())
        || record.size == 0
        || record.size > ATTACHMENT_MAX_BYTES as u64
        || !is_lower_hex_sha256(&record.sha256)
        || record.created_at < 0
    {
        return Err(invalid());
    }
    match record.state.as_str() {
        ATTACHMENT_STATE_PENDING if record.message_id.is_none() => Ok(()),
        ATTACHMENT_STATE_BOUND
            if record
                .message_id
                .as_deref()
                .is_some_and(is_safe_attachment_id) =>
        {
            Ok(())
        }
        _ => Err(invalid()),
    }
}

/// Validate one message-history attachment entry (safe metadata only).
pub(crate) fn validate_message_attachment(
    attachment: &MessageAttachment,
) -> Result<(), crate::error::ClientError> {
    use crate::error::ClientError;

    if !is_safe_attachment_id(&attachment.id)
        || !valid_display_filename(&attachment.filename)
        || !ATTACHMENT_ALLOWED_TYPES.contains(&attachment.media_type.as_str())
        || attachment.size == 0
        || attachment.size > ATTACHMENT_MAX_BYTES as u64
        || !is_lower_hex_sha256(&attachment.sha256)
    {
        return Err(ClientError::InvalidResponse(
            "message attachment metadata does not match the contract".to_owned(),
        ));
    }
    Ok(())
}

/// Validate the `attachmentIds` of a message / turn request before sending it.
///
/// Empty ids are valid: the request is then identical to the legacy body without
/// `attachmentIds`. Non-empty lists must contain 1..=[`ATTACHMENTS_MAX_PER_MESSAGE`] unique,
/// non-blank ids of at most [`ATTACHMENT_ID_MAX_CHARS`] characters with no NUL.
pub(crate) fn validate_attachment_ids(
    attachment_ids: &[String],
) -> Result<(), crate::error::ClientError> {
    use crate::error::ClientError;

    if attachment_ids.len() > ATTACHMENTS_MAX_PER_MESSAGE {
        return Err(ClientError::Config(format!(
            "a message may reference at most {ATTACHMENTS_MAX_PER_MESSAGE} attachments"
        )));
    }
    let mut seen = std::collections::HashSet::with_capacity(attachment_ids.len());
    for id in attachment_ids {
        if !is_safe_attachment_id(id) {
            return Err(ClientError::Config("attachment id is invalid".to_owned()));
        }
        if !seen.insert(id.as_str()) {
            return Err(ClientError::Config(
                "attachment ids must be unique".to_owned(),
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        ATTACHMENT_MAX_BYTES, Attachment, MessageAttachment, UploadAttachmentRequest,
        attachment_bytes_match_media_type, sanitize_attachment_filename, validate_attachment_bytes,
        validate_attachment_ids, validate_attachment_media_type, validate_message_attachment,
    };

    #[test]
    fn upload_request_encodes_real_bytes_and_strict_base64() {
        let request = UploadAttachmentRequest::from_bytes("notes.txt", "text/plain", b"hello");
        assert_eq!(request.data_base64, "aGVsbG8=");
        assert_eq!(request.media_type, "text/plain");
        assert_eq!(
            crate::media::base64_decode_strict(&request.data_base64),
            Some(b"hello".to_vec())
        );
        let from_text = UploadAttachmentRequest::new("notes.txt", "text/plain", "aGVsbG8=");
        assert_eq!(from_text, request);
    }

    #[test]
    fn filenames_are_sanitized_like_the_store() {
        assert_eq!(
            sanitize_attachment_filename("C:\\Users\\me\\report.md").unwrap(),
            "report.md"
        );
        assert_eq!(
            sanitize_attachment_filename("  a\u{0}b\n.txt ").unwrap(),
            "ab.txt"
        );
        for bad in ["", "   ", ".", "..", "/", "a/"] {
            assert!(sanitize_attachment_filename(bad).is_err(), "{bad:?}");
        }
        assert!(sanitize_attachment_filename(&"x".repeat(256)).is_err());
        assert!(sanitize_attachment_filename(&"x".repeat(255)).is_ok());
    }

    #[test]
    fn media_types_and_content_are_limited_locally() {
        for allowed in super::ATTACHMENT_ALLOWED_TYPES {
            assert!(validate_attachment_media_type(allowed).is_ok());
        }
        assert!(validate_attachment_media_type("image/svg+xml").is_err());
        assert!(validate_attachment_media_type("text/html").is_err());

        assert!(attachment_bytes_match_media_type(
            "text/plain",
            b"hello\nworld"
        ));
        assert!(!attachment_bytes_match_media_type(
            "text/plain",
            b"<html>x</html>"
        ));
        assert!(!attachment_bytes_match_media_type(
            "text/plain",
            &[0xff, 0xfe]
        ));
        assert!(attachment_bytes_match_media_type(
            "text/markdown",
            b"# Title"
        ));
        assert!(attachment_bytes_match_media_type(
            "application/json",
            b"{\"a\":1}"
        ));
        assert!(!attachment_bytes_match_media_type(
            "application/json",
            b"{oops"
        ));
        assert!(validate_attachment_bytes("text/plain", &[]).is_err());
        assert!(
            validate_attachment_bytes("text/plain", &vec![b'a'; ATTACHMENT_MAX_BYTES + 1]).is_err()
        );
        assert!(validate_attachment_bytes("text/plain", &vec![b'a'; ATTACHMENT_MAX_BYTES]).is_ok());
    }

    #[test]
    fn attachment_ids_are_bounded_unique_and_well_formed() {
        assert!(validate_attachment_ids(&[]).is_ok());
        assert!(validate_attachment_ids(&["att_a".to_owned()]).is_ok());
        assert!(validate_attachment_ids(&["att_a".to_owned(), "att_a".to_owned()]).is_err());
        assert!(validate_attachment_ids(&[" ".to_owned()]).is_err());
        assert!(validate_attachment_ids(&["att\0".to_owned()]).is_err());
        assert!(validate_attachment_ids(&["a".repeat(129)]).is_err());
        let too_many: Vec<String> = (0..=super::ATTACHMENTS_MAX_PER_MESSAGE)
            .map(|index| format!("att_{index}"))
            .collect();
        assert!(validate_attachment_ids(&too_many).is_err());
        let allowed: Vec<String> = (0..super::ATTACHMENTS_MAX_PER_MESSAGE)
            .map(|index| format!("att_{index}"))
            .collect();
        assert!(validate_attachment_ids(&allowed).is_ok());
    }

    #[test]
    fn metadata_requires_bound_state_consistency() {
        let record = Attachment {
            id: "att_1".to_owned(),
            session_id: "sess_1".to_owned(),
            message_id: None,
            filename: "notes.txt".to_owned(),
            media_type: "text/plain".to_owned(),
            size: 5,
            sha256: "a".repeat(64),
            created_at: 1,
            state: "pending".to_owned(),
        };
        assert!(super::validate_attachment_record(&record, "sess_1").is_ok());
        assert!(super::validate_attachment_record(&record, "sess_2").is_err());
        let mut wrong_state = record.clone();
        wrong_state.state = "bound".to_owned();
        assert!(super::validate_attachment_record(&wrong_state, "sess_1").is_err());
        let message_attachment = MessageAttachment {
            id: "att_1".to_owned(),
            filename: "notes.txt".to_owned(),
            media_type: "text/plain".to_owned(),
            size: 5,
            sha256: "a".repeat(64),
        };
        assert!(validate_message_attachment(&message_attachment).is_ok());
        let mut bad = message_attachment;
        bad.sha256 = "z".repeat(64);
        assert!(validate_message_attachment(&bad).is_err());
    }
}
