//! 桌面组合根的后台服务：本地 SQLite 与仅回环可访问的内嵌网关。

use std::io::{Read, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::{
    Arc, Condvar, Mutex, MutexGuard,
    mpsc::{self, Receiver, RecvTimeoutError},
};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use chiron_engine::{ProviderError, workspace};
use chiron_store::SqliteStore;
use tokio::sync::watch;
use tracing::{error, info, warn};

use crate::agent::{AgentMode, OpenAiProviderConfig};
use crate::config::DesktopSettings;

/// 本地 SQLite 数据库文件名。
pub const STORE_FILE_NAME: &str = "chiron.db";

const SERVICE_THREAD_NAME: &str = "chiron-service";
const SERVICE_WORKER_THREADS: usize = 2;
const HEALTH_PROBE_TIMEOUT: Duration = Duration::from_secs(5);
const SHUTDOWN_GRACE: Duration = Duration::from_secs(3);
const LOOPBACK_BIND_ADDR: SocketAddr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0);

/// 后台服务错误。
#[derive(Debug, thiserror::Error)]
pub enum ServiceError {
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("local store error: {0}")]
    Store(#[from] chiron_store::StoreError),
    #[error("service startup failed: {0}")]
    Startup(String),
    #[error("service did not become ready within {0:?}")]
    Timeout(Duration),
    #[error("local service is stopped")]
    Stopped,
    #[error("health probe failed: {0}")]
    Health(String),
}

/// 服务就绪后对外暴露的信息。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ServiceInfo {
    /// 内嵌网关实际绑定的回环地址。
    pub gateway_addr: SocketAddr,
    /// 本地 SQLite 迁移后的 schema 版本。
    pub schema_version: u32,
}

impl ServiceInfo {
    /// 可直接交给 `chiron-client` 的回环 HTTP 基地址（`http://127.0.0.1:<port>`）。
    pub fn base_url(&self) -> String {
        format!("http://{}", self.gateway_addr)
    }
}

#[derive(Debug)]
enum Phase {
    Starting,
    Ready(ServiceInfo),
    Failed(String),
    Stopped,
}

/// 可由任意线程等待的服务状态。
#[derive(Debug)]
struct ServiceState {
    phase: Mutex<Phase>,
    changed: Condvar,
}

impl ServiceState {
    fn new() -> Self {
        Self {
            phase: Mutex::new(Phase::Starting),
            changed: Condvar::new(),
        }
    }

    fn lock_phase(&self) -> MutexGuard<'_, Phase> {
        self.phase
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn set_ready(&self, info: ServiceInfo) {
        *self.lock_phase() = Phase::Ready(info);
        self.changed.notify_all();
    }

    fn set_failed(&self, message: String) {
        let mut phase = self.lock_phase();
        if !matches!(*phase, Phase::Stopped) {
            *phase = Phase::Failed(message);
        }
        drop(phase);
        self.changed.notify_all();
    }

    fn set_stopped(&self) {
        *self.lock_phase() = Phase::Stopped;
        self.changed.notify_all();
    }

    fn wait_ready(&self, timeout: Duration) -> Result<ServiceInfo, ServiceError> {
        let deadline = Instant::now() + timeout;
        let mut phase = self.lock_phase();
        loop {
            match &*phase {
                Phase::Ready(info) => return Ok(*info),
                Phase::Failed(message) => return Err(ServiceError::Startup(message.clone())),
                Phase::Stopped => return Err(ServiceError::Stopped),
                Phase::Starting => {}
            }
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                return Err(ServiceError::Timeout(timeout));
            };
            let (next, wait) = self
                .changed
                .wait_timeout(phase, remaining)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            phase = next;
            if wait.timed_out() && matches!(*phase, Phase::Starting) {
                return Err(ServiceError::Timeout(timeout));
            }
        }
    }
}

/// 服务状态句柄；可在不持有 [`ServiceRuntime`] 的线程上等待服务就绪。
#[derive(Clone, Debug)]
pub struct ServiceStatus {
    state: Arc<ServiceState>,
}

impl ServiceStatus {
    /// 等待服务完成 SQLite 打开与网关绑定；不会启动任何 GUI。
    pub fn wait_ready(&self, timeout: Duration) -> Result<ServiceInfo, ServiceError> {
        self.state.wait_ready(timeout)
    }
}

/// 桌面传入本地服务的类型化运行选项。
#[derive(Debug, Clone)]
pub struct ServiceOptions {
    pub workspace_root: Option<PathBuf>,
    pub market_index: Option<PathBuf>,
    pub media_root: Option<PathBuf>,
    pub shutdown_timeout: Duration,
}

impl ServiceOptions {
    pub fn from_settings(settings: &DesktopSettings) -> Self {
        Self {
            workspace_root: settings.workspace_root.clone(),
            market_index: settings.deployment.market_index_path.clone(),
            media_root: settings.deployment.media_root_path.clone(),
            shutdown_timeout: Duration::from_secs(settings.startup.shutdown_timeout_secs),
        }
    }

    #[cfg(test)]
    fn for_tests() -> Self {
        Self {
            workspace_root: None,
            market_index: None,
            media_root: None,
            shutdown_timeout: Duration::from_secs(5),
        }
    }
}

/// 桌面本地服务句柄；drop 时会请求优雅关闭并等待服务线程退出。
#[must_use = "dropping the runtime shuts down the local service"]
pub struct ServiceRuntime {
    shutdown: Option<watch::Sender<bool>>,
    thread: Option<JoinHandle<()>>,
    done: Receiver<()>,
    status: ServiceStatus,
    shutdown_timeout: Duration,
}

impl ServiceRuntime {
    #[cfg(test)]
    pub(crate) fn start_default(data_dir: impl AsRef<Path>) -> Result<Self, ServiceError> {
        Self::start_with_options(
            data_dir,
            AgentMode::Disabled("test: default service provider".to_owned()),
            ServiceOptions::for_tests(),
        )
    }

    #[cfg(test)]
    fn start_with_agent(
        data_dir: impl AsRef<Path>,
        agent_mode: AgentMode,
    ) -> Result<Self, ServiceError> {
        Self::start_with_options(data_dir, agent_mode, ServiceOptions::for_tests())
    }

    /// 仅测试使用：显式指定工作区根，避免依赖进程环境或写入真实 appdata 下的工作区。
    #[cfg(test)]
    pub(crate) fn start_with_agent_and_workspace(
        data_dir: impl AsRef<Path>,
        agent_mode: AgentMode,
        workspace_override: Option<PathBuf>,
    ) -> Result<Self, ServiceError> {
        Self::start_with_options(
            data_dir,
            agent_mode,
            ServiceOptions {
                workspace_root: workspace_override,
                ..ServiceOptions::for_tests()
            },
        )
    }

    /// 以类型化设置启动本地服务；Agent 由调用方基于同一份设置解析后传入。
    pub fn start(
        data_dir: impl AsRef<Path>,
        settings: &DesktopSettings,
        agent_mode: AgentMode,
    ) -> Result<Self, ServiceError> {
        Self::start_with_options(
            data_dir,
            agent_mode,
            ServiceOptions::from_settings(settings),
        )
    }

    fn start_with_options(
        data_dir: impl AsRef<Path>,
        agent_mode: AgentMode,
        options: ServiceOptions,
    ) -> Result<Self, ServiceError> {
        let data_dir = data_dir.as_ref().to_path_buf();
        let status = ServiceStatus {
            state: Arc::new(ServiceState::new()),
        };
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let (done_tx, done_rx) = mpsc::channel();
        let ServiceOptions {
            workspace_root,
            market_index,
            media_root,
            shutdown_timeout,
        } = options;

        let worker_status = status.clone();
        let worker_dir = data_dir.clone();
        let thread = thread::Builder::new()
            .name(SERVICE_THREAD_NAME.to_owned())
            .spawn(move || {
                if let Err(error) = run_service(
                    &worker_dir,
                    agent_mode,
                    workspace_root,
                    market_index,
                    media_root,
                    shutdown_rx,
                    &worker_status,
                ) {
                    error!(
                        data_dir = %worker_dir.display(),
                        %error,
                        "local service stopped with error"
                    );
                    worker_status.state.set_failed(error.to_string());
                }
                let _ = done_tx.send(());
            })?;

        Ok(Self {
            shutdown: Some(shutdown_tx),
            thread: Some(thread),
            done: done_rx,
            status,
            shutdown_timeout,
        })
    }

    /// 克隆一份状态句柄，供异步日志线程等待就绪结果。
    pub fn status(&self) -> ServiceStatus {
        self.status.clone()
    }

    /// 请求优雅关闭，并有界等待后台线程退出；重复调用是空操作。
    /// 返回 `true` 仅表示线程在 `shutdown_timeout` 内正常结束；超时后 detach，
    /// 不再阻塞退出流程。
    pub fn shutdown(&mut self) -> bool {
        if let Some(shutdown) = self.shutdown.take() {
            let _ = shutdown.send(true);
        }
        let Some(thread) = self.thread.take() else {
            self.status.state.set_stopped();
            return true;
        };
        let completed = match self.done.recv_timeout(self.shutdown_timeout) {
            Ok(()) | Err(RecvTimeoutError::Disconnected) => true,
            Err(RecvTimeoutError::Timeout) => false,
        };
        let mut clean = completed;
        if completed {
            if thread.join().is_err() {
                warn!("local service thread panicked during shutdown");
                clean = false;
            }
        } else {
            // 不在此处调用 join：线程可能被阻塞的数据库迁移/外部调用卡住，主线程必须能退出。
            drop(thread);
        }
        self.status.state.set_stopped();
        if completed && clean {
            info!("local service runtime shut down");
        } else if !completed {
            warn!(
                timeout = ?self.shutdown_timeout,
                "local service did not stop within the configured timeout; detaching its thread"
            );
        }
        clean
    }
}

impl Drop for ServiceRuntime {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn run_service(
    data_dir: &Path,
    agent_mode: AgentMode,
    workspace_override: Option<PathBuf>,
    market_index: Option<PathBuf>,
    media_root: Option<PathBuf>,
    mut shutdown: watch::Receiver<bool>,
    status: &ServiceStatus,
) -> Result<(), ServiceError> {
    let database_path = data_dir.join(STORE_FILE_NAME);
    let agent_workspace = prepare_agent_workspace(data_dir, workspace_override);
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(SERVICE_WORKER_THREADS)
        .thread_name("chiron-gateway")
        .enable_all()
        .build()?;

    runtime.block_on(async move {
        let store = Arc::new(SqliteStore::open(&database_path)?);
        let schema_version = store.migrate()?;
        info!(
            database = %database_path.display(),
            schema_version,
            "local sqlite store ready"
        );

        let listener = tokio::net::TcpListener::bind(LOOPBACK_BIND_ADDR).await?;
        let gateway_addr = listener.local_addr()?;
        if !gateway_addr.ip().is_loopback() {
            return Err(ServiceError::Startup(format!(
                "refusing to serve on non-loopback address {gateway_addr}"
            )));
        }

        // gateway::serve waits for Ctrl-C and hides the ephemeral port; the desktop owns shutdown.
        let mut gateway_config = chiron_gateway::Config {
            bind_addr: gateway_addr,
            ..chiron_gateway::Config::default()
        };
        // 部署路径由 DesktopSettings 显式给出；不再在运行时读取网关的环境异步钩子。
        gateway_config.market_index = market_index;
        gateway_config.media_root = media_root;
        // 认证 / 会话存储与运行时迁移共用同一个 SqliteStore；网关只持有它的 Arc 克隆。
        let state = chiron_gateway::AppState::with_sqlite_store(gateway_config, Arc::clone(&store));
        // 配置的工作区（未配置时为 <data_dir>/workspace）同时作为鉴权的只读工作区
        // API 根目录注入网关；工作区不可用时保持 None，接口返回 503。
        let state = match &agent_workspace {
            Some(workspace) => state.with_workspace(Arc::clone(workspace)),
            None => state,
        };
        let router = chiron_gateway::router(apply_agent_mode(state, agent_mode, agent_workspace));
        status.state.set_ready(ServiceInfo {
            gateway_addr,
            schema_version,
        });
        info!(%gateway_addr, "embedded gateway listening on loopback");

        let mut timeout_watch = shutdown.clone();
        let server = axum::serve(
            listener,
            router.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .with_graceful_shutdown(async move {
            let _ = shutdown.wait_for(|requested| *requested).await;
        });
        let hard_stop = async move {
            let _ = timeout_watch.wait_for(|requested| *requested).await;
            tokio::time::sleep(SHUTDOWN_GRACE).await;
        };
        let result = tokio::select! {
            result = server => result,
            _ = hard_stop => {
                warn!(
                    %gateway_addr,
                    grace = ?SHUTDOWN_GRACE,
                    "gateway graceful shutdown timed out; dropping active connections"
                );
                Ok(())
            }
        };

        // server 结束或被丢弃后，路由及其存储 Arc 都已释放；这里释放最后一个引用并关闭数据库。
        drop(store);
        info!(%gateway_addr, "embedded gateway stopped");
        result.map_err(ServiceError::Io)
    })
}

/// 解析并创建工作区；失败时只记录原因并返回 `None`，服务继续启动。
///
/// 成功日志只包含规范化后的工作区路径，不记录文件内容或密钥。`workspace_override`
/// 由类型化设置或测试显式给出；未设置时使用 `<data_dir>/workspace`，不会读取进程环境。
/// 成功解析的工作区既注入 Agent 工具，也通过 `AppState::with_workspace` 提供给鉴权的
/// 只读 Workspace API（`/v1/workspace/tree`、`/v1/workspace/file`）。
fn prepare_agent_workspace(
    data_dir: &Path,
    workspace_override: Option<PathBuf>,
) -> Option<Arc<workspace::Workspace>> {
    match workspace::prepare_workspace(data_dir, workspace_override.as_deref().map(Path::as_os_str))
    {
        Ok(workspace) => {
            info!(
                workspace = %workspace.root().display(),
                "local agent workspace ready"
            );
            Some(Arc::new(workspace))
        }
        Err(error) => {
            warn!(
                %error,
                "local agent workspace unavailable; agent file tools are disabled"
            );
            None
        }
    }
}

/// 把启动时解析出的 Agent 配置接到网关状态上。
///
/// 网关始终获得一个 [`AgentService`](chiron_gateway::AgentService)，这样数据库默认 Provider
/// 无需任何启动期环境变量也能服务回合（网关在创建回合时再解析 Provider）。启动期 Provider 未配置
/// 或初始化失败时注入无回退 Provider 的占位服务（请求时无可用 Provider 仍返回 503），但工作区
/// 工具仍注入，待数据库 Provider 生效后即可使用。只记录不含密钥的日志。
fn apply_agent_mode(
    state: chiron_gateway::AppState,
    agent_mode: AgentMode,
    agent_workspace: Option<Arc<workspace::Workspace>>,
) -> chiron_gateway::AppState {
    let fallback_workspace = agent_workspace.clone();
    match agent_mode {
        AgentMode::Disabled(reason) => {
            info!(
                %reason,
                "environment fallback provider unavailable; database default provider may still enable turns"
            );
            state.with_agent(unconfigured_agent_service(agent_workspace))
        }
        AgentMode::Enabled(config) => match build_agent_service(&config, agent_workspace) {
            Ok(service) => {
                info!(
                    model = %config.model(),
                    base_url = %config.base_url(),
                    workspace_tool_count = service.tools().definitions().len(),
                    "agent enabled with an OpenAI-compatible provider"
                );
                state.with_agent(service)
            }
            Err(error) => {
                warn!(
                    %error,
                    "environment fallback provider initialization failed; database default provider may still enable turns"
                );
                state.with_agent(unconfigured_agent_service(fallback_workspace))
            }
        },
    }
}

/// 无启动期回退 Provider 的 Agent 服务；仍注入工作区工具，使数据库默认 Provider 生效后可执行工具。
fn unconfigured_agent_service(
    agent_workspace: Option<Arc<workspace::Workspace>>,
) -> chiron_gateway::AgentService {
    let mut service = chiron_gateway::AgentService::new_unconfigured();
    if let Some(workspace) = agent_workspace {
        service = service.with_tools(workspace::tool_registry(workspace));
    }
    service
}

/// 构造 Agent 服务；Provider 启用且工作区可用时创建工具注册表并通过
/// `AgentService::with_tools` 注入，否则保持空表。
fn build_agent_service(
    config: &OpenAiProviderConfig,
    agent_workspace: Option<Arc<workspace::Workspace>>,
) -> Result<chiron_gateway::AgentService, ProviderError> {
    let provider = config.build_provider()?;
    let mut service = chiron_gateway::AgentService::new(Arc::new(provider))
        .with_model(config.model())
        // 让网关在错误文案/事件中精确替换该密钥（engine 自身也会脱敏）。
        .with_redacted_secret(config.api_key_for_redaction());
    if let Some(workspace) = agent_workspace {
        service = service.with_tools(workspace::tool_registry(workspace));
    }
    Ok(service)
}

/// 用标准库 TCP 客户端探测 `/healthz`，确认返回 200 且状态为 ok。
pub(crate) fn probe_health(addr: SocketAddr) -> Result<(), ServiceError> {
    let mut stream = TcpStream::connect_timeout(&addr, HEALTH_PROBE_TIMEOUT)?;
    stream.set_read_timeout(Some(HEALTH_PROBE_TIMEOUT))?;
    stream.set_write_timeout(Some(HEALTH_PROBE_TIMEOUT))?;
    write!(
        stream,
        "GET {} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n",
        chiron_gateway::config::DEFAULT_HEALTH_PATH
    )?;
    let mut response = String::new();
    stream.read_to_string(&mut response)?;
    let expected_status = format!(
        "\"status\":\"{}\"",
        chiron_gateway::config::HEALTH_STATUS_OK
    );
    if !response.starts_with("HTTP/1.1 200") || !response.contains(&expected_status) {
        return Err(ServiceError::Health(format!(
            "unexpected health response: {response:?}"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    use chiron_client::{ChironClient, ClientConfig, CreateSessionRequest, HttpChironClient};
    use chiron_gateway::SqliteAuthStore;
    use chiron_gateway::auth::{AuthStore, NewUser};
    use chiron_store::{NewUser as StoreNewUser, SessionScope};

    fn real_client(info: ServiceInfo) -> HttpChironClient {
        let config = ClientConfig::new(&info.base_url()).expect("valid loopback base URL");
        HttpChironClient::new(config).expect("initialize real HTTP client")
    }

    fn io_runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("build test I/O runtime")
    }

    #[test]
    fn runtime_serves_health_on_loopback_and_shuts_down() {
        let dir = tempfile::tempdir().expect("tempdir");
        let data_dir = dir.path().join("data");
        let mut runtime = ServiceRuntime::start_default(&data_dir).expect("start local service");

        let info = runtime
            .status()
            .wait_ready(Duration::from_secs(10))
            .expect("service becomes ready");
        assert!(info.gateway_addr.ip().is_loopback());
        assert_ne!(info.gateway_addr.port(), 0);
        assert_eq!(info.schema_version, chiron_store::SCHEMA_VERSION);
        assert_eq!(info.base_url(), format!("http://{}", info.gateway_addr));
        assert!(data_dir.join(STORE_FILE_NAME).is_file());

        probe_health(info.gateway_addr).expect("GET /healthz returns 200 with status ok");

        runtime.shutdown();
        assert!(runtime.thread.is_none(), "service thread must be joined");
        assert!(
            TcpStream::connect_timeout(&info.gateway_addr, Duration::from_millis(200)).is_err(),
            "gateway listener must be closed after shutdown"
        );
        fs::remove_dir_all(&data_dir).expect("cleanup temporary data directory");
        dir.close().expect("cleanup temporary directory");
    }

    #[test]
    fn runtime_reports_startup_failure_when_data_dir_is_unusable() {
        let dir = tempfile::tempdir().expect("tempdir");
        let not_a_directory = dir.path().join("not-a-directory");
        fs::write(&not_a_directory, b"file").expect("write blocking file");

        let mut runtime =
            ServiceRuntime::start_default(&not_a_directory).expect("service thread starts");
        let error = runtime
            .status()
            .wait_ready(Duration::from_secs(10))
            .expect_err("store under a file path cannot start");
        assert!(
            matches!(&error, ServiceError::Startup(message) if !message.is_empty()),
            "startup failure must be reported with a non-empty message: {error:?}"
        );

        runtime.shutdown();
        assert!(
            runtime.thread.is_none(),
            "failed service thread must be joined"
        );
        dir.close().expect("cleanup temporary directory");
    }

    #[test]
    fn runtime_http_client_bootstraps_lists_creates_and_survives_restart() {
        let dir = tempfile::tempdir().expect("tempdir");
        let data_dir = dir.path().join("data");
        let io = io_runtime();

        let mut runtime = ServiceRuntime::start_default(&data_dir).expect("start first runtime");
        let info = runtime
            .status()
            .wait_ready(Duration::from_secs(10))
            .expect("first runtime becomes ready");
        assert!(info.base_url().starts_with("http://127.0.0.1:"));

        let client = real_client(info);
        assert!(!client.is_authenticated());
        let owner = io
            .block_on(client.bootstrap_local())
            .expect("bootstrap local owner through real HTTP client");
        assert_eq!(owner.email, chiron_gateway::config::LOCAL_OWNER_EMAIL);
        assert!(client.is_authenticated());

        let created = io
            .block_on(client.create_session(&CreateSessionRequest::new("desktop client session")))
            .expect("create session through real HTTP client");
        assert_eq!(created.title, "desktop client session");

        let page = io
            .block_on(client.list_sessions(100, 0))
            .expect("list sessions through real HTTP client");
        assert_eq!(page.total, Some(1));
        assert_eq!(page.sessions.len(), 1);
        assert_eq!(page.sessions[0].id, created.id);
        let fetched = io
            .block_on(client.get_session(&created.id))
            .expect("read session through real HTTP client");
        assert_eq!(fetched, created);

        runtime.shutdown();
        drop(runtime);

        // 用同一数据目录重启并换一个全新的客户端（不共享内存令牌）：
        // 重新 bootstrap 仍解析到同一个 owner，并能读到刚才的会话。
        let mut runtime = ServiceRuntime::start_default(&data_dir).expect("restart runtime");
        let info = runtime
            .status()
            .wait_ready(Duration::from_secs(10))
            .expect("restarted runtime becomes ready");
        let client = real_client(info);
        assert!(!client.is_authenticated());
        let owner_after_restart = io
            .block_on(client.bootstrap_local())
            .expect("bootstrap local owner after restart");
        assert_eq!(owner_after_restart.id, owner.id);
        assert_eq!(owner_after_restart.tenant_id, owner.tenant_id);

        let page = io
            .block_on(client.list_sessions(100, 0))
            .expect("list sessions after restart");
        assert_eq!(page.total, Some(1));
        assert_eq!(page.sessions.len(), 1);
        assert_eq!(page.sessions[0].id, created.id);
        assert_eq!(page.sessions[0].title, "desktop client session");
        let fetched = io
            .block_on(client.get_session(&created.id))
            .expect("read session after restart");
        assert_eq!(fetched, created);

        runtime.shutdown();
        drop(runtime);
        drop(io);
        fs::remove_dir_all(&data_dir).expect("cleanup temporary data directory");
        dir.close().expect("cleanup temporary directory");
    }

    /// 发一个最小 HTTP/1.1 请求（`Connection: close`），返回状态码与响应体文本。
    fn http_request(
        addr: SocketAddr,
        method: &str,
        path: &str,
        bearer: Option<&str>,
        body: Option<&str>,
    ) -> (u16, String) {
        let mut stream =
            TcpStream::connect_timeout(&addr, HEALTH_PROBE_TIMEOUT).expect("connect gateway");
        stream
            .set_read_timeout(Some(HEALTH_PROBE_TIMEOUT))
            .expect("set read timeout");
        stream
            .set_write_timeout(Some(HEALTH_PROBE_TIMEOUT))
            .expect("set write timeout");
        let mut request =
            format!("{method} {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n");
        if let Some(token) = bearer {
            request.push_str(&format!("Authorization: Bearer {token}\r\n"));
        }
        if let Some(body) = body {
            request.push_str("Content-Type: application/json\r\n");
            request.push_str(&format!("Content-Length: {}\r\n", body.len()));
        }
        request.push_str("\r\n");
        if let Some(body) = body {
            request.push_str(body);
        }
        stream
            .write_all(request.as_bytes())
            .expect("write gateway request");
        let mut response = String::new();
        stream
            .read_to_string(&mut response)
            .expect("read gateway response");
        let (head, body) = response
            .split_once("\r\n\r\n")
            .expect("http response must contain headers");
        let status = head
            .lines()
            .next()
            .and_then(|line| line.split_whitespace().nth(1))
            .and_then(|raw| raw.parse::<u16>().ok())
            .expect("http response must contain a status code");
        (status, body.to_owned())
    }

    /// 发一个 SSE 请求并读到第一帧（或连接关闭/超时），返回状态码、响应头文本与已读正文。
    fn sse_first_frame(
        addr: SocketAddr,
        path: &str,
        bearer: Option<&str>,
    ) -> (u16, String, String) {
        let mut stream =
            TcpStream::connect_timeout(&addr, HEALTH_PROBE_TIMEOUT).expect("connect gateway");
        stream
            .set_read_timeout(Some(HEALTH_PROBE_TIMEOUT))
            .expect("set read timeout");
        stream
            .set_write_timeout(Some(HEALTH_PROBE_TIMEOUT))
            .expect("set write timeout");
        let mut request = format!(
            "GET {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\nAccept: text/event-stream\r\n"
        );
        if let Some(token) = bearer {
            request.push_str(&format!("Authorization: Bearer {token}\r\n"));
        }
        request.push_str("\r\n");
        stream
            .write_all(request.as_bytes())
            .expect("write gateway request");
        let mut response = Vec::new();
        let mut chunk = [0u8; 1024];
        loop {
            match stream.read(&mut chunk) {
                Ok(0) => break,
                Ok(read) => {
                    response.extend_from_slice(&chunk[..read]);
                    if String::from_utf8_lossy(&response).contains("event: ready") {
                        break;
                    }
                }
                Err(error)
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) =>
                {
                    break;
                }
                Err(error) => panic!("read gateway response: {error}"),
            }
        }
        let text = String::from_utf8_lossy(&response).into_owned();
        let (head, body) = text
            .split_once("\r\n\r\n")
            .expect("http response must contain headers");
        let status = head
            .lines()
            .next()
            .and_then(|line| line.split_whitespace().nth(1))
            .and_then(|raw| raw.parse::<u16>().ok())
            .expect("http response must contain a status code");
        (status, head.to_owned(), body.to_owned())
    }

    /// 在数据目录里预置两个不属于本地 owner 的持久化账号：同租户成员与租户 2 成员。
    fn seed_other_accounts(data_dir: &Path) -> (String, String) {
        let store =
            Arc::new(SqliteStore::open(data_dir.join(STORE_FILE_NAME)).expect("open seed store"));
        let auth = SqliteAuthStore::new(Arc::clone(&store));
        let other = auth
            .create_user(NewUser::with_password("other@example.com", "other-pass"))
            .expect("create other user");
        let other_token = auth.try_issue_token(&other).expect("issue other token");
        let tenant_user = store
            .create_user(
                StoreNewUser::new("tenant2@example.com", "")
                    .with_name("Tenant Two")
                    .with_tenant_id(2),
            )
            .expect("create tenant user");
        assert_eq!(tenant_user.tenant_id, 2);
        let tenant_auth = auth
            .find_by_identifier("tenant2@example.com")
            .expect("find tenant user");
        assert_eq!(tenant_auth.tenant_id, 2);
        let tenant_token = auth
            .try_issue_token(&tenant_auth)
            .expect("issue tenant token");
        (other_token, tenant_token)
    }

    #[test]
    fn runtime_requires_auth_for_sessions_and_sse_and_streams_to_owner() {
        let dir = tempfile::tempdir().expect("tempdir");
        let data_dir = dir.path().join("data");
        let mut runtime = ServiceRuntime::start_default(&data_dir).expect("start local service");
        let info = runtime
            .status()
            .wait_ready(Duration::from_secs(10))
            .expect("service becomes ready");

        for (method, path, bearer) in [
            ("GET", "/v1/sessions", None),
            ("GET", "/v1/events", None),
            ("GET", "/v1/events", Some("chiron_not-a-real-token")),
        ] {
            let (status, body) = http_request(info.gateway_addr, method, path, bearer, None);
            assert_eq!(status, 401, "{body}");
            let json: serde_json::Value = serde_json::from_str(&body).expect("error json");
            assert_eq!(json["code"], "unauthorized");
        }

        let (status, body) =
            http_request(info.gateway_addr, "POST", "/v1/auth/session", None, None);
        assert_eq!(status, 200, "{body}");
        let body: serde_json::Value = serde_json::from_str(&body).expect("auth json");
        let token = body["data"]["token"].as_str().expect("token").to_owned();

        let (status, head, body) = sse_first_frame(info.gateway_addr, "/v1/events", Some(&token));
        assert_eq!(status, 200, "{head}\n{body}");
        assert!(
            head.to_ascii_lowercase()
                .contains("content-type: text/event-stream"),
            "unexpected SSE headers: {head}"
        );
        assert!(body.contains("event: ready"), "missing ready frame: {body}");

        let (status, body) =
            http_request(info.gateway_addr, "GET", "/v1/sessions", Some(&token), None);
        assert_eq!(status, 200, "{body}");

        let (status, body) = http_request(
            info.gateway_addr,
            "DELETE",
            "/v1/auth/session",
            Some(&token),
            None,
        );
        assert_eq!(status, 204, "{body}");
        let (status, body) =
            http_request(info.gateway_addr, "GET", "/v1/events", Some(&token), None);
        assert_eq!(status, 401, "{body}");
        let (status, body) =
            http_request(info.gateway_addr, "GET", "/v1/sessions", Some(&token), None);
        assert_eq!(status, 401, "{body}");

        runtime.shutdown();
        fs::remove_dir_all(&data_dir).expect("cleanup temporary data directory");
        dir.close().expect("cleanup temporary directory");
    }

    #[test]
    fn runtime_persists_owner_token_and_sessions_across_restart() {
        let dir = tempfile::tempdir().expect("tempdir");
        let data_dir = dir.path().join("data");

        let mut runtime = ServiceRuntime::start_default(&data_dir).expect("start first runtime");
        let info = runtime
            .status()
            .wait_ready(Duration::from_secs(10))
            .expect("first runtime becomes ready");
        let (status, body) =
            http_request(info.gateway_addr, "POST", "/v1/auth/session", None, None);
        assert_eq!(status, 200, "{body}");
        let body: serde_json::Value = serde_json::from_str(&body).expect("auth json");
        let owner_id = body["data"]["user"]["id"]
            .as_str()
            .expect("owner id")
            .to_owned();
        let owner_tenant = body["data"]["user"]["tenant_id"]
            .as_i64()
            .expect("owner tenant");
        let token = body["data"]["token"].as_str().expect("token").to_owned();
        let (status, body) = http_request(
            info.gateway_addr,
            "POST",
            "/v1/sessions",
            Some(&token),
            Some(r#"{"title":"desktop persisted"}"#),
        );
        assert_eq!(status, 201, "{body}");
        let body: serde_json::Value = serde_json::from_str(&body).expect("session json");
        let session_id = body["data"]["id"].as_str().expect("session id").to_owned();
        runtime.shutdown();
        drop(runtime);

        // 用同一个数据目录重启：内嵌网关必须重新接上同一份 SQLite 数据。
        let mut runtime = ServiceRuntime::start_default(&data_dir).expect("start second runtime");
        let info = runtime
            .status()
            .wait_ready(Duration::from_secs(10))
            .expect("second runtime becomes ready");
        let (status, body) = http_request(
            info.gateway_addr,
            "GET",
            "/v1/auth/session",
            Some(&token),
            None,
        );
        assert_eq!(status, 200, "{body}");
        let body: serde_json::Value = serde_json::from_str(&body).expect("auth json");
        assert_eq!(body["data"]["user"]["id"], owner_id.as_str());

        let (status, body) = http_request(
            info.gateway_addr,
            "GET",
            &format!("/v1/sessions/{session_id}"),
            Some(&token),
            None,
        );
        assert_eq!(status, 200, "{body}");
        let session: serde_json::Value = serde_json::from_str(&body).expect("session json");
        assert_eq!(session["data"]["title"], "desktop persisted");

        let (status, body) =
            http_request(info.gateway_addr, "GET", "/v1/sessions", Some(&token), None);
        assert_eq!(status, 200, "{body}");
        let page: serde_json::Value = serde_json::from_str(&body).expect("page json");
        assert_eq!(page["data"]["total"], 1);

        let (status, body) =
            http_request(info.gateway_addr, "POST", "/v1/auth/session", None, None);
        assert_eq!(status, 200, "{body}");
        let body: serde_json::Value = serde_json::from_str(&body).expect("auth json");
        assert_eq!(
            body["data"]["user"]["id"],
            owner_id.as_str(),
            "restart must reuse the existing owner"
        );
        runtime.shutdown();
        drop(runtime);

        // 运行时退出后数据库可再次打开，且 owner 与会话各只有一份。
        let store = SqliteStore::open(data_dir.join(STORE_FILE_NAME)).expect("open closed store");
        let users = store.list_users(-1, 0).expect("list users");
        assert_eq!(
            users
                .iter()
                .filter(|user| user.email == chiron_gateway::config::LOCAL_OWNER_EMAIL)
                .count(),
            1
        );
        let owner_scope = SessionScope::new(&owner_id, owner_tenant);
        assert_eq!(
            store
                .count_sessions_scoped(&owner_scope, true)
                .expect("count owner sessions"),
            1
        );
        drop(store);
        fs::remove_dir_all(&data_dir).expect("cleanup temporary data directory");
        dir.close().expect("cleanup temporary directory");
    }

    #[test]
    fn runtime_persisted_sessions_are_visible_only_to_owner_after_restart() {
        let dir = tempfile::tempdir().expect("tempdir");
        let data_dir = dir.path().join("data");
        fs::create_dir_all(&data_dir).expect("create temp data dir");
        let (other_token, tenant_token) = seed_other_accounts(&data_dir);

        let mut runtime = ServiceRuntime::start_default(&data_dir).expect("start first runtime");
        let info = runtime
            .status()
            .wait_ready(Duration::from_secs(10))
            .expect("first runtime becomes ready");
        let (status, body) =
            http_request(info.gateway_addr, "POST", "/v1/auth/session", None, None);
        assert_eq!(status, 200, "{body}");
        let body: serde_json::Value = serde_json::from_str(&body).expect("auth json");
        let owner_token = body["data"]["token"].as_str().expect("token").to_owned();
        let (status, body) = http_request(
            info.gateway_addr,
            "POST",
            "/v1/sessions",
            Some(&owner_token),
            Some(r#"{"title":"owner persisted"}"#),
        );
        assert_eq!(status, 201, "{body}");
        let body: serde_json::Value = serde_json::from_str(&body).expect("session json");
        let session_id = body["data"]["id"].as_str().expect("session id").to_owned();
        runtime.shutdown();
        drop(runtime);

        // 重启后 owner 仍能读取；同租户的另一个账号与跨租户账号都不能看到/删除它。
        let mut runtime = ServiceRuntime::start_default(&data_dir).expect("restart runtime");
        let info = runtime
            .status()
            .wait_ready(Duration::from_secs(10))
            .expect("second runtime becomes ready");
        let (status, body) = http_request(
            info.gateway_addr,
            "GET",
            &format!("/v1/sessions/{session_id}"),
            Some(&owner_token),
            None,
        );
        assert_eq!(status, 200, "{body}");
        let session: serde_json::Value = serde_json::from_str(&body).expect("session json");
        assert_eq!(session["data"]["title"], "owner persisted");

        for token in [&other_token, &tenant_token] {
            let (status, body) =
                http_request(info.gateway_addr, "GET", "/v1/sessions", Some(token), None);
            assert_eq!(status, 200, "{body}");
            let page: serde_json::Value = serde_json::from_str(&body).expect("page json");
            assert_eq!(
                page["data"]["total"], 0,
                "foreign account must not list owner session"
            );
            let (status, body) = http_request(
                info.gateway_addr,
                "GET",
                &format!("/v1/sessions/{session_id}"),
                Some(token),
                None,
            );
            assert_eq!(status, 404, "{body}");
            let (status, body) = http_request(
                info.gateway_addr,
                "DELETE",
                &format!("/v1/sessions/{session_id}"),
                Some(token),
                None,
            );
            assert_eq!(status, 404, "{body}");
        }

        let (status, body) = http_request(
            info.gateway_addr,
            "GET",
            &format!("/v1/sessions/{session_id}"),
            Some(&owner_token),
            None,
        );
        assert_eq!(status, 200, "{body}");
        let (status, body) = http_request(
            info.gateway_addr,
            "GET",
            "/v1/sessions",
            Some(&owner_token),
            None,
        );
        assert_eq!(status, 200, "{body}");
        let page: serde_json::Value = serde_json::from_str(&body).expect("page json");
        assert_eq!(page["data"]["total"], 1);
        runtime.shutdown();
        drop(runtime);

        // 关闭内嵌服务后直接打开同一份 SQLite：归属确实持久化在库里。
        let store = SqliteStore::open(data_dir.join(STORE_FILE_NAME)).expect("open closed store");
        let owner = store
            .find_user_by_email(chiron_gateway::config::LOCAL_OWNER_EMAIL)
            .expect("find owner")
            .expect("owner exists");
        let owner_scope = SessionScope::new(&owner.id, owner.tenant_id);
        assert_eq!(
            store
                .count_sessions_scoped(&owner_scope, true)
                .expect("count owner sessions"),
            1
        );
        let other = store
            .find_user_by_email("other@example.com")
            .expect("find other")
            .expect("other exists");
        let other_scope = SessionScope::new(&other.id, other.tenant_id);
        assert_eq!(
            store
                .count_sessions_scoped(&other_scope, true)
                .expect("count other sessions"),
            0
        );
        drop(store);
        fs::remove_dir_all(&data_dir).expect("cleanup temporary data directory");
        dir.close().expect("cleanup temporary directory");
    }

    #[test]
    fn runtime_without_agent_provider_reports_503_for_turns() {
        let dir = tempfile::tempdir().expect("tempdir");
        let data_dir = dir.path().join("data");
        let mut runtime = ServiceRuntime::start_with_agent(
            &data_dir,
            AgentMode::Disabled("test: no provider".to_owned()),
        )
        .expect("start local service");
        let info = runtime
            .status()
            .wait_ready(Duration::from_secs(10))
            .expect("service becomes ready");
        let (status, body) =
            http_request(info.gateway_addr, "POST", "/v1/auth/session", None, None);
        assert_eq!(status, 200, "{body}");
        let auth: serde_json::Value = serde_json::from_str(&body).expect("auth json");
        let token = auth["data"]["token"].as_str().expect("token").to_owned();
        let (status, body) = http_request(
            info.gateway_addr,
            "POST",
            "/v1/sessions",
            Some(&token),
            Some(r#"{"title":"agent disabled"}"#),
        );
        assert_eq!(status, 201, "{body}");
        let session: serde_json::Value = serde_json::from_str(&body).expect("session json");
        let session_id = session["data"]["id"]
            .as_str()
            .expect("session id")
            .to_owned();
        let (status, body) = http_request(
            info.gateway_addr,
            "POST",
            &format!("/v1/sessions/{session_id}/messages"),
            Some(&token),
            Some(r#"{"content":"hello"}"#),
        );
        assert_eq!(status, 201, "{body}");
        let (status, body) = http_request(
            info.gateway_addr,
            "POST",
            &format!("/v1/sessions/{session_id}/turns"),
            Some(&token),
            Some("{}"),
        );
        assert_eq!(status, 503, "{body}");
        let error: serde_json::Value = serde_json::from_str(&body).expect("error json");
        assert_eq!(error["success"], false);
        assert_eq!(error["code"], "service_unavailable");

        runtime.shutdown();
        fs::remove_dir_all(&data_dir).expect("cleanup temporary data directory");
        dir.close().expect("cleanup temporary directory");
    }

    fn enabled_agent_mode() -> AgentMode {
        crate::agent::test_enabled_mode()
    }

    #[tokio::test]
    async fn agent_service_is_always_installed_and_workspace_tools_follow_the_workspace() {
        let dir = tempfile::tempdir().expect("tempdir");
        let data_dir = dir.path().join("data");
        let workspace =
            Arc::new(workspace::prepare_workspace(&data_dir, None).expect("prepare workspace"));
        let store = Arc::new(
            SqliteStore::open(data_dir.join(STORE_FILE_NAME)).expect("open temporary store"),
        );
        store.migrate().expect("migrate temporary store");
        let state =
            chiron_gateway::AppState::with_sqlite_store(chiron_gateway::Config::default(), store);

        let disabled = apply_agent_mode(
            state.clone(),
            AgentMode::Disabled("test: no provider".to_owned()),
            Some(Arc::clone(&workspace)),
        );
        let disabled_agent = disabled
            .agent()
            .expect("unconfigured agent service must still be installed for database providers");
        assert!(!disabled_agent.has_fallback_provider());
        let disabled_definitions = disabled_agent.tools().definitions();
        let disabled_tools: Vec<&str> = disabled_definitions
            .iter()
            .map(|definition| definition.name.as_str())
            .collect();
        assert_eq!(
            disabled_tools,
            vec![
                workspace::EDIT_FILE_TOOL,
                workspace::LIST_FILES_TOOL,
                workspace::READ_FILE_TOOL,
                workspace::SEARCH_FILES_TOOL,
                workspace::WRITE_FILE_TOOL,
            ],
            "database-provider agents must still receive the workspace tools"
        );

        let with_tools = apply_agent_mode(state.clone(), enabled_agent_mode(), Some(workspace));
        let agent = with_tools
            .agent()
            .expect("enabled provider installs the agent");
        let definitions = agent.tools().definitions();
        let names: Vec<&str> = definitions
            .iter()
            .map(|definition| definition.name.as_str())
            .collect();
        assert_eq!(
            names,
            vec![
                workspace::EDIT_FILE_TOOL,
                workspace::LIST_FILES_TOOL,
                workspace::READ_FILE_TOOL,
                workspace::SEARCH_FILES_TOOL,
                workspace::WRITE_FILE_TOOL,
            ],
            "enabled agent must hold exactly the workspace tools"
        );

        let without_tools = apply_agent_mode(state, enabled_agent_mode(), None);
        let agent = without_tools
            .agent()
            .expect("provider stays enabled when the workspace is unavailable");
        assert!(
            agent.tools().definitions().is_empty(),
            "unavailable workspace must leave the agent without any tools"
        );
    }

    #[test]
    fn service_stays_up_when_workspace_is_unusable_and_creates_explicit_override() {
        let dir = tempfile::tempdir().expect("tempdir");
        let data_dir = dir.path().join("data");
        let blocked_workspace = dir.path().join("blocked-workspace");
        fs::write(&blocked_workspace, b"not a directory").expect("write blocking file");

        let mut runtime = ServiceRuntime::start_with_agent_and_workspace(
            &data_dir,
            enabled_agent_mode(),
            Some(blocked_workspace.clone()),
        )
        .expect("service thread starts");
        let info = runtime
            .status()
            .wait_ready(Duration::from_secs(10))
            .expect("service becomes ready even when the workspace is unusable");
        probe_health(info.gateway_addr).expect("health check passes");
        runtime.shutdown();
        assert!(
            blocked_workspace.is_file(),
            "workspace initialization must not replace the blocking file"
        );

        let usable = dir.path().join("usable-workspace");
        let mut runtime = ServiceRuntime::start_with_agent_and_workspace(
            &data_dir,
            AgentMode::Disabled("test: no provider".to_owned()),
            Some(usable.clone()),
        )
        .expect("restart service");
        runtime
            .status()
            .wait_ready(Duration::from_secs(10))
            .expect("restarted service becomes ready");
        assert!(
            usable.is_dir(),
            "an explicit workspace root must be created at startup"
        );
        runtime.shutdown();
        fs::remove_dir_all(&data_dir).expect("cleanup temporary data directory");
    }

    #[test]
    fn shutdown_reports_success_for_a_well_behaved_service() {
        let dir = tempfile::tempdir().expect("tempdir");
        let data_dir = dir.path().join("data");
        let mut runtime = ServiceRuntime::start_default(&data_dir).expect("start service");
        runtime
            .status()
            .wait_ready(Duration::from_secs(10))
            .expect("service ready");
        assert!(runtime.shutdown());
        assert!(runtime.shutdown(), "repeated shutdown is a bounded no-op");
    }

    #[test]
    fn shutdown_returns_at_its_deadline_instead_of_joining_a_stuck_worker() {
        let (done_tx, done_rx) = mpsc::channel();
        let worker = thread::spawn(move || {
            thread::sleep(Duration::from_millis(150));
            let _ = done_tx.send(());
        });
        let mut runtime = ServiceRuntime {
            shutdown: None,
            thread: Some(worker),
            done: done_rx,
            status: ServiceStatus {
                state: Arc::new(ServiceState::new()),
            },
            shutdown_timeout: Duration::from_millis(20),
        };

        let started = Instant::now();
        assert!(!runtime.shutdown());
        assert!(
            started.elapsed() < Duration::from_millis(120),
            "shutdown must not block on an unresponsive service thread"
        );
        thread::sleep(Duration::from_millis(180));
    }
}
