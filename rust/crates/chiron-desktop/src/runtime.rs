//! 桌面组合根的后台服务：本地 SQLite 与仅回环可访问的内嵌网关。

use std::io::{Read, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpStream};
use std::path::Path;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use chiron_store::SqliteStore;
use tokio::sync::watch;
use tracing::{error, info, warn};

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

/// 桌面本地服务句柄；drop 时会请求优雅关闭并等待服务线程退出。
#[must_use = "dropping the runtime shuts down the local service"]
pub struct ServiceRuntime {
    shutdown: Option<watch::Sender<bool>>,
    thread: Option<JoinHandle<()>>,
    status: ServiceStatus,
}

impl ServiceRuntime {
    /// 在后台线程启动本地服务并立即返回；就绪结果通过日志与 [`ServiceStatus`] 暴露。
    pub fn start(data_dir: impl AsRef<Path>) -> Result<Self, ServiceError> {
        let data_dir = data_dir.as_ref().to_path_buf();
        let status = ServiceStatus {
            state: Arc::new(ServiceState::new()),
        };
        let (shutdown_tx, shutdown_rx) = watch::channel(false);

        let worker_status = status.clone();
        let worker_dir = data_dir.clone();
        let thread = thread::Builder::new()
            .name(SERVICE_THREAD_NAME.to_owned())
            .spawn(move || {
                if let Err(error) = run_service(&worker_dir, shutdown_rx, &worker_status) {
                    error!(
                        data_dir = %worker_dir.display(),
                        %error,
                        "local service stopped with error"
                    );
                    worker_status.state.set_failed(error.to_string());
                }
            })?;

        Ok(Self {
            shutdown: Some(shutdown_tx),
            thread: Some(thread),
            status,
        })
    }

    /// 克隆一份状态句柄，供异步日志线程等待就绪结果。
    pub fn status(&self) -> ServiceStatus {
        self.status.clone()
    }

    /// 请求优雅关闭并等待后台线程退出；重复调用是空操作。
    pub fn shutdown(&mut self) {
        if let Some(shutdown) = self.shutdown.take() {
            let _ = shutdown.send(true);
        }
        let had_thread = self.thread.is_some();
        if let Some(thread) = self.thread.take()
            && thread.join().is_err()
        {
            warn!("local service thread panicked during shutdown");
        }
        self.status.state.set_stopped();
        if had_thread {
            info!("local service runtime shut down");
        }
    }
}

impl Drop for ServiceRuntime {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn run_service(
    data_dir: &Path,
    mut shutdown: watch::Receiver<bool>,
    status: &ServiceStatus,
) -> Result<(), ServiceError> {
    let database_path = data_dir.join(STORE_FILE_NAME);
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
        let gateway_config = chiron_gateway::Config {
            bind_addr: gateway_addr,
            ..chiron_gateway::Config::default()
        };
        // 认证 / 会话存储与运行时迁移共用同一个 SqliteStore；网关只持有它的 Arc 克隆。
        let state = chiron_gateway::AppState::with_sqlite_store(gateway_config, Arc::clone(&store));
        let router = chiron_gateway::router(state);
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

    #[test]
    fn runtime_serves_health_on_loopback_and_shuts_down() {
        let dir = tempfile::tempdir().expect("tempdir");
        let data_dir = dir.path().join("data");
        let mut runtime = ServiceRuntime::start(&data_dir).expect("start local service");

        let info = runtime
            .status()
            .wait_ready(Duration::from_secs(10))
            .expect("service becomes ready");
        assert!(info.gateway_addr.ip().is_loopback());
        assert_ne!(info.gateway_addr.port(), 0);
        assert_eq!(info.schema_version, chiron_store::SCHEMA_VERSION);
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

    #[test]
    fn runtime_persists_owner_token_and_sessions_across_restart() {
        let dir = tempfile::tempdir().expect("tempdir");
        let data_dir = dir.path().join("data");

        let mut runtime = ServiceRuntime::start(&data_dir).expect("start first runtime");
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
        let mut runtime = ServiceRuntime::start(&data_dir).expect("start second runtime");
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
        assert_eq!(store.count_sessions(true).expect("count sessions"), 1);
        drop(store);
        fs::remove_dir_all(&data_dir).expect("cleanup temporary data directory");
        dir.close().expect("cleanup temporary directory");
    }
}
