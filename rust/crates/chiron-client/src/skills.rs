//! DTOs for the authenticated personal Skills API (`/v1/skills`).
//!
//! This first slice is plain user-authored instruction skills: CRUD, enable / disable, and
//! keyword filtering. There is no discovery, installation, upgrade, market, script execution,
//! MCP / external tool, or "run / debug" endpoint and none is implied by these types. Enabling
//! a skill only makes its text available to the signed-in user's next agent turn as context.
//!
//! The limits mirror the gateway / store validation. They are duplicated here because the
//! client cannot depend on the server crate; the server remains the authority and rejects
//! violations with HTTP 400 / 409.

use serde::{Deserialize, Serialize};

/// Maximum character length of a skill name (Unicode scalar values, trimmed).
pub const SKILL_NAME_MAX_CHARS: usize = 64;
/// Maximum character length of a skill description (trimmed).
pub const SKILL_DESCRIPTION_MAX_CHARS: usize = 280;
/// Maximum UTF-8 byte length of one skill's instructions.
pub const SKILL_INSTRUCTIONS_MAX_BYTES: usize = 16 * 1024;
/// Maximum character length of a skill's source label (the wire contract allows non-manual
/// future sources up to this length; this slice only ever creates `manual` skills).
pub const SKILL_SOURCE_MAX_CHARS: usize = 64;
/// Maximum number of tags on one skill (after trimming / de-duplication).
pub const SKILL_TAGS_MAX_COUNT: usize = 8;
/// Maximum character length of one tag.
pub const SKILL_TAG_MAX_CHARS: usize = 32;
/// Maximum page size accepted by the list endpoint.
pub const SKILL_PAGE_MAX_LIMIT: u32 = 100;
/// Default page size used by the list endpoint.
pub const SKILL_DEFAULT_PAGE_LIMIT: u32 = 20;
/// Maximum character length of a keyword query.
pub const SKILL_SEARCH_MAX_CHARS: usize = 200;
/// Maximum number of whitespace-separated terms in a keyword query.
pub const SKILL_SEARCH_MAX_TERMS: usize = 8;
/// Maximum number of skills one user can have enabled at the same time.
pub const SKILL_MAX_ENABLED: usize = 8;
/// The only real source value in this slice: a skill created by the user.
pub const SKILL_SOURCE_MANUAL: &str = "manual";

/// One personal skill.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Skill {
    /// Server-generated id (`skill_...`).
    pub id: String,
    /// Display name (server trims whitespace).
    pub name: String,
    /// Optional description (empty string when not set).
    #[serde(default)]
    pub description: String,
    /// Instruction text exactly as stored on the server (untrusted, never executed here).
    pub instructions: String,
    /// Source label; always [`SKILL_SOURCE_MANUAL`] in this slice.
    pub source: String,
    /// Simple tags (server trims, drops blanks and de-duplicates).
    #[serde(default)]
    pub tags: Vec<String>,
    /// Whether the skill is provided as context to the user's next agent turn.
    pub enabled: bool,
    /// Creation time in Unix milliseconds.
    pub created_at: i64,
    /// Last update time in Unix milliseconds.
    pub updated_at: i64,
}

/// One page of skills from `GET /v1/skills`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct SkillPage {
    /// Skills on this page, newest update first.
    #[serde(default)]
    pub items: Vec<Skill>,
    /// Total number of skills matching the filter.
    #[serde(default)]
    pub total: u64,
    /// Requested page size.
    #[serde(default)]
    pub limit: u32,
    /// Requested offset.
    #[serde(default)]
    pub offset: u32,
}

impl SkillPage {
    /// Whether another page exists after the items on this page.
    pub fn has_more(&self) -> bool {
        !self.items.is_empty() && u64::from(self.offset) + (self.items.len() as u64) < self.total
    }
}

/// Request body for `POST /v1/skills`. New skills always start disabled.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateSkillRequest {
    /// Skill name.
    pub name: String,
    /// Optional description; omitted when `None`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Instruction text (untrusted data, at most 16 KiB).
    pub instructions: String,
    /// Optional tags.
    #[serde(default)]
    pub tags: Vec<String>,
}

impl CreateSkillRequest {
    /// Create a request with a name, instructions, no description and no tags.
    pub fn new(name: impl Into<String>, instructions: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            description: None,
            instructions: instructions.into(),
            tags: Vec::new(),
        }
    }

    /// Set the description.
    pub fn with_description(mut self, description: impl Into<String>) -> Self {
        self.description = Some(description.into());
        self
    }

    /// Set the tags.
    pub fn with_tags<I, S>(mut self, tags: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.tags = tags.into_iter().map(Into::into).collect();
        self
    }
}

/// Partial update body for `PATCH /v1/skills/{id}`.
///
/// Fields left as `None` are omitted from the request and stay unchanged. Set `description` to
/// `Some("")` to clear the description and `tags` to `Some(vec![])` to clear tags. `enabled`
/// must not be combined with content fields in one request (the gateway rejects that mix with
/// HTTP 400 to avoid a half-applied update); use [`UpdateSkillRequest::enabled`] alone, or the
/// dedicated `set_skill_enabled` client method.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateSkillRequest {
    /// New name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// New description; `Some("")` clears it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// New instruction text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instructions: Option<String>,
    /// New tags; `Some(vec![])` clears them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tags: Option<Vec<String>>,
    /// New enabled state; must be the only field in the request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
}

impl UpdateSkillRequest {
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

    /// Set the tags (`vec![]` clears them).
    pub fn with_tags<I, S>(mut self, tags: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.tags = Some(tags.into_iter().map(Into::into).collect());
        self
    }

    /// Set only the enabled state (for a toggle request).
    pub fn enabled(enabled: bool) -> Self {
        Self {
            enabled: Some(enabled),
            ..Self::default()
        }
    }

    /// Whether any content field (name / description / instructions / tags) is present.
    pub fn has_content_fields(&self) -> bool {
        self.name.is_some()
            || self.description.is_some()
            || self.instructions.is_some()
            || self.tags.is_some()
    }

    /// Whether no field would be sent.
    pub fn is_empty(&self) -> bool {
        !self.has_content_fields() && self.enabled.is_none()
    }
}

/// Query parameters for `GET /v1/skills`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillQuery {
    /// Keyword filter; `None` or blank means no filter (all terms must match).
    pub search: Option<String>,
    /// Restrict to enabled (`Some(true)`) or disabled (`Some(false)`) skills.
    pub enabled: Option<bool>,
    /// Page size (1..=100).
    pub limit: u32,
    /// Offset into the matching skills.
    pub offset: u32,
}

impl Default for SkillQuery {
    fn default() -> Self {
        Self {
            search: None,
            enabled: None,
            limit: SKILL_DEFAULT_PAGE_LIMIT,
            offset: 0,
        }
    }
}

impl SkillQuery {
    /// List all of the user's skills with the default page size.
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
