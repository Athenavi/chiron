//! 服务装配与生命周期：打开 SQLite、构造持久化 `AppState`、注入 Agent、绑定并运行网关。
//!
//! 服务器只在 `bind` 成功后开始监听；`Gateway::serve` 用 `axum::serve` +
//! `into_make_service_with_connect_info::<SocketAddr>()` 提供 `chiron-gateway` 的全部现有
//! 路由（健康检查、认证、会话、消息、回合、审批、取消与 SSE 事件），因此请求来源
//! `ConnectInfo` 与本地 owner 回环引导闸门保持与网关一致。可选的 `--web-dir` 静态托管
//! 只包裹在网关路由之外：`/healthz` 与 `/v1/*` 仍直接交给网关，其他路径才由
//! `crate::web` 提供静态文件与 SPA 回退，SSE 与 API 响应不经过静态层。
//! 可选的 `--workspace` 除注入 Agent 的 list_files/read_file/write_file 工具外，还会作为
//! `AppState::with_workspace` 的部署工作区根，供鉴权的只读 `/v1/workspace/tree` 与
//! `/v1/workspace/file` 使用（Agent 未启用时同样有效）；未提供时这些路由返回 503，不会
//! 回退到数据目录或进程当前目录。

use std::future::Future;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use chiron_engine::workspace::{self, Workspace};
use chiron_gateway::{AgentService, AppState, Config};
use chiron_store::SqliteStore;
use tokio::net::TcpListener;
use tracing::{info, warn};

use crate::args::ServeOptions;
use crate::error::CliError;
use crate::provider::{AgentMode, load_agent_mode};

/// 收到关闭信号后等待进行中请求收尾的最长时间。
///
/// 超时后会关闭剩余连接（包括不会自行结束的 SSE 长连接）并正常返回，保证 Ctrl-C 一定能退出。
pub const SHUTDOWN_GRACE_PERIOD: Duration = Duration::from_secs(10);

/// 校验监听地址：回环地址始终允许，非回环地址必须显式允许。
///
/// `0.0.0.0`、`::` 等未指定地址与任何非回环 IP 都视为非回环；`::ffff:127.0.0.1` 这类
/// IPv4 映射地址先规范化再判断。未授权时返回 [`CliError::Usage`]（退出码 2）。
pub fn validate_bind(bind: SocketAddr, allow_non_loopback: bool) -> Result<(), CliError> {
    if allow_non_loopback || bind.ip().to_canonical().is_loopback() {
        Ok(())
    } else {
        Err(CliError::usage(format!(
            "refusing to bind non-loopback address {bind}; pass --allow-non-loopback to allow it"
        )))
    }
}

/// `serve` 的库级装配参数（由 CLI 参数与环境变量解析得到，便于测试注入）。
#[derive(Debug, Clone)]
pub struct ServerOptions {
    /// 数据目录；数据库位于 `<data_dir>/chiron.db`。
    pub data_dir: PathBuf,
    /// 可选的类型化 JSON 启动配置文件路径。
    pub config: Option<PathBuf>,
    /// 可选的现有工作区目录（`--workspace`）。
    ///
    /// 在 `bind` 中、绑定端口与打开数据库之前校验并 canonicalize；非法路径返回
    /// [`CliError::Usage`]（退出码 2）且不产生磁盘/端口副作用。Agent 启用时把它构造的
    /// engine 工具注册表注入 `AgentService::with_tools`；同时通过
    /// `AppState::with_workspace` 暴露给鉴权的只读工作区 API（Agent 未启用也有效）。
    /// 未提供时 Agent 保持无工具行为，工作区 API 返回 503。
    pub workspace: Option<PathBuf>,
    /// 可选的 `chiron-web` dist 目录；`None` 时只提供网关 API。
    ///
    /// 目录与 `<web_dir>/index.html` 在 `bind` 中、绑定端口与打开数据库之前校验；
    /// 非法目录返回 [`CliError::Usage`]（退出码 2），不产生数据目录、数据库或监听端口。
    pub web_dir: Option<PathBuf>,
    /// 监听地址；端口 0 表示由系统分配端口。
    pub bind: SocketAddr,
    /// 是否允许非回环绑定（默认拒绝）。
    pub allow_non_loopback: bool,
    /// Agent 配置；禁用时服务仍启动，`turns` 返回 503。
    pub agent: AgentMode,
}

impl ServerOptions {
    /// 从 `serve` 参数和解析好的 Agent 模式构造服务装配参数。
    pub fn from_serve(options: &ServeOptions, agent: AgentMode) -> Self {
        Self {
            data_dir: options.data_dir.clone(),
            config: options.config.clone(),
            workspace: options.workspace.clone(),
            web_dir: options.web_dir.clone(),
            bind: options.bind,
            allow_non_loopback: options.allow_non_loopback,
            agent,
        }
    }
}

/// `serve` 正常结束后的报告。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServeReport {
    /// 实际监听地址（`--bind 127.0.0.1:0` 时为系统分配的端口）。
    pub local_addr: SocketAddr,
    /// SQLite 数据库路径。
    pub database_path: PathBuf,
    /// 已校验的 web 根目录（canonical path）；未启用静态托管时为 `None`。
    pub web_dir: Option<PathBuf>,
    /// Agent 是否已注入。
    pub agent_enabled: bool,
}

/// 已绑定 TCP 但尚未开始处理请求的网关实例。
///
/// 由 [`bind`] 创建；调用 [`Gateway::serve`] 开始服务。`Drop` 会关闭监听 socket 与数据库连接。
pub struct Gateway {
    listener: TcpListener,
    state: AppState,
    local_addr: SocketAddr,
    database_path: PathBuf,
    web: Option<crate::web::WebRoot>,
    agent_enabled: bool,
    workspace_dir: Option<PathBuf>,
    workspace_tools_enabled: bool,
}

impl Gateway {
    /// 实际监听地址；`--bind 127.0.0.1:0` 时由系统分配端口。
    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    /// SQLite 数据库路径。
    pub fn database_path(&self) -> &Path {
        &self.database_path
    }

    /// 已校验并规范化的静态 web 根目录；未启用 `--web-dir` 时为 `None`。
    pub fn web_dir(&self) -> Option<&Path> {
        self.web.as_ref().map(crate::web::WebRoot::root)
    }

    /// 是否已注入可用的 Agent；`false` 时 `/v1/sessions/{id}/turns` 返回 503。
    pub fn agent_enabled(&self) -> bool {
        self.agent_enabled
    }

    /// 已校验并 canonicalize 的工作区目录；未提供 `--workspace` 时为 `None`。
    pub fn workspace_dir(&self) -> Option<&Path> {
        self.workspace_dir.as_deref()
    }

    /// 工作区工具是否已注入 Agent；未提供 `--workspace` 或 Agent 未启用时为 `false`。
    pub fn workspace_tools_enabled(&self) -> bool {
        self.workspace_tools_enabled
    }

    /// 运行网关直到 `shutdown` 完成，然后优雅关闭。
    ///
    /// `shutdown` 完成后停止接受新连接，最多等待 [`SHUTDOWN_GRACE_PERIOD`] 让进行中的请求
    /// 结束；超时后关闭剩余连接（包括 SSE 长连接）并返回成功。服务自身（accept/serve）的 I/O
    /// 错误返回 [`CliError::Runtime`]。`shutdown` 是任意 future，便于测试注入
    /// `tokio::sync::oneshot` 等通道。
    pub async fn serve<F>(self, shutdown: F) -> Result<(), CliError>
    where
        F: Future<Output = ()> + Send + 'static,
    {
        let Gateway {
            listener,
            state,
            local_addr,
            web,
            ..
        } = self;

        // 关闭信号触发时用独立的一次性通道通知外层开始计时；真正的优雅关闭仍由 axum 的
        // `with_graceful_shutdown` 执行。
        let (drain_tx, mut drain_rx) = tokio::sync::oneshot::channel::<()>();
        let shutdown = async move {
            shutdown.await;
            // 外层可能已返回（服务先结束）；接收端关闭时忽略发送失败。
            let _ = drain_tx.send(());
        };
        let app = chiron_gateway::router(state);
        let app = match web {
            Some(root) => crate::web::attach(app, root),
            None => app,
        };
        let server = axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .with_graceful_shutdown(shutdown)
        .into_future();
        tokio::pin!(server);

        // `biased` 保证已完成的 `server` 优先返回：不会出现“drain 分支命中后又去轮询已经
        // 结束的 server future”的情况。`drain_rx` 完成后 server 仍在排空连接。
        tokio::select! {
            biased;
            result = &mut server => return serve_result(result),
            _ = &mut drain_rx => {}
        }

        info!(
            %local_addr,
            grace_secs = SHUTDOWN_GRACE_PERIOD.as_secs(),
            "draining in-flight requests"
        );
        match tokio::time::timeout(SHUTDOWN_GRACE_PERIOD, server.as_mut()).await {
            Ok(result) => serve_result(result),
            Err(_) => {
                warn!(
                    %local_addr,
                    grace_secs = SHUTDOWN_GRACE_PERIOD.as_secs(),
                    "graceful shutdown timed out; closing remaining connections"
                );
                Ok(())
            }
        }
    }
}

/// 打开（必要时创建/迁移）SQLite、构造持久化 `AppState`、注入 Agent 并绑定 TCP。
///
/// 顺序与安全约束：
/// 1. 先做回环校验（未授权的非回环地址在产生任何文件/端口副作用前被拒绝）；
/// 2. 配置了 `--workspace` 时用 engine 的 [`Workspace::open_existing`] 校验现有目录并
///    canonicalize（不创建目录）；非法路径在产生任何文件/端口副作用前以用法错误拒绝。
///    校验成功后通过 `AppState::with_workspace` 注入网关（不依赖 Agent 是否启用）；
/// 3. 配置了 `web_dir` 时先校验目录与可读的 `index.html`（非法目录在产生任何副作用前以
///    用法错误拒绝）；
/// 4. 先绑定端口，端口冲突时不会创建/迁移数据库；
/// 5. `SqliteStore::open` 自动创建目录并迁移；
/// 6. `AppState::with_sqlite_store` 是启动恢复入口：把遗留的 `running` 回合标记为 `failed`
///    （原因见 `chiron_gateway::config::TURN_RECOVERY_REASON`），不会续跑旧回合。同一数据库
///    上只应在启动时构造一次；
/// 7. Agent 启用时用 `chiron-engine` 的 `OpenAiCompatibleProvider` 构造 Provider，装入
///    [`AgentService`] 并设置模型名与精确脱敏密钥；只有同时提供 `--workspace` 时才用
///    engine 的 [`workspace::tool_registry`] 构造注册表并通过 `with_tools` 注入。禁用时记录
///    原因并保持 `turns` 返回 503；已校验的工作区仍通过工作区 API 可用，只是不注入工具。
///
/// 返回的 [`Gateway`] 尚未开始处理请求；调用 [`Gateway::serve`] 启动。
fn resolve_config(options: &ServerOptions) -> Result<Config, CliError> {
    let config = resolve_config_with(options, |key| std::env::var(key).ok())?;
    let deprecated: Vec<String> = std::env::vars_os()
        .filter_map(|(key, _)| key.to_str().map(str::to_owned))
        .filter(|key| key.starts_with("CHIRON_GATEWAY_"))
        .collect();
    if !deprecated.is_empty() {
        tracing::warn!(
            variables = ?deprecated,
            "CHIRON_GATEWAY_* environment overrides are deprecated; prefer --config or /v1/admin/settings"
        );
    }
    Ok(config)
}

fn resolve_config_with<F>(options: &ServerOptions, lookup: F) -> Result<Config, CliError>
where
    F: Fn(&'static str) -> Option<String>,
{
    if lookup(chiron_gateway::config::ENV_BIND_ADDR).is_some() {
        return Err(CliError::usage(
            "CHIRON_GATEWAY_BIND_ADDR is not supported by 'chiron-cli serve'; use --bind <ADDR>",
        ));
    }
    let mut config = Config::default();
    if let Some(path) = &options.config {
        crate::config_file::apply_file(&mut config, path)?;
    }
    config
        .apply_lookup(lookup)
        .map_err(|error| CliError::usage(format!("invalid gateway configuration: {error}")))
}

pub async fn bind(options: &ServerOptions) -> Result<Gateway, CliError> {
    let base_config = resolve_config(options)?;
    validate_bind(options.bind, options.allow_non_loopback)?;

    let workspace = match &options.workspace {
        Some(dir) => match Workspace::open_existing(dir) {
            Ok(workspace) => Some(Arc::new(workspace)),
            Err(error) => {
                return Err(CliError::usage(format!(
                    "invalid value for '--workspace': {error}"
                )));
            }
        },
        None => None,
    };

    let web = match &options.web_dir {
        Some(dir) => {
            let web = crate::web::WebRoot::discover(dir)?;
            info!(
                web_dir = %web.root().display(),
                "serving static chiron-web assets on the gateway origin"
            );
            Some(web)
        }
        None => None,
    };
    let listener = TcpListener::bind(options.bind)
        .await
        .map_err(|error| CliError::runtime(format!("failed to bind {}: {error}", options.bind)))?;
    let local_addr = listener.local_addr().map_err(|error| {
        CliError::runtime(format!(
            "failed to read the local address of the listener for {}: {error}",
            options.bind
        ))
    })?;

    let database_path = crate::database_path(&options.data_dir);
    let store = SqliteStore::open(&database_path).map_err(|error| {
        CliError::runtime(format!(
            "failed to open or migrate SQLite database '{}': {error}",
            database_path.display()
        ))
    })?;
    let mut config = base_config;
    config.bind_addr = local_addr;
    let state = AppState::with_sqlite_store_checked(config, Arc::new(store)).map_err(|error| {
        CliError::runtime(format!("invalid persisted runtime settings: {error}"))
    })?;
    // --workspace 同时是鉴权的只读工作区 API 根目录：即使 Agent 未启用也可浏览/预览，
    // 未提供时工作区 API 返回 503，绝不回退到数据目录或进程当前目录。
    let state = match &workspace {
        Some(workspace) => state.with_workspace(Arc::clone(workspace)),
        None => state,
    };

    let workspace_dir = workspace
        .as_ref()
        .map(|workspace| workspace.root().to_path_buf());
    let registry = workspace
        .as_ref()
        .map(|workspace| workspace::tool_registry(Arc::clone(workspace)));
    let tool_count = registry
        .as_ref()
        .map_or(0, |registry| registry.definitions().len());
    let mut agent = match &options.agent {
        AgentMode::Enabled(settings) => {
            let provider = settings.build_provider().map_err(|error| {
                CliError::runtime(format!(
                    "failed to build the OpenAI-compatible provider: {error}"
                ))
            })?;
            info!(
                model = %settings.model(),
                workspace_tools = registry.is_some(),
                tool_count,
                "OpenAI-compatible environment fallback provider enabled"
            );
            AgentService::new(Arc::new(provider))
                .with_model(settings.model().to_owned())
                .with_redacted_secret(settings.api_key_for_redaction())
        }
        AgentMode::Disabled(reason) => {
            info!(
                reason = %reason,
                "environment fallback provider is not configured; database default provider may still enable turns"
            );
            AgentService::new_unconfigured()
        }
    };
    if let Some(registry) = registry {
        agent = agent.with_tools(registry);
    }
    let state = state.with_agent(agent);
    let agent_enabled = chiron_gateway::runtime_provider_available(&state);
    let workspace_tools_enabled = tool_count > 0;
    if agent_enabled {
        info!(
            workspace = workspace_dir
                .as_ref()
                .map(|path| path.display().to_string())
                .as_deref()
                .unwrap_or("-"),
            workspace_tools = workspace_tools_enabled,
            tool_count,
            "agent runtime enabled; turns can use a configured provider"
        );
    } else {
        warn!(
            "no usable model provider is configured (environment fallback or database default); POST /v1/sessions/{{id}}/turns will return 503"
        );
    }

    Ok(Gateway {
        listener,
        state,
        local_addr,
        database_path,
        web,
        agent_enabled,
        workspace_dir,
        workspace_tools_enabled,
    })
}

/// `serve` 的库级入口：装配并运行到 `shutdown` 完成。
///
/// 绑定成功后记录实际监听地址、workspace（即 `--data-dir`）与 SQLite 路径；日志只记录模型名
/// 或禁用原因，不记录 API key 或完整 Provider 配置。返回值可用于测试与运维观测。
pub async fn serve_with_shutdown<F>(
    options: &ServerOptions,
    shutdown: F,
) -> Result<ServeReport, CliError>
where
    F: Future<Output = ()> + Send + 'static,
{
    let gateway = bind(options).await?;
    let local_addr = gateway.local_addr();
    let database_path = gateway.database_path().to_path_buf();
    let web_dir = gateway.web_dir().map(Path::to_path_buf);
    let agent_enabled = gateway.agent_enabled();
    let workspace_dir = gateway.workspace_dir().map(Path::to_path_buf);
    let workspace_tools_enabled = gateway.workspace_tools_enabled();
    info!(
        %local_addr,
        data_dir = %options.data_dir.display(),
        workspace = workspace_dir.as_ref().map(|path| path.display().to_string()).as_deref().unwrap_or("-"),
        database = %database_path.display(),
        web_dir = web_dir.as_ref().map(|path| path.display().to_string()).as_deref().unwrap_or("-"),
        agent_enabled,
        workspace_tools_enabled,
        "chiron gateway listening"
    );
    gateway.serve(shutdown).await?;
    info!(
        %local_addr,
        data_dir = %options.data_dir.display(),
        workspace = workspace_dir.as_ref().map(|path| path.display().to_string()).as_deref().unwrap_or("-"),
        database = %database_path.display(),
        web_dir = web_dir.as_ref().map(|path| path.display().to_string()).as_deref().unwrap_or("-"),
        workspace_tools_enabled,
        "chiron gateway stopped"
    );
    Ok(ServeReport {
        local_addr,
        database_path,
        web_dir,
        agent_enabled,
    })
}

/// 二进制 `serve` 入口：读取 OpenAI 环境变量（缺失/非法只禁用 Agent），运行到 Ctrl-C。
pub async fn serve(options: &ServeOptions) -> Result<ServeReport, CliError> {
    let agent = load_agent_mode();
    let server_options = ServerOptions::from_serve(options, agent);
    serve_with_shutdown(&server_options, ctrl_c()).await
}

fn serve_result(result: Result<(), std::io::Error>) -> Result<(), CliError> {
    result.map_err(|error| CliError::runtime(format!("gateway server error: {error}")))
}

/// 等待 Ctrl-C；信号注册失败时记录告警并继续运行（不触发关闭）。
async fn ctrl_c() {
    match tokio::signal::ctrl_c().await {
        Ok(()) => info!("received ctrl-c, shutting down gracefully"),
        Err(error) => {
            warn!(%error, "failed to listen for ctrl-c; the server keeps running until the process is terminated");
            std::future::pending::<()>().await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loopback_addresses_are_always_allowed() {
        for bind in [
            "127.0.0.1:8080",
            "127.0.0.2:1",
            "[::1]:8080",
            "[::ffff:127.0.0.1]:8080",
        ] {
            let addr: SocketAddr = bind.parse().expect("loopback address");
            assert!(validate_bind(addr, false).is_ok(), "{bind} must be allowed");
            assert!(validate_bind(addr, true).is_ok(), "{bind} must be allowed");
        }
    }

    #[test]
    fn non_loopback_addresses_require_explicit_opt_in() {
        for bind in [
            "0.0.0.0:8080",
            "[::]:8080",
            "192.168.1.20:8080",
            "8.8.8.8:80",
            "0.0.0.0:0",
        ] {
            let addr: SocketAddr = bind.parse().expect("non-loopback address");
            let error = validate_bind(addr, false).expect_err("must be refused by default");
            assert!(matches!(error, CliError::Usage(_)));
            assert_eq!(error.exit_code(), crate::EXIT_USAGE);
            let message = error.to_string();
            assert!(message.contains("non-loopback"), "{bind}: {message}");
            assert!(
                message.contains("--allow-non-loopback"),
                "{bind}: {message}"
            );
            assert!(
                validate_bind(addr, true).is_ok(),
                "{bind} must be allowed with the explicit opt-in"
            );
        }
    }

    #[test]
    fn gateway_env_overrides_are_applied_or_rejected_clearly() {
        let options = ServerOptions {
            data_dir: PathBuf::from("data"),
            config: None,
            workspace: None,
            web_dir: None,
            bind: "127.0.0.1:8080".parse().expect("bind"),
            allow_non_loopback: false,
            agent: AgentMode::Disabled("test".to_owned()),
        };
        let config = resolve_config_with(&options, |key| {
            (key == chiron_gateway::config::ENV_LOCAL_BOOTSTRAP).then(|| "false".to_owned())
        })
        .expect("env override");
        assert!(
            !config.local_bootstrap,
            "CHIRON_GATEWAY_LOCAL_BOOTSTRAP=false must be applied"
        );

        let error = resolve_config_with(&options, |key| {
            (key == "CHIRON_GATEWAY_SESSIONS_PATH").then(|| "/renamed".to_owned())
        })
        .expect_err("removed route path env must be rejected");
        let message = error.to_string();
        assert!(message.contains("no longer supported"), "{message}");
        assert!(
            message.contains("CHIRON_GATEWAY_SESSIONS_PATH"),
            "{message}"
        );

        let error = resolve_config_with(&options, |key| {
            (key == chiron_gateway::config::ENV_BIND_ADDR).then(|| "127.0.0.1:9000".to_owned())
        })
        .expect_err("bind env must be rejected by the CLI");
        assert!(error.to_string().contains("--bind"), "{error}");
    }
}
