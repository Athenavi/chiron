//! Agent 回合运行时：模型流 → `RunEvent` → 工具/审批 → 回灌续跑 → 唯一终态。
//!
//! # 事件映射
//!
//! 复用现有 `run_event` 的 15 种事件类型（无需扩展枚举）；`data` 的字段沿用旧引擎
//! 事件名称，便于网关与前端平滑消费，同时终态满足 `terminal` 族规则：
//!
//! | `type` | `data` |
//! | --- | --- |
//! | `text` | `content`：文本增量 |
//! | `thinking` | `content`：思考/推理增量（仅展示，不写入助手消息） |
//! | `tool_call` | `id`、`name`、`arguments`（模型生成的原始 JSON 文本） |
//! | `approval` | 与 `tool_call` 同形；发出后等待 [`ApprovalGate`] 的决定 |
//! | `tool_result` | `id`、`name`、`content`、`bytes`（`content` 的 UTF-8 字节数）；错误结果的 `content` 为 `{"error": ...}` 且带 `error: true` |
//! | `usage` | `input_tokens`、`output_tokens`：本次模型调用的增量 |
//! | `done` | `finish_reason`（若有）、`usage` 对象，以及扁平的 `input_tokens` / `output_tokens`（回合累计） |
//! | `cancelled` | 空对象 |
//! | `error` | `error` 对象（`error` 族载荷）与 `content`（同文案，兼容旧消费者） |
//!
//! `error` / `done` / `cancelled` 是终态；每次 [`AgentRuntime::run_turn`] 在事件接收端存活时
//! 恰好发出一个终态事件，且它是最后一个事件。所有事件带递增 `seq` 与 `{turn_id}:{seq}` 形式的 `id`。
//! 审批决定为 edit 时，内部/持久化的 assistant `tool_calls.arguments` 会同步替换为编辑后的参数；
//! 已发出的 `tool_call` 与 `approval` 事件仍保留模型原始参数作为审计记录。
//!
//! # 停止条件
//!
//! 模型一步里不再请求工具即正常完成。取消在等待 Provider、审批与工具执行期间生效；模型调用次数
//! 上限由 [`AgentRuntime::with_max_steps`] 设置（默认 [`config::DEFAULT_MAX_STEPS`]）。达到上限后，
//! 最后一个允许步请求的工具不会执行、不会请求审批，该步也不会写入事件或消息，回合以
//! `max_steps_exceeded` 错误终态结束。取消时尚未完成的工具调用不发出 `tool_result`，但
//! [`TurnOutcome::messages`] 会为它们补上 `{"error":"tool call cancelled"}` 错误工具消息，
//! 保持可直接继续对话。

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use futures_util::StreamExt;
use serde_json::{Map, Value};
use thiserror::Error;
use tokio::sync::mpsc;

use crate::approval::{ApprovalDecision, ToolApproval, truncate_utf8_to};
use crate::client::CancelHandle;
use crate::config;
use crate::error_payload::ErrorPayload;
use crate::event::{EventType, RunEvent};
use crate::provider::{
    Provider, ProviderError, ProviderEvent, ProviderMessage, ProviderRequest, ToolCall, Usage,
};
use crate::tool::ToolRegistry;

/// 审批门的异步结果。
pub type ApprovalFuture<'a> =
    Pin<Box<dyn Future<Output = Result<ToolApproval, ApprovalError>> + Send + 'a>>;

/// 等待审批的请求：会话 id 与模型请求的工具调用。
#[derive(Debug, Clone, PartialEq)]
pub struct ApprovalRequest {
    /// 发起本次审批的会话 id。
    pub session_id: String,
    /// 待审批的工具调用（含原始参数）。
    pub call: ToolCall,
}

/// 审批门自身失败（不是用户拒绝）。
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("{message}")]
pub struct ApprovalError {
    /// 失败原因。
    pub message: String,
}

impl ApprovalError {
    /// 用失败原因构造。
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

/// 审批门：接收待审批的工具调用，返回带决定（或拒绝理由）的 [`ToolApproval`]。
pub trait ApprovalGate: Send + Sync {
    /// 请求一次审批；实现方应回填请求里的 `session_id` 与 `tool_call.id`。
    ///
    /// 运行时先调用本方法（实现方应在此同步登记等待者），再发出 `approval` 事件，最后等待返回的未来。
    fn request_approval(&self, request: ApprovalRequest) -> ApprovalFuture<'_>;
}

/// 一个回合的输入。
#[derive(Debug, Clone, PartialEq)]
pub struct TurnRequest {
    /// 会话 id；用于审批请求与决定的绑定。
    pub session_id: String,
    /// 回合 id；用于拼出事件 id `{turn_id}:{seq}`。
    pub turn_id: String,
    /// 调用方给出的完整上下文（含本轮用户消息）；运行时会追加助手与工具消息。
    pub messages: Vec<ProviderMessage>,
}

/// 回合的终态类别。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TurnStatus {
    /// 模型不再请求工具，正常完成。
    Completed,
    /// 被 [`CancelHandle`] 取消。
    Cancelled,
    /// Provider 失败、流未结束或达到步数上限。
    Failed,
}

/// 回合结束后的结果。
#[derive(Debug, Clone, PartialEq)]
pub struct TurnOutcome {
    /// 终态类别。
    pub status: TurnStatus,
    /// 正常完成时 Provider 给出的结束原因。
    pub finish_reason: Option<String>,
    /// 本回合所有模型调用的累计用量。
    pub usage: Usage,
    /// 初始上下文加上本回合追加的助手/工具消息。
    pub messages: Vec<ProviderMessage>,
    /// 失败终态的 `error` 载荷。
    pub error: Option<ErrorPayload>,
}

/// 回合无法把事件送达接收端。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum RuntimeError {
    /// 事件接收端已关闭，终态事件无法发出。
    #[error("{}", config::ERR_EVENT_SINK_CLOSED)]
    EventSinkClosed,
}

/// 带审批门的 Agent 回合运行时。
pub struct AgentRuntime {
    provider: Arc<dyn Provider>,
    tools: Arc<ToolRegistry>,
    approvals: Arc<dyn ApprovalGate>,
    max_steps: usize,
}

impl AgentRuntime {
    /// 用 Provider、工具注册表与审批门构造；最大步数取 [`config::DEFAULT_MAX_STEPS`]。
    pub fn new(
        provider: Arc<dyn Provider>,
        tools: Arc<ToolRegistry>,
        approvals: Arc<dyn ApprovalGate>,
    ) -> Self {
        Self {
            provider,
            tools,
            approvals,
            max_steps: config::DEFAULT_MAX_STEPS,
        }
    }

    /// 设置单回合最多调用模型的次数；`0` 表示不调用模型、直接以 `max_steps_exceeded` 失败。
    pub fn with_max_steps(mut self, max_steps: usize) -> Self {
        self.max_steps = max_steps;
        self
    }

    /// 运行一个回合，把事件按顺序发送到 `events`，直到正常完成、取消或失败。
    ///
    /// 事件接收端存活时，最后一个事件恰好是 `done` / `cancelled` / `error` 之一。仅当接收端
    /// 已关闭导致事件无法送达时返回 [`RuntimeError::EventSinkClosed`]。
    pub async fn run_turn(
        &self,
        request: TurnRequest,
        events: &mpsc::Sender<RunEvent>,
        cancel: &CancelHandle,
    ) -> Result<TurnOutcome, RuntimeError> {
        let TurnRequest {
            session_id,
            turn_id,
            messages,
        } = request;
        let mut turn = TurnState {
            session_id,
            turn_id,
            messages,
            events,
            seq: 0,
            usage: Usage::default(),
        };
        let terminal = self.drive(&mut turn, cancel).await?;
        let (event_type, data) = terminal.event_type_and_data(turn.usage);
        let event = turn.next_event(event_type, data);
        events
            .send(event)
            .await
            .map_err(|_| RuntimeError::EventSinkClosed)?;
        let (status, finish_reason, error) = match terminal {
            Terminal::Done { finish_reason } => (TurnStatus::Completed, finish_reason, None),
            Terminal::Cancelled => (TurnStatus::Cancelled, None, None),
            Terminal::Failed(payload) => (TurnStatus::Failed, None, Some(payload)),
        };
        Ok(TurnOutcome {
            status,
            finish_reason,
            usage: turn.usage,
            messages: turn.messages,
            error,
        })
    }

    async fn drive(
        &self,
        turn: &mut TurnState<'_>,
        cancel: &CancelHandle,
    ) -> Result<Terminal, RuntimeError> {
        let definitions = self.tools.definitions();
        let mut steps = 0usize;
        loop {
            if cancel.is_cancelled() {
                return Ok(Terminal::Cancelled);
            }
            if steps >= self.max_steps {
                return Ok(Terminal::Failed(max_steps_failure(self.max_steps)));
            }
            steps += 1;

            let request = ProviderRequest {
                messages: turn.messages.clone(),
                tools: definitions.clone(),
            };
            let opened = tokio::select! {
                biased;
                _ = cancel.cancelled() => return Ok(Terminal::Cancelled),
                opened = self.provider.stream(request) => opened,
            };
            let mut stream = match opened {
                Ok(stream) => stream,
                Err(error) => return Ok(Terminal::Failed(provider_failure(&error))),
            };

            let mut text = String::new();
            let mut calls: Vec<ToolCall> = Vec::new();
            let mut finished: Option<(Option<String>, Usage)> = None;
            loop {
                let next = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => {
                        push_partial_assistant(&mut turn.messages, &mut text);
                        return Ok(Terminal::Cancelled);
                    }
                    next = stream.next() => next,
                };
                let Some(event) = next else { break };
                match event {
                    ProviderEvent::TextDelta(delta) => {
                        if delta.is_empty() {
                            continue;
                        }
                        let data =
                            event_data([(config::FIELD_CONTENT, Value::String(delta.clone()))]);
                        turn.emit(EventType::Text, data).await?;
                        text.push_str(&delta);
                    }
                    ProviderEvent::ThinkingDelta(delta) => {
                        if delta.is_empty() {
                            continue;
                        }
                        let data = event_data([(config::FIELD_CONTENT, Value::String(delta))]);
                        turn.emit(EventType::Thinking, data).await?;
                    }
                    ProviderEvent::ToolCall(call) => calls.push(call),
                    ProviderEvent::Finished {
                        finish_reason,
                        usage,
                    } => {
                        finished = Some((finish_reason, usage));
                        break;
                    }
                    ProviderEvent::Failed(error) => {
                        push_partial_assistant(&mut turn.messages, &mut text);
                        return Ok(Terminal::Failed(provider_failure(&error)));
                    }
                }
            }

            let Some((finish_reason, usage)) = finished else {
                push_partial_assistant(&mut turn.messages, &mut text);
                return Ok(Terminal::Failed(failure_payload(
                    config::CODE_PROVIDER_STREAM_INCOMPLETE,
                    config::ERR_PROVIDER_STREAM_INCOMPLETE,
                    false,
                )));
            };
            turn.usage.input_tokens += usage.input_tokens;
            turn.usage.output_tokens += usage.output_tokens;
            turn.emit(EventType::Usage, usage_data(usage)).await?;

            if calls.is_empty() {
                push_partial_assistant(&mut turn.messages, &mut text);
                return Ok(Terminal::Done { finish_reason });
            }
            if steps >= self.max_steps {
                return Ok(Terminal::Failed(max_steps_failure(self.max_steps)));
            }
            turn.messages.push(ProviderMessage::Assistant {
                content: std::mem::take(&mut text),
                tool_calls: calls.clone(),
            });
            for call in &calls {
                turn.emit(EventType::ToolCall, tool_call_data(call)).await?;
            }
            let mut index = 0;
            while index < calls.len() {
                if cancel.is_cancelled() {
                    cancel_pending_tools(&mut turn.messages, &calls[index..]);
                    return Ok(Terminal::Cancelled);
                }
                let call = &calls[index];
                let Some(outcome) = self.handle_tool_call(turn, call, cancel).await? else {
                    cancel_pending_tools(&mut turn.messages, &calls[index..]);
                    return Ok(Terminal::Cancelled);
                };
                turn.emit(EventType::ToolResult, tool_result_data(call, &outcome))
                    .await?;
                turn.messages.push(ProviderMessage::Tool {
                    tool_call_id: call.id.clone(),
                    content: outcome.content,
                    is_error: outcome.is_error,
                });
                index += 1;
            }
        }
    }

    /// 返回 `None` 表示等待期间被取消。
    async fn handle_tool_call(
        &self,
        turn: &mut TurnState<'_>,
        call: &ToolCall,
        cancel: &CancelHandle,
    ) -> Result<Option<ToolOutcome>, RuntimeError> {
        let name = call.name.as_str();
        let Some((tool, requires_approval)) = self.tools.resolve(name) else {
            return Ok(Some(ToolOutcome::error(format!("unknown tool: {name}"))));
        };
        let mut arguments = match serde_json::from_str::<Value>(&call.arguments) {
            Ok(Value::Object(arguments)) => arguments,
            Ok(_) => {
                return Ok(Some(ToolOutcome::error(format!(
                    "tool '{name}' arguments must be a JSON object"
                ))));
            }
            Err(error) => {
                return Ok(Some(ToolOutcome::error(format!(
                    "tool '{name}' arguments are not valid JSON: {error}"
                ))));
            }
        };

        if requires_approval {
            let request = ApprovalRequest {
                session_id: turn.session_id.clone(),
                call: call.clone(),
            };
            // 先让审批门同步登记等待者，再发事件，避免 UI 的决定早于登记。
            let pending = self.approvals.request_approval(request);
            turn.emit(EventType::Approval, tool_call_data(call)).await?;
            let decision = tokio::select! {
                biased;
                _ = cancel.cancelled() => return Ok(None),
                decision = pending => decision,
            };
            let approval = match decision {
                Ok(approval) => approval,
                Err(error) => {
                    let message = error.message;
                    return Ok(Some(ToolOutcome::error(format!(
                        "approval unavailable: {message}"
                    ))));
                }
            };
            if approval.session_id != turn.session_id || approval.tool_call_id != call.id {
                return Ok(Some(ToolOutcome::error(
                    "approval does not match the pending tool call".to_owned(),
                )));
            }
            match approval.effective_decision() {
                Some(ApprovalDecision::Approve) => {}
                Some(ApprovalDecision::Edit) => match approval.arguments {
                    Some(edited) => {
                        arguments = edited.as_object().clone();
                        if let Ok(serialized) =
                            serde_json::to_string(&Value::Object(arguments.clone()))
                        {
                            update_assistant_tool_call_arguments(turn, &call.id, serialized);
                        }
                    }
                    None => {
                        return Ok(Some(ToolOutcome::error(format!(
                            "tool '{name}' was not executed: approval edit has no arguments"
                        ))));
                    }
                },
                Some(ApprovalDecision::Reject) => {
                    let message = match approval
                        .reason
                        .as_deref()
                        .filter(|reason| !reason.trim().is_empty())
                    {
                        Some(reason) => format!("Tool '{name}' denied by user: {reason}"),
                        None => format!("Tool '{name}' denied by user"),
                    };
                    return Ok(Some(ToolOutcome::error(message)));
                }
                None => {
                    return Ok(Some(ToolOutcome::error(format!(
                        "tool '{name}' was not executed: approval has no decision"
                    ))));
                }
            }
        }

        let executed = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Ok(None),
            executed = tool.execute(arguments) => executed,
        };
        Ok(Some(match executed {
            Ok(content) => ToolOutcome {
                content,
                is_error: false,
            },
            Err(error) => {
                let message = error.message;
                ToolOutcome::error(format!("tool '{name}' failed: {message}"))
            }
        }))
    }
}

/// 审批 edit 后，把本回合 assistant 历史中对应调用的参数替换为编辑后的 JSON。
fn update_assistant_tool_call_arguments(
    turn: &mut TurnState<'_>,
    call_id: &str,
    arguments: String,
) {
    for message in turn.messages.iter_mut().rev() {
        if let ProviderMessage::Assistant { tool_calls, .. } = message
            && let Some(call) = tool_calls.iter_mut().find(|call| call.id == call_id)
        {
            call.arguments = arguments;
            break;
        }
    }
}

struct TurnState<'a> {
    session_id: String,
    turn_id: String,
    messages: Vec<ProviderMessage>,
    events: &'a mpsc::Sender<RunEvent>,
    seq: u64,
    usage: Usage,
}

impl TurnState<'_> {
    fn next_event(&mut self, event_type: EventType, data: Map<String, Value>) -> RunEvent {
        self.seq += 1;
        let seq = self.seq;
        RunEvent::new(event_type, data)
            .with_id(format!("{}:{seq}", self.turn_id))
            .with_seq(seq)
    }

    async fn emit(
        &mut self,
        event_type: EventType,
        data: Map<String, Value>,
    ) -> Result<(), RuntimeError> {
        let event = self.next_event(event_type, data);
        self.events
            .send(event)
            .await
            .map_err(|_| RuntimeError::EventSinkClosed)
    }
}

enum Terminal {
    Done { finish_reason: Option<String> },
    Cancelled,
    Failed(ErrorPayload),
}

impl Terminal {
    fn event_type_and_data(&self, usage: Usage) -> (EventType, Map<String, Value>) {
        match self {
            Self::Done { finish_reason } => {
                let mut data = usage_data(usage);
                data.insert(
                    config::FIELD_USAGE.to_owned(),
                    Value::Object(usage_data(usage)),
                );
                if let Some(reason) = finish_reason {
                    data.insert(
                        config::FIELD_FINISH_REASON.to_owned(),
                        Value::String(reason.clone()),
                    );
                }
                (EventType::Done, data)
            }
            Self::Cancelled => (EventType::Cancelled, Map::new()),
            Self::Failed(payload) => (
                EventType::Error,
                event_data([
                    (config::FIELD_ERROR, error_value(payload)),
                    (
                        config::FIELD_CONTENT,
                        Value::String(payload.message.clone()),
                    ),
                ]),
            ),
        }
    }
}

struct ToolOutcome {
    content: String,
    is_error: bool,
}

impl ToolOutcome {
    fn error(message: String) -> Self {
        Self {
            content: tool_error_content(&message),
            is_error: true,
        }
    }
}

fn push_partial_assistant(messages: &mut Vec<ProviderMessage>, text: &mut String) {
    if text.is_empty() {
        return;
    }
    messages.push(ProviderMessage::Assistant {
        content: std::mem::take(text),
        tool_calls: Vec::new(),
    });
}

fn cancel_pending_tools(messages: &mut Vec<ProviderMessage>, calls: &[ToolCall]) {
    let content = tool_error_content(config::ERR_TOOL_CALL_CANCELLED);
    for call in calls {
        messages.push(ProviderMessage::Tool {
            tool_call_id: call.id.clone(),
            content: content.clone(),
            is_error: true,
        });
    }
}

fn tool_error_content(message: &str) -> String {
    Value::Object(event_data([(
        config::FIELD_ERROR,
        Value::String(message.to_owned()),
    )]))
    .to_string()
}

fn event_data<const N: usize>(entries: [(&str, Value); N]) -> Map<String, Value> {
    entries
        .into_iter()
        .map(|(key, value)| (key.to_owned(), value))
        .collect()
}

fn usage_data(usage: Usage) -> Map<String, Value> {
    event_data([
        (config::FIELD_INPUT_TOKENS, Value::from(usage.input_tokens)),
        (
            config::FIELD_OUTPUT_TOKENS,
            Value::from(usage.output_tokens),
        ),
    ])
}

fn tool_call_data(call: &ToolCall) -> Map<String, Value> {
    event_data([
        (config::FIELD_ID, Value::String(call.id.clone())),
        (config::FIELD_NAME, Value::String(call.name.clone())),
        (
            config::FIELD_ARGUMENTS,
            Value::String(call.arguments.clone()),
        ),
    ])
}

fn tool_result_data(call: &ToolCall, outcome: &ToolOutcome) -> Map<String, Value> {
    let mut data = event_data([
        (config::FIELD_ID, Value::String(call.id.clone())),
        (config::FIELD_NAME, Value::String(call.name.clone())),
        (
            config::FIELD_CONTENT,
            Value::String(outcome.content.clone()),
        ),
        (config::FIELD_BYTES, Value::from(outcome.content.len())),
    ]);
    if outcome.is_error {
        data.insert(config::FIELD_ERROR.to_owned(), Value::Bool(true));
    }
    data
}

fn error_value(payload: &ErrorPayload) -> Value {
    let mut data = event_data([(
        config::FIELD_MESSAGE,
        Value::String(payload.message.clone()),
    )]);
    if let Some(code) = &payload.code {
        data.insert(config::FIELD_CODE.to_owned(), Value::String(code.clone()));
    }
    if let Some(params) = &payload.params {
        data.insert(
            config::FIELD_PARAMS.to_owned(),
            Value::Object(params.clone()),
        );
    }
    if let Some(retryable) = payload.retryable {
        data.insert(config::FIELD_RETRYABLE.to_owned(), Value::Bool(retryable));
    }
    if let Some(trace_id) = &payload.trace_id {
        data.insert(
            config::FIELD_TRACE_ID.to_owned(),
            Value::String(trace_id.clone()),
        );
    }
    Value::Object(data)
}

fn provider_failure(error: &ProviderError) -> ErrorPayload {
    failure_payload(error.code(), &error.message, error.retryable)
}

fn failure_payload(code: &str, message: &str, retryable: bool) -> ErrorPayload {
    let message = if message.trim().is_empty() {
        config::ERR_PROVIDER_FAILED
    } else {
        truncate_utf8_to(message, config::MAX_ERROR_MESSAGE_BYTES)
    };
    ErrorPayload::new(message)
        .with_code(code)
        .with_retryable(retryable)
}

fn max_steps_failure(max_steps: usize) -> ErrorPayload {
    let message = format!("{} ({max_steps})", config::ERR_MAX_STEPS_EXCEEDED);
    failure_payload(config::CODE_MAX_STEPS_EXCEEDED, &message, false)
}
