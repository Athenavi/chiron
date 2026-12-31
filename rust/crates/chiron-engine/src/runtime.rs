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
//! | `compaction` | 仅在上下文策略实际删改 Provider 请求时发出：`messages_before`、`messages_after`、`messages_dropped`、`tool_results_truncated`、`summaries_added`、`bytes_before`、`bytes_after`、`over_budget`，有总预算时另有 `budget_bytes` |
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
//!
//! # 并发与清理
//!
//! 同一模型步中**连续的、不需要审批的**工具调用（注册表里的只读工具）会并发执行，审批/写入
//! 工具仍逐个串行并先经过 [`ApprovalGate`]。`tool_call` 事件仍按模型给出的顺序先全部发出，
//! `tool_result` 事件与工具消息也严格按调用顺序写入，因此事件 `seq`、结果与历史都是确定的，
//! 不会丢失或重复。每个工具通过 [`ToolContext`] 获得会话/回合 id 与本回合的 [`CancelHandle`]；
//! 回合结束时（正常完成、失败、取消或事件通道关闭）运行时调用
//! [`ToolRegistry::finish_turn`]，通知工具清理该会话的回合内资源（例如后台作业进程树）。
//!
//! # 上下文预算与压缩
//!
//! 每次组装模型请求前，运行时对 `turn.messages` 的副本应用 [`crate::context::ContextPolicy`]
//! （默认不限额、不改动请求），然后才构造 [`ProviderRequest`]。默认策略与既有行为完全兼容；
//! 通过 [`AgentRuntime::with_context_policy`] 或 [`AgentRuntime::run_turn_with_context_policy`]
//! 可以按运行时或按回合启用字节/估算 token 上限、单条工具结果上限与最近轮数保留。
//!
//! 压缩只影响发给 Provider 的请求副本：`TurnOutcome::messages` 与 `tool_result` 事件仍保留
//! 完整原文（包括审批与取消补位的工具结果），终态事件仍恰好一个且位于最后。策略实际
//! 删改请求内容时，在调用 Provider 之前发出一个已有的非终态 `compaction` 事件（字段为
//! `messages_before` / `messages_after` / `messages_dropped` / `tool_results_truncated` /
//! `summaries_added` / `bytes_before` / `bytes_after` / `over_budget`，配置了总预算时还有
//! `budget_bytes`）；[`TurnOutcome::context`] 给出本回合所有请求的累计统计。
//!
//! 安全不变量由 `context` 模块保证：系统消息与当前轮永不删除，最近 `keep_recent_turns`
//! 轮不因预算被删，带 `tool_calls` 的助手消息与其工具结果成对保留或成对删除。若保护内容
//! 仍超出总预算，默认在调用 Provider 前以稳定错误码 `context_budget_exceeded` 失败
//! （`over_budget` 可在统计中观察）；选择 `ContextOverflowBehavior::Send` 时允许超限发送。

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
use crate::context::{ContextOverflowBehavior, ContextPolicy, ContextStats, apply_context_policy};
use crate::error_payload::ErrorPayload;
use crate::event::{EventType, RunEvent};
use crate::provider::{
    Provider, ProviderError, ProviderEvent, ProviderMessage, ProviderRequest, ToolCall, Usage,
};
use crate::tool::{ToolContext, ToolRegistry};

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
    /// 本回合每次模型请求的上下文预算累计统计（默认策略下也记录，只统计不改动请求）。
    pub context: ContextStats,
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
    context_policy: ContextPolicy,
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
            context_policy: ContextPolicy::default(),
        }
    }

    /// 设置单回合最多调用模型的次数；`0` 表示不调用模型、直接以 `max_steps_exceeded` 失败。
    pub fn with_max_steps(mut self, max_steps: usize) -> Self {
        self.max_steps = max_steps;
        self
    }

    /// 设置本运行时的上下文预算策略；`ContextPolicy::default()` 不限额、不改变既有行为。
    pub fn with_context_policy(mut self, context_policy: ContextPolicy) -> Self {
        self.context_policy = context_policy;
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
        self.run_turn_with_context_policy(request, events, cancel, &self.context_policy)
            .await
    }

    /// 与 [`AgentRuntime::run_turn`] 相同，但仅本次调用使用传入的 `policy`。
    ///
    /// 这允许网关在共享同一个 [`AgentRuntime`] 时按回合覆盖上下文策略；不会修改运行时
    /// 自身的默认策略。默认策略下结果与 [`AgentRuntime::run_turn`] 完全一致。
    pub async fn run_turn_with_context_policy(
        &self,
        request: TurnRequest,
        events: &mpsc::Sender<RunEvent>,
        cancel: &CancelHandle,
        policy: &ContextPolicy,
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
            context: ContextStats::default(),
        };
        let driven = self.drive(&mut turn, cancel, policy).await;
        // 无论正常完成、失败、取消还是事件通道关闭，都通知工具清理本会话的回合内资源
        // （例如后台作业进程树）。清理只针对本会话，不会影响共享注册表上的其他会话。
        self.tools.finish_turn(&turn.session_id);
        let terminal = driven?;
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
            context: turn.context,
        })
    }

    async fn drive(
        &self,
        turn: &mut TurnState<'_>,
        cancel: &CancelHandle,
        policy: &ContextPolicy,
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

            // 每次请求都从完整历史重新计算压缩副本；turn.messages 本身始终保留原文，
            // 供 TurnOutcome、后续轮次与审计使用。
            let plan = apply_context_policy(&turn.messages, policy);
            turn.context.accumulate(&plan.stats);
            if plan.stats.messages_dropped > 0 || plan.stats.tool_results_truncated > 0 {
                turn.emit(
                    EventType::Compaction,
                    context_event_data(&plan.stats, plan.stats.over_budget),
                )
                .await?;
            }
            if plan.stats.over_budget && policy.overflow_behavior == ContextOverflowBehavior::Fail {
                return Ok(Terminal::Failed(context_budget_failure()));
            }
            let request = ProviderRequest {
                messages: plan.messages,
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
                // 连续的、无需审批的只读工具调用可以并发执行；审批/写入工具仍逐个串行处理。
                // 结果与消息始终按模型给出的调用顺序发出，事件 seq 因而保持确定性。
                let batch_end = parallel_batch_end(&self.tools, &calls, index);
                if batch_end > index + 1 {
                    let batch = &calls[index..batch_end];
                    let Some(outcomes) = self
                        .execute_parallel_batch(batch, &turn.session_id, &turn.turn_id, cancel)
                        .await
                    else {
                        cancel_pending_tools(&mut turn.messages, &calls[index..]);
                        return Ok(Terminal::Cancelled);
                    };
                    for (call, outcome) in batch.iter().zip(outcomes) {
                        turn.emit(EventType::ToolResult, tool_result_data(call, &outcome))
                            .await?;
                        turn.messages.push(ProviderMessage::Tool {
                            tool_call_id: call.id.clone(),
                            content: outcome.content,
                            is_error: outcome.is_error,
                        });
                    }
                    index = batch_end;
                    continue;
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

    /// 并发执行一批无需审批的只读工具调用；结果按输入顺序返回。取消时返回 `None`，由调用方
    /// 补齐未完成调用的错误工具消息。
    async fn execute_parallel_batch(
        &self,
        calls: &[ToolCall],
        session_id: &str,
        turn_id: &str,
        cancel: &CancelHandle,
    ) -> Option<Vec<ToolOutcome>> {
        let mut futures: Vec<Pin<Box<dyn Future<Output = ToolOutcome> + Send + '_>>> =
            Vec::with_capacity(calls.len());
        for call in calls {
            let name = call.name.clone();
            let Some((tool, requires_approval)) = self.tools.resolve(&name) else {
                futures.push(Box::pin(async move {
                    ToolOutcome::error(format!("unknown tool: {name}"))
                }));
                continue;
            };
            if requires_approval {
                // `parallel_batch_end` 保证不会走到这里；保守地按错误结果处理而不是绕过审批。
                futures.push(Box::pin(async move {
                    ToolOutcome::error(format!(
                        "tool '{name}' requires approval and cannot run in a read-only batch"
                    ))
                }));
                continue;
            }
            let arguments = match parse_tool_arguments(call) {
                Ok(arguments) => arguments,
                Err(outcome) => {
                    futures.push(Box::pin(async move { outcome }));
                    continue;
                }
            };
            let context = ToolContext::new(session_id, turn_id, cancel.clone());
            futures.push(Box::pin(async move {
                let executed = tokio::select! {
                    biased;
                    _ = context.cancel.cancelled() => {
                        return ToolOutcome::error(config::ERR_TOOL_CALL_CANCELLED.to_owned());
                    }
                    executed = tool.execute_with_context(arguments, &context) => executed,
                };
                tool_outcome(&name, executed)
            }));
        }
        let joined = futures_util::future::join_all(futures);
        tokio::select! {
            biased;
            _ = cancel.cancelled() => None,
            results = joined => Some(results),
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
        let mut arguments = match parse_tool_arguments(call) {
            Ok(arguments) => arguments,
            Err(outcome) => return Ok(Some(outcome)),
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

        let context = ToolContext::new(&turn.session_id, &turn.turn_id, cancel.clone());
        let executed = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Ok(None),
            executed = tool.execute_with_context(arguments, &context) => executed,
        };
        Ok(Some(tool_outcome(name, executed)))
    }
}

/// 解析模型给出的工具参数；失败时生成与既有行为一致的错误工具结果。
fn parse_tool_arguments(call: &ToolCall) -> Result<Map<String, Value>, ToolOutcome> {
    match serde_json::from_str::<Value>(&call.arguments) {
        Ok(Value::Object(arguments)) => Ok(arguments),
        Ok(_) => Err(ToolOutcome::error(format!(
            "tool '{}' arguments must be a JSON object",
            call.name
        ))),
        Err(error) => Err(ToolOutcome::error(format!(
            "tool '{}' arguments are not valid JSON: {error}",
            call.name
        ))),
    }
}

/// 把一次工具执行结果（成功文本或错误）转成运行时结果。
fn tool_outcome(name: &str, executed: Result<String, crate::ToolError>) -> ToolOutcome {
    match executed {
        Ok(content) => ToolOutcome {
            content,
            is_error: false,
        },
        Err(error) => {
            let message = error.message;
            ToolOutcome::error(format!("tool '{name}' failed: {message}"))
        }
    }
}

/// 返回从 `start` 开始的连续“可并发只读工具”调用区间的结束下标。
///
/// 仅当工具已注册且不需要审批时纳入；审批工具、写工具与未知工具都会截断批次，保证审批语义
/// 与调用顺序不被并发改变。
fn parallel_batch_end(tools: &ToolRegistry, calls: &[ToolCall], start: usize) -> usize {
    let mut end = start;
    while end < calls.len() {
        match tools.resolve(&calls[end].name) {
            Some((_, false)) => end += 1,
            _ => break,
        }
    }
    end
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
    context: ContextStats,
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

fn context_event_data(stats: &ContextStats, over_budget: bool) -> Map<String, Value> {
    let mut data = event_data([
        (
            config::FIELD_MESSAGES_BEFORE,
            Value::from(stats.messages_before),
        ),
        (
            config::FIELD_MESSAGES_AFTER,
            Value::from(stats.messages_after),
        ),
        (
            config::FIELD_MESSAGES_DROPPED,
            Value::from(stats.messages_dropped),
        ),
        (
            config::FIELD_TOOL_RESULTS_TRUNCATED,
            Value::from(stats.tool_results_truncated),
        ),
        (
            config::FIELD_SUMMARIES_ADDED,
            Value::from(stats.summaries_added),
        ),
        (config::FIELD_BYTES_BEFORE, Value::from(stats.bytes_before)),
        (config::FIELD_BYTES_AFTER, Value::from(stats.bytes_after)),
    ]);
    if let Some(budget) = stats.budget_bytes {
        data.insert(config::FIELD_BUDGET_BYTES.to_owned(), Value::from(budget));
    }
    data.insert(
        config::FIELD_OVER_BUDGET.to_owned(),
        Value::Bool(over_budget),
    );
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

fn context_budget_failure() -> ErrorPayload {
    failure_payload(
        config::CODE_CONTEXT_BUDGET_EXCEEDED,
        config::ERR_CONTEXT_BUDGET_EXCEEDED,
        false,
    )
}
