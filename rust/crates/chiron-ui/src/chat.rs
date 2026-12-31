//! Chat 页的会话状态机与 `chiron-client` 异步结果映射。
//!
//! 本模块不依赖 gpui：[`AppShell`](crate::AppShell) 只负责把 `hydrate` /
//! `create_session` / `list_messages` / `send_message` / `run_turn` 返回的 future 交给
//! `cx.spawn`，完成后在 UI 线程用 `this.update` 把结果写入 [`ChatState`]。因此会话加载、
//! 空列表、失败重试、新建与选中、消息转录、发送与自动回复都能在无窗口测试中完整覆盖，
//! 也不会在 `render` 中重复发请求。每次会话切换都会推进内部代数，旧请求的结果由
//! [`ChatState::apply_message_load`] / [`ChatState::apply_send`] /
//! [`ChatState::apply_turn`] 丢弃。
//!
//! ## 回合级流式
//!
//! `run_turn_streaming` 先完成会话级 SSE 握手与订阅，成功后才启动 `run_turn`；订阅失败只退化
//! 为无增量的阻塞路径。事件到达时由调用方交给 [`ChatState::apply_stream_event`]，它按会话、
//! 代数与回合令牌过滤旧事件，把 `type == "text"` 的 `data.content` 累积成 assistant 草稿、
//! 把 `type == "thinking"` 的 `data.content` 累积成独立的临时思考草稿，同时把 `tool_call` /
//! `approval` / `tool_result` 归约为当前回合的临时工具卡。文本与思考两条草稿通道各自按
//! `seq`/`id` 去重排序，互不干扰。
//!
//! 草稿（含思考草稿）、临时工具卡只在生成期间可见：`run_turn` 的最终响应落地时一律清空；
//! 成功用持久化消息按 id 去重、按 `seq` 排序替换草稿（持久化的 tool 消息不会与临时卡片重复，
//! 思考草稿不写入持久化转录）；失败、取消或客户端错误（含 503）会丢弃半截草稿并保留现有
//! “重试回复”路径。最终 `TurnResult` 的 token 用量单独保存在 [`ChatState::usage`]，流式
//! `usage` 事件不参与统计，开始新回合或切换/新建/重新加载会话时清空。审批通过
//! [`ChatState::begin_approval`] / [`ChatState::apply_approval`] 提交并只推进审批交互状态；
//! 编辑审批参数通过 [`ChatState::begin_edit`] 带入原参数、[`ChatState::begin_edit_approval`]
//! 在本地校验 JSON object 后提交 `edit` 决定，失败保留草稿可重试。
//! 停止按钮通过 [`ChatState::begin_cancel`] / [`ChatState::apply_cancel`] 调用
//! `cancel_turn`，成功仅表示网关已接受，最终仍由 `run_turn` 的 `cancelled` 响应收尾。
//! 切换/新建/重新 hydration/重新加载会话都会清空这些临时状态并让旧令牌失效。

use std::collections::{BTreeMap, HashSet, VecDeque};

use chiron_client::{
    AuthUser, ChironClient, ClientError, CreateSessionRequest, EventStream, MessageSummary,
    SessionSummary, SseEvent, TurnResult,
};
use futures_util::StreamExt;
use futures_util::future::{self, Either};

use crate::i18n::{Lang, Msg, tr};

#[path = "chat_attachments.rs"]
pub mod chat_attachments;

use chat_attachments::{
    AttachmentFailure, AttachmentOrphan, AttachmentProblem, AttachmentUploadOutcome,
    AttachmentUploadTicket, ChatAttachments, PendingAttachment,
};

/// 网关 `GET /v1/sessions` 允许的最大单页条数（1..=100）。
const SESSION_PAGE_LIMIT: u32 = 100;

/// 面向界面的客户端错误分类。
///
/// 只保留可本地化的类别，界面不直接展示可能包含服务端文本的 `ClientError` 明细。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChatFailure {
    /// 未登录、登录已失效或本地没有会话令牌。
    Unauthenticated,
    /// 当前运行环境没有可用的传输（例如缺失浏览器 fetch/ReadableStream 能力）。
    Unsupported,
    /// 其余传输、网关或响应解析错误。
    Other,
}

impl ChatFailure {
    /// 把客户端错误归类为界面可展示的错误类别。
    pub fn from_client_error(error: &ClientError) -> Self {
        match error {
            ClientError::Unauthenticated(_) => Self::Unauthenticated,
            ClientError::Unsupported(_) => Self::Unsupported,
            _ => Self::Other,
        }
    }

    /// 该错误应展示的文案 key；`fallback` 用于登录/可用性之外的通用错误。
    pub fn message(self, fallback: Msg) -> Msg {
        match self {
            Self::Unauthenticated => Msg::ChatAuthRequired,
            Self::Unsupported => Msg::ChatUnavailable,
            Self::Other => fallback,
        }
    }
}

/// 自动回复（`run_turn`）失败时面向界面的错误分类。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReplyFailure {
    /// 未登录、登录已失效或本地没有会话令牌。
    Unauthenticated,
    /// 当前运行环境没有可用的传输。
    Unsupported,
    /// 回合以 `failed` 结束、携带 `error`，或网关/传输返回其他错误（含 503）。
    Failed,
    /// 回合被服务端取消（`status = "cancelled"`）。
    Cancelled,
}

impl ReplyFailure {
    /// 把 `run_turn` 的客户端错误归类为回复失败类别。
    pub fn from_client_error(error: &ClientError) -> Self {
        match error {
            ClientError::Unauthenticated(_) => Self::Unauthenticated,
            ClientError::Unsupported(_) => Self::Unsupported,
            _ => Self::Failed,
        }
    }

    /// 从回合结果中提取失败类别；`completed` 且无 `error` 时返回 `None`。
    pub fn from_turn(result: &TurnResult) -> Option<Self> {
        if result.error.is_some() {
            return Some(Self::Failed);
        }
        match result.status.as_str() {
            "completed" => None,
            "cancelled" => Some(Self::Cancelled),
            _ => Some(Self::Failed),
        }
    }

    /// 该回复错误对应的本地化文案 key。
    pub fn message(self) -> Msg {
        match self {
            Self::Unauthenticated => Msg::ChatAuthRequired,
            Self::Unsupported => Msg::ChatUnavailable,
            Self::Failed => Msg::ChatReplyFailed,
            Self::Cancelled => Msg::ChatReplyCancelled,
        }
    }
}

/// 用户对工具调用审批作出的决定。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApprovalDecision {
    /// 批准工具调用。
    Approve,
    /// 拒绝工具调用。
    Reject,
    /// 修改参数后批准工具调用（参数必须是 JSON object）。
    Edit,
}

impl ApprovalDecision {
    /// 传给 `ChironClient::respond_approval` 的协议值。
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Approve => "approve",
            Self::Reject => "reject",
            Self::Edit => "edit",
        }
    }
}

/// 本地校验“编辑审批参数”失败的原因；不会发送网络请求。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApprovalEditError {
    /// 草稿不是合法 JSON。
    InvalidJson,
    /// 草稿是合法 JSON，但顶层不是对象（数组、字符串、数字、布尔或 null）。
    NotObject,
}

impl ApprovalEditError {
    /// 该错误对应的三语文案 key。
    pub fn message(self) -> Msg {
        match self {
            Self::InvalidJson => Msg::ChatApprovalInvalidJson,
            Self::NotObject => Msg::ChatApprovalObjectRequired,
        }
    }
}

/// 提交审批失败时界面可本地化的错误分类。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApprovalFailure {
    /// 401：未登录或登录已失效。
    Unauthenticated,
    /// 404：审批请求或工具调用已不存在。
    NotFound,
    /// 409：审批不再处于等待状态（工具调用状态已变化）。
    Conflict,
    /// 其余传输、网关或响应错误。
    Other,
}

impl ApprovalFailure {
    /// 把 `respond_approval` 的客户端错误归类。
    pub fn from_client_error(error: &ClientError) -> Self {
        match error {
            ClientError::Unauthenticated(_) => Self::Unauthenticated,
            ClientError::HttpStatus { status: 401, .. } => Self::Unauthenticated,
            ClientError::HttpStatus { status: 404, .. } => Self::NotFound,
            ClientError::HttpStatus { status: 409, .. } => Self::Conflict,
            _ => Self::Other,
        }
    }

    /// 该审批错误对应的三语文案 key。
    pub fn message(self) -> Msg {
        match self {
            Self::Unauthenticated => Msg::ChatApprovalUnauthenticated,
            Self::NotFound => Msg::ChatApprovalNotFound,
            Self::Conflict => Msg::ChatApprovalConflict,
            Self::Other => Msg::ChatApprovalFailed,
        }
    }
}

/// 停止回合失败时界面可本地化的错误分类。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CancelFailure {
    /// 401：未登录或登录已失效。
    Unauthenticated,
    /// 404/409：没有可停止的活动回合（会话不存在或回合已结束）。
    NoActiveTurn,
    /// 其余传输、网关或响应错误。
    Other,
}

impl CancelFailure {
    /// 把 `cancel_turn` 的客户端错误归类。
    pub fn from_client_error(error: &ClientError) -> Self {
        match error {
            ClientError::Unauthenticated(_) => Self::Unauthenticated,
            ClientError::HttpStatus { status: 401, .. } => Self::Unauthenticated,
            ClientError::HttpStatus { status: 404, .. }
            | ClientError::HttpStatus { status: 409, .. } => Self::NoActiveTurn,
            _ => Self::Other,
        }
    }

    /// 该停止错误对应的三语文案 key。
    pub fn message(self) -> Msg {
        match self {
            Self::Unauthenticated => Msg::ChatStopUnauthenticated,
            Self::NoActiveTurn => Msg::ChatStopNoActiveTurn,
            Self::Other => Msg::ChatStopFailed,
        }
    }
}

/// 当前生成回合中临时工具卡的执行状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolCallStatus {
    /// 收到 `tool_call`：工具已调用/正在运行（called/running）。
    Running,
    /// 收到 `approval`：等待用户批准或拒绝。
    AwaitingApproval,
    /// 收到成功（`error != true`）的 `tool_result`。
    Succeeded,
    /// 收到失败（`error == true`）的 `tool_result`。
    Failed,
}

impl ToolCallStatus {
    /// 工具卡状态对应的三语文案 key。
    pub fn message(self) -> Msg {
        match self {
            Self::Running => Msg::ChatToolRunning,
            Self::AwaitingApproval => Msg::ChatToolAwaitingApproval,
            Self::Succeeded => Msg::ChatToolSucceeded,
            Self::Failed => Msg::ChatToolFailed,
        }
    }
}

/// 历史工具调用在只读转录中的展示状态。
///
/// 与当前生成回合的 [`ToolCallStatus`] 不同，历史卡没有“等待审批/调用中”状态，只区分
/// 成功、失败与未完成（没有配对到工具结果）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HistoryToolStatus {
    /// 已配对到结果，且结果未标记为错误。
    Succeeded,
    /// 已配对到结果，且结果标记为 `is_error = true`。
    Failed,
    /// 没有配对到任何工具结果。
    Incomplete,
}

impl HistoryToolStatus {
    /// 历史工具卡状态对应的三语文案 key。
    pub fn message(self) -> Msg {
        match self {
            Self::Succeeded => Msg::ChatToolSucceeded,
            Self::Failed => Msg::ChatToolFailed,
            Self::Incomplete => Msg::ChatToolIncomplete,
        }
    }
}

/// 历史工具调用配对到的工具结果（只读展示用的摘要来源）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistoryToolResult {
    /// 工具结果正文（来自 `role = "tool"` 消息的 `content`）。
    pub content: String,
    /// 结果是否失败；旧数据没有该字段时为 `None`，按成功展示。
    pub is_error: Option<bool>,
}

impl HistoryToolResult {
    /// 该结果的展示状态；只有明确 `is_error = true` 才显示失败。
    pub fn status(&self) -> HistoryToolStatus {
        if self.is_error == Some(true) {
            HistoryToolStatus::Failed
        } else {
            HistoryToolStatus::Succeeded
        }
    }
}

/// 持久化转录中的一条只读历史工具调用。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistoryToolCall {
    /// 工具调用 id（来自 assistant 的 `tool_calls[].id`）。
    pub id: String,
    /// 工具名。
    pub name: String,
    /// 原始 JSON 参数文本。
    pub arguments: String,
    /// 按对话顺序配对到的工具结果；缺失时为 `None`（显示未完成）。
    pub result: Option<HistoryToolResult>,
}

impl HistoryToolCall {
    /// 历史工具调用的展示状态。
    pub fn status(&self) -> HistoryToolStatus {
        self.result
            .as_ref()
            .map_or(HistoryToolStatus::Incomplete, HistoryToolResult::status)
    }

    /// 配对到的工具结果。
    pub fn result(&self) -> Option<&HistoryToolResult> {
        self.result.as_ref()
    }
}

/// 历史转录的一条渲染行：普通消息或只读历史工具卡。
///
/// 由 [`history_rows`] 从消息列表纯函数生成；不依赖 gpui，也不包含审批或发送状态。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HistoryRow<'a> {
    /// 原样渲染的普通消息（包括旧数据或未配对的 tool 消息）。
    Message(&'a MessageSummary),
    /// assistant 的工具调用及其配对结果；只读，不连接任何审批逻辑。
    ToolCall(HistoryToolCall),
}

/// 把持久化消息列表归约为历史渲染行。
///
/// 配对规则：
/// - assistant 带 `tool_calls` 且正文为空白时不再生成 assistant 气泡；正文非空时保留正文
///   气泡，并在其后为每个调用生成一张只读历史工具卡；
/// - tool 消息只与当前最近一条 assistant 消息（工具调用批次）中尚未配对的相同
///   `tool_call_id` 调用配对，按调用顺序消费，每个结果最多使用一次；新的 assistant 或
///   user 消息结束上一批未配对调用，避免重复 `tool_call_id` 跨回合串线；
/// - 已配对的 tool 消息不再产生独立的“工具”气泡；未配对、旧数据或没有有效
///   `tool_call_id` 的 tool 消息与其他角色一样原样作为普通消息显示；
/// - 没有工具调用的普通消息保持原有顺序和内容。
pub fn history_rows(messages: &[MessageSummary]) -> Vec<HistoryRow<'_>> {
    let mut rows = Vec::with_capacity(messages.len());
    let mut pending: BTreeMap<String, VecDeque<usize>> = BTreeMap::new();
    for message in messages {
        let role = message.role.trim();
        if role.eq_ignore_ascii_case("assistant") {
            // 新 assistant 消息开启新的工具调用批次；上一批未配对的调用保持“未完成”。
            pending.clear();
            if message.tool_calls.is_empty() {
                rows.push(HistoryRow::Message(message));
                continue;
            }
            if !message.content.trim().is_empty() {
                rows.push(HistoryRow::Message(message));
            }
            for call in &message.tool_calls {
                let row_index = rows.len();
                rows.push(HistoryRow::ToolCall(HistoryToolCall {
                    id: call.id.clone(),
                    name: call.name.clone(),
                    arguments: call.arguments.clone(),
                    result: None,
                }));
                pending
                    .entry(call.id.clone())
                    .or_default()
                    .push_back(row_index);
            }
        } else if role.eq_ignore_ascii_case("tool") {
            let matched = message
                .tool_call_id
                .as_deref()
                .filter(|id| !id.trim().is_empty())
                .and_then(|id| pending.get_mut(id))
                .and_then(VecDeque::pop_front);
            if let Some(row_index) = matched {
                if let Some(HistoryRow::ToolCall(call)) = rows.get_mut(row_index) {
                    call.result = Some(HistoryToolResult {
                        content: message.content.clone(),
                        is_error: message.is_error,
                    });
                }
            } else {
                rows.push(HistoryRow::Message(message));
            }
        } else {
            if role.eq_ignore_ascii_case("user") {
                pending.clear();
            }
            rows.push(HistoryRow::Message(message));
        }
    }
    rows
}

/// 工具卡上的审批交互状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ToolApprovalState {
    /// 等待用户批准或拒绝。
    #[default]
    Idle,
    /// 正在提交审批决定（按钮禁用，防止重复提交）。
    Submitting(ApprovalDecision),
    /// 审批决定已提交成功，等待后续工具事件。
    Submitted(ApprovalDecision),
    /// 提交失败，可重试。
    Failed {
        /// 上次提交的决定。
        decision: ApprovalDecision,
        /// 失败类别。
        failure: ApprovalFailure,
    },
}

/// 当前生成回合中的临时工具卡。
///
/// 仅由会话级 SSE 的工具事件（`tool_call` / `approval` / `tool_result`）驱动，
/// 在 `run_turn` 最终响应落地、切换/新建/重新加载会话时清空；持久化的 assistant/tool
/// 消息始终来自 `run_turn` 响应或消息加载，不写入这些卡片。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolCallCard {
    id: String,
    name: String,
    arguments: String,
    status: ToolCallStatus,
    result: Option<String>,
    approval: ToolApprovalState,
}

impl ToolCallCard {
    /// 工具调用 id（`data.id`）。
    pub fn id(&self) -> &str {
        &self.id
    }

    /// 工具名（`data.name`）。
    pub fn name(&self) -> &str {
        &self.name
    }

    /// 原始 `data.arguments` JSON 字符串；仅由 `tool_result` 创建的卡片为空。
    pub fn arguments(&self) -> &str {
        &self.arguments
    }

    /// 工具调用当前状态。
    pub fn status(&self) -> ToolCallStatus {
        self.status
    }

    /// `tool_result` 的 `data.content` 文本；尚未返回结果时为 `None`。
    pub fn result(&self) -> Option<&str> {
        self.result.as_deref()
    }

    /// 当前审批交互状态。
    pub fn approval_state(&self) -> ToolApprovalState {
        self.approval
    }

    /// 是否应显示可点击的 Approve / Reject / Edit 按钮（等待审批且没有提交中/已提交）。
    pub fn can_respond(&self) -> bool {
        self.status == ToolCallStatus::AwaitingApproval
            && matches!(
                self.approval,
                ToolApprovalState::Idle | ToolApprovalState::Failed { .. }
            )
    }
}

/// 一次审批提交请求的防陈旧令牌。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApprovalRequest {
    session_id: String,
    tool_call_id: String,
    decision: ApprovalDecision,
    arguments: Option<serde_json::Value>,
    epoch: u64,
    turn: u64,
}

impl ApprovalRequest {
    /// 该审批所属的会话 id。
    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    /// 该审批对应的工具调用 id。
    pub fn tool_call_id(&self) -> &str {
        &self.tool_call_id
    }

    /// 用户作出的审批决定。
    pub fn decision(&self) -> ApprovalDecision {
        self.decision
    }

    /// 编辑后的参数；仅 [`ApprovalDecision::Edit`] 请求携带，批准/拒绝为 `None`。
    pub fn arguments(&self) -> Option<&serde_json::Value> {
        self.arguments.as_ref()
    }
}

/// 参数编辑态：一次只允许编辑一张工具卡，草稿与本地校验错误随会话/回合清空。
#[derive(Debug, Clone, PartialEq, Eq)]
struct ApprovalEditState {
    tool_call_id: String,
    draft: String,
    error: Option<ApprovalEditError>,
}

/// 一次取消回合请求的防陈旧令牌。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CancelRequest {
    session_id: String,
    epoch: u64,
    turn: u64,
}

impl CancelRequest {
    /// 该取消请求所属的会话 id。
    pub fn session_id(&self) -> &str {
        &self.session_id
    }
}

/// Chat 页会话数据的加载阶段。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum ChatPhase {
    /// 未注入 client，保持原有静态占位。
    #[default]
    Static,
    /// 正在加载当前用户与会话列表。
    Loading,
    /// 当前用户与会话列表已就绪（列表可为空）。
    Ready,
    /// 加载失败，可重试。
    Failed(ChatFailure),
}

/// 新建会话后的操作错误。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChatActionError {
    /// `create_session` 本身失败，没有创建会话。
    Create(ChatFailure),
    /// 会话已创建，但随后的列表刷新失败。
    Refresh(ChatFailure),
}

impl ChatActionError {
    /// 该操作错误对应的三语文案 key。
    pub fn message(self) -> Msg {
        match self {
            Self::Create(failure) => failure.message(Msg::ChatCreateFailed),
            Self::Refresh(failure) => failure.message(Msg::ChatLoadFailed),
        }
    }
}

/// 网关 `PATCH /v1/sessions/{id}` 的标题上限（trim 后按 Unicode 字符计数）。
///
/// 与 gateway 的 `SESSION_TITLE_MAX_CHARS` 保持一致；服务端仍是最终裁决方。
pub const SESSION_TITLE_MAX_CHARS: usize = 200;

/// 面向界面的会话重命名 / 删除错误分类。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionActionFailure {
    /// 本地校验：标题为空。
    EmptyTitle,
    /// 本地校验：标题超过 [`SESSION_TITLE_MAX_CHARS`] 个字符。
    TitleTooLong,
    /// 服务端以 400 拒绝标题。
    TitleRejected,
    /// 401：未登录或登录已失效。
    Unauthenticated,
    /// 当前运行环境没有可用的传输。
    Unsupported,
    /// 404：会话不存在或不属于当前用户。
    NotFound,
    /// 403：当前角色缺少管理会话的权限。
    Forbidden,
    /// 409：会话状态冲突。
    Conflict,
    /// 其余传输、网关或响应错误。
    Other,
}

impl SessionActionFailure {
    /// 把客户端错误归类；标题的 400 只在界面提交校验后的标题时才会出现。
    pub fn from_client_error(error: &ClientError) -> Self {
        match error {
            ClientError::Unauthenticated(_) => Self::Unauthenticated,
            ClientError::Unsupported(_) => Self::Unsupported,
            ClientError::HttpStatus { status: 400, .. } => Self::TitleRejected,
            ClientError::HttpStatus { status: 401, .. } => Self::Unauthenticated,
            ClientError::HttpStatus { status: 403, .. } => Self::Forbidden,
            ClientError::HttpStatus { status: 404, .. } => Self::NotFound,
            ClientError::HttpStatus { status: 409, .. } => Self::Conflict,
            _ => Self::Other,
        }
    }

    /// 该失败对应的三语文案 key。
    pub fn message(self) -> Msg {
        match self {
            Self::EmptyTitle => Msg::ChatSessionTitleEmpty,
            Self::TitleTooLong => Msg::ChatSessionTitleTooLong,
            Self::TitleRejected => Msg::ChatSessionTitleRejected,
            Self::Unauthenticated => Msg::ChatAuthRequired,
            Self::Unsupported => Msg::ChatUnavailable,
            Self::NotFound => Msg::ChatSessionNotFound,
            Self::Forbidden => Msg::ChatSessionForbidden,
            Self::Conflict => Msg::ChatSessionConflict,
            Self::Other => Msg::ChatSessionActionFailed,
        }
    }
}

/// 一次重命名会话请求的防陈旧令牌；`title` 已 trim。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenameSessionRequest {
    session_id: String,
    title: String,
    serial: u64,
}

impl RenameSessionRequest {
    /// 要重命名的会话 id。
    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    /// 已去除首尾空白、待发送给网关的真实标题。
    pub fn title(&self) -> &str {
        &self.title
    }
}

/// 一次删除会话请求的防陈旧令牌。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeleteSessionRequest {
    session_id: String,
    serial: u64,
}

impl DeleteSessionRequest {
    /// 要删除的会话 id。
    pub fn session_id(&self) -> &str {
        &self.session_id
    }
}

/// 一次会话列表刷新请求的防陈旧令牌。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SessionListRefreshRequest {
    serial: u64,
}

/// 一次启动 hydration 的结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HydrationOutcome {
    /// 当前用户与会话列表均加载成功。
    Ready {
        /// 当前用户。
        user: AuthUser,
        /// 会话列表（可为空）。
        sessions: Vec<SessionSummary>,
    },
    /// 当前用户或列表加载失败。
    Failed {
        /// 已解析出的当前用户（仅列表阶段失败时存在）。
        user: Option<AuthUser>,
        /// 错误分类。
        failure: ChatFailure,
    },
}

/// 一次新建会话（含随后列表刷新）的结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CreateOutcome {
    /// `create_session` 失败，没有产生新会话。
    Failed(ChatFailure),
    /// 会话已创建；`refreshed` 为随后重新拉取的第一页列表或刷新失败原因。
    Created {
        /// 网关返回的新会话记录。
        summary: SessionSummary,
        /// 重新拉取的会话列表；失败时仍保留 `summary`。
        refreshed: Result<Vec<SessionSummary>, ChatFailure>,
    },
}

/// 选中会话的消息加载阶段。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MessagePhase {
    /// 没有选中会话，或尚未开始加载。
    #[default]
    Idle,
    /// 正在加载选中会话的消息。
    Loading,
    /// 选中会话的消息已就绪（可以为空）。
    Ready,
    /// 消息加载失败，可重试。
    Failed(ChatFailure),
}

/// 一次消息加载请求的防陈旧令牌。
///
/// 每次开始加载都会推进会话代数；只有代数与当前选中会话都匹配的结果才会写回状态，
/// 因此旧会话或旧请求的响应不会覆盖新选中的会话。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MessageLoadRequest {
    session_id: String,
    epoch: u64,
}

impl MessageLoadRequest {
    /// 该请求所属的会话 id。
    pub fn session_id(&self) -> &str {
        &self.session_id
    }
}

/// 一次发送请求的防陈旧令牌；`content` 已去除首尾空白。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SendRequest {
    session_id: String,
    content: String,
    attachment_ids: Vec<String>,
    epoch: u64,
}

impl SendRequest {
    /// 该请求所属的会话 id。
    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    /// 已规范化为非空文本的发送内容。
    pub fn content(&self) -> &str {
        &self.content
    }

    /// 本次发送要绑定的已上传附件 id（按 Composer 中的添加顺序；没有附件时为空）。
    pub fn attachment_ids(&self) -> &[String] {
        &self.attachment_ids
    }
}

/// 一次自动回复请求的防陈旧令牌。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TurnRequest {
    session_id: String,
    epoch: u64,
    turn: u64,
}

impl TurnRequest {
    /// 该请求所属的会话 id。
    pub fn session_id(&self) -> &str {
        &self.session_id
    }
}

/// 一次最终 `run_turn` 响应报告的 token 用量。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TokenUsage {
    /// 本轮消耗的提示（输入）token 数。
    pub input_tokens: u64,
    /// 本轮生成的补全（输出）token 数。
    pub output_tokens: u64,
}

impl TokenUsage {
    /// 当前语言下的展示文本，包含输入/输出标签与实际数字。
    pub fn label(&self, lang: Lang) -> String {
        format!(
            "{}: {} {} / {} {}",
            tr(lang, Msg::ChatUsage),
            self.input_tokens,
            tr(lang, Msg::ChatUsageInput),
            self.output_tokens,
            tr(lang, Msg::ChatUsageOutput),
        )
    }
}

/// 单个流式通道（assistant `text` 或 `thinking`）的乱序归约缓冲。
///
/// 带 `seq` 的增量按序号排序并忽略重复 `seq`；非空事件 `id` 在本通道内去重；缺少 `seq`
/// 的增量按到达顺序追加在末尾。`text` 与 `thinking` 各自持有独立的缓冲与去重集合，互不干扰。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct StreamBuffer {
    chunks: BTreeMap<u64, String>,
    seen_ids: HashSet<String>,
    unsequenced: String,
    text: String,
}

impl StreamBuffer {
    /// 应用一条已解析的增量，返回文本是否发生变化。
    fn push(&mut self, id: Option<&str>, seq: Option<u64>, delta: &str) -> bool {
        if delta.is_empty() {
            return false;
        }
        if let Some(id) = id.filter(|id| !id.is_empty())
            && !self.seen_ids.insert(id.to_owned())
        {
            return false;
        }
        match seq {
            Some(seq) => {
                if self.chunks.contains_key(&seq) {
                    return false;
                }
                let in_order = self.unsequenced.is_empty()
                    && self
                        .chunks
                        .keys()
                        .next_back()
                        .is_none_or(|last| seq > *last);
                self.chunks.insert(seq, delta.to_owned());
                if in_order {
                    self.text.push_str(delta);
                } else {
                    let mut rebuilt: String = self.chunks.values().map(String::as_str).collect();
                    rebuilt.push_str(&self.unsequenced);
                    self.text = rebuilt;
                }
                true
            }
            None => {
                self.unsequenced.push_str(delta);
                self.text.push_str(delta);
                true
            }
        }
    }

    /// 已归约出的文本。
    fn as_str(&self) -> &str {
        &self.text
    }
}

/// 当前生成回合中从会话级 SSE 累积的临时草稿（assistant 文本与思考过程两个独立通道）。
///
/// `text` 仅累积 `type == "text"`、`thinking` 仅累积 `type == "thinking"` 的 `data.content`；
/// 两个通道分别按 `seq` 排序、按 `id`/`seq` 去重，缺少 `seq` 时按到达顺序追加，互不污染。
/// 其他事件类型、非法 JSON、缺字段或空内容不改变草稿；最终内容以 `run_turn` 返回的持久化
/// 消息为准，思考草稿不会写入持久化转录。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct StreamingDraft {
    text: StreamBuffer,
    thinking: StreamBuffer,
}

impl StreamingDraft {
    /// 解析并应用一条 SSE `data` 负载，返回 assistant 草稿或思考草稿是否发生变化。
    fn push_payload(&mut self, payload: &str) -> bool {
        let Ok(value) = serde_json::from_str::<serde_json::Value>(payload) else {
            return false;
        };
        let buffer = match value.get("type").and_then(serde_json::Value::as_str) {
            Some("text") => &mut self.text,
            Some("thinking") => &mut self.thinking,
            _ => return false,
        };
        let Some(delta) = value
            .pointer("/data/content")
            .and_then(serde_json::Value::as_str)
        else {
            return false;
        };
        let id = value.get("id").and_then(serde_json::Value::as_str);
        let seq = value.get("seq").and_then(serde_json::Value::as_u64);
        buffer.push(id, seq, delta)
    }
}

/// 当前生成回合中从会话级 SSE 解析出的工具事件日志与临时工具卡。
///
/// 只接受完整 `RunEvent` JSON（非空 `id`、`seq` 与已知 `type`），按 `id` 与 `seq` 去重，
/// 并按 `seq` 顺序重放为工具卡，因此乱序到达的 `approval` / `tool_result` 不会丢字段或
/// 打乱最终状态。未知/非法/缺字段事件被忽略，不改变已有卡片。工具卡状态按
/// `tool_call`（运行中）→ `approval`（等待审批）→ `tool_result`（成功/失败）推进，
/// 重复的 `tool_call` 不会把已推进的状态回退。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct StreamingTools {
    events: BTreeMap<u64, ToolEvent>,
    seen_ids: HashSet<String>,
    cards: Vec<ToolCallCard>,
    approvals: BTreeMap<String, ToolApprovalState>,
}

/// 已解析的工具事件；按 `seq` 存储在 [`StreamingTools::events`] 中。
#[derive(Debug, Clone, PartialEq, Eq)]
enum ToolEvent {
    Call {
        id: String,
        name: String,
        arguments: String,
    },
    Approval {
        id: String,
        name: String,
        arguments: String,
    },
    Result {
        id: String,
        name: String,
        content: String,
        error: bool,
    },
}

impl StreamingTools {
    /// 解析并应用一条 SSE `data` 负载，返回工具卡是否发生变化。
    fn push_payload(&mut self, payload: &str) -> bool {
        let Ok(value) = serde_json::from_str::<serde_json::Value>(payload) else {
            return false;
        };
        let Some(kind) = value.get("type").and_then(serde_json::Value::as_str) else {
            return false;
        };
        if !matches!(kind, "tool_call" | "approval" | "tool_result") {
            return false;
        }
        let Some(event_id) = value
            .get("id")
            .and_then(serde_json::Value::as_str)
            .filter(|id| !id.is_empty())
        else {
            return false;
        };
        let Some(seq) = value.get("seq").and_then(serde_json::Value::as_u64) else {
            return false;
        };
        let Some(data) = value.get("data").and_then(serde_json::Value::as_object) else {
            return false;
        };
        let Some(tool_id) = data
            .get("id")
            .and_then(serde_json::Value::as_str)
            .filter(|id| !id.is_empty())
        else {
            return false;
        };
        let Some(name) = data
            .get("name")
            .and_then(serde_json::Value::as_str)
            .filter(|name| !name.trim().is_empty())
        else {
            return false;
        };
        let event = match kind {
            "tool_call" | "approval" => {
                let Some(arguments) = data.get("arguments").and_then(serde_json::Value::as_str)
                else {
                    return false;
                };
                if kind == "tool_call" {
                    ToolEvent::Call {
                        id: tool_id.to_owned(),
                        name: name.to_owned(),
                        arguments: arguments.to_owned(),
                    }
                } else {
                    ToolEvent::Approval {
                        id: tool_id.to_owned(),
                        name: name.to_owned(),
                        arguments: arguments.to_owned(),
                    }
                }
            }
            "tool_result" => {
                let Some(content) = data.get("content").and_then(serde_json::Value::as_str) else {
                    return false;
                };
                let error = match data.get("error") {
                    None | Some(serde_json::Value::Null) => false,
                    Some(serde_json::Value::Bool(error)) => *error,
                    Some(_) => return false,
                };
                ToolEvent::Result {
                    id: tool_id.to_owned(),
                    name: name.to_owned(),
                    content: content.to_owned(),
                    error,
                }
            }
            _ => return false,
        };
        if self.seen_ids.contains(event_id) || self.events.contains_key(&seq) {
            return false;
        }
        self.seen_ids.insert(event_id.to_owned());
        self.events.insert(seq, event);
        let before = self.cards.clone();
        self.rebuild();
        self.cards != before
    }

    /// 按 `seq` 顺序重放全部工具事件，保留等待审批卡片的交互状态。
    fn rebuild(&mut self) {
        let mut cards: Vec<ToolCallCard> = Vec::new();
        for event in self.events.values() {
            match event {
                ToolEvent::Call {
                    id,
                    name,
                    arguments,
                } => match cards.iter_mut().find(|card| card.id == *id) {
                    Some(card) => {
                        card.name = name.clone();
                        card.arguments = arguments.clone();
                    }
                    None => cards.push(ToolCallCard {
                        id: id.clone(),
                        name: name.clone(),
                        arguments: arguments.clone(),
                        status: ToolCallStatus::Running,
                        result: None,
                        approval: ToolApprovalState::Idle,
                    }),
                },
                ToolEvent::Approval {
                    id,
                    name,
                    arguments,
                } => match cards.iter_mut().find(|card| card.id == *id) {
                    Some(card) => {
                        card.name = name.clone();
                        card.arguments = arguments.clone();
                        if card.status == ToolCallStatus::Running {
                            card.status = ToolCallStatus::AwaitingApproval;
                        }
                    }
                    None => cards.push(ToolCallCard {
                        id: id.clone(),
                        name: name.clone(),
                        arguments: arguments.clone(),
                        status: ToolCallStatus::AwaitingApproval,
                        result: None,
                        approval: ToolApprovalState::Idle,
                    }),
                },
                ToolEvent::Result {
                    id,
                    name,
                    content,
                    error,
                } => {
                    let status = if *error {
                        ToolCallStatus::Failed
                    } else {
                        ToolCallStatus::Succeeded
                    };
                    match cards.iter_mut().find(|card| card.id == *id) {
                        Some(card) => {
                            card.name = name.clone();
                            card.status = status;
                            card.result = Some(content.clone());
                        }
                        None => cards.push(ToolCallCard {
                            id: id.clone(),
                            name: name.clone(),
                            arguments: String::new(),
                            status,
                            result: Some(content.clone()),
                            approval: ToolApprovalState::Idle,
                        }),
                    }
                }
            }
        }
        for card in &mut cards {
            if card.status == ToolCallStatus::AwaitingApproval
                && let Some(state) = self.approvals.get(&card.id)
            {
                card.approval = *state;
            }
        }
        self.approvals.retain(|id, _| {
            cards
                .iter()
                .any(|card| card.id == *id && card.status == ToolCallStatus::AwaitingApproval)
        });
        self.cards = cards;
    }
}

/// Chat 页的纯状态：当前用户、会话列表、选中项、转录、输入与新建/刷新进度。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ChatState {
    phase: ChatPhase,
    user: Option<AuthUser>,
    sessions: Vec<SessionSummary>,
    selected: Option<String>,
    creating: bool,
    action_error: Option<ChatActionError>,
    messages: Vec<MessageSummary>,
    message_phase: MessagePhase,
    send_error: Option<ChatFailure>,
    sending: bool,
    reply_error: Option<ReplyFailure>,
    generating: bool,
    usage: Option<TokenUsage>,
    draft: String,
    /// 待发送的 Chat 附件（本地上传 / 失败重试 / 已上传待绑定）；随会话切换清理。
    pending_attachments: ChatAttachments,
    streaming: StreamingDraft,
    tools: StreamingTools,
    approval_edit: Option<ApprovalEditState>,
    cancel_state: CancelState,
    cancel_error: Option<CancelFailure>,
    turn_serial: u64,
    epoch: u64,
    /// 至多一个会话管理操作（行内重命名或删除确认/提交）。
    session_operation: SessionOperation,
    /// 会话管理请求的防陈旧令牌；hydration/登出/新建/提交都会推进它。
    session_serial: u64,
    /// 仅刷新会话列表的请求令牌；hydration/认证清理/新建/会话变更都会推进它。
    session_list_serial: u64,
}

/// 当前回合停止请求的阶段。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum CancelState {
    /// 未请求停止，停止按钮可用。
    #[default]
    Idle,
    /// `cancel_turn` 正在发送，按钮禁用并显示“停止中…”。
    Submitting,
    /// `cancel_turn` 已被接受，等待 `run_turn` 的最终 `cancelled` 响应。
    Submitted,
}

/// 会话管理操作的界面状态。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
enum SessionOperation {
    /// 没有进行中的会话管理操作。
    #[default]
    None,
    /// 行内重命名：保留用户草稿，提交失败仍可修改或重试。
    Rename {
        /// 目标会话 id。
        session_id: String,
        /// 输入框中的原始草稿；发送时再 trim 并校验。
        draft: String,
        /// 是否已提交并等待真实 PATCH 响应。
        submitting: bool,
        /// 最近一次本地校验或服务端失败。
        error: Option<SessionActionFailure>,
    },
    /// 删除确认：只有点击确认后才发出真实 DELETE。
    Delete {
        /// 目标会话 id。
        session_id: String,
        /// 是否已提交并等待真实 DELETE 响应。
        submitting: bool,
        /// 最近一次服务端失败。
        error: Option<SessionActionFailure>,
    },
}

impl SessionOperation {
    fn is_active(&self) -> bool {
        !matches!(self, Self::None)
    }
}

impl ChatState {
    /// 未注入 client 时的静态状态。
    pub fn new() -> Self {
        Self::default()
    }

    /// 注入 client 后、首次渲染前的初始状态：等待 hydration。
    pub fn loading() -> Self {
        Self {
            phase: ChatPhase::Loading,
            ..Self::default()
        }
    }

    /// 当前加载阶段。
    pub fn phase(&self) -> &ChatPhase {
        &self.phase
    }

    /// 已加载的当前用户。
    pub fn user(&self) -> Option<&AuthUser> {
        self.user.as_ref()
    }

    /// 用真实的新版用户替换已缓存的登录用户。
    ///
    /// 只更新用户缓存；会话列表、选中项、消息、草稿与在途 Chat 动作保持不变。用于
    /// Profile 页成功修改显示名/口令后，由 Shell 同步 `auth_user` 与 Chat 用户，避免后续
    /// hydration/刷新用旧用户覆盖 Shell 的账户显示。
    pub fn update_user(&mut self, user: AuthUser) {
        self.user = Some(user);
    }

    /// 当前会话列表（保持服务端返回顺序）。
    pub fn sessions(&self) -> &[SessionSummary] {
        &self.sessions
    }

    /// 当前选中会话的 id。
    pub fn selected_id(&self) -> Option<&str> {
        self.selected.as_deref()
    }

    /// 当前选中的会话；选中 id 不在列表中时为 `None`。
    pub fn selected_session(&self) -> Option<&SessionSummary> {
        let id = self.selected.as_deref()?;
        self.sessions.iter().find(|session| session.id == id)
    }

    /// 是否正在等待 `create_session`（含随后的列表刷新）。
    pub fn is_creating(&self) -> bool {
        self.creating
    }

    /// 最近一次新建/刷新操作留下的错误；重新开始 hydration 或再次新建时清除。
    pub fn action_error(&self) -> Option<ChatActionError> {
        self.action_error
    }

    /// 当前选中会话的转录（保持服务端返回顺序）。
    pub fn messages(&self) -> &[MessageSummary] {
        &self.messages
    }

    /// 选中会话的消息加载阶段。
    pub fn message_phase(&self) -> &MessagePhase {
        &self.message_phase
    }

    /// 最近一次发送失败的分类；开始新的加载/发送或切换会话时清除。
    pub fn send_error(&self) -> Option<ChatFailure> {
        self.send_error
    }

    /// 是否正在等待 `send_message`。
    pub fn is_sending(&self) -> bool {
        self.sending
    }

    /// 最近一次自动回复失败的分类；开始新的发送/回复或切换会话时清除。
    pub fn reply_error(&self) -> Option<ReplyFailure> {
        self.reply_error
    }

    /// 是否正在等待 `run_turn` 完成（正在生成回复）。
    pub fn is_generating(&self) -> bool {
        self.generating
    }

    /// 最近一次最终 `run_turn` 响应报告的 token 用量。
    ///
    /// 终态 `TurnResult`（`completed` / `failed` / `cancelled`，包括零用量）落地时保存；
    /// 客户端错误、开始新回合/重试、切换/新建/重新加载会话与 hydration 后为 `None`。
    /// 生成期间不读取 SSE `usage` 事件，避免把半截或重复的流式统计当作最终用量。
    pub fn usage(&self) -> Option<&TokenUsage> {
        self.usage.as_ref()
    }

    /// 当前生成回合的流式 assistant 草稿文本。
    ///
    /// 生成期间即使首个 token 尚未到达也返回 `Some("")`，用于渲染带“正在生成”状态的草稿
    /// 气泡；生成结束（完成、失败、取消或客户端错误）及切换/新建/重新加载会话后返回 `None`。
    pub fn streaming_draft(&self) -> Option<&str> {
        self.generating.then_some(self.streaming.text.as_str())
    }

    /// 当前生成回合的流式思考草稿。
    ///
    /// 仅在生成期间且已收到非空 `type == "thinking"` 增量时返回 `Some`，与 assistant 文本
    /// 草稿完全独立；首 token 未到、生成结束（完成、失败、取消或客户端错误）以及切换/新建/
    /// 重新加载会话后返回 `None`。思考内容只在生成期间临时展示，不写入持久化转录。
    pub fn thinking_draft(&self) -> Option<&str> {
        let thinking = self.streaming.thinking.as_str();
        (self.generating && !thinking.is_empty()).then_some(thinking)
    }

    /// 当前生成回合的临时工具卡（按事件 `seq` 顺序）。
    ///
    /// 仅在生成期间有意义；`run_turn` 最终响应落地、切换/新建/重新加载会话或开始新回合后
    /// 清空。持久化的 tool 消息只来自消息加载/`run_turn` 响应，不会写入这里。
    pub fn tool_cards(&self) -> &[ToolCallCard] {
        &self.tools.cards
    }

    /// 是否正在请求停止当前回合（`cancel_turn` 提交中或已接受、等待最终响应）。
    pub fn is_cancelling(&self) -> bool {
        self.cancel_state != CancelState::Idle
    }

    /// 当前是否允许发起停止请求：正在生成且没有提交中的停止请求。
    pub fn can_cancel(&self) -> bool {
        self.generating && self.cancel_state == CancelState::Idle
    }

    /// 最近一次停止请求失败的分类；新的停止请求、回合结束或切换会话时清除。
    pub fn cancel_error(&self) -> Option<CancelFailure> {
        self.cancel_error
    }

    /// 输入区的当前文本；真实输入组件通过 `set_draft` 与之同步，便于无窗口测试。
    pub fn draft(&self) -> &str {
        &self.draft
    }

    /// 更新输入区文本；不会发出任何请求。
    pub fn set_draft(&mut self, draft: impl Into<String>) {
        self.draft = draft.into();
    }

    /// 当前待发送附件（上传中 / 已上传 / 失败），按添加顺序。
    pub fn pending_attachments(&self) -> &[PendingAttachment] {
        self.pending_attachments.items()
    }

    /// 最近一次本地选择 / 校验问题（超限、坏类型等）；成功添加或会话切换后清除。
    pub fn attachment_problem(&self) -> Option<AttachmentProblem> {
        self.pending_attachments.notice()
    }

    /// 是否还有附件正在上传。
    pub fn has_uploading_attachments(&self) -> bool {
        self.pending_attachments.has_uploading()
    }

    /// 上传失败的待发送附件数量。
    pub fn failed_attachment_count(&self) -> usize {
        self.pending_attachments.failed_count()
    }

    /// 当前 Chat 是否允许修改待发送附件（不处于发送 / 生成 / 会话切换中）。
    fn attachments_editable(&self) -> bool {
        self.phase == ChatPhase::Ready
            && !self.sending
            && !self.generating
            && !self.deleting_selected_session()
            && matches!(self.message_phase, MessagePhase::Ready)
            && self.selected.is_some()
    }

    /// Composer 是否允许选择新附件：Chat 与消息已就绪、没有发送/生成，且未达到 8 个上限。
    pub fn can_attach(&self) -> bool {
        self.attachments_editable()
            && self.pending_attachments.len() < chiron_client::ATTACHMENTS_MAX_PER_MESSAGE
    }

    /// 校验并把一个已读取的本地文件加入待发送队列，返回上传令牌。
    ///
    /// 只更新本地状态；调用方把令牌交给 [`chat_attachments::upload_attachment`] 发起真实
    /// `POST .../attachments`，再用 [`apply_attachment_upload`](Self::apply_attachment_upload)
    /// 写入结果。本地校验失败时不发请求并记录可本地化的 [`AttachmentProblem`]。
    pub fn begin_attachment_upload(
        &mut self,
        filename: &str,
        media_type: &str,
        bytes: Vec<u8>,
    ) -> Result<AttachmentUploadTicket, AttachmentProblem> {
        if self.pending_attachments.len() >= chiron_client::ATTACHMENTS_MAX_PER_MESSAGE {
            self.pending_attachments
                .report_problem(AttachmentProblem::TooMany);
            return Err(AttachmentProblem::TooMany);
        }
        let Some(session_id) = self
            .attachments_editable()
            .then(|| self.selected.clone())
            .flatten()
        else {
            self.pending_attachments
                .report_problem(AttachmentProblem::Unavailable);
            return Err(AttachmentProblem::Unavailable);
        };
        self.pending_attachments
            .begin_upload(&session_id, filename, media_type, bytes)
    }

    /// 应用一次上传结果；会话已切换 / 条目已移除 / token 过期时丢弃结果。
    ///
    /// 迟到的成功上传返回 [`AttachmentUploadOutcome::Orphan`]，Shell 应尽力调用
    /// `delete_attachment` 清理服务端孤儿；已失效的失败只返回 `Stale`。
    pub fn apply_attachment_upload(
        &mut self,
        ticket: &AttachmentUploadTicket,
        result: Result<chiron_client::Attachment, AttachmentFailure>,
    ) -> AttachmentUploadOutcome {
        if self.phase != ChatPhase::Ready || self.selected.as_deref() != Some(ticket.session_id()) {
            return match result {
                Ok(attachment) => AttachmentUploadOutcome::Orphan(attachment),
                Err(_) => AttachmentUploadOutcome::Stale,
            };
        }
        self.pending_attachments.apply_upload(ticket, result)
    }

    /// 为一个失败的上传重新生成令牌；会话不允许修改或条目不是失败态时返回 `None`。
    pub fn retry_attachment_upload(&mut self, key: u64) -> Option<AttachmentUploadTicket> {
        if !self.attachments_editable() {
            return None;
        }
        let session_id = self.selected.clone()?;
        self.pending_attachments.retry_upload(&session_id, key)
    }

    /// 移除一个待发送附件；发送/生成中或会话切换后返回 `false`。已上传成功但未绑定的附件
    /// 会进入孤儿列表，等待 Shell 尽力删除。
    pub fn remove_attachment(&mut self, key: u64) -> bool {
        if !self.attachments_editable() {
            return false;
        }
        self.pending_attachments.remove(key)
    }

    /// 记录一次本地选择 / 校验问题，Composer 会明确展示。
    pub fn report_attachment_problem(&mut self, problem: AttachmentProblem) {
        self.pending_attachments.report_problem(problem);
    }

    /// 关闭本地问题提示。
    pub fn dismiss_attachment_problem(&mut self) {
        self.pending_attachments.dismiss_problem();
    }

    /// 取出待清理的服务端孤儿附件（切换会话 / 登出 / 移除 / 迟到成功产生）。
    pub fn take_orphaned_attachments(&mut self) -> Vec<AttachmentOrphan> {
        self.pending_attachments.take_orphans()
    }

    /// 正在编辑或提交重命名的会话 id。
    pub fn renaming_session_id(&self) -> Option<&str> {
        match &self.session_operation {
            SessionOperation::Rename { session_id, .. } => Some(session_id.as_str()),
            _ => None,
        }
    }

    /// 当前重命名输入框草稿；不在重命名编辑/提交态时为 `None`。
    pub fn rename_draft(&self) -> Option<&str> {
        match &self.session_operation {
            SessionOperation::Rename { draft, .. } => Some(draft.as_str()),
            _ => None,
        }
    }

    /// 最近一次重命名失败；修改草稿或开始新操作时清除。
    pub fn rename_error(&self) -> Option<SessionActionFailure> {
        match &self.session_operation {
            SessionOperation::Rename { error, .. } => *error,
            _ => None,
        }
    }

    /// 是否正在等待重命名的真实 PATCH 响应。
    pub fn is_rename_submitting(&self) -> bool {
        matches!(
            &self.session_operation,
            SessionOperation::Rename {
                submitting: true,
                ..
            }
        )
    }

    /// 正在确认或提交删除的会话 id。
    pub fn deleting_session_id(&self) -> Option<&str> {
        match &self.session_operation {
            SessionOperation::Delete { session_id, .. } => Some(session_id.as_str()),
            _ => None,
        }
    }

    /// 最近一次删除失败；开始新操作或取消时清除。
    pub fn delete_error(&self) -> Option<SessionActionFailure> {
        match &self.session_operation {
            SessionOperation::Delete { error, .. } => *error,
            _ => None,
        }
    }

    /// 是否正在等待删除的真实 DELETE 响应。
    pub fn is_delete_submitting(&self) -> bool {
        matches!(
            &self.session_operation,
            SessionOperation::Delete {
                submitting: true,
                ..
            }
        )
    }

    /// 是否有任一会话管理操作处于编辑、确认或提交态。
    pub fn is_session_operation_active(&self) -> bool {
        self.session_operation.is_active()
    }

    /// 是否可以对指定会话开始行内重命名。
    pub fn can_rename_session(&self, session_id: &str) -> bool {
        self.phase == ChatPhase::Ready
            && !self.creating
            && !self.session_operation.is_active()
            && self.sessions.iter().any(|session| session.id == session_id)
    }

    /// 指定会话当前是否因正在发送/生成/等待审批而被禁止删除。
    ///
    /// 只限制当前选中的会话；同一时刻只有一个活动回合，其余会话仍可管理。
    pub fn is_delete_blocked_for_session(&self, session_id: &str) -> bool {
        let has_pending_approval = self
            .tools
            .cards
            .iter()
            .any(|card| card.status() == ToolCallStatus::AwaitingApproval);
        self.selected.as_deref() == Some(session_id)
            && (self.sending || self.generating || has_pending_approval)
    }

    /// 是否可以对指定会话开始删除确认。
    pub fn can_delete_session(&self, session_id: &str) -> bool {
        self.can_rename_session(session_id) && !self.is_delete_blocked_for_session(session_id)
    }

    /// 当前删除操作是否指向选中的会话；用于阻止发送/回合与删除竞争。
    fn deleting_selected_session(&self) -> bool {
        match &self.session_operation {
            SessionOperation::Delete { session_id, .. } => {
                self.selected.as_deref() == Some(session_id.as_str())
            }
            _ => false,
        }
    }

    /// 清空会话管理操作并让所有在途 PATCH/DELETE 响应失效。
    fn invalidate_session_action(&mut self) {
        self.session_operation = SessionOperation::None;
        self.session_serial = self.session_serial.wrapping_add(1);
    }

    /// 让所有在途的会话列表刷新结果失效。
    fn invalidate_session_list_refresh(&mut self) {
        self.session_list_serial = self.session_list_serial.wrapping_add(1);
    }

    /// 开始一次真实的会话列表刷新；只有 Chat 已就绪时可用。
    ///
    /// 同一时刻允许有多个在途刷新，但只有最后一次 [begin](Self::begin_session_list_refresh)
    /// 对应的结果会被 [apply](Self::apply_session_list_refresh) 接受，避免旧列表覆盖新列表。
    pub fn begin_session_list_refresh(&mut self) -> Option<SessionListRefreshRequest> {
        if self.phase != ChatPhase::Ready {
            return None;
        }
        self.session_list_serial = self.session_list_serial.wrapping_add(1);
        Some(SessionListRefreshRequest {
            serial: self.session_list_serial,
        })
    }

    /// 应用一次真实 `list_sessions` 结果；过期请求或 Chat 未就绪时忽略并返回 `false`。
    ///
    /// 成功只替换会话列表，保留当前选中会话、转录、草稿、发送/生成状态与用量；不发起
    /// 任何消息加载，也不在本地补造会话。失败时保留原列表，供调用方处理 401 等错误。
    pub fn apply_session_list_refresh(
        &mut self,
        request: &SessionListRefreshRequest,
        outcome: Result<Vec<SessionSummary>, ChatFailure>,
    ) -> bool {
        if self.phase != ChatPhase::Ready || request.serial != self.session_list_serial {
            return false;
        }
        if let Ok(sessions) = outcome {
            self.sessions = sessions;
        }
        true
    }

    /// 当前是否允许发送：列表已就绪、已选中会话、消息已加载且输入非空。
    ///
    /// 有已上传成功的待发送附件时允许纯附件消息；仍有附件在上传时暂不允许发送，
    /// 上传失败的附件不阻止纯文本发送（界面另行提示它们不会被附带）。
    pub fn can_send(&self) -> bool {
        self.phase == ChatPhase::Ready
            && !self.sending
            && !self.generating
            && !self.deleting_selected_session()
            && matches!(self.message_phase, MessagePhase::Ready)
            && self.selected.is_some()
            && !self.pending_attachments.has_uploading()
            && (!self.draft.trim().is_empty() || self.pending_attachments.has_ready())
    }

    /// 清空当前回合的临时流式状态（文本与思考草稿、工具卡、审批与停止状态）。
    ///
    /// 持久化消息与回复/发送错误不在此处理：`apply_turn` 仍需设置最终错误并合并消息。
    fn clear_turn_transients(&mut self) {
        self.streaming = StreamingDraft::default();
        self.tools = StreamingTools::default();
        self.approval_edit = None;
        self.cancel_state = CancelState::Idle;
        self.cancel_error = None;
    }

    /// 使当前转录失效：推进会话代数、清空消息、取消发送/回复中标记与待重试错误。
    fn invalidate_messages(&mut self, phase: MessagePhase) {
        self.epoch = self.epoch.wrapping_add(1);
        self.messages.clear();
        // 切换 / 新建 / 重新加载 / 登出：未发送附件全部作废；已上传未绑定的 id 进入孤儿列表。
        self.pending_attachments.reset();
        self.usage = None;
        self.clear_turn_transients();
        self.message_phase = phase;
        self.sending = false;
        self.generating = false;
        self.send_error = None;
        self.reply_error = None;
    }

    /// 按 id 合并一条消息：已存在则替换，否则追加，避免发送/加载结果重复显示。
    fn upsert_message(&mut self, message: MessageSummary) {
        match self
            .messages
            .iter_mut()
            .find(|existing| existing.id == message.id)
        {
            Some(existing) => *existing = message,
            None => self.messages.push(message),
        }
    }

    /// 合并本回合返回的消息：只接受当前会话的记录，按 id 去重并按 `seq` 稳定排序。
    fn merge_turn_messages(
        &mut self,
        session_id: &str,
        messages: impl IntoIterator<Item = MessageSummary>,
    ) {
        for message in messages {
            if message.session_id != session_id {
                continue;
            }
            self.upsert_message(message);
        }
        self.messages.sort_by_key(|message| message.seq);
    }

    /// 进入加载态并清除上一轮操作错误；在结果到达前保留已有数据。
    pub fn begin_hydration(&mut self) {
        self.invalidate_session_action();
        self.invalidate_session_list_refresh();
        self.phase = ChatPhase::Loading;
        self.action_error = None;
        self.creating = false;
        self.invalidate_messages(MessagePhase::Idle);
    }

    /// 清除当前认证用户、会话列表、选中会话与输入草稿。
    ///
    /// 仅供 Shell 在确认本地会话已经结束（登出成功或 401）后调用；后续登录必须重新
    /// hydration。这里不会伪造登录态，也不会保留上一个用户的会话缓存。
    pub fn clear_authentication(&mut self) {
        self.invalidate_session_action();
        self.invalidate_session_list_refresh();
        self.phase = ChatPhase::Static;
        self.user = None;
        self.sessions.clear();
        self.selected = None;
        self.creating = false;
        self.action_error = None;
        self.draft.clear();
        self.invalidate_messages(MessagePhase::Idle);
    }

    /// 应用一次启动 hydration 的结果。
    ///
    /// 成功时保留仍然存在的选中项，否则选中第一条；失败时清空列表与选中项，但保留
    /// 列表阶段失败前已解析出的用户。
    pub fn apply_hydration(&mut self, outcome: HydrationOutcome) {
        self.invalidate_session_action();
        self.invalidate_session_list_refresh();
        self.creating = false;
        self.action_error = None;
        match outcome {
            HydrationOutcome::Ready { user, sessions } => {
                let previously_selected = self.selected.take();
                self.user = Some(user);
                self.sessions = sessions;
                self.phase = ChatPhase::Ready;
                self.selected = previously_selected
                    .filter(|id| self.sessions.iter().any(|session| &session.id == id))
                    .or_else(|| self.sessions.first().map(|session| session.id.clone()));
                let phase = if self.selected.is_some() {
                    MessagePhase::Loading
                } else {
                    MessagePhase::Idle
                };
                self.invalidate_messages(phase);
            }
            HydrationOutcome::Failed { user, failure } => {
                self.user = user;
                self.sessions.clear();
                self.selected = None;
                self.phase = ChatPhase::Failed(failure);
                self.invalidate_messages(MessagePhase::Idle);
            }
        }
    }

    /// 开始新建会话；仅当列表已就绪且没有进行中的新建时返回 `true`。
    pub fn begin_create(&mut self) -> bool {
        if self.phase != ChatPhase::Ready || self.creating || self.session_operation.is_active() {
            return false;
        }
        self.creating = true;
        self.action_error = None;
        true
    }

    /// 进入指定会话的行内重命名编辑态；当前标题（非服务端空标题）作为初始草稿。
    pub fn begin_rename(&mut self, session_id: &str) -> bool {
        if self.phase != ChatPhase::Ready || self.creating || self.session_operation.is_active() {
            return false;
        }
        let Some(session) = self
            .sessions
            .iter()
            .find(|session| session.id == session_id)
        else {
            return false;
        };
        let draft = session.title.clone();
        self.session_operation = SessionOperation::Rename {
            session_id: session_id.to_owned(),
            draft,
            submitting: false,
            error: None,
        };
        true
    }

    /// 更新重命名草稿并清除上一次本地/服务端错误；提交中不接受修改。
    pub fn set_rename_draft(&mut self, draft: impl Into<String>) -> bool {
        let next = draft.into();
        if let SessionOperation::Rename {
            draft,
            submitting,
            error,
            ..
        } = &mut self.session_operation
        {
            if *submitting {
                return false;
            }
            *draft = next;
            *error = None;
            true
        } else {
            false
        }
    }

    /// 取消行内重命名；提交中不能取消。
    pub fn cancel_rename(&mut self) -> bool {
        if matches!(
            &self.session_operation,
            SessionOperation::Rename {
                submitting: false,
                ..
            }
        ) {
            self.invalidate_session_action();
            true
        } else {
            false
        }
    }

    /// 校验并提交重命名；非法标题只在本地记录错误，不发请求。
    pub fn begin_rename_submit(&mut self) -> Option<RenameSessionRequest> {
        let (session_id, title) = {
            let SessionOperation::Rename {
                session_id,
                draft,
                submitting,
                error,
            } = &mut self.session_operation
            else {
                return None;
            };
            if *submitting {
                return None;
            }
            let title = draft.trim();
            let failure = if title.is_empty() {
                Some(SessionActionFailure::EmptyTitle)
            } else if title.chars().count() > SESSION_TITLE_MAX_CHARS {
                Some(SessionActionFailure::TitleTooLong)
            } else {
                None
            };
            if let Some(failure) = failure {
                *error = Some(failure);
                return None;
            }
            *submitting = true;
            *error = None;
            (session_id.clone(), title.to_owned())
        };
        self.session_serial = self.session_serial.wrapping_add(1);
        Some(RenameSessionRequest {
            session_id,
            title,
            serial: self.session_serial,
        })
    }

    /// 应用一次真实 PATCH 结果；令牌过期、重复或会话不匹配时忽略。
    ///
    /// 成功用服务端返回的 `SessionSummary` 替换列表中的会话（包括服务端标题与 `updated_at`）；
    /// 失败保留编辑草稿与错误，允许继续修改或重试。响应 id 与请求不一致视为无效响应。
    pub fn apply_rename(
        &mut self,
        request: &RenameSessionRequest,
        outcome: Result<SessionSummary, SessionActionFailure>,
    ) -> bool {
        let valid = matches!(
            &self.session_operation,
            SessionOperation::Rename {
                session_id,
                submitting: true,
                ..
            } if session_id == &request.session_id
        ) && self.session_serial == request.serial;
        if !valid {
            return false;
        }
        match outcome {
            Ok(summary) if summary.id != request.session_id => {
                self.invalidate_session_list_refresh();
                if let SessionOperation::Rename {
                    submitting, error, ..
                } = &mut self.session_operation
                {
                    *submitting = false;
                    *error = Some(SessionActionFailure::Other);
                }
            }
            Ok(summary) => {
                self.invalidate_session_list_refresh();
                if let Some(existing) = self
                    .sessions
                    .iter_mut()
                    .find(|session| session.id == request.session_id)
                {
                    *existing = summary;
                }
                self.session_operation = SessionOperation::None;
            }
            Err(failure) => {
                if let SessionOperation::Rename {
                    submitting, error, ..
                } = &mut self.session_operation
                {
                    *submitting = false;
                    *error = Some(failure);
                }
            }
        }
        true
    }

    /// 进入删除确认态；正在发送/生成/等待审批的当前会话禁止删除。
    pub fn begin_delete(&mut self, session_id: &str) -> bool {
        if !self.can_delete_session(session_id) {
            return false;
        }
        self.session_operation = SessionOperation::Delete {
            session_id: session_id.to_owned(),
            submitting: false,
            error: None,
        };
        true
    }

    /// 取消删除确认；提交中不能取消。
    pub fn cancel_delete(&mut self) -> bool {
        if matches!(
            &self.session_operation,
            SessionOperation::Delete {
                submitting: false,
                ..
            }
        ) {
            self.invalidate_session_action();
            true
        } else {
            false
        }
    }

    /// 确认删除并生成真实 DELETE 令牌；重复确认与当前会话忙碌时返回 `None`。
    pub fn begin_delete_submit(&mut self) -> Option<DeleteSessionRequest> {
        let session_id = match &self.session_operation {
            SessionOperation::Delete {
                session_id,
                submitting: false,
                ..
            } => session_id.clone(),
            _ => return None,
        };
        if self.is_delete_blocked_for_session(&session_id) {
            return None;
        }
        let SessionOperation::Delete {
            submitting, error, ..
        } = &mut self.session_operation
        else {
            return None;
        };
        *submitting = true;
        *error = None;
        self.session_serial = self.session_serial.wrapping_add(1);
        Some(DeleteSessionRequest {
            session_id,
            serial: self.session_serial,
        })
    }

    /// 应用一次真实 DELETE 结果；失败保留确认态与错误，成功从列表移除并正确收尾。
    ///
    /// 删除选中会话时选择原位置的下一个会话（没有则前一个）；没有会话时清空选中。
    /// 这会推进会话代数、清空转录并进入消息加载/空闲态，Shell 随后加载新选中会话的消息。
    pub fn apply_delete(
        &mut self,
        request: &DeleteSessionRequest,
        outcome: Result<(), SessionActionFailure>,
    ) -> bool {
        let valid = matches!(
            &self.session_operation,
            SessionOperation::Delete {
                session_id,
                submitting: true,
                ..
            } if session_id == &request.session_id
        ) && self.session_serial == request.serial;
        if !valid {
            return false;
        }
        match outcome {
            Ok(()) => {
                self.invalidate_session_list_refresh();
                if let Some(index) = self
                    .sessions
                    .iter()
                    .position(|session| session.id == request.session_id)
                {
                    let removed_selected =
                        self.selected.as_deref() == Some(request.session_id.as_str());
                    self.sessions.remove(index);
                    if removed_selected {
                        self.selected = if self.sessions.is_empty() {
                            None
                        } else {
                            Some(self.sessions[index.min(self.sessions.len() - 1)].id.clone())
                        };
                        let phase = if self.selected.is_some() {
                            MessagePhase::Loading
                        } else {
                            MessagePhase::Idle
                        };
                        self.invalidate_messages(phase);
                    }
                }
                self.session_operation = SessionOperation::None;
            }
            Err(failure) => {
                if let SessionOperation::Delete {
                    submitting, error, ..
                } = &mut self.session_operation
                {
                    *submitting = false;
                    *error = Some(failure);
                }
            }
        }
        true
    }

    /// 应用一次新建会话的结果。
    ///
    /// 创建成功时选中新会话；刷新成功则以服务端列表为准（若列表缺少新会话则补到首位），
    /// 刷新失败时保留新会话并记录错误。
    pub fn apply_create(&mut self, outcome: CreateOutcome) {
        self.invalidate_session_action();
        self.creating = false;
        match outcome {
            CreateOutcome::Failed(failure) => {
                self.action_error = Some(ChatActionError::Create(failure));
            }
            CreateOutcome::Created { summary, refreshed } => {
                self.invalidate_session_list_refresh();
                self.selected = Some(summary.id.clone());
                self.invalidate_messages(MessagePhase::Loading);
                match refreshed {
                    Ok(mut sessions) => {
                        if !sessions.iter().any(|session| session.id == summary.id) {
                            sessions.insert(0, summary);
                        }
                        self.sessions = sessions;
                        self.action_error = None;
                    }
                    Err(failure) => {
                        self.action_error = Some(ChatActionError::Refresh(failure));
                        match self
                            .sessions
                            .iter_mut()
                            .find(|session| session.id == summary.id)
                        {
                            Some(existing) => *existing = summary,
                            None => self.sessions.insert(0, summary),
                        }
                    }
                }
            }
        }
    }

    /// 选中列表中的会话；id 不存在时返回 `false` 并保持原选中项。
    ///
    /// 选中项真正变化时清空旧转录、进入 [`MessagePhase::Loading`] 并推进会话代数；
    /// 调用方随后用 [`begin_message_load`](Self::begin_message_load) 发起加载。
    pub fn select(&mut self, id: &str) -> bool {
        if self.sessions.iter().any(|session| session.id == id) {
            if self.selected.as_deref() != Some(id) {
                self.selected = Some(id.to_owned());
                self.invalidate_messages(MessagePhase::Loading);
            }
            true
        } else {
            false
        }
    }

    /// 开始加载选中会话的消息。
    ///
    /// 返回的令牌必须原样交给 [`apply_message_load`](Self::apply_message_load)；
    /// 选中会话变化、重新加载或 hydration/新建会话都会让旧令牌失效。没有选中会话
    /// 或列表尚未就绪时返回 `None`，并把消息阶段置为 [`MessagePhase::Idle`]。
    pub fn begin_message_load(&mut self) -> Option<MessageLoadRequest> {
        self.epoch = self.epoch.wrapping_add(1);
        self.messages.clear();
        self.pending_attachments.reset();
        self.usage = None;
        self.clear_turn_transients();
        self.sending = false;
        self.generating = false;
        self.send_error = None;
        self.reply_error = None;
        if self.phase != ChatPhase::Ready {
            self.message_phase = MessagePhase::Idle;
            return None;
        }
        let Some(session_id) = self.selected.clone() else {
            self.message_phase = MessagePhase::Idle;
            return None;
        };
        self.message_phase = MessagePhase::Loading;
        Some(MessageLoadRequest {
            session_id,
            epoch: self.epoch,
        })
    }

    /// 应用一次消息加载结果；令牌已过期或会话不匹配时忽略并返回 `false`。
    pub fn apply_message_load(
        &mut self,
        request: &MessageLoadRequest,
        outcome: Result<Vec<MessageSummary>, ChatFailure>,
    ) -> bool {
        if request.epoch != self.epoch
            || self.selected.as_deref() != Some(request.session_id.as_str())
            || !matches!(self.message_phase, MessagePhase::Loading)
        {
            return false;
        }
        match outcome {
            Ok(messages) => {
                self.messages.clear();
                for message in messages {
                    self.upsert_message(message);
                }
                self.message_phase = MessagePhase::Ready;
            }
            Err(failure) => {
                self.messages.clear();
                self.message_phase = MessagePhase::Failed(failure);
            }
        }
        true
    }

    /// 开始发送当前输入；仅当 [`can_send`](Self::can_send) 为真时返回令牌。
    ///
    /// 发送期间 [`can_send`](Self::can_send) 为假，重复调用返回 `None`，因此同一
    /// 条内容不会被并发发送两次。
    pub fn begin_send(&mut self) -> Option<SendRequest> {
        if !self.can_send() {
            return None;
        }
        let session_id = self.selected.clone()?;
        let content = self.draft.trim().to_owned();
        let attachment_ids = self.pending_attachments.ready_attachment_ids();
        self.sending = true;
        self.send_error = None;
        self.reply_error = None;
        Some(SendRequest {
            session_id,
            content,
            attachment_ids,
            epoch: self.epoch,
        })
    }

    /// 应用一次发送结果；令牌已过期（例如期间切换了会话）时忽略并返回 `false`。
    ///
    /// 成功后按 id 去重追加服务端返回的消息，并在输入区仍是刚发送的内容时清空输入；
    /// 失败时保留输入内容并记录可本地化的错误，等待用户重试。这里只消费服务端返回的
    /// 用户消息，不会伪造助手回复；自动回复由随后的 [`begin_turn`](Self::begin_turn)
    /// 启动，发送失败时不应调用它。
    pub fn apply_send(
        &mut self,
        request: &SendRequest,
        outcome: Result<MessageSummary, ChatFailure>,
    ) -> bool {
        if request.epoch != self.epoch
            || self.selected.as_deref() != Some(request.session_id.as_str())
            || !self.sending
        {
            return false;
        }
        self.sending = false;
        match outcome {
            Ok(message) => {
                self.send_error = None;
                // 服务端已在同一事务里绑定消息：清空待发送队列，且不把这些附件当孤儿删除。
                self.pending_attachments.clear_after_send();
                self.upsert_message(message);
                if self.draft.trim() == request.content {
                    self.draft.clear();
                }
            }
            Err(failure) => {
                self.send_error = Some(failure);
            }
        }
        true
    }

    /// 开始一次自动回复：仅当列表/消息已就绪、已选中会话且没有发送/回复进行中时返回令牌。
    ///
    /// 发送成功后由界面调用；回复期间 [`can_send`](Self::can_send) 为假，重复调用返回
    /// `None`，因此同一回合不会被重复触发。开始时会清除上一次回复错误。
    pub fn begin_turn(&mut self) -> Option<TurnRequest> {
        if self.phase != ChatPhase::Ready
            || self.sending
            || self.generating
            || self.deleting_selected_session()
            || !matches!(self.message_phase, MessagePhase::Ready)
        {
            return None;
        }
        let session_id = self.selected.clone()?;
        self.reply_error = None;
        self.usage = None;
        self.turn_serial = self.turn_serial.wrapping_add(1);
        self.clear_turn_transients();
        self.generating = true;
        Some(TurnRequest {
            session_id,
            epoch: self.epoch,
            turn: self.turn_serial,
        })
    }

    /// 重试上一次失败的回复：仅在存在回复错误时返回令牌。
    ///
    /// 只重新调用 `run_turn`，不会再次发送用户消息；开始重试时清除旧错误，重试期间
    /// 重复调用返回 `None`。
    pub fn begin_reply_retry(&mut self) -> Option<TurnRequest> {
        self.reply_error?;
        self.begin_turn()
    }

    /// 回合令牌是否仍对应当前选中的、正在进行中的生成回合。
    fn is_current_turn(&self, request: &TurnRequest) -> bool {
        self.generating
            && request.epoch == self.epoch
            && request.turn == self.turn_serial
            && self.selected.as_deref() == Some(request.session_id.as_str())
    }

    /// 应用一条当前生成回合的会话级 SSE 事件。
    ///
    /// 仅当令牌仍属于当前会话、当前代数与当前生成回合时处理：把 `type == "text"` 的
    /// `data.content` 追加到流式草稿，把 `type == "thinking"` 的 `data.content` 追加到独立的
    /// 思考草稿，并把 `tool_call` / `approval` / `tool_result` 归约到临时工具卡；其他类型
    /// （usage / done / error 等）、非法 JSON、缺字段事件与过期会话/回合事件被忽略，不改变
    /// 加载状态、错误或最终结果——完成状态与持久化消息始终以 `run_turn` 的响应为准。
    /// 返回 `true` 表示文本草稿、思考草稿或工具卡因本次事件发生变化。
    pub fn apply_stream_event(&mut self, request: &TurnRequest, event: &SseEvent) -> bool {
        if !self.is_current_turn(request) {
            return false;
        }
        let draft_changed = self.streaming.push_payload(&event.data);
        let tools_changed = self.tools.push_payload(&event.data);
        let edit_closed = self.close_edit_if_card_closed();
        draft_changed || tools_changed || edit_closed
    }

    /// 当前正在编辑参数的工具调用 id；没有编辑会话时为 `None`。
    pub fn editing_tool_call_id(&self) -> Option<&str> {
        self.approval_edit
            .as_ref()
            .map(|edit| edit.tool_call_id.as_str())
    }

    /// 指定工具卡是否正处于参数编辑态。
    pub fn is_editing(&self, tool_call_id: &str) -> bool {
        self.approval_edit
            .as_ref()
            .is_some_and(|edit| edit.tool_call_id == tool_call_id)
    }

    /// 当前编辑会话的 JSON 草稿；不在编辑态时为 `None`。
    pub fn edit_draft(&self) -> Option<&str> {
        self.approval_edit.as_ref().map(|edit| edit.draft.as_str())
    }

    /// 当前编辑会话的本地 JSON 校验错误；修改草稿或提交成功时清除。
    pub fn edit_error(&self) -> Option<ApprovalEditError> {
        self.approval_edit.as_ref().and_then(|edit| edit.error)
    }

    /// 进入参数编辑态：把工具卡当前的 arguments JSON 原文带入草稿。
    ///
    /// 只有正在生成且等待审批、仍可响应（空闲或失败可重试）的工具卡能进入编辑；一次只允许
    /// 编辑一张卡，重复调用同一张卡保持草稿不变并返回 `true`，编辑另一张卡返回 `false`。
    /// 进入编辑会清除该卡上一次批准/拒绝失败的状态；编辑提交失败后的重试直接复用当前草稿。
    pub fn begin_edit(&mut self, tool_call_id: &str) -> bool {
        if !self.generating {
            return false;
        }
        if let Some(edit) = &self.approval_edit {
            return edit.tool_call_id == tool_call_id;
        }
        let Some(card) = self.tools.cards.iter().find(|card| card.id == tool_call_id) else {
            return false;
        };
        if !card.can_respond() {
            return false;
        }
        let draft = card.arguments.clone();
        if matches!(card.approval, ToolApprovalState::Failed { .. }) {
            self.set_approval_state(tool_call_id, ToolApprovalState::Idle);
        }
        self.approval_edit = Some(ApprovalEditState {
            tool_call_id: tool_call_id.to_owned(),
            draft,
            error: None,
        });
        true
    }

    /// 更新当前编辑草稿并清除本地校验错误。
    ///
    /// 不在编辑态、工具卡已不能响应或编辑正在提交时返回 `false` 且不改动草稿。
    pub fn set_edit_draft(&mut self, draft: impl Into<String>) -> bool {
        let Some(target) = self
            .approval_edit
            .as_ref()
            .map(|edit| edit.tool_call_id.clone())
        else {
            return false;
        };
        let editable = self
            .tools
            .cards
            .iter()
            .find(|card| card.id == target)
            .is_some_and(ToolCallCard::can_respond);
        if !editable {
            return false;
        }
        let Some(edit) = self.approval_edit.as_mut() else {
            return false;
        };
        edit.draft = draft.into();
        edit.error = None;
        true
    }

    /// 取消当前参数编辑态并丢弃草稿；提交中不允许取消，返回是否真的结束了编辑会话。
    pub fn cancel_edit(&mut self) -> bool {
        let Some(edit) = self.approval_edit.as_ref() else {
            return false;
        };
        let submitting = self
            .tools
            .cards
            .iter()
            .find(|card| card.id == edit.tool_call_id)
            .is_some_and(|card| {
                card.approval == ToolApprovalState::Submitting(ApprovalDecision::Edit)
            });
        if submitting {
            return false;
        }
        self.approval_edit = None;
        true
    }

    /// 校验当前编辑草稿并开始提交 `edit` 审批。
    ///
    /// 草稿必须是合法 JSON 且顶层为对象：非法 JSON 或非对象只在本地记录
    /// [`ApprovalEditError`] 并返回 `None`，不会产生请求令牌；成功返回携带解析后
    /// `arguments` 的 [`ApprovalRequest`]，卡片进入 `Submitting(Edit)` 防止重入。
    pub fn begin_edit_approval(&mut self, tool_call_id: &str) -> Option<ApprovalRequest> {
        if !self.generating {
            return None;
        }
        let session_id = self.selected.clone()?;
        let edit = self.approval_edit.as_ref()?;
        if edit.tool_call_id != tool_call_id {
            return None;
        }
        let draft = edit.draft.clone();
        let card = self
            .tools
            .cards
            .iter()
            .find(|card| card.id == tool_call_id)?;
        if !card.can_respond() {
            return None;
        }
        let parsed = match serde_json::from_str::<serde_json::Value>(&draft) {
            Ok(value) if value.is_object() => value,
            Ok(_) => {
                if let Some(edit) = self.approval_edit.as_mut() {
                    edit.error = Some(ApprovalEditError::NotObject);
                }
                return None;
            }
            Err(_) => {
                if let Some(edit) = self.approval_edit.as_mut() {
                    edit.error = Some(ApprovalEditError::InvalidJson);
                }
                return None;
            }
        };
        if let Some(edit) = self.approval_edit.as_mut() {
            edit.error = None;
        }
        self.set_approval_state(
            tool_call_id,
            ToolApprovalState::Submitting(ApprovalDecision::Edit),
        );
        Some(ApprovalRequest {
            session_id,
            tool_call_id: tool_call_id.to_owned(),
            decision: ApprovalDecision::Edit,
            arguments: Some(parsed),
            epoch: self.epoch,
            turn: self.turn_serial,
        })
    }

    /// 工具事件把正在编辑的卡推进出“等待审批”后丢弃编辑态，并告知界面需要重绘。
    fn close_edit_if_card_closed(&mut self) -> bool {
        let Some(edit) = self.approval_edit.as_ref() else {
            return false;
        };
        let still_waiting = self.tools.cards.iter().any(|card| {
            card.id == edit.tool_call_id && card.status == ToolCallStatus::AwaitingApproval
        });
        if still_waiting {
            false
        } else {
            self.approval_edit = None;
            true
        }
    }

    /// 开始提交一次审批决定；仅当工具卡等待审批且没有提交中/已提交的请求时返回令牌。
    ///
    /// 返回令牌的同时卡片进入 [`ToolApprovalState::Submitting`]，重复点击返回 `None`，
    /// 因此同一审批不会被并发提交两次。成功/失败分别由 [`apply_approval`](Self::apply_approval)
    /// 写入 `Submitted` 或 `Failed`（可重试）。`Edit` 必须走
    /// [`begin_edit_approval`](Self::begin_edit_approval) 以携带校验后的参数；正在编辑的
    /// 工具卡也不能直接批准/拒绝，避免草稿与审批状态分叉。
    pub fn begin_approval(
        &mut self,
        tool_call_id: &str,
        decision: ApprovalDecision,
    ) -> Option<ApprovalRequest> {
        if !self.generating || decision == ApprovalDecision::Edit {
            return None;
        }
        if self.is_editing(tool_call_id) {
            return None;
        }
        let session_id = self.selected.clone()?;
        let card = self
            .tools
            .cards
            .iter()
            .find(|card| card.id == tool_call_id)?;
        if !card.can_respond() {
            return None;
        }
        self.set_approval_state(tool_call_id, ToolApprovalState::Submitting(decision));
        Some(ApprovalRequest {
            session_id,
            tool_call_id: tool_call_id.to_owned(),
            decision,
            arguments: None,
            epoch: self.epoch,
            turn: self.turn_serial,
        })
    }

    /// 更新指定工具卡的审批状态（同时写入卡片与重放叠加表）。
    fn set_approval_state(&mut self, tool_call_id: &str, state: ToolApprovalState) {
        self.tools.approvals.insert(tool_call_id.to_owned(), state);
        if let Some(card) = self
            .tools
            .cards
            .iter_mut()
            .find(|card| card.id == tool_call_id)
        {
            card.approval = state;
        }
    }

    /// 应用一次审批提交结果；令牌过期、会话/回合变化或卡片不再等待审批时忽略并返回
    /// `false`。
    ///
    /// 成功时卡片进入 [`ToolApprovalState::Submitted`]（等待后续 `tool_result`），不伪造
    /// 工具执行成功；失败时记录本地化错误并回到可重试状态，不改变工具卡状态。编辑审批
    /// 成功会结束编辑态；失败则保留编辑态与草稿，供用户修改或原样重试。
    pub fn apply_approval(
        &mut self,
        request: &ApprovalRequest,
        outcome: Result<(), ApprovalFailure>,
    ) -> bool {
        if !self.generating
            || request.epoch != self.epoch
            || request.turn != self.turn_serial
            || self.selected.as_deref() != Some(request.session_id.as_str())
        {
            return false;
        }
        let Some(card) = self
            .tools
            .cards
            .iter()
            .find(|card| card.id == request.tool_call_id)
        else {
            return false;
        };
        if card.status != ToolCallStatus::AwaitingApproval
            || card.approval != ToolApprovalState::Submitting(request.decision)
        {
            return false;
        }
        let succeeded = outcome.is_ok();
        let next = match outcome {
            Ok(()) => ToolApprovalState::Submitted(request.decision),
            Err(failure) => ToolApprovalState::Failed {
                decision: request.decision,
                failure,
            },
        };
        self.set_approval_state(&request.tool_call_id, next);
        if succeeded
            && request.decision == ApprovalDecision::Edit
            && self.is_editing(&request.tool_call_id)
        {
            self.approval_edit = None;
        }
        true
    }

    /// 开始停止当前回合；仅当正在生成且没有进行中的停止请求时返回令牌。
    ///
    /// 返回令牌的同时进入“停止中”（按钮禁用防重复），成功后保持“停止中”直到
    /// `run_turn` 的最终响应（通常是 `cancelled`）由 [`apply_turn`](Self::apply_turn) 收尾；
    /// 失败时由 [`apply_cancel`](Self::apply_cancel) 恢复按钮并记录可本地化的错误。
    pub fn begin_cancel(&mut self) -> Option<CancelRequest> {
        if !self.can_cancel() {
            return None;
        }
        let session_id = self.selected.clone()?;
        self.cancel_state = CancelState::Submitting;
        self.cancel_error = None;
        Some(CancelRequest {
            session_id,
            epoch: self.epoch,
            turn: self.turn_serial,
        })
    }

    /// 应用一次停止请求结果；令牌过期、会话/回合变化或没有提交中的停止请求时忽略并返回
    /// `false`。
    ///
    /// 成功只表示网关已接受取消请求，仍需等待 `run_turn` 最终响应，因此不结束生成状态；
    /// 失败时恢复停止按钮（`Idle`）并保存错误供界面展示。
    pub fn apply_cancel(
        &mut self,
        request: &CancelRequest,
        outcome: Result<(), CancelFailure>,
    ) -> bool {
        if !self.generating
            || self.cancel_state != CancelState::Submitting
            || request.epoch != self.epoch
            || request.turn != self.turn_serial
            || self.selected.as_deref() != Some(request.session_id.as_str())
        {
            return false;
        }
        match outcome {
            Ok(()) => {
                self.cancel_state = CancelState::Submitted;
                self.cancel_error = None;
            }
            Err(failure) => {
                self.cancel_state = CancelState::Idle;
                self.cancel_error = Some(failure);
            }
        }
        true
    }

    /// 应用一次回复结果；令牌已过期（切换会话、重新加载等）或会话不匹配时忽略并返回
    /// `false`。
    ///
    /// 成功（`completed` 且无 `error`）时按 id 去重、按 `seq` 排序合并本回合的
    /// assistant/tool 消息并清除回复错误与流式草稿；失败、取消或客户端错误时保留已有
    /// 转录并设置本地化错误，同时丢弃半截流式草稿（不把未持久化的内容伪装成消息），保留
    /// “重试回复”入口。这里不会再次发送用户消息，也不会改动输入草稿。
    ///
    /// 任何带 `TurnResult` 的终态（`completed` / `failed` / `cancelled`，包括带 `error` 的
    /// `completed` 或零用量）都保存响应中的 `input_tokens` / `output_tokens`，且不写入消息
    /// 内容；`Err` 没有权威的最终响应，用量保持为空。
    pub fn apply_turn(
        &mut self,
        request: &TurnRequest,
        outcome: Result<TurnResult, ReplyFailure>,
    ) -> bool {
        if !self.is_current_turn(request) {
            return false;
        }
        self.generating = false;
        self.clear_turn_transients();
        match outcome {
            Ok(result) => {
                self.reply_error = ReplyFailure::from_turn(&result);
                self.usage = Some(TokenUsage {
                    input_tokens: result.input_tokens,
                    output_tokens: result.output_tokens,
                });
                self.merge_turn_messages(&request.session_id, result.messages);
            }
            Err(failure) => {
                self.reply_error = Some(failure);
                self.usage = None;
            }
        }
        true
    }
}

/// 解析当前用户：已有令牌时校验当前会话，否则执行本地 owner bootstrap。
async fn resolve_user(client: &dyn ChironClient) -> Result<AuthUser, ChatFailure> {
    let result = if client.is_authenticated() {
        client.current_session().await
    } else {
        client.bootstrap_local().await
    };
    result.map_err(|error| ChatFailure::from_client_error(&error))
}

/// 执行启动 hydration：当前用户 → 第一页会话列表。
pub(crate) async fn hydrate(client: &dyn ChironClient) -> HydrationOutcome {
    let user = match resolve_user(client).await {
        Ok(user) => user,
        Err(failure) => {
            return HydrationOutcome::Failed {
                user: None,
                failure,
            };
        }
    };
    match client.list_sessions(SESSION_PAGE_LIMIT, 0).await {
        Ok(response) => HydrationOutcome::Ready {
            user,
            sessions: response.sessions,
        },
        Err(error) => HydrationOutcome::Failed {
            user: Some(user),
            failure: ChatFailure::from_client_error(&error),
        },
    }
}

/// 只重新读取第一页会话列表（不解析用户、不扰动选中会话/转录/回合状态）。
pub(crate) async fn refresh_sessions(
    client: &dyn ChironClient,
) -> Result<Vec<SessionSummary>, ChatFailure> {
    client
        .list_sessions(SESSION_PAGE_LIMIT, 0)
        .await
        .map(|response| response.sessions)
        .map_err(|error| ChatFailure::from_client_error(&error))
}

/// 创建会话（空标题由网关填默认标题）并刷新第一页列表；刷新失败不回滚已创建的会话。
pub(crate) async fn create_session(client: &dyn ChironClient) -> CreateOutcome {
    let summary = match client
        .create_session(&CreateSessionRequest::default())
        .await
    {
        Ok(summary) => summary,
        Err(error) => return CreateOutcome::Failed(ChatFailure::from_client_error(&error)),
    };
    let refreshed = match client.list_sessions(SESSION_PAGE_LIMIT, 0).await {
        Ok(response) => Ok(response.sessions),
        Err(error) => Err(ChatFailure::from_client_error(&error)),
    };
    CreateOutcome::Created { summary, refreshed }
}

/// 通过真实 `PATCH /v1/sessions/{id}` 重命名会话，并保留服务端返回的记录。
pub(crate) async fn rename_session(
    client: &dyn ChironClient,
    session_id: &str,
    title: &str,
) -> Result<SessionSummary, SessionActionFailure> {
    client
        .rename_session(session_id, title)
        .await
        .map_err(|error| SessionActionFailure::from_client_error(&error))
}

/// 通过真实 `DELETE /v1/sessions/{id}` 删除会话。
pub(crate) async fn delete_session(
    client: &dyn ChironClient,
    session_id: &str,
) -> Result<(), SessionActionFailure> {
    client
        .delete_session(session_id)
        .await
        .map_err(|error| SessionActionFailure::from_client_error(&error))
}

/// 加载会话消息；错误只保留可本地化的分类。
pub(crate) async fn load_messages(
    client: &dyn ChironClient,
    session_id: &str,
) -> Result<Vec<MessageSummary>, ChatFailure> {
    client
        .list_messages(session_id)
        .await
        .map(|response| response.messages)
        .map_err(|error| ChatFailure::from_client_error(&error))
}

/// 发送一条用户消息；只调用 `send_message`，不生成或伪造任何助手回复。
pub(crate) async fn send_message(
    client: &dyn ChironClient,
    session_id: &str,
    content: &str,
) -> Result<MessageSummary, ChatFailure> {
    client
        .send_message(session_id, content)
        .await
        .map_err(|error| ChatFailure::from_client_error(&error))
}

/// 发送一条带附件 id 的用户消息；空 id 列表与旧 `send_message` 完全等价。
pub(crate) async fn send_message_with_attachments(
    client: &dyn ChironClient,
    session_id: &str,
    content: &str,
    attachment_ids: &[String],
) -> Result<MessageSummary, ChatFailure> {
    client
        .send_message_with_attachments(session_id, content, attachment_ids)
        .await
        .map_err(|error| ChatFailure::from_client_error(&error))
}

/// 执行一次 Agent 回合；错误只保留可本地化的回复错误分类。
pub(crate) async fn run_turn(
    client: &dyn ChironClient,
    session_id: &str,
) -> Result<TurnResult, ReplyFailure> {
    client
        .run_turn(session_id)
        .await
        .map_err(|error| ReplyFailure::from_client_error(&error))
}

/// 提交一次工具审批决定。
///
/// `decision` 为 `approve` / `reject` / `edit`；仅编辑审批携带解析并校验后的 JSON object
/// 参数，`reason` 始终为 `None`。
pub(crate) async fn respond_approval(
    client: &dyn ChironClient,
    session_id: &str,
    tool_call_id: &str,
    decision: &str,
    arguments: Option<serde_json::Value>,
) -> Result<(), ApprovalFailure> {
    client
        .respond_approval(session_id, tool_call_id, decision, arguments, None)
        .await
        .map_err(|error| ApprovalFailure::from_client_error(&error))
}

/// 请求取消当前回合；只把“网关已接受”作为成功，最终结果仍等待 `run_turn`。
pub(crate) async fn cancel_turn(
    client: &dyn ChironClient,
    session_id: &str,
) -> Result<(), CancelFailure> {
    client
        .cancel_turn(session_id)
        .await
        .map_err(|error| CancelFailure::from_client_error(&error))
}

/// 先完成会话级 SSE 握手与订阅，再执行一次 `run_turn`。
///
/// 只有订阅握手成功后才启动 `run_turn`，因此回合开始后产生的首 token 不会因为连接尚未建立
/// 而丢失。订阅失败（例如 `Unsupported` 或网络错误）只退化为无增量的阻塞路径，最终回复仍由
/// `run_turn` 的结果决定；事件流读取/重连失败同样只停止增量消费。调用方在切换会话、新建或
/// 重新加载会话时应丢弃运行该 future 的任务，以关闭旧订阅。
pub(crate) async fn run_turn_streaming(
    client: &dyn ChironClient,
    session_id: &str,
    on_event: impl FnMut(&SseEvent),
) -> Result<TurnResult, ReplyFailure> {
    match client.subscribe_events_for_session(session_id).await {
        Ok(events) => run_turn_with_events(client, session_id, events, on_event).await,
        Err(_) => run_turn(client, session_id).await,
    }
}

/// 并发推进 `run_turn` 与会话级 SSE 事件消费：事件到达即回调，回合响应返回即结束并丢弃
/// 订阅流。事件流先于回合就绪时优先交付已缓冲事件；读取失败只停止增量消费，仍等待
/// `run_turn` 的最终结果。
async fn run_turn_with_events(
    client: &dyn ChironClient,
    session_id: &str,
    events: EventStream,
    mut on_event: impl FnMut(&SseEvent),
) -> Result<TurnResult, ReplyFailure> {
    let mut events = events;
    let mut turn = Box::pin(run_turn(client, session_id));
    loop {
        match future::select(events.next(), turn).await {
            Either::Left((item, pending_turn)) => {
                turn = pending_turn;
                match item {
                    Some(Ok(event)) => on_event(&event),
                    Some(Err(_)) | None => break,
                }
            }
            Either::Right((outcome, _next_event)) => return outcome,
        }
    }
    // Stop consuming (and close) the subscription while the blocking turn finishes.
    drop(events);
    turn.await
}

/// 把消息角色映射为本地化标签；未知角色返回 `None`，由界面原样显示角色文本。
pub fn message_role_label(role: &str) -> Option<Msg> {
    match role.trim().to_ascii_lowercase().as_str() {
        "user" => Some(Msg::ChatRoleUser),
        "assistant" => Some(Msg::ChatRoleAssistant),
        "tool" => Some(Msg::ChatRoleTool),
        "system" => Some(Msg::ChatRoleSystem),
        _ => None,
    }
}

/// 当前用户的展示名：`name` → `nickname` → `username` → `email` → `id`，均为空时返回空串。
pub fn user_display_name(user: &AuthUser) -> String {
    [
        Some(user.name.as_str()),
        user.nickname.as_deref(),
        user.username.as_deref(),
        Some(user.email.as_str()),
        Some(user.id.as_str()),
    ]
    .into_iter()
    .flatten()
    .map(str::trim)
    .find(|value| !value.is_empty())
    .unwrap_or_default()
    .to_owned()
}

/// 把 Unix 毫秒格式化为 UTC 的 `YYYY-MM-DD HH:MM UTC`；非正时间戳返回 `None`。
pub fn format_session_time(timestamp_ms: i64) -> Option<String> {
    if timestamp_ms <= 0 {
        return None;
    }
    let total_minutes = timestamp_ms / 60_000;
    let days = total_minutes.div_euclid(24 * 60);
    let minutes_of_day = total_minutes.rem_euclid(24 * 60);
    let (year, month, day) = civil_from_days(days);
    Some(format!(
        "{year:04}-{month:02}-{day:02} {:02}:{:02} UTC",
        minutes_of_day / 60,
        minutes_of_day % 60
    ))
}

/// Unix 纪元天数 → 公历 (年, 月, 日)，算法见 Howard Hinnant 的 `civil_from_days`。
fn civil_from_days(days_since_epoch: i64) -> (i64, u32, u32) {
    let z = days_since_epoch + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let day_of_era = z - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_prime = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_prime + 2) / 5 + 1;
    let month = if month_prime < 10 {
        month_prime + 3
    } else {
        month_prime - 9
    };
    (
        if month <= 2 { year + 1 } else { year },
        month as u32,
        day as u32,
    )
}

#[cfg(test)]
mod tests {
    use std::future::Future;
    use std::pin::pin;
    use std::sync::{Arc, Mutex};
    use std::task::{Context, Poll, Waker};

    use async_trait::async_trait;
    use chiron_client::{
        Attachment, EventStream, MessageAttachment, MessageListResponse, MessageToolCall,
        SessionListResponse, SseEvent, UploadAttachmentRequest,
    };

    use super::*;

    fn owner() -> AuthUser {
        AuthUser {
            id: "user-1".to_owned(),
            email: "owner@local".to_owned(),
            name: "Owner".to_owned(),
            role: "owner".to_owned(),
            ..AuthUser::default()
        }
    }

    fn session(id: &str, title: &str, updated_at: i64) -> SessionSummary {
        SessionSummary {
            id: id.to_owned(),
            title: title.to_owned(),
            model: None,
            created_at: updated_at,
            updated_at,
        }
    }

    fn message(
        id: &str,
        session_id: &str,
        seq: i64,
        role: &str,
        content: &str,
        created_at: i64,
    ) -> MessageSummary {
        MessageSummary {
            id: id.to_owned(),
            session_id: session_id.to_owned(),
            seq,
            role: role.to_owned(),
            content: content.to_owned(),
            created_at,
            tool_calls: Vec::new(),
            tool_call_id: None,
            is_error: None,
            attachments: Vec::new(),
        }
    }

    fn tool_call(id: &str, name: &str, arguments: &str) -> MessageToolCall {
        MessageToolCall {
            id: id.to_owned(),
            name: name.to_owned(),
            arguments: arguments.to_owned(),
        }
    }

    fn attachment_meta(id: &str, media_type: &str, size: u64) -> MessageAttachment {
        MessageAttachment {
            id: id.to_owned(),
            filename: "asset".to_owned(),
            media_type: media_type.to_owned(),
            size,
            sha256: "b".repeat(64),
        }
    }

    fn uploaded_attachment(id: &str, session_id: &str) -> Attachment {
        Attachment {
            id: id.to_owned(),
            session_id: session_id.to_owned(),
            message_id: None,
            filename: "notes.txt".to_owned(),
            media_type: "text/plain".to_owned(),
            size: 5,
            sha256: "a".repeat(64),
            created_at: 1_700_000_000_000,
            state: chiron_client::ATTACHMENT_STATE_PENDING.to_owned(),
        }
    }

    fn assistant_message(
        id: &str,
        seq: i64,
        content: &str,
        tool_calls: Vec<MessageToolCall>,
    ) -> MessageSummary {
        MessageSummary {
            tool_calls,
            ..message(id, "sess_1", seq, "assistant", content, seq * 1_000)
        }
    }

    fn tool_message(
        id: &str,
        seq: i64,
        tool_call_id: Option<&str>,
        content: &str,
        is_error: Option<bool>,
    ) -> MessageSummary {
        MessageSummary {
            tool_call_id: tool_call_id.map(str::to_owned),
            is_error,
            ..message(id, "sess_1", seq, "tool", content, seq * 1_000)
        }
    }

    fn turn_result(status: &str, messages: Vec<MessageSummary>, error: Option<&str>) -> TurnResult {
        TurnResult {
            turn_id: "turn_test".to_owned(),
            status: status.to_owned(),
            messages,
            input_tokens: 12,
            output_tokens: 34,
            error: error.map(str::to_owned),
        }
    }

    fn usage_turn_result(
        status: &str,
        input_tokens: u64,
        output_tokens: u64,
        error: Option<&str>,
    ) -> TurnResult {
        TurnResult {
            turn_id: "turn_usage".to_owned(),
            status: status.to_owned(),
            messages: Vec::new(),
            input_tokens,
            output_tokens,
            error: error.map(str::to_owned),
        }
    }

    fn http_status(status: u16) -> ClientError {
        ClientError::HttpStatus {
            status,
            code: None,
            message: None,
        }
    }

    fn http_error() -> ClientError {
        ClientError::HttpStatus {
            status: 500,
            code: None,
            message: None,
        }
    }

    fn block_on<F: Future>(future: F) -> F::Output {
        let waker = Waker::noop();
        let mut context = Context::from_waker(waker);
        let mut future = pin!(future);
        loop {
            match future.as_mut().poll(&mut context) {
                Poll::Ready(output) => return output,
                Poll::Pending => std::thread::yield_now(),
            }
        }
    }

    type ApprovalCall = (
        String,
        String,
        String,
        Option<serde_json::Value>,
        Option<String>,
    );

    struct FakeState {
        authenticated: bool,
        bootstrap_result: Result<AuthUser, ClientError>,
        current_session_result: Result<AuthUser, ClientError>,
        sessions_result: Result<Vec<SessionSummary>, ClientError>,
        create_result: Result<SessionSummary, ClientError>,
        rename_result: Result<SessionSummary, ClientError>,
        delete_result: Result<(), ClientError>,
        messages_result: Result<Vec<MessageSummary>, ClientError>,
        send_result: Result<MessageSummary, ClientError>,
        turn_result: Result<TurnResult, ClientError>,
        cancel_result: Result<(), ClientError>,
        approval_result: Result<(), ClientError>,
        subscribe_result: Result<Vec<Result<SseEvent, ClientError>>, ClientError>,
        upload_attachment_result: Result<Attachment, ClientError>,
        attachment_content_result: Result<Vec<u8>, ClientError>,
        bootstrap_calls: u32,
        current_session_calls: u32,
        list_calls: u32,
        create_calls: u32,
        rename_calls: Vec<(String, String)>,
        delete_calls: Vec<String>,
        messages_calls: Vec<String>,
        send_calls: Vec<(String, String)>,
        turn_calls: Vec<String>,
        cancel_calls: Vec<String>,
        approval_calls: Vec<ApprovalCall>,
        subscribe_calls: Vec<String>,
        upload_attachment_calls: Vec<(String, UploadAttachmentRequest)>,
        attachment_content_calls: Vec<(String, String)>,
        delete_attachment_calls: Vec<(String, String)>,
        send_with_attachments_calls: Vec<(String, String, Vec<String>)>,
        turn_with_attachments_calls: Vec<(String, Vec<String>)>,
    }

    impl Default for FakeState {
        fn default() -> Self {
            Self {
                authenticated: false,
                bootstrap_result: Ok(owner()),
                current_session_result: Ok(owner()),
                sessions_result: Ok(vec![session("sess_1", "First chat", 1_700_000_000_000)]),
                create_result: Ok(session("sess_new", "New chat", 1_700_000_100_000)),
                rename_result: Ok(session("sess_1", "Renamed chat", 1_700_000_300_000)),
                delete_result: Ok(()),
                messages_result: Ok(vec![
                    message("msg_1", "sess_1", 1, "user", "Hello", 1_700_000_000_000),
                    message(
                        "msg_2",
                        "sess_1",
                        2,
                        "assistant",
                        "Hi there",
                        1_700_000_010_000,
                    ),
                ]),
                send_result: Ok(message(
                    "msg_new",
                    "sess_1",
                    3,
                    "user",
                    "Follow-up",
                    1_700_000_100_000,
                )),
                turn_result: Ok(TurnResult {
                    turn_id: "turn_1".to_owned(),
                    status: "completed".to_owned(),
                    messages: vec![message(
                        "msg_reply",
                        "sess_1",
                        4,
                        "assistant",
                        "Auto reply",
                        1_700_000_200_000,
                    )],
                    input_tokens: 10,
                    output_tokens: 5,
                    error: None,
                }),
                cancel_result: Ok(()),
                approval_result: Ok(()),
                subscribe_result: Ok(Vec::new()),
                upload_attachment_result: Err(fake_unsupported()),
                attachment_content_result: Err(fake_unsupported()),
                bootstrap_calls: 0,
                current_session_calls: 0,
                list_calls: 0,
                create_calls: 0,
                rename_calls: Vec::new(),
                delete_calls: Vec::new(),
                messages_calls: Vec::new(),
                send_calls: Vec::new(),
                turn_calls: Vec::new(),
                cancel_calls: Vec::new(),
                approval_calls: Vec::new(),
                subscribe_calls: Vec::new(),
                upload_attachment_calls: Vec::new(),
                attachment_content_calls: Vec::new(),
                delete_attachment_calls: Vec::new(),
                send_with_attachments_calls: Vec::new(),
                turn_with_attachments_calls: Vec::new(),
            }
        }
    }

    #[derive(Clone, Default)]
    struct FakeClient {
        state: Arc<Mutex<FakeState>>,
    }

    impl FakeClient {
        fn new(configure: impl FnOnce(&mut FakeState)) -> Self {
            let client = Self::default();
            client.write(configure);
            client
        }

        fn read<R>(&self, f: impl FnOnce(&FakeState) -> R) -> R {
            f(&self.state.lock().expect("fake client state poisoned"))
        }

        fn write<R>(&self, f: impl FnOnce(&mut FakeState) -> R) -> R {
            f(&mut self.state.lock().expect("fake client state poisoned"))
        }
    }

    fn fake_unsupported() -> ClientError {
        ClientError::Unsupported("not implemented by the test fake".to_owned())
    }

    #[async_trait]
    impl ChironClient for FakeClient {
        async fn bootstrap_local(&self) -> Result<AuthUser, ClientError> {
            self.write(|state| {
                state.bootstrap_calls += 1;
                if state.bootstrap_result.is_ok() {
                    state.authenticated = true;
                }
                state.bootstrap_result.clone()
            })
        }

        async fn login(&self, _identifier: &str, _password: &str) -> Result<AuthUser, ClientError> {
            Err(fake_unsupported())
        }

        async fn current_session(&self) -> Result<AuthUser, ClientError> {
            self.write(|state| {
                state.current_session_calls += 1;
                state.current_session_result.clone()
            })
        }

        async fn logout(&self) -> Result<(), ClientError> {
            self.write(|state| {
                state.authenticated = false;
            });
            Ok(())
        }

        async fn list_sessions(
            &self,
            _limit: u32,
            _offset: u32,
        ) -> Result<SessionListResponse, ClientError> {
            self.write(|state| {
                state.list_calls += 1;
                state.sessions_result.clone()
            })
            .map(SessionListResponse::new)
        }

        async fn create_session(
            &self,
            _request: &CreateSessionRequest,
        ) -> Result<SessionSummary, ClientError> {
            self.write(|state| {
                state.create_calls += 1;
                state.create_result.clone()
            })
        }

        async fn get_session(&self, _id: &str) -> Result<SessionSummary, ClientError> {
            Err(fake_unsupported())
        }

        async fn delete_session(&self, id: &str) -> Result<(), ClientError> {
            self.write(|state| {
                state.delete_calls.push(id.to_owned());
                state.delete_result.clone()
            })
        }

        async fn rename_session(
            &self,
            id: &str,
            title: &str,
        ) -> Result<SessionSummary, ClientError> {
            self.write(|state| {
                state.rename_calls.push((id.to_owned(), title.to_owned()));
                state.rename_result.clone()
            })
        }

        async fn get_preferences(&self) -> Result<chiron_client::UserPreferences, ClientError> {
            Err(fake_unsupported())
        }

        async fn save_preferences(
            &self,
            _preferences: &chiron_client::UserPreferences,
        ) -> Result<chiron_client::UserPreferences, ClientError> {
            Err(fake_unsupported())
        }

        async fn list_messages(
            &self,
            session_id: &str,
        ) -> Result<MessageListResponse, ClientError> {
            self.write(|state| {
                state.messages_calls.push(session_id.to_owned());
                state.messages_result.clone()
            })
            .map(MessageListResponse::new)
        }

        async fn send_message(
            &self,
            session_id: &str,
            content: &str,
        ) -> Result<MessageSummary, ClientError> {
            self.write(|state| {
                state
                    .send_calls
                    .push((session_id.to_owned(), content.to_owned()));
                state.send_result.clone()
            })
        }

        async fn run_turn(&self, session_id: &str) -> Result<TurnResult, ClientError> {
            self.write(|state| {
                state.turn_calls.push(session_id.to_owned());
                state.turn_result.clone()
            })
        }

        async fn upload_attachment(
            &self,
            session_id: &str,
            request: &UploadAttachmentRequest,
        ) -> Result<Attachment, ClientError> {
            self.write(|state| {
                state
                    .upload_attachment_calls
                    .push((session_id.to_owned(), request.clone()));
                state.upload_attachment_result.clone()
            })
        }

        async fn get_attachment_content(
            &self,
            session_id: &str,
            attachment_id: &str,
        ) -> Result<Vec<u8>, ClientError> {
            self.write(|state| {
                state
                    .attachment_content_calls
                    .push((session_id.to_owned(), attachment_id.to_owned()));
                state.attachment_content_result.clone()
            })
        }

        async fn delete_attachment(
            &self,
            session_id: &str,
            attachment_id: &str,
        ) -> Result<(), ClientError> {
            self.write(|state| {
                state
                    .delete_attachment_calls
                    .push((session_id.to_owned(), attachment_id.to_owned()));
                Ok(())
            })
        }

        async fn send_message_with_attachments(
            &self,
            session_id: &str,
            content: &str,
            attachment_ids: &[String],
        ) -> Result<MessageSummary, ClientError> {
            self.write(|state| {
                state.send_with_attachments_calls.push((
                    session_id.to_owned(),
                    content.to_owned(),
                    attachment_ids.to_vec(),
                ));
                state.send_result.clone()
            })
        }

        async fn run_turn_with_attachments(
            &self,
            session_id: &str,
            attachment_ids: &[String],
        ) -> Result<TurnResult, ClientError> {
            self.write(|state| {
                state
                    .turn_with_attachments_calls
                    .push((session_id.to_owned(), attachment_ids.to_vec()));
                state.turn_result.clone()
            })
        }

        async fn cancel_turn(&self, session_id: &str) -> Result<(), ClientError> {
            self.write(|state| {
                state.cancel_calls.push(session_id.to_owned());
                state.cancel_result.clone()
            })
        }

        async fn respond_approval(
            &self,
            session_id: &str,
            tool_call_id: &str,
            decision: &str,
            arguments: Option<serde_json::Value>,
            reason: Option<&str>,
        ) -> Result<(), ClientError> {
            self.write(|state| {
                state.approval_calls.push((
                    session_id.to_owned(),
                    tool_call_id.to_owned(),
                    decision.to_owned(),
                    arguments,
                    reason.map(str::to_owned),
                ));
                state.approval_result.clone()
            })
        }

        async fn subscribe_events(&self) -> Result<EventStream, ClientError> {
            Err(fake_unsupported())
        }

        async fn subscribe_events_for_session(
            &self,
            session_id: &str,
        ) -> Result<EventStream, ClientError> {
            let items = self.write(|state| {
                state.subscribe_calls.push(session_id.to_owned());
                state.subscribe_result.clone()
            })?;
            let stream: EventStream = Box::pin(futures_util::stream::iter(items));
            Ok(stream)
        }

        fn is_authenticated(&self) -> bool {
            self.read(|state| state.authenticated)
        }
    }

    fn ready_state() -> ChatState {
        let mut state = ChatState::loading();
        state.apply_hydration(HydrationOutcome::Ready {
            user: owner(),
            sessions: vec![
                session("sess_1", "First chat", 1_700_000_000_000),
                session("sess_2", "Second chat", 1_700_000_200_000),
            ],
        });
        state
    }

    #[test]
    fn static_state_rejects_session_actions_until_ready() {
        let mut state = ChatState::new();
        assert_eq!(state.phase(), &ChatPhase::Static);
        assert!(state.user().is_none());
        assert!(state.sessions().is_empty());
        assert_eq!(state.selected_id(), None);
        assert_eq!(state.usage(), None);
        assert!(!state.is_creating());
        assert_eq!(state.action_error(), None);
        assert!(!state.begin_create());
        assert!(!state.select("sess_1"));
    }

    #[test]
    fn hydration_success_populates_user_sessions_and_selects_first() {
        let mut state = ChatState::loading();
        assert_eq!(state.phase(), &ChatPhase::Loading);

        let first = session("sess_1", "First chat", 1_700_000_000_000);
        let second = session("sess_2", "Second chat", 1_700_000_200_000);
        state.apply_hydration(HydrationOutcome::Ready {
            user: owner(),
            sessions: vec![first.clone(), second.clone()],
        });

        assert_eq!(state.phase(), &ChatPhase::Ready);
        assert_eq!(state.user(), Some(&owner()));
        assert_eq!(state.sessions(), &[first.clone(), second]);
        assert_eq!(state.selected_id(), Some("sess_1"));
        assert_eq!(state.selected_session(), Some(&first));
        assert_eq!(state.action_error(), None);
        assert!(!state.is_creating());
    }

    #[test]
    fn empty_hydration_is_ready_without_selection() {
        let mut state = ChatState::loading();
        state.apply_hydration(HydrationOutcome::Ready {
            user: owner(),
            sessions: Vec::new(),
        });

        assert_eq!(state.phase(), &ChatPhase::Ready);
        assert_eq!(state.user(), Some(&owner()));
        assert!(state.sessions().is_empty());
        assert_eq!(state.selected_id(), None);
        assert_eq!(state.selected_session(), None);
        // 空列表仍可直接新建会话。
        assert!(state.begin_create());
    }

    #[test]
    fn auth_failure_clears_data_and_hydration_can_be_retried() {
        let mut state = ChatState::loading();
        state.apply_hydration(HydrationOutcome::Failed {
            user: None,
            failure: ChatFailure::Unauthenticated,
        });

        assert_eq!(
            state.phase(),
            &ChatPhase::Failed(ChatFailure::Unauthenticated)
        );
        assert!(state.user().is_none());
        assert!(state.sessions().is_empty());
        assert_eq!(state.selected_id(), None);
        assert!(!state.begin_create());

        state.begin_hydration();
        assert_eq!(state.phase(), &ChatPhase::Loading);
        assert_eq!(state.action_error(), None);

        state.apply_hydration(HydrationOutcome::Ready {
            user: owner(),
            sessions: vec![session("sess_1", "First chat", 1_700_000_000_000)],
        });
        assert_eq!(state.phase(), &ChatPhase::Ready);
        assert_eq!(state.selected_id(), Some("sess_1"));
    }

    #[test]
    fn list_failure_keeps_the_resolved_user() {
        let mut state = ChatState::loading();
        state.apply_hydration(HydrationOutcome::Ready {
            user: owner(),
            sessions: vec![session("sess_1", "First chat", 1_700_000_000_000)],
        });
        state.apply_hydration(HydrationOutcome::Failed {
            user: Some(owner()),
            failure: ChatFailure::Other,
        });

        assert_eq!(state.phase(), &ChatPhase::Failed(ChatFailure::Other));
        assert_eq!(state.user(), Some(&owner()));
        assert!(state.sessions().is_empty());
        assert_eq!(state.selected_id(), None);
    }

    #[test]
    fn selecting_an_existing_session_updates_selection_and_unknown_ids_are_ignored() {
        let mut state = ready_state();
        assert_eq!(state.selected_id(), Some("sess_1"));

        assert!(state.select("sess_2"));
        assert_eq!(state.selected_id(), Some("sess_2"));
        assert_eq!(
            state.selected_session().map(|session| session.id.as_str()),
            Some("sess_2")
        );

        assert!(!state.select("missing"));
        assert_eq!(state.selected_id(), Some("sess_2"));
    }

    #[test]
    fn rehydration_keeps_selection_when_the_session_still_exists() {
        let mut state = ready_state();
        assert!(state.select("sess_2"));

        state.apply_hydration(HydrationOutcome::Ready {
            user: owner(),
            sessions: vec![
                session("sess_3", "Third chat", 1_700_000_300_000),
                session("sess_2", "Second chat", 1_700_000_200_000),
            ],
        });
        assert_eq!(state.selected_id(), Some("sess_2"));

        state.apply_hydration(HydrationOutcome::Ready {
            user: owner(),
            sessions: vec![session("sess_3", "Third chat", 1_700_000_300_000)],
        });
        assert_eq!(state.selected_id(), Some("sess_3"));
    }

    #[test]
    fn begin_create_only_runs_when_ready_and_not_already_creating() {
        let mut state = ChatState::new();
        assert!(!state.begin_create());

        let mut state = ready_state();
        assert!(state.begin_create());
        assert!(state.is_creating());
        assert!(!state.begin_create());
    }

    #[test]
    fn create_success_refreshes_list_and_selects_created_session() {
        let mut state = ready_state();
        assert!(state.begin_create());

        let created = session("sess_new", "New chat", 1_700_000_100_000);
        state.apply_create(CreateOutcome::Created {
            summary: created.clone(),
            refreshed: Ok(vec![
                created.clone(),
                session("sess_2", "Second chat", 1_700_000_200_000),
                session("sess_1", "First chat", 1_700_000_000_000),
            ]),
        });

        assert!(!state.is_creating());
        assert_eq!(state.phase(), &ChatPhase::Ready);
        assert_eq!(state.selected_id(), Some("sess_new"));
        assert_eq!(state.selected_session(), Some(&created));
        assert_eq!(state.sessions().len(), 3);
        assert_eq!(state.sessions()[0], created);
        assert_eq!(state.action_error(), None);
    }

    #[test]
    fn create_success_prepends_the_summary_when_the_refresh_omits_it() {
        let mut state = ready_state();
        assert!(state.begin_create());

        let created = session("sess_new", "New chat", 1_700_000_100_000);
        state.apply_create(CreateOutcome::Created {
            summary: created.clone(),
            refreshed: Ok(vec![session("sess_1", "First chat", 1_700_000_000_000)]),
        });

        assert_eq!(state.selected_id(), Some("sess_new"));
        assert_eq!(state.sessions()[0], created);
        assert_eq!(state.sessions().len(), 2);
        assert_eq!(state.action_error(), None);
    }

    #[test]
    fn refresh_failure_keeps_the_created_session_and_sets_a_load_error() {
        let mut state = ready_state();
        assert!(state.begin_create());

        let created = session("sess_new", "New chat", 1_700_000_100_000);
        state.apply_create(CreateOutcome::Created {
            summary: created.clone(),
            refreshed: Err(ChatFailure::Other),
        });

        assert!(!state.is_creating());
        assert_eq!(state.selected_id(), Some("sess_new"));
        assert_eq!(state.selected_session(), Some(&created));
        assert_eq!(state.sessions()[0], created);
        assert_eq!(
            state.action_error(),
            Some(ChatActionError::Refresh(ChatFailure::Other))
        );
        assert_eq!(
            state.action_error().map(ChatActionError::message),
            Some(Msg::ChatLoadFailed)
        );
    }

    #[test]
    fn create_failure_sets_the_create_error_and_keeps_the_selection() {
        let mut state = ready_state();
        assert!(state.begin_create());

        state.apply_create(CreateOutcome::Failed(ChatFailure::Unsupported));

        assert!(!state.is_creating());
        assert_eq!(state.selected_id(), Some("sess_1"));
        assert_eq!(
            state.action_error(),
            Some(ChatActionError::Create(ChatFailure::Unsupported))
        );
        assert_eq!(
            state.action_error().map(ChatActionError::message),
            Some(Msg::ChatUnavailable)
        );
    }

    #[test]
    fn failure_categories_map_to_localized_message_keys() {
        assert_eq!(
            ChatFailure::from_client_error(&ClientError::Unauthenticated("missing".to_owned())),
            ChatFailure::Unauthenticated
        );
        assert_eq!(
            ChatFailure::from_client_error(&ClientError::Unsupported("none".to_owned())),
            ChatFailure::Unsupported
        );
        assert_eq!(
            ChatFailure::from_client_error(&http_error()),
            ChatFailure::Other
        );
        assert_eq!(
            ChatFailure::from_client_error(&ClientError::InvalidResponse("bad".to_owned())),
            ChatFailure::Other
        );

        assert_eq!(
            ChatFailure::Unauthenticated.message(Msg::ChatLoadFailed),
            Msg::ChatAuthRequired
        );
        assert_eq!(
            ChatFailure::Unsupported.message(Msg::ChatCreateFailed),
            Msg::ChatUnavailable
        );
        assert_eq!(
            ChatFailure::Other.message(Msg::ChatLoadFailed),
            Msg::ChatLoadFailed
        );
        assert_eq!(
            ChatActionError::Create(ChatFailure::Unauthenticated).message(),
            Msg::ChatAuthRequired
        );
        assert_eq!(
            ChatActionError::Create(ChatFailure::Other).message(),
            Msg::ChatCreateFailed
        );
        assert_eq!(
            ChatActionError::Refresh(ChatFailure::Other).message(),
            Msg::ChatLoadFailed
        );
    }

    #[test]
    fn user_display_name_prefers_name_then_other_identifiers() {
        let with_id = AuthUser {
            id: "u1".to_owned(),
            ..AuthUser::default()
        };
        assert_eq!(user_display_name(&with_id), "u1");

        let with_email = AuthUser {
            email: "owner@local".to_owned(),
            ..with_id.clone()
        };
        assert_eq!(user_display_name(&with_email), "owner@local");

        let with_username = AuthUser {
            username: Some("owner".to_owned()),
            ..with_email.clone()
        };
        assert_eq!(user_display_name(&with_username), "owner");

        let with_nickname = AuthUser {
            nickname: Some("Boss".to_owned()),
            ..with_username.clone()
        };
        assert_eq!(user_display_name(&with_nickname), "Boss");

        let with_name = AuthUser {
            name: "  Owner  ".to_owned(),
            ..with_nickname
        };
        assert_eq!(user_display_name(&with_name), "Owner");
        assert_eq!(user_display_name(&AuthUser::default()), "");
    }

    #[test]
    fn session_time_formats_utc_and_rejects_missing_timestamps() {
        assert_eq!(format_session_time(0), None);
        assert_eq!(format_session_time(-1), None);
        assert_eq!(
            format_session_time(1_700_000_000_000).as_deref(),
            Some("2023-11-14 22:13 UTC")
        );
        assert_eq!(
            format_session_time(1_704_067_200_000).as_deref(),
            Some("2024-01-01 00:00 UTC")
        );
        assert_eq!(
            format_session_time(1_709_251_199_000).as_deref(),
            Some("2024-02-29 23:59 UTC")
        );
    }

    #[test]
    fn hydrate_future_bootstraps_signed_out_user_and_lists_sessions() {
        let fake = FakeClient::default();
        let outcome = block_on(hydrate(&fake));

        assert_eq!(
            outcome,
            HydrationOutcome::Ready {
                user: owner(),
                sessions: vec![session("sess_1", "First chat", 1_700_000_000_000)],
            }
        );
        fake.read(|state| {
            assert_eq!(state.bootstrap_calls, 1);
            assert_eq!(state.current_session_calls, 0);
            assert_eq!(state.list_calls, 1);
            assert!(state.authenticated);
        });
    }

    #[test]
    fn hydrate_future_reuses_the_current_session_when_authenticated() {
        let fake = FakeClient::new(|state| state.authenticated = true);
        let outcome = block_on(hydrate(&fake));

        assert!(matches!(outcome, HydrationOutcome::Ready { .. }));
        fake.read(|state| {
            assert_eq!(state.bootstrap_calls, 0);
            assert_eq!(state.current_session_calls, 1);
            assert_eq!(state.list_calls, 1);
        });
    }

    #[test]
    fn hydrate_future_maps_an_auth_failure_without_listing_sessions() {
        let fake = FakeClient::new(|state| {
            state.bootstrap_result = Err(ClientError::Unauthenticated("missing".to_owned()));
        });
        let outcome = block_on(hydrate(&fake));

        assert_eq!(
            outcome,
            HydrationOutcome::Failed {
                user: None,
                failure: ChatFailure::Unauthenticated,
            }
        );
        fake.read(|state| assert_eq!(state.list_calls, 0));
    }

    #[test]
    fn hydrate_future_maps_a_list_failure_but_keeps_the_user() {
        let fake = FakeClient::new(|state| state.sessions_result = Err(http_error()));
        let outcome = block_on(hydrate(&fake));

        assert_eq!(
            outcome,
            HydrationOutcome::Failed {
                user: Some(owner()),
                failure: ChatFailure::Other,
            }
        );
        fake.read(|state| {
            assert_eq!(state.bootstrap_calls, 1);
            assert_eq!(state.list_calls, 1);
        });
    }

    #[test]
    fn create_future_creates_with_an_empty_title_and_refreshes_the_list() {
        let fake = FakeClient::new(|state| {
            state.sessions_result = Ok(vec![
                session("sess_new", "New chat", 1_700_000_100_000),
                session("sess_1", "First chat", 1_700_000_000_000),
            ]);
        });
        let outcome = block_on(create_session(&fake));

        assert_eq!(
            outcome,
            CreateOutcome::Created {
                summary: session("sess_new", "New chat", 1_700_000_100_000),
                refreshed: Ok(vec![
                    session("sess_new", "New chat", 1_700_000_100_000),
                    session("sess_1", "First chat", 1_700_000_000_000),
                ]),
            }
        );
        fake.read(|state| {
            assert_eq!(state.create_calls, 1);
            assert_eq!(state.list_calls, 1);
        });
    }

    #[test]
    fn create_future_keeps_the_created_summary_when_refreshing_fails() {
        let fake = FakeClient::new(|state| state.sessions_result = Err(http_error()));
        let outcome = block_on(create_session(&fake));

        assert_eq!(
            outcome,
            CreateOutcome::Created {
                summary: session("sess_new", "New chat", 1_700_000_100_000),
                refreshed: Err(ChatFailure::Other),
            }
        );
        fake.read(|state| {
            assert_eq!(state.create_calls, 1);
            assert_eq!(state.list_calls, 1);
        });
    }

    #[test]
    fn create_future_maps_a_create_failure_without_refreshing() {
        let fake = FakeClient::new(|state| {
            state.create_result = Err(ClientError::Unsupported("none".to_owned()));
        });
        let outcome = block_on(create_session(&fake));

        assert_eq!(outcome, CreateOutcome::Failed(ChatFailure::Unsupported));
        fake.read(|state| {
            assert_eq!(state.create_calls, 1);
            assert_eq!(state.list_calls, 0);
        });
    }

    #[test]
    fn failed_hydration_can_be_retried_through_the_fake_client() {
        let fake = FakeClient::new(|state| {
            state.bootstrap_result = Err(ClientError::Unauthenticated("missing".to_owned()));
        });
        let mut state = ChatState::loading();
        state.apply_hydration(block_on(hydrate(&fake)));
        assert_eq!(
            state.phase(),
            &ChatPhase::Failed(ChatFailure::Unauthenticated)
        );
        assert!(state.sessions().is_empty());

        fake.write(|state| state.bootstrap_result = Ok(owner()));
        state.begin_hydration();
        state.apply_hydration(block_on(hydrate(&fake)));

        assert_eq!(state.phase(), &ChatPhase::Ready);
        assert_eq!(state.user(), Some(&owner()));
        assert_eq!(state.selected_id(), Some("sess_1"));
        fake.read(|state| {
            assert_eq!(state.bootstrap_calls, 2);
            // 第一次 hydration 在用户阶段就失败，没有请求会话列表。
            assert_eq!(state.list_calls, 1);
        });
    }

    #[test]
    fn fake_client_futures_drive_chat_state_through_create() {
        let fake = FakeClient::default();
        let mut state = ChatState::loading();
        state.apply_hydration(block_on(hydrate(&fake)));
        assert_eq!(state.phase(), &ChatPhase::Ready);
        assert_eq!(state.selected_id(), Some("sess_1"));

        fake.write(|state| {
            state.sessions_result = Ok(vec![
                session("sess_new", "New chat", 1_700_000_100_000),
                session("sess_1", "First chat", 1_700_000_000_000),
            ]);
        });
        assert!(state.begin_create());
        assert!(state.is_creating());
        state.apply_create(block_on(create_session(&fake)));

        assert!(!state.is_creating());
        assert_eq!(state.selected_id(), Some("sess_new"));
        assert_eq!(state.sessions().len(), 2);
        assert_eq!(state.action_error(), None);
    }

    #[test]
    fn with_client_constructs_a_loading_shell_while_new_stays_static() {
        use crate::i18n::Lang;
        use crate::shell::AppShell;
        use crate::theme::ThemeName;

        let static_shell = AppShell::new(ThemeName::ChironLight, Lang::EnUs);
        assert_eq!(static_shell.chat_state().phase(), &ChatPhase::Static);
        assert!(static_shell.chat_state().sessions().is_empty());
        assert!(static_shell.chat_state().user().is_none());
        assert_eq!(static_shell.chat_state().usage(), None);

        let shell = AppShell::with_client(
            ThemeName::ChironDark,
            Lang::Ar,
            Arc::new(FakeClient::default()),
        );
        assert_eq!(shell.chat_state().phase(), &ChatPhase::Loading);
        assert!(shell.chat_state().sessions().is_empty());
        assert!(!shell.chat_state().is_creating());
        assert_eq!(shell.chat_state().message_phase(), &MessagePhase::Idle);
        assert!(shell.chat_state().messages().is_empty());
        assert!(!shell.chat_state().is_sending());
        assert_eq!(shell.chat_state().usage(), None);
    }

    fn loaded_state() -> ChatState {
        let mut state = ready_state();
        let request = state.begin_message_load().expect("默认选中会话");
        assert!(state.apply_message_load(
            &request,
            Ok(vec![
                message("msg_1", "sess_1", 1, "user", "Hello", 1_700_000_000_000),
                message(
                    "msg_2",
                    "sess_1",
                    2,
                    "assistant",
                    "Hi there",
                    1_700_000_010_000,
                ),
            ]),
        ));
        state
    }

    #[test]
    fn message_load_success_and_empty_transitions() {
        let mut state = ready_state();
        assert_eq!(state.message_phase(), &MessagePhase::Loading);

        let request = state.begin_message_load().expect("加载令牌");
        assert_eq!(request.session_id(), "sess_1");
        let first = message("msg_1", "sess_1", 1, "user", "Hello", 1_700_000_000_000);
        let second = message(
            "msg_2",
            "sess_1",
            2,
            "assistant",
            "Hi there",
            1_700_000_010_000,
        );
        assert!(state.apply_message_load(&request, Ok(vec![first.clone(), second.clone()])));
        assert_eq!(state.message_phase(), &MessagePhase::Ready);
        assert_eq!(state.messages(), &[first, second]);

        let request = state.begin_message_load().expect("重新加载令牌");
        assert_eq!(state.message_phase(), &MessagePhase::Loading);
        assert!(state.messages().is_empty());
        assert!(state.apply_message_load(&request, Ok(Vec::new())));
        assert_eq!(state.message_phase(), &MessagePhase::Ready);
        assert!(state.messages().is_empty());
    }

    #[test]
    fn message_load_failure_can_be_retried_and_stale_tokens_are_ignored() {
        let mut state = ready_state();
        let request = state.begin_message_load().expect("加载令牌");
        assert!(state.apply_message_load(&request, Err(ChatFailure::Other)));
        assert_eq!(
            state.message_phase(),
            &MessagePhase::Failed(ChatFailure::Other)
        );
        assert!(state.messages().is_empty());

        // 失败后旧令牌不能把结果写回；重试必须重新取令牌。
        assert!(!state.apply_message_load(
            &request,
            Ok(vec![message(
                "msg_1",
                "sess_1",
                1,
                "user",
                "late",
                1_700_000_000_000,
            )])
        ));
        assert_eq!(
            state.message_phase(),
            &MessagePhase::Failed(ChatFailure::Other)
        );

        let retry = state.begin_message_load().expect("重试令牌");
        let loaded = vec![message(
            "msg_1",
            "sess_1",
            1,
            "user",
            "Hello",
            1_700_000_000_000,
        )];
        assert!(state.apply_message_load(&retry, Ok(loaded.clone())));
        assert_eq!(state.message_phase(), &MessagePhase::Ready);
        assert_eq!(state.messages(), loaded.as_slice());
    }

    #[test]
    fn switching_sessions_drops_stale_message_responses() {
        let mut state = ready_state();
        let old = state.begin_message_load().expect("旧会话加载令牌");

        assert!(state.select("sess_2"));
        assert_eq!(state.selected_id(), Some("sess_2"));
        assert_eq!(state.message_phase(), &MessagePhase::Loading);
        assert!(state.messages().is_empty());

        let new = state.begin_message_load().expect("新会话加载令牌");
        assert_eq!(new.session_id(), "sess_2");
        assert!(!state.apply_message_load(
            &old,
            Ok(vec![message(
                "old",
                "sess_1",
                1,
                "user",
                "old",
                1_700_000_000_000,
            )])
        ));
        assert!(state.messages().is_empty());
        assert_eq!(state.message_phase(), &MessagePhase::Loading);

        let fresh = vec![message(
            "new",
            "sess_2",
            1,
            "user",
            "new",
            1_700_000_200_000,
        )];
        assert!(state.apply_message_load(&new, Ok(fresh.clone())));
        assert_eq!(state.messages(), fresh.as_slice());

        // 新结果落地后才到达的更旧响应同样不能覆盖当前转录。
        assert!(!state.apply_message_load(
            &old,
            Ok(vec![message(
                "old",
                "sess_1",
                1,
                "user",
                "old",
                1_700_000_000_000,
            )])
        ));
        assert_eq!(state.messages(), fresh.as_slice());

        // 再次点击当前会话不会清空转录或触发重新加载语义。
        assert!(state.select("sess_2"));
        assert_eq!(state.messages(), fresh.as_slice());
        assert_eq!(state.message_phase(), &MessagePhase::Ready);
    }

    #[test]
    fn default_selection_after_hydration_loads_messages_through_fake() {
        let fake = FakeClient::default();
        let mut state = ChatState::loading();
        state.apply_hydration(block_on(hydrate(&fake)));

        assert_eq!(state.phase(), &ChatPhase::Ready);
        assert_eq!(state.selected_id(), Some("sess_1"));
        assert_eq!(state.message_phase(), &MessagePhase::Loading);
        assert!(state.messages().is_empty());

        let request = state.begin_message_load().expect("默认选中会话应加载消息");
        assert_eq!(request.session_id(), "sess_1");
        assert!(state.apply_message_load(&request, block_on(load_messages(&fake, "sess_1"))));
        assert_eq!(state.message_phase(), &MessagePhase::Ready);
        assert_eq!(state.messages().len(), 2);
        assert_eq!(state.messages()[0].content, "Hello");
        assert_eq!(state.messages()[1].role, "assistant");
        fake.read(|state| {
            assert_eq!(state.messages_calls, vec!["sess_1".to_owned()]);
        });
    }

    #[test]
    fn hydration_without_sessions_stays_idle_and_never_requests_messages() {
        let fake = FakeClient::new(|state| state.sessions_result = Ok(Vec::new()));
        let mut state = ChatState::loading();
        state.apply_hydration(block_on(hydrate(&fake)));

        assert_eq!(state.phase(), &ChatPhase::Ready);
        assert_eq!(state.selected_id(), None);
        assert_eq!(state.message_phase(), &MessagePhase::Idle);
        assert!(state.begin_message_load().is_none());
        assert!(state.messages().is_empty());
        fake.read(|state| assert!(state.messages_calls.is_empty()));
    }

    #[test]
    fn new_session_clears_messages_and_loads_its_transcript() {
        let fake = FakeClient::new(|state| state.messages_result = Ok(Vec::new()));
        let mut state = ready_state();
        let old = state.begin_message_load().expect("旧会话加载令牌");
        assert!(state.apply_message_load(
            &old,
            Ok(vec![message(
                "old",
                "sess_1",
                1,
                "user",
                "old",
                1_700_000_000_000,
            )])
        ));
        assert_eq!(state.messages().len(), 1);

        assert!(state.begin_create());
        state.apply_create(block_on(create_session(&fake)));
        assert_eq!(state.selected_id(), Some("sess_new"));
        assert!(state.messages().is_empty());
        assert_eq!(state.message_phase(), &MessagePhase::Loading);
        assert!(!state.apply_message_load(
            &old,
            Ok(vec![message(
                "old",
                "sess_1",
                1,
                "user",
                "old",
                1_700_000_000_000,
            )])
        ));

        let request = state.begin_message_load().expect("新会话加载令牌");
        assert_eq!(request.session_id(), "sess_new");
        let fresh = block_on(load_messages(&fake, "sess_new"));
        assert!(matches!(&fresh, Ok(messages) if messages.is_empty()));
        assert!(state.apply_message_load(&request, fresh));
        assert_eq!(state.message_phase(), &MessagePhase::Ready);
        assert!(state.messages().is_empty());
        fake.read(|state| {
            assert_eq!(state.messages_calls, vec!["sess_new".to_owned()]);
        });
    }

    #[test]
    fn send_success_appends_dedupes_and_clears_the_draft() {
        let mut state = loaded_state();
        assert_eq!(state.messages().len(), 2);
        assert!(!state.can_send());
        state.set_draft("   ");
        assert!(!state.can_send());
        assert!(state.begin_send().is_none());

        state.set_draft("  Follow-up  ");
        assert!(state.can_send());
        let request = state.begin_send().expect("发送令牌");
        assert_eq!(request.session_id(), "sess_1");
        assert_eq!(request.content(), "Follow-up");
        assert!(state.is_sending());
        assert!(!state.can_send());
        assert!(state.begin_send().is_none(), "发送期间不得重复发送");

        let created = message("msg_3", "sess_1", 3, "user", "Follow-up", 1_700_000_100_000);
        assert!(state.apply_send(&request, Ok(created.clone())));
        assert!(!state.is_sending());
        assert_eq!(state.send_error(), None);
        assert_eq!(state.draft(), "");
        assert_eq!(state.messages().len(), 3);
        assert_eq!(state.messages()[2], created);
        // 只展示服务端返回的用户消息，没有伪造新的助手回复。
        assert_eq!(
            state
                .messages()
                .iter()
                .filter(|message| message.role == "assistant")
                .count(),
            1
        );
        assert!(
            state
                .messages()
                .iter()
                .all(|message| message.id != "msg_new")
        );

        // 相同 id 的发送结果再次落地时应替换而不是重复追加。
        state.set_draft("Follow-up");
        let duplicate = state.begin_send().expect("再次发送令牌");
        assert!(state.apply_send(&duplicate, Ok(created.clone())));
        assert_eq!(state.messages().len(), 3);
        assert_eq!(state.messages()[2], created);
        assert_eq!(state.draft(), "");
    }

    #[test]
    fn send_failure_keeps_the_draft_and_can_be_retried() {
        let mut state = loaded_state();
        state.set_draft("Follow-up");
        let request = state.begin_send().expect("发送令牌");
        assert!(state.apply_send(&request, Err(ChatFailure::Other)));

        assert!(!state.is_sending());
        assert_eq!(state.draft(), "Follow-up");
        assert_eq!(state.send_error(), Some(ChatFailure::Other));
        assert_eq!(state.messages().len(), 2, "失败的发送不得追加消息");
        assert_eq!(
            state
                .send_error()
                .map(|failure| failure.message(Msg::ChatSendFailed)),
            Some(Msg::ChatSendFailed)
        );

        let retry = state.begin_send().expect("重试令牌");
        assert_eq!(retry.content(), "Follow-up");
        assert_eq!(state.send_error(), None);
        let created = message("msg_3", "sess_1", 3, "user", "Follow-up", 1_700_000_100_000);
        assert!(state.apply_send(&retry, Ok(created.clone())));
        assert_eq!(state.draft(), "");
        assert_eq!(state.send_error(), None);
        assert_eq!(state.messages().len(), 3);
        assert_eq!(state.messages()[2], created);
    }

    #[test]
    fn switching_sessions_drops_stale_send_results() {
        let mut state = loaded_state();
        state.set_draft("Follow-up");
        let request = state.begin_send().expect("发送令牌");

        assert!(state.select("sess_2"));
        assert!(!state.is_sending());
        assert!(state.messages().is_empty());
        assert!(!state.apply_send(
            &request,
            Ok(message(
                "msg_3",
                "sess_1",
                3,
                "user",
                "Follow-up",
                1_700_000_100_000,
            ))
        ));
        assert!(state.messages().is_empty());
        assert_eq!(state.draft(), "Follow-up");
    }

    #[test]
    fn chat_failures_localize_401_unsupported_and_generic_errors() {
        use crate::i18n::{Lang, tr};

        let unauthorized =
            ChatFailure::from_client_error(&ClientError::Unauthenticated("expired".to_owned()));
        assert_eq!(
            unauthorized.message(Msg::ChatMessagesLoadFailed),
            Msg::ChatAuthRequired
        );
        assert_eq!(
            unauthorized.message(Msg::ChatSendFailed),
            Msg::ChatAuthRequired
        );
        assert!(tr(Lang::ZhCn, Msg::ChatAuthRequired).contains("登录"));
        assert!(tr(Lang::EnUs, Msg::ChatAuthRequired).contains("sign in"));
        assert!(tr(Lang::Ar, Msg::ChatAuthRequired).contains("تسجيل الدخول"));

        let unsupported =
            ChatFailure::from_client_error(&ClientError::Unsupported("none".to_owned()));
        assert_eq!(
            unsupported.message(Msg::ChatMessagesLoadFailed),
            Msg::ChatUnavailable
        );
        assert_eq!(
            unsupported.message(Msg::ChatSendFailed),
            Msg::ChatUnavailable
        );
        assert_eq!(
            ChatFailure::Other.message(Msg::ChatMessagesLoadFailed),
            Msg::ChatMessagesLoadFailed
        );
        assert_eq!(
            ChatFailure::Other.message(Msg::ChatSendFailed),
            Msg::ChatSendFailed
        );
        for lang in Lang::ALL {
            assert!(!tr(*lang, Msg::ChatMessagesLoadFailed).is_empty());
            assert!(!tr(*lang, Msg::ChatSendFailed).is_empty());
        }

        let fake = FakeClient::new(|state| {
            state.messages_result = Err(ClientError::Unauthenticated("expired".to_owned()));
        });
        assert_eq!(
            block_on(load_messages(&fake, "sess_1")),
            Err(ChatFailure::Unauthenticated)
        );
        let fake = FakeClient::new(|state| {
            state.send_result = Err(ClientError::Unsupported("none".to_owned()));
        });
        assert_eq!(
            block_on(send_message(&fake, "sess_1", "hi")),
            Err(ChatFailure::Unsupported)
        );
    }

    #[test]
    fn send_future_only_calls_send_message_and_maps_success() {
        let fake = FakeClient::default();
        let sent = block_on(send_message(&fake, "sess_1", "Follow-up"));
        assert_eq!(
            sent,
            Ok(message(
                "msg_new",
                "sess_1",
                3,
                "user",
                "Follow-up",
                1_700_000_100_000,
            ))
        );
        fake.read(|state| {
            assert_eq!(
                state.send_calls,
                vec![("sess_1".to_owned(), "Follow-up".to_owned())]
            );
            assert!(state.messages_calls.is_empty());
            assert_eq!(state.list_calls, 0);
            assert_eq!(state.create_calls, 0);
        });
    }

    #[test]
    fn role_labels_cover_known_roles_case_insensitively_and_leave_unknowns_unmapped() {
        assert_eq!(message_role_label("user"), Some(Msg::ChatRoleUser));
        assert_eq!(
            message_role_label(" Assistant "),
            Some(Msg::ChatRoleAssistant)
        );
        assert_eq!(message_role_label("TOOL"), Some(Msg::ChatRoleTool));
        assert_eq!(message_role_label("system"), Some(Msg::ChatRoleSystem));
        assert_eq!(message_role_label("moderator"), None);
        assert_eq!(message_role_label(""), None);
    }

    #[test]
    fn static_chat_never_loads_or_sends_messages() {
        let mut state = ChatState::new();
        assert_eq!(state.message_phase(), &MessagePhase::Idle);
        assert!(state.messages().is_empty());
        assert!(!state.is_sending());
        assert_eq!(state.send_error(), None);
        assert!(state.begin_message_load().is_none());
        state.set_draft("hello");
        assert!(!state.can_send());
        assert!(state.begin_send().is_none());
        assert_eq!(state.draft(), "hello");
        assert!(state.messages().is_empty());
    }

    #[test]
    fn send_success_then_turn_success_appends_orders_dedupes_and_clears_the_draft() {
        let fake = FakeClient::new(|state| {
            state.turn_result = Ok(TurnResult {
                turn_id: "turn_1".to_owned(),
                status: "completed".to_owned(),
                messages: vec![
                    message(
                        "msg_5",
                        "sess_1",
                        5,
                        "tool",
                        "tool output",
                        1_700_000_300_000,
                    ),
                    message(
                        "msg_4",
                        "sess_1",
                        4,
                        "assistant",
                        "Auto reply",
                        1_700_000_200_000,
                    ),
                    message(
                        "msg_2",
                        "sess_1",
                        2,
                        "assistant",
                        "Hi there (refreshed)",
                        1_700_000_010_000,
                    ),
                    message(
                        "msg_other",
                        "sess_2",
                        6,
                        "assistant",
                        "wrong session",
                        1_700_000_400_000,
                    ),
                ],
                input_tokens: 12,
                output_tokens: 34,
                error: None,
            });
        });
        let mut state = loaded_state();
        state.set_draft("  Follow-up  ");
        let send = state.begin_send().expect("发送令牌");
        assert!(state.apply_send(&send, block_on(send_message(&fake, "sess_1", "Follow-up")),));
        assert_eq!(state.draft(), "", "发送成功清空草稿");
        assert_eq!(state.send_error(), None);
        assert_eq!(state.reply_error(), None);
        assert!(!state.is_generating());

        let turn = state.begin_turn().expect("自动回复令牌");
        assert_eq!(turn.session_id(), "sess_1");
        assert!(state.is_generating());
        assert!(!state.is_sending());
        assert!(!state.can_send());
        state.set_draft("next question");
        assert!(!state.can_send(), "生成期间不得再次发送");
        assert!(state.begin_send().is_none(), "生成期间不得重复发送");
        assert!(state.begin_turn().is_none(), "生成期间不得重复触发");
        assert!(
            state.begin_reply_retry().is_none(),
            "没有回复错误时不能重试"
        );

        let outcome = block_on(run_turn(&fake, "sess_1"));
        assert!(state.apply_turn(&turn, outcome));
        assert!(!state.is_generating());
        assert_eq!(state.reply_error(), None);
        assert_eq!(state.send_error(), None);
        assert_eq!(state.draft(), "next question", "回复结果不改动已输入的草稿");

        let ids: Vec<&str> = state
            .messages()
            .iter()
            .map(|message| message.id.as_str())
            .collect();
        assert_eq!(ids, vec!["msg_1", "msg_2", "msg_new", "msg_4", "msg_5"]);
        assert_eq!(state.messages()[1].content, "Hi there (refreshed)");
        assert_eq!(state.messages()[2].role, "user");
        assert_eq!(state.messages()[3].role, "assistant");
        assert_eq!(state.messages()[3].content, "Auto reply");
        assert_eq!(state.messages()[4].role, "tool");
        assert_eq!(
            state
                .messages()
                .iter()
                .filter(|message| message.id == "msg_2")
                .count(),
            1,
            "相同 id 的消息必须替换而不是重复追加"
        );
        assert!(
            state
                .messages()
                .iter()
                .all(|message| message.session_id == "sess_1"),
            "其他会话的消息不得进入当前转录"
        );
        assert!(state.can_send(), "回复完成后可以发送下一条");

        // 同一个回合令牌不能重复落地。
        assert!(!state.apply_turn(
            &turn,
            Ok(turn_result(
                "completed",
                vec![message(
                    "msg_6",
                    "sess_1",
                    6,
                    "assistant",
                    "again",
                    1_700_000_500_000,
                )],
                None
            )),
        ));
        assert_eq!(state.messages().len(), 5);

        fake.read(|state| {
            assert_eq!(
                state.send_calls,
                vec![("sess_1".to_owned(), "Follow-up".to_owned())]
            );
            assert_eq!(state.turn_calls, vec!["sess_1".to_owned()]);
            assert!(state.messages_calls.is_empty(), "合并回合消息无需重拉列表");
        });
    }

    #[test]
    fn failed_completed_with_error_and_cancelled_turns_keep_the_user_message() {
        use crate::i18n::{Lang, tr};

        for (status, error, expected, key) in [
            ("failed", None, ReplyFailure::Failed, Msg::ChatReplyFailed),
            (
                "failed",
                Some("provider down"),
                ReplyFailure::Failed,
                Msg::ChatReplyFailed,
            ),
            (
                "completed",
                Some("partial failure"),
                ReplyFailure::Failed,
                Msg::ChatReplyFailed,
            ),
            (
                "cancelled",
                None,
                ReplyFailure::Cancelled,
                Msg::ChatReplyCancelled,
            ),
        ] {
            let mut state = loaded_state();
            state.set_draft("Follow-up");
            let send = state.begin_send().expect("发送令牌");
            assert!(state.apply_send(
                &send,
                Ok(message(
                    "msg_new",
                    "sess_1",
                    3,
                    "user",
                    "Follow-up",
                    1_700_000_100_000,
                )),
            ));
            let turn = state.begin_turn().expect("自动回复令牌");
            assert!(state.apply_turn(&turn, Ok(turn_result(status, Vec::new(), error))));
            assert!(!state.is_generating(), "{status}/{error:?}");
            assert_eq!(state.reply_error(), Some(expected), "{status}/{error:?}");
            assert_eq!(state.reply_error().map(ReplyFailure::message), Some(key));
            for lang in Lang::ALL {
                assert!(!tr(*lang, key).is_empty());
            }
            assert_eq!(state.draft(), "", "发送成功后草稿保持清空");
            assert_eq!(state.messages().len(), 3, "保留已发送的 user 消息");
            assert_eq!(state.messages()[2].id, "msg_new");
            assert_eq!(state.messages()[2].role, "user");
            assert_eq!(state.send_error(), None);
            assert_eq!(state.message_phase(), &MessagePhase::Ready);

            // 失败后仍可输入并发送新消息；新发送会清除旧的回复错误。
            state.set_draft("Another");
            assert!(state.can_send());
            let resend = state.begin_send().expect("失败后仍可发送新消息");
            assert_eq!(state.reply_error(), None);
            assert!(state.apply_send(
                &resend,
                Ok(message(
                    "msg_more",
                    "sess_1",
                    4,
                    "user",
                    "Another",
                    1_700_000_200_000,
                )),
            ));
            assert!(state.begin_turn().is_some());
        }
    }

    #[test]
    fn reply_retry_only_repeats_run_turn_and_clears_the_error_on_success() {
        let fake = FakeClient::new(|state| {
            state.turn_result = Err(http_status(503));
        });
        let mut state = loaded_state();
        state.set_draft("Follow-up");
        let send = state.begin_send().expect("发送令牌");
        assert!(state.apply_send(&send, block_on(send_message(&fake, "sess_1", "Follow-up")),));
        let turn = state.begin_turn().expect("自动回复令牌");
        let outcome = block_on(run_turn(&fake, "sess_1"));
        assert_eq!(outcome, Err(ReplyFailure::Failed));
        assert!(state.apply_turn(&turn, outcome));
        assert_eq!(state.reply_error(), Some(ReplyFailure::Failed));
        assert_eq!(
            state.reply_error().map(ReplyFailure::message),
            Some(Msg::ChatReplyFailed)
        );
        assert_eq!(state.messages().len(), 3, "保持发送成功的 user 消息");
        assert_eq!(state.messages()[2].id, "msg_new");
        assert_eq!(state.draft(), "");

        fake.write(|state| {
            state.turn_result = Ok(TurnResult {
                turn_id: "turn_2".to_owned(),
                status: "completed".to_owned(),
                messages: vec![message(
                    "msg_4",
                    "sess_1",
                    4,
                    "assistant",
                    "Recovered",
                    1_700_000_200_000,
                )],
                input_tokens: 5,
                output_tokens: 6,
                error: None,
            });
        });
        let retry = state.begin_reply_retry().expect("重试回复令牌");
        assert_eq!(retry.session_id(), "sess_1");
        assert!(state.is_generating());
        assert_eq!(state.reply_error(), None);
        assert!(state.begin_send().is_none(), "重试期间不得发送新消息");
        assert!(state.begin_turn().is_none(), "重试期间不得重复触发");
        assert!(state.begin_reply_retry().is_none(), "重试期间不得重复重试");

        let outcome = block_on(run_turn(&fake, "sess_1"));
        assert!(state.apply_turn(&retry, outcome));
        assert!(!state.is_generating());
        assert_eq!(state.reply_error(), None);
        assert_eq!(state.messages().len(), 4);
        assert_eq!(state.messages()[3].id, "msg_4");
        assert_eq!(state.messages()[3].role, "assistant");
        assert_eq!(state.messages()[3].content, "Recovered");
        fake.read(|state| {
            assert_eq!(state.send_calls.len(), 1, "重试回复不得重复发送 user 消息");
            assert_eq!(
                state.turn_calls,
                vec!["sess_1".to_owned(), "sess_1".to_owned()]
            );
            assert!(state.messages_calls.is_empty());
        });

        // 重试成功后没有回复错误，不能再次重试。
        assert!(state.begin_reply_retry().is_none());
    }

    #[test]
    fn run_turn_future_maps_401_unsupported_and_other_errors() {
        use crate::i18n::{Lang, tr};

        let cases: [(ClientError, ReplyFailure, Msg); 4] = [
            (
                ClientError::Unauthenticated("expired".to_owned()),
                ReplyFailure::Unauthenticated,
                Msg::ChatAuthRequired,
            ),
            (
                ClientError::Unsupported("none".to_owned()),
                ReplyFailure::Unsupported,
                Msg::ChatUnavailable,
            ),
            (http_status(503), ReplyFailure::Failed, Msg::ChatReplyFailed),
            (
                ClientError::InvalidResponse("bad".to_owned()),
                ReplyFailure::Failed,
                Msg::ChatReplyFailed,
            ),
        ];
        for (error, expected, key) in cases {
            assert_eq!(ReplyFailure::from_client_error(&error), expected);
            assert_eq!(expected.message(), key);
            for lang in Lang::ALL {
                assert!(!tr(*lang, key).is_empty());
            }
            let fake = FakeClient::new(|state| state.turn_result = Err(error));
            assert_eq!(block_on(run_turn(&fake, "sess_1")), Err(expected));
            fake.read(|state| {
                assert_eq!(state.turn_calls, vec!["sess_1".to_owned()]);
                assert!(state.send_calls.is_empty());
            });
        }

        assert_eq!(
            ReplyFailure::from_turn(&turn_result("completed", Vec::new(), None)),
            None
        );
        assert_eq!(
            ReplyFailure::from_turn(&turn_result("completed", Vec::new(), Some("error"))),
            Some(ReplyFailure::Failed)
        );
        assert_eq!(
            ReplyFailure::from_turn(&turn_result("failed", Vec::new(), None)),
            Some(ReplyFailure::Failed)
        );
        assert_eq!(
            ReplyFailure::from_turn(&turn_result("cancelled", Vec::new(), None)),
            Some(ReplyFailure::Cancelled)
        );
    }

    #[test]
    fn reply_client_failures_keep_the_transcript_and_localized_error() {
        for (error, expected, key) in [
            (
                ClientError::Unauthenticated("expired".to_owned()),
                ReplyFailure::Unauthenticated,
                Msg::ChatAuthRequired,
            ),
            (
                ClientError::Unsupported("none".to_owned()),
                ReplyFailure::Unsupported,
                Msg::ChatUnavailable,
            ),
            (http_status(503), ReplyFailure::Failed, Msg::ChatReplyFailed),
            (
                ClientError::HttpStatus {
                    status: 500,
                    code: None,
                    message: None,
                },
                ReplyFailure::Failed,
                Msg::ChatReplyFailed,
            ),
        ] {
            let mut state = loaded_state();
            state.set_draft("Follow-up");
            let send = state.begin_send().expect("发送令牌");
            assert!(state.apply_send(
                &send,
                Ok(message(
                    "msg_new",
                    "sess_1",
                    3,
                    "user",
                    "Follow-up",
                    1_700_000_100_000,
                )),
            ));
            let turn = state.begin_turn().expect("自动回复令牌");
            assert!(state.apply_turn(&turn, Err(ReplyFailure::from_client_error(&error))));
            assert_eq!(state.reply_error(), Some(expected));
            assert_eq!(state.reply_error().map(ReplyFailure::message), Some(key));
            assert_eq!(state.messages().len(), 3);
            assert_eq!(state.messages()[2].id, "msg_new");
            assert_eq!(state.draft(), "");
            assert!(!state.is_generating());
            assert!(state.begin_reply_retry().is_some(), "失败后提供重试回复");
        }
    }

    #[test]
    fn switching_sessions_and_new_or_reloaded_transcripts_discard_stale_turns() {
        let mut state = loaded_state();
        state.set_draft("Follow-up");
        let send = state.begin_send().expect("发送令牌");
        assert!(state.apply_send(
            &send,
            Ok(message(
                "msg_new",
                "sess_1",
                3,
                "user",
                "Follow-up",
                1_700_000_100_000,
            )),
        ));
        let stale = state.begin_turn().expect("自动回复令牌");
        assert!(state.is_generating());

        assert!(state.select("sess_2"));
        assert!(!state.is_generating());
        assert_eq!(state.reply_error(), None);
        assert!(state.messages().is_empty());
        assert!(!state.apply_turn(
            &stale,
            Ok(turn_result(
                "completed",
                vec![message(
                    "late",
                    "sess_1",
                    4,
                    "assistant",
                    "late",
                    1_700_000_200_000,
                )],
                None
            )),
        ));
        assert!(state.messages().is_empty(), "过期回复不能写入新选中的会话");
        assert_eq!(state.reply_error(), None);

        // 同一会话内重新加载消息会推进代数，旧回合结果同样丢弃。
        let load = state.begin_message_load().expect("加载 sess_2");
        assert!(state.apply_message_load(
            &load,
            Ok(vec![message(
                "n1",
                "sess_2",
                1,
                "user",
                "hello",
                1_700_000_300_000,
            )]),
        ));
        state.set_draft("Next");
        let send = state.begin_send().expect("发送令牌");
        assert!(state.apply_send(
            &send,
            Ok(message(
                "n2",
                "sess_2",
                2,
                "user",
                "Next",
                1_700_000_400_000,
            )),
        ));
        let stale = state.begin_turn().expect("自动回复令牌");
        let reload = state.begin_message_load().expect("重新加载");
        assert!(!state.is_generating());
        assert!(!state.apply_turn(
            &stale,
            Ok(turn_result(
                "completed",
                vec![message(
                    "late2",
                    "sess_2",
                    3,
                    "assistant",
                    "late",
                    1_700_000_500_000,
                )],
                None
            )),
        ));
        assert!(state.messages().is_empty());
        let fresh = vec![
            message("n1", "sess_2", 1, "user", "hello", 1_700_000_300_000),
            message("n2", "sess_2", 2, "user", "Next", 1_700_000_400_000),
        ];
        assert!(state.apply_message_load(&reload, Ok(fresh.clone())));
        assert_eq!(state.messages(), fresh.as_slice());

        // 新建会话。
        let mut state = loaded_state();
        state.set_draft("Follow-up");
        let send = state.begin_send().expect("发送令牌");
        assert!(state.apply_send(
            &send,
            Ok(message(
                "msg_new",
                "sess_1",
                3,
                "user",
                "Follow-up",
                1_700_000_100_000,
            )),
        ));
        let stale = state.begin_turn().expect("自动回复令牌");
        assert!(state.begin_create());
        state.apply_create(CreateOutcome::Created {
            summary: session("sess_new", "New chat", 1_700_000_600_000),
            refreshed: Err(ChatFailure::Other),
        });
        assert!(!state.is_generating());
        assert!(!state.apply_turn(
            &stale,
            Ok(turn_result(
                "completed",
                vec![message(
                    "late3",
                    "sess_1",
                    4,
                    "assistant",
                    "late",
                    1_700_000_700_000,
                )],
                None
            )),
        ));
        assert!(state.messages().is_empty());

        // 重新 hydration 同样推进代数。
        let mut state = loaded_state();
        state.set_draft("Follow-up");
        let send = state.begin_send().expect("发送令牌");
        assert!(state.apply_send(
            &send,
            Ok(message(
                "msg_new",
                "sess_1",
                3,
                "user",
                "Follow-up",
                1_700_000_100_000,
            )),
        ));
        let stale = state.begin_turn().expect("自动回复令牌");
        state.apply_hydration(HydrationOutcome::Ready {
            user: owner(),
            sessions: vec![session("sess_1", "First chat", 1_700_000_000_000)],
        });
        assert!(!state.is_generating());
        assert!(!state.apply_turn(
            &stale,
            Ok(turn_result(
                "completed",
                vec![message(
                    "late4",
                    "sess_1",
                    4,
                    "assistant",
                    "late",
                    1_700_000_800_000,
                )],
                None
            )),
        ));
        assert!(state.messages().is_empty());
    }

    #[test]
    fn send_failure_keeps_the_draft_and_never_calls_run_turn() {
        let fake = FakeClient::new(|state| {
            state.send_result = Err(http_status(503));
        });
        let mut state = loaded_state();
        state.set_draft("  Follow-up  ");
        let send = state.begin_send().expect("发送令牌");
        let outcome = block_on(send_message(&fake, "sess_1", "Follow-up"));
        assert_eq!(outcome, Err(ChatFailure::Other));
        assert!(state.apply_send(&send, outcome));
        assert!(!state.is_sending());
        assert_eq!(state.send_error(), Some(ChatFailure::Other));
        assert_eq!(state.draft(), "  Follow-up  ", "发送失败保留草稿");
        assert!(!state.is_generating());
        assert_eq!(state.reply_error(), None);
        assert_eq!(state.messages().len(), 2, "发送失败不追加消息");
        assert!(
            state.begin_reply_retry().is_none(),
            "发送失败没有回复可重试"
        );
        fake.read(|state| {
            assert_eq!(
                state.send_calls,
                vec![("sess_1".to_owned(), "Follow-up".to_owned())]
            );
            assert!(state.turn_calls.is_empty(), "发送失败不得触发 run_turn");
            assert!(state.messages_calls.is_empty());
        });

        // 失败后重试发送仍然走原路径。
        assert!(state.can_send());
        let retry = state.begin_send().expect("重试发送令牌");
        assert_eq!(retry.content(), "Follow-up");
        assert_eq!(state.send_error(), None);
        assert_eq!(state.draft(), "  Follow-up  ");
    }

    #[test]
    fn begin_turn_requires_ready_messages_and_a_selection() {
        let mut state = ChatState::new();
        assert!(state.begin_turn().is_none());
        assert!(state.begin_reply_retry().is_none());
        assert!(!state.is_generating());

        let mut state = ready_state();
        assert!(state.begin_turn().is_none(), "消息仍在加载时不能开始回复");
        assert!(!state.is_generating());

        let request = state.begin_message_load().expect("加载令牌");
        assert!(state.apply_message_load(&request, Ok(Vec::new())));
        let turn = state.begin_turn().expect("消息就绪后可回复");
        assert_eq!(turn.session_id(), "sess_1");
        assert!(state.is_generating());
        assert!(state.apply_turn(&turn, Ok(turn_result("completed", Vec::new(), None))));
        assert!(!state.is_generating());
        assert_eq!(state.reply_error(), None);

        let mut empty = ChatState::loading();
        empty.apply_hydration(HydrationOutcome::Ready {
            user: owner(),
            sessions: Vec::new(),
        });
        assert!(empty.begin_turn().is_none());
        assert!(!empty.is_generating());
    }

    fn raw_event(data: &str) -> SseEvent {
        SseEvent {
            event: "message".to_owned(),
            data: data.to_owned(),
            id: None,
        }
    }

    fn text_event(seq: u64, id: &str, content: &str) -> SseEvent {
        raw_event(
            &serde_json::json!({
                "id": id,
                "seq": seq,
                "type": "text",
                "data": { "content": content }
            })
            .to_string(),
        )
    }

    fn thinking_event(seq: u64, id: &str, content: &str) -> SseEvent {
        raw_event(
            &serde_json::json!({
                "id": id,
                "seq": seq,
                "type": "thinking",
                "data": { "content": content }
            })
            .to_string(),
        )
    }

    fn generating_state() -> (ChatState, TurnRequest) {
        let mut state = loaded_state();
        state.set_draft("Follow-up");
        let send = state.begin_send().expect("发送令牌");
        assert!(state.apply_send(
            &send,
            Ok(message(
                "msg_new",
                "sess_1",
                3,
                "user",
                "Follow-up",
                1_700_000_100_000,
            )),
        ));
        let turn = state.begin_turn().expect("自动回复令牌");
        (state, turn)
    }

    #[test]
    fn streaming_text_events_accumulate_and_final_turn_replaces_the_draft() {
        let (mut state, turn) = generating_state();
        assert_eq!(state.streaming_draft(), Some(""));
        assert_eq!(state.thinking_draft(), None, "思考首 token 未到时不显示块");
        assert_eq!(state.messages().len(), 3);

        assert!(state.apply_stream_event(&turn, &thinking_event(1, "turn_1:think:1", "Plan "),));
        assert!(state.apply_stream_event(&turn, &thinking_event(2, "turn_1:think:2", "first."),));
        assert_eq!(state.thinking_draft(), Some("Plan first."));
        assert_eq!(
            state.streaming_draft(),
            Some(""),
            "思考增量不得混入 assistant 正文草稿"
        );

        let mut snapshots = Vec::new();
        for (seq, content) in [(1, "Hel"), (2, "lo"), (3, "!")] {
            assert!(state.apply_stream_event(
                &turn,
                &text_event(seq, &format!("turn_1:{seq}"), content),
            ));
            snapshots.push(state.streaming_draft().expect("draft").to_owned());
        }
        assert_eq!(snapshots, vec!["Hel", "Hello", "Hello!"]);
        assert_eq!(
            state.thinking_draft(),
            Some("Plan first."),
            "正文增量不得覆盖思考草稿"
        );
        assert!(state.is_generating());
        assert!(!state.can_send(), "生成期间不得发送");
        state.set_draft("next question");
        assert!(state.begin_send().is_none(), "流式增量不得绕过发送防重入");
        assert!(state.begin_turn().is_none(), "流式增量不得重复触发回合");

        let duplicate = message(
            "msg_reply",
            "sess_1",
            4,
            "assistant",
            "Hello!",
            1_700_000_200_000,
        );
        assert!(state.apply_turn(
            &turn,
            Ok(turn_result(
                "completed",
                vec![duplicate.clone(), duplicate],
                None
            )),
        ));
        assert!(!state.is_generating());
        assert_eq!(state.streaming_draft(), None);
        assert_eq!(state.thinking_draft(), None, "最终响应后清空思考草稿");
        assert_eq!(state.reply_error(), None);
        assert_eq!(state.draft(), "next question", "最终回复不改动输入草稿");
        let ids: Vec<&str> = state
            .messages()
            .iter()
            .map(|message| message.id.as_str())
            .collect();
        assert_eq!(ids, vec!["msg_1", "msg_2", "msg_new", "msg_reply"]);
        assert_eq!(
            state
                .messages()
                .iter()
                .filter(|message| message.id == "msg_reply")
                .count(),
            1,
            "持久化消息按 id 去重，流式草稿不能留下副本"
        );
        assert!(
            state
                .messages()
                .iter()
                .all(|message| !message.content.contains("Plan first.")),
            "思考草稿只存在于生成期间，不写入持久化转录"
        );
        assert_eq!(
            state
                .messages()
                .iter()
                .filter(|message| message.role == "assistant" && message.content == "Hello!")
                .count(),
            1
        );
        assert!(
            !state.apply_stream_event(&turn, &text_event(4, "turn_1:4", "late")),
            "最终响应之后到达的事件必须被忽略"
        );
        assert!(
            !state.apply_stream_event(&turn, &thinking_event(3, "turn_1:think:3", "late thought")),
            "最终响应之后到达的思考事件同样必须被忽略"
        );
        assert_eq!(state.streaming_draft(), None);
        assert_eq!(state.thinking_draft(), None);
    }

    #[test]
    fn out_of_order_and_duplicate_text_events_are_ordered_by_seq_and_id() {
        let (mut state, turn) = generating_state();
        assert!(state.apply_stream_event(&turn, &text_event(2, "turn_1:2", "world")));
        assert_eq!(state.streaming_draft(), Some("world"));
        assert!(state.apply_stream_event(&turn, &text_event(3, "turn_1:3", "!")));
        assert_eq!(state.streaming_draft(), Some("world!"));
        assert!(state.apply_stream_event(&turn, &text_event(1, "turn_1:1", "hello ")));
        assert_eq!(
            state.streaming_draft(),
            Some("hello world!"),
            "乱序到达按 seq 排序"
        );

        assert!(!state.apply_stream_event(&turn, &text_event(2, "turn_1:dup-seq", "world")));
        assert_eq!(state.streaming_draft(), Some("hello world!"));
        assert!(
            !state.apply_stream_event(&turn, &text_event(9, "turn_1:1", "again")),
            "重复 id 即使换 seq 也必须忽略"
        );
        assert!(!state.apply_stream_event(&turn, &text_event(4, "turn_1:4", "")));
        assert!(!state.apply_stream_event(
            &turn,
            &raw_event(r#"{"id":"turn_1:5","seq":5,"type":"usage","data":{"input_tokens":1}}"#),
        ));
        assert_eq!(state.streaming_draft(), Some("hello world!"));
        assert!(state.is_generating(), "非 text 事件不得结束加载状态");
        assert_eq!(state.reply_error(), None);
        assert_eq!(state.messages().len(), 3, "流式增量本身不写入持久化转录");
    }

    #[test]
    fn thinking_events_accumulate_reorder_and_deduplicate_by_seq_and_id() {
        let (mut state, turn) = generating_state();
        assert!(state.apply_stream_event(&turn, &thinking_event(1, "think:1", "Step ")));
        assert!(state.apply_stream_event(&turn, &thinking_event(2, "think:2", "two")));
        assert_eq!(state.thinking_draft(), Some("Step two"));
        assert!(state.apply_stream_event(&turn, &thinking_event(3, "think:3", ".")));
        assert_eq!(state.thinking_draft(), Some("Step two."));
        assert!(state.apply_stream_event(&turn, &thinking_event(0, "think:0", "zero "),));
        assert_eq!(
            state.thinking_draft(),
            Some("zero Step two."),
            "乱序到达的思考增量按 seq 排序"
        );

        assert!(!state.apply_stream_event(&turn, &thinking_event(1, "think:dup-seq", "Step ")));
        assert!(
            !state.apply_stream_event(&turn, &thinking_event(9, "think:1", "again")),
            "重复 id 即使换 seq 也必须忽略"
        );
        assert_eq!(state.thinking_draft(), Some("zero Step two."));
        assert_eq!(
            state.streaming_draft(),
            Some(""),
            "thinking 事件不得写入 text 草稿"
        );
        assert!(state.tool_cards().is_empty(), "thinking 事件不得生成工具卡");
        assert_eq!(state.reply_error(), None);
        assert!(state.is_generating());
    }

    #[test]
    fn unsequenced_thinking_deltas_follow_arrival_order_and_do_not_touch_text() {
        let (mut state, turn) = generating_state();
        let unsequenced = |id: &str, content: &str| {
            raw_event(
                &serde_json::json!({
                    "id": id,
                    "type": "thinking",
                    "data": { "content": content }
                })
                .to_string(),
            )
        };

        assert!(state.apply_stream_event(&turn, &unsequenced("u1", "first ")));
        assert!(state.apply_stream_event(&turn, &unsequenced("u2", "second")));
        assert_eq!(state.thinking_draft(), Some("first second"));
        assert!(
            !state.apply_stream_event(&turn, &unsequenced("u1", "again")),
            "无 seq 的事件同样按 id 去重"
        );
        assert!(state.apply_stream_event(&turn, &text_event(1, "text:1", "answer")));
        assert!(state.apply_stream_event(&turn, &thinking_event(4, "think:4", "!"),));
        assert_eq!(
            state.thinking_draft(),
            Some("!first second"),
            "带 seq 的思考增量排在无 seq 兜底增量之前，兜底部分保持到达顺序"
        );
        assert_eq!(state.streaming_draft(), Some("answer"));
    }

    #[test]
    fn invalid_or_empty_thinking_payloads_are_ignored_and_leave_text_untouched() {
        let (mut state, turn) = generating_state();
        assert!(state.apply_stream_event(&turn, &text_event(1, "text:1", "text ")));
        for payload in [
            "{not json",
            "[]",
            r#"{"type":"thinking"}"#,
            r#"{"type":"thinking","data":{}}"#,
            r#"{"type":"thinking","data":{"content":7}}"#,
            r#"{"type":"thinking","data":{"content":""}}"#,
            r#"{"type":"thinking","data":{"content":null}}"#,
            r#"{"type":"thinking_delta","data":{"content":"unknown"}}"#,
            r#"{"id":"think:1","seq":1,"type":"thinking","data":"not-an-object"}"#,
        ] {
            assert!(
                !state.apply_stream_event(&turn, &raw_event(payload)),
                "非法/空 thinking 负载必须被忽略: {payload}"
            );
        }
        assert_eq!(state.thinking_draft(), None);
        assert_eq!(state.streaming_draft(), Some("text "));
        assert!(state.is_generating());

        // 空内容事件不占用 id/seq，同一事件修正后仍可被接收。
        assert!(!state.apply_stream_event(
            &turn,
            &raw_event(r#"{"id":"think:1","seq":1,"type":"thinking","data":{"content":""}}"#)
        ));
        assert!(state.apply_stream_event(&turn, &thinking_event(1, "think:1", "ok")));
        assert_eq!(state.thinking_draft(), Some("ok"));
        assert_eq!(state.streaming_draft(), Some("text "));
    }

    #[test]
    fn thinking_events_are_ignored_outside_an_active_generation() {
        let mut state = loaded_state();
        let turn = TurnRequest {
            session_id: "sess_1".to_owned(),
            epoch: state.epoch,
            turn: state.turn_serial,
        };
        assert!(!state.is_generating());
        assert!(!state.apply_stream_event(&turn, &thinking_event(1, "t:1", "leak")));
        assert_eq!(state.thinking_draft(), None);
        assert_eq!(state.streaming_draft(), None);
        assert_eq!(state.messages().len(), 2);
        assert_eq!(state.reply_error(), None);
    }

    #[test]
    fn invalid_json_and_malformed_deltas_are_ignored_without_affecting_the_turn() {
        let (mut state, turn) = generating_state();
        assert!(!state.apply_stream_event(&turn, &raw_event("{not json")));
        assert!(!state.apply_stream_event(&turn, &raw_event("[]")));
        assert!(!state.apply_stream_event(
            &turn,
            &raw_event(r#"{"type":"text","seq":1,"data":{"content":7}}"#),
        ));
        assert!(!state.apply_stream_event(&turn, &raw_event("")));
        assert_eq!(state.streaming_draft(), Some(""));
        assert_eq!(state.thinking_draft(), None);
        assert!(state.is_generating());

        assert!(state.apply_stream_event(&turn, &text_event(1, "turn_1:1", "ok")));
        assert_eq!(state.streaming_draft(), Some("ok"));
        assert!(state.apply_stream_event(&turn, &thinking_event(1, "turn_1:think:1", "plan")));
        assert_eq!(state.thinking_draft(), Some("plan"));
        assert_eq!(state.streaming_draft(), Some("ok"));
        let complete = turn_result(
            "completed",
            vec![message(
                "msg_reply",
                "sess_1",
                4,
                "assistant",
                "ok",
                1_700_000_200_000,
            )],
            None,
        );
        assert!(state.apply_turn(&turn, Ok(complete)));
        assert_eq!(state.streaming_draft(), None);
        assert_eq!(state.thinking_draft(), None);
        assert_eq!(state.reply_error(), None);
        assert_eq!(state.messages().last().expect("reply").content, "ok");
    }

    #[test]
    fn invalid_json_stream_events_are_ignored_and_the_turn_still_completes() {
        let fake = FakeClient::new(|state| {
            state.subscribe_result = Ok(vec![
                Ok(raw_event("{not json")),
                Ok(text_event(1, "turn_1:1", "Hel")),
                Ok(text_event(2, "turn_1:2", "lo")),
                Ok(raw_event(
                    r#"{"id":"turn_1:3","seq":3,"type":"usage","data":{"input_tokens":1}}"#,
                )),
            ]);
            state.turn_result = Ok(turn_result(
                "completed",
                vec![message(
                    "msg_reply",
                    "sess_1",
                    4,
                    "assistant",
                    "Hello",
                    1_700_000_200_000,
                )],
                None,
            ));
        });
        let (mut state, turn) = generating_state();
        let mut drafts = Vec::new();
        let outcome = block_on(run_turn_streaming(&fake, "sess_1", |event| {
            state.apply_stream_event(&turn, event);
            drafts.push(state.streaming_draft().unwrap_or_default().to_owned());
        }));
        assert_eq!(drafts, vec!["", "Hel", "Hello", "Hello"]);
        let outcome = outcome.expect("turn must still complete");
        assert_eq!(outcome.status, "completed");
        assert!(state.apply_turn(&turn, Ok(outcome)));
        assert_eq!(state.streaming_draft(), None);
        assert_eq!(state.messages().last().expect("reply").content, "Hello");
        fake.read(|state| {
            assert_eq!(state.subscribe_calls, vec!["sess_1".to_owned()]);
            assert_eq!(state.turn_calls, vec!["sess_1".to_owned()]);
        });
    }

    #[test]
    fn subscription_failure_falls_back_to_the_blocking_turn() {
        let fake = FakeClient::new(|state| {
            state.subscribe_result = Err(ClientError::Unsupported("sse unavailable".to_owned()));
            state.turn_result = Ok(turn_result(
                "completed",
                vec![message(
                    "msg_reply",
                    "sess_1",
                    4,
                    "assistant",
                    "Blocked reply",
                    1_700_000_200_000,
                )],
                None,
            ));
        });
        let (mut state, turn) = generating_state();
        let mut seen = 0usize;
        let outcome = block_on(run_turn_streaming(&fake, "sess_1", |_| seen += 1));
        assert_eq!(seen, 0, "a failed subscription yields no events");
        let outcome = outcome.expect("the blocking turn must still complete");
        assert_eq!(outcome.messages[0].content, "Blocked reply");
        assert_eq!(state.streaming_draft(), Some(""));
        assert_eq!(state.thinking_draft(), None);
        assert!(state.apply_turn(&turn, Ok(outcome)));
        assert_eq!(state.streaming_draft(), None);
        assert_eq!(state.thinking_draft(), None);
        assert_eq!(state.reply_error(), None);
        assert_eq!(
            state.messages().last().expect("reply").content,
            "Blocked reply"
        );
        fake.read(|state| {
            assert_eq!(state.subscribe_calls, vec!["sess_1".to_owned()]);
            assert_eq!(state.turn_calls, vec!["sess_1".to_owned()]);
        });
    }

    #[test]
    fn stream_read_error_keeps_streamed_text_then_clears_it_on_the_final_response() {
        let fake = FakeClient::new(|state| {
            state.subscribe_result = Ok(vec![
                Ok(text_event(1, "turn_1:1", "part")),
                Err(ClientError::InvalidResponse("stream reset".to_owned())),
                Ok(text_event(2, "turn_1:2", "never delivered")),
            ]);
            state.turn_result = Ok(turn_result(
                "completed",
                vec![message(
                    "msg_reply",
                    "sess_1",
                    4,
                    "assistant",
                    "part and more",
                    1_700_000_200_000,
                )],
                None,
            ));
        });
        let (mut state, turn) = generating_state();
        let mut drafts = Vec::new();
        let outcome = block_on(run_turn_streaming(&fake, "sess_1", |event| {
            state.apply_stream_event(&turn, event);
            drafts.push(state.streaming_draft().unwrap_or_default().to_owned());
        }));
        assert_eq!(
            drafts,
            vec!["part"],
            "a read error must stop consuming further events"
        );
        let outcome = outcome.expect("a stream read error must not fail run_turn");
        assert_eq!(outcome.status, "completed");
        assert!(state.apply_turn(&turn, Ok(outcome)));
        assert_eq!(state.streaming_draft(), None);
        assert_eq!(
            state.messages().last().expect("reply").content,
            "part and more"
        );
        assert_eq!(
            state
                .messages()
                .iter()
                .filter(|message| message.content.contains("part"))
                .count(),
            1,
            "partial streamed text is replaced by the persisted reply, never duplicated"
        );
        assert_eq!(state.reply_error(), None);
    }

    #[test]
    fn fake_sse_stream_interleaves_thinking_and_text_then_final_response_clears_both() {
        let fake = FakeClient::new(|state| {
            state.subscribe_result = Ok(vec![
                Ok(thinking_event(1, "turn_1:think:1", "Plan ")),
                Ok(text_event(2, "turn_1:text:1", "Hel")),
                Ok(thinking_event(3, "turn_1:think:2", "more.")),
                Ok(raw_event(
                    r#"{"id":"turn_1:usage","seq":4,"type":"usage","data":{"input_tokens":1}}"#,
                )),
                Ok(text_event(5, "turn_1:text:2", "lo!")),
                Ok(thinking_event(3, "turn_1:think:dup", "ignored")),
            ]);
            state.turn_result = Ok(turn_result(
                "completed",
                vec![message(
                    "msg_reply",
                    "sess_1",
                    4,
                    "assistant",
                    "Hello!",
                    1_700_000_200_000,
                )],
                None,
            ));
        });
        let (mut state, turn) = generating_state();
        let mut snapshots = Vec::new();
        let outcome = block_on(run_turn_streaming(&fake, "sess_1", |event| {
            state.apply_stream_event(&turn, event);
            snapshots.push((
                state.thinking_draft().unwrap_or_default().to_owned(),
                state.streaming_draft().unwrap_or_default().to_owned(),
            ));
        }));
        assert_eq!(
            snapshots,
            vec![
                ("Plan ".to_owned(), String::new()),
                ("Plan ".to_owned(), "Hel".to_owned()),
                ("Plan more.".to_owned(), "Hel".to_owned()),
                ("Plan more.".to_owned(), "Hel".to_owned()),
                ("Plan more.".to_owned(), "Hello!".to_owned()),
                ("Plan more.".to_owned(), "Hello!".to_owned()),
            ],
            "text 与 thinking 独立累积，usage 与重复 seq 不改变草稿"
        );
        let outcome = outcome.expect("turn must complete");
        assert_eq!(outcome.status, "completed");
        assert!(state.apply_turn(&turn, Ok(outcome)));
        assert_eq!(state.thinking_draft(), None);
        assert_eq!(state.streaming_draft(), None);
        assert_eq!(state.messages().last().expect("reply").content, "Hello!");
        assert_eq!(
            state
                .messages()
                .iter()
                .filter(|message| message.content == "Hello!")
                .count(),
            1,
            "最终持久化回复替换草稿且不重复"
        );
        assert!(
            state
                .messages()
                .iter()
                .all(|message| !message.content.contains("Plan more.")),
            "思考草稿不进入持久化消息"
        );
        fake.read(|state| {
            assert_eq!(state.subscribe_calls, vec!["sess_1".to_owned()]);
            assert_eq!(state.turn_calls, vec!["sess_1".to_owned()]);
        });
    }

    #[test]
    fn stale_session_and_turn_events_never_reach_the_current_draft() {
        let (mut state, old_turn) = generating_state();
        assert!(state.apply_stream_event(&old_turn, &text_event(1, "old:1", "old ")));
        assert!(
            state.apply_stream_event(&old_turn, &thinking_event(1, "old-think:1", "old thought "))
        );
        assert_eq!(state.streaming_draft(), Some("old "));
        assert_eq!(state.thinking_draft(), Some("old thought "));

        assert!(state.select("sess_2"));
        assert_eq!(state.streaming_draft(), None, "切换会话必须清空流式草稿");
        assert_eq!(state.thinking_draft(), None, "切换会话必须清空思考草稿");
        assert!(!state.apply_stream_event(&old_turn, &text_event(2, "old:2", "leak")));
        assert!(!state.apply_stream_event(&old_turn, &thinking_event(2, "old-think:2", "leak")));
        assert_eq!(state.streaming_draft(), None);
        assert_eq!(state.thinking_draft(), None);

        let load = state.begin_message_load().expect("加载 sess_2");
        assert!(state.apply_message_load(
            &load,
            Ok(vec![message(
                "n1",
                "sess_2",
                1,
                "user",
                "hello",
                1_700_000_300_000,
            )]),
        ));
        state.set_draft("next");
        let send = state.begin_send().expect("发送令牌");
        assert!(state.apply_send(
            &send,
            Ok(message(
                "n2",
                "sess_2",
                2,
                "user",
                "next",
                1_700_000_400_000,
            )),
        ));
        let current = state.begin_turn().expect("sess_2 回合");
        assert!(state.apply_stream_event(&current, &text_event(1, "new:1", "new ")));
        assert!(
            state.apply_stream_event(&current, &thinking_event(1, "new-think:1", "new thought "))
        );
        assert_eq!(state.streaming_draft(), Some("new "));
        assert_eq!(state.thinking_draft(), Some("new thought "));
        assert!(
            !state.apply_stream_event(&old_turn, &text_event(3, "old:3", "leak")),
            "旧会话事件不得写入新选中会话"
        );
        assert!(
            !state.apply_stream_event(&old_turn, &thinking_event(3, "old-think:3", "leak")),
            "旧会话的思考事件不得写入新选中会话"
        );
        assert_eq!(state.streaming_draft(), Some("new "));
        assert_eq!(state.thinking_draft(), Some("new thought "));

        assert!(state.apply_turn(&current, Err(ReplyFailure::Failed)));
        assert_eq!(state.thinking_draft(), None);
        let retry = state.begin_reply_retry().expect("重试回复令牌");
        assert_eq!(state.streaming_draft(), Some(""), "重试从空草稿开始");
        assert_eq!(state.thinking_draft(), None, "重试不携带上一尝试的思考草稿");
        assert!(
            !state.apply_stream_event(&current, &text_event(2, "new:2", "late ")),
            "上一尝试的迟到事件不得写入重试草稿"
        );
        assert!(
            !state.apply_stream_event(&current, &thinking_event(2, "new-think:2", "late ")),
            "上一尝试的迟到思考事件不得写入重试草稿"
        );
        assert!(state.apply_stream_event(&retry, &text_event(1, "retry:1", "fresh")));
        assert!(state.apply_stream_event(
            &retry,
            &thinking_event(1, "retry-think:1", "fresh thought ")
        ));
        assert_eq!(state.streaming_draft(), Some("fresh"));
        assert_eq!(state.thinking_draft(), Some("fresh thought "));
    }

    #[test]
    fn failed_cancelled_and_503_turns_discard_the_streaming_draft_and_offer_retry() {
        let outcomes = vec![
            (
                Ok(turn_result("failed", Vec::new(), None)),
                Some(ReplyFailure::Failed),
            ),
            (
                Ok(turn_result("failed", Vec::new(), Some("provider down"))),
                Some(ReplyFailure::Failed),
            ),
            (
                Ok(turn_result(
                    "completed",
                    Vec::new(),
                    Some("partial failure"),
                )),
                Some(ReplyFailure::Failed),
            ),
            (
                Ok(turn_result("cancelled", Vec::new(), None)),
                Some(ReplyFailure::Cancelled),
            ),
            (
                Err(ReplyFailure::from_client_error(&http_status(503))),
                Some(ReplyFailure::Failed),
            ),
        ];
        for (outcome, expected_error) in outcomes {
            let (mut state, turn) = generating_state();
            assert!(state.apply_stream_event(&turn, &text_event(1, "half:1", "half ")));
            assert!(state.apply_stream_event(&turn, &text_event(2, "half:2", "answer")));
            assert!(state.apply_stream_event(&turn, &thinking_event(1, "half-think:1", "why ")));
            assert!(state.apply_stream_event(&turn, &thinking_event(2, "half-think:2", "not")));
            assert_eq!(state.streaming_draft(), Some("half answer"));
            assert_eq!(state.thinking_draft(), Some("why not"));

            assert!(state.apply_turn(&turn, outcome));
            assert_eq!(
                state.streaming_draft(),
                None,
                "失败/取消/503 都丢弃半截草稿，不把未持久化文本留在转录里"
            );
            assert_eq!(state.thinking_draft(), None, "失败/取消/503 都丢弃思考草稿");
            assert_eq!(state.reply_error(), expected_error);
            assert!(!state.is_generating());
            assert_eq!(
                state.messages().len(),
                3,
                "仅保留原有转录与已发送的 user 消息"
            );
            assert_eq!(state.messages()[2].id, "msg_new");

            let retry = state.begin_reply_retry().expect("失败后仍可重试回复");
            assert_eq!(
                state.streaming_draft(),
                Some(""),
                "重试不携带上一尝试的草稿"
            );
            assert_eq!(state.thinking_draft(), None, "重试不携带上一尝试的思考草稿");
            assert!(!state.apply_stream_event(&turn, &text_event(3, "half:3", "stale")));
            assert!(!state.apply_stream_event(&turn, &thinking_event(3, "half-think:3", "stale")));
            assert_eq!(state.streaming_draft(), Some(""));
            assert_eq!(state.thinking_draft(), None);
            assert_eq!(retry.session_id(), "sess_1");
        }
    }

    #[test]
    fn new_session_hydration_and_reload_clear_the_streaming_draft() {
        // 新建会话：apply_create 选中新会话并清空草稿，旧回合事件被拒绝。
        let (mut state, old_turn) = generating_state();
        assert!(state.apply_stream_event(&old_turn, &text_event(1, "old:1", "partial")));
        assert!(state.apply_stream_event(&old_turn, &thinking_event(1, "old-think:1", "plan")));
        assert_eq!(state.streaming_draft(), Some("partial"));
        assert_eq!(state.thinking_draft(), Some("plan"));
        assert!(state.begin_create());
        state.apply_create(CreateOutcome::Created {
            summary: session("sess_new", "New chat", 1_700_000_600_000),
            refreshed: Err(ChatFailure::Other),
        });
        assert_eq!(state.streaming_draft(), None);
        assert_eq!(state.thinking_draft(), None);
        assert!(!state.apply_stream_event(&old_turn, &text_event(2, "old:2", "leak")));
        assert!(!state.apply_stream_event(&old_turn, &thinking_event(2, "old-think:2", "leak")));
        assert_eq!(state.streaming_draft(), None);
        assert_eq!(state.thinking_draft(), None);

        // 重新 hydration：推进代数并清空草稿。
        let (mut state, old_turn) = generating_state();
        assert!(state.apply_stream_event(&old_turn, &text_event(1, "old:1", "partial")));
        assert!(state.apply_stream_event(&old_turn, &thinking_event(1, "old-think:1", "plan")));
        state.apply_hydration(HydrationOutcome::Ready {
            user: owner(),
            sessions: vec![session("sess_1", "First chat", 1_700_000_000_000)],
        });
        assert_eq!(state.streaming_draft(), None);
        assert_eq!(state.thinking_draft(), None);
        assert!(!state.apply_stream_event(&old_turn, &text_event(2, "old:2", "leak")));
        assert!(!state.apply_stream_event(&old_turn, &thinking_event(2, "old-think:2", "leak")));
        assert_eq!(state.streaming_draft(), None);
        assert_eq!(state.thinking_draft(), None);

        // 同一会话重新加载转录：推进代数并清空草稿。
        let (mut state, old_turn) = generating_state();
        assert!(state.apply_stream_event(&old_turn, &text_event(1, "old:1", "partial")));
        assert!(state.apply_stream_event(&old_turn, &thinking_event(1, "old-think:1", "plan")));
        let reload = state.begin_message_load().expect("重新加载");
        assert_eq!(state.streaming_draft(), None);
        assert_eq!(state.thinking_draft(), None);
        assert!(!state.apply_stream_event(&old_turn, &text_event(2, "old:2", "leak")));
        assert!(!state.apply_stream_event(&old_turn, &thinking_event(2, "old-think:2", "leak")));
        assert_eq!(state.streaming_draft(), None);
        assert_eq!(state.thinking_draft(), None);
        assert!(state.apply_message_load(&reload, Ok(Vec::new())));
        assert_eq!(state.streaming_draft(), None);
        assert_eq!(state.thinking_draft(), None);
    }

    fn tool_event(seq: u64, id: &str, kind: &str, data: serde_json::Value) -> SseEvent {
        raw_event(
            &serde_json::json!({
                "id": id,
                "seq": seq,
                "type": kind,
                "data": data
            })
            .to_string(),
        )
    }

    fn tool_call_event(seq: u64, id: &str, tool_id: &str, name: &str, arguments: &str) -> SseEvent {
        tool_event(
            seq,
            id,
            "tool_call",
            serde_json::json!({ "id": tool_id, "name": name, "arguments": arguments }),
        )
    }

    fn approval_event(seq: u64, id: &str, tool_id: &str, name: &str, arguments: &str) -> SseEvent {
        tool_event(
            seq,
            id,
            "approval",
            serde_json::json!({ "id": tool_id, "name": name, "arguments": arguments }),
        )
    }

    fn tool_result_event(
        seq: u64,
        id: &str,
        tool_id: &str,
        name: &str,
        content: &str,
        error: Option<bool>,
    ) -> SseEvent {
        let mut data = serde_json::json!({
            "id": tool_id,
            "name": name,
            "content": content
        });
        if let Some(error) = error {
            data["error"] = serde_json::json!(error);
        }
        tool_event(seq, id, "tool_result", data)
    }

    fn awaiting_approval_state() -> (ChatState, TurnRequest) {
        let (mut state, turn) = generating_state();
        assert!(state.apply_stream_event(
            &turn,
            &tool_call_event(1, "turn_1:1", "call_1", "read_file", r#"{"path":"a.txt"}"#),
        ));
        assert!(state.apply_stream_event(
            &turn,
            &approval_event(2, "turn_1:2", "call_1", "read_file", r#"{"path":"a.txt"}"#),
        ));
        (state, turn)
    }

    #[test]
    fn tool_call_approval_and_result_events_reduce_into_tool_cards() {
        let (mut state, turn) = generating_state();
        assert!(state.tool_cards().is_empty());
        assert!(state.apply_stream_event(
            &turn,
            &tool_call_event(1, "turn_1:1", "call_1", "read_file", r#"{"path":"a.txt"}"#),
        ));
        let card = &state.tool_cards()[0];
        assert_eq!(card.id(), "call_1");
        assert_eq!(card.name(), "read_file");
        assert_eq!(card.arguments(), r#"{"path":"a.txt"}"#);
        assert_eq!(card.status(), ToolCallStatus::Running);
        assert_eq!(card.result(), None);
        assert_eq!(card.approval_state(), ToolApprovalState::Idle);
        assert!(!card.can_respond());

        assert!(state.apply_stream_event(
            &turn,
            &approval_event(2, "turn_1:2", "call_1", "read_file", r#"{"path":"a.txt"}"#),
        ));
        let card = &state.tool_cards()[0];
        assert_eq!(card.status(), ToolCallStatus::AwaitingApproval);
        assert_eq!(card.approval_state(), ToolApprovalState::Idle);
        assert!(card.can_respond());
        assert_eq!(
            state.tool_cards().len(),
            1,
            "approval 只把既有卡片推进到等待审批"
        );
        assert_eq!(
            state.streaming_draft(),
            Some(""),
            "工具事件不影响 text 草稿"
        );

        assert!(state.apply_stream_event(
            &turn,
            &tool_result_event(3, "turn_1:3", "call_1", "read_file", "file body", None),
        ));
        let card = &state.tool_cards()[0];
        assert_eq!(card.status(), ToolCallStatus::Succeeded);
        assert_eq!(card.result(), Some("file body"));
        assert!(!card.can_respond());
        assert!(
            state
                .begin_approval("call_1", ApprovalDecision::Approve)
                .is_none()
        );
        assert!(state.is_generating(), "工具结果不结束整个回合");
        assert_eq!(state.messages().len(), 3, "临时工具卡不写入持久化转录");
        assert_eq!(state.reply_error(), None);
    }

    #[test]
    fn failed_tool_result_and_interleaved_text_events_update_independently() {
        let (mut state, turn) = generating_state();
        assert!(state.apply_stream_event(&turn, &text_event(1, "turn_1:1", "Hel")));
        assert!(state.apply_stream_event(
            &turn,
            &tool_call_event(2, "turn_1:2", "call_1", "shell", r#"{"cmd":"false"}"#),
        ));
        assert!(state.apply_stream_event(
            &turn,
            &approval_event(3, "turn_1:3", "call_1", "shell", r#"{"cmd":"false"}"#),
        ));
        assert!(state.apply_stream_event(
            &turn,
            &tool_result_event(4, "turn_1:4", "call_1", "shell", "exit 1", Some(true)),
        ));
        assert_eq!(state.tool_cards()[0].status(), ToolCallStatus::Failed);
        assert_eq!(state.tool_cards()[0].result(), Some("exit 1"));
        assert_eq!(
            state.streaming_draft(),
            Some("Hel"),
            "工具事件不得清空或改写 text 草稿"
        );
        assert!(state.apply_stream_event(&turn, &text_event(5, "turn_1:5", "lo")));
        assert_eq!(state.streaming_draft(), Some("Hello"));
        assert_eq!(state.tool_cards().len(), 1);
    }

    #[test]
    fn out_of_order_and_duplicate_tool_events_are_ordered_by_seq_and_deduped_by_id() {
        let (mut state, turn) = generating_state();
        // tool_result 先到：按 seq 重放后仍与后续 approval / tool_call 合并为同一张卡。
        assert!(state.apply_stream_event(
            &turn,
            &tool_result_event(3, "turn_1:3", "call_1", "read_file", "ok", Some(false)),
        ));
        assert_eq!(state.tool_cards().len(), 1);
        assert_eq!(state.tool_cards()[0].status(), ToolCallStatus::Succeeded);

        assert!(state.apply_stream_event(
            &turn,
            &approval_event(2, "turn_1:2", "call_1", "read_file", r#"{"path":"a.txt"}"#),
        ));
        let card = &state.tool_cards()[0];
        assert_eq!(
            card.arguments(),
            r#"{"path":"a.txt"}"#,
            "乱序 approval 补齐参数"
        );
        assert_eq!(
            card.status(),
            ToolCallStatus::Succeeded,
            "seq 更大的 result 仍是最终状态"
        );
        assert_eq!(card.result(), Some("ok"));

        assert!(
            !state.apply_stream_event(
                &turn,
                &tool_call_event(1, "turn_1:1", "call_1", "read_file", r#"{"path":"a.txt"}"#),
            ),
            "迟到的 tool_call 被记录重放，但卡片已由 approval/result 补齐为相同状态"
        );
        assert_eq!(state.tool_cards().len(), 1, "同一工具 id 只保留一张卡");
        assert_eq!(state.tool_cards()[0].status(), ToolCallStatus::Succeeded);

        // 重复 id（即使 seq 不同）与重复 seq（即使 id 不同）都必须忽略。
        assert!(!state.apply_stream_event(
            &turn,
            &tool_call_event(9, "turn_1:1", "call_1", "read_file", r#"{"path":"other"}"#),
        ));
        assert!(!state.apply_stream_event(
            &turn,
            &tool_result_event(3, "turn_1:3-dup", "call_1", "read_file", "late", None),
        ));
        assert_eq!(state.tool_cards()[0].arguments(), r#"{"path":"a.txt"}"#);
        assert_eq!(state.tool_cards()[0].result(), Some("ok"));

        // approval 先于 tool_call 到达：按 seq 重放仍得到等待审批且参数完整。
        assert!(state.apply_stream_event(
            &turn,
            &approval_event(6, "turn_1:6", "call_2", "write_file", r#"{"path":"b.txt"}"#),
        ));
        assert!(
            !state.apply_stream_event(
                &turn,
                &tool_call_event(5, "turn_1:5", "call_2", "write_file", r#"{"path":"b.txt"}"#),
            ),
            "迟到的 tool_call 被记录，卡片状态与参数已与重放结果一致"
        );
        assert_eq!(state.tool_cards().len(), 2);
        let second = &state.tool_cards()[1];
        assert_eq!(second.id(), "call_2");
        assert_eq!(second.status(), ToolCallStatus::AwaitingApproval);
        assert_eq!(second.arguments(), r#"{"path":"b.txt"}"#);
        assert!(second.can_respond());
    }

    #[test]
    fn unknown_invalid_and_incomplete_tool_events_are_ignored() {
        let (mut state, turn) = generating_state();
        let ignored = [
            raw_event("{not json"),
            raw_event("[]"),
            raw_event(
                r#"{"id":"x","seq":1,"type":"usage","data":{"id":"c1","name":"n","arguments":"{}"}}"#,
            ),
            raw_event(r#"{"id":"x","seq":1,"type":"tool_call","data":{"id":"c1","name":"n"}}"#),
            raw_event(
                r#"{"id":"x","seq":1,"type":"tool_call","data":{"id":"c1","name":"n","arguments":7}}"#,
            ),
            raw_event(
                r#"{"id":"x","seq":1,"type":"approval","data":{"name":"n","arguments":"{}"}}"#,
            ),
            raw_event(
                r#"{"id":"x","seq":1,"type":"tool_call","data":{"id":"c1","name":"","arguments":"{}"}}"#,
            ),
            raw_event(
                r#"{"seq":1,"type":"tool_call","data":{"id":"c1","name":"n","arguments":"{}"}}"#,
            ),
            raw_event(
                r#"{"id":"","seq":1,"type":"tool_call","data":{"id":"c1","name":"n","arguments":"{}"}}"#,
            ),
            raw_event(
                r#"{"id":"x","type":"tool_call","data":{"id":"c1","name":"n","arguments":"{}"}}"#,
            ),
            raw_event(r#"{"id":"x","seq":1,"type":"tool_result","data":{"id":"c1","name":"n"}}"#),
            raw_event(
                r#"{"id":"x","seq":1,"type":"tool_result","data":{"id":"c1","name":"n","content":"ok","error":"yes"}}"#,
            ),
            raw_event(r#"{"id":"x","seq":1,"type":"tool_call","data":[]}"#),
        ];
        for event in &ignored {
            assert!(
                !state.apply_stream_event(&turn, event),
                "应忽略: {}",
                event.data
            );
        }
        assert!(state.tool_cards().is_empty());
        assert_eq!(state.streaming_draft(), Some(""));
        assert!(state.is_generating());

        // 非法事件之后合法事件仍能正常归约。
        assert!(state.apply_stream_event(
            &turn,
            &tool_call_event(1, "turn_1:1", "call_1", "read_file", "{}"),
        ));
        assert_eq!(state.tool_cards().len(), 1);
        assert_eq!(state.tool_cards()[0].status(), ToolCallStatus::Running);
    }

    #[test]
    fn streaming_tool_events_and_final_response_reconcile_without_duplicating_cards() {
        let fake = FakeClient::new(|state| {
            state.subscribe_result = Ok(vec![
                Ok(tool_call_event(
                    1,
                    "turn_1:1",
                    "call_1",
                    "read_file",
                    r#"{"path":"a.txt"}"#,
                )),
                Ok(approval_event(
                    2,
                    "turn_1:2",
                    "call_1",
                    "read_file",
                    r#"{"path":"a.txt"}"#,
                )),
                Ok(text_event(3, "turn_1:3", "Working")),
                Ok(tool_result_event(
                    4,
                    "turn_1:4",
                    "call_1",
                    "read_file",
                    "file body",
                    Some(false),
                )),
            ]);
            state.turn_result = Ok(turn_result(
                "completed",
                vec![
                    message(
                        "msg_reply",
                        "sess_1",
                        4,
                        "assistant",
                        "Working on it",
                        1_700_000_200_000,
                    ),
                    message(
                        "msg_tool",
                        "sess_1",
                        5,
                        "tool",
                        "file body",
                        1_700_000_210_000,
                    ),
                    message(
                        "msg_reply",
                        "sess_1",
                        4,
                        "assistant",
                        "Working on it",
                        1_700_000_200_000,
                    ),
                ],
                None,
            ));
        });
        let (mut state, turn) = generating_state();
        let outcome = block_on(run_turn_streaming(&fake, "sess_1", |event| {
            state.apply_stream_event(&turn, event);
        }));
        assert_eq!(state.tool_cards().len(), 1);
        assert_eq!(state.tool_cards()[0].status(), ToolCallStatus::Succeeded);
        assert_eq!(state.tool_cards()[0].result(), Some("file body"));
        assert_eq!(state.streaming_draft(), Some("Working"));

        let outcome = outcome.expect("turn completes");
        assert!(state.apply_turn(&turn, Ok(outcome)));
        assert!(state.tool_cards().is_empty(), "最终响应清空临时工具卡");
        assert_eq!(state.streaming_draft(), None);
        assert_eq!(state.reply_error(), None);
        let ids: Vec<&str> = state
            .messages()
            .iter()
            .map(|message| message.id.as_str())
            .collect();
        assert_eq!(
            ids,
            vec!["msg_1", "msg_2", "msg_new", "msg_reply", "msg_tool"]
        );
        assert_eq!(
            state
                .messages()
                .iter()
                .filter(|message| message.id == "msg_reply")
                .count(),
            1,
            "持久化消息按 id 去重"
        );
        assert_eq!(
            state
                .messages()
                .iter()
                .filter(|message| message.content == "file body")
                .count(),
            1,
            "临时工具卡清空后只保留持久化 tool 消息，不重复展示"
        );
        assert_eq!(
            state
                .messages()
                .iter()
                .filter(|message| message.role == "tool")
                .count(),
            1
        );
        assert!(!state.apply_stream_event(
            &turn,
            &tool_call_event(5, "turn_1:5", "call_late", "late_tool", "{}"),
        ));
        assert!(
            state.tool_cards().is_empty(),
            "最终响应后的迟到工具事件必须忽略"
        );
    }

    #[test]
    fn approval_and_cancel_failures_map_statuses_to_localized_messages() {
        let approval_cases = [
            (
                http_status(401),
                ApprovalFailure::Unauthenticated,
                Msg::ChatApprovalUnauthenticated,
            ),
            (
                http_status(404),
                ApprovalFailure::NotFound,
                Msg::ChatApprovalNotFound,
            ),
            (
                http_status(409),
                ApprovalFailure::Conflict,
                Msg::ChatApprovalConflict,
            ),
            (
                http_status(500),
                ApprovalFailure::Other,
                Msg::ChatApprovalFailed,
            ),
            (
                ClientError::Unsupported("x".to_owned()),
                ApprovalFailure::Other,
                Msg::ChatApprovalFailed,
            ),
        ];
        for (error, failure, msg) in approval_cases {
            assert_eq!(ApprovalFailure::from_client_error(&error), failure);
            assert_eq!(failure.message(), msg);
        }
        assert_eq!(
            ApprovalFailure::from_client_error(&ClientError::Unauthenticated("expired".to_owned())),
            ApprovalFailure::Unauthenticated
        );

        let cancel_cases = [
            (
                http_status(401),
                CancelFailure::Unauthenticated,
                Msg::ChatStopUnauthenticated,
            ),
            (
                http_status(404),
                CancelFailure::NoActiveTurn,
                Msg::ChatStopNoActiveTurn,
            ),
            (
                http_status(409),
                CancelFailure::NoActiveTurn,
                Msg::ChatStopNoActiveTurn,
            ),
            (http_status(500), CancelFailure::Other, Msg::ChatStopFailed),
            (
                ClientError::Unsupported("x".to_owned()),
                CancelFailure::Other,
                Msg::ChatStopFailed,
            ),
        ];
        for (error, failure, msg) in cancel_cases {
            assert_eq!(CancelFailure::from_client_error(&error), failure);
            assert_eq!(failure.message(), msg);
        }
        assert_eq!(
            CancelFailure::from_client_error(&ClientError::Unauthenticated("expired".to_owned())),
            CancelFailure::Unauthenticated
        );

        let tool_cases = [
            (ToolCallStatus::Running, Msg::ChatToolRunning),
            (
                ToolCallStatus::AwaitingApproval,
                Msg::ChatToolAwaitingApproval,
            ),
            (ToolCallStatus::Succeeded, Msg::ChatToolSucceeded),
            (ToolCallStatus::Failed, Msg::ChatToolFailed),
        ];
        for (status, msg) in tool_cases {
            assert_eq!(status.message(), msg);
        }
    }

    #[test]
    fn approval_submission_blocks_reentry_and_failure_allows_retry() {
        let (mut state, turn) = awaiting_approval_state();
        assert!(state.tool_cards()[0].can_respond());
        let approve = state
            .begin_approval("call_1", ApprovalDecision::Approve)
            .expect("审批令牌");
        assert_eq!(approve.session_id(), "sess_1");
        assert_eq!(approve.tool_call_id(), "call_1");
        assert_eq!(approve.decision(), ApprovalDecision::Approve);
        assert_eq!(approve.decision().as_str(), "approve");
        assert_eq!(
            state.tool_cards()[0].approval_state(),
            ToolApprovalState::Submitting(ApprovalDecision::Approve)
        );
        assert!(!state.tool_cards()[0].can_respond());
        assert!(
            state
                .begin_approval("call_1", ApprovalDecision::Approve)
                .is_none(),
            "提交中防重复点击"
        );
        assert!(
            state
                .begin_approval("call_1", ApprovalDecision::Reject)
                .is_none(),
            "提交中不能改点拒绝"
        );
        assert!(
            state
                .begin_approval("missing", ApprovalDecision::Approve)
                .is_none()
        );
        assert_eq!(
            state.tool_cards()[0].status(),
            ToolCallStatus::AwaitingApproval,
            "提交审批不改变工具执行状态"
        );

        // 404：保留等待审批状态，记录错误，允许重试。
        assert!(state.apply_approval(&approve, Err(ApprovalFailure::NotFound)));
        assert_eq!(
            state.tool_cards()[0].approval_state(),
            ToolApprovalState::Failed {
                decision: ApprovalDecision::Approve,
                failure: ApprovalFailure::NotFound
            }
        );
        assert!(state.tool_cards()[0].can_respond());
        assert_eq!(
            state.tool_cards()[0].status(),
            ToolCallStatus::AwaitingApproval,
            "失败不伪造工具成功"
        );
        assert!(
            !state.apply_approval(&approve, Ok(())),
            "旧令牌不能重复写入"
        );

        // 重试改为拒绝成功 → 已提交，等待后续事件。
        let reject = state
            .begin_approval("call_1", ApprovalDecision::Reject)
            .expect("重试令牌");
        assert_eq!(reject.decision(), ApprovalDecision::Reject);
        assert_eq!(reject.decision().as_str(), "reject");
        assert!(state.apply_approval(&reject, Ok(())));
        assert_eq!(
            state.tool_cards()[0].approval_state(),
            ToolApprovalState::Submitted(ApprovalDecision::Reject)
        );
        assert!(!state.tool_cards()[0].can_respond());
        assert!(
            state
                .begin_approval("call_1", ApprovalDecision::Approve)
                .is_none(),
            "已提交后不得重复审批"
        );
        assert_eq!(
            state.tool_cards()[0].status(),
            ToolCallStatus::AwaitingApproval,
            "审批提交成功仍不伪造工具执行成功"
        );
        assert!(
            !state.apply_approval(&reject, Ok(())),
            "成功提交后旧令牌不能再次生效"
        );

        // 后续 tool_result 才把工具卡推进到终态。
        assert!(state.apply_stream_event(
            &turn,
            &tool_result_event(
                3,
                "turn_1:3",
                "call_1",
                "read_file",
                "file body",
                Some(false)
            ),
        ));
        assert_eq!(state.tool_cards()[0].status(), ToolCallStatus::Succeeded);
        assert_eq!(
            state.tool_cards()[0].approval_state(),
            ToolApprovalState::Idle,
            "进入终态后不再保留审批交互状态"
        );
    }

    #[test]
    fn approval_errors_keep_card_retryable_for_each_failure_category() {
        let cases = [
            (http_status(401), ApprovalFailure::Unauthenticated),
            (http_status(404), ApprovalFailure::NotFound),
            (http_status(409), ApprovalFailure::Conflict),
            (http_status(500), ApprovalFailure::Other),
            (
                ClientError::Transport {
                    kind: chiron_client::TransportErrorKind::Request,
                    message: "network down".to_owned(),
                },
                ApprovalFailure::Other,
            ),
        ];
        let expected_message = |failure: ApprovalFailure| match failure {
            ApprovalFailure::Unauthenticated => Msg::ChatApprovalUnauthenticated,
            ApprovalFailure::NotFound => Msg::ChatApprovalNotFound,
            ApprovalFailure::Conflict => Msg::ChatApprovalConflict,
            ApprovalFailure::Other => Msg::ChatApprovalFailed,
        };
        for (error, expected) in cases {
            let (mut state, _turn) = awaiting_approval_state();
            let request = state
                .begin_approval("call_1", ApprovalDecision::Approve)
                .expect("审批令牌");
            let failure = ApprovalFailure::from_client_error(&error);
            assert_eq!(failure, expected);
            assert!(state.apply_approval(&request, Err(failure)));
            let card = &state.tool_cards()[0];
            assert_eq!(card.status(), ToolCallStatus::AwaitingApproval);
            assert_eq!(
                card.approval_state(),
                ToolApprovalState::Failed {
                    decision: ApprovalDecision::Approve,
                    failure
                }
            );
            assert!(card.can_respond(), "失败后应可重试");
            assert_eq!(failure.message(), expected_message(expected));

            let retry = state
                .begin_approval("call_1", ApprovalDecision::Approve)
                .expect("重试令牌");
            assert_eq!(
                state.tool_cards()[0].approval_state(),
                ToolApprovalState::Submitting(ApprovalDecision::Approve)
            );
            assert!(state.apply_approval(&retry, Ok(())));
            assert_eq!(
                state.tool_cards()[0].approval_state(),
                ToolApprovalState::Submitted(ApprovalDecision::Approve)
            );
        }
    }

    #[test]
    fn approval_and_cancel_futures_call_the_client_with_exact_arguments() {
        let fake = FakeClient::default();
        assert_eq!(
            block_on(respond_approval(&fake, "sess_1", "call_1", "approve", None)),
            Ok(())
        );
        assert_eq!(
            block_on(respond_approval(&fake, "sess_1", "call_1", "reject", None)),
            Ok(())
        );
        let edited_arguments = serde_json::json!({ "path": "b.txt", "line": 2 });
        assert_eq!(
            block_on(respond_approval(
                &fake,
                "sess_1",
                "call_1",
                "edit",
                Some(edited_arguments.clone()),
            )),
            Ok(())
        );
        assert_eq!(block_on(cancel_turn(&fake, "sess_1")), Ok(()));
        fake.read(|state| {
            assert_eq!(
                state.approval_calls,
                vec![
                    (
                        "sess_1".to_owned(),
                        "call_1".to_owned(),
                        "approve".to_owned(),
                        None,
                        None,
                    ),
                    (
                        "sess_1".to_owned(),
                        "call_1".to_owned(),
                        "reject".to_owned(),
                        None,
                        None,
                    ),
                    (
                        "sess_1".to_owned(),
                        "call_1".to_owned(),
                        "edit".to_owned(),
                        Some(edited_arguments.clone()),
                        None,
                    ),
                ],
                "批准/拒绝不携带 arguments，编辑必须精确回传解析后的 JSON object 且 reason 为 None"
            );
            assert_eq!(state.cancel_calls, vec!["sess_1".to_owned()]);
        });

        let failing = FakeClient::new(|state| {
            state.approval_result = Err(http_status(409));
            state.cancel_result = Err(http_status(404));
        });
        assert_eq!(
            block_on(respond_approval(
                &failing, "sess_1", "call_1", "approve", None
            )),
            Err(ApprovalFailure::Conflict)
        );
        assert_eq!(
            block_on(cancel_turn(&failing, "sess_1")),
            Err(CancelFailure::NoActiveTurn)
        );
    }

    #[test]
    fn edit_approval_loads_arguments_validates_and_submits_parsed_object() {
        let (mut state, _turn) = awaiting_approval_state();
        assert_eq!(state.editing_tool_call_id(), None);
        assert_eq!(state.edit_draft(), None);
        assert_eq!(state.edit_error(), None);
        assert!(!state.begin_edit("missing"));

        assert!(state.begin_edit("call_1"));
        assert!(state.is_editing("call_1"));
        assert_eq!(state.editing_tool_call_id(), Some("call_1"));
        assert_eq!(
            state.edit_draft(),
            Some(r#"{"path":"a.txt"}"#),
            "进入编辑态带入工具卡原始 arguments"
        );
        assert_eq!(state.edit_error(), None);

        let edited_text = r#"{"path":"b.txt","options":{"force":true},"label":"编辑"}"#;
        assert!(state.set_edit_draft(edited_text));
        assert!(state.begin_edit("call_1"), "重复点击同一张卡保持草稿");
        assert_eq!(state.edit_draft(), Some(edited_text));

        // 编辑一张卡时，同一张卡不能绕过编辑流程直接批准/拒绝，也不能重复走通用审批。
        assert!(
            state
                .begin_approval("call_1", ApprovalDecision::Approve)
                .is_none()
        );
        assert!(
            state
                .begin_approval("call_1", ApprovalDecision::Reject)
                .is_none()
        );
        assert!(
            state
                .begin_approval("call_1", ApprovalDecision::Edit)
                .is_none()
        );
        assert_eq!(
            state.tool_cards()[0].approval_state(),
            ToolApprovalState::Idle
        );

        let edited = serde_json::json!({
            "path": "b.txt",
            "options": { "force": true },
            "label": "编辑"
        });
        let request = state
            .begin_edit_approval("call_1")
            .expect("合法 JSON object 生成编辑令牌");
        assert_eq!(request.session_id(), "sess_1");
        assert_eq!(request.tool_call_id(), "call_1");
        assert_eq!(request.decision(), ApprovalDecision::Edit);
        assert_eq!(request.decision().as_str(), "edit");
        assert_eq!(request.arguments(), Some(&edited));
        assert_eq!(
            state.tool_cards()[0].approval_state(),
            ToolApprovalState::Submitting(ApprovalDecision::Edit)
        );
        assert_eq!(
            state.editing_tool_call_id(),
            Some("call_1"),
            "提交中保留编辑草稿，等待结果"
        );

        // 提交中防重入；输入框与取消按钮同样不可用。
        assert!(state.begin_edit_approval("call_1").is_none());
        assert!(!state.set_edit_draft("{}"));
        assert!(!state.cancel_edit());
        assert_eq!(
            state.tool_cards()[0].approval_state(),
            ToolApprovalState::Submitting(ApprovalDecision::Edit)
        );

        // fake client 精确收到 ("edit", Some(Value), None)。
        let fake = FakeClient::default();
        assert_eq!(
            block_on(respond_approval(
                &fake,
                request.session_id(),
                request.tool_call_id(),
                request.decision().as_str(),
                request.arguments().cloned(),
            )),
            Ok(())
        );
        fake.read(|state| {
            assert_eq!(
                state.approval_calls,
                vec![(
                    "sess_1".to_owned(),
                    "call_1".to_owned(),
                    "edit".to_owned(),
                    Some(edited.clone()),
                    None,
                )]
            );
        });

        assert!(state.apply_approval(&request, Ok(())));
        assert_eq!(
            state.tool_cards()[0].approval_state(),
            ToolApprovalState::Submitted(ApprovalDecision::Edit)
        );
        assert_eq!(
            state.tool_cards()[0].status(),
            ToolCallStatus::AwaitingApproval,
            "审批提交成功仍等待 tool_result，不伪造工具执行完成"
        );
        assert_eq!(state.editing_tool_call_id(), None, "成功提交清空编辑态");
        assert_eq!(state.edit_draft(), None);
        assert_eq!(state.edit_error(), None);
        assert!(state.begin_edit_approval("call_1").is_none());
        assert!(
            !state.apply_approval(&request, Ok(())),
            "旧令牌不能重复生效"
        );
    }

    #[test]
    fn edit_approval_rejects_invalid_json_and_non_objects_without_requests() {
        let (mut state, _turn) = awaiting_approval_state();
        let fake = FakeClient::default();
        assert!(state.begin_edit("call_1"));

        let cases = [
            (
                "{not json",
                ApprovalEditError::InvalidJson,
                Msg::ChatApprovalInvalidJson,
            ),
            (
                "",
                ApprovalEditError::InvalidJson,
                Msg::ChatApprovalInvalidJson,
            ),
            (
                "[1,2,3]",
                ApprovalEditError::NotObject,
                Msg::ChatApprovalObjectRequired,
            ),
            (
                "\"text\"",
                ApprovalEditError::NotObject,
                Msg::ChatApprovalObjectRequired,
            ),
            (
                "42",
                ApprovalEditError::NotObject,
                Msg::ChatApprovalObjectRequired,
            ),
            (
                "null",
                ApprovalEditError::NotObject,
                Msg::ChatApprovalObjectRequired,
            ),
            (
                "true",
                ApprovalEditError::NotObject,
                Msg::ChatApprovalObjectRequired,
            ),
        ];
        for (draft, expected_error, expected_message) in cases {
            assert!(state.set_edit_draft(draft));
            let submitted = state.begin_edit_approval("call_1");
            // 模拟界面路径：只有状态机给出令牌时才会调用 client。非法草稿不应产生令牌。
            if let Some(request) = &submitted {
                let _ = block_on(respond_approval(
                    &fake,
                    request.session_id(),
                    request.tool_call_id(),
                    request.decision().as_str(),
                    request.arguments().cloned(),
                ));
            }
            assert!(submitted.is_none(), "非法草稿不得生成请求令牌: {draft}");
            assert_eq!(state.edit_error(), Some(expected_error), "{draft}");
            assert_eq!(expected_error.message(), expected_message);
            assert_eq!(
                state.edit_draft(),
                Some(draft),
                "非法草稿保留在输入框中供修正"
            );
            assert_eq!(
                state.tool_cards()[0].approval_state(),
                ToolApprovalState::Idle,
                "本地校验失败不改变审批状态: {draft}"
            );

            assert!(state.set_edit_draft(r#"{"path":"fixed.txt"}"#));
            assert_eq!(state.edit_error(), None, "修改草稿清除本地校验错误");
        }

        fake.read(|state| {
            assert!(
                state.approval_calls.is_empty(),
                "非法 JSON / 非 object 在本地拒绝，不调用 client"
            );
        });

        assert!(state.set_edit_draft(r#"{"path":"fixed.txt"}"#));
        let request = state
            .begin_edit_approval("call_1")
            .expect("修正为 JSON object 后可以提交");
        assert_eq!(
            request.arguments(),
            Some(&serde_json::json!({"path":"fixed.txt"}))
        );
        assert_eq!(
            state.tool_cards()[0].approval_state(),
            ToolApprovalState::Submitting(ApprovalDecision::Edit)
        );
    }

    #[test]
    fn edit_approval_failure_keeps_draft_and_retry_succeeds() {
        let (mut state, _turn) = awaiting_approval_state();
        assert!(state.begin_edit("call_1"));
        let edited = r#"{"path":"b.txt","mode":"edit"}"#;
        assert!(state.set_edit_draft(edited));

        for (failure, message) in [
            (
                ApprovalFailure::Unauthenticated,
                Msg::ChatApprovalUnauthenticated,
            ),
            (ApprovalFailure::NotFound, Msg::ChatApprovalNotFound),
            (ApprovalFailure::Conflict, Msg::ChatApprovalConflict),
            (ApprovalFailure::Other, Msg::ChatApprovalFailed),
        ] {
            let request = state.begin_edit_approval("call_1").expect("重试令牌");
            assert!(state.apply_approval(&request, Err(failure)));
            let card = &state.tool_cards()[0];
            assert_eq!(card.status(), ToolCallStatus::AwaitingApproval);
            assert_eq!(
                card.approval_state(),
                ToolApprovalState::Failed {
                    decision: ApprovalDecision::Edit,
                    failure
                }
            );
            assert!(card.can_respond(), "失败后保持可重试");
            assert_eq!(failure.message(), message);
            assert_eq!(
                state.editing_tool_call_id(),
                Some("call_1"),
                "失败保留编辑态"
            );
            assert_eq!(state.edit_draft(), Some(edited), "失败保留编辑文本");
            assert_eq!(
                state.edit_error(),
                None,
                "服务端错误由 Failed 状态展示，不重复报本地 JSON 错"
            );
            assert!(
                !state.apply_approval(&request, Ok(())),
                "失败后的旧令牌不能覆盖可重试状态"
            );
        }

        let retry = state.begin_edit_approval("call_1").expect("失败后原样重试");
        assert_eq!(
            retry.arguments(),
            Some(&serde_json::json!({"path":"b.txt","mode":"edit"}))
        );
        assert!(state.apply_approval(&retry, Ok(())));
        assert_eq!(
            state.tool_cards()[0].approval_state(),
            ToolApprovalState::Submitted(ApprovalDecision::Edit)
        );
        assert_eq!(state.editing_tool_call_id(), None);
        assert_eq!(state.edit_draft(), None);
    }

    #[test]
    fn edit_state_is_single_card_and_clears_on_cancel_session_turn_and_tool_result() {
        // 两张等待审批卡：一次只允许编辑一张，取消后另一张带入自己的 arguments。
        let (mut state, turn) = awaiting_approval_state();
        assert!(state.apply_stream_event(
            &turn,
            &approval_event(3, "turn_1:3", "call_2", "write_file", r#"{"path":"b.txt"}"#),
        ));
        assert_eq!(state.tool_cards().len(), 2);
        assert!(state.begin_edit("call_1"));
        assert!(
            !state.begin_edit("call_2"),
            "已有编辑卡时不能同时编辑另一张"
        );
        assert_eq!(state.edit_draft(), Some(r#"{"path":"a.txt"}"#));

        assert!(state.cancel_edit());
        assert_eq!(state.editing_tool_call_id(), None);
        assert_eq!(state.edit_draft(), None);
        assert!(!state.cancel_edit());
        assert!(state.begin_edit("call_2"));
        assert_eq!(state.edit_draft(), Some(r#"{"path":"b.txt"}"#));
        assert!(state.set_edit_draft(r#"{"path":"c.txt"}"#));

        // 切换会话清空编辑态与工具卡。
        assert!(state.select("sess_2"));
        assert_eq!(state.editing_tool_call_id(), None);
        assert_eq!(state.edit_draft(), None);
        assert_eq!(state.edit_error(), None);
        assert!(state.tool_cards().is_empty());

        // 同一会话重新加载消息同样清空编辑态。
        let (mut state, _turn) = awaiting_approval_state();
        assert!(state.begin_edit("call_1"));
        assert!(state.set_edit_draft(r#"{"path":"draft.txt"}"#));
        let reload = state.begin_message_load().expect("重新加载令牌");
        assert_eq!(state.editing_tool_call_id(), None);
        assert_eq!(state.edit_draft(), None);
        assert!(state.apply_message_load(&reload, Ok(Vec::new())));

        // 最终响应清空编辑态；随后开始的新回合也没有旧编辑态。
        let (mut state, turn) = awaiting_approval_state();
        assert!(state.begin_edit("call_1"));
        assert!(state.set_edit_draft("[1,2]"));
        assert!(state.apply_turn(&turn, Ok(turn_result("completed", Vec::new(), None))));
        assert_eq!(state.editing_tool_call_id(), None);
        assert_eq!(state.edit_draft(), None);
        assert_eq!(state.edit_error(), None);
        assert!(state.begin_turn().is_some(), "最终响应后可以开始新回合");
        assert_eq!(state.editing_tool_call_id(), None);
        assert_eq!(state.edit_draft(), None);

        // tool_result 把正在编辑的卡推进出“等待审批”时，编辑态也随之清空。
        let (mut state, turn) = awaiting_approval_state();
        assert!(state.begin_edit("call_1"));
        assert!(state.set_edit_draft(r#"{"path":"x.txt"}"#));
        assert!(state.apply_stream_event(
            &turn,
            &tool_result_event(3, "turn_1:3", "call_1", "read_file", "ok", Some(false)),
        ));
        assert_eq!(state.tool_cards()[0].status(), ToolCallStatus::Succeeded);
        assert_eq!(state.editing_tool_call_id(), None);
        assert_eq!(state.edit_draft(), None);

        // 进入编辑会清除该卡上一次批准/拒绝失败的状态，重新带入原始 arguments。
        let (mut state, _turn) = awaiting_approval_state();
        let approve = state
            .begin_approval("call_1", ApprovalDecision::Approve)
            .expect("批准令牌");
        assert!(state.apply_approval(&approve, Err(ApprovalFailure::NotFound)));
        assert!(matches!(
            state.tool_cards()[0].approval_state(),
            ToolApprovalState::Failed { .. }
        ));
        assert!(state.begin_edit("call_1"));
        assert_eq!(
            state.tool_cards()[0].approval_state(),
            ToolApprovalState::Idle
        );
        assert_eq!(state.edit_draft(), Some(r#"{"path":"a.txt"}"#));
    }

    #[test]
    fn cancel_request_blocks_reentry_and_failures_restore_the_button() {
        let cases = [
            (http_status(401), CancelFailure::Unauthenticated),
            (http_status(404), CancelFailure::NoActiveTurn),
            (http_status(409), CancelFailure::NoActiveTurn),
            (http_status(500), CancelFailure::Other),
            (
                ClientError::Transport {
                    kind: chiron_client::TransportErrorKind::Connect,
                    message: "offline".to_owned(),
                },
                CancelFailure::Other,
            ),
        ];
        for (error, expected) in cases {
            let (mut state, _turn) = generating_state();
            assert!(state.can_cancel());
            assert!(!state.is_cancelling());
            assert_eq!(state.cancel_error(), None);
            let request = state.begin_cancel().expect("停止令牌");
            assert_eq!(request.session_id(), "sess_1");
            assert!(state.is_cancelling());
            assert!(!state.can_cancel(), "停止中按钮禁用");
            assert!(
                state.begin_cancel().is_none(),
                "重复点击不得再次调用 cancel_turn"
            );
            assert!(state.is_generating(), "请求停止不结束生成状态");

            let failure = CancelFailure::from_client_error(&error);
            assert_eq!(failure, expected);
            assert!(state.apply_cancel(&request, Err(failure)));
            assert!(!state.is_cancelling(), "失败后恢复停止按钮");
            assert!(state.can_cancel());
            assert_eq!(state.cancel_error(), Some(failure));
            assert_eq!(
                state.cancel_error().map(CancelFailure::message),
                Some(expected.message())
            );
            assert!(state.is_generating(), "失败后仍等待 run_turn 最终结果");
            assert_eq!(state.reply_error(), None, "停止失败不伪装成回复失败");

            // 失败后重试成功：进入已提交，继续等待最终响应。
            let retry = state.begin_cancel().expect("重试停止");
            assert_eq!(state.cancel_error(), None, "重试清除旧错误");
            assert!(state.apply_cancel(&retry, Ok(())));
            assert!(state.is_cancelling());
            assert!(!state.can_cancel());
            assert!(state.begin_cancel().is_none());
            assert_eq!(state.cancel_error(), None);
            assert!(!state.apply_cancel(&retry, Ok(())), "旧令牌不能重复生效");
            assert!(
                !state.apply_cancel(&request, Err(expected)),
                "旧失败结果不能覆盖已提交状态"
            );
        }
    }

    #[test]
    fn stopped_turn_finishes_through_the_existing_cancelled_retry_path() {
        let (mut state, turn) = generating_state();
        assert!(state.apply_stream_event(
            &turn,
            &tool_call_event(1, "turn_1:1", "call_1", "read_file", "{}"),
        ));
        let request = state.begin_cancel().expect("停止令牌");
        assert!(state.apply_cancel(&request, Ok(())));
        assert!(
            state.is_cancelling(),
            "cancel_turn 成功只表示请求已接受，仍等 run_turn"
        );
        assert!(state.is_generating());
        assert!(state.apply_turn(&turn, Ok(turn_result("cancelled", Vec::new(), None))));
        assert!(!state.is_generating());
        assert!(!state.is_cancelling());
        assert!(!state.can_cancel());
        assert_eq!(state.cancel_error(), None);
        assert!(state.tool_cards().is_empty());
        assert_eq!(state.reply_error(), Some(ReplyFailure::Cancelled));
        assert_eq!(
            state.reply_error().map(ReplyFailure::message),
            Some(Msg::ChatReplyCancelled)
        );
        let retry = state.begin_reply_retry().expect("取消后仍可重试回复");
        assert_eq!(retry.session_id(), "sess_1");
        assert_eq!(state.streaming_draft(), Some(""));
    }

    #[test]
    fn stale_session_and_turn_tool_events_and_actions_are_ignored() {
        let (mut state, old_turn) = awaiting_approval_state();
        let old_approval = state
            .begin_approval("call_1", ApprovalDecision::Approve)
            .expect("旧审批令牌");
        let old_cancel = state.begin_cancel().expect("旧停止令牌");
        assert_eq!(state.tool_cards().len(), 1);

        // 旧回合：先通过最终响应结束当前回合，再用重试令牌生成新回合。
        assert!(state.apply_turn(&old_turn, Err(ReplyFailure::Failed)));
        assert!(state.tool_cards().is_empty());
        assert!(!state.is_cancelling());
        assert_eq!(state.cancel_error(), None);
        assert!(!state.apply_stream_event(
            &old_turn,
            &tool_call_event(3, "turn_1:3", "call_late", "late", "{}"),
        ));
        assert!(!state.apply_approval(&old_approval, Ok(())));
        assert!(!state.apply_cancel(&old_cancel, Ok(())));

        let retry = state.begin_reply_retry().expect("新回合");
        assert!(state.apply_stream_event(
            &retry,
            &tool_call_event(1, "retry:1", "call_retry", "read_file", "{}"),
        ));
        assert!(!state.apply_stream_event(
            &old_turn,
            &tool_call_event(2, "turn_1:2", "call_old", "old_tool", "{}"),
        ));
        assert_eq!(state.tool_cards().len(), 1);
        assert_eq!(state.tool_cards()[0].id(), "call_retry");
        assert!(!state.apply_approval(&old_approval, Ok(())));
        assert!(
            !state.apply_cancel(&old_cancel, Ok(())),
            "旧回合的取消令牌不得写入新回合"
        );

        // 当前回合的审批/停止令牌在切换会话后全部失效，临时状态清空。
        assert!(
            state
                .begin_approval("call_retry", ApprovalDecision::Approve)
                .is_none(),
            "call_retry 没有 approval 事件，不能审批"
        );
        assert!(state.apply_stream_event(
            &retry,
            &approval_event(2, "retry:2", "call_retry", "read_file", "{}"),
        ));
        let pending = state
            .begin_approval("call_retry", ApprovalDecision::Approve)
            .expect("当前审批令牌");
        let pending_cancel = state.begin_cancel().expect("当前停止令牌");
        assert!(state.select("sess_2"));
        assert!(state.tool_cards().is_empty());
        assert!(!state.is_generating());
        assert!(!state.is_cancelling());
        assert!(!state.can_cancel());
        assert_eq!(state.cancel_error(), None);
        assert!(!state.apply_approval(&pending, Ok(())));
        assert!(!state.apply_cancel(&pending_cancel, Ok(())));
        assert!(!state.apply_stream_event(
            &retry,
            &tool_call_event(4, "retry:4", "call_late", "late", "{}"),
        ));
        assert!(state.tool_cards().is_empty());
    }

    #[test]
    fn failed_and_cancelled_turns_clear_temporary_tool_and_approval_state() {
        let outcomes = [
            (
                Ok(turn_result("failed", Vec::new(), Some("provider down"))),
                Some(ReplyFailure::Failed),
            ),
            (
                Ok(turn_result("cancelled", Vec::new(), None)),
                Some(ReplyFailure::Cancelled),
            ),
            (
                Err(ReplyFailure::from_client_error(&http_status(503))),
                Some(ReplyFailure::Failed),
            ),
        ];
        for (outcome, expected_error) in outcomes {
            let (mut state, turn) = awaiting_approval_state();
            let request = state
                .begin_approval("call_1", ApprovalDecision::Approve)
                .expect("审批令牌");
            assert!(state.apply_approval(&request, Err(ApprovalFailure::Other)));
            assert_eq!(state.tool_cards().len(), 1);
            let cancel = state.begin_cancel().expect("停止令牌");
            assert!(state.apply_cancel(&cancel, Err(CancelFailure::Other)));
            assert!(state.apply_turn(&turn, outcome));
            assert!(!state.is_generating());
            assert!(
                state.tool_cards().is_empty(),
                "最终响应必须清空临时工具卡与审批状态"
            );
            assert!(!state.is_cancelling());
            assert_eq!(state.cancel_error(), None, "最终响应清除停止错误");
            assert!(
                !state.apply_approval(&request, Ok(())),
                "旧审批令牌不得在回合结束后生效"
            );
            assert!(
                !state.apply_cancel(&cancel, Ok(())),
                "旧停止令牌不得在回合结束后生效"
            );
            assert_eq!(state.reply_error(), expected_error);
        }
    }

    #[test]
    fn hydration_new_session_and_reload_clear_tool_cards_approval_and_cancel_state() {
        // 重新 hydration：清空工具卡、审批与停止状态。
        let (mut state, _turn) = awaiting_approval_state();
        let _ = state.begin_approval("call_1", ApprovalDecision::Approve);
        state.apply_hydration(HydrationOutcome::Ready {
            user: owner(),
            sessions: vec![session("sess_1", "First chat", 1_700_000_000_000)],
        });
        assert!(state.tool_cards().is_empty());
        assert!(!state.is_generating());
        assert!(!state.is_cancelling());
        assert!(!state.can_cancel());
        assert_eq!(state.cancel_error(), None);

        // 新建会话：清空工具卡、审批与停止状态。
        let (mut state, _turn) = awaiting_approval_state();
        let cancel = state.begin_cancel().expect("停止令牌");
        assert!(state.apply_cancel(&cancel, Err(CancelFailure::Other)));
        assert!(state.begin_create());
        state.apply_create(CreateOutcome::Created {
            summary: session("sess_new", "New chat", 1_700_000_600_000),
            refreshed: Err(ChatFailure::Other),
        });
        assert!(state.tool_cards().is_empty());
        assert!(!state.is_generating());
        assert!(!state.is_cancelling());
        assert!(!state.can_cancel());
        assert_eq!(state.cancel_error(), None);

        // 同一会话重新加载转录：推进代数，清空工具卡、审批与停止状态。
        let (mut state, _turn) = awaiting_approval_state();
        let cancel = state.begin_cancel().expect("停止令牌");
        assert!(state.apply_cancel(&cancel, Err(CancelFailure::Other)));
        assert_eq!(state.cancel_error(), Some(CancelFailure::Other));
        let reload = state.begin_message_load().expect("重新加载");
        assert!(state.tool_cards().is_empty());
        assert!(!state.is_cancelling());
        assert!(!state.can_cancel());
        assert_eq!(state.cancel_error(), None, "重新加载清空停止错误");
        assert!(!state.apply_cancel(&cancel, Ok(())));
        assert!(state.apply_message_load(&reload, Ok(Vec::new())));
        assert!(state.tool_cards().is_empty());
    }

    fn state_with_usage(input_tokens: u64, output_tokens: u64) -> ChatState {
        let mut state = loaded_state();
        let turn = state.begin_turn().expect("开始回合");
        assert!(state.apply_turn(
            &turn,
            Ok(usage_turn_result(
                "completed",
                input_tokens,
                output_tokens,
                None
            )),
        ));
        assert_eq!(
            state.usage(),
            Some(&TokenUsage {
                input_tokens,
                output_tokens
            })
        );
        state
    }

    #[test]
    fn completed_turn_saves_final_usage_without_touching_messages() {
        let fake = FakeClient::new(|state| {
            state.turn_result = Ok(TurnResult {
                turn_id: "turn_usage".to_owned(),
                status: "completed".to_owned(),
                messages: vec![message(
                    "msg_reply",
                    "sess_1",
                    4,
                    "assistant",
                    "Auto reply",
                    1_700_000_200_000,
                )],
                input_tokens: 137,
                output_tokens: 421,
                error: None,
            });
        });
        let (mut state, turn) = generating_state();
        assert_eq!(state.usage(), None, "生成期间不显示上一回合或半截用量");
        let before = state.messages().to_vec();

        let outcome = block_on(run_turn(&fake, "sess_1"));
        assert!(state.apply_turn(&turn, outcome));
        assert_eq!(
            state.usage(),
            Some(&TokenUsage {
                input_tokens: 137,
                output_tokens: 421
            })
        );
        assert_eq!(state.reply_error(), None);
        assert_eq!(&state.messages()[..before.len()], &before[..]);
        let reply = state.messages().last().expect("最终回复");
        assert_eq!(reply.id, "msg_reply");
        assert_eq!(reply.content, "Auto reply");
        assert!(
            state.messages().iter().all(|message| {
                !message.content.contains("137")
                    && !message.content.contains("421")
                    && !message.content.contains("Token")
            }),
            "用量只保存在独立状态，不追加到消息内容"
        );
    }

    #[test]
    fn completed_turn_with_zero_usage_is_still_saved() {
        let mut state = loaded_state();
        let turn = state.begin_turn().expect("开始回合");
        assert!(state.apply_turn(&turn, Ok(usage_turn_result("completed", 0, 0, None)),));
        assert_eq!(
            state.usage(),
            Some(&TokenUsage {
                input_tokens: 0,
                output_tokens: 0
            })
        );
        assert_eq!(
            state.usage().expect("零用量仍应存在").label(Lang::EnUs),
            "Token usage: 0 Input / 0 Output"
        );
    }

    #[test]
    fn terminal_turn_results_keep_reported_usage_and_client_errors_leave_none() {
        for (status, error, expected_reply, input_tokens, output_tokens) in [
            (
                "failed",
                Some("provider down"),
                Some(ReplyFailure::Failed),
                7,
                8,
            ),
            ("failed", None, Some(ReplyFailure::Failed), 9, 10),
            ("cancelled", None, Some(ReplyFailure::Cancelled), 11, 12),
            (
                "completed",
                Some("error after partial output"),
                Some(ReplyFailure::Failed),
                13,
                14,
            ),
        ] {
            let mut state = loaded_state();
            let turn = state.begin_turn().expect("开始回合");
            assert!(state.apply_turn(
                &turn,
                Ok(usage_turn_result(
                    status,
                    input_tokens,
                    output_tokens,
                    error
                )),
            ));
            assert_eq!(state.reply_error(), expected_reply, "{status}/{error:?}");
            assert_eq!(
                state.usage(),
                Some(&TokenUsage {
                    input_tokens,
                    output_tokens
                }),
                "{status}/{error:?} 的最终响应用量应保留"
            );
        }

        let mut state = state_with_usage(137, 421);
        let turn = state.begin_turn().expect("新回合");
        assert_eq!(state.usage(), None);
        assert!(state.apply_turn(&turn, Err(ReplyFailure::Failed)));
        assert_eq!(state.usage(), None, "客户端错误没有权威用量");
        assert_eq!(state.reply_error(), Some(ReplyFailure::Failed));
    }

    #[test]
    fn sse_usage_events_are_ignored_until_the_final_turn_response() {
        let (mut state, turn) = generating_state();
        assert!(!state.apply_stream_event(
            &turn,
            &raw_event(
                r#"{"id":"turn_1:usage","seq":1,"type":"usage","data":{"input_tokens":999,"output_tokens":888}}"#,
            ),
        ));
        assert_eq!(state.usage(), None);
        assert!(state.is_generating());
        assert_eq!(state.reply_error(), None);
        assert_eq!(state.messages().len(), 3);

        assert!(state.apply_turn(&turn, Ok(usage_turn_result("completed", 137, 421, None)),));
        assert_eq!(
            state.usage(),
            Some(&TokenUsage {
                input_tokens: 137,
                output_tokens: 421
            }),
            "权威数字来自最终 TurnResult 而不是 SSE usage"
        );
    }

    #[test]
    fn new_turn_and_retry_clear_previous_usage_until_a_new_final_result_arrives() {
        let mut state = state_with_usage(137, 421);
        let turn = state.begin_turn().expect("新回合");
        assert_eq!(state.usage(), None, "新 run_turn 开始后旧用量立即清除");
        assert!(state.apply_turn(&turn, Ok(usage_turn_result("completed", 5, 6, None)),));
        assert_eq!(
            state.usage(),
            Some(&TokenUsage {
                input_tokens: 5,
                output_tokens: 6
            })
        );

        let failed = state.begin_turn().expect("失败回合");
        assert_eq!(state.usage(), None);
        assert!(state.apply_turn(
            &failed,
            Ok(usage_turn_result("failed", 9, 10, Some("provider down"))),
        ));
        assert_eq!(state.reply_error(), Some(ReplyFailure::Failed));
        assert_eq!(
            state.usage(),
            Some(&TokenUsage {
                input_tokens: 9,
                output_tokens: 10
            })
        );

        let retry = state.begin_reply_retry().expect("重试回复");
        assert_eq!(state.usage(), None, "重试开始后失败回合的已保存用量清除");
        assert!(state.apply_turn(&retry, Ok(usage_turn_result("completed", 7, 8, None)),));
        assert_eq!(
            state.usage(),
            Some(&TokenUsage {
                input_tokens: 7,
                output_tokens: 8
            })
        );

        assert!(
            !state.apply_turn(&turn, Ok(usage_turn_result("completed", 137, 421, None)),),
            "旧回合的迟到结果不得覆盖新回合用量"
        );
        assert_eq!(
            state.usage(),
            Some(&TokenUsage {
                input_tokens: 7,
                output_tokens: 8
            })
        );
    }

    #[test]
    fn usage_clears_on_session_switch_create_hydration_and_reload() {
        let mut state = state_with_usage(137, 421);
        assert!(state.select("sess_2"));
        assert_eq!(state.usage(), None, "切换会话清除用量");

        let mut state = state_with_usage(137, 421);
        assert!(state.begin_create());
        state.apply_create(CreateOutcome::Created {
            summary: session("sess_new", "New chat", 1_700_000_600_000),
            refreshed: Ok(vec![session("sess_new", "New chat", 1_700_000_600_000)]),
        });
        assert_eq!(state.selected_id(), Some("sess_new"));
        assert_eq!(state.usage(), None, "新建会话成功并切换后清除用量");

        let mut state = state_with_usage(137, 421);
        state.apply_hydration(HydrationOutcome::Ready {
            user: owner(),
            sessions: vec![session("sess_1", "First chat", 1_700_000_000_000)],
        });
        assert_eq!(state.usage(), None, "hydration 成功清除用量");

        let mut state = state_with_usage(137, 421);
        state.apply_hydration(HydrationOutcome::Failed {
            user: Some(owner()),
            failure: ChatFailure::Other,
        });
        assert_eq!(state.usage(), None, "hydration 失败清除用量");

        let mut state = state_with_usage(137, 421);
        state.begin_hydration();
        assert_eq!(state.usage(), None, "重新 hydration 开始时清除用量");

        let mut state = state_with_usage(137, 421);
        let reload = state.begin_message_load().expect("重新加载");
        assert_eq!(state.usage(), None, "重新加载消息开始时清除用量");
        assert!(state.apply_message_load(&reload, Ok(Vec::new())));
        assert_eq!(state.usage(), None);
    }

    #[test]
    fn usage_label_is_localized_and_contains_actual_input_and_output_numbers() {
        let usage = TokenUsage {
            input_tokens: 137,
            output_tokens: 421,
        };
        assert_eq!(usage.label(Lang::ZhCn), "Token 用量: 137 输入 / 421 输出");
        assert_eq!(
            usage.label(Lang::EnUs),
            "Token usage: 137 Input / 421 Output"
        );
        assert_eq!(
            usage.label(Lang::Ar),
            "استخدام الرموز: 137 الإدخال / 421 الإخراج"
        );
        for lang in Lang::ALL {
            let label = usage.label(*lang);
            assert!(label.contains(&usage.input_tokens.to_string()));
            assert!(label.contains(&usage.output_tokens.to_string()));
        }
    }

    #[test]
    fn history_rows_skip_blank_assistant_tool_bubbles_and_pair_results_in_order() {
        let messages = vec![
            message("u1", "sess_1", 1, "user", "run tools", 1_000),
            assistant_message(
                "a1",
                2,
                "  \n ",
                vec![
                    tool_call("call_list", "list_files", r#"{"path":".","depth":2}"#),
                    tool_call(
                        "call_read",
                        "read_file",
                        r#"{"path":"notes/read-target.txt"}"#,
                    ),
                ],
            ),
            tool_message("t1", 3, Some("call_list"), "listing", Some(false)),
            tool_message("t2", 4, Some("call_read"), "read failed", Some(true)),
            message("a2", "sess_1", 5, "assistant", "final answer", 5_000),
        ];
        let rows = history_rows(&messages);
        assert_eq!(rows.len(), 4);
        assert_eq!(rows[0], HistoryRow::Message(&messages[0]));
        let HistoryRow::ToolCall(list) = &rows[1] else {
            panic!("expected a list_files history tool card");
        };
        assert_eq!(list.id, "call_list");
        assert_eq!(list.name, "list_files");
        assert_eq!(list.arguments, r#"{"path":".","depth":2}"#);
        assert_eq!(list.status(), HistoryToolStatus::Succeeded);
        assert_eq!(list.status().message(), Msg::ChatToolSucceeded);
        let list_result = list.result().expect("paired list_files result");
        assert_eq!(list_result.content, "listing");
        assert_eq!(list_result.is_error, Some(false));

        let HistoryRow::ToolCall(read) = &rows[2] else {
            panic!("expected a read_file history tool card");
        };
        assert_eq!(read.id, "call_read");
        assert_eq!(read.name, "read_file");
        assert_eq!(read.arguments, r#"{"path":"notes/read-target.txt"}"#);
        assert_eq!(read.status(), HistoryToolStatus::Failed);
        assert_eq!(read.status().message(), Msg::ChatToolFailed);
        let read_result = read.result().expect("paired read_file result");
        assert_eq!(read_result.content, "read failed");
        assert_eq!(read_result.is_error, Some(true));
        assert_eq!(rows[3], HistoryRow::Message(&messages[4]));
        assert!(
            rows.iter().all(|row| !matches!(
                row,
                HistoryRow::Message(message) if message.id == "a1"
            )),
            "blank assistant content with tool_calls must not render as an empty bubble"
        );
        assert!(
            rows.iter().all(|row| !matches!(
                row,
                HistoryRow::Message(message) if message.role == "tool"
            )),
            "paired tool results must not render as standalone tool bubbles"
        );
    }

    #[test]
    fn history_rows_keep_assistant_text_before_tool_cards() {
        let messages = vec![
            assistant_message(
                "a1",
                1,
                "I will check the file",
                vec![tool_call("call_1", "read_file", "{}")],
            ),
            tool_message("t1", 2, Some("call_1"), "file contents", Some(false)),
        ];
        let rows = history_rows(&messages);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0], HistoryRow::Message(&messages[0]));
        let HistoryRow::ToolCall(call) = &rows[1] else {
            panic!("expected a history tool card after the assistant text");
        };
        assert_eq!(call.name, "read_file");
        assert_eq!(
            call.result().map(|result| result.content.as_str()),
            Some("file contents")
        );
    }

    #[test]
    fn history_rows_mark_unmatched_calls_incomplete_and_keep_orphan_tools() {
        let messages = vec![
            assistant_message("a1", 1, "", vec![tool_call("call_missing", "search", "{}")]),
            tool_message("t_orphan", 2, Some("other"), "orphan result", Some(false)),
            tool_message("t_legacy", 3, None, "legacy tool output", None),
            tool_message("t_blank_id", 4, Some("  "), "blank id output", Some(true)),
            message("u1", "sess_1", 5, "user", "next turn", 5_000),
        ];
        let rows = history_rows(&messages);
        assert_eq!(rows.len(), 5);
        let HistoryRow::ToolCall(call) = &rows[0] else {
            panic!("expected a history tool card for the unmatched call");
        };
        assert!(call.result().is_none());
        assert_eq!(call.status(), HistoryToolStatus::Incomplete);
        assert_eq!(call.status().message(), Msg::ChatToolIncomplete);
        for (row, message) in rows[1..].iter().zip(&messages[1..]) {
            assert_eq!(row, &HistoryRow::Message(message));
        }
    }

    #[test]
    fn history_rows_do_not_cross_turns_for_duplicate_tool_call_ids() {
        let messages = vec![
            assistant_message(
                "a1",
                1,
                "",
                vec![tool_call("call_dup", "echo", r#"{"turn":1}"#)],
            ),
            tool_message("t1", 2, Some("call_dup"), "first result", Some(false)),
            message("u2", "sess_1", 3, "user", "again", 3_000),
            assistant_message(
                "a2",
                4,
                "",
                vec![tool_call("call_dup", "echo", r#"{"turn":2}"#)],
            ),
            tool_message("t2", 5, Some("call_dup"), "second result", Some(true)),
            tool_message("t3", 6, Some("call_dup"), "extra result", None),
        ];
        let rows = history_rows(&messages);
        assert_eq!(rows.len(), 4);
        let HistoryRow::ToolCall(first) = &rows[0] else {
            panic!("expected the first tool card");
        };
        assert_eq!(first.name, "echo");
        assert_eq!(first.arguments, r#"{"turn":1}"#);
        assert_eq!(
            first.result().map(|result| result.content.as_str()),
            Some("first result")
        );
        assert_eq!(first.status(), HistoryToolStatus::Succeeded);
        assert_eq!(rows[1], HistoryRow::Message(&messages[2]));
        let HistoryRow::ToolCall(second) = &rows[2] else {
            panic!("expected the second tool card");
        };
        assert_eq!(second.arguments, r#"{"turn":2}"#);
        assert_eq!(
            second.result().map(|result| result.content.as_str()),
            Some("second result")
        );
        assert_eq!(second.status(), HistoryToolStatus::Failed);
        assert_eq!(
            rows[3],
            HistoryRow::Message(&messages[5]),
            "an extra duplicate result stays an orphan tool bubble"
        );

        // 上一回合缺少结果的调用不能吞掉下一回合同 id 调用的结果。
        let messages = vec![
            assistant_message("a_old", 1, "", vec![tool_call("shared", "echo", "{}")]),
            message("u2", "sess_1", 2, "user", "next turn", 2_000),
            assistant_message("a_new", 3, "", vec![tool_call("shared", "echo", "{}")]),
            tool_message("t_new", 4, Some("shared"), "new turn result", Some(false)),
        ];
        let rows = history_rows(&messages);
        assert_eq!(rows.len(), 3);
        let HistoryRow::ToolCall(old) = &rows[0] else {
            panic!("expected the unmatched old tool card");
        };
        assert!(old.result().is_none());
        assert_eq!(old.status(), HistoryToolStatus::Incomplete);
        assert_eq!(rows[1], HistoryRow::Message(&messages[1]));
        let HistoryRow::ToolCall(new) = &rows[2] else {
            panic!("expected the new tool card");
        };
        assert_eq!(
            new.result().map(|result| result.content.as_str()),
            Some("new turn result")
        );
    }

    #[test]
    fn history_rows_consume_each_tool_result_once_in_call_order() {
        let messages = vec![
            assistant_message(
                "a1",
                1,
                "",
                vec![
                    tool_call("dup", "echo", r#"{"n":1}"#),
                    tool_call("dup", "echo", r#"{"n":2}"#),
                ],
            ),
            tool_message("t1", 2, Some("dup"), "one", Some(false)),
            tool_message("t2", 3, Some("dup"), "two", Some(true)),
            tool_message("t3", 4, Some("dup"), "three", None),
        ];
        let rows = history_rows(&messages);
        assert_eq!(rows.len(), 3);
        let HistoryRow::ToolCall(first) = &rows[0] else {
            panic!("expected the first duplicate-id tool card");
        };
        assert_eq!(first.arguments, r#"{"n":1}"#);
        assert_eq!(
            first.result().map(|result| result.content.as_str()),
            Some("one")
        );
        assert_eq!(first.status(), HistoryToolStatus::Succeeded);
        let HistoryRow::ToolCall(second) = &rows[1] else {
            panic!("expected the second duplicate-id tool card");
        };
        assert_eq!(second.arguments, r#"{"n":2}"#);
        assert_eq!(
            second.result().map(|result| result.content.as_str()),
            Some("two")
        );
        assert_eq!(second.status(), HistoryToolStatus::Failed);
        assert_eq!(rows[2], HistoryRow::Message(&messages[3]));
    }

    #[test]
    fn history_rows_keep_plain_and_legacy_transcripts_unchanged() {
        let messages = vec![
            message("u1", "sess_1", 1, "user", "hello", 1_000),
            message("a1", "sess_1", 2, "assistant", "hi", 2_000),
            message("a2", "sess_1", 3, "assistant", "", 3_000),
            tool_message("t1", 4, None, "legacy tool", None),
            message("s1", "sess_1", 5, "system", "sys", 5_000),
            message("x1", "sess_1", 6, "custom", "custom", 6_000),
        ];
        let rows = history_rows(&messages);
        assert_eq!(rows.len(), messages.len());
        for (row, message) in rows.iter().zip(&messages) {
            assert_eq!(row, &HistoryRow::Message(message));
        }
    }

    #[test]
    fn history_rows_show_paired_result_without_error_flag_as_succeeded() {
        let messages = vec![
            assistant_message("a1", 1, "", vec![tool_call("call_old", "legacy", "{}")]),
            tool_message("t1", 2, Some("call_old"), "legacy result", None),
        ];
        let rows = history_rows(&messages);
        assert_eq!(rows.len(), 1);
        let HistoryRow::ToolCall(call) = &rows[0] else {
            panic!("expected a legacy paired tool card");
        };
        assert_eq!(call.status(), HistoryToolStatus::Succeeded);
        assert_eq!(call.result().and_then(|result| result.is_error), None);
    }

    #[test]
    fn clear_authentication_discards_user_sessions_messages_and_draft() {
        let mut state = ChatState::new();
        state.apply_hydration(HydrationOutcome::Ready {
            user: owner(),
            sessions: vec![session("sess-1", "First", 10)],
        });
        state.set_draft("draft that must not survive sign-out");
        assert!(state.user().is_some());
        assert_eq!(state.selected_id(), Some("sess-1"));

        state.clear_authentication();

        assert_eq!(state.phase(), &ChatPhase::Static);
        assert!(state.user().is_none());
        assert!(state.sessions().is_empty());
        assert_eq!(state.selected_id(), None);
        assert!(state.selected_session().is_none());
        assert!(state.messages().is_empty());
        assert_eq!(state.message_phase(), &MessagePhase::Idle);
        assert!(state.draft().is_empty());
        assert!(state.usage().is_none());
        assert!(!state.is_sending());
        assert!(!state.is_generating());
        assert!(state.tool_cards().is_empty());
    }

    #[test]
    fn rename_sends_trimmed_title_and_uses_the_real_server_summary() {
        let mut state = ready_state();

        assert!(state.begin_rename("sess_2"));
        assert_eq!(state.renaming_session_id(), Some("sess_2"));
        assert_eq!(state.rename_draft(), Some("Second chat"));
        assert!(!state.begin_rename("sess_1"));
        assert!(state.is_session_operation_active());

        assert!(state.set_rename_draft("  Renamed  "));
        let request = state.begin_rename_submit().expect("重命名令牌");
        assert_eq!(request.session_id(), "sess_2");
        assert_eq!(request.title(), "Renamed");
        assert!(state.is_rename_submitting());
        assert!(state.begin_rename_submit().is_none());
        assert_eq!(state.rename_error(), None);

        let server = session("sess_2", "Server title", 1_700_000_999_000);
        assert!(state.apply_rename(&request, Ok(server.clone())));
        assert!(!state.apply_rename(&request, Ok(server.clone())));
        assert_eq!(state.sessions()[1], server);
        assert_eq!(state.selected_id(), Some("sess_1"));
        assert_eq!(state.renaming_session_id(), None);
        assert!(!state.is_session_operation_active());
    }

    #[test]
    fn rename_validates_titles_locally_without_consuming_a_request() {
        let mut state = ready_state();
        assert!(state.begin_rename("sess_2"));

        assert!(state.set_rename_draft("   "));
        assert!(state.begin_rename_submit().is_none());
        assert_eq!(state.rename_error(), Some(SessionActionFailure::EmptyTitle));
        assert!(!state.is_rename_submitting());

        let too_long = "x".repeat(SESSION_TITLE_MAX_CHARS + 1);
        assert!(state.set_rename_draft(too_long));
        assert!(state.begin_rename_submit().is_none());
        assert_eq!(
            state.rename_error(),
            Some(SessionActionFailure::TitleTooLong)
        );
        assert!(!state.is_rename_submitting());

        let boundary = "y".repeat(SESSION_TITLE_MAX_CHARS);
        assert!(state.set_rename_draft(format!("  {boundary}  ")));
        let request = state.begin_rename_submit().expect("上限标题可提交");
        assert_eq!(request.title(), boundary);
    }

    #[test]
    fn rename_failure_keeps_draft_and_mismatched_response_is_rejected() {
        let mut state = ready_state();
        assert!(state.begin_rename("sess_2"));
        assert!(state.set_rename_draft("Retry title"));
        let request = state.begin_rename_submit().expect("重命名令牌");

        assert!(state.apply_rename(&request, Err(SessionActionFailure::Forbidden)));
        assert_eq!(state.rename_error(), Some(SessionActionFailure::Forbidden));
        assert_eq!(state.rename_draft(), Some("Retry title"));
        assert!(!state.is_rename_submitting());
        assert_eq!(state.sessions()[1].title, "Second chat");

        assert!(state.set_rename_draft("Another title"));
        assert_eq!(state.rename_error(), None);
        let retry = state.begin_rename_submit().expect("重试令牌");
        assert!(!state.apply_rename(&request, Ok(session("sess_2", "stale response", 2))));
        assert!(state.apply_rename(&retry, Ok(session("sess_other", "wrong session", 2))));
        assert_eq!(state.rename_error(), Some(SessionActionFailure::Other));
        assert_eq!(state.rename_draft(), Some("Another title"));
        assert_eq!(state.sessions()[1].title, "Second chat");
    }

    #[test]
    fn session_mutations_are_invalidated_by_auth_reset_and_hydration() {
        let mut state = ready_state();
        assert!(state.begin_rename("sess_2"));
        let _ = state.set_rename_draft("Renamed");
        let rename = state.begin_rename_submit().expect("重命名令牌");
        state.clear_authentication();
        assert!(!state.apply_rename(&rename, Ok(session("sess_2", "late", 1))));
        assert!(state.sessions().is_empty());
        assert_eq!(state.renaming_session_id(), None);

        let mut state = ready_state();
        assert!(state.begin_delete("sess_2"));
        let delete = state.begin_delete_submit().expect("删除令牌");
        state.begin_hydration();
        assert!(!state.apply_delete(&delete, Ok(())));
        assert_eq!(state.sessions().len(), 2);
        assert_eq!(state.deleting_session_id(), None);
    }

    #[test]
    fn delete_requires_confirmation_and_blocks_duplicate_submit() {
        let mut state = loaded_state();
        assert!(!state.begin_delete("missing"));
        assert!(state.begin_delete("sess_1"));
        assert_eq!(state.deleting_session_id(), Some("sess_1"));
        assert!(state.is_session_operation_active());
        assert!(!state.begin_delete("sess_2"));
        assert!(!state.begin_rename("sess_2"));
        assert!(!state.begin_create());

        let request = state.begin_delete_submit().expect("删除令牌");
        assert_eq!(request.session_id(), "sess_1");
        assert!(state.is_delete_submitting());
        assert!(state.begin_delete_submit().is_none());
        assert!(!state.cancel_delete());
    }

    #[test]
    fn deleting_the_selected_session_is_blocked_while_sending_or_generating() {
        let mut state = loaded_state();
        state.set_draft("hello");
        let send = state.begin_send().expect("发送令牌");
        assert!(state.is_sending());
        assert!(!state.is_delete_blocked_for_session("sess_2"));
        assert!(!state.can_delete_session("sess_1"));
        assert!(!state.begin_delete("sess_1"));
        assert!(state.begin_delete("sess_2"));
        assert!(state.cancel_delete());

        assert_eq!(send.session_id(), "sess_1");
        assert!(state.apply_send(
            &send,
            Ok(message(
                "msg_new",
                "sess_1",
                3,
                "user",
                "hello",
                1_700_000_100_000
            ))
        ));
        let turn = state.begin_turn().expect("回合令牌");
        assert!(state.is_generating());
        assert!(state.is_delete_blocked_for_session("sess_1"));
        assert!(!state.begin_delete("sess_1"));
        assert!(state.begin_delete("sess_2"));
        assert!(state.apply_turn(&turn, Ok(turn_result("completed", vec![], None))));
    }

    #[test]
    fn delete_failure_keeps_confirmation_and_success_of_current_selects_neighbor() {
        let mut state = loaded_state();
        let stale_load = state.begin_message_load().expect("旧消息加载令牌");
        assert!(state.begin_delete("sess_1"));
        let failed = state.begin_delete_submit().expect("删除令牌");
        assert!(state.apply_delete(&failed, Err(SessionActionFailure::Conflict)));
        assert_eq!(state.delete_error(), Some(SessionActionFailure::Conflict));
        assert_eq!(state.deleting_session_id(), Some("sess_1"));
        assert!(!state.is_delete_submitting());
        assert_eq!(state.sessions().len(), 2);
        assert_eq!(state.selected_id(), Some("sess_1"));

        let retry = state.begin_delete_submit().expect("重试令牌");
        assert!(state.apply_delete(&retry, Ok(())));
        assert!(!state.apply_delete(&retry, Ok(())));
        assert_eq!(state.sessions().len(), 1);
        assert_eq!(state.sessions()[0].id, "sess_2");
        assert_eq!(state.selected_id(), Some("sess_2"));
        assert_eq!(state.message_phase(), &MessagePhase::Loading);
        assert!(state.messages().is_empty());
        assert!(state.usage().is_none());
        assert!(!state.apply_message_load(&stale_load, Ok(vec![])));
        assert_eq!(state.deleting_session_id(), None);
    }

    #[test]
    fn deleting_a_non_selected_or_last_session_preserves_or_clears_selection() {
        let mut state = loaded_state();
        let transcript = state.messages().to_vec();
        assert!(state.begin_delete("sess_2"));
        let request = state.begin_delete_submit().expect("删除令牌");
        assert!(state.apply_delete(&request, Ok(())));
        assert_eq!(state.selected_id(), Some("sess_1"));
        assert_eq!(state.messages(), transcript.as_slice());
        assert_eq!(state.message_phase(), &MessagePhase::Ready);

        assert!(state.begin_delete("sess_1"));
        let request = state.begin_delete_submit().expect("删除令牌");
        assert!(state.apply_delete(&request, Ok(())));
        assert!(state.sessions().is_empty());
        assert_eq!(state.selected_id(), None);
        assert_eq!(state.message_phase(), &MessagePhase::Idle);
        assert!(state.messages().is_empty());
    }

    #[test]
    fn selected_delete_blocks_sending_and_new_creation_but_rename_does_not() {
        let mut state = loaded_state();
        state.set_draft("draft");
        assert!(state.can_send());
        assert!(state.begin_delete("sess_1"));
        assert!(!state.can_send());
        assert!(state.begin_send().is_none());
        assert!(state.begin_turn().is_none());
        assert!(!state.begin_create());
        assert!(state.cancel_delete());
        assert!(state.can_send());

        assert!(state.begin_rename("sess_2"));
        assert!(state.can_send());
        assert!(state.begin_send().is_some());
    }

    #[test]
    fn session_action_failures_map_statuses_and_three_language_messages() {
        assert_eq!(
            SessionActionFailure::from_client_error(&http_status(400)),
            SessionActionFailure::TitleRejected
        );
        assert_eq!(
            SessionActionFailure::from_client_error(&http_status(401)),
            SessionActionFailure::Unauthenticated
        );
        assert_eq!(
            SessionActionFailure::from_client_error(&http_status(403)),
            SessionActionFailure::Forbidden
        );
        assert_eq!(
            SessionActionFailure::from_client_error(&http_status(404)),
            SessionActionFailure::NotFound
        );
        assert_eq!(
            SessionActionFailure::from_client_error(&http_status(409)),
            SessionActionFailure::Conflict
        );
        assert_eq!(
            SessionActionFailure::from_client_error(&fake_unsupported()),
            SessionActionFailure::Unsupported
        );
        assert_eq!(
            SessionActionFailure::from_client_error(&http_error()),
            SessionActionFailure::Other
        );
        assert_eq!(
            SessionActionFailure::EmptyTitle.message(),
            Msg::ChatSessionTitleEmpty
        );
        assert_eq!(
            SessionActionFailure::TitleTooLong.message(),
            Msg::ChatSessionTitleTooLong
        );
        assert_eq!(
            SessionActionFailure::TitleRejected.message(),
            Msg::ChatSessionTitleRejected
        );
        assert_eq!(
            SessionActionFailure::Forbidden.message(),
            Msg::ChatSessionForbidden
        );
        assert_eq!(
            SessionActionFailure::NotFound.message(),
            Msg::ChatSessionNotFound
        );
        assert_eq!(
            SessionActionFailure::Conflict.message(),
            Msg::ChatSessionConflict
        );
        assert_eq!(
            SessionActionFailure::Other.message(),
            Msg::ChatSessionActionFailed
        );
        assert_eq!(
            SessionActionFailure::Unauthenticated.message(),
            Msg::ChatAuthRequired
        );
        assert_eq!(
            SessionActionFailure::Unsupported.message(),
            Msg::ChatUnavailable
        );
    }

    #[test]
    fn rename_and_delete_wrappers_call_the_real_client_methods() {
        let fake = FakeClient::new(|state| {
            state.rename_result = Ok(session("sess_2", "Server title", 44));
            state.delete_result = Err(http_status(403));
        });

        let renamed =
            block_on(rename_session(&fake, "sess_2", "  Server title  ")).expect("重命名成功");
        assert_eq!(renamed.title, "Server title");
        assert_eq!(
            block_on(delete_session(&fake, "sess_2")),
            Err(SessionActionFailure::Forbidden)
        );
        fake.read(|state| {
            assert_eq!(
                state.rename_calls,
                vec![("sess_2".to_owned(), "  Server title  ".to_owned())]
            );
            assert_eq!(state.delete_calls, vec!["sess_2".to_owned()]);
        });
    }

    #[test]
    fn session_list_refresh_replaces_only_the_list_and_preserves_the_transcript() {
        let mut state = loaded_state();
        state.set_draft("keep this draft");
        let selected = state.selected_id().map(str::to_owned);
        let transcript = state.messages().to_vec();
        let message_phase = *state.message_phase();
        let fresh = vec![
            session("sess_agent", "Agent run", 1_700_000_900_000),
            session("sess_1", "First chat", 1_700_000_000_000),
            session("sess_2", "Second chat", 1_700_000_200_000),
        ];

        let request = state
            .begin_session_list_refresh()
            .expect("ready chat can refresh sessions");
        assert!(state.apply_session_list_refresh(&request, Ok(fresh.clone())));

        assert_eq!(state.sessions(), fresh.as_slice());
        assert_eq!(state.selected_id(), selected.as_deref());
        assert_eq!(state.messages(), transcript.as_slice());
        assert_eq!(state.message_phase(), &message_phase);
        assert_eq!(state.draft(), "keep this draft");
        assert_eq!(state.user(), Some(&owner()));
    }

    #[test]
    fn session_list_refresh_requires_ready_and_discards_stale_or_invalidated_results() {
        let mut state = ready_state();
        let first = state
            .begin_session_list_refresh()
            .expect("first refresh token");
        let second = state
            .begin_session_list_refresh()
            .expect("second refresh token");
        assert!(
            !state.apply_session_list_refresh(&first, Ok(vec![session("sess_stale", "Stale", 1)]))
        );
        assert!(state.apply_session_list_refresh(&second, Ok(vec![session("sess_new", "New", 2)])));
        assert_eq!(state.sessions().len(), 1);
        assert_eq!(state.sessions()[0].id, "sess_new");

        // Switching sessions does not invalidate an independent list refresh.
        let request = state.begin_session_list_refresh().expect("refresh token");
        assert!(state.select("sess_new"));
        assert!(
            state.apply_session_list_refresh(&request, Ok(vec![session("sess_new", "New", 2)]))
        );

        state.begin_hydration();
        assert!(state.begin_session_list_refresh().is_none());
        state.apply_hydration(HydrationOutcome::Ready {
            user: owner(),
            sessions: vec![session("sess_after_hydration", "Hydrated", 3)],
        });
        assert!(
            !state.apply_session_list_refresh(&request, Ok(vec![session("sess_old", "Old", 1)]))
        );

        let request = state.begin_session_list_refresh().expect("refresh token");
        state.clear_authentication();
        assert!(
            !state.apply_session_list_refresh(&request, Ok(vec![session("sess_old", "Old", 1)]))
        );
    }

    #[test]
    fn session_list_refresh_does_not_overwrite_newer_session_mutations_and_keeps_old_list_on_error()
    {
        let mut state = loaded_state();
        let before = state.sessions().to_vec();
        let request = state.begin_session_list_refresh().expect("refresh token");
        assert!(state.apply_session_list_refresh(&request, Err(ChatFailure::Other)));
        assert_eq!(state.sessions(), before.as_slice());
        assert_eq!(state.messages().len(), 2);

        let request = state.begin_session_list_refresh().expect("refresh token");
        assert!(state.begin_rename("sess_2"));
        assert!(state.set_rename_draft("Renamed on server"));
        let rename = state.begin_rename_submit().expect("rename token");
        let renamed = session("sess_2", "Renamed on server", 44);
        assert!(state.apply_rename(&rename, Ok(renamed.clone())));
        assert!(!state.apply_session_list_refresh(
            &request,
            Ok(vec![session("sess_2", "Old title from stale list", 2)])
        ));
        assert_eq!(state.sessions()[1], renamed);
    }

    #[test]
    fn failed_session_mutation_does_not_discard_an_in_flight_list_refresh() {
        let mut state = loaded_state();
        let refresh = state.begin_session_list_refresh().expect("refresh token");
        assert!(state.begin_rename("sess_2"));
        assert!(state.set_rename_draft("Will fail"));
        let rename = state.begin_rename_submit().expect("rename token");
        assert!(state.apply_rename(&rename, Err(SessionActionFailure::Forbidden)));

        let refreshed = vec![
            session("sess_agent", "Agent run", 3),
            session("sess_1", "First chat", 1),
            session("sess_2", "Second chat", 2),
        ];
        assert!(state.apply_session_list_refresh(&refresh, Ok(refreshed.clone())));
        assert_eq!(state.sessions(), refreshed.as_slice());
        assert_eq!(state.rename_error(), Some(SessionActionFailure::Forbidden));
    }

    #[test]
    fn session_list_refresh_future_uses_the_real_client_and_maps_auth_failure() {
        let fake = FakeClient::new(|state| {
            state.sessions_result = Ok(vec![
                session("sess_agent", "Agent run", 1_700_000_900_000),
                session("sess_1", "First chat", 1_700_000_000_000),
            ]);
        });
        let sessions = block_on(refresh_sessions(&fake)).expect("first page");
        assert_eq!(sessions.len(), 2);
        assert_eq!(sessions[0].id, "sess_agent");
        fake.read(|state| assert_eq!(state.list_calls, 1));

        let expired = FakeClient::new(|state| {
            state.sessions_result = Err(ClientError::Unauthenticated("expired".to_owned()));
        });
        assert_eq!(
            block_on(refresh_sessions(&expired)),
            Err(ChatFailure::Unauthenticated)
        );
    }

    #[test]
    fn attachment_upload_success_then_send_passes_ids_and_clears_the_queue() {
        let fake = FakeClient::new(|state| {
            state.upload_attachment_result = Ok(uploaded_attachment("att_1", "sess_1"));
            let mut sent = message("msg_3", "sess_1", 3, "user", "hello", 1_700_000_100_000);
            sent.attachments = vec![attachment_meta("att_1", "text/plain", 5)];
            state.send_result = Ok(sent);
        });
        let mut state = loaded_state();
        assert!(state.can_attach());
        let ticket = state
            .begin_attachment_upload("notes.txt", "text/plain", b"hello".to_vec())
            .expect("本地校验通过");
        assert_eq!(state.pending_attachments().len(), 1);
        assert!(state.has_uploading_attachments());
        assert!(!state.can_send(), "上传未完成时不发送");
        assert!(state.begin_send().is_none());

        // The real upload future goes through the typed client method and the fake records it.
        let outcome = block_on(chat_attachments::upload_attachment(&fake, &ticket));
        assert!(outcome.is_ok());
        assert_eq!(
            state.apply_attachment_upload(&ticket, outcome),
            AttachmentUploadOutcome::Applied
        );
        assert!(!state.has_uploading_attachments());
        assert_eq!(state.failed_attachment_count(), 0);
        assert_eq!(
            state
                .pending_attachments()
                .first()
                .and_then(PendingAttachment::attachment_id),
            Some("att_1")
        );
        let calls = fake.read(|state| state.upload_attachment_calls.clone());
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0, "sess_1");
        assert_eq!(calls[0].1.filename, "notes.txt");
        assert_eq!(calls[0].1.media_type, "text/plain");
        assert_eq!(calls[0].1.data_base64, "aGVsbG8=");

        // A pure attachment message may be sent with empty text.
        assert!(state.can_send());
        let request = state.begin_send().expect("纯附件发送令牌");
        assert_eq!(request.content(), "");
        assert_eq!(request.attachment_ids(), &["att_1".to_owned()]);
        assert!(
            !state.remove_attachment(ticket.key()),
            "发送中不允许移除附件"
        );
        let sent = block_on(send_message_with_attachments(
            &fake,
            request.session_id(),
            request.content(),
            request.attachment_ids(),
        ));
        assert!(state.apply_send(&request, sent));
        assert!(state.pending_attachments().is_empty());
        assert_eq!(state.messages().last().unwrap().attachments.len(), 1);
        assert_eq!(
            fake.read(|state| state.send_with_attachments_calls.clone()),
            vec![("sess_1".to_owned(), String::new(), vec!["att_1".to_owned()])]
        );
    }

    #[test]
    fn failed_attachment_does_not_block_text_and_is_explicitly_not_sent() {
        let mut state = loaded_state();
        let ticket = state
            .begin_attachment_upload("notes.txt", "text/plain", b"hello".to_vec())
            .expect("队列接受");
        assert_eq!(
            state.apply_attachment_upload(&ticket, Err(AttachmentFailure::Other)),
            AttachmentUploadOutcome::Applied
        );
        assert_eq!(state.failed_attachment_count(), 1);
        assert!(!state.can_send(), "没有文字且附件失败时不可发送");
        assert_eq!(
            state.pending_attachments()[0].phase,
            chat_attachments::PendingAttachmentPhase::Failed(AttachmentFailure::Other)
        );
        assert!(state.pending_attachments()[0].is_failed());

        state.set_draft("only the text");
        assert!(state.can_send(), "附件失败不阻止纯文本发送");
        let request = state.begin_send().expect("纯文本发送令牌");
        assert!(request.attachment_ids().is_empty());
        assert_eq!(
            state.pending_attachments().len(),
            1,
            "发送完成前仍显示失败条目"
        );

        let sent = message(
            "msg_text",
            "sess_1",
            3,
            "user",
            "only the text",
            1_700_000_100_000,
        );
        assert!(state.apply_send(&request, Ok(sent)));
        assert!(
            state.pending_attachments().is_empty(),
            "发送成功后清理失败附件；它们没有被附带发送"
        );
    }

    #[test]
    fn retrying_an_upload_advances_the_token_and_ignores_old_results() {
        let fake = FakeClient::new(|state| {
            state.upload_attachment_result = Ok(uploaded_attachment("att_new", "sess_1"));
        });
        let mut state = loaded_state();
        let first = state
            .begin_attachment_upload("notes.txt", "text/plain", b"hello".to_vec())
            .expect("队列接受");
        assert_eq!(
            state.apply_attachment_upload(&first, Err(AttachmentFailure::Other)),
            AttachmentUploadOutcome::Applied
        );
        assert_eq!(state.failed_attachment_count(), 1);

        let retry = state
            .retry_attachment_upload(first.key())
            .expect("失败条目可重试");
        assert_eq!(retry.key(), first.key());
        assert_ne!(retry.token(), first.token());
        assert!(state.has_uploading_attachments());
        assert!(
            state.retry_attachment_upload(first.key()).is_none(),
            "重试中不能重复重试"
        );

        let late = uploaded_attachment("att_old", "sess_1");
        assert_eq!(
            state.apply_attachment_upload(&first, Ok(late.clone())),
            AttachmentUploadOutcome::Orphan(late),
            "旧 token 的迟到成功结果只作为孤儿清理"
        );
        assert!(state.has_uploading_attachments());

        let outcome = block_on(chat_attachments::upload_attachment(&fake, &retry));
        assert_eq!(
            state.apply_attachment_upload(&retry, outcome),
            AttachmentUploadOutcome::Applied
        );
        assert_eq!(state.failed_attachment_count(), 0);
        assert_eq!(
            state
                .pending_attachments()
                .first()
                .and_then(PendingAttachment::attachment_id),
            Some("att_new")
        );
    }

    #[test]
    fn attachment_limits_and_bad_types_are_rejected_locally() {
        let mut state = loaded_state();
        assert_eq!(
            state.begin_attachment_upload("page.html", "text/html", b"<p>x</p>".to_vec()),
            Err(AttachmentProblem::UnsupportedType)
        );
        assert_eq!(
            state.attachment_problem(),
            Some(AttachmentProblem::UnsupportedType)
        );
        assert!(state.pending_attachments().is_empty());

        assert_eq!(
            state.begin_attachment_upload(
                "big.txt",
                "text/plain",
                vec![b'a'; chiron_client::ATTACHMENT_MAX_BYTES + 1]
            ),
            Err(AttachmentProblem::TooLarge)
        );
        assert_eq!(
            state.begin_attachment_upload("fake.json", "application/json", b"{oops".to_vec()),
            Err(AttachmentProblem::UnsupportedType)
        );
        assert_eq!(
            state
                .begin_attachment_upload("x.txt", "text/plain", b"ok".to_vec())
                .is_ok(),
            true
        );
        assert_eq!(state.attachment_problem(), None, "成功的添加会清除提示");

        // Fill the remaining 7 slots; the 9th file is rejected by the count limit.
        for index in 1..chiron_client::ATTACHMENTS_MAX_PER_MESSAGE {
            assert!(
                state
                    .begin_attachment_upload(
                        &format!("file{index}.txt"),
                        "text/plain",
                        b"ok".to_vec()
                    )
                    .is_ok()
            );
        }
        assert_eq!(state.pending_attachments().len(), 8);
        assert!(!state.can_attach());
        assert_eq!(
            state.begin_attachment_upload("extra.txt", "text/plain", b"ok".to_vec()),
            Err(AttachmentProblem::TooMany)
        );
        assert_eq!(state.pending_attachments().len(), 8);

        // Total-size limit: 1 MiB exactly is allowed, one more byte is not.
        let mut total = loaded_state();
        let half = vec![b'a'; chiron_client::ATTACHMENT_MAX_BYTES];
        assert!(
            total
                .begin_attachment_upload("a.txt", "text/plain", half.clone())
                .is_ok()
        );
        assert!(
            total
                .begin_attachment_upload("b.txt", "text/plain", half)
                .is_ok()
        );
        assert_eq!(
            total.begin_attachment_upload("c.txt", "text/plain", b"x".to_vec()),
            Err(AttachmentProblem::TotalTooLarge)
        );
    }

    #[test]
    fn switching_sessions_clears_pending_attachments_and_late_results_are_dropped() {
        let mut state = loaded_state();
        let ready = state
            .begin_attachment_upload("ready.txt", "text/plain", b"hello".to_vec())
            .expect("队列接受");
        assert_eq!(
            state.apply_attachment_upload(&ready, Ok(uploaded_attachment("att_ready", "sess_1"))),
            AttachmentUploadOutcome::Applied
        );
        let inflight = state
            .begin_attachment_upload("inflight.txt", "text/plain", b"world".to_vec())
            .expect("队列接受");

        assert!(state.select("sess_2"));
        assert_eq!(state.selected_id(), Some("sess_2"));
        assert!(state.pending_attachments().is_empty());
        assert_eq!(
            state.take_orphaned_attachments(),
            vec![AttachmentOrphan {
                session_id: "sess_1".to_owned(),
                attachment_id: "att_ready".to_owned(),
            }]
        );

        // The in-flight upload for the old session finishes late: ignore for state, surface orphan.
        let late = uploaded_attachment("att_late", "sess_1");
        assert_eq!(
            state.apply_attachment_upload(&inflight, Ok(late.clone())),
            AttachmentUploadOutcome::Orphan(late)
        );
        assert!(state.pending_attachments().is_empty());
        assert!(state.take_orphaned_attachments().is_empty());
        assert_eq!(
            state.apply_attachment_upload(&inflight, Err(AttachmentFailure::Other)),
            AttachmentUploadOutcome::Stale
        );
        assert!(
            state
                .begin_attachment_upload("late.txt", "text/plain", b"x".to_vec())
                .is_err(),
            "新会话的消息仍在校验加载前不允许添加附件"
        );

        // Logout clears everything, including uploaded-but-unbound ids for cleanup.
        let request = state.begin_message_load().expect("sess_2 加载");
        assert!(state.apply_message_load(&request, Ok(Vec::new())));
        let queued = state
            .begin_attachment_upload("logout.txt", "text/plain", b"bye".to_vec())
            .expect("sess_2 就绪后可添加");
        assert_eq!(
            state.apply_attachment_upload(&queued, Ok(uploaded_attachment("att_logout", "sess_2"))),
            AttachmentUploadOutcome::Applied
        );
        state.clear_authentication();
        assert!(state.pending_attachments().is_empty());
        assert_eq!(state.attachment_problem(), None);
        assert_eq!(
            state.take_orphaned_attachments(),
            vec![AttachmentOrphan {
                session_id: "sess_2".to_owned(),
                attachment_id: "att_logout".to_owned(),
            }]
        );
    }

    #[test]
    fn attachment_upload_401_is_classified_as_unauthenticated() {
        let fake = FakeClient::new(|state| {
            state.upload_attachment_result =
                Err(ClientError::Unauthenticated("token expired".to_owned()));
        });
        let mut state = loaded_state();
        let ticket = state
            .begin_attachment_upload("notes.txt", "text/plain", b"hello".to_vec())
            .expect("队列接受");
        let outcome = block_on(chat_attachments::upload_attachment(&fake, &ticket));
        assert_eq!(outcome, Err(AttachmentFailure::Unauthenticated));
        assert_eq!(
            state.apply_attachment_upload(&ticket, outcome),
            AttachmentUploadOutcome::Applied
        );
        assert_eq!(
            state.pending_attachments()[0].phase,
            chat_attachments::PendingAttachmentPhase::Failed(AttachmentFailure::Unauthenticated)
        );
        assert_eq!(
            AttachmentFailure::Unauthenticated.label(Lang::ZhCn),
            "登录已失效，请重新登录"
        );
        assert_eq!(state.failed_attachment_count(), 1);
    }

    #[test]
    fn history_attachment_metadata_is_kept_and_real_content_loads_through_the_fake() {
        let png = {
            let mut bytes = vec![0u8; 45];
            bytes[..8].copy_from_slice(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]);
            bytes[8..12].copy_from_slice(&[0, 0, 0, 13]);
            bytes[12..16].copy_from_slice(b"IHDR");
            bytes[33..45]
                .copy_from_slice(&[0, 0, 0, 0, b'I', b'E', b'N', b'D', 0xAE, 0x42, 0x60, 0x82]);
            bytes
        };
        let fake = FakeClient::new(|state| {
            state.attachment_content_result = Ok(png.clone());
        });
        let mut user = message(
            "msg_1",
            "sess_1",
            1,
            "user",
            "see attached",
            1_700_000_000_000,
        );
        user.attachments = vec![
            attachment_meta("att_text", "text/plain", 5),
            attachment_meta("att_image", "image/png", png.len() as u64),
        ];
        let mut state = ready_state();
        let request = state.begin_message_load().expect("加载令牌");
        assert!(state.apply_message_load(
            &request,
            Ok(vec![
                user,
                message(
                    "msg_2",
                    "sess_1",
                    2,
                    "assistant",
                    "got it",
                    1_700_000_010_000
                ),
            ])
        ));
        assert_eq!(state.messages()[0].attachments.len(), 2);
        assert_eq!(state.messages()[0].attachments[0].media_type, "text/plain");
        assert!(state.messages()[0].attachments[0].is_text());
        assert!(state.messages()[0].attachments[1].is_image());
        assert!(state.messages()[1].attachments.is_empty());

        let mut cache = chat_attachments::AttachmentPreviewCache::default();
        cache.sync("sess_1", &state.messages()[0].attachments);
        let auto = cache.take_auto_requests("sess_1");
        assert_eq!(auto.len(), 1, "只有图片自动加载缩略图");
        assert_eq!(auto[0].attachment_id(), "att_image");
        let image = block_on(chat_attachments::download_attachment_content(
            &fake, &auto[0],
        ));
        assert_eq!(
            cache.apply_load(&auto[0], image),
            chat_attachments::AttachmentContentOutcome::Applied
        );
        assert_eq!(
            cache.entry("att_image").map(|entry| &entry.phase),
            Some(&chat_attachments::AttachmentContentPhase::Ready { data: png.clone() })
        );

        // Text is not fetched until expanded, then shows the real downloaded bytes.
        assert!(cache.toggle_expanded("sess_1", "att_text"));
        let text = cache
            .begin_load("sess_1", "att_text")
            .expect("文本加载令牌");
        let fake_text = FakeClient::new(|state| {
            state.attachment_content_result = Ok(b"hello".to_vec());
        });
        let bytes = block_on(chat_attachments::download_attachment_content(
            &fake_text, &text,
        ));
        assert_eq!(
            cache.apply_load(&text, bytes),
            chat_attachments::AttachmentContentOutcome::Applied
        );
        assert_eq!(
            cache.entry("att_text").map(|entry| &entry.phase),
            Some(&chat_attachments::AttachmentContentPhase::Ready {
                data: b"hello".to_vec()
            })
        );
        // Wrong content for the declared type is rejected instead of displayed.
        let mut bad = chat_attachments::AttachmentPreviewCache::default();
        bad.sync(
            "sess_1",
            &[attachment_meta("att_json", "application/json", 5)],
        );
        assert!(bad.toggle_expanded("sess_1", "att_json"));
        let json = bad.begin_load("sess_1", "att_json").expect("JSON 加载令牌");
        let fake_bad = FakeClient::new(|state| {
            state.attachment_content_result = Ok(b"hello".to_vec());
        });
        let bytes = block_on(chat_attachments::download_attachment_content(
            &fake_bad, &json,
        ));
        assert_eq!(
            bad.apply_load(&json, bytes),
            chat_attachments::AttachmentContentOutcome::Applied
        );
        assert!(matches!(
            bad.entry("att_json").map(|entry| &entry.phase),
            Some(chat_attachments::AttachmentContentPhase::Failed(
                AttachmentFailure::Invalid
            ))
        ));
        assert_eq!(fake.read(|state| state.attachment_content_calls.len()), 1);
        assert_eq!(
            fake.read(|state| state.attachment_content_calls[0].clone()),
            ("sess_1".to_owned(), "att_image".to_owned())
        );
    }
}
