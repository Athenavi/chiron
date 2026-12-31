//! Agent 回合执行：把持久化的会话消息交给 `chiron-engine` 的 `AgentRuntime`，并把回合、
//! 运行事件与新消息落库、发布到 [`crate::EventBus`]。
//!
//! # 流程
//!
//! 1. 路由校验 Bearer + `chat:write` 与空 JSON 请求体后调用 `execute_turn`；
//! 2. 以当前 `AuthUser` 作用域读取会话消息（`try_list_agent_messages`，含内部 `metadata`），
//!    至少需要一条 `user` 消息；
//! 3. 原子占用 `(tenant, user, session)` 并登记本回合的 active 记录与回合专属审批门；同一
//!    作用域已有 active（或正在收尾落库）的回合时返回 409 `turn_conflict`，不建回合、不写
//!    消息/事件、不调用 Provider；
//! 4. 生成 `turn_...` id，以 `running` 建回合（`try_create_turn`），把历史映射为
//!    [`ProviderMessage`]（见下），
//!    在独立任务中**并发**运行 `AgentRuntime::run_turn`（使用 [`AgentService`] 注入的
//!    [`ToolRegistry`]，默认空表）与事件消费者：运行时把事件发进 mpsc 通道，回合超时与
//!    `POST {sessions_path}/{id}/cancel` 共用同一个 `CancelHandle`，因此都能正常收尾；
//! 5. 消费者在回合运行期间持续 drain 事件，每收到一条就按既有规则脱敏并序列化，先写
//!    `run_events`（`kind` = 事件类型，`payload` = 事件 JSON 对象；`append_event_for`
//!    作用域写入），成功落库后立即以 [`EventScope::for_session`] 发布同一 JSON；因此订阅者
//!    可在 HTTP 回合请求尚未返回时收到 `text`、`approval` 等增量事件；
//! 6. 运行与事件消费都结束后（成功、Provider 失败、超时/用户取消）：先撤回本回合的 active
//!    登记与未决审批票据（取消路由从此不再命中本回合），再把本回合新生成的 assistant / tool
//!    消息连同内部 metadata 逐条写入；最后 `finish_turn_for` 写入终态与用量，登记守卫 drop
//!    释放会话占用，再返回响应。
//!
//! # 历史映射与有损兼容边界
//!
//! - `user` → `ProviderMessage::User`；`system` → `System`。
//! - `assistant` 的 `messages.metadata` 形如
//!   `{"tool_calls":[{"id":"...","name":"...","arguments":"..."}]}`（字段与引擎 `ToolCall`
//!   对齐），映射为 `Assistant { content, tool_calls }`；没有工具调用时不写 metadata。
//! - `tool` 的 `messages.metadata` 形如 `{"tool_call_id":"...","is_error":true}`，映射为
//!   `Tool { tool_call_id, is_error }`；metadata 只存在 `messages.metadata` 列，原始 JSON
//!   不进入 [`MessageRecord`] 或任何 HTTP 响应；对外只按角色投影白名单工具字段（见
//!   [`crate::session`]）。
//! - **有损回退**：旧消息（metadata 缺失/为空）或 metadata 非法时，assistant 的 `tool_calls`
//!   回退为空（即使正文非空），tool 的 `tool_call_id` 回退为消息 id、`is_error` 回退为
//!   `false`；非法 metadata 会记录一条不含正文/参数/元数据内容的 warn，不 panic、不阻塞
//!   普通对话。旧数据无法恢复原始调用 id 与错误标记，模型可能看到没有对应 assistant
//!   工具调用的工具结果，这是兼容旧消息表的已知损失。
//! - 空正文且无 tool_calls 的 assistant 与未知角色被跳过（不记录正文）。
//! - 失败/取消的回合不把“正在失败的那一步”的半截 assistant 文本落成消息（它仍出现在
//!   `text` 运行事件里）；已完成工具步产生的 assistant(tool_calls) 与 tool 消息会落库。
//!
//! # 工具、审批与取消
//!
//! - 工具只来自 [`AgentService::with_tools`] 注入的 [`ToolRegistry`]；默认空表，网关不内置
//!   任何文件/网络/命令工具。每个回合按当前认证用户 + 租户的工具启停偏好构建工具集：
//!   被停用的工具（`tool_preferences.enabled = 0`）既不进入 Provider 的 `tools` 定义，也
//!   不能被运行时解析执行；模型若仍发出调用会得到 `unknown tool` 错误结果。偏好读取失败时
//!   回合 fail-closed（不带着“全部启用”的工具集继续）。没有注册的工具得到 `unknown tool`
//!   错误结果。`POST .../turns` 仍是阻塞式 JSON 响应（响应体不流式输出），运行中的事件只
//!   通过会话级事件总线 / SSE 发布。
//! - 每个回合在开始时创建只属于本回合的审批门（`TurnApprovalGate`）与 active 登记，共享
//!   [`AgentService`] 内的登记表。审批票据键为 `(tenant_id, user_id, session_id,
//!   tool_call_id)`；`request_approval` 同步登记 oneshot 等待者后由引擎发出 `approval`
//!   事件，只有当前已认证用户在自己的租户与会话下才能通过
//!   `POST .../approvals/{tool_call_id}` 交付决定。票据单次消费，已消费或已清理的票据再次
//!   提交一律按不存在处理。回合结束、取消或失败时由票据守卫与回合清理移除未决票据，不会
//!   泄漏给下一个回合。
//! - 同一作用域同一 `tool_call_id` 只允许一张未决票据：同会话已有 active 回合时新回合在
//!   创建前即被 409 拒绝，不会出现并发回合复用调用 id 的情况；票据登记仍保留去重保护。
//! - 同一 `(tenant, user, session)` 同时最多只有一个 active 回合；不同用户、租户或会话互不
//!   阻塞。`POST .../cancel` 按当前用户 + 租户 + 会话查找登记表中的 active 回合（即该作用域
//!   唯一的一个）并触发其 `CancelHandle`。运行时结束（完成/失败/取消）后、落库终态前就撤回
//!   active 登记与未决票据，因此取消路由不会在终态确定后仍报告 `cancelled`；会话占用则保持
//!   到消息/回合落库结束或任务异常退出（守卫 drop）才释放，避免收尾期间启动第二个回合。
//!   清理按登记 token 精确匹配，不会误删其他回合的登记与票据。
//! - `approve` 按原参数执行，`edit` 用编辑后的完整参数对象执行，`reject` 不执行并把拒绝理由
//!   回灌模型；这三个决定都由 `AgentRuntime` 生成对应的 `tool_result` 事件。取消等待审批的
//!   回合会丢弃审批 Future、清理票据，并以 `cancelled` 事件终止。
//! - 进程内 active 登记与审批票据只负责交付决定；每个待审批工具调用在进入审批时**先**登记
//!   本回合的内存票据，再把 `waiting_approval` 记录（含 tool_call_id、工具名、原始参数与
//!   回合关联）写入 SQLite 的 `turn_approvals`；落库失败时立即撤销刚登记的票据并 fail-closed
//!   （不等待决定、不执行工具）。顺序不能反过来：若先落库，并发决定可能在票据登记前消费
//!   记录并交付失败，随后登记的票据将无人决定而等到回合超时。落库完成前到达的决定按
//!   `NotFound`（404）处理，不消费内存票据，落库后重试即可正常交付。决定、工具结果与
//!   回合终态分别把记录推进为 `running` / `completed` / `failed` / `cancelled` /
//!   `expired`；等待超时、进程重启或回合结束时遗留的等待/执行中记录一律 `expired`
//!   （不自动重放工具）。进程重启后未决审批与
//!   取消能力不会恢复：遗留的 `running` 回合由网关启动时
//!   [`AppState::with_sqlite_store`] 调用 `SqliteStore::recover_running_turns` 标记为
//!   `failed`（不自动续跑），同一事务把遗留审批标记为 `expired`，此后该会话可以正常发起新回合。
//!
//! # 事务与错误边界
//!
//! 每条消息、事件与回合状态各自是 store 的独立事务，跨表没有单一事务。回合创建后所有
//! 退出路径（含执行任务 panic/被取消）都会尽力执行 `try_finish_turn`；只有 `finish_turn_for`
//! 自身失败（存储整体不可用）才可能留下 `running` 回合，此时只记录不含敏感内容的服务端
//! 错误日志。事件序列化/落库失败后立即停止消费，不再落库或发布后续事件，并通过
//! `CancelHandle` 取消仍在运行的 runtime，然后仍会尝试把回合标为 `failed`；未成功落库的
//! 事件不会发布。消息落库失败后停止追加后续消息，但仍会尝试把回合标为 `failed`；任一
//! 存储失败都让请求返回 500。事件消费者与 runtime 并发运行（避免 mpsc 背压死锁），并在
//! 响应返回前与 runtime 一起结束，事件不会在响应完成后补发。回合在独立 tokio 任务里执行，
//! 请求连接中断不会打断执行，回合仍会跑完并落库；进程被强制终止时可能留下 `running` 回合，
//! 由下次构造 [`AppState::with_sqlite_store`] 时的启动恢复统一收敛为 `failed`（见上）。
//!
//! # 脱敏
//!
//! 失败文案与 `error` 事件在落库/发布前统一经 [`sanitize_error_text`]：替换已注册密钥
//! （[`AgentService::with_redacted_secret`]）、`Bearer <token>`、`sk-...` 形态的 token 与
//! `api_key=...` 之类的赋值，再截断到 [`AGENT_ERROR_MAX_BYTES`]。其他事件的序列化 JSON 只做
//! 已注册密钥的精确替换。

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

use chiron_engine::{
    AgentRuntime, ApprovalArguments, ApprovalDecision, ApprovalError, ApprovalFuture, ApprovalGate,
    ApprovalRequest, CancelHandle, EventType, MCP_TOOL_PROXY_NAME, McpApprovalDecision,
    McpApprovalError, McpApprovalFuture, McpApprovalGate, McpApprovalRequest, Provider,
    ProviderInfo, ProviderMessage, ProviderProbeReport, RunEvent, ToolApproval, ToolCall,
    ToolRegistry, TurnRequest, TurnStatus, Usage,
};
use chiron_store::{ApprovalTurnOutcome, NewTurnApproval, SessionScope, SqliteStore};
use serde::Serialize;
use serde_json::{Map, Value};
use tokio::sync::{mpsc, oneshot};
use tracing::{error, warn};

use crate::AppState;
use crate::auth::AuthUser;
use crate::config::{
    AGENT_APPROVAL_ALREADY_PENDING_MESSAGE, AGENT_APPROVAL_TURN_ENDED_MESSAGE,
    AGENT_APPROVAL_UNAVAILABLE_MESSAGE, AGENT_APPROVAL_WAITER_CLOSED_MESSAGE,
    AGENT_ERROR_MAX_BYTES, AGENT_EVENT_CHANNEL_CAPACITY, AGENT_FAILED_FALLBACK_MESSAGE,
    AGENT_REDACTED_VALUE, AGENT_RUNTIME_FAILURE_MESSAGE, AGENT_STORAGE_FAILURE_MESSAGE,
    AGENT_TURN_TIMED_OUT_MESSAGE, MESSAGE_ROLE_ASSISTANT, MESSAGE_ROLE_SYSTEM, MESSAGE_ROLE_TOOL,
    MESSAGE_ROLE_USER, MIN_REDACTED_SECRET_BYTES, MIN_SK_TOKEN_SUFFIX_CHARS, TURN_ID_PREFIX,
};
use crate::events::EventScope;
use crate::id::prefixed_id;
use crate::provider_registry::{ProviderResolveError, resolve_profile_provider};
use crate::session::{
    AgentMessageRecord, AgentMessageRole, AssistantToolCallsMetadata, MessageOutcome,
    MessageRecord, MessageToolCall, ToolResultMetadata, TurnFinish, TurnTerminalStatus,
    parse_assistant_tool_calls, parse_tool_result,
};

// 审批恢复的路由/编排模块与 agent 回合共享 `TurnApprovalGate` 的持久化入口；放在本模块下
// 以避免改动 gateway 的 `lib.rs` 模块清单（多个任务并行修改该文件）。
#[path = "approvals_recovery.rs"]
pub(crate) mod approvals_recovery;

/// 审批记录无法落库时的失败文案：审批门 fail-closed，不等待也不执行工具。
const AGENT_APPROVAL_PERSIST_FAILED_MESSAGE: &str =
    "approval could not be persisted; the tool was not executed";

/// 可注入 [`AppState`] 的 Agent 服务：一个 Provider、工具注册表、回合模型名与需要脱敏的密钥。
///
/// 每个服务实例还保存进程内的 active 回合登记与审批票据（按租户/用户/会话隔离），供
/// `turns` 的审批与取消路由使用。`Debug` 不输出 Provider 细节、工具参数/定义或任何密钥。
pub struct AgentService {
    provider: Arc<dyn Provider>,
    fallback_provider_configured: bool,
    model: Option<String>,
    redacted_secrets: Vec<String>,
    tools: Arc<ToolRegistry>,
    turns: Arc<TurnRegistry>,
}

impl AgentService {
    /// 用 Provider 构造；模型名、脱敏密钥与工具注册表为空（默认不注册任何工具）。
    pub fn new(provider: Arc<dyn Provider>) -> Self {
        Self {
            provider,
            fallback_provider_configured: true,
            model: None,
            redacted_secrets: Vec::new(),
            tools: Arc::new(ToolRegistry::new()),
            turns: Arc::new(TurnRegistry::new()),
        }
    }

    /// 构造没有环境变量回退 Provider 的 Agent 运行时壳。
    ///
    /// 运行时仍可通过数据库注册表的默认 Provider 执行回合；只有注册表也没有可用默认时，
    /// 回合在创建 turns 记录前返回“Agent 未配置”。占位 Provider 不会发起网络请求或伪造
    /// 模型输出。
    pub fn new_unconfigured() -> Self {
        Self {
            provider: crate::provider_registry::unconfigured_provider(),
            fallback_provider_configured: false,
            model: None,
            redacted_secrets: Vec::new(),
            tools: Arc::new(ToolRegistry::new()),
            turns: Arc::new(TurnRegistry::new()),
        }
    }

    /// 是否存在可用的启动期 Provider 回退（由环境变量构造）。
    pub fn has_fallback_provider(&self) -> bool {
        self.fallback_provider_configured
    }

    /// 设置写入 `turns.model` 的模型名（空白视为未设置）。
    pub fn with_model(mut self, model: impl Into<String>) -> Self {
        let model = model.into();
        let trimmed = model.trim();
        self.model = (!trimmed.is_empty()).then(|| trimmed.to_owned());
        self
    }

    /// 注册一个需要在错误文案与事件中精确替换为 `[REDACTED]` 的密钥；空串被忽略。
    ///
    /// 短于 [`MIN_REDACTED_SECRET_BYTES`] 的串不会参与精确替换（避免误伤正常文案），
    /// 仍会由 [`sanitize_error_text`] 的模式规则处理常见 token 形态。
    pub fn with_redacted_secret(mut self, secret: impl Into<String>) -> Self {
        let secret = secret.into();
        if !secret.is_empty() && !self.redacted_secrets.contains(&secret) {
            self.redacted_secrets.push(secret);
        }
        self
    }

    /// 注入本服务所有回合共用的工具注册表；不调用时为空表（不注册任何工具）。
    ///
    /// 需要审批的工具由每个回合自己的交互式审批门处理：模型请求审批后，当前用户通过
    /// `POST {sessions_path}/{id}/approvals/{tool_call_id}` 交付决定。
    pub fn with_tools(mut self, tools: Arc<ToolRegistry>) -> Self {
        self.tools = tools;
        self
    }

    /// 底层 Provider。
    pub fn provider(&self) -> &Arc<dyn Provider> {
        &self.provider
    }

    /// 底层 Provider 的只读、无密钥描述（供 Models 页面展示）。
    ///
    /// 描述只包含家族、协议、模型名、凭据是否配置、端点 origin 与是否支持探活；
    /// 不包含 API key、Authorization 头或带路径/query 的完整端点。
    pub fn provider_info(&self) -> ProviderInfo {
        self.provider.info()
    }

    /// 对底层 Provider 执行一次最小真实探活。
    ///
    /// 测试脚本/未实现探活的 Provider 返回 `Unsupported`；真实 OpenAI-compatible Provider
    /// 会发出一个短 Chat Completions 请求。调用方负责整体超时与并发闸门。
    pub async fn probe_provider(&self) -> ProviderProbeReport {
        self.provider.probe().await
    }

    /// 注入的工具注册表（默认空表）。
    pub fn tools(&self) -> &Arc<ToolRegistry> {
        &self.tools
    }

    /// 写入 `turns.model` 的模型名。
    pub fn model(&self) -> Option<&str> {
        self.model.as_deref()
    }

    /// 向匹配 `(user.tenant_id, user.id, session_id, tool_call_id)` 的未决审批票据交付决定。
    ///
    /// `arguments` 只对 `edit` 有意义且此时必须存在；`session_id`、`tool_call_id` 由调用方
    /// （HTTP 路由）从已验证的请求路径提供，票据的租户与用户来自已认证的 `user`。返回
    /// `true` 表示票据存在、等待者仍存活且决定已送达（票据随即被消费）；票据不存在、已被
    /// 消费/清理、属于其他作用域或等待者已退出时返回 `false`。
    ///
    /// 安全约束：本方法只交付进程内票据，不读写 SQLite。配有持久存储的回合，决定必须先由
    /// [`approvals_recovery::decide_persisted_approval`] 原子消费 `waiting_approval` 成功
    /// （`ApprovalDecisionOutcome::Decided`）后才能调用这里；store 返回 `NotFound` / `Expired`
    /// 时调用方不得回退到本方法，否则可能把已持久拒绝或已终结的审批重新批准给等待中的工具，
    /// 造成“持久拒绝但工具已执行”或双重决定。
    pub fn decide_approval(
        &self,
        user: &AuthUser,
        session_id: &str,
        tool_call_id: &str,
        decision: ApprovalDecision,
        arguments: Option<ApprovalArguments>,
        reason: Option<String>,
    ) -> bool {
        if decision == ApprovalDecision::Edit && arguments.is_none() {
            return false;
        }
        let mut approval = ToolApproval::with_decision(session_id, tool_call_id, decision);
        if let Some(arguments) = arguments {
            approval = approval.with_arguments(arguments);
        }
        if let Some(reason) = reason {
            approval = approval.with_reason(reason);
        }
        let key = ApprovalKey::new(
            TurnScope::new(user.tenant_id, &user.id, session_id),
            tool_call_id,
        );
        self.turns.deliver(&key, approval)
    }

    /// 撤销一张尚未消费的审批票据（审批记录已过期或决定无法交付时使用）。
    ///
    /// 只移除与 `(tenant, user, session, tool_call_id)` 匹配的等待者决定发送端；等待中的
    /// runtime 会收到等待者关闭错误并按 fail-closed 处理（不执行被审批的工具）。返回是否
    /// 确实移除了票据；票据已消费/清理或属于其他作用域时返回 `false`。
    pub fn discard_approval(&self, user: &AuthUser, session_id: &str, tool_call_id: &str) -> bool {
        self.turns.discard_approval(&ApprovalKey::new(
            TurnScope::new(user.tenant_id, &user.id, session_id),
            tool_call_id,
        ))
    }

    /// 取消当前用户在 `session_id` 下的 active 回合。
    ///
    /// 只按登记查找并触发其 `CancelHandle`；没有活动回合（或回合已结束并清理）返回 `false`。
    /// 同一用户同一会话同时最多只有一个 active 回合（新的并发回合请求返回 409），因此这里
    /// 命中的就是该作用域唯一的 active 回合；其他用户/租户/会话的回合受理不受影响。
    pub fn cancel_latest_turn(&self, user: &AuthUser, session_id: &str) -> bool {
        self.turns
            .cancel_latest(&TurnScope::new(user.tenant_id, &user.id, session_id))
    }

    /// 已注册的、需要精确脱敏的密钥（仅进程内使用；绝不由 HTTP 返回）。
    pub(crate) fn secrets(&self) -> &[String] {
        &self.redacted_secrets
    }

    /// 尝试为一个新回合登记 active 记录并创建只属于该回合的审批门。
    ///
    /// 返回的登记守卫在离开作用域时兜底清理；调用方在运行时结束后应显式调用
    /// [`TurnRegistration::finish`] 以尽早撤回登记与未决票据，并在落库收尾结束后释放登记
    /// 守卫（drop）以解除会话占用。
    ///
    /// 同一 `(tenant_id, user_id, session_id)` 已有 active 或正在收尾落库的回合时返回 `None`；
    /// 调用方据此返回 409，且不创建回合、不写消息/事件、不调用 Provider。
    fn begin_turn_with_persistence(
        &self,
        user: &AuthUser,
        session_id: &str,
        cancel: CancelHandle,
        approval_store: Option<Arc<SqliteStore>>,
        approval_ttl_ms: i64,
    ) -> Option<(TurnRegistration, Arc<TurnApprovalGate>)> {
        let scope = TurnScope::new(user.tenant_id, &user.id, session_id);
        let registration = self.turns.try_register_turn(scope.clone(), cancel)?;
        let gate = Arc::new(TurnApprovalGate {
            registry: Arc::clone(&self.turns),
            turn: registration.token(),
            scope,
            events: Arc::new(Mutex::new(None)),
            turn_id: Arc::new(OnceLock::new()),
            store: approval_store,
            approval_ttl_ms,
            #[cfg(test)]
            race_hook: OnceLock::new(),
        });
        Some((registration, gate))
    }

    /// 仅测试使用：不注入持久化存储，审批票据只存在进程内。
    #[cfg(test)]
    fn begin_turn(
        &self,
        user: &AuthUser,
        session_id: &str,
        cancel: CancelHandle,
    ) -> Option<(TurnRegistration, Arc<TurnApprovalGate>)> {
        self.begin_turn_with_persistence(user, session_id, cancel, None, 0)
    }
}

impl fmt::Debug for AgentService {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AgentService")
            .field("provider", &"<provider>")
            .field("model", &self.model)
            .field("redacted_secrets", &self.redacted_secrets.len())
            // 不打印工具定义或参数：参数/默认值可能含敏感信息。
            .field("tools", &"<registry>")
            .field("active_turns", &self.turns.active_count())
            .finish()
    }
}

/// 恒拒绝的审批门：供不接交互式审批的调用方 fail-closed 使用，任何审批请求都以错误结束。
///
/// 网关的 `turns` 路由使用每个回合自己的交互式审批门，不再使用本类型。
#[derive(Debug, Clone, Copy, Default)]
pub struct FailClosedApprovalGate;

impl ApprovalGate for FailClosedApprovalGate {
    fn request_approval(&self, _request: ApprovalRequest) -> ApprovalFuture<'_> {
        Box::pin(async { Err(ApprovalError::new(AGENT_APPROVAL_UNAVAILABLE_MESSAGE)) })
    }
}

/// 一个回合的归属键：租户 + 用户 + 会话。
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct TurnScope {
    tenant_id: i64,
    user_id: String,
    session_id: String,
}

impl TurnScope {
    fn new(tenant_id: i64, user_id: &str, session_id: &str) -> Self {
        Self {
            tenant_id,
            user_id: user_id.to_owned(),
            session_id: session_id.to_owned(),
        }
    }
}

/// 审批票据键：归属键再加 `tool_call_id`，即 `(tenant_id, user_id, session_id, tool_call_id)`。
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct ApprovalKey {
    scope: TurnScope,
    tool_call_id: String,
}

impl ApprovalKey {
    fn new(scope: TurnScope, tool_call_id: &str) -> Self {
        Self {
            scope,
            tool_call_id: tool_call_id.to_owned(),
        }
    }
}

/// 一张未决审批票据：所属回合的登记 token 与一次性决定发送端。
struct PendingApproval {
    turn: u64,
    sender: oneshot::Sender<ToolApproval>,
}

/// 登记表里的一个 active 回合：取消句柄与归属键。
struct ActiveTurn {
    token: u64,
    scope: TurnScope,
    cancel: CancelHandle,
}

/// [`TurnRegistry`] 的内部状态，只在短临界区内通过同步锁访问。
#[derive(Default)]
struct TurnRegistryState {
    next_token: u64,
    active: Vec<ActiveTurn>,
    /// 已被回合占用的作用域：从建回合前一直保留到消息/回合落库收尾结束（登记守卫 drop）。
    occupied: HashSet<TurnScope>,
    pending: HashMap<ApprovalKey, PendingApproval>,
}

/// [`AgentService`] 内的进程内登记表：active 回合与未决审批票据。
///
/// 所有状态由同步 `Mutex` 保护，锁内不做 `.await`。票据按四元组键隔离；清理时按回合 token
/// 精确匹配，旧回合的迟到清理不会删除或取消新回合的记录。
struct TurnRegistry {
    state: Mutex<TurnRegistryState>,
}

impl TurnRegistry {
    fn new() -> Self {
        Self {
            state: Mutex::new(TurnRegistryState::default()),
        }
    }

    fn lock(&self) -> MutexGuard<'_, TurnRegistryState> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// 原子占用作用域并登记一个新的 active 回合（token 单调递增，用于精确清理）。
    ///
    /// 同一作用域已有回合（active 或正在收尾落库）时不登记，返回 `None`。
    fn try_register_turn(
        self: &Arc<Self>,
        scope: TurnScope,
        cancel: CancelHandle,
    ) -> Option<TurnRegistration> {
        let mut state = self.lock();
        if state.occupied.contains(&scope) {
            return None;
        }
        state.occupied.insert(scope.clone());
        let token = state.next_token.wrapping_add(1);
        state.next_token = token;
        state.active.push(ActiveTurn {
            token,
            scope: scope.clone(),
            cancel,
        });
        drop(state);
        Some(TurnRegistration {
            registry: Arc::clone(self),
            token,
            scope,
        })
    }

    /// 为一回合的某个工具调用同步登记审批等待者；已有同键票据或回合已不 active 时失败。
    fn register_approval(
        &self,
        scope: &TurnScope,
        tool_call_id: &str,
        turn: u64,
    ) -> Result<oneshot::Receiver<ToolApproval>, &'static str> {
        let mut state = self.lock();
        let active = state
            .active
            .iter()
            .any(|entry| entry.token == turn && &entry.scope == scope);
        if !active {
            return Err(AGENT_APPROVAL_TURN_ENDED_MESSAGE);
        }
        let key = ApprovalKey::new(scope.clone(), tool_call_id);
        if state.pending.contains_key(&key) {
            return Err(AGENT_APPROVAL_ALREADY_PENDING_MESSAGE);
        }
        let (sender, receiver) = oneshot::channel();
        state.pending.insert(key, PendingApproval { turn, sender });
        Ok(receiver)
    }

    /// 移除仍属于 `turn` 的那张票据；票据已决定或被同键新回合覆盖时保持不动。
    fn remove_pending(&self, key: &ApprovalKey, turn: u64) {
        let mut state = self.lock();
        if state
            .pending
            .get(key)
            .is_some_and(|pending| pending.turn == turn)
        {
            state.pending.remove(key);
        }
    }

    /// 移除一个回合的 active 登记与它名下全部未决票据（按 token 精确匹配）。
    fn remove_turn(&self, token: u64) {
        let mut state = self.lock();
        state.active.retain(|entry| entry.token != token);
        state.pending.retain(|_, pending| pending.turn != token);
    }

    /// 收回一个回合的 active 登记、未决票据与会话占用（按 token 精确匹配，幂等）。
    fn release_turn(&self, token: u64, scope: &TurnScope) {
        let mut state = self.lock();
        state.active.retain(|entry| entry.token != token);
        state.pending.retain(|_, pending| pending.turn != token);
        state.occupied.remove(scope);
    }

    /// 取出并消费票据，把决定送给等待者；票据不存在或等待者已退出时返回 `false`。
    fn deliver(&self, key: &ApprovalKey, approval: ToolApproval) -> bool {
        let sender = {
            let mut state = self.lock();
            state.pending.remove(key).map(|pending| pending.sender)
        };
        sender.is_some_and(|sender| sender.send(approval).is_ok())
    }

    /// 移除并丢弃一张尚未消费的票据（不发送决定）；返回是否确实移除了票据。
    fn discard_approval(&self, key: &ApprovalKey) -> bool {
        let mut state = self.lock();
        state.pending.remove(key).is_some()
    }

    /// 取消归属键下最新注册的 active 回合。
    fn cancel_latest(&self, scope: &TurnScope) -> bool {
        let cancel = {
            let state = self.lock();
            state
                .active
                .iter()
                .rev()
                .find(|entry| &entry.scope == scope)
                .map(|entry| entry.cancel.clone())
        };
        match cancel {
            Some(cancel) => {
                cancel.cancel();
                true
            }
            None => false,
        }
    }

    fn active_count(&self) -> usize {
        self.lock().active.len()
    }
}

/// 一个回合的登记守卫：显式 [`TurnRegistration::finish`] 撤回 active 与票据，`Drop` 额外
/// 释放会话占用。
struct TurnRegistration {
    registry: Arc<TurnRegistry>,
    token: u64,
    scope: TurnScope,
}

impl TurnRegistration {
    fn token(&self) -> u64 {
        self.token
    }

    /// 撤回本回合的 active 登记与该回合名下的未决票据；重复调用与随后的 `Drop` 都无副作用。
    ///
    /// 会话占用仍然保留到登记的 guard 被 drop，确保落库收尾期间同一会话不能启动新回合。
    fn finish(&self) {
        self.registry.remove_turn(self.token);
    }
}

impl Drop for TurnRegistration {
    fn drop(&mut self) {
        self.registry.release_turn(self.token, &self.scope);
    }
}

/// 票据守卫：审批 Future 被丢弃（取消、事件发送失败或提前退出）时清掉自己登记的票据。
///
/// 只清“键相同且仍属于本回合 token”的票据，因此不会误删同键的新回合票据。
struct PendingTicket {
    registry: Arc<TurnRegistry>,
    key: ApprovalKey,
    turn: u64,
}

impl Drop for PendingTicket {
    fn drop(&mut self) {
        self.registry.remove_pending(&self.key, self.turn);
    }
}

/// 回合专属的交互式审批门：登记等待者后等待审批路由交付决定。
///
/// 门自身只持有本回合的归属键与登记 token，不共享任何其他用户/会话的票据。
struct TurnApprovalGate {
    registry: Arc<TurnRegistry>,
    turn: u64,
    scope: TurnScope,
    /// 本回合运行事件的发送端；由 `TurnTask::run` 创建事件通道后填入，运行时结束即清空
    /// （否则这个克隆会让事件通道永远不关闭）。
    events: Arc<Mutex<Option<mpsc::Sender<RunEvent>>>>,
    /// 本回合 id；由 `TurnTask::run` 在运行前填入，用于校验 MCP 审批请求。
    turn_id: Arc<OnceLock<String>>,
    /// 审批记录的 SQLite 存储；与回合/会话共用同一个库，非 SQLite 状态为 `None`。
    store: Option<Arc<SqliteStore>>,
    /// 审批等待的存活时长（毫秒），用于写 `expires_at`（与回合超时对齐）。
    approval_ttl_ms: i64,
    /// 测试专用钩子：在“内存票据已登记、`waiting_approval` 尚未落库”的窗口内运行，
    /// 用于确定性复现并发决定；生产构建不包含该字段。
    #[cfg(test)]
    race_hook: OnceLock<Arc<ApprovalRaceHook>>,
}

/// 测试钩子类型（仅 `cfg(test)`）：同步阻塞在内存票据登记与落库之间。
#[cfg(test)]
type ApprovalRaceHook = dyn Fn() + Send + Sync;

impl TurnApprovalGate {
    /// 在内存票据登记之后持久化一条 `waiting_approval` 记录（含原始参数与回合关联）。
    ///
    /// 写库失败时返回失败文案，调用方必须撤销已登记的票据并 fail-closed：不等待决定、
    /// 不执行工具。调用前票据必须已经登记，使任何已持久化的决定都有等待者可交付。
    fn persist_waiting(
        &self,
        tool_call_id: &str,
        tool_name: &str,
        arguments: &str,
    ) -> Result<(), String> {
        let Some(store) = &self.store else {
            return Ok(());
        };
        let Some(turn_id) = self.turn_id.get() else {
            return Err(AGENT_APPROVAL_UNAVAILABLE_MESSAGE.to_owned());
        };
        let now = chiron_store::now_ms();
        let expires_at = now.saturating_add(self.approval_ttl_ms.max(1));
        let scope = SessionScope::new(self.scope.user_id.clone(), self.scope.tenant_id);
        store
            .create_turn_approval_for(
                &scope,
                NewTurnApproval::new(
                    turn_id.clone(),
                    self.scope.session_id.clone(),
                    tool_call_id,
                    tool_name,
                    arguments,
                    expires_at,
                ),
            )
            .map(|_| ())
            .map_err(|error| {
                warn!(
                    turn_id = %turn_id,
                    tool_call = %tool_call_id,
                    %error,
                    "failed to persist the pending approval"
                );
                AGENT_APPROVAL_PERSIST_FAILED_MESSAGE.to_owned()
            })
    }
}

impl ApprovalGate for TurnApprovalGate {
    fn request_approval(&self, request: ApprovalRequest) -> ApprovalFuture<'_> {
        if request.session_id != self.scope.session_id {
            return Box::pin(async { Err(ApprovalError::new(AGENT_APPROVAL_UNAVAILABLE_MESSAGE)) });
        }
        // 先登记本回合的内存票据，再落 waiting_approval（含 tool_call_id、工具名、原始参数与
        // 回合关联）。顺序不能反过来：若先落库，并发的 decide 可能在票据登记前消费记录并交付
        // 失败（approve/edit 被 abandon、reject 已 completed），随后才登记的票据将无人决定，
        // 一直等到回合超时。
        let receiver =
            match self
                .registry
                .register_approval(&self.scope, &request.call.id, self.turn)
            {
                Ok(receiver) => receiver,
                Err(message) => {
                    // 票据尚未登记、也没有写库：回合已结束或同键已有票据时直接 fail-closed，
                    // 不触碰任何已有记录。
                    return Box::pin(async move { Err(ApprovalError::new(message)) });
                }
            };
        let ticket = PendingTicket {
            registry: Arc::clone(&self.registry),
            key: ApprovalKey::new(self.scope.clone(), &request.call.id),
            turn: self.turn,
        };
        // 落库前到达的 decide 在 store 看到 NotFound（404），不消费内存票据；票据保持等待，
        // 落库成功后重试即可正常交付。测试钩子只在“已登记、未落库”的窗口内阻塞。
        #[cfg(test)]
        {
            if let Some(hook) = self.race_hook.get() {
                hook();
            }
        }
        // 落库失败：撤销刚登记的票据（drop 守卫），返回错误让运行时 fail-closed，绝不等待
        // 或执行一个没有持久记录的审批。
        if let Err(message) = self.persist_waiting(
            &request.call.id,
            &request.call.name,
            &request.call.arguments,
        ) {
            drop(ticket);
            return Box::pin(async move { Err(ApprovalError::new(message)) });
        }
        Box::pin(async move {
            let _ticket = ticket;
            match receiver.await {
                Ok(approval) => Ok(approval),
                Err(_) => Err(ApprovalError::new(AGENT_APPROVAL_WAITER_CLOSED_MESSAGE)),
            }
        })
    }
}

/// 把引擎 MCP 适配层的逐次调用审批桥接到本回合现有的 Chat 审批票据流程。
///
/// - 票据键仍是 `(tenant_id, user_id, session_id, mcp_call_id)`，决定通过现有
///   `POST /v1/sessions/{id}/approvals/{tool_call_id}` 交付；
/// - 审批请求也会作为一条 `approval` 运行事件发到本回合的通道（落库并发布到 SSE），UI
///   因此能在 Chat 中看到 `use_mcp` 的具体能力与参数；
/// - 没有事件通道、回合 id 不匹配、票据已结束或决定不匹配时一律 fail-closed；
/// - `edit` 决定不被 MCP 适配层支持，按拒绝处理（绝不执行被编辑的参数）。
struct TurnMcpApprovalGate {
    turn: Arc<TurnApprovalGate>,
}

fn mcp_approval_unavailable() -> McpApprovalFuture<'static> {
    Box::pin(async {
        Err(McpApprovalError::new(
            "MCP approval is not available for this turn",
        ))
    })
}

impl McpApprovalGate for TurnMcpApprovalGate {
    fn request_approval(&self, request: McpApprovalRequest) -> McpApprovalFuture<'_> {
        let turn = &self.turn;
        if request.session_id != turn.scope.session_id {
            return mcp_approval_unavailable();
        }
        let Some(expected_turn_id) = turn.turn_id.get() else {
            return mcp_approval_unavailable();
        };
        if &request.turn_id != expected_turn_id {
            return mcp_approval_unavailable();
        }
        let events = turn
            .events
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        let Some(events) = events else {
            return mcp_approval_unavailable();
        };
        let arguments = serde_json::json!({
            "capability": request.capability,
            "arguments": Value::Object(request.arguments.clone()),
        })
        .to_string();
        let mut data = Map::new();
        data.insert("id".to_owned(), Value::String(request.call_id.clone()));
        data.insert(
            "name".to_owned(),
            Value::String(MCP_TOOL_PROXY_NAME.to_owned()),
        );
        data.insert("arguments".to_owned(), Value::String(arguments.clone()));
        let mut event = RunEvent::new(EventType::Approval, data);
        if let Some(turn_id) = turn.turn_id.get() {
            event = event.with_id(format!("{turn_id}:mcp:{}", request.call_id));
        }
        // 与 Chat 审批共用同一顺序：先登记本回合的内存票据，再持久化 waiting_approval
        // （工具名为代理名，参数为能力 + 原始参数），最后发送 approval 事件；任何提前失败
        // 都撤销票据并 fail-closed。
        let receiver =
            match turn
                .registry
                .register_approval(&turn.scope, &request.call_id, turn.turn)
            {
                Ok(receiver) => receiver,
                Err(_) => return mcp_approval_unavailable(),
            };
        let ticket = PendingTicket {
            registry: Arc::clone(&turn.registry),
            key: ApprovalKey::new(turn.scope.clone(), &request.call_id),
            turn: turn.turn,
        };
        #[cfg(test)]
        {
            if let Some(hook) = turn.race_hook.get() {
                hook();
            }
        }
        if let Err(message) =
            turn.persist_waiting(&request.call_id, MCP_TOOL_PROXY_NAME, &arguments)
        {
            // 落库失败：撤销刚登记的票据，绝不发送 approval 事件或等待决定。
            drop(ticket);
            return Box::pin(async move { Err(McpApprovalError::new(message)) });
        }
        let call_id = request.call_id;
        let session_id = request.session_id;
        Box::pin(async move {
            let _ticket = ticket;
            if events.send(event).await.is_err() {
                return Err(McpApprovalError::new(
                    "the approval event channel is closed",
                ));
            }
            let approval = match receiver.await {
                Ok(approval) => approval,
                Err(_) => {
                    return Err(McpApprovalError::new(
                        "the approval ticket was closed before a decision",
                    ));
                }
            };
            if approval.session_id != session_id || approval.tool_call_id != call_id {
                return Err(McpApprovalError::new(
                    "the approval does not match the pending MCP call",
                ));
            }
            match approval.effective_decision() {
                Some(ApprovalDecision::Approve) => Ok(McpApprovalDecision::Approve),
                Some(ApprovalDecision::Reject) => Ok(McpApprovalDecision::Reject {
                    reason: approval.reason.clone(),
                }),
                Some(ApprovalDecision::Edit) => Ok(McpApprovalDecision::Reject {
                    reason: Some(
                        "MCP approvals do not support edited arguments; the call was not executed"
                            .to_owned(),
                    ),
                }),
                None => Err(McpApprovalError::new("the approval has no decision")),
            }
        })
    }
}

/// `POST {sessions_path}/{id}/turns` 成功响应的 `data`（字段为 snake_case）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TurnResponse {
    /// 回合 id（`turn_...`）。
    pub turn_id: String,
    /// 终态：`completed` / `failed` / `cancelled`。
    pub status: TurnTerminalStatus,
    /// 本回合新生成并按落库顺序排列的 assistant / tool 消息。
    pub messages: Vec<MessageRecord>,
    /// 本回合累计输入 token 数。
    pub input_tokens: u64,
    /// 本回合累计输出 token 数。
    pub output_tokens: u64,
    /// 失败/超时取消时的脱敏、截断文案；正常完成为 `None`。
    pub error: Option<String>,
}

/// 回合执行对路由暴露的失败类别（决定 HTTP 状态码）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TurnFailure {
    /// 会话不存在或不在当前用户/租户范围内（404）。
    SessionNotFound,
    /// 会话没有任何 `user` 消息（400）。
    NoUserMessage,
    /// 同一 `(tenant, user, session)` 已有 active（或正在收尾）的回合（409）。
    TurnConflict,
    /// 未注入 Agent 服务（503）。
    AgentUnavailable,
    /// 默认模型 Provider 存在但当前不可用（例如凭据环境变量缺失，503）。
    ProviderUnavailable,
    /// 存储失败或执行任务异常（500）。
    StorageUnavailable,
}

/// 执行一个回合：校验会话与历史、建回合、调用运行时、落库并返回对外结果。
///
/// 仅当 [`AppState`] 由 SQLite 持久化状态构造且注入了 Provider 时才可用；会话与消息始终
/// 按 `user` 的 `id` + `tenant_id` 作用域读写。
pub(crate) async fn execute_turn(
    state: &AppState,
    user: &AuthUser,
    session_id: &str,
) -> Result<TurnResponse, TurnFailure> {
    execute_turn_with_profile(state, user, session_id, None).await
}

/// 一次 Agent Profile 运行对回合执行链的参数（除 `instructions` 外的 `model` / `tools` 也在此生效）。
///
/// - `instructions`：本次 run 专用的临时 system 指令；
/// - `model`：`Some` 且非空白时只使用该模型对应的 Provider；`None`/空白沿用默认 Provider；
/// - `tools`：非空时是本回合的工具名白名单（未知/未注册名字被忽略，不会因此报错）；空列表
///   表示不按 Profile 收窄工具集（仍受用户启停、角色/API Key 权限约束）。
#[derive(Debug, Clone, Default)]
pub(crate) struct TurnProfile {
    pub(crate) instructions: String,
    pub(crate) model: Option<String>,
    pub(crate) tools: Vec<String>,
}

/// 与 [`execute_turn`] 相同，但可额外前置一条**本次回合专用**的 system 指令（Agent Profile）。
///
/// `profile` 只来自当前认证用户自己拥有且已启用的 Agent Profile（由调用方在读取/校验后
/// 传入），其字段均为本次回合专用：
/// - `instructions`：临时 `ProviderMessage::System` 加到本次 Provider 请求最前面；不写入
///   `messages` 表、不改变会话历史，也不改变后续回合；
/// - `model`：非空时按该模型名选择 Provider（见 [`resolve_profile_provider`]），无匹配时
///   稳定失败且不静默换模型；`None`/空白沿用默认 Provider；
/// - `tools`：非空时作为本回合注册表级工具白名单，与用户插件启停偏好、角色/API Key 权限
///   取交集；**空列表不额外限制工具**（沿用产品既有“未配置即全部启用工具”的行为）。
///
/// 为 `None` 时行为与 [`execute_turn`] 完全一致。Skills 上下文仍按原逻辑注入。
pub(crate) async fn execute_turn_with_profile(
    state: &AppState,
    user: &AuthUser,
    session_id: &str,
    profile: Option<&TurnProfile>,
) -> Result<TurnResponse, TurnFailure> {
    let store = state.session_store();
    let history = match store.try_list_agent_messages(user, session_id) {
        MessageOutcome::Ok(list) => list,
        MessageOutcome::NotFound => return Err(TurnFailure::SessionNotFound),
        MessageOutcome::Unavailable => return Err(TurnFailure::StorageUnavailable),
    };
    // 没有 user 消息的会话（例如只有 system/assistant 记录）不构成一次对话回合。
    if !history
        .iter()
        .any(|message| message.role == MESSAGE_ROLE_USER)
    {
        return Err(TurnFailure::NoUserMessage);
    }
    let Some(agent) = state.agent().cloned() else {
        return Err(TurnFailure::AgentUnavailable);
    };
    // 在占用会话 / 创建回合之前构造 Provider 消息并注入 Skills 上下文：技能存储失败时
    // fail-closed 返回错误，但不会留下一条无人收尾的 running 回合。
    let mut provider_messages = provider_messages_from_history(&history);
    // Skills 上下文（真实生效的最小接缝）：按当前认证用户的 `id` + `tenant_id` 读取已启用技能，
    // 作为一条**临时** System 消息前置到本次 Provider 请求；不写入 `messages` 表，不改变历史。
    // `history_len` 在插入后取值，因此写回的新消息切片仍然只包含运行时新生成的消息。
    // 存储不可用/损坏时 fail-closed：不让回合在缺少技能上下文的情况下继续。
    if let Some(skills) = state.skills_store() {
        match skills.try_skill_context_for_turn(user) {
            crate::skills::SkillOutcome::Success(Some(context)) => {
                provider_messages.insert(0, ProviderMessage::System(context));
            }
            crate::skills::SkillOutcome::Success(None) => {}
            crate::skills::SkillOutcome::Unavailable
            | crate::skills::SkillOutcome::Invalid
            | crate::skills::SkillOutcome::NotFound
            | crate::skills::SkillOutcome::Conflict => {
                return Err(TurnFailure::StorageUnavailable);
            }
        }
    }
    // Agent Profile 的系统指令（真实生效的最小接缝）：只针对本次 run 调用，放在最前面，
    // 作为临时 System 消息交给 Provider；不落库、不覆盖 Skills 上下文，也不影响普通 Chat 回合。
    if let Some(instructions) = profile.map(|profile| profile.instructions.as_str()) {
        provider_messages.insert(0, ProviderMessage::System(instructions.to_owned()));
    }
    // 工具启停（按当前认证用户 + 租户）：只构建本回合使用的过滤后注册表。被停用的工具
    // 既不暴露给模型，也不能被运行时解析执行（纵深防御）；偏好存储读取失败时 fail-closed，
    // 不在缺少用户工具设置的情况下以“全部启用”继续。
    let disabled_tools = match crate::plugins::disabled_tool_names(state, user) {
        Ok(names) => names,
        Err(()) => return Err(TurnFailure::StorageUnavailable),
    };
    // Agent Profile 的工具白名单：非空时只保留名单内且实际注册的工具；空名单表示不按
    // Profile 收窄（保持“未配置工具 = 沿用运行时全部可用工具”的既有产品行为）。名单里的
    // 未知/未注册名字不会凭空注册工具，也不会让回合失败。
    let profile_tool_names: Option<HashSet<&str>> = profile
        .map(|profile| profile.tools.iter().map(String::as_str).collect())
        .filter(|names: &HashSet<&str>| !names.is_empty());
    // 核心工具包（shell_exec / web_fetch / git_status / git_diff / 后台作业）只在本回合
    // 有工作区时装配：默认开启，`web_fetch` 等按工具名沿用上面的用户启停过滤。工具注册表
    // 每回合新建，因此 JobManager 也随回合隔离，回合结束后未终止的后台进程树被清理。
    // `shell_exec`、`run_in_background`、`job_kill` 在注册时标记为需要审批，仍由本回合的
    // ApprovalGate 在真正执行前逐个处理；只读工具才可能被运行时并发调度。
    let base_tools: ToolRegistry = match state.workspace() {
        Some(workspace) => {
            let core_tools = chiron_engine::tools::new_tool_registry(Arc::clone(workspace));
            agent
                .tools()
                .merged_with(&core_tools)
                .excluding(disabled_tools.iter().map(String::as_str))
        }
        None => agent
            .tools()
            .excluding(disabled_tools.iter().map(String::as_str)),
    };
    // 运行时 Provider 选择（每次回合开始时读取）：
    // - Profile 未指定 `model`：部署级注册表中启用中的默认 Provider 覆盖旧环境变量 Provider；
    //   没有默认时回退到 AgentService 注入的旧 Provider；
    // - Profile 指定 `model`：只使用模型名匹配的启用 Provider（指定模型覆盖记录的
    //   default_model）；未指定模型的默认 Provider 不会静默顶替；旧 Provider 只有在其配置
    //   模型就是该模型名时才算匹配；
    // - 读取失败、匹配 Provider 构造失败或没有任何匹配都 fail-closed，不静默换模型。
    let profile_model = profile
        .and_then(|profile| profile.model.as_deref())
        .map(str::trim)
        .filter(|model| !model.is_empty());
    let selected_provider = match resolve_profile_provider(state, &agent, profile_model) {
        Ok(selected) => selected,
        Err(ProviderResolveError::Store) => return Err(TurnFailure::StorageUnavailable),
        Err(ProviderResolveError::Provider(_)) | Err(ProviderResolveError::NoProviderForModel) => {
            warn!("model provider is unavailable for this turn; turn cannot use a provider");
            return Err(TurnFailure::ProviderUnavailable);
        }
    };
    if selected_provider.is_none() && !agent.has_fallback_provider() {
        // 既没有已注册的默认 Provider，也没有启动期环境变量 Provider：与未注入 Agent
        // 保持相同的 503 语义，不创建回合记录/消息。
        return Err(TurnFailure::AgentUnavailable);
    }
    let turn_model = match profile_model {
        Some(model) => Some(model.to_owned()),
        None => selected_provider
            .as_ref()
            .map(|selected| selected.model.clone())
            .or_else(|| agent.model().map(str::to_owned)),
    };
    let runtime_provider: Arc<dyn Provider> = match &selected_provider {
        Some(selected) => Arc::clone(&selected.provider),
        None => Arc::clone(agent.provider()),
    };
    let mut turn_secrets = agent.secrets().to_vec();
    if let Some(selected) = &selected_provider {
        for secret in &selected.redacted_secrets {
            if !turn_secrets.contains(secret) {
                turn_secrets.push(secret.clone());
            }
        }
    }
    let history_len = provider_messages.len();
    // 原子占用会话（active 登记 + 会话占用）：已有 active 或收尾中的回合时立即 409，不创建
    // 回合、不写消息/事件、不调用 Provider。后续任何提前返回都会 drop 守卫并释放占用。
    let cancel = CancelHandle::new();
    // 审批记录与回合/会话共用同一个 SQLite 库（AppState 只对 SQLite 持久化状态注入该存储）。
    let approval_store = state.settings_store().cloned();
    let approval_store_for_cleanup = approval_store.clone();
    // 审批等待的 `expires_at` 与回合超时对齐：超时后 turn 以 cancelled 收尾，等待中的审批
    // 同时被标为 expired（不执行工具）。
    let approval_ttl_ms = {
        let timeout = state
            .runtime_settings()
            .read()
            .map(|settings| settings.turn_timeout())
            .unwrap_or(state.config().turn_timeout);
        i64::try_from(timeout.as_millis())
            .unwrap_or(i64::MAX)
            .max(1)
    };
    let Some((turn_registration, turn_approval_gate)) = agent.begin_turn_with_persistence(
        user,
        session_id,
        cancel.clone(),
        approval_store,
        approval_ttl_ms,
    ) else {
        return Err(TurnFailure::TurnConflict);
    };
    let turn_id = prefixed_id(TURN_ID_PREFIX);
    // MCP 回合接线：按当前租户配置与用户工具启停偏好构造显式白名单；McpApprovalGate 桥接
    // 到本回合的 Chat 审批票据。没有启用中的 server 时不注册 use_mcp、不启动进程。
    let mcp_gate: Arc<dyn McpApprovalGate> = Arc::new(TurnMcpApprovalGate {
        turn: Arc::clone(&turn_approval_gate),
    });
    // Profile 的工具白名单若是非空且不含 `use_mcp`，连 MCP 工具片段都不装配（不探测/启动
    // MCP 服务进程）；空名单或含 `use_mcp` 时保持既有 MCP 路径。
    let profile_allows_mcp = profile_tool_names
        .as_ref()
        .is_none_or(|allowed| allowed.contains(MCP_TOOL_PROXY_NAME));
    let prepared_mcp = if profile_allows_mcp {
        match crate::mcp_plugins::prepare_turn_mcp(state, user, &disabled_tools, mcp_gate) {
            Ok(prepared) => prepared,
            Err(()) => return Err(TurnFailure::StorageUnavailable),
        }
    } else {
        None
    };
    let turn_tools = match &prepared_mcp {
        Some(prepared) => base_tools.merged_with(&prepared.registry),
        None => base_tools,
    };
    // 白名单在最终合并结果上过滤：核心工具、注入注册表工具与 MCP 工具一视同仁；被过滤的
    // 工具既不出现在 Provider 的 tools 定义中，也不能被运行时解析执行（模型硬调用会得到
    // `unknown tool` 错误结果）。用户停用（上面已排除）与 Profile 白名单因此天然取交集。
    let turn_tools = match &profile_tool_names {
        Some(allowed) => {
            let excluded: Vec<String> = turn_tools
                .definitions()
                .into_iter()
                .map(|definition| definition.name)
                .filter(|name| !allowed.contains(name.as_str()))
                .collect();
            turn_tools.excluding(excluded.iter().map(String::as_str))
        }
        None => turn_tools,
    };
    let turn_tools = Arc::new(turn_tools);
    let mcp_cleanup = prepared_mcp.map(|prepared| prepared.cleanup);
    match store.try_create_turn(user, session_id, &turn_id, turn_model.as_deref()) {
        MessageOutcome::Ok(()) => {}
        // 登记守卫随函数返回被 drop，释放会话占用。
        MessageOutcome::NotFound => return Err(TurnFailure::SessionNotFound),
        MessageOutcome::Unavailable => return Err(TurnFailure::StorageUnavailable),
    }

    let failure_turn_id = turn_id.clone();
    let task = TurnTask {
        state: state.clone(),
        user: user.clone(),
        session_id: session_id.to_owned(),
        turn_id,
        tools: turn_tools,
        provider: runtime_provider,
        redacted_secrets: turn_secrets,
        provider_messages,
        history_len,
        cancel,
        turn_registration,
        approval_gate: turn_approval_gate,
        mcp: mcp_cleanup,
    };
    // 在独立任务里跑完整个回合与落库：HTTP 处理器被丢弃（连接中断/超时）时回合仍会收尾，
    // 不会把 running 回合留在库里。
    match tokio::spawn(task.run()).await {
        Ok(result) => result,
        Err(error) => {
            error!(%error, "agent turn task failed");
            // 任务 panic/被取消时也尽力把回合收成 failed，避免留下 running 回合。
            let finish = TurnFinish {
                status: TurnTerminalStatus::Failed,
                error: Some(AGENT_RUNTIME_FAILURE_MESSAGE),
                input_tokens: 0,
                output_tokens: 0,
            };
            match state
                .session_store()
                .try_finish_turn(user, session_id, &failure_turn_id, &finish)
            {
                MessageOutcome::Ok(()) => {}
                MessageOutcome::NotFound | MessageOutcome::Unavailable => {
                    error!(
                        turn_id = %failure_turn_id,
                        "failed to mark an interrupted turn as failed"
                    );
                }
            }
            // 任务异常退出时同样把本回合遗留的等待/执行中审批收敛为 failed，避免被误当作
            // 可恢复的审批（重启恢复也会兜底标成 expired，绝不重放）。
            if let Some(approval_store) = approval_store_for_cleanup.as_ref() {
                let scope = SessionScope::new(user.id.clone(), user.tenant_id);
                if let Err(error) = approval_store.finish_turn_approvals_for(
                    &scope,
                    session_id,
                    &failure_turn_id,
                    ApprovalTurnOutcome::Failed,
                ) {
                    warn!(
                        turn_id = %failure_turn_id,
                        %error,
                        "failed to finalize approval records of an interrupted turn"
                    );
                }
            }
            Err(TurnFailure::StorageUnavailable)
        }
    }
}

struct TurnTask {
    state: AppState,
    user: AuthUser,
    session_id: String,
    turn_id: String,
    /// 本回合已按当前用户偏好排除停用工具的注册表。
    tools: Arc<ToolRegistry>,
    /// 本回合实际使用的 Provider（注册表默认或旧环境变量 Provider）。
    provider: Arc<dyn Provider>,
    /// 本回合需要脱敏的密钥（旧 Provider + 注册表默认 Provider）。
    redacted_secrets: Vec<String>,
    provider_messages: Vec<ProviderMessage>,
    history_len: usize,
    cancel: CancelHandle,
    turn_registration: TurnRegistration,
    approval_gate: Arc<TurnApprovalGate>,
    /// 本回合的 MCP 清理句柄（仅当注册了 use_mcp 时存在）。
    mcp: Option<crate::mcp_plugins::McpTurnCleanup>,
}

impl TurnTask {
    async fn run(self) -> Result<TurnResponse, TurnFailure> {
        let Self {
            state,
            user,
            session_id,
            turn_id,
            tools,
            provider,
            redacted_secrets: secrets,
            provider_messages,
            history_len,
            cancel,
            turn_registration,
            approval_gate,
            mut mcp,
        } = self;

        // 审批记录存储与回合/会话共用同一个 SQLite 库；非 SQLite 状态为 None（不落库）。
        let approval_store = state.settings_store().cloned();
        let timed_out = Arc::new(AtomicBool::new(false));
        let timer = {
            let cancel = cancel.clone();
            let timed_out = Arc::clone(&timed_out);
            let timeout = state
                .runtime_settings()
                .read()
                .map(|settings| settings.turn_timeout())
                .unwrap_or(state.config().turn_timeout);
            tokio::spawn(async move {
                tokio::time::sleep(timeout).await;
                timed_out.store(true, Ordering::SeqCst);
                cancel.cancel();
            })
        };

        let (events_tx, mut events_rx) = mpsc::channel::<RunEvent>(AGENT_EVENT_CHANNEL_CAPACITY);
        // 本回合的 MCP 逐次审批会把 approval 事件发到同一个事件通道；通道与回合 id 必须在
        // 运行时开始执行工具前就绪，否则 MCP 审批门 fail-closed。
        *approval_gate
            .events
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(events_tx.clone());
        let _ = approval_gate.turn_id.set(turn_id.clone());
        // 上下文预算策略在回合启动时从真实运行时设置读取一次（热键：管理端更新后对后续
        // 回合生效）；默认不限额。读取锁只在本行持有，不跨 await；锁中毒时回退到启动配置
        // 的同名字段，而不是悄悄变成“不限额”以外的东西。
        let context_policy = state
            .runtime_settings()
            .read()
            .map(|settings| settings.context_policy().clone())
            .unwrap_or_else(|_| state.config().context_policy.clone());
        let runtime = AgentRuntime::new(
            provider,
            tools,
            approval_gate.clone() as Arc<dyn ApprovalGate>,
        )
        .with_context_policy(context_policy);
        let store = state.session_store().clone();

        let run = {
            let cancel = cancel.clone();
            let session_id = session_id.clone();
            let turn_id = turn_id.clone();
            let events_slot = Arc::clone(&approval_gate.events);
            async move {
                let outcome = runtime
                    .run_turn(
                        TurnRequest {
                            session_id,
                            turn_id,
                            messages: provider_messages,
                        },
                        &events_tx,
                        &cancel,
                    )
                    .await;
                // 运行时已结束，不再需要额外的发送端克隆；清空后关闭通道，事件消费者才能退出。
                *events_slot
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
                // 关闭事件通道，让消费者在运行时结束（含返回错误）后读到 `None` 并退出。
                drop(events_tx);
                outcome
            }
        };
        // 事件消费者与 runtime 并发（`join!`）：runtime 的 mpsc 背压由消费者持续 drain 释放；
        // 每成功落库一条事件后立即发布，不等待整个回合结束。存储失败时取消 runtime 并丢弃
        // 接收端，避免失败后继续发布，也避免 runtime 卡在发送上。
        let drain = {
            let store = Arc::clone(&store);
            let event_bus = state.event_bus().clone();
            let user = user.clone();
            let session_id = session_id.clone();
            let turn_id = turn_id.clone();
            let secrets = secrets.clone();
            let cancel = cancel.clone();
            let approval_store = approval_store.clone();
            async move {
                let mut storage_failed = false;
                while let Some(event) = events_rx.recv().await {
                    let event = sanitize_run_event(event, &secrets);
                    let kind = event.r#type.as_str().to_owned();
                    // 先转成 `Value` 再序列化：对象键顺序与 store 落库时的再序列化一致，事件
                    // 总线负载与 `run_events.payload` 因此逐字节相同。
                    let payload = match serde_json::to_value(&event)
                        .and_then(|value| serde_json::to_string(&value))
                    {
                        Ok(payload) => redact_registered_secrets(&payload, &secrets),
                        Err(error) => {
                            error!(%error, turn_id = %turn_id, "failed to serialize run event");
                            storage_failed = true;
                            cancel.cancel();
                            break;
                        }
                    };
                    match store.try_append_run_event(&user, &session_id, &turn_id, &kind, &payload)
                    {
                        MessageOutcome::Ok(()) => {
                            finish_tool_approval_from_event(
                                approval_store.as_deref(),
                                &user,
                                &session_id,
                                &turn_id,
                                &event,
                            );
                            event_bus.publish(EventScope::for_session(&user, &session_id), payload);
                        }
                        MessageOutcome::NotFound | MessageOutcome::Unavailable => {
                            error!(turn_id = %turn_id, "failed to persist run event");
                            storage_failed = true;
                            cancel.cancel();
                            break;
                        }
                    }
                }
                storage_failed
            }
        };
        let (outcome, event_storage_failed) = tokio::join!(run, drain);
        timer.abort();
        // 回合结束后显式关闭本回合的 MCP 子进程（等待退出/回收），再把缓冲的 MCP 审计事件
        // （仅元数据）写入现有 audit_events 表。失败路径也会走到这里；Drop 另有 shutdown 兜底。
        if let Some(cleanup) = mcp.as_mut() {
            cleanup
                .finish(state.mcp_server_store().map(|store| store.as_ref()))
                .await;
        }
        // runtime 已经结束（完成/失败/取消），终态不再可改变：先撤回 active 登记与未决票据，
        // 再做消息/回合落库。这样取消路由不会在终态已定时仍报告 cancelled，也不会把旧票据
        // 带到下一个回合。
        turn_registration.finish();

        let (status, usage, error_text, new_messages) = match outcome {
            Ok(outcome) => {
                let status = match outcome.status {
                    TurnStatus::Completed => TurnTerminalStatus::Completed,
                    TurnStatus::Failed => TurnTerminalStatus::Failed,
                    TurnStatus::Cancelled => TurnTerminalStatus::Cancelled,
                };
                let error_text = match status {
                    TurnTerminalStatus::Completed => None,
                    TurnTerminalStatus::Failed => Some(sanitize_error_text(
                        outcome
                            .error
                            .as_ref()
                            .map_or(AGENT_FAILED_FALLBACK_MESSAGE, |payload| {
                                payload.message.as_str()
                            }),
                        &secrets,
                    )),
                    TurnTerminalStatus::Cancelled => timed_out
                        .load(Ordering::SeqCst)
                        .then(|| AGENT_TURN_TIMED_OUT_MESSAGE.to_owned()),
                };
                let new_messages = new_turn_messages(status, &outcome.messages, history_len);
                (status, outcome.usage, error_text, new_messages)
            }
            Err(error) => {
                if !event_storage_failed {
                    error!(%error, "agent runtime could not deliver turn events");
                }
                (
                    TurnTerminalStatus::Failed,
                    Usage::default(),
                    Some(AGENT_RUNTIME_FAILURE_MESSAGE.to_owned()),
                    Vec::new(),
                )
            }
        };

        let mut storage_failed = event_storage_failed;

        // 新生成的 assistant / tool 消息按运行时顺序逐条落库（附带回放用 metadata），
        // seq 由存储层分配。
        let mut persisted_messages = Vec::new();
        for message in new_messages {
            let metadata = provider_message_metadata(&message);
            let (role, content) = match message {
                ProviderMessage::Assistant { content, .. } => {
                    (AgentMessageRole::Assistant, content)
                }
                ProviderMessage::Tool { content, .. } => (AgentMessageRole::Tool, content),
                _ => continue,
            };
            match store.try_append_agent_message_with_metadata(
                &user,
                &session_id,
                role,
                &content,
                metadata.as_deref(),
            ) {
                MessageOutcome::Ok(record) => persisted_messages.push(record),
                MessageOutcome::NotFound | MessageOutcome::Unavailable => {
                    error!(turn_id = %turn_id, "failed to persist turn message");
                    storage_failed = true;
                    break;
                }
            }
        }

        // 兜底：任何中途失败都把回合标成 failed；正常路径写入真实终态。
        let final_status = if storage_failed {
            TurnTerminalStatus::Failed
        } else {
            status
        };
        let final_error = if storage_failed {
            Some(AGENT_STORAGE_FAILURE_MESSAGE.to_owned())
        } else {
            error_text
        };
        let finish = TurnFinish {
            status: final_status,
            error: final_error.as_deref(),
            input_tokens: usage.input_tokens,
            output_tokens: usage.output_tokens,
        };
        match store.try_finish_turn(&user, &session_id, &turn_id, &finish) {
            MessageOutcome::Ok(()) => {}
            MessageOutcome::NotFound | MessageOutcome::Unavailable => {
                error!(turn_id = %turn_id, "failed to finish turn");
                return Err(TurnFailure::StorageUnavailable);
            }
        }
        // 回合终态确定后收敛本回合遗留的审批记录：waiting_approval 不再可决定（expired /
        // cancelled），running 随回合终态收敛；不重放、不恢复任何工具调用。落库失败只记录
        // 服务端日志，下次启动恢复会把这些记录标为 expired。
        if let Some(store) = approval_store.as_ref() {
            let scope = SessionScope::new(user.id.clone(), user.tenant_id);
            let outcome = match final_status {
                TurnTerminalStatus::Completed => ApprovalTurnOutcome::Completed,
                TurnTerminalStatus::Failed => ApprovalTurnOutcome::Failed,
                TurnTerminalStatus::Cancelled => {
                    if timed_out.load(Ordering::SeqCst) {
                        ApprovalTurnOutcome::TimedOut
                    } else {
                        ApprovalTurnOutcome::Cancelled
                    }
                }
            };
            if let Err(error) =
                store.finish_turn_approvals_for(&scope, &session_id, &turn_id, outcome)
            {
                error!(turn_id = %turn_id, %error, "failed to finalize turn approval records");
            }
        }
        if storage_failed {
            return Err(TurnFailure::StorageUnavailable);
        }

        Ok(TurnResponse {
            turn_id,
            status: final_status,
            messages: persisted_messages,
            input_tokens: usage.input_tokens,
            output_tokens: usage.output_tokens,
            error: final_error,
        })
    }
}

/// 把一条已成功落库的 `tool_result` 事件映射到审批记录：`running` → `completed` / `failed`。
///
/// 只处理当前回合、当前 `tool_call_id` 且仍为 `running` 的记录（reject 已直接 completed，
/// 等待中的记录不会因此改变）；非审批工具的结果事件是空操作。
fn finish_tool_approval_from_event(
    store: Option<&SqliteStore>,
    user: &AuthUser,
    session_id: &str,
    turn_id: &str,
    event: &RunEvent,
) {
    let Some(store) = store else {
        return;
    };
    if event.r#type != EventType::ToolResult {
        return;
    }
    let Some(tool_call_id) = event.data.get("id").and_then(Value::as_str) else {
        return;
    };
    let failed = event
        .data
        .get("error")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let scope = SessionScope::new(user.id.clone(), user.tenant_id);
    if let Err(error) =
        store.finish_turn_approval_tool_for(&scope, session_id, turn_id, tool_call_id, failed)
    {
        warn!(
            turn_id = %turn_id,
            tool_call = %tool_call_id,
            %error,
            "failed to record the approval tool result"
        );
    }
}

/// 生成一条运行时消息要写入 `messages.metadata` 的 JSON 文本。
///
/// 只有带工具调用的 assistant（`tool_calls`：`id` / `name` / `arguments`）与 tool 消息
/// （`tool_call_id` / `is_error`）会写入元数据；普通 user / assistant / system 消息与没有
/// 工具调用的 assistant 返回 `None`，不写空对象或无效元数据。序列化失败（理论上不会发生）
/// 按 `None` 处理，不 panic。
fn provider_message_metadata(message: &ProviderMessage) -> Option<String> {
    match message {
        ProviderMessage::Assistant { tool_calls, .. } if !tool_calls.is_empty() => {
            let metadata = AssistantToolCallsMetadata {
                tool_calls: tool_calls
                    .iter()
                    .map(|call| MessageToolCall {
                        id: call.id.clone(),
                        name: call.name.clone(),
                        arguments: call.arguments.clone(),
                    })
                    .collect(),
            };
            serde_json::to_string(&metadata).ok()
        }
        ProviderMessage::Tool {
            tool_call_id,
            is_error,
            ..
        } => serde_json::to_string(&ToolResultMetadata {
            tool_call_id: tool_call_id.clone(),
            is_error: *is_error,
        })
        .ok(),
        _ => None,
    }
}

/// 把持久化历史（含内部 metadata）映射为 Provider 消息。
///
/// 映射与有损回退规则见模块文档：assistant 恢复 `tool_calls`（`id` / `name` / `arguments`），
/// tool 恢复 `tool_call_id` / `is_error`；旧消息（无 metadata）安全回退为空 `tool_calls`、
/// 消息 id 作为 `tool_call_id`、`is_error = false`；非法 metadata 记录不含正文/参数/元数据
/// 内容的 warn 后按同样的安全默认值处理。空正文且无工具调用的 assistant 与未知角色被跳过。
fn provider_messages_from_history(history: &[AgentMessageRecord]) -> Vec<ProviderMessage> {
    let mut messages = Vec::with_capacity(history.len());
    for message in history {
        match message.role.as_str() {
            MESSAGE_ROLE_USER => messages.push(ProviderMessage::User(message.content.clone())),
            MESSAGE_ROLE_ASSISTANT => {
                let tool_calls =
                    match parse_assistant_tool_calls(&message.role, message.metadata.as_deref()) {
                        Some(tool_calls) => tool_calls
                            .into_iter()
                            .map(|call| ToolCall::new(call.id, call.name, call.arguments))
                            .collect(),
                        None => {
                            if message
                                .metadata
                                .as_deref()
                                .is_some_and(|raw| !raw.trim().is_empty())
                            {
                                warn!(
                                    message_id = %message.id,
                                    seq = message.seq,
                                    "ignoring invalid assistant metadata in provider history"
                                );
                            }
                            Vec::new()
                        }
                    };
                if message.content.is_empty() && tool_calls.is_empty() {
                    warn!(
                        message_id = %message.id,
                        seq = message.seq,
                        "skipping empty assistant message in provider history"
                    );
                    continue;
                }
                messages.push(ProviderMessage::Assistant {
                    content: message.content.clone(),
                    tool_calls,
                });
            }
            MESSAGE_ROLE_SYSTEM => messages.push(ProviderMessage::System(message.content.clone())),
            MESSAGE_ROLE_TOOL => {
                let (tool_call_id, is_error) =
                    match parse_tool_result(&message.role, message.metadata.as_deref()) {
                        Some(fields) => fields,
                        None => {
                            if message
                                .metadata
                                .as_deref()
                                .is_some_and(|raw| !raw.trim().is_empty())
                            {
                                warn!(
                                    message_id = %message.id,
                                    seq = message.seq,
                                    "ignoring invalid tool metadata in provider history"
                                );
                            }
                            (message.id.clone(), false)
                        }
                    };
                messages.push(ProviderMessage::Tool {
                    tool_call_id,
                    content: message.content.clone(),
                    is_error,
                });
            }
            _ => warn!(
                message_id = %message.id,
                seq = message.seq,
                "skipping message with unsupported role in provider history"
            ),
        }
    }
    messages
}

/// 本回合新生成的消息（跳过运行时回传的初始上下文）。
///
/// 失败/取消时，如果最后一条是当前失败步骤产生的 assistant 文本（无 `tool_calls`），
/// 则把它视为未完成输出而不落成消息；已完成的工具步消息与失败步骤之后的工具消息保留。
fn new_turn_messages(
    status: TurnTerminalStatus,
    messages: &[ProviderMessage],
    history_len: usize,
) -> Vec<ProviderMessage> {
    let mut generated = messages
        .get(history_len..)
        .map(<[ProviderMessage]>::to_vec)
        .unwrap_or_default();
    let drops_partial_assistant = status != TurnTerminalStatus::Completed
        && matches!(
            generated.last(),
            Some(ProviderMessage::Assistant { tool_calls, .. }) if tool_calls.is_empty()
        );
    if drops_partial_assistant {
        generated.pop();
    }
    generated
}

/// 脱敏并截断一段失败文案：优先替换已注册密钥，再替换 `Bearer <token>`、`sk-...` 形态的
/// token 与 `api_key=...` 形式的赋值，最后按 UTF-8 字符边界截断到 [`AGENT_ERROR_MAX_BYTES`]。
pub fn sanitize_error_text(raw: &str, secrets: &[String]) -> String {
    let redacted = redact_registered_secrets(raw, secrets);
    let redacted = redact_bearer_tokens(&redacted);
    let redacted = redact_sk_tokens(&redacted);
    let redacted = redact_api_key_assignments(&redacted);
    truncate_redacted(redacted.trim(), AGENT_ERROR_MAX_BYTES)
}

/// 只做已注册密钥的精确替换（其他内容保持不变）。
fn redact_registered_secrets(text: &str, secrets: &[String]) -> String {
    let mut out = text.to_owned();
    for secret in secrets {
        if secret.len() >= MIN_REDACTED_SECRET_BYTES && out.contains(secret.as_str()) {
            out = out.replace(secret.as_str(), AGENT_REDACTED_VALUE);
        }
    }
    out
}

/// 把 `Bearer <token>` 里的 token 替换为占位符（大小写不敏感匹配 `Bearer`）。
fn redact_bearer_tokens(text: &str) -> String {
    let lower = text.to_ascii_lowercase();
    let mut out = String::with_capacity(text.len());
    let mut cursor = 0;
    let mut search = 0;
    while search < lower.len() {
        let Some(offset) = lower[search..].find("bearer") else {
            break;
        };
        let start = search + offset;
        let after = start + "bearer".len();
        let boundary_before = text[..start]
            .chars()
            .next_back()
            .is_none_or(|ch| !(ch.is_ascii_alphanumeric() || ch == '_'));
        let mut token_start = after;
        while let Some(ch) = text[token_start..].chars().next() {
            if ch.is_whitespace() {
                token_start += ch.len_utf8();
            } else {
                break;
            }
        }
        let separated = token_start > after;
        let token_end = token_start
            + text[token_start..]
                .chars()
                .take_while(|ch| !ch.is_whitespace())
                .map(char::len_utf8)
                .sum::<usize>();
        if boundary_before && separated && token_end > token_start {
            out.push_str(&text[cursor..token_start]);
            out.push_str(AGENT_REDACTED_VALUE);
            cursor = token_end;
            search = token_end;
        } else {
            search = after;
        }
    }
    out.push_str(&text[cursor..]);
    out
}

/// 把独立的 `sk-` 形态 token（如 `sk-proj-...`）替换为占位符。
fn redact_sk_tokens(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    let mut index = 0;
    while index < chars.len() {
        let boundary_before =
            index == 0 || !(chars[index - 1].is_ascii_alphanumeric() || chars[index - 1] == '_');
        let is_sk_token = chars[index].eq_ignore_ascii_case(&'s')
            && chars
                .get(index + 1)
                .is_some_and(|ch| ch.eq_ignore_ascii_case(&'k'))
            && chars.get(index + 2) == Some(&'-');
        if boundary_before && is_sk_token {
            let mut end = index + 3;
            while end < chars.len()
                && (chars[end].is_ascii_alphanumeric() || matches!(chars[end], '-' | '_'))
            {
                end += 1;
            }
            if end - (index + 3) >= MIN_SK_TOKEN_SUFFIX_CHARS {
                out.push_str(AGENT_REDACTED_VALUE);
                index = end;
                continue;
            }
        }
        out.push(chars[index]);
        index += 1;
    }
    out
}

/// 把 `api_key=...` / `api-key: ...` / `"apikey": "..."` 形式的值替换为占位符。
fn redact_api_key_assignments(text: &str) -> String {
    const NEEDLES: [&str; 4] = ["api_key", "api-key", "apikey", "x-api-key"];
    const SEPARATORS: &[u8] = b"=:";

    let bytes = text.as_bytes();
    let lower = text.to_ascii_lowercase();
    let mut out = String::with_capacity(text.len());
    let mut cursor = 0;
    let mut search = 0;
    while search < lower.len() {
        let hit = NEEDLES
            .iter()
            .filter_map(|needle| {
                lower[search..]
                    .find(needle)
                    .map(|offset| (search + offset, needle.len()))
            })
            .min_by_key(|(start, _)| *start);
        let Some((start, needle_len)) = hit else {
            break;
        };
        let mut pos = skip_ascii_whitespace(bytes, start + needle_len);
        let opening_quote = matches!(bytes.get(pos), Some(b'"' | b'\'')).then(|| bytes[pos]);
        if opening_quote.is_some() {
            pos += 1;
            pos = skip_ascii_whitespace(bytes, pos);
        }
        if !bytes.get(pos).is_some_and(|byte| SEPARATORS.contains(byte)) {
            search = start + needle_len;
            continue;
        }
        pos = skip_ascii_whitespace(bytes, pos + 1);
        let closing_quote = match opening_quote {
            Some(quote) if bytes.get(pos) == Some(&quote) => {
                pos += 1;
                pos = skip_ascii_whitespace(bytes, pos);
                Some(quote)
            }
            _ => None,
        };
        let value_quote = match closing_quote {
            Some(_) => None,
            None => matches!(bytes.get(pos), Some(b'"' | b'\'')).then(|| bytes[pos]),
        };
        if value_quote.is_some() {
            pos += 1;
        }
        let value_start = pos;
        let value_end = match value_quote {
            Some(quote) => bytes[value_start..]
                .iter()
                .position(|byte| *byte == quote)
                .map_or(bytes.len(), |offset| value_start + offset),
            None => {
                let mut end = value_start;
                while end < bytes.len() {
                    let byte = bytes[end];
                    if byte.is_ascii_whitespace()
                        || matches!(byte, b',' | b';' | b'}' | b')' | b'"' | b'\'')
                    {
                        break;
                    }
                    end += 1;
                }
                end
            }
        };
        if value_end > value_start {
            out.push_str(&text[cursor..value_start]);
            out.push_str(AGENT_REDACTED_VALUE);
            cursor = value_end;
            search = value_end;
        } else {
            search = start + needle_len;
        }
    }
    out.push_str(&text[cursor..]);
    out
}

fn skip_ascii_whitespace(bytes: &[u8], mut pos: usize) -> usize {
    while bytes.get(pos).is_some_and(u8::is_ascii_whitespace) {
        pos += 1;
    }
    pos
}

/// 按 UTF-8 字符边界截断到 `max_bytes` 字节，截断时追加 `...`。
fn truncate_redacted(text: &str, max_bytes: usize) -> String {
    const ELLIPSIS: &str = "...";
    if text.len() <= max_bytes {
        return text.to_owned();
    }
    let limit = max_bytes.saturating_sub(ELLIPSIS.len());
    let mut end = 0;
    for (index, ch) in text.char_indices() {
        let next = index + ch.len_utf8();
        if next > limit {
            break;
        }
        end = next;
    }
    format!("{}{ELLIPSIS}", &text[..end])
}

/// 对 `error` 事件的 `content` 与 `error.message` 做与失败文案相同的脱敏/截断。
fn sanitize_run_event(mut event: RunEvent, secrets: &[String]) -> RunEvent {
    if event.r#type != EventType::Error {
        return event;
    }
    if let Some(content) = event
        .data
        .get("content")
        .and_then(Value::as_str)
        .map(str::to_owned)
    {
        let sanitized = sanitize_error_text(&content, secrets);
        event
            .data
            .insert("content".to_owned(), Value::String(sanitized));
    }
    if let Some(error) = event.data.get_mut("error").and_then(Value::as_object_mut)
        && let Some(message) = error
            .get("message")
            .and_then(Value::as_str)
            .map(str::to_owned)
    {
        let sanitized = sanitize_error_text(&message, secrets);
        error.insert("message".to_owned(), Value::String(sanitized));
    }
    event
}

#[cfg(test)]
mod tests {
    use chiron_engine::{
        MockProvider, MockStep, Tool, ToolCall, ToolDefinition, ToolError, ToolFuture,
    };
    use serde_json::json;

    use super::*;

    fn test_user(id: &str, tenant_id: i64) -> AuthUser {
        AuthUser {
            id: id.to_owned(),
            email: format!("{id}@example.com"),
            username: String::new(),
            name: id.to_owned(),
            nickname: String::new(),
            role: "member".to_owned(),
            tenant_id,
            password_set: false,
            must_change_password: false,
        }
    }

    /// 带敏感 schema 默认值的假工具：验证服务与登记表的 Debug 不输出工具定义/参数。
    struct SchemaTool;

    impl Tool for SchemaTool {
        fn definition(&self) -> ToolDefinition {
            ToolDefinition {
                name: "schema_tool".to_owned(),
                description: "schema tool".to_owned(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "token": { "type": "string", "default": "schema-secret-value" }
                    }
                }),
            }
        }

        fn execute(&self, _arguments: serde_json::Map<String, Value>) -> ToolFuture<'_> {
            Box::pin(async { Ok::<String, ToolError>("ok".to_owned()) })
        }
    }

    fn approval_request(call_id: &str) -> ApprovalRequest {
        ApprovalRequest {
            session_id: "sess_1".to_owned(),
            call: ToolCall::new(call_id, "guarded", r#"{"value":"original"}"#),
        }
    }

    fn message(id: &str, seq: i64, role: &str, content: &str) -> AgentMessageRecord {
        AgentMessageRecord {
            id: id.to_owned(),
            seq,
            role: role.to_owned(),
            content: content.to_owned(),
            metadata: None,
        }
    }

    fn message_with_metadata(
        id: &str,
        seq: i64,
        role: &str,
        content: &str,
        metadata: &str,
    ) -> AgentMessageRecord {
        AgentMessageRecord {
            metadata: Some(metadata.to_owned()),
            ..message(id, seq, role, content)
        }
    }

    #[tokio::test]
    async fn fail_closed_gate_rejects_every_approval() {
        let gate = FailClosedApprovalGate;
        let request = ApprovalRequest {
            session_id: "sess_1".to_owned(),
            call: ToolCall::new("call_1", "shell", "{}"),
        };
        let error = gate
            .request_approval(request)
            .await
            .expect_err("approval must be denied");
        assert_eq!(error.message, AGENT_APPROVAL_UNAVAILABLE_MESSAGE);
    }

    #[test]
    fn history_mapping_covers_known_roles_and_skips_unknown_ones() {
        let history = [
            message("sys", 1, "system", "be brief"),
            message("u1", 2, "user", "hello"),
            message("a1", 3, "assistant", "hi"),
            message("a2", 4, "assistant", ""),
            message("t1", 5, "tool", "{\"error\":\"x\"}"),
            message("x1", 6, "developer", "ignored"),
        ];
        let mapped = provider_messages_from_history(&history);
        assert_eq!(
            mapped,
            vec![
                ProviderMessage::System("be brief".to_owned()),
                ProviderMessage::User("hello".to_owned()),
                ProviderMessage::Assistant {
                    content: "hi".to_owned(),
                    tool_calls: Vec::new(),
                },
                ProviderMessage::Tool {
                    tool_call_id: "t1".to_owned(),
                    content: "{\"error\":\"x\"}".to_owned(),
                    is_error: false,
                },
            ]
        );
    }

    #[test]
    fn history_replays_tool_calls_and_tool_result_metadata() {
        let history = [
            message("u1", 1, "user", "run the tool"),
            message_with_metadata(
                "a1",
                2,
                "assistant",
                "",
                r#"{"tool_calls":[{"id":"call_1","name":"guarded","arguments":"{\"value\":\"original\"}"}]}"#,
            ),
            message_with_metadata(
                "t1",
                3,
                "tool",
                "guarded result",
                r#"{"tool_call_id":"call_1","is_error":true}"#,
            ),
            message_with_metadata("a2", 4, "assistant", "done", r#"{"tool_calls":[]}"#),
        ];
        assert_eq!(
            provider_messages_from_history(&history),
            vec![
                ProviderMessage::User("run the tool".to_owned()),
                ProviderMessage::Assistant {
                    content: String::new(),
                    tool_calls: vec![ToolCall::new(
                        "call_1",
                        "guarded",
                        r#"{"value":"original"}"#,
                    )],
                },
                ProviderMessage::Tool {
                    tool_call_id: "call_1".to_owned(),
                    content: "guarded result".to_owned(),
                    is_error: true,
                },
                ProviderMessage::Assistant {
                    content: "done".to_owned(),
                    tool_calls: Vec::new(),
                },
            ]
        );
    }

    #[test]
    fn invalid_tool_metadata_falls_back_without_panicking_or_using_content() {
        let history = [
            message_with_metadata("a1", 1, "assistant", "keep me", "not-json"),
            message_with_metadata("t1", 2, "tool", "tool output", r#"{"tool_call_id":7}"#),
            message_with_metadata(
                "a2",
                3,
                "assistant",
                "partial calls",
                r#"{"tool_calls":[{"id":"ok","name":"echo","arguments":"{}"},{"id":"","name":"bad","arguments":"{}"}]}"#,
            ),
            message_with_metadata(
                "t2",
                4,
                "tool",
                "second output",
                r#"{"tool_call_id":"","is_error":true}"#,
            ),
            message_with_metadata("a3", 5, "assistant", "", r#"{"tool_calls":[]}"#),
        ];
        assert_eq!(
            provider_messages_from_history(&history),
            vec![
                ProviderMessage::Assistant {
                    content: "keep me".to_owned(),
                    tool_calls: Vec::new(),
                },
                ProviderMessage::Tool {
                    tool_call_id: "t1".to_owned(),
                    content: "tool output".to_owned(),
                    is_error: false,
                },
                ProviderMessage::Assistant {
                    content: "partial calls".to_owned(),
                    tool_calls: Vec::new(),
                },
                ProviderMessage::Tool {
                    tool_call_id: "t2".to_owned(),
                    content: "second output".to_owned(),
                    is_error: false,
                },
            ]
        );
    }

    #[test]
    fn metadata_serialization_only_covers_tool_flow() {
        let assistant_with_calls = ProviderMessage::Assistant {
            content: String::new(),
            tool_calls: vec![
                ToolCall::new("call_1", "guarded", r#"{"value":"original"}"#),
                ToolCall::new("call_2", "echo", "{}"),
            ],
        };
        let encoded = provider_message_metadata(&assistant_with_calls).expect("assistant metadata");
        assert_eq!(
            serde_json::from_str::<Value>(&encoded).expect("metadata json"),
            json!({
                "tool_calls": [
                    {"id": "call_1", "name": "guarded", "arguments": "{\"value\":\"original\"}"},
                    {"id": "call_2", "name": "echo", "arguments": "{}"},
                ]
            })
        );
        assert_eq!(
            provider_message_metadata(&ProviderMessage::Assistant {
                content: "plain answer".to_owned(),
                tool_calls: Vec::new(),
            }),
            None
        );
        assert_eq!(
            provider_message_metadata(&ProviderMessage::User("hi".to_owned())),
            None
        );
        assert_eq!(
            provider_message_metadata(&ProviderMessage::System("sys".to_owned())),
            None
        );
        let tool = ProviderMessage::Tool {
            tool_call_id: "call_1".to_owned(),
            content: "failed".to_owned(),
            is_error: true,
        };
        assert_eq!(
            serde_json::from_str::<Value>(
                &provider_message_metadata(&tool).expect("tool metadata")
            )
            .expect("tool metadata json"),
            json!({"tool_call_id": "call_1", "is_error": true})
        );
    }

    #[test]
    fn failed_turns_drop_only_the_trailing_partial_assistant() {
        let history = vec![ProviderMessage::User("hi".to_owned())];
        let partial = ProviderMessage::Assistant {
            content: "half".to_owned(),
            tool_calls: Vec::new(),
        };
        let completed = ProviderMessage::Assistant {
            content: "done".to_owned(),
            tool_calls: Vec::new(),
        };
        let tool_step = vec![
            ProviderMessage::Assistant {
                content: String::new(),
                tool_calls: vec![ToolCall::new("c1", "shell", "{}")],
            },
            ProviderMessage::Tool {
                tool_call_id: "c1".to_owned(),
                content: "{\"error\":\"unknown tool: shell\"}".to_owned(),
                is_error: true,
            },
        ];

        let mut messages = history.clone();
        messages.push(partial.clone());
        assert_eq!(
            new_turn_messages(TurnTerminalStatus::Completed, &messages, 1),
            vec![partial.clone()]
        );
        assert!(
            new_turn_messages(TurnTerminalStatus::Failed, &messages, 1).is_empty(),
            "partial assistant text must not become a failed-turn message"
        );
        assert!(
            new_turn_messages(TurnTerminalStatus::Cancelled, &messages, 1).is_empty(),
            "partial assistant text must not become a cancelled-turn message"
        );

        let mut with_tool = history.clone();
        with_tool.extend(tool_step.iter().cloned());
        with_tool.push(partial);
        assert_eq!(
            new_turn_messages(TurnTerminalStatus::Failed, &with_tool, 1),
            tool_step
        );

        let mut done_then_failed = history;
        done_then_failed.push(completed);
        // 失败/取消终态下，末尾无 tool_calls 的 assistant 一律视为当前失败步骤的半截输出。
        assert!(new_turn_messages(TurnTerminalStatus::Failed, &done_then_failed, 1).is_empty());
    }

    #[test]
    fn error_sanitizer_redacts_registered_and_pattern_secrets() {
        let secrets = vec!["plain-secret-value".to_owned()];
        let long_tail = "x".repeat(4096);
        let raw = format!(
            "provider rejected sk-test-supersecret-123456, Bearer tok.abc.def, api_key=topsecretvalue, plain-secret-value {long_tail}"
        );
        let sanitized = sanitize_error_text(&raw, &secrets);
        assert!(!sanitized.contains("sk-test-supersecret-123456"));
        assert!(!sanitized.contains("tok.abc.def"));
        assert!(!sanitized.contains("topsecretvalue"));
        assert!(!sanitized.contains("plain-secret-value"));
        assert!(sanitized.contains(AGENT_REDACTED_VALUE));
        assert!(sanitized.len() <= AGENT_ERROR_MAX_BYTES);
        assert!(sanitized.ends_with("..."));
    }

    #[test]
    fn error_sanitizer_handles_json_style_assignments_and_leaves_normal_text() {
        let sanitized =
            sanitize_error_text(r#"{"api_key": "sk-json-secret-999", "detail": "bad"}"#, &[]);
        assert!(!sanitized.contains("sk-json-secret-999"));
        assert!(sanitized.contains("\"detail\": \"bad\""));
        assert_eq!(
            sanitize_error_text("upstream unavailable", &[]),
            "upstream unavailable"
        );
    }

    #[test]
    fn error_event_sanitizer_scrubs_content_and_error_message() {
        let event = RunEvent::new(
            EventType::Error,
            json!({
                "content": "failed with sk-live-secret-123456",
                "error": { "message": "failed with sk-live-secret-123456", "code": "provider_error" },
            })
            .as_object()
            .cloned()
            .expect("object"),
        );
        let sanitized = sanitize_run_event(event, &[]);
        let encoded = serde_json::to_string(&sanitized).expect("serialize");
        assert!(!encoded.contains("sk-live-secret-123456"));
        assert_eq!(
            sanitized.data_field("content").and_then(Value::as_str),
            Some("failed with [REDACTED]")
        );
        assert_eq!(
            sanitized
                .data_field("error")
                .and_then(|error| error.get("message"))
                .and_then(Value::as_str),
            Some("failed with [REDACTED]")
        );
    }

    #[test]
    fn agent_service_debug_never_prints_the_secret() {
        let provider = Arc::new(MockProvider::new(Vec::<MockStep>::new()));
        let service = AgentService::new(provider)
            .with_model("mock-model")
            .with_redacted_secret("sk-debug-secret-123");
        let debug = format!("{service:?}");
        assert!(debug.contains("mock-model"));
        assert!(!debug.contains("sk-debug-secret-123"));
        assert_eq!(service.model(), Some("mock-model"));
    }

    #[test]
    fn provider_events_and_usage_flow_through_new_turn_messages() {
        // 纯函数边界测试：Completed 状态保留全部新消息（与运行时输出一致）。
        let history = [ProviderMessage::User("hi".to_owned())];
        let messages = vec![
            ProviderMessage::User("hi".to_owned()),
            ProviderMessage::Assistant {
                content: "hello".to_owned(),
                tool_calls: Vec::new(),
            },
        ];
        assert_eq!(
            new_turn_messages(TurnTerminalStatus::Completed, &messages, history.len()),
            vec![ProviderMessage::Assistant {
                content: "hello".to_owned(),
                tool_calls: Vec::new(),
            }]
        );
    }

    #[test]
    fn with_tools_uses_injected_registry_and_debug_hides_schema_values() {
        let provider = Arc::new(MockProvider::new(Vec::<MockStep>::new()));
        let service = AgentService::new(provider);
        assert!(
            service.tools().definitions().is_empty(),
            "default registry must stay empty"
        );

        let mut registry = ToolRegistry::new();
        registry
            .register(SchemaTool, false)
            .expect("schema tool registers");
        let service = service.with_tools(Arc::new(registry));
        assert_eq!(service.tools().definitions().len(), 1);
        assert_eq!(service.tools().definitions()[0].name, "schema_tool");

        let debug = format!("{service:?}");
        assert!(debug.contains("tools"));
        assert!(!debug.contains("schema-secret-value"));
        assert!(
            !debug.contains("schema_tool"),
            "Debug must not print tool definitions: {debug}"
        );
    }

    #[tokio::test]
    async fn approval_gate_registers_synchronously_and_scopes_decisions_to_the_turn() {
        let service = AgentService::new(Arc::new(MockProvider::new(Vec::<MockStep>::new())));
        let alice = test_user("usr_alice", 1);
        let bob = test_user("usr_bob", 1);
        let alice_other_tenant = test_user("usr_alice", 2);
        let cancel = CancelHandle::new();
        let (registration, gate) = service
            .begin_turn(&alice, "sess_1", cancel.clone())
            .expect("first turn must register");
        let pending = gate.request_approval(approval_request("call_1"));

        // Future 尚未被 poll，票据就必须已登记（引擎紧接着发出 approval 事件）。
        let key = ApprovalKey::new(TurnScope::new(1, "usr_alice", "sess_1"), "call_1");
        assert!(service.turns.lock().pending.contains_key(&key));

        // 同键的第二个请求 fail-closed，不覆盖第一张票据。
        let duplicate = gate.request_approval(approval_request("call_1")).await;
        assert!(duplicate.is_err());
        assert!(service.turns.lock().pending.contains_key(&key));

        // 任何一项归属不匹配都不能决定票据，也不会消费它。
        for (user, session_id, tool_call_id) in [
            (&bob, "sess_1", "call_1"),
            (&alice_other_tenant, "sess_1", "call_1"),
            (&alice, "sess_2", "call_1"),
            (&alice, "sess_1", "call_2"),
        ] {
            assert!(!service.decide_approval(
                user,
                session_id,
                tool_call_id,
                ApprovalDecision::Approve,
                None,
                None
            ));
        }
        assert!(service.turns.lock().pending.contains_key(&key));

        // edit 缺参数被拒绝，且不消费票据。
        assert!(!service.decide_approval(
            &alice,
            "sess_1",
            "call_1",
            ApprovalDecision::Edit,
            None,
            None
        ));
        assert!(service.decide_approval(
            &alice,
            "sess_1",
            "call_1",
            ApprovalDecision::Approve,
            None,
            Some("ok".to_owned())
        ));
        let approval = pending.await.expect("pending approval must resolve");
        assert_eq!(approval.session_id, "sess_1");
        assert_eq!(approval.tool_call_id, "call_1");
        assert_eq!(
            approval.effective_decision(),
            Some(ApprovalDecision::Approve)
        );
        assert_eq!(approval.reason.as_deref(), Some("ok"));

        // 已消费票据不可再次决定。
        assert!(!service.decide_approval(
            &alice,
            "sess_1",
            "call_1",
            ApprovalDecision::Reject,
            None,
            None
        ));

        // 取消只命中归属范围内的 active 回合；清理后票据与取消记录都失效。
        assert!(!service.cancel_latest_turn(&bob, "sess_1"));
        assert!(service.cancel_latest_turn(&alice, "sess_1"));
        assert!(cancel.is_cancelled());

        registration.finish();
        assert!(!service.cancel_latest_turn(&alice, "sess_1"));
        let expired = gate.request_approval(approval_request("call_2")).await;
        assert!(expired.is_err(), "an ended turn must fail closed");
        assert!(!service.decide_approval(
            &alice,
            "sess_1",
            "call_2",
            ApprovalDecision::Approve,
            None,
            None
        ));
    }

    #[tokio::test]
    async fn ended_turn_cleanup_does_not_remove_a_newer_turns_ticket() {
        let service = AgentService::new(Arc::new(MockProvider::new(Vec::<MockStep>::new())));
        let alice = test_user("usr_alice", 1);
        let cancel_first = CancelHandle::new();
        let (first, first_gate) = service
            .begin_turn(&alice, "sess_1", cancel_first.clone())
            .expect("first turn must register");
        let first_pending = first_gate.request_approval(approval_request("call_1"));
        first.finish();
        drop(first_pending);
        drop(first);

        // 新回合复用同一 `(tenant, user, session, tool_call_id)`；旧回合的清理/future 丢弃
        // 不能清掉新票据。
        let cancel_second = CancelHandle::new();
        let (second, second_gate) = service
            .begin_turn(&alice, "sess_1", cancel_second.clone())
            .expect("second turn must register after the first guard is dropped");
        let second_pending = second_gate.request_approval(approval_request("call_1"));
        assert!(service.decide_approval(
            &alice,
            "sess_1",
            "call_1",
            ApprovalDecision::Approve,
            None,
            None
        ));
        let approval = second_pending
            .await
            .expect("newer turn must still receive its decision");
        assert_eq!(
            approval.effective_decision(),
            Some(ApprovalDecision::Approve)
        );

        // 旧回合的取消句柄未被触发；取消最新只命中第二个回合。
        assert!(!cancel_first.is_cancelled());
        assert!(service.cancel_latest_turn(&alice, "sess_1"));
        assert!(cancel_second.is_cancelled());
        assert!(!cancel_first.is_cancelled());
        second.finish();
        assert!(!service.cancel_latest_turn(&alice, "sess_1"));
    }

    #[test]
    fn only_one_active_turn_per_scope_and_cancel_targets_it() {
        let service = AgentService::new(Arc::new(MockProvider::new(Vec::<MockStep>::new())));
        let alice = test_user("usr_alice", 1);
        let bob = test_user("usr_bob", 1);
        let alice_other_tenant = test_user("usr_alice", 2);
        let cancel_first = CancelHandle::new();
        let (first, _first_gate) = service
            .begin_turn(&alice, "sess_1", cancel_first.clone())
            .expect("first turn must register");

        // 同一 (tenant, user, session) 的第二个回合被拒绝，且不触发/覆盖已有回合。
        let rejected_cancel = CancelHandle::new();
        assert!(
            service
                .begin_turn(&alice, "sess_1", rejected_cancel.clone())
                .is_none(),
            "same-scope concurrent turn must be rejected"
        );
        assert!(!rejected_cancel.is_cancelled());
        assert!(!cancel_first.is_cancelled());

        // 其他用户、其他租户、其他会话互不阻塞。
        let cancel_bob = CancelHandle::new();
        let (bob_turn, _bob_gate) = service
            .begin_turn(&bob, "sess_1", cancel_bob.clone())
            .expect("other user must not be blocked");
        let cancel_other_session = CancelHandle::new();
        let (other_session_turn, _other_session_gate) = service
            .begin_turn(&alice, "sess_2", cancel_other_session.clone())
            .expect("other session must not be blocked");
        let cancel_other_tenant = CancelHandle::new();
        let (other_tenant_turn, _other_tenant_gate) = service
            .begin_turn(&alice_other_tenant, "sess_1", cancel_other_tenant.clone())
            .expect("other tenant must not be blocked");

        assert!(service.cancel_latest_turn(&alice, "sess_1"));
        assert!(cancel_first.is_cancelled());
        assert!(!cancel_bob.is_cancelled());
        assert!(!cancel_other_session.is_cancelled());
        assert!(!cancel_other_tenant.is_cancelled());

        // finish 撤回 active 登记（取消不再命中），但占用保留到守卫 drop。
        first.finish();
        assert!(!service.cancel_latest_turn(&alice, "sess_1"));
        assert!(
            service
                .begin_turn(&alice, "sess_1", CancelHandle::new())
                .is_none(),
            "finishing turn keeps its scope occupied until the guard is dropped"
        );
        drop(first);
        let (second, _second_gate) = service
            .begin_turn(&alice, "sess_1", CancelHandle::new())
            .expect("scope is released once the guard is dropped");
        assert!(service.cancel_latest_turn(&alice, "sess_1"));

        drop(second);
        drop(other_session_turn);
        drop(other_tenant_turn);
        assert!(!service.cancel_latest_turn(&alice, "sess_2"));
        assert!(!cancel_bob.is_cancelled());
        assert!(service.cancel_latest_turn(&bob, "sess_1"));
        assert!(cancel_bob.is_cancelled());
        bob_turn.finish();
        drop(bob_turn);
        assert!(!service.cancel_latest_turn(&bob, "sess_1"));
    }
}
