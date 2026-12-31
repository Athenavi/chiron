//! 上下文预算与压缩的集成测试：策略函数 + `AgentRuntime` + 本地回环 HTTP Provider stub。
//!
//! 不访问外网；除端到端用例使用真实 `OpenAiCompatibleProvider` 外，其余使用脚本化
//! `MockProvider` 以便精确断言请求消息、事件与统计。

use std::collections::BTreeSet;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chiron_engine::config;
use chiron_engine::{
    AgentRuntime, ApprovalArguments, ApprovalDecision, ApprovalFuture, ApprovalGate,
    ApprovalRequest, CancelHandle, ContextOverflowBehavior, ContextPolicy, EventType, MockProvider,
    MockStep, OpenAiCompatibleConfig, OpenAiCompatibleProvider, ProviderEvent, ProviderMessage,
    RunEvent, TerminalEvent, TerminalTracker, TerminalType, Tool, ToolApproval, ToolCall,
    ToolDefinition, ToolFuture, ToolRegistry, TurnOutcome, TurnRequest, TurnStatus, Usage,
    estimated_context_bytes,
};
use serde_json::{Map, Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;

// ---------------------------------------------------------------------------
// 通用测试辅助
// ---------------------------------------------------------------------------

fn usage(input: u64, output: u64) -> Usage {
    Usage {
        input_tokens: input,
        output_tokens: output,
    }
}

fn text_step(chunks: &[&str], tokens: (u64, u64)) -> MockStep {
    let mut events: Vec<ProviderEvent> = chunks
        .iter()
        .map(|chunk| ProviderEvent::TextDelta((*chunk).to_owned()))
        .collect();
    events.push(ProviderEvent::Finished {
        finish_reason: Some("stop".to_owned()),
        usage: usage(tokens.0, tokens.1),
    });
    Ok(events)
}

fn tool_step(calls: Vec<ToolCall>, tokens: (u64, u64)) -> MockStep {
    let mut events: Vec<ProviderEvent> = calls.into_iter().map(ProviderEvent::ToolCall).collect();
    events.push(ProviderEvent::Finished {
        finish_reason: Some("tool_calls".to_owned()),
        usage: usage(tokens.0, tokens.1),
    });
    Ok(events)
}

fn call(id: &str, name: &str, arguments: &str) -> ToolCall {
    ToolCall::new(id, name, arguments)
}

fn drain(receiver: &mut mpsc::Receiver<RunEvent>) -> Vec<RunEvent> {
    let mut events = Vec::new();
    while let Ok(event) = receiver.try_recv() {
        events.push(event);
    }
    events
}

fn types(events: &[RunEvent]) -> Vec<EventType> {
    events.iter().map(|event| event.r#type).collect()
}

fn content(event: &RunEvent) -> &str {
    event
        .data_field(config::FIELD_CONTENT)
        .and_then(Value::as_str)
        .unwrap_or_default()
}

/// 同时断言：事件流满足终态契约，且恰好有一个终态事件。
fn terminal_event(events: &[RunEvent]) -> TerminalEvent {
    let mut tracker = TerminalTracker::new();
    for event in events {
        tracker
            .record_run_event(event)
            .expect("turn events must satisfy the terminal contract");
    }
    tracker
        .terminal()
        .cloned()
        .expect("turn must end with exactly one terminal event")
}

fn turn_request(messages: Vec<ProviderMessage>) -> TurnRequest {
    TurnRequest {
        session_id: "session-context".to_owned(),
        turn_id: "turn-context".to_owned(),
        messages,
    }
}

async fn run(
    runtime: &AgentRuntime,
    messages: Vec<ProviderMessage>,
) -> (TurnOutcome, Vec<RunEvent>) {
    let (sender, mut receiver) = mpsc::channel(512);
    let cancel = CancelHandle::new();
    let outcome = runtime
        .run_turn(turn_request(messages), &sender, &cancel)
        .await
        .expect("turn returns an outcome");
    drop(sender);
    let mut events = drain(&mut receiver);
    while let Some(event) = receiver.recv().await {
        events.push(event);
    }
    (outcome, events)
}

/// 断言 assistant 的 `tool_calls` 与 `Tool` 结果一一配成完整集合（不多、不少、不重复）。
fn assert_pairs_intact(messages: &[ProviderMessage]) {
    let mut call_ids = BTreeSet::new();
    let mut result_ids = BTreeSet::new();
    for message in messages {
        match message {
            ProviderMessage::Assistant { tool_calls, .. } => {
                for tool_call in tool_calls {
                    assert!(
                        call_ids.insert(tool_call.id.clone()),
                        "duplicate tool call id: {}",
                        tool_call.id
                    );
                }
            }
            ProviderMessage::Tool { tool_call_id, .. } => {
                assert!(
                    result_ids.insert(tool_call_id.clone()),
                    "duplicate tool result id: {tool_call_id}"
                );
            }
            _ => {}
        }
    }
    assert_eq!(
        call_ids, result_ids,
        "assistant tool_calls and tool results must pair one-to-one"
    );
}

fn compaction_event(events: &[RunEvent]) -> &RunEvent {
    events
        .iter()
        .find(|event| event.r#type == EventType::Compaction)
        .expect("compaction event must be emitted when the policy changes the request")
}

fn is_placeholder(message: &ProviderMessage) -> bool {
    matches!(
        message,
        ProviderMessage::System(text) if text.starts_with(config::CONTEXT_SUMMARY_PLACEHOLDER_START)
    )
}

// ---------------------------------------------------------------------------
// 测试工具与审批门
// ---------------------------------------------------------------------------

/// 返回固定大文本的只读工具。
struct BigTool {
    name: &'static str,
    body: String,
}

impl Tool for BigTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: self.name.to_owned(),
            description: "return a large fixed body".to_owned(),
            parameters: json!({"type": "object", "properties": {}}),
        }
    }

    fn execute(&self, _arguments: Map<String, Value>) -> ToolFuture<'_> {
        let body = self.body.clone();
        Box::pin(async move { Ok(body) })
    }
}

/// 需要审批、返回 `body:text` 的工具。
struct EchoLongTool {
    body: String,
}

impl Tool for EchoLongTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "echo_long".to_owned(),
            description: "echo text after a long fixed body".to_owned(),
            parameters: json!({
                "type": "object",
                "properties": { "text": { "type": "string" } },
                "required": ["text"],
            }),
        }
    }

    fn execute(&self, arguments: Map<String, Value>) -> ToolFuture<'_> {
        let text = arguments
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let body = self.body.clone();
        Box::pin(async move { Ok(format!("{body}:{text}")) })
    }
}

struct FixedGate {
    decision: ApprovalDecision,
    arguments: Option<ApprovalArguments>,
    reason: Option<String>,
}

impl FixedGate {
    fn approve() -> Arc<dyn ApprovalGate> {
        Arc::new(Self {
            decision: ApprovalDecision::Approve,
            arguments: None,
            reason: None,
        })
    }

    fn edit(arguments: &str) -> Arc<dyn ApprovalGate> {
        Arc::new(Self {
            decision: ApprovalDecision::Edit,
            arguments: Some(ApprovalArguments::parse(arguments).expect("valid edit arguments")),
            reason: None,
        })
    }
}

impl ApprovalGate for FixedGate {
    fn request_approval(&self, request: ApprovalRequest) -> ApprovalFuture<'_> {
        let mut approval =
            ToolApproval::with_decision(request.session_id, request.call.id, self.decision);
        if let Some(arguments) = &self.arguments {
            approval = approval.with_arguments(arguments.clone());
        }
        if let Some(reason) = &self.reason {
            approval = approval.with_reason(reason.clone());
        }
        Box::pin(async move { Ok(approval) })
    }
}

struct PendingGate;

impl ApprovalGate for PendingGate {
    fn request_approval(&self, _request: ApprovalRequest) -> ApprovalFuture<'_> {
        Box::pin(std::future::pending())
    }
}

// ---------------------------------------------------------------------------
// 策略：默认兼容、预算、轮次、占位
// ---------------------------------------------------------------------------

#[tokio::test]
async fn default_policy_sends_full_history_unchanged_and_records_stats() {
    let history = vec![
        ProviderMessage::System("SYS-RULES".to_owned()),
        ProviderMessage::User("old question".to_owned()),
        ProviderMessage::Assistant {
            content: String::new(),
            tool_calls: vec![call("call-old", "echo", "{}")],
        },
        ProviderMessage::Tool {
            tool_call_id: "call-old".to_owned(),
            content: "old-result".to_owned(),
            is_error: false,
        },
        ProviderMessage::User("current question".to_owned()),
    ];
    let provider = Arc::new(MockProvider::new(vec![text_step(&["ok"], (1, 1))]));
    let runtime = AgentRuntime::new(
        provider.clone(),
        Arc::new(ToolRegistry::new()),
        FixedGate::approve(),
    );
    let (outcome, events) = run(&runtime, history.clone()).await;

    assert_eq!(outcome.status, TurnStatus::Completed);
    assert_eq!(terminal_event(&events).r#type, TerminalType::Done);
    assert_eq!(types(&events).last(), Some(&EventType::Done));
    assert!(
        !events
            .iter()
            .any(|event| event.r#type == EventType::Compaction),
        "default policy must not emit compaction events"
    );

    let requests = provider.recorded_requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].messages, history);
    assert_eq!(
        outcome.messages,
        vec![
            history[0].clone(),
            history[1].clone(),
            history[2].clone(),
            history[3].clone(),
            history[4].clone(),
            ProviderMessage::Assistant {
                content: "ok".to_owned(),
                tool_calls: Vec::new(),
            },
        ]
    );

    let before = estimated_context_bytes(&history);
    assert_eq!(outcome.context.requests, 1);
    assert_eq!(outcome.context.messages_before, history.len());
    assert_eq!(outcome.context.messages_after, history.len());
    assert_eq!(outcome.context.messages_dropped, 0);
    assert_eq!(outcome.context.tool_results_truncated, 0);
    assert_eq!(outcome.context.summaries_added, 0);
    assert_eq!(outcome.context.bytes_before, before);
    assert_eq!(outcome.context.bytes_after, before);
    assert_eq!(outcome.context.budget_bytes, None);
    assert!(!outcome.context.over_budget);
}

#[tokio::test]
async fn total_budget_drops_oldest_rounds_whole_and_never_drops_system_or_current_round() {
    let old_call = call("call-old", "echo", r#"{"n":1}"#);
    let current_call = call("call-now", "echo", r#"{"n":2}"#);
    let history = vec![
        ProviderMessage::System("SYS-RULES".to_owned()),
        ProviderMessage::User("old q1".to_owned()),
        ProviderMessage::Assistant {
            content: "old a1".to_owned(),
            tool_calls: Vec::new(),
        },
        ProviderMessage::User("old q2".to_owned()),
        ProviderMessage::Assistant {
            content: String::new(),
            tool_calls: vec![old_call],
        },
        ProviderMessage::Tool {
            tool_call_id: "call-old".to_owned(),
            content: "z".repeat(2000),
            is_error: false,
        },
        ProviderMessage::User("current q".to_owned()),
        ProviderMessage::Assistant {
            content: String::new(),
            tool_calls: vec![current_call],
        },
        ProviderMessage::Tool {
            tool_call_id: "call-now".to_owned(),
            content: "recent result".to_owned(),
            is_error: false,
        },
    ];
    let expected = vec![
        history[0].clone(),
        history[6].clone(),
        history[7].clone(),
        history[8].clone(),
    ];
    let budget = estimated_context_bytes(&expected);
    let policy = ContextPolicy::default()
        .with_max_total_bytes(budget)
        .with_summary_placeholder(false);
    let provider = Arc::new(MockProvider::new(vec![text_step(&["done"], (1, 1))]));
    let runtime = AgentRuntime::new(
        provider.clone(),
        Arc::new(ToolRegistry::new()),
        FixedGate::approve(),
    )
    .with_context_policy(policy);
    let (outcome, events) = run(&runtime, history.clone()).await;

    assert_eq!(outcome.status, TurnStatus::Completed);
    assert_eq!(terminal_event(&events).r#type, TerminalType::Done);

    let requests = provider.recorded_requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].messages, expected);
    assert_eq!(estimated_context_bytes(&requests[0].messages), budget);
    assert_pairs_intact(&requests[0].messages);
    assert!(
        requests[0]
            .messages
            .iter()
            .any(|message| matches!(message, ProviderMessage::System(text) if text == "SYS-RULES"))
    );
    assert!(
        requests[0]
            .messages
            .iter()
            .any(|message| matches!(message, ProviderMessage::User(text) if text == "current q"))
    );
    assert!(!requests[0].messages.iter().any(
        |message| matches!(message, ProviderMessage::User(text) if text.starts_with("old q"))
    ));

    let before = estimated_context_bytes(&history);
    assert_eq!(outcome.context.requests, 1);
    assert_eq!(outcome.context.messages_before, history.len());
    assert_eq!(outcome.context.messages_after, expected.len());
    assert_eq!(
        outcome.context.messages_dropped,
        history.len() - expected.len()
    );
    assert_eq!(outcome.context.tool_results_truncated, 0);
    assert_eq!(outcome.context.summaries_added, 0);
    assert_eq!(outcome.context.bytes_before, before);
    assert_eq!(outcome.context.bytes_after, budget);
    assert_eq!(outcome.context.budget_bytes, Some(budget));
    assert!(!outcome.context.over_budget);

    let compact = compaction_event(&events);
    assert_eq!(
        compact.data_field(config::FIELD_MESSAGES_BEFORE),
        Some(&json!(history.len()))
    );
    assert_eq!(
        compact.data_field(config::FIELD_MESSAGES_AFTER),
        Some(&json!(expected.len()))
    );
    assert_eq!(
        compact.data_field(config::FIELD_MESSAGES_DROPPED),
        Some(&json!(history.len() - expected.len()))
    );
    assert_eq!(
        compact.data_field(config::FIELD_TOOL_RESULTS_TRUNCATED),
        Some(&json!(0))
    );
    assert_eq!(
        compact.data_field(config::FIELD_SUMMARIES_ADDED),
        Some(&json!(0))
    );
    assert_eq!(
        compact.data_field(config::FIELD_BYTES_BEFORE),
        Some(&json!(before))
    );
    assert_eq!(
        compact.data_field(config::FIELD_BYTES_AFTER),
        Some(&json!(budget))
    );
    assert_eq!(
        compact.data_field(config::FIELD_BUDGET_BYTES),
        Some(&json!(budget))
    );
    assert_eq!(
        compact.data_field(config::FIELD_OVER_BUDGET),
        Some(&json!(false))
    );

    // TurnOutcome 保留完整历史与本回合追加的助手回复，不做破坏性删减。
    assert_eq!(outcome.messages.len(), history.len() + 1);
    assert_eq!(&outcome.messages[..history.len()], &history[..]);
}

#[tokio::test]
async fn keep_recent_turns_keeps_latest_rounds_and_inserts_content_free_placeholder() {
    let mut history = vec![ProviderMessage::System("SYS-RULES".to_owned())];
    for round in 1..=4 {
        history.push(ProviderMessage::User(format!("question-{round}")));
        history.push(ProviderMessage::Assistant {
            content: format!("answer-{round}"),
            tool_calls: Vec::new(),
        });
    }
    let policy = ContextPolicy::default().with_keep_recent_turns(2);
    let provider = Arc::new(MockProvider::new(vec![text_step(&["done"], (1, 1))]));
    let runtime = AgentRuntime::new(
        provider.clone(),
        Arc::new(ToolRegistry::new()),
        FixedGate::approve(),
    )
    .with_context_policy(policy);
    let (outcome, events) = run(&runtime, history.clone()).await;

    assert_eq!(outcome.status, TurnStatus::Completed);
    assert_eq!(terminal_event(&events).r#type, TerminalType::Done);
    let requests = provider.recorded_requests();
    let sent = &requests[0].messages;

    // System + 摘要占位 + 最近两轮（q3/a3/q4/a4）。
    assert_eq!(sent.len(), 6);
    assert_eq!(sent[0], ProviderMessage::System("SYS-RULES".to_owned()));
    assert!(
        is_placeholder(&sent[1]),
        "placeholder expected at index 1: {:?}",
        sent[1]
    );
    let ProviderMessage::System(placeholder) = &sent[1] else {
        unreachable!("is_placeholder guarantees a System message");
    };
    assert!(placeholder.contains("4 earlier message(s) were omitted from 2 older round(s)"));
    for leaked in ["question-", "answer-", "SYS-RULES"] {
        assert!(
            !placeholder.contains(leaked),
            "placeholder must not echo dropped content {leaked:?}: {placeholder}"
        );
    }
    assert_eq!(sent[2], ProviderMessage::User("question-3".to_owned()));
    assert_eq!(
        sent[3],
        ProviderMessage::Assistant {
            content: "answer-3".to_owned(),
            tool_calls: Vec::new(),
        }
    );
    assert_eq!(sent[4], ProviderMessage::User("question-4".to_owned()));
    assert_eq!(
        sent[5],
        ProviderMessage::Assistant {
            content: "answer-4".to_owned(),
            tool_calls: Vec::new(),
        }
    );
    assert!(
        !sent
            .iter()
            .any(|message| matches!(message, ProviderMessage::User(text) if text.starts_with("question-1") || text.starts_with("question-2")))
    );

    assert_eq!(outcome.context.requests, 1);
    assert_eq!(outcome.context.messages_before, history.len());
    assert_eq!(outcome.context.messages_after, sent.len());
    assert_eq!(outcome.context.messages_dropped, 4);
    assert_eq!(outcome.context.tool_results_truncated, 0);
    assert_eq!(outcome.context.summaries_added, 1);
    assert_eq!(outcome.context.bytes_after, estimated_context_bytes(sent));
    assert_eq!(outcome.context.budget_bytes, None);
    assert!(!outcome.context.over_budget);

    let compact = compaction_event(&events);
    assert_eq!(
        compact.data_field(config::FIELD_MESSAGES_DROPPED),
        Some(&json!(4))
    );
    assert_eq!(
        compact.data_field(config::FIELD_SUMMARIES_ADDED),
        Some(&json!(1))
    );
    // 占位本身是插入在首条被删消息位置上的非终态事件之前发出的，终态仍是 done。
    assert_eq!(outcome.messages.len(), history.len() + 1);
    assert_eq!(&outcome.messages[..history.len()], &history[..]);
}

#[tokio::test]
async fn estimated_token_budget_is_applied_as_bytes_and_drops_old_rounds() {
    let history = vec![
        ProviderMessage::System("sys".to_owned()),
        ProviderMessage::User("old ".repeat(200)),
        ProviderMessage::Assistant {
            content: "old answer".to_owned(),
            tool_calls: Vec::new(),
        },
        ProviderMessage::User("current".to_owned()),
    ];
    let policy = ContextPolicy::default().with_max_estimated_tokens(100);
    assert_eq!(policy.effective_budget_bytes(), Some(400));
    let provider = Arc::new(MockProvider::new(vec![text_step(&["ok"], (1, 1))]));
    let runtime = AgentRuntime::new(
        provider.clone(),
        Arc::new(ToolRegistry::new()),
        FixedGate::approve(),
    )
    .with_context_policy(policy);
    let (outcome, events) = run(&runtime, history).await;

    assert_eq!(outcome.status, TurnStatus::Completed);
    assert_eq!(terminal_event(&events).r#type, TerminalType::Done);
    let requests = provider.recorded_requests();
    let sent = &requests[0].messages;
    assert!(
        estimated_context_bytes(sent) <= 400,
        "estimated byte budget must be respected, got {}",
        estimated_context_bytes(sent)
    );
    assert!(
        sent.iter()
            .any(|message| matches!(message, ProviderMessage::System(text) if text == "sys"))
    );
    assert!(
        sent.iter()
            .any(|message| matches!(message, ProviderMessage::User(text) if text == "current"))
    );
    assert!(sent.iter().any(is_placeholder));
    assert!(
        !sent.iter().any(
            |message| matches!(message, ProviderMessage::User(text) if text.starts_with("old "))
        )
    );

    assert_eq!(outcome.context.budget_bytes, Some(400));
    assert_eq!(outcome.context.messages_dropped, 2);
    assert_eq!(outcome.context.summaries_added, 1);
    assert_eq!(outcome.context.bytes_after, estimated_context_bytes(sent));
    assert!(!outcome.context.over_budget);
    let compact = compaction_event(&events);
    assert_eq!(
        compact.data_field(config::FIELD_BUDGET_BYTES),
        Some(&json!(400))
    );
    assert_eq!(
        compact.data_field(config::FIELD_OVER_BUDGET),
        Some(&json!(false))
    );
}

// ---------------------------------------------------------------------------
// 工具结果：截断标记、当前轮保留、多工具配对
// ---------------------------------------------------------------------------

#[tokio::test]
async fn long_tool_result_is_truncated_only_in_provider_request_with_explicit_marker() {
    let body = format!("BEGIN-{}", "猫".repeat(2000));
    let mut tools = ToolRegistry::new();
    tools
        .register(
            BigTool {
                name: "big",
                body: body.clone(),
            },
            false,
        )
        .expect("register big");
    let provider = Arc::new(MockProvider::new(vec![
        tool_step(vec![call("call-1", "big", "{}")], (10, 2)),
        text_step(&["finished"], (12, 3)),
    ]));
    let policy = ContextPolicy::default().with_max_tool_result_bytes(300);
    let runtime = AgentRuntime::new(provider.clone(), Arc::new(tools), FixedGate::approve())
        .with_context_policy(policy);
    let (outcome, events) = run(&runtime, vec![ProviderMessage::User("run big".to_owned())]).await;

    assert_eq!(outcome.status, TurnStatus::Completed);
    assert_eq!(
        types(&events),
        vec![
            EventType::Usage,
            EventType::ToolCall,
            EventType::ToolResult,
            EventType::Compaction,
            EventType::Text,
            EventType::Usage,
            EventType::Done,
        ]
    );
    assert_eq!(terminal_event(&events).r#type, TerminalType::Done);

    // ToolResult 事件保留完整原文与字节数（模型请求视图的截断不影响审计/前端事件）。
    let result_event = events
        .iter()
        .find(|event| event.r#type == EventType::ToolResult)
        .expect("tool_result event");
    assert_eq!(content(result_event), body.as_str());
    assert_eq!(
        result_event.data_field(config::FIELD_BYTES),
        Some(&json!(body.len()))
    );

    let requests = provider.recorded_requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(
        requests[0].messages,
        vec![ProviderMessage::User("run big".to_owned())]
    );
    let second_input = vec![
        ProviderMessage::User("run big".to_owned()),
        ProviderMessage::Assistant {
            content: String::new(),
            tool_calls: vec![call("call-1", "big", "{}")],
        },
        ProviderMessage::Tool {
            tool_call_id: "call-1".to_owned(),
            content: body.clone(),
            is_error: false,
        },
    ];
    let second = &requests[1].messages;
    assert_eq!(second.len(), 3);
    assert_pairs_intact(second);
    assert_eq!(&second[..2], &second_input[..2]);
    let ProviderMessage::Tool {
        tool_call_id,
        content,
        is_error,
    } = &second[2]
    else {
        panic!("expected the tool result in the second request");
    };
    assert_eq!(tool_call_id, "call-1");
    assert!(!*is_error);
    assert!(
        content.len() <= 300,
        "truncated content length {}",
        content.len()
    );
    assert!(content.starts_with("BEGIN-"));
    assert!(content.contains("context truncated:"));
    assert!(content.contains("bytes omitted"));
    assert!(content.len() < body.len());

    // TurnOutcome 保留本轮追加的完整工具结果（供后续轮次与持久化使用完整历史）。
    let ProviderMessage::Tool {
        content: outcome_content,
        ..
    } = &outcome.messages[2]
    else {
        panic!("outcome must carry the full tool result");
    };
    assert_eq!(outcome_content, &body);

    // 两次请求：第一次 1 条消息，第二次 3 条；第二次只有工具结果被截断 1 条。
    assert_eq!(outcome.context.requests, 2);
    assert_eq!(outcome.context.messages_before, 1 + 3);
    assert_eq!(outcome.context.messages_after, 1 + 3);
    assert_eq!(outcome.context.messages_dropped, 0);
    assert_eq!(outcome.context.tool_results_truncated, 1);
    assert_eq!(outcome.context.summaries_added, 0);
    assert_eq!(
        outcome.context.bytes_before,
        estimated_context_bytes(&requests[0].messages) + estimated_context_bytes(&second_input)
    );
    assert_eq!(
        outcome.context.bytes_after,
        estimated_context_bytes(&requests[0].messages) + estimated_context_bytes(second)
    );
    assert!(outcome.context.bytes_after < outcome.context.bytes_before);

    let compact = compaction_event(&events);
    assert_eq!(
        compact.data_field(config::FIELD_MESSAGES_BEFORE),
        Some(&json!(3))
    );
    assert_eq!(
        compact.data_field(config::FIELD_MESSAGES_AFTER),
        Some(&json!(3))
    );
    assert_eq!(
        compact.data_field(config::FIELD_MESSAGES_DROPPED),
        Some(&json!(0))
    );
    assert_eq!(
        compact.data_field(config::FIELD_TOOL_RESULTS_TRUNCATED),
        Some(&json!(1))
    );
    assert_eq!(
        compact.data_field(config::FIELD_BYTES_BEFORE),
        Some(&json!(estimated_context_bytes(&second_input)))
    );
    assert_eq!(
        compact.data_field(config::FIELD_BYTES_AFTER),
        Some(&json!(estimated_context_bytes(second)))
    );
    assert_eq!(compact.data_field(config::FIELD_BUDGET_BYTES), None);
    assert_eq!(
        compact.data_field(config::FIELD_OVER_BUDGET),
        Some(&json!(false))
    );
}

#[tokio::test]
async fn multiple_tool_results_in_current_round_are_all_kept_and_truncated() {
    let body = "R".repeat(1000);
    let mut tools = ToolRegistry::new();
    tools
        .register(
            BigTool {
                name: "alpha",
                body: body.clone(),
            },
            false,
        )
        .expect("register alpha");
    tools
        .register(
            BigTool {
                name: "beta",
                body: body.clone(),
            },
            false,
        )
        .expect("register beta");
    let provider = Arc::new(MockProvider::new(vec![
        tool_step(
            vec![call("call-a", "alpha", "{}"), call("call-b", "beta", "{}")],
            (1, 1),
        ),
        text_step(&["both done"], (1, 1)),
    ]));
    let policy = ContextPolicy::default().with_max_tool_result_bytes(128);
    let runtime = AgentRuntime::new(provider.clone(), Arc::new(tools), FixedGate::approve())
        .with_context_policy(policy);
    let (outcome, events) = run(&runtime, vec![ProviderMessage::User("two".to_owned())]).await;

    assert_eq!(outcome.status, TurnStatus::Completed);
    assert_eq!(terminal_event(&events).r#type, TerminalType::Done);
    let result_events: Vec<&RunEvent> = events
        .iter()
        .filter(|event| event.r#type == EventType::ToolResult)
        .collect();
    assert_eq!(result_events.len(), 2);
    assert!(
        result_events
            .iter()
            .all(|event| content(event) == body.as_str()),
        "tool_result events must carry the full results"
    );

    let requests = provider.recorded_requests();
    let second = &requests[1].messages;
    assert_eq!(second.len(), 4, "user + assistant + two tool results");
    assert_pairs_intact(second);
    let mut result_ids = BTreeSet::new();
    for message in second {
        let ProviderMessage::Tool {
            tool_call_id,
            content,
            ..
        } = message
        else {
            continue;
        };
        result_ids.insert(tool_call_id.clone());
        assert!(
            content.len() <= 128
                && content.contains("context truncated:")
                && content.contains("bytes omitted"),
            "each tool result must be truncated with an explicit marker: {tool_call_id}"
        );
        assert!(!content.is_empty());
    }
    assert_eq!(
        result_ids,
        BTreeSet::from(["call-a".to_owned(), "call-b".to_owned()])
    );

    assert_eq!(outcome.context.tool_results_truncated, 2);
    assert_eq!(outcome.context.messages_dropped, 0);
    assert_eq!(
        outcome
            .messages
            .iter()
            .filter(|message| matches!(message, ProviderMessage::Tool { content, .. } if content == &body))
            .count(),
        2,
        "outcome messages must keep both full tool results"
    );
}

#[tokio::test]
async fn total_budget_shrinks_retained_tool_results_without_dropping_current_round() {
    let current_call = call("call-now", "echo", "{}");
    let history = vec![
        ProviderMessage::System("SYS".to_owned()),
        ProviderMessage::User("old".to_owned()),
        ProviderMessage::Assistant {
            content: "old-answer".to_owned(),
            tool_calls: Vec::new(),
        },
        ProviderMessage::User("now".to_owned()),
        ProviderMessage::Assistant {
            content: String::new(),
            tool_calls: vec![current_call.clone()],
        },
        ProviderMessage::Tool {
            tool_call_id: "call-now".to_owned(),
            content: "x".repeat(5000),
            is_error: false,
        },
    ];
    let head = vec![history[0].clone(), history[3].clone(), history[4].clone()];
    let budget = estimated_context_bytes(&head) + 300;
    let policy = ContextPolicy::default()
        .with_max_total_bytes(budget)
        .with_summary_placeholder(false);
    let provider = Arc::new(MockProvider::new(vec![text_step(&["ok"], (1, 1))]));
    let runtime = AgentRuntime::new(
        provider.clone(),
        Arc::new(ToolRegistry::new()),
        FixedGate::approve(),
    )
    .with_context_policy(policy);
    let (outcome, events) = run(&runtime, history.clone()).await;

    assert_eq!(outcome.status, TurnStatus::Completed);
    assert_eq!(terminal_event(&events).r#type, TerminalType::Done);
    let requests = provider.recorded_requests();
    let sent = &requests[0].messages;
    assert_eq!(
        sent.len(),
        4,
        "system + current user + current tool call + tool result"
    );
    assert_eq!(&sent[..3], &head[..]);
    assert_pairs_intact(sent);
    let ProviderMessage::Tool {
        tool_call_id,
        content,
        is_error,
    } = &sent[3]
    else {
        panic!("current-round tool result must be kept as a message");
    };
    assert_eq!(tool_call_id, "call-now");
    assert!(!*is_error);
    assert!(
        estimated_context_bytes(sent) <= budget,
        "protected set must fit the total budget after shrinking tool results"
    );
    assert!(content.len() < 5000);
    assert!(content.contains("context truncated:"));
    assert!(content.contains("bytes omitted"));
    assert!(content.starts_with('x'));

    assert_eq!(outcome.context.messages_before, history.len());
    assert_eq!(outcome.context.messages_after, 4);
    assert_eq!(outcome.context.messages_dropped, 2);
    assert_eq!(outcome.context.tool_results_truncated, 1);
    assert_eq!(outcome.context.summaries_added, 0);
    assert_eq!(outcome.context.bytes_after, estimated_context_bytes(sent));
    assert_eq!(outcome.context.budget_bytes, Some(budget));
    assert!(!outcome.context.over_budget);

    let compact = compaction_event(&events);
    assert_eq!(
        compact.data_field(config::FIELD_MESSAGES_DROPPED),
        Some(&json!(2))
    );
    assert_eq!(
        compact.data_field(config::FIELD_TOOL_RESULTS_TRUNCATED),
        Some(&json!(1))
    );
    assert_eq!(
        compact.data_field(config::FIELD_BYTES_AFTER),
        Some(&json!(estimated_context_bytes(sent)))
    );
    assert_eq!(
        compact.data_field(config::FIELD_OVER_BUDGET),
        Some(&json!(false))
    );
    // 完整历史仍在 outcome 中，供下一轮按最新策略重新压缩。
    assert_eq!(&outcome.messages[..history.len()], &history[..]);
}

// ---------------------------------------------------------------------------
// 超限行为：安全失败 vs 显式超限发送
// ---------------------------------------------------------------------------

#[tokio::test]
async fn protected_overflow_fails_safely_before_provider_unless_send_is_selected() {
    let history = vec![
        ProviderMessage::System("S".repeat(300)),
        ProviderMessage::User("hi".to_owned()),
    ];
    let too_small = ContextPolicy::default().with_max_total_bytes(100);

    let provider = Arc::new(MockProvider::new(vec![text_step(&["never"], (1, 1))]));
    let runtime = AgentRuntime::new(
        provider.clone(),
        Arc::new(ToolRegistry::new()),
        FixedGate::approve(),
    )
    .with_context_policy(too_small.clone());
    let (outcome, events) = run(&runtime, history.clone()).await;

    assert_eq!(outcome.status, TurnStatus::Failed);
    assert_eq!(types(&events), vec![EventType::Error]);
    let terminal = terminal_event(&events);
    assert_eq!(terminal.r#type, TerminalType::Error);
    assert_eq!(
        terminal.error.and_then(|error| error.code).as_deref(),
        Some(config::CODE_CONTEXT_BUDGET_EXCEEDED)
    );
    assert!(
        provider.recorded_requests().is_empty(),
        "safe failure must happen before calling the provider"
    );
    assert_eq!(outcome.messages, history);
    assert_eq!(
        outcome
            .error
            .as_ref()
            .and_then(|error| error.code.as_deref()),
        Some(config::CODE_CONTEXT_BUDGET_EXCEEDED)
    );
    assert_eq!(outcome.context.requests, 1);
    assert_eq!(outcome.context.messages_before, history.len());
    assert_eq!(outcome.context.messages_dropped, 0);
    assert_eq!(
        outcome.context.bytes_before,
        estimated_context_bytes(&history)
    );
    assert_eq!(
        outcome.context.bytes_after,
        estimated_context_bytes(&history)
    );
    assert!(outcome.context.over_budget);

    // Send：显式允许在保护内容超预算时继续发送，并保留 over_budget 标记。
    let provider = Arc::new(MockProvider::new(vec![text_step(&["sent"], (1, 1))]));
    let policy = too_small.with_overflow_behavior(ContextOverflowBehavior::Send);
    let runtime = AgentRuntime::new(
        provider.clone(),
        Arc::new(ToolRegistry::new()),
        FixedGate::approve(),
    )
    .with_context_policy(policy);
    let (outcome, events) = run(&runtime, history.clone()).await;

    assert_eq!(outcome.status, TurnStatus::Completed);
    assert_eq!(terminal_event(&events).r#type, TerminalType::Done);
    assert_eq!(provider.recorded_requests()[0].messages, history);
    assert!(
        !events
            .iter()
            .any(|event| event.r#type == EventType::Compaction),
        "no content changed, so there is nothing to report as compaction"
    );
    assert!(outcome.context.over_budget);
    assert_eq!(
        outcome.context.bytes_after,
        estimated_context_bytes(&history)
    );
    assert!(outcome.context.bytes_after > 100);
    assert!(outcome.error.is_none());
}

// ---------------------------------------------------------------------------
// 审批 / 取消 / 每回合策略覆盖
// ---------------------------------------------------------------------------

#[tokio::test]
async fn approval_edit_keeps_protocol_and_truncates_only_provider_view() {
    let body = "z".repeat(1000);
    let full_result = format!("{body}:changed");
    let mut tools = ToolRegistry::new();
    tools
        .register(EchoLongTool { body: body.clone() }, true)
        .expect("register echo_long");
    let provider = Arc::new(MockProvider::new(vec![
        tool_step(
            vec![call("call-1", "echo_long", r#"{"text":"original"}"#)],
            (5, 1),
        ),
        text_step(&["edited done"], (6, 2)),
    ]));
    let policy = ContextPolicy::default().with_max_tool_result_bytes(120);
    let runtime = AgentRuntime::new(
        provider.clone(),
        Arc::new(tools),
        FixedGate::edit(r#"{"text":"changed"}"#),
    )
    .with_context_policy(policy);
    let (outcome, events) = run(&runtime, vec![ProviderMessage::User("use tool".to_owned())]).await;

    assert_eq!(outcome.status, TurnStatus::Completed);
    assert_eq!(
        types(&events),
        vec![
            EventType::Usage,
            EventType::ToolCall,
            EventType::Approval,
            EventType::ToolResult,
            EventType::Compaction,
            EventType::Text,
            EventType::Usage,
            EventType::Done,
        ]
    );
    assert_eq!(terminal_event(&events).r#type, TerminalType::Done);
    let result_event = events
        .iter()
        .find(|event| event.r#type == EventType::ToolResult)
        .expect("tool_result event");
    assert_eq!(content(result_event), full_result.as_str());

    let requests = provider.recorded_requests();
    assert_eq!(requests.len(), 2);
    let second = &requests[1].messages;
    assert_eq!(second.len(), 3);
    assert_pairs_intact(second);
    assert!(
        matches!(
            &second[1],
            ProviderMessage::Assistant { tool_calls, .. }
                if tool_calls == &[ToolCall::new("call-1", "echo_long", r#"{"text":"changed"}"#)]
        ),
        "assistant history must carry the edited arguments"
    );
    let ProviderMessage::Tool {
        tool_call_id,
        content,
        is_error,
    } = &second[2]
    else {
        panic!("expected tool result");
    };
    assert_eq!(tool_call_id, "call-1");
    assert!(!*is_error);
    assert!(content.len() <= 120);
    assert!(content.contains("context truncated:"));
    assert!(content.contains("bytes omitted"));
    assert_ne!(content, &full_result);

    // 审批事件记录模型原始参数（既有契约），历史里的参数已被 edit 替换。
    let approval_event = events
        .iter()
        .find(|event| event.r#type == EventType::Approval)
        .expect("approval event");
    assert_eq!(
        approval_event.data_field(config::FIELD_ARGUMENTS),
        Some(&json!(r#"{"text":"original"}"#))
    );
    assert_eq!(
        outcome.context.messages_after,
        1 + 3,
        "request 1 has 1 message, request 2 has user + assistant + tool"
    );
    assert_eq!(outcome.context.tool_results_truncated, 1);
    assert_eq!(outcome.context.messages_dropped, 0);
}

#[tokio::test]
async fn cancellation_during_approval_with_policy_keeps_single_cancelled_terminal_and_pairs() {
    let history = vec![
        ProviderMessage::System("SYS".to_owned()),
        ProviderMessage::User("old".to_owned()),
        ProviderMessage::Assistant {
            content: "old-answer".to_owned(),
            tool_calls: Vec::new(),
        },
        ProviderMessage::User("use tool".to_owned()),
    ];
    let provider = Arc::new(MockProvider::new(vec![tool_step(
        vec![call("call-1", "echo_long", r#"{"text":"hi"}"#)],
        (5, 1),
    )]));
    let mut tools = ToolRegistry::new();
    tools
        .register(
            EchoLongTool {
                body: "b".repeat(50),
            },
            true,
        )
        .expect("register echo_long");
    let policy = ContextPolicy::default()
        .with_keep_recent_turns(1)
        .with_max_tool_result_bytes(64);
    let runtime = Arc::new(
        AgentRuntime::new(provider.clone(), Arc::new(tools), Arc::new(PendingGate))
            .with_context_policy(policy),
    );
    let cancel = CancelHandle::new();
    let (sender, mut receiver) = mpsc::channel::<RunEvent>(64);
    let run_cancel = cancel.clone();
    let task = tokio::spawn(async move {
        runtime
            .run_turn(turn_request(history), &sender, &run_cancel)
            .await
    });

    let mut events = Vec::new();
    loop {
        let event = receiver.recv().await.expect("events arrive until approval");
        let is_approval = event.r#type == EventType::Approval;
        events.push(event);
        if is_approval {
            break;
        }
    }
    cancel.cancel();
    let outcome = tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("cancellation must not hang")
        .expect("task must not panic")
        .expect("turn returns an outcome");
    while let Some(event) = receiver.recv().await {
        events.push(event);
    }

    assert_eq!(outcome.status, TurnStatus::Cancelled);
    assert_eq!(
        types(&events),
        vec![
            EventType::Compaction,
            EventType::Usage,
            EventType::ToolCall,
            EventType::Approval,
            EventType::Cancelled,
        ]
    );
    assert_eq!(terminal_event(&events).r#type, TerminalType::Cancelled);
    assert!(outcome.error.is_none());
    // 取消时为未完成调用补位的错误工具消息仍保留，配对完整。
    assert_eq!(outcome.messages.len(), 6);
    assert_pairs_intact(&outcome.messages);
    let ProviderMessage::Tool {
        content, is_error, ..
    } = outcome.messages.last().expect("cancelled tool message")
    else {
        panic!("last message must be the cancelled tool result");
    };
    assert!(*is_error);
    assert_eq!(content, r#"{"error":"tool call cancelled"}"#);

    let requests = provider.recorded_requests();
    assert_eq!(
        requests.len(),
        1,
        "cancelled turn must not call the provider again"
    );
    let first = &requests[0].messages;
    assert_eq!(first.len(), 3, "system + placeholder + current user");
    assert_eq!(first[0], ProviderMessage::System("SYS".to_owned()));
    assert!(is_placeholder(&first[1]));
    assert_eq!(first[2], ProviderMessage::User("use tool".to_owned()));
    assert_eq!(
        outcome.context.messages_dropped, 2,
        "old round dropped in the single request that was made"
    );
}

#[tokio::test]
async fn per_turn_policy_override_does_not_mutate_runtime_default() {
    let provider = Arc::new(MockProvider::new(vec![
        text_step(&["one"], (1, 1)),
        text_step(&["two"], (1, 1)),
    ]));
    let runtime = AgentRuntime::new(
        provider.clone(),
        Arc::new(ToolRegistry::new()),
        FixedGate::approve(),
    );
    let history = vec![
        ProviderMessage::System("SYS".to_owned()),
        ProviderMessage::User("old".to_owned()),
        ProviderMessage::Assistant {
            content: "old-answer".to_owned(),
            tool_calls: Vec::new(),
        },
        ProviderMessage::User("now".to_owned()),
    ];
    let policy = ContextPolicy::default().with_keep_recent_turns(1);

    let (sender, mut receiver) = mpsc::channel(64);
    let cancel = CancelHandle::new();
    let outcome = runtime
        .run_turn_with_context_policy(turn_request(history.clone()), &sender, &cancel, &policy)
        .await
        .expect("turn returns an outcome");
    drop(sender);
    let events = drain(&mut receiver);
    assert_eq!(outcome.status, TurnStatus::Completed);
    assert_eq!(terminal_event(&events).r#type, TerminalType::Done);
    assert_eq!(outcome.context.messages_dropped, 2);
    assert_eq!(provider.recorded_requests()[0].messages.len(), 3);
    assert!(
        events
            .iter()
            .any(|event| event.r#type == EventType::Compaction)
    );

    // 同一运行时的下一次调用回到默认策略：完整历史、无 compaction 事件。
    let (outcome, events) = run(&runtime, history.clone()).await;
    assert_eq!(outcome.status, TurnStatus::Completed);
    assert_eq!(terminal_event(&events).r#type, TerminalType::Done);
    assert_eq!(provider.recorded_requests()[1].messages, history);
    assert_eq!(outcome.context.messages_dropped, 0);
    assert!(
        !events
            .iter()
            .any(|event| event.r#type == EventType::Compaction)
    );
}

// ---------------------------------------------------------------------------
// 真实本地 HTTP Provider stub 端到端
// ---------------------------------------------------------------------------

struct StubServer {
    addr: SocketAddr,
    requests: Arc<Mutex<Vec<String>>>,
    accept: tokio::task::JoinHandle<()>,
}

impl Drop for StubServer {
    fn drop(&mut self) {
        self.accept.abort();
    }
}

async fn spawn_stub_server() -> StubServer {
    let listener = TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("bind loopback stub");
    let addr = listener.local_addr().expect("read stub address");
    let requests: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let accept = {
        let requests = Arc::clone(&requests);
        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let requests = Arc::clone(&requests);
                tokio::spawn(async move {
                    let Some(body) = read_http_body(&mut stream).await else {
                        return;
                    };
                    requests
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .push(body);
                    let text_chunk = json!({
                        "id": "chatcmpl-stub",
                        "object": "chat.completion.chunk",
                        "created": 1,
                        "model": "stub-model",
                        "choices": [{
                            "index": 0,
                            "delta": {"content": "stub reply"},
                            "finish_reason": null
                        }]
                    });
                    let finish_chunk = json!({
                        "choices": [{
                            "index": 0,
                            "delta": {},
                            "finish_reason": "stop"
                        }]
                    });
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nConnection: close\r\n\r\ndata: {text_chunk}\n\ndata: {finish_chunk}\n\ndata: [DONE]\n\n"
                    );
                    let _ = stream.write_all(response.as_bytes()).await;
                    let _ = stream.flush().await;
                    let _ = stream.shutdown().await;
                });
            }
        })
    };
    StubServer {
        addr,
        requests,
        accept,
    }
}

async fn read_http_body(stream: &mut TcpStream) -> Option<String> {
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 4096];
    let header_end = loop {
        let read = stream.read(&mut chunk).await.ok()?;
        if read == 0 {
            return None;
        }
        buffer.extend_from_slice(&chunk[..read]);
        if let Some(position) = buffer.windows(4).position(|window| window == b"\r\n\r\n") {
            break position + 4;
        }
        if buffer.len() > 1024 * 1024 {
            return None;
        }
    };
    let head = String::from_utf8_lossy(&buffer[..header_end]).into_owned();
    let mut content_length = 0usize;
    for line in head.lines() {
        if let Some((name, value)) = line.split_once(':') {
            if name.eq_ignore_ascii_case("content-length") {
                content_length = value.trim().parse::<usize>().unwrap_or(0);
            }
        }
    }
    while buffer.len() < header_end + content_length {
        let read = stream.read(&mut chunk).await.ok()?;
        if read == 0 {
            break;
        }
        buffer.extend_from_slice(&chunk[..read]);
    }
    let end = (header_end + content_length).min(buffer.len());
    Some(String::from_utf8_lossy(&buffer[header_end..end]).into_owned())
}

#[tokio::test]
async fn http_provider_request_body_shrinks_and_final_reply_still_succeeds() {
    let server = spawn_stub_server().await;
    let base_url = format!("http://{}/v1", server.addr);
    let new_provider = || {
        Arc::new(
            OpenAiCompatibleProvider::new(OpenAiCompatibleConfig::new(
                base_url.clone(),
                "stub-model",
                "sk-test-context-budget",
            ))
            .expect("build OpenAI-compatible provider"),
        )
    };

    let large_tool_body = "猫".repeat(4000);
    let history = vec![
        ProviderMessage::System("SYS-RULES".to_owned()),
        ProviderMessage::User("old question".to_owned()),
        ProviderMessage::Assistant {
            content: String::new(),
            tool_calls: vec![call("call-old", "echo", "{}")],
        },
        ProviderMessage::Tool {
            tool_call_id: "call-old".to_owned(),
            content: "old-tool-output".repeat(300),
            is_error: false,
        },
        ProviderMessage::Assistant {
            content: "old answer".to_owned(),
            tool_calls: Vec::new(),
        },
        ProviderMessage::User("current question".to_owned()),
        ProviderMessage::Assistant {
            content: String::new(),
            tool_calls: vec![call("call-now", "echo", r#"{"text":"now"}"#)],
        },
        ProviderMessage::Tool {
            tool_call_id: "call-now".to_owned(),
            content: large_tool_body.clone(),
            is_error: false,
        },
    ];

    // 基线：默认策略把完整历史原样发给真实 HTTP Provider。
    let baseline_runtime = AgentRuntime::new(
        new_provider(),
        Arc::new(ToolRegistry::new()),
        FixedGate::approve(),
    );
    let (baseline_outcome, baseline_events) = run(&baseline_runtime, history.clone()).await;
    assert_eq!(baseline_outcome.status, TurnStatus::Completed);
    assert_eq!(baseline_outcome.finish_reason.as_deref(), Some("stop"));
    assert_eq!(terminal_event(&baseline_events).r#type, TerminalType::Done);
    assert_eq!(baseline_outcome.context.messages_dropped, 0);
    assert_eq!(baseline_outcome.context.messages_after, history.len());

    // 启用策略：删旧轮次 + 截断当前轮的大工具结果 + 摘要占位。
    let policy = ContextPolicy::default()
        .with_keep_recent_turns(1)
        .with_max_tool_result_bytes(256)
        .with_max_total_bytes(2048);
    let runtime = AgentRuntime::new(
        new_provider(),
        Arc::new(ToolRegistry::new()),
        FixedGate::approve(),
    )
    .with_context_policy(policy);
    let (outcome, events) = run(&runtime, history.clone()).await;

    assert_eq!(outcome.status, TurnStatus::Completed);
    assert_eq!(outcome.finish_reason.as_deref(), Some("stop"));
    assert_eq!(terminal_event(&events).r#type, TerminalType::Done);
    assert!(
        events
            .iter()
            .any(|event| event.r#type == EventType::Text && content(event) == "stub reply"),
        "the real provider must still stream the final reply"
    );
    assert_eq!(outcome.context.requests, 1);
    assert_eq!(outcome.context.messages_dropped, 4);
    assert_eq!(outcome.context.tool_results_truncated, 1);
    assert_eq!(outcome.context.summaries_added, 1);
    assert!(outcome.context.bytes_after < outcome.context.bytes_before);
    assert!(outcome.context.bytes_after <= 2048);
    assert!(!outcome.context.over_budget);

    let bodies = server
        .requests
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone();
    assert_eq!(bodies.len(), 2, "one request per turn");
    let baseline_body: Value =
        serde_json::from_str(&bodies[0]).expect("baseline request body must be JSON");
    let compact_body: Value =
        serde_json::from_str(&bodies[1]).expect("compacted request body must be JSON");
    assert!(
        bodies[1].len() < bodies[0].len(),
        "compacted HTTP body ({} bytes) must be smaller than baseline ({} bytes)",
        bodies[1].len(),
        bodies[0].len()
    );
    let baseline_messages = baseline_body["messages"]
        .as_array()
        .expect("messages array");
    let compact_messages = compact_body["messages"].as_array().expect("messages array");
    assert_eq!(baseline_messages.len(), history.len());
    assert_eq!(
        compact_messages.len(),
        5,
        "system + placeholder + user + assistant + truncated tool"
    );
    assert_eq!(compact_body["model"], json!("stub-model"));
    assert_eq!(baseline_body["model"], json!("stub-model"));

    let compact_text = &bodies[1];
    assert!(compact_text.contains("SYS-RULES"));
    assert!(compact_text.contains("current question"));
    assert!(compact_text.contains("runtime context notice"));
    assert!(compact_text.contains("context truncated:"));
    assert!(compact_text.contains("bytes omitted"));
    assert!(
        !compact_text.contains("call-old"),
        "the old round (including its tool call) must not leak into the compacted request"
    );
    assert!(
        !compact_text.contains(&"猫".repeat(1000)),
        "the huge tool result must be truncated in the real HTTP body"
    );
}
