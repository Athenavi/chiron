use std::{ffi::OsString, process::ExitCode};

use chiron_server::{
    CliError, Command, HELP_TEXT, SERVER_NAME, Server, ServerConfig, cli, init_admin_with_password,
};

#[tokio::main]
async fn main() -> ExitCode {
    chiron_server::init_tracing();

    let args = match collect_args(std::env::args_os().skip(1)) {
        Ok(args) => args,
        Err(error) => return report(error),
    };
    let command = match cli::parse_args(args) {
        Ok(command) => command,
        Err(error) => return report(error),
    };

    match command {
        Command::Help => {
            println!(
                "{}",
                HELP_TEXT.replace("<VERSION>", env!("CARGO_PKG_VERSION"))
            );
            ExitCode::SUCCESS
        }
        Command::Version => {
            println!("{SERVER_NAME} {}", env!("CARGO_PKG_VERSION"));
            ExitCode::SUCCESS
        }
        Command::Serve { config } => serve(config).await,
        Command::InitAdmin {
            config,
            email,
            username,
            name,
            password_env,
        } => init_admin(
            config,
            &email,
            username.as_deref(),
            name.as_deref(),
            &password_env,
        ),
    }
}

fn collect_args(args: impl Iterator<Item = OsString>) -> Result<Vec<String>, CliError> {
    args.map(|arg| {
        arg.into_string()
            .map_err(|_| CliError::Usage("command-line arguments must be valid UTF-8".to_owned()))
    })
    .collect()
}

fn report(error: CliError) -> ExitCode {
    eprintln!("error: {error}");
    ExitCode::from(error.exit_code())
}

async fn serve(config: Option<std::path::PathBuf>) -> ExitCode {
    let path = match cli::resolve_config_path(config) {
        Ok(path) => path,
        Err(error) => return report(error),
    };
    let config = match ServerConfig::load(&path) {
        Ok(config) => config,
        Err(error) => {
            eprintln!("error: {error}");
            return ExitCode::from(1);
        }
    };
    let server = match Server::bind(config).await {
        Ok(server) => server,
        Err(error) => {
            eprintln!("error: {error}");
            return ExitCode::from(1);
        }
    };
    let address = server.local_addr();
    eprintln!("chiron-server listening on http://{address}");
    let shutdown = async {
        if let Err(error) = tokio::signal::ctrl_c().await {
            tracing::warn!(%error, "failed to listen for Ctrl-C; server will keep running until the process is closed");
        }
    };
    match server.serve(shutdown).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("error: {error}");
            ExitCode::from(1)
        }
    }
}

fn init_admin(
    config: Option<std::path::PathBuf>,
    email: &str,
    username: Option<&str>,
    name: Option<&str>,
    password_env: &str,
) -> ExitCode {
    let path = match cli::resolve_config_path(config) {
        Ok(path) => path,
        Err(error) => return report(error),
    };
    let config = match ServerConfig::load(&path) {
        Ok(config) => config,
        Err(error) => {
            eprintln!("error: {error}");
            return ExitCode::from(1);
        }
    };
    let password = match std::env::var(password_env) {
        Ok(password) => password,
        Err(_) => {
            eprintln!(
                "error: environment variable {password_env} is not set; set it for this one-time init-admin invocation (the password is never accepted as a command-line flag)"
            );
            return ExitCode::from(1);
        }
    };
    match init_admin_with_password(
        &config,
        email,
        username.unwrap_or(""),
        name.unwrap_or(""),
        &password,
    ) {
        Ok(report) => {
            println!(
                "administrator created: email={} role={} database={}",
                report.email,
                report.role,
                report.database_path.display()
            );
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("error: {error}");
            ExitCode::from(1)
        }
    }
}
