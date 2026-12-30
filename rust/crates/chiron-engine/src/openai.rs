//! OpenAI-compatible Chat Completions 流式 Provider。
//!
//! 只实现 Chat Completions 的 SSE 流式子集：
//!
//! - 请求：`POST {base_url}/chat/completions`，Bearer 鉴权，`stream: true`，默认附带
//!   `stream_options: {"include_usage": true}`（可用
//!   [`OpenAiCompatibleConfig::include_usage`] 关闭）；
//! - 响应：逐帧解析 `data:` JSON，产出文本增量、完整工具调用、结束原因与用量；
//! - 思考：读取 `choices[0].delta.reasoning_content`（首选）与 `reasoning`（回退），
//!   产出 [`ProviderEvent::ThinkingDelta`]：优先 `reasoning_content`，仅当前者缺失、为
//!   `null` 或空串时使用 `reasoning`；两个字段都只接受 string/null，类型不符按
//!   `provider_response_invalid` 失败，空串忽略。同一 delta 同时有思考与正文时固定先发
//!   思考、再发正文，思考不会混入正文；
//! - 失败：建流前（配置、网络、非 2xx）以 `Err(`[`ProviderError`]`)` 返回；建流后的协议、
//!   解析或中断错误以 [`ProviderEvent::Failed`] 发出；
//! - 取消：返回的流不启动后台任务，调用方丢弃流即取消，底层连接随 `reqwest` 响应体一起释放。
//!
//! 局限：不支持 Anthropic Messages / OpenAI Responses API、非 Bearer 鉴权（如 Azure 的
//! `api-key`）、多 choice 合并、非 function 工具；除上述思考字段外的未知扩展字段按
//! forward-compat 忽略。

use std::collections::{BTreeMap, VecDeque};
use std::fmt;
use std::pin::Pin;
use std::time::{Duration, Instant};

use futures_util::{Stream, StreamExt, stream};
use reqwest::header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE, HeaderValue};
use serde_json::{Map, Value, json};

use crate::approval::truncate_utf8_to;
use crate::config;
use crate::provider::{
    Provider, ProviderError, ProviderEvent, ProviderFuture, ProviderInfo, ProviderMessage,
    ProviderProbeFuture, ProviderProbeReport, ProviderRequest, ProviderStream, ToolCall, Usage,
};
use crate::sse::{SseFrame, SseParser};
use crate::tool::ToolDefinition;

/// API key 包装：`Debug` 永远只输出占位符，避免配置或 Provider 的调试输出泄露密钥。
///
/// 故意不实现 `Display` / `Serialize`；只有 Provider 在发请求时把它编码进
/// `Authorization: Bearer ...` 请求头。
#[derive(Clone, PartialEq, Eq)]
pub struct ApiKey(String);

impl ApiKey {
    /// 包装一个 API key；空串表示不发送 `Authorization` 头（适用于无需鉴权的本地服务）。
    pub fn new(key: impl Into<String>) -> Self {
        Self(key.into())
    }

    /// 是否为空（空 key 不发送鉴权头）。
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub(crate) fn secret(&self) -> &str {
        &self.0
    }
}

impl From<String> for ApiKey {
    fn from(key: String) -> Self {
        Self(key)
    }
}

impl From<&str> for ApiKey {
    fn from(key: &str) -> Self {
        Self(key.to_owned())
    }
}

impl fmt::Debug for ApiKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("ApiKey")
            .field(&config::REDACTED_VALUE)
            .finish()
    }
}

/// OpenAI-compatible Chat Completions 连接配置。
///
/// 全部字段公开；推荐用 [`OpenAiCompatibleConfig::new`] 取默认值，再用 `with_*` 覆盖。
/// `Debug` 输出中的 `api_key` 永远是占位符。
#[derive(Debug, Clone)]
pub struct OpenAiCompatibleConfig {
    /// API 基地址（例如 `https://api.openai.com/v1`）。必须为 http/https，不含 query、
    /// fragment 或内嵌凭据；末尾 `/` 无影响。若已以 `/chat/completions` 结尾则直接作为端点。
    pub base_url: String,
    /// 模型名（非空）。
    pub model: String,
    /// API key；只用于 `Authorization: Bearer <key>` 请求头。
    pub api_key: ApiKey,
    /// TCP/TLS 建连超时（仅自建 HTTP 客户端时生效）。
    pub connect_timeout: Duration,
    /// 等待响应头的超时；不限制流式正文的总时长。
    pub response_timeout: Duration,
    /// 流式正文相邻两个数据块之间的最大空闲时间。
    pub idle_timeout: Duration,
    /// 连接池空闲连接存活时间（仅自建 HTTP 客户端时生效）。
    pub pool_idle_timeout: Duration,
    /// 每个 host 的最大空闲连接数（仅自建 HTTP 客户端时生效）。
    pub pool_max_idle_per_host: usize,
    /// 是否在请求里发送 `stream_options: {"include_usage": true}` 以请求用量块。
    ///
    /// 部分兼容服务不认识该字段；设为 `false` 可关闭，此时只有服务端主动下发 `usage`
    /// 才会进入 [`ProviderEvent::Finished`]。
    pub include_usage: bool,
}

impl OpenAiCompatibleConfig {
    /// 用默认超时、连接池参数与 `include_usage = true` 构造配置（不校验）。
    pub fn new(
        base_url: impl Into<String>,
        model: impl Into<String>,
        api_key: impl Into<ApiKey>,
    ) -> Self {
        Self {
            base_url: base_url.into(),
            model: model.into(),
            api_key: api_key.into(),
            connect_timeout: Duration::from_millis(config::OPENAI_CONNECT_TIMEOUT_MS),
            response_timeout: Duration::from_millis(config::OPENAI_RESPONSE_TIMEOUT_MS),
            idle_timeout: Duration::from_millis(config::OPENAI_IDLE_TIMEOUT_MS),
            pool_idle_timeout: Duration::from_millis(config::OPENAI_POOL_IDLE_TIMEOUT_MS),
            pool_max_idle_per_host: config::OPENAI_POOL_MAX_IDLE_PER_HOST,
            include_usage: true,
        }
    }

    /// 替换基地址。
    pub fn with_base_url(mut self, base_url: impl Into<String>) -> Self {
        self.base_url = base_url.into();
        self
    }

    /// 替换模型名。
    pub fn with_model(mut self, model: impl Into<String>) -> Self {
        self.model = model.into();
        self
    }

    /// 替换 API key。
    pub fn with_api_key(mut self, api_key: impl Into<ApiKey>) -> Self {
        self.api_key = api_key.into();
        self
    }

    /// 设置建连超时。
    pub fn with_connect_timeout(mut self, timeout: Duration) -> Self {
        self.connect_timeout = timeout;
        self
    }

    /// 设置等待响应头的超时。
    pub fn with_response_timeout(mut self, timeout: Duration) -> Self {
        self.response_timeout = timeout;
        self
    }

    /// 设置流式正文的空闲超时。
    pub fn with_idle_timeout(mut self, timeout: Duration) -> Self {
        self.idle_timeout = timeout;
        self
    }

    /// 设置连接池空闲连接存活时间。
    pub fn with_pool_idle_timeout(mut self, timeout: Duration) -> Self {
        self.pool_idle_timeout = timeout;
        self
    }

    /// 设置每个 host 的最大空闲连接数。
    pub fn with_pool_max_idle_per_host(mut self, max: usize) -> Self {
        self.pool_max_idle_per_host = max;
        self
    }

    /// 设置是否请求服务端下发用量块。
    pub fn with_include_usage(mut self, include_usage: bool) -> Self {
        self.include_usage = include_usage;
        self
    }

    /// 拼出完整端点 URL（不校验）；`base_url` 末尾的 `/` 会被规整掉。
    pub fn endpoint(&self) -> String {
        chat_completions_endpoint(&self.base_url)
    }

    /// 校验配置；失败返回 [`ProviderError`]（错误码
    /// [`config::CODE_PROVIDER_INVALID_CONFIG`]，不可重试）。
    pub fn validate(&self) -> Result<(), ProviderError> {
        let base = self.base_url.trim();
        if base.is_empty() {
            return Err(invalid_config("base_url must not be empty"));
        }
        let url = reqwest::Url::parse(base)
            .map_err(|err| invalid_config(format!("base_url is not a valid URL: {err}")))?;
        if url.scheme() != "http" && url.scheme() != "https" {
            return Err(invalid_config("base_url must use http:// or https://"));
        }
        if url.host_str().is_none() {
            return Err(invalid_config("base_url must contain a host"));
        }
        if !url.username().is_empty() || url.password().is_some() {
            return Err(invalid_config("base_url must not embed credentials"));
        }
        if url.query().is_some() {
            return Err(invalid_config(
                "base_url must not contain a query string (Azure api-version is unsupported)",
            ));
        }
        if url.fragment().is_some() {
            return Err(invalid_config("base_url must not contain a fragment"));
        }
        if self.model.trim().is_empty() {
            return Err(invalid_config("model must not be empty"));
        }
        if self.connect_timeout.is_zero() {
            return Err(invalid_config("connect_timeout must be greater than zero"));
        }
        if self.response_timeout.is_zero() {
            return Err(invalid_config("response_timeout must be greater than zero"));
        }
        if self.idle_timeout.is_zero() {
            return Err(invalid_config("idle_timeout must be greater than zero"));
        }
        if self.pool_idle_timeout.is_zero() {
            return Err(invalid_config(
                "pool_idle_timeout must be greater than zero",
            ));
        }
        if self.pool_max_idle_per_host == 0 {
            return Err(invalid_config(
                "pool_max_idle_per_host must be greater than zero",
            ));
        }
        if !self.api_key.is_empty() {
            HeaderValue::from_str(&format!("Bearer {}", self.api_key.secret()))
                .map_err(|_| invalid_config("api_key cannot be encoded as an HTTP header value"))?;
        }
        Ok(())
    }
}

/// 基于 `reqwest` + [`SseParser`] 的 OpenAI-compatible Chat Completions 流式 Provider。
///
/// 实现 [`Provider`]；构造时校验配置并固定端点与鉴权头。需要 tokio 运行时上下文来构建或
/// 使用底层 HTTP 客户端。
pub struct OpenAiCompatibleProvider {
    config: OpenAiCompatibleConfig,
    http: reqwest::Client,
    endpoint: String,
    auth: Option<HeaderValue>,
}

impl OpenAiCompatibleProvider {
    /// 校验配置并自建 HTTP 客户端。
    ///
    /// 自建客户端会启用给定的建连超时与连接池参数，并**禁用重定向**，避免把
    /// `Authorization` 头转发到别的源；非 2xx（含 3xx）响应按 HTTP 状态错误处理。
    pub fn new(config: OpenAiCompatibleConfig) -> Result<Self, ProviderError> {
        config.validate()?;
        let http = reqwest::Client::builder()
            .connect_timeout(config.connect_timeout)
            .pool_idle_timeout(config.pool_idle_timeout)
            .pool_max_idle_per_host(config.pool_max_idle_per_host)
            .redirect(reqwest::redirect::Policy::none())
            .user_agent(config::OPENAI_USER_AGENT)
            .build()
            .map_err(|err| invalid_config(format!("failed to build HTTP client: {err}")))?;
        Self::with_client(config, http)
    }

    /// 用调用方已构建的 `reqwest::Client` 构造（便于复用连接池或注入测试/代理配置）。
    ///
    /// 配置仍会被校验；客户端自身的超时、重定向与连接池策略由调用方负责。响应头超时和
    /// 流空闲超时始终按 [`OpenAiCompatibleConfig`] 执行。
    pub fn with_client(
        config: OpenAiCompatibleConfig,
        client: reqwest::Client,
    ) -> Result<Self, ProviderError> {
        config.validate()?;
        let endpoint = config.endpoint();
        let auth = bearer_header(&config.api_key)?;
        Ok(Self {
            config,
            http: client,
            endpoint,
            auth,
        })
    }

    /// 当前生效的配置。
    pub fn config(&self) -> &OpenAiCompatibleConfig {
        &self.config
    }

    /// 最终请求的 Chat Completions 端点。
    pub fn endpoint(&self) -> &str {
        &self.endpoint
    }
}

impl fmt::Debug for OpenAiCompatibleProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OpenAiCompatibleProvider")
            .field("endpoint", &self.endpoint)
            .field("model", &self.config.model)
            .field("api_key", &self.config.api_key)
            .field("connect_timeout", &self.config.connect_timeout)
            .field("response_timeout", &self.config.response_timeout)
            .field("idle_timeout", &self.config.idle_timeout)
            .field("pool_idle_timeout", &self.config.pool_idle_timeout)
            .field(
                "pool_max_idle_per_host",
                &self.config.pool_max_idle_per_host,
            )
            .field("include_usage", &self.config.include_usage)
            .finish_non_exhaustive()
    }
}

impl Provider for OpenAiCompatibleProvider {
    fn stream(&self, request: ProviderRequest) -> ProviderFuture<'_> {
        let http = self.http.clone();
        let endpoint = self.endpoint.clone();
        let auth = self.auth.clone();
        let model = self.config.model.clone();
        let include_usage = self.config.include_usage;
        let response_timeout = self.config.response_timeout;
        let idle_timeout = self.config.idle_timeout;
        let api_key = self.config.api_key.clone();
        let body = build_request_body(&model, &request, include_usage);

        Box::pin(async move {
            let payload = serde_json::to_vec(&body)
                .map_err(|err| invalid_config(format!("failed to encode request body: {err}")))?;
            let mut builder = http
                .post(&endpoint)
                .header(CONTENT_TYPE, config::OPENAI_JSON_MEDIA_TYPE)
                .header(ACCEPT, config::SSE_MEDIA_TYPE)
                .body(payload);
            if let Some(auth) = auth {
                builder = builder.header(AUTHORIZATION, auth);
            }

            let response = match tokio::time::timeout(response_timeout, builder.send()).await {
                Ok(Ok(response)) => response,
                Ok(Err(err)) => return Err(transport_error(&err, &api_key)),
                Err(_) => return Err(timeout_error("response headers", response_timeout)),
            };

            let status = response.status();
            if !status.is_success() {
                let retryable = is_retryable_status(status.as_u16());
                let mut message = format!(
                    "{}: status {}",
                    config::ERR_PROVIDER_HTTP_STATUS,
                    status.as_u16()
                );
                if let Some(detail) = read_error_detail(response, &api_key).await {
                    message.push_str(": ");
                    message.push_str(&detail);
                }
                return Err(
                    error_with(config::CODE_PROVIDER_HTTP_STATUS, message, retryable)
                        .with_http_status(status.as_u16()),
                );
            }

            Ok(provider_stream(response, idle_timeout, api_key))
        })
    }

    fn info(&self) -> ProviderInfo {
        ProviderInfo {
            provider_type: config::PROVIDER_TYPE_OPENAI_COMPATIBLE,
            protocol: config::PROVIDER_PROTOCOL_OPENAI_CHAT_COMPLETIONS,
            model: Some(self.config.model.clone()),
            credentials_configured: !self.config.api_key.is_empty(),
            endpoint_origin: endpoint_origin(&self.config.base_url),
            probe_supported: true,
        }
    }

    fn probe(&self) -> ProviderProbeFuture<'_> {
        let model = self.config.model.clone();
        Box::pin(async move {
            let started = Instant::now();
            let elapsed = || u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
            // 与真实回合走完全相同的 `stream` 路径：POST {base}/chat/completions、Bearer
            // 鉴权、SSE 解析与错误映射。提示语要求只回一个词，读到首个流事件即成功并丢弃
            // 响应流（关闭连接），不等待完整生成。
            let request = ProviderRequest {
                messages: vec![ProviderMessage::User(
                    config::OPENAI_PROBE_PROMPT.to_owned(),
                )],
                tools: Vec::new(),
            };
            let mut stream = match self.stream(request).await {
                Ok(stream) => stream,
                Err(error) => {
                    return ProviderProbeReport::failed(&error, Some(model), elapsed());
                }
            };
            match stream.next().await {
                Some(ProviderEvent::Failed(error)) => {
                    ProviderProbeReport::failed(&error, Some(model), elapsed())
                }
                Some(_) => ProviderProbeReport::ok(Some(model), elapsed()),
                None => ProviderProbeReport::invalid_response(Some(model), elapsed()),
            }
        })
    }
}

/// 响应体字节流（拷贝成 `Vec<u8>`，避免直接依赖 `bytes` crate）。
type BodyStream = Pin<Box<dyn Stream<Item = Result<Vec<u8>, reqwest::Error>> + Send + 'static>>;

/// 把一个成功的流式响应包装成 [`ProviderStream`]；不启动后台任务，丢弃即取消。
fn provider_stream(
    response: reqwest::Response,
    idle_timeout: Duration,
    api_key: ApiKey,
) -> ProviderStream {
    let body: BodyStream = Box::pin(
        response
            .bytes_stream()
            .map(|chunk| chunk.map(|bytes| bytes.to_vec())),
    );
    let state = CompletionState {
        body,
        parser: SseParser::new(),
        frames: VecDeque::new(),
        events: VecDeque::new(),
        tool_calls: BTreeMap::new(),
        finish_reason: None,
        usage: Usage::default(),
        idle_timeout,
        api_key,
        eof: false,
        finished: false,
    };
    Box::pin(stream::unfold(state, next_event))
}

struct CompletionState {
    body: BodyStream,
    parser: SseParser,
    frames: VecDeque<SseFrame>,
    events: VecDeque<ProviderEvent>,
    tool_calls: BTreeMap<u64, PartialToolCall>,
    finish_reason: Option<String>,
    usage: Usage,
    idle_timeout: Duration,
    api_key: ApiKey,
    eof: bool,
    finished: bool,
}

impl CompletionState {
    fn handle_frame(&mut self, frame: SseFrame) {
        let data = frame.data;
        if data.trim() == config::OPENAI_SSE_DONE {
            self.finish();
            return;
        }
        match parse_chunk(&data, &self.api_key) {
            Ok(chunk) => self.apply_chunk(chunk),
            Err(error) => self.fail(error),
        }
    }

    fn apply_chunk(&mut self, chunk: ParsedChunk) {
        // 固定顺序：同一 delta 同时携带思考与正文时先发思考、再发正文。
        if let Some(thinking) = chunk.thinking {
            self.events
                .push_back(ProviderEvent::ThinkingDelta(thinking));
        }
        if let Some(content) = chunk.content {
            self.events.push_back(ProviderEvent::TextDelta(content));
        }
        for delta in chunk.tool_calls {
            self.tool_calls.entry(delta.index).or_default().apply(delta);
        }
        if let Some(reason) = chunk.finish_reason {
            self.finish_reason = Some(reason);
        }
        if let Some(usage) = chunk.usage {
            self.usage = usage;
        }
    }

    /// 流正常终结：按 `index` 顺序发出完整工具调用，然后发出 [`ProviderEvent::Finished`]。
    fn finish(&mut self) {
        let partials = std::mem::take(&mut self.tool_calls);
        let mut calls = Vec::with_capacity(partials.len());
        for (index, partial) in partials {
            match partial.finish(index) {
                Ok(call) => calls.push(call),
                Err(error) => {
                    self.fail(error);
                    return;
                }
            }
        }
        for call in calls {
            self.events.push_back(ProviderEvent::ToolCall(call));
        }
        self.events.push_back(ProviderEvent::Finished {
            finish_reason: self.finish_reason.clone(),
            usage: self.usage,
        });
        self.finished = true;
    }

    fn fail(&mut self, error: ProviderError) {
        self.events.push_back(ProviderEvent::Failed(error));
        self.finished = true;
    }

    /// 对端关闭：见过 `finish_reason` 才能在缺少 `[DONE]` 时视为正常结束；否则是流提前中断。
    fn handle_eof(&mut self) {
        if self.finish_reason.is_some() {
            self.finish();
        } else {
            self.fail(error_with(
                config::CODE_PROVIDER_STREAM_INCOMPLETE,
                config::ERR_PROVIDER_STREAM_INCOMPLETE,
                true,
            ));
        }
    }
}

/// 从状态机里取下一个事件；事件队列为空时继续读响应体，直到产出事件或流结束。
async fn next_event(mut state: CompletionState) -> Option<(ProviderEvent, CompletionState)> {
    loop {
        if let Some(event) = state.events.pop_front() {
            return Some((event, state));
        }
        if state.finished {
            return None;
        }
        if let Some(frame) = state.frames.pop_front() {
            state.handle_frame(frame);
            continue;
        }
        if state.eof {
            state.handle_eof();
            continue;
        }

        match tokio::time::timeout(state.idle_timeout, state.body.next()).await {
            Ok(Some(Ok(chunk))) => match state.parser.push(&chunk) {
                Ok(frames) => state.frames.extend(frames),
                Err(err) => {
                    state.fail(invalid_response(format!(
                        "{}: {err}",
                        config::ERR_PROVIDER_SSE_PARSE
                    )));
                }
            },
            Ok(Some(Err(err))) => {
                let error = transport_error(&err, &state.api_key);
                state.fail(error);
            }
            Ok(None) => state.eof = true,
            Err(_) => {
                let error = timeout_error("the next stream chunk", state.idle_timeout);
                state.fail(error);
            }
        }
    }
}

/// 已解析并校验过的一个 SSE 数据块。
struct ParsedChunk {
    thinking: Option<String>,
    content: Option<String>,
    tool_calls: Vec<ToolCallDelta>,
    finish_reason: Option<String>,
    usage: Option<Usage>,
}

/// 一个 `delta.tool_calls` 分片。
struct ToolCallDelta {
    index: u64,
    id: Option<String>,
    name: Option<String>,
    arguments: Option<String>,
}

/// 按 index 累积中的工具调用。
#[derive(Default)]
struct PartialToolCall {
    id: String,
    name: String,
    arguments: String,
}

impl PartialToolCall {
    fn apply(&mut self, delta: ToolCallDelta) {
        if let Some(id) = delta.id
            && !id.is_empty()
        {
            if self.id.is_empty() {
                self.id = id;
            } else if self.id != id {
                // 分片拼接；重复下发完整 id 的兼容服务不会把 id 拼重。
                self.id.push_str(&id);
            }
        }
        if let Some(name) = delta.name
            && !name.is_empty()
            && self.name != name
        {
            self.name.push_str(&name);
        }
        if let Some(arguments) = delta.arguments {
            self.arguments.push_str(&arguments);
        }
    }

    fn finish(self, index: u64) -> Result<ToolCall, ProviderError> {
        if self.id.is_empty() {
            return Err(invalid_response(format!(
                "{}: tool call at index {index} is missing an id",
                config::ERR_PROVIDER_TOOL_CALL_INVALID
            )));
        }
        if self.name.is_empty() {
            return Err(invalid_response(format!(
                "{}: tool call at index {index} is missing a function name",
                config::ERR_PROVIDER_TOOL_CALL_INVALID
            )));
        }
        let arguments = if self.arguments.is_empty() {
            config::OPENAI_EMPTY_TOOL_ARGUMENTS.to_owned()
        } else {
            self.arguments
        };
        Ok(ToolCall::new(self.id, self.name, arguments))
    }
}

/// 解析一条 SSE `data`（`[DONE]` 由调用方处理）；整块先校验再应用，避免半截状态被消费。
fn parse_chunk(data: &str, api_key: &ApiKey) -> Result<ParsedChunk, ProviderError> {
    let value: Value = serde_json::from_str(data).map_err(|err| {
        invalid_response(format!(
            "{}: {err}: {}",
            config::ERR_PROVIDER_RESPONSE_JSON,
            safe_snippet(data, api_key)
        ))
    })?;
    let object = value
        .as_object()
        .ok_or_else(|| invalid_response("chunk must be a JSON object"))?;

    if let Some(error) = object.get("error").filter(|value| !value.is_null()) {
        return Err(stream_error(error, api_key));
    }

    let choices = object
        .get("choices")
        .ok_or_else(|| invalid_response(config::ERR_PROVIDER_MISSING_CHOICES))?
        .as_array()
        .ok_or_else(|| invalid_response("choices must be an array"))?;

    let usage = match object.get("usage") {
        None | Some(Value::Null) => None,
        Some(Value::Object(usage)) => Some(parse_usage(usage)?),
        Some(_) => return Err(invalid_response("usage must be an object or null")),
    };

    let mut parsed = ParsedChunk {
        thinking: None,
        content: None,
        tool_calls: Vec::new(),
        finish_reason: None,
        usage,
    };

    // 请求不带 n，只支持 choice 0；多 choice 响应只消费第一个。
    let Some(choice) = choices.first() else {
        return Ok(parsed);
    };
    let choice = choice
        .as_object()
        .ok_or_else(|| invalid_response("choice must be an object"))?;

    if let Some(reason) = choice.get("finish_reason") {
        match reason {
            Value::Null => {}
            Value::String(reason) if reason.is_empty() => {}
            Value::String(reason) => parsed.finish_reason = Some(reason.clone()),
            _ => return Err(invalid_response("finish_reason must be a string or null")),
        }
    }

    // 部分兼容服务在结束块里省略 delta；缺失或 null 都按“没有增量”处理。
    if let Some(delta) = choice.get("delta") {
        let delta = match delta {
            Value::Null => return Ok(parsed),
            Value::Object(delta) => delta,
            _ => return Err(invalid_response("delta must be an object or null")),
        };
        parsed.thinking = parse_reasoning_delta(delta)?;
        if let Some(content) = delta.get("content") {
            match content {
                Value::Null => {}
                Value::String(content) if content.is_empty() => {}
                Value::String(content) => parsed.content = Some(content.clone()),
                _ => return Err(invalid_response("delta.content must be a string or null")),
            }
        }
        if let Some(tool_calls) = delta.get("tool_calls") {
            match tool_calls {
                Value::Null => {}
                Value::Array(items) => {
                    for (position, item) in items.iter().enumerate() {
                        parsed
                            .tool_calls
                            .push(parse_tool_call_delta(item, position)?);
                    }
                }
                _ => {
                    return Err(invalid_response(
                        "delta.tool_calls must be an array or null",
                    ));
                }
            }
        }
    }

    Ok(parsed)
}

/// 读取一个 delta 里的思考增量：优先 `reasoning_content`，缺失、`null` 或空串时回退到
/// `reasoning`。两个已识别字段都必须为 string/null，否则按非法响应报错。
fn parse_reasoning_delta(delta: &Map<String, Value>) -> Result<Option<String>, ProviderError> {
    let primary = optional_string(delta.get("reasoning_content"), "reasoning_content")
        .map_err(|detail| invalid_response(format!("delta.{detail}")))?;
    let fallback = optional_string(delta.get("reasoning"), "reasoning")
        .map_err(|detail| invalid_response(format!("delta.{detail}")))?;
    Ok(primary
        .filter(|text| !text.is_empty())
        .or_else(|| fallback.filter(|text| !text.is_empty())))
}

fn parse_tool_call_delta(item: &Value, position: usize) -> Result<ToolCallDelta, ProviderError> {
    let invalid = |detail: String| {
        invalid_response(format!(
            "{}: {detail}",
            config::ERR_PROVIDER_TOOL_CALL_INVALID
        ))
    };
    let item = item
        .as_object()
        .ok_or_else(|| invalid("tool call entry must be an object".to_owned()))?;
    let index = match item.get("index") {
        None | Some(Value::Null) => position as u64,
        Some(index) => index
            .as_u64()
            .ok_or_else(|| invalid("tool call index must be a non-negative integer".to_owned()))?,
    };
    let function = match item.get("function") {
        None | Some(Value::Null) => None,
        Some(Value::Object(function)) => Some(function),
        Some(_) => return Err(invalid("function must be an object or null".to_owned())),
    };
    Ok(ToolCallDelta {
        index,
        id: optional_string(item.get("id"), "id").map_err(&invalid)?,
        name: optional_string(
            function.and_then(|function| function.get("name")),
            "function.name",
        )
        .map_err(&invalid)?,
        arguments: optional_string(
            function.and_then(|function| function.get("arguments")),
            "function.arguments",
        )
        .map_err(&invalid)?,
    })
}

fn optional_string(value: Option<&Value>, field: &str) -> Result<Option<String>, String> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => Ok(Some(text.clone())),
        Some(_) => Err(format!("{field} must be a string or null")),
    }
}

fn parse_usage(object: &Map<String, Value>) -> Result<Usage, ProviderError> {
    Ok(Usage {
        input_tokens: usage_tokens(object, ["prompt_tokens", "input_tokens"])?,
        output_tokens: usage_tokens(object, ["completion_tokens", "output_tokens"])?,
    })
}

fn usage_tokens(object: &Map<String, Value>, names: [&str; 2]) -> Result<u64, ProviderError> {
    for name in names {
        match object.get(name) {
            None | Some(Value::Null) => {}
            Some(value) => {
                return value.as_u64().ok_or_else(|| {
                    invalid_response(format!("usage.{name} must be a non-negative integer"))
                });
            }
        }
    }
    Ok(0)
}

/// 把 [`ProviderRequest`] 序列化成 Chat Completions 请求体。
///
/// `ProviderMessage::Tool` 的 `is_error` 在 Chat Completions 协议里没有对应字段，因此不发送
/// （运行时已把错误描述写进 `content`）。`tools` 为空时省略该字段。
fn build_request_body(model: &str, request: &ProviderRequest, include_usage: bool) -> Value {
    let messages: Vec<Value> = request.messages.iter().map(message_value).collect();
    let mut body = Map::new();
    body.insert("model".to_owned(), Value::String(model.to_owned()));
    body.insert("messages".to_owned(), Value::Array(messages));
    body.insert("stream".to_owned(), Value::Bool(true));
    if include_usage {
        body.insert(
            "stream_options".to_owned(),
            json!({ "include_usage": true }),
        );
    }
    if !request.tools.is_empty() {
        let tools: Vec<Value> = request.tools.iter().map(tool_value).collect();
        body.insert("tools".to_owned(), Value::Array(tools));
    }
    Value::Object(body)
}

fn message_value(message: &ProviderMessage) -> Value {
    match message {
        ProviderMessage::System(content) => json!({ "role": "system", "content": content }),
        ProviderMessage::User(content) => json!({ "role": "user", "content": content }),
        ProviderMessage::Assistant {
            content,
            tool_calls,
        } => {
            if tool_calls.is_empty() {
                json!({ "role": "assistant", "content": content })
            } else {
                let calls: Vec<Value> = tool_calls
                    .iter()
                    .map(|call| {
                        json!({
                            "id": &call.id,
                            "type": "function",
                            "function": {
                                "name": &call.name,
                                "arguments": &call.arguments,
                            },
                        })
                    })
                    .collect();
                json!({
                    "role": "assistant",
                    "content": content,
                    "tool_calls": calls,
                })
            }
        }
        ProviderMessage::Tool {
            tool_call_id,
            content,
            is_error: _,
        } => json!({
            "role": "tool",
            "tool_call_id": tool_call_id,
            "content": content,
        }),
    }
}

fn tool_value(tool: &ToolDefinition) -> Value {
    json!({
        "type": "function",
        "function": {
            "name": &tool.name,
            "description": &tool.description,
            "parameters": &tool.parameters,
        },
    })
}

fn bearer_header(api_key: &ApiKey) -> Result<Option<HeaderValue>, ProviderError> {
    if api_key.is_empty() {
        return Ok(None);
    }
    let mut value = HeaderValue::from_str(&format!("Bearer {}", api_key.secret()))
        .map_err(|_| invalid_config("api_key cannot be encoded as an HTTP header value"))?;
    value.set_sensitive(true);
    Ok(Some(value))
}

fn chat_completions_endpoint(base_url: &str) -> String {
    let trimmed = base_url.trim().trim_end_matches('/');
    if trimmed.ends_with(config::OPENAI_CHAT_COMPLETIONS_PATH) {
        trimmed.to_owned()
    } else {
        format!("{trimmed}{}", config::OPENAI_CHAT_COMPLETIONS_PATH)
    }
}

/// 只保留 scheme、host 与 port 的端点来源；用户信息、路径、query 与 fragment 都被丢弃。
fn endpoint_origin(base_url: &str) -> Option<String> {
    let url = reqwest::Url::parse(base_url).ok()?;
    let origin = url.origin().ascii_serialization();
    (origin != "null").then_some(origin)
}

/// 错误码为 [`config::CODE_PROVIDER_HTTP_STATUS`] 的 408 / 429 / 5xx 可重试。
fn is_retryable_status(status: u16) -> bool {
    status == 408 || status == 429 || (500..=599).contains(&status)
}

fn error_with(code: &str, message: impl Into<String>, retryable: bool) -> ProviderError {
    ProviderError::new(message)
        .with_code(code)
        .with_retryable(retryable)
}

fn invalid_config(detail: impl AsRef<str>) -> ProviderError {
    error_with(
        config::CODE_PROVIDER_INVALID_CONFIG,
        format!(
            "{}: {}",
            config::ERR_PROVIDER_INVALID_CONFIG,
            detail.as_ref()
        ),
        false,
    )
}

fn invalid_response(detail: impl AsRef<str>) -> ProviderError {
    error_with(
        config::CODE_PROVIDER_RESPONSE_INVALID,
        format!(
            "{}: {}",
            config::ERR_PROVIDER_RESPONSE_INVALID,
            detail.as_ref()
        ),
        false,
    )
}

fn timeout_error(what: &str, timeout: Duration) -> ProviderError {
    error_with(
        config::CODE_PROVIDER_TIMEOUT,
        format!(
            "{} while waiting for {what} after {timeout:?}",
            config::ERR_PROVIDER_TIMEOUT
        ),
        true,
    )
}

fn transport_error(err: &reqwest::Error, api_key: &ApiKey) -> ProviderError {
    let detail = redact(&err.to_string(), api_key);
    if err.is_timeout() {
        error_with(
            config::CODE_PROVIDER_TIMEOUT,
            format!("{}: {detail}", config::ERR_PROVIDER_TIMEOUT),
            true,
        )
    } else {
        error_with(
            config::CODE_PROVIDER_TRANSPORT,
            format!("{}: {detail}", config::ERR_PROVIDER_TRANSPORT),
            true,
        )
    }
}

/// 流内 `{"error": ...}` 的错误对象；可重试性由错误对象的 `status` / `type` / `code` 推断。
fn stream_error(value: &Value, api_key: &ApiKey) -> ProviderError {
    let message = extract_error_message(value, api_key)
        .unwrap_or_else(|| config::ERR_PROVIDER_UPSTREAM_ERROR.to_owned());
    error_with(
        config::CODE_PROVIDER_STREAM_ERROR,
        format!("{}: {message}", config::ERR_PROVIDER_UPSTREAM_ERROR),
        upstream_error_retryable(value),
    )
}

/// 从 `{"error": {...}}`、`{"error": "..."}` 或 `{"message": "..."}` 里取可读文案并脱敏。
fn extract_error_message(value: &Value, api_key: &ApiKey) -> Option<String> {
    let candidate = value
        .get("error")
        .filter(|error| !error.is_null())
        .unwrap_or(value);
    let text = match candidate {
        Value::String(text) => text.as_str(),
        Value::Object(object) => match object.get("message") {
            Some(Value::String(text)) => text.as_str(),
            _ => return None,
        },
        _ => return None,
    };
    let text = text.trim();
    if text.is_empty() {
        None
    } else {
        Some(safe_snippet(text, api_key))
    }
}

fn upstream_error_retryable(value: &Value) -> bool {
    let Some(object) = value.as_object() else {
        return false;
    };
    let candidate = match object.get("error").and_then(Value::as_object) {
        Some(error) => error,
        None => object,
    };
    if let Some(status) = candidate
        .get("status")
        .or_else(|| candidate.get("status_code"))
        .and_then(Value::as_u64)
    {
        return u16::try_from(status).is_ok_and(is_retryable_status);
    }
    ["type", "code"].iter().any(|field| {
        candidate
            .get(*field)
            .and_then(Value::as_str)
            .is_some_and(|text| {
                let lower = text.to_ascii_lowercase();
                config::OPENAI_RETRYABLE_ERROR_MARKERS
                    .iter()
                    .any(|marker| lower.contains(marker))
            })
    })
}

/// 读取非 2xx 响应体并提取错误文案（优先 JSON `error.message`，否则用脱敏后的文本片段）。
/// 读取受字节数与时间双上限约束；任何失败都只是不附带细节，不影响状态码错误本身。
async fn read_error_detail(mut response: reqwest::Response, api_key: &ApiKey) -> Option<String> {
    let read = async {
        let mut buffer = Vec::new();
        while buffer.len() < config::OPENAI_ERROR_BODY_MAX_BYTES {
            match response.chunk().await {
                Ok(Some(chunk)) => {
                    let remaining = config::OPENAI_ERROR_BODY_MAX_BYTES - buffer.len();
                    buffer.extend_from_slice(&chunk[..chunk.len().min(remaining)]);
                }
                _ => break,
            }
        }
        buffer
    };
    let timeout = Duration::from_millis(config::OPENAI_ERROR_BODY_TIMEOUT_MS);
    let buffer = tokio::time::timeout(timeout, read).await.ok()?;
    if buffer.is_empty() {
        return None;
    }
    let text = String::from_utf8_lossy(&buffer);
    let trimmed = text.trim();
    let message = match serde_json::from_str::<Value>(trimmed) {
        Ok(value) => extract_error_message(&value, api_key),
        Err(_) => None,
    }
    .unwrap_or_else(|| safe_snippet(trimmed, api_key));
    if message.is_empty() {
        None
    } else {
        Some(message)
    }
}

/// 用占位符替换文本里出现的 API key（空 key 不处理）。
fn redact(text: &str, api_key: &ApiKey) -> String {
    let key = api_key.secret();
    if key.is_empty() {
        text.to_owned()
    } else {
        text.replace(key, config::REDACTED_VALUE)
    }
}

/// 先脱敏再按字符边界截断，作为错误文案里的诊断片段。
fn safe_snippet(text: &str, api_key: &ApiKey) -> String {
    let redacted = redact(text.trim(), api_key);
    truncate_utf8_to(redacted.trim(), config::PROVIDER_ERROR_DETAIL_MAX_BYTES).to_owned()
}
