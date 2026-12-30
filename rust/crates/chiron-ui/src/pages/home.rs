//! Home 页面（DSH Hero 风格的独立页面实体）。
//!
//! 本文件是 Home 页面的完整实现，**不依赖** `AppShell` 的私有字段，桌面与 wasm 共用：
//!
//! - [`HomePage`]：公开的 GPUI 实体（`Entity<HomePage>`），持有真实客户端与会话/用量状态；
//!   构造参数为 `(client, DshTheme, Lang)`，提供主题/语言 getter/setter 与 `refresh`。
//! - [`HomeController`]：无 GPUI 依赖的状态机，负责用户解析、会话列表第一页/下一页、
//!   创建会话与最近 7 天 Token 用量的真实结果和错误态；可在无窗口环境测试。
//! - [`HomeDataSource`]：Home 需要的最小数据源抽象；[`ClientHomeDataSource`] 包装真实
//!   `ChironClient`，测试注入小型 fake，不访问网络。
//! - [`HomeEvent`]：页面通过 GPUI `EventEmitter` 发出 `OpenSession { session_id }` 与
//!   `SessionCreated { session_id }`，宿主（Shell）订阅后负责在 Chat 中选中该会话、加载
//!   消息并切换导航；本文件不直接操作 Chat 或 Shell。
//!
//! # 真实数据
//!
//! - 当前用户：`current_session`（已有令牌）或 `bootstrap_local`（无令牌）；失败显示真实错误。
//! - 最近会话：`list_sessions`，第一页固定 [`HOME_SESSIONS_LIMIT`] 条，支持真实的
//!   `offset` 下一页加载；按网关返回顺序展示标题与 UTC 时间，不在客户端伪造数据或重排。
//! - 新建会话：真实 `create_session`（标题为空时由网关生成默认标题）；**只有**服务端返回
//!   非空会话 id 才发出 [`HomeEvent::SessionCreated`] 并触发列表刷新，失败只显示错误。
//! - Token 用量：`get_usage` 查询最近 7 天（[`HOME_USAGE_WINDOW_MS`]）的真实聚合；不支持或
//!   失败时显示对应状态，不显示 0 作为“成功”，也不显示任何金额/预算。
//!
//! # 视觉与交互
//!
//! 居中品牌区（Chiron 字母标 + 字标，不使用 DSH 鲸鱼/字标）、Hero 标题、DSH Composer 风格
//! 的新建会话卡片（真实标题输入框 + 主按钮，回车提交）、最近会话列表与用量卡片。所有颜色、
//! 圆角、字号、间距来自 [`DshPalette`] / `crate::dsh_tokens`，卡片为 0.5px 中性描边；
//! 业务蓝只用于焦点环与输入聚焦。已有的 [`crate::components::Button`]/`IconButton` 与
//! [`crate::icons::Icon`] 直接复用；会话行是带 `Role::Button`、`tab_index`、`track_focus`
//! 与 `on_click` 的状态化元素，GPUI 会为聚焦行合成 Enter/Space 点击。
//!
//! # 尚未完成
//!
//! 工作区选择、服务健康、模型分布均未在 Home 提供（没有真实数据源时不显示入口或数字）。
//! 登录表单不属于本页；未登录时只显示真实错误与重试。Chat 的接线由 Shell owner 完成。
//! 本文件自身不修改 `AppShell`，也未在浏览器/真实窗口中验证。

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
#[cfg(not(target_arch = "wasm32"))]
use std::time::{SystemTime, UNIX_EPOCH};

use chiron_client::{
    AuthUser, ChironClient, ClientError, CreateSessionRequest, SessionListResponse, SessionSummary,
    UsageQuery, UsageSummary,
};
use futures_util::future::join;
use gpui_kit::base::{LogicalStyledExt as _, StyledExt as _};
use gpui_kit::component::input::{InputEvent, InputState};
use gpui_kit::prelude::{
    FluentBuilder as _, InteractiveElement as _, StatefulInteractiveElement as _,
};
use gpui_kit::*;

use crate::chat::{format_session_time, user_display_name};
use crate::components::{
    Button, ButtonSize, IconButton, InputField, apply_type, color, elevation_shadows, focus_ring,
    keyed_focus_handle,
};
use crate::dsh_theme::{DshPalette, DshTheme, dsh_theme_for};
use crate::dsh_tokens::{
    DSH_HAIRLINE_WIDTH, DSH_RADIUS_LG, DSH_RADIUS_MD, DSH_RADIUS_PANEL, DSH_RADIUS_SM,
    DSH_RADIUS_XL, DSH_TYPE_BODY, DSH_TYPE_CONTROL, DSH_TYPE_CONTROL_STRONG, DSH_TYPE_DISPLAY,
    DSH_TYPE_MICRO, DSH_TYPE_SMALL, DSH_TYPE_TITLE_L, DSH_TYPE_TITLE_M, DshElevationKind,
};
use crate::i18n::{Lang, Msg, tr};
use crate::icons::{Icon, IconKind};
use crate::theme::ThemeName;

/// 首页一次向 `GET /v1/sessions` 请求的会话条数（网关允许 1..=100）。
pub const HOME_SESSIONS_LIMIT: u32 = 20;

/// 首页 Token 用量卡片查询的默认窗口：最近 7 天（Unix 毫秒）。
pub const HOME_USAGE_WINDOW_MS: i64 = 7 * 24 * 60 * 60 * 1000;

/// Home 内容列最大宽度（与 DSH 页面容器一致的 960px）。
const HOME_CONTENT_WIDTH: f32 = 960.0;

/// Hero 新建会话卡片的最大宽度。
const HOME_HERO_CARD_WIDTH: f32 = 640.0;

/// 首页数据源 future。
///
/// native 上与 `ChironClient` 的 `async_trait` 一致要求 `Send`；wasm 上与
/// `async_trait(?Send)` 一致不要求 `Send`。两种目标都只要求 `'a`。
#[cfg(not(target_arch = "wasm32"))]
pub type HomeFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// 首页数据源 future（wasm 版本，不要求 `Send`）。
#[cfg(target_arch = "wasm32")]
pub type HomeFuture<'a, T> = Pin<Box<dyn Future<Output = T> + 'a>>;

/// Home 页面需要的最小数据源抽象。
///
/// 每个方法都直接返回客户端原始结果，调用方（[`HomeController`]）把任何失败显式映射为
/// 错误态；实现不得把失败转换为“成功/全零”。测试可注入本地 fake，无需网络或 GPUI。
pub trait HomeDataSource: Send + Sync {
    /// 解析当前用户：已有令牌时校验 `/v1/auth/session`，否则尝试本地 owner bootstrap。
    fn resolve_user(&self) -> HomeFuture<'_, Result<AuthUser, ClientError>>;

    /// 拉取一页会话：`GET /v1/sessions?limit=&offset=`。
    fn list_sessions(
        &self,
        limit: u32,
        offset: u32,
    ) -> HomeFuture<'_, Result<SessionListResponse, ClientError>>;

    /// 真实创建会话：`POST /v1/sessions`。空标题由网关生成默认标题。
    fn create_session(
        &self,
        request: CreateSessionRequest,
    ) -> HomeFuture<'_, Result<SessionSummary, ClientError>>;

    /// 读取真实 Token 用量：`GET /v1/usage`。不支持查询的实现应返回
    /// [`ClientError::Unsupported`]（例如旧 client 的默认实现），不能用空用量冒充成功。
    fn get_usage(&self, query: UsageQuery) -> HomeFuture<'_, Result<UsageSummary, ClientError>>;
}

/// 包装真实 [`ChironClient`] 的 Home 数据源。
pub struct ClientHomeDataSource {
    client: Arc<dyn ChironClient>,
}

impl ClientHomeDataSource {
    /// 用真实客户端创建数据源。
    pub fn new(client: Arc<dyn ChironClient>) -> Self {
        Self { client }
    }

    /// 底层客户端。
    pub fn client(&self) -> &Arc<dyn ChironClient> {
        &self.client
    }
}

impl HomeDataSource for ClientHomeDataSource {
    fn resolve_user(&self) -> HomeFuture<'_, Result<AuthUser, ClientError>> {
        let client = self.client.clone();
        Box::pin(async move {
            // 与 Chat 的 resolve_user 完全一致的策略：有令牌先校验，没有令牌才尝试本地
            // owner bootstrap；绝不把 401 当成“未登录的空列表”。
            if client.is_authenticated() {
                client.current_session().await
            } else {
                client.bootstrap_local().await
            }
        })
    }

    fn list_sessions(
        &self,
        limit: u32,
        offset: u32,
    ) -> HomeFuture<'_, Result<SessionListResponse, ClientError>> {
        let client = self.client.clone();
        Box::pin(async move { client.list_sessions(limit, offset).await })
    }

    fn create_session(
        &self,
        request: CreateSessionRequest,
    ) -> HomeFuture<'_, Result<SessionSummary, ClientError>> {
        let client = self.client.clone();
        Box::pin(async move { client.create_session(&request).await })
    }

    fn get_usage(&self, query: UsageQuery) -> HomeFuture<'_, Result<UsageSummary, ClientError>> {
        let client = self.client.clone();
        Box::pin(async move { client.get_usage(&query).await })
    }
}

/// 面向界面的加载失败分类；不展示可能包含服务端文本的原始错误。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HomeFailure {
    /// 未登录、登录失效或本地没有会话令牌。
    Unauthenticated,
    /// 当前运行环境/客户端不支持该请求（例如没有用量查询能力）。
    Unsupported,
    /// 其余传输、网关或响应解析错误。
    Other,
}

impl HomeFailure {
    fn from_client_error(error: &ClientError) -> Self {
        match error {
            ClientError::Unauthenticated(_) => Self::Unauthenticated,
            ClientError::Unsupported(_) => Self::Unsupported,
            _ => Self::Other,
        }
    }
}

/// 一块数据的加载阶段。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum HomeLoad {
    /// 尚未开始。
    #[default]
    Idle,
    /// 正在加载；有旧数据时界面保留旧数据并显示刷新提示。
    Loading,
    /// 已就绪（数据可能为空）。
    Ready,
    /// 失败；错误分类由 [`HomeFailure`] 给出。
    Failed(HomeFailure),
}

impl HomeLoad {
    /// 失败分类；非失败态返回 `None`。
    pub fn failure(self) -> Option<HomeFailure> {
        match self {
            Self::Failed(failure) => Some(failure),
            _ => None,
        }
    }

    /// 是否正在加载。
    pub fn is_loading(self) -> bool {
        matches!(self, Self::Loading)
    }
}

/// Home 页面向宿主（Shell）发出的事件。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HomeEvent {
    /// 用户激活了已有会话：宿主应选中该会话、加载消息并切到 Chat。
    OpenSession {
        /// 会话 id（服务端返回的原始 id）。
        session_id: String,
    },
    /// 新会话已由网关真实创建：宿主应让 Chat 包含该会话、选中它并切到 Chat。
    SessionCreated {
        /// 服务端返回的新会话 id。
        session_id: String,
    },
}

/// 一次 `resolve_user → list_sessions + get_usage` 的结果。
///
/// `sessions` / `usage` 仅在用户解析成功后尝试；`None` 表示未发起该请求。
struct HomeRefreshOutcome {
    user: Result<AuthUser, HomeFailure>,
    sessions: Option<Result<SessionListResponse, HomeFailure>>,
    usage: Option<Result<UsageSummary, HomeFailure>>,
}

/// 解析当前用户；成功后再并发请求第一页会话与最近 7 天用量。
async fn fetch_refresh(source: &dyn HomeDataSource, usage_query: UsageQuery) -> HomeRefreshOutcome {
    let user = match source.resolve_user().await {
        Ok(user) => Ok(user),
        Err(error) => Err(HomeFailure::from_client_error(&error)),
    };
    if user.is_err() {
        return HomeRefreshOutcome {
            user,
            sessions: None,
            usage: None,
        };
    }
    let sessions = source.list_sessions(HOME_SESSIONS_LIMIT, 0);
    let usage = source.get_usage(usage_query);
    let (sessions, usage) = join(sessions, usage).await;
    HomeRefreshOutcome {
        user,
        sessions: Some(sessions.map_err(|error| HomeFailure::from_client_error(&error))),
        usage: Some(usage.map_err(|error| HomeFailure::from_client_error(&error))),
    }
}

/// Home 的无窗口状态机/控制器。
///
/// 保存真实接口结果与分阶段错误；所有写回都带请求代数，旧请求不会覆盖新状态。
pub struct HomeController {
    source: Arc<dyn HomeDataSource>,
    user: Option<AuthUser>,
    user_load: HomeLoad,
    sessions: Vec<SessionSummary>,
    sessions_total: Option<u64>,
    sessions_load: HomeLoad,
    sessions_has_more: bool,
    sessions_loading_more: bool,
    sessions_load_more_error: Option<HomeFailure>,
    usage: Option<UsageSummary>,
    usage_load: HomeLoad,
    creating: bool,
    create_error: Option<HomeFailure>,
    refresh_epoch: u64,
    load_more_epoch: u64,
    create_epoch: u64,
}

impl HomeController {
    /// 创建控制器；初始为空且未加载。
    pub fn new(source: Arc<dyn HomeDataSource>) -> Self {
        Self {
            source,
            user: None,
            user_load: HomeLoad::Idle,
            sessions: Vec::new(),
            sessions_total: None,
            sessions_load: HomeLoad::Idle,
            sessions_has_more: false,
            sessions_loading_more: false,
            sessions_load_more_error: None,
            usage: None,
            usage_load: HomeLoad::Idle,
            creating: false,
            create_error: None,
            refresh_epoch: 0,
            load_more_epoch: 0,
            create_epoch: 0,
        }
    }

    /// 数据源。
    pub fn source(&self) -> &Arc<dyn HomeDataSource> {
        &self.source
    }

    /// 当前用户；只在解析成功后存在。
    pub fn user(&self) -> Option<&AuthUser> {
        self.user.as_ref()
    }

    /// 当前用户解析阶段。
    pub fn user_load(&self) -> HomeLoad {
        self.user_load
    }

    /// 已加载的会话，保持网关返回顺序。
    pub fn sessions(&self) -> &[SessionSummary] {
        &self.sessions
    }

    /// 网关报告的总数（可能未知）。
    pub fn sessions_total(&self) -> Option<u64> {
        self.sessions_total
    }

    /// 第一页会话的加载阶段。
    pub fn sessions_load(&self) -> HomeLoad {
        self.sessions_load
    }

    /// 是否还有下一页会话。
    pub fn sessions_has_more(&self) -> bool {
        self.sessions_has_more
    }

    /// 是否正在加载下一页。
    pub fn sessions_loading_more(&self) -> bool {
        self.sessions_loading_more
    }

    /// 下一页加载失败的原因（已有会话保留）。
    pub fn sessions_load_more_error(&self) -> Option<HomeFailure> {
        self.sessions_load_more_error
    }

    /// Token 用量加载阶段。
    pub fn usage_load(&self) -> HomeLoad {
        self.usage_load
    }

    /// 最近 7 天的真实 Token 用量；仅成功时存在。
    pub fn usage(&self) -> Option<&UsageSummary> {
        self.usage.as_ref()
    }

    /// 是否正在创建会话。
    pub fn creating(&self) -> bool {
        self.creating
    }

    /// 最近一次创建失败的分类。
    pub fn create_error(&self) -> Option<HomeFailure> {
        self.create_error
    }

    /// 当前是否允许发起创建：未在创建中，且没有被明确判定为未登录。
    pub fn can_create(&self) -> bool {
        !self.creating
            && !matches!(
                self.user_load,
                HomeLoad::Failed(HomeFailure::Unauthenticated)
            )
    }

    /// 激活已加载的会话：返回应发给宿主的事件；未知或空 id 返回 `None`。
    ///
    /// 只对当前已加载（服务端返回过）的会话发出事件，避免打开不存在的会话。
    pub fn open_session(&self, session_id: &str) -> Option<HomeEvent> {
        let session_id = session_id.trim();
        if session_id.is_empty() {
            return None;
        }
        self.sessions
            .iter()
            .any(|session| session.id == session_id)
            .then(|| HomeEvent::OpenSession {
                session_id: session_id.to_owned(),
            })
    }

    /// 使用当前时间重新加载用户、第一页会话与最近 7 天用量。
    pub async fn refresh(&mut self) {
        self.refresh_with(last_seven_days_query(now_ms())).await;
    }

    /// 用指定用量窗口重新加载（供测试或宿主自定义窗口）。
    pub async fn refresh_with(&mut self, usage_query: UsageQuery) {
        let epoch = self.begin_refresh();
        let source = self.source.clone();
        let outcome = fetch_refresh(source.as_ref(), usage_query).await;
        self.apply_refresh(epoch, outcome);
    }

    /// 加载下一页会话；没有更多、正在加载或正在刷新时为空操作。
    pub async fn load_more(&mut self) {
        let Some((epoch, offset)) = self.begin_load_more() else {
            return;
        };
        let source = self.source.clone();
        let result = source
            .list_sessions(HOME_SESSIONS_LIMIT, offset)
            .await
            .map_err(|error| HomeFailure::from_client_error(&error));
        self.apply_load_more(epoch, result);
    }

    /// 真实创建会话；标题会先 `trim()`（空串表示由网关生成默认标题）。
    ///
    /// 成功（服务端返回非空 id）返回 [`HomeEvent::SessionCreated`]；失败或服务端未返回 id
    /// 时返回 `None` 并设置错误，**不会**产生成功事件。
    pub async fn create(&mut self, title: &str) -> Option<HomeEvent> {
        let epoch = self.begin_create()?;
        let source = self.source.clone();
        let request = CreateSessionRequest::new(title.trim());
        let result = source
            .create_session(request)
            .await
            .map_err(|error| HomeFailure::from_client_error(&error));
        self.apply_create(epoch, result)
    }

    fn begin_refresh(&mut self) -> u64 {
        self.refresh_epoch = self.refresh_epoch.wrapping_add(1);
        // 刷新会作废正在进行的“加载更多”，避免旧分页结果拼到新列表上。
        self.load_more_epoch = self.load_more_epoch.wrapping_add(1);
        self.sessions_loading_more = false;
        self.sessions_load_more_error = None;
        self.user_load = HomeLoad::Loading;
        self.sessions_load = HomeLoad::Loading;
        self.usage_load = HomeLoad::Loading;
        self.refresh_epoch
    }

    fn apply_refresh(&mut self, epoch: u64, outcome: HomeRefreshOutcome) -> bool {
        if epoch != self.refresh_epoch {
            return false;
        }
        let HomeRefreshOutcome {
            user,
            sessions,
            usage,
        } = outcome;
        match user {
            Ok(user) => {
                self.user = Some(user);
                self.user_load = HomeLoad::Ready;
                match sessions {
                    Some(Ok(response)) => {
                        let SessionListResponse {
                            sessions: page,
                            total,
                            ..
                        } = response;
                        let page_len = page.len();
                        self.sessions = page;
                        self.sessions_total = total;
                        self.sessions_load = HomeLoad::Ready;
                        self.sessions_has_more =
                            page_has_more(page_len, page_len, total, HOME_SESSIONS_LIMIT);
                        self.sessions_loading_more = false;
                        self.sessions_load_more_error = None;
                    }
                    Some(Err(failure)) => {
                        self.sessions_load = HomeLoad::Failed(failure);
                        self.sessions_loading_more = false;
                        self.sessions_load_more_error = None;
                        if failure == HomeFailure::Unauthenticated {
                            self.sessions.clear();
                            self.sessions_total = None;
                            self.sessions_has_more = false;
                        }
                        self.note_auth_failure(failure);
                    }
                    None => {
                        self.sessions_load = HomeLoad::Failed(HomeFailure::Other);
                        self.sessions_loading_more = false;
                        self.sessions_load_more_error = None;
                    }
                }
                match usage {
                    Some(Ok(summary)) => {
                        self.usage = Some(summary);
                        self.usage_load = HomeLoad::Ready;
                    }
                    Some(Err(failure)) => {
                        self.usage = None;
                        self.usage_load = HomeLoad::Failed(failure);
                        self.note_auth_failure(failure);
                    }
                    None => {
                        self.usage = None;
                        self.usage_load = HomeLoad::Failed(HomeFailure::Other);
                    }
                }
            }
            Err(failure) => {
                self.user = None;
                self.user_load = HomeLoad::Failed(failure);
                self.sessions.clear();
                self.sessions_total = None;
                self.sessions_has_more = false;
                self.sessions_load = HomeLoad::Failed(failure);
                self.sessions_loading_more = false;
                self.sessions_load_more_error = None;
                self.usage = None;
                self.usage_load = HomeLoad::Failed(failure);
            }
        }
        true
    }

    fn begin_load_more(&mut self) -> Option<(u64, u32)> {
        if self.sessions_loading_more || !self.sessions_has_more || self.sessions_load.is_loading()
        {
            return None;
        }
        self.sessions_loading_more = true;
        self.sessions_load_more_error = None;
        self.load_more_epoch = self.load_more_epoch.wrapping_add(1);
        Some((self.load_more_epoch, self.sessions.len() as u32))
    }

    fn apply_load_more(
        &mut self,
        epoch: u64,
        result: Result<SessionListResponse, HomeFailure>,
    ) -> bool {
        if epoch != self.load_more_epoch || !self.sessions_loading_more {
            return false;
        }
        match result {
            Ok(response) => {
                let SessionListResponse {
                    sessions: page,
                    total,
                    ..
                } = response;
                let page_len = page.len();
                self.sessions.extend(page);
                if total.is_some() {
                    self.sessions_total = total;
                }
                self.sessions_load = HomeLoad::Ready;
                self.sessions_loading_more = false;
                self.sessions_load_more_error = None;
                self.sessions_has_more = page_has_more(
                    self.sessions.len(),
                    page_len,
                    self.sessions_total,
                    HOME_SESSIONS_LIMIT,
                );
                true
            }
            Err(failure) => {
                self.sessions_loading_more = false;
                self.sessions_load_more_error = Some(failure);
                self.note_auth_failure(failure);
                true
            }
        }
    }

    fn begin_create(&mut self) -> Option<u64> {
        if !self.can_create() {
            return None;
        }
        self.creating = true;
        self.create_error = None;
        self.create_epoch = self.create_epoch.wrapping_add(1);
        Some(self.create_epoch)
    }

    fn apply_create(
        &mut self,
        epoch: u64,
        result: Result<SessionSummary, HomeFailure>,
    ) -> Option<HomeEvent> {
        if epoch != self.create_epoch || !self.creating {
            return None;
        }
        self.creating = false;
        match result {
            Ok(summary) if !summary.id.trim().is_empty() => {
                self.create_error = None;
                Some(HomeEvent::SessionCreated {
                    session_id: summary.id,
                })
            }
            Ok(_) => {
                self.create_error = Some(HomeFailure::Other);
                None
            }
            Err(failure) => {
                self.create_error = Some(failure);
                None
            }
        }
    }

    /// 任一子请求返回 401 时，客户端已经丢弃令牌；页面不再显示可能已过期的身份，
    /// 并使新建按钮进入禁用态，直到重试成功。
    fn note_auth_failure(&mut self, failure: HomeFailure) {
        if failure == HomeFailure::Unauthenticated {
            self.user = None;
            self.user_load = HomeLoad::Failed(HomeFailure::Unauthenticated);
        }
    }
}

fn page_has_more(loaded: usize, last_page_len: usize, total: Option<u64>, limit: u32) -> bool {
    if last_page_len == 0 {
        return false;
    }
    match total {
        Some(total) => (loaded as u64) < total,
        None => last_page_len >= limit as usize,
    }
}

fn last_seven_days_query(now_ms: i64) -> UsageQuery {
    let to = now_ms.max(0);
    let from = to.saturating_sub(HOME_USAGE_WINDOW_MS);
    UsageQuery::new().from_ms(from).to_ms(to)
}

#[cfg(not(target_arch = "wasm32"))]
fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|duration| i64::try_from(duration.as_millis()).ok())
        .unwrap_or(0)
}

/// 浏览器墙钟。裸 wasm 的 `SystemTime::now()` 会直接 trap；`Date.now()` 是真实的当前时间，
/// 不依赖宿主额外注入，因此 Web 端的“最近 7 天”用量窗口与桌面端语义一致。
#[cfg(target_arch = "wasm32")]
fn now_ms() -> i64 {
    js_sys::Date::now() as i64
}

/// Home 页面的独立 GPUI 实体。
///
/// # 构造与接入
///
/// ```ignore
/// let home = cx.new(|_| HomePage::new(client.clone(), dsh_theme_for(theme), lang));
/// let _home_sub = cx.subscribe(&home, |shell, _home, event: &HomeEvent, cx| {
///     let session_id = match event {
///         HomeEvent::OpenSession { session_id } | HomeEvent::SessionCreated { session_id } => session_id,
///     };
///     // Shell owner：让 Chat 的会话列表包含该会话（SessionCreated 时先刷新/合入），
///     // chat.select(session_id)、切到 Msg::NavChat 并启动消息加载；随后 cx.notify()。
///     let _ = (session_id, shell, cx);
/// });
/// // 每次渲染（或主题/语言变化后）：
/// // home.update(cx, |home, cx| { home.set_theme(dsh); home.set_lang(lang); home.ensure_loaded(cx); cx.notify(); });
/// // .child(home)
/// ```
///
/// 首次渲染会自动加载（幂等）；宿主也可以随时调用 [`HomePage::refresh`]。
pub struct HomePage {
    controller: HomeController,
    theme: DshTheme,
    lang: Lang,
    title_input: Option<Entity<InputState>>,
    title_placeholder_lang: Option<Lang>,
    _title_subscription: Option<Subscription>,
}

impl EventEmitter<HomeEvent> for HomePage {}

impl HomePage {
    /// 用真实客户端创建页面。`theme` 与 `lang` 由宿主当前主题/语言传入。
    pub fn new(client: Arc<dyn ChironClient>, theme: DshTheme, lang: Lang) -> Self {
        Self::from_source(Arc::new(ClientHomeDataSource::new(client)), theme, lang)
    }

    /// 用任意 [`HomeDataSource`] 创建页面（测试/宿主注入用）。
    pub fn from_source(source: Arc<dyn HomeDataSource>, theme: DshTheme, lang: Lang) -> Self {
        Self {
            controller: HomeController::new(source),
            theme,
            lang,
            title_input: None,
            title_placeholder_lang: None,
            _title_subscription: None,
        }
    }

    /// 当前 DSH 主题。
    pub fn theme(&self) -> DshTheme {
        self.theme
    }

    /// 设置 DSH 主题（宿主主题切换时调用；渲染直接使用）。
    pub fn set_theme(&mut self, theme: DshTheme) {
        self.theme = theme;
    }

    /// 按主题名设置（与 `AppShell::theme()` 配套使用）。
    pub fn set_theme_name(&mut self, theme: ThemeName) {
        self.theme = dsh_theme_for(theme);
    }

    /// 当前语言。
    pub fn lang(&self) -> Lang {
        self.lang
    }

    /// 设置语言。`ar` 的 RTL 布局方向由宿主同步（与 Shell 现有逻辑一致）。
    pub fn set_lang(&mut self, lang: Lang) {
        self.lang = lang;
    }

    /// 只读控制器，用于读取真实加载状态或做无窗口测试。
    pub fn controller(&self) -> &HomeController {
        &self.controller
    }

    /// 如果尚未开始加载，则启动首次加载；已加载/加载中/失败后调用为空操作。
    ///
    /// 渲染入口自动调用；宿主跳转到 Home 时也可以显式调用。
    pub fn ensure_loaded(&mut self, cx: &mut Context<Self>) {
        if matches!(self.controller.sessions_load(), HomeLoad::Idle) {
            self.start_refresh(cx);
        }
    }

    /// 强制重新加载用户、会话与 Token 用量（保留旧列表直到新结果到达）。
    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        self.start_refresh(cx);
    }

    /// 激活已加载的会话并向宿主发出 [`HomeEvent::OpenSession`]；返回是否发出事件。
    pub fn select_session(&mut self, session_id: &str, cx: &mut Context<Self>) -> bool {
        match self.controller.open_session(session_id) {
            Some(event) => {
                cx.emit(event);
                true
            }
            None => false,
        }
    }

    /// 以当前标题输入框的真实内容创建会话（空内容交给网关生成默认标题）。
    pub fn create_from_input(&mut self, cx: &mut Context<Self>) {
        let title = self.title_text(cx);
        self.start_create(title, cx);
    }

    /// 以给定标题创建会话；空串或仅空白时由网关生成默认标题。
    pub fn create_session(&mut self, title: impl Into<String>, cx: &mut Context<Self>) {
        self.start_create(title.into(), cx);
    }

    fn title_text(&self, cx: &App) -> String {
        self.title_input
            .as_ref()
            .map(|input| input.read(cx).value().to_string())
            .unwrap_or_default()
    }

    fn ensure_title_input(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let placeholder = home_text(self.lang, HomeTextKey::TitlePlaceholder);
        if let Some(input) = self.title_input.clone() {
            if self.title_placeholder_lang != Some(self.lang) {
                self.title_placeholder_lang = Some(self.lang);
                input.update(cx, |state, cx| {
                    state.set_placeholder(placeholder, window, cx);
                });
            }
            return;
        }
        let input = cx.new(|cx| InputState::new(window, cx).placeholder(placeholder));
        let subscription = cx.subscribe(
            &input,
            |this: &mut HomePage, _input, event: &InputEvent, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    this.create_from_input(cx);
                }
            },
        );
        self.title_input = Some(input);
        self._title_subscription = Some(subscription);
        self.title_placeholder_lang = Some(self.lang);
    }

    fn start_refresh(&mut self, cx: &mut Context<Self>) {
        let epoch = self.controller.begin_refresh();
        let source = self.controller.source().clone();
        let query = last_seven_days_query(now_ms());
        cx.spawn(async move |this, cx| {
            let outcome = fetch_refresh(source.as_ref(), query).await;
            let _ = this.update(cx, |home, cx| {
                home.controller.apply_refresh(epoch, outcome);
                cx.notify();
            });
        })
        .detach();
    }

    fn start_load_more(&mut self, cx: &mut Context<Self>) {
        let Some((epoch, offset)) = self.controller.begin_load_more() else {
            return;
        };
        let source = self.controller.source().clone();
        cx.spawn(async move |this, cx| {
            let result = source
                .list_sessions(HOME_SESSIONS_LIMIT, offset)
                .await
                .map_err(|error| HomeFailure::from_client_error(&error));
            let _ = this.update(cx, |home, cx| {
                home.controller.apply_load_more(epoch, result);
                cx.notify();
            });
        })
        .detach();
    }

    fn start_create(&mut self, title: String, cx: &mut Context<Self>) {
        let Some(epoch) = self.controller.begin_create() else {
            return;
        };
        let source = self.controller.source().clone();
        let request = CreateSessionRequest::new(title.trim());
        cx.spawn(async move |this, cx| {
            let result = source
                .create_session(request)
                .await
                .map_err(|error| HomeFailure::from_client_error(&error));
            let _ = this.update(cx, |home, cx| {
                let event = home.controller.apply_create(epoch, result);
                if let Some(event) = event {
                    // 先通知宿主打开新会话，再刷新本页列表/用量；刷新失败不影响已创建事实。
                    cx.emit(event);
                    home.start_refresh(cx);
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn on_refresh_click(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.start_refresh(cx);
    }

    fn on_create_click(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.create_from_input(cx);
    }

    fn on_load_more_click(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.start_load_more(cx);
    }

    fn retry_button(
        &self,
        id: &'static str,
        palette: DshPalette,
        lang: Lang,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        Button::outline(id, palette)
            .size(ButtonSize::Sm)
            .icon(IconKind::Refresh)
            .label(tr(lang, Msg::Retry))
            .on_click(cx.listener(Self::on_refresh_click))
            .into_any_element()
    }

    fn inline_refresh_error(
        &self,
        palette: DshPalette,
        lang: Lang,
        failure: HomeFailure,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let message = match failure {
            HomeFailure::Unauthenticated => home_text(lang, HomeTextKey::AuthRequiredBody),
            HomeFailure::Unsupported => tr(lang, Msg::ChatUnavailable),
            HomeFailure::Other => home_text(lang, HomeTextKey::LoadFailedBody),
        };
        div()
            .flex_row_dir(cx)
            .items_center()
            .flex_wrap()
            .w_full()
            .min_w_0()
            .gap(px(8.0))
            .px(px(10.0))
            .py(px(8.0))
            .rounded(px(DSH_RADIUS_MD))
            .bg(color(palette.interactive.hover))
            .child(
                Icon::new(IconKind::CircleAlert)
                    .size(14.0)
                    .color(color(palette.accessible.error)),
            )
            .child(
                apply_type(
                    div()
                        .flex_1()
                        .min_w_0()
                        .whitespace_normal()
                        .text_color(color(palette.accessible.error)),
                    DSH_TYPE_SMALL,
                )
                .child(message),
            )
            .child(
                Button::outline("home-sessions-inline-retry", palette)
                    .size(ButtonSize::Sm)
                    .label(tr(lang, Msg::Retry))
                    .on_click(cx.listener(Self::on_refresh_click)),
            )
            .into_any_element()
    }

    fn failure_block(
        &self,
        palette: DshPalette,
        lang: Lang,
        failure: HomeFailure,
        action: Option<AnyElement>,
    ) -> AnyElement {
        let (icon, icon_color, title, body) = match failure {
            HomeFailure::Unauthenticated => (
                IconKind::User,
                palette.label.secondary,
                home_text(lang, HomeTextKey::AuthRequiredTitle),
                home_text(lang, HomeTextKey::AuthRequiredBody),
            ),
            HomeFailure::Unsupported => (
                IconKind::CircleAlert,
                palette.label.secondary,
                tr(lang, Msg::ChatUnavailable),
                "",
            ),
            HomeFailure::Other => (
                IconKind::CircleAlert,
                palette.accessible.error,
                tr(lang, Msg::ChatLoadFailed),
                home_text(lang, HomeTextKey::LoadFailedBody),
            ),
        };
        message_block(palette, icon, icon_color, title, body, action)
    }

    fn render_hero(&self, palette: DshPalette, lang: Lang, cx: &mut Context<Self>) -> AnyElement {
        let creating = self.controller.creating();
        let can_create = self.controller.can_create();
        let user_name = self
            .controller
            .user()
            .map(user_display_name)
            .filter(|name| !name.trim().is_empty());
        let subtitle = match user_name {
            Some(name) => welcome_text(lang, &name),
            None => home_text(lang, HomeTextKey::HeroSubtitle).to_owned(),
        };
        let placeholder = home_text(lang, HomeTextKey::TitlePlaceholder);
        let input_slot: AnyElement = match self.title_input.as_ref() {
            Some(input) => div()
                .flex_1()
                .min_w_0()
                .child(
                    InputField::new(input, palette)
                        .disabled(creating)
                        .aria_label(placeholder)
                        .accessibility_id("home.session-title"),
                )
                .into_any_element(),
            None => div().flex_1().min_w_0().into_any_element(),
        };
        let create_label = if creating {
            tr(lang, Msg::ChatCreating)
        } else {
            tr(lang, Msg::NewSession)
        };
        let create_icon = if creating {
            IconKind::Spinner
        } else {
            IconKind::Plus
        };
        let composer = div()
            .id("home-new-session-card")
            .v_flex()
            .w_full()
            .max_w(px(HOME_HERO_CARD_WIDTH))
            .min_w_0()
            .gap(px(6.0))
            .p(px(8.0))
            .rounded(px(DSH_RADIUS_PANEL))
            .bg(color(palette.bg.input))
            .shadow(elevation_shadows(
                palette,
                DshElevationKind::Soft,
                palette.border.l4,
            ))
            .child(
                div()
                    .flex_row_dir(cx)
                    .items_center()
                    .w_full()
                    .min_w_0()
                    .gap(px(8.0))
                    .child(input_slot)
                    .child(
                        Button::primary("home-create-session", palette)
                            .label(create_label)
                            .icon(create_icon)
                            .disabled(!can_create)
                            .on_click(cx.listener(Self::on_create_click)),
                    ),
            )
            .when_some(self.controller.create_error(), |this, failure| {
                this.child(
                    div()
                        .flex_row_dir(cx)
                        .items_center()
                        .w_full()
                        .min_w_0()
                        .gap(px(6.0))
                        .px(px(6.0))
                        .pb(px(2.0))
                        .child(
                            Icon::new(IconKind::CircleAlert)
                                .size(14.0)
                                .color(color(palette.accessible.error)),
                        )
                        .child(
                            apply_type(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .whitespace_normal()
                                    .text_color(color(palette.accessible.error)),
                                DSH_TYPE_SMALL,
                            )
                            .child(create_failure_text(lang, failure)),
                        ),
                )
            });
        div()
            .id("home-hero")
            .v_flex()
            .items_center()
            .w_full()
            .min_w_0()
            .gap(px(16.0))
            .pt(px(20.0))
            .child(
                div()
                    .flex_row_dir(cx)
                    .items_center()
                    .gap(px(10.0))
                    .child(
                        div()
                            .size(px(36.0))
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded(px(DSH_RADIUS_LG))
                            .border(px(DSH_HAIRLINE_WIDTH))
                            .border_color(color(palette.border.l2))
                            .bg(color(palette.bg.layer_2))
                            .child(
                                apply_type(
                                    div().text_color(color(palette.label.primary)),
                                    DSH_TYPE_TITLE_M,
                                )
                                .child("C"),
                            ),
                    )
                    .child(
                        apply_type(
                            div().text_color(color(palette.label.primary)),
                            DSH_TYPE_TITLE_L,
                        )
                        .child(tr(lang, Msg::AppName)),
                    ),
            )
            .child(
                apply_type(
                    div()
                        .w_full()
                        .min_w_0()
                        .text_center()
                        .whitespace_normal()
                        .text_color(color(palette.label.primary)),
                    DSH_TYPE_DISPLAY,
                )
                .child(home_text(lang, HomeTextKey::HeroHeadline)),
            )
            .child(
                apply_type(
                    div()
                        .w_full()
                        .min_w_0()
                        .text_center()
                        .whitespace_normal()
                        .text_color(color(palette.label.secondary)),
                    DSH_TYPE_BODY,
                )
                .child(subtitle),
            )
            .child(div().w_full().flex().justify_center().child(composer))
            .into_any_element()
    }

    fn render_sessions(
        &self,
        window: &mut Window,
        palette: DshPalette,
        lang: Lang,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let load = self.controller.sessions_load();
        let sessions = self.controller.sessions();
        let total = self.controller.sessions_total();
        let has_more = self.controller.sessions_has_more();
        let loading_more = self.controller.sessions_loading_more();
        let load_more_error = self.controller.sessions_load_more_error();
        let failure = load.failure();
        let refreshing = load.is_loading();

        let mut body: Vec<AnyElement> = Vec::new();
        if sessions.is_empty() {
            match load {
                HomeLoad::Ready => body.push(message_block(
                    palette,
                    IconKind::FileText,
                    palette.label.secondary,
                    tr(lang, Msg::ChatEmptySessions),
                    home_text(lang, HomeTextKey::EmptyBody),
                    None,
                )),
                HomeLoad::Failed(failure) => {
                    let retry = self.retry_button("home-sessions-retry", palette, lang, cx);
                    body.push(self.failure_block(palette, lang, failure, Some(retry)));
                }
                HomeLoad::Idle | HomeLoad::Loading => {
                    body.push(sessions_skeleton(palette, lang, cx))
                }
            }
        } else {
            if let Some(failure) =
                failure.filter(|failure| *failure != HomeFailure::Unauthenticated)
            {
                body.push(self.inline_refresh_error(palette, lang, failure, cx));
            }
            if refreshing {
                body.push(
                    div()
                        .flex_row_dir(cx)
                        .items_center()
                        .gap(px(6.0))
                        .px(px(10.0))
                        .py(px(4.0))
                        .child(
                            Icon::new(IconKind::Spinner)
                                .size(14.0)
                                .color(color(palette.label.tertiary)),
                        )
                        .child(
                            apply_type(
                                div().text_color(color(palette.label.secondary)),
                                DSH_TYPE_SMALL,
                            )
                            .child(tr(lang, Msg::Loading)),
                        )
                        .into_any_element(),
                );
            }
            for (index, session) in sessions.iter().enumerate() {
                body.push(self.session_row(window, palette, lang, cx, index, session));
            }
        }

        let mut footer_children: Vec<AnyElement> = Vec::new();
        let show_load_more = has_more || loading_more || load_more_error.is_some();
        let count_text = total.map(|total| sessions_shown_text(lang, sessions.len(), total));
        if count_text.is_some() || show_load_more {
            let count_slot: AnyElement = match count_text {
                Some(text) => apply_type(
                    div()
                        .min_w_0()
                        .whitespace_normal()
                        .text_color(color(palette.label.secondary)),
                    DSH_TYPE_SMALL,
                )
                .child(text)
                .into_any_element(),
                None => div().into_any_element(),
            };
            footer_children.push(
                div()
                    .flex_1()
                    .min_w_0()
                    .child(count_slot)
                    .into_any_element(),
            );

            let mut right: Vec<AnyElement> = Vec::new();
            if let Some(failure) = load_more_error {
                right.push(
                    apply_type(
                        div()
                            .min_w_0()
                            .whitespace_normal()
                            .text_color(color(palette.accessible.error)),
                        DSH_TYPE_SMALL,
                    )
                    .child(load_more_failure_text(lang, failure))
                    .into_any_element(),
                );
            }
            if show_load_more {
                let label = if load_more_error.is_some() {
                    tr(lang, Msg::Retry)
                } else if loading_more {
                    tr(lang, Msg::Loading)
                } else {
                    home_text(lang, HomeTextKey::LoadMore)
                };
                right.push(
                    Button::outline("home-load-more", palette)
                        .size(ButtonSize::Sm)
                        .icon(IconKind::Refresh)
                        .label(label)
                        .disabled(loading_more)
                        .on_click(cx.listener(Self::on_load_more_click))
                        .into_any_element(),
                );
            }
            footer_children.push(
                div()
                    .flex_row_dir(cx)
                    .items_center()
                    .flex_wrap()
                    .gap(px(8.0))
                    .children(right)
                    .into_any_element(),
            );
        }
        let footer = if footer_children.is_empty() {
            None
        } else {
            Some(
                div()
                    .flex_row_dir(cx)
                    .flex_wrap()
                    .items_center()
                    .gap(px(8.0))
                    .w_full()
                    .min_w_0()
                    .px(px(6.0))
                    .pt(px(4.0))
                    .pb(px(2.0))
                    .children(footer_children),
            )
        };

        div()
            .id("home-sessions")
            .accessibility_id("home-sessions")
            .v_flex()
            .w_full()
            .min_w_0()
            .gap(px(4.0))
            .p(px(8.0))
            .rounded(px(DSH_RADIUS_XL))
            .border(px(DSH_HAIRLINE_WIDTH))
            .border_color(color(palette.border.l2))
            .bg(color(palette.bg.layer_1))
            .child(
                div()
                    .flex_row_dir(cx)
                    .items_center()
                    .gap(px(8.0))
                    .w_full()
                    .min_w_0()
                    .px(px(6.0))
                    .pt(px(4.0))
                    .child(
                        apply_type(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .text_color(color(palette.label.primary)),
                            DSH_TYPE_CONTROL_STRONG,
                        )
                        .child(tr(lang, Msg::HomeRecentSessions)),
                    )
                    .child(
                        IconButton::new(
                            "home-refresh",
                            palette,
                            IconKind::Refresh,
                            home_text(lang, HomeTextKey::Refresh),
                        )
                        .size(ButtonSize::Sm)
                        .disabled(matches!(load, HomeLoad::Loading))
                        .on_click(cx.listener(Self::on_refresh_click)),
                    ),
            )
            .children(body)
            .when_some(footer, |this, footer| this.child(footer))
            .into_any_element()
    }

    fn session_row(
        &self,
        window: &mut Window,
        palette: DshPalette,
        lang: Lang,
        cx: &mut Context<Self>,
        index: usize,
        session: &SessionSummary,
    ) -> AnyElement {
        let focus = keyed_focus_handle(
            window,
            cx,
            ElementId::Name(format!("__chiron_home_session_focus:{index}:{}", session.id).into()),
        );
        let title = session_label(session);
        let time = format_session_time(session.updated_at)
            .or_else(|| format_session_time(session.created_at));
        let aria_label = match &time {
            Some(time) => format!("{title}, {time}"),
            None => title.clone(),
        };
        let click_id = session.id.clone();
        let hover = palette.interactive.hover;
        let active = palette.interactive.active;
        let focus_color = color(palette.state.business_primary);
        let chevron = if lang.is_rtl() {
            IconKind::ChevronLeft
        } else {
            IconKind::ChevronRight
        };
        div()
            .id(("home-session-row", index))
            .role(Role::Button)
            .tab_index(0)
            .accessibility_id(format!("home.session.{index}"))
            .aria_label(aria_label)
            .track_focus(&focus)
            .flex_row_dir(cx)
            .items_center()
            .w_full()
            .min_w_0()
            .gap(px(12.0))
            .px(px(10.0))
            .py(px(8.0))
            .rounded(px(DSH_RADIUS_MD))
            .cursor_pointer()
            .hover(move |style| style.bg(color(hover)))
            .active(move |style| style.bg(color(active)))
            .focus_visible(move |style| style.shadow(vec![focus_ring(focus_color)]))
            .on_click(cx.listener(move |this, _: &ClickEvent, _window, cx| {
                if let Some(event) = this.controller.open_session(&click_id) {
                    cx.emit(event);
                }
            }))
            .child(
                div()
                    .size(px(28.0))
                    .flex_none()
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(px(DSH_RADIUS_SM))
                    .bg(color(palette.bg.layer_2))
                    .child(
                        Icon::new(IconKind::FileText)
                            .size(15.0)
                            .color(color(palette.label.secondary)),
                    ),
            )
            .child(
                apply_type(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_color(color(palette.label.primary)),
                    DSH_TYPE_CONTROL,
                )
                .child(title),
            )
            .when_some(time, |this, time| {
                this.child(
                    apply_type(
                        div().flex_none().text_color(color(palette.label.tertiary)),
                        DSH_TYPE_MICRO,
                    )
                    .child(time),
                )
            })
            .child(
                Icon::new(chevron)
                    .size(14.0)
                    .color(color(palette.label.tertiary)),
            )
            .into_any_element()
    }

    fn render_usage(&self, palette: DshPalette, lang: Lang, cx: &mut Context<Self>) -> AnyElement {
        let load = self.controller.usage_load();
        let body: AnyElement = match load {
            HomeLoad::Idle | HomeLoad::Loading => usage_skeleton(palette, lang, cx),
            HomeLoad::Failed(failure) => {
                let (icon, icon_color, message) = match failure {
                    HomeFailure::Unauthenticated => (
                        IconKind::User,
                        palette.label.secondary,
                        home_text(lang, HomeTextKey::AuthRequiredBody).to_owned(),
                    ),
                    HomeFailure::Unsupported => (
                        IconKind::Info,
                        palette.label.secondary,
                        home_text(lang, HomeTextKey::UsageUnavailable).to_owned(),
                    ),
                    HomeFailure::Other => (
                        IconKind::CircleAlert,
                        palette.accessible.error,
                        home_text(lang, HomeTextKey::UsageFailed).to_owned(),
                    ),
                };
                let action = if failure == HomeFailure::Unsupported {
                    None
                } else {
                    Some(
                        Button::outline("home-usage-retry", palette)
                            .size(ButtonSize::Sm)
                            .icon(IconKind::Refresh)
                            .label(tr(lang, Msg::Retry))
                            .on_click(cx.listener(Self::on_refresh_click))
                            .into_any_element(),
                    )
                };
                notice_row(palette, icon, icon_color, message, action, cx)
            }
            HomeLoad::Ready => match self.controller.usage() {
                Some(summary) if summary.total.turns == 0 => notice_row(
                    palette,
                    IconKind::Info,
                    palette.label.secondary,
                    home_text(lang, HomeTextKey::UsageEmpty).to_owned(),
                    None,
                    cx,
                ),
                Some(summary) => usage_stats(palette, lang, summary, cx),
                None => notice_row(
                    palette,
                    IconKind::Info,
                    palette.label.secondary,
                    home_text(lang, HomeTextKey::UsageEmpty).to_owned(),
                    None,
                    cx,
                ),
            },
        };
        div()
            .id("home-usage")
            .accessibility_id("home-usage")
            .v_flex()
            .w_full()
            .min_w_0()
            .gap(px(2.0))
            .rounded(px(DSH_RADIUS_XL))
            .border(px(DSH_HAIRLINE_WIDTH))
            .border_color(color(palette.border.l2))
            .bg(color(palette.bg.layer_1))
            .child(
                div()
                    .flex_row_dir(cx)
                    .items_center()
                    .gap(px(8.0))
                    .w_full()
                    .min_w_0()
                    .px(px(14.0))
                    .pt(px(10.0))
                    .pb(px(2.0))
                    .child(
                        apply_type(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .text_color(color(palette.label.primary)),
                            DSH_TYPE_CONTROL_STRONG,
                        )
                        .child(tr(lang, Msg::ChatUsage)),
                    )
                    .child(
                        apply_type(
                            div().flex_none().text_color(color(palette.label.tertiary)),
                            DSH_TYPE_SMALL,
                        )
                        .child(home_text(lang, HomeTextKey::UsageWindow)),
                    ),
            )
            .child(body)
            .into_any_element()
    }
}

impl Render for HomePage {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.ensure_loaded(cx);
        self.ensure_title_input(window, cx);

        let palette = self.theme.palette;
        let lang = self.lang;

        div()
            .id("home-page")
            .accessibility_id("home-page")
            .v_flex()
            .items_center()
            .flex_1()
            .min_h_0()
            .w_full()
            .overflow_y_scroll()
            .bg(color(palette.bg.base))
            .child(
                div()
                    .v_flex()
                    .w_full()
                    .max_w(px(HOME_CONTENT_WIDTH))
                    .min_w_0()
                    .gap(px(32.0))
                    .px(px(24.0))
                    .pt(px(28.0))
                    .pb(px(40.0))
                    .child(self.render_hero(palette, lang, cx))
                    .child(self.render_sessions(window, palette, lang, cx))
                    .child(self.render_usage(palette, lang, cx)),
            )
    }
}

fn message_block(
    palette: DshPalette,
    icon: IconKind,
    icon_color: &'static str,
    title: impl Into<SharedString>,
    body: &str,
    action: Option<AnyElement>,
) -> AnyElement {
    let title = title.into();
    div()
        .v_flex()
        .items_center()
        .w_full()
        .min_w_0()
        .gap(px(8.0))
        .px(px(16.0))
        .py(px(32.0))
        .child(
            div()
                .size(px(36.0))
                .flex()
                .items_center()
                .justify_center()
                .rounded(px(DSH_RADIUS_LG))
                .bg(color(palette.bg.layer_2))
                .child(Icon::new(icon).size(18.0).color(color(icon_color))),
        )
        .child(
            apply_type(
                div()
                    .text_center()
                    .whitespace_normal()
                    .text_color(color(palette.label.primary)),
                DSH_TYPE_CONTROL_STRONG,
            )
            .child(title),
        )
        .when(!body.is_empty(), |this| {
            this.child(
                apply_type(
                    div()
                        .text_center()
                        .whitespace_normal()
                        .text_color(color(palette.label.secondary)),
                    DSH_TYPE_SMALL,
                )
                .child(body.to_owned()),
            )
        })
        .when_some(action, |this, action| this.child(action))
        .into_any_element()
}

fn notice_row(
    palette: DshPalette,
    icon: IconKind,
    icon_color: &'static str,
    message: impl Into<SharedString>,
    action: Option<AnyElement>,
    cx: &App,
) -> AnyElement {
    let message = message.into();
    div()
        .flex_row_dir(cx)
        .flex_wrap()
        .items_center()
        .w_full()
        .min_w_0()
        .gap(px(8.0))
        .px(px(14.0))
        .py(px(14.0))
        .child(Icon::new(icon).size(16.0).color(color(icon_color)))
        .child(
            apply_type(
                div()
                    .flex_1()
                    .min_w(px(160.0))
                    .whitespace_normal()
                    .text_color(color(palette.label.secondary)),
                DSH_TYPE_SMALL,
            )
            .child(message),
        )
        .when_some(action, |this, action| this.child(action))
        .into_any_element()
}

fn sessions_skeleton(palette: DshPalette, lang: Lang, cx: &App) -> AnyElement {
    let mut rows: Vec<AnyElement> = Vec::new();
    for _ in 0..3 {
        rows.push(
            div()
                .flex_row_dir(cx)
                .items_center()
                .w_full()
                .min_w_0()
                .gap(px(12.0))
                .px(px(10.0))
                .py(px(10.0))
                .child(
                    div()
                        .size(px(28.0))
                        .flex_none()
                        .rounded(px(DSH_RADIUS_SM))
                        .bg(color(palette.bg.skeleton)),
                )
                .child(
                    div()
                        .v_flex()
                        .flex_1()
                        .min_w_0()
                        .gap(px(6.0))
                        .child(
                            div()
                                .h(px(10.0))
                                .w_full()
                                .max_w(px(260.0))
                                .rounded(px(999.0))
                                .bg(color(palette.bg.skeleton)),
                        )
                        .child(
                            div()
                                .h(px(8.0))
                                .w(px(120.0))
                                .rounded(px(999.0))
                                .bg(color(palette.bg.skeleton)),
                        ),
                )
                .into_any_element(),
        );
    }
    div()
        .v_flex()
        .items_center()
        .w_full()
        .min_w_0()
        .gap(px(2.0))
        .py(px(4.0))
        .child(
            div()
                .flex_row_dir(cx)
                .items_center()
                .gap(px(6.0))
                .px(px(10.0))
                .pb(px(4.0))
                .child(
                    Icon::new(IconKind::Spinner)
                        .size(14.0)
                        .color(color(palette.label.tertiary)),
                )
                .child(
                    apply_type(
                        div().text_color(color(palette.label.secondary)),
                        DSH_TYPE_SMALL,
                    )
                    .child(tr(lang, Msg::Loading)),
                ),
        )
        .children(rows)
        .into_any_element()
}

fn usage_skeleton(palette: DshPalette, lang: Lang, cx: &App) -> AnyElement {
    let mut cells: Vec<AnyElement> = Vec::new();
    for _ in 0..3 {
        cells.push(
            div()
                .v_flex()
                .flex_1()
                .min_w(px(96.0))
                .gap(px(6.0))
                .child(
                    div()
                        .h(px(18.0))
                        .w_full()
                        .max_w(px(120.0))
                        .rounded(px(DSH_RADIUS_SM))
                        .bg(color(palette.bg.skeleton)),
                )
                .child(
                    div()
                        .h(px(8.0))
                        .w(px(64.0))
                        .rounded(px(999.0))
                        .bg(color(palette.bg.skeleton)),
                )
                .into_any_element(),
        );
    }
    div()
        .v_flex()
        .w_full()
        .min_w_0()
        .gap(px(10.0))
        .px(px(14.0))
        .pt(px(4.0))
        .pb(px(14.0))
        .child(
            div()
                .flex_row_dir(cx)
                .flex_wrap()
                .items_start()
                .gap(px(20.0))
                .w_full()
                .min_w_0()
                .children(cells),
        )
        .child(
            div()
                .flex_row_dir(cx)
                .items_center()
                .gap(px(6.0))
                .child(
                    Icon::new(IconKind::Spinner)
                        .size(14.0)
                        .color(color(palette.label.tertiary)),
                )
                .child(
                    apply_type(
                        div().text_color(color(palette.label.secondary)),
                        DSH_TYPE_SMALL,
                    )
                    .child(tr(lang, Msg::Loading)),
                ),
        )
        .into_any_element()
}

fn usage_stats(palette: DshPalette, lang: Lang, summary: &UsageSummary, cx: &App) -> AnyElement {
    let total = summary.total;
    let stat = |value: u64, label: &'static str| {
        div()
            .v_flex()
            .flex_1()
            .min_w(px(96.0))
            .gap(px(2.0))
            .child(
                apply_type(
                    div().text_color(color(palette.label.primary)),
                    DSH_TYPE_TITLE_L,
                )
                .child(format_count(value)),
            )
            .child(
                apply_type(
                    div().text_color(color(palette.label.secondary)),
                    DSH_TYPE_SMALL,
                )
                .child(label),
            )
    };
    div()
        .v_flex()
        .w_full()
        .min_w_0()
        .gap(px(10.0))
        .px(px(14.0))
        .pt(px(4.0))
        .pb(px(14.0))
        .child(
            div()
                .flex_row_dir(cx)
                .flex_wrap()
                .items_start()
                .gap(px(20.0))
                .w_full()
                .min_w_0()
                .child(stat(total.turns, home_text(lang, HomeTextKey::UsageTurns)))
                .child(stat(total.input_tokens, tr(lang, Msg::ChatUsageInput)))
                .child(stat(total.output_tokens, tr(lang, Msg::ChatUsageOutput))),
        )
        .when(total.turns_missing_tokens > 0, |this| {
            this.child(
                div()
                    .flex_row_dir(cx)
                    .items_center()
                    .w_full()
                    .min_w_0()
                    .gap(px(6.0))
                    .child(
                        Icon::new(IconKind::TriangleAlert)
                            .size(14.0)
                            .color(color(palette.accessible.warning)),
                    )
                    .child(
                        apply_type(
                            div()
                                .flex_1()
                                .min_w_0()
                                .whitespace_normal()
                                .text_color(color(palette.accessible.warning)),
                            DSH_TYPE_SMALL,
                        )
                        .child(usage_missing_text(lang, total.turns_missing_tokens)),
                    ),
            )
        })
        .into_any_element()
}

/// 会话标题：空标题回退到服务端 id，不用占位文案伪造标题。
fn session_label(session: &SessionSummary) -> String {
    let title = session.title.trim();
    if !title.is_empty() {
        return title.to_owned();
    }
    let id = session.id.trim();
    if !id.is_empty() {
        return id.to_owned();
    }
    "—".to_owned()
}

fn create_failure_text(lang: Lang, failure: HomeFailure) -> &'static str {
    match failure {
        HomeFailure::Unauthenticated => tr(lang, Msg::ChatAuthRequired),
        HomeFailure::Unsupported => tr(lang, Msg::ChatUnavailable),
        HomeFailure::Other => tr(lang, Msg::ChatCreateFailed),
    }
}

fn load_more_failure_text(lang: Lang, failure: HomeFailure) -> &'static str {
    match failure {
        HomeFailure::Unauthenticated => home_text(lang, HomeTextKey::AuthRequiredBody),
        HomeFailure::Unsupported => tr(lang, Msg::ChatUnavailable),
        HomeFailure::Other => home_text(lang, HomeTextKey::LoadFailedBody),
    }
}

/// 在 Home 默认大小时欢迎已登录用户；没有姓名时使用中性的副标题。
fn welcome_text(lang: Lang, name: &str) -> String {
    match lang {
        Lang::ZhCn => format!("欢迎回来，{name}。"),
        Lang::EnUs => format!("Welcome back, {name}."),
        Lang::Ar => format!("مرحبًا بعودتك، {name}."),
    }
}

fn sessions_shown_text(lang: Lang, shown: usize, total: u64) -> String {
    match lang {
        Lang::ZhCn => format!("已显示 {shown} / {total} 个会话"),
        Lang::EnUs => format!("Showing {shown} of {total} chats"),
        Lang::Ar => format!("عرض {shown} من {total} محادثة"),
    }
}

fn usage_missing_text(lang: Lang, count: u64) -> String {
    let count = format_count(count);
    match lang {
        Lang::ZhCn => format!("另有 {count} 个回合缺少 Token 记录，未计入合计。"),
        Lang::EnUs => {
            format!("{count} turns have no token record and are excluded from the totals.")
        }
        Lang::Ar => format!("استُبعدت {count} أدوار بلا أرقام رموز من الإجماليات."),
    }
}

/// 无价格/预算：只把真实整数格式化为千分位，不添加货币或单位。
fn format_count(value: u64) -> String {
    let digits = value.to_string();
    let mut formatted = String::with_capacity(digits.len() + digits.len() / 3);
    for (index, ch) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            formatted.push(',');
        }
        formatted.push(ch);
    }
    formatted
}

/// Home 独有、共享 `i18n.rs` 中尚不存在的短文案；其余标签复用 [`Msg`] / [`tr`]。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HomeTextKey {
    HeroHeadline,
    HeroSubtitle,
    TitlePlaceholder,
    Refresh,
    EmptyBody,
    LoadFailedBody,
    AuthRequiredTitle,
    AuthRequiredBody,
    LoadMore,
    UsageWindow,
    UsageTurns,
    UsageEmpty,
    UsageFailed,
    UsageUnavailable,
}

impl HomeTextKey {
    #[cfg(test)]
    const ALL: &'static [Self] = &[
        Self::HeroHeadline,
        Self::HeroSubtitle,
        Self::TitlePlaceholder,
        Self::Refresh,
        Self::EmptyBody,
        Self::LoadFailedBody,
        Self::AuthRequiredTitle,
        Self::AuthRequiredBody,
        Self::LoadMore,
        Self::UsageWindow,
        Self::UsageTurns,
        Self::UsageEmpty,
        Self::UsageFailed,
        Self::UsageUnavailable,
    ];
}

fn home_text(lang: Lang, key: HomeTextKey) -> &'static str {
    match lang {
        Lang::ZhCn => match key {
            HomeTextKey::HeroHeadline => "今天想构建什么？",
            HomeTextKey::HeroSubtitle => "开始一个新会话，或继续上次的工作。",
            HomeTextKey::TitlePlaceholder => "会话标题（可选）",
            HomeTextKey::Refresh => "刷新",
            HomeTextKey::EmptyBody => "在上方开始一个新会话，它会出现在这里。",
            HomeTextKey::LoadFailedBody => "请检查网络连接后重试。",
            HomeTextKey::AuthRequiredTitle => "需要登录",
            HomeTextKey::AuthRequiredBody => "你的登录可能已过期。请重新登录后再试。",
            HomeTextKey::LoadMore => "加载更多",
            HomeTextKey::UsageWindow => "最近 7 天",
            HomeTextKey::UsageTurns => "回合",
            HomeTextKey::UsageEmpty => "最近 7 天没有记录到回合。",
            HomeTextKey::UsageFailed => "加载 Token 用量失败。",
            HomeTextKey::UsageUnavailable => "当前构建不提供 Token 用量。",
        },
        Lang::EnUs => match key {
            HomeTextKey::HeroHeadline => "What will you build today?",
            HomeTextKey::HeroSubtitle => "Start a new chat or pick up where you left off.",
            HomeTextKey::TitlePlaceholder => "Session title (optional)",
            HomeTextKey::Refresh => "Refresh",
            HomeTextKey::EmptyBody => "Start a new chat above and it will show up here.",
            HomeTextKey::LoadFailedBody => "Check your connection and try again.",
            HomeTextKey::AuthRequiredTitle => "Sign in required",
            HomeTextKey::AuthRequiredBody => {
                "Your session may have expired. Sign in again, then retry."
            }
            HomeTextKey::LoadMore => "Load more",
            HomeTextKey::UsageWindow => "Last 7 days",
            HomeTextKey::UsageTurns => "Turns",
            HomeTextKey::UsageEmpty => "No turns recorded in the last 7 days.",
            HomeTextKey::UsageFailed => "Couldn't load token usage.",
            HomeTextKey::UsageUnavailable => "Token usage isn't available in this build.",
        },
        Lang::Ar => match key {
            HomeTextKey::HeroHeadline => "ماذا ستبني اليوم؟",
            HomeTextKey::HeroSubtitle => "ابدأ محادثة جديدة أو تابع من حيث توقفت.",
            HomeTextKey::TitlePlaceholder => "عنوان المحادثة (اختياري)",
            HomeTextKey::Refresh => "تحديث",
            HomeTextKey::EmptyBody => "ابدأ محادثة جديدة في الأعلى وستظهر هنا.",
            HomeTextKey::LoadFailedBody => "تحقق من اتصالك ثم أعد المحاولة.",
            HomeTextKey::AuthRequiredTitle => "يلزم تسجيل الدخول",
            HomeTextKey::AuthRequiredBody => {
                "ربما انتهت صلاحية جلستك. سجّل الدخول مجددًا ثم أعد المحاولة."
            }
            HomeTextKey::LoadMore => "تحميل المزيد",
            HomeTextKey::UsageWindow => "آخر 7 أيام",
            HomeTextKey::UsageTurns => "الأدوار",
            HomeTextKey::UsageEmpty => "لا توجد أدوار مسجلة في آخر 7 أيام.",
            HomeTextKey::UsageFailed => "تعذّر تحميل استخدام الرموز.",
            HomeTextKey::UsageUnavailable => "استخدام الرموز غير متاح في هذا الإصدار.",
        },
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::future::Future;
    use std::sync::{Arc, Mutex};
    use std::task::{Context as TaskContext, Poll, Waker};

    use chiron_client::{
        AuthUser, ClientError, CreateSessionRequest, SessionListResponse, SessionSummary,
        UsageQuery, UsageSummary, UsageTotals,
    };

    use super::{
        HOME_SESSIONS_LIMIT, HOME_USAGE_WINDOW_MS, HomeController, HomeDataSource, HomeEvent,
        HomeFailure, HomeFuture, HomeLoad, HomePage, HomeRefreshOutcome, HomeTextKey, format_count,
        home_text, last_seven_days_query, session_label, sessions_shown_text, usage_missing_text,
        welcome_text,
    };
    use crate::dsh_theme::{DSH_DARK, DSH_LIGHT};
    use crate::i18n::Lang;
    use crate::theme::ThemeName;

    #[derive(Debug, Clone, PartialEq, Eq)]
    enum FakeCall {
        ResolveUser,
        ListSessions { limit: u32, offset: u32 },
        CreateSession { title: String },
        Usage { from: Option<i64>, to: Option<i64> },
    }

    struct FakeState {
        user: Result<AuthUser, ClientError>,
        sessions: VecDeque<Result<SessionListResponse, ClientError>>,
        created: Result<SessionSummary, ClientError>,
        usage: Result<UsageSummary, ClientError>,
        calls: Vec<FakeCall>,
    }

    /// 最小数据源 fake：只实现 Home 需要的四个调用，记录真实请求参数，不生成任何数据。
    struct FakeSource {
        state: Arc<Mutex<FakeState>>,
    }

    impl FakeSource {
        fn new() -> Self {
            Self {
                state: Arc::new(Mutex::new(FakeState {
                    user: Ok(AuthUser {
                        id: "u1".into(),
                        email: "owner@local".into(),
                        name: "Owner".into(),
                        role: "owner".into(),
                        ..Default::default()
                    }),
                    sessions: VecDeque::new(),
                    created: Ok(session_summary("s-new", "New chat", 300)),
                    usage: Ok(UsageSummary::default()),
                    calls: Vec::new(),
                })),
            }
        }

        fn set_user(&self, result: Result<AuthUser, ClientError>) {
            self.state.lock().expect("fake state poisoned").user = result;
        }

        fn push_sessions(&self, result: Result<SessionListResponse, ClientError>) {
            self.state
                .lock()
                .expect("fake state poisoned")
                .sessions
                .push_back(result);
        }

        fn set_created(&self, result: Result<SessionSummary, ClientError>) {
            self.state.lock().expect("fake state poisoned").created = result;
        }

        fn set_usage(&self, result: Result<UsageSummary, ClientError>) {
            self.state.lock().expect("fake state poisoned").usage = result;
        }

        fn calls(&self) -> Vec<FakeCall> {
            self.state
                .lock()
                .expect("fake state poisoned")
                .calls
                .clone()
        }
    }

    impl HomeDataSource for FakeSource {
        fn resolve_user(&self) -> HomeFuture<'_, Result<AuthUser, ClientError>> {
            let state = self.state.clone();
            Box::pin(async move {
                let mut state = state.lock().expect("fake state poisoned");
                state.calls.push(FakeCall::ResolveUser);
                state.user.clone()
            })
        }

        fn list_sessions(
            &self,
            limit: u32,
            offset: u32,
        ) -> HomeFuture<'_, Result<SessionListResponse, ClientError>> {
            let state = self.state.clone();
            Box::pin(async move {
                let mut state = state.lock().expect("fake state poisoned");
                state.calls.push(FakeCall::ListSessions { limit, offset });
                state
                    .sessions
                    .pop_front()
                    .unwrap_or_else(|| Ok(SessionListResponse::default()))
            })
        }

        fn create_session(
            &self,
            request: CreateSessionRequest,
        ) -> HomeFuture<'_, Result<SessionSummary, ClientError>> {
            let state = self.state.clone();
            Box::pin(async move {
                let mut state = state.lock().expect("fake state poisoned");
                state.calls.push(FakeCall::CreateSession {
                    title: request.title,
                });
                state.created.clone()
            })
        }

        fn get_usage(
            &self,
            query: UsageQuery,
        ) -> HomeFuture<'_, Result<UsageSummary, ClientError>> {
            let state = self.state.clone();
            Box::pin(async move {
                let mut state = state.lock().expect("fake state poisoned");
                state.calls.push(FakeCall::Usage {
                    from: query.from,
                    to: query.to,
                });
                state.usage.clone()
            })
        }
    }

    fn block_on<F: Future>(future: F) -> F::Output {
        let waker = Waker::noop();
        let mut context = TaskContext::from_waker(waker);
        let mut future = std::pin::pin!(future);
        loop {
            match future.as_mut().poll(&mut context) {
                Poll::Ready(output) => return output,
                Poll::Pending => std::thread::yield_now(),
            }
        }
    }

    fn session_summary(id: &str, title: &str, updated_at: i64) -> SessionSummary {
        SessionSummary {
            id: id.into(),
            title: title.into(),
            model: None,
            created_at: updated_at,
            updated_at,
        }
    }

    fn session_page(sessions: Vec<SessionSummary>, total: Option<u64>) -> SessionListResponse {
        SessionListResponse {
            sessions,
            total,
            next_cursor: None,
        }
    }

    fn http_error(status: u16) -> ClientError {
        ClientError::HttpStatus {
            status,
            code: None,
            message: None,
        }
    }

    fn usage_summary(turns: u64, input: u64, output: u64, missing: u64) -> UsageSummary {
        UsageSummary {
            total: UsageTotals {
                turns,
                input_tokens: input,
                output_tokens: output,
                turns_missing_tokens: missing,
            },
            ..Default::default()
        }
    }

    fn query_at(now_ms: i64) -> UsageQuery {
        last_seven_days_query(now_ms)
    }

    #[test]
    fn refresh_loads_user_sessions_and_real_usage() {
        let fake = Arc::new(FakeSource::new());
        let mut controller = HomeController::new(fake.clone());
        fake.push_sessions(Ok(session_page(
            vec![
                session_summary("s2", "Second", 200),
                session_summary("s1", "First", 100),
            ],
            Some(2),
        )));
        fake.set_usage(Ok(usage_summary(3, 120, 45, 0)));

        let query = query_at(1_000_000_000);
        block_on(controller.refresh_with(query));

        assert_eq!(controller.user().map(|user| user.id.as_str()), Some("u1"));
        assert_eq!(controller.user_load(), HomeLoad::Ready);
        assert_eq!(controller.sessions_load(), HomeLoad::Ready);
        assert_eq!(
            controller
                .sessions()
                .iter()
                .map(|session| session.id.as_str())
                .collect::<Vec<_>>(),
            vec!["s2", "s1"],
            "server order is kept instead of being re-sorted"
        );
        assert_eq!(controller.sessions_total(), Some(2));
        assert!(!controller.sessions_has_more());

        assert_eq!(controller.usage_load(), HomeLoad::Ready);
        let usage = controller
            .usage()
            .expect("usage only exists after a result");
        assert_eq!(
            (
                usage.total.turns,
                usage.total.input_tokens,
                usage.total.output_tokens
            ),
            (3, 120, 45)
        );
        assert_eq!(
            fake.calls(),
            vec![
                FakeCall::ResolveUser,
                FakeCall::ListSessions {
                    limit: HOME_SESSIONS_LIMIT,
                    offset: 0,
                },
                FakeCall::Usage {
                    from: query.from,
                    to: query.to,
                },
            ]
        );
        assert_eq!(HOME_SESSIONS_LIMIT, 20);
        assert_eq!(query.from, Some(1_000_000_000 - HOME_USAGE_WINDOW_MS));
        assert_eq!(query.to, Some(1_000_000_000));
    }

    #[test]
    fn empty_session_list_is_ready_and_empty() {
        let fake = Arc::new(FakeSource::new());
        let mut controller = HomeController::new(fake.clone());
        fake.push_sessions(Ok(session_page(Vec::new(), None)));

        block_on(controller.refresh_with(query_at(1_000_000_000)));

        assert_eq!(controller.user_load(), HomeLoad::Ready);
        assert_eq!(controller.sessions_load(), HomeLoad::Ready);
        assert!(controller.sessions().is_empty());
        assert_eq!(controller.sessions_total(), None);
        assert!(!controller.sessions_has_more());
        assert_eq!(controller.usage_load(), HomeLoad::Ready);
        assert!(controller.usage().is_some());
    }

    #[test]
    fn refresh_failure_is_reported_and_retry_recovers() {
        let fake = Arc::new(FakeSource::new());
        let mut controller = HomeController::new(fake.clone());
        fake.push_sessions(Err(http_error(500)));
        fake.push_sessions(Ok(session_page(
            vec![session_summary("s1", "First", 100)],
            Some(1),
        )));

        block_on(controller.refresh_with(query_at(77)));
        assert_eq!(
            controller.sessions_load(),
            HomeLoad::Failed(HomeFailure::Other)
        );
        assert!(controller.sessions().is_empty());
        assert_eq!(controller.sessions_load_more_error(), None);
        assert_eq!(controller.user_load(), HomeLoad::Ready);

        block_on(controller.refresh_with(query_at(77)));
        assert_eq!(controller.sessions_load(), HomeLoad::Ready);
        assert_eq!(controller.sessions().len(), 1);
        assert_eq!(controller.sessions_total(), Some(1));
    }

    #[test]
    fn unauthenticated_refresh_skips_requests_and_disables_create() {
        let fake = Arc::new(FakeSource::new());
        let mut controller = HomeController::new(fake.clone());
        fake.set_user(Err(ClientError::Unauthenticated("expired".into())));
        // Queued success must never be consumed: sessions/usage are not requested after a failed
        // identity resolution.
        fake.push_sessions(Ok(session_page(Vec::new(), Some(0))));

        block_on(controller.refresh_with(query_at(77)));

        assert_eq!(
            controller.user_load(),
            HomeLoad::Failed(HomeFailure::Unauthenticated)
        );
        assert!(controller.user().is_none());
        assert_eq!(
            controller.sessions_load(),
            HomeLoad::Failed(HomeFailure::Unauthenticated)
        );
        assert_eq!(
            controller.usage_load(),
            HomeLoad::Failed(HomeFailure::Unauthenticated)
        );
        assert!(!controller.can_create());
        assert_eq!(fake.calls(), vec![FakeCall::ResolveUser]);
    }

    #[test]
    fn load_more_requests_next_offset_and_appends_server_rows() {
        let fake = Arc::new(FakeSource::new());
        let mut controller = HomeController::new(fake.clone());
        let first_page: Vec<SessionSummary> = (0..20)
            .map(|index| {
                session_summary(
                    &format!("s{index}"),
                    &format!("Chat {index}"),
                    1_000 - index as i64,
                )
            })
            .collect();
        let second_page: Vec<SessionSummary> = (20..22)
            .map(|index| {
                session_summary(
                    &format!("s{index}"),
                    &format!("Chat {index}"),
                    1_000 - index as i64,
                )
            })
            .collect();
        fake.push_sessions(Ok(session_page(first_page, Some(22))));
        fake.push_sessions(Ok(session_page(second_page, Some(22))));

        block_on(controller.refresh_with(query_at(77)));
        assert_eq!(controller.sessions().len(), 20);
        assert!(controller.sessions_has_more());

        block_on(controller.load_more());

        assert_eq!(controller.sessions().len(), 22);
        assert_eq!(
            controller.sessions().last().map(|s| s.id.as_str()),
            Some("s21")
        );
        assert!(!controller.sessions_has_more());
        assert!(!controller.sessions_loading_more());
        assert_eq!(controller.sessions_load_more_error(), None);
        let list_calls: Vec<FakeCall> = fake
            .calls()
            .into_iter()
            .filter(|call| matches!(call, FakeCall::ListSessions { .. }))
            .collect();
        assert_eq!(
            list_calls,
            vec![
                FakeCall::ListSessions {
                    limit: HOME_SESSIONS_LIMIT,
                    offset: 0,
                },
                FakeCall::ListSessions {
                    limit: HOME_SESSIONS_LIMIT,
                    offset: 20,
                },
            ]
        );
    }

    #[test]
    fn load_more_failure_keeps_rows_and_can_be_retried() {
        let fake = Arc::new(FakeSource::new());
        let mut controller = HomeController::new(fake.clone());
        let page = |start: usize| -> Vec<SessionSummary> {
            (start..start + 20)
                .map(|index| session_summary(&format!("s{index}"), "Chat", 1_000))
                .collect()
        };
        fake.push_sessions(Ok(session_page(page(0), Some(40))));
        fake.push_sessions(Err(http_error(500)));
        fake.push_sessions(Ok(session_page(page(20), Some(40))));

        block_on(controller.refresh_with(query_at(77)));
        block_on(controller.load_more());

        assert_eq!(controller.sessions().len(), 20);
        assert!(!controller.sessions_loading_more());
        assert_eq!(
            controller.sessions_load_more_error(),
            Some(HomeFailure::Other)
        );
        assert!(controller.sessions_has_more());

        block_on(controller.load_more());

        assert_eq!(controller.sessions().len(), 40);
        assert_eq!(controller.sessions_load_more_error(), None);
        assert!(!controller.sessions_has_more());
    }

    #[test]
    fn create_success_emits_event_only_after_server_returns_id() {
        let fake = Arc::new(FakeSource::new());
        let mut controller = HomeController::new(fake.clone());
        fake.set_created(Ok(session_summary("s-new", "New", 300)));

        block_on(controller.refresh_with(query_at(77)));
        let event = block_on(controller.create("  Plan the release  "));

        assert_eq!(
            event,
            Some(HomeEvent::SessionCreated {
                session_id: "s-new".into(),
            })
        );
        assert!(!controller.creating());
        assert_eq!(controller.create_error(), None);
        assert!(fake.calls().contains(&FakeCall::CreateSession {
            title: "Plan the release".into(),
        }));

        // An empty (whitespace-only) title is passed through as empty so the gateway can
        // apply its default title; the UI never invents one.
        let event = block_on(controller.create("   "));
        assert_eq!(
            event,
            Some(HomeEvent::SessionCreated {
                session_id: "s-new".into(),
            })
        );
        assert!(fake.calls().contains(&FakeCall::CreateSession {
            title: String::new()
        }));
    }

    #[test]
    fn create_failure_reports_error_without_event() {
        let fake = Arc::new(FakeSource::new());
        let mut controller = HomeController::new(fake.clone());
        fake.set_created(Err(http_error(500)));
        block_on(controller.refresh_with(query_at(77)));

        let event = block_on(controller.create("Nope"));

        assert_eq!(event, None);
        assert!(!controller.creating());
        assert_eq!(controller.create_error(), Some(HomeFailure::Other));
        assert!(
            controller
                .sessions()
                .iter()
                .all(|session| session.id != "s-new")
        );
    }

    #[test]
    fn create_without_server_id_is_not_reported_as_success() {
        let fake = Arc::new(FakeSource::new());
        let mut controller = HomeController::new(fake.clone());
        fake.set_created(Ok(SessionSummary::default()));

        block_on(controller.refresh_with(query_at(77)));
        let event = block_on(controller.create("Missing id"));

        assert_eq!(event, None);
        assert!(!controller.creating());
        assert_eq!(controller.create_error(), Some(HomeFailure::Other));
    }

    #[test]
    fn create_is_rejected_while_another_create_is_in_flight() {
        let fake = Arc::new(FakeSource::new());
        let mut controller = HomeController::new(fake.clone());
        let epoch = controller.begin_create().expect("first create can start");
        assert!(controller.creating());
        assert_eq!(
            controller.begin_create(),
            None,
            "a second create is refused"
        );

        let refused = block_on(controller.create("ignored"));
        assert_eq!(refused, None);
        // The in-flight request can still complete with the original epoch.
        let event = controller.apply_create(epoch, Ok(session_summary("s-real", "Real", 500)));
        assert_eq!(
            event,
            Some(HomeEvent::SessionCreated {
                session_id: "s-real".into(),
            })
        );
        assert!(!controller.creating());
        assert!(
            fake.calls()
                .iter()
                .all(|call| !matches!(call, FakeCall::CreateSession { .. }))
        );
    }

    #[test]
    fn open_session_emits_event_only_for_loaded_ids() {
        let fake = Arc::new(FakeSource::new());
        let mut controller = HomeController::new(fake.clone());
        fake.push_sessions(Ok(session_page(
            vec![
                session_summary("s1", "First", 100),
                session_summary("s2", "Second", 200),
            ],
            Some(2),
        )));
        block_on(controller.refresh_with(query_at(77)));

        assert_eq!(
            controller.open_session("s2"),
            Some(HomeEvent::OpenSession {
                session_id: "s2".into(),
            })
        );
        assert_eq!(controller.open_session("missing"), None);
        assert_eq!(controller.open_session("   "), None);
        assert_eq!(controller.open_session(""), None);
    }

    #[test]
    fn stale_refresh_outcomes_do_not_overwrite_newer_state() {
        let fake = Arc::new(FakeSource::new());
        let mut controller = HomeController::new(fake.clone());
        let stale = controller.begin_refresh();
        assert_eq!(controller.sessions_load(), HomeLoad::Loading);
        assert_eq!(controller.user_load(), HomeLoad::Loading);
        assert_eq!(controller.usage_load(), HomeLoad::Loading);
        let current = controller.begin_refresh();

        let stale_outcome = HomeRefreshOutcome {
            user: Ok(AuthUser {
                id: "u-old".into(),
                name: "Stale".into(),
                ..Default::default()
            }),
            sessions: Some(Ok(session_page(
                vec![session_summary("old", "Old", 1)],
                Some(1),
            ))),
            usage: Some(Ok(usage_summary(9, 9, 9, 0))),
        };
        assert!(!controller.apply_refresh(stale, stale_outcome));
        assert_eq!(controller.sessions_load(), HomeLoad::Loading);
        assert_eq!(controller.user_load(), HomeLoad::Loading);
        assert!(controller.sessions().is_empty());
        assert!(controller.usage().is_none());

        let current_outcome = HomeRefreshOutcome {
            user: Ok(AuthUser {
                id: "u-new".into(),
                name: "Current".into(),
                ..Default::default()
            }),
            sessions: Some(Ok(session_page(
                vec![session_summary("new", "New", 2)],
                Some(1),
            ))),
            usage: Some(Ok(usage_summary(1, 2, 3, 0))),
        };
        assert!(controller.apply_refresh(current, current_outcome));
        assert_eq!(
            controller.user().map(|user| user.name.as_str()),
            Some("Current")
        );
        assert_eq!(controller.sessions()[0].id, "new");
        assert_eq!(
            controller.usage().map(|usage| usage.total.input_tokens),
            Some(2)
        );
        assert_eq!(controller.sessions_load(), HomeLoad::Ready);
    }

    #[test]
    fn usage_failure_is_distinct_and_does_not_hide_sessions() {
        let fake = Arc::new(FakeSource::new());
        let mut controller = HomeController::new(fake.clone());
        fake.push_sessions(Ok(session_page(
            vec![session_summary("s1", "First", 100)],
            Some(1),
        )));
        fake.set_usage(Err(ClientError::Unsupported("no usage".into())));

        block_on(controller.refresh_with(query_at(77)));

        assert_eq!(controller.sessions_load(), HomeLoad::Ready);
        assert_eq!(controller.sessions().len(), 1);
        assert!(controller.user().is_some());
        assert!(controller.can_create());
        assert_eq!(
            controller.usage_load(),
            HomeLoad::Failed(HomeFailure::Unsupported)
        );
        assert!(controller.usage().is_none());
    }

    #[test]
    fn counts_and_usage_notes_are_human_readable() {
        assert_eq!(format_count(0), "0");
        assert_eq!(format_count(999), "999");
        assert_eq!(format_count(1_000), "1,000");
        assert_eq!(format_count(1_234_567), "1,234,567");
        assert_eq!(format_count(u64::MAX), "18,446,744,073,709,551,615");

        assert!(sessions_shown_text(Lang::EnUs, 3, 10).contains("3"));
        assert!(sessions_shown_text(Lang::ZhCn, 3, 10).contains("10"));
        assert!(usage_missing_text(Lang::EnUs, 2).contains('2'));
        assert!(usage_missing_text(Lang::Ar, 2).contains('2'));
        assert!(welcome_text(Lang::Ar, "Owner").contains("Owner"));
    }

    #[test]
    fn every_home_label_has_zh_en_and_ar_text() {
        for lang in Lang::ALL {
            for key in HomeTextKey::ALL {
                let text = home_text(*lang, *key);
                assert!(!text.trim().is_empty(), "{lang:?} {key:?} is empty");
                if *lang != Lang::EnUs {
                    assert!(
                        !text.is_ascii(),
                        "{lang:?} {key:?} is not localized: {text}"
                    );
                }
            }
        }
    }

    #[test]
    fn session_labels_never_invent_titles() {
        assert_eq!(
            session_label(&session_summary("s1", "  Trimmed  ", 1)),
            "Trimmed"
        );
        assert_eq!(
            session_label(&session_summary("s-fallback", "   ", 1)),
            "s-fallback"
        );
        assert_eq!(session_label(&SessionSummary::default()), "—");
    }

    #[test]
    fn page_constructor_exposes_theme_language_and_controller() {
        let fake = Arc::new(FakeSource::new());
        let mut page = HomePage::from_source(fake, DSH_LIGHT, Lang::EnUs);

        assert_eq!(page.lang(), Lang::EnUs);
        assert_eq!(page.theme().name, ThemeName::ChironLight);
        assert_eq!(page.controller().sessions_load(), HomeLoad::Idle);
        assert_eq!(page.controller().usage_load(), HomeLoad::Idle);

        page.set_theme(DSH_DARK);
        assert_eq!(page.theme().name, ThemeName::ChironDark);
        page.set_theme_name(ThemeName::ChironLight);
        assert_eq!(page.theme().name, ThemeName::ChironLight);
        page.set_lang(Lang::ZhCn);
        assert_eq!(page.lang(), Lang::ZhCn);
    }
}
