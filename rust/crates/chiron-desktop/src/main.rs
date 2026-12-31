mod agent;
mod config;
mod device;
mod device_status;
mod hotkey_host;
mod logging;
mod notification_service;
mod notifications;
mod quick_ask;
mod runtime;
mod token_store;
mod tray_host;
mod ui_runtime;
mod update_host;

use std::fs;
use std::path::Path;
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::AtomicIsize;
use std::time::Duration;
use std::{env, thread};

use chiron_client::{ChironClient, ClientConfig, ClientError, HttpChironClient, ServerMeta};
use chiron_platform::PlatformError;
use chiron_platform::single_instance;
use chiron_ui::pages::settings::{
    ConnectionMode as UiConnectionMode, ConnectionSettings as UiConnectionSettings,
    ConnectionSettingsSource,
};
use chiron_ui::shell::AppShell;
use chiron_ui::{Lang, ThemeName};
use config::{APP_NAME, ConfigPaths, DesktopSettings, LoadedDesktopConfig, StartupSettings};
use gpui_kit::{
    AppContext, Bounds, QuitMode, TaskExt, TitlebarOptions, WindowBounds, WindowOptions, px, size,
};
use runtime::{ServiceError, ServiceInfo, ServiceRuntime};
use tracing::{error, info, warn};
use ui_runtime::UiRuntime;

const INSTANCE_NAME: &str = "chiron-desktop";
/// 默认窗口逻辑尺寸（1440×900）。`Bounds::centered` 会按主显示器可见区域收缩，
/// 因此 150% DPI / 小工作区下也不会把标题栏放到屏幕外。
const DEFAULT_WINDOW_WIDTH: f32 = 1440.0;
const DEFAULT_WINDOW_HEIGHT: f32 = 900.0;
/// 最小可用逻辑尺寸；小于常见显示器可见区域，避免窗口无法完整显示。
const MIN_WINDOW_WIDTH: f32 = 960.0;
const MIN_WINDOW_HEIGHT: f32 = 640.0;

/// Real desktop `config.json` connection editor used by the Settings page.
///
/// Reads and atomically rewrites the v2 file on the host. Only the `connection` slot is
/// changed; the rest of the user's configuration is preserved and validated before writing.
struct DesktopConnectionSettingsSource {
    paths: ConfigPaths,
}

impl ConnectionSettingsSource for DesktopConnectionSettingsSource {
    fn load(&self) -> Result<UiConnectionSettings, String> {
        let loaded = load_desktop_settings(&self.paths)?;
        Ok(connection_from_config(&loaded.settings.connection))
    }

    fn save(&self, settings: &UiConnectionSettings) -> Result<UiConnectionSettings, String> {
        let mut loaded = load_desktop_settings(&self.paths)?;
        loaded.settings.connection = connection_to_config(settings);
        loaded
            .settings
            .save_to(&loaded.paths.config_path)
            .map_err(|error| format!("failed to save desktop configuration: {error}"))?;
        Ok(settings.clone())
    }
}

fn load_desktop_settings(paths: &ConfigPaths) -> Result<LoadedDesktopConfig, String> {
    DesktopSettings::load_from_path(paths, |_| None)
        .map_err(|error| format!("failed to load desktop configuration: {error}"))
}

fn connection_from_config(connection: &config::ConnectionSettings) -> UiConnectionSettings {
    UiConnectionSettings {
        mode: match connection.mode {
            config::ConnectionMode::Local => UiConnectionMode::Local,
            config::ConnectionMode::Remote => UiConnectionMode::Remote,
        },
        api_url: connection.api_url.clone(),
        allow_insecure: connection.allow_insecure,
    }
}

fn connection_to_config(connection: &UiConnectionSettings) -> config::ConnectionSettings {
    config::ConnectionSettings {
        mode: match connection.mode {
            UiConnectionMode::Local => config::ConnectionMode::Local,
            UiConnectionMode::Remote => config::ConnectionMode::Remote,
        },
        api_url: connection.api_url.clone(),
        allow_insecure: connection.allow_insecure,
    }
}

fn main() -> ExitCode {
    if let Some(code) = handle_version_flag() {
        return code;
    }
    let paths = match ConfigPaths::resolve() {
        Ok(paths) => paths,
        Err(error) => {
            return fail_before_logging(None, &format!("failed to resolve Chiron paths: {error}"));
        }
    };
    if let Err(error) = fs::create_dir_all(&paths.data_dir) {
        return fail_before_logging(
            None,
            &format!(
                "failed to create local data directory {}: {error}",
                paths.data_dir.display()
            ),
        );
    }

    // 先取得单实例锁，再做任何可能写入磁盘的配置恢复/迁移。另一个实例持有锁时
    // 不再读改 config.json，避免与正在运行的实例竞争。
    let acquisition = match acquire_instance(&paths.data_dir) {
        Ok(acquisition) => acquisition,
        Err(error) => {
            return fail_before_logging(
                Some(&paths.data_dir),
                &format!("failed to acquire single-instance lock: {error}"),
            );
        }
    };
    if acquisition.guard().is_none() {
        log_running_instance(&paths.data_dir);
        return ExitCode::SUCCESS;
    }

    let mut loaded = match DesktopSettings::load_from_path(&paths, |key| env::var(key).ok()) {
        Ok(loaded) => loaded,
        Err(error) => {
            return fail_before_logging(
                Some(&paths.data_dir),
                &format!("failed to load Chiron configuration: {error}"),
            );
        }
    };
    let log_file = match logging::init(&loaded.settings, &paths.data_dir) {
        Ok(path) => path,
        Err(error) => {
            return fail_before_logging(
                Some(&paths.data_dir),
                &format!("failed to initialize Chiron logging: {error}"),
            );
        }
    };
    log_startup_context(&loaded, log_file.as_deref(), &acquisition);
    let _instance_guard = acquisition
        .into_guard()
        .expect("guard presence was checked before loading configuration");

    // 在创建任何窗口/投递通知之前设置进程 AUMID 并注册当前用户的 AppUserModelId 键；
    // 失败只记录日志，不阻止启动（Windows 通知可能因此不显示）。
    notifications::configure_native_notifications();

    if let Err(error) = loaded.settings.ensure_runtime_supported() {
        error!(%error, "configured desktop connection mode is not available");
        return fail_after_logging(&paths.data_dir, &error.to_string());
    }

    match loaded.persist_if_needed() {
        Ok(true) => info!(
            config = %loaded.paths.config_path.display(),
            "desktop configuration persisted as schema v2"
        ),
        Ok(false) => {}
        Err(error) => warn!(
            %error,
            config = %loaded.paths.config_path.display(),
            "failed to persist the recovered/migrated configuration; continuing with in-memory settings"
        ),
    }

    if let Err(error) = chiron_contract::ContractBundle::load().and_then(|bundle| bundle.validate())
    {
        error!(%error, "invalid contracts");
        return fail_after_logging(
            &paths.data_dir,
            &format!("invalid bundled contracts: {error}"),
        );
    }

    let mut local_runtime: Option<ServiceRuntime> = None;
    let mut device_bridge: Option<device::DeviceBridgeHandle> = None;
    // Settings 的“设备桥与远程能力”状态源：local 时如实报告“本地模式不启用设备桥”；
    // remote 时在下面替换为真实 opt-in/CUA 可用性，并在桥启动后接入其状态 watch 通道。
    let mut device_source = device_status::DesktopDeviceStatusSource::local();
    let client: Arc<dyn ChironClient> = match loaded.settings.connection.mode {
        config::ConnectionMode::Local => {
            let agent = agent::resolve(&loaded.settings.provider_fallback, &paths.data_dir);
            for warning in &agent.warnings {
                warn!(%warning, "provider fallback warning");
            }
            let mut runtime =
                match ServiceRuntime::start(&paths.data_dir, &loaded.settings, agent.mode) {
                    Ok(runtime) => runtime,
                    Err(error) => {
                        error!(
                            %error,
                            data_dir = %paths.data_dir.display(),
                            "failed to start local service"
                        );
                        return fail_after_logging(
                            &paths.data_dir,
                            &format!("failed to start the local service: {error}"),
                        );
                    }
                };
            let client = match connect_embedded_gateway(
                &runtime,
                Duration::from_secs(loaded.settings.request_timeout_secs),
                &loaded.settings.startup,
            ) {
                Ok(client) => client,
                Err(error) => {
                    error!(%error, "embedded gateway did not become usable");
                    if !runtime.shutdown() {
                        warn!(
                            timeout_secs = loaded.settings.startup.shutdown_timeout_secs,
                            "local service exceeded the shutdown timeout during startup failure handling"
                        );
                    }
                    return fail_after_logging(&paths.data_dir, &error);
                }
            };
            local_runtime = Some(runtime);
            client
        }
        config::ConnectionMode::Remote => {
            let client = match connect_remote_gateway(&loaded.settings, &paths.data_dir) {
                Ok(client) => client,
                Err(error) => {
                    error!(%error, "failed to construct the remote gateway client");
                    return fail_after_logging(
                        &paths.data_dir,
                        &format!("failed to configure the remote gateway: {error}"),
                    );
                }
            };
            let meta = match probe_remote_gateway(&client) {
                Ok(meta) => meta,
                Err(error) => {
                    error!(%error, "remote gateway is not reachable or not protocol-compatible");
                    return fail_after_logging(&paths.data_dir, &error);
                }
            };
            info!(
                mode = "remote",
                server_name = %meta.server_name,
                server_version = %meta.server_version,
                protocol_version = meta.protocol_version,
                contract = %meta.contract,
                contract_version = meta.contract_version,
                "remote connection mode selected; embedded local service is not started"
            );
            // Remote mode owns the P0-3 device bridge. It is disabled unless the user explicitly
            // opts in to workspace sharing (CHIRON_DEVICE_FS=1) or to local CUA
            // (CHIRON_CUA=1, with a verified bundled driver and a local consent prompt).
            // Construction/spawn never blocks the UI or login; all failures stay visible in the
            // background status/logs and do not prevent signing in.
            let cua: Arc<dyn device::CuaExecutor> = Arc::new(device::RealCuaExecutor::new(
                device::DeviceBridgeConfig::executable_install_root(&paths.data_dir),
            ));
            device::log_cua_availability(&cua);
            device_source = device_status::DesktopDeviceStatusSource::remote(cua.as_ref());
            if !device::device_bridge_opted_in(&cua) {
                info!(
                    env = device::DEVICE_FS_OPT_IN_ENV,
                    cua_env = device::CUA_OPT_IN_ENV,
                    "device bridge not started: set CHIRON_DEVICE_FS=1 and/or CHIRON_CUA=1 and restart"
                );
            } else {
                match device::DeviceBridgeConfig::for_remote(
                    &loaded.settings,
                    &loaded.paths.config_path,
                    &paths.data_dir,
                    Arc::clone(&cua),
                ) {
                    Some(bridge_config) => match device::DeviceBridgeHandle::spawn(bridge_config) {
                        Ok(handle) => {
                            device_source.attach_bridge(&handle);
                            info!(
                                root_id = device::WORKSPACE_ROOT_ID,
                                cua = cua.available(),
                                "device bridge background service started"
                            );
                            device_bridge = Some(handle);
                        }
                        Err(error) => {
                            device_source.record_start_failure(device_status::BRIDGE_SPAWN_FAILED);
                            warn!(
                                %error,
                                "failed to spawn the device bridge; remote sessions continue without device capabilities"
                            );
                        }
                    },
                    None => {
                        device_source.record_start_failure(device_status::BRIDGE_NOT_CONFIGURED);
                        warn!("device bridge not started: remote mode has no connection.api_url")
                    }
                }
            }
            client
        }
    };

    let ui_runtime = match UiRuntime::new() {
        Ok(ui_runtime) => ui_runtime,
        Err(error) => {
            error!(%error, "failed to create UI network runtime");
            if let Some(runtime) = local_runtime.as_mut()
                && !runtime.shutdown()
            {
                warn!(
                    timeout_secs = loaded.settings.startup.shutdown_timeout_secs,
                    "local service exceeded the shutdown timeout during UI runtime failure handling"
                );
            }
            if let Some(mut bridge) = device_bridge.take() {
                let shutdown_timeout =
                    Duration::from_secs(loaded.settings.startup.shutdown_timeout_secs);
                if !bridge.shutdown(shutdown_timeout) {
                    error!(
                        timeout_secs = loaded.settings.startup.shutdown_timeout_secs,
                        "device bridge exceeded the shutdown timeout during UI runtime failure handling"
                    );
                }
            }
            return fail_after_logging(
                &paths.data_dir,
                &format!("failed to create the UI network runtime: {error}"),
            );
        }
    };

    info!(
        config = %loaded.paths.config_path.display(),
        data_dir = %paths.data_dir.display(),
        mode = ?loaded.settings.connection.mode,
        request_timeout_secs = loaded.settings.request_timeout_secs,
        "chiron-desktop starting"
    );

    // 托盘运行在独立的 OS 线程上：窗口过程只入队事件，TrayService 在创建线程上持有。
    // 托盘不可用不阻止启动；通知轮询仍会记录真实投递结果，只是没有托盘角标。
    let main_window_hwnd = Arc::new(AtomicIsize::new(0));
    let (mut tray_handle, tray_signal) =
        match tray_host::TrayHandle::spawn(Arc::clone(&main_window_hwnd)) {
            Ok(handle) => {
                info!(hwnd = handle.hwnd(), "desktop tray icon registered");
                let signal = handle.signal();
                (Some(handle), Some(signal))
            }
            Err(error) => {
                warn!(%error, "desktop tray is unavailable; continuing without a tray icon");
                (None, None)
            }
        };
    // 后台线程每 20s 轮询当前登录用户的通知；未登录时只做本地检查，不访问网关。新通知
    // 通过 NativeNotifier 真实投递，未读数变化通过 TraySignal 投递给托盘线程。
    let mut notification_service =
        notification_service::NotificationService::start(Arc::clone(&client), tray_signal);

    let allow_local_owner = matches!(
        loaded.settings.connection.mode,
        config::ConnectionMode::Local
    );
    let connection_source: Arc<dyn ConnectionSettingsSource> =
        Arc::new(DesktopConnectionSettingsSource {
            paths: loaded.paths.clone(),
        });
    // 记录本进程真正使用的连接，供 Settings 在保存/重建页面后判断设置是否需要重启才生效。
    if !chiron_ui::pages::settings::install_running_connection(connection_from_config(
        &loaded.settings.connection,
    )) {
        warn!("the running connection was already recorded; keeping the first value");
    }
    // 设备桥/CUA 状态以只读快照注入 Settings：source 在窗口创建前安装一次；它读取桥的
    // 状态 watch 通道当前值或真实的未启用/启动失败原因，不访问网络、不阻塞 UI，也不含
    // token/票据/私钥。桥句柄仍由本函数持有，退出时在这里负责 shutdown。
    if let Err(error) =
        chiron_ui::pages::settings::install_device_status_source(Arc::new(device_source))
    {
        warn!(%error, "failed to install the device status source for Settings");
    }
    // 更新服务只在这里注入真实宿主；初始化失败不会阻止应用启动，Settings 会如实显示
    // “未接入更新服务”。启动检查在下面的 runtime 上下文中异步排队，不阻塞窗口创建。
    let update_host = update_host::install_desktop_update_source();
    // 全局快捷键：注册失败只告警，应用继续启动。事件由主窗口构造时启动的 GPUI 前台
    // 轮询任务消费（见 hotkey_host::spawn_event_poller）。
    let hotkeys = hotkey_host::HotkeyHost::start(&loaded.settings.hotkeys);
    ui_runtime.run(|| {
        if let Some(host) = update_host.as_ref()
            && host.spawn_startup_check()
        {
            info!("startup update check scheduled in the background");
        }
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
                        window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
                            None,
                            size(px(DEFAULT_WINDOW_WIDTH), px(DEFAULT_WINDOW_HEIGHT)),
                            cx,
                        ))),
                        window_min_size: Some(size(px(MIN_WINDOW_WIDTH), px(MIN_WINDOW_HEIGHT))),
                        ..WindowOptions::default()
                    },
                    cx,
                    move |window, cx| {
                        let main_window_handle = window.window_handle();
                        // 记录 GPUI 主窗口的真实 HWND，供托盘线程恢复/关闭窗口（无需它猜窗口）。
                        #[cfg(windows)]
                        {
                            use raw_window_handle::{HasWindowHandle, RawWindowHandle};
                            match HasWindowHandle::window_handle(&*window) {
                                Ok(handle) => match handle.as_raw() {
                                    RawWindowHandle::Win32(win32) => {
                                        let hwnd = win32.hwnd.get();
                                        main_window_hwnd.store(
                                            hwnd,
                                            std::sync::atomic::Ordering::SeqCst,
                                        );
                                        info!(hwnd, "GPUI main window handle captured for the tray");
                                    }
                                    other => warn!(
                                        ?other,
                                        "unexpected raw window handle for the GPUI main window"
                                    ),
                                },
                                Err(error) => warn!(
                                    %error,
                                    "failed to read the GPUI main window handle; the tray will fall back to window enumeration"
                                ),
                            }
                        }
                        #[cfg(not(windows))]
                        let _ = &main_window_hwnd;
                        let mut shell =
                            AppShell::with_client(ThemeName::ChironDark, Lang::ZhCn, Arc::clone(&client));
                        shell.set_local_owner_login_enabled(allow_local_owner);
                        shell.set_connection_settings_source(connection_source);
                        let shell = cx.new(|_| shell);
                        // 热键事件在主线程轮询；Quick Ask 与主窗口共享同一个客户端/认证会话。
                        hotkey_host::spawn_event_poller(
                            cx,
                            hotkeys,
                            client,
                            Arc::clone(&main_window_hwnd),
                            main_window_handle,
                            shell.clone(),
                        );
                        shell
                    },
                )
                .detach_and_log_err(cx);
            });
    });
    // 窗口循环结束（用户关闭窗口或托盘“退出”发送 WM_CLOSE）后，先停止通知轮询与托盘
    // 线程（后者注销图标并在其创建线程上析构 TrayService），再关闭网络 runtime。
    info!("desktop window loop ended; stopping notification polling and tray");
    notification_service.stop();
    if let Some(mut tray) = tray_handle.take() {
        tray.shutdown();
        info!("desktop tray stopped after the window loop ended");
    }
    // 先关闭 UI 网络 runtime，再停止内嵌网关，避免关闭期间还有新的客户端请求。
    drop(ui_runtime);

    if let Some(mut bridge) = device_bridge.take() {
        let shutdown_timeout = Duration::from_secs(loaded.settings.startup.shutdown_timeout_secs);
        if bridge.shutdown(shutdown_timeout) {
            info!("device bridge stopped on exit");
        } else {
            error!(
                timeout_secs = loaded.settings.startup.shutdown_timeout_secs,
                "device bridge exceeded the shutdown timeout"
            );
        }
    }

    if let Some(runtime) = local_runtime.as_mut() {
        let shutdown_complete = runtime.shutdown();
        if !shutdown_complete {
            error!(
                timeout_secs = loaded.settings.startup.shutdown_timeout_secs,
                log = ?log_file,
                "local service exceeded the configured shutdown timeout; exiting with failure"
            );
            return fail_after_logging(
                &paths.data_dir,
                "local service exceeded the configured shutdown timeout",
            );
        }
    }
    info!("chiron-desktop exited");
    ExitCode::SUCCESS
}

/// `chiron-desktop --version` is a headless command: it must not acquire the
/// single-instance lock, start the gateway, or open a window.
fn version_text() -> String {
    format!("Chiron {}", env!("CARGO_PKG_VERSION"))
}

fn handle_version_flag() -> Option<ExitCode> {
    let mut args = env::args_os().skip(1);
    let first = args.next()?;
    if args.next().is_some() {
        return None;
    }
    if first == "--version" || first == "-V" {
        println!("{}", version_text());
        return Some(ExitCode::SUCCESS);
    }
    None
}

fn log_startup_context(
    loaded: &LoadedDesktopConfig,
    log_file: Option<&Path>,
    acquisition: &single_instance::LockAcquisition,
) {
    info!(
        config = %loaded.paths.config_path.display(),
        data_dir = %loaded.paths.data_dir.display(),
        log = ?log_file,
        "desktop startup context resolved"
    );
    for warning in &loaded.warnings {
        warn!(%warning, "configuration warning");
    }
    if let Some(version) = loaded.migrated_from_schema {
        info!(
            from = version,
            to = loaded.settings.version,
            "legacy desktop configuration was migrated in memory"
        );
    }
    if let Some(path) = &loaded.recovered_from_corrupt {
        warn!(
            backup = %path.display(),
            "corrupt desktop configuration was moved aside and defaults were loaded"
        );
    }
    if let Some(recovered) = acquisition.recovered_stale() {
        match &recovered.info {
            Some(info) => info!(
                path = %recovered.path.display(),
                previous_pid = info.pid,
                lock_created_unix_secs = info.created_unix_secs,
                reason = recovered.reason.as_str(),
                "removed stale single-instance lock"
            ),
            None => info!(
                path = %recovered.path.display(),
                reason = recovered.reason.as_str(),
                "removed unreadable stale single-instance lock"
            ),
        }
    }
}

fn connect_embedded_gateway(
    runtime: &ServiceRuntime,
    request_timeout: Duration,
    startup: &StartupSettings,
) -> Result<Arc<dyn ChironClient>, String> {
    let info = wait_ready_with_retry(
        startup,
        |timeout| runtime.status().wait_ready(timeout),
        |attempt, error| {
            warn!(
                %error,
                attempt,
                total_attempts = startup.retry_attempts,
                "embedded gateway is not ready yet; retrying after the configured delay"
            );
        },
    )
    .map_err(|error| format!("embedded gateway did not become ready: {error}"))?;

    runtime::probe_health(info.gateway_addr)
        .map_err(|error| format!("embedded gateway health check failed: {error}"))?;

    let client = build_gateway_client(info, request_timeout)
        .map_err(|error| format!("failed to create the embedded gateway client: {error}"))?;
    info!(
        gateway_addr = %info.gateway_addr,
        schema_version = info.schema_version,
        request_timeout_secs = request_timeout.as_secs(),
        "embedded gateway client ready"
    );
    Ok(Arc::new(client))
}

fn connect_remote_gateway(
    settings: &DesktopSettings,
    data_dir: &Path,
) -> Result<Arc<dyn ChironClient>, ClientError> {
    let Some(api_url) = settings.connection.api_url.as_deref() else {
        return Err(ClientError::Config(
            "connection.api_url is required for remote mode".to_owned(),
        ));
    };
    let config = if settings.connection.allow_insecure {
        ClientConfig::new_allow_insecure(api_url)?
    } else {
        ClientConfig::new(api_url)?
    };
    let config = config.with_request_timeout(Duration::from_secs(settings.request_timeout_secs))?;
    let persistence = Arc::new(token_store::DpapiTokenPersistence::new(data_dir, api_url));
    let client = HttpChironClient::new_with_persistence(config, Some(persistence))?;
    Ok(Arc::new(client))
}

/// Verify a remote server's unauthenticated discovery document before the UI starts.
///
/// A reachable server that is not `chiron-server` protocol v1 is rejected just like an
/// unreachable one; startup must not fall through to a login page pairing this client with
/// an incompatible server.
fn probe_remote_gateway(client: &Arc<dyn ChironClient>) -> Result<ServerMeta, String> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| format!("failed to create the remote probe runtime: {error}"))?;
    let meta = runtime
        .block_on(client.server_meta())
        .map_err(|error| format!("failed to read the remote gateway /v1/meta document: {error}"))?;
    if let Some(error) = meta.compatibility_error() {
        return Err(format!("remote gateway is incompatible: {error}"));
    }
    Ok(meta)
}

/// 仅在就绪等待超时时重试；明确的启动失败/停止立即返回，避免掩盖真实错误。
fn wait_ready_with_retry<W, R>(
    startup: &StartupSettings,
    mut wait: W,
    mut on_retry: R,
) -> Result<ServiceInfo, ServiceError>
where
    W: FnMut(Duration) -> Result<ServiceInfo, ServiceError>,
    R: FnMut(u32, &ServiceError),
{
    let timeout = Duration::from_secs(startup.ready_timeout_secs);
    let attempts = startup.retry_attempts.max(1);
    for attempt in 1..=attempts {
        match wait(timeout) {
            Ok(info) => return Ok(info),
            Err(error @ ServiceError::Timeout(_)) if attempt < attempts => {
                on_retry(attempt, &error);
                if startup.retry_delay_millis > 0 {
                    thread::sleep(Duration::from_millis(startup.retry_delay_millis));
                }
            }
            Err(error) => return Err(error),
        }
    }
    Err(ServiceError::Timeout(timeout))
}

fn build_gateway_client(
    info: ServiceInfo,
    request_timeout: Duration,
) -> Result<HttpChironClient, ClientError> {
    let config = ClientConfig::new(&info.base_url())?.with_request_timeout(request_timeout)?;
    HttpChironClient::new(config)
}

fn acquire_instance(data_dir: &Path) -> Result<single_instance::LockAcquisition, PlatformError> {
    single_instance::acquire_in_recovering_stale(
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
        Some(info) => eprintln!(
            "{APP_NAME}: another instance is already running (pid {}, instance {INSTANCE_NAME}); exiting",
            info.pid
        ),
        None => eprintln!(
            "{APP_NAME}: another instance is already running (instance {INSTANCE_NAME}, lock directory {}); exiting",
            lock_dir.display()
        ),
    }
}

fn fail_before_logging(data_dir: Option<&Path>, message: &str) -> ExitCode {
    eprintln!("{APP_NAME}: {message}");
    if let Some(data_dir) = data_dir {
        record_startup_failure(data_dir, message);
    }
    ExitCode::FAILURE
}

fn fail_after_logging(data_dir: &Path, message: &str) -> ExitCode {
    record_startup_failure(data_dir, message);
    ExitCode::FAILURE
}

fn record_startup_failure(data_dir: &Path, message: &str) {
    if let Err(error) = logging::record_startup_failure(data_dir, message) {
        eprintln!("{APP_NAME}: also failed to append the startup failure log: {error}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use config::ConnectionMode;

    #[test]
    #[allow(clippy::assertions_on_constants)]
    fn version_flag_text_uses_the_workspace_version() {
        assert_eq!(
            version_text(),
            format!("Chiron {}", env!("CARGO_PKG_VERSION"))
        );
        assert_eq!(env!("CARGO_PKG_VERSION"), "2.270101.2");
    }

    #[test]
    #[allow(clippy::assertions_on_constants)]
    fn default_window_size_fits_the_centered_bounds_and_common_displays() {
        assert!(DEFAULT_WINDOW_WIDTH <= 1440.0);
        assert!(DEFAULT_WINDOW_HEIGHT <= 900.0);
        assert!(DEFAULT_WINDOW_WIDTH > 0.0 && DEFAULT_WINDOW_HEIGHT > 0.0);
        assert!(MIN_WINDOW_WIDTH > 0.0 && MIN_WINDOW_WIDTH < DEFAULT_WINDOW_WIDTH);
        assert!(MIN_WINDOW_HEIGHT > 0.0 && MIN_WINDOW_HEIGHT < DEFAULT_WINDOW_HEIGHT);
        // 1366×768 是仍常见的 Windows 笔记本逻辑/物理分辨率；最小尺寸必须能完整放下。
        assert!(MIN_WINDOW_WIDTH <= 1366.0);
        assert!(MIN_WINDOW_HEIGHT <= 768.0);
    }

    fn test_startup() -> StartupSettings {
        StartupSettings {
            ready_timeout_secs: 1,
            shutdown_timeout_secs: 1,
            retry_attempts: 3,
            retry_delay_millis: 0,
        }
    }

    fn test_info() -> ServiceInfo {
        ServiceInfo {
            gateway_addr: "127.0.0.1:43123".parse().expect("socket address"),
            schema_version: 7,
        }
    }

    #[test]
    fn gateway_client_targets_the_embedded_loopback_url_and_configured_timeout() {
        let client = build_gateway_client(test_info(), Duration::from_secs(12))
            .expect("build gateway client");
        assert_eq!(client.config().base_url(), "http://127.0.0.1:43123/");
        assert_eq!(client.config().request_timeout(), Duration::from_secs(12));
        assert!(!client.is_authenticated());
    }

    #[test]
    fn readiness_retries_only_timeouts_until_success() {
        let startup = test_startup();
        let mut waits = 0;
        let mut retries = 0;
        let info = wait_ready_with_retry(
            &startup,
            |_| {
                waits += 1;
                if waits < 3 {
                    Err(ServiceError::Timeout(Duration::from_secs(1)))
                } else {
                    Ok(test_info())
                }
            },
            |_, _| retries += 1,
        )
        .expect("third attempt succeeds");
        assert_eq!(info, test_info());
        assert_eq!(waits, 3);
        assert_eq!(retries, 2);
    }

    #[test]
    fn readiness_retry_is_bounded_and_non_timeout_errors_fail_immediately() {
        let startup = test_startup();
        let mut waits = 0;
        let mut retries = 0;
        let error = wait_ready_with_retry(
            &startup,
            |_| {
                waits += 1;
                Err::<ServiceInfo, _>(ServiceError::Timeout(Duration::from_secs(1)))
            },
            |_, _| retries += 1,
        )
        .expect_err("timeouts exhaust the attempts");
        assert!(matches!(error, ServiceError::Timeout(_)));
        assert_eq!(waits, startup.retry_attempts);
        assert_eq!(retries, startup.retry_attempts - 1);

        waits = 0;
        retries = 0;
        let error = wait_ready_with_retry(
            &startup,
            |_| {
                waits += 1;
                Err::<ServiceInfo, _>(ServiceError::Startup("locked store".to_owned()))
            },
            |_, _| retries += 1,
        )
        .expect_err("hard failures are not retried");
        assert!(matches!(error, ServiceError::Startup(_)));
        assert_eq!(waits, 1);
        assert_eq!(retries, 0);
    }

    #[test]
    fn failed_local_service_is_a_visible_startup_error_not_a_static_shell() {
        let dir = tempfile::tempdir().expect("tempdir");
        let blocked = dir.path().join("not-a-directory");
        fs::write(&blocked, b"file blocks directory creation").expect("write blocker");
        let mut runtime = ServiceRuntime::start_default(&blocked).expect("worker starts");
        let startup = test_startup();
        let error = match connect_embedded_gateway(&runtime, Duration::from_secs(1), &startup) {
            Ok(_) => panic!("unusable data dir must fail startup"),
            Err(error) => error,
        };
        assert!(error.contains("embedded gateway did not become ready"));
        assert!(runtime.shutdown());
    }

    #[test]
    fn healthy_embedded_gateway_produces_a_real_client() {
        let dir = tempfile::tempdir().expect("tempdir");
        let data_dir = dir.path().join("data");
        let settings = DesktopSettings::default();
        let mut runtime = ServiceRuntime::start(
            &data_dir,
            &settings,
            agent::AgentMode::Disabled("test: no provider".to_owned()),
        )
        .expect("start service");
        // Under a full-workspace test run the machine is heavily loaded; readiness can take
        // several seconds even though the embedded gateway is healthy.
        let startup = StartupSettings {
            ready_timeout_secs: 15,
            ..test_startup()
        };
        let client = connect_embedded_gateway(&runtime, Duration::from_secs(5), &startup)
            .expect("connect client");
        assert!(!client.is_authenticated());
        assert!(runtime.shutdown());
        fs::remove_dir_all(&data_dir).expect("cleanup data");
    }

    #[test]
    #[allow(clippy::field_reassign_with_default)]
    fn connection_mode_is_explicit_and_remote_is_structurally_supported() {
        let mut settings = DesktopSettings::default();
        assert_eq!(settings.connection.mode, ConnectionMode::Local);
        settings.connection.mode = ConnectionMode::Remote;
        settings.connection.api_url = Some("https://gateway.example.test".to_owned());
        settings
            .validate()
            .expect("remote slot is structurally valid");
        settings
            .ensure_runtime_supported()
            .expect("remote mode is supported by the desktop runtime");
    }

    #[test]
    fn instance_lock_is_scoped_to_derived_data_dir_and_released() {
        let dir = tempfile::tempdir().expect("tempdir");
        let config_path = dir.path().join(config::DEFAULT_CONFIG_FILE_NAME);
        fs::write(&config_path, b"{}").expect("write temp config");
        let paths = ConfigPaths::from_config_path(config_path).expect("derive data dir");
        let data_dir = paths.data_dir;
        assert_eq!(data_dir, dir.path());

        let guard = acquire_instance(&data_dir)
            .expect("acquire instance lock")
            .into_guard()
            .expect("first instance should own the lock");
        assert!(guard.path().starts_with(dir.path()));
        let second = acquire_instance(&data_dir).expect("second acquire");
        assert!(second.guard().is_none());
        assert!(second.recovered_stale().is_none());
        assert_eq!(
            second.retained().map(|lock| lock.reason),
            Some(single_instance::RetainedLockReason::LiveOwner)
        );

        let lock_path = guard.path().to_path_buf();
        drop(guard);
        assert!(!lock_path.exists());
        assert!(
            acquire_instance(&data_dir)
                .expect("reacquire")
                .guard()
                .is_some()
        );
    }

    #[test]
    #[cfg(any(windows, target_os = "linux"))]
    fn instance_lock_recovers_stale_dead_pid_but_keeps_live_owner() {
        let dir = tempfile::tempdir().expect("tempdir");
        let config_path = dir.path().join(config::DEFAULT_CONFIG_FILE_NAME);
        fs::write(&config_path, b"{}").expect("write temp config");
        let paths = ConfigPaths::from_config_path(config_path).expect("derive data dir");
        let data_dir = paths.data_dir;
        let lock_dir = data_dir.join(single_instance::LOCK_DIR_NAME);
        fs::create_dir_all(&lock_dir).expect("create lock dir");

        let stale = single_instance::LockInfo {
            // On Windows OpenProcess reports ERROR_INVALID_PARAMETER; on Linux /proc has no
            // such PID. Neither platform can allocate this PID to a live process.
            pid: u32::MAX,
            created_unix_secs: 1,
            name: INSTANCE_NAME.to_owned(),
        };
        let lock_path =
            single_instance::lock_file_path(&lock_dir, INSTANCE_NAME).expect("resolve lock path");
        fs::write(
            &lock_path,
            serde_json::to_vec(&stale).expect("serialize stale lock"),
        )
        .expect("write stale lock");

        let acquisition = acquire_instance(&data_dir).expect("recover stale lock");
        let recovered = acquisition
            .recovered_stale()
            .expect("dead PID lock must be reported as recovered");
        assert_eq!(
            recovered.reason,
            single_instance::StaleLockReason::OwnerDead
        );
        assert_eq!(recovered.info.as_ref().map(|info| info.pid), Some(u32::MAX));
        let guard = acquisition
            .into_guard()
            .expect("stale lock must be replaced");
        assert_eq!(guard.info().pid, std::process::id());
        assert!(
            acquire_instance(&data_dir)
                .expect("second acquire")
                .guard()
                .is_none()
        );
        drop(guard);
        assert!(!lock_path.exists());
    }

    fn desktop_paths(dir: &tempfile::TempDir) -> ConfigPaths {
        ConfigPaths::from_config_path(dir.path().join(config::DEFAULT_CONFIG_FILE_NAME))
            .expect("absolute temp config path")
    }

    #[test]
    #[allow(clippy::field_reassign_with_default)]
    fn desktop_connection_source_reads_and_persists_real_config_v2() {
        let dir = tempfile::tempdir().expect("tempdir");
        let paths = desktop_paths(&dir);
        let mut settings = DesktopSettings::default();
        settings.startup.retry_attempts = 7;
        settings.logging.level = config::LogLevel::Debug;
        settings
            .save_to(&paths.config_path)
            .expect("seed v2 config");

        let source = DesktopConnectionSettingsSource {
            paths: paths.clone(),
        };
        let initial = source.load().expect("load local defaults");
        assert_eq!(initial.mode, UiConnectionMode::Local);
        assert_eq!(initial.api_url, None);
        assert!(!initial.allow_insecure);

        let requested = UiConnectionSettings {
            mode: UiConnectionMode::Remote,
            api_url: Some("https://gateway.example.test".to_owned()),
            allow_insecure: false,
        };
        let saved = source.save(&requested).expect("save remote connection");
        assert_eq!(saved, requested);

        let raw: serde_json::Value = serde_json::from_str(
            &fs::read_to_string(&paths.config_path).expect("read saved config"),
        )
        .expect("saved config JSON");
        assert_eq!(raw["version"], 2);
        assert_eq!(raw["connection"]["mode"], "remote");
        assert_eq!(raw["connection"]["api_url"], "https://gateway.example.test");
        assert_eq!(raw["connection"]["allow_insecure"], false);
        assert_eq!(raw["startup"]["retry_attempts"], 7);
        assert_eq!(raw["logging"]["level"], "debug");

        let reloaded = source.load().expect("reload remote connection");
        assert_eq!(reloaded, requested);
    }

    #[test]
    fn desktop_connection_source_rejects_invalid_connection_without_touching_the_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let paths = desktop_paths(&dir);
        DesktopSettings::default()
            .save_to(&paths.config_path)
            .expect("seed v2 config");
        let before = fs::read(&paths.config_path).expect("read seed config");
        let source = DesktopConnectionSettingsSource {
            paths: paths.clone(),
        };

        let plaintext = UiConnectionSettings {
            mode: UiConnectionMode::Remote,
            api_url: Some("http://gateway.example.test".to_owned()),
            allow_insecure: false,
        };
        let error = source.save(&plaintext).expect_err("plaintext needs opt-in");
        assert!(error.contains("connection.api_url"), "{error}");
        assert_eq!(
            fs::read(&paths.config_path).expect("config still readable"),
            before,
            "a rejected save must not touch config.json"
        );

        let local_with_url = UiConnectionSettings {
            mode: UiConnectionMode::Local,
            api_url: Some("https://gateway.example.test".to_owned()),
            allow_insecure: false,
        };
        assert!(source.save(&local_with_url).is_err());
        let missing_url = UiConnectionSettings {
            mode: UiConnectionMode::Remote,
            api_url: None,
            allow_insecure: false,
        };
        assert!(source.save(&missing_url).is_err());
        assert_eq!(
            fs::read(&paths.config_path).expect("config still readable"),
            before
        );
    }

    fn meta_server(body: String) -> (String, tokio::runtime::Runtime) {
        let app = axum::Router::new().route(
            "/v1/meta",
            axum::routing::get(move || async move {
                (
                    [(axum::http::header::CONTENT_TYPE, "application/json")],
                    body,
                )
            }),
        );
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .expect("meta test runtime");
        let listener = runtime
            .block_on(async { tokio::net::TcpListener::bind("127.0.0.1:0").await })
            .expect("bind meta test listener");
        let base = format!("http://{}", listener.local_addr().expect("listener addr"));
        runtime.spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (base, runtime)
    }

    fn client_for(base: &str, timeout: Duration) -> Arc<dyn ChironClient> {
        let config = ClientConfig::new(base)
            .expect("loopback client config")
            .with_request_timeout(timeout)
            .expect("request timeout");
        Arc::new(HttpChironClient::new(config).expect("HTTP client"))
    }

    #[test]
    fn remote_meta_probe_accepts_only_the_expected_server_protocol() {
        let good = r#"{"success":true,"data":{"server_name":"chiron-server","server_version":"2.270101.1","protocol_version":1,"contract":"chiron","contract_version":7,"features":{"auth_password":true,"cua_remote":false},"auth":{"required":true,"login_methods":["password"],"local_owner_bootstrap":false},"bootstrap":{"local_owner_bootstrap":false,"administrator_initialization":"operator_cli"}}}"#;
        let (base, runtime) = meta_server(good.to_owned());
        let meta = probe_remote_gateway(&client_for(&base, Duration::from_secs(2)))
            .expect("reference protocol is accepted");
        assert_eq!(meta.server_version, "2.270101.1");
        assert!(meta.features.auth_password);
        assert!(!meta.features.cua_remote);
        drop(runtime);

        let wrong_protocol = good.replace("\"protocol_version\":1", "\"protocol_version\":2");
        let (base, runtime) = meta_server(wrong_protocol);
        let error = probe_remote_gateway(&client_for(&base, Duration::from_secs(2)))
            .expect_err("protocol mismatch must fail startup");
        assert!(error.contains("incompatible"), "{error}");
        drop(runtime);

        let wrong_server = good.replace("chiron-server", "some-other-server");
        let (base, runtime) = meta_server(wrong_server);
        let error = probe_remote_gateway(&client_for(&base, Duration::from_secs(2)))
            .expect_err("unknown server name must fail startup");
        assert!(error.contains("incompatible"), "{error}");
        drop(runtime);
    }

    #[test]
    fn remote_meta_probe_reports_an_unreachable_server_as_a_startup_error() {
        // Accepts the TCP connection but never answers, so the probe must time out and report
        // a real error instead of letting the UI hang on a login page.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind silent listener");
        let base = format!("http://{}", listener.local_addr().expect("listener addr"));
        let error = probe_remote_gateway(&client_for(&base, Duration::from_secs(1)))
            .expect_err("silent server must fail the probe");
        assert!(error.contains("/v1/meta"), "{error}");
        drop(listener);
    }
}
