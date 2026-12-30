//! `chiron-cli` 二进制入口：解析参数并分派到 `serve` / `migrate` / `health` / `settings`。

use std::process::ExitCode;

use chiron_cli::{
    CliError, Command, check_health, help_text, parse_args, run_migrate, run_settings, server,
    version_text,
};

#[tokio::main]
async fn main() -> ExitCode {
    match run().await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("chiron-cli: {error}");
            if matches!(error, CliError::Usage(_)) {
                eprintln!("Try 'chiron-cli --help' for usage.");
            }
            ExitCode::from(error.exit_code())
        }
    }
}

async fn run() -> Result<(), CliError> {
    match parse_args(std::env::args_os().skip(1))? {
        Command::Help => {
            print!("{}", help_text());
            Ok(())
        }
        Command::Version => {
            println!("{}", version_text());
            Ok(())
        }
        Command::Serve(options) => {
            chiron_gateway::init_tracing();
            server::serve(&options).await?;
            Ok(())
        }
        Command::Migrate(options) => {
            let report = run_migrate(&options.data_dir)?;
            println!("{report}");
            Ok(())
        }
        Command::Health(options) => {
            let report = check_health(&options.base_url).await?;
            println!("{report}");
            Ok(())
        }
        Command::Settings(options) => {
            let report = run_settings(&options).await?;
            print!("{report}");
            Ok(())
        }
    }
}
