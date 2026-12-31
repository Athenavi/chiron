//! 按 `(tenant_id, user_id)` 隔离的知识库与纯文本文档仓储。
//!
//! 当前切片只做**用户直接输入的 UTF-8 文本 / Markdown**：
//! - 知识库（`knowledge_bases`）与文档（`knowledge_documents`）都按 owner + tenant 隔离；
//!   所有读写 SQL 同时匹配 `tenant_id` 与 `user_id`，不存在或属于他人 / 其它租户的 id
//!   一律按不存在处理（`None` / `false`），不泄漏存在性；
//! - 文档的归属列在写入时由触发器要求与所属知识库一致，且创建后不可改写；
//!   删除知识库由外键 `ON DELETE CASCADE` 级联删除其全部文档；
//! - 文档正文只接受非空 UTF-8 文本，上限 [`KNOWLEDGE_DOCUMENT_CONTENT_MAX_BYTES`] 字节；
//!   可选 `format` 只允许 `markdown` / `text`，`source` 是普通字符串，`tags` 是简单标签数组；
//! - 检索是**关键词检索**：按空白拆分查询词，每个词都必须以不区分 ASCII 大小写（SQLite
//!   `LIKE` 语义）出现在文档 `title` 或 `content` 中；`%`、`_`、`\\` 会被转义，不会被当作
//!   通配符。没有分词器、词干、语义相似度、embedding 或向量索引，也没有 LLM 抽取；
//! - 列表与检索都按 `updated_at DESC, id DESC` 排序并支持 `limit`（1..=100）/ `offset` 分页；
//! - 文档读取时对库中损坏的 `format` / `tags` / 字节数列按错误处理（fail-closed），
//!   由调用方返回 500，不会当作合法文档或空列表；
//! - 本模块没有附件上传、PDF / Office 解析、crawler、embedding、向量检索、引用生成或分享；
//!   这些能力没有被实现，也不应被上层伪装为可用。
//!
//! 额外限制：知识库名称与文档标题 200 字符（trim 后）、描述 1000 字符、来源 300 字符、
//! 标签最多 8 个且每个最多 32 字符；检索串最多 200 字符、最多 8 个词。非法输入返回
//! [`StoreError::InvalidInput`]（网关映射为 400），不会静默截断。

use rusqlite::types::{Type, Value};
use rusqlite::{OptionalExtension, Row, params, params_from_iter};
use serde::{Deserialize, Serialize};

use crate::error::{StoreError, StoreResult};
use crate::store::{SqliteStore, new_id, now_ms};

/// 单篇文档正文允许的最大 UTF-8 字节数（32 KiB）。
pub const KNOWLEDGE_DOCUMENT_CONTENT_MAX_BYTES: usize = 32 * 1024;
/// 知识库名称允许的最大字符数（按 Unicode 标量值计数，trim 后）。
pub const KNOWLEDGE_NAME_MAX_CHARS: usize = 200;
/// 文档标题允许的最大字符数（trim 后）。
pub const KNOWLEDGE_TITLE_MAX_CHARS: usize = 200;
/// 知识库描述允许的最大字符数（trim 后）。
pub const KNOWLEDGE_DESCRIPTION_MAX_CHARS: usize = 1000;
/// 文档来源说明允许的最大字符数（trim 后）。
pub const KNOWLEDGE_SOURCE_MAX_CHARS: usize = 300;
/// 单篇文档允许的最大标签数（去空、去重后）。
pub const KNOWLEDGE_TAGS_MAX_COUNT: usize = 8;
/// 单个标签允许的最大字符数（trim 后）。
pub const KNOWLEDGE_TAG_MAX_CHARS: usize = 32;
/// 列表 / 检索分页 `limit` 的最大值。
pub const KNOWLEDGE_PAGE_MAX_LIMIT: u32 = 100;
/// 列表 / 检索分页 `limit` 的默认值。
pub const KNOWLEDGE_DEFAULT_PAGE_LIMIT: u32 = 20;
/// 关键词查询串允许的最大字符数。
pub const KNOWLEDGE_SEARCH_MAX_CHARS: usize = 200;
/// 关键词查询最多拆出的词数。
pub const KNOWLEDGE_SEARCH_MAX_TERMS: usize = 8;
/// 检索命中片段的最大字符数（含省略号）。
pub const KNOWLEDGE_SNIPPET_MAX_CHARS: usize = 240;
/// Markdown 文档格式的稳定取值。
pub const KNOWLEDGE_FORMAT_MARKDOWN: &str = "markdown";
/// 纯文本文档格式的稳定取值。
pub const KNOWLEDGE_FORMAT_TEXT: &str = "text";
/// 受支持的文档格式（顺序即 UI 展示顺序）。
pub const AVAILABLE_KNOWLEDGE_FORMATS: [&str; 2] =
    [KNOWLEDGE_FORMAT_MARKDOWN, KNOWLEDGE_FORMAT_TEXT];

/// 知识库 / 文档的归属范围：已认证用户的 `user_id` + `tenant_id`。
///
/// 两个字段都在仓储调用时校验：用户 id 不能为空白、租户必须为正，否则返回
/// [`StoreError::InvalidInput`]（fail-closed）。
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct KnowledgeOwner {
    user_id: String,
    tenant_id: i64,
}

impl KnowledgeOwner {
    /// 构造归属范围；实际校验发生在仓储调用时。
    pub fn new(user_id: impl Into<String>, tenant_id: i64) -> Self {
        Self {
            user_id: user_id.into(),
            tenant_id,
        }
    }

    /// 用户 id。
    pub fn user_id(&self) -> &str {
        &self.user_id
    }

    /// 租户 id。
    pub fn tenant_id(&self) -> i64 {
        self.tenant_id
    }
}

/// 一个知识库（不含归属列，归属由调用方传入的 [`KnowledgeOwner`] 决定）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KnowledgeBase {
    /// 知识库 id（`kb_` 前缀）。
    pub id: String,
    /// 名称（trim 后，1..=200 字符）。
    pub name: String,
    /// 描述（trim 后，可为空）。
    pub description: String,
    /// 创建时间（Unix 毫秒）。
    pub created_at: i64,
    /// 最近更新时间（Unix 毫秒）。
    pub updated_at: i64,
}

/// 创建知识库的输入。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewKnowledgeBase {
    /// 名称；trim 后不能为空且不超过 200 字符。
    pub name: String,
    /// 描述；trim 后不超过 1000 字符；缺省为空。
    pub description: String,
}

impl NewKnowledgeBase {
    /// 以名称创建输入，描述为空。
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            description: String::new(),
        }
    }

    /// 设置描述。
    pub fn with_description(mut self, description: impl Into<String>) -> Self {
        self.description = description.into();
        self
    }
}

/// 知识库分页结果。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KnowledgeBasePage {
    /// 当前页知识库，按 `updated_at DESC, id DESC`。
    pub items: Vec<KnowledgeBase>,
    /// 匹配过滤条件的总数。
    pub total: u64,
    /// 本次请求的每页条数。
    pub limit: u32,
    /// 本次请求的偏移量。
    pub offset: u32,
}

impl KnowledgeBasePage {
    /// 是否还有下一页（`offset + items.len() < total`）。
    pub fn has_more(&self) -> bool {
        !self.items.is_empty() && u64::from(self.offset) + (self.items.len() as u64) < self.total
    }
}

/// 文档摘要（列表、检索与详情共用；不含正文）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KnowledgeDocumentSummary {
    /// 文档 id（`doc_` 前缀）。
    pub id: String,
    /// 所属知识库 id。
    pub kb_id: String,
    /// 标题（trim 后，1..=200 字符）。
    pub title: String,
    /// 可选来源说明（trim 后，1..=300 字符）。
    pub source: Option<String>,
    /// 简单标签（去空、去重后最多 8 个，每个最多 32 字符）。
    pub tags: Vec<String>,
    /// 文档格式：`markdown` 或 `text`。
    pub format: String,
    /// 正文的 UTF-8 字节数（由数据库按存储的真实正文计算）。
    pub content_bytes: u64,
    /// 创建时间（Unix 毫秒）。
    pub created_at: i64,
    /// 最近更新时间（Unix 毫秒）。
    pub updated_at: i64,
}

/// 一篇完整文档：摘要 + 正文。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KnowledgeDocument {
    /// 摘要字段（序列化时平铺，与 [`KnowledgeDocumentSummary`] 字段一致）。
    #[serde(flatten)]
    pub summary: KnowledgeDocumentSummary,
    /// 正文原文（UTF-8，非空，<= 32 KiB）。
    pub content: String,
}

/// 创建文档的输入。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewKnowledgeDocument {
    /// 标题；trim 后 1..=200 字符。
    pub title: String,
    /// 正文原文；非空（trim 后）且不超过 32 KiB。
    pub content: String,
    /// 格式：`markdown` 或 `text`；缺省 `markdown`。
    pub format: String,
    /// 可选来源说明。
    pub source: Option<String>,
    /// 标签；会 trim、去空、去重。
    pub tags: Vec<String>,
}

impl NewKnowledgeDocument {
    /// 以标题与正文创建输入；格式默认 `markdown`，无来源与标签。
    pub fn new(title: impl Into<String>, content: impl Into<String>) -> Self {
        Self {
            title: title.into(),
            content: content.into(),
            format: KNOWLEDGE_FORMAT_MARKDOWN.to_owned(),
            source: None,
            tags: Vec::new(),
        }
    }

    /// 设置格式（只接受 `markdown` / `text`）。
    pub fn with_format(mut self, format: impl Into<String>) -> Self {
        self.format = format.into();
        self
    }

    /// 设置来源说明。
    pub fn with_source(mut self, source: impl Into<String>) -> Self {
        self.source = Some(source.into());
        self
    }

    /// 设置标签。
    pub fn with_tags<I, S>(mut self, tags: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.tags = tags.into_iter().map(Into::into).collect();
        self
    }
}

/// 局部更新文档的输入；`None` 字段保持不变。
///
/// `source: Some("")` 会清除来源；`tags: Some(vec![])` 会清空标签；至少需要一个 `Some`
/// 字段（否则返回 [`StoreError::InvalidInput`]）。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct KnowledgeDocumentUpdate {
    /// 新标题。
    pub title: Option<String>,
    /// 新正文。
    pub content: Option<String>,
    /// 新格式。
    pub format: Option<String>,
    /// 新来源；空串清除。
    pub source: Option<String>,
    /// 新标签。
    pub tags: Option<Vec<String>>,
}

impl KnowledgeDocumentUpdate {
    /// 空更新（所有字段不变）；仓储会拒绝它。
    pub fn new() -> Self {
        Self::default()
    }

    /// 设置标题。
    pub fn with_title(mut self, title: impl Into<String>) -> Self {
        self.title = Some(title.into());
        self
    }

    /// 设置正文。
    pub fn with_content(mut self, content: impl Into<String>) -> Self {
        self.content = Some(content.into());
        self
    }

    /// 设置格式。
    pub fn with_format(mut self, format: impl Into<String>) -> Self {
        self.format = Some(format.into());
        self
    }

    /// 设置来源（空串表示清除）。
    pub fn with_source(mut self, source: impl Into<String>) -> Self {
        self.source = Some(source.into());
        self
    }

    /// 设置标签。
    pub fn with_tags<I, S>(mut self, tags: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.tags = Some(tags.into_iter().map(Into::into).collect());
        self
    }

    /// 是否没有任何待更新字段。
    pub fn is_empty(&self) -> bool {
        self.title.is_none()
            && self.content.is_none()
            && self.format.is_none()
            && self.source.is_none()
            && self.tags.is_none()
    }
}

/// 文档列表分页结果（摘要，不含正文）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KnowledgeDocumentPage {
    /// 当前页文档摘要，按 `updated_at DESC, id DESC`。
    pub items: Vec<KnowledgeDocumentSummary>,
    /// 匹配过滤条件的总数。
    pub total: u64,
    /// 本次请求的每页条数。
    pub limit: u32,
    /// 本次请求的偏移量。
    pub offset: u32,
}

impl KnowledgeDocumentPage {
    /// 是否还有下一页。
    pub fn has_more(&self) -> bool {
        !self.items.is_empty() && u64::from(self.offset) + (self.items.len() as u64) < self.total
    }
}

/// 一条关键词检索命中：真实文档摘要 + 从正文截取的来源片段。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KnowledgeSearchHit {
    /// 命中的文档摘要。
    pub document: KnowledgeDocumentSummary,
    /// 正文中包含首个查询词附近的片段（最多 [`KNOWLEDGE_SNIPPET_MAX_CHARS`] 个字符）；
    /// 如果只有标题命中，则取正文开头。
    pub snippet: String,
}

/// 关键词检索分页结果。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KnowledgeSearchPage {
    /// 命中的文档与片段，按 `updated_at DESC, id DESC`（不是相关性排序）。
    pub items: Vec<KnowledgeSearchHit>,
    /// 匹配的文档总数（去重后的文档数）。
    pub total: u64,
    /// 本次请求的每页条数。
    pub limit: u32,
    /// 本次请求的偏移量。
    pub offset: u32,
    /// 服务端规范化（trim）后的查询串。
    pub query: String,
}

impl KnowledgeSearchPage {
    /// 是否还有下一页。
    pub fn has_more(&self) -> bool {
        !self.items.is_empty() && u64::from(self.offset) + (self.items.len() as u64) < self.total
    }
}

const SELECT_BASE_COLUMNS: &str = "id, name, description, created_at, updated_at";
const SELECT_DOCUMENT_SUMMARY_COLUMNS: &str =
    "id, kb_id, title, source, tags, format, length(CAST(content AS BLOB)), created_at, updated_at";
const SELECT_DOCUMENT_COLUMNS: &str = "id, kb_id, title, source, tags, format, length(CAST(content AS BLOB)), created_at, updated_at, content";

impl SqliteStore {
    // -------------------------------------------------------------- knowledge bases

    /// 在当前 owner 下创建知识库，返回落库后的记录。
    ///
    /// 名称 trim 后为空白、含 NUL 或超过 200 字符，或描述超过 1000 字符时返回
    /// [`StoreError::InvalidInput`]；调用方的归属范围非法同样返回错误。
    pub fn create_knowledge_base(
        &self,
        owner: &KnowledgeOwner,
        new: NewKnowledgeBase,
    ) -> StoreResult<KnowledgeBase> {
        validate_owner(owner)?;
        let name = normalize_required(&new.name, "knowledge base name", KNOWLEDGE_NAME_MAX_CHARS)?;
        let description = normalize_optional(
            &new.description,
            "knowledge base description",
            KNOWLEDGE_DESCRIPTION_MAX_CHARS,
        )?;
        let id = format!("kb_{}", new_id());
        let now = now_ms();
        let conn = self.lock()?;
        conn.execute(
            "INSERT INTO knowledge_bases (id, tenant_id, user_id, name, description, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6)",
            params![id, owner.tenant_id(), owner.user_id(), name, description, now],
        )?;
        Ok(KnowledgeBase {
            id,
            name,
            description,
            created_at: now,
            updated_at: now,
        })
    }

    /// 读取当前 owner 的一个知识库；不存在或属于他人 / 其它租户时返回 `Ok(None)`。
    pub fn get_knowledge_base(
        &self,
        owner: &KnowledgeOwner,
        id: &str,
    ) -> StoreResult<Option<KnowledgeBase>> {
        validate_owner(owner)?;
        validate_id(id, "knowledge base id")?;
        let conn = self.lock()?;
        query_base(&conn, owner, id)
    }

    /// 分页列出当前 owner 的知识库，按 `updated_at DESC, id DESC`。
    ///
    /// `search` 为 `None`、空串或仅空白时不过滤；否则按空白拆分查询词，每个词都必须
    /// （ASCII 大小写不敏感地）出现在名称或描述中。`limit` 必须在 `1..=100` 内。
    pub fn list_knowledge_bases(
        &self,
        owner: &KnowledgeOwner,
        limit: u32,
        offset: u32,
        search: Option<&str>,
    ) -> StoreResult<KnowledgeBasePage> {
        validate_owner(owner)?;
        validate_page(limit, offset)?;
        let terms = tokenize_optional(search)?;
        let mut filter = String::new();
        let mut args: Vec<Value> = vec![
            Value::Integer(owner.tenant_id()),
            Value::Text(owner.user_id().to_owned()),
        ];
        for _ in &terms {
            filter.push_str(" AND (name LIKE ? ESCAPE '\\' OR description LIKE ? ESCAPE '\\')");
        }
        for term in &terms {
            let pattern = like_pattern(term);
            args.push(Value::Text(pattern.clone()));
            args.push(Value::Text(pattern));
        }
        let conn = self.lock()?;
        let list_sql = format!(
            "SELECT {SELECT_BASE_COLUMNS} FROM knowledge_bases
             WHERE tenant_id = ? AND user_id = ?{filter}
             ORDER BY updated_at DESC, id DESC LIMIT ? OFFSET ?"
        );
        let mut list_args = args.clone();
        list_args.push(Value::Integer(i64::from(limit)));
        list_args.push(Value::Integer(i64::from(offset)));
        let items = query_rows(&conn, &list_sql, &list_args, knowledge_base_from_row)?;
        let count_sql = format!(
            "SELECT COUNT(*) FROM knowledge_bases WHERE tenant_id = ? AND user_id = ?{filter}"
        );
        let total: i64 =
            conn.query_row(&count_sql, params_from_iter(args.iter()), |row| row.get(0))?;
        Ok(KnowledgeBasePage {
            items,
            total: count_u64(total)?,
            limit,
            offset,
        })
    }

    /// 重命名当前 owner 的知识库，返回更新后的记录；不存在或属于他人时返回 `Ok(None)`。
    ///
    /// 名称校验规则同 [`SqliteStore::create_knowledge_base`]；成功时刷新 `updated_at`，
    /// 不修改描述或文档。
    pub fn rename_knowledge_base(
        &self,
        owner: &KnowledgeOwner,
        id: &str,
        name: &str,
    ) -> StoreResult<Option<KnowledgeBase>> {
        validate_owner(owner)?;
        validate_id(id, "knowledge base id")?;
        let name = normalize_required(name, "knowledge base name", KNOWLEDGE_NAME_MAX_CHARS)?;
        let now = now_ms();
        let mut conn = self.lock()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let updated = tx.execute(
            "UPDATE knowledge_bases SET name = ?1, updated_at = MAX(?2, updated_at + 1)
             WHERE id = ?3 AND tenant_id = ?4 AND user_id = ?5",
            params![name, now, id, owner.tenant_id(), owner.user_id()],
        )?;
        if updated == 0 {
            return Ok(None);
        }
        let record = query_base(&tx, owner, id)?;
        tx.commit()?;
        Ok(record)
    }

    /// 删除当前 owner 的知识库及其全部文档（外键级联）；返回是否真的删除了一行。
    ///
    /// 他人的 `/` 不存在的知识库返回 `Ok(false)`，不泄漏存在性，也不影响任何文档。
    pub fn delete_knowledge_base(&self, owner: &KnowledgeOwner, id: &str) -> StoreResult<bool> {
        validate_owner(owner)?;
        validate_id(id, "knowledge base id")?;
        let conn = self.lock()?;
        let deleted = conn.execute(
            "DELETE FROM knowledge_bases WHERE id = ?1 AND tenant_id = ?2 AND user_id = ?3",
            params![id, owner.tenant_id(), owner.user_id()],
        )?;
        Ok(deleted > 0)
    }

    // -------------------------------------------------------------- knowledge documents

    /// 在指定知识库下创建文档，返回落库后的完整文档。
    ///
    /// 知识库不存在或不属于当前 owner 时返回 `Ok(None)`（不创建任何行）。标题、正文、
    /// 格式、来源、标签的校验失败返回 [`StoreError::InvalidInput`]。
    pub fn create_knowledge_document(
        &self,
        owner: &KnowledgeOwner,
        kb_id: &str,
        new: NewKnowledgeDocument,
    ) -> StoreResult<Option<KnowledgeDocument>> {
        validate_owner(owner)?;
        validate_id(kb_id, "knowledge base id")?;
        let title = normalize_required(
            &new.title,
            "knowledge document title",
            KNOWLEDGE_TITLE_MAX_CHARS,
        )?;
        validate_content(&new.content)?;
        let format = normalize_format(&new.format)?;
        let source = normalize_source(new.source.as_deref())?;
        let tags = normalize_tags(new.tags)?;
        let tags_json = serde_json::to_string(&tags)?;
        let id = format!("doc_{}", new_id());
        let now = now_ms();
        let mut conn = self.lock()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let inserted = tx.execute(
            "INSERT INTO knowledge_documents
                (id, kb_id, tenant_id, user_id, title, content, format, source, tags, created_at, updated_at)
             SELECT ?1, kb.id, kb.tenant_id, kb.user_id, ?2, ?3, ?4, ?5, ?6, ?7, ?7
             FROM knowledge_bases kb
             WHERE kb.id = ?8 AND kb.tenant_id = ?9 AND kb.user_id = ?10",
            params![
                id,
                title,
                new.content,
                format,
                source,
                tags_json,
                now,
                kb_id,
                owner.tenant_id(),
                owner.user_id()
            ],
        )?;
        if inserted == 0 {
            return Ok(None);
        }
        let summary = KnowledgeDocumentSummary {
            id,
            kb_id: kb_id.to_owned(),
            title,
            source,
            tags,
            format,
            content_bytes: new.content.len() as u64,
            created_at: now,
            updated_at: now,
        };
        tx.commit()?;
        Ok(Some(KnowledgeDocument {
            summary,
            content: new.content,
        }))
    }

    /// 读取当前 owner 在某知识库下的一篇文档；任一 id 不存在或不属于当前 owner 时返回 `Ok(None)`。
    pub fn get_knowledge_document(
        &self,
        owner: &KnowledgeOwner,
        kb_id: &str,
        id: &str,
    ) -> StoreResult<Option<KnowledgeDocument>> {
        validate_owner(owner)?;
        validate_id(kb_id, "knowledge base id")?;
        validate_id(id, "knowledge document id")?;
        let conn = self.lock()?;
        query_document(&conn, owner, kb_id, id)
    }

    /// 分页列出当前 owner 某知识库下的文档摘要（不含正文），按 `updated_at DESC, id DESC`。
    ///
    /// 知识库不存在或不属于当前 owner 时返回 `Ok(None)`；`search` 语义同知识库列表，
    /// 匹配标题或正文。`limit` 必须在 `1..=100` 内。
    pub fn list_knowledge_documents(
        &self,
        owner: &KnowledgeOwner,
        kb_id: &str,
        limit: u32,
        offset: u32,
        search: Option<&str>,
    ) -> StoreResult<Option<KnowledgeDocumentPage>> {
        validate_owner(owner)?;
        validate_id(kb_id, "knowledge base id")?;
        validate_page(limit, offset)?;
        let terms = tokenize_optional(search)?;
        let mut filter = String::new();
        let mut args: Vec<Value> = vec![
            Value::Integer(owner.tenant_id()),
            Value::Text(owner.user_id().to_owned()),
            Value::Text(kb_id.to_owned()),
        ];
        for _ in &terms {
            filter.push_str(" AND (title LIKE ? ESCAPE '\\' OR content LIKE ? ESCAPE '\\')");
        }
        for term in &terms {
            let pattern = like_pattern(term);
            args.push(Value::Text(pattern.clone()));
            args.push(Value::Text(pattern));
        }
        let mut conn = self.lock()?;
        let tx = conn.transaction()?;
        if query_base(&tx, owner, kb_id)?.is_none() {
            return Ok(None);
        }
        let list_sql = format!(
            "SELECT {SELECT_DOCUMENT_SUMMARY_COLUMNS} FROM knowledge_documents
             WHERE tenant_id = ? AND user_id = ? AND kb_id = ?{filter}
             ORDER BY updated_at DESC, id DESC LIMIT ? OFFSET ?"
        );
        let mut list_args = args.clone();
        list_args.push(Value::Integer(i64::from(limit)));
        list_args.push(Value::Integer(i64::from(offset)));
        let items = query_rows(
            &tx,
            &list_sql,
            &list_args,
            knowledge_document_summary_from_row,
        )?;
        let count_sql = format!(
            "SELECT COUNT(*) FROM knowledge_documents
             WHERE tenant_id = ? AND user_id = ? AND kb_id = ?{filter}"
        );
        let total: i64 =
            tx.query_row(&count_sql, params_from_iter(args.iter()), |row| row.get(0))?;
        tx.commit()?;
        Ok(Some(KnowledgeDocumentPage {
            items,
            total: count_u64(total)?,
            limit,
            offset,
        }))
    }

    /// 局部更新当前 owner 在某知识库下的一篇文档，返回更新后的完整文档。
    ///
    /// 文档 / 知识库不存在或不属于当前 owner 时返回 `Ok(None)`；空更新（所有字段为 `None`）
    /// 或任一字段非法返回 [`StoreError::InvalidInput`]，不会修改任何行。成功时只更新给出的
    /// 字段并刷新 `updated_at`（不早于 `created_at`）。
    pub fn update_knowledge_document(
        &self,
        owner: &KnowledgeOwner,
        kb_id: &str,
        id: &str,
        update: KnowledgeDocumentUpdate,
    ) -> StoreResult<Option<KnowledgeDocument>> {
        validate_owner(owner)?;
        validate_id(kb_id, "knowledge base id")?;
        validate_id(id, "knowledge document id")?;
        if update.is_empty() {
            return Err(StoreError::InvalidInput(
                "knowledge document update must include at least one field".to_owned(),
            ));
        }
        // 先校验所有给出的字段，确保任何一项非法都不会写库。
        let title = match &update.title {
            Some(title) => Some(normalize_required(
                title,
                "knowledge document title",
                KNOWLEDGE_TITLE_MAX_CHARS,
            )?),
            None => None,
        };
        if let Some(content) = &update.content {
            validate_content(content)?;
        }
        let format = match &update.format {
            Some(format) => Some(normalize_format(format)?),
            None => None,
        };
        let source = match &update.source {
            Some(source) => Some(normalize_source(Some(source))?),
            None => None,
        };
        let tags = match &update.tags {
            Some(tags) => Some(normalize_tags(tags.clone())?),
            None => None,
        };

        let mut conn = self.lock()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let Some(current) = query_document(&tx, owner, kb_id, id)? else {
            return Ok(None);
        };
        let title = title.unwrap_or_else(|| current.summary.title.clone());
        let content = update.content.unwrap_or_else(|| current.content.clone());
        let format = format.unwrap_or_else(|| current.summary.format.clone());
        let source = match &update.source {
            Some(_) => source.unwrap_or(None),
            None => current.summary.source.clone(),
        };
        let tags = tags.unwrap_or_else(|| current.summary.tags.clone());
        let tags_json = serde_json::to_string(&tags)?;
        let updated_at = now_ms().max(current.summary.updated_at.saturating_add(1));
        let changed = tx.execute(
            "UPDATE knowledge_documents
             SET title = ?1, content = ?2, format = ?3, source = ?4, tags = ?5, updated_at = ?6
             WHERE id = ?7 AND kb_id = ?8 AND tenant_id = ?9 AND user_id = ?10",
            params![
                title,
                content,
                format,
                source,
                tags_json,
                updated_at,
                id,
                kb_id,
                owner.tenant_id(),
                owner.user_id()
            ],
        )?;
        if changed == 0 {
            return Ok(None);
        }
        let updated = query_document(&tx, owner, kb_id, id)?;
        tx.commit()?;
        Ok(updated)
    }

    /// 删除当前 owner 在某知识库下的一篇文档；返回是否真的删除了一行。
    ///
    /// 文档 / 知识库不存在或属于他人时返回 `Ok(false)`。
    pub fn delete_knowledge_document(
        &self,
        owner: &KnowledgeOwner,
        kb_id: &str,
        id: &str,
    ) -> StoreResult<bool> {
        validate_owner(owner)?;
        validate_id(kb_id, "knowledge base id")?;
        validate_id(id, "knowledge document id")?;
        let conn = self.lock()?;
        let deleted = conn.execute(
            "DELETE FROM knowledge_documents
             WHERE id = ?1 AND kb_id = ?2 AND tenant_id = ?3 AND user_id = ?4",
            params![id, kb_id, owner.tenant_id(), owner.user_id()],
        )?;
        Ok(deleted > 0)
    }

    // -------------------------------------------------------------- keyword search

    /// 对当前 owner 的全部文档（或指定知识库）做真实**关键词检索**。
    ///
    /// - `query` trim 后不能为空、不超过 200 字符、最多 8 个词（空白分隔）；每个词都必须
    ///   出现在 `title` 或 `content` 中（SQLite `LIKE`，ASCII 大小写不敏感；`%` / `_` / `\\`
    ///   按字面匹配）；结果按 `updated_at DESC, id DESC`，不是相关性排序；
    /// - `kb_id: Some(id)` 时先确认该知识库属于当前 owner，不属于则返回 `Ok(None)`；
    ///   传 `None` 时只检索当前 owner 的全部知识库，不会跨用户 / 跨租户；
    /// - 每条命中包含真实文档摘要与从正文截取的来源片段；没有任何 LLM、embedding、向量
    ///   或语义相似度参与；
    /// - 没有命中返回 `Ok(Some(空页))`（`total = 0`）；
    /// - 分页 `limit` 必须在 `1..=100` 内，非法输入 / 分页返回 [`StoreError::InvalidInput`]，
    ///   库中损坏的文档行让整次检索失败（fail-closed），不会被悄悄跳过。
    pub fn search_knowledge_documents(
        &self,
        owner: &KnowledgeOwner,
        query: &str,
        kb_id: Option<&str>,
        limit: u32,
        offset: u32,
    ) -> StoreResult<Option<KnowledgeSearchPage>> {
        validate_owner(owner)?;
        validate_page(limit, offset)?;
        let trimmed = normalize_query(query)?;
        let terms = tokenize_query(&trimmed)?;
        if let Some(kb_id) = kb_id {
            validate_id(kb_id, "knowledge base id")?;
        }
        let mut filter = String::new();
        let mut args: Vec<Value> = vec![
            Value::Integer(owner.tenant_id()),
            Value::Text(owner.user_id().to_owned()),
        ];
        if let Some(kb_id) = kb_id {
            args.push(Value::Text(kb_id.to_owned()));
            filter.push_str(" AND kb_id = ?");
        }
        for _ in &terms {
            filter.push_str(" AND (title LIKE ? ESCAPE '\\' OR content LIKE ? ESCAPE '\\')");
        }
        for term in &terms {
            let pattern = like_pattern(term);
            args.push(Value::Text(pattern.clone()));
            args.push(Value::Text(pattern));
        }
        let mut conn = self.lock()?;
        let tx = conn.transaction()?;
        if let Some(kb_id) = kb_id
            && query_base(&tx, owner, kb_id)?.is_none()
        {
            return Ok(None);
        }
        let list_sql = format!(
            "SELECT {SELECT_DOCUMENT_COLUMNS} FROM knowledge_documents
             WHERE tenant_id = ? AND user_id = ?{filter}
             ORDER BY updated_at DESC, id DESC LIMIT ? OFFSET ?"
        );
        let mut list_args = args.clone();
        list_args.push(Value::Integer(i64::from(limit)));
        list_args.push(Value::Integer(i64::from(offset)));
        let documents = query_rows(&tx, &list_sql, &list_args, knowledge_document_from_row)?;
        let count_sql = format!(
            "SELECT COUNT(*) FROM knowledge_documents WHERE tenant_id = ? AND user_id = ?{filter}"
        );
        let total: i64 =
            tx.query_row(&count_sql, params_from_iter(args.iter()), |row| row.get(0))?;
        tx.commit()?;
        let items = documents
            .into_iter()
            .map(|document| KnowledgeSearchHit {
                snippet: build_snippet(&document.content, &terms),
                document: document.summary,
            })
            .collect();
        Ok(Some(KnowledgeSearchPage {
            items,
            total: count_u64(total)?,
            limit,
            offset,
            query: trimmed,
        }))
    }
}

// ------------------------------------------------------------------ validation

pub(crate) fn validate_owner(owner: &KnowledgeOwner) -> StoreResult<()> {
    if owner.user_id().trim().is_empty() {
        return Err(StoreError::InvalidInput(
            "knowledge owner user_id must not be blank".to_owned(),
        ));
    }
    if owner.tenant_id() <= 0 {
        return Err(StoreError::InvalidInput(format!(
            "tenant_id must be positive, got {}",
            owner.tenant_id()
        )));
    }
    Ok(())
}

pub(crate) fn validate_id(id: &str, label: &str) -> StoreResult<()> {
    if id.trim().is_empty() {
        return Err(StoreError::InvalidInput(format!(
            "{label} must not be blank"
        )));
    }
    if id.contains('\0') {
        return Err(StoreError::InvalidInput(format!(
            "{label} must not contain NUL"
        )));
    }
    Ok(())
}

pub(crate) fn validate_page(limit: u32, offset: u32) -> StoreResult<()> {
    if !(1..=KNOWLEDGE_PAGE_MAX_LIMIT).contains(&limit) {
        return Err(StoreError::InvalidInput(format!(
            "knowledge page limit must be within 1..={KNOWLEDGE_PAGE_MAX_LIMIT}, got {limit}"
        )));
    }
    let _ = offset;
    Ok(())
}

fn normalize_required(raw: &str, label: &str, max_chars: usize) -> StoreResult<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(StoreError::InvalidInput(format!(
            "{label} must not be blank"
        )));
    }
    if trimmed.chars().count() > max_chars {
        return Err(StoreError::InvalidInput(format!(
            "{label} must be at most {max_chars} characters"
        )));
    }
    if trimmed.contains('\0') {
        return Err(StoreError::InvalidInput(format!(
            "{label} must not contain NUL"
        )));
    }
    Ok(trimmed.to_owned())
}

fn normalize_optional(raw: &str, label: &str, max_chars: usize) -> StoreResult<String> {
    let trimmed = raw.trim();
    if trimmed.chars().count() > max_chars {
        return Err(StoreError::InvalidInput(format!(
            "{label} must be at most {max_chars} characters"
        )));
    }
    if trimmed.contains('\0') {
        return Err(StoreError::InvalidInput(format!(
            "{label} must not contain NUL"
        )));
    }
    Ok(trimmed.to_owned())
}

fn normalize_format(raw: &str) -> StoreResult<String> {
    let trimmed = raw.trim();
    if AVAILABLE_KNOWLEDGE_FORMATS.contains(&trimmed) {
        Ok(trimmed.to_owned())
    } else {
        Err(StoreError::InvalidInput(
            "knowledge document format must be `markdown` or `text`".to_owned(),
        ))
    }
}

fn normalize_source(raw: Option<&str>) -> StoreResult<Option<String>> {
    match raw {
        None => Ok(None),
        Some(source) => {
            let trimmed = normalize_optional(
                source,
                "knowledge document source",
                KNOWLEDGE_SOURCE_MAX_CHARS,
            )?;
            if trimmed.is_empty() {
                Ok(None)
            } else {
                Ok(Some(trimmed))
            }
        }
    }
}

fn validate_content(content: &str) -> StoreResult<()> {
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

fn normalize_tags(tags: Vec<String>) -> StoreResult<Vec<String>> {
    let mut normalized: Vec<String> = Vec::new();
    for raw in tags {
        let tag = raw.trim();
        if tag.is_empty() {
            continue;
        }
        if tag.chars().count() > KNOWLEDGE_TAG_MAX_CHARS {
            return Err(StoreError::InvalidInput(format!(
                "knowledge tag must be at most {KNOWLEDGE_TAG_MAX_CHARS} characters"
            )));
        }
        if tag.contains('\0') {
            return Err(StoreError::InvalidInput(
                "knowledge tag must not contain NUL".to_owned(),
            ));
        }
        if !normalized.iter().any(|existing| existing == tag) {
            normalized.push(tag.to_owned());
        }
    }
    if normalized.len() > KNOWLEDGE_TAGS_MAX_COUNT {
        return Err(StoreError::InvalidInput(format!(
            "knowledge document must have at most {KNOWLEDGE_TAGS_MAX_COUNT} tags"
        )));
    }
    Ok(normalized)
}

pub(crate) fn normalize_query(raw: &str) -> StoreResult<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(StoreError::InvalidInput(
            "knowledge search query must not be blank".to_owned(),
        ));
    }
    if trimmed.chars().count() > KNOWLEDGE_SEARCH_MAX_CHARS {
        return Err(StoreError::InvalidInput(format!(
            "knowledge search query must be at most {KNOWLEDGE_SEARCH_MAX_CHARS} characters"
        )));
    }
    if trimmed.contains('\0') {
        return Err(StoreError::InvalidInput(
            "knowledge search query must not contain NUL".to_owned(),
        ));
    }
    Ok(trimmed.to_owned())
}

fn tokenize_query(query: &str) -> StoreResult<Vec<String>> {
    let terms: Vec<String> = query.split_whitespace().map(str::to_owned).collect();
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
    Ok(terms)
}

fn tokenize_optional(search: Option<&str>) -> StoreResult<Vec<String>> {
    match search {
        None => Ok(Vec::new()),
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return Ok(Vec::new());
            }
            if trimmed.chars().count() > KNOWLEDGE_SEARCH_MAX_CHARS {
                return Err(StoreError::InvalidInput(format!(
                    "knowledge search query must be at most {KNOWLEDGE_SEARCH_MAX_CHARS} characters"
                )));
            }
            if trimmed.contains('\0') {
                return Err(StoreError::InvalidInput(
                    "knowledge search query must not contain NUL".to_owned(),
                ));
            }
            tokenize_query(trimmed)
        }
    }
}

/// 转义 SQLite `LIKE` 的通配符（配合 `ESCAPE '\\'` 使用）。
pub(crate) fn escape_like(term: &str) -> String {
    let mut escaped = String::with_capacity(term.len() + 2);
    for ch in term.chars() {
        match ch {
            '\\' | '%' | '_' => {
                escaped.push('\\');
                escaped.push(ch);
            }
            other => escaped.push(other),
        }
    }
    escaped
}

pub(crate) fn like_pattern(term: &str) -> String {
    format!("%{}%", escape_like(term))
}

/// 从正文截取包含首个查询词（ASCII 大小写不敏感）的片段；只匹配到标题时取正文开头。
pub(crate) fn build_snippet(content: &str, terms: &[String]) -> String {
    let lowered = content.to_ascii_lowercase();
    let byte_pos = terms
        .iter()
        .filter_map(|term| lowered.find(&term.to_ascii_lowercase()))
        .min();
    let chars: Vec<char> = content.chars().collect();
    let match_char = byte_pos
        .map(|byte| content[..byte].chars().count())
        .unwrap_or(0);
    // 片段在命中位置前保留约 60 个字符的上下文，总长度不超过上限。
    let start = match_char.saturating_sub(60);
    let end = (start + KNOWLEDGE_SNIPPET_MAX_CHARS).min(chars.len());
    let start = end.saturating_sub(KNOWLEDGE_SNIPPET_MAX_CHARS);
    let mut snippet: String = chars[start..end].iter().collect();
    if start > 0 {
        snippet.insert(0, '…');
    }
    if end < chars.len() {
        snippet.push('…');
    }
    snippet
}

// ------------------------------------------------------------------ SQL helpers

fn count_u64(value: i64) -> StoreResult<u64> {
    u64::try_from(value).map_err(|_| {
        StoreError::InvalidInput("knowledge count is negative or out of range".to_owned())
    })
}

fn query_base(
    conn: &rusqlite::Connection,
    owner: &KnowledgeOwner,
    id: &str,
) -> StoreResult<Option<KnowledgeBase>> {
    let sql = format!(
        "SELECT {SELECT_BASE_COLUMNS} FROM knowledge_bases
         WHERE id = ?1 AND tenant_id = ?2 AND user_id = ?3"
    );
    Ok(conn
        .query_row(
            &sql,
            params![id, owner.tenant_id(), owner.user_id()],
            knowledge_base_from_row,
        )
        .optional()?)
}

fn query_document(
    conn: &rusqlite::Connection,
    owner: &KnowledgeOwner,
    kb_id: &str,
    id: &str,
) -> StoreResult<Option<KnowledgeDocument>> {
    let sql = format!(
        "SELECT {SELECT_DOCUMENT_COLUMNS} FROM knowledge_documents
         WHERE id = ?1 AND kb_id = ?2 AND tenant_id = ?3 AND user_id = ?4"
    );
    Ok(conn
        .query_row(
            &sql,
            params![id, kb_id, owner.tenant_id(), owner.user_id()],
            knowledge_document_from_row,
        )
        .optional()?)
}

fn query_rows<T, F>(
    conn: &rusqlite::Connection,
    sql: &str,
    args: &[Value],
    mapper: F,
) -> StoreResult<Vec<T>>
where
    F: FnMut(&Row<'_>) -> rusqlite::Result<T>,
{
    let mut stmt = conn.prepare(sql)?;
    let rows = stmt.query_map(params_from_iter(args.iter()), mapper)?;
    let items = rows.collect::<rusqlite::Result<Vec<T>>>()?;
    Ok(items)
}

fn knowledge_base_from_row(row: &Row<'_>) -> rusqlite::Result<KnowledgeBase> {
    Ok(KnowledgeBase {
        id: row.get(0)?,
        name: row.get(1)?,
        description: row.get(2)?,
        created_at: row.get(3)?,
        updated_at: row.get(4)?,
    })
}

fn knowledge_document_summary_from_row(
    row: &Row<'_>,
) -> rusqlite::Result<KnowledgeDocumentSummary> {
    let raw_tags: String = row.get(4)?;
    let tags: Vec<String> = serde_json::from_str(&raw_tags).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(4, Type::Text, Box::new(error))
    })?;
    let format: String = row.get(5)?;
    if !AVAILABLE_KNOWLEDGE_FORMATS.contains(&format.as_str()) {
        return Err(rusqlite::Error::FromSqlConversionFailure(
            5,
            Type::Text,
            format!("unknown knowledge document format: {format}").into(),
        ));
    }
    let bytes: i64 = row.get(6)?;
    let content_bytes = u64::try_from(bytes).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(6, Type::Integer, Box::new(error))
    })?;
    Ok(KnowledgeDocumentSummary {
        id: row.get(0)?,
        kb_id: row.get(1)?,
        title: row.get(2)?,
        source: row.get(3)?,
        tags,
        format,
        content_bytes,
        created_at: row.get(7)?,
        updated_at: row.get(8)?,
    })
}

fn knowledge_document_from_row(row: &Row<'_>) -> rusqlite::Result<KnowledgeDocument> {
    let summary = knowledge_document_summary_from_row(row)?;
    let content: String = row.get(9)?;
    // 完整读取时额外校验正文；绕过 CHECK 写入的空正文或超限正文按损坏数据处理（fail-closed）。
    if content.trim().is_empty()
        || content.len() > KNOWLEDGE_DOCUMENT_CONTENT_MAX_BYTES
        || content.contains('\0')
        || summary.content_bytes != content.len() as u64
    {
        return Err(rusqlite::Error::FromSqlConversionFailure(
            9,
            Type::Text,
            "stored knowledge document content violates the content contract".into(),
        ));
    }
    Ok(KnowledgeDocument { summary, content })
}
