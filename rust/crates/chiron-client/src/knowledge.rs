//! DTOs for the authenticated knowledge base / document API.
//!
//! The gateway exposes per-user, per-tenant knowledge bases containing plain UTF-8 text or
//! Markdown documents (`/v1/knowledge/bases`). Besides knowledge-base and document CRUD and
//! the legacy **document-level keyword search** (`GET /v1/knowledge/search`), this module
//! describes real deterministic text ingestion into chunks, ingest-job polling, chunk
//! listing, and chunk-level keyword / FTS5 / hybrid search.
//!
//! Ingestion only splits UTF-8 text (`text`, `markdown` or `json`, with `json` treated as
//! plain text). PDF, Office and other binary payloads are explicitly rejected with HTTP 415;
//! there is no attachment parsing, OCR, embedding, vector index, citation generation or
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
/// Maximum number of Unicode scalar values in one ingested chunk.
pub const KNOWLEDGE_CHUNK_MAX_CHARS: usize = 800;
/// Number of characters adjacent chunks may overlap (the server may overlap less).
pub const KNOWLEDGE_CHUNK_OVERLAP_CHARS: usize = 100;
/// Maximum number of chunks one document may contain.
pub const KNOWLEDGE_CHUNK_MAX_PER_DOCUMENT: usize = 1024;
/// Maximum character length of a chunk heading.
pub const KNOWLEDGE_HEADING_MAX_CHARS: usize = 200;
/// Maximum character length of the stored reason for a failed ingest job.
pub const KNOWLEDGE_INGEST_ERROR_MAX_CHARS: usize = 500;
/// Wire value of the Markdown document format.
pub const KNOWLEDGE_FORMAT_MARKDOWN: &str = "markdown";
/// Wire value of the plain-text document format.
pub const KNOWLEDGE_FORMAT_TEXT: &str = "text";
/// Wire value of the JSON upload format (chunked as plain text and stored as `text`).
pub const KNOWLEDGE_FORMAT_JSON: &str = "json";
/// Document formats accepted by the gateway.
pub const AVAILABLE_KNOWLEDGE_FORMATS: [&str; 2] =
    [KNOWLEDGE_FORMAT_MARKDOWN, KNOWLEDGE_FORMAT_TEXT];
/// Upload formats accepted by the ingest endpoint.
pub const AVAILABLE_KNOWLEDGE_INGEST_FORMATS: [&str; 3] = [
    KNOWLEDGE_FORMAT_TEXT,
    KNOWLEDGE_FORMAT_MARKDOWN,
    KNOWLEDGE_FORMAT_JSON,
];
/// Ingest-job status: accepted and waiting to start.
pub const KNOWLEDGE_INGEST_STATUS_QUEUED: &str = "queued";
/// Ingest-job status: currently chunking.
pub const KNOWLEDGE_INGEST_STATUS_RUNNING: &str = "running";
/// Ingest-job status: finished successfully; chunks were replaced atomically.
pub const KNOWLEDGE_INGEST_STATUS_SUCCEEDED: &str = "succeeded";
/// Ingest-job status: failed; old chunks were kept and the job may be retried.
pub const KNOWLEDGE_INGEST_STATUS_FAILED: &str = "failed";
/// Chunk-search mode wire value: `LIKE` substring matching.
pub const KNOWLEDGE_SEARCH_MODE_KEYWORD: &str = "keyword";
/// Chunk-search mode wire value: FTS5 when available, otherwise `LIKE`.
pub const KNOWLEDGE_SEARCH_MODE_CHUNK: &str = "chunk";
/// Chunk-search mode wire value: reciprocal-rank fusion of FTS5 and `LIKE`.
pub const KNOWLEDGE_SEARCH_MODE_HYBRID: &str = "hybrid";
/// Search backend wire value: SQLite `LIKE`.
pub const KNOWLEDGE_SEARCH_BACKEND_LIKE: &str = "like";
/// Search backend wire value: SQLite FTS5.
pub const KNOWLEDGE_SEARCH_BACKEND_FTS5: &str = "fts5";
/// Search backend wire value: reciprocal-rank fusion over FTS5 and `LIKE`.
pub const KNOWLEDGE_SEARCH_BACKEND_FTS5_LIKE: &str = "fts5+like";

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

/// Chunk-level retrieval mode accepted by `POST /v1/knowledge/search`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum KnowledgeSearchMode {
    /// Case-insensitive substring matching with SQLite `LIKE`.
    Keyword,
    /// FTS5 when the SQLite build and query support it, otherwise `LIKE`.
    Chunk,
    /// FTS5 and `LIKE` candidates merged with reciprocal-rank fusion (or `LIKE` only).
    Hybrid,
}

impl KnowledgeSearchMode {
    /// All modes in display order.
    pub const ALL: [Self; 3] = [Self::Keyword, Self::Chunk, Self::Hybrid];

    /// Wire value of the mode (`keyword`, `chunk` or `hybrid`).
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Keyword => KNOWLEDGE_SEARCH_MODE_KEYWORD,
            Self::Chunk => KNOWLEDGE_SEARCH_MODE_CHUNK,
            Self::Hybrid => KNOWLEDGE_SEARCH_MODE_HYBRID,
        }
    }

    /// Parse a mode name, ignoring surrounding whitespace and ASCII case.
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            KNOWLEDGE_SEARCH_MODE_KEYWORD => Some(Self::Keyword),
            KNOWLEDGE_SEARCH_MODE_CHUNK => Some(Self::Chunk),
            KNOWLEDGE_SEARCH_MODE_HYBRID => Some(Self::Hybrid),
            _ => None,
        }
    }
}

impl Default for KnowledgeSearchMode {
    fn default() -> Self {
        Self::Hybrid
    }
}

/// One ingestion (or re-ingestion) job for a document.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KnowledgeIngestJob {
    /// Server-generated job id (`job_...`).
    pub id: String,
    /// Document whose chunks this job replaced.
    pub document_id: String,
    /// Knowledge base that owned the document.
    pub kb_id: String,
    /// `queued`, `running`, `succeeded` or `failed`.
    pub status: String,
    /// Total chunks produced (0 for queued / running / failed jobs).
    pub total_chunks: u32,
    /// Chunks processed so far (equal to `total_chunks` on success).
    pub processed_chunks: u32,
    /// Progress percentage in `0..=100` (100 on success, 0 on failure).
    pub progress: u32,
    /// Fixed, server-generated failure reason; never set for successful jobs.
    pub error: Option<String>,
    /// Creation time in Unix milliseconds.
    pub created_at: i64,
    /// Time the job started running, when it has started.
    pub started_at: Option<i64>,
    /// Time the job succeeded or failed, when it has finished.
    pub finished_at: Option<i64>,
    /// Last update time in Unix milliseconds.
    pub updated_at: i64,
}

impl KnowledgeIngestJob {
    /// Whether the job has finished (successfully or not).
    pub fn is_terminal(&self) -> bool {
        matches!(
            self.status.as_str(),
            KNOWLEDGE_INGEST_STATUS_SUCCEEDED | KNOWLEDGE_INGEST_STATUS_FAILED
        )
    }

    /// Whether the job finished successfully.
    pub fn is_succeeded(&self) -> bool {
        self.status == KNOWLEDGE_INGEST_STATUS_SUCCEEDED
    }

    /// Whether the job failed and may be retried.
    pub fn is_failed(&self) -> bool {
        self.status == KNOWLEDGE_INGEST_STATUS_FAILED
    }
}

/// One persisted text chunk of a document.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KnowledgeChunk {
    /// Server-generated chunk id (`chk_...`).
    pub id: String,
    /// Document that contains this chunk.
    pub document_id: String,
    /// Knowledge base that owns the document.
    pub kb_id: String,
    /// Zero-based position of the chunk within its document.
    pub chunk_index: u32,
    /// Verbatim chunk text (at most 800 characters).
    pub content: String,
    /// 16-character lowercase hexadecimal FNV-1a fingerprint of `content`.
    pub content_hash: String,
    /// Length of `content` in Unicode scalar values.
    pub char_count: u32,
    /// Length of `content` in UTF-8 bytes.
    pub byte_count: u32,
    /// Offset of this chunk in the document, in Unicode scalar values.
    pub char_offset: u32,
    /// Offset of this chunk in the document, in UTF-8 bytes.
    pub byte_offset: u32,
    /// Nearest preceding Markdown ATX heading, when any.
    pub heading: Option<String>,
    /// Creation time in Unix milliseconds.
    pub created_at: i64,
}

/// One page of a document's chunks, ordered by `chunk_index`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KnowledgeChunkPage {
    /// Chunks on this page.
    pub items: Vec<KnowledgeChunk>,
    /// Total chunks of the document.
    pub total: u64,
    /// Requested page size.
    pub limit: u32,
    /// Requested offset.
    pub offset: u32,
}

impl KnowledgeChunkPage {
    /// Whether another page exists after the chunks on this page.
    pub fn has_more(&self) -> bool {
        !self.items.is_empty() && u64::from(self.offset) + (self.items.len() as u64) < self.total
    }
}

/// One chunk-level search hit.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KnowledgeChunkSearchHit {
    /// Chunk id (`chk_...`).
    pub chunk_id: String,
    /// Document that contains the hit.
    pub document_id: String,
    /// Knowledge base that owns the document.
    pub kb_id: String,
    /// Title of the containing document.
    pub title: String,
    /// Zero-based chunk position within the document.
    pub chunk_index: u32,
    /// Nearest preceding Markdown ATX heading, when any.
    pub heading: Option<String>,
    /// Matching snippet cut from the chunk (up to 240 characters plus ellipses).
    pub snippet: String,
    /// Offset of the chunk in the document, in Unicode scalar values.
    pub char_offset: u32,
    /// Offset of the chunk in the document, in UTF-8 bytes.
    pub byte_offset: u32,
    /// Same value as `char_offset`; kept for clients that only read `offset`.
    pub offset: u32,
    /// Relevance score: term count for `LIKE`, `-bm25` for FTS5, RRF for hybrid.
    /// Scores from different modes are not comparable.
    pub score: f64,
    /// One-based rank within the full result set.
    pub rank: u64,
}

/// One page of chunk-level search hits.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KnowledgeChunkSearchPage {
    /// Hits on this page, ordered by relevance.
    pub items: Vec<KnowledgeChunkSearchHit>,
    /// Total matching chunks.
    pub total: u64,
    /// Requested page size.
    pub limit: u32,
    /// Requested offset.
    pub offset: u32,
    /// Server-normalized (trimmed) query.
    pub query: String,
    /// Mode actually used (`keyword`, `chunk` or `hybrid`).
    pub mode: String,
    /// Backend actually used (`like`, `fts5` or `fts5+like`).
    pub backend: String,
}

impl KnowledgeChunkSearchPage {
    /// Whether another page exists after the hits on this page.
    pub fn has_more(&self) -> bool {
        !self.items.is_empty() && u64::from(self.offset) + (self.items.len() as u64) < self.total
    }
}

/// Request for `POST /v1/knowledge/search` (chunk-level retrieval).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct KnowledgeChunkSearchQuery {
    /// Non-blank query, at most 200 characters and 8 whitespace-separated terms.
    pub query: String,
    /// Retrieval mode.
    pub mode: KnowledgeSearchMode,
    /// Optional knowledge-base id to restrict the search.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kb_id: Option<String>,
    /// Optional document id to restrict the search.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub doc_id: Option<String>,
    /// Page size (`1..=100`).
    pub limit: u32,
    /// Offset into the matching chunks.
    pub offset: u32,
}

impl KnowledgeChunkSearchQuery {
    /// Search all ingested chunks with the default page size.
    pub fn new(query: impl Into<String>, mode: KnowledgeSearchMode) -> Self {
        Self {
            query: query.into(),
            mode,
            kb_id: None,
            doc_id: None,
            limit: KNOWLEDGE_DEFAULT_PAGE_LIMIT,
            offset: 0,
        }
    }

    /// Change the retrieval mode.
    pub fn with_mode(mut self, mode: KnowledgeSearchMode) -> Self {
        self.mode = mode;
        self
    }

    /// Restrict the search to one knowledge base.
    pub fn with_kb_id(mut self, kb_id: impl Into<String>) -> Self {
        self.kb_id = Some(kb_id.into());
        self
    }

    /// Restrict the search to one document.
    pub fn with_doc_id(mut self, doc_id: impl Into<String>) -> Self {
        self.doc_id = Some(doc_id.into());
        self
    }

    /// Set the page size and offset.
    pub fn with_pagination(mut self, limit: u32, offset: u32) -> Self {
        self.limit = limit;
        self.offset = offset;
        self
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
