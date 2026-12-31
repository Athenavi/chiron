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
// 缓冲 / 重连默认参数（`crate::client` 的 `SseClientConfig` 默认值来源）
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
// SSE / HTTP 客户端默认参数（`crate::sse` 与 `crate::client`）
// ---------------------------------------------------------------------------

/// SSE 单条事件（多行 `data` 拼接后）默认最大字节数。
///
/// 与 [`MAX_EVENT_BYTES`] 对齐：能被引擎接受的 JSON 事件不会被解析层先拒掉。
pub const SSE_MAX_EVENT_BYTES: usize = MAX_EVENT_BYTES;

/// SSE 单个字段（单行）默认最大字节数。
///
/// 旧 Go 客户端（`internal/cli/run.go`）用 `bufio.Scanner.Buffer(64 KiB, 8 MiB)` 把单行
/// 上界钉在 8 MiB；引擎侧事件上限本身就是 1 MiB，故这里同样取 [`MAX_EVENT_BYTES`]。
pub const SSE_MAX_FIELD_BYTES: usize = MAX_EVENT_BYTES;

/// 订阅 SSE 时 `Accept` 头的取值。
pub const SSE_MEDIA_TYPE: &str = "text/event-stream";

/// 订阅 SSE 时 `Cache-Control` 头的取值。
pub const SSE_CACHE_CONTROL: &str = "no-cache";

/// 断线重连时携带的请求头名（网关 `internal/api/events.go` 按它补发缺口）。
pub const SSE_HEADER_LAST_EVENT_ID: &str = "Last-Event-ID";

/// SSE 连接建立（TCP + TLS + 响应头）超时（毫秒）。
pub const SSE_CONNECT_TIMEOUT_MS: u64 = 10_000;

/// 重连退避抖动比例：0 表示不抖动，0.2 表示在退避基数上再加 0~20%。
pub const SSE_RECONNECT_JITTER_RATIO: f64 = 0.2;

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
/// SSE 单条事件超过体积上限。
pub const ERR_SSE_EVENT_TOO_LARGE: &str = "SSE event exceeds configured size limit";
/// SSE 单个字段（单行）超过体积上限。
pub const ERR_SSE_FIELD_TOO_LARGE: &str = "SSE field exceeds configured size limit";
/// SSE 流里出现非法 UTF-8。
pub const ERR_SSE_INVALID_UTF8: &str = "SSE stream contains invalid UTF-8";
/// SSE 解析器上限非法（为 0）。
pub const ERR_SSE_INVALID_LIMIT: &str = "SSE parser size limits must be greater than zero";
/// SSE 客户端配置非法（URL、path、退避、上限、请求头等）。
pub const ERR_SSE_INVALID_CONFIG: &str = "invalid SSE client configuration";
/// SSE 端点返回非 2xx 状态。
pub const ERR_SSE_HTTP_STATUS: &str = "SSE endpoint returned an error status";
/// SSE 传输层失败（构建客户端、连接、读流）。
pub const ERR_SSE_TRANSPORT: &str = "SSE transport failure";
/// SSE `data` 无法解析为契约 `run_event`（strict 模式）。
pub const ERR_SSE_EVENT_PARSE: &str = "SSE data is not a valid run_event";
/// SSE 重连次数耗尽。
pub const ERR_SSE_RETRIES_EXHAUSTED: &str = "SSE reconnect attempts exhausted";
/// SSE 订阅已被取消。
pub const ERR_SSE_CANCELLED: &str = "SSE stream cancelled";
/// SSE 后台驱动任务异常结束（panic 或被 abort）。
pub const ERR_SSE_TASK_FAILED: &str = "SSE background task failed";

// ---------------------------------------------------------------------------
// 回合运行时常量（`crate::provider` / `crate::tool` / `crate::runtime`）
// ---------------------------------------------------------------------------

/// 单个回合最多调用模型的次数（对齐旧引擎 `AgentTask.max_turns` 的默认值 40）。
pub const DEFAULT_MAX_STEPS: usize = 40;

/// 旧引擎事件 `content` 字段（文本增量 / 工具结果 / 错误兜底文案）。
pub const FIELD_CONTENT: &str = "content";
/// 旧引擎事件 `name` 字段（工具名）。
pub const FIELD_NAME: &str = "name";
/// `tool_result.data.bytes`：工具结果正文的 UTF-8 字节数。
pub const FIELD_BYTES: &str = "bytes";
/// 用量字段：输入 token（与旧引擎扁平字段一致）。
pub const FIELD_INPUT_TOKENS: &str = "input_tokens";
/// 用量字段：输出 token（与旧引擎扁平字段一致）。
pub const FIELD_OUTPUT_TOKENS: &str = "output_tokens";

/// Provider 失败的稳定错误码。
pub const CODE_PROVIDER_ERROR: &str = "provider_error";
/// Provider 流在 `Finished` 之前结束的稳定错误码。
pub const CODE_PROVIDER_STREAM_INCOMPLETE: &str = "provider_stream_incomplete";
/// 单回合模型调用次数达到上限的稳定错误码。
pub const CODE_MAX_STEPS_EXCEEDED: &str = "max_steps_exceeded";

/// Provider 流在 `Finished` 之前结束。
pub const ERR_PROVIDER_STREAM_INCOMPLETE: &str = "provider stream ended without a finish event";
/// 单回合模型调用次数达到上限。
pub const ERR_MAX_STEPS_EXCEEDED: &str = "turn exceeded max steps";
/// 回合事件接收端已关闭。
pub const ERR_EVENT_SINK_CLOSED: &str = "turn event receiver was dropped";
/// Provider 错误文案为空时的兜底。
pub const ERR_PROVIDER_FAILED: &str = "provider failed";
/// `MockProvider` 脚本步数耗尽。
pub const ERR_MOCK_SCRIPT_EXHAUSTED: &str = "mock provider script exhausted";
/// 回合取消时为未执行工具调用补位的错误工具消息。
pub const ERR_TOOL_CALL_CANCELLED: &str = "tool call cancelled";

// ---------------------------------------------------------------------------
// 上下文预算与压缩（`crate::context` / `crate::runtime`）
// ---------------------------------------------------------------------------

/// 上下文估算 token 时每 token 对应的固定字节数（确定性估算，不是分词器）。
pub const CONTEXT_BYTES_PER_ESTIMATED_TOKEN: usize = 4;
/// 估算上下文消息字节数时，每条消息的固定角色/帧开销。
pub const CONTEXT_MESSAGE_FRAMING_BYTES: usize = 16;
/// 工具结果截断标记前缀（后接被省略的字节数）。
pub const CONTEXT_TRUNCATION_MARKER_START: &str = "\n[... context truncated: ";
/// 工具结果截断标记后缀。
pub const CONTEXT_TRUNCATION_MARKER_END: &str = " bytes omitted ...]";
/// 摘要占位消息前缀（运行时生成，不回显被删的用户/工具原文）。
pub const CONTEXT_SUMMARY_PLACEHOLDER_START: &str = "[runtime context notice: ";
/// 摘要占位消息中段（前接被省略的消息条数）。
pub const CONTEXT_SUMMARY_PLACEHOLDER_MIDDLE: &str = " earlier message(s) were omitted from ";
/// 摘要占位消息后缀（前接被省略的轮次数）。
pub const CONTEXT_SUMMARY_PLACEHOLDER_END: &str =
    " older round(s) to fit the context budget; this notice contains no user or tool content]";
/// 保护内容仍超出上下文预算且策略为安全失败时的稳定错误码。
pub const CODE_CONTEXT_BUDGET_EXCEEDED: &str = "context_budget_exceeded";
/// 保护内容仍超出上下文预算且策略为安全失败时的错误文案。
pub const ERR_CONTEXT_BUDGET_EXCEEDED: &str =
    "context exceeds the configured budget after compaction";
/// `compaction` 事件：应用策略前的消息条数。
pub const FIELD_MESSAGES_BEFORE: &str = "messages_before";
/// `compaction` 事件：应用策略后的消息条数。
pub const FIELD_MESSAGES_AFTER: &str = "messages_after";
/// `compaction` 事件：被删除的消息条数。
pub const FIELD_MESSAGES_DROPPED: &str = "messages_dropped";
/// `compaction` 事件：被截断的工具结果条数。
pub const FIELD_TOOL_RESULTS_TRUNCATED: &str = "tool_results_truncated";
/// `compaction` 事件：新增的摘要占位条数。
pub const FIELD_SUMMARIES_ADDED: &str = "summaries_added";
/// `compaction` 事件：应用策略前的确定性字节估算。
pub const FIELD_BYTES_BEFORE: &str = "bytes_before";
/// `compaction` 事件：应用策略后的确定性字节估算。
pub const FIELD_BYTES_AFTER: &str = "bytes_after";
/// `compaction` 事件：生效的字节总预算（仅在配置了总预算时出现）。
pub const FIELD_BUDGET_BYTES: &str = "budget_bytes";
/// `compaction` 事件：保护内容是否在压缩后仍超出预算。
pub const FIELD_OVER_BUDGET: &str = "over_budget";

// ---------------------------------------------------------------------------
// OpenAI-compatible Chat Completions Provider（`crate::openai`）
// ---------------------------------------------------------------------------

/// Chat Completions 端点路径。
pub const OPENAI_CHAT_COMPLETIONS_PATH: &str = "/chat/completions";
/// Provider 请求体的 `Content-Type`。
pub const OPENAI_JSON_MEDIA_TYPE: &str = "application/json";
/// SSE 流正常结束标记。
pub const OPENAI_SSE_DONE: &str = "[DONE]";
/// 工具调用没有给出参数时使用的空 JSON 对象文本。
pub const OPENAI_EMPTY_TOOL_ARGUMENTS: &str = "{}";
/// Provider 的 `User-Agent`。
pub const OPENAI_USER_AGENT: &str = concat!("chiron-engine/", env!("CARGO_PKG_VERSION"));

/// 建连（TCP + TLS）超时（毫秒）。
pub const OPENAI_CONNECT_TIMEOUT_MS: u64 = 10_000;
/// 等待响应头的超时（毫秒）；不限制流式正文的总时长。
pub const OPENAI_RESPONSE_TIMEOUT_MS: u64 = 60_000;
/// 流式正文相邻两个数据块之间的最大空闲时间（毫秒）。
pub const OPENAI_IDLE_TIMEOUT_MS: u64 = 120_000;
/// HTTP 连接池空闲连接存活时间（毫秒）。
pub const OPENAI_POOL_IDLE_TIMEOUT_MS: u64 = 90_000;
/// 每个 host 的最大空闲连接数。
pub const OPENAI_POOL_MAX_IDLE_PER_HOST: usize = 8;
/// 读取非 2xx 错误响应体的字节上限。
pub const OPENAI_ERROR_BODY_MAX_BYTES: usize = 64 * 1024;
/// 读取非 2xx 错误响应体的超时（毫秒）。
pub const OPENAI_ERROR_BODY_TIMEOUT_MS: u64 = 5_000;
/// 错误文案中上游细节的最大字节数。
pub const PROVIDER_ERROR_DETAIL_MAX_BYTES: usize = 512;
/// 密钥脱敏后的占位符。
pub const REDACTED_VALUE: &str = "[REDACTED]";
/// 上游流内错误对象中表示可重试的 `type` / `code` 片段（大小写不敏感）。
pub const OPENAI_RETRYABLE_ERROR_MARKERS: [&str; 5] = [
    "rate_limit",
    "server_error",
    "overloaded",
    "timeout",
    "unavailable",
];

/// Provider 配置非法。
pub const CODE_PROVIDER_INVALID_CONFIG: &str = "provider_invalid_config";
/// Provider 端点返回非 2xx 状态。
pub const CODE_PROVIDER_HTTP_STATUS: &str = "provider_http_status";
/// Provider 传输层失败（连接、发送、读取正文）。
pub const CODE_PROVIDER_TRANSPORT: &str = "provider_transport";
/// Provider 请求超时（响应头、流空闲）。
pub const CODE_PROVIDER_TIMEOUT: &str = "provider_timeout";
/// Provider 返回了非法或不完整的响应。
pub const CODE_PROVIDER_RESPONSE_INVALID: &str = "provider_response_invalid";
/// Provider 在流内报告了上游错误。
pub const CODE_PROVIDER_STREAM_ERROR: &str = "provider_stream_error";

// ---------------------------------------------------------------------------
// Provider 只读描述与连通性探测
// ---------------------------------------------------------------------------

/// Provider 家族：OpenAI-compatible Chat Completions。
pub const PROVIDER_TYPE_OPENAI_COMPATIBLE: &str = "openai_compatible";
/// 协议：OpenAI-compatible Chat Completions 流式接口。
pub const PROVIDER_PROTOCOL_OPENAI_CHAT_COMPLETIONS: &str = "openai_chat_completions";
/// Provider 家族：确定性测试脚本。
pub const PROVIDER_TYPE_MOCK: &str = "mock";
/// 协议：确定性测试脚本。
pub const PROVIDER_PROTOCOL_MOCK: &str = "mock";
/// Provider 家族未知（自定义实现未提供描述）。
pub const PROVIDER_TYPE_UNKNOWN: &str = "unknown";
/// 协议未知（自定义实现未提供描述）。
pub const PROVIDER_PROTOCOL_UNKNOWN: &str = "unknown";

/// 连通性探测发送的唯一用户消息（最小真实 Chat Completions 请求）。
pub const OPENAI_PROBE_PROMPT: &str = "Reply with the single word OK.";

/// 探测结果码：成功。
pub const PROBE_CODE_OK: &str = "ok";
/// 探测结果码：该 Provider 不支持安全探测（例如 MockProvider）。
pub const PROBE_CODE_UNSUPPORTED: &str = "probe_unsupported";
/// 探测结果码：上游拒绝了凭据（HTTP 401）。
pub const PROBE_CODE_UPSTREAM_UNAUTHORIZED: &str = "upstream_unauthorized";
/// 探测结果码：上游禁止访问（HTTP 403）。
pub const PROBE_CODE_UPSTREAM_FORBIDDEN: &str = "upstream_forbidden";
/// 探测结果码：上游端点或模型不存在（HTTP 404）。
pub const PROBE_CODE_UPSTREAM_NOT_FOUND: &str = "upstream_not_found";
/// 探测结果码：上游认为请求非法（HTTP 400/422，例如模型名或参数不被接受）。
pub const PROBE_CODE_UPSTREAM_BAD_REQUEST: &str = "upstream_bad_request";
/// 探测结果码：上游限流（HTTP 429）。
pub const PROBE_CODE_UPSTREAM_RATE_LIMITED: &str = "upstream_rate_limited";
/// 探测结果码：上游 5xx。
pub const PROBE_CODE_UPSTREAM_SERVER_ERROR: &str = "upstream_server_error";
/// 探测结果码：其他非 2xx 上游状态。
pub const PROBE_CODE_UPSTREAM_STATUS: &str = "upstream_status";
/// 探测结果码：等待上游超时。
pub const PROBE_CODE_TIMEOUT: &str = "timeout";
/// 探测结果码：网络传输失败。
pub const PROBE_CODE_TRANSPORT: &str = "transport";
/// 探测结果码：上游返回了无法解析或未完成的流。
pub const PROBE_CODE_INVALID_RESPONSE: &str = "invalid_response";
/// 探测结果码：Provider 配置无效。
pub const PROBE_CODE_INVALID_CONFIG: &str = "invalid_config";
/// 探测结果码：引用的凭据环境变量缺失或为空。
pub const PROBE_CODE_CREDENTIAL_UNAVAILABLE: &str = "credential_unavailable";
/// 探测结果码：上游在流内报告错误。
pub const PROBE_CODE_STREAM_ERROR: &str = "stream_error";
/// 探测结果码：未分类的 Provider 错误。
pub const PROBE_CODE_PROVIDER_ERROR: &str = "provider_error";

/// Provider 配置非法的错误前缀。
pub const ERR_PROVIDER_INVALID_CONFIG: &str = "invalid OpenAI-compatible provider configuration";
/// 非 2xx 状态错误前缀。
pub const ERR_PROVIDER_HTTP_STATUS: &str = "provider endpoint returned an error status";
/// 传输层错误前缀。
pub const ERR_PROVIDER_TRANSPORT: &str = "provider transport failure";
/// 超时错误前缀。
pub const ERR_PROVIDER_TIMEOUT: &str = "provider timed out";
/// 非法响应错误前缀。
pub const ERR_PROVIDER_RESPONSE_INVALID: &str = "invalid provider response";
/// SSE `data` 不是合法 JSON。
pub const ERR_PROVIDER_RESPONSE_JSON: &str = "provider stream returned malformed JSON";
/// 流内 JSON 缺少 `choices`。
pub const ERR_PROVIDER_MISSING_CHOICES: &str = "provider stream chunk is missing choices";
/// 流不符合 SSE 协议（超限或非法 UTF-8）。
pub const ERR_PROVIDER_SSE_PARSE: &str = "provider stream is not valid SSE";
/// 工具调用缺少必要字段。
pub const ERR_PROVIDER_TOOL_CALL_INVALID: &str = "provider stream returned an invalid tool call";
/// 流内上游错误对象前缀。
pub const ERR_PROVIDER_UPSTREAM_ERROR: &str = "provider stream reported an error";
