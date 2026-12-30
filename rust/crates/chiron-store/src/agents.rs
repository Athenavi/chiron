//! 按 `(tenant_id, user_id)` 隔离的 Agent Profiles 仓储（schema v10）。
//!
//! 第一切片只保存**用户自己编写的 Agent 配置**：
//! - 每条 profile 包含 `name`、`description`、`instructions`（系统指令）、`model`
//!   （可选模型名引用）、`tools`（工具名列表）、`visibility`、`enabled` 与时间戳；
//! - 创建、读取、更新、启停、删除与列表 / 搜索 SQL 全部同时匹配 `tenant_id` 与 `user_id`；
//!   不存在或属于他人 / 其它租户的 id 一律按不存在处理（`None` / `false`），不泄漏存在性；
//! - 名称在 `(tenant_id, user_id)` 内按 Unicode 小写键唯一；重名返回 [`StoreError::Conflict`]，
//!   不覆盖已有 profile；
//! - 列表 / 搜索是**关键词子串过滤**（空白拆词、全部命中名称或描述，SQLite `LIKE`，
//!   ASCII 大小写不敏感，`%` `_` `\` 作为字面量），不是语义检索或相关性排序；
//! - 失败关闭：**不**执行 profile 内容中的任何代码，不加载脚本，不访问网络；
//!   `instructions` 是不可信文本，只能由网关在一次真实 Agent 回合中作为 system 消息
//!   交给 Provider；
//! - `visibility` 目前只允许 [`AGENT_VISIBILITY_PRIVATE`]（仅归属用户可见）；没有 team /
//!   public 可见性；
//! - `model` 与 `tools` 是**已保存但尚未接入运行链路**的配置：当前网关使用进程级单一
//!   Provider 与全局工具注册表，不会按 profile 切换模型或工具。本仓储只负责真实持久化与
//!   校验，不把它们冒充为已生效；
//! - 读取时校验数据库中的字段（名称、描述、指令字节数、模型长度、工具数组、可见性、
//!   enabled 取值、时间戳）；损坏行按错误处理而不是跳过或当成空列表。
//!
//! 上限：名称 100 字符、描述 1000 字符、指令 16 KiB、模型名 200 字符、工具最多 32 个且
//! 每个最多 100 字符；列表每页 1..=100，搜索串最多 200 字符 / 8 个词。

use rusqlite::types::{Type, Value};
use rusqlite::{OptionalExtension, Row, params, params_from_iter};
use serde::{Deserialize, Serialize};

use crate::error::{StoreError, StoreResult};
use crate::store::{SqliteStore, new_id, now_ms};

/// 单个 Agent 名称允许的最大字符数（Unicode 标量值，trim 后）。
pub const AGENT_NAME_MAX_CHARS: usize = 100;
/// Agent 描述允许的最大字符数（trim 后）。
pub const AGENT_DESCRIPTION_MAX_CHARS: usize = 1000;
/// 单个 Agent 系统指令允许的最大 UTF-8 字节数（16 KiB）。
pub const AGENT_INSTRUCTIONS_MAX_BYTES: usize = 16 * 1024;
/// 模型名引用允许的最大字符数（trim 后）。
pub const AGENT_MODEL_MAX_CHARS: usize = 200;
/// 单条 Agent 允许的最大工具名数量（去空、去重后）。
pub const AGENT_TOOLS_MAX_COUNT: usize = 32;
/// 单个工具名允许的最大字符数（trim 后）。
pub const AGENT_TOOL_NAME_MAX_CHARS: usize = 100;
/// 列表 / 搜索分页 `limit` 的最大值。
pub const AGENT_PAGE_MAX_LIMIT: u32 = 100;
/// 列表 / 搜索分页 `limit` 的默认值。
pub const AGENT_DEFAULT_PAGE_LIMIT: u32 = 20;
/// 搜索串允许的最大字符数。
pub const AGENT_SEARCH_MAX_CHARS: usize = 200;
/// 搜索串最多拆出的词数。
pub const AGENT_SEARCH_MAX_TERMS: usize = 8;
/// 当前唯一真实存在的可见性：仅归属用户自己可见。
pub const AGENT_VISIBILITY_PRIVATE: &str = "private";
/// 网关 / 客户端接受的可见性值（顺序即 UI 展示顺序）。
pub const AVAILABLE_AGENT_VISIBILITIES: [&str; 1] = [AGENT_VISIBILITY_PRIVATE];
/// 工具 JSON 文本允许的最大字节数。
const AGENT_TOOLS_JSON_MAX_BYTES: usize = 4096;
/// `name_key` 列允许的最大字符数（小写化可能让个别字符变长）。
const AGENT_NAME_KEY_MAX_CHARS: usize = 400;

/// Agent 归属范围：已认证用户的 `user_id` + `tenant_id`。
///
/// 两个字段都在仓储调用时校验：用户 id 不能为空白、租户必须为正，否则返回
/// [`StoreError::InvalidInput`]（fail-closed）。
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct AgentOwner {
    user_id: String,
    tenant_id: i64,
}

impl AgentOwner {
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

/// Agent 的可见性。当前只存在 [`AgentVisibility::Private`]。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AgentVisibility {
    /// 仅归属用户自己可见；跨用户、跨租户一律不可见 / 不可用。
    #[default]
    Private,
}

impl AgentVisibility {
    /// 稳定的线上取值。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Private => AGENT_VISIBILITY_PRIVATE,
        }
    }

    /// 解析线上取值；未知值返回 `None`。
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            AGENT_VISIBILITY_PRIVATE => Some(Self::Private),
            _ => None,
        }
    }
}

/// 一条 Agent Profile（归属列不包含在记录内，由调用方的 [`AgentOwner`] 决定）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentProfile {
    /// Agent id（`agent_` 前缀）。
    pub id: String,
    /// 名称（trim 后，1..=100 字符，同一归属内按小写唯一）。
    pub name: String,
    /// 描述（trim 后，可为空，最多 1000 字符）。
    pub description: String,
    /// 系统指令正文（不可信文本，保留原文；trim 后非空，最多 16 KiB）。
    pub instructions: String,
    /// 已保存的模型名引用（trim 后，可为 `None`）。
    ///
    /// 当前尚未接入运行链路：网关始终使用注入的进程级 Provider，不会按此字段切换模型。
    pub model: Option<String>,
    /// 已保存的工具名列表（trim、去空、去重后最多 32 个）。
    ///
    /// 当前尚未接入运行链路：网关的回合工具集来自进程级 [`chiron_engine::ToolRegistry`]，
    /// 不会按此字段过滤或授权工具。
    pub tools: Vec<String>,
    /// 可见性；当前恒为 private。
    pub visibility: AgentVisibility,
    /// 是否启用（停用的 profile 不能经网关发起真实运行）。
    pub enabled: bool,
    /// 创建时间（Unix 毫秒）。
    pub created_at: i64,
    /// 最近更新时间（Unix 毫秒）。
    pub updated_at: i64,
}

impl AgentProfile {
    /// 按 Unicode 小写化的名称键，用于展示与调试；数据库唯一性由仓储维护。
    pub fn name_key(&self) -> String {
        self.name.to_lowercase()
    }
}

/// 创建 Agent 的输入。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewAgent {
    /// 名称；trim 后 1..=100 字符，同一归属内唯一。
    pub name: String,
    /// 描述；trim 后最多 1000 字符，缺省为空。
    pub description: String,
    /// 系统指令正文；trim 后非空，最多 16 KiB，保留原文。
    pub instructions: String,
    /// 模型名引用；trim 后可为 `None`（空串同样视为 `None`）。
    pub model: Option<String>,
    /// 工具名列表；会 trim、去空、去重。
    pub tools: Vec<String>,
    /// 是否启用；缺省为启用。
    pub enabled: bool,
}

impl NewAgent {
    /// 以名称与指令创建输入；描述为空、无模型 / 工具、启用。
    pub fn new(name: impl Into<String>, instructions: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            description: String::new(),
            instructions: instructions.into(),
            model: None,
            tools: Vec::new(),
            enabled: true,
        }
    }

    /// 设置描述。
    pub fn with_description(mut self, description: impl Into<String>) -> Self {
        self.description = description.into();
        self
    }

    /// 设置模型名引用。
    pub fn with_model(mut self, model: impl Into<String>) -> Self {
        self.model = Some(model.into());
        self
    }

    /// 设置工具名列表。
    pub fn with_tools<I, S>(mut self, tools: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.tools = tools.into_iter().map(Into::into).collect();
        self
    }

    /// 设置启用状态。
    pub fn with_enabled(mut self, enabled: bool) -> Self {
        self.enabled = enabled;
        self
    }
}

/// 局部更新 Agent；`None` 字段保持不变。启用状态可用 [`AgentUpdate::enabled`] 或
/// [`SqliteStore::set_agent_enabled`] 维护。
///
/// `description: Some("")` 会清空描述，`model: Some(None)` 会清除模型引用，
/// `tools: Some(vec![])` 会清空工具；名称与指令不能清空。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct AgentUpdate {
    /// 新名称。
    pub name: Option<String>,
    /// 新描述。
    pub description: Option<String>,
    /// 新指令正文。
    pub instructions: Option<String>,
    /// 新模型名引用；`Some(None)` 清除。
    pub model: Option<Option<String>>,
    /// 新工具名列表。
    pub tools: Option<Vec<String>>,
    /// 新启用状态。
    pub enabled: Option<bool>,
    /// 新可见性（当前只接受 private）。
    pub visibility: Option<AgentVisibility>,
}

impl AgentUpdate {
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

    /// 设置模型名引用（空串清除）。
    pub fn with_model(mut self, model: impl Into<String>) -> Self {
        self.model = Some(Some(model.into()));
        self
    }

    /// 清除模型名引用。
    pub fn clear_model(mut self) -> Self {
        self.model = Some(None);
        self
    }

    /// 设置工具名列表。
    pub fn with_tools<I, S>(mut self, tools: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.tools = Some(tools.into_iter().map(Into::into).collect());
        self
    }

    /// 设置启用状态。
    pub fn with_enabled(mut self, enabled: bool) -> Self {
        self.enabled = Some(enabled);
        self
    }

    /// 设置可见性。
    pub fn with_visibility(mut self, visibility: AgentVisibility) -> Self {
        self.visibility = Some(visibility);
        self
    }

    /// 是否没有任何字段需要更新。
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

/// Agent 列表 / 搜索条件。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentQuery {
    /// 关键词过滤串；空白拆词，全部命中名称或描述。
    pub search: Option<String>,
    /// 仅看已启用（`Some(true)`）或仅看已停用（`Some(false)`）；`None` 为全部。
    pub enabled: Option<bool>,
    /// 每页条数（1..=100）。
    pub limit: u32,
    /// 偏移量。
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
    /// 默认条件的查询。
    pub fn new() -> Self {
        Self::default()
    }

    /// 设置关键词过滤。
    pub fn with_search(mut self, search: impl Into<String>) -> Self {
        self.search = Some(search.into());
        self
    }

    /// 只返回指定启用状态的 Agent。
    pub fn with_enabled(mut self, enabled: bool) -> Self {
        self.enabled = Some(enabled);
        self
    }

    /// 设置分页。
    pub fn with_page(mut self, limit: u32, offset: u32) -> Self {
        self.limit = limit;
        self.offset = offset;
        self
    }
}

/// Agent 列表分页结果。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentPage {
    /// 当前页 Agent，按 `updated_at DESC, id DESC`。
    pub items: Vec<AgentProfile>,
    /// 匹配过滤条件的总数。
    pub total: u64,
    /// 本次请求的每页条数。
    pub limit: u32,
    /// 本次请求的偏移量。
    pub offset: u32,
}

impl AgentPage {
    /// 是否还有下一页（`offset + items.len() < total`）。
    pub fn has_more(&self) -> bool {
        !self.items.is_empty() && u64::from(self.offset) + (self.items.len() as u64) < self.total
    }
}

const SELECT_COLUMNS: &str = "id, name, description, instructions, model, tools, visibility, enabled, created_at, updated_at";

impl SqliteStore {
    /// 在当前 owner 下创建 Agent，返回落库后的记录。
    ///
    /// 名称 trim 后为空白、含 NUL 或超过 100 字符，指令为空白或超过 16 KiB，描述超过
    /// 1000 字符，模型名超过 200 字符，工具超过 32 个 / 单个超过 100 字符，或调用方的
    /// 归属范围非法时返回 [`StoreError::InvalidInput`]；同一归属内重名返回
    /// [`StoreError::Conflict`]（按小写名称键判定），不覆盖已有记录。
    pub fn create_agent(&self, owner: &AgentOwner, new: NewAgent) -> StoreResult<AgentProfile> {
        validate_owner(owner)?;
        let name = normalize_required(&new.name, "agent name", AGENT_NAME_MAX_CHARS)?;
        let name_key = agent_name_key(&name)?;
        let description = normalize_optional(
            &new.description,
            "agent description",
            AGENT_DESCRIPTION_MAX_CHARS,
        )?;
        validate_instructions(&new.instructions)?;
        let model = normalize_model(new.model.as_deref())?;
        let tools = normalize_tools(new.tools)?;
        let tools_json = tools_json(&tools)?;
        let id = format!("agent_{}", new_id());
        let now = now_ms();
        let mut conn = self.lock()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        if name_taken(&tx, owner, &name_key, None)? {
            return Err(StoreError::Conflict(format!(
                "agent name already exists: {name}"
            )));
        }
        tx.execute(
            "INSERT INTO agents
                 (id, tenant_id, user_id, name, name_key, description, instructions, model,
                  tools, visibility, enabled, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?12)",
            params![
                id,
                owner.tenant_id(),
                owner.user_id(),
                name,
                name_key,
                description,
                new.instructions,
                model,
                tools_json,
                AgentVisibility::Private.as_str(),
                if new.enabled { 1 } else { 0 },
                now
            ],
        )?;
        let record =
            query_agent(&tx, owner, &id)?.ok_or_else(|| StoreError::not_found("agent", &id))?;
        tx.commit()?;
        Ok(record)
    }

    /// 读取当前 owner 的一个 Agent；不存在或属于他人 / 其它租户时返回 `Ok(None)`。
    pub fn get_agent(&self, owner: &AgentOwner, id: &str) -> StoreResult<Option<AgentProfile>> {
        validate_owner(owner)?;
        validate_id(id, "agent id")?;
        let conn = self.lock()?;
        query_agent(&conn, owner, id)
    }

    /// 分页列出当前 owner 的 Agent，按 `updated_at DESC, id DESC`。
    ///
    /// `search` 为 `None`、空串或仅空白时不过滤；否则按空白拆分查询词，每个词都必须
    /// （ASCII 大小写不敏感地）出现在名称或描述中。`limit` 必须在 `1..=100` 内。
    pub fn list_agents(&self, owner: &AgentOwner, query: &AgentQuery) -> StoreResult<AgentPage> {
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
            filter.push_str(" AND (name LIKE ? ESCAPE '\\' OR description LIKE ? ESCAPE '\\')");
        }
        for term in &terms {
            let pattern = like_pattern(term);
            args.push(Value::Text(pattern.clone()));
            args.push(Value::Text(pattern));
        }
        let conn = self.lock()?;
        let list_sql = format!(
            "SELECT {SELECT_COLUMNS} FROM agents
             WHERE tenant_id = ? AND user_id = ?{filter}
             ORDER BY updated_at DESC, id DESC LIMIT ? OFFSET ?"
        );
        let mut list_args = args.clone();
        list_args.push(Value::Integer(i64::from(query.limit)));
        list_args.push(Value::Integer(i64::from(query.offset)));
        let items = query_rows(&conn, &list_sql, &list_args, agent_from_row)?;
        let count_sql =
            format!("SELECT COUNT(*) FROM agents WHERE tenant_id = ? AND user_id = ?{filter}");
        let total: i64 =
            conn.query_row(&count_sql, params_from_iter(args.iter()), |row| row.get(0))?;
        Ok(AgentPage {
            items,
            total: count_u64(total)?,
            limit: query.limit,
            offset: query.offset,
        })
    }

    /// 局部更新当前 owner 的一个 Agent，返回更新后的记录；不存在或属于他人时返回 `Ok(None)`。
    ///
    /// 空更新、非法字段或与同一归属内其它 Agent 重名返回错误（重名为
    /// [`StoreError::Conflict`]）。成功时刷新 `updated_at`。
    pub fn update_agent(
        &self,
        owner: &AgentOwner,
        id: &str,
        update: AgentUpdate,
    ) -> StoreResult<Option<AgentProfile>> {
        validate_owner(owner)?;
        validate_id(id, "agent id")?;
        if update.is_empty() {
            return Err(StoreError::InvalidInput(
                "agent update must contain at least one field".to_owned(),
            ));
        }
        let name = match update.name {
            Some(raw) => Some(normalize_required(
                &raw,
                "agent name",
                AGENT_NAME_MAX_CHARS,
            )?),
            None => None,
        };
        let description = match update.description {
            Some(raw) => Some(normalize_optional(
                &raw,
                "agent description",
                AGENT_DESCRIPTION_MAX_CHARS,
            )?),
            None => None,
        };
        if let Some(raw) = &update.instructions {
            validate_instructions(raw)?;
        }
        let model = match update.model {
            Some(raw) => Some(normalize_model(raw.as_deref())?),
            None => None,
        };
        let tools = match update.tools {
            Some(raw) => Some(normalize_tools(raw)?),
            None => None,
        };
        let mut conn = self.lock()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let Some(existing) = query_agent(&tx, owner, id)? else {
            return Ok(None);
        };
        let final_name = name.clone().unwrap_or(existing.name);
        let final_key = agent_name_key(&final_name)?;
        if name.is_some() && name_taken(&tx, owner, &final_key, Some(id))? {
            return Err(StoreError::Conflict(format!(
                "agent name already exists: {final_name}"
            )));
        }
        let final_description = description.unwrap_or(existing.description);
        let final_instructions = update.instructions.unwrap_or(existing.instructions);
        let final_model = model.unwrap_or(existing.model);
        let final_tools = tools.unwrap_or(existing.tools);
        let final_tools_json = tools_json(&final_tools)?;
        let final_visibility = update.visibility.unwrap_or(existing.visibility);
        let final_enabled = update.enabled.unwrap_or(existing.enabled);
        let now = now_ms();
        tx.execute(
            "UPDATE agents
             SET name = ?1, name_key = ?2, description = ?3, instructions = ?4, model = ?5,
                 tools = ?6, visibility = ?7, enabled = ?8, updated_at = MAX(?9, updated_at + 1)
             WHERE id = ?10 AND tenant_id = ?11 AND user_id = ?12",
            params![
                final_name,
                final_key,
                final_description,
                final_instructions,
                final_model,
                final_tools_json,
                final_visibility.as_str(),
                if final_enabled { 1 } else { 0 },
                now,
                id,
                owner.tenant_id(),
                owner.user_id()
            ],
        )?;
        let record = query_agent(&tx, owner, id)?;
        tx.commit()?;
        Ok(record)
    }

    /// 启用 / 停用当前 owner 的一个 Agent，返回更新后的记录。
    ///
    /// 不存在或属于他人时返回 `Ok(None)`。状态未变化时是幂等空操作（不刷新 `updated_at`）。
    pub fn set_agent_enabled(
        &self,
        owner: &AgentOwner,
        id: &str,
        enabled: bool,
    ) -> StoreResult<Option<AgentProfile>> {
        validate_owner(owner)?;
        validate_id(id, "agent id")?;
        let mut conn = self.lock()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let Some(existing) = query_agent(&tx, owner, id)? else {
            return Ok(None);
        };
        if existing.enabled == enabled {
            return Ok(Some(existing));
        }
        let now = now_ms();
        tx.execute(
            "UPDATE agents SET enabled = ?1, updated_at = MAX(?2, updated_at + 1)
             WHERE id = ?3 AND tenant_id = ?4 AND user_id = ?5",
            params![
                if enabled { 1 } else { 0 },
                now,
                id,
                owner.tenant_id(),
                owner.user_id()
            ],
        )?;
        let record = query_agent(&tx, owner, id)?;
        tx.commit()?;
        Ok(record)
    }

    /// 删除当前 owner 的一个 Agent；返回是否真的删除了一行。
    ///
    /// 属于他人 / 其它租户或不存在的 id 返回 `Ok(false)`，不泄漏存在性。
    pub fn delete_agent(&self, owner: &AgentOwner, id: &str) -> StoreResult<bool> {
        validate_owner(owner)?;
        validate_id(id, "agent id")?;
        let conn = self.lock()?;
        let deleted = conn.execute(
            "DELETE FROM agents WHERE id = ?1 AND tenant_id = ?2 AND user_id = ?3",
            params![id, owner.tenant_id(), owner.user_id()],
        )?;
        Ok(deleted > 0)
    }
}

// ------------------------------------------------------------------ validation

fn validate_owner(owner: &AgentOwner) -> StoreResult<()> {
    if owner.user_id().trim().is_empty() {
        return Err(StoreError::InvalidInput(
            "agent owner user_id must not be blank".to_owned(),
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
    if !(1..=AGENT_PAGE_MAX_LIMIT).contains(&limit) {
        return Err(StoreError::InvalidInput(format!(
            "agent page limit must be within 1..={AGENT_PAGE_MAX_LIMIT}, got {limit}"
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

fn agent_name_key(name: &str) -> StoreResult<String> {
    let key = name.to_lowercase();
    if key.chars().count() > AGENT_NAME_KEY_MAX_CHARS {
        return Err(StoreError::InvalidInput(
            "agent name is too long after lowercasing".to_owned(),
        ));
    }
    Ok(key)
}

fn validate_instructions(raw: &str) -> StoreResult<()> {
    if raw.trim().is_empty() {
        return Err(StoreError::InvalidInput(
            "agent instructions must not be blank".to_owned(),
        ));
    }
    if raw.len() > AGENT_INSTRUCTIONS_MAX_BYTES {
        return Err(StoreError::InvalidInput(format!(
            "agent instructions must be at most {AGENT_INSTRUCTIONS_MAX_BYTES} bytes"
        )));
    }
    if raw.contains('\0') {
        return Err(StoreError::InvalidInput(
            "agent instructions must not contain NUL".to_owned(),
        ));
    }
    Ok(())
}

fn normalize_model(raw: Option<&str>) -> StoreResult<Option<String>> {
    match raw {
        None => Ok(None),
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return Ok(None);
            }
            if trimmed.chars().count() > AGENT_MODEL_MAX_CHARS {
                return Err(StoreError::InvalidInput(format!(
                    "agent model must be at most {AGENT_MODEL_MAX_CHARS} characters"
                )));
            }
            if trimmed.contains('\0') {
                return Err(StoreError::InvalidInput(
                    "agent model must not contain NUL".to_owned(),
                ));
            }
            Ok(Some(trimmed.to_owned()))
        }
    }
}

fn normalize_tools(tools: Vec<String>) -> StoreResult<Vec<String>> {
    let mut normalized: Vec<String> = Vec::new();
    for raw in tools {
        let tool = raw.trim();
        if tool.is_empty() {
            continue;
        }
        if tool.chars().count() > AGENT_TOOL_NAME_MAX_CHARS {
            return Err(StoreError::InvalidInput(format!(
                "agent tool name must be at most {AGENT_TOOL_NAME_MAX_CHARS} characters"
            )));
        }
        if tool.contains('\0') {
            return Err(StoreError::InvalidInput(
                "agent tool name must not contain NUL".to_owned(),
            ));
        }
        if !normalized.iter().any(|existing| existing == tool) {
            normalized.push(tool.to_owned());
        }
    }
    if normalized.len() > AGENT_TOOLS_MAX_COUNT {
        return Err(StoreError::InvalidInput(format!(
            "agent must have at most {AGENT_TOOLS_MAX_COUNT} tools"
        )));
    }
    Ok(normalized)
}

fn tools_json(tools: &[String]) -> StoreResult<String> {
    let json = serde_json::to_string(tools)?;
    if json.len() > AGENT_TOOLS_JSON_MAX_BYTES {
        return Err(StoreError::InvalidInput(format!(
            "agent tools must serialize to at most {AGENT_TOOLS_JSON_MAX_BYTES} bytes"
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
    if trimmed.chars().count() > AGENT_SEARCH_MAX_CHARS {
        return Err(StoreError::InvalidInput(format!(
            "agent search query must be at most {AGENT_SEARCH_MAX_CHARS} characters"
        )));
    }
    if trimmed.contains('\0') {
        return Err(StoreError::InvalidInput(
            "agent search query must not contain NUL".to_owned(),
        ));
    }
    let terms: Vec<String> = trimmed.split_whitespace().map(str::to_owned).collect();
    if terms.len() > AGENT_SEARCH_MAX_TERMS {
        return Err(StoreError::InvalidInput(format!(
            "agent search query must have at most {AGENT_SEARCH_MAX_TERMS} terms"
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
        .map_err(|_| StoreError::InvalidInput("agent count is negative or out of range".to_owned()))
}

// ------------------------------------------------------------------ SQL helpers

fn name_taken(
    conn: &rusqlite::Connection,
    owner: &AgentOwner,
    name_key: &str,
    exclude_id: Option<&str>,
) -> StoreResult<bool> {
    let found: Option<String> = match exclude_id {
        Some(exclude_id) => conn
            .query_row(
                "SELECT id FROM agents
                 WHERE tenant_id = ?1 AND user_id = ?2 AND name_key = ?3 AND id <> ?4",
                params![owner.tenant_id(), owner.user_id(), name_key, exclude_id],
                |row| row.get(0),
            )
            .optional()?,
        None => conn
            .query_row(
                "SELECT id FROM agents
                 WHERE tenant_id = ?1 AND user_id = ?2 AND name_key = ?3",
                params![owner.tenant_id(), owner.user_id(), name_key],
                |row| row.get(0),
            )
            .optional()?,
    };
    Ok(found.is_some())
}

fn query_agent(
    conn: &rusqlite::Connection,
    owner: &AgentOwner,
    id: &str,
) -> StoreResult<Option<AgentProfile>> {
    let sql = format!(
        "SELECT {SELECT_COLUMNS} FROM agents
         WHERE id = ?1 AND tenant_id = ?2 AND user_id = ?3"
    );
    Ok(conn
        .query_row(
            &sql,
            params![id, owner.tenant_id(), owner.user_id()],
            agent_from_row,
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

fn agent_from_row(row: &Row<'_>) -> rusqlite::Result<AgentProfile> {
    let id: String = row.get(0)?;
    let name: String = row.get(1)?;
    let description: String = row.get(2)?;
    let instructions: String = row.get(3)?;
    let model: Option<String> = row.get(4)?;
    let raw_tools: String = row.get(5)?;
    let raw_visibility: String = row.get(6)?;
    let enabled_raw: i64 = row.get(7)?;
    let created_at: i64 = row.get(8)?;
    let updated_at: i64 = row.get(9)?;

    if id.trim().is_empty() || name.trim().is_empty() {
        return Err(corrupt(1, "stored agent id/name is blank"));
    }
    if name.chars().count() > AGENT_NAME_MAX_CHARS {
        return Err(corrupt(1, "stored agent name is too long"));
    }
    if description.chars().count() > AGENT_DESCRIPTION_MAX_CHARS {
        return Err(corrupt(2, "stored agent description is too long"));
    }
    if instructions.trim().is_empty()
        || instructions.len() > AGENT_INSTRUCTIONS_MAX_BYTES
        || instructions.contains('\0')
    {
        return Err(corrupt(3, "stored agent instructions violate the contract"));
    }
    if let Some(model) = &model
        && (model.trim().is_empty()
            || model.chars().count() > AGENT_MODEL_MAX_CHARS
            || model.contains('\0')
            || model != model.trim())
    {
        return Err(corrupt(4, "stored agent model violates the contract"));
    }
    if raw_tools.len() > AGENT_TOOLS_JSON_MAX_BYTES {
        return Err(corrupt(5, "stored agent tools are too large"));
    }
    let tools: Vec<String> = serde_json::from_str(&raw_tools)
        .map_err(|error| corrupt(5, format!("stored agent tools are not valid JSON: {error}")))?;
    if tools.len() > AGENT_TOOLS_MAX_COUNT
        || tools.iter().any(|tool| {
            tool.trim().is_empty()
                || tool.chars().count() > AGENT_TOOL_NAME_MAX_CHARS
                || tool.contains('\0')
        })
    {
        return Err(corrupt(5, "stored agent tools violate the contract"));
    }
    let visibility = AgentVisibility::parse(&raw_visibility)
        .ok_or_else(|| corrupt(6, "stored agent visibility is not supported"))?;
    let enabled = match enabled_raw {
        0 => false,
        1 => true,
        _ => return Err(corrupt(7, "stored agent enabled flag is not 0 or 1")),
    };
    if updated_at < created_at {
        return Err(corrupt(9, "stored agent updated_at precedes created_at"));
    }
    Ok(AgentProfile {
        id,
        name,
        description,
        instructions,
        model,
        tools,
        visibility,
        enabled,
        created_at,
        updated_at,
    })
}
