//! DTOs for the authenticated Agent Profiles API (`/v1/agents`).
//!
//! The gateway exposes per-user, per-tenant agent profiles with CRUD, enable / disable, and a
//! real one-shot run endpoint (`POST /v1/agents/{id}/run`). A run creates a new session owned
//! by the caller, appends the supplied user message, and executes one real agent turn with the
//! profile's `instructions` supplied as a temporary system message. The instructions are not
//! persisted into the message history and do not apply to later Chat turns.
//!
//! **Not implied by these types**: team / public visibility, model switching, per-agent tool
//! whitelists, asynchronous runs, cancellation, or run history. The `model` and `tools` fields
//! are stored configuration only; the gateway currently uses its single injected provider and
//! process-global tool registry.
//!
//! The limits below mirror the gateway / store validation. They are duplicated here because
//! the client cannot depend on the server crate; the server remains the authority and rejects
//! violations with HTTP 400 / 409.

use serde::{Deserialize, Serialize};

use crate::client::TurnResult;

/// Maximum character length of an agent name (Unicode scalar values, trimmed).
pub const AGENT_NAME_MAX_CHARS: usize = 100;
/// Maximum character length of an agent description (trimmed).
pub const AGENT_DESCRIPTION_MAX_CHARS: usize = 1000;
/// Maximum UTF-8 byte length of an agent's system instructions.
pub const AGENT_INSTRUCTIONS_MAX_BYTES: usize = 16 * 1024;
/// Maximum character length of the saved model-name reference.
pub const AGENT_MODEL_MAX_CHARS: usize = 200;
/// Maximum number of saved tool names on one agent.
pub const AGENT_TOOLS_MAX_COUNT: usize = 32;
/// Maximum character length of one saved tool name.
pub const AGENT_TOOL_NAME_MAX_CHARS: usize = 100;
/// Maximum page size accepted by the list endpoint.
pub const AGENT_PAGE_MAX_LIMIT: u32 = 100;
/// Default page size used by the list endpoint.
pub const AGENT_DEFAULT_PAGE_LIMIT: u32 = 20;
/// Maximum character length of a keyword query.
pub const AGENT_SEARCH_MAX_CHARS: usize = 200;
/// Maximum number of whitespace-separated terms in a keyword query.
pub const AGENT_SEARCH_MAX_TERMS: usize = 8;
/// Maximum UTF-8 byte length of a one-shot agent run message.
///
/// Shared message-content limit (48 KiB) used by both Agent runs and normal messages.
///
/// Blank messages and messages longer than this are rejected locally as
/// [`crate::ClientError::Config`] before any request is sent; the gateway re-validates the
/// same limit with HTTP 400.
pub const AGENT_RUN_MESSAGE_MAX_BYTES: usize = chiron_contract::MESSAGE_CONTENT_MAX_BYTES;
/// The only visibility supported by the gateway: visible to its owner only.
pub const AGENT_VISIBILITY_PRIVATE: &str = "private";
/// Visibility values accepted by the gateway.
pub const AVAILABLE_AGENT_VISIBILITIES: [&str; 1] = [AGENT_VISIBILITY_PRIVATE];

/// One saved agent profile.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentProfile {
    /// Server-generated id (`agent_...`).
    pub id: String,
    /// Display name (server trims whitespace).
    pub name: String,
    /// Optional description (empty string when not set).
    #[serde(default)]
    pub description: String,
    /// System instructions exactly as stored on the server (untrusted text, never executed).
    pub instructions: String,
    /// Saved model-name reference. Stored only; not used to switch models at run time.
    #[serde(default)]
    pub model: Option<String>,
    /// Saved tool names. Stored only; not a tool whitelist at run time.
    #[serde(default)]
    pub tools: Vec<String>,
    /// Visibility; always `private` in this slice.
    pub visibility: String,
    /// Whether the profile may be run through the gateway.
    pub enabled: bool,
    /// Creation time in Unix milliseconds.
    pub created_at: i64,
    /// Last update time in Unix milliseconds.
    pub updated_at: i64,
}

/// One page of agent profiles from `GET /v1/agents`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct AgentPage {
    /// Profiles on this page, newest update first.
    #[serde(default)]
    pub items: Vec<AgentProfile>,
    /// Total number of profiles matching the filter.
    #[serde(default)]
    pub total: u64,
    /// Requested page size.
    #[serde(default)]
    pub limit: u32,
    /// Requested offset.
    #[serde(default)]
    pub offset: u32,
}

impl AgentPage {
    /// Whether another page exists after the items on this page.
    pub fn has_more(&self) -> bool {
        !self.items.is_empty() && u64::from(self.offset) + (self.items.len() as u64) < self.total
    }
}

/// Request body for `POST /v1/agents`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateAgentRequest {
    /// Profile name.
    pub name: String,
    /// Optional description; omitted when `None`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// System instructions (untrusted text, at most 16 KiB).
    pub instructions: String,
    /// Optional saved model reference; omitted when `None`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Saved tool names.
    #[serde(default)]
    pub tools: Vec<String>,
    /// Whether the profile starts enabled (defaults to `true`).
    pub enabled: bool,
}

impl CreateAgentRequest {
    /// Create a request with a name, instructions, no description / model / tools, enabled.
    pub fn new(name: impl Into<String>, instructions: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            description: None,
            instructions: instructions.into(),
            model: None,
            tools: Vec::new(),
            enabled: true,
        }
    }

    /// Set the description.
    pub fn with_description(mut self, description: impl Into<String>) -> Self {
        self.description = Some(description.into());
        self
    }

    /// Set the saved model reference.
    pub fn with_model(mut self, model: impl Into<String>) -> Self {
        self.model = Some(model.into());
        self
    }

    /// Set the saved tool names.
    pub fn with_tools<I, S>(mut self, tools: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.tools = tools.into_iter().map(Into::into).collect();
        self
    }

    /// Set the initial enabled state.
    pub fn with_enabled(mut self, enabled: bool) -> Self {
        self.enabled = enabled;
        self
    }
}

/// Partial update body for `PATCH /v1/agents/{id}`.
///
/// Fields left as `None` are omitted from the request and stay unchanged. `description: Some("")`
/// clears the description, `model: Some(None)` clears the saved model reference and
/// `tools: Some(vec![])` clears the saved tools. `visibility` only accepts `private`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateAgentRequest {
    /// New name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// New description; `Some("")` clears it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// New system instructions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instructions: Option<String>,
    /// `None` = unchanged, `Some(None)` = clear, `Some(Some(value))` = set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<Option<String>>,
    /// New saved tool names; `Some(vec![])` clears them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tools: Option<Vec<String>>,
    /// New enabled state.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    /// New visibility (only `private`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub visibility: Option<String>,
}

impl UpdateAgentRequest {
    /// An empty update; the client and gateway both reject it.
    pub fn new() -> Self {
        Self::default()
    }

    /// Set the name.
    pub fn with_name(mut self, name: impl Into<String>) -> Self {
        self.name = Some(name.into());
        self
    }

    /// Set the description (`""` clears it).
    pub fn with_description(mut self, description: impl Into<String>) -> Self {
        self.description = Some(description.into());
        self
    }

    /// Set the instructions.
    pub fn with_instructions(mut self, instructions: impl Into<String>) -> Self {
        self.instructions = Some(instructions.into());
        self
    }

    /// Set the saved model reference (`""` clears it).
    pub fn with_model(mut self, model: impl Into<String>) -> Self {
        let model = model.into();
        self.model = Some(if model.trim().is_empty() {
            None
        } else {
            Some(model)
        });
        self
    }

    /// Clear the saved model reference.
    pub fn clear_model(mut self) -> Self {
        self.model = Some(None);
        self
    }

    /// Set the saved tool names (`vec![]` clears them).
    pub fn with_tools<I, S>(mut self, tools: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.tools = Some(tools.into_iter().map(Into::into).collect());
        self
    }

    /// Set the enabled state.
    pub fn with_enabled(mut self, enabled: bool) -> Self {
        self.enabled = Some(enabled);
        self
    }

    /// Set the visibility (the gateway only accepts `private`).
    pub fn with_visibility(mut self, visibility: impl Into<String>) -> Self {
        self.visibility = Some(visibility.into());
        self
    }

    /// An update containing only the enabled flag (for a toggle request).
    pub fn enabled(enabled: bool) -> Self {
        Self {
            enabled: Some(enabled),
            ..Self::default()
        }
    }

    /// Whether no field would be sent.
    pub fn is_empty(&self) -> bool {
        self.name.is_none()
            && self.description.is_none()
            && self.instructions.is_none()
            && self.model.is_none()
            && self.tools.is_none()
            && self.enabled.is_none()
            && self.visibility.is_none()
    }
}

/// Query parameters for `GET /v1/agents`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentQuery {
    /// Keyword filter; `None` or blank means no filter (all terms must match name or description).
    pub search: Option<String>,
    /// Restrict to enabled (`Some(true)`) or disabled (`Some(false)`) profiles.
    pub enabled: Option<bool>,
    /// Page size (1..=100).
    pub limit: u32,
    /// Offset into the matching profiles.
    pub offset: u32,
}

impl Default for AgentQuery {
    fn default() -> Self {
        Self {
            search: None,
            enabled: None,
            limit: AGENT_DEFAULT_PAGE_LIMIT,
            offset: 0,
        }
    }
}

impl AgentQuery {
    /// List all of the user's profiles with the default page size.
    pub fn new() -> Self {
        Self::default()
    }

    /// Set the keyword filter.
    pub fn with_search(mut self, search: impl Into<String>) -> Self {
        self.search = Some(search.into());
        self
    }

    /// Restrict the result to one enabled state.
    pub fn with_enabled(mut self, enabled: bool) -> Self {
        self.enabled = Some(enabled);
        self
    }

    /// Set the page size and offset.
    pub fn with_pagination(mut self, limit: u32, offset: u32) -> Self {
        self.limit = limit;
        self.offset = offset;
        self
    }
}

/// Result of `POST /v1/agents/{id}/run`: the new session plus its real turn result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentRunResult {
    /// Id of the new session that holds this one-shot run (owned by the caller).
    pub session_id: String,
    /// Id of the agent profile that was run.
    pub agent_id: String,
    /// Name of the agent profile (also used as the new session title).
    pub agent_name: String,
    /// Real terminal turn result; a provider failure is reported inside `turn.status`.
    pub turn: TurnResult,
}
