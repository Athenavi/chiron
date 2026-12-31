//! 类型化运行时设置：白名单、版本化存储、校验、CAS 更新与生效视图。
//!
//! 存储复用 `settings` 表：每个设置是一个独立键
//! `chiron.runtime.v1.<key>`，值是同版本 envelope
//! `{"schemaVersion":1,"revision":N,"value":...}`。这样无需 schema 迁移即可获得
//! 每键递增 revision 与 CAS 语义；设置写入与 `audit_events` 追加在 store 层同一
//! IMMEDIATE 事务中完成。
//!
//! 生效语义：
//! - `local_bootstrap`、登录限流三项、`turn_timeout_secs`、`sse_heartbeat_secs` 与
//!   `context_policy` 热更新，后续请求/回合/SSE 连接按新值读取；
//! - `max_body_bytes`、`media_upload_body_max_bytes`、`request_timeout_secs`、
//!   `cors_origins` 需要重建 tower 层，标 `requiresRestart`；写入后 `effective` 仍是当前
//!   进程值，`stored` 是新值、`restartPending` 为真，下次启动按 `stored` 构建。
//! - 本次没有“改了就静默生效/不生效”的键；每个视图都显式给出 `effective`、`stored`、
//!   `default`、`source`、`requiresRestart`、`restartPending`、`revision`。

use std::collections::BTreeMap;
use std::time::Duration;

use chiron_engine::ContextPolicy;
use chiron_store::{
    AUDIT_ACTION_SETTING_UPDATED, AUDIT_TARGET_SETTING, NewAuditEvent, Setting, SettingCasOutcome,
    SqliteStore, StoreError,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::AppState;
use crate::auth::AuthUser;
use crate::config::{
    Config, MAX_BODY_BYTES_LIMIT, MEDIA_UPLOAD_BODY_MAX_BYTES_LIMIT, SSE_HEARTBEAT_MIN_INTERVAL,
    is_valid_origin,
};

/// 运行时设置 schema 版本。
pub const SETTINGS_SCHEMA_VERSION: u32 = 1;
/// 运行时设置在 `settings` 表中的键前缀。
pub const SETTINGS_DB_PREFIX: &str = "chiron.runtime.v1.";

/// `context_policy` 中字节 / 估算 token / 单条工具结果上限允许的最大值（1e9）。
///
/// 只用于拒绝明显错误或溢出的配置；真正的预算语义由引擎的 [`ContextPolicy`] 决定。
const CONTEXT_POLICY_MAX_LIMIT: u64 = 1_000_000_000;
/// `context_policy.keep_recent_turns` 允许的最大值。
const CONTEXT_POLICY_MAX_KEEP_RECENT_TURNS: u64 = 10_000;

/// 允许通过管理 API 写入的全部设置键。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum SettingKey {
    /// 是否允许回环来源免口令铸造本地 owner 会话。
    LocalBootstrap,
    /// 普通路由请求体上限（字节）。
    MaxBodyBytes,
    /// 媒体上传路由专用请求体上限（字节）。
    MediaUploadBodyMaxBytes,
    /// 普通有限响应超时（秒）。
    RequestTimeoutSecs,
    /// Agent 回合超时（秒）。
    TurnTimeoutSecs,
    /// SSE 心跳间隔（秒）。
    SseHeartbeatSecs,
    /// CORS 允许来源。
    CorsOrigins,
    /// 口令登录失败阈值（次/窗口）。
    LoginRateLimitMaxAttempts,
    /// 口令登录失败统计窗口（秒）。
    LoginRateLimitWindowSecs,
    /// 口令登录限流表最大键数。
    LoginRateLimitMaxKeys,
    /// 每个 Agent 回合的上下文预算策略（JSON 对象，见 [`ContextPolicy`]）。
    ContextPolicy,
}

impl SettingKey {
    /// 全部白名单键（视图与测试按此顺序）。
    pub const ALL: [SettingKey; 11] = [
        Self::LocalBootstrap,
        Self::MaxBodyBytes,
        Self::MediaUploadBodyMaxBytes,
        Self::RequestTimeoutSecs,
        Self::TurnTimeoutSecs,
        Self::SseHeartbeatSecs,
        Self::CorsOrigins,
        Self::LoginRateLimitMaxAttempts,
        Self::LoginRateLimitWindowSecs,
        Self::LoginRateLimitMaxKeys,
        Self::ContextPolicy,
    ];

    /// 稳定的配置键名（管理 API / 配置文件使用）。
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::LocalBootstrap => "local_bootstrap",
            Self::MaxBodyBytes => "max_body_bytes",
            Self::MediaUploadBodyMaxBytes => "media_upload_body_max_bytes",
            Self::RequestTimeoutSecs => "request_timeout_secs",
            Self::TurnTimeoutSecs => "turn_timeout_secs",
            Self::SseHeartbeatSecs => "sse_heartbeat_secs",
            Self::CorsOrigins => "cors_origins",
            Self::LoginRateLimitMaxAttempts => "login_rate_limit_max_attempts",
            Self::LoginRateLimitWindowSecs => "login_rate_limit_window_secs",
            Self::LoginRateLimitMaxKeys => "login_rate_limit_max_keys",
            Self::ContextPolicy => "context_policy",
        }
    }

    /// 解析白名单键名；未知键返回 `None`。
    pub fn parse(raw: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|key| key.as_str() == raw)
    }

    /// 修改该键是否需要重启网关进程（tower 层在启动时构建）。
    pub const fn requires_restart(self) -> bool {
        matches!(
            self,
            Self::MaxBodyBytes
                | Self::MediaUploadBodyMaxBytes
                | Self::RequestTimeoutSecs
                | Self::CorsOrigins
        )
    }

    /// 校验并规范化一个值，返回可写入 API/存储的 JSON 形态。
    pub fn normalize_value(self, value: &Value) -> Result<Value, SettingsError> {
        let normalized = validate_setting_value(self, value)?;
        Ok(normalized_to_json(self, normalized))
    }
}

/// 运行时设置值/校验错误（不包含原始秘密；这些键本身也都不应存秘密）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SettingsError {
    /// 键不在白名单。
    UnknownKey,
    /// 值类型或范围非法；字符串是安全的原因说明，不含完整原始值。
    InvalidValue(String),
}

impl std::fmt::Display for SettingsError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnknownKey => formatter.write_str("unknown runtime setting key"),
            Self::InvalidValue(reason) => {
                write!(formatter, "invalid runtime setting value: {reason}")
            }
        }
    }
}

impl std::error::Error for SettingsError {}

/// 加载已持久化运行时设置失败。
#[derive(Debug, thiserror::Error)]
pub enum RuntimeSettingsLoadError {
    /// 读取 `settings` 表失败。
    #[error("failed to read runtime settings: {0}")]
    Store(#[from] StoreError),
    /// 存储的 envelope 或值不合法。
    #[error("invalid stored runtime setting {key}: {reason}")]
    Invalid {
        /// 出问题的键或存储键。
        key: String,
        /// 安全原因说明。
        reason: String,
    },
}

/// 管理 API 更新失败分类。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RuntimeSettingUpdateError {
    /// 未知键。
    UnknownKey,
    /// 值非法。
    InvalidValue(String),
    /// revision 不匹配（或期望不存在但已存在）。
    Conflict {
        /// 当前 revision（不存在为 0）。
        current_revision: u64,
    },
    /// 当前状态没有设置持久化存储或存储失败。
    Unavailable,
}

impl std::fmt::Display for RuntimeSettingUpdateError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnknownKey => formatter.write_str("unknown setting key"),
            Self::InvalidValue(reason) => write!(formatter, "invalid setting value: {reason}"),
            Self::Conflict { current_revision } => {
                write!(
                    formatter,
                    "setting revision conflict (current revision {current_revision})"
                )
            }
            Self::Unavailable => formatter.write_str("setting store is unavailable"),
        }
    }
}

impl std::error::Error for RuntimeSettingUpdateError {}

/// 一组类型化设置值。
#[derive(Debug, Clone, PartialEq, Eq)]
struct SettingValues {
    local_bootstrap: bool,
    max_body_bytes: usize,
    media_upload_body_max_bytes: usize,
    request_timeout: Duration,
    turn_timeout: Duration,
    sse_heartbeat_interval: Duration,
    cors_origins: Vec<String>,
    login_rate_limit_max_attempts: u32,
    login_rate_limit_window: Duration,
    login_rate_limit_max_keys: usize,
    context_policy: ContextPolicy,
}

impl SettingValues {
    fn from_config(config: &Config) -> Self {
        Self {
            local_bootstrap: config.local_bootstrap,
            max_body_bytes: config.max_body_bytes,
            media_upload_body_max_bytes: config.media_upload_body_max_bytes,
            request_timeout: config.request_timeout,
            turn_timeout: config.turn_timeout,
            sse_heartbeat_interval: config.sse_heartbeat_interval,
            cors_origins: config.cors_origins.clone(),
            login_rate_limit_max_attempts: config.login_rate_limit_max_attempts,
            login_rate_limit_window: config.login_rate_limit_window,
            login_rate_limit_max_keys: config.login_rate_limit_max_keys,
            context_policy: config.context_policy.clone(),
        }
    }

    fn defaults() -> Self {
        Self::from_config(&Config::default())
    }

    fn value(&self, key: SettingKey) -> Value {
        match key {
            SettingKey::LocalBootstrap => json!(self.local_bootstrap),
            SettingKey::MaxBodyBytes => json!(self.max_body_bytes),
            SettingKey::MediaUploadBodyMaxBytes => json!(self.media_upload_body_max_bytes),
            SettingKey::RequestTimeoutSecs => json!(self.request_timeout.as_secs()),
            SettingKey::TurnTimeoutSecs => json!(self.turn_timeout.as_secs()),
            SettingKey::SseHeartbeatSecs => json!(self.sse_heartbeat_interval.as_secs()),
            SettingKey::CorsOrigins => json!(self.cors_origins),
            SettingKey::LoginRateLimitMaxAttempts => json!(self.login_rate_limit_max_attempts),
            SettingKey::LoginRateLimitWindowSecs => json!(self.login_rate_limit_window.as_secs()),
            SettingKey::LoginRateLimitMaxKeys => json!(self.login_rate_limit_max_keys),
            SettingKey::ContextPolicy => {
                serde_json::to_value(&self.context_policy).unwrap_or(Value::Null)
            }
        }
    }

    fn set_validated(&mut self, key: SettingKey, value: &Value) -> Result<(), SettingsError> {
        let normalized = validate_setting_value(key, value)?;
        match key {
            SettingKey::LocalBootstrap => {
                self.local_bootstrap = normalized
                    .bool
                    .ok_or_else(|| SettingsError::InvalidValue("expected a boolean".to_owned()))?
            }
            SettingKey::MaxBodyBytes => self.max_body_bytes = normalized.usize,
            SettingKey::MediaUploadBodyMaxBytes => {
                self.media_upload_body_max_bytes = normalized.usize;
            }
            SettingKey::RequestTimeoutSecs => {
                self.request_timeout = Duration::from_secs(normalized.u64);
            }
            SettingKey::TurnTimeoutSecs => {
                self.turn_timeout = Duration::from_secs(normalized.u64);
            }
            SettingKey::SseHeartbeatSecs => {
                self.sse_heartbeat_interval = Duration::from_secs(normalized.u64);
            }
            SettingKey::CorsOrigins => self.cors_origins = normalized.origins,
            SettingKey::LoginRateLimitMaxAttempts => {
                self.login_rate_limit_max_attempts = normalized.u32;
            }
            SettingKey::LoginRateLimitWindowSecs => {
                self.login_rate_limit_window = Duration::from_secs(normalized.u64);
            }
            SettingKey::LoginRateLimitMaxKeys => {
                self.login_rate_limit_max_keys = normalized.usize;
            }
            SettingKey::ContextPolicy => {
                self.context_policy = normalized.context_policy.ok_or_else(|| {
                    SettingsError::InvalidValue("expected a context policy object".to_owned())
                })?;
            }
        }
        Ok(())
    }

    fn apply_to_config(&self, config: &mut Config) {
        config.local_bootstrap = self.local_bootstrap;
        config.max_body_bytes = self.max_body_bytes;
        config.media_upload_body_max_bytes = self.media_upload_body_max_bytes;
        config.request_timeout = self.request_timeout;
        config.turn_timeout = self.turn_timeout;
        config.sse_heartbeat_interval = self.sse_heartbeat_interval;
        config.cors_origins = self.cors_origins.clone();
        config.login_rate_limit_max_attempts = self.login_rate_limit_max_attempts;
        config.login_rate_limit_window = self.login_rate_limit_window;
        config.login_rate_limit_max_keys = self.login_rate_limit_max_keys;
        config.context_policy = self.context_policy.clone();
    }
}

/// 校验并规范化一个设置值。
fn validate_setting_value(key: SettingKey, value: &Value) -> Result<Normalized, SettingsError> {
    match key {
        SettingKey::LocalBootstrap => match value.as_bool() {
            Some(value) => Ok(Normalized::bool(value)),
            None => Err(SettingsError::InvalidValue("expected a boolean".to_owned())),
        },
        SettingKey::MaxBodyBytes => {
            let number = unsigned_int(value, "expected an integer body size")?;
            if !(1024..=MAX_BODY_BYTES_LIMIT as u64).contains(&number) {
                return Err(SettingsError::InvalidValue(
                    "must be between 1024 and 16777216 bytes".to_owned(),
                ));
            }
            normalize_usize(number, "body size out of range")
        }
        SettingKey::MediaUploadBodyMaxBytes => {
            let number = unsigned_int(value, "expected an integer body size")?;
            if !(1024..=MEDIA_UPLOAD_BODY_MAX_BYTES_LIMIT as u64).contains(&number) {
                return Err(SettingsError::InvalidValue(format!(
                    "must be between 1024 and {MEDIA_UPLOAD_BODY_MAX_BYTES_LIMIT} bytes"
                )));
            }
            normalize_usize(number, "media body size out of range")
        }
        SettingKey::RequestTimeoutSecs => {
            let number = bounded_secs(value, 24 * 60 * 60, "timeout")?;
            Ok(Normalized::u64(number))
        }
        SettingKey::TurnTimeoutSecs => {
            let number = bounded_secs(value, 24 * 60 * 60, "turn timeout")?;
            Ok(Normalized::u64(number))
        }
        SettingKey::SseHeartbeatSecs => {
            let number = bounded_secs(value, 60 * 60, "heartbeat interval")?;
            Ok(Normalized::u64(number))
        }
        SettingKey::CorsOrigins => validate_origins(value),
        SettingKey::LoginRateLimitMaxAttempts => {
            let number = unsigned_int(value, "expected an integer attempt threshold")?;
            if !(1..=1000).contains(&number) {
                return Err(SettingsError::InvalidValue(
                    "must be between 1 and 1000".to_owned(),
                ));
            }
            Ok(Normalized::u32(u32::try_from(number).map_err(|_| {
                SettingsError::InvalidValue("value out of range".to_owned())
            })?))
        }
        SettingKey::LoginRateLimitWindowSecs => {
            let number = bounded_secs(value, 24 * 60 * 60, "login rate limit window")?;
            Ok(Normalized::u64(number))
        }
        SettingKey::LoginRateLimitMaxKeys => {
            let number = unsigned_int(value, "expected an integer key capacity")?;
            if !(1..=1_000_000).contains(&number) {
                return Err(SettingsError::InvalidValue(
                    "must be between 1 and 1000000".to_owned(),
                ));
            }
            normalize_usize(number, "key capacity out of range")
        }
        SettingKey::ContextPolicy => validate_context_policy(value),
    }
}

fn normalized_to_json(key: SettingKey, normalized: Normalized) -> Value {
    match key {
        SettingKey::LocalBootstrap => json!(normalized.bool),
        SettingKey::MaxBodyBytes
        | SettingKey::MediaUploadBodyMaxBytes
        | SettingKey::LoginRateLimitMaxKeys => json!(normalized.usize),
        SettingKey::LoginRateLimitMaxAttempts => json!(normalized.u32),
        SettingKey::CorsOrigins => json!(normalized.origins),
        SettingKey::RequestTimeoutSecs
        | SettingKey::TurnTimeoutSecs
        | SettingKey::SseHeartbeatSecs
        | SettingKey::LoginRateLimitWindowSecs => json!(normalized.u64),
        SettingKey::ContextPolicy => normalized
            .context_policy
            .as_ref()
            .and_then(|policy| serde_json::to_value(policy).ok())
            .unwrap_or(Value::Null),
    }
}

/// 把一个白名单设置值应用到启动配置（供 CLI JSON 配置文件复用同一套校验）。
pub fn apply_setting_to_config(
    config: &mut Config,
    raw_key: &str,
    value: &Value,
) -> Result<(), SettingsError> {
    let key = SettingKey::parse(raw_key).ok_or(SettingsError::UnknownKey)?;
    let normalized = key.normalize_value(value)?;
    let mut values = SettingValues::from_config(config);
    values.set_validated(key, &normalized)?;
    values.apply_to_config(config);
    Ok(())
}

struct Normalized {
    bool: Option<bool>,
    usize: usize,
    u32: u32,
    u64: u64,
    origins: Vec<String>,
    context_policy: Option<ContextPolicy>,
}

impl Normalized {
    fn bool(value: bool) -> Self {
        Self {
            bool: Some(value),
            usize: 0,
            u32: 0,
            u64: 0,
            origins: Vec::new(),
            context_policy: None,
        }
    }

    fn usize(value: usize) -> Self {
        Self {
            bool: None,
            usize: value,
            u32: 0,
            u64: 0,
            origins: Vec::new(),
            context_policy: None,
        }
    }

    fn u32(value: u32) -> Self {
        Self {
            bool: None,
            usize: 0,
            u32: value,
            u64: 0,
            origins: Vec::new(),
            context_policy: None,
        }
    }

    fn u64(value: u64) -> Self {
        Self {
            bool: None,
            usize: 0,
            u32: 0,
            u64: value,
            origins: Vec::new(),
            context_policy: None,
        }
    }

    fn origins(value: Vec<String>) -> Self {
        Self {
            bool: None,
            usize: 0,
            u32: 0,
            u64: 0,
            origins: value,
            context_policy: None,
        }
    }

    fn context_policy(value: ContextPolicy) -> Self {
        Self {
            bool: None,
            usize: 0,
            u32: 0,
            u64: 0,
            origins: Vec::new(),
            context_policy: Some(value),
        }
    }
}

fn unsigned_int(value: &Value, message: &str) -> Result<u64, SettingsError> {
    value
        .as_u64()
        .ok_or_else(|| SettingsError::InvalidValue(message.to_owned()))
}

fn bounded_secs(value: &Value, max: u64, label: &str) -> Result<u64, SettingsError> {
    let number = unsigned_int(value, "expected an integer number of seconds")?;
    if number == 0 {
        return Err(SettingsError::InvalidValue(format!(
            "{label} must be greater than zero"
        )));
    }
    if number > max {
        return Err(SettingsError::InvalidValue(format!(
            "{label} must be at most {max} seconds"
        )));
    }
    Ok(number)
}

fn normalize_usize(value: u64, message: &str) -> Result<Normalized, SettingsError> {
    usize::try_from(value)
        .map(Normalized::usize)
        .map_err(|_| SettingsError::InvalidValue(message.to_owned()))
}

fn validate_origins(value: &Value) -> Result<Normalized, SettingsError> {
    let Some(values) = value.as_array() else {
        return Err(SettingsError::InvalidValue(
            "expected an array of http(s) origins".to_owned(),
        ));
    };
    if values.len() > 64 {
        return Err(SettingsError::InvalidValue(
            "at most 64 origins are allowed".to_owned(),
        ));
    }
    let mut origins = Vec::with_capacity(values.len());
    for item in values {
        let Some(raw) = item.as_str() else {
            return Err(SettingsError::InvalidValue(
                "every origin must be a string".to_owned(),
            ));
        };
        let origin = raw.trim();
        if origin.is_empty() || origin.len() > 2048 || !is_valid_origin(origin) {
            return Err(SettingsError::InvalidValue(
                "each origin must be http(s)://host[:port] without path, whitespace, or a query"
                    .to_owned(),
            ));
        }
        if !origins.iter().any(|existing: &String| existing == origin) {
            origins.push(origin.to_owned());
        }
    }
    Ok(Normalized::origins(origins))
}

/// 校验并规范化一个上下文预算策略 JSON 对象。
///
/// 只接受引擎 [`ContextPolicy`] 的六个字段；省略的字段取引擎默认值（全部不限额、摘要
/// 占位开启、超预算失败）。`null` 表示不限额；数值限额必须为正且在安全上界内，未知字段
/// 一律拒绝（避免拼错字段名被静默忽略而误以为已生效）。
fn validate_context_policy(value: &Value) -> Result<Normalized, SettingsError> {
    let Some(object) = value.as_object() else {
        return Err(SettingsError::InvalidValue(
            "context_policy must be a JSON object".to_owned(),
        ));
    };
    for key in object.keys() {
        if !matches!(
            key.as_str(),
            "max_total_bytes"
                | "max_estimated_tokens"
                | "max_tool_result_bytes"
                | "keep_recent_turns"
                | "summary_placeholder"
                | "overflow_behavior"
        ) {
            return Err(SettingsError::InvalidValue(
                "context_policy contains an unknown field".to_owned(),
            ));
        }
    }
    let policy: ContextPolicy = serde_json::from_value(value.clone()).map_err(|_| {
        SettingsError::InvalidValue(
            "context_policy fields must have the documented JSON types".to_owned(),
        )
    })?;
    if let Some(total) = policy.max_total_bytes
        && (total == 0 || total as u64 > CONTEXT_POLICY_MAX_LIMIT)
    {
        return Err(SettingsError::InvalidValue(format!(
            "max_total_bytes must be between 1 and {CONTEXT_POLICY_MAX_LIMIT}"
        )));
    }
    if let Some(tokens) = policy.max_estimated_tokens
        && (tokens == 0 || tokens > CONTEXT_POLICY_MAX_LIMIT)
    {
        return Err(SettingsError::InvalidValue(format!(
            "max_estimated_tokens must be between 1 and {CONTEXT_POLICY_MAX_LIMIT}"
        )));
    }
    if let Some(tool_bytes) = policy.max_tool_result_bytes
        && (tool_bytes == 0 || tool_bytes as u64 > CONTEXT_POLICY_MAX_LIMIT)
    {
        return Err(SettingsError::InvalidValue(format!(
            "max_tool_result_bytes must be between 1 and {CONTEXT_POLICY_MAX_LIMIT}"
        )));
    }
    if let Some(turns) = policy.keep_recent_turns
        && (turns == 0 || turns as u64 > CONTEXT_POLICY_MAX_KEEP_RECENT_TURNS)
    {
        return Err(SettingsError::InvalidValue(format!(
            "keep_recent_turns must be between 1 and {CONTEXT_POLICY_MAX_KEEP_RECENT_TURNS}"
        )));
    }
    Ok(Normalized::context_policy(policy))
}

#[derive(Debug, Clone, Copy)]
struct StoredMeta {
    revision: u64,
    updated_at: i64,
}

/// 带生效/待重启分离的类型化运行时设置快照。
#[derive(Debug, Clone)]
pub struct RuntimeSettings {
    effective: SettingValues,
    configured: SettingValues,
    stored: BTreeMap<SettingKey, StoredMeta>,
}

impl RuntimeSettings {
    /// 只用启动配置构造（无数据库覆盖）。
    pub fn from_config(config: &Config) -> Self {
        let values = SettingValues::from_config(config);
        Self {
            effective: values.clone(),
            configured: values,
            stored: BTreeMap::new(),
        }
    }

    /// 读取数据库中已持久化的运行时设置，校验 envelope/值并合并到启动配置之上。
    ///
    /// 任何未知前缀键、schema 版本不符、revision 为 0 或值非法都会返回错误；调用方
    /// （CLI）应使启动失败，避免带着损坏的配置运行。
    pub fn load_from_store(
        store: &SqliteStore,
        base: &Config,
    ) -> Result<Self, RuntimeSettingsLoadError> {
        let mut settings = Self::from_config(base);
        for setting in store.list_settings()? {
            let Some(raw_key) = setting.key.strip_prefix(SETTINGS_DB_PREFIX) else {
                continue;
            };
            let key =
                SettingKey::parse(raw_key).ok_or_else(|| RuntimeSettingsLoadError::Invalid {
                    key: setting.key.clone(),
                    reason: "unknown runtime setting key".to_owned(),
                })?;
            let envelope: StoredEnvelope =
                serde_json::from_value(setting.value.clone()).map_err(|_| {
                    RuntimeSettingsLoadError::Invalid {
                        key: setting.key.clone(),
                        reason: "stored envelope is invalid".to_owned(),
                    }
                })?;
            if envelope.schema_version != SETTINGS_SCHEMA_VERSION {
                return Err(RuntimeSettingsLoadError::Invalid {
                    key: setting.key.clone(),
                    reason: "unsupported schema version".to_owned(),
                });
            }
            if envelope.revision == 0 {
                return Err(RuntimeSettingsLoadError::Invalid {
                    key: setting.key.clone(),
                    reason: "revision must be positive".to_owned(),
                });
            }
            settings
                .configured
                .set_validated(key, &envelope.value)
                .map_err(|error| RuntimeSettingsLoadError::Invalid {
                    key: setting.key.clone(),
                    reason: error.to_string(),
                })?;
            settings.stored.insert(
                key,
                StoredMeta {
                    revision: envelope.revision,
                    updated_at: setting.updated_at,
                },
            );
        }
        // 启动时把全部已持久化值（含需要重启的键）作为本进程生效值；Config 的
        // tower 层字段随后由 effective_config 同步给启动装配。
        settings.effective = settings.configured.clone();
        Ok(settings)
    }

    /// 把当前生效值写回 Config（用于构造 AppState 的启动快照）。
    pub fn effective_config(&self, base: &Config) -> Config {
        let mut config = base.clone();
        self.effective.apply_to_config(&mut config);
        config
    }

    /// 是否允许本机免口令铸造本地 owner（热更新）。
    pub fn local_bootstrap(&self) -> bool {
        self.effective.local_bootstrap
    }

    /// 当前生效的普通请求体上限（启动后不随重启项更新）。
    pub fn max_body_bytes(&self) -> usize {
        self.effective.max_body_bytes
    }

    /// 当前生效的媒体上传请求体上限。
    pub fn media_upload_body_max_bytes(&self) -> usize {
        self.effective.media_upload_body_max_bytes
    }

    /// 当前生效的普通有限响应超时。
    pub fn request_timeout(&self) -> Duration {
        self.effective.request_timeout
    }

    /// 当前生效的 Agent 回合超时（热更新）。
    pub fn turn_timeout(&self) -> Duration {
        self.effective.turn_timeout
    }

    /// 当前生效的上下文预算策略（热更新，默认不限额）。
    ///
    /// 每个新回合在启动运行时读取一次；之后的管理端更新不影响已经开始的回合。
    pub fn context_policy(&self) -> &ContextPolicy {
        &self.effective.context_policy
    }

    /// 当前生效的 SSE 心跳间隔，带下限（热更新）。
    pub fn sse_heartbeat_interval(&self) -> Duration {
        self.effective
            .sse_heartbeat_interval
            .max(SSE_HEARTBEAT_MIN_INTERVAL)
    }

    /// 当前生效的登录失败阈值。
    pub fn login_rate_limit_max_attempts(&self) -> u32 {
        self.effective.login_rate_limit_max_attempts
    }

    /// 当前生效的登录失败窗口。
    pub fn login_rate_limit_window(&self) -> Duration {
        self.effective.login_rate_limit_window
    }

    /// 当前生效的登录限流表最大键数。
    pub fn login_rate_limit_max_keys(&self) -> usize {
        self.effective.login_rate_limit_max_keys
    }

    /// 某键当前已持久化的 revision（不存在为 0）。
    pub fn revision(&self, key: SettingKey) -> u64 {
        self.stored.get(&key).map_or(0, |meta| meta.revision)
    }

    fn view(&self, key: SettingKey) -> RuntimeSettingView {
        let default = SettingValues::defaults().value(key);
        let stored = self.configured.value(key);
        let effective = self.effective.value(key);
        let restart_pending = key.requires_restart() && stored != effective;
        let meta = self.stored.get(&key);
        let source = if meta.is_some() {
            "database"
        } else if stored != default {
            "config"
        } else {
            "default"
        };
        RuntimeSettingView {
            key: key.as_str(),
            effective,
            stored: stored.clone(),
            default,
            source,
            requires_restart: key.requires_restart(),
            restart_pending,
            revision: meta.map_or(0, |meta| meta.revision),
            updated_at: meta.map(|meta| meta.updated_at),
        }
    }

    /// 管理 API 的完整视图。
    pub fn view_all(&self) -> RuntimeSettingsView {
        RuntimeSettingsView {
            schema_version: SETTINGS_SCHEMA_VERSION,
            settings: SettingKey::ALL
                .into_iter()
                .map(|key| self.view(key))
                .collect(),
        }
    }

    fn apply_update(&mut self, key: SettingKey, value: Value, revision: u64, updated_at: i64) {
        if let Err(error) = self.configured.set_validated(key, &value) {
            // 调用前已校验；这里保持防御性，不更新任何生效值。
            tracing::error!(%error, key = key.as_str(), "validated runtime setting could not be applied");
            return;
        }
        if !key.requires_restart()
            && let Err(error) = self.effective.set_validated(key, &value)
        {
            tracing::error!(%error, key = key.as_str(), "hot runtime setting could not be applied");
        }
        self.stored.insert(
            key,
            StoredMeta {
                revision,
                updated_at,
            },
        );
    }
}

/// 数据库中一个设置键的 envelope。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct StoredEnvelope {
    schema_version: u32,
    revision: u64,
    value: Value,
}

/// 管理 API 的单个设置视图。
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RuntimeSettingView {
    /// 设置键。
    pub key: &'static str,
    /// 当前进程实际生效值。
    pub effective: Value,
    /// 已持久化/启动配置中的值（下次启动或热更新后的值）。
    pub stored: Value,
    /// 编译期默认值。
    pub default: Value,
    /// `default` / `config` / `database`。
    pub source: &'static str,
    /// 修改是否至少需要重启进程。
    pub requires_restart: bool,
    /// `requiresRestart` 键是否已有尚未生效的新值。
    pub restart_pending: bool,
    /// 已持久化 revision（不存在为 0）。
    pub revision: u64,
    /// 最近写入时间（Unix 毫秒）；不存在为 null。
    pub updated_at: Option<i64>,
}

/// 管理 API 的完整设置视图。
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RuntimeSettingsView {
    /// schema 版本。
    pub schema_version: u32,
    /// 白名单键的当前视图。
    pub settings: Vec<RuntimeSettingView>,
}

/// 以 CAS 语义更新一个运行时设置，并与审计事件在同一事务提交。
///
/// `expected_revision` 为 0 表示期望该键尚未持久化；否则必须与当前数据库 revision 一致。
/// 成功时热键立即更新内存生效值，重启项只更新待生效值并让前端看到 `restartPending`。
pub fn update_runtime_setting(
    state: &AppState,
    user: &AuthUser,
    raw_key: &str,
    value: Value,
    expected_revision: u64,
) -> Result<RuntimeSettingView, RuntimeSettingUpdateError> {
    let key = SettingKey::parse(raw_key).ok_or(RuntimeSettingUpdateError::UnknownKey)?;
    let normalized_value = key.normalize_value(&value).map_err(|error| match error {
        SettingsError::UnknownKey => RuntimeSettingUpdateError::UnknownKey,
        SettingsError::InvalidValue(reason) => RuntimeSettingUpdateError::InvalidValue(reason),
    })?;
    let Some(store) = state.settings_store() else {
        return Err(RuntimeSettingUpdateError::Unavailable);
    };
    let settings = state.runtime_settings();
    let mut guard = settings
        .write()
        .map_err(|_| RuntimeSettingUpdateError::Unavailable)?;
    let current_revision = guard.revision(key);
    if current_revision != expected_revision {
        return Err(RuntimeSettingUpdateError::Conflict { current_revision });
    }
    let new_revision = expected_revision
        .checked_add(1)
        .ok_or(RuntimeSettingUpdateError::Unavailable)?;
    if new_revision == 0 {
        return Err(RuntimeSettingUpdateError::Unavailable);
    }
    let db_key = format!("{SETTINGS_DB_PREFIX}{}", key.as_str());
    let current_setting: Option<Setting> = store.get_setting(&db_key).map_err(|error| {
        tracing::error!(%error, key = key.as_str(), "failed to read runtime setting for CAS");
        RuntimeSettingUpdateError::Unavailable
    })?;
    let db_revision = match &current_setting {
        Some(setting) => match serde_json::from_value::<StoredEnvelope>(setting.value.clone()) {
            Ok(envelope) => envelope.revision,
            Err(_) => {
                tracing::error!(
                    key = key.as_str(),
                    "stored runtime setting envelope is invalid"
                );
                return Err(RuntimeSettingUpdateError::Unavailable);
            }
        },
        None => 0,
    };
    if db_revision != expected_revision {
        return Err(RuntimeSettingUpdateError::Conflict {
            current_revision: db_revision,
        });
    }
    let envelope = json!({
        "schemaVersion": SETTINGS_SCHEMA_VERSION,
        "revision": new_revision,
        "value": normalized_value,
    });
    let details = json!({
        "key": key.as_str(),
        "revision": new_revision,
        "requiresRestart": key.requires_restart(),
        "previous": guard.configured.value(key),
        "value": normalized_value,
    });
    let audit = NewAuditEvent::new(
        user.tenant_id,
        user.id.clone(),
        AUDIT_ACTION_SETTING_UPDATED,
        AUDIT_TARGET_SETTING,
        key.as_str(),
        details,
    );
    let outcome = store
        .compare_and_swap_setting_with_audit(
            &db_key,
            current_setting.as_ref().map(|setting| &setting.value),
            envelope,
            audit,
        )
        .map_err(|error| {
            tracing::error!(%error, key = key.as_str(), "failed to persist runtime setting");
            RuntimeSettingUpdateError::Unavailable
        })?;
    match outcome {
        SettingCasOutcome::Applied { setting, .. } => {
            guard.apply_update(key, normalized_value, new_revision, setting.updated_at);
            Ok(guard.view(key))
        }
        SettingCasOutcome::Conflict { current } => {
            let current_revision = current
                .as_ref()
                .and_then(|setting| {
                    serde_json::from_value::<StoredEnvelope>(setting.value.clone())
                        .ok()
                        .map(|envelope| envelope.revision)
                })
                .unwrap_or(current_revision);
            Err(RuntimeSettingUpdateError::Conflict { current_revision })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(raw: &str) -> SettingKey {
        SettingKey::parse(raw).expect("whitelisted key")
    }

    #[test]
    fn view_reports_defaults_and_config_sources() {
        let config = Config {
            request_timeout: Duration::from_secs(45),
            ..Config::default()
        };
        let settings = RuntimeSettings::from_config(&config);
        let view = settings.view_all();
        assert_eq!(view.schema_version, SETTINGS_SCHEMA_VERSION);
        assert_eq!(view.settings.len(), SettingKey::ALL.len());
        let timeout = view
            .settings
            .iter()
            .find(|item| item.key == "request_timeout_secs")
            .expect("timeout view");
        assert_eq!(timeout.effective, json!(45));
        assert_eq!(timeout.stored, json!(45));
        assert_eq!(timeout.default, json!(15));
        assert_eq!(timeout.source, "config");
        assert!(timeout.requires_restart);
        assert!(!timeout.restart_pending);
        let local = view
            .settings
            .iter()
            .find(|item| item.key == "local_bootstrap")
            .expect("local bootstrap view");
        assert_eq!(local.source, "default");
        assert!(!local.requires_restart);
    }

    #[test]
    fn validation_rejects_types_unknown_keys_and_out_of_range_values() {
        assert_eq!(SettingKey::parse("nope"), None);
        assert!(matches!(
            validate_setting_value(key("local_bootstrap"), &json!("true")),
            Err(SettingsError::InvalidValue(_))
        ));
        for raw in [
            json!(0u64),
            json!(1023u64),
            json!(16 * 1024 * 1024 + 1),
            json!(-1),
            json!(1.5),
            json!("64"),
        ] {
            assert!(
                matches!(
                    validate_setting_value(key("max_body_bytes"), &raw),
                    Err(SettingsError::InvalidValue(_))
                ),
                "raw={raw}"
            );
        }
        assert!(validate_setting_value(key("max_body_bytes"), &json!(1024)).is_ok());
        assert!(validate_setting_value(key("turn_timeout_secs"), &json!(1)).is_ok());
        assert!(validate_setting_value(key("turn_timeout_secs"), &json!(0)).is_err());
        assert!(validate_setting_value(key("login_rate_limit_max_attempts"), &json!(0)).is_err());
        assert!(validate_setting_value(key("login_rate_limit_max_keys"), &json!(0)).is_err());
        assert!(validate_setting_value(key("media_upload_body_max_bytes"), &json!(1024)).is_ok());
        assert!(
            validate_setting_value(
                key("media_upload_body_max_bytes"),
                &json!(MEDIA_UPLOAD_BODY_MAX_BYTES_LIMIT + 1)
            )
            .is_err()
        );
        assert!(
            validate_setting_value(
                key("cors_origins"),
                &json!(["https://example.test", "https://example.test/"])
            )
            .is_err()
        );
        let origins = validate_setting_value(
            key("cors_origins"),
            &json!([
                "https://a.example",
                " https://a.example ",
                "http://b.example:8080"
            ]),
        )
        .expect("valid origins");
        assert_eq!(
            origins.origins,
            vec!["https://a.example", "http://b.example:8080"]
        );
    }

    #[test]
    fn restart_keys_keep_effective_value_and_report_pending_until_reload() {
        let mut settings = RuntimeSettings::from_config(&Config::default());
        let new_value = json!(131072);
        settings.apply_update(SettingKey::MaxBodyBytes, new_value.clone(), 1, 123);
        let view = settings.view_all();
        let body = view
            .settings
            .iter()
            .find(|item| item.key == "max_body_bytes")
            .expect("body view");
        assert_eq!(body.effective, json!(64 * 1024));
        assert_eq!(body.stored, new_value);
        assert_eq!(body.source, "database");
        assert_eq!(body.revision, 1);
        assert!(body.requires_restart);
        assert!(body.restart_pending);

        settings.apply_update(SettingKey::TurnTimeoutSecs, json!(600), 1, 124);
        let view = settings.view_all();
        let turn = view
            .settings
            .iter()
            .find(|item| item.key == "turn_timeout_secs")
            .expect("turn view");
        assert_eq!(turn.effective, json!(600));
        assert!(!turn.restart_pending);
        assert_eq!(settings.turn_timeout(), Duration::from_secs(600));
    }

    #[test]
    fn context_policy_defaults_to_unlimited_and_validates_the_documented_shape() {
        let key = SettingKey::ContextPolicy;
        assert_eq!(key.as_str(), "context_policy");
        assert!(SettingKey::parse("context_policy").is_some());
        assert!(!key.requires_restart());

        let default_json = key
            .normalize_value(&json!({}))
            .expect("an empty object keeps the unlimited defaults");
        assert_eq!(
            default_json,
            json!({
                "max_total_bytes": null,
                "max_estimated_tokens": null,
                "max_tool_result_bytes": null,
                "keep_recent_turns": null,
                "summary_placeholder": true,
                "overflow_behavior": "fail",
            })
        );
        let configured = key
            .normalize_value(&json!({
                "max_total_bytes": 4096,
                "max_estimated_tokens": 1024,
                "max_tool_result_bytes": 512,
                "keep_recent_turns": 2,
                "summary_placeholder": false,
                "overflow_behavior": "send"
            }))
            .expect("documented fields are accepted");
        assert_eq!(configured["max_total_bytes"], json!(4096));
        assert_eq!(configured["keep_recent_turns"], json!(2));
        assert_eq!(configured["summary_placeholder"], json!(false));
        assert_eq!(configured["overflow_behavior"], json!("send"));

        for invalid in [
            json!("unlimited"),
            json!([]),
            json!({"max_total_bytes": "4096"}),
            json!({"max_total_bytes": -1}),
            json!({"max_total_bytes": 0}),
            json!({"max_total_bytes": 1.5}),
            json!({"max_estimated_tokens": 0}),
            json!({"max_tool_result_bytes": 0}),
            json!({"keep_recent_turns": 0}),
            json!({"keep_recent_turns": CONTEXT_POLICY_MAX_KEEP_RECENT_TURNS + 1}),
            json!({"max_total_bytes": CONTEXT_POLICY_MAX_LIMIT + 1}),
            json!({"summary_placeholder": "false"}),
            json!({"overflow_behavior": "drop"}),
            json!({"unknown_field": 1}),
        ] {
            assert!(
                key.normalize_value(&invalid).is_err(),
                "invalid context policy must be rejected: {invalid}"
            );
        }

        let mut settings = RuntimeSettings::from_config(&Config::default());
        let update = key
            .normalize_value(&json!({"keep_recent_turns": 1, "max_total_bytes": 2048}))
            .expect("valid update");
        settings.apply_update(SettingKey::ContextPolicy, update, 1, 123);
        // Hot key: effective reflects the update immediately and the view reports no restart.
        let policy = settings.context_policy();
        assert_eq!(policy.keep_recent_turns, Some(1));
        assert_eq!(policy.max_total_bytes, Some(2048));
        let view = settings
            .view_all()
            .settings
            .into_iter()
            .find(|item| item.key == "context_policy")
            .expect("context policy view");
        assert_eq!(view.effective["keep_recent_turns"], json!(1));
        assert!(!view.requires_restart);
        assert!(!view.restart_pending);
        assert_eq!(view.source, "database");
    }
}
