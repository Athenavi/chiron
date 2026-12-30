//! 网关配置：集中存放所有可调参数、默认值、环境变量名与对外文案。
//!
//! 业务代码不得再散落魔法值，一律从这里读取。

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::time::Duration;

use axum::http::HeaderValue;

use crate::error::ConfigError;

// ---------------------------------------------------------------------------
// 监听地址
// ---------------------------------------------------------------------------

/// 默认监听端口。
pub const DEFAULT_BIND_PORT: u16 = 8080;

/// 默认监听地址（仅本机回环，避免骨架阶段意外暴露到公网）。
pub const DEFAULT_BIND_ADDR: SocketAddr =
    SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), DEFAULT_BIND_PORT);

// ---------------------------------------------------------------------------
// 限额与超时
// ---------------------------------------------------------------------------

/// 默认请求体上限：64 KiB。
pub const DEFAULT_MAX_BODY_BYTES: usize = 64 * 1024;

/// 单条消息正文上限（UTF-8 字节）。
///
/// 必须不超过默认请求体上限 [`DEFAULT_MAX_BODY_BYTES`]，给 JSON 请求体包装与转义留出余量；
/// 调高请求体上限时可同步评估是否调高此值。
pub const MESSAGE_CONTENT_MAX_BYTES: usize = 48 * 1024;

/// 默认请求超时（秒）。
pub const DEFAULT_REQUEST_TIMEOUT_SECS: u64 = 15;

/// 默认请求超时。
pub const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(DEFAULT_REQUEST_TIMEOUT_SECS);

/// 默认 Agent 回合超时（秒）。
///
/// 回合在模型流式输出期间可能远超普通请求超时，因此单独配置：到点后运行时取消，
/// 回合以 `cancelled` 终态落库（不会留下 `running` 回合）。
pub const DEFAULT_TURN_TIMEOUT_SECS: u64 = 300;

/// 默认 Agent 回合超时。
pub const DEFAULT_TURN_TIMEOUT: Duration = Duration::from_secs(DEFAULT_TURN_TIMEOUT_SECS);

/// 默认 SSE 心跳间隔（秒）。
pub const DEFAULT_SSE_HEARTBEAT_INTERVAL_SECS: u64 = 15;

/// 默认 SSE 心跳间隔。
pub const DEFAULT_SSE_HEARTBEAT_INTERVAL: Duration =
    Duration::from_secs(DEFAULT_SSE_HEARTBEAT_INTERVAL_SECS);

/// 广播通道容量：每个 SSE 订阅者最多积压这么多未读事件。
pub const SSE_BROADCAST_CAPACITY: usize = 256;

/// 单回合运行事件通道容量（仅用于运行时到持久化收集器之间的背压）。
pub const AGENT_EVENT_CHANNEL_CAPACITY: usize = 64;

/// Agent 回合失败文案落库/返回前的最大字节数。
pub const AGENT_ERROR_MAX_BYTES: usize = 1024;

/// 需要精确脱敏的密钥最小长度；更短的串容易误伤正常文案，只做模式脱敏。
pub const MIN_REDACTED_SECRET_BYTES: usize = 4;

/// SSE 心跳间隔的下限，避免 0 间隔把 runtime 打满。
pub const SSE_HEARTBEAT_MIN_INTERVAL: Duration = Duration::from_millis(1);

// ---------------------------------------------------------------------------
// 路由路径
// ---------------------------------------------------------------------------

/// 默认健康检查路径。
pub const DEFAULT_HEALTH_PATH: &str = "/healthz";

/// 默认 SSE 事件路径。
pub const DEFAULT_EVENTS_PATH: &str = "/v1/events";

/// 默认鉴权会话路径（`POST` 签发、`GET` 读取、`DELETE` 登出）。
pub const DEFAULT_AUTH_SESSION_PATH: &str = "/v1/auth/session";

/// 默认会话资源路径（列表与创建；单条记录为 `<path>/{id}`）。
pub const DEFAULT_SESSIONS_PATH: &str = "/v1/sessions";

/// 默认当前用户偏好路径（`GET` 读取、`PUT` 覆盖保存）。
pub const DEFAULT_PREFERENCES_PATH: &str = "/v1/preferences";
/// 默认当前用户 token 用量路径（`GET` 只读）。
pub const DEFAULT_USAGE_PATH: &str = "/v1/usage";
/// 默认当前用户系统通知路径（`GET` 列表、`POST <path>/{id}/read`、`POST <path>/read-all`）。
pub const DEFAULT_NOTIFICATIONS_PATH: &str = "/v1/notifications";
/// 默认 Models 只读配置路径（`GET` 读取当前配置、`POST <path>/probe` 做真实探活）。
pub const DEFAULT_MODELS_PATH: &str = "/v1/models";
/// 默认工作区 API 根路径（`<path>/tree` 列目录、`<path>/file` 读文本文件）。
pub const DEFAULT_WORKSPACE_PATH: &str = "/v1/workspace";
/// 默认知识库 API 根路径（`<path>/bases`、`<path>/bases/{kb_id}/documents`、`<path>/search`）。
pub const DEFAULT_KNOWLEDGE_PATH: &str = "/v1/knowledge";
/// 本地 Market 目录索引路径的最大字节数（与 `chiron-gateway::market` 的读取上限一致）。
pub const MARKET_INDEX_MAX_PATH_BYTES: usize = 4096;

/// 单次模型探活的整体超时（秒）；同时受 `request_timeout` 上限约束。
pub const MODELS_PROBE_TIMEOUT_SECS: u64 = 10;
/// 单次模型探活的整体超时。
pub const MODELS_PROBE_TIMEOUT: Duration = Duration::from_secs(MODELS_PROBE_TIMEOUT_SECS);
/// `GET /v1/models` 未配置 Provider 时的稳定原因码。
pub const MODELS_REASON_NOT_CONFIGURED: &str = "provider_not_configured";

/// CORS 允许来源的协议前缀。
pub const ORIGIN_SCHEME_HTTP: &str = "http://";
pub const ORIGIN_SCHEME_HTTPS: &str = "https://";

// ---------------------------------------------------------------------------
// 环境变量名
// ---------------------------------------------------------------------------

/// 监听地址环境变量，格式 `<ip>:<port>`。
pub const ENV_BIND_ADDR: &str = "CHIRON_GATEWAY_BIND_ADDR";
/// 请求体上限环境变量，单位字节，必须大于 0。
pub const ENV_MAX_BODY_BYTES: &str = "CHIRON_GATEWAY_MAX_BODY_BYTES";
/// 请求超时环境变量，单位秒，必须大于 0。
pub const ENV_REQUEST_TIMEOUT_SECS: &str = "CHIRON_GATEWAY_REQUEST_TIMEOUT_SECS";
/// Agent 回合超时环境变量，单位秒，必须大于 0。
pub const ENV_TURN_TIMEOUT_SECS: &str = "CHIRON_GATEWAY_TURN_TIMEOUT_SECS";
/// SSE 心跳间隔环境变量，单位秒，必须大于 0。
pub const ENV_SSE_HEARTBEAT_SECS: &str = "CHIRON_GATEWAY_SSE_HEARTBEAT_SECS";
/// CORS 允许来源环境变量，逗号分隔；不设置即不启用 CORS。
pub const ENV_CORS_ORIGINS: &str = "CHIRON_GATEWAY_CORS_ORIGINS";
/// 健康检查路径环境变量。
pub const ENV_HEALTH_PATH: &str = "CHIRON_GATEWAY_HEALTH_PATH";
/// SSE 路径环境变量。
pub const ENV_EVENTS_PATH: &str = "CHIRON_GATEWAY_EVENTS_PATH";
/// 鉴权会话路径环境变量。
pub const ENV_AUTH_SESSION_PATH: &str = "CHIRON_GATEWAY_AUTH_SESSION_PATH";
/// 会话资源路径环境变量。
pub const ENV_SESSIONS_PATH: &str = "CHIRON_GATEWAY_SESSIONS_PATH";
/// 当前用户偏好路径环境变量。
pub const ENV_PREFERENCES_PATH: &str = "CHIRON_GATEWAY_PREFERENCES_PATH";
/// 当前用户 token 用量路径环境变量。
pub const ENV_USAGE_PATH: &str = "CHIRON_GATEWAY_USAGE_PATH";
/// 当前用户系统通知路径环境变量。
pub const ENV_NOTIFICATIONS_PATH: &str = "CHIRON_GATEWAY_NOTIFICATIONS_PATH";
/// Models 只读路径环境变量。
pub const ENV_MODELS_PATH: &str = "CHIRON_GATEWAY_MODELS_PATH";
/// 工作区 API 根路径环境变量。
pub const ENV_WORKSPACE_PATH: &str = "CHIRON_GATEWAY_WORKSPACE_PATH";
/// 知识库 API 根路径环境变量。
pub const ENV_KNOWLEDGE_PATH: &str = "CHIRON_GATEWAY_KNOWLEDGE_PATH";
/// 部署级本地 Market JSON 索引路径环境变量；必须为绝对路径。
pub const ENV_MARKET_INDEX: &str = "CHIRON_GATEWAY_MARKET_INDEX";
/// 媒体字节目录环境变量（`/v1/media` 的真实文件存储）；必须为绝对路径。
///
/// 未设置时网关不注入 Media 存储，`/v1/media*` 返回 500（fail-closed）；设置后启动时
/// 创建/使用该目录。目录只由服务端配置，绝不来自客户端，也不会出现在 API 响应中。
pub const ENV_MEDIA_ROOT: &str = "CHIRON_GATEWAY_MEDIA_ROOT";
/// 媒体目录配置的最大字节长度。
pub const MEDIA_ROOT_MAX_PATH_BYTES: usize = 4096;
/// 本地免口令引导开关环境变量，取布尔值。
pub const ENV_LOCAL_BOOTSTRAP: &str = "CHIRON_GATEWAY_LOCAL_BOOTSTRAP";
/// 口令登录失败阈值环境变量，单位次，必须大于 0。
pub const ENV_LOGIN_RATE_LIMIT_MAX_ATTEMPTS: &str = "CHIRON_GATEWAY_LOGIN_RATE_LIMIT_MAX_ATTEMPTS";
/// 口令登录失败统计窗口环境变量，单位秒，必须大于 0。
pub const ENV_LOGIN_RATE_LIMIT_WINDOW_SECS: &str = "CHIRON_GATEWAY_LOGIN_RATE_LIMIT_WINDOW_SECS";
/// 口令登录限流内存键上限环境变量，单位个，必须大于 0。
pub const ENV_LOGIN_RATE_LIMIT_MAX_KEYS: &str = "CHIRON_GATEWAY_LOGIN_RATE_LIMIT_MAX_KEYS";

// ---------------------------------------------------------------------------
// 响应文案
// ---------------------------------------------------------------------------

/// 健康检查成功状态值。
pub const HEALTH_STATUS_OK: &str = "ok";

/// 404 错误码。
pub const ERROR_CODE_NOT_FOUND: &str = "not_found";
/// 404 文案。
pub const ERROR_MESSAGE_NOT_FOUND: &str = "resource not found";

/// 501 错误码：占位接口明确声明未实现。
pub const ERROR_CODE_NOT_IMPLEMENTED: &str = "not_implemented";
/// 501 文案。
pub const ERROR_MESSAGE_NOT_IMPLEMENTED: &str = "session authentication is not implemented";

/// 413 错误码。
pub const ERROR_CODE_PAYLOAD_TOO_LARGE: &str = "payload_too_large";
/// 413 文案。
pub const ERROR_MESSAGE_PAYLOAD_TOO_LARGE: &str = "request body exceeds the configured limit";

/// 400 错误码。
pub const ERROR_CODE_BAD_REQUEST: &str = "bad_request";
/// 400 文案：Content-Length 头部非法。
pub const ERROR_MESSAGE_BAD_CONTENT_LENGTH: &str = "content-length header is invalid";
/// 400 文案：请求体不是合法 JSON，或结构与接口约定不符。
pub const ERROR_MESSAGE_INVALID_REQUEST_BODY: &str = "invalid request body";
/// 400 文案：分页参数越界或不是整数。
pub const ERROR_MESSAGE_INVALID_PAGINATION: &str =
    "limit must be within range and offset must be a non-negative integer";
/// 400 文案：会话标题不是字符串或超出长度上限。
pub const ERROR_MESSAGE_INVALID_TITLE: &str = "title is invalid";
/// 400 文案：偏好字段缺失、类型不符或取值不在受支持范围内。
pub const ERROR_MESSAGE_INVALID_PREFERENCES: &str = "preferences are invalid";
/// 400 文案：用量范围不是非负 Unix 毫秒，或 `from > to`。
pub const ERROR_MESSAGE_INVALID_USAGE_RANGE: &str =
    "usage range requires non-negative unix milliseconds with from <= to";
/// 400 文案：通知列表的 `unread` 过滤参数不是 `true` / `false`。
pub const ERROR_MESSAGE_INVALID_NOTIFICATION_FILTER: &str = "unread must be true or false";
/// 400 文案：知识库名称 / 描述不合法。
pub const ERROR_MESSAGE_INVALID_KNOWLEDGE_BASE: &str = "knowledge base is invalid";
/// 400 文案：知识文档标题 / 正文 / 格式 / 来源 / 标签不合法。
pub const ERROR_MESSAGE_INVALID_KNOWLEDGE_DOCUMENT: &str = "knowledge document is invalid";
/// 400 文案：知识库分页参数或关键词检索查询不合法。
pub const ERROR_MESSAGE_INVALID_KNOWLEDGE_QUERY: &str = "knowledge query is invalid";
/// 400 文案：消息正文缺失、为空白或超出长度上限。
pub const ERROR_MESSAGE_INVALID_MESSAGE_CONTENT: &str = "message content is invalid";
/// 400 文案：回合请求的会话还没有任何 `user` 消息。
pub const ERROR_MESSAGE_NO_USER_MESSAGE: &str = "session has no user message";

/// 400 错误码：当前用户资料更新请求不合法。
pub const ERROR_CODE_INVALID_PROFILE: &str = "invalid_profile";
/// 400 文案：显示名为空或超过长度上限。
pub const ERROR_MESSAGE_INVALID_PROFILE: &str = "display name is invalid";
/// 400 错误码：新口令不符合既有强度/长度策略。
pub const ERROR_CODE_INVALID_PASSWORD: &str = "invalid_password";
/// 400 文案：新口令不符合既有 8–128 字节与字符组成策略。
pub const ERROR_MESSAGE_INVALID_PASSWORD: &str = "new password does not meet the password policy";
/// 400 错误码：已有口令账号缺少或写错了当前口令。
pub const ERROR_CODE_CURRENT_PASSWORD: &str = "invalid_current_password";
/// 400 文案：已有口令账号改密时必须提供当前口令。
pub const ERROR_MESSAGE_CURRENT_PASSWORD_REQUIRED: &str = "current password is required";
/// 400 文案：当前口令校验失败。
pub const ERROR_MESSAGE_CURRENT_PASSWORD_INCORRECT: &str = "current password is incorrect";
/// 400 错误码：新口令与当前口令相同或与并发摘要升级冲突。
pub const ERROR_CODE_PASSWORD_UNCHANGED: &str = "password_unchanged";
/// 400 文案：新口令必须不同于当前口令。
pub const ERROR_MESSAGE_PASSWORD_UNCHANGED: &str =
    "new password must be different from the current password";

/// 401 错误码。
pub const ERROR_CODE_UNAUTHORIZED: &str = "unauthorized";
/// 401 文案：令牌缺失、无效或已过期。
pub const ERROR_MESSAGE_UNAUTHORIZED: &str = "authentication required";
/// 401 文案：标识或口令不正确。
pub const ERROR_MESSAGE_INVALID_CREDENTIALS: &str = "invalid email or password";
/// 400/401 文案：缺少口令凭据（只给了一半，或本地引导已关闭）。
pub const ERROR_MESSAGE_CREDENTIALS_REQUIRED: &str = "email/username and password are required";

/// 429 错误码：口令登录失败次数超过阈值。
pub const ERROR_CODE_TOO_MANY_REQUESTS: &str = "too_many_requests";
/// 429 文案：口令登录失败次数过多，稍后再试。
pub const ERROR_MESSAGE_TOO_MANY_REQUESTS: &str = "too many login attempts; try again later";

/// 403 错误码。
pub const ERROR_CODE_FORBIDDEN: &str = "forbidden";
/// 403 文案：本地免口令引导只允许本机来源。
pub const ERROR_MESSAGE_LOCAL_BOOTSTRAP_FORBIDDEN: &str =
    "local session bootstrap is only available from this machine";
/// 403 文案：已认证但角色缺少所需权限。
pub const ERROR_MESSAGE_INSUFFICIENT_PERMISSIONS: &str = "insufficient permissions";

/// 500 错误码。
pub const ERROR_CODE_INTERNAL: &str = "internal_error";
/// 500 文案：存储暂时不可用（不携带内部错误细节）。
pub const ERROR_MESSAGE_INTERNAL: &str = "internal server error";

/// 503 错误码：Agent 服务未配置或不可用（沿用旧网关的 `service_unavailable`）。
pub const ERROR_CODE_AGENT_UNAVAILABLE: &str = "service_unavailable";
/// 503 文案：未注入 Provider/Agent 服务。
pub const ERROR_MESSAGE_AGENT_UNAVAILABLE: &str = "agent service is not configured";

/// 503 错误码：Models 探活需要已注入的 Provider。
pub const ERROR_CODE_PROVIDER_UNAVAILABLE: &str = "provider_unavailable";
/// 503 文案：网关没有注入 Provider（`GET /v1/models` 仍返回 configured=false）。
pub const ERROR_MESSAGE_PROVIDER_UNAVAILABLE: &str = "provider is not configured";

/// 429 错误码：同一时间只允许一个探活请求。
pub const ERROR_CODE_PROBE_IN_PROGRESS: &str = "probe_in_progress";
/// 429 文案：已有探活请求在执行。
pub const ERROR_MESSAGE_PROBE_IN_PROGRESS: &str = "a provider probe is already running";

/// 400 错误码：模型 Provider 配置非法（名称/URL/模型/凭据引用校验失败）。
pub const ERROR_CODE_INVALID_MODEL_PROVIDER: &str = "invalid_model_provider";
/// 400 文案：模型 Provider 配置非法。
pub const ERROR_MESSAGE_INVALID_MODEL_PROVIDER: &str = "model provider configuration is invalid";

/// 409 错误码：模型 Provider 重名或默认 Provider 约束冲突。
pub const ERROR_CODE_MODEL_PROVIDER_CONFLICT: &str = "model_provider_conflict";
/// 409 文案：模型 Provider 与已有配置冲突。
pub const ERROR_MESSAGE_MODEL_PROVIDER_CONFLICT: &str =
    "model provider conflicts with an existing configuration";

/// 503 错误码：当前状态没有可用的模型 Provider 注册表存储。
pub const ERROR_CODE_MODEL_PROVIDER_STORE_UNAVAILABLE: &str = "model_provider_store_unavailable";
/// 503 文案：模型 Provider 注册表存储不可用。
pub const ERROR_MESSAGE_MODEL_PROVIDER_STORE_UNAVAILABLE: &str =
    "model provider registry is not available";

/// 404 文案：模型 Provider 不存在。
pub const ERROR_MESSAGE_MODEL_PROVIDER_NOT_FOUND: &str = "model provider not found";

/// 503 错误码：部署未配置工作区。
pub const ERROR_CODE_WORKSPACE_UNAVAILABLE: &str = "workspace_unavailable";
/// 503 文案：部署未通过 CLI/桌面配置工作区根目录。
pub const ERROR_MESSAGE_WORKSPACE_UNAVAILABLE: &str = "workspace is not configured";

/// 400 错误码：工作区路径非法或经符号链接/目录联接逃出工作区。
pub const ERROR_CODE_INVALID_WORKSPACE_PATH: &str = "invalid_workspace_path";
/// 400 文案：工作区路径非法。
pub const ERROR_MESSAGE_INVALID_WORKSPACE_PATH: &str =
    "workspace path is invalid or escapes the workspace root";
/// 400 文案：工作区列举参数（path/depth/limit）非法。
pub const ERROR_MESSAGE_INVALID_WORKSPACE_QUERY: &str = "workspace query parameters are invalid";

/// 413 错误码：工作区文件超过读取上限。
pub const ERROR_CODE_FILE_TOO_LARGE: &str = "file_too_large";
/// 413 文案：工作区文件过大。
pub const ERROR_MESSAGE_FILE_TOO_LARGE: &str = "file exceeds the configured size limit";

/// 415 错误码：工作区文件不是可读取的 UTF-8 文本。
pub const ERROR_CODE_FILE_NOT_TEXT: &str = "file_not_text";
/// 415 文案：工作区文件不是文本。
pub const ERROR_MESSAGE_FILE_NOT_TEXT: &str = "file is not readable UTF-8 text";

/// 409 错误码：同一会话已有 active 回合，新的回合请求被拒绝。
pub const ERROR_CODE_TURN_CONFLICT: &str = "turn_conflict";
/// 409 文案：同一会话同时只允许一个 active 回合。
pub const ERROR_MESSAGE_TURN_CONFLICT: &str = "a turn is already running for this session";

// ---------------------------------------------------------------------------
// Agent 回合
// ---------------------------------------------------------------------------

/// 回合 id 前缀。
pub const TURN_ID_PREFIX: &str = "turn_";
/// 助手消息角色（只由服务端内部写入）。
pub const MESSAGE_ROLE_ASSISTANT: &str = "assistant";
/// 工具结果消息角色（只由服务端内部写入）。
pub const MESSAGE_ROLE_TOOL: &str = "tool";
/// 系统消息角色（只用于把历史映射给 Provider）。
pub const MESSAGE_ROLE_SYSTEM: &str = "system";
/// 回合状态：正常完成。
pub const TURN_STATUS_COMPLETED: &str = "completed";
/// 回合状态：失败（Provider 失败、流中断等）。
pub const TURN_STATUS_FAILED: &str = "failed";
/// 回合状态：取消（含回合超时）。
pub const TURN_STATUS_CANCELLED: &str = "cancelled";
/// 回合失败且运行时没有给出文案时的兜底。
pub const AGENT_FAILED_FALLBACK_MESSAGE: &str = "agent turn failed";
/// 启动恢复时写入遗留 `running` 回合 `turns.error` 的固定文案。
pub const TURN_RECOVERY_REASON: &str = "turn interrupted by process restart";
/// 运行时事件通道关闭（内部错误）时的回合错误文案。
pub const AGENT_RUNTIME_FAILURE_MESSAGE: &str = "agent runtime failed";
/// 回合超过 [`DEFAULT_TURN_TIMEOUT`] 被取消时的错误文案。
pub const AGENT_TURN_TIMED_OUT_MESSAGE: &str = "turn timed out";
/// 回合输出持久化失败时写入 `turns.error` 的固定文案。
pub const AGENT_STORAGE_FAILURE_MESSAGE: &str = "failed to persist turn output";
/// 审批门 fail-closed 的拒绝理由（未接入交互式审批的调用方，或审批门不可用）。
pub const AGENT_APPROVAL_UNAVAILABLE_MESSAGE: &str = "tool approval is not available";
/// 同一租户/用户/会话下相同 `tool_call_id` 已有未决审批票据时的审批门错误文案。
pub const AGENT_APPROVAL_ALREADY_PENDING_MESSAGE: &str =
    "another approval request is already pending for this tool call";
/// 回合已结束（登记清理后）仍请求审批时的审批门错误文案。
pub const AGENT_APPROVAL_TURN_ENDED_MESSAGE: &str = "the agent turn is no longer active";
/// 等待审批的决定通道已关闭（回合取消或清理）时的审批门错误文案。
pub const AGENT_APPROVAL_WAITER_CLOSED_MESSAGE: &str = "the approval request is no longer pending";
/// 密钥脱敏占位符。
pub const AGENT_REDACTED_VALUE: &str = "[REDACTED]";
/// 识别 `sk-...` 形态 token 时，`sk-` 之后至少需要的字符数。
pub const MIN_SK_TOKEN_SUFFIX_CHARS: usize = 3;

// ---------------------------------------------------------------------------
// 认证与会话
// ---------------------------------------------------------------------------

/// 本地 owner 账号邮箱（对齐旧 Go `localOwnerEmail`；`.local` 是不可解析的保留 TLD）。
pub const LOCAL_OWNER_EMAIL: &str = "owner@chiron.local";
/// 本地 owner 显示名（对齐旧 Go `localOwnerName`）。
pub const LOCAL_OWNER_NAME: &str = "Local";
/// owner 角色名（对齐旧 Go 用户表 role 取值）。
pub const ROLE_OWNER: &str = "owner";
/// 管理员角色名（对齐旧 Go `RolePermissions["admin"]`）。
pub const ROLE_ADMIN: &str = "admin";
/// 普通成员角色名。
pub const ROLE_MEMBER: &str = "member";
/// 旧 Go 的普通用户角色名；与 [`ROLE_MEMBER`] 权限等价，用于兼容旧数据。
pub const ROLE_USER: &str = "user";
/// 只读角色名：只能读取会话，不能创建/删除会话或执行工具。
pub const ROLE_READONLY: &str = "readonly";
/// 默认租户 id（对齐旧 Go `db.DefaultTenantID`）。
pub const DEFAULT_TENANT_ID: i64 = 1;
/// 会话令牌前缀（不透明令牌的人工辨识前缀，不含任何语义）。
pub const AUTH_TOKEN_PREFIX: &str = "chiron_";
/// 会话令牌随机字节数（十六进制编码后 64 个字符）。
pub const AUTH_TOKEN_RANDOM_BYTES: usize = 32;
/// 会话令牌有效期（秒）；持久化适配器签发的令牌在此之后失效。
pub const AUTH_TOKEN_TTL_SECS: u64 = 7 * 24 * 60 * 60;
/// 会话令牌有效期。
pub const AUTH_TOKEN_TTL: Duration = Duration::from_secs(AUTH_TOKEN_TTL_SECS);
/// 资源 id 的随机字节数（128 位）。
pub const RESOURCE_ID_RANDOM_BYTES: usize = 16;
/// 用户 id 前缀。
pub const USER_ID_PREFIX: &str = "usr_";
/// 会话 id 前缀。
pub const SESSION_ID_PREFIX: &str = "sess_";
/// 消息 id 前缀。
pub const MESSAGE_ID_PREFIX: &str = "msg_";
/// 用户消息的角色值（消息接口只写入该角色）。
pub const MESSAGE_ROLE_USER: &str = "user";
/// `Authorization` 头使用的认证方案名（大小写不敏感匹配）。
pub const AUTH_BEARER_SCHEME: &str = "bearer";
/// Argon2id 内存开销（KiB），19 MiB 是 OWASP 推荐下限。
pub const ARGON2_MEMORY_KIB: u32 = 19 * 1024;
/// Argon2id 迭代次数，2 是 OWASP 推荐下限。
pub const ARGON2_ITERATIONS: u32 = 2;
/// Argon2id 并行度。
pub const ARGON2_PARALLELISM: u32 = 1;
/// Argon2id 输出长度（字节）。
pub const ARGON2_OUTPUT_LEN: usize = 32;
/// 每个口令独立随机盐的字节数。
pub const PASSWORD_SALT_BYTES: usize = 16;
/// 是否默认允许本机免口令铸造本地 owner 会话。
///
/// 默认为真：本网关的宿主是桌面端本地进程（`docs/prd-gpui-kit-rewrite.md`），
/// 免口令仍受“来源必须是 loopback”这道硬闸门约束，可用环境变量关闭。
pub const DEFAULT_LOCAL_BOOTSTRAP: bool = true;
/// 默认口令登录失败阈值：窗口内允许的最大口令尝试次数。
pub const DEFAULT_LOGIN_RATE_LIMIT_MAX_ATTEMPTS: u32 = 10;
/// 默认口令登录失败统计窗口（秒）。
pub const DEFAULT_LOGIN_RATE_LIMIT_WINDOW_SECS: u64 = 15 * 60;
/// 默认口令登录失败统计窗口。
pub const DEFAULT_LOGIN_RATE_LIMIT_WINDOW: Duration =
    Duration::from_secs(DEFAULT_LOGIN_RATE_LIMIT_WINDOW_SECS);
/// 默认口令登录限流内存键上限（约 10k 个 identifier+IP 组合）。
pub const DEFAULT_LOGIN_RATE_LIMIT_MAX_KEYS: usize = 10_000;
/// 会话列表默认分页大小。
pub const DEFAULT_SESSION_LIST_LIMIT: usize = 20;
/// 会话列表允许的最大分页大小。
pub const MAX_SESSION_LIST_LIMIT: usize = 100;
/// 会话标题最大字符数。
pub const SESSION_TITLE_MAX_CHARS: usize = 200;
/// 创建会话时未提供标题所用默认标题。
pub const DEFAULT_SESSION_TITLE: &str = "New session";

// ---------------------------------------------------------------------------
// SSE 事件定义
// ---------------------------------------------------------------------------

/// SSE 就绪事件名。
pub const SSE_READY_EVENT: &str = "ready";
/// SSE 就绪事件数据。
pub const SSE_READY_DATA: &str = "gateway-ready";
/// SSE 心跳事件名。
pub const SSE_HEARTBEAT_EVENT: &str = "heartbeat";
/// SSE 心跳事件数据。
pub const SSE_HEARTBEAT_DATA: &str = "keep-alive";
/// SSE 业务消息事件名。
pub const SSE_MESSAGE_EVENT: &str = "message";

// ---------------------------------------------------------------------------
// 配置结构
// ---------------------------------------------------------------------------

/// 网关运行时配置。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    /// TCP 监听地址。
    pub bind_addr: SocketAddr,
    /// 请求体上限（字节）。
    pub max_body_bytes: usize,
    /// 请求超时。
    pub request_timeout: Duration,
    /// Agent 回合超时；到点通过运行时取消并以 `cancelled` 落库。
    pub turn_timeout: Duration,
    /// SSE 心跳间隔。
    pub sse_heartbeat_interval: Duration,
    /// CORS 允许来源；为空表示不安装 CORS 层。
    pub cors_origins: Vec<String>,
    /// 健康检查路径。
    pub health_path: String,
    /// SSE 事件路径。
    pub events_path: String,
    /// 鉴权会话路径（`POST` 签发、`GET` 读取、`DELETE` 登出）。
    pub auth_session_path: String,
    /// 会话资源路径（列表与创建；单条记录为 `<path>/{id}`）。
    pub sessions_path: String,
    /// 当前用户偏好路径（`GET` 读取、`PUT` 覆盖保存）。
    pub preferences_path: String,
    /// 当前用户 token 用量路径（`GET` 只读）。
    pub usage_path: String,
    /// 当前用户系统通知路径（`GET` 列表、`POST` 单条已读 / 全部已读）。
    pub notifications_path: String,
    /// Models 只读路径（`GET` 读取当前配置、`<path>/probe` 做真实探活）。
    pub models_path: String,
    /// 工作区 API 根路径（`<path>/tree` 列目录、`<path>/file` 读文本文件）。
    pub workspace_path: String,
    /// 知识库 API 根路径（`<path>/bases` 知识库、`<path>/bases/{kb_id}/documents` 文档、
    /// `<path>/search` 关键词检索）。
    pub knowledge_path: String,
    /// 部署级本地 Market JSON 索引路径；`None` 表示 Market 目录未配置。
    ///
    /// 只由服务端配置/环境变量提供，绝不来自客户端；路径本身不会出现在 API 响应中。
    pub market_index: Option<PathBuf>,
    /// 服务端媒体字节目录；`None` 表示 Media 存储未配置（`/v1/media*` 返回 500）。
    ///
    /// 只由服务端配置/环境变量提供，绝不来自客户端；目录路径不会出现在 API 响应中。
    pub media_root: Option<PathBuf>,
    /// 是否允许本机免口令铸造本地 owner 会话。
    pub local_bootstrap: bool,
    /// 口令登录在窗口内允许的最大尝试次数；达到后窗口内后续尝试返回 429。
    pub login_rate_limit_max_attempts: u32,
    /// 口令登录失败统计窗口（固定窗口，从该键首次尝试开始）。
    pub login_rate_limit_window: Duration,
    /// 口令登录限流表最多保留的 `(identifier, IP)` 键数量。
    pub login_rate_limit_max_keys: usize,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            bind_addr: DEFAULT_BIND_ADDR,
            max_body_bytes: DEFAULT_MAX_BODY_BYTES,
            request_timeout: DEFAULT_REQUEST_TIMEOUT,
            turn_timeout: DEFAULT_TURN_TIMEOUT,
            sse_heartbeat_interval: DEFAULT_SSE_HEARTBEAT_INTERVAL,
            cors_origins: Vec::new(),
            health_path: DEFAULT_HEALTH_PATH.to_owned(),
            events_path: DEFAULT_EVENTS_PATH.to_owned(),
            auth_session_path: DEFAULT_AUTH_SESSION_PATH.to_owned(),
            sessions_path: DEFAULT_SESSIONS_PATH.to_owned(),
            preferences_path: DEFAULT_PREFERENCES_PATH.to_owned(),
            usage_path: DEFAULT_USAGE_PATH.to_owned(),
            notifications_path: DEFAULT_NOTIFICATIONS_PATH.to_owned(),
            models_path: DEFAULT_MODELS_PATH.to_owned(),
            workspace_path: DEFAULT_WORKSPACE_PATH.to_owned(),
            knowledge_path: DEFAULT_KNOWLEDGE_PATH.to_owned(),
            market_index: None,
            media_root: None,
            local_bootstrap: DEFAULT_LOCAL_BOOTSTRAP,
            login_rate_limit_max_attempts: DEFAULT_LOGIN_RATE_LIMIT_MAX_ATTEMPTS,
            login_rate_limit_window: DEFAULT_LOGIN_RATE_LIMIT_WINDOW,
            login_rate_limit_max_keys: DEFAULT_LOGIN_RATE_LIMIT_MAX_KEYS,
        }
    }
}

impl Config {
    /// 从进程环境变量读取配置，任何非法取值都会返回错误（严格解析）。
    pub fn from_env() -> Result<Self, ConfigError> {
        Self::from_lookup(|key| std::env::var(key).ok())
    }

    /// 用自定义查表函数读取配置，语义与 [`Config::from_env`] 完全一致，便于测试。
    pub fn from_lookup<F>(lookup: F) -> Result<Self, ConfigError>
    where
        F: Fn(&'static str) -> Option<String>,
    {
        let mut config = Self::default();

        if let Some(raw) = read(&lookup, ENV_BIND_ADDR)? {
            config.bind_addr =
                raw.parse::<SocketAddr>()
                    .map_err(|_| ConfigError::InvalidValue {
                        key: ENV_BIND_ADDR,
                        value: raw.clone(),
                        reason: "expected <ip>:<port>",
                    })?;
        }

        if let Some(raw) = read(&lookup, ENV_MAX_BODY_BYTES)? {
            let value = raw
                .parse::<usize>()
                .map_err(|_| ConfigError::InvalidValue {
                    key: ENV_MAX_BODY_BYTES,
                    value: raw.clone(),
                    reason: "expected a positive integer",
                })?;
            if value == 0 {
                return Err(ConfigError::InvalidValue {
                    key: ENV_MAX_BODY_BYTES,
                    value: raw,
                    reason: "must be greater than zero",
                });
            }
            config.max_body_bytes = value;
        }

        if let Some(raw) = read(&lookup, ENV_REQUEST_TIMEOUT_SECS)? {
            config.request_timeout =
                Duration::from_secs(parse_positive_seconds(ENV_REQUEST_TIMEOUT_SECS, &raw)?);
        }

        if let Some(raw) = read(&lookup, ENV_TURN_TIMEOUT_SECS)? {
            config.turn_timeout =
                Duration::from_secs(parse_positive_seconds(ENV_TURN_TIMEOUT_SECS, &raw)?);
        }

        if let Some(raw) = read(&lookup, ENV_SSE_HEARTBEAT_SECS)? {
            config.sse_heartbeat_interval =
                Duration::from_secs(parse_positive_seconds(ENV_SSE_HEARTBEAT_SECS, &raw)?);
        }

        if let Some(raw) = read(&lookup, ENV_CORS_ORIGINS)? {
            config.cors_origins = parse_origins(&raw)?;
        }

        if let Some(raw) = read(&lookup, ENV_HEALTH_PATH)? {
            config.health_path = normalize_path(&raw);
        }
        if let Some(raw) = read(&lookup, ENV_EVENTS_PATH)? {
            config.events_path = normalize_path(&raw);
        }
        if let Some(raw) = read(&lookup, ENV_AUTH_SESSION_PATH)? {
            config.auth_session_path = normalize_path(&raw);
        }
        if let Some(raw) = read(&lookup, ENV_SESSIONS_PATH)? {
            config.sessions_path = normalize_path(&raw);
        }
        if let Some(raw) = read(&lookup, ENV_PREFERENCES_PATH)? {
            config.preferences_path = normalize_path(&raw);
        }
        if let Some(raw) = read(&lookup, ENV_USAGE_PATH)? {
            config.usage_path = normalize_path(&raw);
        }
        if let Some(raw) = read(&lookup, ENV_NOTIFICATIONS_PATH)? {
            config.notifications_path = normalize_path(&raw);
        }
        if let Some(raw) = read(&lookup, ENV_MODELS_PATH)? {
            config.models_path = normalize_path(&raw);
        }
        if let Some(raw) = read(&lookup, ENV_WORKSPACE_PATH)? {
            config.workspace_path = normalize_path(&raw);
        }
        if let Some(raw) = read(&lookup, ENV_KNOWLEDGE_PATH)? {
            config.knowledge_path = normalize_path(&raw);
        }
        if let Some(raw) = read(&lookup, ENV_MARKET_INDEX)? {
            config.market_index = Some(parse_market_index_path(&raw)?);
        }
        if let Some(raw) = read(&lookup, ENV_MEDIA_ROOT)? {
            config.media_root = Some(parse_media_root_path(&raw)?);
        }
        if let Some(raw) = read(&lookup, ENV_LOCAL_BOOTSTRAP)? {
            config.local_bootstrap = parse_bool(ENV_LOCAL_BOOTSTRAP, &raw)?;
        }
        if let Some(raw) = read(&lookup, ENV_LOGIN_RATE_LIMIT_MAX_ATTEMPTS)? {
            config.login_rate_limit_max_attempts =
                parse_positive_u32(ENV_LOGIN_RATE_LIMIT_MAX_ATTEMPTS, &raw)?;
        }
        if let Some(raw) = read(&lookup, ENV_LOGIN_RATE_LIMIT_WINDOW_SECS)? {
            config.login_rate_limit_window = Duration::from_secs(parse_positive_seconds(
                ENV_LOGIN_RATE_LIMIT_WINDOW_SECS,
                &raw,
            )?);
        }
        if let Some(raw) = read(&lookup, ENV_LOGIN_RATE_LIMIT_MAX_KEYS)? {
            config.login_rate_limit_max_keys =
                parse_positive_usize(ENV_LOGIN_RATE_LIMIT_MAX_KEYS, &raw)?;
        }

        Ok(config)
    }

    /// 只读取并应用 `CHIRON_GATEWAY_MARKET_INDEX`，保留其它字段原样（供 CLI/桌面在构造
    /// 各自 `Config` 后接线；未设置时保持 `market_index = None`）。
    ///
    /// 本方法只处理 Market 索引这一个部署配置，不会整体应用其它环境变量。
    pub fn with_market_index_from_env(mut self) -> Result<Self, ConfigError> {
        if let Some(raw) = read(&|key| std::env::var(key).ok(), ENV_MARKET_INDEX)? {
            self.market_index = Some(parse_market_index_path(&raw)?);
        }
        Ok(self)
    }

    /// 只读取并应用 `CHIRON_GATEWAY_MEDIA_ROOT`，保留其它字段原样（供 CLI/桌面在构造
    /// 各自 `Config` 后接线；未设置时保持 `media_root` 不变）。
    ///
    /// 与 [`Config::with_market_index_from_env`] 一样，本方法只处理 Media 目录这一个部署
    /// 配置，不会整体应用其它环境变量。路径必须是绝对路径；未接线时 `AppState` 没有
    /// Media 存储，`/v1/media*` 返回 500（fail-closed）。
    pub fn with_media_root_from_env(mut self) -> Result<Self, ConfigError> {
        if let Some(raw) = read(&|key| std::env::var(key).ok(), ENV_MEDIA_ROOT)? {
            self.media_root = Some(parse_media_root_path(&raw)?);
        }
        Ok(self)
    }

    /// 心跳间隔取下限，保证不会因为 0 间隔把 runtime 打满。
    pub fn effective_heartbeat_interval(&self) -> Duration {
        self.sse_heartbeat_interval.max(SSE_HEARTBEAT_MIN_INTERVAL)
    }
}

/// 读取一个环境变量：未设置返回 `Ok(None)`，空值视为错误，成功时返回 trim 后的值。
fn read<F>(lookup: &F, key: &'static str) -> Result<Option<String>, ConfigError>
where
    F: Fn(&'static str) -> Option<String>,
{
    match lookup(key) {
        None => Ok(None),
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                Err(ConfigError::InvalidValue {
                    key,
                    value: raw,
                    reason: "must not be empty",
                })
            } else {
                Ok(Some(trimmed.to_owned()))
            }
        }
    }
}

/// 解析必须大于 0 的秒数。
fn parse_positive_seconds(key: &'static str, raw: &str) -> Result<u64, ConfigError> {
    let value = raw.parse::<u64>().map_err(|_| ConfigError::InvalidValue {
        key,
        value: raw.to_owned(),
        reason: "expected a positive integer number of seconds",
    })?;
    if value == 0 {
        return Err(ConfigError::InvalidValue {
            key,
            value: raw.to_owned(),
            reason: "must be greater than zero",
        });
    }
    Ok(value)
}

/// 解析必须大于 0 的 `u32`。
fn parse_positive_u32(key: &'static str, raw: &str) -> Result<u32, ConfigError> {
    let value = raw.parse::<u32>().map_err(|_| ConfigError::InvalidValue {
        key,
        value: raw.to_owned(),
        reason: "expected a positive integer",
    })?;
    if value == 0 {
        return Err(ConfigError::InvalidValue {
            key,
            value: raw.to_owned(),
            reason: "must be greater than zero",
        });
    }
    Ok(value)
}

/// 解析必须大于 0 的 `usize`。
fn parse_positive_usize(key: &'static str, raw: &str) -> Result<usize, ConfigError> {
    let value = raw
        .parse::<usize>()
        .map_err(|_| ConfigError::InvalidValue {
            key,
            value: raw.to_owned(),
            reason: "expected a positive integer",
        })?;
    if value == 0 {
        return Err(ConfigError::InvalidValue {
            key,
            value: raw.to_owned(),
            reason: "must be greater than zero",
        });
    }
    Ok(value)
}

/// 解析必须为绝对路径、且长度有界的部署索引路径。
fn parse_market_index_path(raw: &str) -> Result<PathBuf, ConfigError> {
    let path = PathBuf::from(raw);
    if raw.len() > MARKET_INDEX_MAX_PATH_BYTES {
        return Err(ConfigError::InvalidValue {
            key: ENV_MARKET_INDEX,
            value: raw.to_owned(),
            reason: "path is too long",
        });
    }
    if !path.is_absolute() {
        return Err(ConfigError::InvalidValue {
            key: ENV_MARKET_INDEX,
            value: raw.to_owned(),
            reason: "expected an absolute path",
        });
    }
    Ok(path)
}

/// 解析并校验服务端媒体目录：必须是长度有界的绝对路径。
fn parse_media_root_path(raw: &str) -> Result<PathBuf, ConfigError> {
    let path = PathBuf::from(raw);
    if raw.len() > MEDIA_ROOT_MAX_PATH_BYTES {
        return Err(ConfigError::InvalidValue {
            key: ENV_MEDIA_ROOT,
            value: raw.to_owned(),
            reason: "path is too long",
        });
    }
    if !path.is_absolute() {
        return Err(ConfigError::InvalidValue {
            key: ENV_MEDIA_ROOT,
            value: raw.to_owned(),
            reason: "expected an absolute path",
        });
    }
    Ok(path)
}

/// 解析布尔取值，接受 `1/true/yes/on` 与 `0/false/no/off`（大小写不敏感）。
fn parse_bool(key: &'static str, raw: &str) -> Result<bool, ConfigError> {
    match raw.to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Ok(true),
        "0" | "false" | "no" | "off" => Ok(false),
        _ => Err(ConfigError::InvalidValue {
            key,
            value: raw.to_owned(),
            reason: "expected a boolean (true/false)",
        }),
    }
}

/// 解析逗号分隔的 CORS 允许来源列表，并校验每个来源可放入 HTTP 头部。
fn parse_origins(raw: &str) -> Result<Vec<String>, ConfigError> {
    let mut origins = Vec::new();
    for candidate in raw.split(',') {
        let origin = candidate.trim();
        if origin.is_empty() {
            continue;
        }
        if !is_valid_origin(origin) {
            return Err(ConfigError::InvalidValue {
                key: ENV_CORS_ORIGINS,
                value: raw.to_owned(),
                reason: "each origin must be http(s)://host[:port] without path or whitespace",
            });
        }
        origins.push(origin.to_owned());
    }
    Ok(origins)
}

fn is_valid_origin(origin: &str) -> bool {
    let Some(rest) = origin
        .strip_prefix(ORIGIN_SCHEME_HTTP)
        .or_else(|| origin.strip_prefix(ORIGIN_SCHEME_HTTPS))
    else {
        return false;
    };
    !rest.is_empty()
        && !rest.contains(char::is_whitespace)
        && !rest.contains('/')
        && HeaderValue::from_str(origin).is_ok()
}

/// 规整路由路径，保证以 `/` 开头（axum 的 route 要求）。
pub fn normalize_path(raw: &str) -> String {
    if raw.starts_with('/') {
        raw.to_owned()
    } else {
        format!("/{raw}")
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;

    fn lookup_from(pairs: &[(&'static str, &str)]) -> impl Fn(&'static str) -> Option<String> {
        let map: HashMap<&'static str, String> = pairs
            .iter()
            .map(|(key, value)| (*key, (*value).to_owned()))
            .collect();
        move |key| map.get(key).cloned()
    }

    #[test]
    fn defaults_match_documented_values() {
        let config = Config::default();
        assert_eq!(config.bind_addr, DEFAULT_BIND_ADDR);
        assert_eq!(config.bind_addr.port(), DEFAULT_BIND_PORT);
        assert_eq!(config.max_body_bytes, DEFAULT_MAX_BODY_BYTES);
        assert_eq!(config.request_timeout, DEFAULT_REQUEST_TIMEOUT);
        assert_eq!(config.turn_timeout, DEFAULT_TURN_TIMEOUT);
        assert_eq!(
            config.sse_heartbeat_interval,
            DEFAULT_SSE_HEARTBEAT_INTERVAL
        );
        assert!(config.cors_origins.is_empty());
        assert_eq!(config.health_path, DEFAULT_HEALTH_PATH);
        assert_eq!(config.events_path, DEFAULT_EVENTS_PATH);
        assert_eq!(config.auth_session_path, DEFAULT_AUTH_SESSION_PATH);
        assert_eq!(config.sessions_path, DEFAULT_SESSIONS_PATH);
        assert_eq!(config.preferences_path, DEFAULT_PREFERENCES_PATH);
        assert_eq!(config.usage_path, DEFAULT_USAGE_PATH);
        assert_eq!(config.notifications_path, DEFAULT_NOTIFICATIONS_PATH);
        assert_eq!(config.models_path, DEFAULT_MODELS_PATH);
        assert_eq!(config.workspace_path, DEFAULT_WORKSPACE_PATH);
        assert_eq!(config.market_index, None);
        assert_eq!(config.local_bootstrap, DEFAULT_LOCAL_BOOTSTRAP);
        assert_eq!(
            config.login_rate_limit_max_attempts,
            DEFAULT_LOGIN_RATE_LIMIT_MAX_ATTEMPTS
        );
        assert_eq!(config.login_rate_limit_window, Duration::from_secs(15 * 60));
        assert_eq!(
            config.login_rate_limit_max_keys,
            DEFAULT_LOGIN_RATE_LIMIT_MAX_KEYS
        );
    }

    #[test]
    fn empty_environment_keeps_defaults() {
        let config = Config::from_lookup(|_| None).expect("defaults must parse");
        assert_eq!(config, Config::default());
    }

    #[test]
    fn valid_environment_overrides_defaults() {
        let config = Config::from_lookup(lookup_from(&[
            (ENV_BIND_ADDR, "0.0.0.0:9000"),
            (ENV_MAX_BODY_BYTES, "1024"),
            (ENV_REQUEST_TIMEOUT_SECS, "3"),
            (ENV_TURN_TIMEOUT_SECS, "42"),
            (ENV_SSE_HEARTBEAT_SECS, "2"),
            (ENV_CORS_ORIGINS, "https://a.example, https://b.example"),
            (ENV_HEALTH_PATH, "healthz"),
            (ENV_EVENTS_PATH, "/stream"),
            (ENV_AUTH_SESSION_PATH, "/v1/auth"),
            (ENV_SESSIONS_PATH, "v1/chat/sessions"),
            (ENV_PREFERENCES_PATH, "/v1/user/prefs"),
            (ENV_USAGE_PATH, "/v1/user/usage"),
            (ENV_NOTIFICATIONS_PATH, "/v1/user/notifications"),
            (ENV_MODELS_PATH, "/v1/user/models"),
            (ENV_WORKSPACE_PATH, "/v1/workbench"),
            (ENV_LOCAL_BOOTSTRAP, "false"),
            (ENV_LOGIN_RATE_LIMIT_MAX_ATTEMPTS, "4"),
            (ENV_LOGIN_RATE_LIMIT_WINDOW_SECS, "90"),
            (ENV_LOGIN_RATE_LIMIT_MAX_KEYS, "64"),
        ]))
        .expect("valid env must parse");

        assert_eq!(config.bind_addr, "0.0.0.0:9000".parse().expect("addr"));
        assert_eq!(config.max_body_bytes, 1024);
        assert_eq!(config.request_timeout, Duration::from_secs(3));
        assert_eq!(config.turn_timeout, Duration::from_secs(42));
        assert_eq!(config.sse_heartbeat_interval, Duration::from_secs(2));
        assert_eq!(
            config.cors_origins,
            vec![
                "https://a.example".to_owned(),
                "https://b.example".to_owned()
            ]
        );
        assert_eq!(config.health_path, "/healthz");
        assert_eq!(config.events_path, "/stream");
        assert_eq!(config.auth_session_path, "/v1/auth");
        assert_eq!(config.sessions_path, "/v1/chat/sessions");
        assert_eq!(config.preferences_path, "/v1/user/prefs");
        assert_eq!(config.usage_path, "/v1/user/usage");
        assert_eq!(config.notifications_path, "/v1/user/notifications");
        assert_eq!(config.models_path, "/v1/user/models");
        assert_eq!(config.workspace_path, "/v1/workbench");
        assert!(!config.local_bootstrap);
        assert_eq!(config.login_rate_limit_max_attempts, 4);
        assert_eq!(config.login_rate_limit_window, Duration::from_secs(90));
        assert_eq!(config.login_rate_limit_max_keys, 64);
    }

    #[test]
    fn invalid_values_are_rejected() {
        let cases: &[(&'static str, &str)] = &[
            (ENV_BIND_ADDR, "not-an-address"),
            (ENV_BIND_ADDR, "127.0.0.1"),
            (ENV_MAX_BODY_BYTES, "0"),
            (ENV_MAX_BODY_BYTES, "-1"),
            (ENV_MAX_BODY_BYTES, "10MiB"),
            (ENV_REQUEST_TIMEOUT_SECS, "0"),
            (ENV_REQUEST_TIMEOUT_SECS, "1.5"),
            (ENV_TURN_TIMEOUT_SECS, "0"),
            (ENV_TURN_TIMEOUT_SECS, "nope"),
            (ENV_SSE_HEARTBEAT_SECS, "abc"),
            (ENV_HEALTH_PATH, "   "),
            (ENV_CORS_ORIGINS, "https://a.example,bad origin"),
            (ENV_LOCAL_BOOTSTRAP, "maybe"),
            (ENV_LOGIN_RATE_LIMIT_MAX_ATTEMPTS, "0"),
            (ENV_LOGIN_RATE_LIMIT_MAX_ATTEMPTS, "-1"),
            (ENV_LOGIN_RATE_LIMIT_MAX_ATTEMPTS, "many"),
            (ENV_LOGIN_RATE_LIMIT_WINDOW_SECS, "0"),
            (ENV_LOGIN_RATE_LIMIT_WINDOW_SECS, "1.5"),
            (ENV_LOGIN_RATE_LIMIT_MAX_KEYS, "0"),
            (ENV_LOGIN_RATE_LIMIT_MAX_KEYS, "-3"),
            (ENV_LOGIN_RATE_LIMIT_MAX_KEYS, "lots"),
        ];

        for (key, value) in cases {
            let error = Config::from_lookup(lookup_from(&[(*key, *value)]))
                .expect_err("invalid value must be rejected");
            assert!(
                matches!(error, ConfigError::InvalidValue { .. }),
                "unexpected error for {key}={value}: {error}"
            );
        }
    }

    #[test]
    fn market_index_must_be_an_absolute_bounded_path() {
        let path = std::env::temp_dir().join("chiron-market-index.json");
        let raw = path.to_string_lossy().into_owned();
        let config = Config::from_lookup(move |key| (key == ENV_MARKET_INDEX).then(|| raw.clone()))
            .expect("absolute index path must parse");
        assert_eq!(config.market_index, Some(path));

        let error = Config::from_lookup(|key| {
            (key == ENV_MARKET_INDEX).then(|| "relative/market.json".to_owned())
        })
        .expect_err("relative path must be rejected");
        assert!(matches!(
            error,
            ConfigError::InvalidValue {
                key: ENV_MARKET_INDEX,
                ..
            }
        ));

        let long = format!("/{}", "x".repeat(MARKET_INDEX_MAX_PATH_BYTES));
        let error = Config::from_lookup(move |key| (key == ENV_MARKET_INDEX).then(|| long.clone()))
            .expect_err("oversized path must be rejected");
        assert!(matches!(
            error,
            ConfigError::InvalidValue {
                key: ENV_MARKET_INDEX,
                ..
            }
        ));

        let absent = Config::from_lookup(|_| None).expect("unset env keeps default");
        assert_eq!(absent.market_index, None);
    }

    #[test]
    fn heartbeat_interval_has_a_floor() {
        let config = Config {
            sse_heartbeat_interval: Duration::ZERO,
            ..Config::default()
        };
        assert_eq!(
            config.effective_heartbeat_interval(),
            SSE_HEARTBEAT_MIN_INTERVAL
        );
    }

    #[test]
    fn message_content_limit_fits_within_the_default_body_limit() {
        const {
            assert!(MESSAGE_CONTENT_MAX_BYTES <= DEFAULT_MAX_BODY_BYTES);
        }
    }
}
