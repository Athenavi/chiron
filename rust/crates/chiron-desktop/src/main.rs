mod agent;
mod config;
mod runtime;
mod ui_runtime;

use std::fs;
use std::path::Path;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use chiron_client::{ChironClient, ClientConfig, ClientError, HttpChironClient};
use chiron_platform::PlatformError;
use chiron_platform::single_instance::{self, SingleInstanceGuard};
use chiron_ui::shell::AppShell;
use chiron_ui::{Lang, ThemeName};
use config::{APP_NAME, Config};
use gpui_kit::{AppContext, QuitMode, TaskExt, TitlebarOptions, WindowOptions};
use runtime::{ServiceInfo, ServiceRuntime, ServiceStatus};
use tracing::{error, info, warn};
use ui_runtime::UiRuntime;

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

    // GPUI 的 `cx.spawn` 在 UI 主线程轮询；reqwest 与 Tokio 定时器需要该线程始终处于
    // runtime context 中。让事件循环运行在此 runtime 内，而不是临时 `block_on` 网络调用。
    let ui_runtime = match UiRuntime::new() {
        Ok(ui_runtime) => ui_runtime,
        Err(error) => {
            error!(%error, "failed to create UI network runtime");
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

    // 只等待本地 SQLite 迁移与回环监听完成；不等待任何外部网络或 LLM。
    let client =
        connect_embedded_gateway(&runtime, Duration::from_secs(config.request_timeout_secs));
    info!(
        config = %config_path.display(),
        data_dir = %data_dir.display(),
        chat_client = client.is_some(),
        timeout_secs = config.request_timeout_secs,
        "chiron-desktop starting"
    );

    ui_runtime.run(|| {
        gpui_kit::application()
            .with_assets(gpui_kit::assets::Assets)
            .with_quit_mode(QuitMode::LastWindowClosed)
            .run(move |cx| {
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
                    move |_, cx| {
                        let shell = match client {
                            Some(client) => {
                                AppShell::with_client(ThemeName::ChironDark, Lang::ZhCn, client)
                            }
                            // 服务启动失败或客户端无法构造时保留原有的纯 shell 行为。
                            None => AppShell::new(ThemeName::ChironDark, Lang::ZhCn),
                        };
                        cx.new(|_| shell)
                    },
                )
                .detach_and_log_err(cx);
            });
    });
    // 先关闭 UI 网络 runtime，再停止内嵌网关，避免关闭期间还有新的客户端请求。
    drop(ui_runtime);

    runtime.shutdown();
    info!("chiron-desktop exited");
    ExitCode::SUCCESS
}

/// 等待内嵌网关就绪并构造指向其回环地址的真实客户端。
///
/// 任何失败都会记录错误并返回 `None`，调用方以无 client 的静态壳继续启动。
fn connect_embedded_gateway(
    runtime: &ServiceRuntime,
    request_timeout: Duration,
) -> Option<Arc<dyn ChironClient>> {
    let info = match runtime.status().wait_ready(SERVICE_READY_TIMEOUT) {
        Ok(info) => info,
        Err(error) => {
            error!(
                %error,
                timeout = ?SERVICE_READY_TIMEOUT,
                "embedded service failed to become ready; opening window without chat client"
            );
            return None;
        }
    };
    match build_gateway_client(info, request_timeout) {
        Ok(client) => {
            info!(
                gateway_addr = %info.gateway_addr,
                schema_version = info.schema_version,
                request_timeout_secs = request_timeout.as_secs(),
                "embedded gateway client ready"
            );
            Some(Arc::new(client))
        }
        Err(error) => {
            error!(
                gateway_addr = %info.gateway_addr,
                %error,
                "failed to create embedded gateway client; opening window without chat client"
            );
            None
        }
    }
}

fn build_gateway_client(
    info: ServiceInfo,
    request_timeout: Duration,
) -> Result<HttpChironClient, ClientError> {
    let config = ClientConfig::new(&info.base_url())?.with_request_timeout(request_timeout)?;
    HttpChironClient::new(config)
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
    fn gateway_client_targets_the_embedded_loopback_url_and_configured_timeout() {
        let info = ServiceInfo {
            gateway_addr: "127.0.0.1:43123".parse().expect("socket address"),
            schema_version: 7,
        };
        let client =
            build_gateway_client(info, Duration::from_secs(12)).expect("build gateway client");
        assert_eq!(client.config().base_url(), "http://127.0.0.1:43123/");
        assert_eq!(client.config().request_timeout(), Duration::from_secs(12));
        assert!(!client.is_authenticated());
    }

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
