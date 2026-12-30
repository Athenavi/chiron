use std::path::PathBuf;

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

    #[error("apply failed: {0}")]
    Apply(String),

    #[error("update is not applicable in the current state: {0}")]
    NotApplicable(String),

    #[error("i/o error: {0}")]
    Io(#[from] std::io::Error),

    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),
}
