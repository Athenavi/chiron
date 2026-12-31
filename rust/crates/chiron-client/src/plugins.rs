//! Runtime extension inventory DTOs and wire helpers (`GET /v1/plugins`,
//! `PUT /v1/plugins/tools/{name}`).
//!
//! The gateway returns only what its injected runtime actually has: registered tool names and
//! descriptions (never parameter schemas), a credential-free provider description, and booleans
//! for the backing stores that are injected. Each registered tool also carries the current
//! user's persisted enabled/disabled choice; a missing preference row means enabled. The only
//! write operation here is toggling one already-registered tool for the signed-in user.
//! Install/uninstall and OAuth are not implemented. Admin-only MCP server configuration,
//! health and tool discovery live in the dedicated [`crate::mcp_plugins`] DTOs and the
//! `ChironClient::*_mcp_server*` methods (`/v1/plugins/mcp`); they are not part of this
//! inventory response.

use std::collections::HashSet;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use url::Url;

use crate::client::ModelProviderInfo;
use crate::config::ClientConfig;
use crate::error::ClientError;
use crate::protocol::unwrap_envelope;

/// The gateway's read-only runtime extension inventory: the response of `GET /v1/plugins`.
///
/// `agent_configured == false` is an explicit "no agent service / provider injected" state with
/// an empty tool list and no provider description, not an error. A configured gateway always
/// carries a provider description, and a gateway without an agent cannot report tools.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginsInfo {
    /// Whether the gateway has an agent service (provider and tool registry) injected.
    pub agent_configured: bool,
    /// Tools actually registered in the agent's tool registry, in registry (name) order.
    #[serde(default)]
    pub tools: Vec<RuntimeToolInfo>,
    /// Safe provider description; present exactly when [`PluginsInfo::agent_configured`] is true.
    #[serde(default)]
    pub provider: Option<ModelProviderInfo>,
    /// Machine-readable reason when no agent is configured, for example `agent_not_configured`.
    #[serde(default)]
    pub reason: Option<String>,
    /// Whether each runtime backing store is injected. This is presence only, not a health check.
    #[serde(default)]
    pub capabilities: RuntimeCapabilities,
}

/// One registered tool as shown to the UI: name, model-facing description, and enabled state.
///
/// The gateway never sends parameter schemas, approval requirements, or tool implementations,
/// so no secrets, paths, or commands from those sources can reach the UI through this DTO.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RuntimeToolInfo {
    /// Tool name, matching the registered definition.
    pub name: String,
    /// Description the tool exposes to the model.
    #[serde(default)]
    pub description: String,
    /// Whether the signed-in user currently has this tool enabled.
    ///
    /// A missing field (for example from an older gateway that did not persist tool preferences)
    /// defaults to `true`, matching the gateway's default-enabled behavior.
    #[serde(default = "tool_enabled_by_default")]
    pub enabled: bool,
}

fn tool_enabled_by_default() -> bool {
    true
}

/// Availability of the runtime capabilities the gateway reports.
///
/// Each boolean means the backing store/resource is injected into the gateway. A missing field
/// defaults to `false`; these booleans are presence only and do not test a feature.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RuntimeCapabilities {
    /// A deployment workspace is configured.
    #[serde(default)]
    pub workspace: bool,
    /// A skills store is injected.
    #[serde(default)]
    pub skills: bool,
    /// A memory store is injected.
    #[serde(default)]
    pub memory: bool,
    /// A knowledge store is injected.
    #[serde(default)]
    pub knowledge: bool,
    /// A system notifications store is injected.
    #[serde(default)]
    pub notifications: bool,
    /// An Agent Profiles store is injected.
    #[serde(default)]
    pub agents: bool,
    /// A usage store is injected.
    #[serde(default)]
    pub usage: bool,
    /// A tool preference store is injected, so tool enable/disable can be persisted.
    #[serde(default)]
    pub tool_preferences: bool,
}

/// Endpoint URL for the read-only runtime inventory (`GET /v1/plugins`).
pub(crate) fn plugins_endpoint(config: &ClientConfig) -> Url {
    config.endpoint_url(&["v1", "plugins"])
}

/// Endpoint URL for toggling one registered tool (`PUT /v1/plugins/tools/{name}`).
///
/// The tool name is treated as one opaque path segment and percent-encoded.
pub(crate) fn plugin_tool_endpoint(config: &ClientConfig, name: &str) -> Url {
    config.endpoint_url(&["v1", "plugins", "tools", name])
}

/// JSON body of `PUT /v1/plugins/tools/{name}`; the gateway accepts only `{"enabled":bool}`.
pub(crate) fn set_plugin_tool_enabled_body(enabled: bool) -> Result<Vec<u8>, ClientError> {
    #[derive(Serialize)]
    struct SetToolEnabledRequest {
        enabled: bool,
    }
    crate::protocol::serialize_request_body(&SetToolEnabledRequest { enabled })
}

fn invalid_plugins() -> ClientError {
    ClientError::InvalidResponse("plugins response does not match the contract".to_owned())
}

/// Parse the runtime inventory from the gateway envelope or a bare camelCase object.
///
/// Contract checks keep the UI from showing half-true state:
/// - `agentConfigured` must agree with the presence of `provider`;
/// - a gateway without an agent must not report tools;
/// - every tool name must be non-empty and unique;
/// - a configured provider must carry type/protocol and a bare `http(s)://host[:port]` origin
///   (no userinfo, path, query, or fragment);
/// - capabilities are booleans and missing ones default to `false`.
pub(crate) fn parse_plugins_info(value: Value) -> Result<PluginsInfo, ClientError> {
    let payload = unwrap_envelope(value)?;
    let info: PluginsInfo = serde_json::from_value(payload).map_err(|_| invalid_plugins())?;
    match (&info.agent_configured, &info.provider) {
        (true, Some(provider)) => {
            if provider.provider_type.trim().is_empty() || provider.protocol.trim().is_empty() {
                return Err(invalid_plugins());
            }
            if provider
                .endpoint_origin
                .as_deref()
                .is_some_and(|origin| !is_safe_origin(origin))
            {
                return Err(invalid_plugins());
            }
        }
        (true, None) | (false, Some(_)) => return Err(invalid_plugins()),
        (false, None) if !info.tools.is_empty() => return Err(invalid_plugins()),
        (false, None) => {}
    }
    let mut names = HashSet::new();
    for tool in &info.tools {
        if tool.name.trim().is_empty() || !names.insert(tool.name.as_str()) {
            return Err(invalid_plugins());
        }
    }
    Ok(info)
}

/// Whether `value` is exactly an `http(s)://host[:port]` origin.
fn is_safe_origin(value: &str) -> bool {
    let Ok(url) = Url::parse(value) else {
        return false;
    };
    matches!(url.scheme(), "http" | "https") && url.origin().ascii_serialization() == value
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn provider() -> Value {
        json!({
            "providerType": "openai_compatible",
            "protocol": "openai_chat_completions",
            "model": "m",
            "credentialsConfigured": true,
            "endpointOrigin": "http://127.0.0.1:9",
            "probeSupported": true
        })
    }

    #[test]
    fn parses_configured_inventory_and_ignores_unknown_fields() {
        let parsed = parse_plugins_info(json!({
            "success": true,
            "data": {
                "agentConfigured": true,
                "tools": [
                    {"name": "alpha", "description": "a"},
                    {"name": "beta", "description": "b", "enabled": false},
                    {"name": "zeta", "description": "z", "enabled": true, "parameters": {"secret": "x"}}
                ],
                "provider": provider(),
                "reason": null,
                "capabilities": {
                    "workspace": true,
                    "skills": true,
                    "memory": false,
                    "knowledge": true,
                    "notifications": true,
                    "agents": true,
                    "usage": true,
                    "toolPreferences": true,
                    "apiKey": "sk-must-not-be-stored"
                },
                "apiKey": "sk-must-not-be-stored"
            }
        }))
        .expect("configured inventory parses");
        assert!(parsed.agent_configured);
        assert_eq!(parsed.tools.len(), 3);
        assert_eq!(parsed.tools[0].name, "alpha");
        assert!(parsed.tools[0].enabled, "missing enabled defaults to true");
        assert_eq!(parsed.tools[1].name, "beta");
        assert!(!parsed.tools[1].enabled);
        assert_eq!(parsed.tools[2].name, "zeta");
        assert!(parsed.tools[2].enabled);
        assert!(parsed.provider.is_some());
        assert!(parsed.capabilities.workspace);
        assert!(!parsed.capabilities.memory);
        assert!(parsed.capabilities.tool_preferences);
        let encoded = serde_json::to_string(&parsed).expect("serialize");
        assert!(!encoded.contains("parameters"));
        assert!(!encoded.contains("sk-must-not-be-stored"));
    }

    #[test]
    fn missing_capability_fields_default_to_false_and_unconfigured_is_explicit() {
        let parsed = parse_plugins_info(json!({
            "agentConfigured": false,
            "tools": [],
            "provider": null,
            "reason": "agent_not_configured"
        }))
        .expect("bare unconfigured inventory parses");
        assert!(!parsed.agent_configured);
        assert_eq!(parsed.tools.len(), 0);
        assert!(parsed.provider.is_none());
        assert_eq!(parsed.capabilities, RuntimeCapabilities::default());
    }

    #[test]
    fn rejects_inconsistent_and_unsafe_payloads() {
        assert!(parse_plugins_info(json!({})).is_err());
        assert!(parse_plugins_info(json!({"agentConfigured": true, "provider": null})).is_err());
        assert!(
            parse_plugins_info(json!({"agentConfigured": false, "provider": provider()})).is_err()
        );
        assert!(
            parse_plugins_info(json!({
                "agentConfigured": false,
                "provider": null,
                "tools": [{"name": "x", "description": "x"}]
            }))
            .is_err()
        );
        assert!(
            parse_plugins_info(json!({
                "agentConfigured": true,
                "provider": provider(),
                "tools": [{"name": " ", "description": "x"}]
            }))
            .is_err()
        );
        assert!(
            parse_plugins_info(json!({
                "agentConfigured": true,
                "provider": provider(),
                "tools": [
                    {"name": "dup", "description": "a"},
                    {"name": "dup", "description": "b"}
                ]
            }))
            .is_err()
        );
        let mut bad_provider = provider();
        bad_provider["endpointOrigin"] = json!("https://user:secret@example.test/v1?api_key=x");
        assert!(
            parse_plugins_info(json!({
                "agentConfigured": true,
                "provider": bad_provider,
                "tools": []
            }))
            .is_err()
        );
        let mut empty_type = provider();
        empty_type["providerType"] = json!("");
        assert!(
            parse_plugins_info(json!({
                "agentConfigured": true,
                "provider": empty_type,
                "tools": []
            }))
            .is_err()
        );
    }
}
