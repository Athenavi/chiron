//! 回合运行时集成测试：全部使用 MockProvider / 本地假实现，不走网络。

use std::sync::{Arc, Mutex};
use std::time::Duration;

use chiron_engine::config;
use chiron_engine::{
    AgentRuntime, ApprovalArguments, ApprovalDecision, ApprovalFuture, ApprovalGate,
    ApprovalRequest, CancelHandle, EventType, MockProvider, MockStep, Provider, ProviderError,
    ProviderEvent, ProviderFuture, ProviderMessage, ProviderRequest, ProviderStream, RunEvent,
    TerminalEvent, TerminalTracker, TerminalType, Tool, ToolApproval, ToolCall, ToolDefinition,
    ToolFuture, ToolRegistry, TurnRequest, TurnStatus, Usage,
};
use futures_util::StreamExt;
use serde_json::{Map, Value, json};
use tokio::sync::mpsc;

const CAPACITY: usize = 64;

type Seen = Arc<Mutex<Vec<Map<String, Value>>>>;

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

fn request(session: &str, text: &str) -> TurnRequest {
    TurnRequest {
        session_id: session.to_owned(),
        turn_id: "turn-1".to_owned(),
        messages: vec![ProviderMessage::User(text.to_owned())],
    }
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

/// 顺带断言：所有事件都满足终态契约，且整段流恰好一个终态。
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

struct EchoTool {
    seen: Seen,
}

impl Tool for EchoTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "echo".to_owned(),
            description: "Echo the text argument".to_owned(),
            parameters: json!({
                "type": "object",
                "properties": { "text": { "type": "string" } },
                "required": ["text"],
            }),
        }
    }

    fn execute(&self, arguments: Map<String, Value>) -> ToolFuture<'_> {
        self.seen.lock().unwrap().push(arguments.clone());
        Box::pin(async move {
            let text = arguments
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or_default();
            Ok(format!("echo:{text}"))
        })
    }
}

fn registry(requires_approval: bool) -> (Arc<ToolRegistry>, Seen) {
    let seen: Seen = Arc::new(Mutex::new(Vec::new()));
    let mut registry = ToolRegistry::new();
    registry
        .register(EchoTool { seen: seen.clone() }, requires_approval)
        .expect("echo registers once");
    (Arc::new(registry), seen)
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

    fn reject(reason: &str) -> Arc<dyn ApprovalGate> {
        Arc::new(Self {
            decision: ApprovalDecision::Reject,
            arguments: None,
            reason: Some(reason.to_owned()),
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

struct HangingProvider;

impl Provider for HangingProvider {
    fn stream(&self, _request: ProviderRequest) -> ProviderFuture<'_> {
        let stream = futures_util::stream::iter([ProviderEvent::TextDelta("partial".to_owned())])
            .chain(futures_util::stream::pending::<ProviderEvent>());
        Box::pin(async move { Ok(Box::pin(stream) as ProviderStream) })
    }
}

struct HangingThinkingProvider;

impl Provider for HangingThinkingProvider {
    fn stream(&self, _request: ProviderRequest) -> ProviderFuture<'_> {
        let stream =
            futures_util::stream::iter([ProviderEvent::ThinkingDelta("思考中".to_owned())])
                .chain(futures_util::stream::pending::<ProviderEvent>());
        Box::pin(async move { Ok(Box::pin(stream) as ProviderStream) })
    }
}

#[tokio::test]
async fn streams_text_chunks_in_order_and_ends_with_done() {
    let provider = Arc::new(MockProvider::new(vec![text_step(&["Hel", "lo"], (3, 2))]));
    let runtime = AgentRuntime::new(
        provider.clone(),
        Arc::new(ToolRegistry::new()),
        FixedGate::approve(),
    );
    let (tx, mut rx) = mpsc::channel(CAPACITY);
    let cancel = CancelHandle::new();

    let outcome = runtime
        .run_turn(request("session-1", "hi"), &tx, &cancel)
        .await
        .expect("turn returns an outcome");
    let events = drain(&mut rx);

    assert_eq!(
        types(&events),
        vec![
            EventType::Text,
            EventType::Text,
            EventType::Usage,
            EventType::Done
        ]
    );
    assert_eq!(content(&events[0]), "Hel");
    assert_eq!(content(&events[1]), "lo");
    assert_eq!(
        events.iter().map(|event| event.seq).collect::<Vec<_>>(),
        vec![Some(1), Some(2), Some(3), Some(4)]
    );
    assert_eq!(events[0].id.as_deref(), Some("turn-1:1"));
    assert_eq!(
        events[2].data_field(config::FIELD_INPUT_TOKENS),
        Some(&json!(3))
    );
    assert_eq!(
        events[2].data_field(config::FIELD_OUTPUT_TOKENS),
        Some(&json!(2))
    );
    assert_eq!(
        events[3].data_field(config::FIELD_OUTPUT_TOKENS),
        Some(&json!(2))
    );

    let terminal = terminal_event(&events);
    assert_eq!(terminal.r#type, TerminalType::Done);
    assert_eq!(terminal.finish_reason.as_deref(), Some("stop"));
    assert_eq!(
        terminal
            .usage
            .as_ref()
            .and_then(|usage| usage.get(config::FIELD_INPUT_TOKENS)),
        Some(&json!(3))
    );

    assert_eq!(outcome.status, TurnStatus::Completed);
    assert_eq!(outcome.finish_reason.as_deref(), Some("stop"));
    assert_eq!(outcome.usage, usage(3, 2));
    assert_eq!(
        outcome.messages,
        vec![
            ProviderMessage::User("hi".to_owned()),
            ProviderMessage::Assistant {
                content: "Hello".to_owned(),
                tool_calls: Vec::new(),
            },
        ]
    );
    let requests = provider.recorded_requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(
        requests[0].messages,
        vec![ProviderMessage::User("hi".to_owned())]
    );
    assert!(requests[0].tools.is_empty());
}

#[tokio::test]
async fn streams_thinking_and_text_in_arrival_order_without_persisting_thinking() {
    let provider = Arc::new(MockProvider::new(vec![Ok(vec![
        ProviderEvent::ThinkingDelta("先想".to_owned()),
        ProviderEvent::TextDelta("Hel".to_owned()),
        ProviderEvent::ThinkingDelta(String::new()),
        ProviderEvent::ThinkingDelta("再想".to_owned()),
        ProviderEvent::TextDelta(String::new()),
        ProviderEvent::TextDelta("lo".to_owned()),
        ProviderEvent::Finished {
            finish_reason: Some("stop".to_owned()),
            usage: usage(3, 2),
        },
    ])]));
    let runtime = AgentRuntime::new(
        provider.clone(),
        Arc::new(ToolRegistry::new()),
        FixedGate::approve(),
    );
    let (tx, mut rx) = mpsc::channel(CAPACITY);
    let cancel = CancelHandle::new();

    let outcome = runtime
        .run_turn(request("session-1", "hi"), &tx, &cancel)
        .await
        .expect("turn returns an outcome");
    let events = drain(&mut rx);

    assert_eq!(
        types(&events),
        vec![
            EventType::Thinking,
            EventType::Text,
            EventType::Thinking,
            EventType::Text,
            EventType::Usage,
            EventType::Done,
        ]
    );
    for (event, expected) in events.iter().zip(["先想", "Hel", "再想", "lo"]) {
        assert_eq!(content(event), expected);
    }
    assert_eq!(
        events.iter().map(|event| event.seq).collect::<Vec<_>>(),
        vec![Some(1), Some(2), Some(3), Some(4), Some(5), Some(6)]
    );
    assert_eq!(events[0].id.as_deref(), Some("turn-1:1"));
    assert_eq!(events[1].id.as_deref(), Some("turn-1:2"));

    assert_eq!(outcome.status, TurnStatus::Completed);
    assert_eq!(
        outcome.messages,
        vec![
            ProviderMessage::User("hi".to_owned()),
            ProviderMessage::Assistant {
                content: "Hello".to_owned(),
                tool_calls: Vec::new(),
            },
        ]
    );
    assert_eq!(terminal_event(&events).r#type, TerminalType::Done);
    assert_eq!(provider.recorded_requests().len(), 1);
}

#[tokio::test]
async fn cancellation_mid_thinking_stream_emits_single_cancelled_terminal() {
    let runtime = Arc::new(AgentRuntime::new(
        Arc::new(HangingThinkingProvider),
        Arc::new(ToolRegistry::new()),
        FixedGate::approve(),
    ));
    let cancel = CancelHandle::new();
    let (tx, mut rx) = mpsc::channel(CAPACITY);
    let run_cancel = cancel.clone();
    let task = tokio::spawn(async move {
        runtime
            .run_turn(request("session-1", "hi"), &tx, &run_cancel)
            .await
    });

    let first = rx.recv().await.expect("first event arrives");
    assert_eq!(first.r#type, EventType::Thinking);
    assert_eq!(content(&first), "思考中");
    cancel.cancel();

    let outcome = tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("cancellation must not hang")
        .expect("task must not panic")
        .expect("turn returns an outcome");
    let mut events = vec![first];
    while let Some(event) = rx.recv().await {
        events.push(event);
    }

    assert_eq!(
        types(&events),
        vec![EventType::Thinking, EventType::Cancelled]
    );
    assert_eq!(terminal_event(&events).r#type, TerminalType::Cancelled);
    assert_eq!(outcome.status, TurnStatus::Cancelled);
    assert!(outcome.error.is_none());
    // 取消时思考内容不写入助手消息，也不补空助手消息。
    assert_eq!(
        outcome.messages,
        vec![ProviderMessage::User("hi".to_owned())]
    );
}

#[tokio::test]
async fn provider_failure_after_thinking_emits_error_and_persists_only_text() {
    let provider = Arc::new(MockProvider::new(vec![Ok(vec![
        ProviderEvent::ThinkingDelta("ponder".to_owned()),
        ProviderEvent::TextDelta("partial".to_owned()),
        ProviderEvent::Failed(
            ProviderError::new("upstream reset")
                .with_code("upstream_reset")
                .with_retryable(true),
        ),
    ])]));
    let runtime = AgentRuntime::new(
        provider.clone(),
        Arc::new(ToolRegistry::new()),
        FixedGate::approve(),
    );
    let (tx, mut rx) = mpsc::channel(CAPACITY);
    let cancel = CancelHandle::new();

    let outcome = runtime
        .run_turn(request("session-1", "hi"), &tx, &cancel)
        .await
        .expect("turn returns an outcome");
    let events = drain(&mut rx);

    assert_eq!(
        types(&events),
        vec![EventType::Thinking, EventType::Text, EventType::Error]
    );
    assert_eq!(content(&events[0]), "ponder");
    assert_eq!(content(&events[1]), "partial");
    let terminal = terminal_event(&events);
    assert_eq!(terminal.r#type, TerminalType::Error);
    assert_eq!(
        terminal.error.and_then(|error| error.code).as_deref(),
        Some("upstream_reset")
    );
    assert_eq!(outcome.status, TurnStatus::Failed);
    assert_eq!(
        outcome.messages,
        vec![
            ProviderMessage::User("hi".to_owned()),
            ProviderMessage::Assistant {
                content: "partial".to_owned(),
                tool_calls: Vec::new(),
            },
        ]
    );
}

#[tokio::test]
async fn thinking_surrounds_tool_turns_and_stays_out_of_provider_messages() {
    let provider = Arc::new(MockProvider::new(vec![
        Ok(vec![
            ProviderEvent::ThinkingDelta("decide".to_owned()),
            ProviderEvent::TextDelta("calling".to_owned()),
            ProviderEvent::ToolCall(call("call-1", "echo", r#"{"text":"hi"}"#)),
            ProviderEvent::Finished {
                finish_reason: Some("tool_calls".to_owned()),
                usage: usage(5, 1),
            },
        ]),
        Ok(vec![
            ProviderEvent::ThinkingDelta("reflect".to_owned()),
            ProviderEvent::TextDelta("done".to_owned()),
            ProviderEvent::Finished {
                finish_reason: Some("stop".to_owned()),
                usage: usage(7, 2),
            },
        ]),
    ]));
    let (tools, _) = registry(false);
    let runtime = AgentRuntime::new(provider.clone(), tools, FixedGate::approve());
    let (tx, mut rx) = mpsc::channel(CAPACITY);
    let cancel = CancelHandle::new();

    let outcome = runtime
        .run_turn(request("session-1", "use echo"), &tx, &cancel)
        .await
        .expect("turn returns an outcome");
    let events = drain(&mut rx);

    assert_eq!(
        types(&events),
        vec![
            EventType::Thinking,
            EventType::Text,
            EventType::Usage,
            EventType::ToolCall,
            EventType::ToolResult,
            EventType::Thinking,
            EventType::Text,
            EventType::Usage,
            EventType::Done,
        ]
    );
    assert_eq!(content(&events[0]), "decide");
    assert_eq!(content(&events[1]), "calling");
    assert_eq!(content(&events[5]), "reflect");
    assert_eq!(content(&events[6]), "done");

    assert_eq!(outcome.status, TurnStatus::Completed);
    assert_eq!(outcome.usage, usage(12, 3));
    assert_eq!(
        outcome.messages,
        vec![
            ProviderMessage::User("use echo".to_owned()),
            ProviderMessage::Assistant {
                content: "calling".to_owned(),
                tool_calls: vec![call("call-1", "echo", r#"{"text":"hi"}"#)],
            },
            ProviderMessage::Tool {
                tool_call_id: "call-1".to_owned(),
                content: "echo:hi".to_owned(),
                is_error: false,
            },
            ProviderMessage::Assistant {
                content: "done".to_owned(),
                tool_calls: Vec::new(),
            },
        ]
    );

    // 回灌给 Provider 的历史里只有正文与工具消息，思考增量不进入任何 ProviderMessage。
    let requests = provider.recorded_requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(
        requests[1].messages,
        vec![
            ProviderMessage::User("use echo".to_owned()),
            ProviderMessage::Assistant {
                content: "calling".to_owned(),
                tool_calls: vec![call("call-1", "echo", r#"{"text":"hi"}"#)],
            },
            ProviderMessage::Tool {
                tool_call_id: "call-1".to_owned(),
                content: "echo:hi".to_owned(),
                is_error: false,
            },
        ]
    );
    assert_eq!(terminal_event(&events).r#type, TerminalType::Done);
}

#[tokio::test]
async fn approved_tool_call_executes_and_feeds_result_back() {
    let provider = Arc::new(MockProvider::new(vec![
        tool_step(vec![call("call-1", "echo", r#"{"text":"hi"}"#)], (5, 1)),
        text_step(&["done"], (7, 2)),
    ]));
    let (tools, seen) = registry(true);
    let runtime = AgentRuntime::new(provider.clone(), tools, FixedGate::approve());
    let (tx, mut rx) = mpsc::channel(CAPACITY);
    let cancel = CancelHandle::new();

    let outcome = runtime
        .run_turn(request("session-1", "use echo"), &tx, &cancel)
        .await
        .expect("turn returns an outcome");
    let events = drain(&mut rx);

    assert_eq!(
        types(&events),
        vec![
            EventType::Usage,
            EventType::ToolCall,
            EventType::Approval,
            EventType::ToolResult,
            EventType::Text,
            EventType::Usage,
            EventType::Done
        ]
    );
    assert_eq!(
        events[1].data_field(config::FIELD_ID),
        Some(&json!("call-1"))
    );
    assert_eq!(
        events[1].data_field(config::FIELD_NAME),
        Some(&json!("echo"))
    );
    assert_eq!(
        events[1].data_field(config::FIELD_ARGUMENTS),
        Some(&json!(r#"{"text":"hi"}"#))
    );
    assert_eq!(
        events[2].data_field(config::FIELD_ID),
        Some(&json!("call-1"))
    );
    assert_eq!(
        events[2].data_field(config::FIELD_NAME),
        Some(&json!("echo"))
    );
    assert_eq!(content(&events[3]), "echo:hi");
    assert_eq!(
        events[3].data_field(config::FIELD_BYTES),
        Some(&json!("echo:hi".len()))
    );
    assert!(events[3].data_field(config::FIELD_ERROR).is_none());
    assert_eq!(content(&events[4]), "done");

    assert_eq!(
        *seen.lock().unwrap(),
        vec![json!({"text": "hi"}).as_object().unwrap().clone()]
    );
    let requests = provider.recorded_requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].tools.len(), 1);
    assert_eq!(requests[0].tools[0].name, "echo");
    assert_eq!(
        requests[1].messages,
        vec![
            ProviderMessage::User("use echo".to_owned()),
            ProviderMessage::Assistant {
                content: String::new(),
                tool_calls: vec![call("call-1", "echo", r#"{"text":"hi"}"#)],
            },
            ProviderMessage::Tool {
                tool_call_id: "call-1".to_owned(),
                content: "echo:hi".to_owned(),
                is_error: false,
            },
        ]
    );

    let terminal = terminal_event(&events);
    assert_eq!(terminal.r#type, TerminalType::Done);
    assert_eq!(
        terminal
            .usage
            .as_ref()
            .and_then(|usage| usage.get(config::FIELD_INPUT_TOKENS)),
        Some(&json!(12))
    );
    assert_eq!(
        terminal
            .usage
            .as_ref()
            .and_then(|usage| usage.get(config::FIELD_OUTPUT_TOKENS)),
        Some(&json!(3))
    );
    assert_eq!(outcome.status, TurnStatus::Completed);
    assert_eq!(outcome.usage, usage(12, 3));
}

#[tokio::test]
async fn rejected_tool_call_feeds_denial_back_without_executing() {
    let provider = Arc::new(MockProvider::new(vec![
        tool_step(vec![call("call-1", "echo", r#"{"text":"hi"}"#)], (5, 1)),
        text_step(&["denied"], (4, 1)),
    ]));
    let (tools, seen) = registry(true);
    let runtime = AgentRuntime::new(provider.clone(), tools, FixedGate::reject("not now"));
    let (tx, mut rx) = mpsc::channel(CAPACITY);
    let cancel = CancelHandle::new();

    let outcome = runtime
        .run_turn(request("session-1", "use echo"), &tx, &cancel)
        .await
        .expect("turn returns an outcome");
    let events = drain(&mut rx);

    assert_eq!(
        types(&events),
        vec![
            EventType::Usage,
            EventType::ToolCall,
            EventType::Approval,
            EventType::ToolResult,
            EventType::Text,
            EventType::Usage,
            EventType::Done
        ]
    );
    assert_eq!(
        events[3].data_field(config::FIELD_ERROR),
        Some(&json!(true))
    );
    assert_eq!(
        content(&events[3]),
        r#"{"error":"Tool 'echo' denied by user: not now"}"#
    );
    assert!(seen.lock().unwrap().is_empty());

    let requests = provider.recorded_requests();
    assert_eq!(
        requests[1].messages.last(),
        Some(&ProviderMessage::Tool {
            tool_call_id: "call-1".to_owned(),
            content: r#"{"error":"Tool 'echo' denied by user: not now"}"#.to_owned(),
            is_error: true,
        })
    );
    assert_eq!(outcome.status, TurnStatus::Completed);
    assert_eq!(terminal_event(&events).r#type, TerminalType::Done);
}

#[tokio::test]
async fn edited_approval_executes_with_edited_arguments() {
    let provider = Arc::new(MockProvider::new(vec![
        tool_step(
            vec![call("call-1", "echo", r#"{"text":"original"}"#)],
            (5, 1),
        ),
        text_step(&["edited"], (6, 2)),
    ]));
    let (tools, seen) = registry(true);
    let runtime = AgentRuntime::new(
        provider.clone(),
        tools,
        FixedGate::edit(r#"{"text":"changed"}"#),
    );
    let (tx, mut rx) = mpsc::channel(CAPACITY);
    let cancel = CancelHandle::new();

    let outcome = runtime
        .run_turn(request("session-1", "use echo"), &tx, &cancel)
        .await
        .expect("turn returns an outcome");
    let events = drain(&mut rx);

    assert_eq!(
        types(&events),
        vec![
            EventType::Usage,
            EventType::ToolCall,
            EventType::Approval,
            EventType::ToolResult,
            EventType::Text,
            EventType::Usage,
            EventType::Done
        ]
    );
    assert_eq!(content(&events[3]), "echo:changed");
    assert_eq!(
        *seen.lock().unwrap(),
        vec![json!({"text": "changed"}).as_object().unwrap().clone()]
    );
    assert!(
        provider.recorded_requests()[1]
            .messages
            .iter()
            .any(|message| matches!(
                message,
                ProviderMessage::Assistant { tool_calls, .. }
                    if tool_calls
                        == &[ToolCall::new("call-1", "echo", r#"{"text":"changed"}"#)]
            )),
        "assistant history must carry the edited arguments, not the model's original ones"
    );
    assert!(matches!(
        provider.recorded_requests()[1].messages.last(),
        Some(ProviderMessage::Tool { content, is_error: false, .. }) if content == "echo:changed"
    ));
    assert_eq!(outcome.status, TurnStatus::Completed);
}

#[tokio::test]
async fn cancellation_mid_stream_emits_single_cancelled_terminal() {
    let runtime = Arc::new(AgentRuntime::new(
        Arc::new(HangingProvider),
        Arc::new(ToolRegistry::new()),
        FixedGate::approve(),
    ));
    let cancel = CancelHandle::new();
    let (tx, mut rx) = mpsc::channel(CAPACITY);
    let run_cancel = cancel.clone();
    let task = tokio::spawn(async move {
        runtime
            .run_turn(request("session-1", "hi"), &tx, &run_cancel)
            .await
    });

    let first = rx.recv().await.expect("first event arrives");
    assert_eq!(first.r#type, EventType::Text);
    assert_eq!(content(&first), "partial");
    cancel.cancel();

    let outcome = tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("cancellation must not hang")
        .expect("task must not panic")
        .expect("turn returns an outcome");
    let mut events = vec![first];
    while let Some(event) = rx.recv().await {
        events.push(event);
    }

    assert_eq!(types(&events), vec![EventType::Text, EventType::Cancelled]);
    assert_eq!(terminal_event(&events).r#type, TerminalType::Cancelled);
    assert_eq!(outcome.status, TurnStatus::Cancelled);
    assert!(outcome.error.is_none());
    assert_eq!(
        outcome.messages,
        vec![
            ProviderMessage::User("hi".to_owned()),
            ProviderMessage::Assistant {
                content: "partial".to_owned(),
                tool_calls: Vec::new(),
            },
        ]
    );
}

#[tokio::test]
async fn provider_failure_mid_stream_emits_error_terminal_with_payload() {
    let provider = Arc::new(MockProvider::new(vec![Ok(vec![
        ProviderEvent::TextDelta("oops".to_owned()),
        ProviderEvent::Failed(
            ProviderError::new("upstream reset")
                .with_code("upstream_reset")
                .with_retryable(true),
        ),
    ])]));
    let runtime = AgentRuntime::new(
        provider.clone(),
        Arc::new(ToolRegistry::new()),
        FixedGate::approve(),
    );
    let (tx, mut rx) = mpsc::channel(CAPACITY);
    let cancel = CancelHandle::new();

    let outcome = runtime
        .run_turn(request("session-1", "hi"), &tx, &cancel)
        .await
        .expect("turn returns an outcome");
    let events = drain(&mut rx);

    assert_eq!(types(&events), vec![EventType::Text, EventType::Error]);
    let payload = events[1]
        .data_field(config::FIELD_ERROR)
        .and_then(Value::as_object)
        .expect("error terminal carries an error object");
    assert_eq!(
        payload.get(config::FIELD_CODE),
        Some(&json!("upstream_reset"))
    );
    assert_eq!(payload.get(config::FIELD_RETRYABLE), Some(&json!(true)));
    assert_eq!(
        payload.get(config::FIELD_MESSAGE),
        Some(&json!("upstream reset"))
    );
    assert_eq!(content(&events[1]), "upstream reset");

    let terminal = terminal_event(&events);
    assert_eq!(terminal.r#type, TerminalType::Error);
    let terminal_payload = terminal.error.expect("terminal error payload");
    assert_eq!(terminal_payload.code.as_deref(), Some("upstream_reset"));
    assert!(terminal_payload.is_retryable());
    assert_eq!(outcome.status, TurnStatus::Failed);
    assert_eq!(
        outcome
            .error
            .as_ref()
            .and_then(|error| error.code.as_deref()),
        Some("upstream_reset")
    );
    assert_eq!(
        outcome.messages,
        vec![
            ProviderMessage::User("hi".to_owned()),
            ProviderMessage::Assistant {
                content: "oops".to_owned(),
                tool_calls: Vec::new(),
            },
        ]
    );
}

#[tokio::test]
async fn cancellation_during_approval_repairs_pending_tool_messages() {
    let provider = Arc::new(MockProvider::new(vec![tool_step(
        vec![call("call-1", "echo", r#"{"text":"hi"}"#)],
        (5, 1),
    )]));
    let (tools, seen) = registry(true);
    let runtime = Arc::new(AgentRuntime::new(provider, tools, Arc::new(PendingGate)));
    let cancel = CancelHandle::new();
    let (tx, mut rx) = mpsc::channel(CAPACITY);
    let run_cancel = cancel.clone();
    let task = tokio::spawn(async move {
        runtime
            .run_turn(request("session-1", "use echo"), &tx, &run_cancel)
            .await
    });

    let mut events = Vec::new();
    loop {
        let event = rx.recv().await.expect("events arrive until approval");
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
    while let Some(event) = rx.recv().await {
        events.push(event);
    }

    assert_eq!(
        types(&events),
        vec![
            EventType::Usage,
            EventType::ToolCall,
            EventType::Approval,
            EventType::Cancelled
        ]
    );
    assert!(seen.lock().unwrap().is_empty());
    assert_eq!(terminal_event(&events).r#type, TerminalType::Cancelled);
    assert_eq!(outcome.status, TurnStatus::Cancelled);
    assert_eq!(
        outcome.messages,
        vec![
            ProviderMessage::User("use echo".to_owned()),
            ProviderMessage::Assistant {
                content: String::new(),
                tool_calls: vec![call("call-1", "echo", r#"{"text":"hi"}"#)],
            },
            ProviderMessage::Tool {
                tool_call_id: "call-1".to_owned(),
                content: r#"{"error":"tool call cancelled"}"#.to_owned(),
                is_error: true,
            },
        ]
    );
}

#[tokio::test]
async fn provider_open_failure_emits_error_terminal() {
    let provider = Arc::new(MockProvider::new(vec![Err(ProviderError::new(
        "auth expired",
    )
    .with_code("auth_expired"))]));
    let runtime = AgentRuntime::new(
        provider.clone(),
        Arc::new(ToolRegistry::new()),
        FixedGate::approve(),
    );
    let (tx, mut rx) = mpsc::channel(CAPACITY);
    let cancel = CancelHandle::new();

    let outcome = runtime
        .run_turn(request("session-1", "hi"), &tx, &cancel)
        .await
        .expect("turn returns an outcome");
    let events = drain(&mut rx);

    assert_eq!(types(&events), vec![EventType::Error]);
    let terminal = terminal_event(&events);
    assert_eq!(terminal.r#type, TerminalType::Error);
    assert_eq!(
        terminal.error.and_then(|error| error.code).as_deref(),
        Some("auth_expired")
    );
    assert_eq!(outcome.status, TurnStatus::Failed);
    assert_eq!(outcome.usage, Usage::default());
    assert_eq!(
        outcome.messages,
        vec![ProviderMessage::User("hi".to_owned())]
    );
}

#[tokio::test]
async fn exceeding_max_steps_fails_before_executing_tools() {
    let provider = Arc::new(MockProvider::new(vec![
        tool_step(vec![call("call-1", "echo", r#"{"text":"hi"}"#)], (5, 1)),
        text_step(&["never reached"], (1, 1)),
    ]));
    let (tools, seen) = registry(false);
    let runtime =
        AgentRuntime::new(provider.clone(), tools, FixedGate::approve()).with_max_steps(1);
    let (tx, mut rx) = mpsc::channel(CAPACITY);
    let cancel = CancelHandle::new();

    let outcome = runtime
        .run_turn(request("session-1", "use echo"), &tx, &cancel)
        .await
        .expect("turn returns an outcome");
    let events = drain(&mut rx);

    assert_eq!(types(&events), vec![EventType::Usage, EventType::Error]);
    assert!(seen.lock().unwrap().is_empty());
    assert_eq!(provider.recorded_requests().len(), 1);

    let terminal = terminal_event(&events);
    assert_eq!(terminal.r#type, TerminalType::Error);
    let payload = terminal.error.expect("error payload");
    assert_eq!(
        payload.code.as_deref(),
        Some(config::CODE_MAX_STEPS_EXCEEDED)
    );
    assert!(!payload.is_retryable());
    assert_eq!(outcome.status, TurnStatus::Failed);
    assert_eq!(
        outcome
            .error
            .as_ref()
            .and_then(|error| error.code.as_deref()),
        Some(config::CODE_MAX_STEPS_EXCEEDED)
    );
    assert_eq!(
        outcome.messages,
        vec![ProviderMessage::User("use echo".to_owned())]
    );
}

#[tokio::test]
async fn unknown_tool_becomes_error_result_and_turn_continues() {
    let provider = Arc::new(MockProvider::new(vec![
        tool_step(vec![call("call-1", "missing", "{}")], (5, 1)),
        text_step(&["recovered"], (4, 1)),
    ]));
    let (tools, _) = registry(true);
    let runtime = AgentRuntime::new(provider.clone(), tools, FixedGate::approve());
    let (tx, mut rx) = mpsc::channel(CAPACITY);
    let cancel = CancelHandle::new();

    let outcome = runtime
        .run_turn(request("session-1", "use missing"), &tx, &cancel)
        .await
        .expect("turn returns an outcome");
    let events = drain(&mut rx);

    assert_eq!(
        types(&events),
        vec![
            EventType::Usage,
            EventType::ToolCall,
            EventType::ToolResult,
            EventType::Text,
            EventType::Usage,
            EventType::Done
        ]
    );
    assert_eq!(
        events[2].data_field(config::FIELD_ERROR),
        Some(&json!(true))
    );
    assert_eq!(content(&events[2]), r#"{"error":"unknown tool: missing"}"#);
    assert!(matches!(
        provider.recorded_requests()[1].messages.last(),
        Some(ProviderMessage::Tool { content, is_error: true, .. })
            if content == r#"{"error":"unknown tool: missing"}"#
    ));
    assert_eq!(outcome.status, TurnStatus::Completed);
}
