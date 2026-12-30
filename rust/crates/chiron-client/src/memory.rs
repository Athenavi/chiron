//! DTOs for the authenticated Memory API.
//!
//! The gateway exposes manually authored memory entries scoped to the signed-in user and
//! tenant: `GET|POST /v1/memories`, `GET|PATCH|DELETE /v1/memories/{id}`, and
//! `POST /v1/memories/purge`. All entries in this slice have `source = "manual"`: there is no
//! automatic extraction, summarization, embedding, vector search, conflict resolution, or
//! organize endpoint, and [`MemoryQuery::search`] is a keyword (substring / AND terms) filter.
//!
//! Response records use camelCase fields (`sessionId`, `createdAt`, `updatedAt`); request
//! bodies use the same camelCase convention and the client never sends `source`.

use serde::{Deserialize, Serialize};

/// Default number of memory entries requested per page.
pub const MEMORY_DEFAULT_PAGE_LIMIT: u32 = 20;
/// Maximum `limit` the gateway accepts for a memory page.
pub const MEMORY_PAGE_MAX_LIMIT: u32 = 100;
/// Maximum number of characters in a memory's content (enforced by the gateway).
pub const MEMORY_CONTENT_MAX_CHARS: usize = 4000;
/// Maximum number of tags on one memory (enforced by the gateway).
pub const MEMORY_MAX_TAGS: usize = 16;
/// Maximum number of characters in one tag (enforced by the gateway).
pub const MEMORY_TAG_MAX_CHARS: usize = 48;

/// Kind of a manually authored memory entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MemoryKind {
    /// A fact.
    Fact,
    /// A preference.
    Preference,
    /// A user-written summary (not auto-generated).
    Summary,
    /// A plain note.
    Note,
}

impl MemoryKind {
    /// Every kind, in display order.
    pub const ALL: [Self; 4] = [Self::Fact, Self::Preference, Self::Summary, Self::Note];

    /// Stable lowercase wire value.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Fact => "fact",
            Self::Preference => "preference",
            Self::Summary => "summary",
            Self::Note => "note",
        }
    }
}

/// Whether a memory is user-level or belongs to one session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MemoryScope {
    /// User-level memory; it carries no session id.
    User,
    /// Session-level memory; it must carry a session id owned by the same user and tenant.
    Session,
}

impl MemoryScope {
    /// Every scope, in display order.
    pub const ALL: [Self; 2] = [Self::User, Self::Session];

    /// Stable lowercase wire value.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Session => "session",
        }
    }
}

/// One persisted memory entry as returned by the gateway.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MemoryItem {
    /// Entry id.
    pub id: String,
    /// Content (trimmed by the gateway, at most 4000 characters).
    pub content: String,
    /// Entry kind.
    pub kind: MemoryKind,
    /// User-level or session-level.
    pub scope: MemoryScope,
    /// Session id for session-level entries; `None` for user-level entries.
    #[serde(default)]
    pub session_id: Option<String>,
    /// Tags (at most 16, deduplicated by the gateway).
    #[serde(default)]
    pub tags: Vec<String>,
    /// Provenance; currently always `"manual"`.
    #[serde(default)]
    pub source: String,
    /// Creation time (Unix milliseconds).
    pub created_at: i64,
    /// Last update time (Unix milliseconds).
    pub updated_at: i64,
}

/// One page of memory entries.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct MemoryListResponse {
    /// Entries on this page.
    #[serde(default)]
    pub items: Vec<MemoryItem>,
    /// Total number of entries matching the filters.
    #[serde(default)]
    pub total: u64,
    /// Page size requested.
    #[serde(default)]
    pub limit: u32,
    /// Offset requested.
    #[serde(default)]
    pub offset: u32,
}

/// Filter and pagination for `GET /v1/memories`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemoryQuery {
    /// Restrict to one kind.
    pub kind: Option<MemoryKind>,
    /// Restrict to one scope.
    pub scope: Option<MemoryScope>,
    /// Restrict to one session (cannot be combined with `scope = User`).
    pub session_id: Option<String>,
    /// Keyword filter: whitespace-separated terms, all of which must occur in the content or
    /// tags. This is not semantic search.
    pub search: Option<String>,
    /// Page size (`1..=100`; the gateway rejects other values with HTTP 400).
    pub limit: u32,
    /// Offset.
    pub offset: u32,
}

impl Default for MemoryQuery {
    fn default() -> Self {
        Self {
            kind: None,
            scope: None,
            session_id: None,
            search: None,
            limit: MEMORY_DEFAULT_PAGE_LIMIT,
            offset: 0,
        }
    }
}

impl MemoryQuery {
    /// First page with the default page size.
    pub fn new() -> Self {
        Self::default()
    }

    /// Restrict to one kind.
    pub fn with_kind(mut self, kind: MemoryKind) -> Self {
        self.kind = Some(kind);
        self
    }

    /// Restrict to one scope.
    pub fn with_scope(mut self, scope: MemoryScope) -> Self {
        self.scope = Some(scope);
        self
    }

    /// Restrict to one session.
    pub fn with_session_id(mut self, session_id: impl Into<String>) -> Self {
        self.session_id = Some(session_id.into());
        self
    }

    /// Keyword filter.
    pub fn with_search(mut self, search: impl Into<String>) -> Self {
        self.search = Some(search.into());
        self
    }

    /// Pagination.
    pub fn with_pagination(mut self, limit: u32, offset: u32) -> Self {
        self.limit = limit;
        self.offset = offset;
        self
    }
}

/// Request body for `POST /v1/memories`.
///
/// `source` is not part of the request: every entry created through this API is manual.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MemoryCreateRequest {
    /// Content; the gateway trims it and rejects blank / oversized content.
    pub content: String,
    /// Entry kind.
    pub kind: MemoryKind,
    /// User-level or session-level.
    pub scope: MemoryScope,
    /// Session id (required by the gateway for session-level entries).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    /// Tags.
    pub tags: Vec<String>,
}

impl MemoryCreateRequest {
    /// New user-level request with no session id and no tags.
    pub fn new(content: impl Into<String>, kind: MemoryKind, scope: MemoryScope) -> Self {
        Self {
            content: content.into(),
            kind,
            scope,
            session_id: None,
            tags: Vec::new(),
        }
    }

    /// Set the session id (only valid for `scope = Session`).
    pub fn with_session_id(mut self, session_id: impl Into<String>) -> Self {
        self.session_id = Some(session_id.into());
        self
    }

    /// Set the tags.
    pub fn with_tags(mut self, tags: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.tags = tags.into_iter().map(Into::into).collect();
        self
    }
}

/// Request body for `PATCH /v1/memories/{id}`: `None` fields are left unchanged.
///
/// `scope`, `session_id` and `source` are immutable; the gateway rejects unknown fields.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MemoryUpdateRequest {
    /// New content.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    /// New kind.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<MemoryKind>,
    /// Replacement tags.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tags: Option<Vec<String>>,
}

impl MemoryUpdateRequest {
    /// Empty update; the gateway rejects an update with no fields.
    pub fn new() -> Self {
        Self::default()
    }

    /// Replace the content.
    pub fn with_content(mut self, content: impl Into<String>) -> Self {
        self.content = Some(content.into());
        self
    }

    /// Replace the kind.
    pub fn with_kind(mut self, kind: MemoryKind) -> Self {
        self.kind = Some(kind);
        self
    }

    /// Replace the tags.
    pub fn with_tags(mut self, tags: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.tags = Some(tags.into_iter().map(Into::into).collect());
        self
    }
}

/// Filter for `POST /v1/memories/purge`; all fields `None` means "all of my memories".
///
/// The client always sends `"confirm": true` because it only calls this method from an explicit
/// user action; the gateway rejects any purge request without that confirmation.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MemoryPurgeRequest {
    /// Only delete entries of this kind.
    pub kind: Option<MemoryKind>,
    /// Only delete entries of this scope.
    pub scope: Option<MemoryScope>,
    /// Only delete entries of this session.
    pub session_id: Option<String>,
}

impl MemoryPurgeRequest {
    /// Delete every memory entry owned by the current user and tenant.
    pub fn all() -> Self {
        Self::default()
    }

    /// Restrict by kind.
    pub fn with_kind(mut self, kind: MemoryKind) -> Self {
        self.kind = Some(kind);
        self
    }

    /// Restrict by scope.
    pub fn with_scope(mut self, scope: MemoryScope) -> Self {
        self.scope = Some(scope);
        self
    }

    /// Restrict by session.
    pub fn with_session_id(mut self, session_id: impl Into<String>) -> Self {
        self.session_id = Some(session_id.into());
        self
    }
}
