//! 本地同意框的“受控、可理解但已脱敏”的动作预览。
//!
//! 预览只在**本机内存**里交给前景同意 UI：不进入 [`super::consent::GrantRecord`]、不进入
//! [`super::audit::AuditEvent`]、不经过服务器协议，也不写入任何日志。它属于
//! [`super::consent::ConsentPromptRequest`]，而该请求本来就不会被持久化。
//!
//! 生成规则按“拿不准就隐藏”处理：
//!
//! - 参数名包含 `password` / `passwd` / `passphrase` / `secret` / `token` / `key` /
//!   `credential` / `cookie` / `authorization` / `otp` 的字段，其值一律显示为 `<redacted>`
//!   （嵌套对象/数组递归处理；`key` 是子串匹配，所以 `hotkey`、`api_key` 也会被隐藏）；
//! - 字符串值看起来像凭据（含 `password`、`secret`、`token`、`密码`、`口令`、`私钥` 等）时
//!   整段隐藏为 `<redacted: credential-like text>` 并标记 `sensitive_input`；引擎无法准确
//!   判断任意文本是不是密码，所以这种保守隐藏加明确警告是唯一的处理方式；
//! - 字符串里的换行/制表符转义成 `\n` / `\t` 等可见文本，其余控制字符和双向文本控制符
//!   替换为空格；每个值按 [`CONSENT_PREVIEW_VALUE_CHARS`] 截断，整段摘要按
//!   [`CONSENT_PREVIEW_MAX_CHARS`] 截断；
//! - 只读工具（`get_*` / `list_*` 等）标注 `Read-only`，无参数时显示目标为当前桌面/焦点窗口；
//!   其它工具标注 `Action`，`click` / `scroll` 等会直接显示坐标等关键参数。

use std::fmt;

use serde_json::{Map, Value};

use super::CUA_CAPABILITY_PREFIX;

/// 单个值预览的最大字符数（Unicode 标量）。
pub const CONSENT_PREVIEW_VALUE_CHARS: usize = 96;
/// 整段参数摘要的最大字符数（Unicode 标量）。
pub const CONSENT_PREVIEW_MAX_CHARS: usize = 640;
/// 预览里最多展示的顶层/嵌套字段数；其余只显示数量。
pub const CONSENT_PREVIEW_MAX_FIELDS: usize = 12;
/// 预览里最多展示的数组元素数；其余只显示数量。
pub const CONSENT_PREVIEW_MAX_ITEMS: usize = 4;
/// 递归预览的最大对象深度。
const CONSENT_PREVIEW_MAX_DEPTH: usize = 3;

/// 高风险的提示（由引擎生成，UI 可直接展示）。
pub const HIGH_RISK_WARNING: &str = "HIGH RISK: this tool can type text, change values, run scripts, launch or end apps, or use the clipboard/browser. It cannot reliably detect a password typed into a generic text field: never approve an unexpected action or password entry.";
/// 含凭据类字段/文本的提示。
pub const SENSITIVE_INPUT_WARNING: &str = "This request contains password/secret/token/key-like fields or credential-like text. Their values are hidden in this preview and are never logged, but approving still lets the tool use the real values with the current user's privileges. Only approve if you expected this.";

/// 只读/观察类工具的本地名（`get_*`、`list_*` 等）。
const READ_ONLY_TOOLS: &[&str] = &[
    "check_permissions",
    "debug_window_info",
    "get_accessibility_tree",
    "get_agent_cursor_state",
    "get_browser_state",
    "get_config",
    "get_cursor_position",
    "get_desktop_state",
    "get_guide",
    "get_recording_state",
    "get_screen_size",
    "get_session",
    "get_window_state",
    "health_report",
    "list_apps",
    "list_sessions",
    "list_windows",
    "parse_visual_regions",
    "verify_state",
];

/// 同意框里的动作预览（已脱敏、已截断，只应在本地 UI 内存中使用）。
#[derive(Clone, PartialEq, Eq)]
pub struct ConsentPreview {
    /// 本地工具名（去掉 `cua-driver_` 前缀），已清理控制字符并限制长度。
    pub tool: String,
    /// 单行动作摘要：`Action: click — {x: 10, y: 20}` 或
    /// `Read-only: get_screen_size — no arguments; target: current desktop / focused window`。
    pub summary: String,
    /// 是否有字段值/文本被隐藏为 `<redacted>`。
    pub redacted: bool,
    /// 是否遇到密码/密钥/令牌类字段名或凭据类文本（UI 应额外醒目警告）。
    pub sensitive_input: bool,
    /// 预置的高风险/敏感提示；UI 也可以根据 `high_risk` 与 `sensitive_input` 自行拼接。
    pub warning: Option<String>,
}

/// 手写 `Debug`：预览摘要可能包含将被输入的普通文本，绝不能被不小心写进日志/错误报告。
impl fmt::Debug for ConsentPreview {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ConsentPreview")
            .field("tool", &self.tool)
            .field("summary", &"<local redacted preview>")
            .field("redacted", &self.redacted)
            .field("sensitive_input", &self.sensitive_input)
            .field("warning", &self.warning.as_ref().map(|_| "<local warning>"))
            .finish()
    }
}

/// 生成一次调用的动作预览。`capability` 可以是能力名或本地工具名；`high_risk` 用于生成
/// 预置警告（`ConsentPromptRequest::high_risk` 仍是最终展示依据）。
pub fn build_consent_preview(
    capability: &str,
    arguments: &Map<String, Value>,
    high_risk: bool,
) -> ConsentPreview {
    let tool = local_tool_name(capability);
    let mut context = RenderContext::default();
    let mut summary = if is_read_only_tool(&tool) {
        format!("Read-only: {tool}")
    } else {
        format!("Action: {tool}")
    };
    if arguments.is_empty() {
        summary.push_str(" — no arguments");
        if is_read_only_tool(&tool) {
            summary.push_str("; target: current desktop / focused window");
        }
    } else {
        summary.push_str(" — ");
        summary.push_str(&render_fields(arguments, 0, &mut context));
    }
    let summary = clip_chars(&summary, CONSENT_PREVIEW_MAX_CHARS);
    let mut warnings = Vec::new();
    if high_risk {
        warnings.push(HIGH_RISK_WARNING);
    }
    if context.sensitive_input {
        warnings.push(SENSITIVE_INPUT_WARNING);
    }
    ConsentPreview {
        tool,
        summary,
        redacted: context.redacted,
        sensitive_input: context.sensitive_input,
        warning: (!warnings.is_empty()).then(|| warnings.join(" ")),
    }
}

/// 能力名/本地名去掉 `cua-driver_` 前缀并清理控制字符；仅用于展示。
pub fn local_tool_name(capability: &str) -> String {
    let local = capability
        .strip_prefix(CUA_CAPABILITY_PREFIX)
        .unwrap_or(capability);
    clip_chars(&escape_text(local), 64)
}

/// 是否为只读/观察类工具（按已审查的 0.73.7 本地工具名）。
pub fn is_read_only_tool(capability: &str) -> bool {
    let local = capability
        .strip_prefix(CUA_CAPABILITY_PREFIX)
        .unwrap_or(capability);
    READ_ONLY_TOOLS.contains(&local)
}

#[derive(Default)]
struct RenderContext {
    redacted: bool,
    sensitive_input: bool,
}

/// 参数名是否属于敏感字段。`key` 用子串匹配（`hotkey`、`api_key` 等也算），宁可多隐藏。
fn is_sensitive_key(key: &str) -> bool {
    let lower = key.to_ascii_lowercase();
    [
        "password",
        "passwd",
        "passphrase",
        "secret",
        "token",
        "key",
        "credential",
        "cookie",
        "authorization",
        "otp",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

/// 字符串值是否看起来像凭据。无法准确判断任意文本，因此命中这些词就整段隐藏并警告。
fn is_sensitive_text(value: &str) -> bool {
    let lower = value.to_lowercase();
    [
        "password",
        "passwd",
        "passphrase",
        "secret",
        "token",
        "api key",
        "api_key",
        "apikey",
        "private key",
        "access key",
        "credential",
        "authorization:",
        "bearer ",
        "cookie:",
        "密码",
        "口令",
        "验证码",
        "私钥",
        "凭据",
        "密钥",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

fn is_direction_control(character: char) -> bool {
    matches!(
        character,
        '\u{061C}'
            | '\u{200B}'..='\u{200F}'
            | '\u{202A}'..='\u{202E}'
            | '\u{2066}'..='\u{2069}'
            | '\u{FEFF}'
    )
}

/// 把字符串变成单行可展示文本：换行/制表符转义为可见序列，其余控制字符与双向控制符替换为
/// 空格。输出不包含任何控制字符。
fn escape_text(value: &str) -> String {
    let mut out = String::with_capacity(value.len().min(256));
    for character in value.chars() {
        match character {
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            character if character.is_control() || is_direction_control(character) => out.push(' '),
            character => out.push(character),
        }
    }
    out
}

fn clip_chars(input: &str, max_chars: usize) -> String {
    if input.chars().count() <= max_chars {
        return input.to_owned();
    }
    let mut out: String = input.chars().take(max_chars.saturating_sub(1)).collect();
    out.push('…');
    out
}

fn preview_string(value: &str) -> String {
    let escaped = escape_text(value);
    let total = value.chars().count();
    if escaped.chars().count() <= CONSENT_PREVIEW_VALUE_CHARS {
        escaped
    } else {
        let mut out: String = escaped.chars().take(CONSENT_PREVIEW_VALUE_CHARS).collect();
        out.push('…');
        out.push_str(&format!(
            "(+{} more chars)",
            total.saturating_sub(CONSENT_PREVIEW_VALUE_CHARS)
        ));
        out
    }
}

fn render_value(value: &Value, depth: usize, context: &mut RenderContext) -> String {
    match value {
        Value::Null => "null".to_owned(),
        Value::Bool(boolean) => boolean.to_string(),
        Value::Number(number) => clip_chars(&number.to_string(), 48),
        Value::String(text) => {
            if is_sensitive_text(text) {
                context.redacted = true;
                context.sensitive_input = true;
                "<redacted: credential-like text>".to_owned()
            } else {
                format!("\"{}\"", preview_string(text))
            }
        }
        Value::Array(items) => {
            if depth >= CONSENT_PREVIEW_MAX_DEPTH {
                return format!("[{} item(s) hidden]", items.len());
            }
            let mut out = String::from("[");
            for (index, item) in items.iter().take(CONSENT_PREVIEW_MAX_ITEMS).enumerate() {
                if index > 0 {
                    out.push_str(", ");
                }
                out.push_str(&render_value(item, depth + 1, context));
            }
            if items.len() > CONSENT_PREVIEW_MAX_ITEMS {
                out.push_str(&format!(
                    ", …(+{} items)",
                    items.len() - CONSENT_PREVIEW_MAX_ITEMS
                ));
            }
            out.push(']');
            out
        }
        Value::Object(object) => render_fields(object, depth + 1, context),
    }
}

fn render_fields(fields: &Map<String, Value>, depth: usize, context: &mut RenderContext) -> String {
    if fields.is_empty() {
        return "(none)".to_owned();
    }
    if depth > CONSENT_PREVIEW_MAX_DEPTH {
        return format!("{{… {} field(s) hidden}}", fields.len());
    }
    let mut out = String::from("{");
    for (index, (key, value)) in fields.iter().enumerate() {
        if index >= CONSENT_PREVIEW_MAX_FIELDS {
            out.push_str(&format!(
                ", …(+{} fields)",
                fields.len() - CONSENT_PREVIEW_MAX_FIELDS
            ));
            break;
        }
        if index > 0 {
            out.push_str(", ");
        }
        out.push_str(&clip_chars(&escape_text(key), 48));
        out.push_str(": ");
        if is_sensitive_key(key) {
            context.redacted = true;
            context.sensitive_input = true;
            out.push_str("<redacted>");
        } else {
            out.push_str(&render_value(value, depth, context));
        }
    }
    out.push('}');
    out
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn args(value: Value) -> Map<String, Value> {
        value.as_object().cloned().expect("json object")
    }

    #[test]
    fn preview_shows_click_coordinates_and_read_only_target() {
        let click =
            build_consent_preview("cua-driver_click", &args(json!({"x": 120, "y": 340})), true);
        assert_eq!(click.tool, "click");
        assert!(click.summary.starts_with("Action: click"));
        assert!(click.summary.contains("x: 120"));
        assert!(click.summary.contains("y: 340"));
        assert!(!click.redacted);
        assert!(!click.sensitive_input);
        assert!(
            click
                .warning
                .as_deref()
                .is_some_and(|warning| warning.contains("HIGH RISK"))
        );

        let scroll = build_consent_preview(
            "cua-driver_scroll",
            &args(json!({"x": 10, "y": 20, "direction": "down", "amount": 5})),
            true,
        );
        assert!(scroll.summary.contains("x: 10"));
        assert!(scroll.summary.contains("y: 20"));
        assert!(scroll.summary.contains("direction: \"down\""));

        let read_only = build_consent_preview("cua-driver_get_screen_size", &Map::new(), false);
        assert!(read_only.summary.starts_with("Read-only: get_screen_size"));
        assert!(
            read_only
                .summary
                .contains("current desktop / focused window")
        );
        assert!(read_only.warning.is_none());

        let raw_name = build_consent_preview("get_screen_size", &Map::new(), false);
        assert_eq!(raw_name.tool, "get_screen_size");
        assert!(is_read_only_tool("cua-driver_get_screen_size"));
        assert!(!is_read_only_tool("cua-driver_click"));
    }

    #[test]
    fn preview_redacts_sensitive_fields_including_nested_objects() {
        let preview = build_consent_preview(
            "cua-driver_type_text",
            &args(json!({
                "username": "alice",
                "password": "hunter2-TOPSECRET",
                "nested": {"api_token": "tok_ABC123", "note": "hello"},
                "hotkey": "ctrl+shift+s"
            })),
            true,
        );
        assert!(preview.redacted);
        assert!(preview.sensitive_input);
        assert!(!preview.summary.contains("hunter2-TOPSECRET"));
        assert!(!preview.summary.contains("tok_ABC123"));
        assert!(!preview.summary.contains("ctrl+shift+s"));
        assert!(preview.summary.contains("username: \"alice\""));
        assert!(preview.summary.contains("password: <redacted>"));
        assert!(preview.summary.contains("api_token: <redacted>"));
        assert!(preview.summary.contains("note: \"hello\""));
    }

    #[test]
    fn preview_redacts_credential_like_text_and_warns() {
        let preview = build_consent_preview(
            "cua-driver_type_text",
            &args(json!({"text": "my password is hunter2, type it"})),
            true,
        );
        assert!(preview.redacted);
        assert!(preview.sensitive_input);
        assert!(!preview.summary.contains("hunter2"));
        assert!(preview.summary.contains("credential-like text"));
        let warning = preview.warning.expect("warning");
        assert!(warning.contains("HIGH RISK"));
        assert!(warning.contains("password/secret/token/key"));
    }

    #[test]
    fn preview_truncates_long_text_and_cleans_control_characters() {
        let long_text = format!(
            "line1\nline2\t\u{0007}\u{001b}[31m\u{202e}\u{200b}{}",
            "x".repeat(600)
        );
        let preview = build_consent_preview(
            "cua-driver_type_text",
            &args(json!({"text": long_text})),
            false,
        );
        assert!(
            !preview.summary.chars().any(char::is_control),
            "preview must not contain control characters: {:?}",
            preview.summary
        );
        assert!(!preview.summary.contains('\u{202e}'));
        assert!(!preview.summary.contains('\u{200b}'));
        assert!(preview.summary.contains("line1\\nline2\\t"));
        assert!(preview.summary.contains('…'));
        assert!(preview.summary.contains("more chars"));
        assert!(
            preview.summary.chars().count() <= CONSENT_PREVIEW_MAX_CHARS,
            "summary length {} exceeds cap",
            preview.summary.chars().count()
        );
        assert!(!preview.summary.contains(&"x".repeat(200)));
        assert!(!preview.summary.contains('\u{0007}'));
    }

    #[test]
    fn preview_limits_field_count_and_marks_missing_arguments() {
        let mut too_many = Map::new();
        for index in 0..40 {
            too_many.insert(format!("field_{index:02}"), json!(index));
        }
        let preview = build_consent_preview("cua-driver_run_steps", &too_many, true);
        assert!(preview.summary.contains("+28 fields"));
        assert!(preview.summary.chars().count() <= CONSENT_PREVIEW_MAX_CHARS);

        let empty = build_consent_preview("cua-driver_get_screen_size", &Map::new(), false);
        assert!(empty.summary.contains("no arguments"));
    }

    #[test]
    fn preview_debug_never_prints_the_local_text_preview() {
        let preview = build_consent_preview(
            "cua-driver_type_text",
            &args(json!({"text": "typed-secret-42"})),
            true,
        );
        let debug = format!("{preview:?}");
        assert!(debug.contains("ConsentPreview"));
        assert!(debug.contains("local redacted preview"));
        assert!(!debug.contains("typed-secret-42"));
    }
}
