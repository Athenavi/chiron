-- Chiron 本地存储 schema，版本 21：工具审批的持久记录与重启/超时安全收敛。
-- 只新建 turn_approvals 表、索引与触发器，不修改 v1–v20 的任何表或数据；
-- 所有对象使用 IF NOT EXISTS，脚本可重复执行。
--
-- 语义与安全边界：
--   * 审批记录按 (tenant_id, user_id, session_id) 归属；触发器要求会话与回合同属该作用域，
--     归属列与原始调用内容（工具名、原始参数、expires_at、恢复策略）写入后不可变；
--   * status 取值：waiting_approval（等待决定）、running（approve/edit 已交付、工具可能
--     正在执行）、completed、failed、cancelled、expired；reject 不执行工具，直接落 completed；
--   * waiting_approval / running 的记录在进程重启时一律置 expired（recovery_reason 记录
--     原因），绝不自动重放或恢复旧工具调用；recovery_policy 固定为 expire；
--   * 原始 arguments 保留模型给出的参数，edit 的参数只写入 edited_arguments；
--   * 状态机只允许 waiting_approval → running/completed/failed/cancelled/expired、
--     running → completed/failed/cancelled/expired；终态记录不可再改写。
CREATE TABLE IF NOT EXISTS turn_approvals
(
    id
    TEXT
    NOT
    NULL
    PRIMARY
    KEY
    CHECK (
    length (
    trim
(
    id
)) > 0 AND length
(
    id
) <= 128),
    turn_id TEXT NOT NULL
    CHECK
(
    length (
    trim
(
    turn_id
)) > 0 AND length
(
    turn_id
) <= 128),
    session_id TEXT NOT NULL
    CHECK
(
    length (
    trim
(
    session_id
)) > 0 AND length
(
    session_id
) <= 128),
    tenant_id INTEGER NOT NULL
    CHECK
(
    typeof
(
    tenant_id
) = 'integer' AND tenant_id > 0),
    user_id TEXT NOT NULL
    CHECK
(
    length (
    trim
(
    user_id
)) > 0 AND length
(
    user_id
) <= 128),
    status TEXT NOT NULL
    CHECK
(
    status
    IN
(
    'waiting_approval',
    'running',
    'completed',
    'failed',
    'cancelled',
    'expired'
)),
    tool_call_id TEXT NOT NULL
    CHECK
(
    length (
    trim
(
    tool_call_id
)) > 0 AND length
(
    tool_call_id
) <= 128),
    tool_name TEXT NOT NULL
    CHECK
(
    length (
    trim
(
    tool_name
)) > 0 AND length
(
    tool_name
) <= 128),
    arguments TEXT NOT NULL
    CHECK
(
    length (
    trim
(
    arguments
)) > 0
    AND length
(
    CAST
(
    arguments AS
    BLOB
)) <= 262144
    AND instr
(
    arguments,
    char
(
    0
)) = 0),
    edited_arguments TEXT
    CHECK
(
    edited_arguments
    IS
    NULL
    OR (
    length (
    trim
(
    edited_arguments
)) > 0
    AND length
(
    CAST
(
    edited_arguments AS
    BLOB
)) <= 262144
    AND instr
(
    edited_arguments,
    char
(
    0
)) = 0)),
    decision TEXT
    CHECK
(
    decision
    IS
    NULL
    OR
    decision
    IN
(
    'approve',
    'reject',
    'edit'
)),
    decision_reason TEXT
    CHECK
(
    decision_reason
    IS
    NULL
    OR (
    length
(
    decision_reason
) <= 4096 AND instr
(
    decision_reason,
    char
(
    0
)) = 0)),
    recovery_policy TEXT NOT NULL DEFAULT 'expire'
    CHECK
(
    recovery_policy =
    'expire'
),
    recovery_reason TEXT
    CHECK
(
    recovery_reason
    IS
    NULL
    OR (
    length
(
    recovery_reason
) <= 1024 AND instr
(
    recovery_reason,
    char
(
    0
)) = 0)),
    created_at INTEGER NOT NULL
    CHECK
(
    typeof
(
    created_at
) = 'integer' AND created_at >= 0),
    updated_at INTEGER NOT NULL
    CHECK
(
    typeof
(
    updated_at
) = 'integer' AND updated_at >= created_at),
    expires_at INTEGER NOT NULL
    CHECK
(
    typeof
(
    expires_at
) = 'integer' AND expires_at >= created_at),
    decided_at INTEGER
    CHECK
(
    decided_at
    IS
    NULL
    OR (
    typeof
(
    decided_at
) = 'integer' AND decided_at >= created_at)),
    finished_at INTEGER
    CHECK
(
    finished_at
    IS
    NULL
    OR (
    typeof
(
    finished_at
) = 'integer' AND finished_at >= created_at)),
    FOREIGN KEY
(
    turn_id
) REFERENCES turns
(
    id
) ON DELETE CASCADE,
    FOREIGN KEY
(
    session_id
) REFERENCES sessions
(
    id
)
  ON DELETE CASCADE,
    UNIQUE
(
    turn_id,
    tool_call_id
)
    );

-- 按会话列出待审批 / 执行中 / 已过期记录。
CREATE INDEX IF NOT EXISTS idx_turn_approvals_owner_session
    ON turn_approvals (tenant_id, user_id, session_id, created_at DESC, id DESC);

-- 按 tool_call_id 定位当前作用域下的审批记录。
CREATE INDEX IF NOT EXISTS idx_turn_approvals_owner_session_call
    ON turn_approvals (tenant_id, user_id, session_id, tool_call_id, created_at DESC, id DESC);

-- 回合终态时批量收敛该回合的全部审批记录。
CREATE INDEX IF NOT EXISTS idx_turn_approvals_turn
    ON turn_approvals (turn_id, created_at, id);

-- 启动恢复与惰性过期按状态扫描。
CREATE INDEX IF NOT EXISTS idx_turn_approvals_status
    ON turn_approvals (status, expires_at);

-- 审批只能属于同一租户中该用户的会话，且回合必须属于该会话。
CREATE TRIGGER IF NOT EXISTS turn_approvals_require_owned_scope_insert
BEFORE INSERT ON turn_approvals
WHEN NOT EXISTS (
    SELECT 1 FROM sessions s
    JOIN turns t ON t.session_id = s.id
    WHERE s.id = NEW.session_id
      AND s.owner_id = NEW.user_id
      AND s.tenant_id = NEW.tenant_id
      AND t.id = NEW.turn_id
)
BEGIN
SELECT RAISE(ABORT, 'turn approval requires a session and turn owned by the same user and tenant');
END;

-- 新记录只能以 waiting_approval 初始态写入，且不能预置决定或编辑后的参数。
CREATE TRIGGER IF NOT EXISTS turn_approvals_initial_state_insert
BEFORE INSERT ON turn_approvals
WHEN NEW.status <> 'waiting_approval'
    OR NEW.decision IS NOT NULL
    OR NEW.edited_arguments IS NOT NULL
    OR NEW.decided_at IS NOT NULL
    OR NEW.finished_at IS NOT NULL
BEGIN
SELECT RAISE(ABORT, 'turn approval must start in waiting_approval without a decision');
END;

-- 归属、原始调用内容与恢复策略写入后不可变更。
CREATE TRIGGER IF NOT EXISTS turn_approvals_immutable_scope
BEFORE
UPDATE OF tenant_id, user_id, session_id, turn_id, tool_call_id, tool_name, arguments,
    recovery_policy, created_at, expires_at
ON turn_approvals
    WHEN NEW.tenant_id IS NOT OLD.tenant_id
    OR NEW.user_id IS NOT OLD.user_id
    OR NEW.session_id IS NOT OLD.session_id
    OR NEW.turn_id IS NOT OLD.turn_id
    OR NEW.tool_call_id IS NOT OLD.tool_call_id
    OR NEW.tool_name IS NOT OLD.tool_name
    OR NEW.arguments IS NOT OLD.arguments
    OR NEW.recovery_policy IS NOT OLD.recovery_policy
    OR NEW.created_at IS NOT OLD.created_at
    OR NEW.expires_at IS NOT OLD.expires_at
BEGIN
SELECT RAISE(ABORT, 'turn approval scope and original call are immutable');
END;

-- 状态机：waiting_approval 只能前进到 running / completed / failed / cancelled / expired；
-- running 只能前进到 completed / failed / cancelled / expired；其余迁移一律拒绝。
CREATE TRIGGER IF NOT EXISTS turn_approvals_status_transition
BEFORE
UPDATE OF status
ON turn_approvals
    WHEN NEW.status <> OLD.status
    AND NOT (
    (OLD.status = 'waiting_approval'
    AND NEW.status IN ('running', 'completed', 'failed', 'cancelled', 'expired'))
    OR (OLD.status = 'running'
    AND NEW.status IN ('completed', 'failed', 'cancelled', 'expired'))
    )
BEGIN
SELECT RAISE(ABORT, 'invalid turn approval status transition');
END;

-- 已进入终态的审批记录不可再改写（包括决定、参数与恢复原因）。
CREATE TRIGGER IF NOT EXISTS turn_approvals_terminal_immutable
BEFORE
UPDATE ON turn_approvals
    WHEN OLD.status IN ('completed', 'failed', 'cancelled', 'expired')
BEGIN
SELECT RAISE(ABORT, 'terminal turn approval records are immutable');
END;

-- decision=edit 必须同时写入 edited_arguments；其它决定不得携带 edited_arguments。
CREATE TRIGGER IF NOT EXISTS turn_approvals_decision_arguments_update
BEFORE
UPDATE OF decision, edited_arguments
ON turn_approvals
    WHEN (NEW.decision = 'edit' AND NEW.edited_arguments IS NULL)
    OR (NEW.decision IS NOT 'edit' AND NEW.edited_arguments IS NOT NULL)
BEGIN
SELECT RAISE(ABORT, 'turn approval edit decision requires edited arguments and only edit may carry them');
END;
