//! 本地 CUA ConsentGate：once / session / permanent 授权、拒绝规则与撤销。
//!
//! 状态机（每次能力调用都重新走一遍，服务端/调用方不能绕过）：
//!
//! 1. 工具必须在当前 [`CuaPolicy`] 的 allowlist 内且不在 denylist 内；
//! 2. 命中会话拒绝规则 → `cua.consent_denied`（不再询问）；
//! 3. 命中仍然有效的授权 → 放行：
//!    - `once`：绑定 `(调用 id, 能力名, 规范化参数 SHA-256, 完整绑定范围)`，使用即消耗；
//!    - `session`：绑定 `(server, tenant, user, device, session, project, 能力)`，不跨重启、
//!      会话结束调用 [`ConsentGate::clear_session`] 清除；
//!    - `permanent`：绑定 `(server, tenant, user, device, project, 能力)`，忽略 `session_id`，
//!      只通过注入的 [`ConsentStore`] 持久化（默认 [`MemoryConsentStore`]；桌面可用 DPAPI/文件
//!      实现同一接口），重启后用同一个 store 重建 gate 即恢复；
//! 4. 未命中 → `cua.consent_required`；[`ConsentGate::authorize_with_prompt`] 此时才向前景 UI
//!    [`ConsentPrompt`] 要决定，超时/取消都按拒绝处理，用户选择 `Allow(scope)` 后创建授权并
//!    重新校验；
//! 5. 策略收紧只影响之后的调用：已存在的记录保留（便于审计），但超出新 allowlist/scope 的
//!    授权会失效/暂停；`permanent` 需要策略显式允许；高风险工具只能 `once`；**服务端或
//!    调用参数不能创建、提升或修改任何授权**。
//!
//! 授权记录与审计事件只含绑定范围、能力名、调用 id、参数哈希/长度，不含原始参数或密钥。
//! [`ConsentPromptRequest`] 额外携带一个**本地、已脱敏**的 [`super::preview::ConsentPreview`]
//! 供前景 UI 展示实际动作；它不进入授权记录/审计/服务器，也不会被写入日志。

use std::collections::BTreeSet;
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use serde::{Deserialize, Serialize};
use thiserror::Error;

use super::audit::{AuditEvent, AuditSink};
use super::driver;
use super::preview::ConsentPreview;
use super::{CuaError, CuaErrorCode, display_name, duration_millis, now_ms};

/// 审批未来。
pub type ConsentFuture<'a> = Pin<Box<dyn Future<Output = ConsentDecision> + Send + 'a>>;

/// 授权范围。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConsentScope {
    /// 单次调用：绑定调用 id、能力名与参数哈希，使用即消耗（双保险：即使审批后调用失败也消耗）。
    Once,
    /// 会话级：绑定当前 server/tenant/user/device/session/project/能力，不跨重启。
    Session,
    /// 永久：绑定 server/tenant/user/device/project/能力（忽略 session），经 store 持久化。
    Permanent,
}

impl ConsentScope {
    /// 由宽到窄的全部取值（for UI 排序）。
    pub const ALL: [ConsentScope; 3] = [Self::Once, Self::Session, Self::Permanent];

    /// 稳定字符串。
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Once => "once",
            Self::Session => "session",
            Self::Permanent => "permanent",
        }
    }
}

impl fmt::Display for ConsentScope {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// 授权/调用绑定范围。`capability` 是 `cua-driver_<localName>` 形式的能力名。
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ConsentSubject {
    /// 服务器 base URL；本地模式用 `local://chiron`。
    pub server: String,
    /// 租户 id（本地模式为 `local`）。
    pub tenant: String,
    /// 用户 id（本地模式为 `local`）。
    pub user: String,
    /// 设备 id。
    pub device_id: String,
    /// 会话 id（`permanent` 匹配时忽略）。
    pub session_id: String,
    /// 项目 id。
    pub project_id: String,
    /// 能力名。
    pub capability: String,
}

impl ConsentSubject {
    /// 两个范围是否绑定到同一目标。`include_session=false` 用于 `permanent`（跨重启/会话）。
    pub fn matches_binding(&self, other: &Self, include_session: bool) -> bool {
        self.server == other.server
            && self.tenant == other.tenant
            && self.user == other.user
            && self.device_id == other.device_id
            && self.project_id == other.project_id
            && self.capability == other.capability
            && (!include_session || self.session_id == other.session_id)
    }
}

fn validate_subject(subject: &ConsentSubject) -> Result<(), CuaError> {
    for (field, value) in [
        ("server", subject.server.as_str()),
        ("tenant", subject.tenant.as_str()),
        ("user", subject.user.as_str()),
        ("device_id", subject.device_id.as_str()),
        ("session_id", subject.session_id.as_str()),
        ("project_id", subject.project_id.as_str()),
        ("capability", subject.capability.as_str()),
    ] {
        if value.trim().is_empty() || value.chars().count() > 1024 {
            return Err(CuaError::invalid_arguments(format!(
                "consent binding field `{field}` must be non-empty and at most 1024 characters"
            )));
        }
    }
    Ok(())
}

/// 持久化/内存中的授权记录。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GrantRecord {
    /// 记录 id（撤销/审计用）。
    pub id: String,
    /// 授权范围。
    pub scope: ConsentScope,
    /// 绑定范围。
    pub subject: ConsentSubject,
    /// 创建时间（Unix 毫秒）。
    pub created_at_ms: u64,
    /// 过期时间（Unix 毫秒）；`permanent` 为 `None`。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at_ms: Option<u64>,
    /// `once` 绑定的调用 id。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub call_id: Option<String>,
    /// `once` 绑定的规范化参数哈希。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub arguments_hash: Option<String>,
}

impl GrantRecord {
    fn is_expired(&self, now: u64) -> bool {
        self.expires_at_ms.is_some_and(|expires| expires <= now)
    }
}

/// 会话级拒绝规则（当前会话内该能力不再询问，撤销后才可重新询问）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DenyRecord {
    /// 记录 id。
    pub id: String,
    /// 绑定范围（包含 session）。
    pub subject: ConsentSubject,
    /// 创建时间（Unix 毫秒）。
    pub created_at_ms: u64,
}

/// 持久化接口错误（不要求包含任何敏感信息）。
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("{message}")]
pub struct ConsentStoreError {
    /// 可读错误。
    pub message: String,
}

impl ConsentStoreError {
    /// 构造。
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

/// 永久授权的持久化接口。
///
/// 默认实现是 [`MemoryConsentStore`]（不落盘、进程结束即丢失）；桌面实现可用 DPAPI 加密后
/// 写文件/注册表，只要实现本 trait。`save` 只收到 `permanent` 记录（会话/一次授权不落盘），
/// 调用方在 `save` 失败时会 fail-closed：不安装内存授权并返回 `cua.consent_store_failed`。
pub trait ConsentStore: Send + Sync {
    /// 读取已保存的永久授权（任意顺序；只接受 `scope=permanent` 的记录）。
    fn load(&self) -> Result<Vec<GrantRecord>, ConsentStoreError>;
    /// 用给定记录整体替换已保存的永久授权。
    fn save(&self, records: &[GrantRecord]) -> Result<(), ConsentStoreError>;
}

/// 默认的内存持久化实现（不落盘）。
#[derive(Default)]
pub struct MemoryConsentStore {
    records: Mutex<Vec<GrantRecord>>,
}

impl MemoryConsentStore {
    /// 新建空 store。
    pub fn new() -> Self {
        Self::default()
    }

    /// 当前保存的记录快照。
    pub fn records(&self) -> Vec<GrantRecord> {
        self.records
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }
}

impl ConsentStore for MemoryConsentStore {
    fn load(&self) -> Result<Vec<GrantRecord>, ConsentStoreError> {
        Ok(self.records())
    }

    fn save(&self, records: &[GrantRecord]) -> Result<(), ConsentStoreError> {
        *self
            .records
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = records.to_vec();
        Ok(())
    }
}

/// 发给前景同意 UI 的请求：元数据 + 本地脱敏动作预览（不含原始参数；请求本身不落盘/不进审计）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConsentPromptRequest {
    /// 绑定范围。
    pub subject: ConsentSubject,
    /// 本次调用的 id（`once` 绑定）。
    pub call_id: String,
    /// 规范化参数的 SHA-256（小写十六进制）。
    pub arguments_hash: String,
    /// 规范化参数对象的字节数。
    pub arguments_bytes: usize,
    /// 参数对象的键名（不含值；UI 可据此提示“将输入文本”等）。
    pub argument_keys: Vec<String>,
    /// 本地内存中的脱敏动作预览（工具名/关键参数安全摘要/所涉目标），只供本次前景对话框展示；
    /// 不写入授权记录、审计事件、日志或服务器协议。
    pub action_preview: ConsentPreview,
    /// 当前策略/本地配置允许的 scope（按 once、session、permanent 排序）。
    pub allowed_scopes: Vec<ConsentScope>,
    /// 默认建议选择的 scope（策略默认值与允许集合的交集）。
    pub default_scope: ConsentScope,
    /// 是否属于高风险工具（高风险只允许 once）。
    pub high_risk: bool,
    /// 等待用户决定的最长时间（来自当前策略的 `approval_timeout`）；原生确认框据此自动关闭。
    pub approval_timeout: std::time::Duration,
}

/// 用户对同意请求的决定。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConsentDecision {
    /// 允许，并按指定 scope 记住/消耗。
    Allow(ConsentScope),
    /// 仅拒绝这一次（下次仍会询问）。
    Deny,
    /// 拒绝并在当前会话内不再询问该能力（撤销拒绝规则后才会再问）。
    DenyForSession,
}

/// 前景同意 UI 的抽象；桌面用 GPUI 前景弹窗实现，测试用脚本实现。
pub trait ConsentPrompt: Send + Sync {
    /// 请求一次决定。只会在调用方（设备本地）拿到 `ConsentRequired` 时调用。
    fn request_consent(&self, request: ConsentPromptRequest) -> ConsentFuture<'_>;
}

/// 默认的拒绝一切提示：没有接 UI 时不会静默放行。
#[derive(Debug, Default, Clone, Copy)]
pub struct DenyAllPrompt;

impl ConsentPrompt for DenyAllPrompt {
    fn request_consent(&self, _request: ConsentPromptRequest) -> ConsentFuture<'_> {
        Box::pin(async { ConsentDecision::Deny })
    }
}

/// 本地 CUA 同意/工具策略（与服务器下发的策略取交集后由上层调用 [`ConsentGate::set_policy`]）。
///
/// 默认值 fail-closed：`allowed_tools` 为空、只允许 `once`、审批超时 60s、`session` TTL 8h、
/// `once` TTL 120s。`allowed_tools` / `denied_tools` / `high_risk_tools` 使用能力名
/// （`cua-driver_<localName>`），不做通配符匹配。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CuaPolicy {
    /// 允许的工具能力名；空集合表示不允许任何 CUA 工具。
    pub allowed_tools: BTreeSet<String>,
    /// 永远拒绝的工具能力名（优先于 `allowed_tools`）。
    pub denied_tools: BTreeSet<String>,
    /// 允许用户选择的 scope；`permanent` 必须显式包含在集合里。
    pub allowed_scopes: BTreeSet<ConsentScope>,
    /// 额外标记的高风险工具（只能 `once`；即使策略允许 session/permanent 也不可选）。
    /// 这是叠加在驱动内建高风险快照之上的：内建工具无需也不可被“取消”标记。
    pub high_risk_tools: BTreeSet<String>,
    /// 默认建议的 scope；必须在 `allowed_scopes` 内。
    pub default_scope: ConsentScope,
    /// `once` 授权有效期。
    pub once_ttl: std::time::Duration,
    /// `session` 授权最长有效期（从创建时算）。
    pub session_ttl: std::time::Duration,
    /// 等待用户决定的最长时间；超时按拒绝处理。
    pub approval_timeout: std::time::Duration,
}

impl Default for CuaPolicy {
    fn default() -> Self {
        Self {
            allowed_tools: BTreeSet::new(),
            denied_tools: BTreeSet::new(),
            allowed_scopes: BTreeSet::from([ConsentScope::Once]),
            high_risk_tools: BTreeSet::new(),
            default_scope: ConsentScope::Once,
            once_ttl: std::time::Duration::from_secs(120),
            session_ttl: std::time::Duration::from_secs(8 * 60 * 60),
            approval_timeout: std::time::Duration::from_secs(60),
        }
    }
}

impl CuaPolicy {
    /// 用能力 allowlist 创建策略；其余取默认（只允许 once）。
    pub fn allowing<I, S>(capabilities: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        Self {
            allowed_tools: capabilities.into_iter().map(Into::into).collect(),
            ..Self::default()
        }
    }

    /// 设置允许的 scope 集合。
    pub fn with_scopes(mut self, scopes: impl IntoIterator<Item = ConsentScope>) -> Self {
        self.allowed_scopes = scopes.into_iter().collect();
        self
    }

    /// 设置高风险工具集合。
    pub fn with_high_risk(
        mut self,
        capabilities: impl IntoIterator<Item = impl Into<String>>,
    ) -> Self {
        self.high_risk_tools = capabilities.into_iter().map(Into::into).collect();
        self
    }

    /// 设置等待用户决定的最长时间。
    pub fn with_approval_timeout(mut self, timeout: std::time::Duration) -> Self {
        self.approval_timeout = timeout;
        self
    }

    /// 设置 `once` 有效期。
    pub fn with_once_ttl(mut self, ttl: std::time::Duration) -> Self {
        self.once_ttl = ttl;
        self
    }

    /// 设置 `session` 最长有效期。
    pub fn with_session_ttl(mut self, ttl: std::time::Duration) -> Self {
        self.session_ttl = ttl;
        self
    }

    /// 能力是否被当前策略允许（allowlist 命中且不在 denylist）。
    pub fn tool_allowed(&self, capability: &str) -> bool {
        self.allowed_tools.contains(capability) && !self.denied_tools.contains(capability)
    }

    /// 是否高风险：策略显式标记，或属于随包驱动 0.73.7 的内建高风险快照。内建快照不能被
    /// 调用方通过省略 `high_risk_tools` 绕过；高风险工具只允许 `once`。
    pub fn is_high_risk(&self, capability: &str) -> bool {
        self.high_risk_tools.contains(capability) || driver::is_builtin_high_risk(capability)
    }

    /// 该能力当前允许选择的 scope（按 once、session、permanent 顺序）。
    pub fn scopes_for(&self, capability: &str) -> Vec<ConsentScope> {
        if !self.tool_allowed(capability) {
            return Vec::new();
        }
        let risk_limited = self.is_high_risk(capability);
        self.allowed_scopes
            .iter()
            .copied()
            .filter(|scope| !risk_limited || *scope == ConsentScope::Once)
            .collect()
    }

    /// 默认建议 scope：优先 `default_scope`，否则取允许集合里第一个。
    pub fn default_scope_for(&self, capability: &str) -> Option<ConsentScope> {
        let scopes = self.scopes_for(capability);
        if scopes.contains(&self.default_scope) {
            Some(self.default_scope)
        } else {
            scopes.first().copied()
        }
    }

    fn validate(&self) -> Result<(), CuaError> {
        if self.approval_timeout.is_zero() || self.once_ttl.is_zero() || self.session_ttl.is_zero()
        {
            return Err(CuaError::invalid_configuration(
                "CUA consent timeouts must be greater than zero",
            ));
        }
        if !self.allowed_scopes.contains(&self.default_scope) {
            return Err(CuaError::invalid_configuration(
                "CUA consent default_scope must be included in allowed_scopes",
            ));
        }
        Ok(())
    }
}

/// 已通过授权的类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Authorization {
    /// 消耗了一条 `once` 授权。
    Once,
    /// 命中会话授权。
    Session,
    /// 命中永久授权（含从 store 恢复的）。
    Permanent,
}

struct GateInner {
    policy: CuaPolicy,
    grants: Vec<GrantRecord>,
    deny_rules: Vec<DenyRecord>,
}

/// 本地 ConsentGate。**所有** CUA 能力调用都必须先经过它；它不会被模型/服务端输入改写。
pub struct ConsentGate {
    store: Arc<dyn ConsentStore>,
    audit: Arc<dyn AuditSink>,
    inner: RwLock<GateInner>,
    next_id: AtomicU64,
}

impl fmt::Debug for ConsentGate {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let inner = self
            .inner
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        formatter
            .debug_struct("ConsentGate")
            .field("policy", &inner.policy)
            .field("grants", &inner.grants.len())
            .field("deny_rules", &inner.deny_rules.len())
            .finish_non_exhaustive()
    }
}

impl ConsentGate {
    /// 用持久化 store、策略与审计构造；从 store 恢复仍有效的永久授权。加载失败返回
    /// `cua.consent_store_failed`（fail-closed，不静默当作没有授权也不当作已授权）。
    pub fn new(
        store: Arc<dyn ConsentStore>,
        policy: CuaPolicy,
        audit: Arc<dyn AuditSink>,
    ) -> Result<Self, CuaError> {
        policy.validate()?;
        let loaded = store.load().map_err(|error| {
            audit.emit(AuditEvent::ConsentStoreFailed {
                operation: "load".to_owned(),
            });
            CuaError::consent_store_failed(format!(
                "failed to load permanent consent grants: {}",
                display_name(&error.message)
            ))
        })?;
        let now = now_ms();
        let mut grants: Vec<GrantRecord> = Vec::new();
        for record in loaded {
            if record.scope != ConsentScope::Permanent || record.is_expired(now) {
                continue;
            }
            if grants.iter().any(|existing| existing.id == record.id) {
                continue;
            }
            grants.push(record);
        }
        Ok(Self {
            store,
            audit,
            inner: RwLock::new(GateInner {
                policy,
                grants,
                deny_rules: Vec::new(),
            }),
            next_id: AtomicU64::new(1),
        })
    }

    /// 当前策略快照。
    pub fn policy(&self) -> CuaPolicy {
        self.inner
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .policy
            .clone()
    }

    /// 替换策略（例如服务器下发策略收紧/本地开关变化）。立即影响之后的每次
    /// [`ConsentGate::authorize`]；已有记录保留以便审计，但超出新策略的不会被使用。
    pub fn set_policy(&self, policy: CuaPolicy) -> Result<(), CuaError> {
        policy.validate()?;
        self.inner
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .policy = policy;
        Ok(())
    }

    fn next_id(&self, prefix: &str, now: u64) -> String {
        let serial = self.next_id.fetch_add(1, Ordering::Relaxed);
        format!("{prefix}-{now}-{serial}")
    }

    fn save_permanent(&self, grants: &[GrantRecord]) -> Result<(), CuaError> {
        let permanent: Vec<GrantRecord> = grants
            .iter()
            .filter(|grant| grant.scope == ConsentScope::Permanent)
            .cloned()
            .collect();
        self.store.save(&permanent).map_err(|error| {
            self.audit.emit(AuditEvent::ConsentStoreFailed {
                operation: "save_permanent".to_owned(),
            });
            CuaError::consent_store_failed(format!(
                "failed to persist permanent consent grants: {}",
                display_name(&error.message)
            ))
        })
    }

    /// 创建一条授权记录（`once` 请改用 [`ConsentGate::grant_once`]，需要调用 id 与参数哈希）。
    ///
    /// 仅在当前策略允许该能力与 scope 时成功；`permanent` 会先写入 store，写入失败则既不
    /// 落盘也不安装内存记录。相同绑定的 `session`/`permanent` 记录已存在时直接返回旧记录。
    pub fn grant(
        &self,
        scope: ConsentScope,
        subject: &ConsentSubject,
    ) -> Result<GrantRecord, CuaError> {
        if scope == ConsentScope::Once {
            return Err(CuaError::invalid_arguments(
                "once grants must be created with grant_once and a call id/arguments hash",
            ));
        }
        self.grant_inner(scope, subject, None, None)
    }

    /// 创建一条 `once` 授权：绑定调用 id 与规范化参数哈希，下一次匹配的 `authorize` 会消耗它。
    pub fn grant_once(
        &self,
        subject: &ConsentSubject,
        call_id: &str,
        arguments_hash: &str,
    ) -> Result<GrantRecord, CuaError> {
        validate_call_binding(call_id, arguments_hash)?;
        self.grant_inner(
            ConsentScope::Once,
            subject,
            Some(call_id),
            Some(arguments_hash),
        )
    }

    fn grant_inner(
        &self,
        scope: ConsentScope,
        subject: &ConsentSubject,
        call_id: Option<&str>,
        arguments_hash: Option<&str>,
    ) -> Result<GrantRecord, CuaError> {
        validate_subject(subject)?;
        let now = now_ms();
        let mut inner = self
            .inner
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let policy = inner.policy.clone();
        if !policy.tool_allowed(&subject.capability) {
            return Err(CuaError::capability_denied(&subject.capability));
        }
        if !policy.scopes_for(&subject.capability).contains(&scope) {
            return Err(CuaError::scope_not_allowed(scope, &subject.capability));
        }

        // 已存在且仍有效的同绑定记录：不重复创建（永久授权忽略 session）。
        let existing = inner
            .grants
            .iter()
            .find(|grant| {
                grant.scope == scope
                    && !grant.is_expired(now)
                    && match scope {
                        ConsentScope::Once => false,
                        ConsentScope::Session => grant.subject == *subject,
                        ConsentScope::Permanent => grant.subject.matches_binding(subject, false),
                    }
            })
            .cloned();
        if let Some(existing) = existing {
            return Ok(existing);
        }

        let expires_at_ms = match scope {
            ConsentScope::Once => Some(now.saturating_add(duration_millis(policy.once_ttl))),
            ConsentScope::Session => Some(now.saturating_add(duration_millis(policy.session_ttl))),
            ConsentScope::Permanent => None,
        };
        let record = GrantRecord {
            id: self.next_id("grant", now),
            scope,
            subject: subject.clone(),
            created_at_ms: now,
            expires_at_ms,
            call_id: call_id.map(str::to_owned),
            arguments_hash: arguments_hash.map(str::to_owned),
        };

        let mut grants = inner.grants.clone();
        grants.retain(|grant| grant.scope == ConsentScope::Permanent || !grant.is_expired(now));
        grants.push(record.clone());
        if scope == ConsentScope::Permanent {
            self.save_permanent(&grants)?;
        }
        inner.grants = grants;
        drop(inner);

        self.audit.emit(AuditEvent::ConsentGranted {
            grant_id: record.id.clone(),
            scope: record.scope,
            subject: record.subject.clone(),
            call_id: record.call_id.clone(),
            arguments_hash: record.arguments_hash.clone(),
        });
        Ok(record)
    }

    /// 在不询问用户的前提下检查一次调用是否已获授权。
    ///
    /// - 返回 `Ok` 时：命中的 `once` 记录已被消耗；`session`/`permanent` 记录保持有效。
    /// - 返回 `cua.consent_required` 表示需要询问用户。
    /// - 返回 `cua.consent_denied` 表示会话拒绝规则生效，不应再询问。
    /// - 返回 `cua.capability_denied` 表示当前策略不允许该能力。
    pub fn authorize(
        &self,
        subject: &ConsentSubject,
        call_id: &str,
        arguments_hash: &str,
    ) -> Result<Authorization, CuaError> {
        validate_subject(subject)?;
        validate_call_binding(call_id, arguments_hash)?;
        let now = now_ms();
        let mut inner = self
            .inner
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let policy = inner.policy.clone();
        if !policy.tool_allowed(&subject.capability) {
            return Err(CuaError::capability_denied(&subject.capability));
        }
        if inner.deny_rules.iter().any(|rule| rule.subject == *subject) {
            return Err(CuaError::consent_denied(
                "this capability is denied for the current session; revoke the deny rule to ask again",
            ));
        }
        let scopes = policy.scopes_for(&subject.capability);
        inner
            .grants
            .retain(|grant| grant.scope == ConsentScope::Permanent || !grant.is_expired(now));

        if scopes.contains(&ConsentScope::Once) {
            let once = inner.grants.iter().position(|grant| {
                grant.scope == ConsentScope::Once
                    && grant.call_id.as_deref() == Some(call_id)
                    && grant.arguments_hash.as_deref() == Some(arguments_hash)
                    && grant.subject == *subject
            });
            if let Some(index) = once {
                inner.grants.remove(index);
                return Ok(Authorization::Once);
            }
        }
        if scopes.contains(&ConsentScope::Session)
            && inner
                .grants
                .iter()
                .any(|grant| grant.scope == ConsentScope::Session && grant.subject == *subject)
        {
            return Ok(Authorization::Session);
        }
        if scopes.contains(&ConsentScope::Permanent)
            && inner.grants.iter().any(|grant| {
                grant.scope == ConsentScope::Permanent
                    && grant.subject.matches_binding(subject, false)
            })
        {
            return Ok(Authorization::Permanent);
        }
        Err(CuaError::consent_required(&subject.capability))
    }

    /// 检查授权，缺失时请求前景同意 UI，并按用户决定创建授权（或拒绝规则）。
    ///
    /// 超时、取消、scope 不被允许、用户拒绝都返回明确错误且不会调用任何工具；`cua.consent_denied`
    /// 只影响当前请求（除了 `DenyForSession` 会创建当前会话的拒绝规则，可撤销）。
    #[allow(clippy::too_many_arguments)]
    pub async fn authorize_with_prompt(
        &self,
        subject: &ConsentSubject,
        call_id: &str,
        arguments_hash: &str,
        arguments_bytes: usize,
        argument_keys: Vec<String>,
        action_preview: ConsentPreview,
        prompt: &dyn ConsentPrompt,
        cancel: &crate::CancelHandle,
    ) -> Result<Authorization, CuaError> {
        match self.authorize(subject, call_id, arguments_hash) {
            Ok(authorization) => return Ok(authorization),
            Err(error) if error.code() == CuaErrorCode::ConsentRequired => {}
            Err(error) => return Err(error),
        }

        let policy = self.policy();
        let scopes = policy.scopes_for(&subject.capability);
        let Some(default_scope) = policy.default_scope_for(&subject.capability) else {
            self.emit_denied(subject, call_id, arguments_hash, None, "scope_not_allowed");
            return Err(CuaError::capability_denied(&subject.capability));
        };
        let high_risk = policy.is_high_risk(&subject.capability);
        let request = ConsentPromptRequest {
            subject: subject.clone(),
            call_id: call_id.to_owned(),
            arguments_hash: arguments_hash.to_owned(),
            arguments_bytes,
            argument_keys,
            action_preview,
            allowed_scopes: scopes.clone(),
            default_scope,
            high_risk,
            approval_timeout: policy.approval_timeout,
        };
        let decision = tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                self.emit_denied(subject, call_id, arguments_hash, None, "cancelled");
                return Err(CuaError::consent_cancelled());
            }
            outcome = tokio::time::timeout(policy.approval_timeout, prompt.request_consent(request)) => {
                match outcome {
                    Ok(decision) => decision,
                    Err(_) => {
                        self.emit_denied(subject, call_id, arguments_hash, None, "approval_timeout");
                        return Err(CuaError::consent_timeout(policy.approval_timeout));
                    }
                }
            }
        };

        match decision {
            ConsentDecision::Allow(scope) => {
                if !scopes.contains(&scope) {
                    self.emit_denied(
                        subject,
                        call_id,
                        arguments_hash,
                        Some(scope),
                        "scope_not_allowed",
                    );
                    return Err(CuaError::scope_not_allowed(scope, &subject.capability));
                }
                match scope {
                    ConsentScope::Once => {
                        self.grant_once(subject, call_id, arguments_hash)?;
                    }
                    ConsentScope::Session | ConsentScope::Permanent => {
                        self.grant(scope, subject)?;
                    }
                }
                self.authorize(subject, call_id, arguments_hash)
            }
            ConsentDecision::Deny => {
                self.emit_denied(subject, call_id, arguments_hash, None, "user_denied");
                Err(CuaError::consent_denied(
                    "user denied the CUA request for this call",
                ))
            }
            ConsentDecision::DenyForSession => {
                let now = now_ms();
                let rule = DenyRecord {
                    id: self.next_id("deny", now),
                    subject: subject.clone(),
                    created_at_ms: now,
                };
                self.inner
                    .write()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .deny_rules
                    .push(rule);
                self.emit_denied(
                    subject,
                    call_id,
                    arguments_hash,
                    None,
                    "user_denied_for_session",
                );
                Err(CuaError::consent_denied(
                    "user denied the CUA request for this session",
                ))
            }
        }
    }

    fn emit_denied(
        &self,
        subject: &ConsentSubject,
        call_id: &str,
        arguments_hash: &str,
        scope: Option<ConsentScope>,
        reason: &str,
    ) {
        self.audit.emit(AuditEvent::ConsentDenied {
            subject: subject.clone(),
            call_id: call_id.to_owned(),
            arguments_hash: arguments_hash.to_owned(),
            scope,
            reason: reason.to_owned(),
        });
    }

    /// 当前仍有效的授权记录（`session`/`permanent`/未消耗的 `once`），按创建时间与 id 排序。
    ///
    /// 这里返回的是“存着”的记录；是否仍被当前策略允许由每次 `authorize` 重新判定。
    pub fn grants(&self) -> Vec<GrantRecord> {
        let now = now_ms();
        let inner = self
            .inner
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut grants: Vec<GrantRecord> = inner
            .grants
            .iter()
            .filter(|grant| !grant.is_expired(now))
            .cloned()
            .collect();
        grants.sort_by(|left, right| {
            (left.created_at_ms, &left.id).cmp(&(right.created_at_ms, &right.id))
        });
        grants
    }

    /// 当前会话拒绝规则。
    pub fn deny_rules(&self) -> Vec<DenyRecord> {
        self.inner
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .deny_rules
            .clone()
    }

    /// 撤销单条授权或拒绝规则；返回是否删除了记录。永久授权的删除先写 store，写入失败则
    /// 内存状态不变并返回 `cua.consent_store_failed`。
    pub fn revoke(&self, id: &str) -> Result<bool, CuaError> {
        let mut inner = self
            .inner
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(index) = inner.grants.iter().position(|grant| grant.id == id) {
            let record = inner.grants[index].clone();
            if record.scope == ConsentScope::Permanent {
                let mut remaining = inner.grants.clone();
                remaining.remove(index);
                self.save_permanent(&remaining)?;
                inner.grants = remaining;
            } else {
                inner.grants.remove(index);
            }
            drop(inner);
            self.audit.emit(AuditEvent::ConsentRevoked {
                grant_id: record.id,
                scope: record.scope,
                subject: record.subject,
            });
            return Ok(true);
        }
        if let Some(index) = inner.deny_rules.iter().position(|rule| rule.id == id) {
            let rule = inner.deny_rules.remove(index);
            drop(inner);
            self.audit.emit(AuditEvent::DenyRuleRevoked {
                deny_id: rule.id,
                subject: rule.subject,
            });
            return Ok(true);
        }
        Ok(false)
    }

    /// 撤销全部授权与拒绝规则（用于“关闭 CUA/退出登录/全部撤销”）；返回删除的记录数。
    pub fn revoke_all(&self) -> Result<usize, CuaError> {
        let mut inner = self
            .inner
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let grants = inner.grants.clone();
        let deny_rules = inner.deny_rules.clone();
        self.save_permanent(&[])?;
        inner.grants.clear();
        inner.deny_rules.clear();
        drop(inner);
        for record in &grants {
            self.audit.emit(AuditEvent::ConsentRevoked {
                grant_id: record.id.clone(),
                scope: record.scope,
                subject: record.subject.clone(),
            });
        }
        for rule in &deny_rules {
            self.audit.emit(AuditEvent::DenyRuleRevoked {
                deny_id: rule.id.clone(),
                subject: rule.subject.clone(),
            });
        }
        Ok(grants.len() + deny_rules.len())
    }

    /// 撤销绑定到同一目标的所有授权/拒绝规则（`permanent` 忽略 `session_id`）；返删除数。
    pub fn revoke_subject(&self, subject: &ConsentSubject) -> Result<usize, CuaError> {
        validate_subject(subject)?;
        let mut inner = self
            .inner
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let is_target = |grant: &GrantRecord| match grant.scope {
            ConsentScope::Permanent => grant.subject.matches_binding(subject, false),
            ConsentScope::Session | ConsentScope::Once => &grant.subject == subject,
        };
        let revoked_grants: Vec<GrantRecord> = inner
            .grants
            .iter()
            .filter(|grant| is_target(grant))
            .cloned()
            .collect();
        let revoked_rules: Vec<DenyRecord> = inner
            .deny_rules
            .iter()
            .filter(|rule| rule.subject == *subject)
            .cloned()
            .collect();
        if revoked_grants
            .iter()
            .any(|grant| grant.scope == ConsentScope::Permanent)
        {
            let remaining: Vec<GrantRecord> = inner
                .grants
                .iter()
                .filter(|grant| !is_target(grant))
                .cloned()
                .collect();
            self.save_permanent(&remaining)?;
            inner.grants = remaining;
        } else {
            inner.grants.retain(|grant| !is_target(grant));
        }
        inner.deny_rules.retain(|rule| rule.subject != *subject);
        drop(inner);
        for record in &revoked_grants {
            self.audit.emit(AuditEvent::ConsentRevoked {
                grant_id: record.id.clone(),
                scope: record.scope,
                subject: record.subject.clone(),
            });
        }
        for rule in &revoked_rules {
            self.audit.emit(AuditEvent::DenyRuleRevoked {
                deny_id: rule.id.clone(),
                subject: rule.subject.clone(),
            });
        }
        Ok(revoked_grants.len() + revoked_rules.len())
    }

    /// 会话结束：清除所有 `session` 与 `once` 授权以及会话拒绝规则；永久授权保留。
    /// 返回删除的记录数。
    pub fn clear_session(&self) -> usize {
        let mut inner = self
            .inner
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let removed: Vec<GrantRecord> = inner
            .grants
            .iter()
            .filter(|grant| grant.scope != ConsentScope::Permanent)
            .cloned()
            .collect();
        let rules = std::mem::take(&mut inner.deny_rules);
        inner
            .grants
            .retain(|grant| grant.scope == ConsentScope::Permanent);
        drop(inner);
        for record in &removed {
            self.audit.emit(AuditEvent::ConsentRevoked {
                grant_id: record.id.clone(),
                scope: record.scope,
                subject: record.subject.clone(),
            });
        }
        for rule in &rules {
            self.audit.emit(AuditEvent::DenyRuleRevoked {
                deny_id: rule.id.clone(),
                subject: rule.subject.clone(),
            });
        }
        removed.len() + rules.len()
    }
}

fn validate_call_binding(call_id: &str, arguments_hash: &str) -> Result<(), CuaError> {
    if call_id.trim().is_empty() || call_id.chars().count() > 256 {
        return Err(CuaError::invalid_arguments(
            "call_id must be non-empty and at most 256 characters",
        ));
    }
    if arguments_hash.trim().is_empty() || arguments_hash.chars().count() > 256 {
        return Err(CuaError::invalid_arguments(
            "arguments_hash must be non-empty and at most 256 characters",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cua_policy_defaults_are_fail_closed() {
        let policy = CuaPolicy::default();
        assert!(!policy.tool_allowed("cua-driver_click"));
        assert_eq!(policy.scopes_for("cua-driver_click"), Vec::new());
        assert_eq!(policy.allowed_scopes, BTreeSet::from([ConsentScope::Once]));
        assert!(CuaPolicy::default().validate().is_ok());
    }

    #[test]
    fn cua_policy_risk_and_scope_selection() {
        let policy = CuaPolicy::allowing(["cua-driver_get_screen_size", "cua-driver_run_script"])
            .with_scopes([
                ConsentScope::Once,
                ConsentScope::Session,
                ConsentScope::Permanent,
            ])
            .with_high_risk(["cua-driver_run_script"]);
        assert_eq!(
            policy.scopes_for("cua-driver_get_screen_size"),
            vec![
                ConsentScope::Once,
                ConsentScope::Session,
                ConsentScope::Permanent
            ]
        );
        assert_eq!(
            policy.scopes_for("cua-driver_run_script"),
            vec![ConsentScope::Once]
        );
        assert_eq!(
            policy.default_scope_for("cua-driver_get_screen_size"),
            Some(ConsentScope::Once)
        );

        // 随包驱动的高风险工具是内建的：策略即使没写 high_risk_tools、开放了所有 scope，
        // 也只允许 once。
        let broad = CuaPolicy::allowing(["cua-driver_type_text", "cua-driver_click"])
            .with_scopes(ConsentScope::ALL);
        assert!(broad.is_high_risk("cua-driver_type_text"));
        assert!(broad.is_high_risk("cua-driver_click"));
        assert_eq!(
            broad.scopes_for("cua-driver_type_text"),
            vec![ConsentScope::Once]
        );
        assert_eq!(
            broad.scopes_for("cua-driver_click"),
            vec![ConsentScope::Once]
        );
        assert_eq!(
            broad.default_scope_for("cua-driver_type_text"),
            Some(ConsentScope::Once)
        );
    }

    #[test]
    fn cua_policy_validation_rejects_inconsistent_defaults() {
        let policy = CuaPolicy {
            default_scope: ConsentScope::Permanent,
            ..CuaPolicy::default()
        };
        assert!(policy.validate().is_err());

        let policy = CuaPolicy {
            approval_timeout: std::time::Duration::ZERO,
            ..CuaPolicy::default()
        };
        assert!(policy.validate().is_err());
    }
}
