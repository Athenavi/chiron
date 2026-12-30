//! Typed standalone-server configuration.
//!
//! The file is the single authoritative source for the server's deployment settings. Only
//! bootstrap locations (`CHIRON_SERVER_CONFIG_PATH`, and the administrator password reference
//! used by `init-admin`) and secret references (`agent.api_key_env`) come from the environment.
//! Binding, storage, public URL/TLS assumptions and the agent's non-secret parameters live in
//! this file; there is no `CHIRON_GATEWAY_*`-style override layer for the new server.
//!
//! Schema version 1 (JSON, unknown fields rejected):
//!
//! ```json
//! {
//!   "schema_version": 1,
//!   "network": {
//!     "bind": "127.0.0.1:8787",
//!     "allow_non_loopback": false,
//!     "public_url": "https://team.example.test",
//!     "tls_termination": "reverse_proxy"
//!   },
//!   "storage": { "data_dir": "C:\\ProgramData\\ChironServer" },
//!   "agent": {
//!     "base_url": "https://api.openai.com/v1",
//!     "model": "gpt-example",
//!     "api_key_env": "CHIRON_SERVER_OPENAI_API_KEY",
//!     "connect_timeout_secs": 10,
//!     "response_timeout_secs": 120,
//!     "idle_timeout_secs": 60
//!   }
//! }
//! ```
//!
//! `network` and `agent` may be omitted. `storage.data_dir` must be an absolute path; the
//! server creates `<data_dir>/chiron.db`. A non-loopback bind requires
//! `allow_non_loopback=true` plus an `https://` `public_url`; the server **does not terminate
//! TLS itself** and assumes an external reverse proxy. Binding plaintext HTTP directly to a
//! network interface is therefore an operator misconfiguration even when this validation
//! passes; it is supported only behind that assumed TLS terminator.
//!
//! The API key value is never read from this file. `agent.api_key_env` names an environment
//! variable that holds the key at process start; if it is not set the server still starts but
//! turns are disabled and `/v1/meta` reports `turns=false`.

use std::{
    fmt, fs, io,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    path::{Component, Path, PathBuf},
    time::Duration,
};

use chiron_engine::{ApiKey, OpenAiCompatibleConfig, OpenAiCompatibleProvider, ProviderError};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use url::Url;

/// Configuration schema version accepted by this build.
pub const CONFIG_SCHEMA_VERSION: u32 = 1;
/// Bootstrap environment variable naming the JSON configuration file.
pub const CONFIG_PATH_ENV: &str = "CHIRON_SERVER_CONFIG_PATH";
/// Default environment variable holding the one-time administrator password for `init-admin`.
pub const ADMIN_PASSWORD_ENV: &str = "CHIRON_SERVER_ADMIN_PASSWORD";
/// Maximum accepted configuration file size.
pub const MAX_CONFIG_FILE_BYTES: u64 = 64 * 1024;
/// Default loopback listening address for the standalone server.
pub const DEFAULT_BIND: SocketAddr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 8787);

const DEFAULT_AGENT_BASE_URL: &str = "https://api.openai.com/v1";
const DEFAULT_AGENT_CONNECT_TIMEOUT_SECS: u64 = 10;
const DEFAULT_AGENT_RESPONSE_TIMEOUT_SECS: u64 = 120;
const DEFAULT_AGENT_IDLE_TIMEOUT_SECS: u64 = 60;
const MAX_AGENT_TIMEOUT_SECS: u64 = 3600;
const MAX_DATA_DIR_BYTES: usize = 4096;
const MAX_ENV_NAME_BYTES: usize = 128;
const REDACTED: &str = "[REDACTED]";

/// Typed server configuration as stored on disk.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServerConfig {
    /// Must be [`CONFIG_SCHEMA_VERSION`].
    pub schema_version: u32,
    /// Listener and external-TLS assumptions.
    #[serde(default)]
    pub network: NetworkConfig,
    /// Local SQLite directory. PostgreSQL is not implemented in this server slice.
    pub storage: StorageConfig,
    /// Optional OpenAI-compatible provider. The API key itself is never stored here.
    #[serde(default)]
    pub agent: Option<AgentConfig>,
}

/// Network settings. TLS is terminated outside this process.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NetworkConfig {
    /// TCP listen address. Defaults to loopback `127.0.0.1:8787`.
    #[serde(default = "default_bind")]
    pub bind: SocketAddr,
    /// Explicit opt-in required before binding a non-loopback address.
    #[serde(default)]
    pub allow_non_loopback: bool,
    /// Public HTTPS base URL advertised to clients. Required for non-loopback binds.
    #[serde(default)]
    pub public_url: Option<String>,
    /// Which component terminates TLS. This build supports only `reverse_proxy` as an
    /// assumption; it never listens with TLS itself.
    #[serde(default)]
    pub tls_termination: TlsTermination,
}

impl Default for NetworkConfig {
    fn default() -> Self {
        Self {
            bind: DEFAULT_BIND,
            allow_non_loopback: false,
            public_url: None,
            tls_termination: TlsTermination::default(),
        }
    }
}

fn default_bind() -> SocketAddr {
    DEFAULT_BIND
}

/// TLS termination component assumed by the deployment. The first slice has no in-process TLS.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TlsTermination {
    /// An external reverse proxy terminates TLS. This is a deployment requirement, not an
    /// assertion that this process can verify the proxy.
    #[default]
    ReverseProxy,
}

impl TlsTermination {
    /// Stable wire name used in `/v1/meta` and `/v1/client/config`.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ReverseProxy => "reverse_proxy",
        }
    }
}

impl fmt::Display for TlsTermination {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Local storage settings. Only SQLite is implemented in this slice.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StorageConfig {
    /// Absolute data directory. `<data_dir>/chiron.db` holds the runtime SQLite database.
    pub data_dir: PathBuf,
}

/// OpenAI-compatible provider settings. No secret value belongs in this structure.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentConfig {
    /// Provider base URL (HTTP(S), no embedded credentials/query/fragment).
    #[serde(default = "default_agent_base_url")]
    pub base_url: String,
    /// Model name. Required when the `agent` section is present.
    pub model: String,
    /// Environment variable **name** holding the provider API key.
    pub api_key_env: String,
    /// TCP/TLS connect timeout for the provider's own HTTP client.
    #[serde(default = "default_agent_connect_timeout_secs")]
    pub connect_timeout_secs: u64,
    /// Timeout waiting for provider response headers.
    #[serde(default = "default_agent_response_timeout_secs")]
    pub response_timeout_secs: u64,
    /// Maximum idle gap between provider SSE data chunks.
    #[serde(default = "default_agent_idle_timeout_secs")]
    pub idle_timeout_secs: u64,
}

fn default_agent_base_url() -> String {
    DEFAULT_AGENT_BASE_URL.to_owned()
}

fn default_agent_connect_timeout_secs() -> u64 {
    DEFAULT_AGENT_CONNECT_TIMEOUT_SECS
}

fn default_agent_response_timeout_secs() -> u64 {
    DEFAULT_AGENT_RESPONSE_TIMEOUT_SECS
}

fn default_agent_idle_timeout_secs() -> u64 {
    DEFAULT_AGENT_IDLE_TIMEOUT_SECS
}

/// Configuration loading/validation failure. Messages never include secret values.
#[derive(Debug, Error)]
pub enum ServerConfigError {
    /// Failed to read the configuration file.
    #[error("failed to read server config {path}: {source}")]
    Read {
        /// Path that was read.
        path: PathBuf,
        /// Underlying I/O error.
        #[source]
        source: io::Error,
    },
    /// The configured path exists but is not a regular file.
    #[error("server config {path} is not a regular file")]
    NotRegularFile {
        /// Path that was inspected.
        path: PathBuf,
    },
    /// The file exceeded the accepted size limit.
    #[error("server config {path} exceeds {limit} bytes")]
    TooLarge {
        /// Path that was inspected.
        path: PathBuf,
        /// Maximum accepted size.
        limit: u64,
    },
    /// The file was not valid JSON or did not match the typed schema.
    #[error("server config {path} is not valid JSON for the schema: {source}")]
    Json {
        /// Path that was inspected.
        path: PathBuf,
        /// Serde error (no secret values are present in this config).
        #[source]
        source: serde_json::Error,
    },
    /// JSON offered directly (tests/tools) was invalid or did not match the schema.
    #[error("invalid server config JSON: {0}")]
    JsonText(String),
    /// A schema/semantic validation rule failed.
    #[error("invalid server config: {0}")]
    Invalid(String),
}

impl ServerConfig {
    /// Load and validate the configuration file.
    pub fn load(path: &Path) -> Result<Self, ServerConfigError> {
        let metadata = fs::metadata(path).map_err(|source| ServerConfigError::Read {
            path: path.to_path_buf(),
            source,
        })?;
        if !metadata.is_file() {
            return Err(ServerConfigError::NotRegularFile {
                path: path.to_path_buf(),
            });
        }
        if metadata.len() > MAX_CONFIG_FILE_BYTES {
            return Err(ServerConfigError::TooLarge {
                path: path.to_path_buf(),
                limit: MAX_CONFIG_FILE_BYTES,
            });
        }
        let raw = fs::read_to_string(path).map_err(|source| ServerConfigError::Read {
            path: path.to_path_buf(),
            source,
        })?;
        // Windows PowerShell 5.1 and some editors write UTF-8 with a leading BOM. Accept it so a
        // human-edited config does not fail at byte one, while remaining strict about JSON.
        let raw = raw.strip_prefix('\u{feff}').unwrap_or(&raw);
        let config: Self = serde_json::from_str(raw).map_err(|source| ServerConfigError::Json {
            path: path.to_path_buf(),
            source,
        })?;
        config.validate()?;
        Ok(config)
    }

    /// Parse and validate an in-memory JSON document (used by tests and tooling).
    pub fn from_json(raw: &str) -> Result<Self, ServerConfigError> {
        let raw = raw.strip_prefix('\u{feff}').unwrap_or(raw);
        let config: Self = serde_json::from_str(raw)
            .map_err(|error| ServerConfigError::JsonText(error.to_string()))?;
        config.validate()?;
        Ok(config)
    }

    /// Validate schema version and every typed section.
    pub fn validate(&self) -> Result<(), ServerConfigError> {
        if self.schema_version != CONFIG_SCHEMA_VERSION {
            return Err(ServerConfigError::Invalid(format!(
                "unsupported schema_version {}; expected {CONFIG_SCHEMA_VERSION}",
                self.schema_version
            )));
        }
        self.network.validate()?;
        self.storage.validate()?;
        if let Some(agent) = &self.agent {
            agent.validate()?;
        }
        Ok(())
    }
}

impl NetworkConfig {
    fn validate(&self) -> Result<(), ServerConfigError> {
        let loopback = self.bind.ip().to_canonical().is_loopback();
        if !loopback && !self.allow_non_loopback {
            return Err(ServerConfigError::Invalid(format!(
                "network.bind {} is non-loopback; set network.allow_non_loopback=true (and use TLS/reverse proxy)",
                self.bind
            )));
        }
        if !loopback && self.public_url.is_none() {
            return Err(ServerConfigError::Invalid(
                "non-loopback network.bind requires network.public_url with an https:// URL"
                    .to_owned(),
            ));
        }
        if let Some(public_url) = &self.public_url {
            let url = Url::parse(public_url.trim()).map_err(|error| {
                ServerConfigError::Invalid(format!(
                    "network.public_url is not a valid URL: {error}"
                ))
            })?;
            if url.scheme() != "https" {
                return Err(ServerConfigError::Invalid(
                    "network.public_url must use https:// (TLS terminates at the reverse proxy)"
                        .to_owned(),
                ));
            }
            if url.host_str().is_none() {
                return Err(ServerConfigError::Invalid(
                    "network.public_url must contain a host".to_owned(),
                ));
            }
            if !url.username().is_empty() || url.password().is_some() {
                return Err(ServerConfigError::Invalid(
                    "network.public_url must not embed credentials".to_owned(),
                ));
            }
            if url.query().is_some() || url.fragment().is_some() {
                return Err(ServerConfigError::Invalid(
                    "network.public_url must not contain a query or fragment".to_owned(),
                ));
            }
        }
        Ok(())
    }

    /// Whether the configured listener is loopback.
    pub fn is_loopback(&self) -> bool {
        self.bind.ip().to_canonical().is_loopback()
    }
}

impl StorageConfig {
    fn validate(&self) -> Result<(), ServerConfigError> {
        let raw = self.data_dir.as_os_str();
        let len = raw.len();
        if len == 0 || len > MAX_DATA_DIR_BYTES {
            return Err(ServerConfigError::Invalid(format!(
                "storage.data_dir must be 1..={MAX_DATA_DIR_BYTES} bytes"
            )));
        }
        if !self.data_dir.is_absolute() {
            return Err(ServerConfigError::Invalid(
                "storage.data_dir must be an absolute path".to_owned(),
            ));
        }
        if self
            .data_dir
            .components()
            .any(|component| matches!(component, Component::ParentDir))
        {
            return Err(ServerConfigError::Invalid(
                "storage.data_dir must not contain '..'".to_owned(),
            ));
        }
        Ok(())
    }
}

impl AgentConfig {
    fn validate(&self) -> Result<(), ServerConfigError> {
        if self.model.trim().is_empty() {
            return Err(ServerConfigError::Invalid(
                "agent.model must not be blank".to_owned(),
            ));
        }
        if !valid_env_name(&self.api_key_env) {
            return Err(ServerConfigError::Invalid(format!(
                "agent.api_key_env must be a non-empty ASCII environment variable name of at most {MAX_ENV_NAME_BYTES} bytes"
            )));
        }
        for (field, value) in [
            ("connect_timeout_secs", self.connect_timeout_secs),
            ("response_timeout_secs", self.response_timeout_secs),
            ("idle_timeout_secs", self.idle_timeout_secs),
        ] {
            if value == 0 || value > MAX_AGENT_TIMEOUT_SECS {
                return Err(ServerConfigError::Invalid(format!(
                    "agent.{field} must be in 1..={MAX_AGENT_TIMEOUT_SECS}"
                )));
            }
        }
        // Validate URL/provider shape without holding or logging a credential. The real key is
        // only read from the referenced environment variable at process start.
        self.engine_config("validation-only")
            .validate()
            .map_err(|error| {
                ServerConfigError::Invalid(format!(
                    "agent configuration is invalid (check base_url/model/timeouts): {error}"
                ))
            })
    }

    pub(crate) fn engine_config(&self, api_key: &str) -> OpenAiCompatibleConfig {
        OpenAiCompatibleConfig::new(
            self.base_url.trim().to_owned(),
            self.model.trim().to_owned(),
            ApiKey::new(api_key.to_owned()),
        )
        .with_connect_timeout(Duration::from_secs(self.connect_timeout_secs))
        .with_response_timeout(Duration::from_secs(self.response_timeout_secs))
        .with_idle_timeout(Duration::from_secs(self.idle_timeout_secs))
    }
}

pub(crate) fn valid_env_name(raw: &str) -> bool {
    if raw.is_empty() || raw.len() > MAX_ENV_NAME_BYTES {
        return false;
    }
    let mut chars = raw.chars();
    match chars.next() {
        Some(first) if first.is_ascii_alphabetic() || first == '_' => {}
        _ => return false,
    }
    chars.all(|character| character.is_ascii_alphanumeric() || character == '_')
}

/// A resolved, non-serializable provider configuration. The API key is only kept in process
/// memory and is displayed as `[REDACTED]` by `Debug`.
#[derive(Clone)]
pub(crate) struct AgentSettings {
    base_url: String,
    model: String,
    api_key: String,
    connect_timeout_secs: u64,
    response_timeout_secs: u64,
    idle_timeout_secs: u64,
}

impl AgentSettings {
    pub(crate) fn model(&self) -> &str {
        &self.model
    }

    pub(crate) fn base_url(&self) -> &str {
        &self.base_url
    }

    pub(crate) fn api_key_for_redaction(&self) -> &str {
        &self.api_key
    }

    pub(crate) fn build_provider(&self) -> Result<OpenAiCompatibleProvider, ProviderError> {
        OpenAiCompatibleProvider::new(self.engine_config())
    }

    fn engine_config(&self) -> OpenAiCompatibleConfig {
        OpenAiCompatibleConfig::new(
            self.base_url.clone(),
            self.model.clone(),
            ApiKey::new(self.api_key.clone()),
        )
        .with_connect_timeout(Duration::from_secs(self.connect_timeout_secs))
        .with_response_timeout(Duration::from_secs(self.response_timeout_secs))
        .with_idle_timeout(Duration::from_secs(self.idle_timeout_secs))
    }
}

impl fmt::Debug for AgentSettings {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("AgentSettings")
            .field("base_url", &self.base_url)
            .field("model", &self.model)
            .field("api_key", &REDACTED)
            .finish()
    }
}

/// Outcome of resolving the optional startup provider. A missing environment credential is a
/// disabled capability, never a startup failure and never a fallback to some other provider.
#[derive(Debug, Clone)]
pub(crate) enum AgentResolution {
    Disabled(String),
    Enabled(AgentSettings),
}

pub(crate) fn resolve_agent_with_lookup<F>(
    agent: Option<&AgentConfig>,
    lookup: F,
) -> AgentResolution
where
    F: Fn(&str) -> Option<String>,
{
    let Some(agent) = agent else {
        return AgentResolution::Disabled("no [agent] configuration".to_owned());
    };
    let api_key = lookup(&agent.api_key_env)
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty());
    let Some(api_key) = api_key else {
        return AgentResolution::Disabled(format!(
            "agent.api_key_env '{}' is not set; turns disabled",
            agent.api_key_env
        ));
    };
    let settings = AgentSettings {
        base_url: agent.base_url.trim().to_owned(),
        model: agent.model.trim().to_owned(),
        api_key,
        connect_timeout_secs: agent.connect_timeout_secs,
        response_timeout_secs: agent.response_timeout_secs,
        idle_timeout_secs: agent.idle_timeout_secs,
    };
    match settings.engine_config().validate() {
        Ok(()) => AgentResolution::Enabled(settings),
        Err(error) => AgentResolution::Disabled(format!(
            "invalid OpenAI-compatible agent configuration: {error}; turns disabled"
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config_json(extra: serde_json::Value) -> String {
        let data_dir = std::env::temp_dir().join("chiron-server-config-test");
        let mut value = serde_json::json!({
            "schema_version": 1,
            "storage": { "data_dir": data_dir }
        });
        if let Some(extra_object) = extra.as_object() {
            for (key, entry) in extra_object {
                value[key] = entry.clone();
            }
        }
        value.to_string()
    }

    #[test]
    fn minimal_config_applies_safe_defaults() {
        let config =
            ServerConfig::from_json(&config_json(serde_json::json!({}))).expect("minimal config");
        assert_eq!(config.schema_version, 1);
        assert!(config.network.is_loopback());
        assert!(!config.network.allow_non_loopback);
        assert_eq!(config.network.tls_termination, TlsTermination::ReverseProxy);
        assert!(config.agent.is_none());
    }

    #[test]
    fn rejects_unknown_fields_wrong_schema_and_unsafe_paths() {
        let base = || -> serde_json::Value {
            serde_json::from_str(&config_json(serde_json::json!({}))).expect("base config")
        };
        let mut unknown_top = base();
        unknown_top["unknown"] = true.into();
        let mut wrong_schema = base();
        wrong_schema["schema_version"] = 2.into();
        let mut relative = base();
        relative["storage"]["data_dir"] = "relative/path".into();
        let mut parent = base();
        parent["storage"]["data_dir"] = std::env::temp_dir()
            .join("x")
            .join("..")
            .join("y")
            .to_string_lossy()
            .into_owned()
            .into();
        let mut unknown_network = base();
        unknown_network["network"] = serde_json::json!({"unknown": true});
        let mut inline_secret = base();
        inline_secret["agent"] = serde_json::json!({
            "model": "m",
            "api_key_env": "K",
            "api_key": "secret"
        });
        for (label, value) in [
            ("unknown top-level field", unknown_top),
            ("wrong schema version", wrong_schema),
            ("relative data_dir", relative),
            ("data_dir with '..'", parent),
            ("unknown network field", unknown_network),
            ("inline agent secret", inline_secret),
        ] {
            assert!(
                ServerConfig::from_json(&value.to_string()).is_err(),
                "configuration must be rejected: {label}"
            );
        }
    }

    #[test]
    fn load_reads_a_file_and_returns_errors_for_invalid_files() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("server.json");
        fs::write(&path, config_json(serde_json::json!({}))).expect("write valid config");
        let config = ServerConfig::load(&path).expect("valid config file");
        assert_eq!(config.schema_version, 1);

        // A UTF-8 BOM from Windows tooling is accepted.
        let mut bom = vec![0xEF, 0xBB, 0xBF];
        bom.extend_from_slice(config_json(serde_json::json!({})).as_bytes());
        fs::write(&path, bom).expect("write BOM config");
        ServerConfig::load(&path).expect("BOM config");

        let mut invalid: serde_json::Value =
            serde_json::from_str(&config_json(serde_json::json!({}))).expect("base config");
        invalid["schema_version"] = 2.into();
        fs::write(&path, invalid.to_string()).expect("write invalid config");
        assert!(ServerConfig::load(&path).is_err());
    }

    #[test]
    fn non_loopback_bind_requires_explicit_opt_in_https_public_url_and_proxy() {
        let base =
            |network: serde_json::Value| config_json(serde_json::json!({ "network": network }));
        assert!(
            ServerConfig::from_json(&base(serde_json::json!({
                "bind": "0.0.0.0:8787"
            })))
            .is_err()
        );
        assert!(
            ServerConfig::from_json(&base(serde_json::json!({
                "bind": "0.0.0.0:8787",
                "allow_non_loopback": true
            })))
            .is_err()
        );
        assert!(
            ServerConfig::from_json(&base(serde_json::json!({
                "bind": "0.0.0.0:8787",
                "allow_non_loopback": true,
                "public_url": "http://team.example.test"
            })))
            .is_err()
        );
        assert!(
            ServerConfig::from_json(&base(serde_json::json!({
                "bind": "0.0.0.0:8787",
                "allow_non_loopback": true,
                "public_url": "https://team.example.test",
                "tls_termination": "in_process"
            })))
            .is_err()
        );
        let config = ServerConfig::from_json(&base(serde_json::json!({
            "bind": "0.0.0.0:8787",
            "allow_non_loopback": true,
            "public_url": "https://team.example.test"
        })))
        .expect("explicitly exposed behind HTTPS reverse proxy");
        assert!(!config.network.is_loopback());
    }

    #[test]
    fn agent_settings_resolve_only_from_the_referenced_env_name() {
        let raw = config_json(serde_json::json!({
            "agent": {
                "base_url": "https://provider.example.test/v1",
                "model": "test-model",
                "api_key_env": "CHIRON_SERVER_TEST_AGENT_KEY"
            }
        }));
        let config = ServerConfig::from_json(&raw).expect("agent config");
        let disabled = resolve_agent_with_lookup(config.agent.as_ref(), |_| None);
        let reason = match disabled {
            AgentResolution::Disabled(reason) => reason,
            AgentResolution::Enabled(_) => panic!("missing key must disable turns"),
        };
        assert!(reason.contains("CHIRON_SERVER_TEST_AGENT_KEY"));
        let secret = "sk-server-config-test-secret";
        let enabled = resolve_agent_with_lookup(config.agent.as_ref(), |_| Some(secret.to_owned()));
        let AgentResolution::Enabled(settings) = enabled else {
            panic!("present key must enable the configured provider");
        };
        assert_eq!(settings.base_url(), "https://provider.example.test/v1");
        assert_eq!(settings.model(), "test-model");
        assert!(!format!("{settings:?}").contains(secret));
    }

    #[test]
    fn malformed_agent_section_is_rejected_without_a_key() {
        for agent in [
            serde_json::json!({"model": "", "api_key_env": "K"}),
            serde_json::json!({"model": "m", "api_key_env": "not valid!"}),
            serde_json::json!({"model": "m", "api_key_env": "K", "base_url": "ftp://x"}),
            serde_json::json!({"model": "m", "api_key_env": "K", "connect_timeout_secs": 0}),
        ] {
            let raw = config_json(serde_json::json!({ "agent": agent }));
            assert!(ServerConfig::from_json(&raw).is_err(), "agent={raw}");
        }
    }
}
