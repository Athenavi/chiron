//! `settings`：通过运行中网关的 `/v1/admin/settings` HTTP API 读取/更新类型化运行时设置。
//!
//! 认证只使用显式传入的 bearer token（`--token-file`，`-` 表示标准输入）；不读取环境
//! 变量，不把 token 或原始响应体写入输出/错误。键与值的白名单/类型校验复用
//! `chiron-gateway` 的 [`SettingKey`]；是否真正写入仍由网关的权限与 revision/CAS 决定。
//! 与 `health` 一样不跟随重定向、绕过系统代理直连目标地址。

use std::io::Read as _;
use std::path::Path;
use std::time::Duration;

use chiron_gateway::settings::{SETTINGS_SCHEMA_VERSION, SettingKey};
use reqwest::Url;
use reqwest::header::{ACCEPT, AUTHORIZATION, HeaderValue};
use serde_json::Value;

use crate::args::{SettingsAction, SettingsOptions};
use crate::endpoint::parse_base_url;
use crate::error::CliError;

/// token 文件或标准输入允许的最大字节数。
const MAX_TOKEN_BYTES: u64 = 16 * 1024;
/// 建立 TCP/TLS 连接的超时。
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
/// 单个 settings 请求（含读取响应体）的超时。
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);

/// 解析并校验一个设置键；未知键返回用法错误（退出码 2）。
pub(crate) fn parse_setting_key(raw: &str) -> Result<SettingKey, CliError> {
    SettingKey::parse(raw).ok_or_else(|| {
        let expected = SettingKey::ALL
            .iter()
            .map(|key| key.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        CliError::usage(format!(
            "unknown setting key '{raw}'; expected one of: {expected}"
        ))
    })
}

/// 执行一次 `settings` 操作并返回要写到 stdout 的文本。
///
/// 成功时输出包含 effective/stored/default/source/requiresRestart/restartPending/revision/
/// updatedAt；失败返回 [`CliError`]，错误文案不含 token 或网关响应体。
pub async fn run_settings(options: &SettingsOptions) -> Result<String, CliError> {
    let token = load_token(&options.token_file)?;
    let bearer = HeaderValue::from_str(&format!("Bearer {token}")).map_err(|_| {
        CliError::runtime("the supplied bearer token is not valid in an Authorization header")
    })?;
    let client = reqwest::Client::builder()
        .connect_timeout(CONNECT_TIMEOUT)
        .timeout(REQUEST_TIMEOUT)
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .user_agent(concat!("chiron-cli/", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(|error| CliError::runtime(format!("failed to build HTTP client: {error}")))?;

    match &options.action {
        SettingsAction::List => {
            let view = fetch_settings(&client, &options.base_url, &bearer).await?;
            Ok(format_settings(&view))
        }
        SettingsAction::Get { key } => {
            let view = fetch_settings(&client, &options.base_url, &bearer).await?;
            let setting = view
                .settings
                .iter()
                .find(|setting| setting.key == *key)
                .ok_or_else(|| {
                    CliError::runtime(format!("gateway response does not include setting '{key}'"))
                })?;
            Ok(format_setting(setting))
        }
        SettingsAction::Set {
            key,
            value,
            expected_revision,
        } => {
            let setting = update_setting(
                &client,
                &options.base_url,
                &bearer,
                key,
                value,
                *expected_revision,
            )
            .await?;
            Ok(format_setting(&setting))
        }
    }
}

/// 读取完整设置视图（`get` 也在本地按 key 筛选，因为网关只提供列表 GET）。
async fn fetch_settings(
    client: &reqwest::Client,
    base_url: &str,
    bearer: &HeaderValue,
) -> Result<SettingsView, CliError> {
    let endpoint = settings_url(base_url, None)?;
    let response = client
        .get(endpoint.clone())
        .header(AUTHORIZATION, bearer.clone())
        .header(ACCEPT, "application/json")
        .send()
        .await
        .map_err(|error| request_error("GET", &endpoint, &error))?;
    let data = read_envelope("GET", &endpoint, response).await?;
    let view = parse_settings_view("GET", &endpoint, &data)?;
    if view.schema_version != SETTINGS_SCHEMA_VERSION {
        return Err(CliError::runtime(format!(
            "settings request failed: GET {endpoint} returned unsupported schemaVersion {} (expected {SETTINGS_SCHEMA_VERSION})",
            view.schema_version
        )));
    }
    Ok(view)
}

/// 以 CAS 语义更新一个设置并返回网关确认后的单键视图。
async fn update_setting(
    client: &reqwest::Client,
    base_url: &str,
    bearer: &HeaderValue,
    key: &str,
    value: &Value,
    expected_revision: u64,
) -> Result<SettingView, CliError> {
    let endpoint = settings_url(base_url, Some(key))?;
    let payload = serde_json::json!({
        "value": value,
        "expectedRevision": expected_revision,
    });
    let response = client
        .put(endpoint.clone())
        .header(AUTHORIZATION, bearer.clone())
        .header(ACCEPT, "application/json")
        .json(&payload)
        .send()
        .await
        .map_err(|error| request_error("PUT", &endpoint, &error))?;
    let data = read_envelope("PUT", &endpoint, response).await?;
    parse_setting_view("PUT", &endpoint, &data)
}

/// 校验 HTTP 状态并拆出 `{success,data}` 信封；失败时不读取/回显响应体。
async fn read_envelope(
    method: &str,
    endpoint: &Url,
    response: reqwest::Response,
) -> Result<Value, CliError> {
    if !response.status().is_success() {
        return Err(http_error(method, endpoint, response.status()));
    }
    let envelope: Value = response.json().await.map_err(|error| {
        CliError::runtime(format!(
            "settings request failed: {method} {endpoint} returned an invalid response: {error}"
        ))
    })?;
    if envelope.get("success").and_then(Value::as_bool) != Some(true) {
        return Err(response_error(method, endpoint, "success must be true"));
    }
    envelope
        .get("data")
        .cloned()
        .ok_or_else(|| response_error(method, endpoint, "missing 'data'"))
}

/// 把网关基地址规整为设置端点；`key` 存在时追加白名单键路径。
///
/// 键先经白名单解析再使用规范名，调用方即使绕过参数解析也无法把任意路径拼进 URL。
fn settings_url(base_url: &str, key: Option<&str>) -> Result<Url, CliError> {
    let mut url = parse_base_url(base_url, "gateway")?;
    let key = key.map(parse_setting_key).transpose()?;
    {
        let mut segments = url
            .path_segments_mut()
            .map_err(|()| CliError::usage("gateway URL cannot be used as a base URL"))?;
        segments.pop_if_empty();
        segments.extend(["v1", "admin", "settings"]);
        if let Some(key) = key {
            segments.push(key.as_str());
        }
    }
    Ok(url)
}

fn request_error(method: &str, endpoint: &Url, error: &reqwest::Error) -> CliError {
    CliError::runtime(format!(
        "settings request failed: {method} {endpoint}: {error}"
    ))
}

/// 状态码到安全、可操作的错误文案的映射；不包含任何响应体。
fn http_error(method: &str, endpoint: &Url, status: reqwest::StatusCode) -> CliError {
    let detail = match status.as_u16() {
        400 => "gateway rejected the setting key or value",
        401 => "gateway rejected the bearer token; check the token passed with --token-file",
        403 => "the bearer token lacks the required admin permission",
        404 => "the settings API was not found at this URL; --url is the gateway base URL",
        409 => "setting revision conflict; re-read the current revision and retry",
        500..=599 => "gateway failed to process the settings request",
        _ => "gateway returned an unexpected status",
    };
    CliError::runtime(format!(
        "settings request failed: {method} {endpoint} returned HTTP {status} ({detail})"
    ))
}

fn format_settings(view: &SettingsView) -> String {
    let mut output = format!(
        "schemaVersion: {}\nsettings: {}\n",
        view.schema_version,
        view.settings.len()
    );
    for setting in &view.settings {
        output.push('\n');
        output.push_str(&format_setting(setting));
    }
    output
}

fn format_setting(setting: &SettingView) -> String {
    let updated_at = setting
        .updated_at
        .map_or_else(|| "null".to_owned(), |millis| millis.to_string());
    format!(
        "key: {}\neffective: {}\nstored: {}\ndefault: {}\nsource: {}\nrequiresRestart: {}\nrestartPending: {}\nrevision: {}\nupdatedAt: {}\n",
        setting.key,
        setting.effective,
        setting.stored,
        setting.default,
        setting.source,
        setting.requires_restart,
        setting.restart_pending,
        setting.revision,
        updated_at,
    )
}

/// 读取 token：`-` 从标准输入读，其余按普通文件校验后读取。
fn load_token(path: &Path) -> Result<String, CliError> {
    let (raw, source) = if path == Path::new("-") {
        (read_stdin_token()?, "token from stdin".to_owned())
    } else {
        (
            read_token_file(path)?,
            format!("token file '{}'", path.display()),
        )
    };
    normalize_token(&raw, &source)
}

fn read_token_file(path: &Path) -> Result<String, CliError> {
    let metadata = std::fs::metadata(path).map_err(|error| {
        CliError::runtime(format!(
            "failed to read token file '{}': {error}",
            path.display()
        ))
    })?;
    if !metadata.is_file() {
        return Err(CliError::runtime(format!(
            "token file '{}' is not a regular file",
            path.display()
        )));
    }
    if metadata.len() > MAX_TOKEN_BYTES {
        return Err(CliError::runtime(format!(
            "token file '{}' exceeds {MAX_TOKEN_BYTES} bytes",
            path.display()
        )));
    }
    std::fs::read_to_string(path).map_err(|error| {
        CliError::runtime(format!(
            "failed to read token file '{}': {error}",
            path.display()
        ))
    })
}

fn read_stdin_token() -> Result<String, CliError> {
    let mut raw = String::new();
    std::io::stdin()
        .take(MAX_TOKEN_BYTES + 1)
        .read_to_string(&mut raw)
        .map_err(|error| {
            CliError::runtime(format!(
                "failed to read the bearer token from stdin: {error}"
            ))
        })?;
    if raw.len() as u64 > MAX_TOKEN_BYTES {
        return Err(CliError::runtime(format!(
            "the bearer token from stdin exceeds {MAX_TOKEN_BYTES} bytes"
        )));
    }
    Ok(raw)
}

/// 去掉 BOM/首尾空白与可选的 `Bearer ` 前缀；拒绝空值与多 token 输入。
fn normalize_token(raw: &str, source: &str) -> Result<String, CliError> {
    let trimmed = raw.trim_start_matches('\u{feff}').trim();
    let token = trimmed.strip_prefix("Bearer ").unwrap_or(trimmed).trim();
    if token.is_empty() {
        return Err(CliError::runtime(format!(
            "{source} does not contain a bearer token"
        )));
    }
    if token.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(CliError::runtime(format!(
            "{source} must contain exactly one bearer token without whitespace"
        )));
    }
    Ok(token.to_owned())
}

#[derive(Debug, Clone, PartialEq)]
struct SettingsView {
    schema_version: u32,
    settings: Vec<SettingView>,
}

#[derive(Debug, Clone, PartialEq)]
struct SettingView {
    key: String,
    effective: Value,
    stored: Value,
    default: Value,
    source: String,
    requires_restart: bool,
    restart_pending: bool,
    revision: u64,
    updated_at: Option<i64>,
}

fn response_error(method: &str, endpoint: &Url, reason: impl std::fmt::Display) -> CliError {
    CliError::runtime(format!(
        "settings request failed: {method} {endpoint} returned an unexpected response: {reason}"
    ))
}

fn parse_settings_view(
    method: &str,
    endpoint: &Url,
    data: &Value,
) -> Result<SettingsView, CliError> {
    let Some(object) = data.as_object() else {
        return Err(response_error(method, endpoint, "data must be an object"));
    };
    let Some(schema_version) = object
        .get("schemaVersion")
        .and_then(Value::as_u64)
        .and_then(|value| u32::try_from(value).ok())
    else {
        return Err(response_error(
            method,
            endpoint,
            "schemaVersion must be a non-negative integer",
        ));
    };
    let Some(settings) = object.get("settings").and_then(Value::as_array) else {
        return Err(response_error(
            method,
            endpoint,
            "settings must be an array",
        ));
    };
    let mut views = Vec::with_capacity(settings.len());
    for setting in settings {
        views.push(parse_setting_view(method, endpoint, setting)?);
    }
    Ok(SettingsView {
        schema_version,
        settings: views,
    })
}

fn parse_setting_view(
    method: &str,
    endpoint: &Url,
    value: &Value,
) -> Result<SettingView, CliError> {
    let Some(object) = value.as_object() else {
        return Err(response_error(
            method,
            endpoint,
            "each setting must be an object",
        ));
    };
    let field = |name: &str| {
        object
            .get(name)
            .ok_or_else(|| response_error(method, endpoint, format!("field '{name}' is missing")))
    };
    let Some(key) = field("key")?.as_str() else {
        return Err(response_error(
            method,
            endpoint,
            "field 'key' must be a string",
        ));
    };
    let Some(source) = field("source")?.as_str() else {
        return Err(response_error(
            method,
            endpoint,
            "field 'source' must be a string",
        ));
    };
    let Some(requires_restart) = field("requiresRestart")?.as_bool() else {
        return Err(response_error(
            method,
            endpoint,
            "field 'requiresRestart' must be a boolean",
        ));
    };
    let Some(restart_pending) = field("restartPending")?.as_bool() else {
        return Err(response_error(
            method,
            endpoint,
            "field 'restartPending' must be a boolean",
        ));
    };
    let Some(revision) = field("revision")?.as_u64() else {
        return Err(response_error(
            method,
            endpoint,
            "field 'revision' must be a non-negative integer",
        ));
    };
    let updated_at = match object.get("updatedAt") {
        None | Some(Value::Null) => None,
        Some(value) => Some(value.as_i64().ok_or_else(|| {
            response_error(
                method,
                endpoint,
                "field 'updatedAt' must be an integer or null",
            )
        })?),
    };
    Ok(SettingView {
        key: key.to_owned(),
        effective: field("effective")?.clone(),
        stored: field("stored")?.clone(),
        default: field("default")?.clone(),
        source: source.to_owned(),
        requires_restart,
        restart_pending,
        revision,
        updated_at,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn setting_json() -> Value {
        json!({
            "key": "max_body_bytes",
            "effective": 65536,
            "stored": 131072,
            "default": 65536,
            "source": "database",
            "requiresRestart": true,
            "restartPending": true,
            "revision": 2,
            "updatedAt": 1234
        })
    }

    fn endpoint() -> Url {
        Url::parse("http://127.0.0.1:8080/v1/admin/settings").expect("endpoint")
    }

    #[test]
    fn formats_effective_default_source_and_restart_fields() {
        let setting = parse_setting_view("GET", &endpoint(), &setting_json())
            .expect("setting view must parse");
        let output = format_setting(&setting);
        for needle in [
            "key: max_body_bytes",
            "effective: 65536",
            "stored: 131072",
            "default: 65536",
            "source: database",
            "requiresRestart: true",
            "restartPending: true",
            "revision: 2",
            "updatedAt: 1234",
        ] {
            assert!(output.contains(needle), "missing {needle:?} in:\n{output}");
        }
    }

    #[test]
    fn formats_lists_with_schema_version_and_count() {
        let view = parse_settings_view(
            "GET",
            &endpoint(),
            &json!({
                "schemaVersion": 1,
                "settings": [setting_json()]
            }),
        )
        .expect("settings view must parse");
        let output = format_settings(&view);
        assert!(
            output.starts_with("schemaVersion: 1\nsettings: 1\n"),
            "{output}"
        );
        assert!(output.contains("key: max_body_bytes"), "{output}");
    }

    #[test]
    fn malformed_setting_fields_are_rejected_without_echoing_values() {
        let mut bad = setting_json();
        bad["effective"] = json!("TOP-SECRET-OUTSIDE-THE-FIELD");
        bad["requiresRestart"] = json!("yes");
        let error = parse_setting_view("GET", &endpoint(), &bad).expect_err("bad field type");
        assert!(error.to_string().contains("requiresRestart"), "{error}");
        assert!(!error.to_string().contains("TOP-SECRET"), "{error}");

        let error = parse_settings_view(
            "GET",
            &endpoint(),
            &json!({"schemaVersion": 1, "settings": 3}),
        )
        .expect_err("settings must be an array");
        assert!(
            error.to_string().contains("settings must be an array"),
            "{error}"
        );
    }

    #[test]
    fn endpoints_keep_prefixes_and_reject_unknown_keys() {
        let list = settings_url("http://127.0.0.1:8080/prefix/", None).expect("list URL");
        assert_eq!(
            list.as_str(),
            "http://127.0.0.1:8080/prefix/v1/admin/settings"
        );
        let item = settings_url("http://127.0.0.1:8080", Some("max_body_bytes")).expect("item URL");
        assert_eq!(
            item.as_str(),
            "http://127.0.0.1:8080/v1/admin/settings/max_body_bytes"
        );
        let error = settings_url("http://127.0.0.1:8080", Some("../../secret"))
            .expect_err("unknown keys must be rejected");
        assert!(matches!(error, CliError::Usage(_)), "{error}");
        assert!(error.to_string().contains("unknown setting key"), "{error}");
    }

    #[test]
    fn token_normalization_accepts_a_bearer_prefix_and_rejects_unsafe_input() {
        assert_eq!(
            normalize_token("\u{feff}  Bearer chiron_abc \n", "token file 'x'")
                .expect("token with bearer prefix"),
            "chiron_abc"
        );
        for raw in ["", "  \n", "\u{feff}"] {
            let error = normalize_token(raw, "token file 'x'").expect_err("empty token");
            assert!(
                error
                    .to_string()
                    .contains("does not contain a bearer token"),
                "{error}"
            );
        }
        let error =
            normalize_token("chiron_one\nchiron_two", "token file 'x'").expect_err("multi-line");
        assert!(error.to_string().contains("without whitespace"), "{error}");
        assert!(!error.to_string().contains("chiron_one"), "{error}");
        assert!(!error.to_string().contains("chiron_two"), "{error}");
    }

    #[test]
    fn token_files_must_exist_be_regular_and_be_small() {
        let dir = tempfile::tempdir().expect("tempdir");
        let missing = dir.path().join("missing");
        let error = load_token(&missing).expect_err("missing token file");
        assert!(
            error.to_string().contains("failed to read token file"),
            "{error}"
        );

        let error = load_token(dir.path()).expect_err("directory is not a token file");
        assert!(error.to_string().contains("not a regular file"), "{error}");

        let oversized = dir.path().join("oversized");
        std::fs::File::create(&oversized)
            .expect("create oversized file")
            .set_len(MAX_TOKEN_BYTES + 1)
            .expect("grow oversized file");
        let error = load_token(&oversized).expect_err("oversized token file");
        assert!(error.to_string().contains("exceeds"), "{error}");

        let valid = dir.path().join("token");
        std::fs::write(&valid, "Bearer chiron_test\n").expect("write token file");
        assert_eq!(load_token(&valid).expect("valid token file"), "chiron_test");
    }

    #[test]
    fn http_errors_are_actionable_and_never_echo_a_body() {
        let endpoint = endpoint();
        for (status, needle) in [
            (
                reqwest::StatusCode::BAD_REQUEST,
                "rejected the setting key or value",
            ),
            (
                reqwest::StatusCode::UNAUTHORIZED,
                "check the token passed with --token-file",
            ),
            (
                reqwest::StatusCode::FORBIDDEN,
                "lacks the required admin permission",
            ),
            (reqwest::StatusCode::CONFLICT, "revision conflict"),
            (
                reqwest::StatusCode::INTERNAL_SERVER_ERROR,
                "gateway failed to process",
            ),
        ] {
            let message = http_error("PUT", &endpoint, status).to_string();
            assert!(message.contains(needle), "{status}: {message}");
            assert!(
                message.contains(&format!("HTTP {status}")),
                "{status}: {message}"
            );
            assert!(!message.contains("body"), "{status}: {message}");
        }
    }
}
