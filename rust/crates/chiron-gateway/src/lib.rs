//! chiron-gateway：chiron 的 axum 0.8 网关。
//!
//! 提供的能力（路径均可通过 [`config`] 配置）：
//! - `GET /healthz`：健康检查，返回 `{"status":"ok"}`；
//! - `GET /v1/events`：SSE 事件流，需要有效 Bearer 令牌与 `chat:read` 权限；先发 `ready`，
//!   随后按配置间隔发心跳，并按认证用户过滤转发带作用域的总线事件（不接受 URL query
//!   token）；可选 `session_id` 查询参数把会话级事件收窄到该会话；
//! - `POST|GET|DELETE /v1/auth/session`：会话签发 / 读取 / 登出（默认内存实现，见 [`auth`]；
//!   桌面端通过 [`AppState::with_sqlite_store`] 使用 SQLite 持久化）；
//! - `GET|POST /v1/sessions` 与 `GET|DELETE /v1/sessions/{id}`：会话资源（默认内存实现，见 [`session`]）；
//! - `PATCH /v1/sessions/{id}`：重命名当前用户 + 租户的会话（只接受 `{"title":"..."}`，需要
//!   `chat:write`；空白/超长标题 400，未知或他人会话 404，返回更新后的会话记录）；
//! - `GET|PUT /v1/preferences`：读取 / 覆盖保存当前认证用户 + 租户的 UI 偏好
//!   （`{"theme":"chiron-light"|"chiron-dark","language":"zh-CN"|"en-US"|"ar"}`；默认内存实现，
//!   见 [`preferences`]；SQLite 持久化见 [`SqlitePreferencesStore`]）；需要 Bearer 令牌，
//!   读取要求 `chat:read`、保存要求 `chat:write`；未知字段/非法值 400，未认证 401，存储失败 500；
//! - `GET /v1/usage`：读取当前认证用户 + 租户的真实 turn token 用量（可选查询参数 `from` /
//!   `to`，Unix 毫秒，区间 `[from, to)`）；需要 Bearer 令牌与 `chat:read` 权限；非法/反向范围
//!   400，未认证 401，无权限 403，未注入存储或存储失败 500；只聚合 `turns` 已有的
//!   `input_tokens` / `output_tokens`（缺失值不估算），不含价格/预算；默认内存状态没有
//!   SQLite 数据，因此返回 500 而不是伪造 0；SQLite 实现见 [`SqliteUsageStore`]；
//! - `GET /v1/workspace/tree` 与 `GET /v1/workspace/file`：读取部署配置的工作区（由
//!   [`AppState::with_workspace`] 注入；CLI `--workspace` / 桌面 `CHIRON_WORKSPACE_ROOT`
//!   会传入，未配置时 503 `workspace_unavailable`）。列目录支持 `path`（默认 `.`）、
//!   `depth`（1–3，默认 1）与 `limit`（1–500，默认 100）；读文件通过 `path` 查询参数读取
//!   UTF-8 文本（上限 512 KiB；二进制/非 UTF-8 415，过大 413，越界或符号链接逃逸 400，
//!   不存在 404，I/O 失败 500）。两者都需要 Bearer 令牌与 `chat:read` 权限。**产品边界**：
//!   工作区是部署级共享资源（不是按用户/租户隔离的项目表），任何拥有 `chat:read` 的已认证
//!   用户都能读取同一配置根目录；多用户部署必须把该根目录视为共享数据。接口不接受任意
//!   本机路径参数，也不回退到进程当前目录或数据目录；详见 [`workspace`] 模块；
//! - `GET|POST /v1/sessions/{id}/messages`：按 `seq` 升序列出会话消息 / 追加一条 `role=user`
//!   消息（只接受 `{"content":"..."}`，空/超长 400，未知或他人会话 404，存储失败 500）；
//!   消息响应不包含原始 `metadata`，只按角色投影严格校验的白名单工具字段（assistant 的
//!   `tool_calls`、tool 的 `tool_call_id` / `is_error`），普通消息字段保持不变；
//! - `POST /v1/sessions/{id}/turns`：对会话已持久化的消息执行一个 Agent 回合（请求体只接受
//!   `{}`），需要 `chat:write`；成功返回 200 与回合结果（Provider 失败也是 200 + `failed`
//!   回合），未注入 Agent/Provider 时 503，没有 `user` 消息 400，未知或他人会话 404；
//!   同一 `(tenant, user, session)` 已有 active 回合时返回 409 `turn_conflict`（不创建回合、
//!   不写消息/事件、不调用 Provider）；不同用户/租户/会话互不阻塞；
//!   回合运行期间，运行事件逐条落库后立即以会话级作用域发布到事件总线（可经 SSE 实时
//!   消费）；HTTP 回合响应仍是阻塞式，在回合结束后返回；
//!   Agent 注入见 [`AppState::with_provider`] / [`AppState::with_agent`]（仅 SQLite 持久化
//!   状态生效）；工具注册见 [`AgentService::with_tools`]（默认空表，网关不内置任何工具）；
//! - `POST /v1/sessions/{id}/approvals/{tool_call_id}`：交付工具审批决定
//!   （`{"decision":"approve"|"reject"|"edit","arguments":...,"reason":...}`），需要
//!   `chat:write`；只允许当前用户 + 租户 + 会话下仍 pending 的票据，成功 200
//!   `{"accepted":true}`，其余（未知/已消费/属于他人）404，非法请求体 400；
//! - `POST /v1/sessions/{id}/cancel`：取消当前用户 + 租户 + 会话下的 active 回合
//!   （每会话最多一个；请求体只接受 `{}`），需要 `chat:write`；有活动回合 200
//!   `{"cancelled":true}`，否则 404；被取消的回合由 `turns` 请求以 `cancelled` 收尾并落库；
//!   会话与消息资源都需要有效 Bearer 令牌，按 [`rbac`] 校验 `chat:read` / `chat:write` 权限，
//!   并且只操作当前认证用户 `id` + `tenant_id` 范围内的记录；
//! - 未匹配路由：JSON 404。
//!
//! 所有魔法值（地址、限额、超时、心跳、路径、文案）集中在 [`config`] 模块。
//!
//! 口令登录安全：未知账号、无口令账号与错误口令都执行同参数 Argon2id 校验并返回相同 401；
//! 带口令的 `POST /v1/auth/session` 按规范化 identifier + 来源 IP 做进程内、有界的失败限流，
//! 达到阈值后窗口内返回 429（不调用口令校验、不签发令牌）。限流不写数据库、不跨进程/实例
//! 共享，也不影响本地 owner 免口令引导、会话读取/登出或其他接口。
//!
//! 状态注入：路由由 [`AppState`] 驱动，调用方可以在路由之外持有 [`EventBus`] 并以显式
//! [`EventScope`] 发布事件（不存在缺省作用域），或替换 [`auth::AuthStore`] /
//! [`session::SessionStore`] 的实现（例如换成 `chiron-store` 的 SQLite 版本）。

pub mod admin;
pub mod agent;
pub mod agents;
pub mod api_keys;
pub mod attachments;
pub mod auth;
pub mod config;
pub mod error;
pub mod events;
pub mod id;
pub mod knowledge;
pub mod knowledge_ingest;
mod login_rate_limit;
pub mod market;
pub mod mcp_plugins;
pub mod media;
pub mod media_complete;
pub mod memory;
pub mod memory_automation;
pub mod models;
pub mod notifications;
pub mod plugins;
pub mod preferences;
mod provider_registry;
pub mod rbac;
pub mod router;
pub mod server;
pub mod session;
pub mod settings;
pub mod skills;
pub mod sqlite;
pub mod system_admin;
pub mod two_factor;
pub mod usage;
pub mod workspace;

use std::sync::Arc;
use std::time::Instant;

use chiron_engine::Provider;
use chiron_engine::workspace::Workspace;

pub use admin::{
    ADMIN_AUDIT_PATH, ADMIN_SETTING_ITEM_PATH, ADMIN_SETTINGS_PATH, ADMIN_USER_ITEM_PATH,
    ADMIN_USERS_PATH, AdminOutcome, AdminStore, SqliteAdminStore,
};
pub use agent::{AgentService, FailClosedApprovalGate, TurnResponse};
pub use agents::{AgentOutcome, AgentStore, SqliteAgentStore};
pub use api_keys::{
    API_KEY_ALLOWED_PERMISSIONS, API_KEY_ITEM_PATH, API_KEY_TOKEN_PREFIX, API_KEYS_PATH,
    ApiKeyOutcome, ApiKeyStore, SqliteApiKeyStore,
};
pub use attachments::{AttachmentOutcome, AttachmentStore, SqliteAttachmentStore};
pub use auth::{AuthStore, AuthUser, InMemoryAuthStore};
pub use config::Config;
pub use error::{ConfigError, GatewayError};
pub use events::{
    EventBus, EventRecvError, EventScope, EventSubscription, EventTryRecvError, ScopedEvent,
};
pub use knowledge::{KnowledgeOutcome, KnowledgeStore};
pub use market::{MARKET_CATALOG_PATH, MARKET_PATH, MarketCatalogEntry, MarketCatalogPage};
pub use media::{MediaOutcome, MediaStore, SqliteMediaStore};
pub use memory::{MemoryOutcome, MemoryPage, MemoryRecord, MemoryStore, SqliteMemoryStore};
pub use notifications::{
    NotificationKind, NotificationMarkOutcome, NotificationPage, NotificationReadSummary,
    NotificationRecord, NotificationStore,
};
pub use plugins::{PluginOutcome, PluginPreferenceStore, SqlitePluginPreferenceStore};
pub use preferences::{
    AVAILABLE_LANGUAGES, AVAILABLE_THEMES, DEFAULT_LANGUAGE, DEFAULT_THEME,
    InMemoryPreferencesStore, PreferencesStore, UserPreferences,
};
pub use router::router;
pub use server::{init_tracing, serve};
pub use session::{
    AgentMessageRecord, InMemorySessionStore, MessageList, MessageOutcome, MessageRecord,
    MessageToolCall, SessionRecord, SessionStore,
};
pub use settings::{
    RuntimeSettingUpdateError, RuntimeSettingView, RuntimeSettingsView, SETTINGS_SCHEMA_VERSION,
    SettingKey,
};
pub use skills::{SkillOutcome, SkillStore};
pub use sqlite::{
    SqliteAuthStore, SqliteKnowledgeStore, SqliteNotificationStore, SqlitePreferencesStore,
    SqliteSessionStore, SqliteSkillStore, SqliteUsageStore,
};
pub use system_admin::{
    ADMIN_DATABASE_STATUS_PATH, ADMIN_DIAGNOSTICS_PATH, ADMIN_DIAGNOSTICS_SUMMARY_PATH,
    ADMIN_MONITOR_OVERVIEW_PATH, ADMIN_SERVICE_PATH, ADMIN_SYSTEM_PATH,
};
pub use two_factor::{TwoFactorKeyring, TwoFactorService, TwoFactorStatus};
pub use usage::{
    UsageDay, UsageModelBucket, UsageQuery, UsageStatusBucket, UsageStore, UsageSummary,
    UsageTotals,
};

/// 当前是否至少有一条可用的 Provider 路径（启动期环境变量回退或已注册默认 Provider）。
///
/// 需要 Agent 运行时壳已注入；不会发起网络请求，只校验/构造 Provider 配置。
pub fn runtime_provider_available(state: &AppState) -> bool {
    state.agent().is_some_and(|agent| {
        agent.has_fallback_provider()
            || provider_registry::resolve_turn_provider(state)
                .ok()
                .flatten()
                .is_some()
    })
}

use crate::login_rate_limit::LoginRateLimiter;
use crate::preferences::InMemoryPreferencesStore as DefaultPreferencesStore;
use crate::settings::{RuntimeSettings, RuntimeSettingsLoadError};

/// 路由共享状态：配置 + 事件总线 + 认证存储 + 会话存储 + 可选 Agent 服务 + 进程内登录限流。
///
/// `Clone` 很廉价：[`EventBus`] 按值克隆但共享同一个 broadcast 通道，两个存储用 [`Arc`]
/// 共享，因此调用方可以在路由之外持有总线、以显式作用域发布事件，或注入自定义存储实现。
/// Agent 服务同样用 [`Arc`] 共享，只能注入由 [`AppState::with_sqlite_store`] 构造的持久化
/// 状态。
#[derive(Clone)]
pub struct AppState {
    config: Config,
    events: EventBus,
    auth: Arc<dyn AuthStore>,
    sessions: Arc<dyn SessionStore>,
    preferences: Arc<dyn PreferencesStore>,
    usage: Option<Arc<dyn UsageStore>>,
    notifications: Option<Arc<dyn NotificationStore>>,
    memory: Option<Arc<dyn MemoryStore>>,
    knowledge: Option<Arc<dyn KnowledgeStore>>,
    skills: Option<Arc<dyn SkillStore>>,
    agents_store: Option<Arc<dyn AgentStore>>,
    admin: Option<Arc<dyn AdminStore>>,
    api_keys: Option<Arc<dyn ApiKeyStore>>,
    media_store: Option<Arc<dyn MediaStore>>,
    attachments: Option<Arc<dyn AttachmentStore>>,
    plugin_preferences: Option<Arc<dyn PluginPreferenceStore>>,
    model_providers: Option<Arc<chiron_store::SqliteStore>>,
    mcp_servers: Option<Arc<chiron_store::SqliteStore>>,
    settings_store: Option<Arc<chiron_store::SqliteStore>>,
    runtime_settings: Arc<std::sync::RwLock<RuntimeSettings>>,
    workspace: Option<Arc<Workspace>>,
    agent: Option<Arc<AgentService>>,
    probe: Arc<models::ProbeGate>,
    sqlite_backed: bool,
    started_at: Instant,
    started_at_unix_ms: i64,
    login_limiter: Arc<LoginRateLimiter>,
    two_factor: Option<Arc<TwoFactorService>>,
}

impl Default for AppState {
    fn default() -> Self {
        Self::new(Config::default())
    }
}

impl AppState {
    /// 用配置构造默认状态：新建事件总线 + 内存认证与会话存储。
    pub fn new(config: Config) -> Self {
        let runtime_settings = Arc::new(std::sync::RwLock::new(RuntimeSettings::from_config(
            &config,
        )));
        let login_limiter = Arc::new(LoginRateLimiter::new(Arc::clone(&runtime_settings)));
        let started_at = Instant::now();
        let started_at_unix_ms = chiron_store::now_ms();
        Self {
            events: EventBus::new(config::SSE_BROADCAST_CAPACITY),
            config,
            auth: Arc::new(InMemoryAuthStore::new()),
            sessions: Arc::new(InMemorySessionStore::new()),
            preferences: Arc::new(DefaultPreferencesStore::new()),
            usage: None,
            notifications: None,
            memory: None,
            knowledge: None,
            skills: None,
            agents_store: None,
            admin: None,
            api_keys: None,
            media_store: None,
            attachments: None,
            plugin_preferences: None,
            model_providers: None,
            mcp_servers: None,
            settings_store: None,
            runtime_settings,
            workspace: None,
            agent: None,
            probe: Arc::new(models::ProbeGate::new()),
            sqlite_backed: false,
            started_at,
            started_at_unix_ms,
            login_limiter,
            two_factor: None,
        }
    }

    /// 借用配置构造默认状态，便于沿用 `&Config` 形态的调用点。
    pub fn from_config(config: &Config) -> Self {
        Self::new(config.clone())
    }

    /// 用调用方注入的 SQLite 存储构造持久化状态：认证与会话存储共享同一个 [`chiron_store::SqliteStore`]。
    ///
    /// `store` 应已由调用方打开并完成迁移；本方法不另行打开数据库。状态及其路由释放后，
    /// 最后一个 `Arc<SqliteStore>` 释放即关闭数据库连接。
    ///
    /// 构造时调用 [`chiron_store::SqliteStore::recover_running_turns`]，把此前进程遗留的
    /// `running` 回合标记为 `failed`（`error` 为 [`config::TURN_RECOVERY_REASON`]），并记录
    /// 恢复数量；重复构造幂等，不会自动续跑旧回合。该维护调用只在网关构造入口执行，
    /// `SqliteStore::open` 不会自动恢复；失败时只记录一条不含底层错误细节的日志。
    ///
    /// 同一数据库上只应在启动时构造一次：若本进程已有回合正在运行（`turns.status = running`），
    /// 再次构造会把它们当作遗留回合标记为 `failed`；请勿在已有 active 回合时重建状态。
    pub fn with_sqlite_store(config: Config, store: Arc<chiron_store::SqliteStore>) -> Self {
        let runtime = match RuntimeSettings::load_from_store(&store, &config) {
            Ok(runtime) => runtime,
            Err(error) => {
                tracing::error!(%error, "failed to load persisted runtime settings; using startup config");
                RuntimeSettings::from_config(&config)
            }
        };
        Self::with_sqlite_store_and_runtime(config, store, runtime)
    }

    /// 与 [`AppState::with_sqlite_store`] 相同，但持久化运行时设置损坏/含未知键时返回错误。
    ///
    /// CLI 生产入口使用本方法，确保损坏配置在绑定端口/开始服务前以明确错误失败，而不是
    /// 回退默认值；桌面可逐步迁移到本方法。
    pub fn with_sqlite_store_checked(
        config: Config,
        store: Arc<chiron_store::SqliteStore>,
    ) -> Result<Self, RuntimeSettingsLoadError> {
        let runtime = RuntimeSettings::load_from_store(&store, &config)?;
        Ok(Self::with_sqlite_store_and_runtime(config, store, runtime))
    }

    fn with_sqlite_store_and_runtime(
        config: Config,
        store: Arc<chiron_store::SqliteStore>,
        runtime: RuntimeSettings,
    ) -> Self {
        let config = runtime.effective_config(&config);
        let events = EventBus::new(config::SSE_BROADCAST_CAPACITY);
        match store.recover_running_turns(config::TURN_RECOVERY_REASON) {
            Ok(0) => tracing::debug!("no interrupted running agent turns to recover"),
            Ok(recovered) => {
                tracing::warn!(
                    recovered,
                    "recovered interrupted running agent turns as failed"
                );
            }
            Err(_) => tracing::error!("failed to recover interrupted running agent turns"),
        }
        let auth: Arc<dyn AuthStore> = Arc::new(SqliteAuthStore::new(Arc::clone(&store)));
        let preferences: Arc<dyn PreferencesStore> =
            Arc::new(SqlitePreferencesStore::new(Arc::clone(&store)));
        let usage: Arc<dyn UsageStore> = Arc::new(SqliteUsageStore::new(Arc::clone(&store)));
        let notifications: Arc<dyn NotificationStore> =
            Arc::new(SqliteNotificationStore::new(Arc::clone(&store)));
        let memory: Arc<dyn MemoryStore> = Arc::new(SqliteMemoryStore::new(Arc::clone(&store)));
        let knowledge: Arc<dyn KnowledgeStore> =
            Arc::new(SqliteKnowledgeStore::new(Arc::clone(&store)));
        let skills: Arc<dyn SkillStore> = Arc::new(SqliteSkillStore::new(Arc::clone(&store)));
        let agents_store: Arc<dyn AgentStore> = Arc::new(SqliteAgentStore::new(Arc::clone(&store)));
        let admin: Arc<dyn AdminStore> = Arc::new(SqliteAdminStore::new(Arc::clone(&store)));
        let api_keys: Arc<dyn ApiKeyStore> = Arc::new(SqliteApiKeyStore::new(Arc::clone(&store)));
        let plugin_preferences: Arc<dyn PluginPreferenceStore> =
            Arc::new(SqlitePluginPreferenceStore::new(Arc::clone(&store)));
        let model_providers = Arc::clone(&store);
        let mcp_servers = Arc::clone(&store);
        let settings_store = Arc::clone(&store);
        let media_store: Option<Arc<dyn MediaStore>> = match config.media_root.clone() {
            Some(root) => match chiron_store::MediaVault::open(Arc::clone(&store), root) {
                Ok(vault) => Some(Arc::new(SqliteMediaStore::new(Arc::new(vault)))),
                Err(_) => {
                    tracing::error!(
                        "failed to initialize media storage; /v1/media will answer 500 until configured"
                    );
                    None
                }
            },
            None => None,
        };
        // Chat 附件：字节落在 media_root 下的 attachments/ 子目录；会话删除由 SQLite 会话
        // 适配器委托给同一仓储，连带清理附件文件。未配置 media_root 或初始化失败时附件路由
        // fail-closed（500），不会把元数据写进一个没有字节存储的库里。
        let attachment_vault: Option<Arc<chiron_store::AttachmentVault>> = match config
            .media_root
            .clone()
        {
            Some(root) => {
                match chiron_store::AttachmentVault::open(
                    Arc::clone(&store),
                    root.join("attachments"),
                ) {
                    Ok(vault) => Some(Arc::new(vault)),
                    Err(_) => {
                        tracing::error!(
                            "failed to initialize attachment storage; session attachments will answer 500 until configured"
                        );
                        None
                    }
                }
            }
            None => None,
        };
        let attachments: Option<Arc<dyn AttachmentStore>> =
            attachment_vault.as_ref().map(|vault| {
                Arc::new(SqliteAttachmentStore::new(Arc::clone(vault))) as Arc<dyn AttachmentStore>
            });
        let two_factor_store = Arc::clone(&store);
        let mut session_adapter = SqliteSessionStore::new(store);
        if let Some(vault) = attachment_vault {
            session_adapter = session_adapter.with_attachment_vault(vault);
        }
        let sessions: Arc<dyn SessionStore> = Arc::new(session_adapter);
        let keyring = match TwoFactorKeyring::from_env() {
            Ok(keyring) => keyring,
            Err(reason) => {
                tracing::error!(
                    %reason,
                    "invalid two-factor keyring; two-factor setup and verification will fail closed"
                );
                TwoFactorKeyring::empty()
            }
        };
        let two_factor = Arc::new(TwoFactorService::new(two_factor_store, keyring));
        let runtime_settings = Arc::new(std::sync::RwLock::new(runtime));
        let mut state = Self::with_services_and_runtime(
            config,
            events,
            auth,
            sessions,
            Arc::clone(&runtime_settings),
        );
        state.preferences = preferences;
        state.usage = Some(usage);
        state.notifications = Some(notifications);
        state.memory = Some(memory);
        state.knowledge = Some(knowledge);
        state.skills = Some(skills);
        state.agents_store = Some(agents_store);
        state.admin = Some(admin);
        state.api_keys = Some(api_keys);
        state.media_store = media_store;
        state.attachments = attachments;
        state.plugin_preferences = Some(plugin_preferences);
        state.model_providers = Some(model_providers);
        state.mcp_servers = Some(mcp_servers);
        state.settings_store = Some(settings_store);
        state.two_factor = Some(two_factor);
        state.sqlite_backed = true;
        state
    }

    /// 用注入的总线与存储构造状态（测试或替换持久化实现时使用）。
    pub fn with_services(
        config: Config,
        events: EventBus,
        auth: Arc<dyn AuthStore>,
        sessions: Arc<dyn SessionStore>,
    ) -> Self {
        let runtime_settings = Arc::new(std::sync::RwLock::new(RuntimeSettings::from_config(
            &config,
        )));
        Self::with_services_and_runtime(config, events, auth, sessions, runtime_settings)
    }

    fn with_services_and_runtime(
        config: Config,
        events: EventBus,
        auth: Arc<dyn AuthStore>,
        sessions: Arc<dyn SessionStore>,
        runtime_settings: Arc<std::sync::RwLock<RuntimeSettings>>,
    ) -> Self {
        let login_limiter = Arc::new(LoginRateLimiter::new(Arc::clone(&runtime_settings)));
        let started_at = Instant::now();
        let started_at_unix_ms = chiron_store::now_ms();
        Self {
            config,
            events,
            auth,
            sessions,
            preferences: Arc::new(DefaultPreferencesStore::new()),
            usage: None,
            notifications: None,
            memory: None,
            knowledge: None,
            skills: None,
            agents_store: None,
            admin: None,
            api_keys: None,
            media_store: None,
            attachments: None,
            plugin_preferences: None,
            model_providers: None,
            mcp_servers: None,
            settings_store: None,
            runtime_settings,
            workspace: None,
            agent: None,
            probe: Arc::new(models::ProbeGate::new()),
            sqlite_backed: false,
            started_at,
            started_at_unix_ms,
            login_limiter,
            two_factor: None,
        }
    }

    /// 注入 Agent 服务，返回新的状态。
    ///
    /// 只有由 [`AppState::with_sqlite_store`] 构造的持久化状态会启用注入的服务；内存状态与
    /// 其他自定义 [`SessionStore`] 状态会忽略注入并记录一条警告，`turns` 路由因此返回 503。
    /// `AgentService` 的 `Debug` 不输出 Provider 细节或密钥。
    pub fn with_agent(mut self, agent: AgentService) -> Self {
        if self.sqlite_backed {
            self.agent = Some(Arc::new(agent));
        } else {
            tracing::warn!(
                "agent service requires a SQLite-backed session store; injection ignored"
            );
        }
        self
    }

    /// 用 Provider 注入 Agent 服务（模型名可为 `None`，仅用于 `turns.model`）。
    ///
    /// 等价于 `with_agent(AgentService::new(provider).with_model(...))`，与
    /// [`AppState::with_agent`] 一样只在 SQLite 持久化状态上生效。
    pub fn with_provider(self, provider: Arc<dyn Provider>, model: Option<String>) -> Self {
        let mut agent = AgentService::new(provider);
        if let Some(model) = model {
            agent = agent.with_model(model);
        }
        self.with_agent(agent)
    }

    /// 已注入的 Agent 服务；未注入或状态不是 SQLite 持久化状态时为 `None`。
    pub fn agent(&self) -> Option<&Arc<AgentService>> {
        self.agent.as_ref()
    }

    /// Agent 服务是否已注入并可用。
    pub fn has_agent(&self) -> bool {
        self.agent.is_some()
    }

    /// 进程内模型探活闸门（同一时间只允许一个真实探活请求）。
    pub(crate) fn model_probe_gate(&self) -> &Arc<models::ProbeGate> {
        &self.probe
    }

    /// 部署级模型 Provider 注册表的 SQLite 存储；非 SQLite 状态为 `None`。
    ///
    /// 只有由 [`AppState::with_sqlite_store`] 构造的状态会注入；默认内存状态没有该存储，
    /// `/v1/models/providers*` 返回 503，运行时继续使用旧的环境变量 Provider。
    pub(crate) fn model_provider_store(&self) -> Option<&Arc<chiron_store::SqliteStore>> {
        self.model_providers.as_ref()
    }

    /// MCP server 配置的 SQLite 存储；非 SQLite 状态为 `None`。
    pub(crate) fn mcp_server_store(&self) -> Option<&Arc<chiron_store::SqliteStore>> {
        self.mcp_servers.as_ref()
    }

    /// 替换认证存储，返回新的状态（配置、总线与另一份存储保持不变）。
    pub fn with_auth_store(mut self, auth: Arc<dyn AuthStore>) -> Self {
        self.auth = auth;
        self
    }

    /// 用显式密钥环替换 2FA 加密密钥（测试或由宿主注入部署密钥时使用）。
    ///
    /// 只有由 [`AppState::with_sqlite_store`] 构造的持久化状态带有 2FA 存储，本方法才生效；
    /// 内存状态会忽略注入并记录一条警告。密钥列表第一个用于加密、全部用于解密；空列表
    /// 等价于“未配置密钥”（setup/登录验证 fail-closed）。生产环境优先使用环境变量
    /// [`two_factor::TWO_FACTOR_KEY_ENV`]，不要把密钥写进代码或配置文件。
    pub fn with_two_factor_keys(mut self, keys: Vec<[u8; 32]>) -> Self {
        if let Some(service) = self.two_factor.as_ref() {
            let store = Arc::clone(service.store());
            self.two_factor = Some(Arc::new(TwoFactorService::new(
                store,
                TwoFactorKeyring::new(keys),
            )));
        } else {
            tracing::warn!(
                "two-factor service requires a SQLite-backed state; key injection ignored"
            );
        }
        self
    }

    /// 用单个显式密钥替换 2FA 加密密钥；等价于 `with_two_factor_keys(vec![key])`。
    pub fn with_two_factor_key(self, key: [u8; 32]) -> Self {
        self.with_two_factor_keys(vec![key])
    }

    /// 已注入的 2FA 服务；内存/自定义存储状态为 `None`。
    pub fn two_factor(&self) -> Option<&Arc<TwoFactorService>> {
        self.two_factor.as_ref()
    }

    /// 替换会话存储，返回新的状态。
    pub fn with_session_store(mut self, sessions: Arc<dyn SessionStore>) -> Self {
        self.sessions = sessions;
        self
    }

    /// 替换偏好存储，返回新的状态。
    pub fn with_preferences_store(mut self, preferences: Arc<dyn PreferencesStore>) -> Self {
        self.preferences = preferences;
        self
    }

    /// 替换用量存储，返回新的状态。
    ///
    /// [`AppState::with_sqlite_store`] 已自动注入 SQLite 用量存储；默认内存状态没有用量存储，
    /// `GET /v1/usage` 在注入前返回 500（fail-closed，不伪造 0）。
    pub fn with_usage_store(mut self, usage: Arc<dyn UsageStore>) -> Self {
        self.usage = Some(usage);
        self
    }

    /// 替换系统通知存储，返回新的状态。
    ///
    /// [`AppState::with_sqlite_store`] 已自动注入 SQLite 通知存储；默认内存状态没有通知存储，
    /// 通知路由在注入前返回 500（fail-closed，不伪造空列表或已读成功）。
    pub fn with_notifications_store(mut self, notifications: Arc<dyn NotificationStore>) -> Self {
        self.notifications = Some(notifications);
        self
    }

    /// 替换手动记忆存储，返回新的状态。
    ///
    /// [`AppState::with_sqlite_store`] 已自动注入 SQLite 记忆存储；默认内存状态没有记忆
    /// 存储，`/v1/memories*` 在注入前返回 500（fail-closed，不伪造空列表或成功）。
    pub fn with_memory_store(mut self, memory: Arc<dyn MemoryStore>) -> Self {
        self.memory = Some(memory);
        self
    }

    /// 替换知识库 / 文档存储（按认证用户的 `id` + `tenant_id` 隔离）。
    ///
    /// [`AppState::with_sqlite_store`] 已自动注入 SQLite 知识库存储；默认内存状态没有该
    /// 存储，`/v1/knowledge/*` 在注入前返回 500（fail-closed，不伪造空列表或成功）。
    pub fn with_knowledge_store(mut self, knowledge: Arc<dyn KnowledgeStore>) -> Self {
        self.knowledge = Some(knowledge);
        self
    }

    /// 替换技能存储（按认证用户的 `id` + `tenant_id` 隔离）。
    ///
    /// [`AppState::with_sqlite_store`] 已自动注入 SQLite 技能存储；默认内存状态没有该
    /// 存储，`/v1/skills*` 在注入前返回 500（fail-closed，不伪造空列表或成功）。
    pub fn with_skills_store(mut self, skills: Arc<dyn SkillStore>) -> Self {
        self.skills = Some(skills);
        self
    }

    /// 替换 Agent Profiles 存储（按认证用户的 `id` + `tenant_id` 隔离）。
    ///
    /// [`AppState::with_sqlite_store`] 已自动注入 SQLite Agent 存储；默认内存状态没有该
    /// 存储，`/v1/agents*` 在注入前返回 500（fail-closed，不伪造空列表或成功）。
    pub fn with_agents_store(mut self, agents: Arc<dyn AgentStore>) -> Self {
        self.agents_store = Some(agents);
        self
    }

    /// 替换管理后台存储（用户列表 / 角色修改 / 审计列表）。
    ///
    /// [`AppState::with_sqlite_store`] 已自动注入 SQLite 管理存储；默认内存状态没有该
    /// 存储，`/v1/admin/*` 在注入前返回 500（fail-closed，不伪造空列表或成功）。
    pub fn with_admin_store(mut self, admin: Arc<dyn AdminStore>) -> Self {
        self.admin = Some(admin);
        self
    }

    /// 替换用户 API Key 存储（创建 / 列表 / 查询 / 吊销 / 认证）。
    ///
    /// [`AppState::with_sqlite_store`] 已自动注入 SQLite 实现；默认内存状态没有该存储，
    /// `/v1/api-keys*` 返回 500，Bearer 中的 API Key 也不会被接受（fail-closed）。
    pub fn with_api_key_store(mut self, api_keys: Arc<dyn ApiKeyStore>) -> Self {
        self.api_keys = Some(api_keys);
        self
    }

    /// 替换媒体存储（按认证用户的 `id` + `tenant_id` 隔离，字节存于独立的媒体目录）。
    ///
    /// [`AppState::with_sqlite_store`] 在 `Config::media_root`（环境变量
    /// `CHIRON_GATEWAY_MEDIA_ROOT`，必须是绝对路径）已配置时自动注入 SQLite + 目录实现；
    /// 未配置或初始化失败时没有该存储，`/v1/media*` 在注入前返回 500（fail-closed，不伪造
    /// 空列表或成功）。也可用本方法显式注入自定义 `MediaStore`。
    pub fn with_media_store(mut self, media: Arc<dyn MediaStore>) -> Self {
        self.media_store = Some(media);
        self
    }

    /// 替换 Chat 附件存储（按认证用户的 `id` + `tenant_id` + 会话隔离）。
    ///
    /// [`AppState::with_sqlite_store`] 在 `Config::media_root` 已配置时自动注入
    /// SQLite + `media_root/attachments` 目录实现；未配置或初始化失败时没有该存储，
    /// `/v1/sessions/{id}/attachments*` 与带 `attachmentIds` 的消息/回合在注入前返回 500
    /// （fail-closed，不会只存元数据而不存字节）。也可用本方法显式注入自定义实现。
    pub fn with_attachment_store(mut self, attachments: Arc<dyn AttachmentStore>) -> Self {
        self.attachments = Some(attachments);
        self
    }

    /// 替换工具启停偏好存储（按认证用户的 `id` + `tenant_id` 隔离）。
    ///
    /// [`AppState::with_sqlite_store`] 已自动注入 SQLite 实现；默认内存状态没有该存储，
    /// 此时 `GET /v1/plugins` 仍会返回真实工具清单（默认全部启用），但
    /// `PUT /v1/plugins/tools/{name}` 返回 503，`capabilities.toolPreferences` 为 `false`。
    pub fn with_plugin_preferences_store(
        mut self,
        preferences: Arc<dyn PluginPreferenceStore>,
    ) -> Self {
        self.plugin_preferences = Some(preferences);
        self
    }

    /// 注入部署配置的工作区根目录，返回新的状态。
    ///
    /// 工作区是部署级共享资源：CLI `serve --workspace <DIR>` 用
    /// [`Workspace::open_existing`] 校验现有目录，桌面端用 `CHIRON_WORKSPACE_ROOT` 或
    /// `<data_dir>/workspace` 准备目录后通过本方法传入。未注入时 `/v1/workspace/*` 返回
    /// 503 `workspace_unavailable`，不会回退到数据目录、进程当前目录或任意路径。
    ///
    /// 工作区 API 只接受工作区相对路径，并复用 engine 的 `safe_join`、canonicalize 与
    /// 符号链接逃逸检查；调用方必须按当前网关的权限模型把它视为所有已认证用户共享的
    /// 部署资源（读取要求 `chat:read`）。
    pub fn with_workspace(mut self, workspace: Arc<Workspace>) -> Self {
        self.workspace = Some(workspace);
        self
    }

    /// 事件总线：在路由之外发布事件时必须显式给出 [`EventScope`]；事件只会出现在作用域
    /// 内用户的 SSE 订阅中，不会跨租户或跨 owner 广播。
    pub fn event_bus(&self) -> &EventBus {
        &self.events
    }

    /// 运行时配置。
    pub fn config(&self) -> &Config {
        &self.config
    }

    /// 状态构造时的单调时钟起点，用于计算真实运行时长。
    pub fn started_at(&self) -> Instant {
        self.started_at
    }

    /// 状态构造时的 Unix 毫秒时间（墙钟）。
    pub fn started_at_unix_ms(&self) -> i64 {
        self.started_at_unix_ms
    }

    /// 自状态构造以来经过的时间。
    pub fn uptime(&self) -> std::time::Duration {
        self.started_at.elapsed()
    }

    /// 当前状态是否由 SQLite 持久化存储构造。
    pub fn is_sqlite_backed(&self) -> bool {
        self.sqlite_backed
    }

    /// 共享的类型化运行时设置（热更新项按请求读取；重启项保留当前生效值）。
    pub fn runtime_settings(&self) -> &Arc<std::sync::RwLock<RuntimeSettings>> {
        &self.runtime_settings
    }

    /// 运行时设置的 SQLite 持久化源；内存状态为 `None`。
    pub(crate) fn settings_store(&self) -> Option<&Arc<chiron_store::SqliteStore>> {
        self.settings_store.as_ref()
    }

    /// 认证存储。
    pub fn auth_store(&self) -> &Arc<dyn AuthStore> {
        &self.auth
    }

    /// 会话存储。
    pub fn session_store(&self) -> &Arc<dyn SessionStore> {
        &self.sessions
    }

    /// 偏好存储。
    pub fn preferences_store(&self) -> &Arc<dyn PreferencesStore> {
        &self.preferences
    }

    /// 用量存储；未注入（例如默认内存状态）时为 `None`。
    pub fn usage_store(&self) -> Option<&Arc<dyn UsageStore>> {
        self.usage.as_ref()
    }

    /// 系统通知存储；未注入（例如默认内存状态）时为 `None`。
    pub fn notifications_store(&self) -> Option<&Arc<dyn NotificationStore>> {
        self.notifications.as_ref()
    }

    /// 手动记忆存储；未注入（例如默认内存状态）时为 `None`。
    pub fn memory_store(&self) -> Option<&Arc<dyn MemoryStore>> {
        self.memory.as_ref()
    }

    /// 知识库 / 文档存储；未注入（例如默认内存状态）时为 `None`。
    pub fn knowledge_store(&self) -> Option<&Arc<dyn KnowledgeStore>> {
        self.knowledge.as_ref()
    }

    /// 技能存储；未注入（例如默认内存状态）时为 `None`。
    pub fn skills_store(&self) -> Option<&Arc<dyn SkillStore>> {
        self.skills.as_ref()
    }

    /// Agent Profiles 存储；未注入（例如默认内存状态）时为 `None`。
    pub fn agents_store(&self) -> Option<&Arc<dyn AgentStore>> {
        self.agents_store.as_ref()
    }

    /// 管理后台存储；未注入（例如默认内存状态）时为 `None`。
    pub fn admin_store(&self) -> Option<&Arc<dyn AdminStore>> {
        self.admin.as_ref()
    }

    /// 用户 API Key 存储；未注入（例如默认内存状态）时为 `None`。
    pub fn api_key_store(&self) -> Option<&Arc<dyn ApiKeyStore>> {
        self.api_keys.as_ref()
    }

    /// 媒体存储；未配置媒体目录或未注入时为 `None`。
    pub fn media_store(&self) -> Option<&Arc<dyn MediaStore>> {
        self.media_store.as_ref()
    }

    /// Chat 附件存储；未配置媒体目录或未注入时为 `None`。
    pub fn attachment_store(&self) -> Option<&Arc<dyn AttachmentStore>> {
        self.attachments.as_ref()
    }

    /// 工具启停偏好存储；未注入（例如默认内存状态）时为 `None`。
    pub fn plugin_preferences_store(&self) -> Option<&Arc<dyn PluginPreferenceStore>> {
        self.plugin_preferences.as_ref()
    }

    /// 已注入的工作区根目录；未配置时为 `None`。
    pub fn workspace(&self) -> Option<&Arc<Workspace>> {
        self.workspace.as_ref()
    }

    /// 进程内口令登录失败限流器；所有请求共享同一份状态。
    pub(crate) fn login_limiter(&self) -> &LoginRateLimiter {
        &self.login_limiter
    }
}
