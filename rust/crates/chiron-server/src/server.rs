//! Standalone server lifecycle: typed config → listener → SQLite → shared AppState → agent.
//!
//! This entry point never starts a desktop window, an embedded web view, or any local-service
//! wrapper. It reuses the real `chiron-gateway` router (auth, sessions, messages, turns, SSE,
//! admin APIs) on top of a real SQLite store. PostgreSQL and the team backend are not implemented
//! in this slice.

use std::{
    future::Future,
    io,
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::Arc,
};

use chiron_contract::ContractBundle;
use chiron_gateway::{
    AgentService, AppState, Config as GatewayConfig, SqliteAuthStore,
    auth::{AuthStore, NewUser, PasswordPolicyIssue, validate_new_password},
    config::{DEFAULT_TENANT_ID, ROLE_ADMIN, ROLE_OWNER},
    settings::{RuntimeSettingsLoadError, SETTINGS_DB_PREFIX, SETTINGS_SCHEMA_VERSION},
};
use chiron_store::{NewAuditEvent, SqliteStore, StoreError};
use serde_json::{Value, json};
use thiserror::Error;
use tokio::net::TcpListener;
use tracing::{info, warn};

use crate::config::{
    AgentResolution, CONFIG_SCHEMA_VERSION, ServerConfig, ServerConfigError,
    resolve_agent_with_lookup,
};
use crate::device::{DeviceBridgeOptions, DeviceService, canonical_audience};
use crate::http::{self, ServerInfo, ServerState};

/// SQLite file name inside the configured data directory.
pub const DATABASE_FILE_NAME: &str = "chiron.db";
/// Stable name returned in `/v1/meta`.
pub const SERVER_NAME: &str = "chiron-server";
/// Version of the new server-only remote contract (`/v1/meta`, `/v1/client/config`, and the
/// device-bridge lifecycle plus operation relays). Independent from the embedded
/// contract-family version.
pub const SERVER_PROTOCOL_VERSION: u32 = 1;

/// Standalone-server startup/run failure.
#[derive(Debug, Error)]
pub enum ServerError {
    /// Typed configuration was invalid.
    #[error(transparent)]
    Config(#[from] ServerConfigError),
    /// Runtime options (for example device-bridge timings) were outside their safe bounds.
    #[error("invalid server options: {0}")]
    Options(&'static str),
    /// Embedded contract bundle failed to load or validate.
    #[error("contract validation failed: {0}")]
    Contract(String),
    /// Listener bind failed.
    #[error("failed to bind {addr}: {source}")]
    Bind {
        /// Requested address.
        addr: SocketAddr,
        /// Underlying I/O error.
        #[source]
        source: io::Error,
    },
    /// Listener address lookup failed.
    #[error("failed to read listener address: {0}")]
    LocalAddr(#[source] io::Error),
    /// SQLite open failed.
    #[error("failed to open SQLite database {path}: {source}")]
    Database {
        /// Database path.
        path: PathBuf,
        /// Underlying store error.
        #[source]
        source: StoreError,
    },
    /// SQLite migration failed.
    #[error("failed to migrate SQLite database {path}: {source}")]
    Migrate {
        /// Database path.
        path: PathBuf,
        /// Underlying store error.
        #[source]
        source: StoreError,
    },
    /// Persisted runtime settings were corrupt or unknown; fail startup rather than falling back.
    #[error("invalid persisted runtime settings: {0}")]
    RuntimeSettings(#[from] RuntimeSettingsLoadError),
    /// SQLite operation failed.
    #[error("database operation failed: {0}")]
    Store(#[from] StoreError),
    /// The administrator could not be created.
    #[error("failed to initialize administrator: {0}")]
    AdminInit(String),
    /// Administrator input was empty or malformed.
    #[error("invalid administrator input: {0}")]
    AdminInput(&'static str),
    /// Administrator password failed the shared policy.
    #[error("administrator password policy: {0}")]
    AdminPassword(&'static str),
    /// The requested administrator identity already exists.
    #[error("administrator identity already exists: {0}")]
    AdminExists(String),
    /// HTTP serving failed.
    #[error("server failed: {source}")]
    Serve {
        /// Underlying I/O error.
        #[source]
        source: io::Error,
    },
}

/// Optional runtime tuning for advanced embedders and tests.
///
/// Production callers should use [`ServerOptions::default()`]. Every field is validated at
/// startup against hard safety bounds; there is no environment-variable override.
#[derive(Debug, Clone, Default)]
pub struct ServerOptions {
    /// Device-bridge ticket lifetime, proof clock window, heartbeat, read timeout, ready
    /// timeout, and per-operation deadlines. Defaults match the production design
    /// (60 s / 300 s / 30 s / 90 s / 10 s; operations 15 s / 15 s / 10 s / 60 s).
    pub device_bridge: DeviceBridgeOptions,
}

/// Result of creating the initial administrator. Never contains a password.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdminInitReport {
    /// SQLite database that received the account.
    pub database_path: PathBuf,
    /// New user id.
    pub user_id: String,
    /// Normalized login email.
    pub email: String,
    /// Role assigned (`admin`).
    pub role: String,
}

/// Bound standalone server, not yet accepting requests. Call [`Server::serve`] to run it.
pub struct Server {
    listener: TcpListener,
    state: ServerState,
    local_addr: SocketAddr,
    database_path: PathBuf,
}

impl Server {
    /// Bind the listener, open/migrate SQLite, construct the shared [`AppState`], optionally
    /// initialize the configured provider, and prepare the full router.
    ///
    /// Ordering is security-relevant: config/contract validation happens before binding; the
    /// listener binds before the database is created; local-owner bootstrap is disabled in the
    /// gateway config, any persisted override that would enable it is neutralized, and the
    /// router's outer guard independently rejects credential-less login attempts.
    pub async fn bind(config: ServerConfig) -> Result<Self, ServerError> {
        Self::bind_with_options(config, ServerOptions::default()).await
    }

    /// Like [`Server::bind`], with explicit runtime options. Options are validated before the
    /// listener is bound; invalid options never start a server.
    pub async fn bind_with_options(
        config: ServerConfig,
        options: ServerOptions,
    ) -> Result<Self, ServerError> {
        config.validate()?;
        options
            .device_bridge
            .validate()
            .map_err(ServerError::Options)?;

        let bundle = ContractBundle::load().map_err(ServerError::Contract)?;
        bundle.validate().map_err(ServerError::Contract)?;

        let listener = TcpListener::bind(config.network.bind)
            .await
            .map_err(|source| ServerError::Bind {
                addr: config.network.bind,
                source,
            })?;
        let local_addr = listener.local_addr().map_err(ServerError::LocalAddr)?;
        if !local_addr.ip().to_canonical().is_loopback() {
            warn!(
                %local_addr,
                public_url = ?config.network.public_url,
                tls_termination = %config.network.tls_termination,
                "binding a non-loopback plaintext listener; TLS must be terminated by the configured reverse proxy and this port must not be exposed directly"
            );
        }

        let database_path = config.storage.data_dir.join(DATABASE_FILE_NAME);
        let store = Arc::new(SqliteStore::open(&database_path).map_err(|source| {
            ServerError::Database {
                path: database_path.clone(),
                source,
            }
        })?);
        let schema_version = store.migrate().map_err(|source| ServerError::Migrate {
            path: database_path.clone(),
            source,
        })?;
        let contract_version = bundle.sse_families.version;
        let contract = bundle.sse_families.contract.clone();

        // Defense in depth: a database written by an older/incorrect deployment or by an operator
        // editing the settings table must not silently re-enable the passwordless local owner.
        force_local_bootstrap_disabled(&store)?;

        let admin_exists = store_has_admin(&store);
        if !admin_exists {
            warn!(
                "no administrator account exists; run `chiron-server init-admin --config <FILE> --email <EMAIL> --password-env <ENV>` before clients can log in"
            );
        }

        let gateway_config = GatewayConfig {
            bind_addr: local_addr,
            local_bootstrap: false,
            ..GatewayConfig::default()
        };
        let state = AppState::with_sqlite_store_checked(gateway_config, Arc::clone(&store))
            .map_err(ServerError::RuntimeSettings)?;

        let agent_resolution =
            resolve_agent_with_lookup(config.agent.as_ref(), |key| std::env::var(key).ok());
        let agent = build_agent_service(&agent_resolution);
        let state = state.with_agent(agent);

        // The proof audience is the canonical API base URL: the configured public URL when
        // present, otherwise the actual loopback listener address (http://127.0.0.1:<port>).
        let raw_audience = config
            .network
            .public_url
            .clone()
            .unwrap_or_else(|| format!("http://{local_addr}"));
        let audience = canonical_audience(&raw_audience).ok_or(ServerError::Options(
            "the server audience (network.public_url or loopback listener) is not a canonical http(s) base URL",
        ))?;
        let info = ServerInfo {
            contract,
            contract_version,
            protocol_version: SERVER_PROTOCOL_VERSION,
            tls_termination: config.network.tls_termination,
            public_url: config.network.public_url.clone(),
            audience,
        };
        let device_service = Arc::new(DeviceService::new(options.device_bridge));
        let server_state = ServerState {
            app: state,
            info: Arc::new(info),
            store,
            devices: device_service,
        };

        info!(
            %local_addr,
            loopback = local_addr.ip().to_canonical().is_loopback(),
            database = %database_path.display(),
            schema_version,
            contract_version,
            agent_fallback_configured = matches!(agent_resolution, AgentResolution::Enabled(_)),
            admin_bootstrap_required = !admin_exists,
            "chiron-server prepared"
        );

        Ok(Self {
            listener,
            state: server_state,
            local_addr,
            database_path,
        })
    }

    /// Actual bound address (useful when configured with port 0 in tests).
    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    /// SQLite database path in use.
    pub fn database_path(&self) -> &Path {
        &self.database_path
    }

    /// Run until `shutdown` resolves, then gracefully stop accepting connections.
    pub async fn serve<F>(self, shutdown: F) -> Result<(), ServerError>
    where
        F: Future<Output = ()> + Send + 'static,
    {
        let Self {
            listener,
            state,
            local_addr,
            ..
        } = self;
        info!(%local_addr, "chiron-server listening");
        let app = http::router(state);
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .with_graceful_shutdown(shutdown)
        .await
        .map_err(|source| ServerError::Serve { source })?;
        info!(%local_addr, "chiron-server stopped");
        Ok(())
    }
}

fn build_agent_service(resolution: &AgentResolution) -> AgentService {
    match resolution {
        AgentResolution::Disabled(reason) => {
            info!(
                reason = %reason,
                "agent fallback provider is not configured; turns require a database provider"
            );
            AgentService::new_unconfigured()
        }
        AgentResolution::Enabled(settings) => match settings.build_provider() {
            Ok(provider) => {
                info!(
                    model = %settings.model(),
                    base_url = %settings.base_url(),
                    "configured OpenAI-compatible agent fallback provider enabled"
                );
                AgentService::new(Arc::new(provider))
                    .with_model(settings.model().to_owned())
                    .with_redacted_secret(settings.api_key_for_redaction())
            }
            Err(error) => {
                warn!(
                    %error,
                    "configured agent provider failed to initialize; turns are disabled until a provider is available"
                );
                AgentService::new_unconfigured()
            }
        },
    }
}

fn store_has_admin(store: &SqliteStore) -> bool {
    match store.list_users(-1, 0) {
        Ok(users) => users
            .iter()
            .any(|user| user.role == ROLE_ADMIN || user.role == ROLE_OWNER),
        Err(error) => {
            warn!(%error, "failed to check for an existing administrator");
            false
        }
    }
}

/// Neutralize a persisted `local_bootstrap=true` runtime setting before the gateway loads it.
///
/// The outer HTTP guard remains the primary enforcement; this repair makes the persisted state
/// and the admin view agree with the server's invariant and also covers a process started after
/// manual database edits. A corrupt envelope is left untouched so the checked runtime-settings
/// loader fails closed instead of hiding corruption.
fn force_local_bootstrap_disabled(store: &SqliteStore) -> Result<(), ServerError> {
    let key = format!("{SETTINGS_DB_PREFIX}local_bootstrap");
    let Some(setting) = store.get_setting(&key)? else {
        return Ok(());
    };
    let Some(envelope) = setting.value.as_object() else {
        return Ok(());
    };
    let schema_ok = envelope.get("schemaVersion").and_then(Value::as_u64)
        == Some(u64::from(SETTINGS_SCHEMA_VERSION));
    let value_true = envelope.get("value").and_then(Value::as_bool) == Some(true);
    if !schema_ok || !value_true {
        return Ok(());
    }
    let Some(revision) = envelope.get("revision").and_then(Value::as_u64) else {
        return Ok(());
    };
    let Some(next_revision) = revision.checked_add(1).filter(|revision| *revision != 0) else {
        return Ok(());
    };
    store.set_setting(
        &key,
        json!({
            "schemaVersion": SETTINGS_SCHEMA_VERSION,
            "revision": next_revision,
            "value": false,
        }),
    )?;
    warn!(
        previous_revision = revision,
        revision = next_revision,
        "disabled a persisted local_bootstrap=true setting on chiron-server startup"
    );
    Ok(())
}

/// Create the initial administrator account directly in SQLite, without a default password and
/// without creating a passwordless local owner. Intended for the operator-only `init-admin`
/// command (the caller obtains the password from the referenced environment variable).
///
/// The new account receives role `admin`; it is not a platform `owner`. No team/RBAC platform
/// owner gate exists yet in this backend. The password is validated with the shared policy and
/// only its Argon2id hash is stored. This function never writes the password to disk or logs.
pub fn init_admin_with_password(
    config: &ServerConfig,
    email: &str,
    username: &str,
    name: &str,
    password: &str,
) -> Result<AdminInitReport, ServerError> {
    config.validate()?;
    let email = email.trim();
    if email.is_empty() || email.len() > 254 || email.chars().any(char::is_whitespace) {
        return Err(ServerError::AdminInput(
            "email must be a non-empty login identifier without whitespace",
        ));
    }
    let username = username.trim();
    if username.len() > 128 || username.chars().any(char::is_whitespace) {
        return Err(ServerError::AdminInput(
            "username must have no whitespace and be at most 128 characters",
        ));
    }
    validate_new_password(password)
        .map_err(|issue| ServerError::AdminPassword(password_policy_message(issue)))?;

    let database_path = config.storage.data_dir.join(DATABASE_FILE_NAME);
    let store =
        Arc::new(
            SqliteStore::open(&database_path).map_err(|source| ServerError::Database {
                path: database_path.clone(),
                source,
            })?,
        );
    store.migrate().map_err(|source| ServerError::Migrate {
        path: database_path.clone(),
        source,
    })?;

    let auth = SqliteAuthStore::new(Arc::clone(&store));
    if auth.find_by_identifier(email).is_some()
        || (!username.is_empty() && auth.find_by_identifier(username).is_some())
    {
        return Err(ServerError::AdminExists(email.to_owned()));
    }

    let mut new_user = NewUser::with_password(email, password);
    new_user.username = username.to_owned();
    new_user.name = name.trim().to_owned();
    new_user.role = ROLE_ADMIN.to_owned();
    let user = auth.create_user(new_user).ok_or_else(|| {
        ServerError::AdminInit(
            "the account could not be created (the identity may already exist or password hashing failed)"
                .to_owned(),
        )
    })?;
    store.append_audit_event(NewAuditEvent::new(
        DEFAULT_TENANT_ID,
        "operator_cli",
        "server.admin.bootstrap",
        "user",
        user.id.clone(),
        json!({ "email": user.email, "role": user.role }),
    ))?;

    Ok(AdminInitReport {
        database_path,
        user_id: user.id,
        email: user.email,
        role: user.role,
    })
}

fn password_policy_message(issue: PasswordPolicyIssue) -> &'static str {
    match issue {
        PasswordPolicyIssue::TooShort => "password must be at least 8 bytes",
        PasswordPolicyIssue::TooLong => "password must be at most 128 bytes",
        PasswordPolicyIssue::MissingUppercase => "password must contain an uppercase letter",
        PasswordPolicyIssue::MissingLowercase => "password must contain a lowercase letter",
        PasswordPolicyIssue::MissingDigit => "password must contain a digit",
        PasswordPolicyIssue::MissingSpecial => "password must contain a special character",
    }
}

/// Ensure the typed config's schema version is the only one this build accepts. Kept here for
/// callers that construct a config in memory rather than via `load`/`from_json`.
pub fn validate_config_version(schema_version: u32) -> Result<(), ServerError> {
    if schema_version == CONFIG_SCHEMA_VERSION {
        Ok(())
    } else {
        Err(ServerError::Config(ServerConfigError::Invalid(format!(
            "unsupported schema_version {schema_version}"
        ))))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn password_policy_messages_are_stable() {
        assert_eq!(
            password_policy_message(PasswordPolicyIssue::TooShort),
            "password must be at least 8 bytes"
        );
        assert_eq!(
            password_policy_message(PasswordPolicyIssue::MissingUppercase),
            "password must contain an uppercase letter"
        );
    }

    #[test]
    fn schema_version_helper_matches_config_constant() {
        assert!(validate_config_version(CONFIG_SCHEMA_VERSION).is_ok());
        assert!(validate_config_version(CONFIG_SCHEMA_VERSION + 1).is_err());
    }

    #[tokio::test]
    async fn configured_agent_builds_without_network_and_redacts_its_secret() {
        let data_dir = std::env::temp_dir().join("chiron-server-agent-build-test");
        let raw = json!({
            "schema_version": CONFIG_SCHEMA_VERSION,
            "storage": { "data_dir": data_dir },
            "agent": {
                "base_url": "https://provider.example.test/v1",
                "model": "test-model",
                "api_key_env": "CHIRON_SERVER_TEST_AGENT_KEY"
            }
        })
        .to_string();
        let config = ServerConfig::from_json(&raw).expect("agent config");
        let secret = "sk-agent-build-test-secret";
        let resolution =
            resolve_agent_with_lookup(config.agent.as_ref(), |_| Some(secret.to_owned()));
        let service = build_agent_service(&resolution);
        assert!(service.has_fallback_provider());
        assert!(!format!("{service:?}").contains(secret));
    }
}
