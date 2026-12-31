//! 按 `(tenant_id, user_id)` 隔离的记忆（Memory）仓储：手动 CRUD / 关键词检索 / 清理。
//!
//! 自动抽取、候选审核、整理去重、导入导出与保留策略在
//! [`crate::memory_automation`]；这里只保留手动路径与两边共用的校验 / 过滤辅助函数。
//! [`MemoryRecord::source`] 对手动创建恒为 [`MEMORY_SOURCE_MANUAL`]；自动化路径写入的条目
//! 来源为 `extraction` / `import`（见 schema v23）。**不**存在 LLM 语义抽取或 embedding /
//! 向量检索；关键词检索仍是 SQLite `LIKE` 子串匹配。
//!
//! - 归属作用域由 [`MemoryOwner`]（已认证用户的 `user_id` + `tenant_id`）给出，所有读写
//!   SQL 都同时匹配这两列；跨用户 / 跨租户的 id 读取返回 `None`，更新 / 删除返回未命中。
//! - `scope`（[`MemoryLevel`]）区分用户级（`user`）与会话级（`session`）条目。会话级必须带
//!   一个属于同一 owner + tenant 的 `session_id`，在创建时校验（不会跨用户引用他人会话）；
//!   `scope` 创建后不可修改。
//! - 搜索是**关键词检索**：按空白拆分的每个词都必须出现在 `content` 或 `tags` 中（SQLite
//!   `LIKE` 子串匹配，ASCII 大小写不敏感、其它字符按字节精确匹配；没有分词、词干、排序或
//!   语义相似度）。`%` / `_` / `\` 会被转义，不会被当作通配符。
//! - 上限：单条内容 4000 字符（trim 后保存）、最多 16 个标签、每个标签最多 48 字符、
//!   每个 owner 最多 500 条；分页 `limit` 1..=100，默认 20。超限 / 非法输入返回
//!   [`StoreError::InvalidInput`]（网关映射为 400），不会静默截断。
//! - 会话删除不会自动删除引用它的会话级记忆（`session_id` 不是外键，以免让既有会话删除
//!   因外键失败）；如需清理请按 `session_id` 过滤并调用 `purge_memories`。
//! - v23 起 `superseded_by` 非空的记忆（被整理合并替代）对读取 / 列表 / 检索 / 更新 /
//!   删除 / 导出不可见，也不计入 500 条上限；`purge_memories` 仍可按条件清理它们。删除记忆会
//!   在同一事务内删除其来源快照与派生的已接受候选。

use rusqlite::types::Value;
use rusqlite::{OptionalExtension, params, params_from_iter};
use serde::{Deserialize, Serialize};

use crate::error::{StoreError, StoreResult};
use crate::store::{SqliteStore, new_id, now_ms};

/// 单条记忆内容允许的最大字符数（trim 后；按 Unicode 标量值计）。
pub const MEMORY_CONTENT_MAX_CHARS: usize = 4000;
/// 单条记忆允许的最大标签数。
pub const MEMORY_MAX_TAGS: usize = 16;
/// 单个标签允许的最大字符数。
pub const MEMORY_TAG_MAX_CHARS: usize = 48;
/// 每个 `(tenant_id, user_id)` 允许的记忆条数上限。
pub const MEMORY_MAX_PER_OWNER: u32 = 500;
/// 列表分页允许的最大 `limit`。
pub const MEMORY_PAGE_MAX_LIMIT: u32 = 100;
/// 列表分页默认 `limit`。
pub const MEMORY_DEFAULT_PAGE_LIMIT: u32 = 20;
/// 关键词检索查询串的最大字符数。
pub const MEMORY_SEARCH_MAX_CHARS: usize = 100;
/// 当前唯一可用的来源：手动创建 / 编辑。
pub const MEMORY_SOURCE_MANUAL: &str = "manual";

pub(crate) const SELECT_MEMORY_COLUMNS: &str =
    "id, content, kind, scope, session_id, tags, source, created_at, updated_at";

/// 记忆种类（用户可手动选择，不代表任何自动生成语义）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MemoryKind {
    /// 事实。
    Fact,
    /// 偏好。
    Preference,
    /// 摘要（当前仅由用户手写，没有自动摘要生成）。
    Summary,
    /// 普通笔记。
    Note,
}

impl MemoryKind {
    /// 全部种类，供筛选 / 校验使用。
    pub const ALL: [Self; 4] = [Self::Fact, Self::Preference, Self::Summary, Self::Note];

    /// 数据库与 HTTP 使用的稳定小写字符串。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Fact => "fact",
            Self::Preference => "preference",
            Self::Summary => "summary",
            Self::Note => "note",
        }
    }

    /// 从数据库字符串恢复；未知值返回 `None`。
    pub fn from_db(raw: &str) -> Option<Self> {
        match raw {
            "fact" => Some(Self::Fact),
            "preference" => Some(Self::Preference),
            "summary" => Some(Self::Summary),
            "note" => Some(Self::Note),
            _ => None,
        }
    }
}

/// 记忆的作用域级别：用户级或会话级。创建后不可修改。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MemoryLevel {
    /// 用户级记忆：不带 `session_id`。
    User,
    /// 会话级记忆：必须带一个属于当前 owner + tenant 的 `session_id`。
    Session,
}

impl MemoryLevel {
    /// 全部级别，供筛选 / 校验使用。
    pub const ALL: [Self; 2] = [Self::User, Self::Session];

    /// 数据库与 HTTP 使用的稳定小写字符串。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Session => "session",
        }
    }

    /// 从数据库字符串恢复；未知值返回 `None`。
    pub fn from_db(raw: &str) -> Option<Self> {
        match raw {
            "user" => Some(Self::User),
            "session" => Some(Self::Session),
            _ => None,
        }
    }
}

/// 记忆归属：已认证用户的 `user_id` + `tenant_id`。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemoryOwner {
    user_id: String,
    tenant_id: i64,
}

impl MemoryOwner {
    /// 构造归属；空白用户 id 或非正租户会在每次读写时被拒绝。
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

/// 一条持久化记忆。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MemoryRecord {
    /// 记忆 id。
    pub id: String,
    /// 内容（trim 后保存，最多 4000 字符）。
    pub content: String,
    /// 种类。
    pub kind: MemoryKind,
    /// 用户级 / 会话级。
    pub scope: MemoryLevel,
    /// 会话级条目所属会话 id；用户级为 `None`。
    pub session_id: Option<String>,
    /// 标签（去重后最多 16 个）。
    pub tags: Vec<String>,
    /// 来源；当前恒为 [`MEMORY_SOURCE_MANUAL`]。
    pub source: String,
    /// 创建时间（Unix 毫秒）。
    pub created_at: i64,
    /// 最后更新时间（Unix 毫秒）。
    pub updated_at: i64,
}

/// [`SqliteStore::create_memory`] 的输入。来源固定为手动，调用方不能指定。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewMemory {
    /// 内容；空白或超过 4000 字符会被拒绝。
    pub content: String,
    /// 种类。
    pub kind: MemoryKind,
    /// 用户级 / 会话级。
    pub scope: MemoryLevel,
    /// 会话级条目的会话 id；用户级必须为 `None`。
    pub session_id: Option<String>,
    /// 标签；最多 16 个，逐个 trim、去掉前导 `#`、按 ASCII 大小写去重。
    pub tags: Vec<String>,
}

impl NewMemory {
    /// 用内容、种类与级别构造输入；会话级需再用 [`NewMemory::with_session_id`] 指定会话。
    pub fn new(content: impl Into<String>, kind: MemoryKind, scope: MemoryLevel) -> Self {
        Self {
            content: content.into(),
            kind,
            scope,
            session_id: None,
            tags: Vec::new(),
        }
    }

    /// 指定会话 id（仅会话级使用）。
    pub fn with_session_id(mut self, session_id: impl Into<String>) -> Self {
        self.session_id = Some(session_id.into());
        self
    }

    /// 指定标签列表。
    pub fn with_tags(mut self, tags: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.tags = tags.into_iter().map(Into::into).collect();
        self
    }
}

/// [`SqliteStore::update_memory`] 的输入：`None` 字段保持原值。
///
/// `scope` / `session_id` / `source` 不可修改；变更作用域需要删除后重建。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MemoryUpdate {
    /// 新内容（trim 后保存）；`Some` 时不能为空白或超限。
    pub content: Option<String>,
    /// 新种类。
    pub kind: Option<MemoryKind>,
    /// 新标签列表；整体替换，校验规则同创建。
    pub tags: Option<Vec<String>>,
}

impl MemoryUpdate {
    /// 空更新（不修改任何字段）。
    pub fn new() -> Self {
        Self::default()
    }

    /// 替换内容。
    pub fn with_content(mut self, content: impl Into<String>) -> Self {
        self.content = Some(content.into());
        self
    }

    /// 替换种类。
    pub fn with_kind(mut self, kind: MemoryKind) -> Self {
        self.kind = Some(kind);
        self
    }

    /// 替换标签。
    pub fn with_tags(mut self, tags: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.tags = Some(tags.into_iter().map(Into::into).collect());
        self
    }

    /// 是否没有任何要修改的字段。
    pub fn is_empty(&self) -> bool {
        self.content.is_none() && self.kind.is_none() && self.tags.is_none()
    }
}

/// 记忆列表查询：种类 / 级别 / 会话过滤 + 关键词 + 分页。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemoryQuery {
    /// 只返回该种类。
    pub kind: Option<MemoryKind>,
    /// 只返回该级别。
    pub scope: Option<MemoryLevel>,
    /// 只返回该会话的条目（必须非空白；不能与 `scope = User` 同时使用）。
    pub session_id: Option<String>,
    /// 关键词检索串；空白视为未提供，最多 100 字符。
    pub search: Option<String>,
    /// 每页条数（1..=100）。
    pub limit: u32,
    /// 偏移量。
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
    /// 默认分页（第一页 20 条）。
    pub fn new() -> Self {
        Self::default()
    }

    /// 按种类过滤。
    pub fn with_kind(mut self, kind: MemoryKind) -> Self {
        self.kind = Some(kind);
        self
    }

    /// 按级别过滤。
    pub fn with_scope(mut self, scope: MemoryLevel) -> Self {
        self.scope = Some(scope);
        self
    }

    /// 按会话过滤。
    pub fn with_session_id(mut self, session_id: impl Into<String>) -> Self {
        self.session_id = Some(session_id.into());
        self
    }

    /// 关键词检索。
    pub fn with_search(mut self, search: impl Into<String>) -> Self {
        self.search = Some(search.into());
        self
    }

    /// 分页。
    pub fn with_pagination(mut self, limit: u32, offset: u32) -> Self {
        self.limit = limit;
        self.offset = offset;
        self
    }
}

/// 一页记忆。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct MemoryPage {
    /// 当前页条目。
    #[serde(default)]
    pub items: Vec<MemoryRecord>,
    /// 满足过滤条件的总数。
    #[serde(default)]
    pub total: u64,
    /// 请求的每页条数。
    #[serde(default)]
    pub limit: u32,
    /// 请求的偏移量。
    #[serde(default)]
    pub offset: u32,
}

/// [`SqliteStore::purge_memories`] 的过滤条件；全部为 `None` 表示清空当前 owner 的全部记忆。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MemoryPurge {
    /// 只清理该种类。
    pub kind: Option<MemoryKind>,
    /// 只清理该级别。
    pub scope: Option<MemoryLevel>,
    /// 只清理该会话的条目（必须非空白；不能与 `scope = User` 同时使用）。
    pub session_id: Option<String>,
    /// 只清理 `updated_at` 严格早于该 Unix 毫秒时间戳的条目；必须是不晚于当前时间的正数。
    pub older_than: Option<i64>,
}

impl MemoryPurge {
    /// 清空全部（仍需调用方显式确认）。
    pub fn all() -> Self {
        Self::default()
    }

    /// 限定种类。
    pub fn with_kind(mut self, kind: MemoryKind) -> Self {
        self.kind = Some(kind);
        self
    }

    /// 限定级别。
    pub fn with_scope(mut self, scope: MemoryLevel) -> Self {
        self.scope = Some(scope);
        self
    }

    /// 限定会话。
    pub fn with_session_id(mut self, session_id: impl Into<String>) -> Self {
        self.session_id = Some(session_id.into());
        self
    }

    /// 限定只清理 `updated_at` 早于给定 Unix 毫秒时间戳的条目。
    pub fn with_older_than(mut self, older_than: i64) -> Self {
        self.older_than = Some(older_than);
        self
    }
}

/// 校验归属：用户 id 不能为空白，租户必须为正。
pub(crate) fn validate_owner(owner: &MemoryOwner) -> StoreResult<()> {
    if owner.user_id().trim().is_empty() {
        return Err(StoreError::InvalidInput(
            "memory owner user_id must not be blank".to_owned(),
        ));
    }
    if owner.tenant_id() <= 0 {
        return Err(StoreError::InvalidInput(
            "memory owner tenant_id must be positive".to_owned(),
        ));
    }
    Ok(())
}

/// 校验并规范化内容：trim 后非空，且不超过 [`MEMORY_CONTENT_MAX_CHARS`] 字符。
pub(crate) fn normalize_content(raw: &str) -> StoreResult<String> {
    let content = raw.trim();
    if content.is_empty() {
        return Err(StoreError::InvalidInput(
            "memory content must not be blank".to_owned(),
        ));
    }
    if content.chars().count() > MEMORY_CONTENT_MAX_CHARS {
        return Err(StoreError::InvalidInput(format!(
            "memory content exceeds {MEMORY_CONTENT_MAX_CHARS} characters"
        )));
    }
    Ok(content.to_owned())
}

/// 校验并规范化标签：去空白、去前导 `#`、拒绝空标签/控制字符/超长，按 ASCII 大小写去重。
pub(crate) fn normalize_tags(raw: &[String]) -> StoreResult<Vec<String>> {
    if raw.len() > MEMORY_MAX_TAGS {
        return Err(StoreError::InvalidInput(format!(
            "a memory may have at most {MEMORY_MAX_TAGS} tags"
        )));
    }
    let mut tags: Vec<String> = Vec::with_capacity(raw.len());
    for raw_tag in raw {
        let tag = raw_tag.trim().trim_start_matches('#').trim();
        if tag.is_empty() {
            return Err(StoreError::InvalidInput(
                "memory tags must not be blank".to_owned(),
            ));
        }
        if tag.chars().count() > MEMORY_TAG_MAX_CHARS {
            return Err(StoreError::InvalidInput(format!(
                "a memory tag must not exceed {MEMORY_TAG_MAX_CHARS} characters"
            )));
        }
        if tag.chars().any(char::is_control) {
            return Err(StoreError::InvalidInput(
                "memory tags must not contain control characters".to_owned(),
            ));
        }
        if !tags
            .iter()
            .any(|existing| existing.eq_ignore_ascii_case(tag))
        {
            tags.push(tag.to_owned());
        }
    }
    Ok(tags)
}

/// 校验会话级归属：必须提供非空 `session_id`，且会话属于同一 owner + tenant。
///
/// 用户级不允许携带 `session_id`。返回规范化后的 session id（用户级为 `None`）。
fn normalize_session(
    conn: &rusqlite::Connection,
    owner: &MemoryOwner,
    scope: MemoryLevel,
    session_id: Option<&str>,
) -> StoreResult<Option<String>> {
    let session_id = session_id.map(str::trim).filter(|id| !id.is_empty());
    match (scope, session_id) {
        (MemoryLevel::User, Some(_)) => Err(StoreError::InvalidInput(
            "user-scoped memories must not set session_id".to_owned(),
        )),
        (MemoryLevel::User, None) => Ok(None),
        (MemoryLevel::Session, None) => Err(StoreError::InvalidInput(
            "session-scoped memories require a session_id".to_owned(),
        )),
        (MemoryLevel::Session, Some(session_id)) => {
            let exists: Option<i64> = conn
                .query_row(
                    "SELECT 1 FROM sessions
                     WHERE id = ?1 AND owner_id = ?2 AND tenant_id = ?3",
                    params![session_id, owner.user_id(), owner.tenant_id()],
                    |row| row.get(0),
                )
                .optional()?;
            if exists.is_none() {
                return Err(StoreError::InvalidInput(
                    "memory session_id does not belong to this user and tenant".to_owned(),
                ));
            }
            Ok(Some(session_id.to_owned()))
        }
    }
}

/// 校验关键词查询串：trim 后非空（空视为未提供），不超过 [`MEMORY_SEARCH_MAX_CHARS`] 字符。
pub(crate) fn normalize_search(raw: Option<&str>) -> StoreResult<Option<String>> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    let search = raw.trim();
    if search.is_empty() {
        return Ok(None);
    }
    if search.chars().count() > MEMORY_SEARCH_MAX_CHARS {
        return Err(StoreError::InvalidInput(format!(
            "memory search must not exceed {MEMORY_SEARCH_MAX_CHARS} characters"
        )));
    }
    Ok(Some(search.to_owned()))
}

/// 校验分页：`limit` 必须在 `1..=MEMORY_PAGE_MAX_LIMIT`。
fn validate_page(limit: u32, offset: u32) -> StoreResult<()> {
    if !(1..=MEMORY_PAGE_MAX_LIMIT).contains(&limit) {
        return Err(StoreError::InvalidInput(format!(
            "memory limit must be between 1 and {MEMORY_PAGE_MAX_LIMIT}"
        )));
    }
    let _ = offset;
    Ok(())
}

/// 把关键词拆成空白分隔的词，并转义 SQLite `LIKE` 通配符（`\`、`%`、`_`）。
pub(crate) fn like_patterns(search: &str) -> Vec<String> {
    search
        .split_whitespace()
        .map(|term| {
            let mut escaped = String::with_capacity(term.len() + 2);
            escaped.push('%');
            for ch in term.chars() {
                if matches!(ch, '\\' | '%' | '_') {
                    escaped.push('\\');
                }
                escaped.push(ch);
            }
            escaped.push('%');
            escaped
        })
        .collect()
}

/// 构建列表 / 计数共用的 `WHERE` 子句与绑定值；返回子句（从 `tenant_id = ?1` 开始）。
pub(crate) fn build_filter(
    owner: &MemoryOwner,
    query: &MemoryQuery,
    search: &[String],
) -> (String, Vec<Value>) {
    let mut sql = String::from("tenant_id = ?1 AND user_id = ?2 AND superseded_by IS NULL");
    let mut values = vec![
        Value::Integer(owner.tenant_id()),
        Value::Text(owner.user_id().to_owned()),
    ];
    if let Some(kind) = query.kind {
        values.push(Value::Text(kind.as_str().to_owned()));
        sql.push_str(&format!(" AND kind = ?{}", values.len()));
    }
    if let Some(scope) = query.scope {
        values.push(Value::Text(scope.as_str().to_owned()));
        sql.push_str(&format!(" AND scope = ?{}", values.len()));
    }
    if let Some(session_id) = &query.session_id {
        values.push(Value::Text(session_id.clone()));
        sql.push_str(&format!(" AND session_id = ?{}", values.len()));
    }
    for pattern in search {
        values.push(Value::Text(pattern.clone()));
        let n = values.len();
        sql.push_str(&format!(
            " AND (content LIKE ?{n} ESCAPE '\\' OR tags LIKE ?{n} ESCAPE '\\')"
        ));
    }
    (sql, values)
}

/// 从一行恢复 [`MemoryRecord`]。
pub(crate) fn memory_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<MemoryRecord> {
    let kind: String = row.get(2)?;
    let scope: String = row.get(3)?;
    let tags: String = row.get(5)?;
    Ok(MemoryRecord {
        id: row.get(0)?,
        content: row.get(1)?,
        kind: MemoryKind::from_db(&kind).ok_or(rusqlite::Error::InvalidQuery)?,
        scope: MemoryLevel::from_db(&scope).ok_or(rusqlite::Error::InvalidQuery)?,
        session_id: row.get(4)?,
        tags: serde_json::from_str(&tags).map_err(|_| rusqlite::Error::InvalidQuery)?,
        source: row.get(6)?,
        created_at: row.get(7)?,
        updated_at: row.get(8)?,
    })
}

impl SqliteStore {
    /// 创建一条手动记忆；id 自动生成，`source` 固定为 `manual`。
    ///
    /// 校验归属、内容、标签、作用域 / 会话归属与每个 owner 的 500 条上限；任何失败都不写入。
    /// 数量上限检查与插入在同一 `IMMEDIATE` 事务内，避免并发超卖。
    pub fn create_memory(&self, owner: &MemoryOwner, new: NewMemory) -> StoreResult<MemoryRecord> {
        validate_owner(owner)?;
        let content = normalize_content(&new.content)?;
        let tags = normalize_tags(&new.tags)?;
        let tags_json = serde_json::to_string(&tags)?;
        let content_hash = crate::memory_automation::memory_content_hash(&content);
        let mut conn = self.lock()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let session_id = normalize_session(&tx, owner, new.scope, new.session_id.as_deref())?;
        let count: i64 = tx.query_row(
            "SELECT COUNT(*) FROM memories
             WHERE tenant_id = ?1 AND user_id = ?2 AND superseded_by IS NULL",
            params![owner.tenant_id(), owner.user_id()],
            |row| row.get(0),
        )?;
        if count >= i64::from(MEMORY_MAX_PER_OWNER) {
            return Err(StoreError::InvalidInput(format!(
                "memory limit reached: at most {MEMORY_MAX_PER_OWNER} memories per user"
            )));
        }
        let id = new_id();
        let created_at = now_ms();
        let record = MemoryRecord {
            id: id.clone(),
            content,
            kind: new.kind,
            scope: new.scope,
            session_id: session_id.clone(),
            tags,
            source: MEMORY_SOURCE_MANUAL.to_owned(),
            created_at,
            updated_at: created_at,
        };
        tx.execute(
            "INSERT INTO memories
                (id, tenant_id, user_id, content, kind, scope, session_id, tags, source,
                 created_at, updated_at, content_hash)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
            params![
                record.id,
                owner.tenant_id(),
                owner.user_id(),
                record.content,
                record.kind.as_str(),
                record.scope.as_str(),
                record.session_id,
                tags_json,
                record.source,
                record.created_at,
                record.updated_at,
                content_hash,
            ],
        )?;
        tx.commit()?;
        Ok(record)
    }

    /// 按 id 读取当前 owner 的一条记忆；不存在或属于其他用户 / 租户时返回 `None`。
    pub fn get_memory(&self, owner: &MemoryOwner, id: &str) -> StoreResult<Option<MemoryRecord>> {
        validate_owner(owner)?;
        let conn = self.lock()?;
        conn.query_row(
            &format!(
                "SELECT {SELECT_MEMORY_COLUMNS} FROM memories
                 WHERE id = ?1 AND tenant_id = ?2 AND user_id = ?3 AND superseded_by IS NULL"
            ),
            params![id, owner.tenant_id(), owner.user_id()],
            memory_from_row,
        )
        .optional()
        .map_err(StoreError::from)
    }

    /// 分页列出当前 owner 的记忆，可按种类 / 级别 / 会话过滤并做关键词检索。
    ///
    /// 结果按 `updated_at DESC, id DESC` 排序；`total` 是过滤后的总数，不受分页影响。
    /// 关键词为空白时不过滤；多词之间是 AND，每词在 `content` 或 `tags` 中出现即命中。
    pub fn list_memories(
        &self,
        owner: &MemoryOwner,
        query: &MemoryQuery,
    ) -> StoreResult<MemoryPage> {
        validate_owner(owner)?;
        validate_page(query.limit, query.offset)?;
        if let Some(session_id) = &query.session_id
            && session_id.trim().is_empty()
        {
            return Err(StoreError::InvalidInput(
                "memory session_id filter must not be blank".to_owned(),
            ));
        }
        if query.session_id.is_some() && query.scope == Some(MemoryLevel::User) {
            return Err(StoreError::InvalidInput(
                "user-scoped memories never belong to a session".to_owned(),
            ));
        }
        let search = normalize_search(query.search.as_deref())?;
        let patterns = search.as_deref().map(like_patterns).unwrap_or_default();
        let (filter, mut values) = build_filter(owner, query, &patterns);
        let conn = self.lock()?;
        let total: i64 = conn.query_row(
            &format!("SELECT COUNT(*) FROM memories WHERE {filter}"),
            params_from_iter(values.iter()),
            |row| row.get(0),
        )?;
        let limit = i64::from(query.limit);
        let offset = i64::from(query.offset);
        values.push(Value::Integer(limit));
        values.push(Value::Integer(offset));
        let sql = format!(
            "SELECT {SELECT_MEMORY_COLUMNS} FROM memories WHERE {filter}
             ORDER BY updated_at DESC, id DESC
             LIMIT ?{} OFFSET ?{}",
            values.len() - 1,
            values.len()
        );
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(params_from_iter(values.iter()), memory_from_row)?;
        let items = rows.collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(MemoryPage {
            items,
            total: u64::try_from(total).unwrap_or(0),
            limit: query.limit,
            offset: query.offset,
        })
    }

    /// 修改当前 owner 一条记忆的 `content` / `kind` / `tags`。
    ///
    /// 返回 `Ok(None)` 表示 id 不存在或属于其他用户 / 租户；`scope` / `session_id` / `source`
    /// 不可修改。空更新原样返回当前记录；所有校验先于写入，失败不会留下部分修改。
    pub fn update_memory(
        &self,
        owner: &MemoryOwner,
        id: &str,
        update: MemoryUpdate,
    ) -> StoreResult<Option<MemoryRecord>> {
        validate_owner(owner)?;
        let new_content = update
            .content
            .as_deref()
            .map(normalize_content)
            .transpose()?;
        let new_tags = update.tags.as_deref().map(normalize_tags).transpose()?;
        let mut conn = self.lock()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let existing: Option<MemoryRecord> = tx
            .query_row(
                &format!(
                    "SELECT {SELECT_MEMORY_COLUMNS} FROM memories
                     WHERE id = ?1 AND tenant_id = ?2 AND user_id = ?3
                       AND superseded_by IS NULL"
                ),
                params![id, owner.tenant_id(), owner.user_id()],
                memory_from_row,
            )
            .optional()?;
        let Some(mut record) = existing else {
            return Ok(None);
        };
        if update.is_empty() {
            return Ok(Some(record));
        }
        if let Some(content) = new_content {
            record.content = content;
        }
        if let Some(kind) = update.kind {
            record.kind = kind;
        }
        if let Some(tags) = new_tags {
            record.tags = tags;
        }
        record.updated_at = now_ms().max(record.created_at).max(record.updated_at);
        let tags_json = serde_json::to_string(&record.tags)?;
        let content_hash = crate::memory_automation::memory_content_hash(&record.content);
        tx.execute(
            "UPDATE memories
             SET content = ?1, kind = ?2, tags = ?3, updated_at = ?4, content_hash = ?5
             WHERE id = ?6 AND tenant_id = ?7 AND user_id = ?8 AND superseded_by IS NULL",
            params![
                record.content,
                record.kind.as_str(),
                tags_json,
                record.updated_at,
                content_hash,
                record.id,
                owner.tenant_id(),
                owner.user_id(),
            ],
        )?;
        tx.commit()?;
        Ok(Some(record))
    }

    /// 删除当前 owner 的一条记忆；返回是否真的删除了一行（不存在 / 属于他人时为 `false`）。
    ///
    /// 同一事务内删除它的来源快照（`memory_sources`）与派生的已接受候选；失败整体回滚。
    /// 被整理替代（`superseded_by` 非空）的行对删除同样不可见，返回 `false`；它们可由
    /// `purge_memories` / 保留策略物理清理。
    pub fn delete_memory(&self, owner: &MemoryOwner, id: &str) -> StoreResult<bool> {
        validate_owner(owner)?;
        let mut conn = self.lock()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        tx.execute(
            "DELETE FROM memory_sources WHERE tenant_id = ?1 AND user_id = ?2 AND memory_id = ?3",
            params![owner.tenant_id(), owner.user_id(), id],
        )?;
        tx.execute(
            "DELETE FROM memory_candidates WHERE tenant_id = ?1 AND user_id = ?2 AND memory_id = ?3",
            params![owner.tenant_id(), owner.user_id(), id],
        )?;
        let deleted = tx.execute(
            "DELETE FROM memories
             WHERE id = ?1 AND tenant_id = ?2 AND user_id = ?3 AND superseded_by IS NULL",
            params![id, owner.tenant_id(), owner.user_id()],
        )?;
        tx.commit()?;
        Ok(deleted > 0)
    }

    /// 清理当前 owner 记忆：可按种类 / 级别 / 会话 / `older_than` 过滤，全部为 `None` 时清空全部。
    ///
    /// `older_than` 只匹配 `updated_at` 严格早于该 Unix 毫秒时间戳的记忆，且该时间戳必须是
    /// 正数、不晚于当前时间（防止误传未来时间导致清空）。被清理记忆的来源快照与派生的已接受
    /// 候选在同一事务内删除；待审核 / 已拒绝候选不在此接口清理（由保留策略按过期处理）。
    ///
    /// 返回删除的行数；只影响与 owner 的 `(tenant_id, user_id)` 精确匹配的记录。
    pub fn purge_memories(&self, owner: &MemoryOwner, purge: &MemoryPurge) -> StoreResult<u64> {
        let mut conn = self.lock()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let deleted = purge_memories_in_tx(&tx, owner, purge)?;
        tx.commit()?;
        Ok(deleted)
    }
}

/// 构建记忆清理的 `WHERE` 子句与绑定值（以 `tenant_id = ?1 AND user_id = ?2` 开头）；
/// 同时校验 owner、会话过滤、`older_than` 的取值范围。`purge` 的 `scope = User` 不能带会话。
pub(crate) fn build_purge_filter(
    owner: &MemoryOwner,
    purge: &MemoryPurge,
) -> StoreResult<(String, Vec<Value>)> {
    validate_owner(owner)?;
    if let Some(session_id) = &purge.session_id
        && session_id.trim().is_empty()
    {
        return Err(StoreError::InvalidInput(
            "memory session_id filter must not be blank".to_owned(),
        ));
    }
    if purge.session_id.is_some() && purge.scope == Some(MemoryLevel::User) {
        return Err(StoreError::InvalidInput(
            "user-scoped memories never belong to a session".to_owned(),
        ));
    }
    if let Some(cutoff) = purge.older_than
        && (cutoff <= 0 || cutoff > now_ms())
    {
        return Err(StoreError::InvalidInput(
            "memory older_than must be a positive Unix millisecond timestamp not in the future"
                .to_owned(),
        ));
    }
    let mut sql = String::from("tenant_id = ?1 AND user_id = ?2");
    let mut values = vec![
        Value::Integer(owner.tenant_id()),
        Value::Text(owner.user_id().to_owned()),
    ];
    if let Some(kind) = purge.kind {
        values.push(Value::Text(kind.as_str().to_owned()));
        sql.push_str(&format!(" AND kind = ?{}", values.len()));
    }
    if let Some(scope) = purge.scope {
        values.push(Value::Text(scope.as_str().to_owned()));
        sql.push_str(&format!(" AND scope = ?{}", values.len()));
    }
    if let Some(session_id) = &purge.session_id {
        values.push(Value::Text(session_id.trim().to_owned()));
        sql.push_str(&format!(" AND session_id = ?{}", values.len()));
    }
    if let Some(cutoff) = purge.older_than {
        values.push(Value::Integer(cutoff));
        sql.push_str(&format!(" AND updated_at < ?{}", values.len()));
    }
    Ok((sql, values))
}

/// 在调用方事务内清理匹配的记忆及其来源快照 / 派生的已接受候选，返回删除的记忆行数。
///
/// 供 [`SqliteStore::purge_memories`] 与保留策略共用；`purge` 的过滤条件由
/// [`build_purge_filter`] 校验。待审核 / 已拒绝候选不在此处删除。
pub(crate) fn purge_memories_in_tx(
    tx: &rusqlite::Transaction<'_>,
    owner: &MemoryOwner,
    purge: &MemoryPurge,
) -> StoreResult<u64> {
    let (where_sql, values) = build_purge_filter(owner, purge)?;
    tx.execute(
        &format!(
            "DELETE FROM memory_sources
             WHERE tenant_id = ?1 AND user_id = ?2
               AND memory_id IN (SELECT id FROM memories WHERE {where_sql})"
        ),
        params_from_iter(values.iter()),
    )?;
    tx.execute(
        &format!(
            "DELETE FROM memory_candidates
             WHERE tenant_id = ?1 AND user_id = ?2
               AND memory_id IN (SELECT id FROM memories WHERE {where_sql})"
        ),
        params_from_iter(values.iter()),
    )?;
    let deleted = tx.execute(
        &format!("DELETE FROM memories WHERE {where_sql}"),
        params_from_iter(values.iter()),
    )?;
    Ok(deleted as u64)
}
