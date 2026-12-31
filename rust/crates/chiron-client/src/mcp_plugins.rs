//! MCP server plugin configuration DTOs and wire helpers.
//!
//! These types mirror the gateway's admin-only MCP plugin routes (`/v1/plugins/mcp`):
//! list/create/read/update/delete one server configuration plus the real `status`, `health`
//! and `tools` observation endpoints. Configurations carry **environment variable names only**
//! (`env`, displayed as "envRefs" in the UI); the gateway never returns variable values and
//! resolves them from its own process environment only when a turn starts.
//!
//! The gateway requires an interactive session with `admin:write`; API keys are always 403.
//! `approvalPolicy` is normalized to `require_for_all`: the legacy
//! `allow_annotated_read_only` value is still accepted on the wire (it is what older clients
//! and historical database rows contain), but it is never honored as an exemption and is
//! represented here as [`McpApprovalPolicy::RequireForAll`].
//!
//! Responses are parsed strictly: unknown fields, missing required fields, blank ids, invalid
//! env/tool names, duplicate server ids and inconsistent tool capability ids are rejected as
//! [`ClientError::InvalidResponse`] instead of producing half-true UI state. Unknown engine
//! phase strings are not a schema error; they are surfaced as [`McpServerPhase::Unknown`] so
//! the UI can display the real value without guessing it is healthy.

use std::collections::HashSet;
use std::fmt;

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::Value;
use url::Url;

use crate::config::ClientConfig;
use crate::error::ClientError;
use crate::protocol::{serialize_request_body, unwrap_envelope};

/// Collection path of MCP server configurations (`GET` / `POST`).
pub const MCP_PLUGINS_PATH: &str = "/v1/plugins/mcp";
/// The only effective approval policy: every MCP tool call requires approval.
pub const MCP_APPROVAL_REQUIRE_FOR_ALL: &str = "require_for_all";
/// Legacy approval policy value accepted on input but normalized to `require_for_all`.
pub const MCP_APPROVAL_LEGACY_ALLOW_ANNOTATED_READ_ONLY: &str = "allow_annotated_read_only";
/// Maximum server id length (characters), matching the gateway store.
pub const MCP_SERVER_ID_MAX_CHARS: usize = 32;
/// Maximum `program` length (characters), matching the gateway store.
pub const MCP_PROGRAM_MAX_CHARS: usize = 4096;
/// Maximum tool name length, matching the gateway store.
pub const MCP_TOOL_NAME_MAX_CHARS: usize = 128;
/// Maximum environment variable name length, matching the gateway store.
pub const MCP_ENV_NAME_MAX_CHARS: usize = 128;

/// Approval policy of an MCP server configuration.
///
/// Only [`McpApprovalPolicy::RequireForAll`] exists: the gateway normalizes the historical
/// `allow_annotated_read_only` value on write and treats historical rows as
/// `require_for_all`, so every MCP call requires explicit approval.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
pub enum McpApprovalPolicy {
    /// Every MCP tool call requires approval, regardless of server annotations.
    #[serde(rename = "require_for_all")]
    RequireForAll,
}

impl McpApprovalPolicy {
    /// Every policy the client can represent (a single effective value).
    pub const ALL: [Self; 1] = [Self::RequireForAll];
    /// Wire value, always `require_for_all`.
    pub const fn as_str(self) -> &'static str {
        MCP_APPROVAL_REQUIRE_FOR_ALL
    }
}

impl Default for McpApprovalPolicy {
    fn default() -> Self {
        Self::RequireForAll
    }
}

impl fmt::Display for McpApprovalPolicy {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for McpApprovalPolicy {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let raw = String::deserialize(deserializer)?;
        match raw.as_str() {
            MCP_APPROVAL_REQUIRE_FOR_ALL | MCP_APPROVAL_LEGACY_ALLOW_ANNOTATED_READ_ONLY => {
                Ok(Self::RequireForAll)
            }
            _ => Err(serde::de::Error::custom(
                "approvalPolicy must be require_for_all or allow_annotated_read_only",
            )),
        }
    }
}

/// Real lifecycle phase reported by the engine for one MCP server.
///
/// The gateway currently emits `disabled`, `idle`, `running`, `unavailable`, `stopped` and
/// `shutdown`. A phase string this client does not know is kept verbatim as
/// [`McpServerPhase::Unknown`] so it is never mistaken for a healthy state.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum McpServerPhase {
    /// The server configuration is disabled; nothing is started.
    Disabled,
    /// Enabled and not currently connected (the gateway's `status` route is a snapshot only).
    Idle,
    /// A discovery/call session is currently running.
    Running,
    /// The server could not start or discovery failed; see the status `error`.
    Unavailable,
    /// The server session stopped.
    Stopped,
    /// The server session was shut down.
    Shutdown,
    /// A phase string not known to this client version.
    Unknown(String),
}

impl McpServerPhase {
    /// Parse a gateway phase string, preserving unknown values.
    pub fn parse(raw: &str) -> Self {
        match raw {
            "disabled" => Self::Disabled,
            "idle" => Self::Idle,
            "running" => Self::Running,
            "unavailable" => Self::Unavailable,
            "stopped" => Self::Stopped,
            "shutdown" => Self::Shutdown,
            other => Self::Unknown(other.to_owned()),
        }
    }

    /// Wire string of this phase.
    pub fn as_str(&self) -> &str {
        match self {
            Self::Disabled => "disabled",
            Self::Idle => "idle",
            Self::Running => "running",
            Self::Unavailable => "unavailable",
            Self::Stopped => "stopped",
            Self::Shutdown => "shutdown",
            Self::Unknown(raw) => raw.as_str(),
        }
    }

    /// Whether the server is currently reported as unavailable.
    pub fn is_unavailable(&self) -> bool {
        matches!(self, Self::Unavailable)
    }
}

impl fmt::Display for McpServerPhase {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl Serialize for McpServerPhase {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for McpServerPhase {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let raw = String::deserialize(deserializer)?;
        if raw.is_empty() {
            return Err(serde::de::Error::custom("phase must not be empty"));
        }
        Ok(Self::parse(&raw))
    }
}

/// One MCP server configuration as returned by the gateway.
///
/// `env` holds environment variable **names** (never values). `created_at` and `updated_at`
/// are Unix milliseconds. `approval_policy` always reads back as `require_for_all`, even when
/// a historical row still stores the legacy value.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct McpServer {
    /// Server id, `[a-z0-9][a-z0-9_-]{0,31}`.
    pub id: String,
    /// Absolute path of the executable to launch.
    pub program: String,
    /// Program arguments, passed verbatim.
    pub args: Vec<String>,
    /// Environment variable names to inject from the gateway process (never values).
    pub env: Vec<String>,
    /// Whether the server is enabled for turns and management queries.
    pub enabled: bool,
    /// Explicit tool allowlist (empty means all discovered tools).
    pub enabled_tools: Vec<String>,
    /// Tool denylist; user tool preferences add to this set per turn.
    pub disabled_tools: Vec<String>,
    /// Effective approval policy, always `require_for_all`.
    pub approval_policy: McpApprovalPolicy,
    /// `initialize` / `tools/list` timeout in milliseconds.
    pub request_timeout_ms: u64,
    /// `tools/call` timeout in milliseconds.
    pub call_timeout_ms: u64,
    /// Shutdown grace period in milliseconds.
    pub shutdown_timeout_ms: u64,
    /// Maximum size of one stdout frame in bytes.
    pub max_frame_bytes: u64,
    /// Maximum cumulative stdout bytes in bytes.
    pub max_total_output_bytes: u64,
    /// Maximum concurrent in-flight requests.
    pub max_in_flight: u64,
    /// Maximum `tools/list` pages.
    pub max_tools_list_pages: u64,
    /// Maximum accepted tools.
    pub max_tools: u64,
    /// Maximum result characters returned to the model.
    pub max_result_chars: u64,
    /// Creation time (Unix milliseconds).
    pub created_at: i64,
    /// Last update time (Unix milliseconds).
    pub updated_at: i64,
}

/// Response of `GET /v1/plugins/mcp`: all servers of the caller's tenant, sorted by id.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct McpServerList {
    /// Configured servers (may be empty).
    pub servers: Vec<McpServer>,
}

/// Request body of `POST /v1/plugins/mcp` and `PUT /v1/plugins/mcp/{id}`.
///
/// `id` is required for create and optional for update (when present it must equal the path
/// id). Optional numeric fields are omitted when `None`, letting the gateway apply its
/// defaults. `env` carries environment variable names only. `approval_policy` defaults to
/// `Some(RequireForAll)`; sending the legacy value is not necessary because the client only
/// produces the normalized policy.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct McpServerInput {
    /// Server id; required on create, optional on update.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// Absolute path of the executable to launch.
    pub program: String,
    /// Program arguments.
    pub args: Vec<String>,
    /// Environment variable names (not values).
    pub env: Vec<String>,
    /// Whether the server is enabled.
    pub enabled: bool,
    /// Explicit tool allowlist.
    pub enabled_tools: Vec<String>,
    /// Tool denylist.
    pub disabled_tools: Vec<String>,
    /// Approval policy; always normalized to `require_for_all` when present.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub approval_policy: Option<McpApprovalPolicy>,
    /// `initialize` / `tools/list` timeout in milliseconds.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub request_timeout_ms: Option<u64>,
    /// `tools/call` timeout in milliseconds.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub call_timeout_ms: Option<u64>,
    /// Shutdown grace period in milliseconds.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub shutdown_timeout_ms: Option<u64>,
    /// Maximum size of one stdout frame in bytes.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_frame_bytes: Option<u64>,
    /// Maximum cumulative stdout bytes.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_total_output_bytes: Option<u64>,
    /// Maximum concurrent in-flight requests.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_in_flight: Option<u64>,
    /// Maximum `tools/list` pages.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_tools_list_pages: Option<u64>,
    /// Maximum accepted tools.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_tools: Option<u64>,
    /// Maximum result characters returned to the model.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_result_chars: Option<u64>,
}

impl McpServerInput {
    /// A minimal enabled configuration for `program` with the normalized approval policy and
    /// gateway defaults for timeouts/limits. Set [`McpServerInput::id`] before creating.
    pub fn new(program: impl Into<String>) -> Self {
        Self {
            id: None,
            program: program.into(),
            args: Vec::new(),
            env: Vec::new(),
            enabled: true,
            enabled_tools: Vec::new(),
            disabled_tools: Vec::new(),
            approval_policy: Some(McpApprovalPolicy::RequireForAll),
            request_timeout_ms: None,
            call_timeout_ms: None,
            shutdown_timeout_ms: None,
            max_frame_bytes: None,
            max_total_output_bytes: None,
            max_in_flight: None,
            max_tools_list_pages: None,
            max_tools: None,
            max_result_chars: None,
        }
    }

    /// A full-replacement input that preserves every returned field of `server`.
    pub fn from_server(server: &McpServer) -> Self {
        Self {
            id: Some(server.id.clone()),
            program: server.program.clone(),
            args: server.args.clone(),
            env: server.env.clone(),
            enabled: server.enabled,
            enabled_tools: server.enabled_tools.clone(),
            disabled_tools: server.disabled_tools.clone(),
            approval_policy: Some(McpApprovalPolicy::RequireForAll),
            request_timeout_ms: Some(server.request_timeout_ms),
            call_timeout_ms: Some(server.call_timeout_ms),
            shutdown_timeout_ms: Some(server.shutdown_timeout_ms),
            max_frame_bytes: Some(server.max_frame_bytes),
            max_total_output_bytes: Some(server.max_total_output_bytes),
            max_in_flight: Some(server.max_in_flight),
            max_tools_list_pages: Some(server.max_tools_list_pages),
            max_tools: Some(server.max_tools),
            max_result_chars: Some(server.max_result_chars),
        }
    }
}

/// Response of `GET /v1/plugins/mcp/{id}/status` (snapshot, no connection) and
/// `GET /v1/plugins/mcp/{id}/health` (triggers one real lazy discovery).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct McpServerStatus {
    /// Server id.
    pub id: String,
    /// Real engine phase.
    pub phase: McpServerPhase,
    /// Redacted unavailability reason, when any.
    #[serde(default)]
    pub error: Option<String>,
}

/// One tool discovered from a real MCP server (`GET /v1/plugins/mcp/{id}/tools`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct McpTool {
    /// Tool name local to the server.
    pub name: String,
    /// Full capability id `mcp:<server>/<tool>`.
    pub capability: String,
    /// Controlled description shown to the model.
    pub description: String,
    /// Input JSON schema reported by the server.
    pub input_schema: Value,
    /// Server read-only hint (not a security boundary).
    pub read_only: bool,
    /// Server destructive hint (advisory only).
    pub destructive: bool,
    /// Whether a call requires approval under the current policy (always true today).
    pub requires_approval: bool,
}

impl McpTool {
    /// Preferred tool name for the per-user preference store.
    ///
    /// Mirrors the gateway's allowlist: `mcp:<server>/<tool>`. The gateway accepts exactly
    /// this preference key as well as the bare tool name `use_mcp`.
    pub fn preference_key(&self) -> &str {
        self.capability.as_str()
    }
}

/// Response of `GET /v1/plugins/mcp/{id}/tools`: the real discovered tool list plus the
/// phase observed after discovery.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct McpServerTools {
    /// Server id.
    pub id: String,
    /// Real phase after discovery.
    pub phase: McpServerPhase,
    /// Redacted unavailability reason, when any.
    #[serde(default)]
    pub error: Option<String>,
    /// Tools currently allowed and discovered; empty when the server is unavailable/disabled.
    pub tools: Vec<McpTool>,
}

// ---------------------------------------------------------------------------
// Validation helpers (shared with the UI form)
// ---------------------------------------------------------------------------

/// Whether `id` is a valid MCP server id (`[a-z0-9][a-z0-9_-]{0,31}`).
pub fn is_valid_mcp_server_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= MCP_SERVER_ID_MAX_CHARS
        && id.bytes().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-' || byte == b'_'
        })
        && id.as_bytes().first().is_some_and(u8::is_ascii_alphanumeric)
}

/// Whether `name` is a valid MCP tool name (`[A-Za-z0-9_-]{1,128}`).
pub fn is_valid_mcp_tool_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MCP_TOOL_NAME_MAX_CHARS
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
}

/// Whether `name` is a valid environment variable reference (`[A-Za-z_][A-Za-z0-9_]*`,
/// at most 128 bytes). Values are never accepted in this position.
pub fn is_valid_mcp_env_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MCP_ENV_NAME_MAX_CHARS
        && name.bytes().enumerate().all(|(index, byte)| {
            if index == 0 {
                byte.is_ascii_alphabetic() || byte == b'_'
            } else {
                byte.is_ascii_alphanumeric() || byte == b'_'
            }
        })
}

fn invalid_mcp(reason: &'static str) -> ClientError {
    ClientError::InvalidResponse(format!(
        "MCP plugin response does not match the contract: {reason}"
    ))
}

fn validate_server(server: &McpServer) -> Result<(), ClientError> {
    if !is_valid_mcp_server_id(&server.id) {
        return Err(invalid_mcp("server id is not a valid MCP server id"));
    }
    if server.program.trim().is_empty() || server.program.chars().count() > MCP_PROGRAM_MAX_CHARS {
        return Err(invalid_mcp("program must be a non-empty absolute path"));
    }
    if server.env.iter().any(|name| !is_valid_mcp_env_name(name)) {
        return Err(invalid_mcp(
            "env must contain valid environment variable names",
        ));
    }
    if server
        .enabled_tools
        .iter()
        .chain(server.disabled_tools.iter())
        .any(|name| !is_valid_mcp_tool_name(name))
    {
        return Err(invalid_mcp("tool lists must contain valid MCP tool names"));
    }
    let zero = [
        server.request_timeout_ms,
        server.call_timeout_ms,
        server.shutdown_timeout_ms,
        server.max_frame_bytes,
        server.max_total_output_bytes,
        server.max_in_flight,
        server.max_tools_list_pages,
        server.max_tools,
        server.max_result_chars,
    ]
    .into_iter()
    .any(|value| value == 0);
    if zero {
        return Err(invalid_mcp("timeouts and limits must be positive"));
    }
    Ok(())
}

fn validate_status(status: &McpServerStatus) -> Result<(), ClientError> {
    if !is_valid_mcp_server_id(&status.id) {
        return Err(invalid_mcp("status id is not a valid MCP server id"));
    }
    if let Some(error) = &status.error {
        if error.trim().is_empty() {
            return Err(invalid_mcp("status error must be omitted instead of blank"));
        }
    }
    Ok(())
}

fn validate_tools(tools: &McpServerTools) -> Result<(), ClientError> {
    if !is_valid_mcp_server_id(&tools.id) {
        return Err(invalid_mcp("tools id is not a valid MCP server id"));
    }
    if let Some(error) = &tools.error {
        if error.trim().is_empty() {
            return Err(invalid_mcp("tools error must be omitted instead of blank"));
        }
    }
    let mut seen = HashSet::new();
    for tool in &tools.tools {
        if !is_valid_mcp_tool_name(&tool.name) {
            return Err(invalid_mcp("tool name is not a valid MCP tool name"));
        }
        if !seen.insert(tool.name.as_str()) {
            return Err(invalid_mcp("duplicate tool name"));
        }
        let expected = format!("mcp:{}/{}", tools.id, tool.name);
        if tool.capability != expected {
            return Err(invalid_mcp(
                "tool capability id must be mcp:<server>/<tool>",
            ));
        }
        if !tool.input_schema.is_object() {
            return Err(invalid_mcp("tool inputSchema must be a JSON object"));
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Endpoints and bodies
// ---------------------------------------------------------------------------

/// Endpoint URL of the MCP server collection (`/v1/plugins/mcp`).
pub(crate) fn mcp_servers_endpoint(config: &ClientConfig) -> Url {
    config.endpoint_url(&["v1", "plugins", "mcp"])
}

/// Endpoint URL of one MCP server (`/v1/plugins/mcp/{id}`, id percent-encoded as one segment).
pub(crate) fn mcp_server_endpoint(config: &ClientConfig, id: &str) -> Url {
    config.endpoint_url(&["v1", "plugins", "mcp", id])
}

/// Endpoint URL of one MCP server's real status snapshot (`.../{id}/status`).
pub(crate) fn mcp_server_status_endpoint(config: &ClientConfig, id: &str) -> Url {
    config.endpoint_url(&["v1", "plugins", "mcp", id, "status"])
}

/// Endpoint URL of one MCP server's real health check (`.../{id}/health`).
pub(crate) fn mcp_server_health_endpoint(config: &ClientConfig, id: &str) -> Url {
    config.endpoint_url(&["v1", "plugins", "mcp", id, "health"])
}

/// Endpoint URL of one MCP server's real tool discovery (`.../{id}/tools`).
pub(crate) fn mcp_server_tools_endpoint(config: &ClientConfig, id: &str) -> Url {
    config.endpoint_url(&["v1", "plugins", "mcp", id, "tools"])
}

/// JSON body of `POST /v1/plugins/mcp`; requires a non-empty `id`.
pub(crate) fn create_mcp_server_body(input: &McpServerInput) -> Result<Vec<u8>, ClientError> {
    match input.id.as_deref() {
        Some(id) if !id.trim().is_empty() => {}
        _ => {
            return Err(ClientError::Config(
                "creating an MCP server requires a non-empty id".to_owned(),
            ));
        }
    }
    serialize_request_body(input)
}

/// JSON body of `PUT /v1/plugins/mcp/{id}`.
///
/// A body `id` that differs from the path id is rejected locally; when present and equal it
/// is omitted from the wire body (the gateway accepts an omitted body id for updates).
pub(crate) fn update_mcp_server_body(
    id: &str,
    input: &McpServerInput,
) -> Result<Vec<u8>, ClientError> {
    if id.trim().is_empty() {
        return Err(ClientError::Config(
            "updating an MCP server requires a non-empty id".to_owned(),
        ));
    }
    if input.id.as_deref().is_some_and(|body_id| body_id != id) {
        return Err(ClientError::Config(
            "MCP server id in the body must match the request path".to_owned(),
        ));
    }
    let mut body = input.clone();
    body.id = None;
    serialize_request_body(&body)
}

// ---------------------------------------------------------------------------
// Strict response parsing
// ---------------------------------------------------------------------------

/// Parse one MCP server view from the gateway envelope or a bare camelCase object.
pub(crate) fn parse_mcp_server(value: Value) -> Result<McpServer, ClientError> {
    let payload = unwrap_envelope(value)?;
    let server: McpServer =
        serde_json::from_value(payload).map_err(|_| invalid_mcp("malformed server payload"))?;
    validate_server(&server)?;
    Ok(server)
}

/// Parse the server list from the gateway envelope or a bare `{ "servers": [...] }` object.
pub(crate) fn parse_mcp_server_list(value: Value) -> Result<McpServerList, ClientError> {
    let payload = unwrap_envelope(value)?;
    let list: McpServerList =
        serde_json::from_value(payload).map_err(|_| invalid_mcp("malformed server list"))?;
    let mut seen = HashSet::with_capacity(list.servers.len());
    for server in &list.servers {
        validate_server(server)?;
        if !seen.insert(server.id.as_str()) {
            return Err(invalid_mcp("duplicate server id"));
        }
    }
    Ok(list)
}

/// Parse a status / health view from the gateway envelope or a bare camelCase object.
pub(crate) fn parse_mcp_server_status(value: Value) -> Result<McpServerStatus, ClientError> {
    let payload = unwrap_envelope(value)?;
    let status: McpServerStatus =
        serde_json::from_value(payload).map_err(|_| invalid_mcp("malformed server status"))?;
    validate_status(&status)?;
    Ok(status)
}

/// Parse a tool discovery view from the gateway envelope or a bare camelCase object.
pub(crate) fn parse_mcp_server_tools(value: Value) -> Result<McpServerTools, ClientError> {
    let payload = unwrap_envelope(value)?;
    let tools: McpServerTools =
        serde_json::from_value(payload).map_err(|_| invalid_mcp("malformed server tools"))?;
    validate_tools(&tools)?;
    Ok(tools)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn server_json() -> Value {
        json!({
            "id": "docs",
            "program": "/usr/local/bin/mcp-docs",
            "args": ["--stdio", "--root", "/srv/docs"],
            "env": ["DOCS_TOKEN_ENV"],
            "enabled": true,
            "enabledTools": ["search"],
            "disabledTools": ["write_page"],
            "approvalPolicy": "require_for_all",
            "requestTimeoutMs": 30000,
            "callTimeoutMs": 60000,
            "shutdownTimeoutMs": 2000,
            "maxFrameBytes": 1048576,
            "maxTotalOutputBytes": 8388608,
            "maxInFlight": 4,
            "maxToolsListPages": 4,
            "maxTools": 64,
            "maxResultChars": 20000,
            "createdAt": 1700000000000i64,
            "updatedAt": 1700000000001i64
        })
    }

    fn tool_json() -> Value {
        json!({
            "name": "search",
            "capability": "mcp:docs/search",
            "description": "search docs",
            "inputSchema": {"type": "object", "properties": {"q": {"type": "string"}}},
            "readOnly": true,
            "destructive": false,
            "requiresApproval": true
        })
    }

    #[test]
    fn parses_server_list_and_normalizes_legacy_approval_policy() {
        let mut legacy = server_json();
        legacy["approvalPolicy"] = json!("allow_annotated_read_only");
        let list = parse_mcp_server_list(json!({
            "success": true,
            "data": {"servers": [legacy]}
        }))
        .expect("legacy approval policy is normalized");
        assert_eq!(
            list.servers[0].approval_policy,
            McpApprovalPolicy::RequireForAll
        );
        let encoded = serde_json::to_value(&list.servers[0]).expect("serialize server");
        assert_eq!(encoded["approvalPolicy"], json!("require_for_all"));
        assert_eq!(encoded["env"], json!(["DOCS_TOKEN_ENV"]));
    }

    #[test]
    fn rejects_unknown_fields_bad_ids_and_inconsistent_tools() {
        let mut unknown = server_json();
        unknown["secretValue"] = json!("must not parse");
        assert!(parse_mcp_server(unknown).is_err());

        let mut bad_id = server_json();
        bad_id["id"] = json!("Docs Server");
        assert!(parse_mcp_server(bad_id).is_err());

        let mut bad_env = server_json();
        bad_env["env"] = json!(["sk-value-not-a-name"]);
        assert!(parse_mcp_server(bad_env).is_err());

        let mut bad_policy = server_json();
        bad_policy["approvalPolicy"] = json!("never_ask");
        assert!(parse_mcp_server(bad_policy).is_err());

        assert!(parse_mcp_server_list(json!({"servers": [server_json(), server_json()]})).is_err());

        let status =
            parse_mcp_server_status(json!({"id": "docs", "phase": "running", "error": null}))
                .expect("status parses");
        assert_eq!(status.phase, McpServerPhase::Running);
        let unknown_phase = parse_mcp_server_status(json!({"id": "docs", "phase": "starting"}))
            .expect("unknown phases are preserved, not guessed healthy");
        assert_eq!(
            unknown_phase.phase,
            McpServerPhase::Unknown("starting".to_owned())
        );

        let tools = parse_mcp_server_tools(json!({
            "id": "docs",
            "phase": "running",
            "error": null,
            "tools": [tool_json()]
        }))
        .expect("tools parse");
        assert_eq!(tools.tools[0].preference_key(), "mcp:docs/search");
        assert!(tools.tools[0].requires_approval);

        let mut wrong_capability = tool_json();
        wrong_capability["capability"] = json!("mcp:other/search");
        assert!(
            parse_mcp_server_tools(json!({
                "id": "docs", "phase": "running", "error": null, "tools": [wrong_capability]
            }))
            .is_err()
        );

        let mut unknown_tool_field = tool_json();
        unknown_tool_field["annotations"] = json!({"title": "hidden"});
        assert!(
            parse_mcp_server_tools(json!({
                "id": "docs", "phase": "running", "error": null, "tools": [unknown_tool_field]
            }))
            .is_err()
        );

        let mut bad_schema = tool_json();
        bad_schema["inputSchema"] = json!("not-an-object");
        assert!(
            parse_mcp_server_tools(json!({
                "id": "docs", "phase": "running", "error": null, "tools": [bad_schema]
            }))
            .is_err()
        );
    }

    #[test]
    fn bodies_require_matching_ids_and_omit_none_fields() {
        let mut input = McpServerInput::new("/opt/mcp/bin");
        assert!(
            create_mcp_server_body(&input).is_err(),
            "create needs an id"
        );
        input.id = Some("docs".to_owned());
        let body: Value = serde_json::from_slice(&create_mcp_server_body(&input).expect("body"))
            .expect("json body");
        assert_eq!(body["id"], json!("docs"));
        assert_eq!(body["approvalPolicy"], json!("require_for_all"));
        assert_eq!(body["enabled"], json!(true));
        assert!(body.get("requestTimeoutMs").is_none());
        assert!(body.get("env").is_some(), "empty env list is explicit");

        let mismatch = McpServerInput {
            id: Some("other".to_owned()),
            ..input.clone()
        };
        assert!(update_mcp_server_body("docs", &mismatch).is_err());
        let body: Value = serde_json::from_slice(
            &update_mcp_server_body("docs", &input).expect("matching id body"),
        )
        .expect("json body");
        assert!(body.get("id").is_none(), "update omits the body id");
    }
}
