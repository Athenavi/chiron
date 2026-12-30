use std::path::PathBuf;
use std::process::ExitCode;

use chiron_update::apply::apply_plan;
use chiron_update::error::UpdateError;

fn usage() -> &'static str {
    "chiron-updater --plan <plan.json> --plan-sha256 <hex> --install-root <dir>"
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("chiron-updater: {error}");
            ExitCode::from(2)
        }
    }
}

fn run() -> Result<(), UpdateError> {
    let mut args = std::env::args_os().skip(1);
    let mut plan: Option<PathBuf> = None;
    let mut plan_sha256: Option<String> = None;
    let mut install_root: Option<PathBuf> = None;
    while let Some(arg) = args.next() {
        match arg.to_string_lossy().as_ref() {
            "--plan" => plan = args.next().map(PathBuf::from),
            "--plan-sha256" => {
                plan_sha256 = args
                    .next()
                    .map(|value| value.to_string_lossy().trim().to_ascii_lowercase())
            }
            "--install-root" => install_root = args.next().map(PathBuf::from),
            "--help" | "-h" => {
                println!("{}", usage());
                return Ok(());
            }
            other => {
                return Err(UpdateError::Plan(format!(
                    "unknown argument {other}; usage: {}",
                    usage()
                )));
            }
        }
    }
    let plan = plan.ok_or_else(|| UpdateError::Plan(format!("missing --plan; {}", usage())))?;
    let plan_sha256 = plan_sha256
        .ok_or_else(|| UpdateError::Plan(format!("missing --plan-sha256; {}", usage())))?;
    let install_root = install_root
        .ok_or_else(|| UpdateError::Plan(format!("missing --install-root; {}", usage())))?;
    let result = apply_plan(&plan, &plan_sha256, &install_root)?;
    let json = serde_json::to_string(&result).map_err(UpdateError::from)?;
    println!("{json}");
    if let Some(error) = result.relaunch_error {
        return Err(UpdateError::Apply(format!(
            "files were updated but the new version could not be started: {error}"
        )));
    }
    Ok(())
}
