//! 可取消的 SSE 客户端：`reqwest` 读字节流 + [`SseParser`] 解帧 + 指数退避重连。
//!
//! 行为对齐旧 Go 网关客户端（`internal/api/events.go` / `internal/broadcast/hub.go`）：
//!
//! - 断流、5xx、429 按指数退避重连（倍数与上下界默认取 [`config`] 里的 `STREAM_RECONNECT_*`），
//!   并在退避基数上加抖动（[`config::SSE_RECONNECT_JITTER_RATIO`]，可设为 0 关闭）；
//! - 服务端下发的 `retry:` 字段会覆盖下一次重连的退避基数（可能缩短也可能拉长，
//!   但仍受 `max_backoff` 上限约束）；
//! - 重连时把最近一次确认的 `id:` 作为 `Last-Event-ID` 请求头发回，网关据此补发缺口；
//! - 取消通过 [`CancelHandle`]（`tokio::sync::watch` 实现）完成，连接与等待阶段都能立刻退出；
//! - 事件通过有界 `tokio::sync::mpsc` 通道回传，消费端积压时驱动任务会施加背压。
//!
//! 事件载荷 `data` 会尽力解析成契约 [`RunEvent`]（见 [`SseEvent::run_event`]）；
//! 非契约载荷（`[DONE]`、网关的 `connected` / `stream_gap` 等）默认只记 [`SseEvent::parse_error`]
//! 而不中断流；把 [`SseClientConfig::strict_run_events`] 设为 `true` 则立即以
//! [`SseClientError::EventParse`] 失败。

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use futures_util::StreamExt;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use thiserror::Error;
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;

use crate::config;
use crate::error_payload::ErrorPayload;
use crate::event::RunEvent;
use crate::sse::{SseError, SseFrame, SseParser};

/// SSE 客户端错误。
#[derive(Debug, Error)]
pub enum SseClientError {
    /// 配置非法：URL、path、退避参数、上限、通道容量、抖动比例或请求头无法编码。
    #[error("{}: {detail}", config::ERR_SSE_INVALID_CONFIG)]
    InvalidConfig {
        /// 具体原因。
        detail: String,
    },
    /// 传输层失败：构建 HTTP 客户端、建连、读响应流出错。
    #[error("{}: {detail}", config::ERR_SSE_TRANSPORT)]
    Transport {
        /// 底层错误描述。
        detail: String,
    },
    /// 端点返回非 2xx 状态；`retryable` 表明是否值得重连（5xx / 429 可重试）。
    #[error(
        "{}: status={status} retryable={retryable}",
        config::ERR_SSE_HTTP_STATUS
    )]
    HttpStatus {
        /// HTTP 状态码。
        status: u16,
        /// 是否属于可重试状态（5xx / 429）。
        retryable: bool,
    },
    /// SSE 协议层解析失败（超限或非法 UTF-8）；不可重试。
    #[error("{0}")]
    Sse(#[from] SseError),
    /// strict 模式下 `data` 无法解析为契约 `run_event`；不可重试。
    #[error("{}: {detail}", config::ERR_SSE_EVENT_PARSE)]
    EventParse {
        /// 契约校验失败的描述。
        detail: String,
    },
    /// 连续失败次数超过 `max_retries`。
    #[error(
        "{}: attempts={attempts} last={last}",
        config::ERR_SSE_RETRIES_EXHAUSTED
    )]
    RetriesExhausted {
        /// 已发生的重连次数。
        attempts: u32,
        /// 最后一次失败的原因。
        last: String,
    },
    /// 订阅被取消。会被 [`SseClient::run`] 视作正常结束。
    #[error("{}", config::ERR_SSE_CANCELLED)]
    Cancelled,
    /// 后台驱动任务异常结束（panic 或被 abort）。
    #[error("{}: {detail}", config::ERR_SSE_TASK_FAILED)]
    TaskFailed {
        /// 任务 panic / abort 的描述。
        detail: String,
    },
}

impl SseClientError {
    /// 是否值得重连：传输失败与 5xx / 429 可重试，其余（配置、状态码、超限、取消）不可。
    pub fn is_retryable(&self) -> bool {
        match self {
            Self::Transport { .. } => true,
            Self::HttpStatus { retryable, .. } => *retryable,
            Self::InvalidConfig { .. }
            | Self::Sse(_)
            | Self::EventParse { .. }
            | Self::RetriesExhausted { .. }
            | Self::Cancelled
            | Self::TaskFailed { .. } => false,
        }
    }

    /// 稳定错误码（下划线小写，与 [`crate::EngineError::code`] 同风格）。
    pub fn code(&self) -> &'static str {
        match self {
            Self::InvalidConfig { .. } => "sse_invalid_config",
            Self::Transport { .. } => "sse_transport",
            Self::HttpStatus { .. } => "sse_http_status",
            Self::Sse(_) => "sse_parse",
            Self::EventParse { .. } => "sse_event_parse",
            Self::RetriesExhausted { .. } => "sse_retries_exhausted",
            Self::Cancelled => "sse_cancelled",
            Self::TaskFailed { .. } => "sse_task_failed",
        }
    }

    /// 投影成契约 `error` 族载荷。
    pub fn to_payload(&self) -> ErrorPayload {
        ErrorPayload::new(self.to_string())
            .with_code(self.code())
            .with_retryable(self.is_retryable())
    }
}

/// 取消句柄：`Clone` 便宜，可跨任务共享。
///
/// 基于 `tokio::sync::watch`，不需要 `tokio-util`。取消是幂等且单向的。
#[derive(Debug, Clone)]
pub struct CancelHandle {
    tx: std::sync::Arc<watch::Sender<bool>>,
}

impl Default for CancelHandle {
    fn default() -> Self {
        Self::new()
    }
}

impl CancelHandle {
    /// 新建未取消的句柄。
    pub fn new() -> Self {
        let (tx, _rx) = watch::channel(false);
        Self {
            tx: std::sync::Arc::new(tx),
        }
    }

    /// 触发取消（幂等）。
    pub fn cancel(&self) {
        self.tx.send_replace(true);
    }

    /// 是否已取消。
    pub fn is_cancelled(&self) -> bool {
        *self.tx.borrow()
    }

    /// 等到被取消为止（已取消则立即返回）。
    pub async fn cancelled(&self) {
        let mut rx = self.tx.subscribe();
        loop {
            if *rx.borrow_and_update() {
                return;
            }
            if rx.changed().await.is_err() {
                // 发送端被丢弃等价于"不会再有人发信号"，按已取消处理。
                return;
            }
        }
    }
}

/// SSE 客户端配置。
///
/// 全部字段都是公开的以便直接构造，但推荐用 [`SseClientConfig::new`] 取默认值再用
/// `with_*` 覆盖。默认值全部来自 [`config`]。
#[derive(Debug, Clone)]
pub struct SseClientConfig {
    /// 网关基地址，必须 `http://` 或 `https://` 开头（末尾 `/` 会被规整掉）。
    pub base_url: String,
    /// 事件流路径，必须以 `/` 开头（例如 `/v1/sessions/{id}/events`）。
    pub path: String,
    /// 额外请求头（`name`, `value`）；同名覆盖 `Accept` / `Cache-Control` 默认值。
    pub headers: Vec<(String, String)>,
    /// 第一次重连的退避基数。
    pub initial_backoff: Duration,
    /// 退避上限（含抖动后的结果也不会超过它）。
    pub max_backoff: Duration,
    /// 退避倍数，`>= 1`；默认 [`config::STREAM_RECONNECT_BACKOFF_MULTIPLIER`]。
    pub backoff_multiplier: u64,
    /// 连续无进展失败的最大重试次数；成功收到事件会重置计数。
    pub max_retries: u32,
    /// 单条事件（多行 `data` 拼接后）最大字节数。
    pub max_event_bytes: usize,
    /// 单个字段（单行）最大字节数，必须 `<= max_event_bytes`。
    pub max_field_bytes: usize,
    /// 建连超时。
    pub connect_timeout: Duration,
    /// 事件通道容量（有界 `mpsc`）。
    pub channel_capacity: usize,
    /// 退避抖动比例，取值 `0.0..=1.0`；0 表示关闭抖动（测试用）。
    pub jitter_ratio: f64,
    /// `data` 无法解析为契约 `run_event` 时是否直接失败（默认宽松）。
    pub strict_run_events: bool,
}

impl SseClientConfig {
    /// 用 [`config`] 里的默认值构造。
    pub fn new(base_url: impl Into<String>, path: impl Into<String>) -> Self {
        Self {
            base_url: base_url.into(),
            path: path.into(),
            headers: Vec::new(),
            initial_backoff: Duration::from_millis(config::STREAM_RECONNECT_INITIAL_BACKOFF_MS),
            max_backoff: Duration::from_millis(config::STREAM_RECONNECT_MAX_BACKOFF_MS),
            backoff_multiplier: config::STREAM_RECONNECT_BACKOFF_MULTIPLIER,
            max_retries: config::STREAM_MAX_RECONNECT_ATTEMPTS,
            max_event_bytes: config::SSE_MAX_EVENT_BYTES,
            max_field_bytes: config::SSE_MAX_FIELD_BYTES,
            connect_timeout: Duration::from_millis(config::SSE_CONNECT_TIMEOUT_MS),
            channel_capacity: config::EVENT_BUFFER_CAPACITY,
            jitter_ratio: config::SSE_RECONNECT_JITTER_RATIO,
            strict_run_events: false,
        }
    }

    /// 追加一个请求头。
    pub fn with_header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.headers.push((name.into(), value.into()));
        self
    }

    /// 设置第一次重连的退避基数。
    pub fn with_initial_backoff(mut self, backoff: Duration) -> Self {
        self.initial_backoff = backoff;
        self
    }

    /// 设置退避上限。
    pub fn with_max_backoff(mut self, backoff: Duration) -> Self {
        self.max_backoff = backoff;
        self
    }

    /// 设置退避倍数。
    pub fn with_backoff_multiplier(mut self, multiplier: u64) -> Self {
        self.backoff_multiplier = multiplier;
        self
    }

    /// 设置最大重试次数。
    pub fn with_max_retries(mut self, max_retries: u32) -> Self {
        self.max_retries = max_retries;
        self
    }

    /// 设置单事件上限。
    pub fn with_max_event_bytes(mut self, max_event_bytes: usize) -> Self {
        self.max_event_bytes = max_event_bytes;
        self
    }

    /// 设置单字段（单行）上限。
    pub fn with_max_field_bytes(mut self, max_field_bytes: usize) -> Self {
        self.max_field_bytes = max_field_bytes;
        self
    }

    /// 设置建连超时。
    pub fn with_connect_timeout(mut self, timeout: Duration) -> Self {
        self.connect_timeout = timeout;
        self
    }

    /// 设置事件通道容量。
    pub fn with_channel_capacity(mut self, capacity: usize) -> Self {
        self.channel_capacity = capacity;
        self
    }

    /// 设置退避抖动比例。
    pub fn with_jitter_ratio(mut self, ratio: f64) -> Self {
        self.jitter_ratio = ratio;
        self
    }

    /// 设置是否严格校验 `run_event` 载荷。
    pub fn with_strict_run_events(mut self, strict: bool) -> Self {
        self.strict_run_events = strict;
        self
    }

    /// 拼出完整端点 URL 文本（不做校验）。
    pub fn endpoint(&self) -> String {
        format!("{}{}", self.base_url.trim_end_matches('/'), self.path)
    }

    /// 校验配置；任何一处非法都返回 [`SseClientError::InvalidConfig`]。
    pub fn validate(&self) -> Result<(), SseClientError> {
        let invalid = |detail: String| SseClientError::InvalidConfig { detail };

        let base = self.base_url.trim();
        if base.is_empty() {
            return Err(invalid("base_url must not be empty".to_owned()));
        }
        if !(base.starts_with("http://") || base.starts_with("https://")) {
            return Err(invalid(format!(
                "base_url must start with http:// or https://, got {:?}",
                self.base_url
            )));
        }
        if !self.path.starts_with('/') {
            return Err(invalid(format!(
                "path must start with '/', got {:?}",
                self.path
            )));
        }
        if self.initial_backoff.is_zero() {
            return Err(invalid(
                "initial_backoff must be greater than zero".to_owned(),
            ));
        }
        if self.max_backoff < self.initial_backoff {
            return Err(invalid(
                "max_backoff must be greater than or equal to initial_backoff".to_owned(),
            ));
        }
        if self.backoff_multiplier < 1 {
            return Err(invalid("backoff_multiplier must be >= 1".to_owned()));
        }
        if self.max_event_bytes == 0 || self.max_field_bytes == 0 {
            return Err(invalid(
                "max_event_bytes and max_field_bytes must be greater than zero".to_owned(),
            ));
        }
        if self.max_field_bytes > self.max_event_bytes {
            return Err(invalid(
                "max_field_bytes must be less than or equal to max_event_bytes".to_owned(),
            ));
        }
        if self.connect_timeout.is_zero() {
            return Err(invalid(
                "connect_timeout must be greater than zero".to_owned(),
            ));
        }
        if self.channel_capacity == 0 {
            return Err(invalid("channel_capacity must be greater than zero".to_owned()));
        }
        if !(0.0..=1.0).contains(&self.jitter_ratio) {
            return Err(invalid(format!(
                "jitter_ratio must be within 0.0..=1.0, got {}",
                self.jitter_ratio
            )));
        }
        Ok(())
    }
}

/// 客户端回传的一条事件：原始 SSE 帧 + 尽力解析出的 [`RunEvent`]。
#[derive(Debug, Clone)]
pub struct SseEvent {
    /// `event:` 字段（网关事件名；`None` 表示未写，等价于 `message`）。
    pub event: Option<String>,
    /// 本帧的 `id:` 字段，重连时作为 `Last-Event-ID` 发回。
    pub id: Option<String>,
    /// `data:` 原文（多行以 `\n` 拼接）。
    pub data: String,
    /// 本帧的 `retry:` 字段（毫秒）。
    pub retry_ms: Option<u64>,
    /// `data` 解析成的契约事件；非契约载荷（`[DONE]`、`connected`、`stream_gap` 等）为 `None`。
    pub run_event: Option<RunEvent>,
    /// `run_event` 为 `None` 时的失败原因（诊断用）。
    pub parse_error: Option<String>,
}

impl SseEvent {
    /// 把原始帧投影成事件：`strict` 为真时解析失败直接返回错误。
    fn project(frame: SseFrame, strict: bool) -> Result<Self, SseClientError> {
        let SseFrame {
            event,
            id,
            data,
            retry,
        } = frame;
        let (run_event, parse_error) = match RunEvent::parse(&data) {
            Ok(parsed) => (Some(parsed), None),
            Err(err) if strict => {
                return Err(SseClientError::EventParse {
                    detail: err.to_string(),
                });
            }
            Err(err) => (None, Some(err.to_string())),
        };
        Ok(Self {
            event,
            id,
            data,
            retry_ms: retry,
            run_event,
            parse_error,
        })
    }

    /// 取出契约事件；宽松模式下没解析出来时返回 [`SseClientError::EventParse`]。
    pub fn require_run_event(&self) -> Result<RunEvent, SseClientError> {
        match (&self.run_event, &self.parse_error) {
            (Some(event), _) => Ok(event.clone()),
            (None, Some(detail)) => Err(SseClientError::EventParse {
                detail: detail.clone(),
            }),
            (None, None) => Err(SseClientError::EventParse {
                detail: config::ERR_SSE_EVENT_PARSE.to_owned(),
            }),
        }
    }

    /// 是否已解析出契约事件。
    pub fn is_run_event(&self) -> bool {
        self.run_event.is_some()
    }
}

/// 一条 SSE 订阅：事件接收端 + 后台驱动任务句柄。
pub struct SseStream {
    events: mpsc::Receiver<SseEvent>,
    handle: JoinHandle<Result<(), SseClientError>>,
}

impl SseStream {
    /// 取下一条事件；驱动任务结束后返回 `None`。
    pub async fn recv(&mut self) -> Option<SseEvent> {
        self.events.recv().await
    }

    /// 直接访问事件接收端（需要和其它源做 `select!` 时用）。
    pub fn events(&mut self) -> &mut mpsc::Receiver<SseEvent> {
        &mut self.events
    }

    /// 后台任务是否已结束。
    pub fn is_finished(&self) -> bool {
        self.handle.is_finished()
    }

    /// 中止后台任务（不推荐；正常路径用 [`CancelHandle::cancel`]）。
    pub fn abort(&self) {
        self.handle.abort();
    }

    /// 等待后台任务结束：取消 → `Ok(())`；不可重试错误或重试耗尽 → `Err(..)`。
    pub async fn wait(self) -> Result<(), SseClientError> {
        match self.handle.await {
            Ok(result) => result,
            Err(err) => Err(SseClientError::TaskFailed {
                detail: err.to_string(),
            }),
        }
    }
}

/// 可取消的 SSE 客户端。
///
/// 每次 [`SseClient::run`] / [`SseClient::open`] 是一次订阅：内部自动重连，直到取消、
/// 遇到不可重试错误或连续失败次数超过 `max_retries`。
#[derive(Debug, Clone)]
pub struct SseClient {
    config: SseClientConfig,
    http: reqwest::Client,
    endpoint: String,
    headers: HeaderMap,
    last_event_id_header: HeaderName,
}

impl SseClient {
    /// 校验配置并构造客户端。
    ///
    /// 需要在 tokio 运行时内调用（`reqwest::Client` 的构建要拿 reactor）。
    pub fn new(config: SseClientConfig) -> Result<Self, SseClientError> {
        config.validate()?;

        let endpoint = config.endpoint();
        reqwest::Url::parse(&endpoint).map_err(|err| SseClientError::InvalidConfig {
            detail: format!("invalid endpoint {endpoint:?}: {err}"),
        })?;

        let last_event_id_header =
            HeaderName::try_from(config::SSE_HEADER_LAST_EVENT_ID).map_err(|err| {
                SseClientError::InvalidConfig {
                    detail: format!(
                        "invalid header name {:?}: {err}",
                        config::SSE_HEADER_LAST_EVENT_ID
                    ),
                }
            })?;

        let mut headers = HeaderMap::new();
        headers.insert(
            reqwest::header::ACCEPT,
            HeaderValue::from_static(config::SSE_MEDIA_TYPE),
        );
        headers.insert(
            reqwest::header::CACHE_CONTROL,
            HeaderValue::from_static(config::SSE_CACHE_CONTROL),
        );
        for (name, value) in &config.headers {
            let header_name =
                HeaderName::try_from(name.as_str()).map_err(|err| SseClientError::InvalidConfig {
                    detail: format!("invalid header name {name:?}: {err}"),
                })?;
            let header_value = HeaderValue::from_str(value).map_err(|err| {
                SseClientError::InvalidConfig {
                    detail: format!("invalid header value for {name:?}: {err}"),
                }
            })?;
            headers.insert(header_name, header_value);
        }

        let http = reqwest::Client::builder()
            .connect_timeout(config.connect_timeout)
            .build()
            .map_err(|err| SseClientError::Transport {
                detail: err.to_string(),
            })?;

        Ok(Self {
            config,
            http,
            endpoint,
            headers,
            last_event_id_header,
        })
    }

    /// 当前生效的配置。
    pub fn config(&self) -> &SseClientConfig {
        &self.config
    }

    /// 在当前任务里驱动订阅，把事件写进调用方提供的 channel。
    ///
    /// 返回 `Ok(())` 表示正常收尾（取消，或消费端关闭了接收端）。
    pub async fn run(
        self,
        tx: &mpsc::Sender<SseEvent>,
        cancel: &CancelHandle,
    ) -> Result<(), SseClientError> {
        self.run_loop(tx, cancel).await
    }

    /// 在后台任务里驱动订阅（需要在 tokio 运行时里调用）。
    pub fn open(self, cancel: CancelHandle) -> SseStream {
        let (tx, rx) = mpsc::channel(self.config.channel_capacity);
        let handle = tokio::spawn(async move { self.run_loop(&tx, &cancel).await });
        SseStream {
            events: rx,
            handle,
        }
    }

    async fn run_loop(
        &self,
        tx: &mpsc::Sender<SseEvent>,
        cancel: &CancelHandle,
    ) -> Result<(), SseClientError> {
        let mut failures: u32 = 0;
        let mut last_event_id: Option<String> = None;
        let mut server_retry: Option<Duration> = None;

        loop {
            if cancel.is_cancelled() {
                return Ok(());
            }

            let delay = match self
                .run_once(tx, cancel, &mut last_event_id, &mut server_retry)
                .await
            {
                Ok(received_any) => {
                    // 服务端关闭了连接：按 SSE 规范自动重连。
                    if received_any {
                        failures = 0;
                        self.backoff_delay(1, server_retry)
                    } else {
                        failures = failures.saturating_add(1);
                        if failures > self.config.max_retries {
                            return Err(SseClientError::RetriesExhausted {
                                attempts: failures.saturating_sub(1),
                                last: "stream closed without delivering any event".to_owned(),
                            });
                        }
                        self.backoff_delay(failures, server_retry)
                    }
                }
                Err(SseClientError::Cancelled) => return Ok(()),
                Err(err) if !err.is_retryable() => return Err(err),
                Err(err) => {
                    failures = failures.saturating_add(1);
                    if failures > self.config.max_retries {
                        return Err(SseClientError::RetriesExhausted {
                            attempts: failures.saturating_sub(1),
                            last: err.to_string(),
                        });
                    }
                    self.backoff_delay(failures, server_retry)
                }
            };

            if sleep_or_cancel(delay, cancel).await {
                return Ok(());
            }
        }
    }

    /// 一次连接尝试：返回 `true` 表示这次连接里至少派发过一个事件。
    async fn run_once(
        &self,
        tx: &mpsc::Sender<SseEvent>,
        cancel: &CancelHandle,
        last_event_id: &mut Option<String>,
        server_retry: &mut Option<Duration>,
    ) -> Result<bool, SseClientError> {
        let mut headers = self.headers.clone();
        if let Some(id) = last_event_id.as_deref() {
            // 非法 id（含控制字符等）按浏览器行为直接不带，而不是让整条重连失败。
            if let Ok(value) = HeaderValue::from_str(id) {
                headers.insert(self.last_event_id_header.clone(), value);
            }
        }

        let request = self.http.get(self.endpoint.clone()).headers(headers);
        let response = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(SseClientError::Cancelled),
            result = request.send() => result.map_err(|err| SseClientError::Transport {
                detail: err.to_string(),
            })?,
        };

        let status = response.status();
        let code = status.as_u16();
        if status == reqwest::StatusCode::TOO_MANY_REQUESTS || status.is_server_error() {
            return Err(SseClientError::HttpStatus {
                status: code,
                retryable: true,
            });
        }
        if !status.is_success() {
            return Err(SseClientError::HttpStatus {
                status: code,
                retryable: false,
            });
        }

        let mut parser =
            SseParser::with_limits(self.config.max_event_bytes, self.config.max_field_bytes)?;
        let mut body = std::pin::pin!(response.bytes_stream());
        let mut received_any = false;

        loop {
            let next = tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(SseClientError::Cancelled),
                next = body.next() => next,
            };

            let chunk = match next {
                None => break,
                Some(Err(err)) => {
                    return Err(SseClientError::Transport {
                        detail: err.to_string(),
                    });
                }
                Some(Ok(bytes)) => bytes,
            };

            for frame in parser.push(&chunk)? {
                if let Some(id) = frame.id.as_deref() {
                    *last_event_id = if id.is_empty() {
                        None
                    } else {
                        Some(id.to_owned())
                    };
                }
                if let Some(retry) = frame.retry {
                    *server_retry = Some(Duration::from_millis(retry));
                }
                let event = SseEvent::project(frame, self.config.strict_run_events)?;
                received_any = true;
                let delivered = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => return Err(SseClientError::Cancelled),
                    result = tx.send(event) => result.is_ok(),
                };
                if !delivered {
                    // 消费端已关闭：正常收尾。
                    return Ok(received_any);
                }
            }

            // 处理"只有 retry 没有 data"的帧：retry 字段是即时生效的，不依赖事件派发。
            if let Some(retry) = parser.retry_ms() {
                *server_retry = Some(Duration::from_millis(retry));
            }
        }

        Ok(received_any)
    }

    /// 第 `attempt` 次重连前的等待时长：`base * multiplier^(attempt-1)`，封顶 `max_backoff`，
    /// 再加抖动。服务端下发的 `retry:` 会替换 `base`。
    fn backoff_delay(&self, attempt: u32, server_retry: Option<Duration>) -> Duration {
        let base = server_retry.unwrap_or(self.config.initial_backoff);
        let factor = self
            .config
            .backoff_multiplier
            .saturating_pow(attempt.saturating_sub(1))
            .min(u64::from(u32::MAX));
        let multiplier = u32::try_from(factor).unwrap_or(u32::MAX);
        let delay = base
            .saturating_mul(multiplier)
            .min(self.config.max_backoff);
        apply_jitter(
            delay,
            self.config.jitter_ratio,
            attempt,
            self.config.max_backoff,
        )
    }
}

/// 等待 `delay`；返回 `true` 表示等待期间被取消。
async fn sleep_or_cancel(delay: Duration, cancel: &CancelHandle) -> bool {
    if cancel.is_cancelled() {
        return true;
    }
    tokio::select! {
        biased;
        _ = cancel.cancelled() => true,
        _ = tokio::time::sleep(delay) => cancel.is_cancelled(),
    }
}

/// 在 `delay` 上加 `0..=ratio` 倍的随机上浮，并封顶 `cap`。
fn apply_jitter(delay: Duration, ratio: f64, attempt: u32, cap: Duration) -> Duration {
    if ratio <= 0.0 || delay.is_zero() {
        return delay;
    }
    let fraction = pseudo_random_unit(attempt);
    let scaled = delay.as_secs_f64() * (1.0 + ratio * fraction);
    if !scaled.is_finite() || scaled < 0.0 {
        return delay;
    }
    Duration::try_from_secs_f64(scaled)
        .unwrap_or(delay)
        .min(cap)
}

/// 无依赖的伪随机数，落在 `[0, 1)`；`salt` 让不同重连次数取到不同值。
fn pseudo_random_unit(salt: u32) -> f64 {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| u64::try_from(elapsed.as_nanos()).unwrap_or(u64::MAX))
        .unwrap_or_default();
    let mut state = nanos ^ u64::from(salt).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    state ^= state >> 33;
    state = state.wrapping_mul(0xFF51_AFD7_ED55_8CCD);
    state ^= state >> 33;
    let micros = u32::try_from(state % 1_000_000).unwrap_or(0);
    f64::from(micros) / 1_000_000.0
}
