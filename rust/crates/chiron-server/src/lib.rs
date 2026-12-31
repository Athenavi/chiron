//! Chiron standalone remote server — first implementation slice.
//!
//! This crate is a **real server core**, not a desktop shell: it owns a typed on-disk
//! configuration, a TCP listener, a runtime SQLite store, and the shared `chiron-gateway` router
//! (password auth, sessions, messages, turns/SSE when a provider is configured, admin APIs). It
//! does not open a GPUI window, start an embedded web view, launch a local-service wrapper, or
//! start cua-driver.
//!
//! First-slice truth:
//! - `GET /v1/meta` and authenticated `GET /v1/client/config` are implemented; they report the
//!   device bridge v2 and server-side device management as enabled only because the
//!   Ed25519/ticket/WebSocket lifecycle, list/revoke APIs, and the `fs.list`/`fs.read`/
//!   `cua.list`/`cua.call` operation relays below are real. `features.cua_remote` is true for
//!   that server-side proxy only; local CUA policy stays disabled. PostgreSQL,
//!   team/multi-tenant, Web UI, API-key login, and local-owner passwordless bootstrap remain
//!   false/unimplemented.
//! - Local-owner passwordless bootstrap is **never reachable through the HTTP server**: startup
//!   forces it off, a persisted `local_bootstrap=true` override is neutralized, and an outer
//!   guard rejects credential-less login attempts and admin attempts to enable the setting.
//! - Initial credentials come only from the operator CLI `init-admin`, which reads a one-time
//!   password from a referenced environment variable and stores only its Argon2id hash.
//! - Device bridge v2 implements Ed25519 proof verification with TOFU public-key binding,
//!   one-time short-lived tickets (hash-only in memory), the `chiron-device.v2` WebSocket
//!   hello/ready handshake, heartbeats, read timeouts, single-connection replacement, and
//!   device/token revocation. The four read-only relays dispatch request/response frames over
//!   the authenticated connection with per-connection correlation, deadlines, cancellation,
//!   and fail-on-disconnect semantics; the server never reads local files or launches CUA. The
//!   desktop device client, its root authorization store, and its ConsentGate/cua-driver host
//!   are **not** part of this crate, so remote CUA is not usable end to end until that client
//!   wiring lands.
//! - Storage is SQLite; the PostgreSQL/team backend is not implemented.
//!
//! The configuration file, rather than environment variables, carries listener/storage/agent
//! settings. Only bootstrap locations and credential references use the environment.

pub mod cli;
pub mod config;
mod device;
pub mod device_contract;
mod http;
mod server;

pub use cli::{
    CliError, Command, HELP_TEXT, parse_args, resolve_config_path, resolve_config_path_with,
};
pub use config::{
    ADMIN_PASSWORD_ENV, AgentConfig, CONFIG_PATH_ENV, CONFIG_SCHEMA_VERSION, DEFAULT_BIND,
    NetworkConfig, ServerConfig, ServerConfigError, StorageConfig, TlsTermination,
};
pub use device::{DeviceBridgeOptions, DeviceHubError, DeviceHubKey, DeviceService};
pub use http::FeatureFlags;
pub use server::{
    AdminInitReport, DATABASE_FILE_NAME, SERVER_NAME, SERVER_PROTOCOL_VERSION, Server, ServerError,
    ServerOptions, init_admin_with_password, validate_config_version,
};

/// Initialize process logging. Level is fixed at INFO: this server has no environment-variable
/// log-level knob. The first call wins; later calls are harmless.
pub fn init_tracing() {
    let _ = tracing_subscriber::fmt()
        .with_max_level(tracing_subscriber::filter::LevelFilter::INFO)
        .try_init();
}
