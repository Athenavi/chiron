//! DTOs for the authenticated knowledge base / document API.
//!
//! The gateway exposes per-user, per-tenant knowledge bases containing plain UTF-8 text or
//! Markdown documents (`/v1/knowledge/bases`). This first slice supports knowledge-base and
//! document CRUD plus **keyword search** over titles and bodies (`/v1/knowledge/search`).
//! There is no upload, attachment parsing, embedding, vector search, citation generation or
//! sharing API, and none is implied by these types.
//!
//! The limits below mirror the gateway's validation. They are duplicated here (the client
//! cannot depend on the server crate) so a UI can show the same limits before submitting;
//! the server remains the authority and rejects violations with HTTP 400.

use serde::{Deserialize, Serialize};

/// Maximum UTF-8 byte length of one document body (32 KiB).
pub const KNOWLEDGE_DOCUMENT_CONTENT_MAX_BYTES: usize = 32 * 1024;
/// Maximum character length of a knowledge-base name.
pub const KNOWLEDGE_NAME_MAX_CHARS: usize = 200;
/// Maximum character length of a document title.
pub const KNOWLEDGE_TITLE_MAX_CHARS: usize = 200;
/// Maximum character length of a knowledge-base description.
pub const KNOWLEDGE_DESCRIPTION_MAX_CHARS: usize = 1000;
/// Maximum character length of a document source label.
pub const KNOWLEDGE_SOURCE_MAX_CHARS: usize = 300;
/// Maximum number of tags on one document.
pub const KNOWLEDGE_TAGS_MAX_COUNT: usize = 8;
/// Maximum character length of one tag.
pub const KNOWLEDGE_TAG_MAX_CHARS: usize = 32;
/// Maximum page size accepted by list / search endpoints.
pub const KNOWLEDGE_PAGE_MAX_LIMIT: u32 = 100;
/// Default page size used by list / search endpoints.
pub const KNOWLEDGE_DEFAULT_PAGE_LIMIT: u32 = 20;
/// Maximum character length of a keyword query.
pub const KNOWLEDGE_SEARCH_MAX_CHARS: usize = 200;
/// Maximum number of whitespace-separated terms in a keyword query.
pub const KNOWLEDGE_SEARCH_MAX_TERMS: usize = 8;
/// Maximum character length (plus two ellipses) of a returned search snippet.
pub const KNOWLEDGE_SNIPPET_MAX_CHARS: usize = 240;
/// Wire value of the Markdown document format.
pub const KNOWLEDGE_FORMAT_MARKDOWN: &str = "markdown";
/// Wire value of the plain-text document format.
pub const KNOWLEDGE_FORMAT_TEXT: &str = "text";
/// Document formats accepted by the gateway.
pub const AVAILABLE_KNOWLEDGE_FORMATS: [&str; 2] =
    [KNOWLEDGE_FORMAT_MARKDOWN, KNOWLEDGE_FORMAT_TEXT];

/// One knowledge base.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KnowledgeBase {
    /// Server-generated id (`kb_...`).
    pub id: String,
    /// Display name (server trims whitespace).
    pub name: String,
    /// Optional description (empty string when not set).
    #[serde(default)]
    pub description: String,
    /// Creation time in Unix milliseconds.
    pub created_at: i64,
    /// Last update time in Unix milliseconds.
    pub updated_at: i64,
}

/// One page of knowledge bases.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct KnowledgeBasePage {
    /// Bases on this page, newest update first.
    #[serde(default)]
    pub items: Vec<KnowledgeBase>,
    /// Total number of bases matching the filter.
    #[serde(default)]
    pub total: u64,
    /// Requested page size.
    #[serde(default)]
    pub limit: u32,
    /// Requested offset.
    #[serde(default)]
    pub offset: u32,
}

impl KnowledgeBasePage {
    /// Whether another page exists after the items on this page.
    pub fn has_more(&self) -> bool {
        !self.items.is_empty() && u64::from(self.offset) + (self.items.len() as u64) < self.total
    }
}

/// Document metadata without the body.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KnowledgeDocumentSummary {
    /// Server-generated id (`doc_...`).
    pub id: String,
    /// Id of the knowledge base that owns the document.
    pub kb_id: String,
    /// Display title (server trims whitespace).
    pub title: String,
    /// Optional source label.
    #[serde(default)]
    pub source: Option<String>,
    /// Simple tags (server trims, drops blanks and de-duplicates).
    #[serde(default)]
    pub tags: Vec<String>,
    /// `markdown` or `text`.
    pub format: String,
    /// UTF-8 byte length of the body as stored on the server.
    #[serde(default)]
    pub content_bytes: u64,
    /// Creation time in Unix milliseconds.
    pub created_at: i64,
    /// Last update time in Unix milliseconds.
    pub updated_at: i64,
}

impl KnowledgeDocumentSummary {
    /// Whether the document uses a format this client can display.
    pub fn has_known_format(&self) -> bool {
        AVAILABLE_KNOWLEDGE_FORMATS.contains(&self.format.as_str())
    }
}

/// One document with its full body.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KnowledgeDocument {
    /// Document metadata.
    #[serde(flatten)]
    pub summary: KnowledgeDocumentSummary,
    /// Document body exactly as stored on the server.
    pub content: String,
}

/// One page of document summaries.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct KnowledgeDocumentPage {
    /// Documents on this page, newest update first.
    #[serde(default)]
    pub items: Vec<KnowledgeDocumentSummary>,
    /// Total number of documents matching the filter.
    #[serde(default)]
    pub total: u64,
    /// Requested page size.
    #[serde(default)]
    pub limit: u32,
    /// Requested offset.
    #[serde(default)]
    pub offset: u32,
}

impl KnowledgeDocumentPage {
    /// Whether another page exists after the items on this page.
    pub fn has_more(&self) -> bool {
        !self.items.is_empty() && u64::from(self.offset) + (self.items.len() as u64) < self.total
    }
}

/// One keyword-search hit: the real document summary plus a snippet cut from its body.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KnowledgeSearchHit {
    /// The matched document summary.
    pub document: KnowledgeDocumentSummary,
    /// Snippet of the body around the first matching term (or the start of the body when
    /// only the title matched).
    #[serde(default)]
    pub snippet: String,
}

/// One page of keyword-search hits.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct KnowledgeSearchPage {
    /// Hits on this page, newest update first (not relevance order).
    #[serde(default)]
    pub items: Vec<KnowledgeSearchHit>,
    /// Total matching documents.
    #[serde(default)]
    pub total: u64,
    /// Requested page size.
    #[serde(default)]
    pub limit: u32,
    /// Requested offset.
    #[serde(default)]
    pub offset: u32,
    /// The server-normalized (trimmed) query.
    #[serde(default)]
    pub query: String,
}

impl KnowledgeSearchPage {
    /// Whether another page exists after the items on this page.
    pub fn has_more(&self) -> bool {
        !self.items.is_empty() && u64::from(self.offset) + (self.items.len() as u64) < self.total
    }
}

/// Request body for `POST /v1/knowledge/bases`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateKnowledgeBaseRequest {
    /// Name of the new knowledge base.
    pub name: String,
    /// Optional description; omitted when `None`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

impl CreateKnowledgeBaseRequest {
    /// Create a request with a name and no description.
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            description: None,
        }
    }

    /// Set the description.
    pub fn with_description(mut self, description: impl Into<String>) -> Self {
        self.description = Some(description.into());
        self
    }
}

/// Request body for `POST /v1/knowledge/bases/{kb_id}/documents`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateKnowledgeDocumentRequest {
    /// Document title.
    pub title: String,
    /// Plain UTF-8 text or Markdown body, at most 32 KiB.
    pub content: String,
    /// `markdown` (default) or `text`.
    pub format: String,
    /// Optional source label.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    /// Optional tags.
    #[serde(default)]
    pub tags: Vec<String>,
}

impl CreateKnowledgeDocumentRequest {
    /// Create a Markdown document request with no source and no tags.
    pub fn new(title: impl Into<String>, content: impl Into<String>) -> Self {
        Self {
            title: title.into(),
            content: content.into(),
            format: KNOWLEDGE_FORMAT_MARKDOWN.to_owned(),
            source: None,
            tags: Vec::new(),
        }
    }

    /// Set the document format (`markdown` or `text`).
    pub fn with_format(mut self, format: impl Into<String>) -> Self {
        self.format = format.into();
        self
    }

    /// Set the source label.
    pub fn with_source(mut self, source: impl Into<String>) -> Self {
        self.source = Some(source.into());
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

/// Partial update body for `PATCH /v1/knowledge/bases/{kb_id}/documents/{doc_id}`.
///
/// Fields left as `None` are omitted from the request and stay unchanged on the server.
/// Set `source` to `Some("")` to clear the source and `tags` to `Some(vec![])` to clear tags.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateKnowledgeDocumentRequest {
    /// New title.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// New body.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    /// New format (`markdown` or `text`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub format: Option<String>,
    /// New source; `Some("")` clears it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    /// New tags; `Some(vec![])` clears them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tags: Option<Vec<String>>,
}

impl UpdateKnowledgeDocumentRequest {
    /// An empty update; the gateway rejects it with HTTP 400.
    pub fn new() -> Self {
        Self::default()
    }

    /// Set the title.
    pub fn with_title(mut self, title: impl Into<String>) -> Self {
        self.title = Some(title.into());
        self
    }

    /// Set the body.
    pub fn with_content(mut self, content: impl Into<String>) -> Self {
        self.content = Some(content.into());
        self
    }

    /// Set the format.
    pub fn with_format(mut self, format: impl Into<String>) -> Self {
        self.format = Some(format.into());
        self
    }

    /// Set the source (`""` clears it).
    pub fn with_source(mut self, source: impl Into<String>) -> Self {
        self.source = Some(source.into());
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

    /// Whether no field would be sent.
    pub fn is_empty(&self) -> bool {
        self.title.is_none()
            && self.content.is_none()
            && self.format.is_none()
            && self.source.is_none()
            && self.tags.is_none()
    }
}

/// Query parameters for `GET /v1/knowledge/search`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KnowledgeSearchQuery {
    /// Keyword query (whitespace-separated terms; all terms must match).
    pub query: String,
    /// Optional knowledge-base id to restrict the search.
    pub kb_id: Option<String>,
    /// Page size (1..=100).
    pub limit: u32,
    /// Offset into the matching documents.
    pub offset: u32,
}

impl KnowledgeSearchQuery {
    /// Search all of the user's knowledge bases with the default page size.
    pub fn new(query: impl Into<String>) -> Self {
        Self {
            query: query.into(),
            kb_id: None,
            limit: KNOWLEDGE_DEFAULT_PAGE_LIMIT,
            offset: 0,
        }
    }

    /// Restrict the search to one knowledge base.
    pub fn with_kb_id(mut self, kb_id: impl Into<String>) -> Self {
        self.kb_id = Some(kb_id.into());
        self
    }

    /// Set the page size and offset.
    pub fn with_pagination(mut self, limit: u32, offset: u32) -> Self {
        self.limit = limit;
        self.offset = offset;
        self
    }
}
