//! 增量 SSE 字节流解析器：纯状态机，不依赖任何 HTTP 客户端，便于单测。
//!
//! 覆盖 WHATWG `text/event-stream` 里客户端需要的那部分规则：
//!
//! - 字段：`event` / `id` / `data` / `retry`；未知字段按 forward-compat 忽略；
//! - 多行 `data` 以 `\n` 拼接；空的 `data:` 也算一行（多产生一个 `\n`）；
//! - 以 `:` 开头的行是注释（网关的 `: ping` 心跳走这里），整行丢弃；
//! - 行终止符支持 CRLF / LF / CR，且 `\r` 与 `\n` 被 chunk 拆开时仍只算一次换行；
//! - `retry` 必须是纯 ASCII 数字，非法值按规范**忽略**（不报错）；
//! - `id` 值含 NUL 字节时按规范忽略整个字段；
//! - 流起始的 UTF-8 BOM（`EF BB BF`，可能跨 chunk）被吞掉；
//! - 行缓冲按**字节**累积，行结束时才做 UTF-8 解码，因此多字节字符被 chunk 拆开
//!   也不会被截断；
//! - 单字段（单行）与单事件（多行 `data` 累积后）各有一个字节上限，超限立刻返回
//!   [`SseError::FieldTooLarge`] / [`SseError::EventTooLarge`]，避免无界缓冲。
//!
//! 约定：只有以空行收尾的事件才会被派发；流结束时未以空行收尾的残留事件按规范丢弃
//! （见 [`SseParser::finish`]）。

use thiserror::Error;

use crate::config;

/// UTF-8 BOM 字节序列。
const BOM: [u8; 3] = [0xEF, 0xBB, 0xBF];

/// 行里找不到 `:` 时，超限错误里使用的字段名占位。
const UNKNOWN_FIELD: &str = "line";

/// SSE 解析错误。
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum SseError {
    /// 单条事件（多行 `data` 拼接后）超过事件上限。
    #[error("{}: {bytes} bytes > limit {limit}", config::ERR_SSE_EVENT_TOO_LARGE)]
    EventTooLarge {
        /// 触发时的累积字节数。
        bytes: usize,
        /// 配置的事件上限。
        limit: usize,
    },
    /// 单个字段（单行）超过字段上限。
    #[error(
        "{}: {field} = {bytes} bytes > limit {limit}",
        config::ERR_SSE_FIELD_TOO_LARGE
    )]
    FieldTooLarge {
        /// 出错字段名（解析不出来时是 `line`）。
        field: String,
        /// 触发时的行字节数。
        bytes: usize,
        /// 配置的字段上限。
        limit: usize,
    },
    /// 流里出现了非法 UTF-8。
    #[error("{}: {detail}", config::ERR_SSE_INVALID_UTF8)]
    InvalidUtf8 {
        /// 底层解码错误描述。
        detail: String,
    },
    /// 解析器上限非法（为 0）。
    #[error("{}", config::ERR_SSE_INVALID_LIMIT)]
    InvalidLimit,
}

/// 一个已派发的 SSE 帧（线上原始形态）。
///
/// 与 [`crate::client::SseEvent`] 的区别：这里只做协议层解析，不解释 `data` 的语义。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SseFrame {
    /// `event:` 字段；`None` 表示这一帧没写（按规范等价于 `message`）。
    pub event: Option<String>,
    /// 本帧的 `id:` 字段；`None` 表示本帧没写。
    ///
    /// 跨帧持久的 "last event id" 由 [`SseParser::last_event_id`] 提供。
    pub id: Option<String>,
    /// `data:` 字段拼接后的内容（多行以 `\n` 连接）。
    pub data: String,
    /// 本帧的 `retry:` 字段（毫秒）；非法值已被忽略。
    pub retry: Option<u64>,
}

/// 增量 SSE 字节流解析器。
///
/// 用法：对每个收到的字节块调用 [`SseParser::push`]，把返回的帧逐个处理；流结束时
/// 调用 [`SseParser::finish`]。解析器可以在 chunk 边界处任意切分/重组输入。
#[derive(Debug)]
pub struct SseParser {
    max_event_bytes: usize,
    max_field_bytes: usize,
    /// 还在流起始处探测 BOM。
    at_stream_start: bool,
    prefix: Vec<u8>,
    /// 上一个字节是 CR，下一个 LF 要吞掉（CRLF 跨 chunk）。
    skip_lf: bool,
    line: Vec<u8>,
    data: String,
    event: Option<String>,
    pending_id: Option<String>,
    /// 本帧内的 `retry:`（进 [`SseFrame::retry`]）。
    frame_retry: Option<u64>,
    /// 持久生效的 `retry:`（[`SseParser::retry_ms`]）。
    retry: Option<u64>,
    event_bytes: usize,
    last_event_id: Option<String>,
}

impl Default for SseParser {
    fn default() -> Self {
        Self::new()
    }
}

impl SseParser {
    /// 用默认上限（[`config::SSE_MAX_EVENT_BYTES`] / [`config::SSE_MAX_FIELD_BYTES`]）构造。
    pub fn new() -> Self {
        Self::bare(config::SSE_MAX_EVENT_BYTES, config::SSE_MAX_FIELD_BYTES)
    }

    /// 用自定义上限构造；任一上限为 0 视为非法（[`SseError::InvalidLimit`]）。
    pub fn with_limits(max_event_bytes: usize, max_field_bytes: usize) -> Result<Self, SseError> {
        if max_event_bytes == 0 || max_field_bytes == 0 {
            return Err(SseError::InvalidLimit);
        }
        Ok(Self::bare(max_event_bytes, max_field_bytes))
    }

    fn bare(max_event_bytes: usize, max_field_bytes: usize) -> Self {
        Self {
            max_event_bytes,
            max_field_bytes,
            at_stream_start: true,
            prefix: Vec::new(),
            skip_lf: false,
            line: Vec::new(),
            data: String::new(),
            event: None,
            pending_id: None,
            frame_retry: None,
            retry: None,
            event_bytes: 0,
            last_event_id: None,
        }
    }

    /// 喂入一段字节，返回本次解析出的完整帧（可能 0 个或多个）。
    ///
    /// # Errors
    ///
    /// 行超出字段上限、事件超出事件上限、或行内出现非法 UTF-8。
    pub fn push(&mut self, chunk: &[u8]) -> Result<Vec<SseFrame>, SseError> {
        let mut frames = Vec::new();
        for &byte in chunk {
            self.feed(byte, &mut frames)?;
        }
        Ok(frames)
    }

    /// 最近一次确认的 `id:` 值，用作重连时的 `Last-Event-ID`。
    ///
    /// 按规范：只有带 `data` 的事件才会把这个值落到 last event id；`id:`（空值）
    /// 表示把它清空。
    pub fn last_event_id(&self) -> Option<&str> {
        self.last_event_id.as_deref()
    }

    /// 服务端最近一次设定的 `retry:`（毫秒）；持久生效直到被新值覆盖，非法值不影响它。
    pub fn retry_ms(&self) -> Option<u64> {
        self.retry
    }

    /// 尚未派发的数据字节数（诊断用）：已解析的 `data` 缓冲加上尚未换行的残行。
    pub fn pending_data_len(&self) -> usize {
        self.data.len() + self.line.len()
    }

    /// 通知解析器流已结束：按规范，未以空行收尾的残留事件必须丢弃。
    ///
    /// 已确认的 `last_event_id` 与 `retry` 会保留（供重连使用）。
    pub fn finish(&mut self) {
        self.line.clear();
        self.data.clear();
        self.event = None;
        self.pending_id = None;
        self.frame_retry = None;
        self.event_bytes = 0;
        self.skip_lf = false;
        self.at_stream_start = false;
        self.prefix.clear();
    }

    fn feed(&mut self, byte: u8, out: &mut Vec<SseFrame>) -> Result<(), SseError> {
        if self.at_stream_start {
            self.prefix.push(byte);
            if self.prefix.as_slice() == BOM {
                self.prefix.clear();
                self.at_stream_start = false;
                return Ok(());
            }
            if self.prefix.len() < BOM.len() && BOM.starts_with(self.prefix.as_slice()) {
                return Ok(());
            }
            // 不是 BOM：把暂存的字节按原样回放（最多 3 个，递归深度恒定）。
            self.at_stream_start = false;
            let replay = std::mem::take(&mut self.prefix);
            for pending in replay {
                self.feed(pending, out)?;
            }
            return Ok(());
        }

        if self.skip_lf {
            self.skip_lf = false;
            if byte == b'\n' {
                return Ok(());
            }
        }

        match byte {
            b'\r' => {
                self.skip_lf = true;
                self.end_line(out)?;
            }
            b'\n' => self.end_line(out)?,
            other => {
                self.line.push(other);
                if self.line.len() > self.max_field_bytes {
                    return Err(self.field_too_large());
                }
            }
        }
        Ok(())
    }

    fn field_too_large(&self) -> SseError {
        let field = match self.line.iter().position(|&byte| byte == b':') {
            Some(idx) => String::from_utf8_lossy(&self.line[..idx]).into_owned(),
            None => UNKNOWN_FIELD.to_owned(),
        };
        SseError::FieldTooLarge {
            field,
            bytes: self.line.len(),
            limit: self.max_field_bytes,
        }
    }

    fn end_line(&mut self, out: &mut Vec<SseFrame>) -> Result<(), SseError> {
        if self.line.is_empty() {
            // 空行 = 事件边界。
            if let Some(frame) = self.dispatch() {
                out.push(frame);
            }
            return Ok(());
        }
        let raw = std::mem::take(&mut self.line);
        let line = std::str::from_utf8(&raw).map_err(|err| SseError::InvalidUtf8 {
            detail: err.to_string(),
        })?;
        self.handle_field(line)
    }

    fn handle_field(&mut self, line: &str) -> Result<(), SseError> {
        if line.starts_with(':') {
            // 注释行（`: ping` 心跳），整行丢弃。
            return Ok(());
        }
        let (field, value) = split_field(line);
        self.event_bytes = self.event_bytes.saturating_add(line.len());
        if self.event_bytes > self.max_event_bytes {
            return Err(SseError::EventTooLarge {
                bytes: self.event_bytes,
                limit: self.max_event_bytes,
            });
        }
        match field {
            "event" => self.event = Some(value.to_owned()),
            "id" => {
                if !value.contains('\0') {
                    self.pending_id = Some(value.to_owned());
                }
            }
            "data" => {
                if !self.data.is_empty() {
                    self.data.push('\n');
                }
                self.data.push_str(value);
            }
            "retry" => {
                if let Some(ms) = parse_retry(value) {
                    self.retry = Some(ms);
                    self.frame_retry = Some(ms);
                }
            }
            // 未知字段忽略（forward-compat），不报错。
            _ => {}
        }
        Ok(())
    }

    fn dispatch(&mut self) -> Option<SseFrame> {
        let data = std::mem::take(&mut self.data);
        let event = self.event.take();
        let frame_retry = self.frame_retry.take();
        self.event_bytes = 0;

        if data.is_empty() {
            // 规范：data buffer 为空时不派发事件，id buffer 也不会落到 last event id。
            self.pending_id = None;
            return None;
        }

        let id = self.pending_id.take();
        if let Some(id) = id.as_deref() {
            self.last_event_id = if id.is_empty() {
                None
            } else {
                Some(id.to_owned())
            };
        }
        Some(SseFrame {
            event,
            id,
            data,
            retry: frame_retry,
        })
    }
}

/// 把一行拆成 `(字段名, 字段值)`：冒号后的**一个**前导空格被去掉。
fn split_field(line: &str) -> (&str, &str) {
    match line.find(':') {
        Some(idx) => {
            let (field, rest) = line.split_at(idx);
            let value = rest.strip_prefix(':').unwrap_or(rest);
            (field, value.strip_prefix(' ').unwrap_or(value))
        }
        None => (line, ""),
    }
}

/// `retry` 必须是非空的纯 ASCII 数字；其它一律按规范忽略。
fn parse_retry(value: &str) -> Option<u64> {
    if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    value.parse::<u64>().ok()
}
