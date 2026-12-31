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
//! - 字符串值看起来像凭据时整段隐藏为 `<redacted: credential-like text>` 并标记
//!   `sensitive_input`。除 `password` / `secret` / `token` / `密码` / `口令` / `私钥` 等关键词外，
//!   还识别常见 token 前缀（`ghp_` / `gho_` / `sk-` / `pk-` / `xoxb-` / `AKIA` 等）、JWT、
//!   `Bearer` / `Basic` 后的长串、URL userinfo（`https://user:pass@host`）、敏感查询参数
//!   （`access_token=` / `api_key=` / `key=` 等）、私钥块，以及高熵 / 不透明长串（长 hex、
//!   base64、多字符类混合文本）。无法准确判断任意文本是不是密码，所以拿不准时宁可整段隐藏；
//!   命中后不展示原文片段，也不追加原文长度细节；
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

/// 文本中一出现即视为凭据的关键词（大小写不敏感）。
const CREDENTIAL_TEXT_KEYWORDS: &[&str] = &[
    "password",
    "passwd",
    "passphrase",
    "secret",
    "token",
    "api key",
    "api_key",
    "apikey",
    "api-key",
    "private key",
    "private_key",
    "privatekey",
    "access key",
    "access_key",
    "accesskey",
    "credential",
    "authorization:",
    "bearer ",
    "cookie:",
    "x-api-key",
    "密码",
    "口令",
    "验证码",
    "私钥",
    "凭据",
    "密钥",
];

/// 高置信度的凭据前缀（按 ASCII 小写比较）。前缀前必须是非单词边界，后接至少 4 个
/// token 字符，避免把 `risk-free` 之类的普通文本误判为 `sk-` 凭据。
const CREDENTIAL_PREFIXES: &[&str] = &[
    "ghp_",
    "gho_",
    "ghu_",
    "ghs_",
    "ghr_",
    "github_pat_",
    "sk-",
    "sk_",
    "pk-",
    "pk_",
    "rk-",
    "rk_",
    "xoxb-",
    "xoxp-",
    "xoxa-",
    "xoxr-",
    "xoxs-",
    "xapp-",
    "aiza",
    "ya29.",
    "glpat-",
    "npm_",
    "pypi-",
    "hf_",
    "dop_v1_",
    "gsk_",
    "xai-",
    "pplx-",
    "r8_",
    "shpat_",
    "shpss_",
    "shpca_",
    "shppa_",
    "sq0atp-",
    "sq0csp-",
];

/// 字符串值是否看起来像凭据。无法准确判断任意文本，因此命中任意高置信度规则就整段隐藏。
fn is_sensitive_text(value: &str) -> bool {
    let lower = value.to_lowercase();
    if CREDENTIAL_TEXT_KEYWORDS
        .iter()
        .any(|needle| lower.contains(needle))
    {
        return true;
    }
    let ascii_lower = value.to_ascii_lowercase();
    has_credential_prefix(&ascii_lower)
        || has_aws_access_key_id(value)
        || has_url_userinfo(value)
        || has_sensitive_query_parameter(value)
        || has_jwt(value)
        || has_authorization_scheme_token(value, &ascii_lower)
        || contains_high_entropy_token(value)
        || contains_mixed_class_opaque_token(value)
}

fn is_credential_token_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'/' | b'=' | b'_' | b'-' | b'.')
}

fn has_credential_prefix(ascii_lower: &str) -> bool {
    let bytes = ascii_lower.as_bytes();
    for prefix in CREDENTIAL_PREFIXES {
        let mut search_from = 0;
        while let Some(offset) = ascii_lower[search_from..].find(prefix) {
            let start = search_from + offset;
            let boundary_before = start == 0 || {
                let previous = bytes[start - 1];
                !previous.is_ascii_alphanumeric() && previous != b'_'
            };
            if boundary_before {
                let token_chars = bytes[start + prefix.len()..]
                    .iter()
                    .take_while(|byte| is_credential_token_byte(**byte))
                    .count();
                if token_chars >= 4 {
                    return true;
                }
            }
            search_from = start + prefix.len();
        }
    }
    false
}

/// AWS access key id：`AKIA` / `ASIA` 等大写前缀后跟至少 12 位大写字母或数字。
/// 这里要求原始大小写与固定长度特征，避免把 `Asia-pacific` 之类的普通文本当成凭据。
fn has_aws_access_key_id(value: &str) -> bool {
    let bytes = value.as_bytes();
    for prefix in [
        "AKIA", "ASIA", "AGPA", "AIDA", "AROA", "AIPA", "ANPA", "ANVA", "APKA",
    ] {
        let mut search_from = 0;
        while let Some(offset) = value[search_from..].find(prefix) {
            let start = search_from + offset;
            let boundary_before = start == 0 || {
                let previous = bytes[start - 1];
                !previous.is_ascii_alphanumeric() && previous != b'_'
            };
            if boundary_before {
                let suffix = &bytes[start + prefix.len()..];
                let key_chars = suffix
                    .iter()
                    .take_while(|byte| byte.is_ascii_uppercase() || byte.is_ascii_digit())
                    .count();
                if key_chars >= 12 {
                    return true;
                }
            }
            search_from = start + prefix.len();
        }
    }
    false
}

/// `scheme://userinfo@host`：只要 authority 里出现 `@` 就当作带 userinfo 的 URL。
fn has_url_userinfo(value: &str) -> bool {
    let mut search_from = 0;
    while let Some(offset) = value[search_from..].find("://") {
        let authority_start = search_from + offset + 3;
        let rest = &value[authority_start..];
        let authority_end = rest
            .find(|character: char| {
                character == '/'
                    || character == '?'
                    || character == '#'
                    || character.is_whitespace()
            })
            .unwrap_or(rest.len());
        if rest[..authority_end].contains('@') {
            return true;
        }
        search_from = authority_start;
    }
    false
}

fn is_query_name_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.' | b'[' | b']' | b'%')
}

fn is_sensitive_query_name(name: &str) -> bool {
    let normalized = name
        .trim_matches(|character| character == '[' || character == ']')
        .to_ascii_lowercase()
        .replace('-', "_");
    matches!(
        normalized.as_str(),
        "key"
            | "api_key"
            | "apikey"
            | "private_key"
            | "privatekey"
            | "access_key"
            | "accesskey"
            | "pass"
            | "pwd"
            | "auth"
            | "authorization"
            | "sig"
            | "signature"
    ) || normalized.contains("token")
        || normalized.contains("secret")
        || normalized.contains("password")
        || normalized.contains("passwd")
        || normalized.contains("credential")
        || normalized.contains("signature")
        || normalized.contains("session")
}

/// 识别任意上下文中的 `name=value` 参数；参数名按大小写不敏感、`-`/`_` 等价比较。
/// 只比较参数名，所以 `?monkey=1` 之类的普通参数不会命中 `key=`。
fn has_sensitive_query_parameter(value: &str) -> bool {
    let bytes = value.as_bytes();
    let mut search_from = 0;
    while let Some(offset) = value[search_from..].find('=') {
        let equals = search_from + offset;
        let mut name_start = equals;
        while name_start > 0 && is_query_name_byte(bytes[name_start - 1]) {
            name_start -= 1;
        }
        if name_start < equals && is_sensitive_query_name(&value[name_start..equals]) {
            return true;
        }
        search_from = equals + 1;
        if search_from >= value.len() {
            break;
        }
    }
    false
}

fn is_jwt_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.')
}

fn looks_like_jwt(token: &str) -> bool {
    if token.len() < 20 || !token.starts_with("eyJ") {
        return false;
    }
    let mut segments = token.split('.');
    let Some(header) = segments.next() else {
        return false;
    };
    let Some(payload) = segments.next() else {
        return false;
    };
    let Some(_signature) = segments.next() else {
        return false;
    };
    header.len() >= 8 && payload.len() >= 4 && segments.next().is_none()
}

/// JWT（`eyJ...JWT`）可以是独立的 token，也可以出现在普通文本 / URL 中。
fn has_jwt(value: &str) -> bool {
    let bytes = value.as_bytes();
    let mut token_start = 0;
    for index in 0..=bytes.len() {
        let boundary = index == bytes.len() || !is_jwt_byte(bytes[index]);
        if boundary {
            if index > token_start && looks_like_jwt(&value[token_start..index]) {
                return true;
            }
            token_start = index + 1;
        }
    }
    false
}

/// `Bearer <token>` / `Basic <token>`。`Bearer ` 也由关键词规则覆盖；这里额外识别 Base64
/// 形态的 Basic 凭据，同时避免把 `Basic authentication` 这样的普通短语误判。
fn has_authorization_scheme_token(value: &str, ascii_lower: &str) -> bool {
    let bytes = ascii_lower.as_bytes();
    for scheme in ["bearer", "basic"] {
        let mut search_from = 0;
        while let Some(offset) = ascii_lower[search_from..].find(scheme) {
            let start = search_from + offset;
            let boundary_before = start == 0 || {
                let previous = bytes[start - 1];
                !previous.is_ascii_alphanumeric() && previous != b'_'
            };
            let mut cursor = start + scheme.len();
            let mut separated = false;
            while cursor < bytes.len() && bytes[cursor].is_ascii_whitespace() {
                separated = true;
                cursor += 1;
            }
            if boundary_before && separated {
                let token_start = cursor;
                while cursor < value.len() && is_credential_token_byte(value.as_bytes()[cursor]) {
                    cursor += 1;
                }
                let token = &value[token_start..cursor];
                if token.len() >= 8
                    && (token
                        .bytes()
                        .any(|byte| byte.is_ascii_uppercase() || byte.is_ascii_digit())
                        || token.contains('=')
                        || token.contains('+')
                        || token.contains('/'))
                {
                    return true;
                }
            }
            search_from = start + scheme.len();
        }
    }
    false
}

fn is_opaque_token_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'=')
}

fn byte_entropy(bytes: &[u8]) -> f64 {
    if bytes.is_empty() {
        return 0.0;
    }
    let mut counts = [0usize; 256];
    for byte in bytes {
        counts[*byte as usize] += 1;
    }
    let total = bytes.len() as f64;
    counts
        .iter()
        .filter(|count| **count > 0)
        .map(|count| {
            let probability = *count as f64 / total;
            -probability * probability.log2()
        })
        .sum()
}

fn distinct_byte_count(bytes: &[u8]) -> usize {
    let mut seen = [false; 256];
    let mut count = 0;
    for byte in bytes {
        let index = *byte as usize;
        if !seen[index] {
            seen[index] = true;
            count += 1;
        }
    }
    count
}

fn ascii_class_flags(bytes: &[u8]) -> (bool, bool, bool, bool) {
    let mut lower = false;
    let mut upper = false;
    let mut digit = false;
    let mut other = false;
    for byte in bytes {
        match *byte {
            b'a'..=b'z' => lower = true,
            b'A'..=b'Z' => upper = true,
            b'0'..=b'9' => digit = true,
            _ => other = true,
        }
    }
    (lower, upper, digit, other)
}

/// 不透明长串：长 hex、base64，或长度 + 多字符类 + 高熵同时成立的 token。
/// 逐字符类要求避免把 `x` 重复 600 次、普通长单词或短中文文本误当成凭据。
fn looks_like_opaque_token(token: &str) -> bool {
    let bytes = token.as_bytes();
    let length = bytes.len();
    if length < 24 {
        return false;
    }
    if length >= 32 && bytes.iter().all(|byte| byte.is_ascii_hexdigit()) {
        let has_digit = bytes.iter().any(|byte| byte.is_ascii_digit());
        let has_alpha = bytes.iter().any(|byte| byte.is_ascii_alphabetic());
        if has_digit && has_alpha && distinct_byte_count(bytes) >= 8 && byte_entropy(bytes) >= 3.0 {
            return true;
        }
    }
    let (lower, upper, digit, _) = ascii_class_flags(bytes);
    let distinct = distinct_byte_count(bytes);
    let bits = byte_entropy(bytes);
    (length >= 32 && lower && upper && digit && distinct >= 8 && bits >= 3.2)
        || (length >= 32 && lower && upper && distinct >= 14 && bits >= 4.2)
        || (length >= 28 && token.ends_with('=') && lower && upper && distinct >= 12 && bits >= 3.8)
        || (length >= 28 && lower && digit && !upper && distinct >= 12 && bits >= 3.9)
        || (length >= 28 && upper && digit && !lower && distinct >= 10 && bits >= 3.5)
        || (length >= 24 && lower && upper && digit && distinct >= 12 && bits >= 3.8)
}

fn contains_high_entropy_token(value: &str) -> bool {
    value.split_whitespace().any(|chunk| {
        let looks_like_url = chunk.contains("://")
            || chunk.starts_with("www.")
            || (chunk.contains('/') && chunk.split('/').next().unwrap_or("").contains('.'));
        if looks_like_url {
            // 普通 URL 的 authority / path 不参与不透明长串判断，避免把可读的路径 slug 当成
            // 密钥；查询串与 fragment 仍要检查，其中的高熵凭据即使参数名普通也会被隐藏。
            return chunk
                .split_once('?')
                .map(|(_, query)| query)
                .or_else(|| chunk.split_once('#').map(|(_, fragment)| fragment))
                .is_some_and(contains_high_entropy_token_in_chunk);
        }
        contains_high_entropy_token_in_chunk(chunk)
    })
}

fn contains_high_entropy_token_in_chunk(value: &str) -> bool {
    let bytes = value.as_bytes();
    let mut token_start = 0;
    for index in 0..=bytes.len() {
        let boundary = index == bytes.len() || !is_opaque_token_byte(bytes[index]);
        if boundary {
            if index > token_start && looks_like_opaque_token(&value[token_start..index]) {
                return true;
            }
            token_start = index + 1;
        }
    }
    false
}

fn looks_like_url_path_or_email(token: &str) -> bool {
    if token.contains("://")
        || token.contains('/')
        || token.contains('\\')
        || token.starts_with("www.")
    {
        return true;
    }
    if let Some((local, domain)) = token.split_once('@') {
        if !local.is_empty()
            && domain.contains('.')
            && domain.split('.').all(|label| {
                !label.is_empty()
                    && label
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
            })
        {
            return true;
        }
    }
    token.contains('.')
        && token.split('.').all(|label| {
            !label.is_empty()
                && label
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        })
}

/// 混合字符类的长 token（16 字符以上的大小写 + 数字混合串，例如带 `-`/`_` 的 base64url
/// 或随机密码）。普通 URL、文件路径、邮箱和域名不在此处隐藏；它们仍会经过前缀 / 查询参数 /
/// 高熵规则的检查。
fn contains_mixed_class_opaque_token(value: &str) -> bool {
    for raw in value.split_whitespace() {
        let token = raw.trim_matches(|character: char| {
            matches!(
                character,
                '"' | '\'' | '`' | '(' | ')' | '[' | ']' | '{' | '}' | ',' | ';' | ':'
            )
        });
        if token.len() < 16 || !token.is_ascii() || looks_like_url_path_or_email(token) {
            continue;
        }
        let bytes = token.as_bytes();
        let (lower, upper, digit, _) = ascii_class_flags(bytes);
        if !(lower && upper && digit) {
            continue;
        }
        if distinct_byte_count(bytes) >= 8 && byte_entropy(bytes) >= 3.0 {
            return true;
        }
    }
    false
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
    fn preview_redacts_common_credential_shapes_without_fragments() {
        let credentials = [
            ("ghp_", "ghp_1234567890abcdefghijklmnopqrstuvwxyzABCD"),
            ("gho_", "gho_1234567890abcdefghijklmnopqrstuvwxyzABCD"),
            ("ghu_", "ghu_1234567890abcdefghijklmnopqrstuvwxyzABCD"),
            ("ghs_", "ghs_1234567890abcdefghijklmnopqrstuvwxyzABCD"),
            (
                "github_pat_",
                "github_pat_11ABCDEFG0123456789_abcdefghijklmnopqrstuvwxyz",
            ),
            ("sk-", "sk-proj-AbCdEf0123456789GhIjKlMnOpQrStUvWxYz"),
            ("pk_", "pk_live_AbCdEf0123456789GhIjKlMnOpQrSt"),
            (
                "xoxb-",
                concat!("xoxb-", "123456789012-123456789012-AbCdEfGhIjKlMnOpQrStUvWx"),
            ),
            (
                "xoxp-",
                concat!("xoxp-", "123456789012-123456789012-AbCdEfGhIjKlMnOpQrStUvWx"),
            ),
            ("AKIA", "AKIAIOSFODNN7EXAMPLE"),
            ("ASIA", "ASIAIOSFODNN7EXAMPLE"),
            (
                "JWT",
                "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.SflKxwRJSMeKKF2QT4fwpMeJf36POk6yJV_adQssw5c",
            ),
            ("Bearer", "Bearer AbCdEf0123456789GhIjKlMnOpQrStUvWxYz"),
            ("Basic", "Basic dXNlcjpwYXNz"),
            ("URL userinfo", "https://user:pass@example.com/private"),
            (
                "access_token query",
                "https://example.com/callback?access_token=AbCdEf0123456789",
            ),
            (
                "api_key query",
                "https://example.com/api?api_key=AbCdEf0123456789",
            ),
            (
                "key query",
                "https://example.com/download?file=report&key=AbCdEf0123456789",
            ),
            (
                "PEM private key",
                "-----BEGIN PRIVATE KEY-----\nMIIEvQIBADANBgkqhkiG9w0BAQEFAASC\n-----END PRIVATE KEY-----",
            ),
            (
                "long hex",
                "9f8a7b6c5d4e3f2a1b0c9d8e7f6a5b4c3d2e1f0a9b8c7d6e",
            ),
            (
                "long base64",
                "QWxhZGRpbjpvcGVuIHNlc2FtZQ1234567890AbCdEfGhIjKlMnOpQrStUvWxYz",
            ),
            (
                "padded base64 without digits",
                "QWxhZGRpbjpvcGVuIHNlc2FtZQ==",
            ),
            (
                "base64url with separators",
                "AbCdEf0123456789GhIjKlMnOpQrStUvWxYz-_AbCdEf0123456789GhIjKl",
            ),
            ("short mixed alphanumeric", "Zx9Qw2Er7Ty4Ui8Op1"),
            ("mixed-class password", "Xk9!mQ2@vR7#pL4$wN8&zT1"),
        ];
        for (label, secret) in credentials {
            let preview = build_consent_preview(
                "cua-driver_type_text",
                &args(json!({ "text": secret })),
                false,
            );
            assert!(preview.redacted, "{label}");
            assert!(preview.sensitive_input, "{label}");
            assert_eq!(
                preview.summary, "Action: type_text — {text: <redacted: credential-like text>}",
                "{label} must hide the whole value without fragments or length details"
            );
            assert!(!preview.summary.contains(secret), "{label}");
            assert_eq!(
                preview.warning.as_deref(),
                Some(SENSITIVE_INPUT_WARNING),
                "{label}"
            );
        }
    }

    #[test]
    fn preview_keeps_ordinary_text_and_urls_readable() {
        let readable = [
            "hello world",
            "你好，世界",
            "北京今天多云",
            "https://example.com/docs/getting-started?page=2",
            "https://example.com/HowToConfigureCUAForWindows11",
            "https://example.com/api?monkey=1",
            "admin@example.com",
            "risk-free task-based workflow",
            "ASIA-pacific region",
            "x: 120, y: 340",
            "OrderNumber2024",
        ];
        for text in readable {
            let preview = build_consent_preview(
                "cua-driver_type_text",
                &args(json!({ "text": text })),
                false,
            );
            assert!(!preview.redacted, "{text:?} must stay readable");
            assert!(
                !preview.sensitive_input,
                "{text:?} must not be credential-like"
            );
            assert!(preview.warning.is_none(), "{text:?}");
            assert!(
                preview.summary.contains(text),
                "summary should contain {text:?}: {}",
                preview.summary
            );
        }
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
