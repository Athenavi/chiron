//! Hand-written command-line parsing for the standalone server.
//!
//! Only two execution commands exist: serve and `init-admin`. Configuration values live in the
//! typed JSON file; the CLI only locates that file and collects the one-time administrator
//! setup inputs. No gateway override flags or environment-variable layers are accepted here.

use std::{ffi::OsString, fmt, path::PathBuf};

use crate::config::{ADMIN_PASSWORD_ENV, CONFIG_PATH_ENV, valid_env_name};

/// CLI parse/bootstrap error. `Usage` exits with code 2; `Runtime` exits with code 1.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CliError {
    /// Invalid arguments or missing required inputs.
    Usage(String),
    /// Environment/configuration problem outside argument syntax.
    Runtime(String),
}

impl CliError {
    /// Process exit code for this error category.
    pub fn exit_code(&self) -> u8 {
        match self {
            Self::Usage(_) => 2,
            Self::Runtime(_) => 1,
        }
    }
}

impl fmt::Display for CliError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Usage(message) | Self::Runtime(message) => formatter.write_str(message),
        }
    }
}

impl std::error::Error for CliError {}

/// Parsed command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    /// Run the standalone server (default command).
    Serve {
        /// Explicit `--config <FILE>`; env `CHIRON_SERVER_CONFIG_PATH` is the fallback.
        config: Option<PathBuf>,
    },
    /// Create an initial administrator directly in SQLite.
    InitAdmin {
        /// Explicit config path; env fallback applies.
        config: Option<PathBuf>,
        /// Login email for the new administrator.
        email: String,
        /// Optional username (second login identifier).
        username: Option<String>,
        /// Optional display name.
        name: Option<String>,
        /// Environment variable **name** holding the password. Defaults to
        /// [`ADMIN_PASSWORD_ENV`].
        password_env: String,
    },
    /// Print usage and exit successfully.
    Help,
    /// Print version and exit successfully.
    Version,
}

/// Help text exposed by `--help`/`help`.
pub const HELP_TEXT: &str = "\
chiron-server <VERSION> — standalone Chiron remote server

USAGE:
  chiron-server [serve] --config <FILE>
  chiron-server --config <FILE>                 (serve is the default command)
  chiron-server init-admin --config <FILE> --email <EMAIL>
      [--username <USERNAME>] [--name <DISPLAY_NAME>] [--password-env <ENV>]
  chiron-server --help | --version

CONFIG:
  The JSON config file is the authoritative source for the listener, SQLite data directory,
  public HTTPS URL/TLS-termination assumption, and the optional OpenAI-compatible agent.
  `CHIRON_SERVER_CONFIG_PATH` may locate the file when --config is omitted.
  No `CHIRON_GATEWAY_*` or other environment override layer is read by this binary.

SECURITY / BOOTSTRAP:
  The server never creates a passwordless local-owner account. It starts with no users until
  an operator runs `init-admin`. The one-time password is read from the environment variable
  named by --password-env (default CHIRON_SERVER_ADMIN_PASSWORD), never from a flag or config
  file. Only its Argon2id hash is stored. The created account has role `admin`.
  TLS is expected to terminate at an external reverse proxy; this binary does not serve TLS.
  Non-loopback binds require explicit config opt-in plus an https public_url.

DEVICE BRIDGE / CUA:
  Device bridge v2 identity/ticket/WebSocket lifecycle, device list/revoke, and the server-side
  operation relays are implemented; /v1/meta reports device_bridge_v2=true,
  device_management=true, cua_remote=true (server proxy only; local cua.enabled stays false).
  Authenticated owners can POST /v1/devices/{id}/fs/list, fs/read, cua/list, and cua/call;
  the server relays each as a request frame to the user's online device and never reads local
  files or launches cua-driver itself. The desktop device client, root authorization store,
  and local CUA ConsentGate are not part of this crate, so remote CUA needs that client work
  before it is usable end to end. Write operations are not implemented.
";

/// Parse arguments (without `argv[0]`).
pub fn parse_args<I>(args: I) -> Result<Command, CliError>
where
    I: IntoIterator<Item = String>,
{
    let mut iter = args.into_iter();
    let first = iter.next();
    match first.as_deref() {
        Some("init-admin") => parse_init_admin(iter),
        Some("serve") => parse_serve(iter),
        Some("--help") | Some("-h") | Some("help") => Ok(Command::Help),
        Some("--version") | Some("-V") => Ok(Command::Version),
        Some(other) if other.starts_with('-') => {
            parse_serve(std::iter::once(other.to_owned()).chain(iter))
        }
        Some(other) => Err(CliError::Usage(format!(
            "unknown command or argument '{other}'; expected 'serve' or 'init-admin'"
        ))),
        None => Ok(Command::Serve { config: None }),
    }
}

fn parse_serve<I>(args: I) -> Result<Command, CliError>
where
    I: IntoIterator<Item = String>,
{
    let mut config = None;
    let mut iter = args.into_iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--help" | "-h" => return Ok(Command::Help),
            "--version" | "-V" => return Ok(Command::Version),
            "--config" => {
                config = Some(PathBuf::from(next_value(&mut iter, "--config")?));
            }
            _ if arg.starts_with("--config=") => {
                let value = &arg["--config=".len()..];
                if value.is_empty() {
                    return Err(CliError::Usage(
                        "--config requires a non-empty file path".to_owned(),
                    ));
                }
                config = Some(PathBuf::from(value));
            }
            other => {
                return Err(CliError::Usage(format!(
                    "unknown argument '{other}' for serve"
                )));
            }
        }
    }
    Ok(Command::Serve { config })
}

fn parse_init_admin<I>(args: I) -> Result<Command, CliError>
where
    I: IntoIterator<Item = String>,
{
    let mut config = None;
    let mut email: Option<String> = None;
    let mut username = None;
    let mut name = None;
    let mut password_env = ADMIN_PASSWORD_ENV.to_owned();
    let mut iter = args.into_iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--help" | "-h" => return Ok(Command::Help),
            "--config" => config = Some(PathBuf::from(next_value(&mut iter, "--config")?)),
            "--email" => email = Some(next_value(&mut iter, "--email")?),
            "--username" => username = Some(next_value(&mut iter, "--username")?),
            "--name" => name = Some(next_value(&mut iter, "--name")?),
            "--password-env" => {
                password_env = next_value(&mut iter, "--password-env")?;
            }
            _ => {
                if let Some((flag, value)) = split_equals(&arg) {
                    match flag {
                        "--config" if !value.is_empty() => {
                            config = Some(PathBuf::from(value));
                        }
                        "--email" if !value.is_empty() => email = Some(value.to_owned()),
                        "--username" if !value.is_empty() => username = Some(value.to_owned()),
                        "--name" if !value.is_empty() => name = Some(value.to_owned()),
                        "--password-env" if !value.is_empty() => {
                            password_env = value.to_owned();
                        }
                        _ => {
                            return Err(CliError::Usage(format!(
                                "unknown or empty argument '{arg}' for init-admin"
                            )));
                        }
                    }
                } else {
                    return Err(CliError::Usage(format!(
                        "unknown argument '{arg}' for init-admin"
                    )));
                }
            }
        }
    }

    let Some(email) = email
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
    else {
        return Err(CliError::Usage(
            "init-admin requires --email <EMAIL>".to_owned(),
        ));
    };
    if !valid_env_name(&password_env) {
        return Err(CliError::Usage(format!(
            "--password-env must be a valid environment variable name (got {password_env:?})"
        )));
    }
    Ok(Command::InitAdmin {
        config,
        email,
        username: username
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty()),
        name: name
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty()),
        password_env,
    })
}

fn split_equals(arg: &str) -> Option<(&str, &str)> {
    if !arg.starts_with("--") {
        return None;
    }
    arg.split_once('=')
}

fn next_value<I>(iter: &mut I, flag: &str) -> Result<String, CliError>
where
    I: Iterator<Item = String>,
{
    let value = iter
        .next()
        .ok_or_else(|| CliError::Usage(format!("{flag} requires a value")))?;
    if value.is_empty() {
        return Err(CliError::Usage(format!(
            "{flag} requires a non-empty value"
        )));
    }
    Ok(value)
}

/// Resolve the configuration path from an explicit flag or the one bootstrap environment
/// variable. Path existence/validation is the caller's next step.
pub fn resolve_config_path(cli: Option<PathBuf>) -> Result<PathBuf, CliError> {
    resolve_config_path_with(cli, |key| std::env::var_os(key))
}

/// Testable variant of [`resolve_config_path`].
pub fn resolve_config_path_with<F>(cli: Option<PathBuf>, lookup: F) -> Result<PathBuf, CliError>
where
    F: Fn(&str) -> Option<OsString>,
{
    if let Some(config) = cli.filter(|path| !path.as_os_str().is_empty()) {
        return Ok(config);
    }
    if let Some(value) = lookup(CONFIG_PATH_ENV).filter(|value| !value.is_empty()) {
        return Ok(PathBuf::from(value));
    }
    Err(CliError::Usage(format!(
        "a config file is required; pass --config <FILE> or set {CONFIG_PATH_ENV}"
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Result<Command, CliError> {
        parse_args(args.iter().map(|arg| (*arg).to_owned()))
    }

    #[test]
    fn serve_is_default_and_accepts_config_in_both_forms() {
        assert_eq!(parse(&[]).unwrap(), Command::Serve { config: None });
        assert_eq!(
            parse(&["--config", "server.json"]).unwrap(),
            Command::Serve {
                config: Some(PathBuf::from("server.json"))
            }
        );
        assert_eq!(
            parse(&["serve", "--config=server.json"]).unwrap(),
            Command::Serve {
                config: Some(PathBuf::from("server.json"))
            }
        );
    }

    #[test]
    fn init_admin_defaults_password_env_and_requires_email() {
        let command = parse(&[
            "init-admin",
            "--config",
            "server.json",
            "--email",
            "admin@example.test",
        ])
        .expect("valid init-admin");
        assert_eq!(
            command,
            Command::InitAdmin {
                config: Some(PathBuf::from("server.json")),
                email: "admin@example.test".to_owned(),
                username: None,
                name: None,
                password_env: ADMIN_PASSWORD_ENV.to_owned(),
            }
        );
        assert!(parse(&["init-admin"]).is_err());
        assert!(
            parse(&[
                "init-admin",
                "--email",
                "admin@example.test",
                "--password-env",
                "bad name"
            ])
            .is_err()
        );
    }

    #[test]
    fn config_path_prefers_the_flag_then_the_bootstrap_env() {
        assert_eq!(
            resolve_config_path_with(Some(PathBuf::from("flag.json")), |_| Some(OsString::from(
                "env.json"
            )))
            .unwrap(),
            PathBuf::from("flag.json")
        );
        assert_eq!(
            resolve_config_path_with(None, |key| (key == CONFIG_PATH_ENV)
                .then(|| OsString::from("env.json")))
            .unwrap(),
            PathBuf::from("env.json")
        );
        assert!(resolve_config_path_with(None, |_| None).is_err());
    }
}
