//! 按租户隔离的管理审计事件与租户内用户管理仓储。
//!
//! 本模块是 schema v11 `audit_events` 的唯一写入/读取入口，并提供管理后台需要的
//! 租户内用户安全投影与“改角色 + 写审计”原子事务。设计约束：
//!
//! - **租户隔离**：所有读取与写入都带 `tenant_id = ?`；跨租户的用户在管理接口中表现为
//!   不存在（[`RoleChangeOutcome::NotFound`]），列表/审计查询永远只返回当前租户的行。
//! - **只追加**：审计事件没有更新/删除 API；数据库触发器/约束由 schema v11 保证字段合法性。
//! - **脱敏**：`details` 写入前经 [`sanitize_audit_details`] 递归移除口令、令牌、密钥等
//!   敏感键（值替换为 `[redacted]`），限制 JSON 序列化后不超过
//!   [`AUDIT_DETAILS_MAX_BYTES`] 字节；非对象详情被拒绝，不做任意文本落库。
//! - **原子性**：[`SqliteStore::change_user_role_with_audit`] 在同一 IMMEDIATE 事务中校验
//!   操作者权限、目标归属、最后一个 owner 保护，并写入用户角色与审计事件；任一步失败
//!   （包括审计插入失败）整个事务回滚，不会出现“改了角色但没审计”的半成品。
//! - **安全投影**：[`AdminUserRecord`] 只查询 id / username / name / email / role /
//!   created_at / updated_at，SQL 层就不读取 `password_hash`，审计/用户列表不可能泄漏口令
//!   哈希或认证令牌。
//!
//! 角色语义沿用网关 RBAC：`owner` 与 `admin` 是管理角色；`member`（旧数据中的 `user`
//! 与之等价）与 `readonly` 是普通角色。管理规则：
//! - 只有当前租户内的 `owner` / `admin` 可以修改角色；
//! - 任何人不能修改自己的角色（防止自降级/自提权后失去审计或管理入口）；
//! - `admin` 只能把 `member` / `readonly`（以及旧 `user`）改成 `member` / `readonly`，
//!   不能授予 `admin` / `owner`，也不能修改 `owner` / `admin` 账号；
//! - `owner` 可以设置任意规范角色；但将租户内最后一个 `owner` 降级会被拒绝
//!   （[`RoleChangeOutcome::LastOwner`]），必须先提升/保留另一个 owner；
//! - 新角色只接受规范值 `owner` / `admin` / `member` / `readonly`；旧 `user` 不会被当成
//!   可写入的新角色值（[`StoreError::InvalidInput`]）。

use rusqlite::{Transaction, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::error::{StoreError, StoreResult};
use crate::model::Setting;
use crate::store::{SqliteStore, new_id, now_ms};

/// 审计事件列表默认分页大小。
pub const AUDIT_DEFAULT_PAGE_LIMIT: i64 = 50;
/// 审计事件列表单页最大条数。
pub const AUDIT_PAGE_MAX_LIMIT: i64 = 100;
/// 审计详情 JSON 序列化后的字节上限（与 schema v11 CHECK 一致）。
pub const AUDIT_DETAILS_MAX_BYTES: usize = 4096;
/// 审计详情中单个字符串值允许的最大字符数；超长文本会被截断并标记，避免详情撑爆限额。
pub const AUDIT_DETAILS_MAX_STRING_CHARS: usize = 512;
/// 审计动作：管理员修改用户角色（每次成功的 PATCH 都写一条）。
pub const AUDIT_ACTION_USER_ROLE_UPDATED: &str = "admin.user.role_updated";
/// 审计目标类型：用户。
pub const AUDIT_TARGET_USER: &str = "user";
/// 审计动作：管理员更新运行时设置（每次成功的设置写入都写一条）。
pub const AUDIT_ACTION_SETTING_UPDATED: &str = "admin.setting.updated";
/// 审计目标类型：运行时设置。
pub const AUDIT_TARGET_SETTING: &str = "setting";
/// 审计动作 / 目标类型最大字符数（与 schema v11 CHECK 一致）。
pub const AUDIT_FIELD_MAX_CHARS: usize = 100;

/// 管理员用户列表默认分页大小。
pub const ADMIN_USER_DEFAULT_PAGE_LIMIT: i64 = 50;
/// 管理员用户列表单页最大条数。
pub const ADMIN_USER_PAGE_MAX_LIMIT: i64 = 100;
/// 管理员用户搜索串最大字符数（trim 后）。
pub const ADMIN_USER_SEARCH_MAX_CHARS: usize = 100;

/// 规范角色：owner。
pub const ROLE_OWNER: &str = "owner";
/// 规范角色：admin。
pub const ROLE_ADMIN: &str = "admin";
/// 规范角色：member。
pub const ROLE_MEMBER: &str = "member";
/// 规范角色：readonly。
pub const ROLE_READONLY: &str = "readonly";
/// 旧数据中的普通角色别名（等价 member，仅可读取，不可作为新角色写入）。
pub const ROLE_LEGACY_USER: &str = "user";
/// 可通过管理接口写入的规范角色集合。
pub const ASSIGNABLE_ROLES: [&str; 4] = [ROLE_OWNER, ROLE_ADMIN, ROLE_MEMBER, ROLE_READONLY];

/// 一条按租户隔离的审计事件。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AuditEvent {
    /// 事件 id。
    pub id: String,
    /// 所属租户。
    pub tenant_id: i64,
    /// 发起动作的用户 id（不建外键，删除用户不删除审计历史）。
    pub actor_user_id: String,
    /// 动作标识，如 `admin.user.role_updated`。
    pub action: String,
    /// 目标对象类型，如 `user`。
    pub target_type: String,
    /// 目标对象 id；租户级动作可为空串。
    pub target_id: String,
    /// 已脱敏的详情对象。
    pub details: Value,
    /// 写入时间（Unix 毫秒）。
    pub created_at: i64,
}

/// 追加审计事件的入参。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewAuditEvent {
    /// 所属租户（必须为正）。
    pub tenant_id: i64,
    /// 发起动作的用户 id（非空白）。
    pub actor_user_id: String,
    /// 动作标识（非空白，≤ 100 字符）。
    pub action: String,
    /// 目标类型（非空白，≤ 64 字符）。
    pub target_type: String,
    /// 目标 id（可为空，≤ 200 字符）。
    pub target_id: String,
    /// 详情对象；写入前脱敏并校验大小。
    pub details: Value,
    /// 可选的显式 id（测试用）；`None` 时自动生成。
    pub id: Option<String>,
    /// 可选的时间戳（测试用）；`None` 时取当前时间。
    pub created_at: Option<i64>,
}

impl NewAuditEvent {
    /// 构造一条审计事件入参；字段合法性在 [`SqliteStore::append_audit_event`] 校验。
    pub fn new(
        tenant_id: i64,
        actor_user_id: impl Into<String>,
        action: impl Into<String>,
        target_type: impl Into<String>,
        target_id: impl Into<String>,
        details: Value,
    ) -> Self {
        Self {
            tenant_id,
            actor_user_id: actor_user_id.into(),
            action: action.into(),
            target_type: target_type.into(),
            target_id: target_id.into(),
            details,
            id: None,
            created_at: None,
        }
    }

    /// 指定事件 id（测试 / 幂等导入用）。
    pub fn with_id(mut self, id: impl Into<String>) -> Self {
        self.id = Some(id.into());
        self
    }

    /// 指定事件时间戳（测试用）。
    pub fn with_created_at(mut self, created_at: i64) -> Self {
        self.created_at = Some(created_at);
        self
    }
}

/// 审计事件分页结果。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AuditPage {
    /// 当前页事件（时间倒序）。
    pub items: Vec<AuditEvent>,
    /// 匹配过滤条件的事件总数。
    pub total: i64,
    /// 请求的每页条数。
    pub limit: i64,
    /// 请求的偏移量。
    pub offset: i64,
}

/// 管理后台使用的安全用户投影（绝不含口令哈希 / 令牌等敏感列）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AdminUserRecord {
    /// 用户 id。
    pub id: String,
    /// 用户名（可为空）。
    pub username: String,
    /// 显示名。
    pub name: String,
    /// 邮箱（可为空）。
    pub email: String,
    /// 当前角色。
    pub role: String,
    /// 创建时间（Unix 毫秒）。
    pub created_at: i64,
    /// 最近更新时间（Unix 毫秒）。
    pub updated_at: i64,
}

impl AdminUserRecord {
    /// 角色是否属于管理角色（owner / admin）。
    pub fn is_admin(&self) -> bool {
        is_admin_role(&self.role)
    }
}

/// 租户内用户分页结果。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AdminUserPage {
    /// 当前页用户。
    pub items: Vec<AdminUserRecord>,
    /// 匹配过滤条件的用户总数。
    pub total: i64,
    /// 请求的每页条数。
    pub limit: i64,
    /// 请求的偏移量。
    pub offset: i64,
}

/// 修改用户角色的结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RoleChangeOutcome {
    /// 角色已更新且审计事件已写入（同一事务）。
    Updated {
        /// 更新后的安全用户投影。
        user: AdminUserRecord,
        /// 本次写入的审计事件。
        audit: Box<AuditEvent>,
    },
    /// 目标用户不存在，或不属于操作者所在租户。
    NotFound,
    /// 操作者无权做此修改（自改、admin 越权、账号缺失/被禁用等）。
    Forbidden,
    /// 目标是租户内最后一个 owner，降级会令租户失去 owner。
    LastOwner,
}

/// 带审计的设置 compare-and-swap 结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SettingCasOutcome {
    /// 期望值匹配，设置与新审计事件已原子写入；`setting.value` 是写入后的 JSON。
    Applied {
        /// 写入后的设置记录。
        setting: Setting,
        /// 本次写入的审计事件。
        audit: Box<AuditEvent>,
    },
    /// 期望值与当前记录不匹配（或期望“不存在”但当前已存在）；未写入任何内容。
    Conflict {
        /// 当前设置记录；`None` 表示当前不存在。
        current: Option<Setting>,
    },
}

/// 角色是否为管理角色（owner / admin）。
pub fn is_admin_role(role: &str) -> bool {
    matches!(role, ROLE_OWNER | ROLE_ADMIN)
}

/// 角色是否属于管理类目标（owner / admin）。
fn is_privileged_role(role: &str) -> bool {
    is_admin_role(role)
}

/// 旧 `user` 角色视为普通 member。
fn is_plain_role(role: &str) -> bool {
    matches!(role, ROLE_MEMBER | ROLE_READONLY | ROLE_LEGACY_USER)
}

/// 新角色是否可写入；旧 `user` 不是规范角色，拒绝作为写入值。
pub fn is_assignable_role(role: &str) -> bool {
    ASSIGNABLE_ROLES.contains(&role)
}

/// 判定详情键是否敏感（大小写不敏感的子串匹配）。
fn is_sensitive_key(key: &str) -> bool {
    const MARKERS: [&str; 12] = [
        "password",
        "passwd",
        "secret",
        "token",
        "authorization",
        "api_key",
        "apikey",
        "cookie",
        "credential",
        "private_key",
        "privatekey",
        "session_key",
    ];
    let lower = key.to_ascii_lowercase();
    MARKERS.iter().any(|marker| lower.contains(marker))
}

fn sanitize_value(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut clean = Map::with_capacity(map.len());
            for (key, item) in map {
                if is_sensitive_key(key) {
                    clean.insert(key.clone(), Value::String("[redacted]".to_owned()));
                } else {
                    clean.insert(key.clone(), sanitize_value(item));
                }
            }
            Value::Object(clean)
        }
        Value::Array(items) => Value::Array(items.iter().map(sanitize_value).collect()),
        Value::String(text) if text.chars().count() > AUDIT_DETAILS_MAX_STRING_CHARS => {
            let mut truncated: String = text.chars().take(AUDIT_DETAILS_MAX_STRING_CHARS).collect();
            truncated.push('…');
            Value::String(truncated)
        }
        other => other.clone(),
    }
}

/// 对审计详情做递归脱敏：敏感键的值替换为 `[redacted]`，超长字符串截断。
///
/// 详情必须是 JSON 对象（与 schema v11 的 `json_type(details) = 'object'` 一致）；非对象返回
/// [`StoreError::InvalidInput`]。脱敏不改变嵌套结构与非敏感值。
pub fn sanitize_audit_details(details: &Value) -> StoreResult<Value> {
    if !details.is_object() {
        return Err(StoreError::InvalidInput(
            "audit details must be a JSON object".to_owned(),
        ));
    }
    Ok(sanitize_value(details))
}

fn validate_audit_details(details: &Value) -> StoreResult<(Value, String)> {
    let clean = sanitize_audit_details(details)?;
    let text = serde_json::to_string(&clean)?;
    if text.len() > AUDIT_DETAILS_MAX_BYTES {
        return Err(StoreError::InvalidInput(format!(
            "audit details exceed {AUDIT_DETAILS_MAX_BYTES} bytes"
        )));
    }
    Ok((clean, text))
}

fn validate_required_text(field: &str, value: &str, max_chars: usize) -> StoreResult<()> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err(StoreError::InvalidInput(format!(
            "audit {field} must not be blank"
        )));
    }
    if value.chars().count() > max_chars {
        return Err(StoreError::InvalidInput(format!(
            "audit {field} exceeds {max_chars} characters"
        )));
    }
    Ok(())
}

fn validate_new_audit(new: &NewAuditEvent) -> StoreResult<()> {
    if new.tenant_id <= 0 {
        return Err(StoreError::InvalidInput(format!(
            "tenant_id must be positive, got {}",
            new.tenant_id
        )));
    }
    validate_required_text("actor_user_id", &new.actor_user_id, 200)?;
    validate_required_text("action", &new.action, AUDIT_FIELD_MAX_CHARS)?;
    validate_required_text("target_type", &new.target_type, 64)?;
    if new.target_id.chars().count() > 200 {
        return Err(StoreError::InvalidInput(
            "audit target_id exceeds 200 characters".to_owned(),
        ));
    }
    if let Some(id) = &new.id
        && (id.trim().is_empty() || id.chars().count() > 128)
    {
        return Err(StoreError::InvalidInput(
            "audit event id must be non-blank and at most 128 characters".to_owned(),
        ));
    }
    if let Some(created_at) = new.created_at
        && created_at < 0
    {
        return Err(StoreError::InvalidInput(
            "audit created_at must be non-negative".to_owned(),
        ));
    }
    Ok(())
}

/// 在事务内写入一条审计事件并返回它。
fn insert_audit_event(tx: &Transaction<'_>, new: &NewAuditEvent) -> StoreResult<AuditEvent> {
    validate_new_audit(new)?;
    let (clean_details, details_text) = validate_audit_details(&new.details)?;
    let event = AuditEvent {
        id: new.id.clone().unwrap_or_else(new_id),
        tenant_id: new.tenant_id,
        actor_user_id: new.actor_user_id.clone(),
        action: new.action.clone(),
        target_type: new.target_type.clone(),
        target_id: new.target_id.clone(),
        details: clean_details,
        created_at: new.created_at.unwrap_or_else(now_ms),
    };
    tx.execute(
        "INSERT INTO audit_events
             (id, tenant_id, actor_user_id, action, target_type, target_id, details, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        params![
            event.id,
            event.tenant_id,
            event.actor_user_id,
            event.action,
            event.target_type,
            event.target_id,
            details_text,
            event.created_at,
        ],
    )?;
    Ok(event)
}

const AUDIT_COLUMNS: &str =
    "id, tenant_id, actor_user_id, action, target_type, target_id, details, created_at";

type AuditRow = (String, i64, String, String, String, String, String, i64);

fn audit_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<AuditRow> {
    Ok((
        row.get(0)?,
        row.get(1)?,
        row.get(2)?,
        row.get(3)?,
        row.get(4)?,
        row.get(5)?,
        row.get(6)?,
        row.get(7)?,
    ))
}

fn parse_audit_row(row: AuditRow) -> StoreResult<AuditEvent> {
    let (id, tenant_id, actor_user_id, action, target_type, target_id, details, created_at) = row;
    let details: Value = serde_json::from_str(&details)?;
    if !details.is_object() {
        return Err(StoreError::InvalidInput(
            "stored audit details are not a JSON object".to_owned(),
        ));
    }
    Ok(AuditEvent {
        id,
        tenant_id,
        actor_user_id,
        action,
        target_type,
        target_id,
        details,
        created_at,
    })
}

fn validate_tenant(tenant_id: i64) -> StoreResult<()> {
    if tenant_id <= 0 {
        return Err(StoreError::InvalidInput(format!(
            "tenant_id must be positive, got {tenant_id}"
        )));
    }
    Ok(())
}

fn validate_limit_offset(limit: i64, offset: i64, max_limit: i64) -> StoreResult<()> {
    if !(1..=max_limit).contains(&limit) {
        return Err(StoreError::InvalidInput(format!(
            "limit must be within 1..={max_limit}, got {limit}"
        )));
    }
    if offset < 0 {
        return Err(StoreError::InvalidInput(format!(
            "offset must be >= 0, got {offset}"
        )));
    }
    Ok(())
}

/// 校验审计列表分页参数（limit ∈ 1..=100，offset ≥ 0）。
pub fn validate_audit_pagination(limit: i64, offset: i64) -> StoreResult<()> {
    validate_limit_offset(limit, offset, AUDIT_PAGE_MAX_LIMIT)
}

/// 校验管理员用户列表分页参数（limit ∈ 1..=100，offset ≥ 0）。
pub fn validate_admin_user_pagination(limit: i64, offset: i64) -> StoreResult<()> {
    validate_limit_offset(limit, offset, ADMIN_USER_PAGE_MAX_LIMIT)
}

/// 把用户搜索串转成 LIKE 模式（转义 `%` / `_` / `\`，ASCII 小写化）。
fn like_pattern(query: &str) -> StoreResult<String> {
    let trimmed = query.trim();
    if trimmed.chars().count() > ADMIN_USER_SEARCH_MAX_CHARS {
        return Err(StoreError::InvalidInput(format!(
            "search query exceeds {ADMIN_USER_SEARCH_MAX_CHARS} characters"
        )));
    }
    let mut escaped = String::with_capacity(trimmed.len() + 2);
    for ch in trimmed.to_ascii_lowercase().chars() {
        match ch {
            '\\' | '%' | '_' => {
                escaped.push('\\');
                escaped.push(ch);
            }
            other => escaped.push(other),
        }
    }
    Ok(format!("%{escaped}%"))
}

const ADMIN_USER_COLUMNS: &str = "id, username, name, email, role, created_at, updated_at";

type AdminUserRow = (String, String, String, String, String, i64, i64);

fn admin_user_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<AdminUserRow> {
    Ok((
        row.get(0)?,
        row.get(1)?,
        row.get(2)?,
        row.get(3)?,
        row.get(4)?,
        row.get(5)?,
        row.get(6)?,
    ))
}

fn admin_user(row: AdminUserRow) -> AdminUserRecord {
    let (id, username, name, email, role, created_at, updated_at) = row;
    AdminUserRecord {
        id,
        username,
        name,
        email,
        role,
        created_at,
        updated_at,
    }
}

impl SqliteStore {
    /// 追加一条审计事件；`details` 先脱敏再写入，字段/大小非法或写入失败均返回错误。
    ///
    /// 审计事件一旦写入不可更新/删除；本方法只接受正租户 id，不校验操作者是否仍存在
    /// （历史动作在用户被删除后仍应保留），调用方负责传入已认证的操作者 id。
    pub fn append_audit_event(&self, new: NewAuditEvent) -> StoreResult<AuditEvent> {
        validate_new_audit(&new)?;
        // 先校验、脱敏，避免把锁带进 JSON 校验/复制。
        let _ = validate_audit_details(&new.details)?;
        let mut conn = self.lock()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let event = insert_audit_event(&tx, &new)?;
        tx.commit()?;
        Ok(event)
    }

    /// 以 compare-and-swap 语义写入设置项，并在同一 IMMEDIATE 事务内追加审计事件。
    ///
    /// `expected` 为 `None` 表示期望设置键当前不存在（创建）；`Some(value)` 表示必须与当前
    /// 存储的 JSON 值完全相等。匹配后写入 `value`，`updated_at` 取当前时间；任一步失败
    /// （包括审计校验/插入失败）整个事务回滚。冲突时返回当前记录，不写入设置或审计。
    pub fn compare_and_swap_setting_with_audit(
        &self,
        key: &str,
        expected: Option<&Value>,
        value: Value,
        audit: NewAuditEvent,
    ) -> StoreResult<SettingCasOutcome> {
        if key.trim().is_empty() {
            return Err(StoreError::InvalidInput(
                "setting key must not be blank".to_owned(),
            ));
        }
        validate_new_audit(&audit)?;
        let _ = validate_audit_details(&audit.details)?;
        let json = serde_json::to_string(&value)?;
        let updated_at = now_ms();

        let mut conn = self.lock()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let current: Option<(String, i64)> = {
            let mut stmt =
                tx.prepare("SELECT value, updated_at FROM settings WHERE \"key\" = ?1")?;
            let mut rows = stmt.query(params![key])?;
            match rows.next()? {
                Some(row) => Some((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)),
                None => None,
            }
        };
        let current_setting = match current {
            Some((raw, updated_at)) => Some(Setting {
                key: key.to_owned(),
                value: serde_json::from_str(&raw)?,
                updated_at,
            }),
            None => None,
        };
        if current_setting.as_ref().map(|setting| &setting.value) != expected {
            tx.rollback()?;
            return Ok(SettingCasOutcome::Conflict {
                current: current_setting,
            });
        }

        let event = insert_audit_event(&tx, &audit)?;
        if current_setting.is_some() {
            tx.execute(
                "UPDATE settings SET value = ?1, updated_at = ?2 WHERE \"key\" = ?3",
                params![json, updated_at, key],
            )?;
        } else {
            tx.execute(
                "INSERT INTO settings (\"key\", value, updated_at) VALUES (?1, ?2, ?3)",
                params![key, json, updated_at],
            )?;
        }
        tx.commit()?;
        Ok(SettingCasOutcome::Applied {
            setting: Setting {
                key: key.to_owned(),
                value,
                updated_at,
            },
            audit: Box::new(event),
        })
    }

    /// 分页列出当前租户的审计事件（时间倒序，同毫秒按 id 倒序）。
    ///
    /// `action` 为 `Some` 时只返回该动作的事件（空串按无过滤处理）。总数为同一过滤条件下的
    /// 精确行数；`limit` / `offset` 非法返回 [`StoreError::InvalidInput`]。
    pub fn list_audit_events(
        &self,
        tenant_id: i64,
        limit: i64,
        offset: i64,
        action: Option<&str>,
    ) -> StoreResult<AuditPage> {
        validate_tenant(tenant_id)?;
        validate_audit_pagination(limit, offset)?;
        let action = action.map(str::trim).filter(|value| !value.is_empty());
        if let Some(action) = action
            && action.chars().count() > AUDIT_FIELD_MAX_CHARS
        {
            return Err(StoreError::InvalidInput(format!(
                "audit action filter exceeds {AUDIT_FIELD_MAX_CHARS} characters"
            )));
        }
        let conn = self.lock()?;
        let total: i64 = conn.query_row(
            "SELECT COUNT(*) FROM audit_events
             WHERE tenant_id = ?1 AND (?2 IS NULL OR action = ?2)",
            params![tenant_id, action],
            |row| row.get(0),
        )?;
        let sql = format!(
            "SELECT {AUDIT_COLUMNS} FROM audit_events
             WHERE tenant_id = ?1 AND (?2 IS NULL OR action = ?2)
             ORDER BY created_at DESC, id DESC
             LIMIT ?3 OFFSET ?4"
        );
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(params![tenant_id, action, limit, offset], audit_from_row)?;
        let mut items = Vec::new();
        for row in rows {
            items.push(parse_audit_row(row?)?);
        }
        Ok(AuditPage {
            items,
            total,
            limit,
            offset,
        })
    }

    /// 分页列出当前租户的安全用户投影，支持按用户名/显示名/邮箱/角色做大小写不敏感的
    /// 子串搜索（`%` / `_` 按字面量匹配）。
    ///
    /// 只查询 [`AdminUserRecord`] 的列，SQL 层不读取 `password_hash`；其他租户的用户、
    /// 跨租户搜索都不会出现。`query` 为 `None` 或空白表示不过滤。
    pub fn list_admin_users(
        &self,
        tenant_id: i64,
        limit: i64,
        offset: i64,
        query: Option<&str>,
    ) -> StoreResult<AdminUserPage> {
        validate_tenant(tenant_id)?;
        validate_admin_user_pagination(limit, offset)?;
        let has_query = query.is_some_and(|value| !value.trim().is_empty());
        let pattern = match query {
            Some(value) if has_query => Some(like_pattern(value)?),
            _ => None,
        };
        let conn = self.lock()?;
        let total: i64 = conn.query_row(
            "SELECT COUNT(*) FROM users
             WHERE tenant_id = ?1
               AND (?2 IS NULL
                    OR lower(username) LIKE ?2 ESCAPE '\\'
                    OR lower(name) LIKE ?2 ESCAPE '\\'
                    OR lower(email) LIKE ?2 ESCAPE '\\'
                    OR lower(role) LIKE ?2 ESCAPE '\\')",
            params![tenant_id, pattern],
            |row| row.get(0),
        )?;
        let sql = format!(
            "SELECT {ADMIN_USER_COLUMNS} FROM users
             WHERE tenant_id = ?1
               AND (?2 IS NULL
                    OR lower(username) LIKE ?2 ESCAPE '\\'
                    OR lower(name) LIKE ?2 ESCAPE '\\'
                    OR lower(email) LIKE ?2 ESCAPE '\\'
                    OR lower(role) LIKE ?2 ESCAPE '\\')
             ORDER BY created_at ASC, id ASC
             LIMIT ?3 OFFSET ?4"
        );
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(
            params![tenant_id, pattern, limit, offset],
            admin_user_from_row,
        )?;
        let mut items = Vec::new();
        for row in rows {
            items.push(admin_user(row?));
        }
        Ok(AdminUserPage {
            items,
            total,
            limit,
            offset,
        })
    }

    /// 修改租户内用户角色，并在**同一事务**中写入审计事件。
    ///
    /// 权限与保护规则见模块文档。目标不存在或属于其他租户返回
    /// [`RoleChangeOutcome::NotFound`]；调用者无权限（自改、admin 越权、操作者账号不在该
    /// 租户或不是管理角色、未知角色）分别返回 `Forbidden` / [`StoreError::InvalidInput`]；
    /// 最后一个 owner 被降级返回 [`RoleChangeOutcome::LastOwner`]。成功时返回更新后的安全
    /// 用户投影与写入的审计事件；审计写入失败或提交失败时角色更新一并回滚。
    pub fn change_user_role_with_audit(
        &self,
        tenant_id: i64,
        actor_user_id: &str,
        target_user_id: &str,
        new_role: &str,
    ) -> StoreResult<RoleChangeOutcome> {
        validate_tenant(tenant_id)?;
        if actor_user_id.trim().is_empty() || target_user_id.trim().is_empty() {
            return Err(StoreError::InvalidInput(
                "actor_user_id and target_user_id must not be blank".to_owned(),
            ));
        }
        if !is_assignable_role(new_role) {
            return Err(StoreError::InvalidInput(
                "role must be one of owner, admin, member, readonly".to_owned(),
            ));
        }
        let mut conn = self.lock()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;

        // 操作者必须是当前租户内的管理角色。使用事务内读取的实时角色，不信任调用方断言。
        let actor_role: Option<String> = tx
            .query_row(
                "SELECT role FROM users WHERE id = ?1 AND tenant_id = ?2",
                params![actor_user_id, tenant_id],
                |row| row.get(0),
            )
            .optional_role()?;
        let Some(actor_role) = actor_role else {
            return Ok(RoleChangeOutcome::Forbidden);
        };
        if !is_admin_role(&actor_role) {
            return Ok(RoleChangeOutcome::Forbidden);
        }

        let target_role: Option<String> = tx
            .query_row(
                "SELECT role FROM users WHERE id = ?1 AND tenant_id = ?2",
                params![target_user_id, tenant_id],
                |row| row.get(0),
            )
            .optional_role()?;
        let Some(target_role) = target_role else {
            return Ok(RoleChangeOutcome::NotFound);
        };

        if actor_role == ROLE_ADMIN {
            // admin 不能动 owner/admin，也不能授予管理角色。
            if is_privileged_role(&target_role) || !is_plain_role(&target_role) {
                return Ok(RoleChangeOutcome::Forbidden);
            }
            if !matches!(new_role, ROLE_MEMBER | ROLE_READONLY) {
                return Ok(RoleChangeOutcome::Forbidden);
            }
        } else if actor_role != ROLE_OWNER {
            return Ok(RoleChangeOutcome::Forbidden);
        }

        // 最后一个 owner 保护先于“不能自改”：唯一 owner 试图自降级时返回明确的
        // LastOwner，而不是笼统的 Forbidden；两种情况都不会修改数据。
        if target_role == ROLE_OWNER && new_role != ROLE_OWNER {
            let owner_count: i64 = tx.query_row(
                "SELECT COUNT(*) FROM users WHERE tenant_id = ?1 AND role = 'owner'",
                params![tenant_id],
                |row| row.get(0),
            )?;
            if owner_count <= 1 {
                return Ok(RoleChangeOutcome::LastOwner);
            }
        }
        if actor_user_id == target_user_id {
            return Ok(RoleChangeOutcome::Forbidden);
        }

        let now = now_ms();
        let changed = tx.execute(
            "UPDATE users SET role = ?3, updated_at = ?4
             WHERE id = ?1 AND tenant_id = ?2",
            params![target_user_id, tenant_id, new_role, now],
        )?;
        if changed == 0 {
            return Ok(RoleChangeOutcome::NotFound);
        }

        let details = serde_json::json!({
            "previous_role": target_role,
            "new_role": new_role,
        });
        let audit = insert_audit_event(
            &tx,
            &NewAuditEvent::new(
                tenant_id,
                actor_user_id,
                AUDIT_ACTION_USER_ROLE_UPDATED,
                AUDIT_TARGET_USER,
                target_user_id,
                details,
            )
            .with_created_at(now),
        )?;

        let user = tx.query_row(
            &format!("SELECT {ADMIN_USER_COLUMNS} FROM users WHERE id = ?1 AND tenant_id = ?2"),
            params![target_user_id, tenant_id],
            admin_user_from_row,
        )?;
        let user = admin_user(user);
        tx.commit()?;
        Ok(RoleChangeOutcome::Updated {
            user,
            audit: Box::new(audit),
        })
    }
}

/// 把 `QueryReturnedNoRows` 转成 `None`、其他错误照常上抛的小辅助。
trait OptionalRole<T> {
    fn optional_role(self) -> StoreResult<Option<T>>;
}

impl<T> OptionalRole<T> for rusqlite::Result<T> {
    fn optional_role(self) -> StoreResult<Option<T>> {
        match self {
            Ok(value) => Ok(Some(value)),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(error) => Err(StoreError::Sqlite(error)),
        }
    }
}
