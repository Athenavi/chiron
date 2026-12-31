//! 知识库文档的真实分块、摄取任务与 chunk 级检索。
//!
//! 本模块是 `knowledge` 模块的增量切片，**不伪造**任何解析 / 向量 / 语义能力：
//! - 分块只针对已落库的 UTF-8 文本（含 Markdown / JSON 文本）：按字符上限切分，尽量在段落 /
//!   句子边界收尾，带字符重叠；每个 chunk 记录真实的字符 / 字节偏移、长度、内容指纹与
//!   所在（或之前最近的）Markdown 标题；
//! - 摄取任务（`ingest_jobs`）状态机为 `queued -> running -> succeeded | failed`；正文分块与
//!   chunk 替换、文档正文（如需更新）在同一个事务里完成，任何一步失败都整体回滚，旧 chunks
//!   保持不变，任务被置为 `failed` 并带上固定的错误文案（不保存 SQL / 底层错误细节）；
//! - 同一文档重复摄取 = **原子替换**全部旧 chunks（不清空任务历史）；文档 / 知识库删除时
//!   chunks 与 jobs 由外键 `ON DELETE CASCADE` 级联清理；
//! - 检索支持三种模式：
//!   * `keyword`：chunk 级 `LIKE` 子串匹配（全部查询词都必须出现；ASCII 大小写不敏感；
//!     中文按字面匹配，可靠可用）；
//!   * `chunk`：SQLite 编译了 FTS5 且查询词全部是 FTS 可分词词元时走 FTS5（BM25 排序，
//!     多词为 AND，双引号短语为连续词组），否则自动回退到 `LIKE`；响应里的 `backend`
//!     如实标明 `fts5` / `like`；
//!   * `hybrid`：同时取 FTS5 与 `LIKE` 两路排名，用倒数排名融合（RRF，k = 60）合并去重；
//!     FTS5 不可用或查询含中文等 FTS 弱项时只跑 `LIKE`，`backend` 为 `like`；
//! - 作用域永远是调用方的 `KnowledgeOwner`（认证用户 + 租户）：所有查询同时匹配
//!   `tenant_id` / `user_id`，不存在的 kb_id / doc_id / job_id 返回 `Ok(None)`（路由 404）；
//! - 没有 PDF / Office 解析、OCR、embedding、向量索引或 LLM 抽取。二进制或非 UTF-8 格式
//!   由上层按“不支持的媒体类型”拒绝，本模块不会为它们生成任何 chunk。

use std::cmp::Ordering;
use std::collections::HashMap;

use rusqlite::types::Value;
use rusqlite::{Connection, OptionalExtension, Row, params, params_from_iter};
use serde::{Deserialize, Serialize};

use crate::error::{StoreError, StoreResult};
use crate::knowledge::{
    KNOWLEDGE_DOCUMENT_CONTENT_MAX_BYTES, KNOWLEDGE_FORMAT_MARKDOWN, KNOWLEDGE_FORMAT_TEXT,
    KNOWLEDGE_SEARCH_MAX_TERMS, KnowledgeOwner, build_snippet, like_pattern, normalize_query,
    validate_id, validate_owner, validate_page,
};
use crate::store::{SqliteStore, new_id, now_ms};

/// 默认单 chunk 的最大字符数（按 Unicode 标量值计数）；正文上限 32 KiB 时最多约 47 个 chunk。
pub const KNOWLEDGE_CHUNK_MAX_CHARS: usize = 800;
/// 相邻 chunk 之间重叠的字符数（实际重叠可能因自然边界收尾而小于该值）。
pub const KNOWLEDGE_CHUNK_OVERLAP_CHARS: usize = 100;
/// 单篇文档允许生成的最大 chunk 数（防御异常输入，正常 32 KiB 文本远达不到）。
pub const KNOWLEDGE_CHUNK_MAX_PER_DOCUMENT: usize = 1024;
/// Markdown 标题允许的最大字符数。
pub const KNOWLEDGE_HEADING_MAX_CHARS: usize = 200;
/// 摄取任务错误文案的最大字符数。
pub const KNOWLEDGE_INGEST_ERROR_MAX_CHARS: usize = 500;
/// 摄取任务状态：已排队。
pub const KNOWLEDGE_INGEST_STATUS_QUEUED: &str = "queued";
/// 摄取任务状态：运行中。
pub const KNOWLEDGE_INGEST_STATUS_RUNNING: &str = "running";
/// 摄取任务状态：成功。
pub const KNOWLEDGE_INGEST_STATUS_SUCCEEDED: &str = "succeeded";
/// 摄取任务状态：失败（可重试）。
pub const KNOWLEDGE_INGEST_STATUS_FAILED: &str = "failed";
/// hybrid 模式每一路候选列表最多扫描的 chunk 数（RRF 合并在内存里完成）。
pub const KNOWLEDGE_HYBRID_CANDIDATE_LIMIT: usize = 10_000;
/// 摄取时明确不支持的二进制 / Office 文档格式（没有解析依赖，绝不伪造）。
pub const KNOWLEDGE_UNSUPPORTED_BINARY_FORMATS: [&str; 13] = [
    "pdf", "doc", "docx", "xls", "xlsx", "ppt", "pptx", "odt", "ods", "odp", "rtf", "epub",
    "binary",
];
/// 摄取时按文件名后缀识别的二进制 / Office 文档扩展名（小写，不含点）。
pub const KNOWLEDGE_UNSUPPORTED_BINARY_EXTENSIONS: [&str; 12] = [
    "pdf", "doc", "docx", "xls", "xlsx", "ppt", "pptx", "odt", "ods", "odp", "rtf", "epub",
];

/// 一个真实切出的文本分块（尚未落库）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KnowledgeTextChunk {
    /// 分块原文（字符切片，不 trim）。
    pub content: String,
    /// 在文档正文中的字符偏移（Unicode 标量值计数）。
    pub char_offset: u32,
    /// 在文档正文中的字节偏移（UTF-8 字节）。
    pub byte_offset: u32,
    /// 字符数。
    pub char_count: u32,
    /// UTF-8 字节数。
    pub byte_count: u32,
    /// 内容指纹：FNV-1a 64 位的 16 位十六进制文本（确定性，非加密摘要）。
    pub content_hash: String,
    /// 所在或之前最近的 Markdown ATX 标题文本（最多 200 字符）。
    pub heading: Option<String>,
}

/// 落库后的一个 chunk。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KnowledgeChunk {
    /// chunk id（`chk_` 前缀）。
    pub id: String,
    /// 所属文档 id。
    pub document_id: String,
    /// 所属知识库 id。
    pub kb_id: String,
    /// 文档内从 0 开始的顺序号。
    pub chunk_index: u32,
    /// 分块原文。
    pub content: String,
    /// 内容指纹（FNV-1a 64 位十六进制）。
    pub content_hash: String,
    /// 字符数。
    pub char_count: u32,
    /// UTF-8 字节数。
    pub byte_count: u32,
    /// 在文档正文中的字符偏移。
    pub char_offset: u32,
    /// 在文档正文中的字节偏移。
    pub byte_offset: u32,
    /// 所在或之前最近的 Markdown 标题。
    pub heading: Option<String>,
    /// 创建时间（Unix 毫秒）。
    pub created_at: i64,
}

/// chunk 分页结果（按 `chunk_index ASC`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KnowledgeChunkPage {
    /// 当前页 chunks。
    pub items: Vec<KnowledgeChunk>,
    /// 该文档的 chunk 总数。
    pub total: u64,
    /// 本次请求的每页条数。
    pub limit: u32,
    /// 本次请求的偏移量。
    pub offset: u32,
}

impl KnowledgeChunkPage {
    /// 是否还有下一页。
    pub fn has_more(&self) -> bool {
        !self.items.is_empty() && u64::from(self.offset) + (self.items.len() as u64) < self.total
    }
}

/// 一条 chunk 级检索命中。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KnowledgeChunkSearchHit {
    /// 命中的 chunk id。
    pub chunk_id: String,
    /// 文档 id。
    pub document_id: String,
    /// 所属知识库 id。
    pub kb_id: String,
    /// 文档标题（与命中 chunk 同属一个 `(tenant, user)`，不会跨作用域泄漏）。
    pub title: String,
    /// chunk 在文档内的顺序号。
    pub chunk_index: u32,
    /// 所在或之前最近的 Markdown 标题。
    pub heading: Option<String>,
    /// 从 chunk 正文截取的命中片段（最多 240 字符，含省略号）。
    pub snippet: String,
    /// chunk 在文档正文中的字符偏移（不是 snippet 的偏移）。
    pub char_offset: u32,
    /// chunk 在文档正文中的字节偏移。
    pub byte_offset: u32,
    /// chunk 在文档正文中的字符偏移（`charOffset` 的别名；按 `offset` 消费的客户端可直接使用）。
    pub offset: u32,
    /// 相关性分数：`keyword`/`like` 为查询词出现次数之和；`fts5` 为 `-bm25`（越大越相关）；
    /// `hybrid` 为 RRF 分数（越大越相关）。不同模式之间不可直接比较。
    pub score: f64,
    /// 全结果集中的 1 起始排名（`offset + 页内序号 + 1`）。
    pub rank: u64,
}

/// chunk 级检索分页结果。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KnowledgeChunkSearchPage {
    /// 命中的 chunks（按相关性，再按 chunk_index 排序）。
    pub items: Vec<KnowledgeChunkSearchHit>,
    /// 匹配的 chunk 总数（hybrid 在候选池内去重后计数）。
    pub total: u64,
    /// 本次请求的每页条数。
    pub limit: u32,
    /// 本次请求的偏移量。
    pub offset: u32,
    /// 服务端规范化（trim）后的查询串。
    pub query: String,
    /// 实际使用的检索模式名（`keyword` / `chunk` / `hybrid`）。
    pub mode: String,
    /// 实际使用的检索后端：`fts5`、`like` 或 `fts5+like`。
    pub backend: String,
}

impl KnowledgeChunkSearchPage {
    /// 是否还有下一页。
    pub fn has_more(&self) -> bool {
        !self.items.is_empty() && u64::from(self.offset) + (self.items.len() as u64) < self.total
    }
}

/// chunk 级检索模式。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KnowledgeSearchMode {
    /// 仅 `LIKE` 子串匹配。
    Keyword,
    /// FTS5（可用且适合该查询时），否则 `LIKE`。
    Chunk,
    /// FTS5 + `LIKE` 的倒数排名融合，FTS5 不可用时退化为 `LIKE`。
    Hybrid,
}

impl KnowledgeSearchMode {
    /// 解析 `mode` 查询参数（大小写不敏感）；未知取值返回 `None`。
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "keyword" => Some(Self::Keyword),
            "chunk" => Some(Self::Chunk),
            "hybrid" => Some(Self::Hybrid),
            _ => None,
        }
    }

    /// 模式的稳定名称。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Keyword => "keyword",
            Self::Chunk => "chunk",
            Self::Hybrid => "hybrid",
        }
    }
}

/// 一次摄取任务。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KnowledgeIngestJob {
    /// 任务 id（`job_` 前缀）。
    pub id: String,
    /// 被摄取的文档 id。
    pub document_id: String,
    /// 文档所属知识库 id。
    pub kb_id: String,
    /// 状态：`queued` / `running` / `succeeded` / `failed`。
    pub status: String,
    /// 本次分出的 chunk 总数（失败且回滚时为 0，旧 chunks 未变）。
    pub total_chunks: u32,
    /// 已处理的 chunk 数（成功时等于 `total_chunks`，失败时为 0）。
    pub processed_chunks: u32,
    /// 进度百分比（0..=100；成功 100，失败 0）。
    pub progress: u32,
    /// 失败原因（固定文案，不含 SQL / 底层细节）；成功或运行中为 `None`。
    pub error: Option<String>,
    /// 创建时间（Unix 毫秒）。
    pub created_at: i64,
    /// 开始运行时间。
    pub started_at: Option<i64>,
    /// 结束时间（成功或失败）。
    pub finished_at: Option<i64>,
    /// 最近更新时间。
    pub updated_at: i64,
}

/// 摄取时可选的正文上传：用新的 UTF-8 文本替换文档正文再分块。
///
/// `format` 可取 `text` / `markdown` / `json`；`json` 按纯文本分块并落库为 `text`
/// （文档表只支持 `text` / `markdown`），不会做 JSON 结构感知的切分。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KnowledgeIngestContent {
    /// 新的文档正文（UTF-8，非空，≤ 32 KiB，不含 NUL）。
    pub content: String,
    /// 可选格式；`None` 表示沿用文档当前格式。
    pub format: Option<String>,
}

/// 是否为没有解析依赖、必须明确拒绝的二进制 / Office 文档格式。
pub fn is_unsupported_binary_format(raw: &str) -> bool {
    let trimmed = raw.trim().trim_start_matches('.').to_ascii_lowercase();
    KNOWLEDGE_UNSUPPORTED_BINARY_FORMATS.contains(&trimmed.as_str())
}

/// 文件名后缀是否为没有解析依赖的二进制 / Office 文档。
pub fn is_unsupported_binary_filename(filename: &str) -> bool {
    let extension = filename
        .rsplit('.')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    !extension.is_empty() && KNOWLEDGE_UNSUPPORTED_BINARY_EXTENSIONS.contains(&extension.as_str())
}

/// 正文是否明显是 PDF / ZIP 容器 / OLE（Office 旧格式）等二进制负载，或是不可作为文本的 NUL。
pub fn looks_like_binary_document(content: &str) -> bool {
    content.contains('\0')
        || content.starts_with("%PDF-")
        || content.starts_with("PK\u{3}\u{4}")
        || content.starts_with("\u{d0}\u{cf}\u{11}\u{e0}")
}

/// 对一段 UTF-8 文本做确定性分块。
///
/// - 以 Unicode 标量值（`char`）计数，单 chunk 不超过 `max_chars`；接近上限时优先在换行 /
///   句末标点处收尾（不低于窗口一半的位置），否则硬切；
/// - 相邻 chunk 重叠 `overlap_chars`（若自然边界使 chunk 变短，实际重叠可能更小；始终保证
///   向前推进）；纯空白切片会被跳过；
/// - `char_offset` / `byte_offset` 是切片在原文中的真实位置，可由原文按偏移精确还原；
/// - `heading` 取 chunk 起点所在行或之前最近的 Markdown ATX 标题（`#` 1..=6 个后接空格）；
/// - 相同输入与参数总是得到相同结果（`content_hash` 为 FNV-1a 64 位十六进制）。
pub fn chunk_knowledge_content(
    content: &str,
    max_chars: usize,
    overlap_chars: usize,
) -> StoreResult<Vec<KnowledgeTextChunk>> {
    if content.trim().is_empty() {
        return Err(StoreError::InvalidInput(
            "knowledge document content must not be blank".to_owned(),
        ));
    }
    if content.len() > KNOWLEDGE_DOCUMENT_CONTENT_MAX_BYTES {
        return Err(StoreError::InvalidInput(format!(
            "knowledge document content must be at most {KNOWLEDGE_DOCUMENT_CONTENT_MAX_BYTES} bytes"
        )));
    }
    if content.contains('\0') {
        return Err(StoreError::InvalidInput(
            "knowledge document content must not contain NUL".to_owned(),
        ));
    }
    if max_chars == 0 {
        return Err(StoreError::InvalidInput(
            "knowledge chunk max_chars must be positive".to_owned(),
        ));
    }
    if overlap_chars >= max_chars {
        return Err(StoreError::InvalidInput(
            "knowledge chunk overlap must be smaller than max_chars".to_owned(),
        ));
    }

    let chars: Vec<char> = content.chars().collect();
    // 前缀字节偏移：byte_offsets[i] = 前 i 个字符的 UTF-8 字节数。
    let mut byte_offsets: Vec<usize> = Vec::with_capacity(chars.len() + 1);
    byte_offsets.push(0);
    for ch in &chars {
        let previous = *byte_offsets.last().unwrap_or(&0);
        byte_offsets.push(previous + ch.len_utf8());
    }

    let mut chunks: Vec<KnowledgeTextChunk> = Vec::new();
    let mut start = 0usize;
    while start < chars.len() {
        let mut end = (start + max_chars).min(chars.len());
        if end < chars.len() {
            // 尽量在窗口后半段的自然边界收尾；找不到时保留硬切结果。
            let floor = start + (max_chars / 2).max(1);
            let mut position = end;
            while position > floor {
                if is_natural_break(chars[position - 1]) {
                    end = position;
                    break;
                }
                position -= 1;
            }
        }
        let slice: String = chars[start..end].iter().collect();
        if !slice.trim().is_empty() {
            if chunks.len() >= KNOWLEDGE_CHUNK_MAX_PER_DOCUMENT {
                return Err(StoreError::InvalidInput(format!(
                    "knowledge document produces more than {KNOWLEDGE_CHUNK_MAX_PER_DOCUMENT} chunks"
                )));
            }
            chunks.push(KnowledgeTextChunk {
                content_hash: content_fingerprint(&slice),
                char_offset: u32::try_from(start).map_err(|_| {
                    StoreError::InvalidInput("knowledge chunk char offset out of range".to_owned())
                })?,
                byte_offset: u32::try_from(byte_offsets[start]).map_err(|_| {
                    StoreError::InvalidInput("knowledge chunk byte offset out of range".to_owned())
                })?,
                char_count: u32::try_from(end - start).map_err(|_| {
                    StoreError::InvalidInput("knowledge chunk char count out of range".to_owned())
                })?,
                byte_count: u32::try_from(byte_offsets[end] - byte_offsets[start]).map_err(
                    |_| {
                        StoreError::InvalidInput(
                            "knowledge chunk byte count out of range".to_owned(),
                        )
                    },
                )?,
                heading: heading_before(content, start),
                content: slice,
            });
        }
        if end >= chars.len() {
            break;
        }
        let overlapped = end.saturating_sub(overlap_chars);
        let next = if overlapped <= start {
            start + 1
        } else {
            overlapped
        };
        start = next.min(chars.len());
    }
    if chunks.is_empty() {
        return Err(StoreError::InvalidInput(
            "knowledge document produced no chunks".to_owned(),
        ));
    }
    Ok(chunks)
}

fn is_natural_break(ch: char) -> bool {
    matches!(
        ch,
        '\n' | '。' | '！' | '？' | '；' | '，' | '.' | '!' | '?' | ';' | ','
    )
}

fn heading_before(content: &str, char_limit: usize) -> Option<String> {
    let mut offset = 0usize;
    let mut latest: Option<String> = None;
    for line in content.split_inclusive('\n') {
        let line_start = offset;
        offset += line.chars().count();
        if line_start > char_limit {
            break;
        }
        let trimmed = line.trim_start();
        let hashes = trimmed.chars().take_while(|ch| *ch == '#').count();
        if !(1..=6).contains(&hashes) {
            continue;
        }
        let rest = &trimmed[hashes..];
        let Some(text) = rest.strip_prefix(' ') else {
            continue;
        };
        let text = text.trim();
        if text.is_empty() {
            continue;
        }
        latest = Some(text.chars().take(KNOWLEDGE_HEADING_MAX_CHARS).collect());
    }
    latest
}

/// 内容指纹：FNV-1a 64 位（确定性、无外部依赖；不是加密摘要）。
fn content_fingerprint(content: &str) -> String {
    const OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
    const PRIME: u64 = 0x0000_0100_0000_01b3;
    let mut hash = OFFSET_BASIS;
    for byte in content.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(PRIME);
    }
    format!("{hash:016x}")
}

/// 解析后的查询词：空白分隔；双引号内的空白属于同一个短语；最多 8 个词。
fn parse_search_terms(query: &str) -> StoreResult<Vec<String>> {
    let mut terms: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut in_quotes = false;
    for ch in query.chars() {
        match ch {
            '"' => in_quotes = !in_quotes,
            ch if ch.is_whitespace() && !in_quotes => {
                if !current.is_empty() {
                    terms.push(std::mem::take(&mut current));
                }
            }
            ch => current.push(ch),
        }
    }
    if in_quotes {
        return Err(StoreError::InvalidInput(
            "knowledge search query has an unterminated quote".to_owned(),
        ));
    }
    if !current.is_empty() {
        terms.push(current);
    }
    if terms.is_empty() {
        return Err(StoreError::InvalidInput(
            "knowledge search query must not be blank".to_owned(),
        ));
    }
    if terms.len() > KNOWLEDGE_SEARCH_MAX_TERMS {
        return Err(StoreError::InvalidInput(format!(
            "knowledge search query must have at most {KNOWLEDGE_SEARCH_MAX_TERMS} terms"
        )));
    }
    if terms.iter().any(|term| term.trim().is_empty()) {
        return Err(StoreError::InvalidInput(
            "knowledge search query must not contain blank phrases".to_owned(),
        ));
    }
    Ok(terms)
}

/// 一个查询词是否能被 FTS5 的 `unicode61` 分词器可靠匹配（纯 ASCII 词元 / 词组）。
///
/// 中文（以及其它非 ASCII 文本）在 `unicode61` 下通常整个连续片段是一个词元，子串查询
/// 会漏检；这里诚实返回 `false`，让调用方回退到 `LIKE` 子串匹配。
fn fts_term_supported(term: &str) -> bool {
    term.chars().any(|ch| ch.is_ascii_alphanumeric())
        && term.chars().all(|ch| {
            ch.is_ascii_alphanumeric()
                || ch.is_ascii_whitespace()
                || matches!(ch, '-' | '_' | '\'' | '.' | ',' | ':' | '/' | '+' | '#')
        })
}

fn fts_query_supported(terms: &[String]) -> bool {
    terms.iter().all(|term| fts_term_supported(term))
}

/// 把查询词拼成 FTS5 MATCH 表达式：每个词作为带引号的短语，词之间 AND。
/// 查询词里的双引号已在解析阶段剥离，这里再转义一次以防穿透 FTS 语法。
fn fts_match_expression(terms: &[String]) -> String {
    terms
        .iter()
        .map(|term| format!("\"{}\"", term.replace('"', "\"\"")))
        .collect::<Vec<_>>()
        .join(" AND ")
}

// ---------------------------------------------------------------------------
// 仓储调用
// ---------------------------------------------------------------------------

const CHUNK_COLUMNS: &str = "c.id, c.doc_id, c.kb_id, c.chunk_index, c.content, c.content_hash, c.char_count, c.byte_count, c.char_offset, c.byte_offset, c.heading, c.created_at";
const JOB_COLUMNS: &str = "id, doc_id, kb_id, status, total_chunks, processed_chunks, progress, error, created_at, started_at, finished_at, updated_at";
const CHUNK_JOIN: &str = " FROM knowledge_chunks c JOIN knowledge_documents d ON d.id = c.doc_id";
const FTS_JOIN: &str = " FROM knowledge_chunks_fts JOIN knowledge_chunks c ON c.rowid = knowledge_chunks_fts.rowid JOIN knowledge_documents d ON d.id = c.doc_id";

/// 可选 FTS5 索引对象（外部内容表 + 同步触发器）。创建失败（未编译 FTS5）时调用方回退 LIKE。
const FTS_OBJECTS: &str = "
CREATE VIRTUAL TABLE IF NOT EXISTS knowledge_chunks_fts USING fts5(
    content,
    content='knowledge_chunks',
    content_rowid='rowid',
    tokenize='unicode61'
);
CREATE TRIGGER IF NOT EXISTS knowledge_chunks_fts_ai AFTER INSERT ON knowledge_chunks BEGIN
    INSERT INTO knowledge_chunks_fts(rowid, content) VALUES (new.rowid, new.content);
END;
CREATE TRIGGER IF NOT EXISTS knowledge_chunks_fts_ad AFTER DELETE ON knowledge_chunks BEGIN
    INSERT INTO knowledge_chunks_fts(knowledge_chunks_fts, rowid, content)
        VALUES ('delete', old.rowid, old.content);
END;
CREATE TRIGGER IF NOT EXISTS knowledge_chunks_fts_au AFTER UPDATE OF content ON knowledge_chunks BEGIN
    INSERT INTO knowledge_chunks_fts(knowledge_chunks_fts, rowid, content)
        VALUES ('delete', old.rowid, old.content);
    INSERT INTO knowledge_chunks_fts(rowid, content) VALUES (new.rowid, new.content);
END;
";

/// 尽力创建可选的 FTS5 索引与同步触发器；返回是否可用。
///
/// 以 SAVEPOINT 包住全部对象，任何一步失败都整体回滚并返回 `false`（不留半套触发器）。
/// 新建索引表时对已有 chunks 做一次 `rebuild`；索引对象不属于版本化 schema。
pub(crate) fn ensure_knowledge_fts(conn: &Connection) -> bool {
    let existed: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'knowledge_chunks_fts')",
            [],
            |row| row.get::<_, i64>(0),
        )
        .map(|value| value == 1)
        .unwrap_or(false);
    if conn.execute_batch("SAVEPOINT knowledge_fts_init;").is_err() {
        return false;
    }
    if conn.execute_batch(FTS_OBJECTS).is_err() {
        let _ = conn.execute_batch("ROLLBACK TO knowledge_fts_init; RELEASE knowledge_fts_init;");
        return false;
    }
    if !existed {
        let _ = conn.execute_batch(
            "INSERT INTO knowledge_chunks_fts(knowledge_chunks_fts) VALUES('rebuild');",
        );
    }
    if conn.execute_batch("RELEASE knowledge_fts_init;").is_err() {
        return false;
    }
    true
}

/// FTS5 索引是否就绪；表或任一同步触发器缺失时尝试补齐（必要时重建索引）。
fn knowledge_fts_ready(conn: &Connection) -> bool {
    let objects: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master
             WHERE (type = 'table' AND name = 'knowledge_chunks_fts')
                OR (type = 'trigger' AND name IN
                    ('knowledge_chunks_fts_ai', 'knowledge_chunks_fts_ad', 'knowledge_chunks_fts_au'))",
            [],
            |row| row.get(0),
        )
        .unwrap_or(0);
    if objects == 4 {
        return true;
    }
    if !ensure_knowledge_fts(conn) {
        return false;
    }
    // 补齐前可能已有 chunks 未被索引（例如触发器曾被手工删除），统一重建一次。
    conn.execute_batch("INSERT INTO knowledge_chunks_fts(knowledge_chunks_fts) VALUES('rebuild');")
        .is_ok()
}

impl SqliteStore {
    /// 当前 SQLite 连接是否可以使用 FTS5 chunk 检索（否则检索自动回退到 LIKE）。
    pub fn knowledge_fts_available(&self) -> StoreResult<bool> {
        let conn = self.lock()?;
        Ok(knowledge_fts_ready(&conn))
    }

    /// 摄取（或重新摄取）当前 owner 下的一篇文档。
    ///
    /// - `upload: Some(...)` 时先用新正文 / 格式原子替换文档正文再分块；`None` 时分块已有正文；
    /// - 成功返回最终任务（`status = succeeded`，进度 100，含真实 chunk 数）；文档 / 归属不存在
    ///   或属于他人时返回 `Ok(None)`（不创建任务、不写 chunks）；
    /// - 同一文档重复摄取会**原子替换**全部旧 chunks，历史任务保留；正文分块与插入失败时整体
    ///   回滚（旧 chunks 与旧正文保持不变），任务记录为 `failed` 并带上固定错误文案，然后返回
    ///   原始错误，调用方可稍后重试；
    /// - 输入非法（空正文、超限、含 NUL、未知格式）返回 `StoreError::InvalidInput`，不创建任务。
    pub fn ingest_knowledge_document(
        &self,
        owner: &KnowledgeOwner,
        doc_id: &str,
        upload: Option<KnowledgeIngestContent>,
    ) -> StoreResult<Option<KnowledgeIngestJob>> {
        validate_owner(owner)?;
        validate_id(doc_id, "knowledge document id")?;
        let upload = match upload {
            None => None,
            Some(upload) => {
                validate_ingest_content(&upload.content)?;
                let format = normalize_ingest_format(upload.format.as_deref())?;
                Some((upload.content, format))
            }
        };

        let mut conn = self.lock()?;
        let now = now_ms();
        let job_id = format!("job_{}", new_id());

        // 阶段 1：确认文档属于当前 owner，落一条 queued 任务并提交。
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let scope: Option<(String, i64, String)> = tx
            .query_row(
                "SELECT kb_id, tenant_id, user_id FROM knowledge_documents
                 WHERE id = ?1 AND tenant_id = ?2 AND user_id = ?3",
                params![doc_id, owner.tenant_id(), owner.user_id()],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?;
        let Some((kb_id, tenant_id, user_id)) = scope else {
            return Ok(None);
        };
        tx.execute(
            "INSERT INTO ingest_jobs
                (id, doc_id, kb_id, tenant_id, user_id, status, total_chunks, processed_chunks,
                 progress, error, created_at, started_at, finished_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, 0, 0, 0, NULL, ?7, NULL, NULL, ?7)",
            params![
                job_id,
                doc_id,
                kb_id,
                tenant_id,
                user_id,
                KNOWLEDGE_INGEST_STATUS_QUEUED,
                now
            ],
        )?;
        tx.commit()?;

        // 阶段 2：running -> 原子替换 chunks（以及可选正文更新）-> succeeded。
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let started_at = now_ms();
        let marked = tx.execute(
            "UPDATE ingest_jobs
             SET status = ?1, started_at = ?2, updated_at = ?2
             WHERE id = ?3 AND tenant_id = ?4 AND user_id = ?5 AND status = ?6",
            params![
                KNOWLEDGE_INGEST_STATUS_RUNNING,
                started_at,
                job_id,
                owner.tenant_id(),
                owner.user_id(),
                KNOWLEDGE_INGEST_STATUS_QUEUED
            ],
        )?;
        if marked == 0 {
            return Err(StoreError::InvalidInput(
                "knowledge ingest job could not start".to_owned(),
            ));
        }
        let outcome: StoreResult<()> = (|| {
            let current: (String, String) = tx.query_row(
                "SELECT content, format FROM knowledge_documents
                 WHERE id = ?1 AND tenant_id = ?2 AND user_id = ?3",
                params![doc_id, owner.tenant_id(), owner.user_id()],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?;
            let (content, format) = match &upload {
                Some((content, format)) => (
                    content.clone(),
                    format.clone().unwrap_or_else(|| current.1.clone()),
                ),
                None => current,
            };
            validate_ingest_content(&content)?;
            // 库中 format 只允许 text / markdown；这里再兜底一次，避免损坏行被当成新格式写回。
            if format != KNOWLEDGE_FORMAT_TEXT && format != KNOWLEDGE_FORMAT_MARKDOWN {
                return Err(StoreError::InvalidInput(
                    "knowledge document format must be `markdown` or `text`".to_owned(),
                ));
            }
            let chunks = chunk_knowledge_content(
                &content,
                KNOWLEDGE_CHUNK_MAX_CHARS,
                KNOWLEDGE_CHUNK_OVERLAP_CHARS,
            )?;

            if let Some((content, _)) = &upload {
                // 正文更新与 chunk 替换、任务成功在同一事务内；失败会一起回滚。
                tx.execute(
                    "UPDATE knowledge_documents
                     SET content = ?1, format = ?2, updated_at = MAX(?3, updated_at + 1)
                     WHERE id = ?4 AND tenant_id = ?5 AND user_id = ?6",
                    params![
                        content,
                        &format,
                        now_ms(),
                        doc_id,
                        owner.tenant_id(),
                        owner.user_id()
                    ],
                )?;
            }
            tx.execute(
                "DELETE FROM knowledge_chunks WHERE doc_id = ?1 AND tenant_id = ?2 AND user_id = ?3",
                params![doc_id, owner.tenant_id(), owner.user_id()],
            )?;
            let created_at = now_ms();
            for (index, chunk) in chunks.iter().enumerate() {
                let chunk_id = format!("chk_{}", new_id());
                tx.execute(
                    "INSERT INTO knowledge_chunks
                        (id, doc_id, kb_id, tenant_id, user_id, chunk_index, content, content_hash,
                         char_count, byte_count, char_offset, byte_offset, heading, created_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
                    params![
                        chunk_id,
                        doc_id,
                        kb_id,
                        tenant_id,
                        user_id,
                        index as i64,
                        chunk.content,
                        chunk.content_hash,
                        i64::from(chunk.char_count),
                        i64::from(chunk.byte_count),
                        i64::from(chunk.char_offset),
                        i64::from(chunk.byte_offset),
                        chunk.heading,
                        created_at
                    ],
                )?;
            }
            let finished_at = now_ms();
            tx.execute(
                "UPDATE ingest_jobs
                 SET status = ?1, total_chunks = ?2, processed_chunks = ?2, progress = 100,
                     error = NULL, finished_at = ?3, updated_at = ?3
                 WHERE id = ?4 AND tenant_id = ?5 AND user_id = ?6 AND status = ?7",
                params![
                    KNOWLEDGE_INGEST_STATUS_SUCCEEDED,
                    chunks.len() as i64,
                    finished_at,
                    job_id,
                    owner.tenant_id(),
                    owner.user_id(),
                    KNOWLEDGE_INGEST_STATUS_RUNNING
                ],
            )?;
            Ok(())
        })();
        match outcome {
            Ok(()) => {
                tx.commit()?;
            }
            Err(error) => {
                // 丢弃事务 = 回滚 chunks / 正文 / 任务状态的改动；旧 chunks 保持不变。
                drop(tx);
                let failed_message = ingest_error_message(&error);
                let finished_at = now_ms();
                let _ = conn.execute(
                    "UPDATE ingest_jobs
                     SET status = ?1, total_chunks = 0, processed_chunks = 0, progress = 0,
                         error = ?2, started_at = COALESCE(started_at, ?3),
                         finished_at = ?3, updated_at = ?3
                     WHERE id = ?4 AND tenant_id = ?5 AND user_id = ?6
                       AND status IN (?7, ?8)",
                    params![
                        KNOWLEDGE_INGEST_STATUS_FAILED,
                        failed_message,
                        finished_at,
                        job_id,
                        owner.tenant_id(),
                        owner.user_id(),
                        KNOWLEDGE_INGEST_STATUS_RUNNING,
                        KNOWLEDGE_INGEST_STATUS_QUEUED
                    ],
                );
                return Err(error);
            }
        }
        let job = query_job(&conn, owner, &job_id)?;
        Ok(job)
    }

    /// 读取一篇文档最近一次的摄取任务；文档不存在 / 属于他人或从未摄取时返回 `Ok(None)`。
    pub fn latest_knowledge_ingest_job(
        &self,
        owner: &KnowledgeOwner,
        doc_id: &str,
    ) -> StoreResult<Option<KnowledgeIngestJob>> {
        validate_owner(owner)?;
        validate_id(doc_id, "knowledge document id")?;
        let conn = self.lock()?;
        let exists: bool = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM knowledge_documents WHERE id = ?1 AND tenant_id = ?2 AND user_id = ?3)",
                params![doc_id, owner.tenant_id(), owner.user_id()],
                |row| row.get::<_, i64>(0),
            )
            .map(|value| value == 1)?;
        if !exists {
            return Ok(None);
        }
        let sql = format!(
            "SELECT {JOB_COLUMNS} FROM ingest_jobs
             WHERE doc_id = ?1 AND tenant_id = ?2 AND user_id = ?3
             ORDER BY created_at DESC, id DESC LIMIT 1"
        );
        Ok(conn
            .query_row(
                &sql,
                params![doc_id, owner.tenant_id(), owner.user_id()],
                knowledge_ingest_job_from_row,
            )
            .optional()?)
    }

    /// 按任务 id 读取当前 owner 的摄取任务；不存在或属于他人 / 其它租户时返回 `Ok(None)`。
    pub fn get_knowledge_ingest_job(
        &self,
        owner: &KnowledgeOwner,
        job_id: &str,
    ) -> StoreResult<Option<KnowledgeIngestJob>> {
        validate_owner(owner)?;
        validate_id(job_id, "knowledge ingest job id")?;
        let conn = self.lock()?;
        query_job(&conn, owner, job_id)
    }

    /// 分页列出当前 owner 一篇文档的 chunks（按 `chunk_index ASC`）。
    ///
    /// 文档不存在或属于他人时返回 `Ok(None)`；尚未摄取的文档返回空页（`total = 0`）。
    pub fn list_knowledge_chunks(
        &self,
        owner: &KnowledgeOwner,
        doc_id: &str,
        limit: u32,
        offset: u32,
    ) -> StoreResult<Option<KnowledgeChunkPage>> {
        validate_owner(owner)?;
        validate_id(doc_id, "knowledge document id")?;
        validate_page(limit, offset)?;
        let mut conn = self.lock()?;
        let tx = conn.transaction()?;
        let exists: bool = tx
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM knowledge_documents WHERE id = ?1 AND tenant_id = ?2 AND user_id = ?3)",
                params![doc_id, owner.tenant_id(), owner.user_id()],
                |row| row.get::<_, i64>(0),
            )
            .map(|value| value == 1)?;
        if !exists {
            return Ok(None);
        }
        let sql = format!(
            "SELECT {CHUNK_COLUMNS}{CHUNK_JOIN}
             WHERE c.doc_id = ?1 AND c.tenant_id = ?2 AND c.user_id = ?3
             ORDER BY c.chunk_index ASC, c.id ASC LIMIT ?4 OFFSET ?5"
        );
        let items = query_rows(
            &tx,
            &sql,
            &[
                Value::Text(doc_id.to_owned()),
                Value::Integer(owner.tenant_id()),
                Value::Text(owner.user_id().to_owned()),
                Value::Integer(i64::from(limit)),
                Value::Integer(i64::from(offset)),
            ],
            knowledge_chunk_from_row,
        )?;
        let total: i64 = tx.query_row(
            "SELECT COUNT(*) FROM knowledge_chunks WHERE doc_id = ?1 AND tenant_id = ?2 AND user_id = ?3",
            params![doc_id, owner.tenant_id(), owner.user_id()],
            |row| row.get(0),
        )?;
        tx.commit()?;
        Ok(Some(KnowledgeChunkPage {
            items,
            total: count_u64(total)?,
            limit,
            offset,
        }))
    }

    /// 对当前 owner 已摄取文档的 chunks 做真实检索。
    ///
    /// - `mode` 语义见模块文档；`query` 不能为空、≤ 200 字符、最多 8 个词（双引号可包短语）；
    /// - `kb_id` / `doc_id` 可选限定范围；不存在或属于他人 / 其它租户时返回 `Ok(None)`（404），
    ///   不泄漏任何 chunk 或标题；`doc_id` 存在但尚未摄取时返回空页；
    /// - 只检索**已摄取**文档的 chunks，未摄取文档不会出现在 chunk 级结果里（旧的文档级
    ///   `search_knowledge_documents` 仍覆盖全部文档）；
    /// - 没有命中返回 `Ok(Some(空页))`（`total = 0`）；输入 / 分页非法返回 `InvalidInput`；
    ///   存储或数据损坏按错误返回（fail-closed）。
    pub fn search_knowledge_chunks(
        &self,
        owner: &KnowledgeOwner,
        query: &str,
        kb_id: Option<&str>,
        doc_id: Option<&str>,
        mode: KnowledgeSearchMode,
        limit: u32,
        offset: u32,
    ) -> StoreResult<Option<KnowledgeChunkSearchPage>> {
        validate_owner(owner)?;
        validate_page(limit, offset)?;
        let trimmed = normalize_query(query)?;
        let terms = parse_search_terms(&trimmed)?;
        if let Some(kb_id) = kb_id {
            validate_id(kb_id, "knowledge base id")?;
        }
        if let Some(doc_id) = doc_id {
            validate_id(doc_id, "knowledge document id")?;
        }

        let mut conn = self.lock()?;
        let fts_ready = knowledge_fts_ready(&conn);
        let tx = conn.transaction()?;

        if let Some(kb_id) = kb_id {
            let found: bool = tx
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM knowledge_bases WHERE id = ?1 AND tenant_id = ?2 AND user_id = ?3)",
                    params![kb_id, owner.tenant_id(), owner.user_id()],
                    |row| row.get::<_, i64>(0),
                )
                .map(|value| value == 1)?;
            if !found {
                return Ok(None);
            }
        }
        if let Some(doc_id) = doc_id {
            let found: bool = match kb_id {
                Some(kb_id) => tx
                    .query_row(
                        "SELECT EXISTS(SELECT 1 FROM knowledge_documents
                         WHERE id = ?1 AND kb_id = ?2 AND tenant_id = ?3 AND user_id = ?4)",
                        params![doc_id, kb_id, owner.tenant_id(), owner.user_id()],
                        |row| row.get::<_, i64>(0),
                    )
                    .map(|value| value == 1)?,
                None => tx
                    .query_row(
                        "SELECT EXISTS(SELECT 1 FROM knowledge_documents
                         WHERE id = ?1 AND tenant_id = ?2 AND user_id = ?3)",
                        params![doc_id, owner.tenant_id(), owner.user_id()],
                        |row| row.get::<_, i64>(0),
                    )
                    .map(|value| value == 1)?,
            };
            if !found {
                return Ok(None);
            }
        }

        let use_fts = fts_ready && fts_query_supported(&terms);
        let (items, total, backend) = match mode {
            KnowledgeSearchMode::Keyword => {
                let (rows, total) =
                    like_search_page(&tx, owner, &terms, kb_id, doc_id, limit, offset)?;
                (rows, total, "like".to_owned())
            }
            KnowledgeSearchMode::Chunk => {
                if use_fts {
                    let (rows, total) =
                        fts_search_page(&tx, owner, &terms, kb_id, doc_id, limit, offset)?;
                    (rows, total, "fts5".to_owned())
                } else {
                    let (rows, total) =
                        like_search_page(&tx, owner, &terms, kb_id, doc_id, limit, offset)?;
                    (rows, total, "like".to_owned())
                }
            }
            KnowledgeSearchMode::Hybrid => {
                if use_fts {
                    let (rows, (total, backend)) =
                        hybrid_search_page(&tx, owner, &terms, kb_id, doc_id, limit, offset)?;
                    (rows, total, backend.to_owned())
                } else {
                    let (rows, total) =
                        like_search_page(&tx, owner, &terms, kb_id, doc_id, limit, offset)?;
                    (rows, total, "like".to_owned())
                }
            }
        };
        tx.commit()?;

        let hits = items
            .into_iter()
            .enumerate()
            .map(|(position, row)| KnowledgeChunkSearchHit {
                snippet: build_snippet(&row.chunk.content, &terms),
                rank: u64::from(offset) + position as u64 + 1,
                char_offset: row.chunk.char_offset,
                byte_offset: row.chunk.byte_offset,
                offset: row.chunk.char_offset,
                heading: row.chunk.heading.clone(),
                chunk_index: row.chunk.chunk_index,
                title: row.title,
                kb_id: row.chunk.kb_id,
                document_id: row.chunk.document_id,
                chunk_id: row.chunk.id,
                score: row.score,
            })
            .collect();
        Ok(Some(KnowledgeChunkSearchPage {
            items: hits,
            total,
            limit,
            offset,
            query: trimmed,
            mode: mode.as_str().to_owned(),
            backend,
        }))
    }
}

struct ChunkSearchRow {
    chunk: KnowledgeChunk,
    title: String,
    score: f64,
}

fn chunk_search_row_from_row(row: &Row<'_>) -> rusqlite::Result<ChunkSearchRow> {
    let chunk = knowledge_chunk_from_row(row)?;
    let title: String = row.get(12)?;
    let score: f64 = row.get(13)?;
    Ok(ChunkSearchRow {
        chunk,
        title,
        score,
    })
}

/// `LIKE` 查询的 WHERE 片段与参数（开头固定是 owner 的 tenant_id / user_id）。
fn like_scope_filter(
    owner: &KnowledgeOwner,
    terms: &[String],
    kb_id: Option<&str>,
    doc_id: Option<&str>,
) -> (String, Vec<Value>) {
    let mut filter = String::from(" AND c.tenant_id = ? AND c.user_id = ?");
    let mut args = vec![
        Value::Integer(owner.tenant_id()),
        Value::Text(owner.user_id().to_owned()),
    ];
    if let Some(kb_id) = kb_id {
        filter.push_str(" AND c.kb_id = ?");
        args.push(Value::Text(kb_id.to_owned()));
    }
    if let Some(doc_id) = doc_id {
        filter.push_str(" AND c.doc_id = ?");
        args.push(Value::Text(doc_id.to_owned()));
    }
    for term in terms {
        filter.push_str(" AND c.content LIKE ? ESCAPE '\\'");
        args.push(Value::Text(like_pattern(term)));
    }
    (filter, args)
}

/// 每个查询词的出现次数之和（SQLite 字符计数；ASCII 大小写不敏感，与 `LIKE` 语义一致）。
fn like_score_args(terms: &[String]) -> Vec<Value> {
    let mut args = Vec::with_capacity(terms.len() * 2);
    for term in terms {
        args.push(Value::Text(term.clone()));
        args.push(Value::Text(term.clone()));
    }
    args
}

fn like_score_expression(terms: &[String]) -> String {
    let mut expression = String::from("0");
    for _ in terms {
        expression.push_str(
            " + (length(lower(c.content)) - length(replace(lower(c.content), lower(?), ''))) / length(?)",
        );
    }
    expression
}

fn like_search_page(
    conn: &Connection,
    owner: &KnowledgeOwner,
    terms: &[String],
    kb_id: Option<&str>,
    doc_id: Option<&str>,
    limit: u32,
    offset: u32,
) -> StoreResult<(Vec<ChunkSearchRow>, u64)> {
    let (filter, where_args) = like_scope_filter(owner, terms, kb_id, doc_id);
    let mut args = like_score_args(terms);
    args.extend(where_args.iter().cloned());
    let sql = format!(
        "SELECT {CHUNK_COLUMNS}, d.title AS doc_title, CAST(({}) AS REAL) AS score{CHUNK_JOIN}
         WHERE 1 = 1{filter}
         ORDER BY score DESC, c.chunk_index ASC, d.updated_at DESC, c.doc_id ASC, c.id ASC
         LIMIT ? OFFSET ?",
        like_score_expression(terms)
    );
    args.push(Value::Integer(i64::from(limit)));
    args.push(Value::Integer(i64::from(offset)));
    let rows = query_rows(conn, &sql, &args, chunk_search_row_from_row)?;
    let count_sql = format!("SELECT COUNT(*){CHUNK_JOIN} WHERE 1 = 1{filter}");
    let total: i64 = conn.query_row(&count_sql, params_from_iter(where_args.iter()), |row| {
        row.get(0)
    })?;
    Ok((rows, count_u64(total)?))
}

fn fts_scope_filter(
    owner: &KnowledgeOwner,
    kb_id: Option<&str>,
    doc_id: Option<&str>,
) -> (String, Vec<Value>) {
    let mut filter = String::from(" AND c.tenant_id = ? AND c.user_id = ?");
    let mut args = vec![
        Value::Integer(owner.tenant_id()),
        Value::Text(owner.user_id().to_owned()),
    ];
    if let Some(kb_id) = kb_id {
        filter.push_str(" AND c.kb_id = ?");
        args.push(Value::Text(kb_id.to_owned()));
    }
    if let Some(doc_id) = doc_id {
        filter.push_str(" AND c.doc_id = ?");
        args.push(Value::Text(doc_id.to_owned()));
    }
    (filter, args)
}

fn fts_search_page(
    conn: &Connection,
    owner: &KnowledgeOwner,
    terms: &[String],
    kb_id: Option<&str>,
    doc_id: Option<&str>,
    limit: u32,
    offset: u32,
) -> StoreResult<(Vec<ChunkSearchRow>, u64)> {
    let (filter, mut scope_args) = fts_scope_filter(owner, kb_id, doc_id);
    let match_expression = fts_match_expression(terms);
    let sql = format!(
        "SELECT {CHUNK_COLUMNS}, d.title AS doc_title, -bm25(knowledge_chunks_fts) AS score{FTS_JOIN}
         WHERE knowledge_chunks_fts MATCH ?{filter}
         ORDER BY bm25(knowledge_chunks_fts) ASC, c.chunk_index ASC, c.doc_id ASC, c.id ASC
         LIMIT ? OFFSET ?"
    );
    let mut args = vec![Value::Text(match_expression.clone())];
    args.extend(scope_args.iter().cloned());
    args.push(Value::Integer(i64::from(limit)));
    args.push(Value::Integer(i64::from(offset)));
    let rows = query_rows(conn, &sql, &args, chunk_search_row_from_row)?;
    let count_sql = format!("SELECT COUNT(*){FTS_JOIN} WHERE knowledge_chunks_fts MATCH ?{filter}");
    let mut count_args = vec![Value::Text(match_expression)];
    count_args.extend(scope_args.drain(..));
    let total: i64 = conn.query_row(&count_sql, params_from_iter(count_args.iter()), |row| {
        row.get(0)
    })?;
    Ok((rows, count_u64(total)?))
}

/// 取一路候选列表（最多 [`KNOWLEDGE_HYBRID_CANDIDATE_LIMIT`] 条，已按该路相关性排序）。
fn like_hybrid_candidates(
    conn: &Connection,
    owner: &KnowledgeOwner,
    terms: &[String],
    kb_id: Option<&str>,
    doc_id: Option<&str>,
) -> StoreResult<Vec<ChunkSearchRow>> {
    let (filter, where_args) = like_scope_filter(owner, terms, kb_id, doc_id);
    let mut args = like_score_args(terms);
    args.extend(where_args);
    let sql = format!(
        "SELECT {CHUNK_COLUMNS}, d.title AS doc_title, CAST(({}) AS REAL) AS score{CHUNK_JOIN}
         WHERE 1 = 1{filter}
         ORDER BY score DESC, c.chunk_index ASC, d.updated_at DESC, c.doc_id ASC, c.id ASC
         LIMIT ?",
        like_score_expression(terms)
    );
    args.push(Value::Integer(KNOWLEDGE_HYBRID_CANDIDATE_LIMIT as i64));
    query_rows(conn, &sql, &args, chunk_search_row_from_row)
}

fn fts_hybrid_candidates(
    conn: &Connection,
    owner: &KnowledgeOwner,
    terms: &[String],
    kb_id: Option<&str>,
    doc_id: Option<&str>,
) -> StoreResult<Vec<ChunkSearchRow>> {
    let (filter, mut scope_args) = fts_scope_filter(owner, kb_id, doc_id);
    let sql = format!(
        "SELECT {CHUNK_COLUMNS}, d.title AS doc_title, -bm25(knowledge_chunks_fts) AS score{FTS_JOIN}
         WHERE knowledge_chunks_fts MATCH ?{filter}
         ORDER BY bm25(knowledge_chunks_fts) ASC, c.chunk_index ASC, c.doc_id ASC, c.id ASC
         LIMIT ?"
    );
    let mut args = vec![Value::Text(fts_match_expression(terms))];
    args.extend(scope_args.drain(..));
    args.push(Value::Integer(KNOWLEDGE_HYBRID_CANDIDATE_LIMIT as i64));
    query_rows(conn, &sql, &args, chunk_search_row_from_row)
}

/// 倒数排名融合常量（RRF k）。
const RRF_K: f64 = 60.0;

/// hybrid：两路排名做 RRF 合并、按 chunk id 去重；返回当前页与候选池内的总数。
fn hybrid_search_page(
    conn: &Connection,
    owner: &KnowledgeOwner,
    terms: &[String],
    kb_id: Option<&str>,
    doc_id: Option<&str>,
    limit: u32,
    offset: u32,
) -> StoreResult<(Vec<ChunkSearchRow>, (u64, &'static str))> {
    let like_rows = like_hybrid_candidates(conn, owner, terms, kb_id, doc_id)?;
    let fts_rows = fts_hybrid_candidates(conn, owner, terms, kb_id, doc_id)?;
    let mut merged: HashMap<String, (ChunkSearchRow, f64)> = HashMap::new();
    for (position, row) in like_rows.into_iter().enumerate() {
        let contribution = 1.0 / (RRF_K + position as f64 + 1.0);
        merged
            .entry(row.chunk.id.clone())
            .and_modify(|entry| entry.1 += contribution)
            .or_insert_with(|| (row, contribution));
    }
    for (position, row) in fts_rows.into_iter().enumerate() {
        let contribution = 1.0 / (RRF_K + position as f64 + 1.0);
        merged
            .entry(row.chunk.id.clone())
            .and_modify(|entry| entry.1 += contribution)
            .or_insert_with(|| (row, contribution));
    }
    let mut ordered: Vec<ChunkSearchRow> = merged
        .into_values()
        .map(|(mut row, score)| {
            row.score = score;
            row
        })
        .collect();
    ordered.sort_by(|left, right| {
        right
            .score
            .partial_cmp(&left.score)
            .unwrap_or(Ordering::Equal)
            .then_with(|| left.chunk.chunk_index.cmp(&right.chunk.chunk_index))
            .then_with(|| left.chunk.document_id.cmp(&right.chunk.document_id))
            .then_with(|| left.chunk.id.cmp(&right.chunk.id))
    });
    let total = ordered.len() as u64;
    let page = ordered
        .into_iter()
        .skip(offset as usize)
        .take(limit as usize)
        .collect();
    Ok((page, (total, "fts5+like")))
}

// ---------------------------------------------------------------------------
// 校验 / 映射辅助
// ---------------------------------------------------------------------------

fn validate_ingest_content(content: &str) -> StoreResult<()> {
    if content.trim().is_empty() {
        return Err(StoreError::InvalidInput(
            "knowledge document content must not be blank".to_owned(),
        ));
    }
    if content.len() > KNOWLEDGE_DOCUMENT_CONTENT_MAX_BYTES {
        return Err(StoreError::InvalidInput(format!(
            "knowledge document content must be at most {KNOWLEDGE_DOCUMENT_CONTENT_MAX_BYTES} bytes"
        )));
    }
    if content.contains('\0') {
        return Err(StoreError::InvalidInput(
            "knowledge document content must not contain NUL".to_owned(),
        ));
    }
    Ok(())
}

/// 把上传声明的格式规范成落库格式（`text` / `markdown`）；`json` 按纯文本落为 `text`。
fn normalize_ingest_format(raw: Option<&str>) -> StoreResult<Option<String>> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    match raw.trim().to_ascii_lowercase().as_str() {
        "" => Ok(None),
        "text" | "json" => Ok(Some(KNOWLEDGE_FORMAT_TEXT.to_owned())),
        "markdown" => Ok(Some(KNOWLEDGE_FORMAT_MARKDOWN.to_owned())),
        other => Err(StoreError::InvalidInput(format!(
            "unsupported knowledge document format for ingestion: {other}"
        ))),
    }
}

/// 任务里保存的失败文案：只给固定类别 / 本模块的校验文案，绝不保存 SQL 错误细节。
fn ingest_error_message(error: &StoreError) -> String {
    let raw = match error {
        StoreError::InvalidInput(message) => message.clone(),
        StoreError::Json(_) => "ingest failed: serialization error".to_owned(),
        StoreError::Io(_) => "ingest failed: storage io error".to_owned(),
        StoreError::LockPoisoned => "ingest failed: storage lock unavailable".to_owned(),
        StoreError::NotFound { .. } => "ingest failed: document not found".to_owned(),
        StoreError::Conflict(_) => "ingest failed: conflict".to_owned(),
        StoreError::UnsupportedSchema { .. } => "ingest failed: unsupported schema".to_owned(),
        StoreError::Sqlite(_) => "ingest failed: knowledge storage error".to_owned(),
    };
    let sanitized: String = raw
        .chars()
        .map(|ch| {
            if ch == '\0' || ch.is_control() {
                ' '
            } else {
                ch
            }
        })
        .collect();
    let trimmed = sanitized.trim();
    let text = if trimmed.is_empty() {
        "ingest failed".to_owned()
    } else {
        trimmed
            .chars()
            .take(KNOWLEDGE_INGEST_ERROR_MAX_CHARS)
            .collect()
    };
    text
}

fn count_u64(value: i64) -> StoreResult<u64> {
    u64::try_from(value).map_err(|_| {
        StoreError::InvalidInput("knowledge count is negative or out of range".to_owned())
    })
}

fn query_job(
    conn: &Connection,
    owner: &KnowledgeOwner,
    job_id: &str,
) -> StoreResult<Option<KnowledgeIngestJob>> {
    let sql = format!(
        "SELECT {JOB_COLUMNS} FROM ingest_jobs WHERE id = ?1 AND tenant_id = ?2 AND user_id = ?3"
    );
    Ok(conn
        .query_row(
            &sql,
            params![job_id, owner.tenant_id(), owner.user_id()],
            knowledge_ingest_job_from_row,
        )
        .optional()?)
}

fn query_rows<T, F>(conn: &Connection, sql: &str, args: &[Value], mapper: F) -> StoreResult<Vec<T>>
where
    F: FnMut(&Row<'_>) -> rusqlite::Result<T>,
{
    let mut stmt = conn.prepare(sql)?;
    let rows = stmt.query_map(params_from_iter(args.iter()), mapper)?;
    let items = rows.collect::<rusqlite::Result<Vec<T>>>()?;
    Ok(items)
}

fn knowledge_chunk_from_row(row: &Row<'_>) -> rusqlite::Result<KnowledgeChunk> {
    let chunk_index: i64 = row.get(3)?;
    let content: String = row.get(4)?;
    let content_hash: String = row.get(5)?;
    let char_count: i64 = row.get(6)?;
    let byte_count: i64 = row.get(7)?;
    let char_offset: i64 = row.get(8)?;
    let byte_offset: i64 = row.get(9)?;
    // 库中损坏的 chunk 行按错误处理（fail-closed），不让它参与检索或展示。
    if content.trim().is_empty()
        || content.len() > KNOWLEDGE_DOCUMENT_CONTENT_MAX_BYTES
        || content_hash != content_fingerprint(&content)
        || char_count != content.chars().count() as i64
        || byte_count != content.len() as i64
    {
        return Err(rusqlite::Error::FromSqlConversionFailure(
            4,
            rusqlite::types::Type::Text,
            "stored knowledge chunk violates the chunk contract".into(),
        ));
    }
    let to_u32 = |column: usize, value: i64| -> rusqlite::Result<u32> {
        u32::try_from(value).map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(
                column,
                rusqlite::types::Type::Integer,
                Box::new(error),
            )
        })
    };
    Ok(KnowledgeChunk {
        id: row.get(0)?,
        document_id: row.get(1)?,
        kb_id: row.get(2)?,
        chunk_index: to_u32(3, chunk_index)?,
        content,
        content_hash,
        char_count: to_u32(6, char_count)?,
        byte_count: to_u32(7, byte_count)?,
        char_offset: to_u32(8, char_offset)?,
        byte_offset: to_u32(9, byte_offset)?,
        heading: row.get(10)?,
        created_at: row.get(11)?,
    })
}

fn knowledge_ingest_job_from_row(row: &Row<'_>) -> rusqlite::Result<KnowledgeIngestJob> {
    let total_chunks: i64 = row.get(4)?;
    let processed_chunks: i64 = row.get(5)?;
    let progress: i64 = row.get(6)?;
    let to_u32 = |column: usize, value: i64| -> rusqlite::Result<u32> {
        u32::try_from(value).map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(
                column,
                rusqlite::types::Type::Integer,
                Box::new(error),
            )
        })
    };
    Ok(KnowledgeIngestJob {
        id: row.get(0)?,
        document_id: row.get(1)?,
        kb_id: row.get(2)?,
        status: row.get(3)?,
        total_chunks: to_u32(4, total_chunks)?,
        processed_chunks: to_u32(5, processed_chunks)?,
        progress: to_u32(6, progress)?,
        error: row.get(7)?,
        created_at: row.get(8)?,
        started_at: row.get(9)?,
        finished_at: row.get(10)?,
        updated_at: row.get(11)?,
    })
}
