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

pub mod agent;
pub mod auth;
pub mod config;
pub mod error;
pub mod events;
pub mod id;
mod login_rate_limit;
pub mod preferences;
pub mod rbac;
pub mod router;
pub mod server;
pub mod session;
pub mod sqlite;

use std::sync::Arc;

use chiron_engine::Provider;

pub use agent::{AgentService, FailClosedApprovalGate, TurnResponse};
pub use auth::{AuthStore, AuthUser, InMemoryAuthStore};
pub use config::Config;
pub use error::{ConfigError, GatewayError};
pub use events::{
    EventBus, EventRecvError, EventScope, EventSubscription, EventTryRecvError, ScopedEvent,
};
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
pub use sqlite::{SqliteAuthStore, SqlitePreferencesStore, SqliteSessionStore};

use crate::login_rate_limit::LoginRateLimiter;
use crate::preferences::InMemoryPreferencesStore as DefaultPreferencesStore;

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
    agent: Option<Arc<AgentService>>,
    sqlite_backed: bool,
    login_limiter: Arc<LoginRateLimiter>,
}

impl Default for AppState {
    fn default() -> Self {
        Self::new(Config::default())
    }
}

impl AppState {
    /// 用配置构造默认状态：新建事件总线 + 内存认证与会话存储。
    pub fn new(config: Config) -> Self {
        let login_limiter = Arc::new(LoginRateLimiter::new(
            config.login_rate_limit_max_attempts,
            config.login_rate_limit_window,
            config.login_rate_limit_max_keys,
        ));
        Self {
            events: EventBus::new(config::SSE_BROADCAST_CAPACITY),
            config,
            auth: Arc::new(InMemoryAuthStore::new()),
            sessions: Arc::new(InMemorySessionStore::new()),
            preferences: Arc::new(DefaultPreferencesStore::new()),
            agent: None,
            sqlite_backed: false,
            login_limiter,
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
        let sessions: Arc<dyn SessionStore> = Arc::new(SqliteSessionStore::new(store));
        let mut state = Self::with_services(config, events, auth, sessions);
        state.preferences = preferences;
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
        let login_limiter = Arc::new(LoginRateLimiter::new(
            config.login_rate_limit_max_attempts,
            config.login_rate_limit_window,
            config.login_rate_limit_max_keys,
        ));
        Self {
            config,
            events,
            auth,
            sessions,
            preferences: Arc::new(DefaultPreferencesStore::new()),
            agent: None,
            sqlite_backed: false,
            login_limiter,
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

    /// 替换认证存储，返回新的状态（配置、总线与另一份存储保持不变）。
    pub fn with_auth_store(mut self, auth: Arc<dyn AuthStore>) -> Self {
        self.auth = auth;
        self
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

    /// 事件总线：在路由之外发布事件时必须显式给出 [`EventScope`]；事件只会出现在作用域
    /// 内用户的 SSE 订阅中，不会跨租户或跨 owner 广播。
    pub fn event_bus(&self) -> &EventBus {
        &self.events
    }

    /// 运行时配置。
    pub fn config(&self) -> &Config {
        &self.config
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

    /// 进程内口令登录失败限流器；所有请求共享同一份状态。
    pub(crate) fn login_limiter(&self) -> &LoginRateLimiter {
        &self.login_limiter
    }
}
