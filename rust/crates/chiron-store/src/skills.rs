//! 按 `(tenant_id, user_id)` 隔离的用户自建 Skills 仓储（schema v9）。
//!
//! 第一切片只保存**用户直接输入的文本指令**：
//! - 每条技能包含 `name`、`description`、`instructions`、`source`、`tags`、`enabled` 与时间戳；
//!   `source` 目前恒为 `manual`，没有安装 / 发现 / 升级来源；
//! - 创建、读取、更新、启停、删除与列表 / 搜索 SQL 全部同时匹配 `tenant_id` 与 `user_id`；
//!   不存在或属于他人 / 其它租户的 id 一律按不存在处理（`None` / `false`），不泄漏存在性；
//! - 名称在 `(tenant_id, user_id)` 内按 Unicode 小写键唯一；重名返回 [`StoreError::Conflict`]，
//!   不覆盖已有技能；
//! - 同一用户最多 [`SKILL_MAX_ENABLED`] 个已启用技能；超过时启用返回 [`StoreError::Conflict`]，
//!   已启用的技能再次启用是幂等的；
//! - 列表 / 搜索是**关键词子串过滤**（空白拆词、全部命中名称 / 描述 / 指令，SQLite `LIKE`，
//!   ASCII 大小写不敏感，`%` `_` `\` 作为字面量），不是语义检索、向量检索或排序相关性；
//! - 失败关闭：**不**自动执行任意代码 / 脚本，不加载本地目录，不访问网络；技能内容是不可信
//!   文本，启用只表示下一次 Agent 回合会把它作为普通系统/上下文指令提供给模型；
//! - 读取时校验数据库中的字段（名称、指令字节数、标签数组、enabled 取值）；
//!   损坏行按错误处理而不是跳过或当成空列表。
//!
//! 上限：名称 64 字符、描述 280 字符、指令 16 KiB、标签最多 8 个且每个最多 32 字符；
//! 列表每页 1..=100，搜索串最多 200 字符 / 8 个词。

use rusqlite::types::{Type, Value};
use rusqlite::{OptionalExtension, Row, params, params_from_iter};
use serde::{Deserialize, Serialize};

use crate::error::{StoreError, StoreResult};
use crate::store::{SqliteStore, new_id, now_ms};

/// 单个技能名称允许的最大字符数（Unicode 标量值，trim 后）。
pub const SKILL_NAME_MAX_CHARS: usize = 64;
/// 技能描述允许的最大字符数（trim 后）。
pub const SKILL_DESCRIPTION_MAX_CHARS: usize = 280;
/// 单条技能指令允许的最大 UTF-8 字节数（16 KiB）。
pub const SKILL_INSTRUCTIONS_MAX_BYTES: usize = 16 * 1024;
/// 来源说明允许的最大字符数。
pub const SKILL_SOURCE_MAX_CHARS: usize = 64;
/// 单条技能允许的最大标签数（去空、去重后）。
pub const SKILL_TAGS_MAX_COUNT: usize = 8;
/// 单个标签允许的最大字符数（trim 后）。
pub const SKILL_TAG_MAX_CHARS: usize = 32;
/// 列表 / 搜索分页 `limit` 的最大值。
pub const SKILL_PAGE_MAX_LIMIT: u32 = 100;
/// 列表 / 搜索分页 `limit` 的默认值。
pub const SKILL_DEFAULT_PAGE_LIMIT: u32 = 20;
/// 搜索串允许的最大字符数。
pub const SKILL_SEARCH_MAX_CHARS: usize = 200;
/// 搜索串最多拆出的词数。
pub const SKILL_SEARCH_MAX_TERMS: usize = 8;
/// 同一用户允许同时启用的技能数上限。
pub const SKILL_MAX_ENABLED: usize = 8;
/// 当前唯一真实存在的来源值：用户手工创建。
pub const SKILL_SOURCE_MANUAL: &str = "manual";
/// 标签 JSON 文本允许的最大字节数。
const SKILL_TAGS_JSON_MAX_BYTES: usize = 2048;
/// `name_key` 列允许的最大字符数（小写化可能让个别字符变长）。
const SKILL_NAME_KEY_MAX_CHARS: usize = 256;

/// 技能归属范围：已认证用户的 `user_id` + `tenant_id`。
///
/// 两个字段都在仓储调用时校验：用户 id 不能为空白、租户必须为正，否则返回
/// [`StoreError::InvalidInput`]（fail-closed）。
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SkillOwner {
    user_id: String,
    tenant_id: i64,
}

impl SkillOwner {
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

/// 一条用户自建技能（归属列不包含在记录内，由调用方的 [`SkillOwner`] 决定）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Skill {
    /// 技能 id（`skill_` 前缀）。
    pub id: String,
    /// 名称（trim 后，1..=64 字符，同一归属内按小写唯一）。
    pub name: String,
    /// 描述（trim 后，可为空，最多 280 字符）。
    pub description: String,
    /// 指令正文（不可信文本，保留原文；非空，最多 16 KiB）。
    pub instructions: String,
    /// 来源；当前恒为 [`SKILL_SOURCE_MANUAL`]。
    pub source: String,
    /// 标签（trim、去空、去重后最多 8 个，每个最多 32 字符）。
    pub tags: Vec<String>,
    /// 是否在后续 Agent 回合中作为上下文指令提供。
    pub enabled: bool,
    /// 创建时间（Unix 毫秒）。
    pub created_at: i64,
    /// 最近更新时间（Unix 毫秒）。
    pub updated_at: i64,
}

impl Skill {
    /// 按 Unicode 小写化的名称键，用于展示与调试；数据库唯一性由仓储维护。
    pub fn name_key(&self) -> String {
        self.name.to_lowercase()
    }
}

/// 创建技能的输入。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewSkill {
    /// 名称；trim 后 1..=64 字符，同一归属内唯一。
    pub name: String,
    /// 描述；trim 后最多 280 字符，缺省为空。
    pub description: String,
    /// 指令正文；trim 后非空，最多 16 KiB，保留原文。
    pub instructions: String,
    /// 标签；会 trim、去空、去重。
    pub tags: Vec<String>,
}

impl NewSkill {
    /// 以名称与指令创建输入；描述为空、无标签。
    pub fn new(name: impl Into<String>, instructions: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            description: String::new(),
            instructions: instructions.into(),
            tags: Vec::new(),
        }
    }

    /// 设置描述。
    pub fn with_description(mut self, description: impl Into<String>) -> Self {
        self.description = description.into();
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

/// 局部更新技能；`None` 字段保持不变。启用状态由 [`SqliteStore::set_skill_enabled`] 单独维护。
///
/// `description: Some("")` 会清空描述，`tags: Some(vec![])` 会清空标签；名称与指令不能清空。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SkillUpdate {
    /// 新名称。
    pub name: Option<String>,
    /// 新描述。
    pub description: Option<String>,
    /// 新指令正文。
    pub instructions: Option<String>,
    /// 新标签。
    pub tags: Option<Vec<String>>,
}

impl SkillUpdate {
    /// 空更新；仓储与网关都会拒绝它。
    pub fn new() -> Self {
        Self::default()
    }

    /// 设置名称。
    pub fn with_name(mut self, name: impl Into<String>) -> Self {
        self.name = Some(name.into());
        self
    }

    /// 设置描述。
    pub fn with_description(mut self, description: impl Into<String>) -> Self {
        self.description = Some(description.into());
        self
    }

    /// 设置指令正文。
    pub fn with_instructions(mut self, instructions: impl Into<String>) -> Self {
        self.instructions = Some(instructions.into());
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

    /// 是否没有任何字段需要更新。
    pub fn is_empty(&self) -> bool {
        self.name.is_none()
            && self.description.is_none()
            && self.instructions.is_none()
            && self.tags.is_none()
    }
}

/// 技能列表 / 搜索条件。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillQuery {
    /// 关键词过滤串；空白拆词，全部命中名称 / 描述 / 指令。
    pub search: Option<String>,
    /// 仅看已启用（`Some(true)`）或仅看已停用（`Some(false)`）；`None` 为全部。
    pub enabled: Option<bool>,
    /// 每页条数（1..=100）。
    pub limit: u32,
    /// 偏移量。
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
    /// 默认条件的查询。
    pub fn new() -> Self {
        Self::default()
    }

    /// 设置关键词过滤。
    pub fn with_search(mut self, search: impl Into<String>) -> Self {
        self.search = Some(search.into());
        self
    }

    /// 只返回指定启用状态的技能。
    pub fn with_enabled(mut self, enabled: bool) -> Self {
        self.enabled = Some(enabled);
        self
    }

    /// 设置分页。
    pub fn with_pagination(mut self, limit: u32, offset: u32) -> Self {
        self.limit = limit;
        self.offset = offset;
        self
    }
}

/// 技能分页结果。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SkillPage {
    /// 当前页技能，按 `updated_at DESC, id DESC`。
    pub items: Vec<Skill>,
    /// 匹配过滤条件的总数。
    pub total: u64,
    /// 本次请求的每页条数。
    pub limit: u32,
    /// 本次请求的偏移量。
    pub offset: u32,
}

impl SkillPage {
    /// 是否还有下一页（`offset + items.len() < total`）。
    pub fn has_more(&self) -> bool {
        !self.items.is_empty() && u64::from(self.offset) + (self.items.len() as u64) < self.total
    }
}

const SELECT_COLUMNS: &str =
    "id, name, description, instructions, source, tags, enabled, created_at, updated_at";

impl SqliteStore {
    /// 在当前 owner 下创建技能，返回落库后的记录（初始为停用）。
    ///
    /// 名称为空白 / 超长 / 含 NUL、描述超长、指令为空 / 超 16 KiB / 含 NUL、标签非法或
    /// 同一归属内重名时返回错误：输入与重名是 [`StoreError::InvalidInput`] /
    /// [`StoreError::Conflict`]，其余为存储错误。调用方归属范围非法同样返回错误。
    pub fn create_skill(&self, owner: &SkillOwner, new: NewSkill) -> StoreResult<Skill> {
        validate_owner(owner)?;
        let name = normalize_required(&new.name, "skill name", SKILL_NAME_MAX_CHARS)?;
        let name_key = skill_name_key(&name)?;
        let description = normalize_optional(
            &new.description,
            "skill description",
            SKILL_DESCRIPTION_MAX_CHARS,
        )?;
        validate_instructions(&new.instructions)?;
        let tags = normalize_tags(new.tags)?;
        let tags_json = tags_json(&tags)?;
        let id = format!("skill_{}", new_id());
        let now = now_ms();
        let mut conn = self.lock()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        if name_taken(&tx, owner, &name_key, None)? {
            return Err(StoreError::Conflict(format!(
                "skill name already exists: {name}"
            )));
        }
        tx.execute(
            "INSERT INTO skills
                (id, tenant_id, user_id, name, name_key, description, instructions, source, tags,
                 enabled, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 0, ?10, ?10)",
            params![
                id,
                owner.tenant_id(),
                owner.user_id(),
                name,
                name_key,
                description,
                new.instructions,
                SKILL_SOURCE_MANUAL,
                tags_json,
                now
            ],
        )?;
        let record = query_skill(&tx, owner, &id)?;
        tx.commit()?;
        match record {
            Some(record) => Ok(record),
            // 刚插入的行在本事务内读不到只可能是存储损坏；返回错误而不是构造假记录。
            None => Err(StoreError::InvalidInput(
                "created skill could not be read back".to_owned(),
            )),
        }
    }

    /// 读取当前 owner 的一个技能；不存在或属于他人 / 其它租户时返回 `Ok(None)`。
    pub fn get_skill(&self, owner: &SkillOwner, id: &str) -> StoreResult<Option<Skill>> {
        validate_owner(owner)?;
        validate_id(id, "skill id")?;
        let conn = self.lock()?;
        query_skill(&conn, owner, id)
    }

    /// 分页列出 / 搜索当前 owner 的技能，按 `updated_at DESC, id DESC`。
    ///
    /// `search` 为 `None` 或仅空白时不过滤；否则按空白拆词，每个词都必须（ASCII 大小写不敏感）
    /// 出现在名称、描述或指令中。`limit` 必须在 `1..=100` 内。
    pub fn list_skills(&self, owner: &SkillOwner, query: &SkillQuery) -> StoreResult<SkillPage> {
        validate_owner(owner)?;
        validate_page(query.limit)?;
        let terms = tokenize_optional(query.search.as_deref())?;
        let mut filter = String::new();
        let mut args: Vec<Value> = vec![
            Value::Integer(owner.tenant_id()),
            Value::Text(owner.user_id().to_owned()),
        ];
        if let Some(enabled) = query.enabled {
            filter.push_str(" AND enabled = ?");
            args.push(Value::Integer(if enabled { 1 } else { 0 }));
        }
        for _ in &terms {
            filter.push_str(
                " AND (name LIKE ? ESCAPE '\\' OR description LIKE ? ESCAPE '\\' \
                 OR instructions LIKE ? ESCAPE '\\')",
            );
        }
        for term in &terms {
            let pattern = like_pattern(term);
            for _ in 0..3 {
                args.push(Value::Text(pattern.clone()));
            }
        }
        let conn = self.lock()?;
        let list_sql = format!(
            "SELECT {SELECT_COLUMNS} FROM skills
             WHERE tenant_id = ? AND user_id = ?{filter}
             ORDER BY updated_at DESC, id DESC LIMIT ? OFFSET ?"
        );
        let mut list_args = args.clone();
        list_args.push(Value::Integer(i64::from(query.limit)));
        list_args.push(Value::Integer(i64::from(query.offset)));
        let items = query_rows(&conn, &list_sql, &list_args, skill_from_row)?;
        let count_sql =
            format!("SELECT COUNT(*) FROM skills WHERE tenant_id = ? AND user_id = ?{filter}");
        let total: i64 =
            conn.query_row(&count_sql, params_from_iter(args.iter()), |row| row.get(0))?;
        Ok(SkillPage {
            items,
            total: count_u64(total)?,
            limit: query.limit,
            offset: query.offset,
        })
    }

    /// 局部更新当前 owner 的一个技能，返回更新后的记录；不存在或属于他人时返回 `Ok(None)`。
    ///
    /// 空更新、非法字段或与同一归属内其它技能重名返回错误（重名为 [`StoreError::Conflict`]）。
    /// 成功时刷新 `updated_at`；不改变来源或启用状态。
    pub fn update_skill(
        &self,
        owner: &SkillOwner,
        id: &str,
        update: SkillUpdate,
    ) -> StoreResult<Option<Skill>> {
        validate_owner(owner)?;
        validate_id(id, "skill id")?;
        if update.is_empty() {
            return Err(StoreError::InvalidInput(
                "skill update must contain at least one field".to_owned(),
            ));
        }
        let name = match update.name {
            Some(raw) => Some(normalize_required(
                &raw,
                "skill name",
                SKILL_NAME_MAX_CHARS,
            )?),
            None => None,
        };
        let description = match update.description {
            Some(raw) => Some(normalize_optional(
                &raw,
                "skill description",
                SKILL_DESCRIPTION_MAX_CHARS,
            )?),
            None => None,
        };
        if let Some(raw) = &update.instructions {
            validate_instructions(raw)?;
        }
        let tags = match update.tags {
            Some(raw) => Some(normalize_tags(raw)?),
            None => None,
        };
        let mut conn = self.lock()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let Some(existing) = query_skill(&tx, owner, id)? else {
            return Ok(None);
        };
        let final_name = name.clone().unwrap_or(existing.name);
        let final_key = skill_name_key(&final_name)?;
        if name.is_some() && name_taken(&tx, owner, &final_key, Some(id))? {
            return Err(StoreError::Conflict(format!(
                "skill name already exists: {final_name}"
            )));
        }
        let final_description = description.unwrap_or(existing.description);
        let final_instructions = update.instructions.unwrap_or(existing.instructions);
        let final_tags = tags.unwrap_or(existing.tags);
        let final_tags_json = tags_json(&final_tags)?;
        let now = now_ms();
        tx.execute(
            "UPDATE skills
             SET name = ?1, name_key = ?2, description = ?3, instructions = ?4, tags = ?5,
                 updated_at = MAX(?6, updated_at + 1)
             WHERE id = ?7 AND tenant_id = ?8 AND user_id = ?9",
            params![
                final_name,
                final_key,
                final_description,
                final_instructions,
                final_tags_json,
                now,
                id,
                owner.tenant_id(),
                owner.user_id()
            ],
        )?;
        let record = query_skill(&tx, owner, id)?;
        tx.commit()?;
        Ok(record)
    }

    /// 启用 / 停用当前 owner 的一个技能，返回更新后的记录。
    ///
    /// 不存在或属于他人时返回 `Ok(None)`。状态未变化时是幂等空操作（不刷新 `updated_at`）。
    /// 启用时若该用户已有 [`SKILL_MAX_ENABLED`] 个已启用技能，返回 [`StoreError::Conflict`]
    /// 并保持原状态不变。停用永远允许。
    pub fn set_skill_enabled(
        &self,
        owner: &SkillOwner,
        id: &str,
        enabled: bool,
    ) -> StoreResult<Option<Skill>> {
        validate_owner(owner)?;
        validate_id(id, "skill id")?;
        let mut conn = self.lock()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let Some(existing) = query_skill(&tx, owner, id)? else {
            return Ok(None);
        };
        if existing.enabled == enabled {
            return Ok(Some(existing));
        }
        if enabled {
            let enabled_count: i64 = tx.query_row(
                "SELECT COUNT(*) FROM skills
                 WHERE tenant_id = ?1 AND user_id = ?2 AND enabled = 1",
                params![owner.tenant_id(), owner.user_id()],
                |row| row.get(0),
            )?;
            if enabled_count >= SKILL_MAX_ENABLED as i64 {
                return Err(StoreError::Conflict(format!(
                    "at most {SKILL_MAX_ENABLED} skills can be enabled at once"
                )));
            }
        }
        let now = now_ms();
        tx.execute(
            "UPDATE skills SET enabled = ?1, updated_at = MAX(?2, updated_at + 1)
             WHERE id = ?3 AND tenant_id = ?4 AND user_id = ?5",
            params![
                if enabled { 1 } else { 0 },
                now,
                id,
                owner.tenant_id(),
                owner.user_id()
            ],
        )?;
        let record = query_skill(&tx, owner, id)?;
        tx.commit()?;
        Ok(record)
    }

    /// 删除当前 owner 的一个技能；返回是否真的删除了一行。
    ///
    /// 属于他人 / 其它租户或不存在的 id 返回 `Ok(false)`，不泄漏存在性。
    pub fn delete_skill(&self, owner: &SkillOwner, id: &str) -> StoreResult<bool> {
        validate_owner(owner)?;
        validate_id(id, "skill id")?;
        let conn = self.lock()?;
        let deleted = conn.execute(
            "DELETE FROM skills WHERE id = ?1 AND tenant_id = ?2 AND user_id = ?3",
            params![id, owner.tenant_id(), owner.user_id()],
        )?;
        Ok(deleted > 0)
    }

    /// 读取当前 owner 已启用的技能，按 `updated_at DESC, id ASC`，最多 [`SKILL_MAX_ENABLED`] 个。
    ///
    /// 这是 Agent 回合上下文注入的唯一读取入口：只返回已启用项，绝不返回停用项、他人项或
    /// 其它租户项。返回值可能少于用户实际启用数（历史数据超过上限时），由调用方严格限量。
    pub fn list_enabled_skills(&self, owner: &SkillOwner) -> StoreResult<Vec<Skill>> {
        validate_owner(owner)?;
        let conn = self.lock()?;
        let sql = format!(
            "SELECT {SELECT_COLUMNS} FROM skills
             WHERE tenant_id = ?1 AND user_id = ?2 AND enabled = 1
             ORDER BY updated_at DESC, id ASC LIMIT ?3"
        );
        let mut stmt = conn.prepare(&sql)?;
        let args = params![owner.tenant_id(), owner.user_id(), SKILL_MAX_ENABLED as i64];
        let rows = stmt.query_map(args, skill_from_row)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }
}

// ------------------------------------------------------------------ validation

fn validate_owner(owner: &SkillOwner) -> StoreResult<()> {
    if owner.user_id().trim().is_empty() {
        return Err(StoreError::InvalidInput(
            "skill owner user_id must not be blank".to_owned(),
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

fn validate_id(id: &str, label: &str) -> StoreResult<()> {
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

fn validate_page(limit: u32) -> StoreResult<()> {
    if !(1..=SKILL_PAGE_MAX_LIMIT).contains(&limit) {
        return Err(StoreError::InvalidInput(format!(
            "skill page limit must be within 1..={SKILL_PAGE_MAX_LIMIT}, got {limit}"
        )));
    }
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

fn skill_name_key(name: &str) -> StoreResult<String> {
    let key = name.to_lowercase();
    if key.chars().count() > SKILL_NAME_KEY_MAX_CHARS {
        return Err(StoreError::InvalidInput(
            "skill name is too long after lowercasing".to_owned(),
        ));
    }
    Ok(key)
}

fn validate_instructions(raw: &str) -> StoreResult<()> {
    if raw.trim().is_empty() {
        return Err(StoreError::InvalidInput(
            "skill instructions must not be blank".to_owned(),
        ));
    }
    if raw.len() > SKILL_INSTRUCTIONS_MAX_BYTES {
        return Err(StoreError::InvalidInput(format!(
            "skill instructions must be at most {SKILL_INSTRUCTIONS_MAX_BYTES} bytes"
        )));
    }
    if raw.contains('\0') {
        return Err(StoreError::InvalidInput(
            "skill instructions must not contain NUL".to_owned(),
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
        if tag.chars().count() > SKILL_TAG_MAX_CHARS {
            return Err(StoreError::InvalidInput(format!(
                "skill tag must be at most {SKILL_TAG_MAX_CHARS} characters"
            )));
        }
        if tag.contains('\0') {
            return Err(StoreError::InvalidInput(
                "skill tag must not contain NUL".to_owned(),
            ));
        }
        if !normalized.iter().any(|existing| existing == tag) {
            normalized.push(tag.to_owned());
        }
    }
    if normalized.len() > SKILL_TAGS_MAX_COUNT {
        return Err(StoreError::InvalidInput(format!(
            "skill must have at most {SKILL_TAGS_MAX_COUNT} tags"
        )));
    }
    Ok(normalized)
}

fn tags_json(tags: &[String]) -> StoreResult<String> {
    let json = serde_json::to_string(tags)?;
    if json.len() > SKILL_TAGS_JSON_MAX_BYTES {
        return Err(StoreError::InvalidInput(format!(
            "skill tags must serialize to at most {SKILL_TAGS_JSON_MAX_BYTES} bytes"
        )));
    }
    Ok(json)
}

fn tokenize_optional(search: Option<&str>) -> StoreResult<Vec<String>> {
    let Some(raw) = search else {
        return Ok(Vec::new());
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }
    if trimmed.chars().count() > SKILL_SEARCH_MAX_CHARS {
        return Err(StoreError::InvalidInput(format!(
            "skill search query must be at most {SKILL_SEARCH_MAX_CHARS} characters"
        )));
    }
    if trimmed.contains('\0') {
        return Err(StoreError::InvalidInput(
            "skill search query must not contain NUL".to_owned(),
        ));
    }
    let terms: Vec<String> = trimmed.split_whitespace().map(str::to_owned).collect();
    if terms.len() > SKILL_SEARCH_MAX_TERMS {
        return Err(StoreError::InvalidInput(format!(
            "skill search query must have at most {SKILL_SEARCH_MAX_TERMS} terms"
        )));
    }
    Ok(terms)
}

/// 转义 SQLite `LIKE` 的通配符（配合 `ESCAPE '\\'` 使用）。
fn escape_like(term: &str) -> String {
    let mut escaped = String::with_capacity(term.len() + 2);
    for ch in term.chars() {
        if matches!(ch, '\\' | '%' | '_') {
            escaped.push('\\');
        }
        escaped.push(ch);
    }
    escaped
}

fn like_pattern(term: &str) -> String {
    format!("%{}%", escape_like(term))
}

fn count_u64(value: i64) -> StoreResult<u64> {
    u64::try_from(value)
        .map_err(|_| StoreError::InvalidInput("skill count is negative or out of range".to_owned()))
}

// ------------------------------------------------------------------ SQL helpers

fn name_taken(
    conn: &rusqlite::Connection,
    owner: &SkillOwner,
    name_key: &str,
    exclude_id: Option<&str>,
) -> StoreResult<bool> {
    let found: Option<String> = match exclude_id {
        Some(exclude_id) => conn
            .query_row(
                "SELECT id FROM skills
                 WHERE tenant_id = ?1 AND user_id = ?2 AND name_key = ?3 AND id <> ?4",
                params![owner.tenant_id(), owner.user_id(), name_key, exclude_id],
                |row| row.get(0),
            )
            .optional()?,
        None => conn
            .query_row(
                "SELECT id FROM skills
                 WHERE tenant_id = ?1 AND user_id = ?2 AND name_key = ?3",
                params![owner.tenant_id(), owner.user_id(), name_key],
                |row| row.get(0),
            )
            .optional()?,
    };
    Ok(found.is_some())
}

fn query_skill(
    conn: &rusqlite::Connection,
    owner: &SkillOwner,
    id: &str,
) -> StoreResult<Option<Skill>> {
    let sql = format!(
        "SELECT {SELECT_COLUMNS} FROM skills
         WHERE id = ?1 AND tenant_id = ?2 AND user_id = ?3"
    );
    Ok(conn
        .query_row(
            &sql,
            params![id, owner.tenant_id(), owner.user_id()],
            skill_from_row,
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

fn corrupt(index: usize, message: impl Into<String>) -> rusqlite::Error {
    let message: String = message.into();
    rusqlite::Error::FromSqlConversionFailure(index, Type::Text, message.into())
}

fn skill_from_row(row: &Row<'_>) -> rusqlite::Result<Skill> {
    let id: String = row.get(0)?;
    let name: String = row.get(1)?;
    let description: String = row.get(2)?;
    let instructions: String = row.get(3)?;
    let source: String = row.get(4)?;
    let raw_tags: String = row.get(5)?;
    let enabled_raw: i64 = row.get(6)?;
    let created_at: i64 = row.get(7)?;
    let updated_at: i64 = row.get(8)?;

    if id.trim().is_empty() || name.trim().is_empty() {
        return Err(corrupt(1, "stored skill id/name is blank"));
    }
    if name.chars().count() > SKILL_NAME_MAX_CHARS {
        return Err(corrupt(1, "stored skill name is too long"));
    }
    if description.chars().count() > SKILL_DESCRIPTION_MAX_CHARS {
        return Err(corrupt(2, "stored skill description is too long"));
    }
    if instructions.trim().is_empty()
        || instructions.len() > SKILL_INSTRUCTIONS_MAX_BYTES
        || instructions.contains('\0')
    {
        return Err(corrupt(3, "stored skill instructions violate the contract"));
    }
    if source.trim().is_empty() || source.chars().count() > SKILL_SOURCE_MAX_CHARS {
        return Err(corrupt(4, "stored skill source violates the contract"));
    }
    if raw_tags.len() > SKILL_TAGS_JSON_MAX_BYTES {
        return Err(corrupt(5, "stored skill tags are too large"));
    }
    let tags: Vec<String> = serde_json::from_str(&raw_tags)
        .map_err(|error| corrupt(5, format!("stored skill tags are not valid JSON: {error}")))?;
    if tags.len() > SKILL_TAGS_MAX_COUNT
        || tags
            .iter()
            .any(|tag| tag.trim().is_empty() || tag.chars().count() > SKILL_TAG_MAX_CHARS)
    {
        return Err(corrupt(5, "stored skill tags violate the contract"));
    }
    let enabled = match enabled_raw {
        0 => false,
        1 => true,
        _ => return Err(corrupt(6, "stored skill enabled flag is not 0 or 1")),
    };
    if updated_at < created_at {
        return Err(corrupt(8, "stored skill updated_at precedes created_at"));
    }
    Ok(Skill {
        id,
        name,
        description,
        instructions,
        source,
        tags,
        enabled,
        created_at,
        updated_at,
    })
}
