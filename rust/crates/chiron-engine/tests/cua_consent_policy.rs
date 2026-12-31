//! 同意框动作预览、高风险工具收紧、once 消耗与拒绝/取消/超时的集成测试。
//!
//! 不启动驱动、不访问网络：直接调用 [`ConsentGate`]。

use std::sync::{Arc, Mutex};
use std::time::Duration;

use chiron_engine::CancelHandle;
use chiron_engine::cua::{
    AuditSink, Authorization, ConsentDecision, ConsentFuture, ConsentGate, ConsentPreview,
    ConsentPrompt, ConsentPromptRequest, ConsentScope, ConsentSubject, CuaErrorCode, CuaPolicy,
    MemoryAudit, MemoryConsentStore, NoopAudit, build_consent_preview, default_driver_policy,
};
use serde_json::{Map, Value, json};

/// 高风险且能注入文本/运行脚本/操作剪贴板或浏览器的内建工具。
const HIGH_RISK_CAPABILITIES: [&str; 14] = [
    "cua-driver_type_text",
    "cua-driver_set_value",
    "cua-driver_click",
    "cua-driver_scroll",
    "cua-driver_run_script",
    "cua-driver_run_steps",
    "cua-driver_launch_app",
    "cua-driver_kill_app",
    "cua-driver_clipboard_read",
    "cua-driver_clipboard_write",
    "cua-driver_browser_navigate",
    "cua-driver_browser_type",
    "cua-driver_browser_set_input_files",
    "cua-driver_browser_download",
];

struct ScriptedPrompt {
    decisions: Mutex<Vec<ConsentDecision>>,
    requests: Mutex<Vec<ConsentPromptRequest>>,
}

impl ScriptedPrompt {
    fn new(decisions: impl IntoIterator<Item = ConsentDecision>) -> Arc<Self> {
        Arc::new(Self {
            decisions: Mutex::new(decisions.into_iter().collect()),
            requests: Mutex::new(Vec::new()),
        })
    }

    fn count(&self) -> usize {
        self.requests.lock().expect("requests lock").len()
    }

    fn requests(&self) -> Vec<ConsentPromptRequest> {
        self.requests.lock().expect("requests lock").clone()
    }
}

impl ConsentPrompt for ScriptedPrompt {
    fn request_consent(&self, request: ConsentPromptRequest) -> ConsentFuture<'_> {
        self.requests.lock().expect("requests lock").push(request);
        let decision = {
            let mut decisions = self.decisions.lock().expect("decisions lock");
            if decisions.is_empty() {
                ConsentDecision::Deny
            } else {
                decisions.remove(0)
            }
        };
        Box::pin(async move { decision })
    }
}

struct PendingPrompt;

impl ConsentPrompt for PendingPrompt {
    fn request_consent(&self, _request: ConsentPromptRequest) -> ConsentFuture<'_> {
        Box::pin(std::future::pending())
    }
}

fn subject(capability: &str) -> ConsentSubject {
    ConsentSubject {
        server: "local://chiron".to_owned(),
        tenant: "local".to_owned(),
        user: "local".to_owned(),
        device_id: "device-1".to_owned(),
        session_id: "session-1".to_owned(),
        project_id: "project-1".to_owned(),
        capability: capability.to_owned(),
    }
}

fn policy(capabilities: &[&str]) -> CuaPolicy {
    CuaPolicy::allowing(capabilities.iter().copied())
        .with_scopes(ConsentScope::ALL)
        .with_approval_timeout(Duration::from_secs(5))
}

fn gate(policy: CuaPolicy) -> Arc<ConsentGate> {
    Arc::new(
        ConsentGate::new(
            Arc::new(MemoryConsentStore::new()),
            policy,
            Arc::new(NoopAudit),
        )
        .expect("consent gate"),
    )
}

fn audit_sink(audit: &Arc<MemoryAudit>) -> Arc<dyn AuditSink> {
    audit.clone()
}

fn object(value: Value) -> Map<String, Value> {
    value.as_object().cloned().expect("json object")
}

fn keys(arguments: &Map<String, Value>) -> Vec<String> {
    arguments.keys().cloned().collect()
}

fn preview(capability: &str, arguments: &Map<String, Value>) -> ConsentPreview {
    build_consent_preview(capability, arguments, true)
}

#[test]
fn default_driver_policy_marks_high_risk_input_tools_and_is_once_only() {
    let policy = default_driver_policy();
    for capability in HIGH_RISK_CAPABILITIES {
        assert!(
            policy.is_high_risk(capability),
            "{capability} must be high risk"
        );
    }
    for capability in [
        "cua-driver_type_text",
        "cua-driver_set_value",
        "cua-driver_click",
        "cua-driver_scroll",
        "cua-driver_browser_type",
    ] {
        assert!(
            policy.tool_allowed(capability),
            "{capability} is default-allowed"
        );
        assert_eq!(
            policy.scopes_for(capability),
            vec![ConsentScope::Once],
            "{capability} must only be allowed once"
        );
        assert_eq!(
            policy.default_scope_for(capability),
            Some(ConsentScope::Once),
            "{capability} must default to once"
        );
    }
    for capability in [
        "cua-driver_run_script",
        "cua-driver_run_steps",
        "cua-driver_launch_app",
        "cua-driver_kill_app",
        "cua-driver_clipboard_read",
        "cua-driver_clipboard_write",
        "cua-driver_browser_navigate",
        "cua-driver_browser_download",
        "cua-driver_browser_set_input_files",
    ] {
        assert!(
            !policy.tool_allowed(capability),
            "{capability} must stay out of the default allowlist"
        );
        assert_eq!(policy.scopes_for(capability), Vec::new());
    }
    assert!(!policy.is_high_risk("cua-driver_get_screen_size"));
    assert_eq!(
        policy.scopes_for("cua-driver_get_screen_size"),
        vec![ConsentScope::Once]
    );
}

#[test]
fn high_risk_tools_never_get_session_or_permanent_and_once_is_consumed_exactly_once() {
    for capability in HIGH_RISK_CAPABILITIES {
        // 即使策略没有写 high_risk_tools、且开放了全部 scope，内建高风险也只允许 once。
        let gate = gate(policy(&[capability]));
        assert_eq!(
            gate.policy().scopes_for(capability),
            vec![ConsentScope::Once],
            "{capability}"
        );
        let subject = subject(capability);
        assert_eq!(
            gate.grant(ConsentScope::Session, &subject)
                .expect_err("high-risk session must be refused")
                .code(),
            CuaErrorCode::ScopeNotAllowed,
            "{capability}"
        );
        assert_eq!(
            gate.grant(ConsentScope::Permanent, &subject)
                .expect_err("high-risk permanent must be refused")
                .code(),
            CuaErrorCode::ScopeNotAllowed,
            "{capability}"
        );
        assert!(gate.grants().is_empty(), "{capability}");

        let once = gate
            .grant_once(&subject, "call-1", "hash-1")
            .expect("high-risk once");
        assert_eq!(once.scope, ConsentScope::Once);
        // 参数哈希/调用 id 不同都不匹配。
        assert_eq!(
            gate.authorize(&subject, "call-1", "hash-other")
                .expect_err("hash binding")
                .code(),
            CuaErrorCode::ConsentRequired
        );
        assert_eq!(
            gate.authorize(&subject, "call-other", "hash-1")
                .expect_err("call binding")
                .code(),
            CuaErrorCode::ConsentRequired
        );
        assert_eq!(
            gate.authorize(&subject, "call-1", "hash-1")
                .expect("consume once"),
            Authorization::Once
        );
        // 同一次授权不能重放/再次放行。
        assert_eq!(
            gate.authorize(&subject, "call-1", "hash-1")
                .expect_err("once must be consumed")
                .code(),
            CuaErrorCode::ConsentRequired
        );
        assert!(gate.grants().is_empty(), "{capability}");
    }
}

#[tokio::test]
async fn high_risk_prompt_request_is_marked_and_broader_scope_choice_is_refused() {
    let audit = Arc::new(MemoryAudit::new());
    let gate = Arc::new(
        ConsentGate::new(
            Arc::new(MemoryConsentStore::new()),
            policy(&["cua-driver_type_text"]),
            audit_sink(&audit),
        )
        .expect("gate"),
    );
    let arguments = object(json!({"text": "my password is hunter2-secret"}));
    let action_preview = preview("cua-driver_type_text", &arguments);
    let prompt = ScriptedPrompt::new([ConsentDecision::Allow(ConsentScope::Session)]);
    let error = gate
        .authorize_with_prompt(
            &subject("cua-driver_type_text"),
            "call-1",
            "hash-1",
            42,
            keys(&arguments),
            action_preview.clone(),
            prompt.as_ref(),
            &CancelHandle::new(),
        )
        .await
        .expect_err("a session choice must be refused for a high-risk tool");
    assert_eq!(error.code(), CuaErrorCode::ScopeNotAllowed);
    assert!(gate.grants().is_empty());
    assert_eq!(prompt.count(), 1);

    let requests = prompt.requests();
    let request = &requests[0];
    assert!(request.high_risk);
    assert_eq!(request.allowed_scopes, vec![ConsentScope::Once]);
    assert_eq!(request.default_scope, ConsentScope::Once);
    assert_eq!(request.action_preview, action_preview);
    assert!(request.action_preview.redacted);
    assert!(request.action_preview.sensitive_input);
    assert!(!request.action_preview.summary.contains("hunter2-secret"));
    assert!(
        request
            .action_preview
            .warning
            .as_deref()
            .is_some_and(|warning| warning.contains("HIGH RISK"))
    );

    let audit_json = audit.events_json();
    assert!(audit_json.contains("scope_not_allowed"));
    assert!(!audit_json.contains("hunter2-secret"));
    assert!(!audit_json.contains("<redacted>"));
    assert!(!audit_json.contains("Action: type_text"));
}

#[tokio::test]
async fn high_risk_allow_once_is_consumed_and_the_next_call_asks_again() {
    let gate = gate(policy(&["cua-driver_type_text"]));
    let arguments = object(json!({"text": "hello world"}));
    let action_preview = preview("cua-driver_type_text", &arguments);
    let prompt = ScriptedPrompt::new([
        ConsentDecision::Allow(ConsentScope::Once),
        ConsentDecision::Deny,
    ]);
    let first = gate
        .authorize_with_prompt(
            &subject("cua-driver_type_text"),
            "call-1",
            "hash-1",
            17,
            keys(&arguments),
            action_preview.clone(),
            prompt.as_ref(),
            &CancelHandle::new(),
        )
        .await
        .expect("allow once");
    assert_eq!(first, Authorization::Once);
    assert!(
        gate.grants().is_empty(),
        "once is consumed by the authorize"
    );

    let second = gate
        .authorize_with_prompt(
            &subject("cua-driver_type_text"),
            "call-2",
            "hash-1",
            17,
            keys(&arguments),
            action_preview,
            prompt.as_ref(),
            &CancelHandle::new(),
        )
        .await
        .expect_err("a second call must ask again");
    assert_eq!(second.code(), CuaErrorCode::ConsentDenied);
    assert_eq!(prompt.count(), 2, "once must not become a session grant");
    let requests = prompt.requests();
    assert!(requests.iter().all(|request| request.high_risk));
    assert!(
        requests
            .iter()
            .all(|request| request.allowed_scopes == vec![ConsentScope::Once])
    );
    assert!(gate.grants().is_empty());
}

#[tokio::test]
async fn credential_like_values_are_hidden_in_prompt_and_absent_from_audit() {
    let github = "ghp_1234567890abcdefghijklmnopqrstuvwxyzABCD";
    let jwt = "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.SflKxwRJSMeKKF2QT4fwpMeJf36POk6yJV_adQssw5c";
    let userinfo = "https://user:pass@example.com/private";
    let query = "https://example.com/callback?access_token=AbCdEf0123456789";
    let hex = "9f8a7b6c5d4e3f2a1b0c9d8e7f6a5b4c3d2e1f0a9b8c7d6e";
    let text = format!("{github} {jwt}");
    let arguments = object(json!({
        "text": text,
        "url": userinfo,
        "callback": query,
        "blob": hex,
        "note": "hello world"
    }));
    let action_preview = preview("cua-driver_type_text", &arguments);
    assert!(action_preview.redacted);
    assert!(action_preview.sensitive_input);
    for secret in [github, jwt, userinfo, query, hex] {
        assert!(
            !action_preview.summary.contains(secret),
            "summary must not leak {secret:?}: {}",
            action_preview.summary
        );
    }
    for hidden_field in ["text", "url", "callback", "blob"] {
        assert!(
            action_preview
                .summary
                .contains(&format!("{hidden_field}: <redacted: credential-like text>")),
            "{hidden_field} must be completely hidden: {}",
            action_preview.summary
        );
    }
    assert!(action_preview.summary.contains("note: \"hello world\""));
    let warning = action_preview.warning.as_deref().expect("warning");
    assert!(warning.contains("HIGH RISK"));
    assert!(warning.contains("credential-like text"));

    let audit = Arc::new(MemoryAudit::new());
    let gate = Arc::new(
        ConsentGate::new(
            Arc::new(MemoryConsentStore::new()),
            policy(&["cua-driver_type_text"]),
            audit_sink(&audit),
        )
        .expect("gate"),
    );
    let prompt = ScriptedPrompt::new([ConsentDecision::Allow(ConsentScope::Once)]);
    let authorization = gate
        .authorize_with_prompt(
            &subject("cua-driver_type_text"),
            "call-credential",
            "hash-credential",
            128,
            keys(&arguments),
            action_preview.clone(),
            prompt.as_ref(),
            &CancelHandle::new(),
        )
        .await
        .expect("allow once");
    assert_eq!(authorization, Authorization::Once);
    assert!(
        gate.grants().is_empty(),
        "once is consumed by the authorize even with credential-like text"
    );
    assert_eq!(prompt.count(), 1);

    let requests = prompt.requests();
    let request = &requests[0];
    assert!(request.high_risk);
    assert_eq!(request.allowed_scopes, vec![ConsentScope::Once]);
    assert_eq!(request.default_scope, ConsentScope::Once);
    assert_eq!(request.action_preview, action_preview);
    for secret in [github, jwt, userinfo, query, hex] {
        assert!(
            !request.action_preview.summary.contains(secret),
            "prompt preview must not leak {secret:?}"
        );
    }

    let audit_json = audit.events_json();
    assert!(audit_json.contains("consent_granted"));
    for forbidden in [
        github,
        jwt,
        userinfo,
        query,
        hex,
        "<redacted",
        "credential-like",
        "Action: type_text",
        "hello world",
    ] {
        assert!(
            !audit_json.contains(forbidden),
            "audit must not contain {forbidden:?}: {audit_json}"
        );
    }
}

#[tokio::test]
async fn high_risk_tool_without_the_once_scope_is_denied_without_prompting() {
    // 策略只允许 session/permanent（没有 once）：高风险工具必须整体拒绝，不弹窗、不授权。
    let mut policy = CuaPolicy::allowing(["cua-driver_type_text"])
        .with_scopes([ConsentScope::Session, ConsentScope::Permanent]);
    policy.default_scope = ConsentScope::Session;
    let gate = gate(policy);
    assert_eq!(
        gate.policy().scopes_for("cua-driver_type_text"),
        Vec::new(),
        "high risk must not fall back to session/permanent"
    );
    let prompt = ScriptedPrompt::new([ConsentDecision::Allow(ConsentScope::Session)]);
    let arguments = object(json!({"text": "hello"}));
    let error = gate
        .authorize_with_prompt(
            &subject("cua-driver_type_text"),
            "call-1",
            "hash-1",
            5,
            keys(&arguments),
            preview("cua-driver_type_text", &arguments),
            prompt.as_ref(),
            &CancelHandle::new(),
        )
        .await
        .expect_err("no allowed scope means denied");
    assert_eq!(error.code(), CuaErrorCode::CapabilityDenied);
    assert_eq!(prompt.count(), 0, "must not show a prompt it cannot honor");
    assert!(gate.grants().is_empty());
}

#[tokio::test]
async fn high_risk_deny_cancel_and_timeout_leave_no_grant_and_no_raw_arguments_in_audit() {
    let arguments = object(json!({"text": "secret-token=abc123", "password": "hunter2-secret"}));
    let action_preview = preview("cua-driver_type_text", &arguments);

    // 用户拒绝：只拒绝本次，不创建授权；审计不含原始参数/预览。
    let audit = Arc::new(MemoryAudit::new());
    let deny_gate = Arc::new(
        ConsentGate::new(
            Arc::new(MemoryConsentStore::new()),
            policy(&["cua-driver_type_text"]),
            audit_sink(&audit),
        )
        .expect("gate"),
    );
    let prompt = ScriptedPrompt::new([ConsentDecision::Deny]);
    let error = deny_gate
        .authorize_with_prompt(
            &subject("cua-driver_type_text"),
            "call-deny",
            "hash-1",
            10,
            keys(&arguments),
            action_preview.clone(),
            prompt.as_ref(),
            &CancelHandle::new(),
        )
        .await
        .expect_err("denied");
    assert_eq!(error.code(), CuaErrorCode::ConsentDenied);
    assert!(deny_gate.grants().is_empty());
    assert!(deny_gate.deny_rules().is_empty());
    let audit_json = audit.events_json();
    assert!(audit_json.contains("user_denied"));
    for forbidden in [
        "hunter2-secret",
        "abc123",
        "<redacted>",
        "Action: type_text",
    ] {
        assert!(
            !audit_json.contains(forbidden),
            "audit must not contain {forbidden:?}: {audit_json}"
        );
    }

    // 超时按拒绝处理，不产生授权。
    let timeout_gate =
        gate(policy(&["cua-driver_type_text"]).with_approval_timeout(Duration::from_millis(40)));
    let error = tokio::time::timeout(
        Duration::from_secs(2),
        timeout_gate.authorize_with_prompt(
            &subject("cua-driver_type_text"),
            "call-timeout",
            "hash-1",
            10,
            keys(&arguments),
            action_preview.clone(),
            &PendingPrompt,
            &CancelHandle::new(),
        ),
    )
    .await
    .expect("timeout must not hang")
    .expect_err("timeout is denied");
    assert_eq!(error.code(), CuaErrorCode::ConsentTimeout);
    assert!(timeout_gate.grants().is_empty());

    // 等待期间取消：结构化 ConsentCancelled，不产生授权。
    let cancel = CancelHandle::new();
    cancel.cancel();
    let cancel_gate = gate(policy(&["cua-driver_type_text"]));
    let error = cancel_gate
        .authorize_with_prompt(
            &subject("cua-driver_type_text"),
            "call-cancel",
            "hash-1",
            10,
            keys(&arguments),
            action_preview,
            &PendingPrompt,
            &cancel,
        )
        .await
        .expect_err("cancelled");
    assert_eq!(error.code(), CuaErrorCode::ConsentCancelled);
    assert!(cancel_gate.grants().is_empty());
}

#[test]
fn adding_a_high_risk_rule_pauses_an_existing_session_grant_and_limits_future_choices() {
    let gate = gate(policy(&["cua-driver_get_screen_size"]));
    let subject = subject("cua-driver_get_screen_size");
    // 收紧前：只读工具允许 session，记录保存下来。
    gate.grant(ConsentScope::Session, &subject)
        .expect("session allowed before tightening");
    assert_eq!(
        gate.authorize(&subject, "call-1", "hash-1")
            .expect("session usable before tightening"),
        Authorization::Session
    );

    // 收紧：把该工具加入高风险集合。已有记录保留（审计），但不再用于放行。
    let tightened =
        policy(&["cua-driver_get_screen_size"]).with_high_risk(["cua-driver_get_screen_size"]);
    gate.set_policy(tightened).expect("set policy");
    assert_eq!(gate.grants().len(), 1, "the stored grant stays for audit");
    assert_eq!(
        gate.authorize(&subject, "call-2", "hash-2")
            .expect_err("session must be paused")
            .code(),
        CuaErrorCode::ConsentRequired
    );
    assert_eq!(
        gate.grant(ConsentScope::Session, &subject)
            .expect_err("session now refused")
            .code(),
        CuaErrorCode::ScopeNotAllowed
    );
    assert_eq!(
        gate.grant(ConsentScope::Permanent, &subject)
            .expect_err("permanent now refused")
            .code(),
        CuaErrorCode::ScopeNotAllowed
    );
    assert_eq!(
        gate.policy().scopes_for("cua-driver_get_screen_size"),
        vec![ConsentScope::Once]
    );
    assert_eq!(
        gate.grant_once(&subject, "call-3", "hash-3")
            .expect("once still allowed")
            .scope,
        ConsentScope::Once
    );
}
