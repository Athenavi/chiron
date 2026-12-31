//! 审批恢复的路由与编排：读取真实持久化的审批状态、把用户决定先写入持久记录再交付票据。
//!
//! 安全语义：
//! - GET 只返回当前认证用户/租户名下会话的 `waiting_approval` / `running` / `expired` 记录，
//!   其它用户、其它租户或不存在的会话一律 404；已过期记录可被 UI 显示为“已过期/需重新发起”；
//! - 决定路由先由 store 原子消费 `waiting_approval`（approve/edit → `running`，reject →
//!   `completed`），成功后才把决定交付给进程内等待者；过期记录返回 409 `approval_expired`，
//!   不交付、不执行工具；已消费或不存在仍按 404 处理；
//! - **只要存在持久 store，就绝不在 store 之外交付进程内票据**：`ApprovalDecisionOutcome::NotFound`
//!   （记录不存在、已终态、非 `waiting_approval` 等）与 `Expired` 都直接返回，不再回退到
//!   [`crate::AgentService::decide_approval`]。否则会出现“store 已持久拒绝/已终结，但并发
//!   请求仍看到并批准了内存票据”导致工具被执行或双重决定；
//! - 没有 SQLite 存储时（纯内存状态不启用 Agent 回合）退化为原有的进程内票据语义。
//!
//! 该模块由 [`crate::agent`] 以 `#[path]` 声明，模块路径为
//! `crate::agent::approvals_recovery`。

use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use chiron_engine::{ApprovalArguments, ApprovalDecision};
use chiron_store::{
    APPROVAL_STATUS_EXPIRED, ApprovalDecisionOutcome, SessionScope, StoreError, TurnApprovalRecord,
};
use serde::Serialize;
use tracing::warn;

use crate::AppState;
use crate::auth::AuthUser;
use crate::error::error_response;
use crate::rbac;
use crate::router::{internal_error, require_permission, session_not_found, success_json};

/// 409 `approval_expired`：审批记录已过期（等待超时、回合超时或进程重启恢复），工具未执行。
pub(crate) const ERROR_CODE_APPROVAL_EXPIRED: &str = "approval_expired";
/// 409 的固定文案；不包含底层错误细节。
pub(crate) const ERROR_MESSAGE_APPROVAL_EXPIRED: &str =
    "the approval has expired; the tool was not executed";

/// 审批决定路由的处理结果（决定 HTTP 状态码）。
pub(crate) enum ApprovalRouteOutcome {
    /// 决定已交付给本回合的等待者。
    Accepted,
    /// 当前作用域下没有可决定的 pending 票据（不存在、已消费、已取消或属于他人）。
    NotFound,
    /// 审批记录已过期；没有交付决定，工具不会执行。
    Expired,
    /// 存储不可用。
    Unavailable,
}

/// 409 `approval_expired` 响应（稳定 code，不携带内部状态）。
pub(crate) fn approval_expired() -> Response {
    error_response(
        StatusCode::CONFLICT,
        ERROR_CODE_APPROVAL_EXPIRED,
        ERROR_MESSAGE_APPROVAL_EXPIRED,
    )
}

/// 消费一条待审批记录并交付决定。
///
/// SQLite 状态：先用 store 原子地把 `waiting_approval` 推进到 `running`（approve/edit）或
/// `completed`（reject），成功后才调用 [`crate::AgentService::decide_approval`] 交付进程内
/// 票据。过期记录返回 [`ApprovalRouteOutcome::Expired`] 并撤销仍在等待的票据。**存在 store
/// 时**，`decide_turn_approval_for` 返回 `NotFound`（不存在、已消费、已取消、已过期后的
/// 终态或其它非 `waiting_approval` 状态）一律直接返回 [`ApprovalRouteOutcome::NotFound`]，
/// 绝不回退到进程内票据，也不丢弃票据（避免误伤并发中已胜出但尚未交付的那一次决定）；
/// 纯内存票据回退只保留给没有 settings store 的旧/测试路径。审批门先登记内存票据再写
/// `waiting_approval`，因此在落库完成前到达的决定同样得到 `NotFound`（404）：不消费票据、
/// 不执行工具，票据保持等待，落库后重试即可正常交付。交付失败（票据已被清理）时
/// approve/edit 的记录被标为 `expired`，绝不留下可被误认为“已批准待执行”的状态。
pub(crate) fn decide_persisted_approval(
    state: &AppState,
    user: &AuthUser,
    session_id: &str,
    tool_call_id: &str,
    decision: ApprovalDecision,
    arguments: Option<ApprovalArguments>,
    reason: Option<String>,
) -> ApprovalRouteOutcome {
    let Some(agent) = state.agent() else {
        return ApprovalRouteOutcome::NotFound;
    };
    let Some(store) = state.settings_store() else {
        return if agent.decide_approval(user, session_id, tool_call_id, decision, arguments, reason)
        {
            ApprovalRouteOutcome::Accepted
        } else {
            ApprovalRouteOutcome::NotFound
        };
    };
    let scope = SessionScope::new(user.id.clone(), user.tenant_id);
    let edited_arguments = match decision {
        ApprovalDecision::Edit => arguments.as_ref().map(ApprovalArguments::to_json_string),
        ApprovalDecision::Approve | ApprovalDecision::Reject => None,
    };
    let outcome = match store.decide_turn_approval_for(
        &scope,
        session_id,
        tool_call_id,
        decision.as_str(),
        edited_arguments.as_deref(),
        reason.as_deref(),
    ) {
        Ok(outcome) => outcome,
        Err(error) => {
            warn!(%error, "failed to persist an approval decision");
            return ApprovalRouteOutcome::Unavailable;
        }
    };
    match outcome {
        ApprovalDecisionOutcome::Decided(_record) => {
            if agent.decide_approval(user, session_id, tool_call_id, decision, arguments, reason) {
                ApprovalRouteOutcome::Accepted
            } else {
                // 票据已不在（回合结束/票据被清理）：决定未能送达，工具不会执行。
                match decision {
                    ApprovalDecision::Reject => {
                        // reject 本就不执行工具，completed 仍是真实状态。
                    }
                    ApprovalDecision::Approve | ApprovalDecision::Edit => {
                        if let Err(error) = store.abandon_turn_approval_for(
                            &scope,
                            session_id,
                            tool_call_id,
                            "approval ticket was no longer pending",
                        ) {
                            warn!(%error, "failed to expire an undelivered approval");
                        }
                    }
                }
                ApprovalRouteOutcome::NotFound
            }
        }
        ApprovalDecisionOutcome::Expired => {
            // 撤销尚未消费的进程内票据：等待者按 fail-closed 结束，工具不会执行。
            let _ = agent.discard_approval(user, session_id, tool_call_id);
            ApprovalRouteOutcome::Expired
        }
        ApprovalDecisionOutcome::NotFound => {
            // store 存在时，NotFound 表示原子消费失败（不存在/已消费/已取消/已终态/非
            // waiting_approval）。此时绝不能回退到进程内票据：例如 reject 已把记录写成
            // completed、但尚未把拒绝交付给等待者，并发的 approve 会看到 NotFound；若这里
            // 再调用 `agent.decide_approval`，就会出现“持久拒绝但工具已执行”或双重决定。
            // 也不 discard 票据，避免误伤另一次已经由 store 成功消费、尚未完成交付的决定。
            // 同一原因，审批门“已登记票据、waiting 尚未落库”窗口内到达的决定也走这里：
            // 票据保持等待，落库成功后重试即可交付，绝不出现无主票据。
            // 纯内存回退只保留给函数开头没有 settings store 的旧/测试路径。
            ApprovalRouteOutcome::NotFound
        }
    }
}

/// `GET /v1/sessions/{id}/pending-approvals` 的一条审批记录。
///
/// 字段与 store 的 [`TurnApprovalRecord`] 对齐但不暴露 `tenant_id` / `user_id`；时间戳为
/// Unix 毫秒。`arguments` 是模型给出的原始参数，`edited_arguments` 只在 edit 决定后存在。
#[derive(Debug, Serialize)]
struct PendingApprovalPayload {
    id: String,
    turn_id: String,
    session_id: String,
    status: String,
    tool_call_id: String,
    tool_name: String,
    arguments: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    edited_arguments: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    decision: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    decision_reason: Option<String>,
    recovery_policy: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    recovery_reason: Option<String>,
    created_at: i64,
    updated_at: i64,
    expires_at: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    decided_at: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    finished_at: Option<i64>,
}

impl From<TurnApprovalRecord> for PendingApprovalPayload {
    fn from(record: TurnApprovalRecord) -> Self {
        Self {
            id: record.id,
            turn_id: record.turn_id,
            session_id: record.session_id,
            status: record.status,
            tool_call_id: record.tool_call_id,
            tool_name: record.tool_name,
            arguments: record.arguments,
            edited_arguments: record.edited_arguments,
            decision: record.decision,
            decision_reason: record.decision_reason,
            recovery_policy: record.recovery_policy,
            recovery_reason: record.recovery_reason,
            created_at: record.created_at,
            updated_at: record.updated_at,
            expires_at: record.expires_at,
            decided_at: record.decided_at,
            finished_at: record.finished_at,
        }
    }
}

/// 待审批列表响应体（`items` 最新在前）。
#[derive(Debug, Serialize)]
struct PendingApprovalListPayload {
    items: Vec<PendingApprovalPayload>,
    total: usize,
}

/// `GET /v1/sessions/{id}/pending-approvals`：返回会话中真实持久化的审批状态。
///
/// 需要有效 Bearer 与 `chat:read`（登录会话按角色、API Key 按 scope 校验）。只返回当前
/// 用户/租户名下的会话；会话不存在或属于他人时 404（不泄漏存在性）。列表包含
/// `waiting_approval`、`running` 与 `expired` 记录（已按 `expires_at` 惰性过期）；已过期记录
/// 对应的进程内票据会立即失效，保证之后不会再交付决定。UI 可据 `status = "expired"` /
/// `recovery_reason` 显示“已过期/需重新发起”，旧工具调用不会被自动重放。
///
/// 状态码：
/// - 200：`{"success":true,"data":{"items":[...],"total":N}}`；
/// - 401 `unauthorized`：缺少 Bearer 令牌，或令牌无效/已登出；
/// - 403 `forbidden`：当前角色缺少 `chat:read` 权限，或 API Key 缺少 `chat:read`；
/// - 404 `not_found`：会话不存在或不属于当前用户/租户；
/// - 500 `internal_error`：存储不可用（不携带内部错误细节）。
pub(crate) async fn list_pending_approvals(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    let user = match require_permission(&state, &headers, rbac::PERM_CHAT_READ) {
        Ok(user) => user,
        Err(response) => return response,
    };
    let Some(store) = state.settings_store() else {
        // 非 SQLite 状态不持久化审批记录：仍校验会话归属，然后返回真实的空列表。
        return if state.session_store().get(&user, &id).is_some() {
            success_json(
                StatusCode::OK,
                PendingApprovalListPayload {
                    items: Vec::new(),
                    total: 0,
                },
            )
        } else {
            session_not_found()
        };
    };
    let scope = SessionScope::new(user.id.clone(), user.tenant_id);
    let records = match store.list_turn_approvals_for(&scope, &id) {
        Ok(records) => records,
        Err(StoreError::NotFound { .. }) => return session_not_found(),
        Err(error) => {
            warn!(%error, "failed to list pending approvals");
            return internal_error();
        }
    };
    // 已过期的记录立即撤销仍在等待的进程内票据，避免旧票据之后被决定。
    if let Some(agent) = state.agent() {
        for record in records
            .iter()
            .filter(|record| record.status == APPROVAL_STATUS_EXPIRED)
        {
            let _ = agent.discard_approval(&user, &id, &record.tool_call_id);
        }
    }
    let items: Vec<PendingApprovalPayload> = records
        .into_iter()
        .map(PendingApprovalPayload::from)
        .collect();
    let total = items.len();
    success_json(StatusCode::OK, PendingApprovalListPayload { items, total })
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use chiron_engine::{
        ApprovalGate, ApprovalRequest, CancelHandle, McpApprovalDecision, McpApprovalGate,
        McpApprovalRequest, MockProvider, MockStep, ToolCall,
    };
    use chiron_store::{NewSession, NewTurn, SqliteStore};
    use serde_json::json;

    use super::*;
    use crate::agent::{
        AGENT_APPROVAL_PERSIST_FAILED_MESSAGE, AgentService, ApprovalKey, TurnApprovalGate,
        TurnMcpApprovalGate, TurnRegistration, TurnScope,
    };
    use crate::config::Config;

    const SESSION_ID: &str = "sess_approval_tests";
    const TURN_ID: &str = "turn_approval_tests";
    const CALL_ID: &str = "call_1";

    fn test_user() -> AuthUser {
        AuthUser {
            id: "usr_approval_tests".to_owned(),
            email: "approval-tests@example.test".to_owned(),
            username: String::new(),
            name: "Approval Tests".to_owned(),
            nickname: String::new(),
            role: "owner".to_owned(),
            tenant_id: 1,
            password_set: false,
            must_change_password: false,
        }
    }

    fn empty_agent() -> Arc<AgentService> {
        Arc::new(AgentService::new(Arc::new(MockProvider::new(Vec::<
            MockStep,
        >::new(
        )))))
    }

    fn approval_request() -> ApprovalRequest {
        ApprovalRequest {
            session_id: SESSION_ID.to_owned(),
            call: ToolCall::new(CALL_ID, "guarded", r#"{"value":"original"}"#),
        }
    }

    /// 真实 SQLite 上的持久化审批门夹具：会话（及可选回合）已落库，回合 active 登记仍持有。
    struct PersistentGateFixture {
        _registration: TurnRegistration,
        state: AppState,
        store: Arc<SqliteStore>,
        agent: Arc<AgentService>,
        gate: Arc<TurnApprovalGate>,
        user: AuthUser,
        scope: TurnScope,
        /// 最后声明以便最后 drop：先关闭 SQLite 连接再删除临时目录（Windows 更稳妥）。
        _dir: tempfile::TempDir,
    }

    impl PersistentGateFixture {
        fn store_scope(&self) -> SessionScope {
            SessionScope::new(self.user.id.clone(), self.user.tenant_id)
        }
    }

    /// `create_turn = false` 时不预建回合行，使 waiting 记录的 INSERT 必然失败。
    fn persistent_gate_fixture(create_turn: bool) -> PersistentGateFixture {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = Arc::new(SqliteStore::open(dir.path().join("chiron.db")).expect("open store"));
        store.migrate().expect("migrate");
        let user = test_user();
        let scope = SessionScope::new(user.id.clone(), user.tenant_id);
        let agent = empty_agent();
        let mut state = AppState::with_sqlite_store(Config::default(), Arc::clone(&store));
        state.agent = Some(Arc::clone(&agent));
        store
            .create_session(NewSession::new(scope.clone(), "approval race").with_id(SESSION_ID))
            .expect("create session");
        if create_turn {
            store
                .create_turn_for(&scope, SESSION_ID, NewTurn::new().with_id(TURN_ID))
                .expect("create turn");
        }
        let (registration, gate) = agent
            .begin_turn_with_persistence(
                &user,
                SESSION_ID,
                CancelHandle::new(),
                Some(Arc::clone(&store)),
                60_000,
            )
            .expect("persistent turn must register");
        gate.turn_id
            .set(TURN_ID.to_owned())
            .expect("turn id may only be set once");
        PersistentGateFixture {
            _registration: registration,
            state,
            store,
            agent,
            gate,
            scope: TurnScope::new(user.tenant_id, &user.id, SESSION_ID),
            user,
            _dir: dir,
        }
    }

    /// 安装“已登记、未落库”窗口的钩子。钩子在 `request_approval` 内、`persist_waiting`
    /// 之前同步执行，可在窗口内直接调用真实的决定路径并记录结果，无需阻塞线程或依赖调度时序。
    fn install_race_hook<F>(gate: &TurnApprovalGate, hook: F)
    where
        F: Fn() + Send + Sync + 'static,
    {
        gate.race_hook
            .set(Arc::new(hook))
            .ok()
            .expect("the race hook may only be installed once");
    }

    async fn wait_for_record(
        fixture: &PersistentGateFixture,
        call_id: &str,
        expected_status: &str,
    ) -> TurnApprovalRecord {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        loop {
            if let Some(record) = fixture
                .store
                .find_turn_approval_for(&fixture.store_scope(), SESSION_ID, call_id)
                .expect("find approval")
            {
                if record.status == expected_status {
                    return record;
                }
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for approval {call_id} to become {expected_status}"
            );
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    }

    /// 失配窗口回归：内存票据已登记但 waiting 记录尚未落库时到达的 approve/reject 必须得到
    /// NotFound（HTTP 404），且不消费票据、不执行工具；落库完成后重试恰好成功一次并交付给
    /// 同一张已登记的票据，绝不会留下“记录已被消费、票据却无人决定”的悬挂等待。
    #[tokio::test]
    async fn decision_arriving_before_waiting_persist_is_404_and_the_ticket_stays_decidable() {
        for decision in [ApprovalDecision::Approve, ApprovalDecision::Reject] {
            let fixture = persistent_gate_fixture(true);
            let key = ApprovalKey::new(fixture.scope.clone(), CALL_ID);
            let hook_pending = Arc::new(Mutex::new(None::<bool>));
            let early_outcome = Arc::new(Mutex::new(None::<bool>));
            let early_pending = Arc::new(Mutex::new(None::<bool>));
            {
                let state = fixture.state.clone();
                let user = fixture.user.clone();
                let agent = Arc::clone(&fixture.agent);
                let key = key.clone();
                let hook_pending = Arc::clone(&hook_pending);
                let early_outcome = Arc::clone(&early_outcome);
                let early_pending = Arc::clone(&early_pending);
                install_race_hook(&fixture.gate, move || {
                    // 此刻 register_approval 已返回、persist_waiting 尚未执行：票据已登记但
                    // store 中没有 waiting 记录，并发决定只能得到 NotFound 且不得消费票据。
                    *hook_pending.lock().expect("hook pending mutex") =
                        Some(agent.turns.lock().pending.contains_key(&key));
                    let outcome = decide_persisted_approval(
                        &state,
                        &user,
                        SESSION_ID,
                        CALL_ID,
                        decision,
                        None,
                        Some("decided before persist".to_owned()),
                    );
                    *early_outcome.lock().expect("early outcome mutex") =
                        Some(matches!(outcome, ApprovalRouteOutcome::NotFound));
                    *early_pending.lock().expect("early pending mutex") =
                        Some(agent.turns.lock().pending.contains_key(&key));
                });
            }

            let gate = Arc::clone(&fixture.gate);
            let waiting =
                tokio::spawn(async move { gate.request_approval(approval_request()).await });

            // 等到 waiting 落库：它发生在钩子（窗口内的并发决定）之后，因此钩子记录已写入。
            let waiting_record = wait_for_record(&fixture, CALL_ID, "waiting_approval").await;
            assert_eq!(waiting_record.tool_call_id, CALL_ID);
            assert_eq!(waiting_record.turn_id, TURN_ID);
            assert_eq!(
                *hook_pending.lock().expect("hook pending mutex"),
                Some(true),
                "the memory ticket must be registered before waiting is persisted ({decision:?})"
            );
            assert_eq!(
                *early_outcome.lock().expect("early outcome mutex"),
                Some(true),
                "a decision before waiting is persisted must be NotFound ({decision:?})"
            );
            assert_eq!(
                *early_pending.lock().expect("early pending mutex"),
                Some(true),
                "NotFound must not discard the registered ticket ({decision:?})"
            );

            // 落库后重试：恰好一次交付，等待者收到与决定一致的票据。
            let accepted = decide_persisted_approval(
                &fixture.state,
                &fixture.user,
                SESSION_ID,
                CALL_ID,
                decision,
                None,
                Some("retry after persist".to_owned()),
            );
            assert!(matches!(accepted, ApprovalRouteOutcome::Accepted));
            let approval = tokio::time::timeout(Duration::from_secs(2), waiting)
                .await
                .expect("the ticket must resolve after the retried decision")
                .expect("the approval task must not panic")
                .expect("the waiting ticket must receive the decision");
            assert_eq!(approval.effective_decision(), Some(decision));
            assert!(
                !fixture.agent.turns.lock().pending.contains_key(&key),
                "the ticket must be consumed exactly once"
            );

            // 再次决定为 NotFound，不会第二次交付或第二次执行工具。
            let again = decide_persisted_approval(
                &fixture.state,
                &fixture.user,
                SESSION_ID,
                CALL_ID,
                decision,
                None,
                None,
            );
            assert!(matches!(again, ApprovalRouteOutcome::NotFound));
            let final_status = match decision {
                ApprovalDecision::Approve => "running",
                ApprovalDecision::Reject => "completed",
                other => panic!("unexpected approval decision {other:?}"),
            };
            let record = wait_for_record(&fixture, CALL_ID, final_status).await;
            assert_eq!(record.decision.as_deref(), Some(decision.as_str()));
        }
    }

    /// 登记成功后落库失败（此处置为插入找不到所属回合）：必须撤销刚登记的票据并立即
    /// fail-closed，不等待决定、不执行工具，也不留下可被决定的 waiting 记录。
    #[tokio::test]
    async fn persist_failure_after_registration_revokes_the_ticket_and_fails_closed() {
        let fixture = persistent_gate_fixture(false);
        let key = ApprovalKey::new(fixture.scope.clone(), CALL_ID);
        let hook_pending = Arc::new(Mutex::new(None::<bool>));
        {
            let agent = Arc::clone(&fixture.agent);
            let key = key.clone();
            let hook_pending = Arc::clone(&hook_pending);
            install_race_hook(&fixture.gate, move || {
                *hook_pending.lock().expect("hook pending mutex") =
                    Some(agent.turns.lock().pending.contains_key(&key));
            });
        }

        let gate = Arc::clone(&fixture.gate);
        let waiting = tokio::spawn(async move { gate.request_approval(approval_request()).await });

        let result = tokio::time::timeout(Duration::from_secs(2), waiting)
            .await
            .expect("a persist failure must finish the request, not wait for a decision")
            .expect("the approval task must not panic");
        let error = result.expect_err("a persist failure must fail closed");
        assert_eq!(error.message, AGENT_APPROVAL_PERSIST_FAILED_MESSAGE);
        assert_eq!(
            *hook_pending.lock().expect("hook pending mutex"),
            Some(true),
            "the ticket must already be registered when persistence runs"
        );

        assert!(
            !fixture.agent.turns.lock().pending.contains_key(&key),
            "a persist failure must revoke the just-registered ticket"
        );
        assert!(
            fixture
                .store
                .find_turn_approval_for(&fixture.store_scope(), SESSION_ID, CALL_ID)
                .expect("find approval")
                .is_none(),
            "a failed persist must not leave a waiting record"
        );
        let late = decide_persisted_approval(
            &fixture.state,
            &fixture.user,
            SESSION_ID,
            CALL_ID,
            ApprovalDecision::Approve,
            None,
            None,
        );
        assert!(matches!(late, ApprovalRouteOutcome::NotFound));
    }

    /// MCP 审批与 Chat 审批共用同一顺序：先登记票据再持久化 waiting（工具名为代理名，
    /// 参数为能力 + 原始参数），并通过同一 decide_persisted_approval 路径交付一次决定。
    #[tokio::test]
    async fn mcp_approval_registers_before_persisting_and_shares_the_chat_decision_path() {
        let fixture = persistent_gate_fixture(true);
        let (events_tx, mut events_rx) = tokio::sync::mpsc::channel(8);
        *fixture.gate.events.lock().expect("events mutex") = Some(events_tx);
        let key = ApprovalKey::new(fixture.scope.clone(), "mcp-call-1");
        let hook_pending = Arc::new(Mutex::new(None::<bool>));
        {
            let agent = Arc::clone(&fixture.agent);
            let key = key.clone();
            let hook_pending = Arc::clone(&hook_pending);
            install_race_hook(&fixture.gate, move || {
                *hook_pending.lock().expect("hook pending mutex") =
                    Some(agent.turns.lock().pending.contains_key(&key));
            });
        }

        let mcp = Arc::new(TurnMcpApprovalGate {
            turn: Arc::clone(&fixture.gate),
        });
        let request = McpApprovalRequest {
            call_id: "mcp-call-1".to_owned(),
            session_id: SESSION_ID.to_owned(),
            turn_id: TURN_ID.to_owned(),
            server: "srv".to_owned(),
            tool: "write_note".to_owned(),
            capability: "mcp:srv/write_note".to_owned(),
            description: "write a note".to_owned(),
            arguments: json!({"text": "hello"})
                .as_object()
                .cloned()
                .expect("arguments object"),
            read_only_hint: false,
            destructive_hint: true,
        };
        let mcp_for_task = Arc::clone(&mcp);
        let waiting = tokio::spawn(async move { mcp_for_task.request_approval(request).await });

        let record = wait_for_record(&fixture, "mcp-call-1", "waiting_approval").await;
        assert_eq!(record.tool_name, chiron_engine::MCP_TOOL_PROXY_NAME);
        assert!(record.arguments.contains("mcp:srv/write_note"));
        assert_eq!(
            *hook_pending.lock().expect("hook pending mutex"),
            Some(true),
            "the MCP ticket must be registered before waiting is persisted"
        );

        let accepted = decide_persisted_approval(
            &fixture.state,
            &fixture.user,
            SESSION_ID,
            "mcp-call-1",
            ApprovalDecision::Approve,
            None,
            Some("mcp ok".to_owned()),
        );
        assert!(matches!(accepted, ApprovalRouteOutcome::Accepted));
        let decision = tokio::time::timeout(Duration::from_secs(2), waiting)
            .await
            .expect("the MCP approval must resolve")
            .expect("the MCP approval task must not panic")
            .expect("the MCP gate must return a decision");
        assert_eq!(decision, McpApprovalDecision::Approve);

        let event = tokio::time::timeout(Duration::from_secs(2), events_rx.recv())
            .await
            .expect("the approval event must be sent")
            .expect("the approval event channel must stay open");
        assert_eq!(event.r#type, chiron_engine::EventType::Approval);
        assert!(!fixture.agent.turns.lock().pending.contains_key(&key));
    }

    /// 没有 settings store 的旧/测试路径：决定仍由进程内票据交付。
    #[tokio::test]
    async fn memory_only_path_without_settings_store_still_delivers_the_pending_ticket() {
        let agent = empty_agent();
        let mut state = AppState::new(Config::default());
        state.agent = Some(Arc::clone(&agent));
        assert!(
            state.settings_store().is_none(),
            "this test must exercise the pure in-memory legacy path"
        );
        let user = test_user();
        let (registration, gate) = agent
            .begin_turn(&user, SESSION_ID, CancelHandle::new())
            .expect("memory-only turn must register");
        let pending = gate.request_approval(approval_request());

        let outcome = decide_persisted_approval(
            &state,
            &user,
            SESSION_ID,
            CALL_ID,
            ApprovalDecision::Approve,
            None,
            Some("memory fallback".to_owned()),
        );
        assert!(matches!(outcome, ApprovalRouteOutcome::Accepted));
        let approval = pending
            .await
            .expect("the memory ticket must receive the decision");
        assert_eq!(approval.session_id, SESSION_ID);
        assert_eq!(approval.tool_call_id, CALL_ID);
        assert_eq!(
            approval.effective_decision(),
            Some(ApprovalDecision::Approve)
        );
        assert_eq!(approval.reason.as_deref(), Some("memory fallback"));

        let again = decide_persisted_approval(
            &state,
            &user,
            SESSION_ID,
            CALL_ID,
            ApprovalDecision::Reject,
            None,
            None,
        );
        assert!(matches!(again, ApprovalRouteOutcome::NotFound));
        registration.finish();
    }

    /// store 存在时，store 返回 NotFound 绝不能回退到（也不得消费）仍挂着的内存票据。
    ///
    /// 这里故意只登记进程内票据、不写 `waiting_approval` 记录，模拟 reject 已把 SQLite
    /// 写成终态（或记录被清理）但内存票据尚未交付/清理的窗口。
    #[tokio::test]
    async fn store_not_found_never_delivers_or_consumes_a_pending_memory_ticket() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = Arc::new(SqliteStore::open(dir.path().join("chiron.db")).expect("open store"));
        store.migrate().expect("migrate");
        let agent = empty_agent();
        let mut state = AppState::with_sqlite_store(Config::default(), Arc::clone(&store));
        state.agent = Some(Arc::clone(&agent));
        assert!(
            state.settings_store().is_some(),
            "this test must exercise the persistent-store path"
        );

        let user = test_user();
        let (registration, _gate) = agent
            .begin_turn_with_persistence(
                &user,
                SESSION_ID,
                CancelHandle::new(),
                Some(Arc::clone(&store)),
                60_000,
            )
            .expect("persistent turn must register");
        // 只登记进程内票据，不写 waiting_approval：store 中没有任何可消费的记录。
        let scope = TurnScope::new(user.tenant_id, &user.id, SESSION_ID);
        let _pending = agent
            .turns
            .register_approval(&scope, CALL_ID, registration.token())
            .expect("memory ticket must register");
        let key = ApprovalKey::new(scope, CALL_ID);

        let edit = ApprovalArguments::from_value(&json!({"value": "edited"}))
            .expect("edit arguments must be valid");
        for (decision, arguments) in [
            (ApprovalDecision::Approve, None),
            (ApprovalDecision::Reject, None),
            (ApprovalDecision::Edit, Some(edit)),
        ] {
            let outcome = decide_persisted_approval(
                &state,
                &user,
                SESSION_ID,
                CALL_ID,
                decision,
                arguments.clone(),
                Some("no persisted record".to_owned()),
            );
            assert!(
                matches!(outcome, ApprovalRouteOutcome::NotFound),
                "a missing store record must not fall back to the memory ticket ({decision:?})"
            );
            assert!(
                agent.turns.lock().pending.contains_key(&key),
                "the memory ticket must stay untouched when the store says NotFound ({decision:?})"
            );
        }

        drop(_pending);
        drop(registration);
    }
}
