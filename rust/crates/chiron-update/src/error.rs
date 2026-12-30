use std::path::PathBuf;

use serde::{Deserialize, Serialize};

/// UI-facing classification for a failed update operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UpdateErrorKind {
    Network,
    Trust,
    Manifest,
    Signature,
    Unsupported,
    Integrity,
    Delta,
    Apply,
    Io,
    Other,
}

/// Serializable failure record. The desktop UI only needs the kind and a
/// message; the full [`UpdateError`] stays available to library callers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateFailure {
    pub kind: UpdateErrorKind,
    pub message: String,
}

impl UpdateFailure {
    pub fn new(kind: UpdateErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }

    pub fn from_error(error: &UpdateError) -> Self {
        Self {
            kind: error.kind(),
            message: error.to_string(),
        }
    }
}

impl std::fmt::Display for UpdateFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:?}: {}", self.kind, self.message)
    }
}

impl std::error::Error for UpdateFailure {}

impl From<&UpdateError> for UpdateFailure {
    fn from(error: &UpdateError) -> Self {
        Self::from_error(error)
    }
}

#[derive(Debug, thiserror::Error)]
pub enum UpdateError {
    #[error("trust anchor mismatch: embedded certificate is {actual}, expected one of {expected}")]
    TrustAnchorMismatch { expected: String, actual: String },

    #[error("trust error: {0}")]
    Trust(String),

    #[error("invalid manifest: {0}")]
    Manifest(String),

    #[error("invalid signed manifest envelope: {0}")]
    Envelope(String),

    #[error("manifest signature is missing or invalid")]
    Signature,

    #[error("unsupported update channel: {0}")]
    UnsupportedChannel(String),

    #[error("invalid version: {0}")]
    Version(String),

    #[error("update requires a newer updater: required {required}, current {current}")]
    UpdaterTooOld { required: String, current: String },

    #[error("http error: {0}")]
    Http(String),

    #[error("http status {status} for {url}")]
    HttpStatus { status: u16, url: String },

    #[error("server response exceeded the size limit of {limit} bytes")]
    ResponseTooLarge { limit: u64 },

    #[error("downloaded size mismatch for {path}: expected {expected}, got {actual}")]
    SizeMismatch {
        path: PathBuf,
        expected: u64,
        actual: u64,
    },

    #[error("sha-256 mismatch for {path}: expected {expected}, got {actual}")]
    DigestMismatch {
        path: PathBuf,
        expected: String,
        actual: String,
    },

    #[error("unsafe path: {0}")]
    UnsafePath(String),

    #[error("invalid apply plan: {0}")]
    Plan(String),

    #[error("delta error: {0}")]
    Delta(String),

    #[error("archive error: {0}")]
    Archive(String),

    #[error("apply failed: {0}")]
    Apply(String),

    #[error("update is not applicable in the current state: {0}")]
    NotApplicable(String),

    #[error("i/o error: {0}")]
    Io(#[from] std::io::Error),

    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),

    #[error("{0}")]
    Service(#[from] UpdateFailure),
}

impl UpdateError {
    pub fn kind(&self) -> UpdateErrorKind {
        match self {
            Self::TrustAnchorMismatch { .. } | Self::Trust(_) => UpdateErrorKind::Trust,
            Self::Manifest(_) | Self::Envelope(_) | Self::Version(_) => UpdateErrorKind::Manifest,
            Self::Signature => UpdateErrorKind::Signature,
            Self::UnsupportedChannel(_) | Self::UpdaterTooOld { .. } | Self::NotApplicable(_) => {
                UpdateErrorKind::Unsupported
            }
            Self::Http(_) | Self::HttpStatus { .. } | Self::ResponseTooLarge { .. } => {
                UpdateErrorKind::Network
            }
            Self::SizeMismatch { .. }
            | Self::DigestMismatch { .. }
            | Self::UnsafePath(_)
            | Self::Archive(_) => UpdateErrorKind::Integrity,
            Self::Plan(_) | Self::Apply(_) => UpdateErrorKind::Apply,
            Self::Delta(_) => UpdateErrorKind::Delta,
            Self::Io(_) => UpdateErrorKind::Io,
            Self::Json(_) | Self::Service(_) => UpdateErrorKind::Other,
        }
    }
}
