//! 按 `(tenant_id, user_id)` 隔离的工具启用偏好仓储（schema v13）。
//!
//! - 没有记录表示**默认启用**；只有用户显式切换过工具才会写入一行。迁移与本模块都不会
//!   为旧用户/旧数据预置偏好行。
//! - 所有读写 SQL 都同时匹配 `tenant_id` 与 `user_id`，不同用户或租户互不可见、互不影响。
//! - `tool_name` 是运行时工具注册表里的注册名，本模块只校验其作为存储键的基本合法性
//!   （非空白、最多 [`TOOL_PREFERENCE_NAME_MAX_CHARS`] 字符、不含 NUL）；工具当前是否
//!   存在于运行时注册表由网关结合实际 `ToolRegistry` 校验。
//! - 切换是幂等的 upsert；`enabled = true` 也会保留一行（与缺省行为等价，但记录明确的
//!   用户选择），刷新 `updated_at`。

use rusqlite::params;
use serde::{Deserialize, Serialize};

use crate::error::{StoreError, StoreResult};
use crate::store::{SqliteStore, now_ms};

/// 工具名（偏好键）允许的最大字符数（Unicode 标量值）。
pub const TOOL_PREFERENCE_NAME_MAX_CHARS: usize = 256;

/// 工具偏好归属范围：已认证用户的 `user_id` + `tenant_id`。
///
/// 两个字段都在仓储调用时校验：用户 id 不能为空白、租户必须为正，否则返回
/// [`StoreError::InvalidInput`]（fail-closed）。
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ToolPreferenceOwner {
    user_id: String,
    tenant_id: i64,
}

impl ToolPreferenceOwner {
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

/// 一条工具启用偏好（归属列不包含在记录内，由调用方的 [`ToolPreferenceOwner`] 决定）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolPreference {
    /// 工具注册名（精确匹配，不做大小写或空白归一化）。
    pub tool_name: String,
    /// 用户是否启用该工具；没有记录时等价于 `true`。
    pub enabled: bool,
    /// 最近更新时间（Unix 毫秒）。
    pub updated_at: i64,
}

impl SqliteStore {
    /// 列出当前 owner 显式保存的全部工具偏好，按 `tool_name` 升序。
    ///
    /// 没有偏好时返回真实空数组（调用方据此使用默认启用语义）；损坏行按错误处理，
    /// 不会跳过或当成空的偏好列表。
    pub fn list_tool_preferences(
        &self,
        owner: &ToolPreferenceOwner,
    ) -> StoreResult<Vec<ToolPreference>> {
        validate_owner(owner)?;
        let conn = self.lock()?;
        let mut stmt = conn.prepare(
            "SELECT tool_name, enabled, updated_at
             FROM tool_preferences
             WHERE tenant_id = ?1 AND user_id = ?2
             ORDER BY tool_name ASC",
        )?;
        let rows = stmt.query_map(params![owner.tenant_id(), owner.user_id()], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, i64>(2)?,
            ))
        })?;
        let mut preferences = Vec::new();
        for row in rows {
            let (tool_name, enabled, updated_at) = row?;
            if tool_name.trim().is_empty()
                || tool_name.chars().count() > TOOL_PREFERENCE_NAME_MAX_CHARS
                || tool_name.contains('\0')
            {
                return Err(StoreError::InvalidInput(
                    "stored tool preference has an invalid tool name".to_owned(),
                ));
            }
            let enabled = match enabled {
                0 => false,
                1 => true,
                _ => {
                    return Err(StoreError::InvalidInput(
                        "stored tool preference has an invalid enabled value".to_owned(),
                    ));
                }
            };
            preferences.push(ToolPreference {
                tool_name,
                enabled,
                updated_at,
            });
        }
        Ok(preferences)
    }

    /// 保存当前 owner 对一个工具的启用/停用选择，返回落库后的记录。
    ///
    /// 同作用域同工具名已存在时更新 `enabled` 与 `updated_at`；不存在时插入。重复保存同一
    /// 状态是幂等的。空白/超长/含 NUL 的工具名或非法归属范围返回 [`StoreError::InvalidInput`]。
    pub fn set_tool_preference(
        &self,
        owner: &ToolPreferenceOwner,
        tool_name: &str,
        enabled: bool,
    ) -> StoreResult<ToolPreference> {
        validate_owner(owner)?;
        validate_tool_name(tool_name)?;
        let conn = self.lock()?;
        let now = now_ms();
        let previous: Option<i64> = conn
            .query_row(
                "SELECT updated_at FROM tool_preferences
                 WHERE tenant_id = ?1 AND user_id = ?2 AND tool_name = ?3",
                params![owner.tenant_id(), owner.user_id(), tool_name],
                |row| row.get(0),
            )
            .map(Some)
            .or_else(|error| match error {
                rusqlite::Error::QueryReturnedNoRows => Ok(None),
                other => Err(other),
            })?;
        let updated_at = match previous {
            Some(previous) => now.max(previous.saturating_add(1)),
            None => now,
        };
        conn.execute(
            "INSERT INTO tool_preferences (tenant_id, user_id, tool_name, enabled, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT (tenant_id, user_id, tool_name) DO UPDATE SET
                 enabled = excluded.enabled,
                 updated_at = excluded.updated_at",
            params![
                owner.tenant_id(),
                owner.user_id(),
                tool_name,
                if enabled { 1_i64 } else { 0_i64 },
                updated_at
            ],
        )?;
        Ok(ToolPreference {
            tool_name: tool_name.to_owned(),
            enabled,
            updated_at,
        })
    }
}

fn validate_owner(owner: &ToolPreferenceOwner) -> StoreResult<()> {
    if owner.user_id().trim().is_empty() {
        return Err(StoreError::InvalidInput(
            "tool preference owner user_id must not be blank".to_owned(),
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

fn validate_tool_name(tool_name: &str) -> StoreResult<()> {
    if tool_name.trim().is_empty() {
        return Err(StoreError::InvalidInput(
            "tool preference tool_name must not be blank".to_owned(),
        ));
    }
    if tool_name.chars().count() > TOOL_PREFERENCE_NAME_MAX_CHARS {
        return Err(StoreError::InvalidInput(format!(
            "tool preference tool_name must be at most {TOOL_PREFERENCE_NAME_MAX_CHARS} characters"
        )));
    }
    if tool_name.contains('\0') {
        return Err(StoreError::InvalidInput(
            "tool preference tool_name must not contain NUL".to_owned(),
        ));
    }
    Ok(())
}
