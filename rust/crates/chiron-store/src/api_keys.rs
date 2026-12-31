//! 按 `(tenant_id, user_id)` 隔离的用户 API Key 元数据（schema v16）。
//!
//! 安全边界：
//! - 明文 key 永不进入本模块或数据库：调用方生成明文后，只把 SHA-256 十六进制摘要
//!   (`key_hash`) 与非秘密展示标识 (`key_prefix` / `key_suffix`) 交给存储；
//! - [`ApiKeyRecord`] 刻意不包含 `key_hash`，列表 / 单条读取 / 撤销结果在类型层面就无法
//!   回显摘要或明文；
//! - `scopes` 只接受 [`API_KEY_ALLOWED_SCOPES`] 中的明确白名单权限点，其它值（包括所有
//!   管理类权限）一律 [`StoreError::InvalidInput`]；角色上限由网关在创建与认证时校验；
//! - 列表 / 查询 / 撤销 SQL 都同时匹配 `tenant_id` 与 `user_id`，跨用户 / 跨租户的资源
//!   与不存在不可区分；
//! - 撤销只写 `revoked_at` 不删行；认证查询只接受 `revoked_at IS NULL` 的行并原子更新
//!   `last_used_at`，撤销立即生效；
//! - 创建 / 吊销与对应的审计事件在同一个 IMMEDIATE 事务内写入；审计详情只含 key id、
//!   名称与 scopes，不含明文、摘要或展示标识。

use rusqlite::{OptionalExtension, Row, Transaction, TransactionBehavior, params};
use serde::{Deserialize, Serialize};

use crate::error::{StoreError, StoreResult};
use crate::store::{SqliteStore, new_id};

/// 读取当前会话与消息需要的权限。
pub const API_KEY_SCOPE_CHAT_READ: &str = "chat:read";
/// 创建 / 修改会话、发送消息等写入权限。
pub const API_KEY_SCOPE_CHAT_WRITE: &str = "chat:write";
/// 执行工具 / Agent 回合的权限。
pub const API_KEY_SCOPE_TOOLS_EXECUTE: &str = "tools:execute";

/// API Key 明确允许的 scope 白名单。
///
/// 管理类权限（`admin:*` / `users:manage` / `audit:read` 等）永远不能授予 API Key；
/// 网关还会把这里再与创建者的当前角色权限取交集。
pub const API_KEY_ALLOWED_SCOPES: [&str; 3] = [
    API_KEY_SCOPE_CHAT_READ,
    API_KEY_SCOPE_CHAT_WRITE,
    API_KEY_SCOPE_TOOLS_EXECUTE,
];

/// API Key 名称允许的最大字符数（与 schema v16 CHECK 及旧 Go 接口一致）。
pub const API_KEY_NAME_MAX_CHARS: usize = 128;
/// API Key id 允许的最大字符数。
pub const API_KEY_ID_MAX_CHARS: usize = 128;
/// `key_hash` 的固定长度：SHA-256 小写十六进制的字符数。
pub const API_KEY_HASH_CHARS: usize = 64;
/// 非秘密展示前缀允许的最大字符数。
pub const API_KEY_PREFIX_MAX_CHARS: usize = 32;
/// 非秘密展示末尾标识允许的最大字符数。
pub const API_KEY_SUFFIX_MAX_CHARS: usize = 16;
/// 单用户同时有效的 API Key 上限（防御性配额，防止无限创建撑大表）。
pub const API_KEY_MAX_ACTIVE_PER_USER: i64 = 50;

/// 审计动作：用户创建 API Key。
pub const AUDIT_ACTION_API_KEY_CREATED: &str = "user.api_key.created";
/// 审计动作：用户吊销 API Key。
pub const AUDIT_ACTION_API_KEY_REVOKED: &str = "user.api_key.revoked";
/// 审计目标类型：API Key。
pub const AUDIT_TARGET_API_KEY: &str = "api_key";

const API_KEY_COLUMNS: &str = "id, tenant_id, user_id, name, key_prefix, key_suffix,
     scopes, created_at, last_used_at, revoked_at";

/// 一条已持久化的 API Key 元数据（**绝不包含** `key_hash` 或明文）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ApiKeyRecord {
    /// Key 资源 id（不是凭据）。
    pub id: String,
    /// 所属租户。
    pub tenant_id: i64,
    /// 所属用户 id。
    pub user_id: String,
    /// 用户可读的名称。
    pub name: String,
    /// 非秘密展示前缀（例如 `chiron_ak_ab12cd`）。
    pub key_prefix: String,
    /// 非秘密展示末尾标识（例如 `9f3a`）。
    pub key_suffix: String,
    /// 规范化后的 scope 白名单（按 [`API_KEY_ALLOWED_SCOPES`] 顺序）。
    pub scopes: Vec<String>,
    /// 创建时间（Unix 毫秒）。
    pub created_at: i64,
    /// 最近一次成功认证时间（Unix 毫秒）；从未使用为 `None`。
    pub last_used_at: Option<i64>,
    /// 吊销时间（Unix 毫秒）；未吊销为 `None`。
    pub revoked_at: Option<i64>,
}

impl ApiKeyRecord {
    /// 是否已吊销。
    pub fn is_revoked(&self) -> bool {
        self.revoked_at.is_some()
    }

    /// 列表展示用的脱敏串：只含非秘密前缀与末尾标识，中间以 `...` 省略。
    pub fn masked_key(&self) -> String {
        format!("{}...{}", self.key_prefix, self.key_suffix)
    }

    /// 该 Key 是否被明确授予某个 scope（还需调用方按当前角色复核）。
    pub fn has_scope(&self, scope: &str) -> bool {
        self.scopes.iter().any(|candidate| candidate == scope)
    }
}

/// 创建 API Key 的存储入参；调用方已生成明文摘要与展示标识。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewApiKey {
    /// 资源 id（调用方生成，全局唯一）。
    pub id: String,
    /// 所属租户（必须为正）。
    pub tenant_id: i64,
    /// 所属用户 id。
    pub user_id: String,
    /// 名称（存储时 trim 后保存）。
    pub name: String,
    /// 明文 key 的 SHA-256 小写十六进制摘要，**不是**明文。
    pub key_hash: String,
    /// 非秘密展示前缀。
    pub key_prefix: String,
    /// 非秘密展示末尾标识。
    pub key_suffix: String,
    /// 请求的 scope 列表；必须非空且全部在白名单内。
    pub scopes: Vec<String>,
    /// 创建时间（Unix 毫秒）。
    pub created_at: i64,
}

impl NewApiKey {
    /// 构造创建入参；名称在存储时 trim，scope 在存储时规范化。
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        id: impl Into<String>,
        tenant_id: i64,
        user_id: impl Into<String>,
        name: impl Into<String>,
        key_hash: impl Into<String>,
        key_prefix: impl Into<String>,
        key_suffix: impl Into<String>,
        scopes: Vec<String>,
        created_at: i64,
    ) -> Self {
        Self {
            id: id.into(),
            tenant_id,
            user_id: user_id.into(),
            name: name.into(),
            key_hash: key_hash.into(),
            key_prefix: key_prefix.into(),
            key_suffix: key_suffix.into(),
            scopes,
            created_at,
        }
    }
}

/// 创建结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApiKeyCreateOutcome {
    /// 已创建并写入审计。
    Created(ApiKeyRecord),
    /// 用户当前有效（未吊销）的 Key 已达到 [`API_KEY_MAX_ACTIVE_PER_USER`]。
    LimitReached,
}

/// 撤销结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApiKeyRevokeOutcome {
    /// 本次调用把 Key 从未吊销改为已吊销，并写入审计。
    Revoked(ApiKeyRecord),
    /// Key 此前已吊销；不重复写审计，返回现有记录（幂等）。
    AlreadyRevoked(ApiKeyRecord),
    /// Key 不存在，或不属于给定 `(tenant_id, user_id)`；不泄漏存在性。
    NotFound,
}

impl SqliteStore {
    /// 创建一把 API Key；创建与审计写入在同一事务中完成。
    ///
    /// 同一 `(tenant_id, user_id)` 同时有效的 Key 达到上限时返回
    /// [`ApiKeyCreateOutcome::LimitReached`]，不写入任何行。
    pub fn create_api_key(&self, new: NewApiKey) -> StoreResult<ApiKeyCreateOutcome> {
        validate_scope(new.tenant_id, &new.user_id)?;
        validate_id(&new.id)?;
        validate_name(&new.name)?;
        validate_key_hash(&new.key_hash)?;
        validate_display_part(&new.key_prefix, API_KEY_PREFIX_MAX_CHARS, "prefix")?;
        validate_display_part(&new.key_suffix, API_KEY_SUFFIX_MAX_CHARS, "suffix")?;
        validate_timestamp(new.created_at, "created_at")?;
        let name = new.name.trim().to_owned();
        let scopes = canonical_scopes(&new.scopes)?;
        let scopes_json = serde_json::to_string(&scopes)?;

        let mut conn = self.lock()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let active: i64 = tx.query_row(
            "SELECT COUNT(*) FROM api_keys
             WHERE tenant_id = ?1 AND user_id = ?2 AND revoked_at IS NULL",
            params![new.tenant_id, new.user_id],
            |row| row.get(0),
        )?;
        if active >= API_KEY_MAX_ACTIVE_PER_USER {
            tx.rollback()?;
            return Ok(ApiKeyCreateOutcome::LimitReached);
        }
        tx.execute(
            "INSERT INTO api_keys
                 (id, tenant_id, user_id, name, key_hash, key_prefix, key_suffix,
                  scopes, created_at, last_used_at, revoked_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, NULL, NULL)",
            params![
                new.id,
                new.tenant_id,
                new.user_id,
                name,
                new.key_hash,
                new.key_prefix,
                new.key_suffix,
                scopes_json,
                new.created_at,
            ],
        )?;
        insert_api_key_audit(
            &tx,
            ApiKeyAudit {
                tenant_id: new.tenant_id,
                actor_user_id: &new.user_id,
                action: AUDIT_ACTION_API_KEY_CREATED,
                key_id: &new.id,
                name: &name,
                scopes: &scopes,
                created_at: new.created_at,
            },
        )?;
        let record = ApiKeyRecord {
            id: new.id,
            tenant_id: new.tenant_id,
            user_id: new.user_id,
            name,
            key_prefix: new.key_prefix,
            key_suffix: new.key_suffix,
            scopes,
            created_at: new.created_at,
            last_used_at: None,
            revoked_at: None,
        };
        tx.commit()?;
        Ok(ApiKeyCreateOutcome::Created(record))
    }

    /// 列出给定 `(tenant_id, user_id)` 的全部 API Key（含已吊销），按创建时间倒序。
    pub fn list_api_keys(&self, tenant_id: i64, user_id: &str) -> StoreResult<Vec<ApiKeyRecord>> {
        validate_scope(tenant_id, user_id)?;
        let conn = self.lock()?;
        let mut stmt = conn.prepare(&format!(
            "SELECT {API_KEY_COLUMNS} FROM api_keys
             WHERE tenant_id = ?1 AND user_id = ?2
             ORDER BY created_at DESC, id DESC"
        ))?;
        let rows = stmt.query_map(params![tenant_id, user_id], api_key_row)?;
        let mut keys = Vec::new();
        for row in rows {
            keys.push(parse_api_key_row(row?)?);
        }
        Ok(keys)
    }

    /// 读取给定 `(tenant_id, user_id)` 下的单把 Key；不存在或属于他人返回 `None`。
    pub fn get_api_key(
        &self,
        tenant_id: i64,
        user_id: &str,
        key_id: &str,
    ) -> StoreResult<Option<ApiKeyRecord>> {
        validate_scope(tenant_id, user_id)?;
        validate_id(key_id)?;
        let conn = self.lock()?;
        select_api_key_by_owner(&conn, tenant_id, user_id, key_id)
    }

    /// 吊销给定 `(tenant_id, user_id)` 下的 Key；只写 `revoked_at`，不物理删除。
    ///
    /// - 不存在或属于他人返回 [`ApiKeyRevokeOutcome::NotFound`]；
    /// - 已吊销返回 [`ApiKeyRevokeOutcome::AlreadyRevoked`]，不重复写审计；
    /// - 首次吊销与审计写入在同一事务内完成。
    pub fn revoke_api_key(
        &self,
        tenant_id: i64,
        user_id: &str,
        key_id: &str,
        now_ms: i64,
    ) -> StoreResult<ApiKeyRevokeOutcome> {
        validate_scope(tenant_id, user_id)?;
        validate_id(key_id)?;
        validate_timestamp(now_ms, "now_ms")?;

        let mut conn = self.lock()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let Some(existing) = select_api_key_by_owner(&tx, tenant_id, user_id, key_id)? else {
            tx.rollback()?;
            return Ok(ApiKeyRevokeOutcome::NotFound);
        };
        if existing.is_revoked() {
            tx.rollback()?;
            return Ok(ApiKeyRevokeOutcome::AlreadyRevoked(existing));
        }
        tx.execute(
            "UPDATE api_keys SET revoked_at = ?4
             WHERE id = ?1 AND tenant_id = ?2 AND user_id = ?3 AND revoked_at IS NULL",
            params![key_id, tenant_id, user_id, now_ms],
        )?;
        insert_api_key_audit(
            &tx,
            ApiKeyAudit {
                tenant_id,
                actor_user_id: user_id,
                action: AUDIT_ACTION_API_KEY_REVOKED,
                key_id,
                name: &existing.name,
                scopes: &existing.scopes,
                created_at: now_ms,
            },
        )?;
        let mut record = existing;
        record.revoked_at = Some(now_ms);
        tx.commit()?;
        Ok(ApiKeyRevokeOutcome::Revoked(record))
    }

    /// 按明文摘要查找尚未吊销的 Key（只读，不更新 `last_used_at`）。
    ///
    /// 用于“这个 Bearer 是不是有效的 API Key”这类不产生使用记录的检查；真正认证请用
    /// [`SqliteStore::authenticate_api_key`]。
    pub fn find_active_api_key_by_hash(&self, key_hash: &str) -> StoreResult<Option<ApiKeyRecord>> {
        validate_key_hash(key_hash)?;
        let conn = self.lock()?;
        select_api_key_by_hash(&conn, key_hash, true)
    }

    /// 用明文摘要认证 API Key：只接受未吊销的行，并在同一事务内更新 `last_used_at`。
    ///
    /// 摘要不存在或对应 Key 已吊销时返回 `None`，不修改任何行。
    pub fn authenticate_api_key(
        &self,
        key_hash: &str,
        now_ms: i64,
    ) -> StoreResult<Option<ApiKeyRecord>> {
        validate_key_hash(key_hash)?;
        validate_timestamp(now_ms, "now_ms")?;
        let mut conn = self.lock()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let changed = tx.execute(
            "UPDATE api_keys SET last_used_at = ?2
             WHERE key_hash = ?1 AND revoked_at IS NULL",
            params![key_hash, now_ms],
        )?;
        if changed == 0 {
            tx.rollback()?;
            return Ok(None);
        }
        let Some(mut record) = select_api_key_by_hash(&tx, key_hash, false)? else {
            // 理论上不可达：UPDATE 命中的行在同事务内必然可见；保持 fail-closed。
            tx.rollback()?;
            return Ok(None);
        };
        record.last_used_at = Some(now_ms);
        tx.commit()?;
        Ok(Some(record))
    }
}

fn select_api_key_by_owner(
    conn: &rusqlite::Connection,
    tenant_id: i64,
    user_id: &str,
    key_id: &str,
) -> StoreResult<Option<ApiKeyRecord>> {
    let row = conn
        .query_row(
            &format!(
                "SELECT {API_KEY_COLUMNS} FROM api_keys
                 WHERE id = ?1 AND tenant_id = ?2 AND user_id = ?3"
            ),
            params![key_id, tenant_id, user_id],
            api_key_row,
        )
        .optional()?;
    row.map(parse_api_key_row).transpose()
}

fn select_api_key_by_hash(
    conn: &rusqlite::Connection,
    key_hash: &str,
    only_active: bool,
) -> StoreResult<Option<ApiKeyRecord>> {
    let active_filter = if only_active {
        " AND revoked_at IS NULL"
    } else {
        ""
    };
    let row = conn
        .query_row(
            &format!("SELECT {API_KEY_COLUMNS} FROM api_keys WHERE key_hash = ?1{active_filter}"),
            params![key_hash],
            api_key_row,
        )
        .optional()?;
    row.map(parse_api_key_row).transpose()
}

type ApiKeyRow = (
    String,
    i64,
    String,
    String,
    String,
    String,
    String,
    i64,
    Option<i64>,
    Option<i64>,
);

fn api_key_row(row: &Row<'_>) -> rusqlite::Result<ApiKeyRow> {
    Ok((
        row.get(0)?,
        row.get(1)?,
        row.get(2)?,
        row.get(3)?,
        row.get(4)?,
        row.get(5)?,
        row.get(6)?,
        row.get(7)?,
        row.get(8)?,
        row.get(9)?,
    ))
}

fn parse_api_key_row(row: ApiKeyRow) -> StoreResult<ApiKeyRecord> {
    let (
        id,
        tenant_id,
        user_id,
        name,
        key_prefix,
        key_suffix,
        scopes_json,
        created_at,
        last_used_at,
        revoked_at,
    ) = row;
    let scopes: Vec<String> = serde_json::from_str(&scopes_json)?;
    // 即使库被外部手工写入，也只允许白名单 scope；未知 / 空列表按损坏数据拒绝。
    let scopes = canonical_scopes(&scopes)?;
    Ok(ApiKeyRecord {
        id,
        tenant_id,
        user_id,
        name,
        key_prefix,
        key_suffix,
        scopes,
        created_at,
        last_used_at,
        revoked_at,
    })
}

/// 写入一条 API Key 审计事件时所需的非秘密字段。
struct ApiKeyAudit<'a> {
    tenant_id: i64,
    actor_user_id: &'a str,
    action: &'a str,
    key_id: &'a str,
    name: &'a str,
    scopes: &'a [String],
    created_at: i64,
}

/// 在同一事务内写入审计事件；详情只含名称与 scopes，不含 key / 摘要 / 展示标识。
fn insert_api_key_audit(tx: &Transaction<'_>, audit: ApiKeyAudit<'_>) -> StoreResult<()> {
    let details = serde_json::json!({
        "name": audit.name,
        "scopes": audit.scopes,
    });
    let details_json = serde_json::to_string(&details)?;
    let event_id = format!("audit_{}", new_id());
    tx.execute(
        "INSERT INTO audit_events
             (id, tenant_id, actor_user_id, action, target_type, target_id, details, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        params![
            event_id,
            audit.tenant_id,
            audit.actor_user_id,
            audit.action,
            AUDIT_TARGET_API_KEY,
            audit.key_id,
            details_json,
            audit.created_at,
        ],
    )?;
    Ok(())
}

/// 校验 `(tenant_id, user_id)` 作用域：租户必须为正、用户 id 非空白且不超过 128 字符。
fn validate_scope(tenant_id: i64, user_id: &str) -> StoreResult<()> {
    if tenant_id <= 0 {
        return Err(StoreError::InvalidInput(
            "api key tenant_id must be positive".to_owned(),
        ));
    }
    if user_id.trim().is_empty() || user_id.chars().count() > 128 || user_id.contains('\0') {
        return Err(StoreError::InvalidInput(
            "api key user_id must be non-blank, at most 128 characters and contain no NUL"
                .to_owned(),
        ));
    }
    Ok(())
}

fn validate_id(id: &str) -> StoreResult<()> {
    if id.trim().is_empty()
        || id != id.trim()
        || id.chars().count() > API_KEY_ID_MAX_CHARS
        || id.contains('\0')
    {
        return Err(StoreError::InvalidInput(
            "api key id must be non-blank, trimmed and at most 128 characters".to_owned(),
        ));
    }
    Ok(())
}

fn validate_name(name: &str) -> StoreResult<()> {
    if name.trim().is_empty()
        || name.trim().chars().count() > API_KEY_NAME_MAX_CHARS
        || name.contains('\0')
    {
        return Err(StoreError::InvalidInput(format!(
            "api key name must be non-blank and at most {API_KEY_NAME_MAX_CHARS} characters"
        )));
    }
    Ok(())
}

fn validate_key_hash(key_hash: &str) -> StoreResult<()> {
    if key_hash.len() != API_KEY_HASH_CHARS
        || !key_hash
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        return Err(StoreError::InvalidInput(
            "api key hash must be 64 lowercase hexadecimal characters".to_owned(),
        ));
    }
    Ok(())
}

fn validate_display_part(value: &str, max_chars: usize, field: &str) -> StoreResult<()> {
    if value.is_empty()
        || value.chars().count() > max_chars
        || !value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
    {
        return Err(StoreError::InvalidInput(format!(
            "api key {field} must be 1..={max_chars} ASCII letters, digits or underscores"
        )));
    }
    Ok(())
}

fn validate_timestamp(value: i64, field: &str) -> StoreResult<()> {
    if value < 0 {
        return Err(StoreError::InvalidInput(format!(
            "api key {field} must not be negative"
        )));
    }
    Ok(())
}

/// 校验请求的 scope 全部在白名单内并去重，按白名单固定顺序返回。
fn canonical_scopes(requested: &[String]) -> StoreResult<Vec<String>> {
    if requested.is_empty() {
        return Err(StoreError::InvalidInput(
            "api key scopes must not be empty".to_owned(),
        ));
    }
    for scope in requested {
        if !API_KEY_ALLOWED_SCOPES.contains(&scope.as_str()) {
            return Err(StoreError::InvalidInput(format!(
                "unsupported api key scope: {scope}"
            )));
        }
    }
    Ok(API_KEY_ALLOWED_SCOPES
        .iter()
        .filter(|allowed| requested.iter().any(|scope| scope.as_str() == **allowed))
        .map(|allowed| (*allowed).to_owned())
        .collect())
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;
    use crate::migrations::{SCHEMA_VERSION, apply};

    fn store() -> SqliteStore {
        SqliteStore::open_in_memory().expect("open in-memory sqlite")
    }

    fn hash_for(label: &str) -> String {
        // 仅测试用：按 label 派生的稳定 64 字符小写十六进制串；真实摘要由网关用 SHA-256 生成。
        let mut out = String::new();
        for index in 0..8u32 {
            let mut value = index.wrapping_mul(0x9e37_79b9);
            for byte in label.bytes() {
                value = value.wrapping_mul(33).wrapping_add(u32::from(byte));
            }
            value ^= value >> 16;
            out.push_str(&format!("{value:08x}"));
        }
        out
    }

    fn new_key(label: &str, tenant: i64, user: &str) -> NewApiKey {
        let suffix = &hash_for(label)[..4];
        NewApiKey::new(
            format!("ak_{label}"),
            tenant,
            user,
            format!("key {label}"),
            hash_for(label),
            format!("chiron_ak_{}", &hash_for(label)[..6]),
            suffix,
            vec!["chat:read".to_owned()],
            100,
        )
    }

    #[test]
    fn migration_is_latest_and_creates_api_keys_without_seeding_rows() {
        let mut conn = rusqlite::Connection::open_in_memory().expect("open sqlite");
        assert_eq!(apply(&mut conn).expect("apply"), SCHEMA_VERSION);
        const {
            assert!(
                SCHEMA_VERSION >= 19,
                "this test requires the v19 api_keys migration to be present"
            )
        };
        let rows: i64 = conn
            .query_row("SELECT COUNT(*) FROM api_keys", [], |row| row.get(0))
            .expect("count api_keys");
        assert_eq!(rows, 0, "migration must not seed api keys");
    }

    #[test]
    fn create_list_get_and_revoke_are_scoped_and_never_return_hashes() {
        let store = store();
        let created = store
            .create_api_key(NewApiKey {
                scopes: vec!["chat:write".to_owned(), "chat:read".to_owned()],
                ..new_key("a", 1, "alice")
            })
            .expect("create key");
        let ApiKeyCreateOutcome::Created(record) = created else {
            panic!("expected created");
        };
        assert_eq!(record.scopes, vec!["chat:read", "chat:write"]);
        assert_eq!(
            record.masked_key(),
            format!("{}...{}", record.key_prefix, record.key_suffix)
        );
        assert!(!format!("{record:?}").contains(&hash_for("a")));
        assert!(!serde_json::to_string(&record).unwrap().contains("hash"));

        store
            .create_api_key(new_key("b", 1, "bob"))
            .expect("create other key");
        store
            .create_api_key(new_key("c", 2, "alice"))
            .expect("create other-tenant key");

        let listed = store.list_api_keys(1, "alice").expect("list own keys");
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].id, "ak_a");
        assert!(
            store
                .list_api_keys(2, "alice")
                .expect("list t2")
                .iter()
                .all(|key| key.id == "ak_c")
        );
        assert!(
            store
                .list_api_keys(1, "bob")
                .expect("list bob")
                .iter()
                .all(|key| key.id == "ak_b")
        );
        assert_eq!(
            store.get_api_key(1, "bob", "ak_a").expect("cross-user get"),
            None
        );
        assert_eq!(
            store
                .get_api_key(2, "alice", "ak_a")
                .expect("cross-tenant get"),
            None
        );

        assert!(matches!(
            store
                .revoke_api_key(1, "bob", "ak_a", 200)
                .expect("cross-user revoke"),
            ApiKeyRevokeOutcome::NotFound
        ));
        assert!(matches!(
            store
                .revoke_api_key(2, "alice", "ak_a", 200)
                .expect("cross-tenant revoke"),
            ApiKeyRevokeOutcome::NotFound
        ));
        assert!(
            store
                .find_active_api_key_by_hash(&hash_for("a"))
                .expect("still active")
                .is_some(),
            "unauthorized revoke must not change the key"
        );

        let revoked = store
            .revoke_api_key(1, "alice", "ak_a", 200)
            .expect("revoke own key");
        let ApiKeyRevokeOutcome::Revoked(record) = revoked else {
            panic!("expected revoked");
        };
        assert_eq!(record.revoked_at, Some(200));
        assert!(matches!(
            store
                .revoke_api_key(1, "alice", "ak_a", 300)
                .expect("revoke again"),
            ApiKeyRevokeOutcome::AlreadyRevoked(_)
        ));
        let listed = store
            .list_api_keys(1, "alice")
            .expect("list includes revoked");
        assert_eq!(listed.len(), 1);
        assert!(listed[0].is_revoked());
        assert_eq!(listed[0].revoked_at, Some(200));
    }

    #[test]
    fn scopes_are_whitelisted_and_nonempty() {
        let store = store();
        for scopes in [
            Vec::new(),
            vec!["admin:write".to_owned()],
            vec!["users:manage".to_owned()],
            vec!["chat:read".to_owned(), "chat:admin".to_owned()],
        ] {
            let outcome = store.create_api_key(NewApiKey {
                scopes,
                ..new_key("bad", 1, "alice")
            });
            assert!(
                matches!(outcome, Err(StoreError::InvalidInput(_))),
                "invalid scopes must be rejected: {outcome:?}"
            );
        }
        assert!(store.list_api_keys(1, "alice").unwrap().is_empty());
        let deduped = store
            .create_api_key(NewApiKey {
                scopes: vec!["chat:read".to_owned(), "chat:read".to_owned()],
                ..new_key("dup", 1, "alice")
            })
            .expect("dedupe allowed");
        let ApiKeyCreateOutcome::Created(record) = deduped else {
            panic!("expected created");
        };
        assert_eq!(record.scopes, vec!["chat:read"]);
    }

    #[test]
    fn active_limit_is_per_user_and_revoked_keys_free_capacity() {
        let store = store();
        for index in 0..API_KEY_MAX_ACTIVE_PER_USER {
            let result = store
                .create_api_key(new_key(&format!("k{index}"), 1, "alice"))
                .expect("create under limit");
            assert!(matches!(result, ApiKeyCreateOutcome::Created(_)));
        }
        let blocked = store
            .create_api_key(new_key("overflow", 1, "alice"))
            .expect("limit check");
        assert_eq!(blocked, ApiKeyCreateOutcome::LimitReached);
        assert_eq!(
            store.list_api_keys(1, "alice").expect("list").len(),
            API_KEY_MAX_ACTIVE_PER_USER as usize
        );
        // A different user/tenant is unaffected.
        assert!(matches!(
            store
                .create_api_key(new_key("bob", 1, "bob"))
                .expect("other user"),
            ApiKeyCreateOutcome::Created(_)
        ));

        let first_id = format!("ak_k{}", 0);
        store
            .revoke_api_key(1, "alice", &first_id, 500)
            .expect("revoke one");
        assert!(matches!(
            store
                .create_api_key(new_key("replacement", 1, "alice"))
                .expect("capacity freed"),
            ApiKeyCreateOutcome::Created(_)
        ));
    }

    #[test]
    fn authenticate_updates_last_used_only_for_active_keys() {
        let store = store();
        store
            .create_api_key(new_key("a", 1, "alice"))
            .expect("create");
        let authenticated = store
            .authenticate_api_key(&hash_for("a"), 500)
            .expect("authenticate")
            .expect("active key resolves");
        assert_eq!(authenticated.id, "ak_a");
        assert_eq!(authenticated.last_used_at, Some(500));
        assert_eq!(
            store
                .get_api_key(1, "alice", "ak_a")
                .expect("get")
                .expect("exists")
                .last_used_at,
            Some(500)
        );
        // A wrong digest never matches, and never touches the stored key.
        assert_eq!(
            store
                .authenticate_api_key(&hash_for("other"), 600)
                .expect("wrong digest"),
            None
        );
        assert_eq!(
            store
                .authenticate_api_key(&hash_for("a"), 700)
                .expect("auth again")
                .expect("still active")
                .last_used_at,
            Some(700)
        );
        store
            .revoke_api_key(1, "alice", "ak_a", 800)
            .expect("revoke");
        assert_eq!(
            store
                .authenticate_api_key(&hash_for("a"), 900)
                .expect("revoked auth"),
            None
        );
        assert_eq!(
            store
                .get_api_key(1, "alice", "ak_a")
                .unwrap()
                .unwrap()
                .last_used_at,
            Some(700),
            "failed authentication must not update last_used_at"
        );
    }

    #[test]
    fn create_and_revoke_write_real_audit_events_without_key_material() {
        let store = store();
        store
            .create_api_key(new_key("a", 1, "alice"))
            .expect("create");
        store
            .revoke_api_key(1, "alice", "ak_a", 250)
            .expect("revoke");
        let events = store
            .list_audit_events(1, 50, 0, None)
            .expect("list audit events");
        assert_eq!(events.items.len(), 2);
        let actions: HashSet<&str> = events
            .items
            .iter()
            .map(|event| event.action.as_str())
            .collect();
        assert!(actions.contains(AUDIT_ACTION_API_KEY_CREATED));
        assert!(actions.contains(AUDIT_ACTION_API_KEY_REVOKED));
        for event in &events.items {
            assert_eq!(event.target_type, AUDIT_TARGET_API_KEY);
            assert_eq!(event.target_id, "ak_a");
            assert_eq!(event.actor_user_id, "alice");
            let details = event.details.to_string();
            assert!(!details.contains(&hash_for("a")));
            assert!(!details.contains("chiron_ak_"));
            assert!(!details.contains("key_hash"));
        }
    }

    #[test]
    fn schema_rejects_malformed_rows_and_stores_no_plaintext_column() {
        let mut conn = rusqlite::Connection::open_in_memory().expect("open sqlite");
        assert_eq!(apply(&mut conn).expect("apply"), SCHEMA_VERSION);
        let columns: Vec<String> = {
            let mut stmt = conn
                .prepare("PRAGMA table_info(api_keys)")
                .expect("prepare");
            let names = stmt
                .query_map([], |row| row.get::<_, String>(1))
                .expect("columns");
            names.collect::<rusqlite::Result<_>>().expect("collect")
        };
        assert!(!columns.iter().any(|name| name == "plaintext"));
        assert!(!columns.iter().any(|name| name == "key"));
        for required in [
            "key_hash",
            "key_prefix",
            "key_suffix",
            "scopes",
            "revoked_at",
            "last_used_at",
        ] {
            assert!(
                columns.iter().any(|name| name == required),
                "missing {required}"
            );
        }

        let valid = "INSERT INTO api_keys
            (id, tenant_id, user_id, name, key_hash, key_prefix, key_suffix, scopes,
             created_at, last_used_at, revoked_at)
            VALUES ('ak_valid', 1, 'alice', 'laptop',
                    'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa',
                    'chiron_ak_aaaaaa', 'aaaa', '[\"chat:read\"]', 1, NULL, NULL)";
        conn.execute(valid, []).expect("valid row");
        for sql in [
            // uppercase hex is not a valid SHA-256 lowercase digest
            "INSERT INTO api_keys (id, tenant_id, user_id, name, key_hash, key_prefix, key_suffix, scopes, created_at) VALUES ('ak_bad1', 1, 'alice', 'x', 'AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA', 'chiron_ak_aaaaaa', 'aaaa', '[\"chat:read\"]', 1)",
            // empty scope list
            "INSERT INTO api_keys (id, tenant_id, user_id, name, key_hash, key_prefix, key_suffix, scopes, created_at) VALUES ('ak_bad2', 1, 'alice', 'x', 'bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb', 'chiron_ak_aaaaaa', 'aaaa', '[]', 1)",
            // non-array scopes
            "INSERT INTO api_keys (id, tenant_id, user_id, name, key_hash, key_prefix, key_suffix, scopes, created_at) VALUES ('ak_bad3', 1, 'alice', 'x', 'cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc', 'chiron_ak_aaaaaa', 'aaaa', '{\"chat\":\"read\"}', 1)",
            // non-positive tenant
            "INSERT INTO api_keys (id, tenant_id, user_id, name, key_hash, key_prefix, key_suffix, scopes, created_at) VALUES ('ak_bad4', 0, 'alice', 'x', 'dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd', 'chiron_ak_aaaaaa', 'aaaa', '[\"chat:read\"]', 1)",
            // duplicate hash
            "INSERT INTO api_keys (id, tenant_id, user_id, name, key_hash, key_prefix, key_suffix, scopes, created_at) VALUES ('ak_bad5', 1, 'alice', 'x', 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa', 'chiron_ak_aaaaaa', 'aaaa', '[\"chat:read\"]', 1)",
            // negative timestamp
            "INSERT INTO api_keys (id, tenant_id, user_id, name, key_hash, key_prefix, key_suffix, scopes, created_at) VALUES ('ak_bad6', 1, 'alice', 'x', 'eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee', 'chiron_ak_aaaaaa', 'aaaa', '[\"chat:read\"]', -1)",
        ] {
            assert!(conn.execute(sql, []).is_err(), "schema must reject: {sql}");
        }
    }
}
