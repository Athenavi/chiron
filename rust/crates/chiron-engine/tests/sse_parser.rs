//! SSE 增量解析器单测：多 chunk 拆分、多字节字符、多行 `data`、注释、超限、CRLF、`retry`。
//!
//! 解析器是纯同步状态机，因此这里用 `#[test]`；异步/网络路径的用例在
//! `tests/sse_client.rs` 里用 `#[tokio::test]`。

use chiron_engine::{SseError, SseFrame, SseParser};

/// 一次性喂完整段输入。
fn parse(input: &str) -> (Vec<SseFrame>, SseParser) {
    let mut parser = SseParser::new();
    let frames = parser.push(input.as_bytes()).expect("解析应成功");
    (frames, parser)
}

#[test]
fn parses_event_id_data_and_retry_fields() {
    let (frames, parser) =
        parse("event: message\nid: 42\ndata: {\"type\":\"text\"}\nretry: 1500\n\n");
    assert_eq!(frames.len(), 1);
    let frame = &frames[0];
    assert_eq!(frame.event.as_deref(), Some("message"));
    assert_eq!(frame.id.as_deref(), Some("42"));
    assert_eq!(frame.data, "{\"type\":\"text\"}");
    assert_eq!(frame.retry, Some(1500));
    assert_eq!(parser.last_event_id(), Some("42"));
    assert_eq!(parser.retry_ms(), Some(1500));
}

#[test]
fn one_byte_chunks_yield_the_same_frame() {
    let payload = "{\"type\":\"text\",\"data\":{\"delta\":\"你好\"}}";
    let raw = format!("id: 7\ndata: {payload}\n\n");

    let mut parser = SseParser::new();
    let mut frames = Vec::new();
    for byte in raw.as_bytes() {
        frames.extend(parser.push(&[*byte]).expect("单字节解析应成功"));
    }

    assert_eq!(frames.len(), 1);
    assert_eq!(frames[0].data, payload, "多字节字符跨 chunk 不得损坏");
    assert_eq!(frames[0].id.as_deref(), Some("7"));
    assert_eq!(parser.last_event_id(), Some("7"));
}

#[test]
fn reassembles_every_two_way_split() {
    let payload = "{\"type\":\"text\",\"data\":{\"delta\":\"世界你好\"}}";
    let raw = format!("data: {payload}\n\n");
    let bytes = raw.as_bytes();

    for split in 1..bytes.len() {
        let mut parser = SseParser::new();
        let mut frames = Vec::new();
        frames.extend(parser.push(&bytes[..split]).expect("首块解析应成功"));
        frames.extend(parser.push(&bytes[split..]).expect("次块解析应成功"));
        assert_eq!(frames.len(), 1, "split={split}");
        assert_eq!(frames[0].data, payload, "split={split}");
    }
}

#[test]
fn joins_multiline_data_with_newlines() {
    let (frames, _parser) = parse("data: line-1\ndata: line-2\ndata:\ndata: line-4\n\n");
    assert_eq!(frames.len(), 1);
    assert_eq!(frames[0].data, "line-1\nline-2\n\nline-4");
}

#[test]
fn strips_only_one_leading_space_and_ignores_unknown_fields() {
    let (frames, _parser) = parse("unknown-field: whatever\ndata:  two spaces\ndata: keep\n\n");
    assert_eq!(frames.len(), 1);
    assert_eq!(frames[0].data, " two spaces\nkeep");
}

#[test]
fn ignores_comment_lines_and_heartbeats() {
    let (frames, _parser) = parse(": ping\n\n: keep-alive\ndata: hello\n: trailing comment\n\n");
    assert_eq!(frames.len(), 1);
    assert_eq!(frames[0].data, "hello");
}

#[test]
fn parses_multiple_frames_in_one_chunk() {
    let (frames, _parser) = parse("data: one\n\ndata: two\n\n: ping\n\ndata: three\n\n");
    assert_eq!(frames.len(), 3);
    assert_eq!(frames[0].data, "one");
    assert_eq!(frames[1].data, "two");
    assert_eq!(frames[2].data, "three");
}

#[test]
fn accepts_crlf_lf_and_cr_line_endings() {
    for ending in ["\r\n", "\n", "\r"] {
        let raw = format!("data: a{ending}data: b{ending}{ending}");
        let (frames, _parser) = parse(&raw);
        assert_eq!(frames.len(), 1, "ending={ending:?}");
        assert_eq!(frames[0].data, "a\nb", "ending={ending:?}");
    }
}

#[test]
fn crlf_split_across_chunks_counts_as_one_line_break() {
    let mut parser = SseParser::new();
    let mut frames = Vec::new();
    frames.extend(parser.push(b"data: a\r").expect("第一块"));
    assert!(frames.is_empty());
    frames.extend(parser.push(b"\ndata: b\r").expect("第二块"));
    assert!(frames.is_empty());
    frames.extend(parser.push(b"\n\r").expect("第三块"));
    assert_eq!(frames.len(), 1);
    assert_eq!(frames[0].data, "a\nb");
    frames.extend(parser.push(b"\n").expect("第四块"));
    assert_eq!(frames.len(), 1, "空行只是事件边界，不产生新帧");
}

#[test]
fn strips_utf8_bom_even_when_split_byte_by_byte() {
    let mut raw = vec![0xEF, 0xBB, 0xBF];
    raw.extend_from_slice(b"data: hi\n\n");

    let mut parser = SseParser::new();
    let mut frames = Vec::new();
    for byte in &raw {
        frames.extend(parser.push(&[*byte]).expect("解析应成功"));
    }

    assert_eq!(frames.len(), 1);
    assert_eq!(frames[0].data, "hi");
}

#[test]
fn non_bom_prefix_is_replayed_verbatim() {
    // 首字节不是 BOM 前缀时，暂存的字节必须原样回放（否则会丢数据）。
    let mut parser = SseParser::new();
    let frames = parser
        .push(b"data: \xEF\xBB\xBFkept\n\n")
        .expect("解析应成功");
    assert_eq!(frames.len(), 1);
    assert_eq!(frames[0].data, "\u{FEFF}kept");
}

#[test]
fn retry_must_be_ascii_digits() {
    let mut parser = SseParser::new();

    let frames = parser
        .push(b"retry: 2000\ndata: a\n\n")
        .expect("解析应成功");
    assert_eq!(frames[0].retry, Some(2000));
    assert_eq!(parser.retry_ms(), Some(2000));

    // 空值 / 带单位 / 负数都按规范忽略，且不覆盖已生效的值。
    for raw in [
        "retry:\ndata: b\n\n".as_bytes(),
        b"retry: 10ms\ndata: c\n\n",
        b"retry: -5\ndata: d\n\n",
    ] {
        let frames = parser.push(raw).expect("解析应成功");
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].retry, None);
        assert_eq!(parser.retry_ms(), Some(2000));
    }
}

#[test]
fn last_event_id_persists_ignores_nul_and_resets() {
    let mut parser = SseParser::new();

    let frames = parser.push(b"id: 1\ndata: a\n\n").expect("解析应成功");
    assert_eq!(frames[0].id.as_deref(), Some("1"));
    assert_eq!(parser.last_event_id(), Some("1"));

    // 下一帧没写 id：帧自身 id 为 None，但 last event id 保留。
    let frames = parser.push(b"data: b\n\n").expect("解析应成功");
    assert_eq!(frames[0].id, None);
    assert_eq!(parser.last_event_id(), Some("1"));

    // id 含 NUL 按规范忽略整个字段。
    let frames = parser.push(b"id: 9\0bad\ndata: c\n\n").expect("解析应成功");
    assert_eq!(frames[0].id, None);
    assert_eq!(parser.last_event_id(), Some("1"));

    // 空 id 清空 last event id。
    let frames = parser.push(b"id:\ndata: d\n\n").expect("解析应成功");
    assert_eq!(frames[0].id.as_deref(), Some(""));
    assert_eq!(parser.last_event_id(), None);
}

#[test]
fn frames_without_data_are_not_dispatched() {
    let mut parser = SseParser::new();
    let frames = parser.push(b"id: 5\nretry: 10\n\n").expect("解析应成功");
    assert!(frames.is_empty(), "没有 data 的帧不派发");
    assert_eq!(
        parser.last_event_id(),
        None,
        "无 data 时 id 不落到 last event id"
    );
    assert_eq!(parser.retry_ms(), Some(10), "retry 字段即时生效");
    assert_eq!(parser.pending_data_len(), 0);
}

#[test]
fn rejects_oversized_field() {
    let mut parser = SseParser::with_limits(1024, 16).expect("上限构造");
    let err = parser
        .push(b"data: 0123456789abcdefXXXX\n\n")
        .expect_err("超过字段上限必须报错");
    match err {
        SseError::FieldTooLarge {
            field,
            bytes,
            limit,
        } => {
            assert_eq!(field, "data");
            assert_eq!(limit, 16);
            assert!(bytes > 16, "bytes={bytes}");
        }
        other => panic!("期望 FieldTooLarge，得到 {other:?}"),
    }
}

#[test]
fn rejects_oversized_event_across_data_lines() {
    let mut parser = SseParser::with_limits(64, 64).expect("上限构造");
    let mut raw = String::new();
    for index in 0..6 {
        raw.push_str(&format!("data: chunk-{index}-0123456789\n"));
    }
    raw.push('\n');

    let err = parser
        .push(raw.as_bytes())
        .expect_err("超过事件上限必须报错");
    match err {
        SseError::EventTooLarge { bytes, limit } => {
            assert_eq!(limit, 64);
            assert!(bytes > 64, "bytes={bytes}");
        }
        other => panic!("期望 EventTooLarge，得到 {other:?}"),
    }
}

#[test]
fn reports_invalid_utf8() {
    let mut parser = SseParser::new();
    let err = parser
        .push(b"data: \xFF\xFE\n\n")
        .expect_err("非法 UTF-8 必须报错");
    assert!(matches!(err, SseError::InvalidUtf8 { .. }), "got {err:?}");
}

#[test]
fn zero_limits_are_rejected() {
    assert_eq!(
        SseParser::with_limits(0, 16).expect_err("0 事件上限非法"),
        SseError::InvalidLimit
    );
    assert_eq!(
        SseParser::with_limits(16, 0).expect_err("0 字段上限非法"),
        SseError::InvalidLimit
    );
}

#[test]
fn finish_discards_unterminated_event() {
    let mut parser = SseParser::new();
    let frames = parser.push(b"id: 3\ndata: partial").expect("解析应成功");
    assert!(frames.is_empty());
    assert!(parser.pending_data_len() > 0);

    parser.finish();

    assert_eq!(parser.pending_data_len(), 0);
    assert_eq!(
        parser.last_event_id(),
        None,
        "未派发的事件不更新 last event id"
    );
}

#[test]
fn default_parser_uses_config_limits() {
    // 默认上限应与 config 里的常量一致（1 MiB 级别），而不是 0 或无穷。
    let mut parser = SseParser::default();
    let small = parser.push(b"data: ok\n\n").expect("解析应成功");
    assert_eq!(small.len(), 1);
}
