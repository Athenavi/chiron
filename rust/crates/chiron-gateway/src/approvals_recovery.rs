//! 审批恢复的路由与编排：读取真实持久化的审批状态、把用户决定先写入持久记录再交付票据。
//!
//! 安全语义：
//! - GET 只返回当前认证用户/租户名下会话的 `waiting_approval` / `running` / `expired` 记录，
//!   其它用户、其它租户或不存在的会话一律 404；已过期记录可被 UI 显示为“已过期/需重新发起”；
//! - 决定路由先由 store 原子消费 `waiting_approval`（approve/edit → `running`，reject →
//!   `completed`），成功后才把决定交付给进程内等待者；过期记录返回 409 `approval_expired`，
//!   不交付、不执行工具；已消费或不存在仍按 404 处理；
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
/// `completed`（reject），再调用 [`crate::AgentService::decide_approval`] 交付进程内票据。
/// 过期记录返回 [`ApprovalRouteOutcome::Expired`] 并撤销仍在等待的票据；store 中不存在对应
/// 记录时回退到纯内存票据语义（兼容没有持久记录的调用方）。交付失败（票据已被清理）时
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
            // 没有可消费的持久记录（不存在/已消费/已取消）：保持旧的纯内存票据语义，
            // 只有仍在等待的票据才接受决定。
            if agent.decide_approval(user, session_id, tool_call_id, decision, arguments, reason) {
                ApprovalRouteOutcome::Accepted
            } else {
                ApprovalRouteOutcome::NotFound
            }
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
