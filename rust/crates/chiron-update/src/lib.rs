//! Production update-chain foundations for Chiron Windows desktop.
//!
//! This crate is intentionally independent from the GPUI desktop binary so the
//! same manifest/signature/version rules can be tested without starting a
//! window and reused by the small offline applier:
//!
//! - [`trust`]: the compile-time pinned project certificate (SHA-256) and
//!   RSA-3072 signature verification.
//! - [`manifest`]: the signed update manifest envelope and strict validation.
//! - [`client`]: startup update check and streaming download + SHA-256 check.
//! - [`delta`]: deterministic content-defined `chrdelta-v1` patches.
//! - [`apply`]: offline, backup-first file replacement with rollback.
//! - [`generate`]: unsigned manifest payload generation for the release job.
//! - [`archive`]: strict extraction of the full payload zip into staging.
//! - [`service`]: check/prepare orchestration and UI-facing state model.
//!
//! Delta assets are generated and verified by this crate; they are still
//! signed only through the release manifest. The desktop UI/startup wiring and
//! post-start health rollback are outside this crate.

pub mod apply;
pub mod archive;
pub mod authenticode;
pub mod client;
pub mod delta;
pub mod error;
pub mod generate;
pub mod hash;
pub mod manifest;
pub mod service;
pub mod trust;
pub mod version;

pub use client::{
    CheckOutcome, PRODUCTION_CHANNEL, PRODUCTION_DOWNLOAD_BASE, PRODUCTION_MANIFEST_URL,
    ReleaseSource, UpdateClient, UpdateInfo,
};
pub use error::{UpdateError, UpdateErrorKind, UpdateFailure};
pub use manifest::{
    AssetRef, DeltaRef, FileEntry, Manifest, VerifiedManifest, verify_manifest_envelope,
};
pub use service::{
    AvailableUpdate, CheckResult, PlanOptions, PrepareProgress, PrepareRequest, PrepareStage,
    PreparedUpdate, UpdateMethod, UpdateMethodKind, UpdateService, UpdateState,
};
pub use trust::TrustAnchor;
pub use version::{WINDOWS_FILE_VERSION_SCHEME, windows_file_version, windows_file_version_text};
