//! 事件契约相关的**全部**硬编码常量。
//!
//! 约定：业务模块（[`crate::event`] / [`crate::terminal`] / [`crate::approval`] /
//! [`crate::error_payload`]）内不得出现字面量阈值、枚举字符串或错误提示文案，
//! 一律引用本模块，便于与 `contracts/sse-families.json`、`contracts/versioned.json` 对齐审计。

// ---------------------------------------------------------------------------
// 体积上限
// ---------------------------------------------------------------------------

/// 单条 `run_event` / `terminal` 事件的 JSON 最大字节数。
///
/// 契约未规定具体数值（只规定 `error.message` 上限），这里取 1 MiB 作为引擎侧
/// 的防御性上限：超过即判违约，避免无界事件撑爆缓冲。
pub const MAX_EVENT_BYTES: usize = 1024 * 1024;

/// `error.message` 的最大字节数（契约 `error.fields.message.max_bytes = 4096`）。
pub const MAX_ERROR_MESSAGE_BYTES: usize = 4096;

/// `tool_approval.reason` 落库截断字节数（契约注记：落库截断到 2000 字节，不做长度判罚）。
pub const APPROVAL_REASON_STORAGE_BYTES: usize = 2000;

// ---------------------------------------------------------------------------
// 缓冲 / 重连默认参数（本 crate 不实现网络客户端，这里只集中默认值供后续复用）
// ---------------------------------------------------------------------------

/// 终端事件 / run_event 缓冲容量。
pub const EVENT_BUFFER_CAPACITY: usize = 256;

/// SSE 单次读取块大小（字节）。
pub const STREAM_READ_CHUNK_BYTES: usize = 8 * 1024;

/// 重连首次退避（毫秒）。
pub const STREAM_RECONNECT_INITIAL_BACKOFF_MS: u64 = 500;

/// 重连退避上限（毫秒）。
pub const STREAM_RECONNECT_MAX_BACKOFF_MS: u64 = 30_000;

/// 重连退避倍数。
pub const STREAM_RECONNECT_BACKOFF_MULTIPLIER: u64 = 2;

/// 单条流的最大重连次数。
pub const STREAM_MAX_RECONNECT_ATTEMPTS: u32 = 5;

/// 心跳间隔（毫秒）。
pub const STREAM_HEARTBEAT_INTERVAL_MS: u64 = 15_000;

// ---------------------------------------------------------------------------
// run_event.type 枚举字符串
// ---------------------------------------------------------------------------

/// `run_event.type = "text"`
pub const EVENT_TYPE_TEXT: &str = "text";
/// `run_event.type = "thinking"`
pub const EVENT_TYPE_THINKING: &str = "thinking";
/// `run_event.type = "tool_call"`
pub const EVENT_TYPE_TOOL_CALL: &str = "tool_call";
/// `run_event.type = "tool_result"`
pub const EVENT_TYPE_TOOL_RESULT: &str = "tool_result";
/// `run_event.type = "approval"`
pub const EVENT_TYPE_APPROVAL: &str = "approval";
/// `run_event.type = "todo_updated"`
pub const EVENT_TYPE_TODO_UPDATED: &str = "todo_updated";
/// `run_event.type = "usage"`
pub const EVENT_TYPE_USAGE: &str = "usage";
/// `run_event.type = "trace_span"`
pub const EVENT_TYPE_TRACE_SPAN: &str = "trace_span";
/// `run_event.type = "knowledge_retrieval"`
pub const EVENT_TYPE_KNOWLEDGE_RETRIEVAL: &str = "knowledge_retrieval";
/// `run_event.type = "guardrail_blocked"`
pub const EVENT_TYPE_GUARDRAIL_BLOCKED: &str = "guardrail_blocked";
/// `run_event.type = "compaction"`
pub const EVENT_TYPE_COMPACTION: &str = "compaction";
/// `run_event.type = "output_text"`
pub const EVENT_TYPE_OUTPUT_TEXT: &str = "output_text";
/// `run_event.type = "cancelled"`
pub const EVENT_TYPE_CANCELLED: &str = "cancelled";
/// `run_event.type = "done"`
pub const EVENT_TYPE_DONE: &str = "done";
/// `run_event.type = "error"`
pub const EVENT_TYPE_ERROR: &str = "error";

/// 契约 `run_event.fields.type.enum` 的全部取值（顺序与契约文件一致）。
pub const EVENT_TYPES: [&str; 15] = [
    EVENT_TYPE_TEXT,
    EVENT_TYPE_THINKING,
    EVENT_TYPE_TOOL_CALL,
    EVENT_TYPE_TOOL_RESULT,
    EVENT_TYPE_APPROVAL,
    EVENT_TYPE_TODO_UPDATED,
    EVENT_TYPE_USAGE,
    EVENT_TYPE_TRACE_SPAN,
    EVENT_TYPE_KNOWLEDGE_RETRIEVAL,
    EVENT_TYPE_GUARDRAIL_BLOCKED,
    EVENT_TYPE_COMPACTION,
    EVENT_TYPE_OUTPUT_TEXT,
    EVENT_TYPE_CANCELLED,
    EVENT_TYPE_DONE,
    EVENT_TYPE_ERROR,
];

// ---------------------------------------------------------------------------
// terminal.type 枚举字符串
// ---------------------------------------------------------------------------

/// `terminal.type = "done"`
pub const TERMINAL_TYPE_DONE: &str = "done";
/// `terminal.type = "error"`
pub const TERMINAL_TYPE_ERROR: &str = "error";
/// `terminal.type = "cancelled"`
pub const TERMINAL_TYPE_CANCELLED: &str = "cancelled";

/// 契约 `terminal.fields.type.enum` 的全部取值。
pub const TERMINAL_TYPES: [&str; 3] = [
    TERMINAL_TYPE_DONE,
    TERMINAL_TYPE_ERROR,
    TERMINAL_TYPE_CANCELLED,
];

// ---------------------------------------------------------------------------
// tool_approval.decision 枚举字符串
// ---------------------------------------------------------------------------

/// `tool_approval.decision = "approve"`
pub const DECISION_APPROVE: &str = "approve";
/// `tool_approval.decision = "reject"`
pub const DECISION_REJECT: &str = "reject";
/// `tool_approval.decision = "edit"`
pub const DECISION_EDIT: &str = "edit";

/// 契约 `tool_approval.fields.decision.enum` 的全部取值。
pub const APPROVAL_DECISIONS: [&str; 3] = [DECISION_APPROVE, DECISION_REJECT, DECISION_EDIT];

// ---------------------------------------------------------------------------
// 字段名
// ---------------------------------------------------------------------------

/// `type`
pub const FIELD_TYPE: &str = "type";
/// `id`
pub const FIELD_ID: &str = "id";
/// `seq`
pub const FIELD_SEQ: &str = "seq";
/// `data`
pub const FIELD_DATA: &str = "data";
/// `message`
pub const FIELD_MESSAGE: &str = "message";
/// `code`
pub const FIELD_CODE: &str = "code";
/// `params`
pub const FIELD_PARAMS: &str = "params";
/// `retryable`
pub const FIELD_RETRYABLE: &str = "retryable";
/// `trace_id`
pub const FIELD_TRACE_ID: &str = "trace_id";
/// `finish_reason`
pub const FIELD_FINISH_REASON: &str = "finish_reason";
/// `usage`
pub const FIELD_USAGE: &str = "usage";
/// `error`
pub const FIELD_ERROR: &str = "error";
/// `session_id`
pub const FIELD_SESSION_ID: &str = "session_id";
/// `tool_call_id`
pub const FIELD_TOOL_CALL_ID: &str = "tool_call_id";
/// `decision`
pub const FIELD_DECISION: &str = "decision";
/// `approved`
pub const FIELD_APPROVED: &str = "approved";
/// `arguments`
pub const FIELD_ARGUMENTS: &str = "arguments";
/// `reason`
pub const FIELD_REASON: &str = "reason";

// ---------------------------------------------------------------------------
// 错误提示文案
// ---------------------------------------------------------------------------

/// JSON 无法解析或字段类型不对。
pub const ERR_MALFORMED_JSON: &str = "malformed JSON payload";
/// 事件 JSON 超过体积上限。
pub const ERR_EVENT_TOO_LARGE: &str = "event payload too large";
/// 必填字段缺失。
pub const ERR_MISSING_FIELD: &str = "missing required field";
/// 必填字段为空串。
pub const ERR_EMPTY_FIELD: &str = "required field must not be empty";
/// 未知 run_event.type（契约：不允许静默忽略）。
pub const ERR_UNKNOWN_EVENT_TYPE: &str =
    "unknown run_event type (contract violation, never silently ignored)";
/// 未知 terminal.type（契约：一律按违约处理）。
pub const ERR_UNKNOWN_TERMINAL_TYPE: &str = "unknown terminal type (contract violation)";
/// 未知 tool_approval.decision（契约：不存在“大概是同意”）。
pub const ERR_UNKNOWN_APPROVAL_DECISION: &str =
    "unknown tool_approval decision (contract violation)";
/// `error.message` 超过 4096 字节。
pub const ERR_ERROR_MESSAGE_TOO_LONG: &str = "error message exceeds contract max_bytes";
/// `terminal.type=error` 必须带 `error` 对象。
pub const ERR_TERMINAL_ERROR_REQUIRED: &str = "terminal type=error must carry an error payload";
/// `terminal.type=done` 不得带 `error`。
pub const ERR_TERMINAL_DONE_WITH_ERROR: &str = "terminal type=done must not carry an error payload";
/// 一条流里出现第二个 terminal 事件。
pub const ERR_DUPLICATE_TERMINAL: &str =
    "stream must contain exactly one terminal event, got a second one";
/// `decision` 与 `approved` 都缺失。
pub const ERR_APPROVAL_DECISION_REQUIRED: &str =
    "tool_approval requires at least one of decision or approved";
/// `decision=edit` 必须带 `arguments`。
pub const ERR_APPROVAL_EDIT_REQUIRES_ARGUMENTS: &str =
    "tool_approval decision=edit requires arguments";
/// `arguments` 不是 JSON 对象。
pub const ERR_APPROVAL_ARGUMENTS_NOT_OBJECT: &str = "tool_approval arguments must be a JSON object";
/// 字段类型不符合契约（例如 approved 传了字符串）。
pub const ERR_INVALID_FIELD_TYPE: &str = "field has wrong type for contract";
