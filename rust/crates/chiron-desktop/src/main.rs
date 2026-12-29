mod config;
mod runtime;

use std::fs;
use std::path::Path;
use std::process::ExitCode;
use std::time::Duration;

use chiron_platform::PlatformError;
use chiron_platform::single_instance::{self, SingleInstanceGuard};
use chiron_ui::shell::AppShell;
use chiron_ui::{Lang, ThemeName};
use config::{APP_NAME, Config};
use gpui_kit::{AppContext, QuitMode, TaskExt, TitlebarOptions, WindowOptions};
use runtime::{ServiceRuntime, ServiceStatus};
use tracing::{error, info, warn};

const INSTANCE_NAME: &str = "chiron-desktop";
const SERVICE_READY_TIMEOUT: Duration = Duration::from_secs(10);

fn main() -> ExitCode {
    chiron_gateway::init_tracing();

    let (config, config_path) = match Config::load() {
        Ok(loaded) => loaded,
        Err(error) => {
            error!(%error, "failed to load Chiron config");
            return ExitCode::FAILURE;
        }
    };
    if let Err(error) = chiron_contract::ContractBundle::load().and_then(|bundle| bundle.validate())
    {
        error!(%error, "invalid contracts");
        return ExitCode::FAILURE;
    }

    let data_dir = match Config::data_dir_for(&config_path) {
        Ok(data_dir) => data_dir,
        Err(error) => {
            error!(
                %error,
                config = %config_path.display(),
                "failed to derive local data directory from config path"
            );
            return ExitCode::FAILURE;
        }
    };
    if let Err(error) = fs::create_dir_all(&data_dir) {
        error!(
            %error,
            data_dir = %data_dir.display(),
            "failed to create local data directory"
        );
        return ExitCode::FAILURE;
    }

    let _instance_guard = match acquire_instance(&data_dir) {
        Ok(Some(guard)) => guard,
        Ok(None) => {
            log_running_instance(&data_dir);
            return ExitCode::SUCCESS;
        }
        Err(error) => {
            error!(
                %error,
                data_dir = %data_dir.display(),
                "failed to acquire single-instance lock"
            );
            return ExitCode::FAILURE;
        }
    };

    let mut runtime = match ServiceRuntime::start(&data_dir) {
        Ok(runtime) => runtime,
        Err(error) => {
            error!(
                %error,
                data_dir = %data_dir.display(),
                "failed to start local service"
            );
            return ExitCode::FAILURE;
        }
    };
    spawn_readiness_logger(runtime.status());

    info!(
        config = %config_path.display(),
        data_dir = %data_dir.display(),
        api = %config.api_base_url,
        timeout_secs = config.request_timeout_secs,
        "chiron-desktop starting"
    );

    gpui_kit::application()
        .with_assets(gpui_kit::assets::Assets)
        .with_quit_mode(QuitMode::LastWindowClosed)
        .run(|cx| {
            gpui_kit::init(cx);
            chiron_ui::init(cx);
            gpui_kit::open_window(
                WindowOptions {
                    titlebar: Some(TitlebarOptions {
                        title: Some(APP_NAME.into()),
                        ..TitlebarOptions::default()
                    }),
                    ..WindowOptions::default()
                },
                cx,
                |_, cx| cx.new(|_| AppShell::new(ThemeName::ChironDark, Lang::ZhCn)),
            )
            .detach_and_log_err(cx);
        });

    runtime.shutdown();
    info!("chiron-desktop exited");
    ExitCode::SUCCESS
}

fn acquire_instance(data_dir: &Path) -> Result<Option<SingleInstanceGuard>, PlatformError> {
    single_instance::acquire_in(
        &data_dir.join(single_instance::LOCK_DIR_NAME),
        INSTANCE_NAME,
    )
}

fn log_running_instance(data_dir: &Path) {
    let lock_dir = data_dir.join(single_instance::LOCK_DIR_NAME);
    let holder = single_instance::lock_file_path(&lock_dir, INSTANCE_NAME)
        .ok()
        .and_then(|path| single_instance::read_lock_info(&path).ok().flatten());
    match holder {
        Some(info) => info!(
            pid = info.pid,
            instance = INSTANCE_NAME,
            "another Chiron instance is already running; exiting"
        ),
        None => info!(
            instance = INSTANCE_NAME,
            lock_dir = %lock_dir.display(),
            "another Chiron instance is already running; exiting"
        ),
    }
}

fn spawn_readiness_logger(status: ServiceStatus) {
    let result = std::thread::Builder::new()
        .name("chiron-service-ready".to_owned())
        .spawn(move || match status.wait_ready(SERVICE_READY_TIMEOUT) {
            Ok(info) => match runtime::probe_health(info.gateway_addr) {
                Ok(()) => info!(
                    gateway_addr = %info.gateway_addr,
                    schema_version = info.schema_version,
                    "embedded gateway health check passed"
                ),
                Err(error) => error!(
                    gateway_addr = %info.gateway_addr,
                    %error,
                    "embedded gateway health check failed"
                ),
            },
            Err(error) => warn!(%error, "local service did not become ready"),
        });
    if let Err(error) = result {
        warn!(%error, "failed to spawn service readiness logger");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn instance_lock_is_scoped_to_derived_data_dir_and_released() {
        let dir = tempfile::tempdir().expect("tempdir");
        let config_path = dir.path().join(config::DEFAULT_CONFIG_FILE_NAME);
        fs::write(&config_path, b"{}").expect("write temp config");
        let data_dir = Config::data_dir_for(&config_path).expect("derive data dir");
        assert_eq!(data_dir, dir.path());

        let guard = acquire_instance(&data_dir)
            .expect("acquire instance lock")
            .expect("first instance should own the lock");
        assert!(guard.path().starts_with(dir.path()));
        assert!(
            acquire_instance(&data_dir)
                .expect("second acquire")
                .is_none()
        );

        let lock_path = guard.path().to_path_buf();
        drop(guard);
        assert!(!lock_path.exists());
        assert!(acquire_instance(&data_dir).expect("reacquire").is_some());
    }
}
