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
//! - [`apply`]: offline, backup-first file replacement with rollback.
//! - [`generate`]: unsigned manifest payload generation for the release job.
//!
//! The first slice implements full-payload download/verification and the
//! offline applier. Delta assets are represented in the manifest schema, but
//! patch generation/application is stored as a later slice; no placeholder
//! binary patch is accepted as a delta.

pub mod apply;
pub mod authenticode;
pub mod client;
pub mod error;
pub mod generate;
pub mod hash;
pub mod manifest;
pub mod trust;
pub mod version;

pub use client::{
    CheckOutcome, PRODUCTION_CHANNEL, PRODUCTION_DOWNLOAD_BASE, PRODUCTION_MANIFEST_URL,
    ReleaseSource, UpdateClient, UpdateInfo,
};
pub use error::UpdateError;
pub use manifest::{
    AssetRef, DeltaRef, FileEntry, Manifest, VerifiedManifest, verify_manifest_envelope,
};
pub use trust::TrustAnchor;
pub use version::{WINDOWS_FILE_VERSION_SCHEME, windows_file_version, windows_file_version_text};
