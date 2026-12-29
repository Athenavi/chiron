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
}

impl ProviderError {
    /// 用失败文案构造（默认错误码 [`config::CODE_PROVIDER_ERROR`]、不可重试）。
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            code: None,
            retryable: false,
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

    /// 生效的错误码。
    pub fn code(&self) -> &str {
        self.code.as_deref().unwrap_or(config::CODE_PROVIDER_ERROR)
    }
}

/// Provider 输出流；运行时读取到 [`ProviderEvent::Finished`] 或 [`ProviderEvent::Failed`] 为止。
pub type ProviderStream = Pin<Box<dyn Stream<Item = ProviderEvent> + Send + 'static>>;

/// 打开一次流的结果；允许在建流阶段就失败（例如鉴权或网络错误）。
pub type ProviderFuture<'a> =
    Pin<Box<dyn Future<Output = Result<ProviderStream, ProviderError>> + Send + 'a>>;

/// 流式模型 Provider。
pub trait Provider: Send + Sync {
    /// 打开一次模型调用；`request` 归 Provider 所有，返回的流必须独立于它。
    fn stream(&self, request: ProviderRequest) -> ProviderFuture<'_>;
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
}
