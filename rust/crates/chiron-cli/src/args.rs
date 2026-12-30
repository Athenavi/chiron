//! 命令行参数解析：手写的严格解析器（不引入 clap 等参数框架）。
//!
//! 约定：选项只支持 `--name value` 与 `--name=value` 两种形式（布尔开关只支持前者）；
//! 未知选项、缺失/空取值、重复选项、额外位置参数、非法监听地址与未授权的非回环绑定一律
//! 返回 [`CliError::Usage`]。

use std::ffi::{OsStr, OsString};
use std::net::SocketAddr;
use std::path::PathBuf;

use chiron_gateway::config::DEFAULT_BIND_ADDR;
use serde_json::Value;

use crate::endpoint::parse_base_url;
use crate::error::CliError;
use crate::health::{DEFAULT_BASE_URL, health_endpoint};
use crate::server::validate_bind;
use crate::settings::parse_setting_key;

/// `serve` 的参数。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServeOptions {
    /// `--data-dir`：数据目录；数据库文件为 `<data_dir>/chiron.db`。
    pub data_dir: PathBuf,
    /// `--workspace`：可选的工作区目录（`serve`）。
    ///
    /// `Some` 时在绑定端口/打开数据库之前校验并 canonicalize：目录必须已存在、确实是
    /// 目录且不能是文件系统根；非法路径按用法错误退出（码 2）。仅在 Agent 启用时把
    /// engine 的 `list_files`/`read_file`/`write_file` 工具注册进 `AgentService`；
    /// `None` 时不注册任何工具，也不会回退到桌面默认工作区。
    pub workspace: Option<PathBuf>,
    /// `--web-dir`：可选的 `chiron-web` dist 目录，与网关 API 同源托管。
    ///
    /// `None` 时 `serve` 只提供网关 API；`Some` 时目录与其中的 `index.html` 在
    /// `bind` 阶段（绑定端口/打开数据库之前）校验，非法目录按用法错误退出（码 2）。
    pub web_dir: Option<PathBuf>,
    /// `--config`：可选的类型化 JSON 启动配置文件；环境变量优先级更高。
    pub config: Option<PathBuf>,
    /// `--bind`：监听地址，默认 [`DEFAULT_BIND_ADDR`]（`127.0.0.1:8080`）。
    pub bind: SocketAddr,
    /// `--allow-non-loopback`：显式允许绑定非回环地址。
    pub allow_non_loopback: bool,
}

/// `migrate` 的参数。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MigrateOptions {
    /// `--data-dir`：数据目录；数据库文件为 `<data_dir>/chiron.db`。
    pub data_dir: PathBuf,
}

/// `health` 的参数。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HealthOptions {
    /// `--url`：网关基地址，默认 `http://127.0.0.1:8080`；解析参数时已校验。
    pub base_url: String,
}

/// `settings` 的子操作。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SettingsAction {
    /// 列出全部白名单设置的生效/持久化/默认视图。
    List,
    /// 读取单个设置；网关没有单键 GET，实现上读取完整列表后在本地筛选。
    Get {
        /// 白名单设置键（已校验）。
        key: String,
    },
    /// 以 CAS 语义更新单个设置。
    Set {
        /// 白名单设置键（已校验）。
        key: String,
        /// 已按网关白名单校验/规范化的类型化 JSON 值。
        value: Value,
        /// 调用方看到的当前 revision；与网关不一致时更新会失败（409）。
        expected_revision: u64,
    },
}

/// `settings` 的参数。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SettingsOptions {
    /// `--url`：网关基地址，默认 `http://127.0.0.1:8080`；`/v1/admin/settings` 追加在其后。
    pub base_url: String,
    /// `--token-file`：含 bearer token 的文件；`-` 表示从标准输入读取一个 token。
    pub token_file: PathBuf,
    /// 要执行的设置操作。
    pub action: SettingsAction,
}

/// 解析后的命令。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    /// 打印帮助并成功退出。
    Help,
    /// 打印版本并成功退出。
    Version,
    /// 启动独立网关服务，Ctrl-C 优雅关闭。
    Serve(ServeOptions),
    /// 打开/创建数据库并幂等执行迁移。
    Migrate(MigrateOptions),
    /// 请求网关 `/healthz` 并校验响应。
    Health(HealthOptions),
    /// 通过运行中网关的 `/v1/admin/settings` API 读取或更新运行时设置。
    Settings(SettingsOptions),
}

/// 解析命令行参数（`args` 不含程序名）。
///
/// 参数错误返回 [`CliError::Usage`]；`--help`/`-h`、`help [serve|migrate|health]` 与
/// `--version`/`-V` 不需要其他参数并分别映射为 [`Command::Help`] 与 [`Command::Version`]。
pub fn parse_args<I, S>(args: I) -> Result<Command, CliError>
where
    I: IntoIterator<Item = S>,
    S: Into<OsString>,
{
    let mut args = args
        .into_iter()
        .map(Into::into)
        .collect::<Vec<OsString>>()
        .into_iter();
    let Some(first) = args.next() else {
        return Err(CliError::usage(
            "missing command; expected serve, migrate, health, settings, help or --version",
        ));
    };
    let first = first
        .to_str()
        .ok_or_else(|| CliError::usage("command is not valid UTF-8"))?;
    match first {
        "-h" | "--help" => {
            ensure_no_extra_args(args)?;
            Ok(Command::Help)
        }
        "help" => parse_help_topic(args),
        "--version" | "-V" => {
            ensure_no_extra_args(args)?;
            Ok(Command::Version)
        }
        "serve" => parse_serve(args),
        "migrate" => parse_migrate(args),
        "health" => parse_health(args),
        "settings" => parse_settings(args),
        other if other.starts_with('-') => Err(unknown_option(other)),
        other => Err(CliError::usage(format!(
            "unknown command '{other}'; expected serve, migrate, health, settings, help or --version"
        ))),
    }
}

/// `--help` / `-h` 文本。
pub fn help_text() -> &'static str {
    concat!(
        "chiron-cli ",
        env!("CARGO_PKG_VERSION"),
        "\n",
        "\n",
        "Operations and standalone gateway server CLI for Chiron.\n",
        "\n",
        "Usage:\n",
        "  chiron-cli serve --data-dir <DIR> [--config <FILE>] [--workspace <DIR>] [--web-dir <DIR>] [--bind <ADDR>] [--allow-non-loopback]\n",
        "  chiron-cli migrate --data-dir <DIR>\n",
        "  chiron-cli health [--url <URL>]\n",
        "  chiron-cli settings list [--url <URL>] --token-file <FILE>\n",
        "  chiron-cli settings get <KEY> [--url <URL>] --token-file <FILE>\n",
        "  chiron-cli settings set <KEY> --value <JSON> --expected-revision <N> [--url <URL>] --token-file <FILE>\n",
        "  chiron-cli --help | --version\n",
        "\n",
        "Commands:\n",
        "  serve    Open or create <DIR>/chiron.db and serve all chiron-gateway APIs\n",
        "           with SQLite persistence. Defaults to 127.0.0.1:8080 and refuses\n",
        "           non-loopback binds unless --allow-non-loopback is given. Stops\n",
        "           gracefully on Ctrl-C (draining for up to 10s, then closing\n",
        "           remaining connections). Interrupted running turns are marked\n",
        "           failed at startup. Workspace tools are opt-in via --workspace:\n",
        "           when an Agent is enabled, the shared engine list_files/read_file\n",
        "           (no approval) and write_file (requires approval) tools are\n",
        "           injected; without --workspace the agent has no tools. The same\n",
        "           directory backs the authenticated read-only workspace API\n",
        "           (/v1/workspace/tree and /v1/workspace/file); without\n",
        "           --workspace those routes return 503. With\n",
        "           --web-dir, also hosts the chiron-web dist on the same origin;\n",
        "           /healthz and /v1/* always stay on the gateway (JSON 404 for\n",
        "           unknown API routes), while\n",
        "           real static files are served with their MIME type and other\n",
        "           GET/HEAD paths fall back to index.html. Static responses use\n",
        "           Cache-Control: no-cache (index, JS, WASM and fonts).\n",
        "  migrate  Open or create <DIR>/chiron.db and apply migrations idempotently;\n",
        "           prints the database path and schema version. Does not create\n",
        "           users and does not recover running turns (serve does that at\n",
        "           startup). Writes only the SQLite database and its WAL/SHM files.\n",
        "  health   GET <URL>/healthz and require a 2xx JSON response {\"status\":\"ok\"}.\n",
        "           Exits 0 on success; non-2xx, invalid JSON, an unexpected payload,\n",
        "           or an unreachable server exits 1.\n",
        "  settings List, read, or update typed runtime settings through a running\n",
        "           gateway's /v1/admin/settings API. A bearer token from an owner/admin\n",
        "           session (POST /v1/auth/session) is required; pass it only through\n",
        "           --token-file (or '-' to read it from stdin), never as an argument,\n",
        "           and it is never printed. `list` and `get` need admin:read; `set`\n",
        "           needs admin:write and requires --value as JSON plus the current\n",
        "           --expected-revision (CAS; a stale revision fails with HTTP 409).\n",
        "           Output shows effective, stored, default, source, requiresRestart,\n",
        "           restartPending, revision and updatedAt. Keys and values are\n",
        "           validated locally with the gateway's whitelist; the gateway is\n",
        "           still the source of truth for permissions and CAS.\n",
        "\n",
        "Options:\n",
        "  --data-dir <DIR>      Data directory for serve/migrate; database is <DIR>/chiron.db.\n",
        "  --config <FILE>       Optional typed JSON startup config (schemaVersion 1). Supported\n",
        "                        settings: local_bootstrap, max_body_bytes,\n",
        "                        media_upload_body_max_bytes, request_timeout_secs, turn_timeout_secs,\n",
        "                        sse_heartbeat_secs, cors_origins, login_rate_limit_max_attempts,\n",
        "                        login_rate_limit_window_secs, login_rate_limit_max_keys; optional\n",
        "                        absolute paths marketIndex and mediaRoot. Environment overrides\n",
        "                        supplied by the service manager still take precedence.\n",
        "  --workspace <DIR>     Optional existing workspace directory for serve. <DIR> is\n",
        "                        canonicalized and validated before binding or opening the\n",
        "                        database (must exist, be a directory, and not be a filesystem\n",
        "                        root); invalid paths exit 2. When an Agent is enabled, the\n",
        "                        same engine list_files/read_file/write_file tools as the\n",
        "                        desktop are injected; write_file requires approval. Without\n",
        "                        --workspace no tools are registered, the workspace API returns\n",
        "                        503, and no default workspace directory is created.\n",
        "  --web-dir <DIR>       Optional chiron-web dist directory to serve on the same origin\n",
        "                        (for example rust/crates/chiron-web/dist). <DIR> and a readable\n",
        "                        regular <DIR>/index.html are validated before binding or opening\n",
        "                        the database; invalid paths exit 2. Unknown non-/v1 GET/HEAD paths\n",
        "                        fall back to index.html; JS/WASM/font MIME types come from their\n",
        "                        extensions. Static responses are Cache-Control: no-cache.\n",
        "  --bind <ADDR>         Listen address <ip>:<port>; default 127.0.0.1:8080 (port 0 picks a free port).\n",
        "  --allow-non-loopback  Explicitly allow a non-loopback bind (for example 0.0.0.0:8080);\n",
        "                        without it, 0.0.0.0, [::] and other non-loopback addresses are refused.\n",
        "  --url <URL>           Gateway base URL for health; default http://127.0.0.1:8080.\n",
        "                        A path prefix is kept; /healthz is appended unless already present.\n",
        "                        For settings, /v1/admin/settings is appended to the base URL's path.\n",
        "  --token-file <FILE>   File containing a bearer token for `settings`; '-' reads one\n",
        "                        token from stdin. Trimmed; an optional leading 'Bearer ' is\n",
        "                        accepted. Must be a regular file of at most 16 KiB. Token\n",
        "                        contents are never written to stdout/stderr.\n",
        "  --value <JSON>        Typed JSON value for `settings set` (for example true,\n",
        "                        131072 or '[\"https://example.test\"]').\n",
        "  --expected-revision <N>  Required for `settings set`: the revision shown by\n",
        "                        `settings get`/`list` (0 when the key was never stored).\n",
        "  -h, --help            Print this help.\n",
        "  -V, --version         Print the version.\n",
        "\n",
        "Environment (serve only; never written to disk, the API key is never logged):\n",
        "  CHIRON_OPENAI_API_KEY    API key for an OpenAI-compatible provider.\n",
        "  CHIRON_OPENAI_MODEL      Model name. The agent is enabled only when both key and model are set.\n",
        "  CHIRON_OPENAI_BASE_URL   Optional base URL; default https://api.openai.com/v1.\n",
        "  CHIRON_GATEWAY_* values are deprecated compatibility overrides (except route-path\n",
        "  variables and CHIRON_GATEWAY_BIND_ADDR, which are rejected); prefer --config or\n",
        "  the /v1/admin/settings API so effective/restart semantics remain visible.\n",
        "  If the key or model is missing or invalid, serve still starts, logs that the\n",
        "  agent is disabled, and POST /v1/sessions/{id}/turns returns 503.\n",
        "\n",
        "Exit codes:\n",
        "  0  Success.\n",
        "  1  Runtime failure (including a failed health check).\n",
        "  2  Invalid command line usage.\n",
    )
}

/// `--version` / `-V` 文本。
pub fn version_text() -> String {
    format!("chiron-cli {}", env!("CARGO_PKG_VERSION"))
}

/// 解析 `help` 后面可选的子命令名；不带主题或只带已知子命令时输出同一份总览。
fn parse_help_topic(args: std::vec::IntoIter<OsString>) -> Result<Command, CliError> {
    let rest: Vec<OsString> = args.collect();
    match rest.as_slice() {
        [] => Ok(Command::Help),
        [topic]
            if matches!(
                topic.to_str(),
                Some("serve" | "migrate" | "health" | "settings")
            ) =>
        {
            Ok(Command::Help)
        }
        [topic] => Err(CliError::usage(format!(
            "unknown help topic '{}'",
            topic.to_string_lossy()
        ))),
        [_, extra, ..] => Err(CliError::usage(format!(
            "unexpected argument '{}'",
            extra.to_string_lossy()
        ))),
    }
}

/// `serve` 的选项解析与回环校验。
fn parse_serve(args: std::vec::IntoIter<OsString>) -> Result<Command, CliError> {
    let mut args = args;
    let mut data_dir: Option<PathBuf> = None;
    let mut workspace: Option<PathBuf> = None;
    let mut web_dir: Option<PathBuf> = None;
    let mut config: Option<PathBuf> = None;
    let mut bind: Option<SocketAddr> = None;
    let mut allow_non_loopback = false;

    while let Some(arg) = args.next() {
        let text = arg
            .to_str()
            .ok_or_else(|| CliError::usage("argument is not valid UTF-8"))?;
        if text == "-h" || text == "--help" {
            return Ok(Command::Help);
        }
        let (name, inline) = split_inline(text);
        match name {
            "--data-dir" => {
                if data_dir.is_some() {
                    return Err(duplicate_option(name));
                }
                let value = option_value(inline, &mut args, name)?;
                data_dir = Some(path_value(&value, name)?);
            }
            "--workspace" => {
                if workspace.is_some() {
                    return Err(duplicate_option(name));
                }
                let value = option_value(inline, &mut args, name)?;
                workspace = Some(path_value(&value, name)?);
            }
            "--web-dir" => {
                if web_dir.is_some() {
                    return Err(duplicate_option(name));
                }
                let value = option_value(inline, &mut args, name)?;
                web_dir = Some(path_value(&value, name)?);
            }
            "--config" => {
                if config.is_some() {
                    return Err(duplicate_option(name));
                }
                let value = option_value(inline, &mut args, name)?;
                config = Some(path_value(&value, name)?);
            }
            "--bind" => {
                if bind.is_some() {
                    return Err(duplicate_option(name));
                }
                let value = option_value(inline, &mut args, name)?;
                bind = Some(parse_bind(&value)?);
            }
            "--allow-non-loopback" => {
                if inline.is_some() {
                    return Err(CliError::usage(format!(
                        "option '{name}' does not take a value"
                    )));
                }
                if allow_non_loopback {
                    return Err(duplicate_option(name));
                }
                allow_non_loopback = true;
            }
            _ if text.starts_with('-') && text.len() > 1 => return Err(unknown_option(name)),
            _ => {
                return Err(CliError::usage(format!("unexpected argument '{text}'")));
            }
        }
    }

    let data_dir =
        data_dir.ok_or_else(|| CliError::usage("missing required option '--data-dir <DIR>'"))?;
    let bind = bind.unwrap_or(DEFAULT_BIND_ADDR);
    validate_bind(bind, allow_non_loopback)?;
    Ok(Command::Serve(ServeOptions {
        data_dir,
        config,
        workspace,
        web_dir,
        bind,
        allow_non_loopback,
    }))
}

/// `migrate` 的选项解析。
fn parse_migrate(args: std::vec::IntoIter<OsString>) -> Result<Command, CliError> {
    let mut args = args;
    let mut data_dir: Option<PathBuf> = None;

    while let Some(arg) = args.next() {
        let text = arg
            .to_str()
            .ok_or_else(|| CliError::usage("argument is not valid UTF-8"))?;
        if text == "-h" || text == "--help" {
            return Ok(Command::Help);
        }
        let (name, inline) = split_inline(text);
        match name {
            "--data-dir" => {
                if data_dir.is_some() {
                    return Err(duplicate_option(name));
                }
                let value = option_value(inline, &mut args, name)?;
                data_dir = Some(path_value(&value, name)?);
            }
            _ if text.starts_with('-') && text.len() > 1 => return Err(unknown_option(name)),
            _ => {
                return Err(CliError::usage(format!("unexpected argument '{text}'")));
            }
        }
    }

    let data_dir =
        data_dir.ok_or_else(|| CliError::usage("missing required option '--data-dir <DIR>'"))?;
    Ok(Command::Migrate(MigrateOptions { data_dir }))
}

/// `health` 的选项解析；`--url` 在此即校验，避免运行期才发现非法地址。
fn parse_health(args: std::vec::IntoIter<OsString>) -> Result<Command, CliError> {
    let mut args = args;
    let mut base_url: Option<String> = None;

    while let Some(arg) = args.next() {
        let text = arg
            .to_str()
            .ok_or_else(|| CliError::usage("argument is not valid UTF-8"))?;
        if text == "-h" || text == "--help" {
            return Ok(Command::Help);
        }
        let (name, inline) = split_inline(text);
        match name {
            "--url" => {
                if base_url.is_some() {
                    return Err(duplicate_option(name));
                }
                let value = option_value(inline, &mut args, name)?;
                let value = value.into_string().map_err(|_| {
                    CliError::usage(format!("invalid value for '{name}': expected a UTF-8 URL"))
                })?;
                health_endpoint(&value).map_err(|error| {
                    CliError::usage(format!("invalid value for '{name}': {}", error.message()))
                })?;
                base_url = Some(value);
            }
            _ if text.starts_with('-') && text.len() > 1 => return Err(unknown_option(name)),
            _ => {
                return Err(CliError::usage(format!("unexpected argument '{text}'")));
            }
        }
    }

    let base_url = base_url.unwrap_or_else(|| DEFAULT_BASE_URL.to_owned());
    Ok(Command::Health(HealthOptions { base_url }))
}

/// `settings` 的选项解析与键/值校验。
///
/// 键和类型化值复用网关的白名单校验（本地失败即为用法错误，不会发请求）；最终权限与
/// revision/CAS 仍由网关判定。token 只能通过 `--token-file`（`-` 为标准输入）传入。
fn parse_settings(args: std::vec::IntoIter<OsString>) -> Result<Command, CliError> {
    let mut args = args;
    let mut positionals: Vec<String> = Vec::new();
    let mut base_url: Option<String> = None;
    let mut token_file: Option<PathBuf> = None;
    let mut typed_value: Option<Value> = None;
    let mut expected_revision: Option<u64> = None;

    while let Some(arg) = args.next() {
        let text = arg
            .to_str()
            .ok_or_else(|| CliError::usage("argument is not valid UTF-8"))?;
        if text == "-h" || text == "--help" {
            return Ok(Command::Help);
        }
        let (name, inline) = split_inline(text);
        match name {
            "--url" => {
                if base_url.is_some() {
                    return Err(duplicate_option(name));
                }
                let value = option_value(inline, &mut args, name)?;
                let value = value.into_string().map_err(|_| {
                    CliError::usage(format!("invalid value for '{name}': expected a UTF-8 URL"))
                })?;
                parse_base_url(&value, "gateway").map_err(|error| {
                    CliError::usage(format!("invalid value for '{name}': {}", error.message()))
                })?;
                base_url = Some(value);
            }
            "--token-file" => {
                if token_file.is_some() {
                    return Err(duplicate_option(name));
                }
                let value = option_value(inline, &mut args, name)?;
                token_file = Some(path_value(&value, name)?);
            }
            "--value" => {
                if typed_value.is_some() {
                    return Err(duplicate_option(name));
                }
                let value = option_value(inline, &mut args, name)?;
                let value = value.into_string().map_err(|_| {
                    CliError::usage(format!("invalid value for '{name}': expected UTF-8 JSON"))
                })?;
                let parsed = serde_json::from_str::<Value>(&value).map_err(|error| {
                    CliError::usage(format!("invalid value for '{name}': {error}"))
                })?;
                typed_value = Some(parsed);
            }
            "--expected-revision" => {
                if expected_revision.is_some() {
                    return Err(duplicate_option(name));
                }
                let value = option_value(inline, &mut args, name)?;
                let value = value.into_string().map_err(|_| {
                    CliError::usage(format!(
                        "invalid value for '{name}': expected an unsigned integer"
                    ))
                })?;
                let parsed = value.trim().parse::<u64>().map_err(|_| {
                    CliError::usage(format!(
                        "invalid value '{value}' for '{name}': expected an unsigned integer revision (0 for a setting not yet stored)"
                    ))
                })?;
                expected_revision = Some(parsed);
            }
            _ if text.starts_with('-') && text.len() > 1 => return Err(unknown_option(name)),
            _ => positionals.push(text.to_owned()),
        }
    }

    let action = match positionals.split_first() {
        None => {
            return Err(CliError::usage(
                "missing settings action; expected list, get or set",
            ));
        }
        Some((action, rest)) => match (action.as_str(), rest) {
            ("list", []) => {
                reject_set_only_options(&typed_value, &expected_revision)?;
                SettingsAction::List
            }
            ("get", [key]) => {
                reject_set_only_options(&typed_value, &expected_revision)?;
                SettingsAction::Get {
                    key: parse_setting_key(key)?.as_str().to_owned(),
                }
            }
            ("set", [key]) => {
                let key = parse_setting_key(key)?;
                let raw_value = typed_value.ok_or_else(|| {
                    CliError::usage("missing required option '--value <JSON>' for 'settings set'")
                })?;
                let expected_revision = expected_revision.ok_or_else(|| {
                    CliError::usage(
                        "missing required option '--expected-revision <N>' for 'settings set'",
                    )
                })?;
                let value = key.normalize_value(&raw_value).map_err(|error| {
                    CliError::usage(format!("invalid value for '--value': {error}"))
                })?;
                SettingsAction::Set {
                    key: key.as_str().to_owned(),
                    value,
                    expected_revision,
                }
            }
            ("get" | "set", []) => {
                return Err(CliError::usage(format!(
                    "settings {action} requires a setting key"
                )));
            }
            ("list", [extra, ..]) => {
                return Err(CliError::usage(format!("unexpected argument '{extra}'")));
            }
            ("get" | "set", [_, extra, ..]) => {
                return Err(CliError::usage(format!("unexpected argument '{extra}'")));
            }
            (other, _) => {
                return Err(CliError::usage(format!(
                    "unknown settings action '{other}'; expected list, get or set"
                )));
            }
        },
    };

    let base_url = base_url.unwrap_or_else(|| DEFAULT_BASE_URL.to_owned());
    let token_file = token_file.ok_or_else(|| {
        CliError::usage("missing required option '--token-file <FILE>' for 'settings'")
    })?;
    Ok(Command::Settings(SettingsOptions {
        base_url,
        token_file,
        action,
    }))
}

/// `list`/`get` 不接受只属于 `settings set` 的选项。
fn reject_set_only_options(
    value: &Option<Value>,
    expected_revision: &Option<u64>,
) -> Result<(), CliError> {
    if value.is_some() {
        return Err(CliError::usage(
            "option '--value' is only valid for 'settings set'",
        ));
    }
    if expected_revision.is_some() {
        return Err(CliError::usage(
            "option '--expected-revision' is only valid for 'settings set'",
        ));
    }
    Ok(())
}

/// 把 `--name=value` 拆成 `(name, Some(value))`；其他形式返回 `(text, None)`。
fn split_inline(text: &str) -> (&str, Option<&str>) {
    if text.starts_with("--")
        && let Some((name, value)) = text.split_once('=')
    {
        return (name, Some(value));
    }
    (text, None)
}

/// 取选项值：支持内联值；否则消费下一个不以 `-` 开头的参数（`-` 本身可作为值）。
fn option_value(
    inline: Option<&str>,
    args: &mut std::vec::IntoIter<OsString>,
    name: &str,
) -> Result<OsString, CliError> {
    if let Some(value) = inline {
        return Ok(OsString::from(value));
    }
    match args.next() {
        Some(value) if !looks_like_option(&value) => Ok(value),
        Some(_) | None => Err(CliError::usage(format!("option '{name}' requires a value"))),
    }
}

fn looks_like_option(arg: &OsStr) -> bool {
    arg.to_str()
        .is_some_and(|text| text.starts_with('-') && text.len() > 1)
}

fn path_value(value: &OsStr, name: &str) -> Result<PathBuf, CliError> {
    if value.to_string_lossy().trim().is_empty() {
        return Err(CliError::usage(format!(
            "option '{name}' requires a non-empty value"
        )));
    }
    Ok(PathBuf::from(value))
}

fn parse_bind(value: &OsStr) -> Result<SocketAddr, CliError> {
    let text = value.to_str().ok_or_else(|| {
        CliError::usage(
            "invalid value for '--bind': expected an IP socket address such as 127.0.0.1:8080",
        )
    })?;
    text.parse::<SocketAddr>().map_err(|_| {
        CliError::usage(format!(
            "invalid value '{text}' for '--bind': expected <ip>:<port> such as 127.0.0.1:8080 or [::1]:8080 (port 0-65535)"
        ))
    })
}

fn ensure_no_extra_args(mut args: std::vec::IntoIter<OsString>) -> Result<(), CliError> {
    match args.next() {
        None => Ok(()),
        Some(extra) => Err(CliError::usage(format!(
            "unexpected argument '{}'",
            extra.to_string_lossy()
        ))),
    }
}

fn duplicate_option(name: &str) -> CliError {
    CliError::usage(format!("option '{name}' specified more than once"))
}

fn unknown_option(name: &str) -> CliError {
    CliError::usage(format!("unknown option '{name}'"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::EXIT_USAGE;

    fn parse(args: &[&str]) -> Result<Command, CliError> {
        parse_args(args.iter().copied())
    }

    fn usage_error(args: &[&str]) -> String {
        let error = parse(args).expect_err("args must be rejected");
        assert_eq!(error.exit_code(), EXIT_USAGE, "args: {args:?}");
        error.to_string()
    }

    #[test]
    fn help_and_version_are_recognized_without_extra_arguments() {
        assert_eq!(parse(&["--help"]).expect("help"), Command::Help);
        assert_eq!(parse(&["-h"]).expect("short help"), Command::Help);
        assert_eq!(parse(&["help"]).expect("help command"), Command::Help);
        assert_eq!(
            parse(&["help", "serve"]).expect("help topic"),
            Command::Help
        );
        assert_eq!(
            parse(&["serve", "--help"]).expect("serve help"),
            Command::Help
        );
        assert_eq!(
            parse(&["migrate", "-h"]).expect("migrate help"),
            Command::Help
        );
        assert_eq!(
            parse(&["help", "settings"]).expect("settings help topic"),
            Command::Help
        );
        assert_eq!(
            parse(&["settings", "--help"]).expect("settings help flag"),
            Command::Help
        );
        assert_eq!(
            parse(&["settings", "list", "-h"]).expect("settings action help"),
            Command::Help
        );
        assert_eq!(parse(&["--version"]).expect("version"), Command::Version);
        assert_eq!(parse(&["-V"]).expect("short version"), Command::Version);
        assert!(usage_error(&["--help", "extra"]).contains("unexpected argument 'extra'"));
        assert!(usage_error(&["help", "unknown"]).contains("unknown help topic 'unknown'"));
    }

    #[test]
    fn serve_defaults_to_loopback_and_accepts_explicit_options() {
        assert_eq!(
            parse(&["serve", "--data-dir", "data"]).expect("default serve"),
            Command::Serve(ServeOptions {
                data_dir: PathBuf::from("data"),
                config: None,
                workspace: None,
                web_dir: None,
                bind: "127.0.0.1:8080".parse().expect("default bind"),
                allow_non_loopback: false,
            })
        );
        assert_eq!(
            parse(&[
                "serve",
                "--allow-non-loopback",
                "--bind=127.0.0.1:0",
                "--data-dir=relative/data",
                "--web-dir=relative/web",
            ])
            .expect("inline values"),
            Command::Serve(ServeOptions {
                data_dir: PathBuf::from("relative/data"),
                config: None,
                workspace: None,
                web_dir: Some(PathBuf::from("relative/web")),
                bind: "127.0.0.1:0".parse().expect("bind"),
                allow_non_loopback: true,
            })
        );
        assert_eq!(
            parse(&["serve", "--data-dir", "data", "--bind", "[::1]:9090"]).expect("ipv6 loopback"),
            Command::Serve(ServeOptions {
                data_dir: PathBuf::from("data"),
                config: None,
                workspace: None,
                web_dir: None,
                bind: "[::1]:9090".parse().expect("bind"),
                allow_non_loopback: false,
            })
        );
    }

    #[test]
    fn serve_allows_non_loopback_only_with_the_explicit_flag() {
        assert_eq!(
            parse(&[
                "serve",
                "--data-dir",
                "data",
                "--bind",
                "0.0.0.0:8080",
                "--allow-non-loopback",
            ])
            .expect("explicit opt-in"),
            Command::Serve(ServeOptions {
                data_dir: PathBuf::from("data"),
                config: None,
                workspace: None,
                web_dir: None,
                bind: "0.0.0.0:8080".parse().expect("bind"),
                allow_non_loopback: true,
            })
        );
        for bind in [
            "0.0.0.0:8080",
            "[::]:8080",
            "192.168.1.20:9000",
            "8.8.8.8:80",
        ] {
            let message = usage_error(&["serve", "--data-dir", "data", "--bind", bind]);
            assert!(message.contains("non-loopback"), "{bind}: {message}");
            assert!(
                message.contains("--allow-non-loopback"),
                "{bind}: {message}"
            );
        }
    }

    #[test]
    fn serve_accepts_workspace_in_inline_and_separate_forms() {
        for args in [
            vec!["serve", "--data-dir", "data", "--workspace=relative/ws"],
            vec!["serve", "--data-dir", "data", "--workspace", "relative/ws"],
        ] {
            assert_eq!(
                parse(&args).expect("workspace option"),
                Command::Serve(ServeOptions {
                    data_dir: PathBuf::from("data"),
                    config: None,
                    workspace: Some(PathBuf::from("relative/ws")),
                    web_dir: None,
                    bind: "127.0.0.1:8080".parse().expect("default bind"),
                    allow_non_loopback: false,
                }),
                "args: {args:?}"
            );
        }
    }

    #[test]
    fn serve_accepts_a_typed_config_file_path() {
        let command = parse(&[
            "serve",
            "--data-dir",
            "data",
            "--config",
            "chiron-config.json",
        ])
        .expect("config flag");
        let Command::Serve(options) = command else {
            panic!("expected serve command");
        };
        assert_eq!(
            options.config.as_deref(),
            Some(std::path::Path::new("chiron-config.json"))
        );
    }

    #[test]
    fn serve_rejects_invalid_ports_and_missing_values() {
        for bind in [
            "127.0.0.1:99999",
            "127.0.0.1:not-a-port",
            "127.0.0.1",
            "localhost:8080",
            "[::1]",
        ] {
            let message = usage_error(&["serve", "--data-dir", "data", "--bind", bind]);
            assert!(message.contains("invalid value"), "{bind}: {message}");
            assert!(message.contains("--bind"), "{bind}: {message}");
        }
        assert!(usage_error(&["serve"]).contains("missing required option '--data-dir <DIR>'"));
        assert!(usage_error(&["serve", "--data-dir"]).contains("requires a value"));
        assert!(
            usage_error(&["serve", "--data-dir", "data", "--bind"]).contains("requires a value")
        );
        assert!(
            usage_error(&[
                "serve",
                "--data-dir",
                "data",
                "--bind",
                "--allow-non-loopback"
            ])
            .contains("requires a value")
        );
        assert!(
            usage_error(&["serve", "--data-dir", "data", "--workspace"])
                .contains("requires a value")
        );
        assert!(
            usage_error(&["serve", "--data-dir", "data", "--workspace="])
                .contains("non-empty value")
        );
        assert!(
            usage_error(&["serve", "--data-dir", "data", "--workspace", ""])
                .contains("non-empty value")
        );
        assert!(usage_error(&["serve", "--data-dir="]).contains("non-empty value"));
        assert!(usage_error(&["serve", "--data-dir", ""]).contains("non-empty value"));
        assert!(
            usage_error(&["serve", "--data-dir", "data", "--web-dir="]).contains("non-empty value")
        );
        assert!(
            usage_error(&["serve", "--data-dir", "data", "--web-dir"]).contains("requires a value")
        );
        assert!(
            usage_error(&[
                "serve",
                "--data-dir",
                "data",
                "--web-dir",
                "--allow-non-loopback"
            ])
            .contains("requires a value")
        );
    }

    #[test]
    fn serve_rejects_unknown_duplicate_and_extra_arguments() {
        assert!(
            usage_error(&["serve", "--data-dir", "a", "--bogus"])
                .contains("unknown option '--bogus'")
        );
        assert!(
            usage_error(&["serve", "--data-dir", "a", "extra"])
                .contains("unexpected argument 'extra'")
        );
        assert!(
            usage_error(&["serve", "--data-dir", "a", "--data-dir", "b"])
                .contains("more than once")
        );
        assert!(
            usage_error(&[
                "serve",
                "--data-dir",
                "a",
                "--web-dir",
                "web",
                "--web-dir",
                "other"
            ])
            .contains("more than once")
        );
        assert!(
            usage_error(&[
                "serve",
                "--data-dir",
                "a",
                "--workspace",
                "ws",
                "--workspace",
                "other"
            ])
            .contains("more than once")
        );
        assert!(
            usage_error(&[
                "serve",
                "--data-dir",
                "a",
                "--allow-non-loopback",
                "--allow-non-loopback"
            ])
            .contains("more than once")
        );
        assert!(
            usage_error(&["serve", "--data-dir", "a", "--allow-non-loopback=true"])
                .contains("does not take a value")
        );
        assert!(usage_error(&["serve", "--bogus", "--help"]).contains("unknown option '--bogus'"));
    }

    #[test]
    fn migrate_only_accepts_data_dir() {
        assert_eq!(
            parse(&["migrate", "--data-dir=some/dir"]).expect("migrate"),
            Command::Migrate(MigrateOptions {
                data_dir: PathBuf::from("some/dir"),
            })
        );
        assert!(usage_error(&["migrate"]).contains("missing required option '--data-dir <DIR>'"));
        assert!(
            usage_error(&["migrate", "--data-dir", "x", "--bind", "127.0.0.1:1"])
                .contains("unknown option '--bind'")
        );
    }

    #[test]
    fn health_defaults_and_url_validation() {
        assert_eq!(
            parse(&["health"]).expect("health defaults"),
            Command::Health(HealthOptions {
                base_url: "http://127.0.0.1:8080".to_owned(),
            })
        );
        assert_eq!(
            parse(&["health", "--url", "http://127.0.0.1:9000/prefix"]).expect("health url"),
            Command::Health(HealthOptions {
                base_url: "http://127.0.0.1:9000/prefix".to_owned(),
            })
        );
        for url in [
            "",
            "not-a-url",
            "ftp://127.0.0.1:8080",
            "http://user:password@127.0.0.1:8080",
            "http://127.0.0.1:8080/?token=secret",
        ] {
            let message = usage_error(&["health", "--url", url]);
            assert!(
                message.contains("invalid value for '--url'"),
                "{url}: {message}"
            );
            assert!(!message.contains("password"), "{url}: {message}");
            assert!(!message.contains("secret"), "{url}: {message}");
        }
    }

    #[test]
    fn settings_list_defaults_and_accepts_connection_options() {
        assert_eq!(
            parse(&["settings", "list", "--token-file", "token.txt"]).expect("settings list"),
            Command::Settings(SettingsOptions {
                base_url: "http://127.0.0.1:8080".to_owned(),
                token_file: PathBuf::from("token.txt"),
                action: SettingsAction::List,
            })
        );
        assert_eq!(
            parse(&[
                "settings",
                "--url=http://127.0.0.1:9000/prefix/",
                "--token-file=-",
                "list",
            ])
            .expect("options before the action"),
            Command::Settings(SettingsOptions {
                base_url: "http://127.0.0.1:9000/prefix/".to_owned(),
                token_file: PathBuf::from("-"),
                action: SettingsAction::List,
            })
        );
    }

    #[test]
    fn settings_get_reads_a_validated_key() {
        assert_eq!(
            parse(&[
                "settings",
                "get",
                "max_body_bytes",
                "--token-file",
                "token.txt",
            ])
            .expect("settings get"),
            Command::Settings(SettingsOptions {
                base_url: "http://127.0.0.1:8080".to_owned(),
                token_file: PathBuf::from("token.txt"),
                action: SettingsAction::Get {
                    key: "max_body_bytes".to_owned(),
                },
            })
        );
    }

    #[test]
    fn settings_set_parses_typed_values_and_keeps_the_expected_revision() {
        let cases = [
            ("local_bootstrap", "false", serde_json::json!(false)),
            ("max_body_bytes", "131072", serde_json::json!(131072)),
            (
                "cors_origins",
                r#"[" https://a.example ", "https://a.example", "http://b.example:8080"]"#,
                serde_json::json!(["https://a.example", "http://b.example:8080"]),
            ),
        ];
        for (key, raw, expected) in cases {
            assert_eq!(
                parse(&[
                    "settings",
                    "set",
                    key,
                    "--value",
                    raw,
                    "--expected-revision",
                    "3",
                    "--token-file",
                    "token.txt",
                ])
                .expect("settings set"),
                Command::Settings(SettingsOptions {
                    base_url: "http://127.0.0.1:8080".to_owned(),
                    token_file: PathBuf::from("token.txt"),
                    action: SettingsAction::Set {
                        key: key.to_owned(),
                        value: expected,
                        expected_revision: 3,
                    },
                }),
                "key: {key}"
            );
        }
    }

    #[test]
    fn settings_rejects_missing_options_and_bad_values() {
        let cases: Vec<(Vec<&str>, &str)> = vec![
            (vec!["settings"], "missing settings action"),
            (
                vec!["settings", "list"],
                "missing required option '--token-file <FILE>'",
            ),
            (
                vec!["settings", "get", "--token-file", "t"],
                "settings get requires a setting key",
            ),
            (
                vec!["settings", "set", "--token-file", "t"],
                "settings set requires a setting key",
            ),
            (
                vec!["settings", "set", "max_body_bytes", "--token-file", "t"],
                "missing required option '--value <JSON>' for 'settings set'",
            ),
            (
                vec![
                    "settings",
                    "set",
                    "max_body_bytes",
                    "--value",
                    "131072",
                    "--token-file",
                    "t",
                ],
                "missing required option '--expected-revision <N>' for 'settings set'",
            ),
            (
                vec![
                    "settings",
                    "set",
                    "max_body_bytes",
                    "--value",
                    "65536",
                    "--expected-revision=-1",
                    "--token-file",
                    "t",
                ],
                "invalid value '-1' for '--expected-revision'",
            ),
            (
                vec![
                    "settings",
                    "set",
                    "max_body_bytes",
                    "--value",
                    "65536",
                    "--expected-revision",
                    "x",
                    "--token-file",
                    "t",
                ],
                "invalid value 'x' for '--expected-revision'",
            ),
            (
                vec![
                    "settings",
                    "set",
                    "max_body_bytes",
                    "--value",
                    "not-json",
                    "--expected-revision",
                    "0",
                    "--token-file",
                    "t",
                ],
                "invalid value for '--value'",
            ),
            (
                vec![
                    "settings",
                    "set",
                    "max_body_bytes",
                    "--value",
                    "1023",
                    "--expected-revision",
                    "0",
                    "--token-file",
                    "t",
                ],
                "invalid value for '--value'",
            ),
            (
                vec![
                    "settings",
                    "set",
                    "local_bootstrap",
                    "--value",
                    "\"true\"",
                    "--expected-revision",
                    "0",
                    "--token-file",
                    "t",
                ],
                "invalid value for '--value'",
            ),
            (
                vec![
                    "settings",
                    "set",
                    "nope",
                    "--value",
                    "1",
                    "--expected-revision",
                    "0",
                    "--token-file",
                    "t",
                ],
                "unknown setting key 'nope'",
            ),
            (
                vec!["settings", "get", "nope", "--token-file", "t"],
                "unknown setting key 'nope'",
            ),
            (
                vec!["settings", "list", "--value", "1", "--token-file", "t"],
                "option '--value' is only valid for 'settings set'",
            ),
            (
                vec![
                    "settings",
                    "get",
                    "max_body_bytes",
                    "--expected-revision",
                    "0",
                    "--token-file",
                    "t",
                ],
                "option '--expected-revision' is only valid for 'settings set'",
            ),
            (
                vec!["settings", "frobnicate", "--token-file", "t"],
                "unknown settings action 'frobnicate'",
            ),
            (
                vec!["settings", "list", "extra", "--token-file", "t"],
                "unexpected argument 'extra'",
            ),
            (
                vec![
                    "settings",
                    "get",
                    "max_body_bytes",
                    "extra",
                    "--token-file",
                    "t",
                ],
                "unexpected argument 'extra'",
            ),
            (
                vec![
                    "settings",
                    "list",
                    "--url",
                    "ftp://127.0.0.1:8080",
                    "--token-file",
                    "t",
                ],
                "invalid value for '--url'",
            ),
            (
                vec![
                    "settings",
                    "list",
                    "--url",
                    "http://user:password@127.0.0.1:8080",
                    "--token-file",
                    "t",
                ],
                "invalid value for '--url'",
            ),
            (
                vec!["settings", "list", "--token-file", "t", "--token-file", "u"],
                "option '--token-file' specified more than once",
            ),
            (
                vec!["settings", "list", "--url"],
                "option '--url' requires a value",
            ),
            (
                vec!["settings", "list", "--token-file"],
                "option '--token-file' requires a value",
            ),
            (
                vec!["settings", "list", "--token-file="],
                "option '--token-file' requires a non-empty value",
            ),
            (
                vec![
                    "settings",
                    "set",
                    "max_body_bytes",
                    "--value",
                    "--expected-revision",
                    "0",
                    "--token-file",
                    "t",
                ],
                "option '--value' requires a value",
            ),
            (
                vec![
                    "settings",
                    "set",
                    "max_body_bytes",
                    "--value",
                    "1",
                    "--expected-revision",
                    "0",
                    "--expected-revision",
                    "1",
                    "--token-file",
                    "t",
                ],
                "option '--expected-revision' specified more than once",
            ),
            (
                vec!["settings", "list", "--bogus", "--token-file", "t"],
                "unknown option '--bogus'",
            ),
        ];
        for (args, needle) in cases {
            let message = usage_error(&args);
            assert!(
                message.contains(needle),
                "args {args:?} must contain {needle:?}: {message}"
            );
            assert!(!message.contains("password"), "args {args:?}: {message}");
        }
    }

    #[test]
    fn top_level_errors_are_clear() {
        assert!(usage_error(&[]).contains("missing command"));
        assert!(usage_error(&["frobnicate"]).contains("unknown command 'frobnicate'"));
        assert!(usage_error(&["--bogus"]).contains("unknown option '--bogus'"));
        assert!(usage_error(&["--version", "extra"]).contains("unexpected argument 'extra'"));
        assert!(usage_error(&["health", "--bogus"]).contains("unknown option '--bogus'"));
        assert!(usage_error(&["health", "--url"]).contains("requires a value"));
    }

    #[cfg(unix)]
    #[test]
    fn non_utf8_arguments_are_rejected_without_panicking() {
        use std::os::unix::ffi::OsStringExt;

        let bad = OsString::from_vec(vec![b'-', b'-', 0xff]);
        let error = parse_args([bad]).expect_err("non-UTF-8 command must be rejected");
        assert!(error.to_string().contains("not valid UTF-8"), "{error}");
    }
}
