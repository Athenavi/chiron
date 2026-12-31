//! 回合工具审批的持久记录（schema v21）。
//!
//! 审批记录回答三个问题：这个工具调用是否曾经进入审批、用户做了什么决定、在崩溃/重启/超时
//! 之后它是否还能被执行。安全边界：
//!
//! - 所有读写都按 `(tenant_id, user_id, session_id)` 作用域过滤；触发器要求会话与回合同属
//!   该作用域，跨用户/跨租户的读写与不存在不可区分；
//! - 工具调用进入审批时**先**写入 `waiting_approval`（含原始参数），随后才在进程内登记
//!   等待者；写入失败时调用方必须 fail-closed，不执行工具；
//! - `waiting_approval` 经用户决定转为 `running`（approve / edit，工具随后执行）或
//!   `completed`（reject，不执行）；`running` 再随工具结果或回合终态收敛为
//!   `completed` / `failed` / `cancelled` / `expired`；
//! - 等待超过 `expires_at`、回合超时或进程重启时遗留的 `waiting_approval` / `running`
//!   一律 `expired`；恢复策略固定为 `expire`，绝不自动重放旧工具调用或恢复其副作用；
//! - 原始 `arguments` 与归属写入后不可变，edit 的参数只写入 `edited_arguments`。

use rusqlite::{OptionalExtension, Row, Transaction, TransactionBehavior, params};
use serde::{Deserialize, Serialize};

use crate::error::{StoreError, StoreResult};
use crate::model::SessionScope;
use crate::store::{SqliteStore, new_id, now_ms};

/// 等待用户决定。
pub const APPROVAL_STATUS_WAITING: &str = "waiting_approval";
/// 决定已交付（approve / edit），工具可能正在执行。
pub const APPROVAL_STATUS_RUNNING: &str = "running";
/// 审批生命周期正常完成（reject 决定或工具执行成功）。
pub const APPROVAL_STATUS_COMPLETED: &str = "completed";
/// 工具执行失败或回合失败。
pub const APPROVAL_STATUS_FAILED: &str = "failed";
/// 回合被用户/运行时取消。
pub const APPROVAL_STATUS_CANCELLED: &str = "cancelled";
/// 等待超时、启动恢复或交付失败；工具未被本次审批执行。
pub const APPROVAL_STATUS_EXPIRED: &str = "expired";

/// `decision = approve`。
pub const APPROVAL_DECISION_APPROVE: &str = "approve";
/// `decision = reject`。
pub const APPROVAL_DECISION_REJECT: &str = "reject";
/// `decision = edit`（必须带编辑后的完整参数）。
pub const APPROVAL_DECISION_EDIT: &str = "edit";

/// 唯一支持的恢复策略：过期且绝不重放。schema CHECK 也固定为该值。
pub const APPROVAL_RECOVERY_POLICY_EXPIRE: &str = "expire";
/// 惰性过期 / 等待超时写入的恢复原因。
pub const APPROVAL_EXPIRED_WAIT_REASON: &str = "approval wait expired";
/// 原始参数与编辑后参数的最大字节数（与 schema CHECK 一致）。
pub const APPROVAL_ARGUMENTS_MAX_BYTES: usize = 262_144;
/// 决定理由的最大字符数（与 schema CHECK 一致）。
pub const APPROVAL_REASON_MAX_CHARS: usize = 4096;
/// 恢复原因的最大字符数（与 schema CHECK 一致）。
pub const APPROVAL_RECOVERY_REASON_MAX_CHARS: usize = 1024;
/// 审批记录 id / 会话 id / 回合 id / tool_call_id / 工具名的最大字符数。
pub const APPROVAL_ID_MAX_CHARS: usize = 128;
/// `list_turn_approvals_for` 一次返回的最大记录数（最新在前）。
pub const APPROVAL_PENDING_LIST_LIMIT: i64 = 100;

const SELECT_APPROVAL_BY_ID_SQL: &str =
    "SELECT id, turn_id, session_id, tenant_id, user_id, status,
     tool_call_id, tool_name, arguments, edited_arguments, decision, decision_reason,
     recovery_policy, recovery_reason, created_at, updated_at, expires_at, decided_at, finished_at
     FROM turn_approvals WHERE id = ?1";

const SELECT_APPROVAL_BY_CALL_SQL: &str =
    "SELECT id, turn_id, session_id, tenant_id, user_id, status,
     tool_call_id, tool_name, arguments, edited_arguments, decision, decision_reason,
     recovery_policy, recovery_reason, created_at, updated_at, expires_at, decided_at, finished_at
     FROM turn_approvals
     WHERE tenant_id = ?1 AND user_id = ?2 AND session_id = ?3 AND tool_call_id = ?4
     ORDER BY created_at DESC, id DESC
     LIMIT 1";

const SELECT_PENDING_APPROVALS_SQL: &str =
    "SELECT id, turn_id, session_id, tenant_id, user_id, status,
     tool_call_id, tool_name, arguments, edited_arguments, decision, decision_reason,
     recovery_policy, recovery_reason, created_at, updated_at, expires_at, decided_at, finished_at
     FROM turn_approvals
     WHERE tenant_id = ?1 AND user_id = ?2 AND session_id = ?3
       AND status IN ('waiting_approval', 'running', 'expired')
     ORDER BY created_at DESC, id DESC
     LIMIT ?4";

/// 一条持久化的工具审批记录。
///
/// `status` 为 [`APPROVAL_STATUS_WAITING`] 等字符串；`arguments` 永远是模型给出的原始参数，
/// edit 的完整参数只保存在 `edited_arguments`。`recovery_policy` 固定为
/// [`APPROVAL_RECOVERY_POLICY_EXPIRE`]；`recovery_reason` 记录过期/恢复原因。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TurnApprovalRecord {
    /// 审批记录 id（`apv_...`）。
    pub id: String,
    /// 所属回合 id。
    pub turn_id: String,
    /// 所属会话 id。
    pub session_id: String,
    /// 所属租户。
    pub tenant_id: i64,
    /// 所属用户 id。
    pub user_id: String,
    /// 当前状态（见模块常量）。
    pub status: String,
    /// 工具调用 id（模型给出，回合内唯一）。
    pub tool_call_id: String,
    /// 工具名。
    pub tool_name: String,
    /// 模型给出的原始参数 JSON 文本（不可变）。
    pub arguments: String,
    /// edit 决定带来的完整参数 JSON 文本；其它情况为 `None`。
    pub edited_arguments: Option<String>,
    /// 用户决定：`approve` / `reject` / `edit`；未决定时为 `None`。
    pub decision: Option<String>,
    /// 决定理由（截断后）；未提供时为 `None`。
    pub decision_reason: Option<String>,
    /// 恢复策略（固定 `expire`）。
    pub recovery_policy: String,
    /// 过期/恢复原因；未过期时为 `None`。
    pub recovery_reason: Option<String>,
    /// 创建时间（Unix 毫秒）。
    pub created_at: i64,
    /// 最近更新时间（Unix 毫秒）。
    pub updated_at: i64,
    /// 等待决定的最晚时间（Unix 毫秒）。
    pub expires_at: i64,
    /// 决定时间（Unix 毫秒）；未决定时为 `None`。
    pub decided_at: Option<i64>,
    /// 审批生命周期结束时间（Unix 毫秒）；未结束时为 `None`。
    pub finished_at: Option<i64>,
}

/// 新建一条等待审批记录的输入。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewTurnApproval {
    /// 所属回合 id（必须已存在且属于 `session_id`）。
    pub turn_id: String,
    /// 所属会话 id。
    pub session_id: String,
    /// 工具调用 id。
    pub tool_call_id: String,
    /// 工具名。
    pub tool_name: String,
    /// 模型给出的原始参数 JSON 文本。
    pub arguments: String,
    /// 等待决定的最晚时间（Unix 毫秒）；早于当前时间表示创建即已过期。
    pub expires_at: i64,
}

impl NewTurnApproval {
    /// 用回放/恢复所需的全部字段构造输入。
    pub fn new(
        turn_id: impl Into<String>,
        session_id: impl Into<String>,
        tool_call_id: impl Into<String>,
        tool_name: impl Into<String>,
        arguments: impl Into<String>,
        expires_at: i64,
    ) -> Self {
        Self {
            turn_id: turn_id.into(),
            session_id: session_id.into(),
            tool_call_id: tool_call_id.into(),
            tool_name: tool_name.into(),
            arguments: arguments.into(),
            expires_at,
        }
    }
}

/// [`SqliteStore::decide_turn_approval_for`] 的结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApprovalDecisionOutcome {
    /// 决定已成功写入；记录已转为 `running`（approve/edit）或 `completed`（reject）。
    Decided(TurnApprovalRecord),
    /// 记录已过期（含本次读取时刚刚到期）；调用方不得执行工具。
    Expired,
    /// 当前作用域下没有可决定的待审批记录（不存在 / 已决定 / 已取消等）。
    NotFound,
}

/// 回合终态类别；决定遗留审批记录的收敛结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApprovalTurnOutcome {
    /// 回合正常完成。
    Completed,
    /// 回合失败。
    Failed,
    /// 回合被用户/运行时取消。
    Cancelled,
    /// 回合因超时被取消；等待中的审批按过期处理。
    TimedOut,
}

impl SqliteStore {
    /// 在工具调用进入审批时原子写入一条 `waiting_approval` 记录。
    ///
    /// 会话必须属于 `scope`，且 `new.turn_id` 必须是该会话下已存在的回合；否则返回
    /// [`StoreError::NotFound`]。同一回合同一 `tool_call_id` 只能有一条记录（唯一约束）。
    /// 新记录没有 `decision` / `edited_arguments` / `decided_at` / `finished_at`；原始
    /// `arguments` 与归属列之后不可改。
    pub fn create_turn_approval_for(
        &self,
        scope: &SessionScope,
        new: NewTurnApproval,
    ) -> StoreResult<TurnApprovalRecord> {
        validate_scope(scope)?;
        validate_text("turn_id", &new.turn_id, APPROVAL_ID_MAX_CHARS)?;
        validate_text("session_id", &new.session_id, APPROVAL_ID_MAX_CHARS)?;
        validate_text("tool_call_id", &new.tool_call_id, APPROVAL_ID_MAX_CHARS)?;
        validate_text("tool_name", &new.tool_name, APPROVAL_ID_MAX_CHARS)?;
        validate_arguments(&new.arguments)?;
        if new.expires_at < 0 {
            return Err(StoreError::InvalidInput(
                "expires_at must not be negative".to_owned(),
            ));
        }
        // 允许创建即已过期（expires_at <= now）；created_at 取二者较小值以满足 CHECK。
        let now = now_ms();
        let created_at = now.min(new.expires_at);
        let id = format!("apv_{}", new_id());
        let mut conn = self.lock()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let owned: i64 = tx.query_row(
            "SELECT COUNT(*) FROM sessions s
             JOIN turns t ON t.session_id = s.id
             WHERE s.id = ?1 AND s.owner_id = ?2 AND s.tenant_id = ?3
               AND t.id = ?4",
            params![
                new.session_id,
                scope.owner_id(),
                scope.tenant_id(),
                new.turn_id
            ],
            |row| row.get(0),
        )?;
        if owned == 0 {
            return Err(StoreError::not_found("session", &new.session_id));
        }
        tx.execute(
            "INSERT INTO turn_approvals
                 (id, turn_id, session_id, tenant_id, user_id, status, tool_call_id, tool_name,
                  arguments, edited_arguments, decision, decision_reason, recovery_policy,
                  recovery_reason, created_at, updated_at, expires_at, decided_at, finished_at)
             VALUES (?1, ?2, ?3, ?4, ?5, 'waiting_approval', ?6, ?7, ?8, NULL, NULL, NULL,
                     'expire', NULL, ?9, ?10, ?11, NULL, NULL)",
            params![
                id,
                new.turn_id,
                new.session_id,
                scope.tenant_id(),
                scope.owner_id(),
                new.tool_call_id,
                new.tool_name,
                new.arguments,
                created_at,
                now,
                new.expires_at,
            ],
        )?;
        let record = select_approval_by_id(&tx, &id)?
            .ok_or_else(|| StoreError::not_found("turn approval", &id))?;
        tx.commit()?;
        Ok(record)
    }

    /// 读取当前作用域、会话、`tool_call_id` 下**最新**的一条审批记录（任意状态）。
    ///
    /// 作用域不匹配、记录不存在时返回 `Ok(None)`；不泄漏其他用户/租户的审批是否存在。
    pub fn find_turn_approval_for(
        &self,
        scope: &SessionScope,
        session_id: &str,
        tool_call_id: &str,
    ) -> StoreResult<Option<TurnApprovalRecord>> {
        validate_scope(scope)?;
        validate_text("session_id", session_id, APPROVAL_ID_MAX_CHARS)?;
        validate_text("tool_call_id", tool_call_id, APPROVAL_ID_MAX_CHARS)?;
        let conn = self.lock()?;
        select_latest_approval(&conn, scope, session_id, tool_call_id)
    }

    /// 列出当前用户/租户会话下仍值得展示的审批记录：`waiting_approval`、`running` 与
    /// `expired`（最新在前，最多 [`APPROVAL_PENDING_LIST_LIMIT`] 条）。
    ///
    /// 读取前先把该会话中已超过 `expires_at` 的 `waiting_approval` 记录原子置为 `expired`
    /// （`recovery_reason = 'approval wait expired'`）；`running` 记录不按时间过期，避免把
    /// 已批准且可能正在执行的工具错误标成未执行。会话不存在或不属于 `scope` 返回
    /// [`StoreError::NotFound`]。
    pub fn list_turn_approvals_for(
        &self,
        scope: &SessionScope,
        session_id: &str,
    ) -> StoreResult<Vec<TurnApprovalRecord>> {
        validate_scope(scope)?;
        validate_text("session_id", session_id, APPROVAL_ID_MAX_CHARS)?;
        let now = now_ms();
        let mut conn = self.lock()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let owned: i64 = tx.query_row(
            "SELECT COUNT(*) FROM sessions WHERE id = ?1 AND owner_id = ?2 AND tenant_id = ?3",
            params![session_id, scope.owner_id(), scope.tenant_id()],
            |row| row.get(0),
        )?;
        if owned == 0 {
            return Err(StoreError::not_found("session", session_id));
        }
        expire_due_approvals(&tx, scope, session_id, now)?;
        let records = {
            let mut stmt = tx.prepare(SELECT_PENDING_APPROVALS_SQL)?;
            let rows = stmt.query_map(
                params![
                    scope.tenant_id(),
                    scope.owner_id(),
                    session_id,
                    APPROVAL_PENDING_LIST_LIMIT
                ],
                approval_from_row,
            )?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        };
        tx.commit()?;
        Ok(records)
    }

    /// 原子消费一条 `waiting_approval` 记录并写入用户决定。
    ///
    /// - `approve` / `edit`：记录转为 `running`、写入 `decided_at`（edit 同时写入
    ///   `edited_arguments`）；调用方随后才把决定交付给进程内等待者；
    /// - `reject`：记录直接转为 `completed`（不执行工具）；
    /// - 已过 `expires_at` 的等待记录先转 `expired` 并返回
    ///   [`ApprovalDecisionOutcome::Expired`]；已经是 `expired` 的直接返回 `Expired`；
    /// - 其它状态（`running` / `completed` / `failed` / `cancelled`）与不存在返回
    ///   [`ApprovalDecisionOutcome::NotFound`]，不修改任何记录。
    ///
    /// `edited_arguments` 只允许用于 `edit` 且必填；其它决定传入会返回
    /// [`StoreError::InvalidInput`]。`reason` 按 [`APPROVAL_REASON_MAX_CHARS`] 截断。读取、判断
    /// 与状态写入在同一个 IMMEDIATE 事务内完成。
    pub fn decide_turn_approval_for(
        &self,
        scope: &SessionScope,
        session_id: &str,
        tool_call_id: &str,
        decision: &str,
        edited_arguments: Option<&str>,
        reason: Option<&str>,
    ) -> StoreResult<ApprovalDecisionOutcome> {
        validate_scope(scope)?;
        validate_text("session_id", session_id, APPROVAL_ID_MAX_CHARS)?;
        validate_text("tool_call_id", tool_call_id, APPROVAL_ID_MAX_CHARS)?;
        match decision {
            APPROVAL_DECISION_APPROVE | APPROVAL_DECISION_REJECT => {
                if edited_arguments.is_some() {
                    return Err(StoreError::InvalidInput(
                        "edited arguments are only valid for an edit decision".to_owned(),
                    ));
                }
            }
            APPROVAL_DECISION_EDIT => {
                let Some(edited) = edited_arguments else {
                    return Err(StoreError::InvalidInput(
                        "an edit decision requires edited arguments".to_owned(),
                    ));
                };
                validate_arguments(edited)?;
            }
            other => {
                return Err(StoreError::InvalidInput(format!(
                    "unknown approval decision: {other}"
                )));
            }
        }
        let now = now_ms();
        let mut conn = self.lock()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let Some(record) = select_latest_approval(&tx, scope, session_id, tool_call_id)? else {
            return Ok(ApprovalDecisionOutcome::NotFound);
        };
        if record.status == APPROVAL_STATUS_EXPIRED {
            return Ok(ApprovalDecisionOutcome::Expired);
        }
        if record.status != APPROVAL_STATUS_WAITING {
            return Ok(ApprovalDecisionOutcome::NotFound);
        }
        if record.expires_at <= now {
            expire_waiting_record(&tx, &record.id, now)?;
            let expired = select_approval_by_id(&tx, &record.id)?.unwrap_or(record);
            tx.commit()?;
            return Ok(ApprovalDecisionOutcome::Expired);
        }
        let (new_status, finished_at) = if decision == APPROVAL_DECISION_REJECT {
            (APPROVAL_STATUS_COMPLETED, Some(now))
        } else {
            (APPROVAL_STATUS_RUNNING, None)
        };
        let reason = reason.map(truncate_decision_reason);
        tx.execute(
            "UPDATE turn_approvals
             SET status = ?2, edited_arguments = ?3, decision = ?4, decision_reason = ?5,
                 decided_at = ?6, updated_at = ?7, finished_at = ?8
             WHERE id = ?1 AND status = 'waiting_approval'",
            params![
                record.id,
                new_status,
                edited_arguments,
                decision,
                reason,
                now,
                now,
                finished_at,
            ],
        )?;
        let updated = select_approval_by_id(&tx, &record.id)?
            .ok_or_else(|| StoreError::not_found("turn approval", &record.id))?;
        tx.commit()?;
        Ok(ApprovalDecisionOutcome::Decided(updated))
    }

    /// 把当前作用域、会话、`tool_call_id` 下仍处于 `waiting_approval` / `running` 的记录置为
    /// `expired`（交付失败、登记失败等场景）；返回是否有记录被修改。
    ///
    /// 只影响该 `tool_call_id`，不会触碰其它调用；已经是终态的记录保持不变。
    pub fn abandon_turn_approval_for(
        &self,
        scope: &SessionScope,
        session_id: &str,
        tool_call_id: &str,
        reason: &str,
    ) -> StoreResult<bool> {
        validate_scope(scope)?;
        validate_text("session_id", session_id, APPROVAL_ID_MAX_CHARS)?;
        validate_text("tool_call_id", tool_call_id, APPROVAL_ID_MAX_CHARS)?;
        let now = now_ms();
        let reason = truncate_recovery_reason(reason);
        let conn = self.lock()?;
        let changed = conn.execute(
            "UPDATE turn_approvals
             SET status = 'expired', updated_at = ?5,
                 finished_at = COALESCE(finished_at, ?5),
                 recovery_reason = COALESCE(recovery_reason, ?6)
             WHERE tenant_id = ?1 AND user_id = ?2 AND session_id = ?3 AND tool_call_id = ?4
               AND status IN ('waiting_approval', 'running')",
            params![
                scope.tenant_id(),
                scope.owner_id(),
                session_id,
                tool_call_id,
                now,
                reason,
            ],
        )?;
        Ok(changed > 0)
    }

    /// 根据工具结果收敛一条 `running` 记录：`failed` 为真转 `failed`，否则转 `completed`。
    ///
    /// 只匹配同一作用域、会话、回合与 `tool_call_id` 的 `running` 记录；等待中、已拒绝或
    /// 已终态的记录不会被触碰。返回修改的行数（0 表示没有需要收敛的记录）。
    pub fn finish_turn_approval_tool_for(
        &self,
        scope: &SessionScope,
        session_id: &str,
        turn_id: &str,
        tool_call_id: &str,
        failed: bool,
    ) -> StoreResult<usize> {
        validate_scope(scope)?;
        validate_text("session_id", session_id, APPROVAL_ID_MAX_CHARS)?;
        validate_text("turn_id", turn_id, APPROVAL_ID_MAX_CHARS)?;
        validate_text("tool_call_id", tool_call_id, APPROVAL_ID_MAX_CHARS)?;
        let now = now_ms();
        let status = if failed {
            APPROVAL_STATUS_FAILED
        } else {
            APPROVAL_STATUS_COMPLETED
        };
        let conn = self.lock()?;
        let changed = conn.execute(
            "UPDATE turn_approvals
             SET status = ?5, updated_at = ?6, finished_at = COALESCE(finished_at, ?6)
             WHERE tenant_id = ?1 AND user_id = ?2 AND session_id = ?3 AND turn_id = ?4
               AND tool_call_id = ?7 AND status = 'running'",
            params![
                scope.tenant_id(),
                scope.owner_id(),
                session_id,
                turn_id,
                status,
                now,
                tool_call_id,
            ],
        )?;
        Ok(changed)
    }

    /// 回合进入终态后收敛该回合全部遗留审批记录（只处理 `waiting_approval` / `running`）。
    ///
    /// 映射：Completed → 等待中转 `expired`、执行中转 `completed`；Failed → 等待中转
    /// `expired`、执行中转 `failed`；Cancelled → 两者都转 `cancelled`；TimedOut → 等待中转
    /// `expired`（`recovery_reason = 'approval wait expired'`）、执行中转 `cancelled`。
    /// 已处于终态的记录保持不变；`finished_at` 为空时写入当前时间。返回修改的行数。
    pub fn finish_turn_approvals_for(
        &self,
        scope: &SessionScope,
        session_id: &str,
        turn_id: &str,
        outcome: ApprovalTurnOutcome,
    ) -> StoreResult<usize> {
        validate_scope(scope)?;
        validate_text("session_id", session_id, APPROVAL_ID_MAX_CHARS)?;
        validate_text("turn_id", turn_id, APPROVAL_ID_MAX_CHARS)?;
        let now = now_ms();
        let (waiting_status, waiting_reason, running_status) = match outcome {
            ApprovalTurnOutcome::Completed => (
                APPROVAL_STATUS_EXPIRED,
                Some("turn completed before approval decision"),
                APPROVAL_STATUS_COMPLETED,
            ),
            ApprovalTurnOutcome::Failed => (
                APPROVAL_STATUS_EXPIRED,
                Some("turn failed before approval decision"),
                APPROVAL_STATUS_FAILED,
            ),
            ApprovalTurnOutcome::Cancelled => {
                (APPROVAL_STATUS_CANCELLED, None, APPROVAL_STATUS_CANCELLED)
            }
            ApprovalTurnOutcome::TimedOut => (
                APPROVAL_STATUS_EXPIRED,
                Some(APPROVAL_EXPIRED_WAIT_REASON),
                APPROVAL_STATUS_CANCELLED,
            ),
        };
        let mut conn = self.lock()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut changed = 0usize;
        match waiting_reason {
            Some(reason) => {
                changed += tx.execute(
                    "UPDATE turn_approvals
                     SET status = ?5, updated_at = ?6,
                         finished_at = COALESCE(finished_at, ?6),
                         recovery_reason = COALESCE(recovery_reason, ?7)
                     WHERE tenant_id = ?1 AND user_id = ?2 AND session_id = ?3
                       AND turn_id = ?4 AND status = 'waiting_approval'",
                    params![
                        scope.tenant_id(),
                        scope.owner_id(),
                        session_id,
                        turn_id,
                        waiting_status,
                        now,
                        reason,
                    ],
                )?;
            }
            None => {
                changed += tx.execute(
                    "UPDATE turn_approvals
                     SET status = ?5, updated_at = ?6, finished_at = COALESCE(finished_at, ?6)
                     WHERE tenant_id = ?1 AND user_id = ?2 AND session_id = ?3
                       AND turn_id = ?4 AND status = 'waiting_approval'",
                    params![
                        scope.tenant_id(),
                        scope.owner_id(),
                        session_id,
                        turn_id,
                        waiting_status,
                        now,
                    ],
                )?;
            }
        }
        changed += tx.execute(
            "UPDATE turn_approvals
             SET status = ?5, updated_at = ?6, finished_at = COALESCE(finished_at, ?6)
             WHERE tenant_id = ?1 AND user_id = ?2 AND session_id = ?3
               AND turn_id = ?4 AND status = 'running'",
            params![
                scope.tenant_id(),
                scope.owner_id(),
                session_id,
                turn_id,
                running_status,
                now,
            ],
        )?;
        tx.commit()?;
        Ok(changed)
    }

    /// 启动恢复：把所有遗留的 `waiting_approval` / `running` 审批记录置为 `expired`。
    ///
    /// 全局维护 API（不是作用域 API）：只更新 `turn_approvals`，不重放、不恢复任何工具调用，
    /// 写入 `finished_at`（若为空）与 `recovery_reason = reason`；已是终态的记录不变。
    /// 重复调用幂等，第二次及以后返回 `0`。[`SqliteStore::recover_running_turns`] 在同一个
    /// 事务内调用它，因此网关启动时的回合恢复自动包含审批恢复。
    pub fn recover_interrupted_approvals(&self, reason: &str) -> StoreResult<usize> {
        let now = now_ms();
        let mut conn = self.lock()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let changed = recover_interrupted_approvals_in(&tx, now, reason)?;
        tx.commit()?;
        Ok(changed)
    }
}

/// 在一个已有事务内把遗留的等待/执行中审批记录置为 `expired`。
///
/// 由 [`SqliteStore::recover_interrupted_approvals`] 与网关启动调用的
/// [`SqliteStore::recover_running_turns`] 共用；返回修改的行数。
pub(crate) fn recover_interrupted_approvals_in(
    tx: &Transaction<'_>,
    now: i64,
    reason: &str,
) -> StoreResult<usize> {
    let reason = truncate_recovery_reason(reason);
    let changed = tx.execute(
        "UPDATE turn_approvals
         SET status = 'expired', updated_at = ?1,
             finished_at = COALESCE(finished_at, ?1),
             recovery_reason = COALESCE(recovery_reason, ?2)
         WHERE status IN ('waiting_approval', 'running')",
        params![now, reason],
    )?;
    Ok(changed)
}

fn approval_from_row(row: &Row<'_>) -> rusqlite::Result<TurnApprovalRecord> {
    Ok(TurnApprovalRecord {
        id: row.get(0)?,
        turn_id: row.get(1)?,
        session_id: row.get(2)?,
        tenant_id: row.get(3)?,
        user_id: row.get(4)?,
        status: row.get(5)?,
        tool_call_id: row.get(6)?,
        tool_name: row.get(7)?,
        arguments: row.get(8)?,
        edited_arguments: row.get(9)?,
        decision: row.get(10)?,
        decision_reason: row.get(11)?,
        recovery_policy: row.get(12)?,
        recovery_reason: row.get(13)?,
        created_at: row.get(14)?,
        updated_at: row.get(15)?,
        expires_at: row.get(16)?,
        decided_at: row.get(17)?,
        finished_at: row.get(18)?,
    })
}

fn select_approval_by_id(
    conn: &rusqlite::Connection,
    id: &str,
) -> StoreResult<Option<TurnApprovalRecord>> {
    Ok(conn
        .query_row(SELECT_APPROVAL_BY_ID_SQL, params![id], approval_from_row)
        .optional()?)
}

fn select_latest_approval(
    conn: &rusqlite::Connection,
    scope: &SessionScope,
    session_id: &str,
    tool_call_id: &str,
) -> StoreResult<Option<TurnApprovalRecord>> {
    Ok(conn
        .query_row(
            SELECT_APPROVAL_BY_CALL_SQL,
            params![
                scope.tenant_id(),
                scope.owner_id(),
                session_id,
                tool_call_id
            ],
            approval_from_row,
        )
        .optional()?)
}

/// 把会话中已到期的等待记录置为 `expired`；返回修改行数。
fn expire_due_approvals(
    conn: &rusqlite::Connection,
    scope: &SessionScope,
    session_id: &str,
    now: i64,
) -> StoreResult<usize> {
    let changed = conn.execute(
        "UPDATE turn_approvals
         SET status = 'expired', updated_at = ?5,
             finished_at = COALESCE(finished_at, ?5),
             recovery_reason = COALESCE(recovery_reason, ?6)
         WHERE tenant_id = ?1 AND user_id = ?2 AND session_id = ?3
           AND status = 'waiting_approval' AND expires_at <= ?4",
        params![
            scope.tenant_id(),
            scope.owner_id(),
            session_id,
            now,
            now,
            APPROVAL_EXPIRED_WAIT_REASON,
        ],
    )?;
    Ok(changed)
}

fn expire_waiting_record(conn: &rusqlite::Connection, id: &str, now: i64) -> StoreResult<usize> {
    let changed = conn.execute(
        "UPDATE turn_approvals
         SET status = 'expired', updated_at = ?2,
             finished_at = COALESCE(finished_at, ?2),
             recovery_reason = COALESCE(recovery_reason, ?3)
         WHERE id = ?1 AND status = 'waiting_approval'",
        params![id, now, APPROVAL_EXPIRED_WAIT_REASON],
    )?;
    Ok(changed)
}

fn validate_scope(scope: &SessionScope) -> StoreResult<()> {
    if scope.owner_id().trim().is_empty() {
        return Err(StoreError::InvalidInput(
            "session owner_id must not be blank".to_owned(),
        ));
    }
    if scope.tenant_id() <= 0 {
        return Err(StoreError::InvalidInput(
            "session tenant_id must be positive".to_owned(),
        ));
    }
    Ok(())
}

fn validate_text(label: &str, value: &str, max_chars: usize) -> StoreResult<()> {
    if value.trim().is_empty() {
        return Err(StoreError::InvalidInput(format!(
            "{label} must not be blank"
        )));
    }
    if value.chars().count() > max_chars {
        return Err(StoreError::InvalidInput(format!("{label} is too long")));
    }
    Ok(())
}

fn validate_arguments(arguments: &str) -> StoreResult<()> {
    if arguments.trim().is_empty() {
        return Err(StoreError::InvalidInput(
            "approval arguments must not be blank".to_owned(),
        ));
    }
    if arguments.len() > APPROVAL_ARGUMENTS_MAX_BYTES {
        return Err(StoreError::InvalidInput(
            "approval arguments are too large".to_owned(),
        ));
    }
    if arguments.contains('\0') {
        return Err(StoreError::InvalidInput(
            "approval arguments must not contain NUL".to_owned(),
        ));
    }
    Ok(())
}

/// 去掉 NUL 并按字符截断，保证满足 schema 的 CHECK。
fn truncate_chars(text: &str, max_chars: usize) -> String {
    text.chars()
        .filter(|ch| *ch != '\0')
        .take(max_chars)
        .collect()
}

fn truncate_decision_reason(text: &str) -> String {
    truncate_chars(text, APPROVAL_REASON_MAX_CHARS)
}

fn truncate_recovery_reason(text: &str) -> String {
    let cleaned = truncate_chars(text, APPROVAL_RECOVERY_REASON_MAX_CHARS);
    if cleaned.trim().is_empty() {
        "approval expired".to_owned()
    } else {
        cleaned
    }
}
