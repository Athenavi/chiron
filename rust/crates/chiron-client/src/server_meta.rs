//! Standalone-server discovery metadata (`GET /v1/meta`).
//!
//! The endpoint is unauthenticated and is the only way a desktop client can find out
//! whether a remote server speaks the protocol it expects before asking for credentials.
//! Every capability is represented by an explicit boolean so a missing or unknown field
//! can never be mistaken for an implemented feature.

use serde::{Deserialize, Serialize};

/// Stable server name advertised by `/v1/meta`.
pub const SERVER_NAME: &str = "chiron-server";
/// Protocol version understood by this client for remote discovery and configuration.
pub const SERVER_PROTOCOL_VERSION: u32 = 1;

/// `data` payload returned by `GET /v1/meta`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct ServerMeta {
    /// Server implementation name.
    pub server_name: String,
    /// Server build version.
    pub server_version: String,
    /// Server protocol version.
    pub protocol_version: u32,
    /// Contract family name.
    pub contract: String,
    /// Contract family version.
    pub contract_version: u32,
    /// Truthful capability flags for this server build.
    pub features: ServerFeatures,
    /// Authentication requirements.
    pub auth: ServerAuthInfo,
    /// Local-owner bootstrap information.
    pub bootstrap: ServerBootstrapInfo,
}

impl ServerMeta {
    /// Whether this server speaks the discovery protocol this client requires.
    pub fn compatibility_error(&self) -> Option<String> {
        if self.server_name != SERVER_NAME {
            return Some(format!(
                "unexpected server name {:?}; expected {SERVER_NAME:?}",
                self.server_name
            ));
        }
        if self.protocol_version != SERVER_PROTOCOL_VERSION {
            return Some(format!(
                "unsupported server protocol version {}; this client requires {SERVER_PROTOCOL_VERSION}",
                self.protocol_version
            ));
        }
        None
    }

    /// All advertised capabilities and their truthful boolean values, in display order.
    pub fn feature_entries(&self) -> Vec<(&'static str, bool)> {
        self.features.entries()
    }
}

/// Truthful server capability flags.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct ServerFeatures {
    /// Password authentication is mounted.
    pub auth_password: bool,
    /// Session routes are mounted.
    pub sessions: bool,
    /// Message routes are mounted.
    pub messages: bool,
    /// Agent turns are mounted and a runtime provider is available.
    pub turns: bool,
    /// Approval routes are mounted and a runtime provider is available.
    pub approvals: bool,
    /// Server-sent events are mounted.
    pub events_sse: bool,
    /// Authenticated `/v1/client/config` is mounted.
    pub client_config: bool,
    /// Tool management is mounted.
    pub tools: bool,
    /// Workspace APIs are mounted.
    pub workspace_api: bool,
    /// Device bridge v2 is mounted.
    pub device_bridge_v2: bool,
    /// Remote CUA is available.
    pub cua_remote: bool,
    /// Device management routes are mounted.
    pub device_management: bool,
    /// PostgreSQL storage is enabled.
    pub postgres: bool,
    /// Multi-tenant serving is enabled.
    pub multi_tenant: bool,
    /// Team features are enabled.
    pub team: bool,
    /// The server serves the web client.
    pub web_ui: bool,
    /// API-key login is available.
    pub api_key_login: bool,
    /// Passwordless local-owner bootstrap is available.
    pub local_owner_bootstrap: bool,
}

type FeatureReader = fn(&ServerFeatures) -> bool;
const FEATURE_FLAGS: &[(&str, FeatureReader)] = &[
    ("auth_password", |features| features.auth_password),
    ("sessions", |features| features.sessions),
    ("messages", |features| features.messages),
    ("turns", |features| features.turns),
    ("approvals", |features| features.approvals),
    ("events_sse", |features| features.events_sse),
    ("client_config", |features| features.client_config),
    ("tools", |features| features.tools),
    ("workspace_api", |features| features.workspace_api),
    ("device_bridge_v2", |features| features.device_bridge_v2),
    ("cua_remote", |features| features.cua_remote),
    ("device_management", |features| features.device_management),
    ("postgres", |features| features.postgres),
    ("multi_tenant", |features| features.multi_tenant),
    ("team", |features| features.team),
    ("web_ui", |features| features.web_ui),
    ("api_key_login", |features| features.api_key_login),
    ("local_owner_bootstrap", |features| {
        features.local_owner_bootstrap
    }),
];

impl ServerFeatures {
    /// All flags in display order. A flag absent from the response is `false`.
    pub fn entries(&self) -> Vec<(&'static str, bool)> {
        FEATURE_FLAGS
            .iter()
            .map(|(name, read)| (*name, read(self)))
            .collect()
    }

    /// Names of capabilities this server advertises as actually implemented.
    pub fn enabled(&self) -> Vec<&'static str> {
        self.entries()
            .into_iter()
            .filter_map(|(name, enabled)| enabled.then_some(name))
            .collect()
    }

    /// Names of capabilities this server advertises as unavailable.
    pub fn unavailable(&self) -> Vec<&'static str> {
        self.entries()
            .into_iter()
            .filter_map(|(name, enabled)| (!enabled).then_some(name))
            .collect()
    }
}

/// Authentication requirements advertised by the server.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct ServerAuthInfo {
    /// Whether authentication is required (the reference server always requires it).
    pub required: bool,
    /// Accepted login method identifiers.
    pub login_methods: Vec<String>,
    /// Whether passwordless local-owner bootstrap is available.
    pub local_owner_bootstrap: bool,
}

/// Local-owner bootstrap information advertised by the server.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct ServerBootstrapInfo {
    /// Whether passwordless local-owner bootstrap is available.
    pub local_owner_bootstrap: bool,
    /// How the initial administrator is created.
    pub administrator_initialization: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_and_unknown_feature_flags_are_false() {
        let features: ServerFeatures =
            serde_json::from_str(r#"{"auth_password":true,"future_capability":true}"#)
                .expect("partial feature payload");
        assert!(features.auth_password);
        assert!(!features.turns);
        let enabled = features.enabled();
        assert!(enabled.contains(&"auth_password"));
        assert!(!enabled.contains(&"future_capability"));
        assert!(features.unavailable().contains(&"cua_remote"));
    }

    #[test]
    fn metadata_compatibility_requires_name_and_protocol() {
        let mut meta = ServerMeta::default();
        assert!(meta.compatibility_error().is_some());
        meta.server_name = SERVER_NAME.to_owned();
        meta.protocol_version = SERVER_PROTOCOL_VERSION;
        assert_eq!(meta.compatibility_error(), None);
        meta.protocol_version = SERVER_PROTOCOL_VERSION + 1;
        assert!(meta.compatibility_error().is_some());
    }

    #[test]
    fn parses_the_reference_server_wire_shape() {
        let meta: ServerMeta = serde_json::from_str(
            r#"{
                "server_name":"chiron-server",
                "server_version":"2.270101.1",
                "protocol_version":1,
                "contract":"chiron",
                "contract_version":7,
                "features":{"auth_password":true,"turns":false,"cua_remote":false},
                "auth":{"required":true,"login_methods":["password"],"local_owner_bootstrap":false},
                "bootstrap":{"local_owner_bootstrap":false,"administrator_initialization":"operator_cli"}
            }"#,
        )
        .expect("metadata");
        assert_eq!(meta.server_version, "2.270101.1");
        assert_eq!(meta.compatibility_error(), None);
        assert!(meta.features.auth_password);
        assert!(!meta.features.cua_remote);
        assert_eq!(meta.auth.login_methods, vec!["password"]);
        assert_eq!(meta.bootstrap.administrator_initialization, "operator_cli");
    }
}
