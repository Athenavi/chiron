//! 路由装配与各接口处理器。
//!
//! 路由表（路径可配置，默认值见 [`crate::config`]）：
//! - `GET {health_path}`：健康检查；
//! - `GET|POST|DELETE {auth_session_path}`：会话读取 / 签发 / 登出；
//! - `PATCH /v1/auth/profile`：已登录用户只修改自己的显示名（请求体 `{"name":"..."}`）；
//!   成功返回更新后的用户；未认证 401、显示名非法 400、存储失败 500；
//! - `POST /v1/auth/password`：已登录用户自助改密（`old_password` / `new_password`）；已有口令
//!   必须校验当前口令，新口令须满足既有 8–128 字节与大小写/数字/特殊字符策略；成功时吊销
//!   该用户其他会话令牌并保留当前 Bearer 令牌；401/400/500 语义见处理器文档；
//! - `GET|POST {sessions_path}`：会话列表（`limit` / `offset` 分页）与创建，需要 Bearer 令牌
//!   与 `chat:read` / `chat:write` 权限；只读写当前 `AuthUser` 的 `id` + `tenant_id` 范围内的会话；
//! - `GET|DELETE {sessions_path}/{id}`：会话详情与删除，权限要求同上；
//! - `PATCH {sessions_path}/{id}`：重命名会话，请求体只接受 `{"title":"..."}`；空白、缺失或
//!   超过 200 字符的标题 400，未知或他人会话 404，成功 200 返回更新后的会话记录；
//! - `GET {preferences_path}` / `PUT {preferences_path}`：读取 / 覆盖保存当前认证用户 + 租户的
//!   UI 偏好（`theme` / `language`）；读取需要 `chat:read`、保存需要 `chat:write`；没有保存过
//!   时返回默认偏好（Chiron Dark + zh-CN）；未知字段、缺失字段、非法值 400，未认证 401，
//!   存储失败 500；持久化实现与全局 `settings` 表分开（见 [`crate::preferences`]）；
//! - `GET {usage_path}`：读取当前认证用户 + 租户的真实 turn token 用量；可选 `from` / `to`
//!   查询参数为 Unix 毫秒（`[from, to)`，边界都是可选的）；需要 `chat:read` 权限；非法/反向
//!   范围 400，未认证 401，无权限 403，存储未注入/失败 500；没有数据时返回全 0 与空数组；
//! - `GET|POST {sessions_path}/{id}/messages`：按 `seq` 升序列出会话消息 / 追加一条
//!   `role=user` 消息，权限要求同上；空/非法/超长正文 400，未知或他人会话 404，存储不可用 500；
//! - `POST {sessions_path}/{id}/turns`：对会话已持久化的消息执行一个 Agent 回合（使用注入的
//!   Provider 与工具注册表）；请求体只接受 `{}`，需要 `chat:write`；成功 200（Provider 失败
//!   也是 200 + `failed` 回合），没有 `user` 消息 400，未知或他人会话 404，同一
//!   `(tenant, user, session)` 已有 active 回合 409 `turn_conflict`，未注入 Agent/Provider 503，
//!   存储故障 500；回合运行期间，运行事件逐条落库后立即以会话级作用域发布（SSE 可实时消费），
//!   HTTP 响应仍是阻塞式、在回合结束后返回；
//! - `POST {sessions_path}/{id}/approvals/{tool_call_id}`：交付一个工具审批决定
//!   （`approve` / `reject` / `edit`），请求体只接受 `decision`、可选 `arguments` 与可选
//!   `reason`；需要 `chat:write`；只有当前用户 + 租户 + 会话下的未决票据可决定，成功 200
//!   `{"accepted":true}`，已过期（等待超时/重启恢复）409 `approval_expired` 且不执行工具，
//!   其他（含已消费/不存在/不属于自己）一律 404，非法请求体 400；
//! - `GET {sessions_path}/{id}/pending-approvals`：列出当前用户/租户会话中真实的
//!   `waiting_approval` / `running` / `expired` 审批记录（含 tool_call 信息），需要 `chat:read`；
//!   会话不存在或属于他人 404；
//! - `POST {sessions_path}/{id}/cancel`：取消当前用户 + 租户 + 会话下的 active 回合（同一
//!   作用域同时最多一个）；
//!   请求体只接受 `{}`，需要 `chat:write`；有活动回合 200 `{"cancelled":true}`，否则 404；
//! - `GET {events_path}`：SSE 事件流，需要有效 Bearer 令牌与 `chat:read` 权限；只转发当前
//!   认证用户可见作用域的事件（同租户共享 / 本人 / 本人会话），可用可选 `?session_id=`
//!   把会话级事件收窄到单个会话。
//!
//! 事件作用域与可见性规则见 [`crate::events`]：不同租户或不同 owner 的事件不会进入当前
//! 用户的流；可选 `session_id` 只是本人事件内的收窄，不改变鉴权与可见性边界。
//!
//! SSE 鉴权只接受 `Authorization: Bearer` 头，**不**支持把令牌放进 URL query（避免令牌进入
//! 访问日志/历史记录）。浏览器原生 `EventSource` 无法设置该请求头，因此当前浏览器直连 SSE
//! 不可用；后续应由同源 `HttpOnly` Cookie 或 `fetch` 流式读取解决，而不是增加 query token。
//!
//! 安全相关中间件：
//! - [`RequestBodyLimitLayer`]：限制流式请求体大小；
//! - 中间件 `enforce_content_length`：在读体之前按 `Content-Length` 直接拒绝超大请求（413）；
//! - [`TimeoutLayer`]：限制普通有限响应的处理时长（**不**套在 SSE 长连接上，否则事件流会被
//!   切断；也不套在 `turns` 上，回合改由 `config.turn_timeout` 在内部取消并落库，避免连接
//!   超时被切断后留下 `running` 回合）；
//! - [`TraceLayer`]：只记录 method / path（不含请求头，因此不会打印 `Authorization`）与状态码、耗时；
//! - CORS：仅当 `config.cors_origins` 非空时才安装。
//!
//! 所有错误响应都只含 `success` / `code` / `error` / `message`，文案全部来自 [`crate::config`]
//! 的常量，不泄漏内部细节。

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::time::{Duration, Instant};

use axum::Json;
use axum::Router;
use axum::body::to_bytes;
use axum::extract::connect_info::{ConnectInfo, MockConnectInfo};
use axum::extract::{Path, Query, Request, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::sse::Sse;
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, patch, post, put};
use chiron_engine::{ApprovalArguments, ApprovalDecision};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use tower_http::cors::{AllowOrigin, CorsLayer};
use tower_http::limit::RequestBodyLimitLayer;
use tower_http::timeout::TimeoutLayer;
use tower_http::trace::TraceLayer;
use tracing::warn;

use crate::AppState;
use crate::agent::approvals_recovery::{
    ApprovalRouteOutcome, approval_expired, decide_persisted_approval,
};
use crate::agent::{TurnFailure, execute_turn};
use crate::attachments::AttachmentOutcome;
use crate::auth::{
    AuthUser, PasswordChangeOutcome, ProfileUpdateOutcome, normalize_profile_name,
    validate_new_password,
};
use crate::config::{
    AUTH_BEARER_SCHEME, DEFAULT_AUTH_SESSION_PATH, DEFAULT_EVENTS_PATH, DEFAULT_HEALTH_PATH,
    DEFAULT_KNOWLEDGE_PATH, DEFAULT_MODELS_PATH, DEFAULT_NOTIFICATIONS_PATH,
    DEFAULT_PREFERENCES_PATH, DEFAULT_SESSION_LIST_LIMIT, DEFAULT_SESSION_TITLE,
    DEFAULT_SESSIONS_PATH, DEFAULT_USAGE_PATH, DEFAULT_WORKSPACE_PATH,
    ERROR_CODE_AGENT_UNAVAILABLE, ERROR_CODE_BAD_REQUEST, ERROR_CODE_FORBIDDEN,
    ERROR_CODE_INTERNAL, ERROR_CODE_NOT_FOUND, ERROR_CODE_PAYLOAD_TOO_LARGE,
    ERROR_CODE_PROVIDER_UNAVAILABLE, ERROR_CODE_TOO_MANY_REQUESTS, ERROR_CODE_TURN_CONFLICT,
    ERROR_CODE_UNAUTHORIZED, ERROR_MESSAGE_AGENT_UNAVAILABLE, ERROR_MESSAGE_BAD_CONTENT_LENGTH,
    ERROR_MESSAGE_CREDENTIALS_REQUIRED, ERROR_MESSAGE_INSUFFICIENT_PERMISSIONS,
    ERROR_MESSAGE_INTERNAL, ERROR_MESSAGE_INVALID_CREDENTIALS,
    ERROR_MESSAGE_INVALID_MESSAGE_CONTENT, ERROR_MESSAGE_INVALID_NOTIFICATION_FILTER,
    ERROR_MESSAGE_INVALID_PAGINATION, ERROR_MESSAGE_INVALID_PREFERENCES,
    ERROR_MESSAGE_INVALID_REQUEST_BODY, ERROR_MESSAGE_INVALID_TITLE,
    ERROR_MESSAGE_INVALID_USAGE_RANGE, ERROR_MESSAGE_LOCAL_BOOTSTRAP_FORBIDDEN,
    ERROR_MESSAGE_NO_USER_MESSAGE, ERROR_MESSAGE_NOT_FOUND, ERROR_MESSAGE_PAYLOAD_TOO_LARGE,
    ERROR_MESSAGE_PROVIDER_UNAVAILABLE, ERROR_MESSAGE_TOO_MANY_REQUESTS,
    ERROR_MESSAGE_TURN_CONFLICT, ERROR_MESSAGE_UNAUTHORIZED, HEALTH_STATUS_OK,
    MAX_SESSION_LIST_LIMIT, MESSAGE_CONTENT_MAX_BYTES,
};
use crate::config::{
    ERROR_CODE_CURRENT_PASSWORD, ERROR_CODE_INVALID_PASSWORD, ERROR_CODE_INVALID_PROFILE,
    ERROR_CODE_PASSWORD_UNCHANGED, ERROR_MESSAGE_CURRENT_PASSWORD_INCORRECT,
    ERROR_MESSAGE_CURRENT_PASSWORD_REQUIRED, ERROR_MESSAGE_INVALID_PASSWORD,
    ERROR_MESSAGE_INVALID_PROFILE, ERROR_MESSAGE_PASSWORD_UNCHANGED,
};
use crate::error::error_response;
use crate::events::sse_stream;
use crate::login_rate_limit::LoginAttemptKey;
use crate::notifications::{
    DEFAULT_NOTIFICATION_LIST_LIMIT, MAX_NOTIFICATION_LIST_LIMIT, NotificationDeleteOutcome,
    NotificationMarkOutcome, NotificationRecord,
};
use crate::preferences::UserPreferences;
use crate::rbac;
use crate::session::{MessageOutcome, NewSession, normalize_title};
use crate::usage::UsageQuery;

/// 用给定状态装配网关路由。
///
/// 状态里携带配置、事件总线与认证/会话存储；调用方可以在路由之外持有
/// [`crate::EventBus`] 并以显式 [`crate::EventScope`] 发布事件，或替换
/// [`crate::AuthStore`] / [`crate::SessionStore`] 的实现（例如换成 `chiron-store` 的
/// SQLite 版本）。
pub fn router(state: AppState) -> Router {
    let max_body_bytes = state.config().max_body_bytes;
    let timeout = state.config().request_timeout;
    let health_path = DEFAULT_HEALTH_PATH;
    let auth_path = DEFAULT_AUTH_SESSION_PATH;
    let sessions_path = DEFAULT_SESSIONS_PATH;
    let preferences_path = DEFAULT_PREFERENCES_PATH;
    let usage_path = DEFAULT_USAGE_PATH;
    let notifications_path = DEFAULT_NOTIFICATIONS_PATH.to_owned();
    let notifications_read_all_path =
        format!("{}/read-all", notifications_path.trim_end_matches('/'));
    let notification_read_path =
        format!("{}/{{id}}/read", notifications_path.trim_end_matches('/'));
    let notification_item_path = format!("{}/{{id}}", notifications_path.trim_end_matches('/'));
    let notifications_clear_read_path =
        format!("{}/clear-read", notifications_path.trim_end_matches('/'));
    let notifications_clear_all_path =
        format!("{}/clear-all", notifications_path.trim_end_matches('/'));
    let models_path = DEFAULT_MODELS_PATH;
    let models_probe_path = format!("{}/probe", models_path.trim_end_matches('/'));
    let model_providers_path = format!("{}/providers", models_path.trim_end_matches('/'));
    let model_provider_item_path = format!("{}/{{id}}", model_providers_path.trim_end_matches('/'));
    let model_provider_default_path = format!(
        "{}/{{id}}/default",
        model_providers_path.trim_end_matches('/')
    );
    let model_provider_probe_path = format!(
        "{}/{{id}}/probe",
        model_providers_path.trim_end_matches('/')
    );
    let plugins_path = crate::plugins::PLUGINS_PATH.to_owned();
    // MCP capability preferences use names such as `mcp:server/tool`, so the final
    // path segment must be allowed to contain `/` (captured as a wildcard).
    let plugins_tool_path = format!("{}/{{*name}}", crate::plugins::PLUGINS_TOOLS_PATH);
    let mcp_plugins_path = crate::mcp_plugins::MCP_PLUGINS_PATH.to_owned();
    let mcp_plugin_item_path = crate::mcp_plugins::MCP_PLUGIN_ITEM_PATH.to_owned();
    let mcp_plugin_status_path = crate::mcp_plugins::MCP_PLUGIN_STATUS_PATH.to_owned();
    let mcp_plugin_health_path = crate::mcp_plugins::MCP_PLUGIN_HEALTH_PATH.to_owned();
    let mcp_plugin_tools_path = crate::mcp_plugins::MCP_PLUGIN_TOOLS_PATH.to_owned();
    let memories_path = "/v1/memories".to_owned();
    let memory_item_path = format!("{memories_path}/{{id}}");
    let memories_purge_path = format!("{memories_path}/purge");
    let skills_path = crate::skills::SKILLS_PATH.to_owned();
    let skill_item_path = format!("{skills_path}/{{id}}");
    let agents_path = crate::agents::AGENTS_PATH.to_owned();
    let agent_item_path = format!("{agents_path}/{{id}}");
    let agent_run_path = format!("{agents_path}/{{id}}/run");
    let market_catalog_path = crate::market::MARKET_CATALOG_PATH.to_owned();
    let market_install_path = format!("{}/items/{{id}}/install", crate::market::MARKET_PATH);
    let media_path = crate::media::MEDIA_PATH.to_owned();
    let media_item_path = format!("{media_path}/{{id}}");
    let media_content_path = format!("{media_path}/{{id}}/content");
    // 媒体库管理（v22）：文件夹、标签、移动 / 复制、属性、分享、缩略图。
    let media_folders_path = format!("{media_path}/folders");
    let media_folder_item_path = format!("{media_folders_path}/{{id}}");
    let media_tags_path = format!("{media_path}/tags");
    let media_tag_item_path = format!("{media_tags_path}/{{id}}");
    let media_move_path = format!("{media_path}/{{id}}/move");
    let media_copy_path = format!("{media_path}/{{id}}/copy");
    let media_item_tags_path = format!("{media_path}/{{id}}/tags");
    let media_properties_path = format!("{media_path}/{{id}}/properties");
    let media_thumbnail_path = format!("{media_path}/{{id}}/thumbnail");
    let media_shares_path = format!("{media_path}/shares");
    let media_share_item_path = format!("{media_shares_path}/{{id}}");
    let media_item_shares_path = format!("{media_path}/{{id}}/shares");
    let media_share_public_path = format!("{media_path}/share/{{token}}");
    let workspace_path = DEFAULT_WORKSPACE_PATH;
    let workspace_tree_path = format!("{}/tree", workspace_path.trim_end_matches('/'));
    let workspace_file_path = format!("{}/file", workspace_path.trim_end_matches('/'));
    let workspace_directory_path = format!("{}/directory", workspace_path.trim_end_matches('/'));
    let workspace_rename_path = format!("{}/rename", workspace_path.trim_end_matches('/'));
    let workspace_delete_path = format!("{}/delete", workspace_path.trim_end_matches('/'));
    let workspace_search_path = format!("{}/search", workspace_path.trim_end_matches('/'));
    let workspace_git_status_path = format!("{}/git/status", workspace_path.trim_end_matches('/'));
    let workspace_git_diff_path = format!("{}/git/diff", workspace_path.trim_end_matches('/'));
    let knowledge_path = DEFAULT_KNOWLEDGE_PATH;
    let knowledge_bases_path = format!("{}/bases", knowledge_path.trim_end_matches('/'));
    let knowledge_base_path = format!("{knowledge_bases_path}/{{kb_id}}");
    let knowledge_documents_path = format!("{knowledge_bases_path}/{{kb_id}}/documents");
    let knowledge_document_path = format!("{knowledge_bases_path}/{{kb_id}}/documents/{{doc_id}}");
    let knowledge_search_path = format!("{}/search", knowledge_path.trim_end_matches('/'));
    // 文档级摄取 / chunks 路由以全局唯一的 doc_id 定位，归属仍由认证用户 + 租户在存储层过滤。
    let knowledge_document_item_path = format!(
        "{}/documents/{{doc_id}}",
        knowledge_path.trim_end_matches('/')
    );
    let knowledge_document_ingest_path = format!("{knowledge_document_item_path}/ingest");
    let knowledge_document_chunks_path = format!("{knowledge_document_item_path}/chunks");
    let knowledge_ingest_job_path = format!(
        "{}/ingest-jobs/{{job_id}}",
        knowledge_path.trim_end_matches('/')
    );
    let session_item_path = format!("{}/{{id}}", sessions_path.trim_end_matches('/'));
    let session_messages_path = format!("{}/{{id}}/messages", sessions_path.trim_end_matches('/'));
    let session_turns_path = format!("{}/{{id}}/turns", sessions_path.trim_end_matches('/'));
    let session_attachments_path =
        format!("{}/{{id}}/attachments", sessions_path.trim_end_matches('/'));
    let session_attachment_item_path = format!(
        "{}/{{id}}/attachments/{{attachment_id}}",
        sessions_path.trim_end_matches('/')
    );
    let session_attachment_content_path = format!(
        "{}/{{id}}/attachments/{{attachment_id}}/content",
        sessions_path.trim_end_matches('/')
    );
    let session_approvals_path = format!(
        "{}/{{id}}/approvals/{{tool_call_id}}",
        sessions_path.trim_end_matches('/')
    );
    let session_pending_approvals_path = format!(
        "{}/{{id}}/pending-approvals",
        sessions_path.trim_end_matches('/')
    );
    let session_cancel_path = format!("{}/{{id}}/cancel", sessions_path.trim_end_matches('/'));
    let cors_origins = state.config().cors_origins.clone();

    // 有限响应的接口：套超时层与 Content-Length 预检。
    let api_router = Router::new()
        .route(health_path, get(health))
        .route(
            auth_path,
            get(read_auth_session)
                .post(create_auth_session)
                .delete(delete_auth_session),
        )
        .route(
            crate::two_factor::AUTH_LOGIN_ALIAS_PATH,
            post(create_password_only_login),
        )
        .route(
            crate::two_factor::TWO_FACTOR_PATH,
            get(crate::two_factor::read_two_factor_status),
        )
        .route(
            crate::two_factor::TWO_FACTOR_SETUP_PATH,
            post(crate::two_factor::setup_two_factor),
        )
        .route(
            crate::two_factor::TWO_FACTOR_ENABLE_PATH,
            post(crate::two_factor::enable_two_factor),
        )
        .route(
            crate::two_factor::TWO_FACTOR_DISABLE_PATH,
            post(crate::two_factor::disable_two_factor),
        )
        .route(
            crate::two_factor::TWO_FACTOR_RECOVERY_CODES_PATH,
            post(crate::two_factor::regenerate_two_factor_recovery_codes),
        )
        .route("/v1/auth/profile", patch(update_auth_profile))
        .route("/v1/auth/password", post(change_auth_password))
        .route(
            crate::api_keys::API_KEYS_PATH,
            get(crate::api_keys::list_api_keys).post(crate::api_keys::create_api_key),
        )
        .route(
            crate::api_keys::API_KEY_ITEM_PATH,
            get(crate::api_keys::get_api_key).delete(crate::api_keys::revoke_api_key),
        )
        .route(sessions_path, get(list_sessions).post(create_session))
        .route(
            &session_item_path,
            get(read_session)
                .patch(rename_session)
                .delete(delete_session),
        )
        .route(
            preferences_path,
            get(read_preferences).put(save_preferences),
        )
        .route(usage_path, get(read_usage))
        .route(models_path, get(crate::models::read_models))
        .route(
            &model_providers_path,
            get(crate::models::list_providers).post(crate::models::create_provider),
        )
        .route(
            &model_provider_item_path,
            get(crate::models::get_provider)
                .put(crate::models::update_provider)
                .delete(crate::models::delete_provider),
        )
        .route(
            &model_provider_default_path,
            post(crate::models::set_default_provider),
        )
        .route(&plugins_path, get(crate::plugins::read_plugins))
        .route(&plugins_tool_path, put(crate::plugins::set_tool_enabled))
        .route(
            &mcp_plugins_path,
            get(crate::mcp_plugins::list_mcp_servers).post(crate::mcp_plugins::create_mcp_server),
        )
        .route(
            &mcp_plugin_item_path,
            get(crate::mcp_plugins::get_mcp_server)
                .put(crate::mcp_plugins::update_mcp_server)
                .delete(crate::mcp_plugins::delete_mcp_server),
        )
        .route(
            &mcp_plugin_status_path,
            get(crate::mcp_plugins::read_mcp_server_status),
        )
        .route(
            &mcp_plugin_health_path,
            get(crate::mcp_plugins::read_mcp_server_health),
        )
        .route(
            &mcp_plugin_tools_path,
            get(crate::mcp_plugins::read_mcp_server_tools),
        )
        .route(&market_catalog_path, get(crate::market::list_catalog))
        .route(&market_install_path, post(crate::market::install_item))
        .route(&notifications_path, get(list_notifications))
        .route(
            &memories_path,
            get(crate::memory::list_memories)
                .post(crate::memory::create_memory)
                .delete(crate::memory_automation::delete_memories),
        )
        .route(
            &memory_item_path,
            get(crate::memory::read_memory)
                .patch(crate::memory::update_memory)
                .delete(crate::memory::delete_memory),
        )
        .route(&memories_purge_path, post(crate::memory::purge_memories))
        .route(
            crate::memory_automation::MEMORIES_EXTRACT_PATH,
            post(crate::memory_automation::extract_memories),
        )
        .route(
            crate::memory_automation::MEMORIES_CANDIDATES_PATH,
            get(crate::memory_automation::list_memory_candidates),
        )
        .route(
            crate::memory_automation::MEMORY_CANDIDATE_ACCEPT_PATH,
            post(crate::memory_automation::accept_memory_candidate),
        )
        .route(
            crate::memory_automation::MEMORY_CANDIDATE_REJECT_PATH,
            post(crate::memory_automation::reject_memory_candidate),
        )
        .route(
            crate::memory_automation::MEMORIES_CONSOLIDATE_PATH,
            post(crate::memory_automation::consolidate_memories),
        )
        .route(
            crate::memory_automation::MEMORIES_EXPORT_PATH,
            get(crate::memory_automation::export_memories),
        )
        .route(
            crate::memory_automation::MEMORIES_IMPORT_PATH,
            post(crate::memory_automation::import_memories),
        )
        .route(
            crate::memory_automation::MEMORIES_RETENTION_PATH,
            post(crate::memory_automation::retention_memories),
        )
        .route(
            crate::memory_automation::MEMORY_SOURCES_PATH,
            get(crate::memory_automation::read_memory_sources),
        )
        .route(
            &skills_path,
            get(crate::skills::list_skills).post(crate::skills::create_skill),
        )
        .route(
            &skill_item_path,
            get(crate::skills::get_skill)
                .patch(crate::skills::update_skill)
                .delete(crate::skills::delete_skill),
        )
        .route(
            &agents_path,
            get(crate::agents::list_agents).post(crate::agents::create_agent),
        )
        .route(
            crate::admin::ADMIN_USERS_PATH,
            get(crate::admin::list_admin_users),
        )
        .route(
            crate::admin::ADMIN_USER_ITEM_PATH,
            patch(crate::admin::change_admin_user_role),
        )
        .route(
            crate::admin::ADMIN_AUDIT_PATH,
            get(crate::admin::list_admin_audit),
        )
        .route(
            crate::admin::ADMIN_SETTINGS_PATH,
            get(crate::admin::list_admin_settings),
        )
        .route(
            crate::admin::ADMIN_SETTING_ITEM_PATH,
            put(crate::admin::update_admin_setting),
        )
        .route(
            crate::system_admin::ADMIN_SYSTEM_PATH,
            get(crate::system_admin::read_admin_system),
        )
        .route(
            crate::system_admin::ADMIN_DIAGNOSTICS_PATH,
            get(crate::system_admin::read_admin_diagnostics),
        )
        .route(
            crate::system_admin::ADMIN_DIAGNOSTICS_SUMMARY_PATH,
            get(crate::system_admin::read_admin_diagnostics_summary),
        )
        .route(
            crate::system_admin::ADMIN_MONITOR_OVERVIEW_PATH,
            get(crate::system_admin::read_admin_monitor_overview),
        )
        .route(
            crate::system_admin::ADMIN_SERVICE_PATH,
            get(crate::system_admin::read_admin_service),
        )
        .route(
            crate::system_admin::ADMIN_DATABASE_STATUS_PATH,
            get(crate::system_admin::read_admin_database_status),
        )
        .route(
            &agent_item_path,
            get(crate::agents::get_agent)
                .patch(crate::agents::update_agent)
                .delete(crate::agents::delete_agent),
        )
        .route(
            &notifications_read_all_path,
            post(mark_all_notifications_read),
        )
        .route(&notification_read_path, post(mark_notification_read))
        .route(&notification_item_path, delete(delete_notification))
        .route(
            &notifications_clear_read_path,
            post(clear_read_notifications),
        )
        .route(&notifications_clear_all_path, post(clear_all_notifications))
        .route(&workspace_tree_path, get(crate::workspace::list_workspace))
        .route(
            &workspace_file_path,
            get(crate::workspace::read_workspace_file)
                .put(crate::workspace::write_workspace_file)
                .post(crate::workspace::create_workspace_file),
        )
        .route(
            &workspace_directory_path,
            post(crate::workspace::create_workspace_directory),
        )
        .route(
            &workspace_rename_path,
            post(crate::workspace::rename_workspace_entry),
        )
        .route(
            &workspace_delete_path,
            post(crate::workspace::delete_workspace_entry),
        )
        .route(
            &workspace_search_path,
            get(crate::workspace::search_workspace),
        )
        .route(
            &workspace_git_status_path,
            get(crate::workspace::read_git_status),
        )
        .route(
            &workspace_git_diff_path,
            get(crate::workspace::read_git_diff),
        )
        .route(
            &knowledge_bases_path,
            get(crate::knowledge::list_bases).post(crate::knowledge::create_base),
        )
        .route(
            &knowledge_base_path,
            get(crate::knowledge::get_base)
                .patch(crate::knowledge::rename_base)
                .delete(crate::knowledge::delete_base),
        )
        .route(
            &knowledge_documents_path,
            get(crate::knowledge::list_documents).post(crate::knowledge::create_document),
        )
        .route(
            &knowledge_document_path,
            get(crate::knowledge::get_document)
                .patch(crate::knowledge::update_document)
                .delete(crate::knowledge::delete_document),
        )
        .route(
            &knowledge_search_path,
            get(crate::knowledge::search_documents)
                .post(crate::knowledge_ingest::search_documents_post),
        )
        .route(
            &knowledge_document_ingest_path,
            get(crate::knowledge_ingest::get_latest_ingest_job)
                .post(crate::knowledge_ingest::ingest_document),
        )
        .route(
            &knowledge_document_chunks_path,
            get(crate::knowledge_ingest::list_chunks),
        )
        .route(
            &knowledge_ingest_job_path,
            get(crate::knowledge_ingest::get_ingest_job),
        )
        .route(
            &session_messages_path,
            get(list_messages).post(create_message),
        )
        .layer(TimeoutLayer::with_status_code(
            StatusCode::REQUEST_TIMEOUT,
            timeout,
        ))
        .with_state(state.clone());

    // 媒体路由使用独立请求体上限：默认 64 KiB（或配置值）只约束其它路由，媒体允许的
    // 512 KiB 原始字节经 base64 + JSON 包装后必须真实可达。超时沿用普通有限响应配置。
    let media_body_limit = state.config().media_upload_body_max_bytes;
    let media_router = Router::new()
        .route(
            &media_path,
            get(crate::media::list_media).post(crate::media::upload_media),
        )
        .route(
            &media_item_path,
            get(crate::media::get_media).delete(crate::media::delete_media),
        )
        .route(&media_content_path, get(crate::media::get_media_content))
        .route(
            &media_folders_path,
            get(crate::media_complete::list_folders).post(crate::media_complete::create_folder),
        )
        .route(
            &media_folder_item_path,
            put(crate::media_complete::update_folder).delete(crate::media_complete::delete_folder),
        )
        .route(
            &media_tags_path,
            get(crate::media_complete::list_tags).post(crate::media_complete::create_tag),
        )
        .route(
            &media_tag_item_path,
            put(crate::media_complete::update_tag).delete(crate::media_complete::delete_tag),
        )
        .route(
            &media_item_tags_path,
            get(crate::media_complete::get_media_tags).post(crate::media_complete::set_media_tags),
        )
        .route(&media_move_path, post(crate::media_complete::move_media))
        .route(&media_copy_path, post(crate::media_complete::copy_media))
        .route(
            &media_properties_path,
            get(crate::media_complete::get_media_properties),
        )
        .route(
            &media_thumbnail_path,
            get(crate::media_complete::get_media_thumbnail),
        )
        .route(&media_shares_path, get(crate::media_complete::list_shares))
        .route(
            &media_item_shares_path,
            post(crate::media_complete::create_share),
        )
        .route(
            &media_share_item_path,
            delete(crate::media_complete::revoke_share),
        )
        .route(
            &media_share_public_path,
            get(crate::media_complete::read_public_share),
        )
        .route(
            "/media/s/{token}",
            get(crate::media_complete::read_public_share),
        )
        .layer(TimeoutLayer::with_status_code(
            StatusCode::REQUEST_TIMEOUT,
            timeout,
        ))
        .layer(RequestBodyLimitLayer::new(media_body_limit))
        .layer(middleware::from_fn_with_state(
            media_body_limit,
            enforce_content_length,
        ))
        .with_state(state.clone());

    // 附件路由同样自带独立的请求体上限：512 KiB 原始字节经 base64 + JSON 包装后必须真实
    // 可达，默认 64 KiB 的通用上限不作用于这组路由；其它路由的上限不变。
    let attachment_body_limit = crate::attachments::ATTACHMENT_UPLOAD_BODY_MAX_BYTES;
    let attachments_router = Router::new()
        .route(
            &session_attachments_path,
            get(crate::attachments::list_attachments).post(crate::attachments::upload_attachment),
        )
        .route(
            &session_attachment_item_path,
            get(crate::attachments::get_attachment).delete(crate::attachments::delete_attachment),
        )
        .route(
            &session_attachment_content_path,
            get(crate::attachments::get_attachment_content),
        )
        .layer(TimeoutLayer::with_status_code(
            StatusCode::REQUEST_TIMEOUT,
            timeout,
        ))
        .layer(RequestBodyLimitLayer::new(attachment_body_limit))
        .layer(middleware::from_fn_with_state(
            attachment_body_limit,
            enforce_content_length,
        ))
        .with_state(state.clone());

    // 回合路由不套普通请求超时：LLM 回合可能远超 15s。超时由 execute_turn 内部的
    // CancelHandle（config.turn_timeout）处理，确保超时也能把回合落成 cancelled。
    let turns_router = Router::new()
        .route(&session_turns_path, post(create_turn))
        .route(&session_approvals_path, post(decide_turn_approval))
        .route(
            &session_pending_approvals_path,
            get(crate::agent::approvals_recovery::list_pending_approvals),
        )
        .route(&session_cancel_path, post(cancel_turn))
        // 探活最多等待 `MODELS_PROBE_TIMEOUT`（≤ request_timeout），由处理器自己分类超时；
        // 不套通用 TimeoutLayer，避免在通用超时到达时返回无结构的 408。
        .route(&models_probe_path, post(crate::models::probe_models))
        // 单 Provider 探活与旧探活共用同一结构化超时/闸门语义，不套通用 TimeoutLayer。
        .route(
            &model_provider_probe_path,
            post(crate::models::probe_registered_provider),
        )
        // Agent 运行会阻塞等待一个完整 LLM 回合，与 turns 一样不套通用超时。
        .route(&agent_run_path, post(crate::agents::run_agent))
        .with_state(state.clone());

    // SSE 长连接：不套 TimeoutLayer，否则瀑布式事件流会被整体超时切断。
    let sse_router = Router::new()
        .route(DEFAULT_EVENTS_PATH, get(events))
        .with_state(state);

    // 默认上限先作用于普通路由，再把带独立上限的媒体路由合并进来；这样 64 KiB 层不会
    // 重新套到媒体路由上，而后续 Trace/CORS 仍覆盖全部路由。
    let mut app = api_router
        .merge(turns_router)
        .merge(sse_router)
        .fallback(not_found)
        .layer(RequestBodyLimitLayer::new(max_body_bytes))
        .layer(middleware::from_fn_with_state(
            max_body_bytes,
            enforce_content_length,
        ))
        .merge(media_router)
        .merge(attachments_router);

    // TraceLayer 只记录 method / path（不打印头，避免泄漏 Authorization）与状态码、耗时。
    app = app.layer(
        TraceLayer::new_for_http()
            .make_span_with(|request: &Request| {
                let method = request.method().clone();
                let path = request.uri().path().to_owned();
                tracing::info_span!("http_request", %method, %path)
            })
            .on_response(
                |response: &Response, latency: Duration, _span: &tracing::Span| {
                    tracing::info!(
                        status = response.status().as_u16(),
                        latency_ms = latency.as_millis(),
                        "request completed"
                    );
                },
            ),
    );

    if let Some(cors) = cors_layer(&cors_origins) {
        app = app.layer(cors);
    }

    app
}

/// 在读取请求体之前按 `Content-Length` 直接拒绝超大请求，避免把整段 body 收下来。
async fn enforce_content_length(
    State(max_body_bytes): State<usize>,
    request: Request,
    next: Next,
) -> Response {
    if let Some(value) = request.headers().get(header::CONTENT_LENGTH) {
        let Ok(raw) = value.to_str() else {
            return error_response(
                StatusCode::BAD_REQUEST,
                ERROR_CODE_BAD_REQUEST,
                ERROR_MESSAGE_BAD_CONTENT_LENGTH,
            );
        };
        match raw.trim().parse::<usize>() {
            Ok(length) if length > max_body_bytes => {
                return error_response(
                    StatusCode::PAYLOAD_TOO_LARGE,
                    ERROR_CODE_PAYLOAD_TOO_LARGE,
                    ERROR_MESSAGE_PAYLOAD_TOO_LARGE,
                );
            }
            Ok(_) => {}
            Err(_) => {
                return error_response(
                    StatusCode::BAD_REQUEST,
                    ERROR_CODE_BAD_REQUEST,
                    ERROR_MESSAGE_BAD_CONTENT_LENGTH,
                );
            }
        }
    }
    next.run(request).await
}

/// 按配置装配 CORS 层；来源列表为空或全部非法时不安装 CORS。
fn cors_layer(origins: &[String]) -> Option<CorsLayer> {
    if origins.is_empty() {
        return None;
    }
    let mut allowed = Vec::with_capacity(origins.len());
    for origin in origins {
        match HeaderValue::from_str(origin) {
            Ok(value) => allowed.push(value),
            Err(_) => warn!(origin = %origin, "ignoring invalid CORS origin"),
        }
    }
    if allowed.is_empty() {
        return None;
    }
    Some(
        CorsLayer::new()
            .allow_origin(AllowOrigin::list(allowed))
            .allow_methods([
                Method::GET,
                Method::POST,
                Method::PUT,
                Method::PATCH,
                Method::DELETE,
            ])
            // 与 chiron-client 的跨域请求头保持一致：JSON 请求用 Authorization/Content-Type，
            // SSE 连接/重连还需要 Cache-Control 与 Last-Event-ID。
            .allow_headers([
                header::AUTHORIZATION,
                header::CONTENT_TYPE,
                header::CACHE_CONTROL,
                HeaderName::from_static("last-event-id"),
            ]),
    )
}

/// 成功响应信封，对齐旧 Go `APIResponse{success, data}`（前端读 `res.data.data`）。
#[derive(Debug, Serialize)]
struct SuccessEnvelope<T> {
    success: bool,
    data: T,
}

/// 构造成功 JSON 响应：`{"success":true,"data":...}`。
pub(crate) fn success_json<T: Serialize>(status: StatusCode, data: T) -> Response {
    (
        status,
        Json(SuccessEnvelope {
            success: true,
            data,
        }),
    )
        .into_response()
}

/// 审批路由成功响应的 `data`（`{"accepted":true}`）。
#[derive(Debug, Serialize)]
struct ApprovalAcceptedPayload {
    accepted: bool,
}

/// 取消路由成功响应的 `data`（`{"cancelled":true}`）。
#[derive(Debug, Serialize)]
struct CancelAcceptedPayload {
    cancelled: bool,
}

/// `POST` / `GET /v1/auth/session` 的响应数据，对齐旧 Go `{"token","user"}`。
#[derive(Serialize)]
struct AuthSessionPayload {
    token: String,
    user: AuthUser,
}

/// `POST /v1/auth/session` 的请求体；三个标识字段任一即可（对齐旧 Go `loginIdentifier`）。
#[derive(Default, serde::Deserialize)]
struct AuthSessionRequest {
    /// 登录标识（优先级最高）。
    #[serde(default)]
    identifier: Option<String>,
    /// 邮箱。
    #[serde(default)]
    email: Option<String>,
    /// 用户名。
    #[serde(default)]
    username: Option<String>,
    /// 口令。
    #[serde(default)]
    password: Option<String>,
    /// 第二因素验证码（6 位 TOTP 或一次性恢复码）；未启用 2FA 时忽略。
    #[serde(default)]
    code: Option<String>,
    /// 恢复码别名（与 `code` 等价，便于客户端显式提交恢复码）。
    #[serde(default)]
    recovery_code: Option<String>,
    /// TOTP 别名（与 `code` 等价）。
    #[serde(default)]
    totp: Option<String>,
}

impl AuthSessionRequest {
    /// 取第一个非空的登录标识（`identifier` → `email` → `username`）。
    fn identifier(&self) -> Option<&str> {
        [
            self.identifier.as_deref(),
            self.email.as_deref(),
            self.username.as_deref(),
        ]
        .into_iter()
        .flatten()
        .map(str::trim)
        .find(|candidate| !candidate.is_empty())
    }

    /// 取第一个非空的第二因素验证码（`code` → `totp` → `recovery_code`）。
    fn second_factor(&self) -> Option<&str> {
        [
            self.code.as_deref(),
            self.totp.as_deref(),
            self.recovery_code.as_deref(),
        ]
        .into_iter()
        .flatten()
        .map(str::trim)
        .find(|candidate| !candidate.is_empty())
    }
}

/// `PATCH /v1/auth/profile` 的响应数据。
#[derive(Serialize)]
struct ProfilePayload {
    user: AuthUser,
}

/// `PATCH /v1/auth/profile` 的请求体：只接受当前用户的显示名。
///
/// 目标账号始终来自 Bearer 令牌，不存在可由请求体指定的 id；未知字段（含 `id`）由
/// `deny_unknown_fields` 拒绝。
#[derive(Default, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct UpdateProfileRequest {
    /// 新显示名；缺失、空白或超过长度上限由处理器返回 400。
    #[serde(default)]
    name: Option<String>,
}

/// `POST /v1/auth/password` 的请求体（字段名对齐旧网关）。
#[derive(Default, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct ChangePasswordRequest {
    /// 当前口令；仅当账号已有口令时必需。
    #[serde(default)]
    old_password: Option<String>,
    /// 新口令；必填并满足既有强度/长度策略。
    #[serde(default)]
    new_password: Option<String>,
}

/// `POST /v1/sessions` 的请求体。
#[derive(Debug, Default, serde::Deserialize)]
struct CreateSessionRequest {
    /// 会话标题；省略时使用 [`DEFAULT_SESSION_TITLE`]。
    #[serde(default)]
    title: Option<String>,
}

/// `PATCH /v1/sessions/{id}` 的请求体：只接受 `title` 字段。
///
/// 缺失或非字符串的 `title`、空白标题、超长标题都在处理器中返回 400；未知字段由
/// `deny_unknown_fields` 拒绝。
#[derive(Debug, Default, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct RenameSessionRequest {
    /// 新标题；缺失/空白/超长由处理器拒绝，合法内容 trim 后保存。
    #[serde(default)]
    title: Option<String>,
}

/// `PUT /v1/preferences` 的请求体：只接受 `theme` 与 `language`，两者都必填。
#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct SavePreferencesRequest {
    /// 主题，必须是 [`crate::preferences::AVAILABLE_THEMES`] 之一。
    theme: String,
    /// 语言，必须是 [`crate::preferences::AVAILABLE_LANGUAGES`] 之一。
    language: String,
}

/// `POST /v1/sessions/{id}/messages` 的请求体：只接受 `content` 与可选的 `attachmentIds`。
///
/// `role` 等其他字段一律作为非法请求拒绝（`deny_unknown_fields`），消息角色只由服务端决定。
#[derive(Debug, Default, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateMessageRequest {
    /// 消息正文；缺失、空白或超长由处理器拒绝，合法内容原样保存。
    #[serde(default)]
    content: Option<String>,
    /// 要绑定到这条用户消息的附件 id（同一会话内、尚未绑定的附件）。
    #[serde(default, rename = "attachmentIds")]
    attachment_ids: Vec<String>,
}

/// `POST /v1/sessions/{id}/turns` 的请求体：只接受可选的 `attachmentIds`。
///
/// 省略 / 空数组等价于旧行为（`{}`）。非空时先把这些附件绑定到会话最近一条用户消息，
/// 再把渲染后的上下文交给同一个 Agent 回合；其他字段与旧接口一样按 400 拒绝。
#[derive(Debug, Default, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateTurnRequest {
    /// 要绑定到最近一条用户消息的附件 id（同一会话内、尚未绑定的附件）。
    #[serde(default, rename = "attachmentIds")]
    attachment_ids: Vec<String>,
}

/// `POST {sessions_path}/{id}/approvals/{tool_call_id}` 的请求体。
///
/// 只接受 `decision`（`approve` / `reject` / `edit`）以及可选的 `arguments`、`reason`；
/// 未知字段由 `deny_unknown_fields` 拒绝。`arguments` 的形态与是否必填在处理器中按引擎的
/// [`ApprovalArguments`] 规则校验。
#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct ApprovalDecisionRequest {
    /// 审批决定。
    decision: ApprovalDecision,
    /// 编辑后的完整参数对象（对象本体或其 JSON 字符串）；仅 `edit` 必填。
    #[serde(default)]
    arguments: Option<Value>,
    /// 可选的人类可读理由。
    #[serde(default)]
    reason: Option<String>,
}

/// 读取并解析 JSON 请求体：空体视为 `null`，非法 JSON 返回 400，超限返回 413。
pub(crate) async fn read_json_body(
    request: Request,
    max_body_bytes: usize,
) -> Result<Value, Response> {
    let bytes = to_bytes(request.into_body(), max_body_bytes)
        .await
        .map_err(|_| {
            error_response(
                StatusCode::PAYLOAD_TOO_LARGE,
                ERROR_CODE_PAYLOAD_TOO_LARGE,
                ERROR_MESSAGE_PAYLOAD_TOO_LARGE,
            )
        })?;
    if bytes.iter().all(u8::is_ascii_whitespace) {
        return Ok(Value::Null);
    }
    serde_json::from_slice(&bytes).map_err(|_| invalid_request_body())
}

/// 把 JSON 值转换成处理器用的结构；`null` 取默认值，结构不符返回 400。
pub(crate) fn parse_body<T: DeserializeOwned + Default>(value: Value) -> Result<T, Response> {
    if value.is_null() {
        return Ok(T::default());
    }
    serde_json::from_value(value).map_err(|_| invalid_request_body())
}

/// 把必须存在的 JSON 请求体转换成处理器用的结构；`null`/空体或结构不符返回 400。
pub(crate) fn parse_required_body<T: DeserializeOwned>(value: Value) -> Result<T, Response> {
    if value.is_null() {
        return Err(invalid_request_body());
    }
    serde_json::from_value(value).map_err(|_| invalid_request_body())
}

/// 400 `bad_request`：请求体不是合法 JSON 或结构与接口约定不符。
fn invalid_request_body() -> Response {
    error_response(
        StatusCode::BAD_REQUEST,
        ERROR_CODE_BAD_REQUEST,
        ERROR_MESSAGE_INVALID_REQUEST_BODY,
    )
}

/// 400 `bad_request`：会话标题缺失、为空白或超过长度上限。
fn invalid_title() -> Response {
    error_response(
        StatusCode::BAD_REQUEST,
        ERROR_CODE_BAD_REQUEST,
        ERROR_MESSAGE_INVALID_TITLE,
    )
}

/// 400 `bad_request`：偏好字段缺失、类型不符或取值不在受支持范围内。
fn invalid_preferences() -> Response {
    error_response(
        StatusCode::BAD_REQUEST,
        ERROR_CODE_BAD_REQUEST,
        ERROR_MESSAGE_INVALID_PREFERENCES,
    )
}

/// 400 `invalid_profile`：显示名为空、超过长度上限或请求体缺失该字段。
fn invalid_profile() -> Response {
    error_response(
        StatusCode::BAD_REQUEST,
        ERROR_CODE_INVALID_PROFILE,
        ERROR_MESSAGE_INVALID_PROFILE,
    )
}

/// 400 `invalid_password`：新口令不满足既有长度/字符组成策略。
fn invalid_new_password() -> Response {
    error_response(
        StatusCode::BAD_REQUEST,
        ERROR_CODE_INVALID_PASSWORD,
        ERROR_MESSAGE_INVALID_PASSWORD,
    )
}

/// 400 `invalid_current_password`：已有口令账号改密时未提供当前口令。
pub(crate) fn current_password_required() -> Response {
    error_response(
        StatusCode::BAD_REQUEST,
        ERROR_CODE_CURRENT_PASSWORD,
        ERROR_MESSAGE_CURRENT_PASSWORD_REQUIRED,
    )
}

/// 400 `invalid_current_password`：当前口令不正确，或并发写入导致旧摘要失效。
pub(crate) fn current_password_incorrect() -> Response {
    error_response(
        StatusCode::BAD_REQUEST,
        ERROR_CODE_CURRENT_PASSWORD,
        ERROR_MESSAGE_CURRENT_PASSWORD_INCORRECT,
    )
}

/// 400 `password_unchanged`：新口令与当前口令相同。
fn password_unchanged() -> Response {
    error_response(
        StatusCode::BAD_REQUEST,
        ERROR_CODE_PASSWORD_UNCHANGED,
        ERROR_MESSAGE_PASSWORD_UNCHANGED,
    )
}

/// 404 `not_found`：会话不存在。
pub(crate) fn session_not_found() -> Response {
    error_response(
        StatusCode::NOT_FOUND,
        ERROR_CODE_NOT_FOUND,
        ERROR_MESSAGE_NOT_FOUND,
    )
}

/// 500 `internal_error`：存储暂时不可用；只返回固定文案，不携带底层错误细节。
pub(crate) fn internal_error() -> Response {
    error_response(
        StatusCode::INTERNAL_SERVER_ERROR,
        ERROR_CODE_INTERNAL,
        ERROR_MESSAGE_INTERNAL,
    )
}

/// 取连接来源地址：优先 `ConnectInfo`（`serve` 安装），其次 axum 测试用的 `MockConnectInfo`。
///
/// **只看连接来源，不看任何转发头**：`X-Forwarded-For` 由客户端自填，采信它等于把闸门
/// 交给请求方，与旧 Go `isLoopbackPeer(r.RemoteAddr)` 的取舍一致。
fn peer_addr(request: &Request) -> Option<IpAddr> {
    if let Some(info) = request.extensions().get::<ConnectInfo<SocketAddr>>() {
        return Some(info.0.ip());
    }
    request
        .extensions()
        .get::<MockConnectInfo<SocketAddr>>()
        .map(|info| info.0.ip())
}

/// 判断来源是否本机；缺失来源一律按“非本机”处理（拒绝）。
fn is_loopback_peer(peer: Option<IpAddr>) -> bool {
    // `to_canonical` 把 `::ffff:127.0.0.1` 这类 IPv4-mapped 地址归一，与旧 Go 的 `To4()` 一致。
    peer.map(|ip| ip.to_canonical().is_loopback())
        .unwrap_or(false)
}

/// 从 `Authorization` 头取 Bearer 令牌；缺失、方案不符或为空都返回 `None`。
fn bearer_token(headers: &HeaderMap) -> Option<String> {
    let raw = headers.get(header::AUTHORIZATION)?.to_str().ok()?.trim();
    let (scheme, token) = raw.split_once(char::is_whitespace)?;
    if !scheme.eq_ignore_ascii_case(AUTH_BEARER_SCHEME) {
        return None;
    }
    let token = token.trim();
    (!token.is_empty()).then(|| token.to_owned())
}

/// 401 `unauthorized`：缺少/无效 Bearer 令牌。只使用固定文案，不包含任何凭据。
fn unauthorized() -> Response {
    error_response(
        StatusCode::UNAUTHORIZED,
        ERROR_CODE_UNAUTHORIZED,
        ERROR_MESSAGE_UNAUTHORIZED,
    )
}

/// 只接受有效的**登录会话** Bearer 令牌并返回当前用户。
///
/// 用于本人资料 / 改密 / API Key 管理等只允许交互式登录的路由：有效 API Key 访问返回
/// 403（凭据有效但认证方式不允许），缺失或无效令牌返回 401。
pub(crate) fn require_authenticated(
    state: &AppState,
    headers: &HeaderMap,
) -> Result<AuthUser, Response> {
    let Some(token) = bearer_token(headers) else {
        return Err(unauthorized());
    };
    if let Some(user) = state.auth_store().resolve_token(&token) {
        return Ok(user);
    }
    if crate::api_keys::is_active_api_key_token(state, &token) {
        return Err(crate::api_keys::session_only_forbidden());
    }
    Err(unauthorized())
}

/// 角色 / scope 缺少请求的权限点：403（不包含角色、scope 或内部细节）。
fn insufficient_permissions() -> Response {
    error_response(
        StatusCode::FORBIDDEN,
        ERROR_CODE_FORBIDDEN,
        ERROR_MESSAGE_INSUFFICIENT_PERMISSIONS,
    )
}

/// 认证与授权：解析 Bearer 令牌并校验 RBAC 权限点，成功时返回当前认证用户。
///
/// 登录会话令牌按当前角色校验 RBAC 权限。`Authorization: Bearer` 中的 API Key 也可通过
/// 此入口认证，但必须**同时**满足：请求的权限点在 API Key 白名单内、该 Key 的 scopes 明确
/// 包含该权限、当前用户角色仍拥有该权限（三者取交集，绝不放大权限）。API Key 没有任何
/// 管理类权限，且 `last_used_at` 在认证成功时更新。角色降级、Key 吊销 / 删除或用户删除
/// 立即生效。
///
/// 失败时返回统一的 401（令牌缺失/无效/已吊销）或 403（角色或 Key 缺少权限）响应，
/// 文案只来自 [`crate::config`]，不包含令牌、角色或内部错误细节。
pub(crate) fn require_permission(
    state: &AppState,
    headers: &HeaderMap,
    permission: &str,
) -> Result<AuthUser, Response> {
    let Some(token) = bearer_token(headers) else {
        return Err(unauthorized());
    };
    if let Some(user) = state.auth_store().resolve_token(&token) {
        if !rbac::can(&user.role, permission) {
            return Err(insufficient_permissions());
        }
        return Ok(user);
    }
    if let Some(principal) = crate::api_keys::authenticate_api_key_token(state, &token) {
        if !crate::api_keys::api_key_allows(&principal, permission) {
            return Err(insufficient_permissions());
        }
        return Ok(principal.user);
    }
    Err(unauthorized())
}

/// 回合 / 工具执行类路由的认证与授权（`POST .../turns`、审批决定、`POST /v1/agents/{id}/run`）。
///
/// 登录会话令牌的语义与 [`require_permission`] 相同：按当前角色校验 `chat:write`，无需
/// 额外 scope。API Key 则还必须同时拥有 `tools:execute`（Key 白名单、Key 自身 scopes 与当前
/// 角色权限三者取交集）；只有 `chat:read` + `chat:write` 的 Key 发起回合、交付工具审批或
/// 运行 Agent 一律 403。这样 Key 即使能写消息，也不能借回合执行工具/审批。
pub(crate) fn require_turn_permission(
    state: &AppState,
    headers: &HeaderMap,
) -> Result<AuthUser, Response> {
    let Some(token) = bearer_token(headers) else {
        return Err(unauthorized());
    };
    if let Some(user) = state.auth_store().resolve_token(&token) {
        if !rbac::can(&user.role, rbac::PERM_CHAT_WRITE) {
            return Err(insufficient_permissions());
        }
        return Ok(user);
    }
    if let Some(principal) = crate::api_keys::authenticate_api_key_token(state, &token) {
        if !crate::api_keys::api_key_allows(&principal, rbac::PERM_CHAT_WRITE)
            || !crate::api_keys::api_key_allows(&principal, rbac::PERM_TOOLS_EXECUTE)
        {
            return Err(insufficient_permissions());
        }
        return Ok(principal.user);
    }
    Err(unauthorized())
}

/// 签发会话令牌，返回 `{"success":true,"data":{"token","user"}}`。
fn issue_session(state: &AppState, user: AuthUser) -> Response {
    match state.auth_store().try_issue_token(&user) {
        Some(token) => success_json(StatusCode::OK, AuthSessionPayload { token, user }),
        None => internal_error(),
    }
}

/// 本地 owner 免口令引导：开关关闭 401，来源不是本机 403。
fn local_bootstrap_session(state: &AppState, peer: Option<IpAddr>) -> Response {
    let allowed = state
        .runtime_settings()
        .read()
        .map(|settings| settings.local_bootstrap())
        .unwrap_or(false);
    if !allowed {
        return error_response(
            StatusCode::UNAUTHORIZED,
            ERROR_CODE_UNAUTHORIZED,
            ERROR_MESSAGE_CREDENTIALS_REQUIRED,
        );
    }
    if !is_loopback_peer(peer) {
        return error_response(
            StatusCode::FORBIDDEN,
            ERROR_CODE_FORBIDDEN,
            ERROR_MESSAGE_LOCAL_BOOTSTRAP_FORBIDDEN,
        );
    }
    let Some(user) = state.auth_store().try_ensure_local_owner() else {
        return internal_error();
    };
    // 本地 owner 免密旁路不得绕过第二因素：即使该开关在启用 2FA 后被重新打开，
    // 已启用 2FA 的账号也不能通过这里拿到会话（fail-closed，返回 403）。
    if let Some(response) = crate::two_factor::local_bootstrap_two_factor_response(&state, &user) {
        return response;
    }
    issue_session(state, user)
}

/// `POST /v1/auth/session`：签发会话令牌。
///
/// 请求体（可空）：
/// - 空体 / `{}`：本地 owner 免口令引导，需要 `config.local_bootstrap` 为真且来源是本机；
/// - `{"email":"...","password":"..."}`（或 `username` / `identifier`）：口令登录。
///
/// 状态码：
/// - 200：`{"success":true,"data":{"token":"chiron_...","user":{...}}}`；
/// - 400 `bad_request`：请求体不是合法 JSON、字段类型不符，或只给了标识与口令中的一半；
/// - 401 `unauthorized`：标识或口令不对（`invalid email or password`），
///   或本地引导已关闭却没提供凭据；
/// - 429 `too_many_requests`：同一规范化 identifier + 来源 IP 在统计窗口内已达到失败阈值
///   （不调用口令校验、不签发令牌；带 `Retry-After` 秒数头），安全细节见 [`crate::config`]；
/// - 403 `forbidden`：非本机来源请求本地免口令引导；
/// - 413 `payload_too_large`：请求体超过 `config.max_body_bytes`。
async fn create_auth_session(State(state): State<AppState>, request: Request) -> Response {
    let peer = peer_addr(&request);
    let max_body_bytes = state.config().max_body_bytes;
    let body = match read_json_body(request, max_body_bytes).await {
        Ok(value) => value,
        Err(response) => return response,
    };
    let payload: AuthSessionRequest = match parse_body(body) {
        Ok(payload) => payload,
        Err(response) => return response,
    };

    let has_identifier = payload.identifier().is_some();
    let has_password = payload.password.is_some();
    if has_identifier && has_password {
        // 口令登录：标识 + 口令必须同时给出。
        password_login(&state, payload, peer).await
    } else if !has_identifier && !has_password {
        // 无凭据：本地 owner 免口令引导，两道闸门（配置开关 + 来源是本机）。
        local_bootstrap_session(&state, peer)
    } else {
        // 只给了一半：明确按请求错误拒绝，不回退到免口令引导。
        credentials_required()
    }
}

/// `POST /v1/auth/login`（旧 Go 兼容别名）：只做口令 + 第二因素登录。
///
/// 与 `/v1/auth/session` 的差别是**永不回退到本地 owner 免口令引导**：空凭据/半凭据都按
/// 请求错误拒绝。这样旧别名不会成为 `chiron-server` 外层免密引导守卫的绕行路径
/// （server 已把无凭据的 `/v1/auth/session` 挡在网关之前）。
async fn create_password_only_login(State(state): State<AppState>, request: Request) -> Response {
    let peer = peer_addr(&request);
    let max_body_bytes = state.config().max_body_bytes;
    let body = match read_json_body(request, max_body_bytes).await {
        Ok(value) => value,
        Err(response) => return response,
    };
    let payload: AuthSessionRequest = match parse_body(body) {
        Ok(payload) => payload,
        Err(response) => return response,
    };
    if payload.identifier().is_none() || payload.password.is_none() {
        return credentials_required();
    }
    password_login(&state, payload, peer).await
}

/// 400 `bad_request`：登录缺少标识或口令（或两者只给了一半）。
fn credentials_required() -> Response {
    error_response(
        StatusCode::BAD_REQUEST,
        ERROR_CODE_BAD_REQUEST,
        ERROR_MESSAGE_CREDENTIALS_REQUIRED,
    )
}

/// 口令（+ 可选第二因素）登录的共用路径；不包含任何免口令引导。
async fn password_login(
    state: &AppState,
    payload: AuthSessionRequest,
    peer: Option<IpAddr>,
) -> Response {
    let Some(identifier) = payload.identifier().map(str::to_owned) else {
        return credentials_required();
    };
    let Some(password) = payload.password.clone() else {
        return credentials_required();
    };
    let limiter = state.login_limiter();
    let key = LoginAttemptKey::new(&identifier, peer);
    if let Err(retry_after) = limiter.begin_attempt(&key, Instant::now()) {
        return login_rate_limited(retry_after);
    }
    match state.auth_store().verify_password(&identifier, &password) {
        Some(user) => {
            limiter.clear(&key);
            // 口令通过后，已启用 2FA 的账号还必须验证并消费第二因素；
            // 任何失败都会在签发会话令牌之前返回，未启用 2FA 的账号直接放行。
            if let Err(response) = crate::two_factor::verify_login_second_factor(
                state,
                &user,
                payload.second_factor(),
                peer,
            ) {
                return response;
            }
            issue_session(state, user)
        }
        None => error_response(
            StatusCode::UNAUTHORIZED,
            ERROR_CODE_UNAUTHORIZED,
            ERROR_MESSAGE_INVALID_CREDENTIALS,
        ),
    }
}

/// 429 `too_many_requests`：统一错误体，并带 `Retry-After` 秒数。
pub(crate) fn login_rate_limited(retry_after: Duration) -> Response {
    let mut response = error_response(
        StatusCode::TOO_MANY_REQUESTS,
        ERROR_CODE_TOO_MANY_REQUESTS,
        ERROR_MESSAGE_TOO_MANY_REQUESTS,
    );
    let seconds = retry_after
        .as_secs()
        .saturating_add(u64::from(retry_after.subsec_nanos() > 0))
        .max(1);
    if let Ok(value) = HeaderValue::from_str(&seconds.to_string()) {
        response.headers_mut().insert(header::RETRY_AFTER, value);
    }
    response
}

/// `GET /v1/auth/session`：按 `Authorization: Bearer <token>` 返回当前会话。
///
/// 状态码：
/// - 200：`{"success":true,"data":{"token":"...","user":{...}}}`（原样回显令牌，对齐旧 Go）；
/// - 401 `unauthorized`：缺少 Bearer 令牌，或令牌无效/已登出。
///
/// 注意：本实现只认 Bearer 令牌。旧 Go 还会从 `HttpOnly` Cookie 读令牌（供 `EventSource`
/// 使用），当前尚未实现；浏览器 `EventSource` 也不能设置 Authorization 头或使用 URL query
/// token。SSE 鉴权与这里一致，只接受 Bearer 请求头。
async fn read_auth_session(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let Some(token) = bearer_token(&headers) else {
        return error_response(
            StatusCode::UNAUTHORIZED,
            ERROR_CODE_UNAUTHORIZED,
            ERROR_MESSAGE_UNAUTHORIZED,
        );
    };
    match state.auth_store().resolve_token(&token) {
        Some(user) => success_json(StatusCode::OK, AuthSessionPayload { token, user }),
        None => error_response(
            StatusCode::UNAUTHORIZED,
            ERROR_CODE_UNAUTHORIZED,
            ERROR_MESSAGE_UNAUTHORIZED,
        ),
    }
}

/// `DELETE /v1/auth/session`：登出。
///
/// 状态码：
/// - 204：无论令牌是否存在都返回，幂等（无请求体）。
///
/// 同时吊销 Bearer 令牌，因此同一令牌无法再次用于 `GET /v1/auth/session`。
async fn delete_auth_session(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Some(token) = bearer_token(&headers) {
        state.auth_store().revoke_token(&token);
    }
    StatusCode::NO_CONTENT.into_response()
}

/// `PATCH /v1/auth/profile`：已登录用户修改自己的显示名。
///
/// 目标账号只来自 Bearer 令牌；请求体仅接受 `{"name":"..."}`（未知字段与 `id` 一律
/// 400）。显示名 trim 后必须非空且不超过 128 个 Unicode 字符；成功时同时写入
/// `name` 与 `nickname`，并返回新的 [`AuthUser`]。当前及其他会话令牌继续有效；下次
/// `GET /v1/auth/session` 或 `resolve_token` 会读到新显示名。
///
/// 状态码：
/// - 200：`{"success":true,"data":{"user":{...}}}`；
/// - 400 `invalid_profile`：显示名缺失/空白/过长；
/// - 400 `bad_request`：请求体不是合法 JSON 或含未知字段；
/// - 401 `unauthorized`：缺少/无效/已吊销的 Bearer 令牌；
/// - 413 `payload_too_large`：请求体超过配置上限；
/// - 500 `internal_error`：存储失败（不携带底层细节）。
async fn update_auth_profile(
    State(state): State<AppState>,
    headers: HeaderMap,
    request: Request,
) -> Response {
    let user = match require_authenticated(&state, &headers) {
        Ok(user) => user,
        Err(response) => return response,
    };
    let body = match read_json_body(request, state.config().max_body_bytes).await {
        Ok(value) => value,
        Err(response) => return response,
    };
    let payload: UpdateProfileRequest = match parse_required_body(body) {
        Ok(payload) => payload,
        Err(response) => return response,
    };
    let Some(name) = payload.name.as_deref().and_then(normalize_profile_name) else {
        return invalid_profile();
    };
    match state.auth_store().update_display_name(&user.id, &name) {
        ProfileUpdateOutcome::Updated(user) => {
            success_json(StatusCode::OK, ProfilePayload { user })
        }
        ProfileUpdateOutcome::Invalid | ProfileUpdateOutcome::Conflict => invalid_profile(),
        ProfileUpdateOutcome::NotFound => unauthorized(),
        ProfileUpdateOutcome::Unavailable => internal_error(),
    }
}

/// `POST /v1/auth/password`：已登录用户自助改密（字段名对齐旧网关）。
///
/// 认证来自有效 Bearer 令牌，目标账号固定为令牌用户，不接受任何 id 参数。语义：
/// - 账号当前没有口令哈希（如本地 owner）时允许首设，不要求 `old_password`；
/// - 账号已有口令（包括旧 bcrypt 摘要）时必须校验旧口令并拒绝新旧相同；
/// - 新口令必须满足既有 8–128 UTF-8 字节且含大写/小写/数字/特殊字符的策略；
/// - 成功时在同一存储事务内替换 Argon2id 哈希、清除 `must_change_password`、吊销该用户
///   **其他**全部令牌，并保留当前 Bearer 令牌；本请求不会返回新令牌或口令/哈希；
/// - 旧口令错误、弱口令、并发摘要冲突都不会写入新哈希或吊销任何令牌。
///
/// 状态码：
/// - 200：`{"success":true,"data":{"user":{...}}}`；
/// - 400 `invalid_current_password`：缺少/写错当前口令，或并发改密使旧摘要失效；
/// - 400 `invalid_password`：新口令缺失或不满足长度/字符组成策略；
/// - 400 `password_unchanged`：新口令与当前口令相同；
/// - 400 `bad_request`：请求体不是合法 JSON 或含未知字段；
/// - 401 `unauthorized`：缺少/无效/已吊销的 Bearer 令牌；
/// - 413 `payload_too_large`：请求体超过配置上限；
/// - 500 `internal_error`：存储失败或哈希生成失败（不携带口令/哈希细节）。
async fn change_auth_password(
    State(state): State<AppState>,
    headers: HeaderMap,
    request: Request,
) -> Response {
    let user = match require_authenticated(&state, &headers) {
        Ok(user) => user,
        Err(response) => return response,
    };
    let Some(token) = bearer_token(&headers) else {
        return unauthorized();
    };
    let body = match read_json_body(request, state.config().max_body_bytes).await {
        Ok(value) => value,
        Err(response) => return response,
    };
    let payload: ChangePasswordRequest = match parse_required_body(body) {
        Ok(payload) => payload,
        Err(response) => return response,
    };
    let Some(new_password) = payload.new_password.as_deref() else {
        return invalid_new_password();
    };
    if validate_new_password(new_password).is_err() {
        return invalid_new_password();
    }
    let old_password = payload.old_password.as_deref().unwrap_or("");
    match state
        .auth_store()
        .change_password(&user.id, &token, old_password, new_password)
    {
        PasswordChangeOutcome::Changed { user } => {
            success_json(StatusCode::OK, ProfilePayload { user })
        }
        PasswordChangeOutcome::CurrentPasswordRequired => current_password_required(),
        PasswordChangeOutcome::CurrentPasswordIncorrect | PasswordChangeOutcome::Conflict => {
            current_password_incorrect()
        }
        PasswordChangeOutcome::PasswordUnchanged => password_unchanged(),
        PasswordChangeOutcome::InvalidNewPassword => invalid_new_password(),
        PasswordChangeOutcome::NotFound => unauthorized(),
        PasswordChangeOutcome::Unavailable => internal_error(),
    }
}

/// 解析分页参数（`limit` ∈ 1..=[`MAX_SESSION_LIST_LIMIT`]，`offset` ≥ 0）。
fn parse_pagination(params: &HashMap<String, String>) -> Result<(usize, usize), Response> {
    let limit = match params.get("limit") {
        None => DEFAULT_SESSION_LIST_LIMIT,
        Some(raw) => match raw.trim().parse::<usize>() {
            Ok(value) if (1..=MAX_SESSION_LIST_LIMIT).contains(&value) => value,
            _ => return Err(bad_pagination()),
        },
    };
    let offset = match params.get("offset") {
        None => 0,
        Some(raw) => raw.trim().parse::<usize>().map_err(|_| bad_pagination())?,
    };
    Ok((limit, offset))
}

/// 400 `bad_request`：分页参数越界或不是整数。
fn bad_pagination() -> Response {
    error_response(
        StatusCode::BAD_REQUEST,
        ERROR_CODE_BAD_REQUEST,
        ERROR_MESSAGE_INVALID_PAGINATION,
    )
}

/// `GET /v1/sessions?limit=&offset=`：分页列出会话（按创建时间倒序）。
///
/// 状态码：
/// - 200：`{"success":true,"data":{"items":[...],"total":N,"limit":L,"offset":O}}`；
/// - 400 `bad_request`：`limit` 不在 1..=100 内、`offset` 不是非负整数。
/// - 401 `unauthorized`：缺少 Bearer 令牌，或令牌无效/已登出；
/// - 403 `forbidden`：当前角色缺少 `chat:read` 权限。
async fn list_sessions(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let user = match require_permission(&state, &headers, rbac::PERM_CHAT_READ) {
        Ok(user) => user,
        Err(response) => return response,
    };
    let (limit, offset) = match parse_pagination(&params) {
        Ok(pagination) => pagination,
        Err(response) => return response,
    };
    match state.session_store().try_list(&user, limit, offset) {
        Some(page) => success_json(StatusCode::OK, page),
        None => internal_error(),
    }
}

/// `POST /v1/sessions`：创建会话。
///
/// 请求体（可空）：`{"title":"..."}`；省略或空白时用 [`DEFAULT_SESSION_TITLE`]。
///
/// 状态码：
/// - 201：`{"success":true,"data":{"id":"sess_...","title":"...","created_at":"...","updated_at":"..."}}`；
/// - 400 `bad_request`：请求体不是合法 JSON、`title` 不是字符串或超过 200 字符；
/// - 401 `unauthorized`：缺少 Bearer 令牌，或令牌无效/已登出；
/// - 403 `forbidden`：当前角色缺少 `chat:write` 权限；
/// - 413 `payload_too_large`：请求体超限。
async fn create_session(
    State(state): State<AppState>,
    headers: HeaderMap,
    request: Request,
) -> Response {
    let user = match require_permission(&state, &headers, rbac::PERM_CHAT_WRITE) {
        Ok(user) => user,
        Err(response) => return response,
    };
    let max_body_bytes = state.config().max_body_bytes;
    let body = match read_json_body(request, max_body_bytes).await {
        Ok(value) => value,
        Err(response) => return response,
    };
    let payload: CreateSessionRequest = match parse_body(body) {
        Ok(payload) => payload,
        Err(response) => return response,
    };
    let title = match payload.title.as_deref().map(normalize_title) {
        None => DEFAULT_SESSION_TITLE.to_owned(),
        Some(Some(title)) => title,
        Some(None) => {
            return error_response(
                StatusCode::BAD_REQUEST,
                ERROR_CODE_BAD_REQUEST,
                ERROR_MESSAGE_INVALID_TITLE,
            );
        }
    };
    match state
        .session_store()
        .try_create(&user, NewSession { title })
    {
        Some(record) => success_json(StatusCode::CREATED, record),
        None => internal_error(),
    }
}

/// `GET /v1/sessions/{id}`：读取会话。
///
/// 状态码：
/// - 200：`{"success":true,"data":{...}}`；
/// - 401 `unauthorized`：缺少 Bearer 令牌，或令牌无效/已登出；
/// - 403 `forbidden`：当前角色缺少 `chat:read` 权限；
/// - 404 `not_found`：会话不存在。
async fn read_session(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    let user = match require_permission(&state, &headers, rbac::PERM_CHAT_READ) {
        Ok(user) => user,
        Err(response) => return response,
    };
    match state.session_store().get(&user, &id) {
        Some(record) => success_json(StatusCode::OK, record),
        None => session_not_found(),
    }
}

/// `DELETE /v1/sessions/{id}`：删除会话。
///
/// 状态码：
/// - 204：删除成功（无请求体）；
/// - 401 `unauthorized`：缺少 Bearer 令牌，或令牌无效/已登出；
/// - 403 `forbidden`：当前角色缺少 `chat:write` 权限；
/// - 404 `not_found`：会话不存在。
async fn delete_session(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    let user = match require_permission(&state, &headers, rbac::PERM_CHAT_WRITE) {
        Ok(user) => user,
        Err(response) => return response,
    };
    if state.session_store().delete(&user, &id) {
        StatusCode::NO_CONTENT.into_response()
    } else {
        session_not_found()
    }
}

/// `PATCH /v1/sessions/{id}`：重命名当前用户 / 租户的会话。
///
/// 请求体只接受 `{"title":"..."}`（`deny_unknown_fields`）：`title` 必须存在、为非空白字符串，
/// 且 trim 后不超过 [`crate::config::SESSION_TITLE_MAX_CHARS`] 个字符；合法标题 trim 后保存，
/// 并刷新会话 `updated_at`。缺失、空白、超长、类型不符、未知字段、非对象或非法 JSON 都返回
/// 400，且不修改会话。
///
/// 状态码：
/// - 200：`{"success":true,"data":{...}}`（更新后的会话记录）；
/// - 400 `bad_request`：标题缺失/非法/超长，或请求体不符合约定；
/// - 401 `unauthorized`：缺少 Bearer 令牌，或令牌无效/已登出；
/// - 403 `forbidden`：当前角色缺少 `chat:write` 权限；
/// - 404 `not_found`：会话不存在，或不属于当前用户 / 租户；
/// - 413 `payload_too_large`：请求体超过 `config.max_body_bytes`；
/// - 500 `internal_error`：存储不可用（不携带内部错误细节）。
async fn rename_session(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    request: Request,
) -> Response {
    let user = match require_permission(&state, &headers, rbac::PERM_CHAT_WRITE) {
        Ok(user) => user,
        Err(response) => return response,
    };
    let body = match read_json_body(request, state.config().max_body_bytes).await {
        Ok(value) => value,
        Err(response) => return response,
    };
    let payload: RenameSessionRequest = match parse_required_body(body) {
        Ok(payload) => payload,
        Err(response) => return response,
    };
    let Some(raw_title) = payload.title.as_deref() else {
        return invalid_title();
    };
    if raw_title.trim().is_empty() {
        return invalid_title();
    }
    let Some(title) = normalize_title(raw_title) else {
        return invalid_title();
    };
    match state.session_store().try_rename(&user, &id, &title) {
        MessageOutcome::Ok(record) => success_json(StatusCode::OK, record),
        MessageOutcome::NotFound => session_not_found(),
        MessageOutcome::Unavailable => internal_error(),
    }
}

/// `GET {preferences_path}`：读取当前认证用户 + 租户的 UI 偏好。
///
/// 没有保存过偏好时返回默认值（`chiron-dark` + `zh-CN`），不写入默认行。读取只依赖有效
/// Bearer 与 `chat:read` 权限；存储失败返回 500，绝不把故障当作默认值。
///
/// 状态码：
/// - 200：`{"success":true,"data":{"theme":"...","language":"..."}}`；
/// - 401 `unauthorized`：缺少 Bearer 令牌，或令牌无效/已登出；
/// - 403 `forbidden`：当前角色缺少 `chat:read` 权限；
/// - 500 `internal_error`：存储不可用（不携带内部错误细节）。
async fn read_preferences(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let user = match require_permission(&state, &headers, rbac::PERM_CHAT_READ) {
        Ok(user) => user,
        Err(response) => return response,
    };
    match state.preferences_store().try_load(&user) {
        Some(preferences) => success_json(StatusCode::OK, preferences),
        None => internal_error(),
    }
}

/// `PUT {preferences_path}`：覆盖保存当前认证用户 + 租户的 UI 偏好。
///
/// 请求体必须恰好包含 `theme` 与 `language` 两个字符串字段：
/// - `theme`：`chiron-light` / `chiron-dark`；
/// - `language`：`zh-CN` / `en-US` / `ar`。
///
/// 未知字段、缺失字段、类型不符、未知取值、非对象、空体或非法 JSON 都返回 400，且不修改已保存
/// 的偏好；只影响当前认证用户 + 租户的那一条记录。大于 `config.max_body_bytes` 的请求体按通用
/// 约定返回 413。
///
/// 状态码：
/// - 200：`{"success":true,"data":{"theme":"...","language":"..."}}`（落库后的偏好）；
/// - 400 `bad_request`：请求体不符合约定或取值不受支持；
/// - 401 `unauthorized`：缺少 Bearer 令牌，或令牌无效/已登出；
/// - 403 `forbidden`：当前角色缺少 `chat:write` 权限；
/// - 413 `payload_too_large`：请求体超过 `config.max_body_bytes`；
/// - 500 `internal_error`：存储失败（不携带内部错误细节，不假装保存成功）。
async fn save_preferences(
    State(state): State<AppState>,
    headers: HeaderMap,
    request: Request,
) -> Response {
    let user = match require_permission(&state, &headers, rbac::PERM_CHAT_WRITE) {
        Ok(user) => user,
        Err(response) => return response,
    };
    let body = match read_json_body(request, state.config().max_body_bytes).await {
        Ok(value) => value,
        Err(response) => return response,
    };
    let payload: SavePreferencesRequest = match parse_required_body(body) {
        Ok(payload) => payload,
        Err(response) => return response,
    };
    let preferences = UserPreferences::new(payload.theme, payload.language);
    if !preferences.is_valid() {
        return invalid_preferences();
    }
    match state.preferences_store().try_save(&user, &preferences) {
        Some(saved) => success_json(StatusCode::OK, saved),
        None => internal_error(),
    }
}

/// `GET {usage_path}?from=&to=`：读取当前认证用户 + 租户的真实 turn token 用量。
///
/// `from` / `to` 都是可选的 Unix 毫秒整数；区间为 `[from, to)`（`from` 闭、`to` 开），过滤列是
/// `turns.started_at`。缺省边界不设限；`from == to` 是合法的空区间。负值、非整数或
/// `from > to` 返回 400。没有匹配回合时返回全 0 与空数组，不返回错误。
///
/// 计数只来自数据库中真实的 `turns.input_tokens` / `turns.output_tokens`：任一为空的回合计入
/// `total.turns` 与 `turnsMissingTokens`，不估算补齐；结果不含价格、币种或预算字段。
///
/// 状态码：
/// - 200：`{"success":true,"data":{"from":...,"to":...,"total":{...},"days":[...],
///   "byStatus":[...],"byModel":[...]}}`；
/// - 400 `bad_request`：`from` / `to` 不是非负整数，或 `from > to`；
/// - 401 `unauthorized`：缺少 Bearer 令牌，或令牌无效/已登出；
/// - 403 `forbidden`：当前角色缺少 `chat:read` 权限；
/// - 500 `internal_error`：状态没有注入用量存储（例如默认内存状态），或存储失败/数据损坏
///   （不伪装成 0）。
async fn read_usage(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let user = match require_permission(&state, &headers, rbac::PERM_CHAT_READ) {
        Ok(user) => user,
        Err(response) => return response,
    };
    let query = match parse_usage_query(&params) {
        Ok(query) => query,
        Err(response) => return response,
    };
    let Some(usage) = state.usage_store() else {
        return internal_error();
    };
    match usage.try_usage(&user, &query) {
        Some(summary) => success_json(StatusCode::OK, summary),
        None => internal_error(),
    }
}

/// 解析用量范围查询参数：缺省合法，非负整数；同时给出时要求 `from <= to`。
fn parse_usage_query(params: &HashMap<String, String>) -> Result<UsageQuery, Response> {
    fn parse_bound(raw: Option<&String>) -> Result<Option<i64>, Response> {
        match raw {
            None => Ok(None),
            Some(raw) => match raw.parse::<i64>() {
                Ok(value) if value >= 0 => Ok(Some(value)),
                _ => Err(invalid_usage_range()),
            },
        }
    }

    let from = parse_bound(params.get("from"))?;
    let to = parse_bound(params.get("to"))?;
    if let (Some(from), Some(to)) = (from, to)
        && from > to
    {
        return Err(invalid_usage_range());
    }
    Ok(UsageQuery { from, to })
}

/// 400 `bad_request`：用量范围非法或反向。
fn invalid_usage_range() -> Response {
    error_response(
        StatusCode::BAD_REQUEST,
        ERROR_CODE_BAD_REQUEST,
        ERROR_MESSAGE_INVALID_USAGE_RANGE,
    )
}

/// `POST {notifications_path}/{id}/read` 成功响应的 `data`。
#[derive(Debug, Serialize)]
struct NotificationReadPayload {
    notification: NotificationRecord,
    unread: u64,
}

/// 解析通知列表的分页与过滤参数：`limit` 在 `1..=`[`MAX_NOTIFICATION_LIST_LIMIT`]（默认
/// [`DEFAULT_NOTIFICATION_LIST_LIMIT`]），`offset` 是非负 32 位整数（默认 0），
/// `unread` 只接受 `true` / `false`（也接受 `1` / `0`，默认 `false`）。
fn parse_notification_query(
    params: &HashMap<String, String>,
) -> Result<(u32, u32, bool), Response> {
    let limit = match params.get("limit") {
        None => DEFAULT_NOTIFICATION_LIST_LIMIT,
        Some(raw) => match raw.trim().parse::<u32>() {
            Ok(value) if (1..=MAX_NOTIFICATION_LIST_LIMIT).contains(&value) => value,
            _ => return Err(bad_pagination()),
        },
    };
    let offset = match params.get("offset") {
        None => 0,
        Some(raw) => match raw.trim().parse::<u32>() {
            Ok(value) => value,
            Err(_) => return Err(bad_pagination()),
        },
    };
    let unread_only = match params.get("unread") {
        None => false,
        Some(raw) => match raw.trim() {
            "true" | "1" => true,
            "false" | "0" => false,
            _ => return Err(invalid_notification_filter()),
        },
    };
    Ok((limit, offset, unread_only))
}

/// 400 `bad_request`：通知列表的 `unread` 过滤参数不是受支持的布尔值。
fn invalid_notification_filter() -> Response {
    error_response(
        StatusCode::BAD_REQUEST,
        ERROR_CODE_BAD_REQUEST,
        ERROR_MESSAGE_INVALID_NOTIFICATION_FILTER,
    )
}

/// 404 `not_found`：通知不存在，或不属于当前用户 + 租户（不泄漏存在性）。
fn notification_not_found() -> Response {
    error_response(
        StatusCode::NOT_FOUND,
        ERROR_CODE_NOT_FOUND,
        ERROR_MESSAGE_NOT_FOUND,
    )
}

/// `GET {notifications_path}?limit=&offset=&unread=`：分页列出当前认证用户 + 租户的系统通知。
///
/// 响应 `data`：`{"items":[{...}],"total":N,"unread":N,"limit":L,"offset":O}`；`unread` 始终是
/// 全部未读数（不受 `unread=true` 过滤影响），`total` 是匹配过滤条件的总数。通知只由
/// 真实系统事件（回合失败 / 启动恢复中断的回合）产生，没有客户端创建入口。
///
/// 状态码：
/// - 200：通知列表；
/// - 400 `bad_request`：`limit` 不在 1..=100、`offset` 不是非负 32 位整数，或 `unread` 非法；
/// - 401 `unauthorized`：缺少 Bearer 令牌，或令牌无效/已登出；
/// - 403 `forbidden`：当前角色缺少 `chat:read` 权限；
/// - 500 `internal_error`：状态未注入通知存储，或存储不可用/数据损坏（不伪装成空列表）。
async fn list_notifications(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let user = match require_permission(&state, &headers, rbac::PERM_CHAT_READ) {
        Ok(user) => user,
        Err(response) => return response,
    };
    let (limit, offset, unread_only) = match parse_notification_query(&params) {
        Ok(query) => query,
        Err(response) => return response,
    };
    let Some(store) = state.notifications_store() else {
        return internal_error();
    };
    match store.try_list(&user, limit, offset, unread_only) {
        Some(page) => success_json(StatusCode::OK, page),
        None => internal_error(),
    }
}

/// `POST {notifications_path}/{id}/read`：把当前用户 + 租户的一条通知标记为已读。
///
/// 请求体只接受空 JSON 对象 `{}`；不需要也不接受其他字段（`deny_unknown_fields` 等价语义）。
/// 只读当前 `AuthUser` 的 `id` + `tenant_id` 范围内的通知：不存在或属于他人的 id 返回 404，
/// 不泄漏存在性；已经读过的通知幂等返回原记录与首次 `read_at`。标记成功返回
/// `{"notification":{...},"unread":N}`，`unread` 是操作后的真实未读数。
///
/// 状态码：
/// - 200：`{"success":true,"data":{"notification":{...},"unread":N}}`；
/// - 400 `bad_request`：请求体不是 `{}`（空体、`null`、数组、带字段对象、非法 JSON）；
/// - 401 `unauthorized`：缺少 Bearer 令牌，或令牌无效/已登出；
/// - 403 `forbidden`：当前角色缺少 `chat:write` 权限；
/// - 404 `not_found`：通知不存在或不属于当前用户 + 租户；
/// - 413 `payload_too_large`：请求体超过 `config.max_body_bytes`；
/// - 500 `internal_error`：存储未注入/不可用或数据损坏（不假装已读成功）。
async fn mark_notification_read(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    request: Request,
) -> Response {
    let user = match require_permission(&state, &headers, rbac::PERM_CHAT_WRITE) {
        Ok(user) => user,
        Err(response) => return response,
    };
    if let Err(response) = require_empty_object_body(request, state.config().max_body_bytes).await {
        return response;
    }
    if id.trim().is_empty() {
        return notification_not_found();
    }
    let Some(store) = state.notifications_store() else {
        return internal_error();
    };
    match store.try_mark_read(&user, &id) {
        NotificationMarkOutcome::Found {
            notification,
            unread,
        } => success_json(
            StatusCode::OK,
            NotificationReadPayload {
                notification,
                unread,
            },
        ),
        NotificationMarkOutcome::NotFound => notification_not_found(),
        NotificationMarkOutcome::Unavailable => internal_error(),
    }
}

/// `POST {notifications_path}/read-all`：把当前用户 + 租户的全部未读通知标记为已读。
///
/// 请求体只接受空 JSON 对象 `{}`。只影响当前 `AuthUser` 的 `id` + `tenant_id` 范围内的未读
/// 记录，不改写已读记录的 `read_at`（不覆盖首次已读时间）。响应
/// `{"updated":N,"unread":0,"readAt":<Unix 毫秒>}`：`updated` 是本次从新标记的条数，重复调用为
/// `0`，`readAt` 是本次写入的已读时间。
///
/// 状态码：
/// - 200：`{"success":true,"data":{"updated":N,"unread":N,"readAt":...}}`；
/// - 400 `bad_request`：请求体不是 `{}`；
/// - 401 `unauthorized`：缺少 Bearer 令牌，或令牌无效/已登出；
/// - 403 `forbidden`：当前角色缺少 `chat:write` 权限；
/// - 413 `payload_too_large`：请求体超过 `config.max_body_bytes`；
/// - 500 `internal_error`：存储未注入/不可用（不假装全部已读）。
async fn mark_all_notifications_read(
    State(state): State<AppState>,
    headers: HeaderMap,
    request: Request,
) -> Response {
    let user = match require_permission(&state, &headers, rbac::PERM_CHAT_WRITE) {
        Ok(user) => user,
        Err(response) => return response,
    };
    if let Err(response) = require_empty_object_body(request, state.config().max_body_bytes).await {
        return response;
    }
    let Some(store) = state.notifications_store() else {
        return internal_error();
    };
    match store.try_mark_all_read(&user) {
        Some(summary) => success_json(StatusCode::OK, summary),
        None => internal_error(),
    }
}

/// `DELETE {notifications_path}/{id}`：删除当前用户 + 租户的一条通知。
///
/// 只删除同时匹配当前 `AuthUser` 的 `id` + `tenant_id` 的通知；不存在、已经被删除或属于
/// 其他用户 / 租户的 id 都返回 404（不泄漏存在性，也不产生任何删除）。成功返回 200 与
/// `{"deleted":1,"unread":N,"total":N}`：`unread` / `total` 是删除后该作用域的真实未读数与
/// 总数，可直接用于未读徽标。删除未读通知会同步减少未读数；删除已读通知只减少总数。
///
/// 状态码：
/// - 200：`{"success":true,"data":{"deleted":1,"unread":N,"total":N}}`；
/// - 401 `unauthorized`：缺少 Bearer 令牌，或令牌无效/已登出；
/// - 403 `forbidden`：当前角色缺少 `chat:write` 权限；
/// - 404 `not_found`：通知不存在、已被删除或不属于当前用户 + 租户；
/// - 500 `internal_error`：存储未注入 / 不可用（不假装删除成功）。
async fn delete_notification(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    let user = match require_permission(&state, &headers, rbac::PERM_CHAT_WRITE) {
        Ok(user) => user,
        Err(response) => return response,
    };
    if id.trim().is_empty() {
        return notification_not_found();
    }
    let Some(store) = state.notifications_store() else {
        return internal_error();
    };
    match store.try_delete_notification(&user, &id) {
        NotificationDeleteOutcome::Deleted(summary) => success_json(StatusCode::OK, summary),
        NotificationDeleteOutcome::NotFound => notification_not_found(),
        NotificationDeleteOutcome::Unavailable => internal_error(),
    }
}

/// `POST {notifications_path}/clear-read`：清空当前用户 + 租户的全部已读通知。
///
/// 请求体只接受空 JSON 对象 `{}`。只删除当前 `AuthUser` 的 `id` + `tenant_id` 范围内
/// `read_at IS NOT NULL` 的通知；未读通知与其它用户 / 租户的通知不受影响。响应
/// `{"deleted":N,"unread":N,"total":N}`：`deleted` 是本次实际删除的条数（没有已读通知时为 0），
/// 其余是删除后的真实未读数与总数。
///
/// 状态码：
/// - 200：`{"success":true,"data":{"deleted":N,"unread":N,"total":N}}`；
/// - 400 `bad_request`：请求体不是 `{}`；
/// - 401 `unauthorized`：缺少 Bearer 令牌，或令牌无效/已登出；
/// - 403 `forbidden`：当前角色缺少 `chat:write` 权限；
/// - 413 `payload_too_large`：请求体超过 `config.max_body_bytes`；
/// - 500 `internal_error`：存储未注入/不可用（不假装清空成功）。
async fn clear_read_notifications(
    State(state): State<AppState>,
    headers: HeaderMap,
    request: Request,
) -> Response {
    let user = match require_permission(&state, &headers, rbac::PERM_CHAT_WRITE) {
        Ok(user) => user,
        Err(response) => return response,
    };
    if let Err(response) = require_empty_object_body(request, state.config().max_body_bytes).await {
        return response;
    }
    let Some(store) = state.notifications_store() else {
        return internal_error();
    };
    match store.try_clear_read_notifications(&user) {
        Some(summary) => success_json(StatusCode::OK, summary),
        None => internal_error(),
    }
}

/// `POST {notifications_path}/clear-all`：清空当前用户 + 租户的全部通知（含未读，不可恢复）。
///
/// 请求体只接受空 JSON 对象 `{}`。只删除当前 `AuthUser` 的 `id` + `tenant_id` 范围内的通知，
/// 其它用户 / 租户的通知不受影响。响应 `{"deleted":N,"unread":0,"total":0}`：`deleted` 是本次
/// 实际删除的条数（没有通知时为 0）。UI 在调用前必须让用户明确确认；网关不提供恢复或撤销。
///
/// 状态码：
/// - 200：`{"success":true,"data":{"deleted":N,"unread":0,"total":0}}`；
/// - 400 `bad_request`：请求体不是 `{}`；
/// - 401 `unauthorized`：缺少 Bearer 令牌，或令牌无效/已登出；
/// - 403 `forbidden`：当前角色缺少 `chat:write` 权限；
/// - 413 `payload_too_large`：请求体超过 `config.max_body_bytes`；
/// - 500 `internal_error`：存储未注入/不可用（不假装清空成功）。
async fn clear_all_notifications(
    State(state): State<AppState>,
    headers: HeaderMap,
    request: Request,
) -> Response {
    let user = match require_permission(&state, &headers, rbac::PERM_CHAT_WRITE) {
        Ok(user) => user,
        Err(response) => return response,
    };
    if let Err(response) = require_empty_object_body(request, state.config().max_body_bytes).await {
        return response;
    }
    let Some(store) = state.notifications_store() else {
        return internal_error();
    };
    match store.try_clear_all_notifications(&user) {
        Some(summary) => success_json(StatusCode::OK, summary),
        None => internal_error(),
    }
}

/// `GET /v1/sessions/{id}/messages`：按 `seq` 升序列出当前用户/租户会话的全部消息。
///
/// 响应不含原始 `metadata`，只输出 [`crate::MessageRecord`] 的白名单字段（assistant 的
/// `tool_calls`、tool 的 `tool_call_id` / `is_error`）；普通消息字段保持不变。
///
/// 状态码：
/// - 200：`{"success":true,"data":{"items":[...],"total":N}}`；
/// - 401 `unauthorized`：缺少 Bearer 令牌，或令牌无效/已登出；
/// - 403 `forbidden`：当前角色缺少 `chat:read` 权限；
/// - 404 `not_found`：会话不存在或不属于当前用户/租户；
/// - 500 `internal_error`：存储不可用（不携带内部错误细节）。
async fn list_messages(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    let user = match require_permission(&state, &headers, rbac::PERM_CHAT_READ) {
        Ok(user) => user,
        Err(response) => return response,
    };
    match state.session_store().try_list_messages(&user, &id) {
        MessageOutcome::Ok(list) => success_json(StatusCode::OK, list),
        MessageOutcome::NotFound => session_not_found(),
        MessageOutcome::Unavailable => internal_error(),
    }
}

/// 校验消息正文：空白视为空，按 UTF-8 字节限制长度；通过后原样返回（不 trim、不解释内容）。
fn validate_message_content(raw: Option<&str>) -> Option<&str> {
    let content = raw?;
    if content.trim().is_empty() || content.len() > MESSAGE_CONTENT_MAX_BYTES {
        return None;
    }
    Some(content)
}

/// 400 `bad_request`：消息正文缺失、为空白或超出长度上限。
fn invalid_message_content() -> Response {
    error_response(
        StatusCode::BAD_REQUEST,
        ERROR_CODE_BAD_REQUEST,
        ERROR_MESSAGE_INVALID_MESSAGE_CONTENT,
    )
}

/// `POST /v1/sessions/{id}/messages`：向当前用户/租户的会话追加一条 `role=user` 消息。
///
/// 请求体只接受 `{"content":"...","attachmentIds":["att_..."]}`：没有附件时 `content` 必须
/// 非空白且不超过 [`MESSAGE_CONTENT_MAX_BYTES`] 个 UTF-8 字节，原样保存（不 trim、不按
/// Markdown/HTML 解释）；带 `attachmentIds` 时 `content` 可为空（纯附件消息），非空时同样
/// 受 48 KiB 上限约束。附件上下文由服务端按真实字节渲染并追加进落库正文，消息与附件绑定
/// 在同一个事务里完成；附件必须属于该会话且尚未绑定，已绑定 / 重复 / 超数量 400 或 409，
/// 总字节超限 413，未知或他人的附件 / 会话 404。
///
/// 状态码：
/// - 201：`{"success":true,"data":{"id":"msg_...","session_id":"...","seq":1,"role":"user","content":"...","created_at":"..."}}`；
/// - 400 `bad_request`：请求体不是合法 JSON、字段不符/未知，或 `content` 缺失/为空白/超长；
/// - 401 `unauthorized`：缺少 Bearer 令牌，或令牌无效/已登出；
/// - 403 `forbidden`：当前角色缺少 `chat:write` 权限；
/// - 404 `not_found`：会话不存在或不属于当前用户/租户；
/// - 413 `payload_too_large`：请求体超过 `config.max_body_bytes`；
/// - 500 `internal_error`：存储不可用（不携带内部错误细节）。
async fn create_message(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    request: Request,
) -> Response {
    let user = match require_permission(&state, &headers, rbac::PERM_CHAT_WRITE) {
        Ok(user) => user,
        Err(response) => return response,
    };
    let max_body_bytes = state.config().max_body_bytes;
    let body = match read_json_body(request, max_body_bytes).await {
        Ok(value) => value,
        Err(response) => return response,
    };
    let payload: CreateMessageRequest = match parse_body(body) {
        Ok(payload) => payload,
        Err(response) => return response,
    };
    let attachment_ids = payload.attachment_ids;
    let content = if attachment_ids.is_empty() {
        match validate_message_content(payload.content.as_deref()) {
            Some(content) => content,
            None => return invalid_message_content(),
        }
    } else {
        // 带附件时允许纯附件消息（content 省略或为空白）；非空文本仍按原上限校验并原样保存。
        match payload.content.as_deref() {
            Some(raw) if !raw.trim().is_empty() => {
                if raw.len() > MESSAGE_CONTENT_MAX_BYTES {
                    return invalid_message_content();
                }
                raw
            }
            _ => "",
        }
    };
    if attachment_ids.is_empty() {
        return match state
            .session_store()
            .try_append_user_message(&user, &id, content)
        {
            MessageOutcome::Ok(message) => success_json(StatusCode::CREATED, message),
            MessageOutcome::NotFound => session_not_found(),
            MessageOutcome::Unavailable => internal_error(),
        };
    }
    let Some(attachments) = state.attachment_store() else {
        return internal_error();
    };
    match attachments.try_append_user_message(&user, &id, content, &attachment_ids) {
        AttachmentOutcome::Success(message) => success_json(StatusCode::CREATED, message),
        AttachmentOutcome::NotFound => session_not_found(),
        AttachmentOutcome::Invalid => crate::attachments::invalid_attachment(),
        AttachmentOutcome::TooLarge => crate::attachments::attachment_too_large(),
        AttachmentOutcome::Conflict => crate::attachments::attachment_conflict(),
        AttachmentOutcome::Unavailable => internal_error(),
    }
}

/// 400 `bad_request`：会话还没有任何 `user` 消息，不能发起回合。
fn user_message_required() -> Response {
    error_response(
        StatusCode::BAD_REQUEST,
        ERROR_CODE_BAD_REQUEST,
        ERROR_MESSAGE_NO_USER_MESSAGE,
    )
}

/// 503 `service_unavailable`：状态里没有注入 Agent/Provider。
fn agent_unavailable() -> Response {
    error_response(
        StatusCode::SERVICE_UNAVAILABLE,
        ERROR_CODE_AGENT_UNAVAILABLE,
        ERROR_MESSAGE_AGENT_UNAVAILABLE,
    )
}

/// 503 `provider_unavailable`：默认模型 Provider 存在但当前无法构造。
fn provider_unavailable_turn() -> Response {
    error_response(
        StatusCode::SERVICE_UNAVAILABLE,
        ERROR_CODE_PROVIDER_UNAVAILABLE,
        ERROR_MESSAGE_PROVIDER_UNAVAILABLE,
    )
}

/// 409 `turn_conflict`：同一 `(tenant, user, session)` 已有 active 回合；不含任何内部状态。
fn turn_conflict() -> Response {
    error_response(
        StatusCode::CONFLICT,
        ERROR_CODE_TURN_CONFLICT,
        ERROR_MESSAGE_TURN_CONFLICT,
    )
}

/// 读取并校验“只接受空 JSON 对象”的请求体：空体、`null`、非法 JSON、数组或带字段的对象
/// 都是 400；超过 `max_body_bytes` 为 413。与 [`read_json_body`] 不同，这里不接受空体。
async fn require_empty_object_body(
    request: Request,
    max_body_bytes: usize,
) -> Result<(), Response> {
    let bytes = to_bytes(request.into_body(), max_body_bytes)
        .await
        .map_err(|_| {
            error_response(
                StatusCode::PAYLOAD_TOO_LARGE,
                ERROR_CODE_PAYLOAD_TOO_LARGE,
                ERROR_MESSAGE_PAYLOAD_TOO_LARGE,
            )
        })?;
    match serde_json::from_slice::<Value>(&bytes) {
        Ok(Value::Object(map)) if map.is_empty() => Ok(()),
        _ => Err(invalid_request_body()),
    }
}

/// 读取并校验 turn 请求体：只接受空对象 `{}` 或 `{"attachmentIds":["att_..."]}`。
///
/// 与旧的 `{}` 校验保持同样的拒绝面：空体、`null`、数组、未知字段或非法 JSON 都是 400；
/// 超过 `max_body_bytes` 为 413。
async fn parse_create_turn_request(
    request: Request,
    max_body_bytes: usize,
) -> Result<CreateTurnRequest, Response> {
    let bytes = to_bytes(request.into_body(), max_body_bytes)
        .await
        .map_err(|_| {
            error_response(
                StatusCode::PAYLOAD_TOO_LARGE,
                ERROR_CODE_PAYLOAD_TOO_LARGE,
                ERROR_MESSAGE_PAYLOAD_TOO_LARGE,
            )
        })?;
    // 先按 JSON 值校验必须是对象：serde 的结构体反序列化也接受位置参数数组（例如 `[]`），
    // 直接 from_slice 会把 `[]` 当成默认值而放行，破坏旧的“只接受 JSON 对象”契约。
    let value: Value = serde_json::from_slice(&bytes).map_err(|_| invalid_request_body())?;
    if !value.is_object() {
        return Err(invalid_request_body());
    }
    serde_json::from_value::<CreateTurnRequest>(value).map_err(|_| invalid_request_body())
}

/// `POST /v1/sessions/{id}/turns`：对会话已持久化的消息执行一个文本 Agent 回合。
///
/// 请求体只接受空 JSON 对象 `{}` 或 `{"attachmentIds":["att_..."]}`（空体、`null`、数组、
/// 未知字段或非法 JSON 均为 400）。本接口**不追加** user 消息，直接使用该会话已落库的消息，
/// 因此至少需要一条 `user` 消息（否则 400）。带 `attachmentIds` 时，先把这些附件绑定到该
/// 会话最近一条用户消息（要求它当前没有附件；已有附件 / 附件已绑定返回 409
/// `attachment_conflict`），并把渲染后的附件上下文追加进这条消息；随后回合从历史读到的
/// 正文就是发给 Provider 的正文。绑定在发起回合之前提交；若之后回合因 503 / 409 未能开始，
/// 绑定仍然生效（消息已带附件上下文，下一次以 `{}` 发回合即可使用）。
/// 回合使用注入的 Provider（见 [`AppState::with_provider`]）与工具注册表
/// （见 [`crate::AgentService::with_tools`]，默认空表）；需要审批的工具通过
/// `POST .../approvals/{tool_call_id}` 决定，运行中的回合通过 `POST .../cancel` 取消。
/// 未注入 Agent/Provider 时 503。
///
/// 同一 `(tenant, user, session)` 同时只允许一个 active（含正在收尾落库的）回合；已有回合时
/// 新请求返回 409 `turn_conflict`，不创建回合、不写消息/事件、不调用 Provider。不同用户、
/// 租户或会话的回合互不阻塞；原回合结束（完成/失败/取消/存储失败/任务异常）后占用会被释放。
///
/// 回合在独立任务里执行（请求连接中断不打断落库）；Provider 失败、流中断或回合超时都会
/// 以 200 返回终态回合：`failed` 带脱敏/截断的 `error`，超时取消为 `cancelled`；只有存储
/// 故障或内部任务异常才返回 500。`data.messages` 只包含本回合新生成的 assistant / tool
/// 消息（按落库顺序）。
///
/// 回合运行期间，`AgentRuntime` 产生的运行事件由网关并发消费：每条先按既有脱敏规则落库
/// （`run_events`），成功后再以会话级作用域发布到 [`crate::EventBus`]，订阅
/// `GET /v1/events?session_id=...` 的 SSE 流可实时收到；事件落库失败时停止发布并取消
/// runtime，回合以 `failed` 收尾并返回 500。HTTP 响应仍是阻塞式 JSON，不等待 SSE 消费。
///
/// 状态码：
/// - 200：`{"success":true,"data":{"turn_id","status","messages","input_tokens","output_tokens","error"}}`；
/// - 400 `bad_request`：请求体不是 `{}` / `{"attachmentIds":[...]}`、附件 id 非法，或会话
///   没有任何 `user` 消息；
/// - 401 `unauthorized`：缺少 Bearer 令牌，或令牌无效/已登出；
/// - 403 `forbidden`：当前角色缺少 `chat:write` 权限，或 API Key 缺少 `tools:execute`；
/// - 404 `not_found`：会话不存在或不属于当前用户/租户；
/// - 409 `turn_conflict`：同一会话已有 active 回合；`409 attachment_conflict`：附件已绑定 /
///   最近一条用户消息已有附件（错误体为统一的 `success` / `code` / `error` / `message`
///   形状，不携带回合 id 等内部状态）；
/// - 413 `payload_too_large`：请求体超过 `config.max_body_bytes`；
/// - 500 `internal_error`：存储不可用（不携带内部错误细节）；
/// - 503 `service_unavailable`：未注入 Agent/Provider。
async fn create_turn(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    request: Request,
) -> Response {
    // 回合会运行工具并可能触发审批：API Key 需要 tools:execute（会话令牌仍只需 chat:write）。
    let user = match require_turn_permission(&state, &headers) {
        Ok(user) => user,
        Err(response) => return response,
    };
    let payload = match parse_create_turn_request(request, state.config().max_body_bytes).await {
        Ok(payload) => payload,
        Err(response) => return response,
    };
    if !payload.attachment_ids.is_empty() {
        let Some(attachments) = state.attachment_store() else {
            return internal_error();
        };
        match attachments.try_bind_to_latest_user_message(&user, &id, &payload.attachment_ids) {
            AttachmentOutcome::Success(_) => {}
            AttachmentOutcome::NotFound => return session_not_found(),
            AttachmentOutcome::Invalid => return crate::attachments::invalid_attachment(),
            AttachmentOutcome::TooLarge => return crate::attachments::attachment_too_large(),
            AttachmentOutcome::Conflict => return crate::attachments::attachment_conflict(),
            AttachmentOutcome::Unavailable => return internal_error(),
        }
    }
    match execute_turn(&state, &user, &id).await {
        Ok(turn) => success_json(StatusCode::OK, turn),
        Err(TurnFailure::SessionNotFound) => session_not_found(),
        Err(TurnFailure::NoUserMessage) => user_message_required(),
        Err(TurnFailure::TurnConflict) => turn_conflict(),
        Err(TurnFailure::AgentUnavailable) => agent_unavailable(),
        Err(TurnFailure::ProviderUnavailable) => provider_unavailable_turn(),
        Err(TurnFailure::StorageUnavailable) => internal_error(),
    }
}

/// `POST {sessions_path}/{id}/approvals/{tool_call_id}`：交付当前用户工具审批决定。
///
/// 需要有效 Bearer 与 `chat:write`；通过 API Key 认证时还必须同时拥有 `tools:execute`
/// （只有 `chat:read` + `chat:write` 的 Key 返回 403）。请求体是一个 JSON 对象，只接受：
/// - `decision`：必填，`approve` / `reject` / `edit`；
/// - `arguments`：可选；出现时必须能按引擎 [`ApprovalArguments`] 规范化为 JSON 对象
///   （对象本体或其 JSON 字符串），`edit` 必须提供；
/// - `reason`：可选字符串。
///
/// 未知决定、缺失/非法的 `arguments`、未知字段、非对象/空请求体或非法 JSON 都返回现有 400
/// 形状（不消费票据）。票据按当前认证用户的租户 + 用户 id + 路径里的会话 id + 路径里的
/// `tool_call_id` 查找：只有该作用域下仍 pending 的票据可决定；不存在、属于他人/他租户/
/// 其他会话、已消费或已清理的票据一律 404（不区分原因、不泄漏票据是否存在）。决定由服务端
/// 填回 `session_id` / `tool_call_id`，请求体不能覆盖它们。
///
/// 决定先写入 SQLite 审批记录（approve/edit → `running` 且 edit 记录编辑后的参数，reject →
/// `completed`），成功后才交付进程内等待者。已过期（等待超时、回合超时或服务重启恢复）的
/// 审批记录返回 409 `approval_expired`，不交付决定、不执行工具；用户应重新发起新回合，
/// 旧工具调用不会被自动重放。`GET {sessions_path}/{id}/pending-approvals` 可读取真实状态。
///
/// 状态码：
/// - 200：`{"success":true,"data":{"accepted":true}}`（决定已送达本回合的等待者）；
/// - 400 `bad_request`：请求体不合法或不是约定的决定形态；
/// - 401 `unauthorized`：缺少 Bearer 令牌，或令牌无效/已登出；
/// - 403 `forbidden`：当前角色缺少 `chat:write` 权限；
/// - 404 `not_found`：没有当前作用域下与路径匹配的 pending 审批票据（含已消费）；
/// - 409 `approval_expired`：审批记录已过期/被启动恢复标为 `expired`，工具未执行；
/// - 413 `payload_too_large`：请求体超过 `config.max_body_bytes`。
async fn decide_turn_approval(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((id, tool_call_id)): Path<(String, String)>,
    request: Request,
) -> Response {
    // 交付工具审批决定属于工具执行面：API Key 需要 tools:execute（会话令牌仍只需 chat:write）。
    let user = match require_turn_permission(&state, &headers) {
        Ok(user) => user,
        Err(response) => return response,
    };
    let body = match read_json_body(request, state.config().max_body_bytes).await {
        Ok(value) => value,
        Err(response) => return response,
    };
    let ApprovalDecisionRequest {
        decision,
        arguments,
        reason,
    } = match parse_required_body::<ApprovalDecisionRequest>(body) {
        Ok(payload) => payload,
        Err(response) => return response,
    };
    let arguments = match arguments {
        None | Some(Value::Null) => None,
        Some(value) => match ApprovalArguments::from_value(&value) {
            Ok(arguments) => Some(arguments),
            Err(_) => return invalid_request_body(),
        },
    };
    if decision == ApprovalDecision::Edit && arguments.is_none() {
        return invalid_request_body();
    }
    if state.agent().is_none() {
        return session_not_found();
    }
    match decide_persisted_approval(
        &state,
        &user,
        &id,
        &tool_call_id,
        decision,
        arguments,
        reason,
    ) {
        ApprovalRouteOutcome::Accepted => {
            success_json(StatusCode::OK, ApprovalAcceptedPayload { accepted: true })
        }
        ApprovalRouteOutcome::NotFound => session_not_found(),
        // 过期/重启恢复后的审批记录：稳定 409，不交付决定、不执行工具。
        ApprovalRouteOutcome::Expired => approval_expired(),
        ApprovalRouteOutcome::Unavailable => internal_error(),
    }
}

/// `POST {sessions_path}/{id}/cancel`：取消当前用户在该会话下的 active 回合。
///
/// 需要有效 Bearer 与 `chat:write`；请求体只接受空 JSON 对象 `{}`（空体、`null`、数组、
/// 带字段对象或非法 JSON 均为 400）。只在当前认证用户的租户 + 用户 id + 会话 id 范围内查找
/// 仍在运行的回合并触发其 `CancelHandle`；被取消的回合仍由 `turns` 请求正常收尾为
/// `cancelled`（`run_events` 含 `cancelled` 终态，`turns` 落 `cancelled`，审批票据与 active
/// 登记被清理）。同一用户同一会话同时最多只有一个 active 回合（并发的新回合请求返回 409），
/// 因此命中的就是该作用域唯一的 active 回合；回合结束并清理后再次调用返回 404。
///
/// 状态码：
/// - 200：`{"success":true,"data":{"cancelled":true}}`（已向活动回合发出取消信号）；
/// - 400 `bad_request`：请求体不是 `{}`；
/// - 401 `unauthorized`：缺少 Bearer 令牌，或令牌无效/已登出；
/// - 403 `forbidden`：当前角色缺少 `chat:write` 权限；
/// - 404 `not_found`：当前用户 + 租户 + 会话下没有活动回合（含已结束/已清理）；
/// - 413 `payload_too_large`：请求体超过 `config.max_body_bytes`。
async fn cancel_turn(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    request: Request,
) -> Response {
    let user = match require_permission(&state, &headers, rbac::PERM_CHAT_WRITE) {
        Ok(user) => user,
        Err(response) => return response,
    };
    if let Err(response) = require_empty_object_body(request, state.config().max_body_bytes).await {
        return response;
    }
    let cancelled = state
        .agent()
        .is_some_and(|agent| agent.cancel_latest_turn(&user, &id));
    if cancelled {
        success_json(StatusCode::OK, CancelAcceptedPayload { cancelled: true })
    } else {
        session_not_found()
    }
}

/// `GET {health_path}`：健康检查。
async fn health() -> Json<Value> {
    Json(json!({ "status": HEALTH_STATUS_OK }))
}

/// 未匹配路由：返回 JSON 404。
async fn not_found() -> Response {
    error_response(
        StatusCode::NOT_FOUND,
        ERROR_CODE_NOT_FOUND,
        ERROR_MESSAGE_NOT_FOUND,
    )
}

/// `GET {events_path}`：SSE 事件流，先发 `ready`，随后按心跳间隔发存活帧并转发当前认证用户
/// 可见的总线事件。
///
/// 需要有效 Bearer 令牌与 `chat:read` 权限：令牌缺失/无效/已吊销统一 401，角色无权限 403。
/// 鉴权成功后按 [`AuthUser`] 订阅：默认只交付该用户的租户级/本人事件
/// （[`crate::EventBus::subscribe_for`]）；
/// 若带非空 `session_id` 查询参数，则把会话级事件收窄到该会话
/// （[`crate::EventBus::subscribe_for_session`]），租户级与本人用户级事件仍可见，其他用户
/// 或租户的事件始终不可见。空或纯空白的 `session_id` 视为未指定。`ready` / `heartbeat` /
/// 总线释放即断流的语义不变；注意浏览器 `EventSource` 不能设置 Authorization 头，本实现
/// 不接受 URL query token。
async fn events(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let user = match require_permission(&state, &headers, rbac::PERM_CHAT_READ) {
        Ok(user) => user,
        Err(response) => return response,
    };
    let session_id = params
        .get("session_id")
        .map(|value| value.trim())
        .filter(|value| !value.is_empty());
    let subscription = match session_id {
        Some(session_id) => state.event_bus().subscribe_for_session(&user, session_id),
        None => state.event_bus().subscribe_for(&user),
    };
    Sse::new(sse_stream(
        subscription,
        state
            .runtime_settings()
            .read()
            .map(|settings| settings.sse_heartbeat_interval())
            .unwrap_or(crate::config::DEFAULT_SSE_HEARTBEAT_INTERVAL),
    ))
    .into_response()
}
