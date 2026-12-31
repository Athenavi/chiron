//! Desktop device-bridge v2 wiring (P0-3).
//!
//! Remote-mode desktop builds run the [`DeviceBridgeHandle`] on a dedicated background thread:
//! it persists a per-audience Ed25519 device identity in DPAPI, obtains one-time tickets with
//! the session token from the existing DPAPI token slot, answers `fs.list`/`fs.read` against a
//! single canonical workspace root, and forwards CUA requests to a locally owned
//! [`CuaExecutor`] (never to the server). Local mode never constructs this module's runtime.
//!
//! Wire types and the server-side contract live in `chiron-server::device_contract`; the types
//! in [`protocol`] mirror those definitions field for field.

mod client;
mod cua;
#[path = "../cua_consent.rs"]
pub(crate) mod cua_consent;
mod fs;
mod identity;
mod protocol;

#[cfg(test)]
mod test_support;

#[cfg(test)]
pub(crate) use cua::RealCuaOptions;
pub(crate) use cua::{CUA_OPT_IN_ENV, CuaExecutor, RealCuaExecutor, cua_opt_in};

use std::path::{Path, PathBuf};
use std::sync::Arc;
#[cfg(test)]
use std::sync::Mutex;
use std::time::Duration;

use chiron_client::TokenPersistence as _;
use tokio::sync::watch;
use tracing::{error, info};

use crate::token_store::DpapiTokenPersistence;

/// Opaque root id exposed to the server for the single workspace root.
pub(crate) const WORKSPACE_ROOT_ID: &str = "workspace";
/// Explicit opt-in for remote read-only workspace sharing. Sharing is off unless this
/// environment variable is exactly `1`; there is no config-file/server-pushed override.
pub(crate) const DEVICE_FS_OPT_IN_ENV: &str = "CHIRON_DEVICE_FS";

fn fs_opt_in_from(raw: Option<&std::ffi::OsStr>) -> bool {
    raw.and_then(std::ffi::OsStr::to_str).map(str::trim) == Some("1")
}

/// Whether the user explicitly opted in to exposing the local workspace read-only to the
/// remote server (`CHIRON_DEVICE_FS=1`). Default: off.
pub(crate) fn device_fs_opt_in() -> bool {
    fs_opt_in_from(std::env::var_os(DEVICE_FS_OPT_IN_ENV).as_deref())
}

/// Whether the device bridge has anything it may expose at all: the explicit workspace-sharing
/// opt-in (`CHIRON_DEVICE_FS=1`) or a genuinely available production CUA host (which itself
/// requires `CHIRON_CUA=1`, a verified pinned driver package, and a usable local consent UI).
///
/// main.rs should start the bridge only when this is true. A fake/test executor never counts.
pub(crate) fn device_bridge_opted_in(cua: &Arc<dyn CuaExecutor>) -> bool {
    device_fs_opt_in() || cua.production_host()
}

/// Observable lifecycle state of the device bridge (also used for logs and future Settings UI).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum BridgePhase {
    Starting,
    NotSignedIn,
    Connecting,
    Online {
        capabilities: Vec<String>,
    },
    Retrying {
        attempt: u32,
        delay_ms: u64,
    },
    /// Terminal for the current session token: the device was revoked/forbidden.
    Revoked,
    /// Terminal for the current session token: ticket or proof rejected.
    Unauthorized,
    /// Terminal: server/protocol incompatibility.
    Incompatible,
    /// Terminal: a newer connection replaced this one (do not fight over the device slot).
    Replaced,
    /// Terminal: the desktop configuration file changed; restart is required.
    ConfigChanged,
    Failed {
        reason: &'static str,
    },
    Stopped,
}

/// Snapshot of the bridge status. `root` is local-only (startup log/future Settings display) and
/// is never sent to the server. No secret (token, ticket, private key) is ever stored here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BridgeStatus {
    pub(crate) phase: BridgePhase,
    pub(crate) audience: Option<String>,
    pub(crate) device_id: Option<String>,
    pub(crate) key_id: Option<String>,
    pub(crate) root_id: Option<&'static str>,
    pub(crate) root: Option<PathBuf>,
    pub(crate) capabilities: Vec<String>,
    pub(crate) last_error: Option<&'static str>,
}

impl Default for BridgeStatus {
    fn default() -> Self {
        Self {
            phase: BridgePhase::Starting,
            audience: None,
            device_id: None,
            key_id: None,
            root_id: None,
            root: None,
            capabilities: Vec::new(),
            last_error: None,
        }
    }
}

/// Tunables; defaults are the production values from the remote-CUA design (3 s base, 30 s cap,
/// ±20 % jitter, 1 s local token/config poll). Tests shorten these.
#[derive(Debug, Clone)]
pub(crate) struct DeviceBridgeTuning {
    pub(crate) token_poll: Duration,
    pub(crate) base_backoff: Duration,
    pub(crate) max_backoff: Duration,
    pub(crate) jitter_percent: u8,
    pub(crate) ticket_timeout: Duration,
    pub(crate) ws_connect_timeout: Duration,
    pub(crate) ready_timeout: Duration,
}

impl Default for DeviceBridgeTuning {
    fn default() -> Self {
        Self {
            token_poll: Duration::from_secs(1),
            base_backoff: Duration::from_secs(3),
            max_backoff: Duration::from_secs(30),
            jitter_percent: 20,
            ticket_timeout: Duration::from_secs(15),
            ws_connect_timeout: Duration::from_secs(15),
            ready_timeout: Duration::from_secs(10),
        }
    }
}

/// Where the bridge reads the current session token. Production uses the *same*
/// [`DpapiTokenPersistence`] slot (same data directory + raw api_url key) as the HTTP client.
#[derive(Clone)]
pub(crate) enum TokenSource {
    Dpapi {
        data_dir: PathBuf,
        api_url: String,
    },
    #[cfg(test)]
    Memory(Arc<Mutex<Option<String>>>),
}

fn valid_session_token(token: &str) -> bool {
    !token.is_empty()
        && !token
            .chars()
            .any(|ch| ch.is_control() || ch.is_whitespace())
}

impl TokenSource {
    /// `Ok(None)` means "not signed in" and must not trigger any network request.
    fn load(&self) -> Result<Option<String>, &'static str> {
        let token = match self {
            Self::Dpapi { data_dir, api_url } => DpapiTokenPersistence::new(data_dir, api_url)
                .load()
                .map_err(|_| "session_token_unreadable")?,
            #[cfg(test)]
            Self::Memory(shared) => shared
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone(),
        };
        match token {
            Some(token) if valid_session_token(&token) => Ok(Some(token)),
            Some(_) => Err("session_token_invalid"),
            None => Ok(None),
        }
    }
}

/// Configuration for the background bridge. Built by `DeviceBridgeConfig::for_remote` in the
/// remote startup branch; never constructed in local mode.
#[derive(Clone)]
pub(crate) struct DeviceBridgeConfig {
    /// Raw `connection.api_url` (used for the DPAPI token slot key and canonical audience).
    pub(crate) api_url: String,
    /// `connection.allow_insecure`; only permits plaintext `http` (already validated by config).
    pub(crate) allow_insecure: bool,
    pub(crate) data_dir: PathBuf,
    pub(crate) workspace_root: Option<PathBuf>,
    /// Watched for edits after startup; a change stops the bridge until restart.
    pub(crate) config_path: Option<PathBuf>,
    /// Directory containing the desktop executable (bundled cua-driver location).
    ///
    /// Reserved for bridge diagnostics/logging: the CUA executor is constructed from this
    /// root before the bridge starts, so the bridge thread itself does not read it yet.
    #[allow(dead_code)]
    pub(crate) cua_install_root: PathBuf,
    pub(crate) cua: Arc<dyn CuaExecutor>,
    pub(crate) token_source: TokenSource,
    pub(crate) tuning: DeviceBridgeTuning,
    /// Explicit local opt-in (`CHIRON_DEVICE_FS=1`) to expose `fs.list`/`fs.read` for the
    /// configured workspace root. Default `false`: no workspace is opened or advertised.
    pub(crate) allow_fs: bool,
    /// Only tests may set this; production keeps it `false` until a real CUA host, local
    /// consent UI, and driver packaging are wired together. Advertising is additionally
    /// gated on `cua.available()`.
    pub(crate) advertise_cua: bool,
}

impl DeviceBridgeConfig {
    /// Directory containing the desktop executable; the bundled cua-driver (when one exists)
    /// is resolved relative to this install root, never from server input or environment.
    pub(crate) fn executable_install_root(fallback_data_dir: &Path) -> PathBuf {
        std::env::current_exe()
            .ok()
            .and_then(|exe| exe.parent().map(Path::to_path_buf))
            .unwrap_or_else(|| fallback_data_dir.to_path_buf())
    }

    /// Production configuration for the remote-mode branch. Returns `None` when no remote URL
    /// is configured. The CUA executor is constructed once on the caller's thread; `cua.*` is
    /// advertised only when it is a real production host (`production_host()`: explicit
    /// `CHIRON_CUA=1` opt-in, pinned/verified driver package, local consent UI, no unmet
    /// isolation requirement). Test fakes and half-configured hosts are never advertised.
    /// Workspace file sharing is opt-in via `CHIRON_DEVICE_FS=1`.
    pub(crate) fn for_remote(
        settings: &crate::config::DesktopSettings,
        config_path: &Path,
        data_dir: &Path,
        cua: Arc<dyn CuaExecutor>,
    ) -> Option<Self> {
        let api_url = settings.connection.api_url.clone()?;
        let cua_install_root = Self::executable_install_root(data_dir);
        let advertise_cua = cua.production_host();
        Some(Self {
            token_source: TokenSource::Dpapi {
                data_dir: data_dir.to_path_buf(),
                api_url: api_url.clone(),
            },
            api_url,
            allow_insecure: settings.connection.allow_insecure,
            data_dir: data_dir.to_path_buf(),
            workspace_root: settings.workspace_root.clone(),
            config_path: Some(config_path.to_path_buf()),
            cua_install_root,
            cua,
            tuning: DeviceBridgeTuning::default(),
            allow_fs: device_fs_opt_in(),
            advertise_cua,
        })
    }
}

/// Handle to the background bridge thread. Dropping the handle signals shutdown without
/// blocking; call [`DeviceBridgeHandle::shutdown`] to join the thread during application exit.
pub(crate) struct DeviceBridgeHandle {
    shutdown: watch::Sender<bool>,
    status: watch::Sender<BridgeStatus>,
    done: std::sync::mpsc::Receiver<()>,
    join: Option<std::thread::JoinHandle<()>>,
}

impl DeviceBridgeHandle {
    /// Spawn the bridge. This only starts an OS thread; all identity/DPAPI/workspace/network
    /// work happens there and can never block the UI or login flow.
    pub(crate) fn spawn(config: DeviceBridgeConfig) -> std::io::Result<Self> {
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let (status_tx, _status_rx) = watch::channel(BridgeStatus::default());
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let thread_status = status_tx.clone();
        let run_status = status_tx.clone();
        let join = std::thread::Builder::new()
            .name("chiron-device-bridge".to_owned())
            .spawn(move || {
                let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
                    let runtime = match tokio::runtime::Builder::new_multi_thread()
                        .worker_threads(1)
                        .enable_all()
                        .thread_name("chiron-device-io")
                        .build()
                    {
                        Ok(runtime) => runtime,
                        Err(_) => {
                            let mut status = run_status.borrow().clone();
                            status.phase = BridgePhase::Failed {
                                reason: "device_runtime_unavailable",
                            };
                            status.last_error = Some("device_runtime_unavailable");
                            let _ = run_status.send_replace(status);
                            error!("failed to create the device bridge runtime");
                            return;
                        }
                    };
                    runtime.block_on(client::run_loop(config, shutdown_rx, run_status));
                }));
                if outcome.is_err() {
                    let mut status = thread_status.borrow().clone();
                    status.phase = BridgePhase::Failed {
                        reason: "device_bridge_panic",
                    };
                    status.last_error = Some("device_bridge_panic");
                    let _ = thread_status.send_replace(status);
                    error!("device bridge task panicked; device bridge stopped");
                }
                let _ = done_tx.send(());
            })?;
        Ok(Self {
            shutdown: shutdown_tx,
            status: status_tx,
            done: done_rx,
            join: Some(join),
        })
    }

    #[cfg(test)]
    pub(crate) fn status(&self) -> BridgeStatus {
        self.status.borrow().clone()
    }

    pub(crate) fn subscribe(&self) -> watch::Receiver<BridgeStatus> {
        self.status.subscribe()
    }

    /// Ask the bridge to stop and wait up to `timeout` for the thread to finish (closing the
    /// WebSocket, cancelling in-flight work, and stopping the local CUA host). Returns whether
    /// the thread was joined within the timeout.
    pub(crate) fn shutdown(&mut self, timeout: Duration) -> bool {
        let Some(join) = self.join.take() else {
            return true;
        };
        let _ = self.shutdown.send_replace(true);
        let stopped = self.done.recv_timeout(timeout).is_ok();
        if !stopped {
            // The thread may still be finishing; the process exit will reap it. Put the handle
            // back so a later shutdown call can try once more.
            self.join = Some(join);
            return false;
        }
        match join.join() {
            Ok(()) => true,
            Err(_) => {
                error!("device bridge thread panicked during shutdown");
                false
            }
        }
    }
}

impl Drop for DeviceBridgeHandle {
    fn drop(&mut self) {
        if self.join.is_some() {
            let _ = self.shutdown.send_replace(true);
        }
    }
}

/// Log the local CUA availability decision once, before the bridge thread starts. This is a
/// status line only: no server request, no secret.
pub(crate) fn log_cua_availability(cua: &Arc<dyn CuaExecutor>) {
    if cua.available() {
        info!(
            reason = cua.unavailable_reason(),
            "local CUA executor is available for remote requests: standard policy has NO credential isolation and NO offline enforcement; every call needs local foreground consent"
        );
    } else {
        info!(
            reason = cua.unavailable_reason(),
            "local CUA executor is unavailable; cua.list/cua.call will fail closed with cua.unavailable"
        );
    }
}

#[cfg(test)]
#[path = "tests.rs"]
mod tests;
