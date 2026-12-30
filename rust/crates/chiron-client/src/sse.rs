//! Server-sent event model and the incremental parser shared by every transport.

/// One server-sent event decoded from a `text/event-stream` response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SseEvent {
    /// Event type from the `event:` field; defaults to `"message"`.
    pub event: String,
    /// Payload built from the `data:` lines, joined with `\n`.
    pub data: String,
    /// Last event id in effect for this event, when the server has sent one.
    pub id: Option<String>,
}

pub(crate) use parser::SseParser;

mod parser {
    use std::collections::VecDeque;
    use std::time::Duration;

    use super::SseEvent;
    use crate::error::ClientError;

    /// Incremental parser for the `text/event-stream` wire format.
    ///
    /// Lines may be split across arbitrary byte chunks, including in the middle of a
    /// multi-byte UTF-8 sequence. The parser buffers at most `max_bytes` for the current
    /// line and the current event; exceeding either returns [`ClientError::ResponseTooLarge`].
    #[derive(Debug)]
    pub(crate) struct SseParser {
        line: Vec<u8>,
        pending: VecDeque<SseEvent>,
        event_type: Option<String>,
        data: String,
        has_data: bool,
        event_bytes: usize,
        last_event_id: Option<String>,
        retry: Option<Duration>,
        first_line: bool,
    }

    impl Default for SseParser {
        fn default() -> Self {
            Self::new()
        }
    }

    impl SseParser {
        pub(crate) fn new() -> Self {
            Self {
                line: Vec::new(),
                pending: VecDeque::new(),
                event_type: None,
                data: String::new(),
                has_data: false,
                event_bytes: 0,
                last_event_id: None,
                retry: None,
                first_line: true,
            }
        }

        pub(crate) fn pop_event(&mut self) -> Option<SseEvent> {
            self.pending.pop_front()
        }

        pub(crate) fn last_event_id(&self) -> Option<&str> {
            self.last_event_id.as_deref()
        }

        /// The most recent valid server `retry:` value, in milliseconds.
        pub(crate) fn retry_delay(&self) -> Option<Duration> {
            self.retry
        }

        pub(crate) fn feed(&mut self, chunk: &[u8], max_bytes: usize) -> Result<(), ClientError> {
            let mut start = 0usize;
            while let Some(offset) = chunk[start..].iter().position(|byte| *byte == b'\n') {
                let end = start + offset;
                self.line.extend_from_slice(&chunk[start..end]);
                if self.line.len() > max_bytes {
                    return Err(too_large(max_bytes));
                }
                self.process_line(max_bytes)?;
                start = end + 1;
            }
            if start < chunk.len() {
                self.line.extend_from_slice(&chunk[start..]);
                if self.line.len() > max_bytes {
                    return Err(too_large(max_bytes));
                }
            }
            Ok(())
        }

        fn process_line(&mut self, max_bytes: usize) -> Result<(), ClientError> {
            let line = std::mem::take(&mut self.line);
            let mut line: &[u8] = &line;
            if line.last() == Some(&b'\r') {
                line = &line[..line.len() - 1];
            }
            if self.first_line {
                self.first_line = false;
                if let Some(rest) = line.strip_prefix(&[0xEF, 0xBB, 0xBF]) {
                    line = rest;
                }
            }
            if line.is_empty() {
                self.dispatch();
                return Ok(());
            }
            if line[0] == b':' {
                return Ok(());
            }

            let text = std::str::from_utf8(line).map_err(|_| {
                ClientError::InvalidResponse("event stream contains invalid UTF-8".to_owned())
            })?;
            let (field, value) = match text.split_once(':') {
                Some((field, value)) => (field, value.strip_prefix(' ').unwrap_or(value)),
                None => (text, ""),
            };
            match field {
                "event" => {
                    self.event_type = if value.is_empty() {
                        None
                    } else {
                        Some(value.to_owned())
                    };
                }
                "data" => {
                    let extra = value.len() + 1;
                    if self.event_bytes.saturating_add(extra) > max_bytes {
                        return Err(too_large(max_bytes));
                    }
                    self.event_bytes += extra;
                    self.data.push_str(value);
                    self.data.push('\n');
                    self.has_data = true;
                }
                "id" if !value.contains('\0') => {
                    self.last_event_id = if value.is_empty() {
                        None
                    } else {
                        Some(value.to_owned())
                    };
                }
                "retry" => {
                    let value = value.trim();
                    if !value.is_empty()
                        && value.bytes().all(|byte| byte.is_ascii_digit())
                        && let Ok(millis) = value.parse::<u64>()
                    {
                        self.retry = Some(Duration::from_millis(millis));
                    }
                }
                _ => {}
            }
            Ok(())
        }

        fn dispatch(&mut self) {
            let event_type = self.event_type.take();
            let mut data = std::mem::take(&mut self.data);
            let has_data = std::mem::replace(&mut self.has_data, false);
            self.event_bytes = 0;
            if !has_data {
                return;
            }
            data.pop();
            self.pending.push_back(SseEvent {
                event: event_type.unwrap_or_else(|| "message".to_owned()),
                data,
                id: self.last_event_id.clone(),
            });
        }
    }

    fn too_large(limit: usize) -> ClientError {
        ClientError::ResponseTooLarge { limit }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn feed_all(parser: &mut SseParser, chunks: &[&[u8]], max: usize) -> Vec<SseEvent> {
            for chunk in chunks {
                parser.feed(chunk, max).expect("feed");
            }
            let mut events = Vec::new();
            while let Some(event) = parser.pop_event() {
                events.push(event);
            }
            events
        }

        #[test]
        fn parses_named_and_default_events() {
            let mut parser = SseParser::new();
            let events = feed_all(
                &mut parser,
                &[
                    b"event: ready\ndata: gateway-ready\n\n",
                    b"data: plain\n\n",
                    b"event: message\ndata: {\"kind\":\"run_event\"}\n\n",
                ],
                1024,
            );
            assert_eq!(events.len(), 3);
            assert_eq!(events[0].event, "ready");
            assert_eq!(events[0].data, "gateway-ready");
            assert_eq!(events[0].id, None);
            assert_eq!(events[1].event, "message");
            assert_eq!(events[1].data, "plain");
            assert_eq!(events[2].event, "message");
            assert_eq!(events[2].data, "{\"kind\":\"run_event\"}");
        }

        #[test]
        fn joins_multiline_data_and_handles_crlf_and_comments() {
            let mut parser = SseParser::new();
            let events = feed_all(
                &mut parser,
                &[b": comment\r\nevent: tool_approval\r\ndata: line one\r\ndata:line two\r\nretry: 10\r\n\r\n"],
                1024,
            );
            assert_eq!(
                events,
                vec![SseEvent {
                    event: "tool_approval".to_owned(),
                    data: "line one\nline two".to_owned(),
                    id: None,
                }]
            );
        }

        #[test]
        fn tracks_ids_and_reports_them_on_events() {
            let mut parser = SseParser::new();
            let events = feed_all(
                &mut parser,
                &[
                    b"id: 7\ndata: first\n\n",
                    b"data: second\n\n",
                    b"id\ndata: third\n\n",
                ],
                1024,
            );
            assert_eq!(events[0].id.as_deref(), Some("7"));
            assert_eq!(events[1].id.as_deref(), Some("7"));
            assert_eq!(events[2].id, None);
            assert_eq!(parser.last_event_id(), None);
        }

        #[test]
        fn empty_data_dispatch_is_ignored() {
            let mut parser = SseParser::new();
            assert!(
                feed_all(&mut parser, &[b"event: empty\n\n"], 1024).is_empty(),
                "an event block without any data line must not dispatch"
            );
            let events = feed_all(&mut parser, &[b"data\n\n", b"data:\n\n"], 1024);
            assert_eq!(events.len(), 2);
            for event in &events {
                assert_eq!(event.event, "message");
                assert_eq!(event.data, "");
            }
        }

        #[test]
        fn handles_chunks_split_inside_utf8_and_crlf() {
            let mut parser = SseParser::new();
            let mut events = Vec::new();
            let wire = "event: message\ndata: 你好，世界\n\n".as_bytes();
            for byte in wire {
                parser.feed(std::slice::from_ref(byte), 1024).expect("feed");
                while let Some(event) = parser.pop_event() {
                    events.push(event);
                }
            }
            assert_eq!(events.len(), 1);
            assert_eq!(events[0].data, "你好，世界");

            let mut parser = SseParser::new();
            let events = feed_all(&mut parser, &[b"data: split\r", b"\n\r", b"\n"], 1024);
            assert_eq!(events.len(), 1);
            assert_eq!(events[0].data, "split");
        }

        #[test]
        fn strips_one_leading_bom() {
            let mut parser = SseParser::new();
            let events = feed_all(
                &mut parser,
                &[b"\xEF\xBB\xBFdata: hello\n\n", b"data: next\n\n"],
                1024,
            );
            assert_eq!(events.len(), 2);
            assert_eq!(events[0].data, "hello");
            assert_eq!(events[1].data, "next");
        }

        #[test]
        fn rejects_oversized_events_and_invalid_utf8() {
            let mut parser = SseParser::new();
            let error = parser
                .feed(b"data: 0123456789\n", 8)
                .expect_err("event must exceed limit");
            assert_eq!(error, ClientError::ResponseTooLarge { limit: 8 });

            let mut parser = SseParser::new();
            let error = parser
                .feed(b"data: \xFF\xFE\n\n", 1024)
                .expect_err("invalid utf8");
            assert!(matches!(error, ClientError::InvalidResponse(_)));

            let mut parser = SseParser::new();
            let error = parser
                .feed(b"data: no newline ever", 8)
                .expect_err("line must exceed limit");
            assert_eq!(error, ClientError::ResponseTooLarge { limit: 8 });
        }

        #[test]
        fn parses_and_keeps_valid_server_retry_values() {
            let mut parser = SseParser::new();
            feed_all(&mut parser, &[b"retry: 250\n\n"], 1024);
            assert_eq!(parser.retry_delay(), Some(Duration::from_millis(250)));

            // Invalid values are ignored and a later valid value wins.
            feed_all(
                &mut parser,
                &[b"retry: nope\n\n", b"retry: -1\n\n", b"retry\n\n"],
                1024,
            );
            assert_eq!(parser.retry_delay(), Some(Duration::from_millis(250)));
            feed_all(&mut parser, &[b"retry: 5\n\n"], 1024);
            assert_eq!(parser.retry_delay(), Some(Duration::from_millis(5)));
        }
    }
}
