//! Admin 系统 / 诊断 / 监控 / 服务只读接口。
//!
//! 本切片只读，不写数据库、不改设置、不探测外部网络：
//! - `GET /v1/admin/system`：真实编译版本、API 版本、当前租户/角色、运行后端（SQLite 或内存）、
//!   启动时间/运行时长，以及由 `AppState` 真实 getter 得到的注入能力 flags；
//! - `GET /v1/admin/diagnostics`：真实 schema 版本、数据库文件/页面/完整性、租户级表计数、
//!   workspace / media 目录的有界文件统计、运行时设置摘要（只暴露键名与计数，不暴露值）；
//! - `GET /v1/admin/diagnostics/summary`：按主题聚合的检查项（数据库、设置、工作区、媒体、
//!   Agent、知识库、MCP）；
//! - `GET /v1/admin/monitor/overview`：进程启动/运行时长、真实回合数与数据库计数；本进程
//!   没有请求计数、CPU、内存指标，明确返回 `available: false` 与原因，不返回估算数字；
//! - `GET /v1/admin/service`：监听地址、协议、TLS 终止配置与各注入服务状态；
//! - `GET /v1/admin/database/status`：数据库健康查询、schema、文件/页面统计与租户级表计数。
//!
//! 权限：全部要求 `admin:read`（owner/admin）。未认证 401、member/readonly 403；API Key
//! 不允许携带任何管理类 scope，因此即使属于 owner 也返回 403。数据库相关接口在未注入
//! SQLite 存储时返回 503 `service_unavailable`；存储查询失败返回 500 `internal_error`，
//! 响应只含固定 code/message，不包含 SQL、数据库路径或底层错误文本。
//!
//! 数据来源：版本来自编译期 `CARGO_PKG_VERSION`；运行时间来自 `AppState` 构造时记录的
//! 单调时钟与 Unix 毫秒；能力 flags 来自 `AppState` 的存储/服务 getter；数据库与表计数来自
//! `chiron-store` 的只读诊断快照（单连接锁内 `SELECT` / `PRAGMA`）；workspace / media 统计
//! 来自部署注入的目录，按条目数上限扫描且不跟随符号链接。workspace / media 的文件统计是
//! 部署级共享根目录的统计（不按租户拆分）；租户级媒体资产数见 `database.counts.mediaAssets`。

use std::path::Path;

use axum::extract::{Request, State};
use axum::http::StatusCode;
use axum::response::Response;
use chiron_store::{DatabaseDiagnostics, StoreDiagnostics, TenantTableCounts};
use serde::Serialize;

use crate::AppState;
use crate::auth::AuthUser;
use crate::config::ERROR_CODE_AGENT_UNAVAILABLE;
use crate::error::error_response;
use crate::rbac;
use crate::router::{internal_error, require_permission, success_json};
use crate::settings::RuntimeSettingsView;

/// 系统信息路径。
pub const ADMIN_SYSTEM_PATH: &str = "/v1/admin/system";
/// 诊断详情路径。
pub const ADMIN_DIAGNOSTICS_PATH: &str = "/v1/admin/diagnostics";
/// 诊断聚合摘要路径。
pub const ADMIN_DIAGNOSTICS_SUMMARY_PATH: &str = "/v1/admin/diagnostics/summary";
/// 监控概览路径。
pub const ADMIN_MONITOR_OVERVIEW_PATH: &str = "/v1/admin/monitor/overview";
/// 服务状态路径。
pub const ADMIN_SERVICE_PATH: &str = "/v1/admin/service";
/// 数据库状态路径。
pub const ADMIN_DATABASE_STATUS_PATH: &str = "/v1/admin/database/status";

/// 当前 Admin API 的协议版本。
pub const ADMIN_SYSTEM_API_VERSION: &str = "v1";
/// 本进程实际提供的传输协议（TLS 终止不在网关进程内配置）。
pub const ADMIN_SYSTEM_PROTOCOL: &str = "http";
/// 目录统计的最大条目数（文件 + 目录 + 符号链接）；超过即标记 `truncated`。
pub const ADMIN_SYSTEM_STORAGE_SCAN_MAX_ENTRIES: u64 = 10_000;
/// 503 错误码：数据库 / 诊断存储不可用（沿用网关既有 `service_unavailable`）。
pub const ERROR_CODE_SYSTEM_UNAVAILABLE: &str = ERROR_CODE_AGENT_UNAVAILABLE;
/// 503 文案：SQLite 存储未注入。
pub const ERROR_MESSAGE_SYSTEM_STORE_UNAVAILABLE: &str =
    "system diagnostics storage is unavailable";

fn store_unavailable() -> Response {
    error_response(
        StatusCode::SERVICE_UNAVAILABLE,
        ERROR_CODE_SYSTEM_UNAVAILABLE,
        ERROR_MESSAGE_SYSTEM_STORE_UNAVAILABLE,
    )
}

fn unavailable_metric(reason: &'static str) -> UnavailableMetricView {
    UnavailableMetricView {
        available: false,
        reason,
    }
}

// ---------------------------------------------------------------------------
// 响应视图
// ---------------------------------------------------------------------------

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct SystemInfoView {
    service: ServiceIdentityView,
    versions: VersionsView,
    tenant: TenantView,
    runtime: RuntimeView,
    capabilities: CapabilitiesView,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct ServiceIdentityView {
    name: &'static str,
    version: &'static str,
    api_version: &'static str,
    protocol_version: &'static str,
    protocol: &'static str,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct VersionsView {
    gateway: &'static str,
    store: &'static str,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct TenantView {
    id: i64,
    role: String,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct RuntimeView {
    backend: &'static str,
    persistent: bool,
    sqlite: bool,
    database_available: bool,
    started_at: i64,
    uptime_seconds: u64,
}

/// 由真实 getter 得到的能力 flags；`false` 表示该能力未注入，而不是推断/演示值。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct CapabilitiesView {
    agent: bool,
    provider: bool,
    workspace: bool,
    knowledge: bool,
    media: bool,
    mcp: bool,
    skills: bool,
    agent_profiles: bool,
    memory: bool,
    notifications: bool,
    attachments: bool,
    api_keys: bool,
    usage: bool,
    two_factor: bool,
    model_providers: bool,
    plugin_preferences: bool,
    market: bool,
    admin: bool,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct ServiceView {
    listen_address: String,
    bind_address: String,
    port: u16,
    protocol: &'static str,
    api_version: &'static str,
    protocol_version: &'static str,
    tls: TlsView,
    runtime: RuntimeView,
    capabilities: CapabilitiesView,
    injected: InjectedServicesView,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct TlsView {
    configured: bool,
    termination: &'static str,
    note: &'static str,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct InjectedServicesView {
    auth: bool,
    sessions: bool,
    preferences: bool,
    runtime_settings: bool,
    usage: bool,
    notifications: bool,
    memory: bool,
    knowledge: bool,
    skills: bool,
    agents: bool,
    admin: bool,
    api_keys: bool,
    media: bool,
    attachments: bool,
    plugin_preferences: bool,
    model_providers: bool,
    mcp: bool,
    two_factor: bool,
    workspace: bool,
    agent: bool,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct DiagnosticsView {
    generated_at: i64,
    tenant_id: i64,
    database: DatabaseView,
    workspace: StorageStatsView,
    media: StorageStatsView,
    settings: SettingsSummaryView,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct DatabaseView {
    engine: &'static str,
    connected: bool,
    schema_version: u32,
    expected_schema_version: u32,
    schema_matches: bool,
    health_query_ok: bool,
    integrity: IntegrityView,
    file: DatabaseFileView,
    counts: TableCountsView,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct IntegrityView {
    check: &'static str,
    ok: bool,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct DatabaseFileView {
    file_bytes: Option<u64>,
    page_count: u64,
    page_size: u64,
    freelist_pages: u64,
    journal_mode: String,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct TableCountsView {
    users: u64,
    sessions: u64,
    messages: u64,
    turns: u64,
    run_events: u64,
    notifications: u64,
    memories: u64,
    knowledge_bases: u64,
    knowledge_documents: u64,
    knowledge_chunks: u64,
    ingest_jobs: u64,
    media_assets: u64,
    attachments: u64,
    agents: u64,
    skills: u64,
    tool_preferences: u64,
    mcp_servers: u64,
    api_keys: u64,
    audit_events: u64,
    devices: u64,
    user_preferences: u64,
    turn_approvals: u64,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct StorageStatsView {
    configured: bool,
    available: bool,
    readable: bool,
    file_count: u64,
    total_bytes: u64,
    scanned_entries: u64,
    max_entries: u64,
    truncated: bool,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct SettingsSummaryView {
    schema_version: u32,
    total_keys: usize,
    keys: Vec<&'static str>,
    requires_restart_count: usize,
    restart_pending_count: usize,
    restart_pending_keys: Vec<&'static str>,
    sources: SettingSourcesView,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct SettingSourcesView {
    default_source: usize,
    config_source: usize,
    database_source: usize,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct DiagnosticsSummaryView {
    generated_at: i64,
    tenant_id: i64,
    database: DatabaseView,
    workspace: StorageStatsView,
    media: StorageStatsView,
    settings: SettingsSummaryView,
    status: &'static str,
    counts: CheckCountsView,
    checks: Vec<CheckView>,
}

#[derive(Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
struct CheckCountsView {
    ok: usize,
    warn: usize,
    error: usize,
    unknown: usize,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct CheckView {
    id: &'static str,
    title: &'static str,
    status: &'static str,
    detail: String,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct MonitorOverviewView {
    generated_at: i64,
    tenant_id: i64,
    process: ProcessView,
    requests: UnavailableMetricView,
    queues: UnavailableMetricView,
    turns: TurnCountView,
    resources: ResourceAvailabilityView,
    database: MonitorDatabaseView,
    notes: Vec<&'static str>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct ProcessView {
    started_at: i64,
    uptime_seconds: u64,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct UnavailableMetricView {
    available: bool,
    reason: &'static str,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct TurnCountView {
    available: bool,
    total: u64,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct ResourceAvailabilityView {
    cpu: UnavailableMetricView,
    memory: UnavailableMetricView,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct MonitorDatabaseView {
    available: bool,
    schema_version: u32,
    schema_matches: bool,
    integrity_ok: bool,
    counts: TableCountsView,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct DatabaseStatusView {
    generated_at: i64,
    tenant_id: i64,
    database: DatabaseView,
}

// ---------------------------------------------------------------------------
// 视图构造
// ---------------------------------------------------------------------------

fn capabilities_view(state: &AppState) -> CapabilitiesView {
    CapabilitiesView {
        agent: state.has_agent(),
        provider: crate::runtime_provider_available(state),
        workspace: state.workspace().is_some(),
        knowledge: state.knowledge_store().is_some(),
        media: state.media_store().is_some(),
        mcp: state.mcp_server_store().is_some(),
        skills: state.skills_store().is_some(),
        agent_profiles: state.agents_store().is_some(),
        memory: state.memory_store().is_some(),
        notifications: state.notifications_store().is_some(),
        attachments: state.attachment_store().is_some(),
        api_keys: state.api_key_store().is_some(),
        usage: state.usage_store().is_some(),
        two_factor: state.two_factor().is_some(),
        model_providers: state.model_provider_store().is_some(),
        plugin_preferences: state.plugin_preferences_store().is_some(),
        market: state
            .config()
            .market_index
            .as_ref()
            .is_some_and(|path| path.is_file()),
        admin: state.admin_store().is_some(),
    }
}

fn injected_services_view(state: &AppState) -> InjectedServicesView {
    InjectedServicesView {
        auth: true,
        sessions: true,
        preferences: true,
        runtime_settings: true,
        usage: state.usage_store().is_some(),
        notifications: state.notifications_store().is_some(),
        memory: state.memory_store().is_some(),
        knowledge: state.knowledge_store().is_some(),
        skills: state.skills_store().is_some(),
        agents: state.agents_store().is_some(),
        admin: state.admin_store().is_some(),
        api_keys: state.api_key_store().is_some(),
        media: state.media_store().is_some(),
        attachments: state.attachment_store().is_some(),
        plugin_preferences: state.plugin_preferences_store().is_some(),
        model_providers: state.model_provider_store().is_some(),
        mcp: state.mcp_server_store().is_some(),
        two_factor: state.two_factor().is_some(),
        workspace: state.workspace().is_some(),
        agent: state.has_agent(),
    }
}

fn runtime_view(state: &AppState) -> RuntimeView {
    let sqlite = state.is_sqlite_backed();
    RuntimeView {
        backend: if sqlite { "sqlite" } else { "memory" },
        persistent: sqlite,
        sqlite,
        database_available: state.settings_store().is_some(),
        started_at: state.started_at_unix_ms(),
        uptime_seconds: state.uptime().as_secs(),
    }
}

fn system_info(state: &AppState, user: &AuthUser) -> SystemInfoView {
    SystemInfoView {
        service: ServiceIdentityView {
            name: "chiron-gateway",
            version: env!("CARGO_PKG_VERSION"),
            api_version: ADMIN_SYSTEM_API_VERSION,
            protocol_version: ADMIN_SYSTEM_API_VERSION,
            protocol: ADMIN_SYSTEM_PROTOCOL,
        },
        versions: VersionsView {
            gateway: env!("CARGO_PKG_VERSION"),
            store: chiron_store::STORE_VERSION,
        },
        tenant: TenantView {
            id: user.tenant_id,
            role: user.role.clone(),
        },
        runtime: runtime_view(state),
        capabilities: capabilities_view(state),
    }
}

fn service_view(state: &AppState) -> ServiceView {
    let bind_addr = state.config().bind_addr;
    ServiceView {
        listen_address: bind_addr.to_string(),
        bind_address: bind_addr.ip().to_string(),
        port: bind_addr.port(),
        protocol: ADMIN_SYSTEM_PROTOCOL,
        api_version: ADMIN_SYSTEM_API_VERSION,
        protocol_version: ADMIN_SYSTEM_API_VERSION,
        tls: TlsView {
            configured: false,
            termination: "none",
            note: "gateway serves plain HTTP; TLS termination is not configured in this process",
        },
        runtime: runtime_view(state),
        capabilities: capabilities_view(state),
        injected: injected_services_view(state),
    }
}

fn table_counts_view(counts: &TenantTableCounts) -> TableCountsView {
    TableCountsView {
        users: counts.users,
        sessions: counts.sessions,
        messages: counts.messages,
        turns: counts.turns,
        run_events: counts.run_events,
        notifications: counts.notifications,
        memories: counts.memories,
        knowledge_bases: counts.knowledge_bases,
        knowledge_documents: counts.knowledge_documents,
        knowledge_chunks: counts.knowledge_chunks,
        ingest_jobs: counts.ingest_jobs,
        media_assets: counts.media_assets,
        attachments: counts.attachments,
        agents: counts.agents,
        skills: counts.skills,
        tool_preferences: counts.tool_preferences,
        mcp_servers: counts.mcp_servers,
        api_keys: counts.api_keys,
        audit_events: counts.audit_events,
        devices: counts.devices,
        user_preferences: counts.user_preferences,
        turn_approvals: counts.turn_approvals,
    }
}

fn database_view(snapshot: &StoreDiagnostics) -> DatabaseView {
    let database: &DatabaseDiagnostics = &snapshot.database;
    DatabaseView {
        engine: "sqlite",
        connected: true,
        schema_version: snapshot.schema_version,
        expected_schema_version: chiron_store::SCHEMA_VERSION,
        schema_matches: snapshot.schema_version == chiron_store::SCHEMA_VERSION,
        health_query_ok: database.health_query_ok,
        integrity: IntegrityView {
            check: "quick_check",
            ok: database.quick_check_ok,
        },
        file: DatabaseFileView {
            file_bytes: database.file_bytes,
            page_count: database.page_count,
            page_size: database.page_size,
            freelist_pages: database.freelist_count,
            journal_mode: database.journal_mode.clone(),
        },
        counts: table_counts_view(&snapshot.tenant.counts),
    }
}

/// 对部署目录做有界只读扫描：不跟随符号链接，只统计普通文件。
fn storage_stats(root: Option<&Path>, available: bool) -> StorageStatsView {
    let Some(root) = root else {
        return StorageStatsView {
            configured: false,
            available,
            readable: false,
            file_count: 0,
            total_bytes: 0,
            scanned_entries: 0,
            max_entries: ADMIN_SYSTEM_STORAGE_SCAN_MAX_ENTRIES,
            truncated: false,
        };
    };
    let readable = std::fs::read_dir(root).is_ok();
    if !readable {
        return StorageStatsView {
            configured: true,
            available,
            readable: false,
            file_count: 0,
            total_bytes: 0,
            scanned_entries: 0,
            max_entries: ADMIN_SYSTEM_STORAGE_SCAN_MAX_ENTRIES,
            truncated: true,
        };
    }

    let mut file_count = 0u64;
    let mut total_bytes = 0u64;
    let mut scanned_entries = 0u64;
    let mut truncated = false;
    let mut stack = vec![root.to_path_buf()];
    'walk: while let Some(directory) = stack.pop() {
        let entries = match std::fs::read_dir(&directory) {
            Ok(entries) => entries,
            Err(_) => {
                truncated = true;
                continue;
            }
        };
        for entry in entries {
            if scanned_entries >= ADMIN_SYSTEM_STORAGE_SCAN_MAX_ENTRIES {
                truncated = true;
                break 'walk;
            }
            let Ok(entry) = entry else {
                truncated = true;
                continue;
            };
            scanned_entries = scanned_entries.saturating_add(1);
            let path = entry.path();
            let metadata = match std::fs::symlink_metadata(&path) {
                Ok(metadata) => metadata,
                Err(_) => {
                    truncated = true;
                    continue;
                }
            };
            let file_type = metadata.file_type();
            if file_type.is_symlink() {
                // 不跟随符号链接：既避免逃出配置根目录，也避免目录环。
                continue;
            }
            if file_type.is_dir() {
                stack.push(path);
            } else if file_type.is_file() {
                file_count = file_count.saturating_add(1);
                total_bytes = total_bytes.saturating_add(metadata.len());
            }
        }
    }

    StorageStatsView {
        configured: true,
        available,
        readable: true,
        file_count,
        total_bytes,
        scanned_entries,
        max_entries: ADMIN_SYSTEM_STORAGE_SCAN_MAX_ENTRIES,
        truncated,
    }
}

fn settings_summary(state: &AppState) -> Option<SettingsSummaryView> {
    let view: RuntimeSettingsView = state.runtime_settings().read().ok()?.view_all();
    let mut sources = SettingSourcesView {
        default_source: 0,
        config_source: 0,
        database_source: 0,
    };
    let mut requires_restart_count = 0usize;
    let mut restart_pending_count = 0usize;
    let mut keys = Vec::with_capacity(view.settings.len());
    let mut restart_pending_keys = Vec::new();
    for setting in &view.settings {
        keys.push(setting.key);
        match setting.source {
            "default" => sources.default_source += 1,
            "config" => sources.config_source += 1,
            "database" => sources.database_source += 1,
            _ => {}
        }
        if setting.requires_restart {
            requires_restart_count += 1;
        }
        if setting.restart_pending {
            restart_pending_count += 1;
            restart_pending_keys.push(setting.key);
        }
    }
    Some(SettingsSummaryView {
        schema_version: view.schema_version,
        total_keys: view.settings.len(),
        keys,
        requires_restart_count,
        restart_pending_count,
        restart_pending_keys,
        sources,
    })
}

// ---------------------------------------------------------------------------
// 处理器
// ---------------------------------------------------------------------------

/// `GET /v1/admin/system`：真实运行信息与注入能力 flags（需要 `admin:read`）。
pub(crate) async fn read_admin_system(State(state): State<AppState>, request: Request) -> Response {
    let user = match require_permission(&state, request.headers(), rbac::PERM_ADMIN_READ) {
        Ok(user) => user,
        Err(response) => return response,
    };
    success_json(StatusCode::OK, system_info(&state, &user))
}

/// `GET /v1/admin/service`：监听事实、TLS 配置与注入服务状态（需要 `admin:read`）。
pub(crate) async fn read_admin_service(
    State(state): State<AppState>,
    request: Request,
) -> Response {
    if let Err(response) = require_permission(&state, request.headers(), rbac::PERM_ADMIN_READ) {
        return response;
    }
    success_json(StatusCode::OK, service_view(&state))
}

/// `GET /v1/admin/database/status`：数据库健康、schema、文件/页面与租户级表计数。
pub(crate) async fn read_admin_database_status(
    State(state): State<AppState>,
    request: Request,
) -> Response {
    let user = match require_permission(&state, request.headers(), rbac::PERM_ADMIN_READ) {
        Ok(user) => user,
        Err(response) => return response,
    };
    let Some(store) = state.settings_store() else {
        return store_unavailable();
    };
    let snapshot = match store.diagnostics(user.tenant_id) {
        Ok(snapshot) => snapshot,
        Err(_) => return internal_error(),
    };
    success_json(
        StatusCode::OK,
        DatabaseStatusView {
            generated_at: chiron_store::now_ms(),
            tenant_id: user.tenant_id,
            database: database_view(&snapshot),
        },
    )
}

/// `GET /v1/admin/diagnostics`：数据库、目录统计与运行时设置摘要。
pub(crate) async fn read_admin_diagnostics(
    State(state): State<AppState>,
    request: Request,
) -> Response {
    let user = match require_permission(&state, request.headers(), rbac::PERM_ADMIN_READ) {
        Ok(user) => user,
        Err(response) => return response,
    };
    let Some(store) = state.settings_store() else {
        return store_unavailable();
    };
    let snapshot = match store.diagnostics(user.tenant_id) {
        Ok(snapshot) => snapshot,
        Err(_) => return internal_error(),
    };
    let Some(settings) = settings_summary(&state) else {
        return internal_error();
    };
    let workspace = storage_stats(
        state.workspace().map(|workspace| workspace.root()),
        state.workspace().is_some(),
    );
    let media = storage_stats(
        state.config().media_root.as_deref(),
        state.media_store().is_some(),
    );
    success_json(
        StatusCode::OK,
        DiagnosticsView {
            generated_at: chiron_store::now_ms(),
            tenant_id: user.tenant_id,
            database: database_view(&snapshot),
            workspace,
            media,
            settings,
        },
    )
}

/// `GET /v1/admin/diagnostics/summary`：按主题聚合的真实检查项。
pub(crate) async fn read_admin_diagnostics_summary(
    State(state): State<AppState>,
    request: Request,
) -> Response {
    let user = match require_permission(&state, request.headers(), rbac::PERM_ADMIN_READ) {
        Ok(user) => user,
        Err(response) => return response,
    };
    let Some(store) = state.settings_store() else {
        return store_unavailable();
    };
    let snapshot = match store.diagnostics(user.tenant_id) {
        Ok(snapshot) => snapshot,
        Err(_) => return internal_error(),
    };
    let Some(settings) = settings_summary(&state) else {
        return internal_error();
    };
    let workspace = storage_stats(
        state.workspace().map(|workspace| workspace.root()),
        state.workspace().is_some(),
    );
    let media = storage_stats(
        state.config().media_root.as_deref(),
        state.media_store().is_some(),
    );

    let mut checks = Vec::new();

    let database = &snapshot.database;
    let schema_matches = snapshot.schema_version == chiron_store::SCHEMA_VERSION;
    let database_status = if schema_matches && database.quick_check_ok && database.health_query_ok {
        "ok"
    } else {
        "error"
    };
    let mut database_detail = if schema_matches {
        format!(
            "schema v{} matches expected v{}",
            snapshot.schema_version,
            chiron_store::SCHEMA_VERSION
        )
    } else {
        format!(
            "schema v{} does not match expected v{}",
            snapshot.schema_version,
            chiron_store::SCHEMA_VERSION
        )
    };
    database_detail.push_str(if database.quick_check_ok {
        "; quick_check ok"
    } else {
        "; quick_check reported an integrity problem"
    });
    database_detail.push_str(if database.health_query_ok {
        "; health query ok"
    } else {
        "; health query failed"
    });
    checks.push(CheckView {
        id: "database",
        title: "Database",
        status: database_status,
        detail: database_detail,
    });

    let (settings_status, settings_detail) = if settings.restart_pending_count == 0 {
        ("ok", "all runtime settings are effective".to_owned())
    } else {
        (
            "warn",
            format!(
                "{} runtime setting(s) require a restart",
                settings.restart_pending_count
            ),
        )
    };
    checks.push(CheckView {
        id: "settings",
        title: "Runtime settings",
        status: settings_status,
        detail: settings_detail,
    });

    let (workspace_status, workspace_detail) = if !workspace.configured {
        ("unknown", "workspace is not configured".to_owned())
    } else if !workspace.readable {
        (
            "warn",
            "workspace is configured but its root is not readable".to_owned(),
        )
    } else if workspace.truncated {
        (
            "warn",
            format!(
                "workspace scan was truncated at {} entries",
                workspace.max_entries
            ),
        )
    } else {
        (
            "ok",
            format!(
                "workspace is configured; {} file(s), {} byte(s)",
                workspace.file_count, workspace.total_bytes
            ),
        )
    };
    checks.push(CheckView {
        id: "workspace",
        title: "Workspace",
        status: workspace_status,
        detail: workspace_detail,
    });

    let (media_status, media_detail) = if !media.configured {
        ("unknown", "media root is not configured".to_owned())
    } else if !media.available {
        (
            "error",
            "media root is configured but the media store is unavailable".to_owned(),
        )
    } else if !media.readable {
        (
            "warn",
            "media root is configured but is not readable".to_owned(),
        )
    } else if media.truncated {
        (
            "warn",
            format!(
                "media root scan was truncated at {} entries",
                media.max_entries
            ),
        )
    } else {
        (
            "ok",
            format!(
                "media root is configured; {} file(s), {} byte(s)",
                media.file_count, media.total_bytes
            ),
        )
    };
    checks.push(CheckView {
        id: "media",
        title: "Media",
        status: media_status,
        detail: media_detail,
    });

    let capabilities = capabilities_view(&state);
    let (agent_status, agent_detail) = if capabilities.agent && capabilities.provider {
        ("ok", "agent runtime and provider are available".to_owned())
    } else if capabilities.agent {
        (
            "warn",
            "agent runtime is injected but no provider is available".to_owned(),
        )
    } else {
        ("unknown", "agent runtime is not injected".to_owned())
    };
    checks.push(CheckView {
        id: "agent",
        title: "Agent runtime",
        status: agent_status,
        detail: agent_detail,
    });

    checks.push(CheckView {
        id: "knowledge",
        title: "Knowledge",
        status: if capabilities.knowledge {
            "ok"
        } else {
            "unknown"
        },
        detail: if capabilities.knowledge {
            "knowledge store is available".to_owned()
        } else {
            "knowledge store is not configured".to_owned()
        },
    });

    checks.push(CheckView {
        id: "mcp",
        title: "MCP",
        status: if capabilities.mcp { "ok" } else { "unknown" },
        detail: if capabilities.mcp {
            "MCP server store is available".to_owned()
        } else {
            "MCP server store is not configured".to_owned()
        },
    });

    let mut counts = CheckCountsView::default();
    for check in &checks {
        match check.status {
            "ok" => counts.ok += 1,
            "warn" => counts.warn += 1,
            "error" => counts.error += 1,
            _ => counts.unknown += 1,
        }
    }
    let status = if counts.error > 0 {
        "error"
    } else if counts.warn > 0 {
        "warn"
    } else if counts.ok > 0 {
        "ok"
    } else {
        "unknown"
    };
    success_json(
        StatusCode::OK,
        DiagnosticsSummaryView {
            generated_at: chiron_store::now_ms(),
            tenant_id: user.tenant_id,
            database: database_view(&snapshot),
            workspace,
            media,
            settings,
            status,
            counts,
            checks,
        },
    )
}

/// `GET /v1/admin/monitor/overview`：真实进程时间、回合数与数据库计数；未采集项明确标记。
pub(crate) async fn read_admin_monitor_overview(
    State(state): State<AppState>,
    request: Request,
) -> Response {
    let user = match require_permission(&state, request.headers(), rbac::PERM_ADMIN_READ) {
        Ok(user) => user,
        Err(response) => return response,
    };
    let Some(store) = state.settings_store() else {
        return store_unavailable();
    };
    let snapshot = match store.diagnostics(user.tenant_id) {
        Ok(snapshot) => snapshot,
        Err(_) => return internal_error(),
    };
    success_json(
        StatusCode::OK,
        MonitorOverviewView {
            generated_at: chiron_store::now_ms(),
            tenant_id: user.tenant_id,
            process: ProcessView {
                started_at: state.started_at_unix_ms(),
                uptime_seconds: state.uptime().as_secs(),
            },
            requests: unavailable_metric(
                "request counters and RPS are not collected by this build",
            ),
            queues: unavailable_metric("queue metrics are not collected by this build"),
            turns: TurnCountView {
                available: true,
                total: snapshot.tenant.counts.turns,
            },
            resources: ResourceAvailabilityView {
                cpu: unavailable_metric("CPU usage is not collected by this build"),
                memory: unavailable_metric("memory usage is not collected by this build"),
            },
            database: MonitorDatabaseView {
                available: true,
                schema_version: snapshot.schema_version,
                schema_matches: snapshot.schema_version == chiron_store::SCHEMA_VERSION,
                integrity_ok: snapshot.database.quick_check_ok,
                counts: table_counts_view(&snapshot.tenant.counts),
            },
            notes: vec![
                "Only values marked available are collected from real runtime or database sources.",
                "No synthetic or estimated request, CPU, memory, or queue metrics are returned.",
            ],
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn storage_stats_marks_missing_roots_as_not_configured() {
        let stats = storage_stats(None, false);
        assert!(!stats.configured);
        assert!(!stats.available);
        assert!(!stats.readable);
        assert_eq!(stats.file_count, 0);
        assert_eq!(stats.total_bytes, 0);
        assert!(!stats.truncated);

        let stats = storage_stats(None, true);
        assert!(!stats.configured);
        assert!(stats.available);
        assert!(!stats.readable);
        assert!(!stats.truncated);
    }
}
