//! 流式 Provider 抽象与确定性 [`MockProvider`]。

use std::collections::VecDeque;
use std::future::Future;
use std::pin::Pin;
use std::sync::Mutex;

use futures_util::Stream;
use thiserror::Error;

use crate::config;
use crate::tool::ToolDefinition;

/// 模型发出的工具调用；`arguments` 是模型生成的原始 JSON 文本。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolCall {
    /// 调用 id（同时作为审批票据的工具调用主键）。
    pub id: String,
    /// 工具名。
    pub name: String,
    /// 原始 JSON 参数（运行时要求它是 JSON 对象文本）。
    pub arguments: String,
}

impl ToolCall {
    /// 用调用 id、工具名与原始 JSON 参数构造。
    pub fn new(
        id: impl Into<String>,
        name: impl Into<String>,
        arguments: impl Into<String>,
    ) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            arguments: arguments.into(),
        }
    }
}

/// Token 用量；[`Usage::default`] 为 0。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Usage {
    /// 输入 token 数。
    pub input_tokens: u64,
    /// 输出 token 数。
    pub output_tokens: u64,
}

/// 发给 Provider 的一条消息。
#[derive(Debug, Clone, PartialEq)]
pub enum ProviderMessage {
    /// 系统提示。
    System(String),
    /// 用户输入。
    User(String),
    /// 模型输出（文本和/或工具调用）。
    Assistant {
        /// 文本内容，可能为空串。
        content: String,
        /// 本步模型请求的工具调用。
        tool_calls: Vec<ToolCall>,
    },
    /// 工具执行结果（拒绝或失败时 `is_error` 为真）。
    Tool {
        /// 对应的工具调用 id。
        tool_call_id: String,
        /// 模型可见的结果文本。
        content: String,
        /// 结果是否为错误。
        is_error: bool,
    },
}

/// 一次模型调用的请求。
#[derive(Debug, Clone, PartialEq)]
pub struct ProviderRequest {
    /// 完整对话（历史、本轮用户消息与本回合已追加的助手/工具消息）。
    pub messages: Vec<ProviderMessage>,
    /// 可用工具定义，按工具名稳定排序。
    pub tools: Vec<ToolDefinition>,
}

/// Provider 流式事件。
#[derive(Debug, Clone, PartialEq)]
pub enum ProviderEvent {
    /// 文本增量。
    TextDelta(String),
    /// 思考/推理增量：展示模型的思考过程，不属于最终回复正文。
    ///
    /// 与 [`ProviderEvent::TextDelta`] 一样按流到达顺序逐段追加，但不得并入最终
    /// assistant 消息的 `content`。Provider 不暴露思考过程时不会产出此事件；
    /// [`MockProvider`] 的脚本可直接用 `ProviderEvent::ThinkingDelta(...)` 构造。
    ThinkingDelta(String),
    /// 一个完整的工具调用。
    ToolCall(ToolCall),
    /// 本次模型调用正常结束；流在此之后不再被读取。
    Finished {
        /// 模型给出的结束原因（如 `stop`）。
        finish_reason: Option<String>,
        /// 本次调用的用量。
        usage: Usage,
    },
    /// 本次模型调用失败；流应在此结束。
    Failed(ProviderError),
}

/// Provider 失败。
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("{message}")]
pub struct ProviderError {
    /// 供人阅读的失败文案。
    pub message: String,
    /// 稳定错误码；`None` 时由 [`ProviderError::code`] 取默认值。
    pub code: Option<String>,
    /// 重试同一请求是否可能成功。
    pub retryable: bool,
    /// 上游 HTTP 状态码；仅当失败来自非 2xx 响应时存在，便于上层做稳定分类。
    pub http_status: Option<u16>,
}

impl ProviderError {
    /// 用失败文案构造（默认错误码 [`config::CODE_PROVIDER_ERROR`]、不可重试）。
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            code: None,
            retryable: false,
            http_status: None,
        }
    }

    /// 设置稳定错误码。
    pub fn with_code(mut self, code: impl Into<String>) -> Self {
        self.code = Some(code.into());
        self
    }

    /// 设置是否可重试。
    pub fn with_retryable(mut self, retryable: bool) -> Self {
        self.retryable = retryable;
        self
    }

    /// 记录上游 HTTP 状态码（仅用于稳定分类，不改变错误文案）。
    pub fn with_http_status(mut self, status: u16) -> Self {
        self.http_status = Some(status);
        self
    }

    /// 生效的错误码。
    pub fn code(&self) -> &str {
        self.code.as_deref().unwrap_or(config::CODE_PROVIDER_ERROR)
    }
}

/// Provider 的只读、无密钥描述，可安全返回给 UI。
///
/// 该结构不包含 API key、Authorization 头或带路径/query 的完整端点；`endpoint_origin`
/// 只保留 scheme、host 与 port，用于让用户确认自己配置的是哪一个服务端。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderInfo {
    /// Provider 家族，例如 `openai_compatible` / `mock` / `unknown`。
    pub provider_type: &'static str,
    /// 协议，例如 `openai_chat_completions` / `mock` / `unknown`。
    pub protocol: &'static str,
    /// 配置的模型名；未知时为 `None`。
    pub model: Option<String>,
    /// 是否已配置凭据（仅布尔值，绝不包含凭据本身）。
    pub credentials_configured: bool,
    /// 端点 origin（`scheme://host[:port]`）；不含 userinfo、路径、query 或 fragment。
    pub endpoint_origin: Option<String>,
    /// 是否支持真实探活。测试脚本 Provider 为 `false`，以免把脚本事件当真实连接。
    pub probe_supported: bool,
}

impl ProviderInfo {
    /// 自定义 Provider 未提供描述时的安全默认值：未知且不可探测。
    pub fn unknown() -> Self {
        Self {
            provider_type: config::PROVIDER_TYPE_UNKNOWN,
            protocol: config::PROVIDER_PROTOCOL_UNKNOWN,
            model: None,
            credentials_configured: false,
            endpoint_origin: None,
            probe_supported: false,
        }
    }
}

/// 一次探活的状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderProbeStatus {
    /// 真实请求成功（收到上游流事件）。
    Ok,
    /// 真实请求失败；具体分类见 [`ProviderProbeReport::code`]。
    Failed,
    /// 当前 Provider 不支持安全探测；不是成功，也不是连接失败。
    Unsupported,
}

impl ProviderProbeStatus {
    /// 稳定字符串，用于跨层 DTO。
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ok => config::PROBE_CODE_OK,
            Self::Failed => "failed",
            Self::Unsupported => "unsupported",
        }
    }
}

/// 一次真实连通性探测的结果。
///
/// 结果只包含稳定状态、分类码、布尔重试标记、可选上游 HTTP 状态、耗时与模型名；
/// **不包含**上游错误文案、请求头、密钥或完整端点，因此可安全地经 gateway 返回给 UI。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderProbeReport {
    /// 探活状态。
    pub status: ProviderProbeStatus,
    /// 稳定结果码（成功为 `ok`，失败时见 [`config`] 的 `PROBE_CODE_*`）。
    pub code: &'static str,
    /// 同样的请求之后重试是否可能成功。
    pub retryable: bool,
    /// 上游 HTTP 状态码（仅非 2xx 失败时存在）。
    pub http_status: Option<u16>,
    /// 从发起请求到收到首个流事件（或失败）的耗时，毫秒。
    pub latency_ms: u64,
    /// 被探测的模型名。
    pub model: Option<String>,
}

impl ProviderProbeReport {
    /// 真实请求成功。
    pub fn ok(model: Option<String>, latency_ms: u64) -> Self {
        Self {
            status: ProviderProbeStatus::Ok,
            code: config::PROBE_CODE_OK,
            retryable: false,
            http_status: None,
            latency_ms,
            model,
        }
    }

    /// Provider 不支持安全探测。
    pub fn unsupported(model: Option<String>) -> Self {
        Self {
            status: ProviderProbeStatus::Unsupported,
            code: config::PROBE_CODE_UNSUPPORTED,
            retryable: false,
            http_status: None,
            latency_ms: 0,
            model,
        }
    }

    /// 由 Provider 错误生成分类结果。
    pub fn failed(error: &ProviderError, model: Option<String>, latency_ms: u64) -> Self {
        Self {
            status: ProviderProbeStatus::Failed,
            code: probe_code_for_error(error),
            retryable: error.retryable,
            http_status: error.http_status,
            latency_ms,
            model,
        }
    }

    /// 等待对方超时（由调用方/网关施加的整体超时）。
    pub fn timeout(model: Option<String>, latency_ms: u64) -> Self {
        Self {
            status: ProviderProbeStatus::Failed,
            code: config::PROBE_CODE_TIMEOUT,
            retryable: true,
            http_status: None,
            latency_ms,
            model,
        }
    }

    /// 上游在未给出失败事件的情况下结束，按不完整响应处理。
    pub fn invalid_response(model: Option<String>, latency_ms: u64) -> Self {
        Self {
            status: ProviderProbeStatus::Failed,
            code: config::PROBE_CODE_INVALID_RESPONSE,
            retryable: false,
            http_status: None,
            latency_ms,
            model,
        }
    }

    /// 本地配置/凭据导致无法发起真实请求（尚未访问上游）；使用稳定的分类码。
    pub fn failed_code(code: &'static str, model: Option<String>, latency_ms: u64) -> Self {
        Self {
            status: ProviderProbeStatus::Failed,
            code,
            retryable: false,
            http_status: None,
            latency_ms,
            model,
        }
    }
}

/// 把 [`ProviderError`] 映射为稳定的探测结果码。
pub fn probe_code_for_error(error: &ProviderError) -> &'static str {
    match error.code() {
        config::CODE_PROVIDER_HTTP_STATUS => match error.http_status {
            Some(401) => config::PROBE_CODE_UPSTREAM_UNAUTHORIZED,
            Some(403) => config::PROBE_CODE_UPSTREAM_FORBIDDEN,
            Some(404) => config::PROBE_CODE_UPSTREAM_NOT_FOUND,
            Some(400 | 422) => config::PROBE_CODE_UPSTREAM_BAD_REQUEST,
            Some(429) => config::PROBE_CODE_UPSTREAM_RATE_LIMITED,
            Some(500..=599) => config::PROBE_CODE_UPSTREAM_SERVER_ERROR,
            _ => config::PROBE_CODE_UPSTREAM_STATUS,
        },
        config::CODE_PROVIDER_TIMEOUT => config::PROBE_CODE_TIMEOUT,
        config::CODE_PROVIDER_TRANSPORT => config::PROBE_CODE_TRANSPORT,
        config::CODE_PROVIDER_RESPONSE_INVALID | config::CODE_PROVIDER_STREAM_INCOMPLETE => {
            config::PROBE_CODE_INVALID_RESPONSE
        }
        config::CODE_PROVIDER_STREAM_ERROR => config::PROBE_CODE_STREAM_ERROR,
        config::CODE_PROVIDER_INVALID_CONFIG => config::PROBE_CODE_INVALID_CONFIG,
        _ => config::PROBE_CODE_PROVIDER_ERROR,
    }
}

/// Provider 探活 future。
pub type ProviderProbeFuture<'a> = Pin<Box<dyn Future<Output = ProviderProbeReport> + Send + 'a>>;

/// Provider 输出流；运行时读取到 [`ProviderEvent::Finished`] 或 [`ProviderEvent::Failed`] 为止。
pub type ProviderStream = Pin<Box<dyn Stream<Item = ProviderEvent> + Send + 'static>>;

/// 打开一次流的结果；允许在建流阶段就失败（例如鉴权或网络错误）。
pub type ProviderFuture<'a> =
    Pin<Box<dyn Future<Output = Result<ProviderStream, ProviderError>> + Send + 'a>>;

/// 流式模型 Provider。
pub trait Provider: Send + Sync {
    /// 打开一次模型调用；`request` 归 Provider 所有，返回的流必须独立于它。
    fn stream(&self, request: ProviderRequest) -> ProviderFuture<'_>;

    /// 返回可安全展示的 Provider 描述；自定义实现默认是“未知且不可探测”。
    fn info(&self) -> ProviderInfo {
        ProviderInfo::unknown()
    }

    /// 对 Provider 做一次最小真实探活（例如一条极短的 Chat Completions 请求）。
    ///
    /// 默认实现明确返回 [`ProviderProbeStatus::Unsupported`]，绝不伪造成功；只有掌握真实
    /// 传输细节的实现（如 [`crate::openai::OpenAiCompatibleProvider`]）才覆盖它。
    fn probe(&self) -> ProviderProbeFuture<'_> {
        let model = self.info().model;
        Box::pin(async move { ProviderProbeReport::unsupported(model) })
    }
}

/// [`MockProvider`] 的一步脚本：`Ok(events)` 为本次调用依次产出的事件，`Err` 为建流失败。
pub type MockStep = Result<Vec<ProviderEvent>, ProviderError>;

/// 确定性、无网络、按调用顺序消费脚本步骤的 Provider。
pub struct MockProvider {
    steps: Mutex<VecDeque<MockStep>>,
    requests: Mutex<Vec<ProviderRequest>>,
}

impl MockProvider {
    /// 用脚本步骤构造；每次 [`Provider::stream`] 消费队首一步并记录收到的请求。
    ///
    /// 脚本耗尽后的调用会以 [`config::ERR_MOCK_SCRIPT_EXHAUSTED`] 失败。
    pub fn new(steps: impl IntoIterator<Item = MockStep>) -> Self {
        Self {
            steps: Mutex::new(steps.into_iter().collect()),
            requests: Mutex::new(Vec::new()),
        }
    }

    /// 已收到请求的快照（按调用顺序）。
    pub fn recorded_requests(&self) -> Vec<ProviderRequest> {
        self.requests
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }
}

impl Provider for MockProvider {
    fn stream(&self, request: ProviderRequest) -> ProviderFuture<'_> {
        self.requests
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(request);
        let step = self
            .steps
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .pop_front();
        Box::pin(async move {
            match step {
                Some(Ok(events)) => {
                    Ok(Box::pin(futures_util::stream::iter(events)) as ProviderStream)
                }
                Some(Err(error)) => Err(error),
                None => Err(ProviderError::new(config::ERR_MOCK_SCRIPT_EXHAUSTED)),
            }
        })
    }

    fn info(&self) -> ProviderInfo {
        ProviderInfo {
            provider_type: config::PROVIDER_TYPE_MOCK,
            protocol: config::PROVIDER_PROTOCOL_MOCK,
            model: None,
            credentials_configured: false,
            endpoint_origin: None,
            probe_supported: false,
        }
    }
}
