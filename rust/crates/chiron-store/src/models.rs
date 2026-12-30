//! 部署级模型 Provider 注册表（schema v14，`model_providers`）。
//!
//! - 表是**部署级**的（无 `tenant_id` / `user_id`）；访问控制由网关 RBAC 负责，本模块只做
//!   持久化与输入校验；
//! - **不保存明文密钥**：只保存环境变量名引用 [`ProviderRecord::api_key_env`]；API key 由
//!   gateway 在构造 Provider 时从进程环境读取，绝不写入数据库；
//! - `kind` 当前只接受 `openai_compatible`；不支持的协议拒绝写入；
//! - 每个 Provider 有一组模型名与一个 `default_model`；默认 Provider 至多一个（部分唯一索引），
//!   且默认 Provider 必须保持启用；禁用默认 Provider 返回 [`StoreError::Conflict`]；
//! - 删除当前默认 Provider 会清除默认标记，之后运行时回退到旧的环境变量 Provider；
//! - 读取时校验数据库字段，损坏行按错误处理而不是跳过。

use rusqlite::types::Type;
use rusqlite::{OptionalExtension, Row, params};
use serde::{Deserialize, Serialize};

use crate::error::{StoreError, StoreResult};
use crate::store::{SqliteStore, new_id, now_ms};

/// 唯一支持的 Provider 家族：OpenAI-compatible Chat Completions。
pub const PROVIDER_KIND_OPENAI_COMPATIBLE: &str = "openai_compatible";
/// Provider 名称最大字符数（trim 后）。
pub const PROVIDER_NAME_MAX_CHARS: usize = 100;
/// base URL 最大字符数（trim 后）。
pub const PROVIDER_BASE_URL_MAX_CHARS: usize = 2048;
/// 凭据环境变量名最大字符数。
pub const PROVIDER_API_KEY_ENV_MAX_CHARS: usize = 64;
/// 单个 Provider 允许的模型数量上限。
pub const PROVIDER_MODELS_MAX_COUNT: usize = 32;
/// 单个模型名最大字符数。
pub const PROVIDER_MODEL_MAX_CHARS: usize = 200;
/// 模型列表 JSON 最大字节数。
pub const PROVIDER_MODELS_JSON_MAX_BYTES: usize = 8192;

/// 名称规范化后的唯一键最大字符数（小写化后）。
const PROVIDER_NAME_KEY_MAX_CHARS: usize = 400;

/// Provider 家族。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ProviderKind {
    /// OpenAI-compatible Chat Completions。
    #[default]
    OpenAiCompatible,
}

impl ProviderKind {
    /// 线上稳定取值。
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::OpenAiCompatible => PROVIDER_KIND_OPENAI_COMPATIBLE,
        }
    }

    /// 解析线上取值；未知值返回 `None`。
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            PROVIDER_KIND_OPENAI_COMPATIBLE => Some(Self::OpenAiCompatible),
            _ => None,
        }
    }
}

/// 一条持久化的 Provider 配置。
///
/// **`api_key_env` 是环境变量名，不是密钥本身。** 本结构、其 Debug 输出与序列化结果都不会
/// 包含 API key 值。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderRecord {
    /// Provider id（`prov_` 前缀）。
    pub id: String,
    /// 展示名（trim 后，部署内按 Unicode 小写唯一）。
    pub name: String,
    /// Provider 家族。
    pub kind: ProviderKind,
    /// API 基地址（不含内嵌凭据/query；由网关校验）。
    pub base_url: String,
    /// 凭据环境变量名；`None` 表示无密钥（例如本机 keyless 端点）。
    pub api_key_env: Option<String>,
    /// 可用模型名列表（trim、去重，保持输入顺序）。
    pub models: Vec<String>,
    /// 运行时默认模型（必在 `models` 中）。
    pub default_model: String,
    /// 是否启用。
    pub enabled: bool,
    /// 是否为当前默认 Provider（至多一个）。
    pub is_default: bool,
    /// 创建时间（Unix 毫秒）。
    pub created_at: i64,
    /// 最近更新时间（Unix 毫秒）。
    pub updated_at: i64,
}

/// 创建 Provider 的输入。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewProvider {
    /// 展示名。
    pub name: String,
    /// Provider 家族。
    pub kind: ProviderKind,
    /// API 基地址。
    pub base_url: String,
    /// 凭据环境变量名（不是密钥）。
    pub api_key_env: Option<String>,
    /// 模型名列表。
    pub models: Vec<String>,
    /// 运行时默认模型；`None` 或空白时取模型列表第一项。
    pub default_model: Option<String>,
    /// 是否启用。
    pub enabled: bool,
}

impl NewProvider {
    /// 用名称、base URL 与模型列表创建输入；默认启用、无密钥引用、默认模型取第一项。
    pub fn new<I, S>(name: impl Into<String>, base_url: impl Into<String>, models: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        Self {
            name: name.into(),
            kind: ProviderKind::OpenAiCompatible,
            base_url: base_url.into(),
            api_key_env: None,
            models: models.into_iter().map(Into::into).collect(),
            default_model: None,
            enabled: true,
        }
    }

    /// 设置凭据环境变量名。
    pub fn with_api_key_env(mut self, api_key_env: impl Into<String>) -> Self {
        self.api_key_env = Some(api_key_env.into());
        self
    }

    /// 设置运行时默认模型。
    pub fn with_default_model(mut self, model: impl Into<String>) -> Self {
        self.default_model = Some(model.into());
        self
    }

    /// 设置是否启用。
    pub fn with_enabled(mut self, enabled: bool) -> Self {
        self.enabled = enabled;
        self
    }
}

/// 全量更新 Provider 配置的输入（`is_default` 只能经 [`SqliteStore::set_default_provider`]
/// 修改）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderUpdate {
    /// 展示名。
    pub name: String,
    /// Provider 家族。
    pub kind: ProviderKind,
    /// API 基地址。
    pub base_url: String,
    /// 凭据环境变量名（不是密钥）。
    pub api_key_env: Option<String>,
    /// 模型名列表。
    pub models: Vec<String>,
    /// 运行时默认模型；`None` 或空白时取模型列表第一项。
    pub default_model: Option<String>,
    /// 是否启用。
    pub enabled: bool,
}

impl From<NewProvider> for ProviderUpdate {
    fn from(new: NewProvider) -> Self {
        Self {
            name: new.name,
            kind: new.kind,
            base_url: new.base_url,
            api_key_env: new.api_key_env,
            models: new.models,
            default_model: new.default_model,
            enabled: new.enabled,
        }
    }
}

const SELECT_COLUMNS: &str = "id, name, kind, base_url, api_key_env, models, default_model, enabled, is_default, created_at, updated_at";

impl SqliteStore {
    /// 创建 Provider 并返回落库后的记录；新记录永远不是默认 Provider。
    ///
    /// 名称空白/过长/重名、base URL 空白/过长/含空白、模型列表为空/过多/单名过长、
    /// 默认模型不在模型列表、凭据环境变量名非法等返回 [`StoreError::InvalidInput`]；
    /// 重名返回 [`StoreError::Conflict`]。
    pub fn create_provider(&self, new: NewProvider) -> StoreResult<ProviderRecord> {
        let config = normalize_provider(new.into())?;
        let name_key = provider_name_key(&config.name)?;
        let id = format!("prov_{}", new_id());
        let now = now_ms();
        let mut conn = self.lock()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        if provider_name_taken(&tx, &name_key, None)? {
            return Err(StoreError::Conflict(format!(
                "provider name already exists: {}",
                config.name
            )));
        }
        tx.execute(
            "INSERT INTO model_providers
                 (id, name, name_key, kind, base_url, api_key_env, models, default_model,
                  enabled, is_default, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 0, ?10, ?10)",
            params![
                id,
                config.name,
                name_key,
                config.kind.as_str(),
                config.base_url,
                config.api_key_env,
                config.models_json,
                config.default_model,
                if config.enabled { 1 } else { 0 },
                now
            ],
        )?;
        let record = query_provider(&tx, &id)?
            .ok_or_else(|| StoreError::not_found("model provider", &id))?;
        tx.commit()?;
        Ok(record)
    }

    /// 读取一个 Provider；不存在时返回 `Ok(None)`。
    pub fn get_provider(&self, id: &str) -> StoreResult<Option<ProviderRecord>> {
        validate_id(id)?;
        let conn = self.lock()?;
        query_provider(&conn, id)
    }

    /// 列出全部 Provider：默认 Provider 在前，其余按小写名称、id 升序。
    pub fn list_providers(&self) -> StoreResult<Vec<ProviderRecord>> {
        let conn = self.lock()?;
        let mut stmt = conn.prepare(&format!(
            "SELECT {SELECT_COLUMNS} FROM model_providers
             ORDER BY is_default DESC, name_key ASC, id ASC"
        ))?;
        let rows = stmt.query_map([], provider_from_row)?;
        let mut items = Vec::new();
        for row in rows {
            items.push(row?);
        }
        Ok(items)
    }

    /// 读取当前默认 Provider（`is_default = 1` 且启用）；没有时返回 `Ok(None)`。
    pub fn get_default_provider(&self) -> StoreResult<Option<ProviderRecord>> {
        let conn = self.lock()?;
        conn.query_row(
            &format!(
                "SELECT {SELECT_COLUMNS} FROM model_providers
                 WHERE is_default = 1 AND enabled = 1 LIMIT 1"
            ),
            [],
            provider_from_row,
        )
        .optional()
        .map_err(StoreError::from)
    }

    /// 全量更新一个 Provider；不存在时返回 `Ok(None)`。
    ///
    /// 重名返回 [`StoreError::Conflict`]；禁用当前默认 Provider 返回
    /// [`StoreError::Conflict`]（需先设置其它默认 Provider 或删除它）。`is_default` 保持不变。
    /// 成功时刷新 `updated_at`。
    pub fn update_provider(
        &self,
        id: &str,
        update: ProviderUpdate,
    ) -> StoreResult<Option<ProviderRecord>> {
        validate_id(id)?;
        let config = normalize_provider(update)?;
        let name_key = provider_name_key(&config.name)?;
        let mut conn = self.lock()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let Some(existing) = query_provider(&tx, id)? else {
            return Ok(None);
        };
        if existing.is_default && !config.enabled {
            return Err(StoreError::Conflict(
                "the default provider cannot be disabled; set another default first".to_owned(),
            ));
        }
        if provider_name_taken(&tx, &name_key, Some(id))? {
            return Err(StoreError::Conflict(format!(
                "provider name already exists: {}",
                config.name
            )));
        }
        let now = now_ms();
        tx.execute(
            "UPDATE model_providers
             SET name = ?1, name_key = ?2, kind = ?3, base_url = ?4, api_key_env = ?5,
                 models = ?6, default_model = ?7, enabled = ?8,
                 updated_at = MAX(?9, updated_at + 1)
             WHERE id = ?10",
            params![
                config.name,
                name_key,
                config.kind.as_str(),
                config.base_url,
                config.api_key_env,
                config.models_json,
                config.default_model,
                if config.enabled { 1 } else { 0 },
                now,
                id
            ],
        )?;
        let record = query_provider(&tx, id)?;
        tx.commit()?;
        Ok(record)
    }

    /// 把指定 Provider 设为默认；不存在返回 `Ok(None)`，停用的 Provider 返回
    /// [`StoreError::Conflict`]。事务内先清除旧默认再设置新默认；已是默认时是幂等空操作。
    pub fn set_default_provider(&self, id: &str) -> StoreResult<Option<ProviderRecord>> {
        validate_id(id)?;
        let mut conn = self.lock()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let Some(existing) = query_provider(&tx, id)? else {
            return Ok(None);
        };
        if !existing.enabled {
            return Err(StoreError::Conflict(
                "a disabled provider cannot be set as default".to_owned(),
            ));
        }
        if existing.is_default {
            return Ok(Some(existing));
        }
        let now = now_ms();
        tx.execute(
            "UPDATE model_providers
             SET is_default = 0, updated_at = MAX(?1, updated_at + 1)
             WHERE is_default = 1",
            params![now],
        )?;
        tx.execute(
            "UPDATE model_providers
             SET is_default = 1, updated_at = MAX(?1, updated_at + 1)
             WHERE id = ?2",
            params![now, id],
        )?;
        let record = query_provider(&tx, id)?;
        tx.commit()?;
        Ok(record)
    }

    /// 删除一个 Provider；返回是否真的删除了一行。删除默认 Provider 后没有默认 Provider。
    pub fn delete_provider(&self, id: &str) -> StoreResult<bool> {
        validate_id(id)?;
        let conn = self.lock()?;
        let deleted = conn.execute("DELETE FROM model_providers WHERE id = ?1", params![id])?;
        Ok(deleted > 0)
    }
}

// ------------------------------------------------------------------ validation

struct NormalizedProvider {
    name: String,
    kind: ProviderKind,
    base_url: String,
    api_key_env: Option<String>,
    models_json: String,
    default_model: String,
    enabled: bool,
}

fn normalize_provider(input: ProviderUpdate) -> StoreResult<NormalizedProvider> {
    let name = normalize_required(&input.name, "provider name", PROVIDER_NAME_MAX_CHARS)?;
    let base_url = normalize_base_url(&input.base_url)?;
    let api_key_env = normalize_api_key_env(input.api_key_env.as_deref())?;
    let models = normalize_models(input.models)?;
    let default_model = normalize_default_model(input.default_model.as_deref(), &models)?;
    let models_json = serde_json::to_string(&models)?;
    if models_json.len() > PROVIDER_MODELS_JSON_MAX_BYTES {
        return Err(StoreError::InvalidInput(format!(
            "provider models must serialize to at most {PROVIDER_MODELS_JSON_MAX_BYTES} bytes"
        )));
    }
    if input.kind != ProviderKind::OpenAiCompatible {
        return Err(StoreError::InvalidInput(
            "unsupported provider kind".to_owned(),
        ));
    }
    Ok(NormalizedProvider {
        name,
        kind: input.kind,
        base_url,
        api_key_env,
        models_json,
        default_model,
        enabled: input.enabled,
    })
}

fn validate_id(id: &str) -> StoreResult<()> {
    if id.trim().is_empty() {
        return Err(StoreError::InvalidInput(
            "provider id must not be blank".to_owned(),
        ));
    }
    if id.contains('\0') {
        return Err(StoreError::InvalidInput(
            "provider id must not contain NUL".to_owned(),
        ));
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

fn normalize_base_url(raw: &str) -> StoreResult<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(StoreError::InvalidInput(
            "provider base URL must not be blank".to_owned(),
        ));
    }
    if trimmed.chars().count() > PROVIDER_BASE_URL_MAX_CHARS {
        return Err(StoreError::InvalidInput(format!(
            "provider base URL must be at most {PROVIDER_BASE_URL_MAX_CHARS} characters"
        )));
    }
    if trimmed
        .chars()
        .any(|ch| ch.is_whitespace() || ch.is_control())
    {
        return Err(StoreError::InvalidInput(
            "provider base URL must not contain whitespace or control characters".to_owned(),
        ));
    }
    Ok(trimmed.to_owned())
}

fn normalize_api_key_env(raw: Option<&str>) -> StoreResult<Option<String>> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if trimmed.chars().count() > PROVIDER_API_KEY_ENV_MAX_CHARS {
        return Err(StoreError::InvalidInput(format!(
            "provider API key environment variable name must be at most {PROVIDER_API_KEY_ENV_MAX_CHARS} characters"
        )));
    }
    let mut chars = trimmed.chars();
    let Some(first) = chars.next() else {
        return Ok(None);
    };
    let valid_first = first.is_ascii_uppercase() || first == '_';
    let valid_rest = chars.all(|ch| ch.is_ascii_uppercase() || ch.is_ascii_digit() || ch == '_');
    if !valid_first || !valid_rest {
        return Err(StoreError::InvalidInput(
            "provider API key reference must be an uppercase environment variable name (A-Z, 0-9, _); raw secrets are not accepted"
                .to_owned(),
        ));
    }
    Ok(Some(trimmed.to_owned()))
}

fn normalize_models(models: Vec<String>) -> StoreResult<Vec<String>> {
    let mut normalized: Vec<String> = Vec::new();
    for raw in models {
        let model = raw.trim();
        if model.is_empty() {
            continue;
        }
        if model.chars().count() > PROVIDER_MODEL_MAX_CHARS {
            return Err(StoreError::InvalidInput(format!(
                "provider model name must be at most {PROVIDER_MODEL_MAX_CHARS} characters"
            )));
        }
        if model.contains('\0') {
            return Err(StoreError::InvalidInput(
                "provider model name must not contain NUL".to_owned(),
            ));
        }
        if !normalized.iter().any(|existing| existing == model) {
            normalized.push(model.to_owned());
        }
    }
    if normalized.is_empty() {
        return Err(StoreError::InvalidInput(
            "provider must have at least one model".to_owned(),
        ));
    }
    if normalized.len() > PROVIDER_MODELS_MAX_COUNT {
        return Err(StoreError::InvalidInput(format!(
            "provider must have at most {PROVIDER_MODELS_MAX_COUNT} models"
        )));
    }
    Ok(normalized)
}

fn normalize_default_model(raw: Option<&str>, models: &[String]) -> StoreResult<String> {
    let chosen = raw.map(str::trim).filter(|model| !model.is_empty());
    match chosen {
        Some(model) => {
            if !models.iter().any(|candidate| candidate == model) {
                return Err(StoreError::InvalidInput(
                    "provider default model must be one of the configured models".to_owned(),
                ));
            }
            Ok(model.to_owned())
        }
        None => Ok(models[0].clone()),
    }
}

fn provider_name_key(name: &str) -> StoreResult<String> {
    let key = name.to_lowercase();
    if key.chars().count() > PROVIDER_NAME_KEY_MAX_CHARS {
        return Err(StoreError::InvalidInput(
            "provider name is too long after lowercasing".to_owned(),
        ));
    }
    Ok(key)
}

fn provider_name_taken(
    conn: &rusqlite::Connection,
    name_key: &str,
    except_id: Option<&str>,
) -> StoreResult<bool> {
    let taken: i64 = match except_id {
        Some(id) => conn.query_row(
            "SELECT COUNT(*) FROM model_providers WHERE name_key = ?1 AND id <> ?2",
            params![name_key, id],
            |row| row.get(0),
        )?,
        None => conn.query_row(
            "SELECT COUNT(*) FROM model_providers WHERE name_key = ?1",
            params![name_key],
            |row| row.get(0),
        )?,
    };
    Ok(taken > 0)
}

fn query_provider(conn: &rusqlite::Connection, id: &str) -> StoreResult<Option<ProviderRecord>> {
    conn.query_row(
        &format!("SELECT {SELECT_COLUMNS} FROM model_providers WHERE id = ?1"),
        params![id],
        provider_from_row,
    )
    .optional()
    .map_err(StoreError::from)
}

fn provider_from_row(row: &Row<'_>) -> rusqlite::Result<ProviderRecord> {
    let id: String = row.get(0)?;
    let name: String = row.get(1)?;
    let kind: String = row.get(2)?;
    let base_url: String = row.get(3)?;
    let api_key_env: Option<String> = row.get(4)?;
    let models_json: String = row.get(5)?;
    let default_model: String = row.get(6)?;
    let enabled: i64 = row.get(7)?;
    let is_default: i64 = row.get(8)?;
    let created_at: i64 = row.get(9)?;
    let updated_at: i64 = row.get(10)?;
    let kind = ProviderKind::parse(&kind).ok_or_else(|| {
        rusqlite::Error::FromSqlConversionFailure(
            2,
            Type::Text,
            Box::new(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "unsupported provider kind",
            )),
        )
    })?;
    let models: Vec<String> = serde_json::from_str(&models_json).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(
            5,
            Type::Text,
            Box::new(std::io::Error::new(std::io::ErrorKind::InvalidData, error)),
        )
    })?;
    if models.is_empty() || default_model.trim().is_empty() || !models.contains(&default_model) {
        return Err(rusqlite::Error::FromSqlConversionFailure(
            6,
            Type::Text,
            Box::new(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "provider default model is not part of the model list",
            )),
        ));
    }
    Ok(ProviderRecord {
        id,
        name,
        kind,
        base_url,
        api_key_env,
        models,
        default_model,
        enabled: flag(enabled, 7)?,
        is_default: flag(is_default, 8)?,
        created_at,
        updated_at,
    })
}

fn flag(value: i64, column: usize) -> rusqlite::Result<bool> {
    match value {
        0 => Ok(false),
        1 => Ok(true),
        _ => Err(rusqlite::Error::FromSqlConversionFailure(
            column,
            Type::Integer,
            Box::new(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "boolean column must be 0 or 1",
            )),
        )),
    }
}
