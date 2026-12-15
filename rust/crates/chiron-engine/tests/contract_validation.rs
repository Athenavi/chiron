//! 契约校验测试：合法/非法 JSON、未知 type、terminal 单一约束、done 带 error、
//! approval 校验、未知字段忽略。

use chiron_engine::config;
use chiron_engine::{
    ApprovalArguments, ApprovalDecision, EngineError, ErrorPayload, EventType, RunEvent,
    TerminalEvent, TerminalTracker, TerminalType, ToolApproval,
};
use serde_json::json;

// ---------------------------------------------------------------------------
// config 常量自检
// ---------------------------------------------------------------------------

#[test]
fn enum_strings_match_contract_lists() {
    assert_eq!(config::EVENT_TYPES.len(), 15);
    let mut listed: Vec<&str> = EventType::ALL.iter().map(|kind| kind.as_str()).collect();
    assert_eq!(listed.as_slice(), config::EVENT_TYPES.as_slice());
    listed.sort_unstable();
    listed.dedup();
    assert_eq!(listed.len(), 15, "run_event.type 枚举不得有重复取值");

    assert_eq!(TerminalType::ALL.len(), 3);
    assert_eq!(
        TerminalType::ALL.map(|kind| kind.as_str()).as_slice(),
        config::TERMINAL_TYPES.as_slice()
    );

    assert_eq!(ApprovalDecision::ALL.len(), 3);
    assert_eq!(
        ApprovalDecision::ALL
            .map(|decision| decision.as_str())
            .as_slice(),
        config::APPROVAL_DECISIONS.as_slice()
    );
}

#[test]
#[allow(clippy::assertions_on_constants)]
fn thresholds_and_defaults_are_sane() {
    assert_eq!(config::MAX_ERROR_MESSAGE_BYTES, 4096);
    assert_eq!(config::APPROVAL_REASON_STORAGE_BYTES, 2000);
    assert!(config::MAX_EVENT_BYTES > config::MAX_ERROR_MESSAGE_BYTES);
    assert!(config::EVENT_BUFFER_CAPACITY > 0);
    assert!(config::STREAM_READ_CHUNK_BYTES > 0);
    assert!(config::STREAM_RECONNECT_INITIAL_BACKOFF_MS > 0);
    assert!(config::STREAM_RECONNECT_MAX_BACKOFF_MS >= config::STREAM_RECONNECT_INITIAL_BACKOFF_MS);
    assert!(config::STREAM_RECONNECT_BACKOFF_MULTIPLIER >= 2);
    assert!(config::STREAM_MAX_RECONNECT_ATTEMPTS > 0);
    assert!(config::STREAM_HEARTBEAT_INTERVAL_MS > 0);
}

#[test]
fn truncation_limits() {
    let approvals = ToolApproval::parse(
        r#"{"session_id":"s","tool_call_id":"t","decision":"reject","reason":"why"}"#,
    )
    .expect("合法审批");
    assert_eq!(approvals.reason_for_storage(), Some("why"));
    assert_eq!(
        ToolApproval::with_decision("s", "t", ApprovalDecision::Approve).reason_for_storage(),
        None
    );
}

// ---------------------------------------------------------------------------
// run_event
// ---------------------------------------------------------------------------

#[test]
fn run_event_accepts_all_contract_types() {
    for raw_type in config::EVENT_TYPES {
        let json = format!(r#"{{"id":"e1","seq":0,"type":"{raw_type}","data":{{"k":"v"}}}}"#);
        let event = RunEvent::parse(&json).unwrap_or_else(|err| panic!("{raw_type} 应合法: {err}"));
        assert_eq!(event.r#type.as_str(), raw_type);
        assert_eq!(event.id.as_deref(), Some("e1"));
        assert_eq!(event.seq, Some(0));
        assert_eq!(
            event.data_field("k").and_then(|value| value.as_str()),
            Some("v")
        );
    }
}

#[test]
fn run_event_minimal_and_optional_fields() {
    let event = RunEvent::parse(r#"{"type":"text"}"#).expect("type 是唯一必填字段");
    assert_eq!(event.r#type, EventType::Text);
    assert_eq!(event.id, None);
    assert_eq!(event.seq, None);
    assert!(event.data.is_empty());
    assert!(!event.is_terminal());
}

#[test]
fn run_event_rejects_malformed_json() {
    let err = RunEvent::parse("{not json").expect_err("非法 JSON 必须报错");
    assert!(
        matches!(err, EngineError::MalformedJson { .. }),
        "got {err:?}"
    );
    assert!(err.to_string().contains(config::ERR_MALFORMED_JSON));
}

#[test]
fn run_event_rejects_missing_type() {
    let err = RunEvent::parse(r#"{"id":"e1","seq":1}"#).expect_err("type 必填");
    assert!(
        matches!(err, EngineError::MissingField { ref field } if field == config::FIELD_TYPE),
        "got {err:?}"
    );
}

#[test]
fn run_event_rejects_unknown_type() {
    let err = RunEvent::parse(r#"{"type":"thinking_delta"}"#).expect_err("未知 type 不得静默忽略");
    assert!(
        matches!(err, EngineError::UnknownEventType { ref found } if found == "thinking_delta"),
        "got {err:?}"
    );
    assert!(err.to_string().contains(config::ERR_UNKNOWN_EVENT_TYPE));
}

#[test]
fn run_event_rejects_negative_seq() {
    let err = RunEvent::parse(r#"{"type":"text","seq":-1}"#).expect_err("seq 必须是非负整数");
    assert!(
        matches!(err, EngineError::MalformedJson { .. }),
        "got {err:?}"
    );
}

#[test]
fn run_event_rejects_non_object_data() {
    let err = RunEvent::parse(r#"{"type":"text","data":[1,2,3]}"#).expect_err("data 必须是对象");
    assert!(
        matches!(err, EngineError::MalformedJson { .. }),
        "got {err:?}"
    );
}

#[test]
fn run_event_ignores_unknown_fields() {
    let event = RunEvent::parse(
        r#"{"type":"text","future_top_level":42,"data":{"delta":"hi","future_nested":{"a":1}}}"#,
    )
    .expect("未知字段必须被忽略");
    assert_eq!(event.r#type, EventType::Text);
    assert_eq!(
        event.data_field("delta").and_then(|value| value.as_str()),
        Some("hi")
    );
    assert!(event.data_field("future_nested").is_some());
}

#[test]
fn run_event_round_trips_and_carries_type_key() {
    let original =
        RunEvent::parse(r#"{"id":"e9","seq":7,"type":"tool_call","data":{"name":"ls"}}"#).unwrap();
    let encoded = original.to_json().expect("序列化");
    assert!(encoded.contains(r#""type":"tool_call""#));
    let decoded = RunEvent::parse(&encoded).expect("再解析");
    assert_eq!(original, decoded);
}

#[test]
fn run_event_size_limit_is_enforced() {
    let oversized = "x".repeat(config::MAX_EVENT_BYTES + 1);
    let raw = format!(r#"{{"type":"text","data":{{"blob":"{oversized}"}}}}"#);
    let err = RunEvent::parse(&raw).expect_err("超过上限必须报错");
    assert!(
        matches!(err, EngineError::EventTooLarge { .. }),
        "got {err:?}"
    );

    let mut event = RunEvent::new(EventType::Text, serde_json::Map::new());
    event.data.insert("blob".to_owned(), json!(oversized));
    let err = event.to_json().expect_err("序列化同样受上限约束");
    assert!(
        matches!(err, EngineError::EventTooLarge { .. }),
        "got {err:?}"
    );
}

#[test]
fn terminal_event_types_are_flagged() {
    for kind in [EventType::Done, EventType::Error, EventType::Cancelled] {
        assert!(kind.is_terminal());
    }
    for kind in EventType::ALL.iter().filter(|kind| !kind.is_terminal()) {
        assert!(!kind.is_terminal(), "{kind} 不该是 terminal");
    }
}

// ---------------------------------------------------------------------------
// error payload
// ---------------------------------------------------------------------------

#[test]
fn error_payload_accepts_minimal_and_full() {
    let minimal: ErrorPayload =
        serde_json::from_str(r#"{"message":"boom"}"#).expect("message 必填即可");
    assert_eq!(minimal.message, "boom");
    assert_eq!(minimal.code, None);
    assert_eq!(minimal.retryable, None);
    assert!(!minimal.is_retryable(), "retryable 缺省视为 false");

    let full = ErrorPayload::parse(
        r#"{"message":"boom","code":"upstream_timeout","params":{"ms":3000},"retryable":true,"trace_id":"t-1"}"#,
    )
    .expect("完整载荷合法");
    assert_eq!(full.code.as_deref(), Some("upstream_timeout"));
    assert!(full.is_retryable());
    assert_eq!(full.trace_id.as_deref(), Some("t-1"));
    assert!(full.params.is_some());
}

#[test]
fn error_payload_requires_non_empty_message() {
    let err = ErrorPayload::parse(r#"{"code":"x"}"#).expect_err("message 必填");
    assert!(
        matches!(err, EngineError::MissingField { ref field } if field == config::FIELD_MESSAGE),
        "got {err:?}"
    );

    for raw in [r#"{"message":""}"#, r#"{"message":"   "}"#] {
        let err = ErrorPayload::parse(raw).expect_err("message 不得为空");
        assert!(
            matches!(err, EngineError::EmptyField { ref field } if field == config::FIELD_MESSAGE),
            "got {err:?} for {raw}"
        );
    }
}

#[test]
fn error_payload_message_max_bytes() {
    let at_limit = "a".repeat(config::MAX_ERROR_MESSAGE_BYTES);
    let ok =
        ErrorPayload::parse(&format!(r#"{{"message":"{at_limit}"}}"#)).expect("恰好等于上限应通过");
    assert_eq!(ok.message.len(), config::MAX_ERROR_MESSAGE_BYTES);

    let over_limit = "a".repeat(config::MAX_ERROR_MESSAGE_BYTES + 1);
    let err = ErrorPayload::parse(&format!(r#"{{"message":"{over_limit}"}}"#))
        .expect_err("超过 4096 字节必须报错");
    assert!(
        matches!(err, EngineError::ErrorMessageTooLong { .. }),
        "got {err:?}"
    );
}

#[test]
fn error_payload_rejects_bad_types_and_ignores_unknown_fields() {
    let err =
        ErrorPayload::parse(r#"{"message":"boom","params":[1]}"#).expect_err("params 必须是对象");
    assert!(
        matches!(err, EngineError::MalformedJson { .. }),
        "got {err:?}"
    );

    let err = ErrorPayload::parse(r#"{"message":"boom","retryable":"yes"}"#)
        .expect_err("retryable 必须是布尔");
    assert!(
        matches!(err, EngineError::MalformedJson { .. }),
        "got {err:?}"
    );

    let payload =
        ErrorPayload::parse(r#"{"message":"boom","future_field":{"x":1}}"#).expect("未知字段忽略");
    assert_eq!(payload.message, "boom");
}

#[test]
fn error_payload_round_trip_and_projection() {
    let payload = ErrorPayload::new("boom")
        .with_code("bad_request")
        .with_retryable(true)
        .with_trace_id("t-9");
    let encoded = payload.to_json().expect("序列化");
    let decoded = ErrorPayload::parse(&encoded).expect("再解析");
    assert_eq!(payload, decoded);

    let projected = EngineError::DuplicateTerminal.to_payload();
    assert_eq!(projected.code.as_deref(), Some("duplicate_terminal"));
    assert!(!projected.is_retryable());
    assert!(projected.message.contains(config::ERR_DUPLICATE_TERMINAL));
}

// ---------------------------------------------------------------------------
// terminal
// ---------------------------------------------------------------------------

#[test]
fn terminal_accepts_contract_shapes() {
    let done = TerminalEvent::parse(
        r#"{"type":"done","finish_reason":"stop","usage":{"total_tokens":7}}"#,
    )
    .expect("合法 done");
    assert_eq!(done.r#type, TerminalType::Done);
    assert_eq!(done.finish_reason.as_deref(), Some("stop"));
    assert!(done.error.is_none());
    assert!(done.usage.is_some());

    let error = TerminalEvent::parse(
        r#"{"type":"error","error":{"message":"upstream 502","retryable":true}}"#,
    )
    .expect("合法 error");
    assert_eq!(error.r#type, TerminalType::Error);
    assert_eq!(error.error.expect("error 对象").message, "upstream 502");

    let cancelled = TerminalEvent::parse(r#"{"type":"cancelled"}"#).expect("合法 cancelled");
    assert_eq!(cancelled.r#type, TerminalType::Cancelled);
    assert!(cancelled.error.is_none());
}

#[test]
fn terminal_rejects_unknown_and_missing_type() {
    let err = TerminalEvent::parse(r#"{"type":"text"}"#).expect_err("terminal 只允许三类");
    assert!(
        matches!(err, EngineError::UnknownTerminalType { ref found } if found == "text"),
        "got {err:?}"
    );

    let err = TerminalEvent::parse(r#"{"finish_reason":"stop"}"#).expect_err("type 必填");
    assert!(
        matches!(err, EngineError::MissingField { .. }),
        "got {err:?}"
    );
}

#[test]
fn terminal_error_requires_error_object() {
    let err = TerminalEvent::parse(r#"{"type":"error"}"#).expect_err("type=error 必须带 error");
    assert!(
        matches!(err, EngineError::TerminalErrorRequired),
        "got {err:?}"
    );
    assert!(
        err.to_string()
            .contains(config::ERR_TERMINAL_ERROR_REQUIRED)
    );
}

#[test]
fn terminal_done_must_not_carry_error() {
    let err = TerminalEvent::parse(r#"{"type":"done","error":{"message":"boom"}}"#)
        .expect_err("type=done 不得带 error");
    assert!(
        matches!(err, EngineError::TerminalDoneWithError),
        "got {err:?}"
    );
    assert!(
        err.to_string()
            .contains(config::ERR_TERMINAL_DONE_WITH_ERROR)
    );
}

#[test]
fn terminal_error_object_follows_error_family() {
    let err =
        TerminalEvent::parse(r#"{"type":"error","error":{"code":"x"}}"#).expect_err("message 必填");
    assert!(
        matches!(err, EngineError::MissingField { .. }),
        "got {err:?}"
    );

    let err =
        TerminalEvent::parse(r#"{"type":"error","error":"boom"}"#).expect_err("error 必须是对象");
    assert!(
        matches!(err, EngineError::InvalidFieldType { .. }),
        "got {err:?}"
    );
}

#[test]
fn terminal_round_trips_and_ignores_unknown_fields() {
    let original =
        TerminalEvent::parse(r#"{"type":"error","error":{"message":"boom"},"future":1}"#)
            .expect("未知字段忽略");
    let encoded = original.to_json().expect("序列化");
    assert!(encoded.contains(r#""type":"error""#));
    assert_eq!(TerminalEvent::parse(&encoded).expect("再解析"), original);

    let done = TerminalEvent::done().with_finish_reason("stop");
    let encoded = done.to_json().expect("序列化");
    assert!(
        !encoded.contains(r#""error""#),
        "done 不得携带 error 字段: {encoded}"
    );
    assert_eq!(TerminalEvent::parse(&encoded).expect("再解析"), done);
}

#[test]
fn tracker_allows_exactly_one_terminal() {
    let mut tracker = TerminalTracker::new();
    assert!(!tracker.is_finished());

    assert!(
        !tracker
            .record_run_event(&RunEvent::parse(r#"{"type":"text"}"#).unwrap())
            .unwrap()
    );
    assert!(!tracker.is_finished());

    assert!(
        tracker
            .record_run_event(&RunEvent::parse(r#"{"type":"done"}"#).unwrap())
            .unwrap()
    );
    assert!(tracker.is_finished());
    assert_eq!(
        tracker.terminal().map(|event| event.r#type),
        Some(TerminalType::Done)
    );

    let err = tracker
        .record_run_event(&RunEvent::parse(r#"{"type":"cancelled"}"#).unwrap())
        .expect_err("第二个 terminal 必须违约");
    assert!(matches!(err, EngineError::DuplicateTerminal), "got {err:?}");
    assert_eq!(
        tracker.terminal().map(|event| event.r#type),
        Some(TerminalType::Done),
        "第一个不得被覆盖"
    );
    assert_eq!(tracker.duplicate_count(), 1);

    let err = tracker
        .record(TerminalEvent::done())
        .expect_err("直接 record 同样受约束");
    assert!(matches!(err, EngineError::DuplicateTerminal), "got {err:?}");
    assert_eq!(tracker.duplicate_count(), 2);
}

#[test]
fn tracker_surfaces_invalid_terminal_payloads() {
    let mut tracker = TerminalTracker::new();
    let event =
        RunEvent::parse(r#"{"type":"error","data":{}}"#).expect("run_event 层不校验 terminal 字段");
    let err = tracker
        .record_run_event(&event)
        .expect_err("error 事件缺 error 对象");
    assert!(
        matches!(err, EngineError::TerminalErrorRequired),
        "got {err:?}"
    );
    assert!(!tracker.is_finished());
}

#[test]
fn tracker_projects_terminal_from_run_event_data() {
    let mut tracker = TerminalTracker::new();
    let event = RunEvent::parse(
        r#"{"id":"e1","type":"error","data":{"error":{"message":"upstream 502","code":"upstream"},"finish_reason":"error"}}"#,
    )
    .expect("合法 run_event");

    // 契约里 run_event 与 terminal 的 type 枚举共用 cancelled/done/error：终态事件投影成 terminal。
    assert!(tracker.record_run_event(&event).expect("应记录 terminal"));
    let terminal = tracker.terminal().expect("已记录");
    assert_eq!(terminal.r#type, TerminalType::Error);
    assert_eq!(terminal.finish_reason.as_deref(), Some("error"));
    assert_eq!(
        terminal
            .error
            .as_ref()
            .map(|payload| payload.message.as_str()),
        Some("upstream 502")
    );

    // take() 之后可以重新开始记录（换一条流）。
    assert!(tracker.take().is_some());
    assert!(!tracker.is_finished());
}

// ---------------------------------------------------------------------------
// tool_approval
// ---------------------------------------------------------------------------

#[test]
fn approval_accepts_three_decisions() {
    for decision in config::APPROVAL_DECISIONS {
        let raw = if decision == config::DECISION_EDIT {
            format!(
                r#"{{"session_id":"s-1","tool_call_id":"c-1","decision":"{decision}","arguments":"{{\"path\":\"/tmp\"}}"}}"#
            )
        } else {
            format!(r#"{{"session_id":"s-1","tool_call_id":"c-1","decision":"{decision}"}}"#)
        };
        let approval =
            ToolApproval::parse(&raw).unwrap_or_else(|err| panic!("{decision} 应合法: {err}"));
        assert_eq!(approval.session_id, "s-1");
        assert_eq!(approval.tool_call_id, "c-1");
        assert_eq!(
            approval
                .effective_decision()
                .map(|decision| decision.as_str()),
            Some(decision)
        );
    }
}

#[test]
fn approval_requires_decision_or_approved() {
    let err = ToolApproval::parse(r#"{"session_id":"s","tool_call_id":"c"}"#)
        .expect_err("两者都缺必须违约");
    assert!(
        matches!(err, EngineError::ApprovalDecisionRequired),
        "got {err:?}"
    );
    assert!(
        err.to_string()
            .contains(config::ERR_APPROVAL_DECISION_REQUIRED)
    );
}

#[test]
fn approval_requires_identifiers() {
    let err = ToolApproval::parse(r#"{"tool_call_id":"c","decision":"approve"}"#)
        .expect_err("session_id 必填");
    assert!(
        matches!(err, EngineError::MissingField { ref field } if field == config::FIELD_SESSION_ID),
        "got {err:?}"
    );

    let err = ToolApproval::parse(r#"{"session_id":"s","decision":"approve"}"#)
        .expect_err("tool_call_id 必填");
    assert!(
        matches!(err, EngineError::MissingField { ref field } if field == config::FIELD_TOOL_CALL_ID),
        "got {err:?}"
    );

    let err = ToolApproval::parse(r#"{"session_id":"  ","tool_call_id":"c","decision":"approve"}"#)
        .expect_err("空 session_id 违约");
    assert!(matches!(err, EngineError::EmptyField { .. }), "got {err:?}");
}

#[test]
fn approval_rejects_unknown_decision() {
    let err = ToolApproval::parse(r#"{"session_id":"s","tool_call_id":"c","decision":"approve?"}"#)
        .expect_err("未知 decision 必须违约");
    assert!(
        matches!(err, EngineError::UnknownApprovalDecision { ref found } if found == "approve?"),
        "got {err:?}"
    );
    assert!(
        err.to_string()
            .contains(config::ERR_UNKNOWN_APPROVAL_DECISION)
    );
}

#[test]
fn approval_edit_requires_object_arguments() {
    let err = ToolApproval::parse(r#"{"session_id":"s","tool_call_id":"c","decision":"edit"}"#)
        .expect_err("edit 必须带 arguments");
    assert!(
        matches!(err, EngineError::ApprovalEditRequiresArguments),
        "got {err:?}"
    );

    let err = ToolApproval::parse(
        r#"{"session_id":"s","tool_call_id":"c","decision":"edit","arguments":"[1,2]"}"#,
    )
    .expect_err("arguments 必须是 JSON 对象");
    assert!(
        matches!(err, EngineError::ApprovalArgumentsNotObject { .. }),
        "got {err:?}"
    );

    let err = ToolApproval::parse(
        r#"{"session_id":"s","tool_call_id":"c","decision":"edit","arguments":7}"#,
    )
    .expect_err("arguments 不能是标量");
    assert!(
        matches!(err, EngineError::ApprovalArgumentsNotObject { .. }),
        "got {err:?}"
    );

    // 已解析对象形式同样合法（契约：字符串或已解析对象皆可）。
    let parsed_object = ToolApproval::parse(
        r#"{"session_id":"s","tool_call_id":"c","decision":"edit","arguments":{"path":"/tmp"}}"#,
    )
    .expect("对象形式合法");
    assert_eq!(
        parsed_object
            .arguments
            .as_ref()
            .map(|args| args.as_object().len()),
        Some(1)
    );

    let from_string = ToolApproval::with_decision("s", "c", ApprovalDecision::Edit)
        .with_arguments(ApprovalArguments::parse(r#"{"path":"/tmp"}"#).unwrap());
    assert_eq!(
        from_string
            .arguments
            .as_ref()
            .map(|args| args.to_json_string()),
        Some(r#"{"path":"/tmp"}"#.to_owned())
    );
}

#[test]
fn approval_approved_must_be_boolean_and_is_distinguishable() {
    let err = ToolApproval::parse(r#"{"session_id":"s","tool_call_id":"c","approved":"true"}"#)
        .expect_err("字符串 \"true\" 不得被当真");
    assert!(
        matches!(err, EngineError::MalformedJson { .. }),
        "got {err:?}"
    );

    let denied = ToolApproval::parse(r#"{"session_id":"s","tool_call_id":"c","approved":false}"#)
        .expect("显式 false 合法");
    assert_eq!(denied.approved, Some(false));
    assert_eq!(denied.effective_decision(), Some(ApprovalDecision::Reject));

    let allowed = ToolApproval::parse(r#"{"session_id":"s","tool_call_id":"c","approved":true}"#)
        .expect("显式 true 合法");
    assert_eq!(
        allowed.effective_decision(),
        Some(ApprovalDecision::Approve)
    );
    assert_eq!(allowed.decision, None);
}

#[test]
fn approval_ignores_unknown_fields_and_round_trips() {
    let approval = ToolApproval::parse(
        r#"{"session_id":"s","tool_call_id":"c","decision":"approve","reason":"ok","user_id":"u-1","run_token":"tok"}"#,
    )
    .expect("未知字段（含 user_id/run_token 这类信任链字段）必须被忽略");
    assert_eq!(
        approval.effective_decision(),
        Some(ApprovalDecision::Approve)
    );

    let encoded = approval.to_json().expect("序列化");
    assert!(encoded.contains(r#""decision":"approve""#));
    assert!(
        !encoded.contains("user_id"),
        "未知字段不得被回写: {encoded}"
    );
    assert_eq!(ToolApproval::parse(&encoded).expect("再解析"), approval);
}

#[test]
fn approval_reason_is_truncated_for_storage() {
    let long = "理".repeat(config::APPROVAL_REASON_STORAGE_BYTES);
    let approval =
        ToolApproval::with_decision("s", "c", ApprovalDecision::Reject).with_reason(long);
    let stored = approval.reason_for_storage().expect("有 reason").to_owned();
    assert!(stored.len() <= config::APPROVAL_REASON_STORAGE_BYTES);
    assert!(
        stored.len() > config::APPROVAL_REASON_STORAGE_BYTES - 4,
        "按字符边界尽量靠满"
    );
    assert!(
        approval.reason.expect("原始值不被判罚").len() > config::APPROVAL_REASON_STORAGE_BYTES - 1
    );
}

// ---------------------------------------------------------------------------
// 事件大小工具函数
// ---------------------------------------------------------------------------

#[test]
fn ensure_event_size_boundary() {
    let at_limit = "y".repeat(config::MAX_EVENT_BYTES);
    assert!(chiron_engine::ensure_event_size(&at_limit).is_ok());

    let over = "y".repeat(config::MAX_EVENT_BYTES + 1);
    let err = chiron_engine::ensure_event_size(&over).expect_err("超过上限必须报错");
    assert!(
        matches!(err, EngineError::EventTooLarge { .. }),
        "got {err:?}"
    );
}
