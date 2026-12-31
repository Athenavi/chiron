//! DSH 风格登录页（自包含 GPUI 页面实体，桌面 / wasm 共用）。
//!
//! 真实动作只有四个：`current_session`（挂载时校验已有会话）、`login`（邮箱/用户名 +
//! 密码）、`bootstrap_local`（仅本机回环的 local owner 免密码登录）与 `logout`（切换账号）。
//! 全部经由 [`ChironClient`] 对应的异步方法；页面不缓存密码、不回显令牌、不把失败伪装成
//! 成功。输入控件复用 [`InputField`]（真实 `InputState`，密码字段使用 `.masked(true)` 并
//! 支持眼睛图标切换）。
//!
//! # 可集成性
//!
//! [`LoginPage`] 不依赖 `AppShell` 的私有字段。Shell owner 可以这样接入（示意，未在本文件
//! 中实现 AppShell 改动）：
//!
//! ```ignore
//! use chiron_ui::pages::login::{LoginEvent, LoginPage};
//!
//! // AppShell 持有：login: Option<Entity<LoginPage>>、
//! //              login_subscription: Option<Subscription>、auth_user: Option<AuthUser>
//! if self.auth_user.is_none() {
//!     let page = cx.new(|cx| LoginPage::new(client.clone(), self.dsh_theme(), self.lang()));
//!     let subscription = cx.subscribe(&page, |shell, _page, event: &LoginEvent, cx| {
//!         match event {
//!             LoginEvent::SignedIn { user, .. } | LoginEvent::ContinueToChat(user) => {
//!                 shell.auth_user = Some(user.clone());
//!                 shell.select(Msg::NavChat);
//!                 // 这里再加载 Chat 需要的当前用户 / 会话 / 偏好。
//!             }
//!             LoginEvent::SignedOut => {
//!                 shell.auth_user = None;
//!                 shell.select(Msg::NavHome);
//!             }
//!         }
//!         cx.notify();
//!     });
//!     self.login = Some(page);
//!     self.login_subscription = Some(subscription);
//! }
//! // 未认证时用 `.child(page.clone())` 挂载完整页面（替代 AppFrame），认证后切回 Chat。
//! // 主题/语言变化时：
//! // login.update(cx, |page, cx| { page.set_theme(theme); page.set_lang(lang); cx.notify(); });
//! ```
//!
//! 约定：
//! - 只有 `client: Some(..)` 且本地无会话时才挂载本页；静态预览模式（无 client）保持原样。
//! - 页面在后台执行 `cx.spawn`，加载状态在调用 `login` / `bootstrap_local` 之前同步进入
//!   对应忙碌阶段，重复点击 / Enter 不会发出第二个请求。
//! - Shell 必须在挂载期间保留 `cx.subscribe` 的 [`Subscription`]，并在收到
//!   [`LoginEvent::SignedIn`] 后记录 `AuthUser`；跳转 Chat 由 Shell 决定。
//! - 本地 owner 登录只适用于与服务器同机的回环部署；服务器禁用时失败并按
//!   [`LoginFailureKind::LocalUnavailable`] 显示。它与密码登录成功一样发出
//!   [`LoginEvent::SignedIn`]（`restored = false`），不新增事件类型。
//! - 页面使用 `flex_row_dir` 等逻辑方向样式；全局 RTL 方向仍需 Shell 继续按其语言调用其
//!   `sync_layout_direction`（或等价的 `LayoutDirection::set_global`）。
//! - 登录成功后的偏好加载、会话列表刷新、Chat hydration 仍由 Shell 负责；本页不触碰
//!   偏好、不创建会话。

use std::sync::Arc;

use chiron_client::{AuthUser, ChironClient, ClientError, ServerMeta, TransportErrorKind};
use futures_util::future::LocalBoxFuture;
use gpui_kit::base::{LogicalStyledExt as _, StyledExt as _};
use gpui_kit::component::input::{InputEvent, InputState};
use gpui_kit::prelude::{
    FluentBuilder as _, InteractiveElement as _, StatefulInteractiveElement as _,
};
use gpui_kit::*;

use crate::components::button::ButtonSize;
use crate::components::{Button, IconButton, InputField};
use crate::components::{apply_type, color, elevation_shadows};
use crate::dsh_theme::{DshPalette, DshTheme};
use crate::dsh_tokens::{
    DSH_HAIRLINE_WIDTH, DSH_RADIUS_LG, DSH_RADIUS_MD, DSH_RADIUS_PANEL, DSH_SPACE_4, DSH_SPACE_6,
    DSH_SPACE_8, DSH_SPACE_12, DSH_SPACE_16, DSH_SPACE_24, DSH_SPACE_32, DSH_TYPE_CONTROL,
    DSH_TYPE_CONTROL_STRONG, DSH_TYPE_SMALL, DSH_TYPE_SMALL_STRONG, DSH_TYPE_TITLE_L,
    DSH_TYPE_TITLE_M, DshElevationKind,
};
use crate::i18n::{Lang, Msg, tr};
use crate::icons::{Icon, IconKind};

/// 登录卡片的最大宽度（对齐 DSH 模态的最大宽度 380）。
pub const LOGIN_CARD_MAX_WIDTH: f32 = 380.0;

/// 登录页面需要的最小异步能力。
///
/// 真实客户端由本文件的私有适配器实现；测试 / 其它宿主可以注入自己的实现。实现不得在
/// 日志或错误文本中回显密码或令牌。
pub trait LoginSource: 'static {
    /// 密码登录；语义与 [`ChironClient::login`] 完全一致。
    fn login<'a>(
        &'a self,
        identifier: &'a str,
        password: &'a str,
    ) -> LocalBoxFuture<'a, Result<AuthUser, ClientError>>;

    /// 本地 owner 登录：语义与 [`ChironClient::bootstrap_local`] 完全一致。
    ///
    /// 仅回环部署可用；服务器禁用或要求口令时返回 [`ClientError::Unauthenticated`]（或
    /// HTTP 401/403），页面会显示“本地登录不可用”而不是伪造用户或令牌。
    fn bootstrap_local<'a>(&'a self) -> LocalBoxFuture<'a, Result<AuthUser, ClientError>>;

    /// 校验当前会话；语义与 [`ChironClient::current_session`] 一致。
    fn current_session<'a>(&'a self) -> LocalBoxFuture<'a, Result<AuthUser, ClientError>>;

    /// 退出登录；语义与 [`ChironClient::logout`] 一致。
    fn logout<'a>(&'a self) -> LocalBoxFuture<'a, Result<(), ClientError>>;

    /// 本地是否持有令牌（只读检查，不代表服务端仍认可它）。
    fn is_authenticated(&self) -> bool;

    /// 未认证的服务器发现文档（`GET /v1/meta`）；仅远程登录页展示，默认实现声明不可用，
    /// 避免测试替身或旧宿主被误认为支持该接口。
    fn server_meta<'a>(&'a self) -> LocalBoxFuture<'a, Result<ServerMeta, ClientError>> {
        Box::pin(async {
            Err(ClientError::Unsupported(
                "server metadata is not available from this login source".to_owned(),
            ))
        })
    }
}

/// 把真实 [`ChironClient`] 适配为 [`LoginSource`]。
struct ChironLoginSource(Arc<dyn ChironClient>);

impl LoginSource for ChironLoginSource {
    fn login<'a>(
        &'a self,
        identifier: &'a str,
        password: &'a str,
    ) -> LocalBoxFuture<'a, Result<AuthUser, ClientError>> {
        Box::pin(async move { self.0.login(identifier, password).await })
    }

    fn bootstrap_local<'a>(&'a self) -> LocalBoxFuture<'a, Result<AuthUser, ClientError>> {
        Box::pin(async move { self.0.bootstrap_local().await })
    }

    fn current_session<'a>(&'a self) -> LocalBoxFuture<'a, Result<AuthUser, ClientError>> {
        Box::pin(async move { self.0.current_session().await })
    }

    fn logout<'a>(&'a self) -> LocalBoxFuture<'a, Result<(), ClientError>> {
        Box::pin(async move { self.0.logout().await })
    }

    fn is_authenticated(&self) -> bool {
        self.0.is_authenticated()
    }

    fn server_meta<'a>(&'a self) -> LocalBoxFuture<'a, Result<ServerMeta, ClientError>> {
        Box::pin(async move { self.0.server_meta().await })
    }
}

/// 页面的粗粒度状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoginPhase {
    /// 等待输入（或展示上一次失败）。
    Idle,
    /// 正在校验已有会话。
    CheckingSession,
    /// 正在提交密码登录。
    Submitting,
    /// 正在请求本机回环的 local owner bootstrap（免密码）。
    BootstrappingLocal,
    /// 已拿到真实 [`AuthUser`]（来自密码登录、本地 owner 登录或会话校验）。
    SignedIn,
    /// 已登录用户正在退出（切换账号）。
    SigningOut,
}

impl LoginPhase {
    /// 是否有请求在途（此时输入与主按钮禁用，重复提交会被拒绝）。
    pub const fn is_busy(self) -> bool {
        matches!(
            self,
            Self::CheckingSession | Self::Submitting | Self::BootstrappingLocal | Self::SigningOut
        )
    }
}

/// 面向界面的登录失败类别。不携带服务器正文、密码或令牌。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoginFailureKind {
    /// 邮箱/用户名称为空。
    MissingIdentifier,
    /// 密码为空。
    MissingPassword,
    /// 401：凭据错误（或会话无效）。
    InvalidCredentials,
    /// 本机 owner bootstrap 被服务器拒绝（401/403 或客户端 `Unauthenticated`）：
    /// 服务器可能禁用了本地登录，或当前不在本机回环地址。提示改用账号密码。
    LocalUnavailable,
    /// 429：请求过于频繁。
    RateLimited,
    /// 传输超时（或网关 408 / 504）。
    Timeout,
    /// 连接失败、请求未发出或读取响应失败。
    Network,
    /// 其它网关 / 配置 / 响应错误；`status` 为网关 HTTP 状态（如有）。
    Server,
}

impl LoginFailureKind {
    const fn text_key(self) -> LoginText {
        match self {
            Self::MissingIdentifier => LoginText::MissingIdentifier,
            Self::MissingPassword => LoginText::MissingPassword,
            Self::InvalidCredentials => LoginText::InvalidCredentials,
            Self::LocalUnavailable => LoginText::LocalUnavailable,
            Self::RateLimited => LoginText::RateLimited,
            Self::Timeout => LoginText::Timeout,
            Self::Network => LoginText::Network,
            Self::Server => LoginText::Server,
        }
    }
}

/// 登录失败详情（只包含类别与可选 HTTP 状态）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LoginFailure {
    /// 失败类别。
    pub kind: LoginFailureKind,
    /// 网关 HTTP 状态（仅 Server / RateLimited / Timeout 等有响应时填写）。
    pub status: Option<u16>,
}

impl LoginFailure {
    /// 把客户端错误归类为界面可展示的失败类别。错误携带的正文被丢弃，不进入界面。
    pub fn from_client_error(error: &ClientError) -> Self {
        match error {
            ClientError::Unauthenticated(_) => Self {
                kind: LoginFailureKind::InvalidCredentials,
                status: None,
            },
            ClientError::HttpStatus { status, .. } => match *status {
                401 => Self {
                    kind: LoginFailureKind::InvalidCredentials,
                    status: Some(401),
                },
                429 => Self {
                    kind: LoginFailureKind::RateLimited,
                    status: Some(429),
                },
                408 | 504 => Self {
                    kind: LoginFailureKind::Timeout,
                    status: Some(*status),
                },
                other => Self {
                    kind: LoginFailureKind::Server,
                    status: Some(other),
                },
            },
            ClientError::Transport { kind, .. } => Self {
                kind: match kind {
                    TransportErrorKind::Timeout => LoginFailureKind::Timeout,
                    TransportErrorKind::Connect
                    | TransportErrorKind::Request
                    | TransportErrorKind::Body => LoginFailureKind::Network,
                },
                status: None,
            },
            ClientError::Config(_)
            | ClientError::ResponseTooLarge { .. }
            | ClientError::InvalidResponse(_)
            | ClientError::Unsupported(_) => Self {
                kind: LoginFailureKind::Server,
                status: None,
            },
        }
    }

    /// 把本地 owner bootstrap 的客户端错误归类为界面可展示的失败类别。
    ///
    /// 与 [`Self::from_client_error`] 的区别：bootstrap 的 `Unauthenticated` / 401 / 403
    /// 表示服务器禁用了无口令的本地登录或请求不满足回环条件，不代表用户密码错误，因此
    /// 归类为 [`LoginFailureKind::LocalUnavailable`]。其余传输/限流/服务错误沿用同一分类。
    /// 服务器的原始错误正文被丢弃，不进入界面。
    pub fn from_local_bootstrap_error(error: &ClientError) -> Self {
        match error {
            ClientError::Unauthenticated(_) => Self {
                kind: LoginFailureKind::LocalUnavailable,
                status: None,
            },
            ClientError::HttpStatus { status, .. } if matches!(*status, 401 | 403) => Self {
                kind: LoginFailureKind::LocalUnavailable,
                status: Some(*status),
            },
            other => Self::from_client_error(other),
        }
    }
}

/// 一次异步动作的代数令牌，用来丢弃过期的结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LoginAttempt(u64);

/// 启动一次登录后返回的请求信息：已归一化的标识符与代数令牌。
///
/// **不包含密码**：密码只存在于调用方的输入控件与本次异步 future 中。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoginRequest {
    attempt: LoginAttempt,
    identifier: String,
}

impl LoginRequest {
    /// 本次请求的代数令牌。
    pub fn attempt(&self) -> LoginAttempt {
        self.attempt
    }

    /// 去除首尾空白后的邮箱/用户名，应原样传给 [`LoginSource::login`]。
    pub fn identifier(&self) -> &str {
        &self.identifier
    }
}

/// 动作结果的落盘状态：`Applied` 表示状态已被本次结果推进，`Stale` 表示令牌过期已忽略。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoginApply {
    /// 结果已应用到控制器。
    Applied,
    /// 结果不属于当前在途动作，已忽略。
    Stale,
}

/// 无窗口依赖的登录状态机（页面与测试共用）。
#[derive(Debug, Clone)]
pub struct LoginController {
    phase: LoginPhase,
    error: Option<LoginFailure>,
    user: Option<AuthUser>,
    attempt: u64,
}

impl LoginController {
    /// 创建空闲状态。
    pub fn new() -> Self {
        Self {
            phase: LoginPhase::Idle,
            error: None,
            user: None,
            attempt: 0,
        }
    }

    /// 当前阶段。
    pub fn phase(&self) -> LoginPhase {
        self.phase
    }

    /// 当前失败（编辑输入可清除；不影响在途请求）。
    pub fn error(&self) -> Option<LoginFailure> {
        self.error
    }

    /// 已建立会话的真实用户。
    pub fn current_user(&self) -> Option<&AuthUser> {
        self.user.as_ref()
    }

    /// 是否有动作在途。
    pub fn is_busy(&self) -> bool {
        self.phase.is_busy()
    }

    /// 是否已拿到真实用户（可能是恢复的会话）。
    pub fn is_signed_in(&self) -> bool {
        self.phase == LoginPhase::SignedIn
    }

    /// 清除上一次失败；返回是否真的清除了内容。
    pub fn clear_error(&mut self) -> bool {
        self.error.take().is_some()
    }

    /// 开始校验已有会话；非空闲状态返回 `None`，不修改任何状态。
    pub fn begin_session_check(&mut self) -> Option<LoginAttempt> {
        if self.phase != LoginPhase::Idle {
            return None;
        }
        self.attempt = self.attempt.wrapping_add(1);
        self.phase = LoginPhase::CheckingSession;
        self.error = None;
        Some(LoginAttempt(self.attempt))
    }

    /// 写入会话校验结果。
    pub fn apply_session_check(
        &mut self,
        attempt: LoginAttempt,
        result: Result<AuthUser, ClientError>,
    ) -> LoginApply {
        if self.phase != LoginPhase::CheckingSession || attempt != LoginAttempt(self.attempt) {
            return LoginApply::Stale;
        }
        self.apply_session_result(result);
        LoginApply::Applied
    }

    /// 校验本地输入并开始一次登录。
    ///
    /// - 非空闲（含已有用户、正在检查/提交/退出）时返回 `None`，不覆盖当前状态；
    /// - 邮箱/用户名称为空（去空白后）或密码为空时记录本地失败并返回 `None`；
    /// - 成功启动时同步进入 [`LoginPhase::Submitting`]，因此第二次调用会被拒绝。
    pub fn begin_login(&mut self, identifier: &str, password: &str) -> Option<LoginRequest> {
        if self.phase != LoginPhase::Idle {
            return None;
        }
        let identifier = identifier.trim();
        if identifier.is_empty() {
            self.error = Some(LoginFailure {
                kind: LoginFailureKind::MissingIdentifier,
                status: None,
            });
            return None;
        }
        if password.is_empty() {
            self.error = Some(LoginFailure {
                kind: LoginFailureKind::MissingPassword,
                status: None,
            });
            return None;
        }
        self.attempt = self.attempt.wrapping_add(1);
        self.phase = LoginPhase::Submitting;
        self.error = None;
        Some(LoginRequest {
            attempt: LoginAttempt(self.attempt),
            identifier: identifier.to_owned(),
        })
    }

    /// 写入登录结果：成功记录 [`AuthUser`]，失败回到空闲并保留可读失败类别。
    pub fn apply_login(
        &mut self,
        attempt: LoginAttempt,
        result: Result<AuthUser, ClientError>,
    ) -> LoginApply {
        if self.phase != LoginPhase::Submitting || attempt != LoginAttempt(self.attempt) {
            return LoginApply::Stale;
        }
        match result {
            Ok(user) => {
                self.user = Some(user);
                self.error = None;
                self.phase = LoginPhase::SignedIn;
            }
            Err(error) => {
                self.error = Some(LoginFailure::from_client_error(&error));
                self.phase = LoginPhase::Idle;
            }
        }
        LoginApply::Applied
    }

    /// 开始本机 local owner bootstrap；仅空闲状态可用，重复调用会被拒绝。
    ///
    /// 成功后同样记录真实 [`AuthUser`]，但不会设置密码登录的 `Submitting` 阶段，避免与
    /// 密码登录在途状态混淆。
    pub fn begin_local_bootstrap(&mut self) -> Option<LoginAttempt> {
        if self.phase != LoginPhase::Idle {
            return None;
        }
        self.attempt = self.attempt.wrapping_add(1);
        self.phase = LoginPhase::BootstrappingLocal;
        self.error = None;
        Some(LoginAttempt(self.attempt))
    }

    /// 写入本地 owner bootstrap 结果：成功进入 [`LoginPhase::SignedIn`]，失败回到空闲。
    pub fn apply_local_bootstrap(
        &mut self,
        attempt: LoginAttempt,
        result: Result<AuthUser, ClientError>,
    ) -> LoginApply {
        if self.phase != LoginPhase::BootstrappingLocal || attempt != LoginAttempt(self.attempt) {
            return LoginApply::Stale;
        }
        match result {
            Ok(user) => {
                self.user = Some(user);
                self.error = None;
                self.phase = LoginPhase::SignedIn;
            }
            Err(error) => {
                self.error = Some(LoginFailure::from_local_bootstrap_error(&error));
                self.phase = LoginPhase::Idle;
            }
        }
        LoginApply::Applied
    }

    /// 开始退出登录；仅已登录状态可用。
    pub fn begin_logout(&mut self) -> Option<LoginAttempt> {
        if self.phase != LoginPhase::SignedIn {
            return None;
        }
        self.attempt = self.attempt.wrapping_add(1);
        self.phase = LoginPhase::SigningOut;
        self.error = None;
        Some(LoginAttempt(self.attempt))
    }

    /// 写入退出结果：成功清空用户并回到空闲；失败保留用户并显示失败。
    pub fn apply_logout(
        &mut self,
        attempt: LoginAttempt,
        result: Result<(), ClientError>,
    ) -> LoginApply {
        if self.phase != LoginPhase::SigningOut || attempt != LoginAttempt(self.attempt) {
            return LoginApply::Stale;
        }
        match result {
            Ok(()) => {
                self.user = None;
                self.error = None;
                self.phase = LoginPhase::Idle;
            }
            Err(error) => {
                self.error = Some(LoginFailure::from_client_error(&error));
                self.phase = LoginPhase::SignedIn;
            }
        }
        LoginApply::Applied
    }

    fn apply_session_result(&mut self, result: Result<AuthUser, ClientError>) {
        match result {
            Ok(user) => {
                self.user = Some(user);
                self.error = None;
                self.phase = LoginPhase::SignedIn;
            }
            // 没有有效会话是正常情况：安静地回到登录表单。
            Err(ClientError::Unauthenticated(_)) => {
                self.user = None;
                self.error = None;
                self.phase = LoginPhase::Idle;
            }
            Err(error) => {
                self.user = None;
                self.error = Some(LoginFailure::from_client_error(&error));
                self.phase = LoginPhase::Idle;
            }
        }
    }
}

impl Default for LoginController {
    fn default() -> Self {
        Self::new()
    }
}

/// 页面事件，供 Shell 记录用户并切换到 Chat。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoginEvent {
    /// 已获得真实用户：密码登录或本机 owner bootstrap 成功（`restored = false`），
    /// 或已有会话校验成功（`restored = true`）。Shell 应记录 `AuthUser` 并跳转到 Chat；
    /// 本地 owner 登录复用本事件，无需区分来源。
    SignedIn {
        /// 认证用户。
        user: AuthUser,
        /// 是否来自挂载时的会话校验。
        restored: bool,
    },
    /// 已登录用户在页面上点击“继续前往对话”。
    ContinueToChat(AuthUser),
    /// `logout` 成功，本地令牌已由客户端清除。
    SignedOut,
}

/// DSH 风格登录页实体。
pub struct LoginPage {
    source: Arc<dyn LoginSource>,
    controller: LoginController,
    dsh: DshTheme,
    lang: Lang,
    inputs: Option<LoginInputs>,
    pending_clear: Option<ClearFields>,
    session_check_started: bool,
    password_visible: bool,
    local_owner_enabled: bool,
    server_meta: LoginServerMetaState,
    server_meta_started: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum LoginServerMetaState {
    Disabled,
    Loading,
    Loaded(ServerMeta),
    Failed,
}

struct LoginInputs {
    identifier: Entity<InputState>,
    password: Entity<InputState>,
    placeholder_lang: Lang,
    _subscriptions: [Subscription; 2],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ClearFields {
    PasswordOnly,
    Both,
}

impl EventEmitter<LoginEvent> for LoginPage {}

impl LoginPage {
    /// 使用真实客户端创建登录页。`client` 的令牌在前台登录成功时由客户端自己保存。
    pub fn new(client: Arc<dyn ChironClient>, theme: DshTheme, lang: Lang) -> Self {
        Self::with_source(Arc::new(ChironLoginSource(client)), theme, lang)
    }

    /// Create a login page for a real client, optionally hiding local-owner bootstrap.
    pub fn with_client_options(
        client: Arc<dyn ChironClient>,
        theme: DshTheme,
        lang: Lang,
        local_owner_enabled: bool,
    ) -> Self {
        Self::with_source_options(
            Arc::new(ChironLoginSource(client)),
            theme,
            lang,
            local_owner_enabled,
        )
    }

    /// 使用任意 [`LoginSource`] 创建登录页（供其它宿主或测试注入）。
    pub fn with_source(source: Arc<dyn LoginSource>, theme: DshTheme, lang: Lang) -> Self {
        Self::with_source_options(source, theme, lang, true)
    }

    fn with_source_options(
        source: Arc<dyn LoginSource>,
        theme: DshTheme,
        lang: Lang,
        local_owner_enabled: bool,
    ) -> Self {
        Self {
            source,
            controller: LoginController::new(),
            dsh: theme,
            lang,
            inputs: None,
            pending_clear: None,
            session_check_started: false,
            password_visible: false,
            local_owner_enabled,
            server_meta: if local_owner_enabled {
                LoginServerMetaState::Disabled
            } else {
                LoginServerMetaState::Loading
            },
            server_meta_started: false,
        }
    }

    /// 当前 DSH 主题。
    pub fn theme(&self) -> DshTheme {
        self.dsh
    }

    /// 当前语义色板。
    pub fn palette(&self) -> DshPalette {
        self.dsh.palette
    }

    /// 切换主题（下一次渲染生效）。
    pub fn set_theme(&mut self, theme: DshTheme) {
        self.dsh = theme;
    }

    /// 当前语言。
    pub fn lang(&self) -> Lang {
        self.lang
    }

    /// 切换语言（下一次渲染生效；输入占位符通过延迟效果同步）。
    pub fn set_lang(&mut self, lang: Lang) {
        self.lang = lang;
    }

    /// 当前阶段。
    pub fn phase(&self) -> LoginPhase {
        self.controller.phase()
    }

    /// 当前失败类别（如有）。
    pub fn error(&self) -> Option<LoginFailure> {
        self.controller.error()
    }

    /// 当前真实用户（登录成功或恢复会话后）。
    pub fn current_user(&self) -> Option<&AuthUser> {
        self.controller.current_user()
    }

    /// 当前是否已登录（真实 `AuthUser` 已记录）。
    pub fn is_signed_in(&self) -> bool {
        self.controller.is_signed_in()
    }

    /// 让页面在首次渲染时创建真实输入控件（幂等）。
    fn ensure_inputs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.inputs.is_some() {
            return;
        }
        let lang = self.lang;
        let identifier_placeholder = login_text(lang, LoginText::IdentifierPlaceholder);
        let password_placeholder = login_text(lang, LoginText::PasswordPlaceholder);
        let identifier =
            cx.new(|cx| InputState::new(window, cx).placeholder(identifier_placeholder));
        // `.masked(true)` 只改变绘制与剪贴板行为；`InputState::value()` 仍返回真实文本，
        // 因此提交时拿到的是用户输入的密码，而不是遮罩圆点。
        let password = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(password_placeholder)
                .masked(true)
        });
        let identifier_subscription =
            cx.subscribe(&identifier, |this: &mut Self, _state, event, cx| {
                this.on_input_event(event, cx);
            });
        let password_subscription =
            cx.subscribe(&password, |this: &mut Self, _state, event, cx| {
                this.on_input_event(event, cx);
            });
        self.inputs = Some(LoginInputs {
            identifier: identifier.clone(),
            password,
            placeholder_lang: lang,
            _subscriptions: [identifier_subscription, password_subscription],
        });
        // 首次渲染把焦点放到账号输入框；用延迟效果避免在渲染期间修改另一个实体。
        cx.defer_in(window, move |page, window, cx| {
            if page.controller.phase() != LoginPhase::Idle {
                return;
            }
            if let Some(inputs) = page.inputs.as_ref() {
                inputs
                    .identifier
                    .update(cx, |state, cx| state.focus(window, cx));
            }
        });
    }

    fn on_input_event(&mut self, event: &InputEvent, cx: &mut Context<Self>) {
        match event {
            // 单行输入框按 Enter 会发出 PressEnter；直接触发表单提交（再经状态机防重复）。
            InputEvent::PressEnter { .. } => self.submit(cx),
            InputEvent::Change if self.controller.clear_error() => cx.notify(),
            _ => {}
        }
    }

    /// 语言切换后同步占位符（只在下一帧修改输入实体）。
    fn sync_placeholders(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(inputs) = self.inputs.as_mut() else {
            return;
        };
        if inputs.placeholder_lang == self.lang {
            return;
        }
        inputs.placeholder_lang = self.lang;
        let identifier_placeholder = login_text(self.lang, LoginText::IdentifierPlaceholder);
        let password_placeholder = login_text(self.lang, LoginText::PasswordPlaceholder);
        let identifier = inputs.identifier.clone();
        let password = inputs.password.clone();
        cx.defer_in(window, move |_page, window, cx| {
            identifier.update(cx, |state, cx| {
                state.set_placeholder(identifier_placeholder, window, cx);
            });
            password.update(cx, |state, cx| {
                state.set_placeholder(password_placeholder, window, cx);
            });
        });
    }

    /// 登录成功或退出成功后，清空密码（以及必要时账号）并重新遮蔽密码。
    fn flush_pending_clear(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(clear) = self.pending_clear.take() else {
            return;
        };
        let Some(inputs) = self.inputs.as_ref() else {
            return;
        };
        let identifier = if clear == ClearFields::Both {
            Some(inputs.identifier.clone())
        } else {
            None
        };
        let password = inputs.password.clone();
        cx.defer_in(window, move |page, window, cx| {
            page.password_visible = false;
            if let Some(identifier) = identifier {
                identifier.update(cx, |state, cx| {
                    state.set_value("", window, cx);
                });
            }
            password.update(cx, |state, cx| {
                state.set_value("", window, cx);
                state.set_masked(true, window, cx);
            });
        });
    }

    /// 首次渲染时，如果本地持有令牌，就向后端校验已有会话。
    fn ensure_session_check(&mut self, cx: &mut Context<Self>) {
        if self.session_check_started {
            return;
        }
        self.session_check_started = true;
        if !self.source.is_authenticated() {
            return;
        }
        let Some(attempt) = self.controller.begin_session_check() else {
            return;
        };
        cx.notify();
        let source = self.source.clone();
        cx.spawn(async move |this, cx| {
            let result = source.current_session().await;
            let _ = this.update(cx, |page, cx| {
                if page.controller.apply_session_check(attempt, result) == LoginApply::Applied {
                    if let Some(user) = page.controller.current_user().cloned() {
                        cx.emit(LoginEvent::SignedIn {
                            user,
                            restored: true,
                        });
                    }
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// 远程登录页首次渲染时读取真实 `/v1/meta`；失败或协议不匹配不会伪造能力。
    fn ensure_server_meta(&mut self, cx: &mut Context<Self>) {
        if self.server_meta_started {
            return;
        }
        self.server_meta_started = true;
        if self.server_meta != LoginServerMetaState::Loading {
            return;
        }
        cx.notify();
        let source = self.source.clone();
        cx.spawn(async move |this, cx| {
            let result = source.server_meta().await;
            let _ = this.update(cx, |page, cx| {
                page.server_meta = match result {
                    Ok(meta) if meta.compatibility_error().is_none() => {
                        LoginServerMetaState::Loaded(meta)
                    }
                    Ok(_) | Err(_) => LoginServerMetaState::Failed,
                };
                cx.notify();
            });
        })
        .detach();
    }

    /// 读取输入并开始一次真实登录；所有状态转换先在 UI 线程同步发生，再派发异步请求。
    fn submit(&mut self, cx: &mut Context<Self>) {
        if self.controller.phase() != LoginPhase::Idle {
            return;
        }
        let (identifier, password) = {
            let Some(inputs) = self.inputs.as_ref() else {
                return;
            };
            (
                inputs.identifier.read(cx).value().to_string(),
                inputs.password.read(cx).value().to_string(),
            )
        };
        let Some(request) = self.controller.begin_login(&identifier, &password) else {
            // 空输入失败已写入 controller；忙碌/已登录时 begin_login 不改变状态。
            cx.notify();
            return;
        };
        let identifier = request.identifier().to_owned();
        let attempt = request.attempt();
        cx.notify();
        let source = self.source.clone();
        cx.spawn(async move |this, cx| {
            // 密码只在本次 async 任务内短暂存在，不写入 controller、错误或日志。
            let result = source.login(&identifier, &password).await;
            let _ = this.update(cx, |page, cx| {
                if page.controller.apply_login(attempt, result) == LoginApply::Applied {
                    if page.controller.is_signed_in() {
                        page.pending_clear = Some(ClearFields::PasswordOnly);
                        if let Some(user) = page.controller.current_user().cloned() {
                            cx.emit(LoginEvent::SignedIn {
                                user,
                                restored: false,
                            });
                        }
                    }
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// 发起真实的本地 owner bootstrap（免密码）。成功与密码登录一样发出 `SignedIn`。
    fn submit_local(&mut self, cx: &mut Context<Self>) {
        let Some(attempt) = self.controller.begin_local_bootstrap() else {
            // 忙碌、已登录或会话检查中：不改变状态，也不发请求。
            return;
        };
        cx.notify();
        let source = self.source.clone();
        cx.spawn(async move |this, cx| {
            let result = source.bootstrap_local().await;
            let _ = this.update(cx, |page, cx| {
                if page.controller.apply_local_bootstrap(attempt, result) == LoginApply::Applied {
                    if page.controller.is_signed_in() {
                        // 本地登录不需要输入字段；成功时一并清空残留的账号/密码。
                        page.pending_clear = Some(ClearFields::Both);
                        if let Some(user) = page.controller.current_user().cloned() {
                            cx.emit(LoginEvent::SignedIn {
                                user,
                                restored: false,
                            });
                        }
                    }
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn toggle_password_visibility(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(password) = self.inputs.as_ref().map(|inputs| inputs.password.clone()) else {
            return;
        };
        if self.controller.phase().is_busy() {
            return;
        }
        password.update(cx, |state, cx| state.toggle_masked(window, cx));
        self.password_visible = !self.password_visible;
        cx.notify();
    }

    fn continue_to_chat(&mut self, cx: &mut Context<Self>) {
        if let Some(user) = self.controller.current_user().cloned() {
            cx.emit(LoginEvent::ContinueToChat(user));
        }
    }

    fn start_logout(&mut self, cx: &mut Context<Self>) {
        let Some(attempt) = self.controller.begin_logout() else {
            return;
        };
        cx.notify();
        let source = self.source.clone();
        cx.spawn(async move |this, cx| {
            let result = source.logout().await;
            let _ = this.update(cx, |page, cx| {
                if page.controller.apply_logout(attempt, result) == LoginApply::Applied {
                    if !page.controller.is_signed_in() {
                        page.pending_clear = Some(ClearFields::Both);
                        cx.emit(LoginEvent::SignedOut);
                    }
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn brand_row(&self, cx: &App) -> impl IntoElement {
        let palette = self.dsh.palette;
        let lang = self.lang;
        div()
            .flex_row_dir(cx)
            .items_center()
            .justify_center()
            .gap(px(DSH_SPACE_8))
            .child(
                div()
                    .size(px(36.0))
                    .flex()
                    .flex_none()
                    .items_center()
                    .justify_center()
                    .rounded(px(DSH_RADIUS_MD))
                    .bg(color(palette.button.primary_fill))
                    .text_color(color(palette.label.primary_foreground))
                    .child(apply_type(div(), DSH_TYPE_CONTROL_STRONG).child("C")),
            )
            .child(
                apply_type(div(), DSH_TYPE_CONTROL_STRONG)
                    .text_color(color(palette.label.primary))
                    .child(tr(lang, Msg::AppName)),
            )
    }

    /// 返回类型擦除后的元素：头部不持有 `cx` 借用，方便下面继续用 `cx.listener`。
    fn card_header(&self, title: &'static str, cx: &App) -> AnyElement {
        let palette = self.dsh.palette;
        let lang = self.lang;
        div()
            .v_flex()
            .w_full()
            .min_w_0()
            .items_center()
            .gap(px(DSH_SPACE_4))
            .child(self.brand_row(cx))
            .child(
                apply_type(
                    div()
                        .mt(px(DSH_SPACE_8))
                        .min_w_0()
                        .whitespace_normal()
                        .text_center()
                        .text_color(color(palette.label.primary)),
                    DSH_TYPE_TITLE_L,
                )
                .child(title),
            )
            .child(
                apply_type(
                    div()
                        .min_w_0()
                        .whitespace_normal()
                        .text_center()
                        .text_color(color(palette.label.secondary)),
                    DSH_TYPE_CONTROL,
                )
                .child(tr(lang, Msg::Welcome)),
            )
            .into_any_element()
    }

    fn form_card(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = self.dsh.palette;
        let lang = self.lang;
        let phase = self.controller.phase();
        let busy = phase.is_busy();
        let signing_in_password = phase == LoginPhase::Submitting;
        let bootstrapping_local = phase == LoginPhase::BootstrappingLocal;
        let mut card = login_card(palette).child(self.card_header(tr(lang, Msg::SignIn), cx));
        let Some(inputs) = self.inputs.as_ref() else {
            return card;
        };
        let identifier_label = login_text(lang, LoginText::IdentifierLabel);
        let password_label = login_text(lang, LoginText::PasswordLabel);
        let reveal_icon = if self.password_visible {
            IconKind::EyeOff
        } else {
            IconKind::Eye
        };
        let reveal_label = if self.password_visible {
            login_text(lang, LoginText::HidePassword)
        } else {
            login_text(lang, LoginText::ShowPassword)
        };
        let submit_label = if signing_in_password {
            login_text(lang, LoginText::SigningIn)
        } else {
            tr(lang, Msg::SignIn)
        };

        card = card.child(
            div()
                .v_flex()
                .w_full()
                .min_w_0()
                .gap(px(DSH_SPACE_16))
                .child(labeled_field(
                    identifier_label,
                    palette,
                    InputField::new(&inputs.identifier, palette)
                        .aria_label(identifier_label)
                        .accessibility_id("login-identifier")
                        .disabled(busy),
                ))
                .child(labeled_field(
                    password_label,
                    palette,
                    InputField::new(&inputs.password, palette)
                        .aria_label(password_label)
                        .accessibility_id("login-password")
                        .disabled(busy)
                        .suffix(
                            IconButton::new(
                                "login-password-reveal",
                                palette,
                                reveal_icon,
                                reveal_label,
                            )
                            .size(ButtonSize::Sm)
                            .accessibility_id("login-password-reveal")
                            .disabled(busy)
                            .on_click(cx.listener(
                                |this, _, window, cx| {
                                    this.toggle_password_visibility(window, cx);
                                },
                            )),
                        ),
                )),
        );

        if let Some(failure) = self.controller.error() {
            card = card.child(error_alert(palette, cx, error_text(lang, failure)));
        }

        card = card.child(
            Button::primary("login-submit", palette)
                .label(submit_label)
                .size(ButtonSize::Md)
                .accessibility_id("login-submit")
                .disabled(busy)
                .when(signing_in_password, |button| button.icon(IconKind::Spinner))
                .on_click(cx.listener(|this, _, _, cx| this.submit(cx))),
        );

        if self.local_owner_enabled {
            let local_label = if bootstrapping_local {
                login_text(lang, LoginText::LocalSigningIn)
            } else {
                login_text(lang, LoginText::LocalSignIn)
            };
            card = card.child(
                div()
                    .v_flex()
                    .w_full()
                    .min_w_0()
                    .gap(px(DSH_SPACE_8))
                    .child(
                        div()
                            .w_full()
                            .h(px(DSH_HAIRLINE_WIDTH))
                            .bg(color(palette.border.l2)),
                    )
                    .child(
                        Button::outline("login-local-owner", palette)
                            .label(local_label)
                            .icon(if bootstrapping_local {
                                IconKind::Spinner
                            } else {
                                IconKind::HardDrive
                            })
                            .size(ButtonSize::Md)
                            .accessibility_id("login-local-owner")
                            .disabled(busy)
                            .on_click(cx.listener(|this, _, _, cx| this.submit_local(cx))),
                    )
                    .child(
                        apply_type(
                            div()
                                .min_w_0()
                                .whitespace_normal()
                                .text_center()
                                .text_color(color(palette.label.secondary)),
                            DSH_TYPE_SMALL,
                        )
                        .child(login_text(lang, LoginText::LocalSignInNote)),
                    ),
            );
        }
        card
    }

    /// 远程登录页下方展示真实服务器版本与能力；local 模式或加载中不伪造内容。
    fn server_meta_card(&self, cx: &App) -> Option<AnyElement> {
        let palette = self.dsh.palette;
        let lang = self.lang;
        let mut card = login_card(palette).gap(px(DSH_SPACE_12));
        match &self.server_meta {
            LoginServerMetaState::Disabled => return None,
            LoginServerMetaState::Loading => {
                card = card.child(
                    div()
                        .flex_row_dir(cx)
                        .items_center()
                        .gap(px(DSH_SPACE_8))
                        .child(
                            Icon::new(IconKind::Spinner)
                                .size(14.0)
                                .color(color(palette.label.secondary)),
                        )
                        .child(
                            apply_type(
                                div()
                                    .min_w_0()
                                    .whitespace_normal()
                                    .text_color(color(palette.label.secondary)),
                                DSH_TYPE_SMALL,
                            )
                            .child(login_text(lang, LoginText::ServerInfoLoading)),
                        ),
                );
            }
            LoginServerMetaState::Failed => {
                card = card.child(
                    apply_type(
                        div()
                            .min_w_0()
                            .whitespace_normal()
                            .text_color(color(palette.accessible.error)),
                        DSH_TYPE_SMALL,
                    )
                    .child(login_text(lang, LoginText::ServerInfoLoadFailed)),
                );
            }
            LoginServerMetaState::Loaded(meta) => {
                let version = format!(
                    "{} {} · protocol {} · {} v{}",
                    meta.server_name,
                    meta.server_version,
                    meta.protocol_version,
                    meta.contract,
                    meta.contract_version
                );
                let login_methods = if meta.auth.login_methods.is_empty() {
                    "—".to_owned()
                } else {
                    meta.auth.login_methods.join(", ")
                };
                card = card
                    .child(
                        apply_type(
                            div().min_w_0().text_color(color(palette.label.primary)),
                            DSH_TYPE_SMALL_STRONG,
                        )
                        .child(login_text(lang, LoginText::ServerInfoTitle)),
                    )
                    .child(server_meta_line(palette, version))
                    .child(server_meta_line(
                        palette,
                        format!(
                            "{}: {}",
                            login_text(lang, LoginText::ServerInfoAvailable),
                            join_meta_features(meta.features.enabled())
                        ),
                    ))
                    .child(server_meta_line(
                        palette,
                        format!(
                            "{}: {}",
                            login_text(lang, LoginText::ServerInfoUnavailable),
                            join_meta_features(meta.features.unavailable())
                        ),
                    ))
                    .child(server_meta_line(
                        palette,
                        format!(
                            "{}: {}",
                            login_text(lang, LoginText::ServerInfoAuth),
                            login_methods
                        ),
                    ));
            }
        }
        Some(
            div()
                .id("login-server-info")
                .accessibility_id("login-server-info")
                .flex()
                .justify_center()
                .w_full()
                .min_w_0()
                .mt(px(DSH_SPACE_12))
                .child(card)
                .into_any_element(),
        )
    }

    fn checking_card(&self, cx: &App) -> impl IntoElement {
        let palette = self.dsh.palette;
        let lang = self.lang;
        login_card(palette)
            .child(self.card_header(tr(lang, Msg::SignIn), cx))
            .child(
                div()
                    .flex()
                    .flex_row_dir(cx)
                    .items_center()
                    .justify_center()
                    .gap(px(DSH_SPACE_8))
                    .w_full()
                    .child(
                        Icon::new(IconKind::Spinner)
                            .size(16.0)
                            .color(color(palette.label.secondary)),
                    )
                    .child(
                        apply_type(
                            div()
                                .min_w_0()
                                .whitespace_normal()
                                .text_color(color(palette.label.secondary)),
                            DSH_TYPE_CONTROL,
                        )
                        .child(login_text(lang, LoginText::SessionChecking)),
                    ),
            )
    }

    fn signed_in_card(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = self.dsh.palette;
        let lang = self.lang;
        let signing_out = self.controller.phase() == LoginPhase::SigningOut;
        let mut card = login_card(palette)
            .child(self.card_header(login_text(lang, LoginText::SignedInTitle), cx));

        if let Some(user) = self.controller.current_user() {
            let display_name = account_display_name(user).to_owned();
            let detail = account_detail(user);
            card = card.child(
                div()
                    .v_flex()
                    .w_full()
                    .min_w_0()
                    .items_center()
                    .gap(px(DSH_SPACE_8))
                    .child(
                        div()
                            .size(px(52.0))
                            .flex()
                            .flex_none()
                            .items_center()
                            .justify_center()
                            .rounded(px(DSH_RADIUS_LG))
                            .bg(color(palette.bg.layer_2))
                            .child(
                                Icon::new(IconKind::User)
                                    .size(24.0)
                                    .color(color(palette.label.secondary)),
                            ),
                    )
                    .child(
                        apply_type(
                            div()
                                .min_w_0()
                                .whitespace_normal()
                                .text_center()
                                .text_color(color(palette.label.primary)),
                            DSH_TYPE_TITLE_M,
                        )
                        .child(display_name),
                    )
                    .when_some(detail, |this, detail| {
                        this.child(
                            apply_type(
                                div()
                                    .min_w_0()
                                    .whitespace_normal()
                                    .text_center()
                                    .text_color(color(palette.label.secondary)),
                                DSH_TYPE_SMALL,
                            )
                            .child(detail),
                        )
                    }),
            );
        }

        if let Some(failure) = self.controller.error() {
            card = card.child(error_alert(
                palette,
                cx,
                format!(
                    "{}{}",
                    login_text(lang, LoginText::SignOutErrorPrefix),
                    error_text(lang, failure)
                ),
            ));
        }

        let continue_icon = if lang.is_rtl() {
            IconKind::ArrowLeft
        } else {
            IconKind::ArrowRight
        };
        let sign_out_label = if signing_out {
            login_text(lang, LoginText::SigningOut)
        } else {
            login_text(lang, LoginText::SignOut)
        };

        card.child(
            div()
                .v_flex()
                .w_full()
                .min_w_0()
                .gap(px(DSH_SPACE_8))
                .child(
                    Button::primary("login-continue", palette)
                        .label(login_text(lang, LoginText::ContinueToChat))
                        .icon(continue_icon)
                        .size(ButtonSize::Md)
                        .accessibility_id("login-continue")
                        .disabled(signing_out)
                        .on_click(cx.listener(|this, _, _, cx| this.continue_to_chat(cx))),
                )
                .child(
                    Button::outline("login-sign-out", palette)
                        .label(sign_out_label)
                        .size(ButtonSize::Md)
                        .accessibility_id("login-sign-out")
                        .disabled(signing_out)
                        .when(signing_out, |button| button.icon(IconKind::Spinner))
                        .on_click(cx.listener(|this, _, _, cx| this.start_logout(cx))),
                ),
        )
    }
}

impl Render for LoginPage {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.ensure_inputs(window, cx);
        self.sync_placeholders(window, cx);
        self.flush_pending_clear(window, cx);
        self.ensure_session_check(cx);
        self.ensure_server_meta(cx);

        let palette = self.dsh.palette;
        let content = match self.controller.phase() {
            LoginPhase::CheckingSession => self.checking_card(cx).into_any_element(),
            LoginPhase::SignedIn | LoginPhase::SigningOut => {
                self.signed_in_card(cx).into_any_element()
            }
            LoginPhase::Idle | LoginPhase::Submitting | LoginPhase::BootstrappingLocal => {
                self.form_card(cx).into_any_element()
            }
        };
        let server_meta = self.server_meta_card(cx);

        // 顶部/底部等分弹性占位：内容矮时卡片垂直居中；视口过矮时占位收缩、整页可滚动。
        div()
            .id("login-page")
            .accessibility_id("login-page")
            .v_flex()
            .size_full()
            .min_w_0()
            .items_center()
            .overflow_y_scroll()
            .bg(color(palette.bg.base))
            .px(px(DSH_SPACE_24))
            .py(px(DSH_SPACE_32))
            .child(div().flex_1().w_full())
            .child(content)
            .when_some(server_meta, |this, server_meta| this.child(server_meta))
            .child(div().flex_1().w_full())
    }
}

/// DSH 登录卡片的纯样式选择（便于测试断言 token）。
#[derive(Debug, Clone, PartialEq)]
struct LoginCardStyle {
    max_width: f32,
    padding: f32,
    radius: f32,
    border_width: f32,
    background: &'static str,
    border: &'static str,
    elevation: DshElevationKind,
}

fn login_card_style(palette: DshPalette) -> LoginCardStyle {
    LoginCardStyle {
        max_width: LOGIN_CARD_MAX_WIDTH,
        padding: DSH_SPACE_24,
        radius: DSH_RADIUS_PANEL,
        border_width: DSH_HAIRLINE_WIDTH,
        background: palette.bg.layer_1,
        border: palette.border.l3,
        elevation: DshElevationKind::Panel,
    }
}

/// 卡片容器：DSH 层 1 表面、0.5px 边、20 圆角、panel elevation。
fn login_card(palette: DshPalette) -> Div {
    let style = login_card_style(palette);
    div()
        .v_flex()
        .flex_none()
        .w_full()
        .min_w_0()
        .max_w(px(style.max_width))
        .gap(px(DSH_SPACE_24))
        .p(px(style.padding))
        .rounded(px(style.radius))
        .border(px(style.border_width))
        .border_color(color(style.border))
        .bg(color(style.background))
        .shadow(elevation_shadows(
            palette,
            style.elevation,
            palette.border.l4,
        ))
}

fn labeled_field(
    label: &'static str,
    palette: DshPalette,
    field: impl IntoElement,
) -> impl IntoElement {
    div()
        .v_flex()
        .w_full()
        .min_w_0()
        .gap(px(DSH_SPACE_6))
        .child(
            apply_type(
                div().min_w_0().text_color(color(palette.label.secondary)),
                DSH_TYPE_SMALL_STRONG,
            )
            .child(label),
        )
        .child(field)
}

fn error_alert(palette: DshPalette, cx: &App, message: String) -> AnyElement {
    div()
        .id("login-error")
        .role(Role::Alert)
        .accessibility_id("login-error")
        .flex()
        .flex_row_dir(cx)
        .items_start()
        .gap(px(DSH_SPACE_8))
        .w_full()
        .min_w_0()
        .px(px(DSH_SPACE_12))
        .py(px(DSH_SPACE_8))
        .rounded(px(DSH_RADIUS_MD))
        .border(px(DSH_HAIRLINE_WIDTH))
        .border_color(color(palette.accessible.error))
        .child(
            Icon::new(IconKind::CircleAlert)
                .size(16.0)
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
        .into_any_element()
}

fn server_meta_line(palette: DshPalette, text: String) -> AnyElement {
    apply_type(
        div()
            .min_w_0()
            .whitespace_normal()
            .text_color(color(palette.label.secondary)),
        DSH_TYPE_SMALL,
    )
    .child(text)
    .into_any_element()
}

fn join_meta_features(features: Vec<&'static str>) -> String {
    if features.is_empty() {
        "—".to_owned()
    } else {
        features.join(", ")
    }
}

/// 把失败类别渲染为当前语言的可读消息。错误正文不会进入这里。
fn error_text(lang: Lang, failure: LoginFailure) -> String {
    let message = login_text(lang, failure.kind.text_key());
    if matches!(
        failure.kind,
        LoginFailureKind::Server | LoginFailureKind::Timeout | LoginFailureKind::RateLimited
    ) && let Some(status) = failure.status
    {
        format!("{message} (HTTP {status})")
    } else {
        message.to_owned()
    }
}

/// 账号展示名：昵称 > 名称 > 邮箱 > 用户名 > id，跳过空白项。
fn account_display_name(user: &AuthUser) -> &str {
    [
        user.nickname.as_deref(),
        Some(user.name.as_str()),
        Some(user.email.as_str()),
        user.username.as_deref(),
        Some(user.id.as_str()),
    ]
    .into_iter()
    .flatten()
    .map(str::trim)
    .find(|value| !value.is_empty())
    .unwrap_or("")
}

/// 展示名下方的辅助身份（优先邮箱、其次用户名），与展示名相同则省略。
fn account_detail(user: &AuthUser) -> Option<String> {
    let display = account_display_name(user);
    [Some(user.email.as_str()), user.username.as_deref()]
        .into_iter()
        .flatten()
        .map(str::trim)
        .find(|value| !value.is_empty() && *value != display)
        .map(str::to_owned)
}

/// 登录页新增文案（仅本文件使用，三语；zh-CN / en-US / ar）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LoginText {
    IdentifierLabel,
    IdentifierPlaceholder,
    PasswordLabel,
    PasswordPlaceholder,
    SigningIn,
    ShowPassword,
    HidePassword,
    MissingIdentifier,
    MissingPassword,
    InvalidCredentials,
    LocalUnavailable,
    RateLimited,
    Timeout,
    Network,
    Server,
    SessionChecking,
    SignedInTitle,
    ContinueToChat,
    SignOut,
    SigningOut,
    SignOutErrorPrefix,
    LocalSignIn,
    LocalSigningIn,
    LocalSignInNote,
    ServerInfoTitle,
    ServerInfoLoading,
    ServerInfoLoadFailed,
    ServerInfoAvailable,
    ServerInfoUnavailable,
    ServerInfoAuth,
}

impl LoginText {
    #[cfg(test)]
    const ALL: &'static [LoginText] = &[
        Self::IdentifierLabel,
        Self::IdentifierPlaceholder,
        Self::PasswordLabel,
        Self::PasswordPlaceholder,
        Self::SigningIn,
        Self::ShowPassword,
        Self::HidePassword,
        Self::MissingIdentifier,
        Self::MissingPassword,
        Self::InvalidCredentials,
        Self::LocalUnavailable,
        Self::RateLimited,
        Self::Timeout,
        Self::Network,
        Self::Server,
        Self::SessionChecking,
        Self::SignedInTitle,
        Self::ContinueToChat,
        Self::SignOut,
        Self::SigningOut,
        Self::SignOutErrorPrefix,
        Self::LocalSignIn,
        Self::LocalSigningIn,
        Self::LocalSignInNote,
        Self::ServerInfoTitle,
        Self::ServerInfoLoading,
        Self::ServerInfoLoadFailed,
        Self::ServerInfoAvailable,
        Self::ServerInfoUnavailable,
        Self::ServerInfoAuth,
    ];
}

fn login_text(lang: Lang, key: LoginText) -> &'static str {
    let values: [&'static str; 3] = match key {
        LoginText::IdentifierLabel => [
            "邮箱或用户名",
            "Email or username",
            "البريد الإلكتروني أو اسم المستخدم",
        ],
        LoginText::IdentifierPlaceholder => [
            "邮箱或用户名",
            "Email or username",
            "البريد الإلكتروني أو اسم المستخدم",
        ],
        LoginText::PasswordLabel => ["密码", "Password", "كلمة المرور"],
        LoginText::PasswordPlaceholder => ["输入密码", "Enter your password", "أدخل كلمة المرور"],
        LoginText::SigningIn => ["正在登录…", "Signing in...", "جارٍ تسجيل الدخول..."],
        LoginText::ShowPassword => ["显示密码", "Show password", "إظهار كلمة المرور"],
        LoginText::HidePassword => ["隐藏密码", "Hide password", "إخفاء كلمة المرور"],
        LoginText::MissingIdentifier => [
            "请输入邮箱或用户名。",
            "Enter your email or username.",
            "أدخل بريدك الإلكتروني أو اسم المستخدم.",
        ],
        LoginText::MissingPassword => ["请输入密码。", "Enter your password.", "أدخل كلمة المرور."],
        LoginText::InvalidCredentials => [
            "邮箱/用户名或密码不正确，请重试。",
            "That email or username and password do not match. Try again.",
            "البريد الإلكتروني أو اسم المستخدم أو كلمة المرور غير صحيحة. حاول مرة أخرى.",
        ],
        LoginText::LocalUnavailable => [
            "本地登录在当前服务器上不可用：它可能已被停用，或你不在本机回环地址上。请改用邮箱和密码登录。",
            "Local sign-in isn't available on this server. It may be disabled, or you may not be on the local loopback address. Sign in with your email and password instead.",
            "تسجيل الدخول المحلي غير متاح على هذا الخادم. قد يكون معطّلًا، أو قد لا تكون على عنوان الاسترجاع المحلي. سجّل الدخول ببريدك الإلكتروني وكلمة المرور بدلًا من ذلك.",
        ],
        LoginText::RateLimited => [
            "操作过于频繁，请稍后再试。",
            "Too many attempts. Wait a moment and try again.",
            "محاولات كثيرة جدًا. انتظر قليلًا ثم حاول مرة أخرى.",
        ],
        LoginText::Timeout => [
            "服务器响应超时，请检查网络后重试。",
            "The server took too long to respond. Check your connection and try again.",
            "استغرق الخادم وقتًا طويلًا للرد. تحقق من اتصالك وحاول مرة أخرى.",
        ],
        LoginText::Network => [
            "无法连接服务器，请检查网络后重试。",
            "Could not reach the server. Check your connection and try again.",
            "تعذّر الوصول إلى الخادم. تحقق من اتصالك وحاول مرة أخرى.",
        ],
        LoginText::Server => [
            "服务器暂时无法完成请求，请稍后重试。",
            "The server could not complete the request. Try again later.",
            "تعذّر على الخادم إكمال الطلب. حاول مرة أخرى لاحقًا.",
        ],
        LoginText::SessionChecking => [
            "正在检查登录状态…",
            "Checking your session...",
            "جارٍ التحقق من جلستك...",
        ],
        LoginText::SignedInTitle => ["已登录", "You're signed in", "تم تسجيل دخولك"],
        LoginText::ContinueToChat => ["继续前往对话", "Continue to Chat", "المتابعة إلى الدردشة"],
        LoginText::SignOut => ["退出登录", "Sign out", "تسجيل الخروج"],
        LoginText::SigningOut => ["正在退出…", "Signing out...", "جارٍ تسجيل الخروج..."],
        LoginText::SignOutErrorPrefix => {
            ["退出失败：", "Could not sign out: ", "تعذّر تسجيل الخروج: "]
        }
        LoginText::LocalSignIn => [
            "使用本机 owner 登录（免密码）",
            "Use local owner sign-in (no password)",
            "تسجيل الدخول كمالك محلي (بدون كلمة مرور)",
        ],
        LoginText::LocalSigningIn => [
            "正在登录本机 owner…",
            "Signing in as local owner...",
            "جارٍ تسجيل الدخول كمالك محلي...",
        ],
        LoginText::LocalSignInNote => [
            "仅适用于本机（回环地址）上的 Chiron 服务器；若服务器已禁用本地登录则会失败。",
            "Only works when the Chiron server is on this machine (loopback). It fails if the server has disabled local sign-in.",
            "يعمل فقط عندما يكون خادم Chiron على هذا الجهاز (عنوان الاسترجاع المحلي). سيفشل إذا عطّل الخادم تسجيل الدخول المحلي.",
        ],
        LoginText::ServerInfoTitle => ["服务器信息", "Server information", "معلومات الخادم"],
        LoginText::ServerInfoLoading => [
            "正在读取服务器信息…",
            "Loading server information...",
            "جارٍ تحميل معلومات الخادم...",
        ],
        LoginText::ServerInfoLoadFailed => [
            "无法读取服务器信息：服务器不可达或协议不兼容。",
            "Couldn't load server information: the server is unreachable or incompatible.",
            "تعذّر تحميل معلومات الخادم: الخادم غير قابل للوصول أو غير متوافق.",
        ],
        LoginText::ServerInfoAvailable => ["可用能力", "Available capabilities", "القدرات المتاحة"],
        LoginText::ServerInfoUnavailable => [
            "不可用能力",
            "Unavailable capabilities",
            "القدرات غير المتاحة",
        ],
        LoginText::ServerInfoAuth => ["登录方式", "Sign-in methods", "طرق تسجيل الدخول"],
    };
    values[lang_index(lang)]
}

const fn lang_index(lang: Lang) -> usize {
    match lang {
        Lang::ZhCn => 0,
        Lang::EnUs => 1,
        Lang::Ar => 2,
    }
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};
    use std::future::Future;
    use std::pin::pin;
    use std::sync::Arc;
    use std::task::{Context as TaskContext, Poll, Waker};

    use chiron_client::{AuthUser, ClientError, TransportErrorKind};

    use super::{
        LOGIN_CARD_MAX_WIDTH, LoginApply, LoginController, LoginFailure, LoginFailureKind,
        LoginPage, LoginPhase, LoginServerMetaState, LoginSource, LoginText, account_display_name,
        error_text, lang_index, login_card_style, login_text,
    };
    use crate::dsh_theme::{DSH_DARK, DSH_LIGHT};
    use crate::dsh_tokens::{DSH_HAIRLINE_WIDTH, DSH_RADIUS_PANEL, DshElevationKind};
    use crate::i18n::Lang;
    use crate::tokens::contrast_ratio_hex;
    use futures_util::future::LocalBoxFuture;

    fn block_on<F: Future>(future: F) -> F::Output {
        let waker = Waker::noop();
        let mut context = TaskContext::from_waker(waker);
        let mut future = pin!(future);
        loop {
            match future.as_mut().poll(&mut context) {
                Poll::Ready(output) => return output,
                Poll::Pending => std::thread::yield_now(),
            }
        }
    }

    fn user() -> AuthUser {
        AuthUser {
            id: "u_1".to_owned(),
            email: "ada@example.com".to_owned(),
            name: "Ada Lovelace".to_owned(),
            role: "owner".to_owned(),
            nickname: None,
            username: Some("ada".to_owned()),
            tenant_id: Some(1),
            password_set: Some(true),
            must_change_password: Some(false),
        }
    }

    fn local_owner() -> AuthUser {
        AuthUser {
            id: "local_owner_1".to_owned(),
            email: String::new(),
            name: "Local Owner".to_owned(),
            role: "owner".to_owned(),
            nickname: None,
            username: Some("owner".to_owned()),
            tenant_id: Some(1),
            password_set: Some(false),
            must_change_password: Some(false),
        }
    }

    /// 测试用最小数据源：不访问网络，记录调用以便断言页面是否真的发起/遏制了请求。
    struct FakeSource {
        authenticated: Cell<bool>,
        login_result: RefCell<Result<AuthUser, ClientError>>,
        bootstrap_result: RefCell<Result<AuthUser, ClientError>>,
        session_result: RefCell<Result<AuthUser, ClientError>>,
        logout_result: RefCell<Result<(), ClientError>>,
        login_calls: RefCell<Vec<(String, String)>>,
        bootstrap_calls: Cell<usize>,
        session_calls: Cell<usize>,
        logout_calls: Cell<usize>,
    }

    impl FakeSource {
        fn new() -> Self {
            Self {
                authenticated: Cell::new(false),
                login_result: RefCell::new(Ok(user())),
                bootstrap_result: RefCell::new(Ok(local_owner())),
                session_result: RefCell::new(Ok(user())),
                logout_result: RefCell::new(Ok(())),
                login_calls: RefCell::new(Vec::new()),
                bootstrap_calls: Cell::new(0),
                session_calls: Cell::new(0),
                logout_calls: Cell::new(0),
            }
        }

        fn with_login(result: Result<AuthUser, ClientError>) -> Self {
            let source = Self::new();
            *source.login_result.borrow_mut() = result;
            source
        }
    }

    impl LoginSource for FakeSource {
        fn login<'a>(
            &'a self,
            identifier: &'a str,
            password: &'a str,
        ) -> LocalBoxFuture<'a, Result<AuthUser, ClientError>> {
            self.login_calls
                .borrow_mut()
                .push((identifier.to_owned(), password.to_owned()));
            let result = self.login_result.borrow().clone();
            Box::pin(async move { result })
        }

        fn bootstrap_local<'a>(&'a self) -> LocalBoxFuture<'a, Result<AuthUser, ClientError>> {
            self.bootstrap_calls.set(self.bootstrap_calls.get() + 1);
            let result = self.bootstrap_result.borrow().clone();
            Box::pin(async move { result })
        }

        fn current_session<'a>(&'a self) -> LocalBoxFuture<'a, Result<AuthUser, ClientError>> {
            self.session_calls.set(self.session_calls.get() + 1);
            let result = self.session_result.borrow().clone();
            Box::pin(async move { result })
        }

        fn logout<'a>(&'a self) -> LocalBoxFuture<'a, Result<(), ClientError>> {
            self.logout_calls.set(self.logout_calls.get() + 1);
            let result = self.logout_result.borrow().clone();
            Box::pin(async move { result })
        }

        fn is_authenticated(&self) -> bool {
            self.authenticated.get()
        }
    }

    #[test]
    fn successful_login_records_user_and_prevents_duplicate_submit() {
        let source = FakeSource::new();
        let mut controller = LoginController::new();

        let request = controller
            .begin_login("  ada@example.com  ", "correct horse")
            .expect("non-empty credentials start a login");
        assert_eq!(request.identifier(), "ada@example.com");
        assert_eq!(controller.phase(), LoginPhase::Submitting);
        assert!(controller.is_busy());
        assert!(controller.error().is_none());

        // 在途期间再次提交（如双击或再次 Enter）必须被拒绝，且不会多调一次数据源。
        assert!(
            controller
                .begin_login("ada@example.com", "another")
                .is_none()
        );
        assert_eq!(controller.phase(), LoginPhase::Submitting);
        assert!(source.login_calls.borrow().is_empty());

        let result = block_on(source.login(request.identifier(), "correct horse"));
        assert_eq!(
            controller.apply_login(request.attempt(), result),
            LoginApply::Applied
        );
        assert_eq!(controller.phase(), LoginPhase::SignedIn);
        assert!(controller.is_signed_in());
        assert_eq!(controller.current_user(), Some(&user()));
        let calls = source.login_calls.borrow();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0, "ada@example.com");
        assert_eq!(calls[0].1, "correct horse");
        drop(calls);

        // 过期/重复的结果不得覆盖已建立的会话。
        assert_eq!(
            controller.apply_login(
                request.attempt(),
                Err(ClientError::Unauthenticated("late failure".to_owned()))
            ),
            LoginApply::Stale
        );
        assert!(controller.is_signed_in());
        assert_eq!(controller.current_user(), Some(&user()));
    }

    #[test]
    fn failed_login_returns_to_idle_with_classified_error() {
        let cases = [
            (
                ClientError::Unauthenticated("wrong password".to_owned()),
                LoginFailureKind::InvalidCredentials,
            ),
            (
                ClientError::HttpStatus {
                    status: 401,
                    code: Some("invalid_credentials".to_owned()),
                    message: None,
                },
                LoginFailureKind::InvalidCredentials,
            ),
            (
                ClientError::HttpStatus {
                    status: 429,
                    code: Some("rate_limited".to_owned()),
                    message: None,
                },
                LoginFailureKind::RateLimited,
            ),
            (
                ClientError::Transport {
                    kind: TransportErrorKind::Connect,
                    message: "connection refused".to_owned(),
                },
                LoginFailureKind::Network,
            ),
            (
                ClientError::Transport {
                    kind: TransportErrorKind::Timeout,
                    message: "timed out".to_owned(),
                },
                LoginFailureKind::Timeout,
            ),
            (
                ClientError::HttpStatus {
                    status: 503,
                    code: None,
                    message: Some("model unavailable".to_owned()),
                },
                LoginFailureKind::Server,
            ),
        ];

        for (error, expected) in cases {
            let source = FakeSource::with_login(Err(error));
            let mut controller = LoginController::new();
            let request = controller
                .begin_login("ada@example.com", "wrong password")
                .expect("credentials start a login");
            let result = block_on(source.login(request.identifier(), "wrong password"));
            assert_eq!(
                controller.apply_login(request.attempt(), result),
                LoginApply::Applied
            );
            let failure = controller.error().expect("failure is visible");
            assert_eq!(failure.kind, expected);
            assert_eq!(controller.phase(), LoginPhase::Idle);
            assert!(!controller.is_signed_in());
            assert!(controller.current_user().is_none());
            assert_eq!(source.login_calls.borrow().len(), 1);
            // 失败后用户可以直接重试，不会被卡在在途状态。
            assert!(
                controller
                    .begin_login("ada@example.com", "new password")
                    .is_some()
            );
        }
    }

    #[test]
    fn empty_or_blank_credentials_are_rejected_without_calling_source() {
        let source = FakeSource::new();
        let mut controller = LoginController::new();

        assert!(controller.begin_login("", "password").is_none());
        assert_eq!(
            controller.error().map(|failure| failure.kind),
            Some(LoginFailureKind::MissingIdentifier)
        );
        assert!(controller.begin_login("   ", "password").is_none());
        assert_eq!(
            controller.error().map(|failure| failure.kind),
            Some(LoginFailureKind::MissingIdentifier)
        );
        assert!(controller.begin_login("ada@example.com", "").is_none());
        assert_eq!(
            controller.error().map(|failure| failure.kind),
            Some(LoginFailureKind::MissingPassword)
        );
        assert_eq!(controller.phase(), LoginPhase::Idle);

        // 编辑输入会清除上一次失败，随后可以正常开始登录。
        assert!(controller.clear_error());
        assert!(controller.error().is_none());
        assert!(!controller.clear_error());
        assert!(source.login_calls.borrow().is_empty());

        // 密码不做 trim：含空格的密码按用户输入原样交给客户端。
        let request = controller
            .begin_login(" ada@example.com ", " pass with space ")
            .expect("identifier trimmed, password preserved");
        assert_eq!(request.identifier(), "ada@example.com");
        let _ = block_on(source.login(request.identifier(), " pass with space "));
        assert_eq!(
            source.login_calls.borrow()[0].1.as_str(),
            " pass with space "
        );
    }

    #[test]
    fn existing_session_is_verified_and_blocks_password_login() {
        let source = FakeSource::new();
        source.authenticated.set(true);
        let mut controller = LoginController::new();

        let attempt = controller
            .begin_session_check()
            .expect("idle controller starts a session check");
        assert_eq!(controller.phase(), LoginPhase::CheckingSession);
        // 检查期间不接受新的登录。
        assert!(controller.begin_login("ada@example.com", "pw").is_none());

        let result = block_on(source.current_session());
        assert_eq!(
            controller.apply_session_check(attempt, result),
            LoginApply::Applied
        );
        assert_eq!(source.session_calls.get(), 1);
        assert!(controller.is_signed_in());
        assert_eq!(controller.current_user(), Some(&user()));
        assert_eq!(controller.phase(), LoginPhase::SignedIn);

        // 已认证状态不再发起密码登录，也不覆盖已有用户。
        assert!(controller.begin_login("ada@example.com", "pw").is_none());
        assert!(source.login_calls.borrow().is_empty());
        assert!(controller.current_user().is_some());
    }

    #[test]
    fn session_check_without_session_stays_quiet_and_other_failures_are_visible() {
        let source = FakeSource::new();
        *source.session_result.borrow_mut() =
            Err(ClientError::Unauthenticated("no token".to_owned()));
        let mut controller = LoginController::new();
        let attempt = controller.begin_session_check().unwrap();
        let result = block_on(source.current_session());
        assert_eq!(
            controller.apply_session_check(attempt, result),
            LoginApply::Applied
        );
        assert_eq!(controller.phase(), LoginPhase::Idle);
        assert!(controller.error().is_none());
        assert!(!controller.is_signed_in());

        // 会话校验遇到网络错误时给出真实错误，但表单仍可用来重新登录。
        let source = FakeSource::new();
        *source.session_result.borrow_mut() = Err(ClientError::Transport {
            kind: TransportErrorKind::Connect,
            message: "offline".to_owned(),
        });
        let mut controller = LoginController::new();
        let attempt = controller.begin_session_check().unwrap();
        let result = block_on(source.current_session());
        assert_eq!(
            controller.apply_session_check(attempt, result),
            LoginApply::Applied
        );
        assert_eq!(controller.phase(), LoginPhase::Idle);
        assert_eq!(
            controller.error().map(|failure| failure.kind),
            Some(LoginFailureKind::Network)
        );
        assert!(controller.begin_login("ada@example.com", "pw").is_some());
    }

    #[test]
    fn logout_clears_user_and_failure_keeps_it() {
        let source = FakeSource::new();
        let mut controller = LoginController::new();
        let attempt = controller.begin_session_check().unwrap();
        let result = block_on(source.current_session());
        controller.apply_session_check(attempt, result);
        assert!(controller.is_signed_in());

        // 失败：保留用户与错误，回到已登录状态。
        *source.logout_result.borrow_mut() = Err(ClientError::Transport {
            kind: TransportErrorKind::Request,
            message: "offline".to_owned(),
        });
        let attempt = controller
            .begin_logout()
            .expect("signed-in user can sign out");
        assert_eq!(controller.phase(), LoginPhase::SigningOut);
        let result = block_on(source.logout());
        assert_eq!(
            controller.apply_logout(attempt, result),
            LoginApply::Applied
        );
        assert_eq!(controller.phase(), LoginPhase::SignedIn);
        assert_eq!(
            controller.error().map(|failure| failure.kind),
            Some(LoginFailureKind::Network)
        );
        assert_eq!(controller.current_user(), Some(&user()));
        assert!(controller.begin_login("ada@example.com", "pw").is_none());

        // 成功：清空用户并回到空闲。
        *source.logout_result.borrow_mut() = Ok(());
        let attempt = controller.begin_logout().unwrap();
        let result = block_on(source.logout());
        assert_eq!(
            controller.apply_logout(attempt, result),
            LoginApply::Applied
        );
        assert_eq!(controller.phase(), LoginPhase::Idle);
        assert!(controller.current_user().is_none());
        assert!(controller.error().is_none());
        assert_eq!(source.logout_calls.get(), 2);
    }

    #[test]
    fn failure_output_never_contains_server_text_password_or_token() {
        let failure = LoginFailure::from_client_error(&ClientError::Unauthenticated(
            "token=super-secret-token password=super-secret-password".to_owned(),
        ));
        let rendered = format!("{failure:?}");
        assert!(!rendered.contains("super-secret-token"));
        assert!(!rendered.contains("super-secret-password"));

        let message = error_text(Lang::EnUs, failure);
        assert!(!message.contains("super-secret-token"));
        assert!(!message.contains("super-secret-password"));
        assert!(message.contains("do not match"));
    }

    #[test]
    fn login_copy_is_present_in_all_three_languages() {
        assert_eq!(LoginText::ALL.len(), 30);
        for key in LoginText::ALL {
            let mut seen = std::collections::HashSet::new();
            for lang in Lang::ALL {
                let value = login_text(*lang, *key);
                assert!(!value.trim().is_empty(), "missing {key:?} for {lang:?}");
                seen.insert(value);
            }
            // 标识符占位符与标签在中文里可以相同，但不允许三种语言全相同（那通常意味着
            // 某份翻译忘了填）。英文和阿拉伯语至少略有差异。
            assert!(seen.len() >= 2, "untranslated login text: {key:?}");
        }
        assert_eq!(lang_index(Lang::ZhCn), 0);
        assert_eq!(lang_index(Lang::EnUs), 1);
        assert_eq!(lang_index(Lang::Ar), 2);
    }

    #[test]
    fn login_visuals_use_dsh_tokens_and_meet_contrast() {
        for theme in [DSH_LIGHT, DSH_DARK] {
            let palette = theme.palette;
            let style = login_card_style(palette);
            assert_eq!(style.max_width, LOGIN_CARD_MAX_WIDTH);
            assert_eq!(style.padding, 24.0);
            assert_eq!(style.radius, DSH_RADIUS_PANEL);
            assert_eq!(style.border_width, DSH_HAIRLINE_WIDTH);
            assert_eq!(style.background, palette.bg.layer_1);
            assert_eq!(style.border, palette.border.l3);
            assert_eq!(style.elevation, DshElevationKind::Panel);

            // 错误正文（accessible.error）在卡片表面满足正文 AA。
            let error_ratio = contrast_ratio_hex(palette.accessible.error, palette.bg.layer_1)
                .expect("valid hex");
            assert!(
                error_ratio >= 4.5,
                "{theme:?} error text contrast {error_ratio:.2} is below AA"
            );
            // 主按钮为单色反白，前景/背景达到 AA。
            let button_ratio = contrast_ratio_hex(
                palette.label.primary_foreground,
                palette.button.primary_fill,
            )
            .expect("valid hex");
            assert!(
                button_ratio >= 4.5,
                "{theme:?} primary button contrast {button_ratio:.2} is below AA"
            );
            // 焦点环（业务蓝）与页面底色满足非文本 3:1。
            let focus_ratio = contrast_ratio_hex(palette.state.business_primary, palette.bg.base)
                .expect("valid hex");
            assert!(
                focus_ratio >= 3.0,
                "{theme:?} focus ring contrast {focus_ratio:.2} is below non-text AA"
            );
        }
    }

    #[test]
    fn account_labels_prefer_nickname_then_name() {
        let mut user = user();
        assert_eq!(account_display_name(&user), "Ada Lovelace");
        let mut with_nickname = user.clone();
        with_nickname.nickname = Some("Ada".to_owned());
        user = with_nickname;
        assert_eq!(account_display_name(&user), "Ada");

        let fallback = AuthUser {
            id: "u_2".to_owned(),
            ..AuthUser::default()
        };
        assert_eq!(account_display_name(&fallback), "u_2");
        assert!(super::account_detail(&fallback).is_none());
    }

    #[test]
    fn local_bootstrap_login_records_user_and_prevents_duplicate_submit() {
        let source = FakeSource::new();
        let mut controller = LoginController::new();

        let attempt = controller
            .begin_local_bootstrap()
            .expect("idle controller starts local bootstrap");
        assert_eq!(controller.phase(), LoginPhase::BootstrappingLocal);
        assert!(controller.is_busy());
        assert!(controller.error().is_none());

        // 在途期间任何入口再次提交都必须被拒绝，不能多调一次数据源。
        assert!(controller.begin_local_bootstrap().is_none());
        assert!(controller.begin_login("ada@example.com", "pw").is_none());
        assert!(controller.begin_session_check().is_none());
        assert!(controller.begin_logout().is_none());
        assert_eq!(controller.phase(), LoginPhase::BootstrappingLocal);
        assert_eq!(source.bootstrap_calls.get(), 0);

        let result = block_on(source.bootstrap_local());
        assert_eq!(
            controller.apply_local_bootstrap(attempt, result),
            LoginApply::Applied
        );
        assert_eq!(controller.phase(), LoginPhase::SignedIn);
        assert!(controller.is_signed_in());
        assert_eq!(controller.current_user(), Some(&local_owner()));
        assert_eq!(source.bootstrap_calls.get(), 1);
        assert!(source.login_calls.borrow().is_empty());
        assert!(controller.begin_login("ada@example.com", "pw").is_none());
        assert!(controller.begin_local_bootstrap().is_none());

        // 迟到的第二次结果不能覆盖已建立的本地 owner 身份。
        assert_eq!(
            controller.apply_local_bootstrap(
                attempt,
                Err(ClientError::Unauthenticated("late failure".to_owned()))
            ),
            LoginApply::Stale
        );
        assert_eq!(controller.current_user(), Some(&local_owner()));
    }

    #[test]
    fn failed_local_bootstrap_is_classified_without_leaking_server_text() {
        let cases = [
            (
                ClientError::Unauthenticated("raw-server-marker".to_owned()),
                LoginFailureKind::LocalUnavailable,
                None,
            ),
            (
                ClientError::HttpStatus {
                    status: 401,
                    code: Some("bootstrap_disabled".to_owned()),
                    message: Some("raw-server-marker".to_owned()),
                },
                LoginFailureKind::LocalUnavailable,
                Some(401),
            ),
            (
                ClientError::HttpStatus {
                    status: 403,
                    code: None,
                    message: Some("raw-server-marker".to_owned()),
                },
                LoginFailureKind::LocalUnavailable,
                Some(403),
            ),
            (
                ClientError::HttpStatus {
                    status: 429,
                    code: Some("rate_limited".to_owned()),
                    message: Some("raw-server-marker".to_owned()),
                },
                LoginFailureKind::RateLimited,
                Some(429),
            ),
            (
                ClientError::Transport {
                    kind: TransportErrorKind::Connect,
                    message: "raw-server-marker".to_owned(),
                },
                LoginFailureKind::Network,
                None,
            ),
            (
                ClientError::Transport {
                    kind: TransportErrorKind::Timeout,
                    message: "raw-server-marker".to_owned(),
                },
                LoginFailureKind::Timeout,
                None,
            ),
            (
                ClientError::HttpStatus {
                    status: 503,
                    code: None,
                    message: Some("raw-server-marker".to_owned()),
                },
                LoginFailureKind::Server,
                Some(503),
            ),
        ];

        for (error, expected_kind, expected_status) in cases {
            let source = FakeSource::new();
            *source.bootstrap_result.borrow_mut() = Err(error);
            let mut controller = LoginController::new();
            let attempt = controller
                .begin_local_bootstrap()
                .expect("idle controller starts local bootstrap");
            let result = block_on(source.bootstrap_local());
            assert_eq!(
                controller.apply_local_bootstrap(attempt, result),
                LoginApply::Applied
            );
            let failure = controller.error().expect("failure is visible");
            assert_eq!(failure.kind, expected_kind);
            assert_eq!(failure.status, expected_status);
            assert!(!format!("{failure:?}").contains("raw-server-marker"));
            let message = error_text(Lang::EnUs, failure);
            assert!(!message.contains("raw-server-marker"));
            if expected_kind == LoginFailureKind::LocalUnavailable {
                assert!(message.contains("Local sign-in isn't available"));
            }
            assert_eq!(controller.phase(), LoginPhase::Idle);
            assert!(controller.current_user().is_none());
            assert_eq!(source.bootstrap_calls.get(), 1);
            assert!(source.login_calls.borrow().is_empty());
            // 失败后本地入口仍可重试。
            assert!(controller.begin_local_bootstrap().is_some());
        }
    }

    #[test]
    fn late_local_bootstrap_result_cannot_override_password_login() {
        let source = FakeSource::new();
        *source.bootstrap_result.borrow_mut() = Err(ClientError::Transport {
            kind: TransportErrorKind::Connect,
            message: "offline".to_owned(),
        });
        let mut controller = LoginController::new();

        let local_attempt = controller.begin_local_bootstrap().unwrap();
        let local_result = block_on(source.bootstrap_local());
        assert_eq!(
            controller.apply_local_bootstrap(local_attempt, local_result),
            LoginApply::Applied
        );
        assert_eq!(controller.phase(), LoginPhase::Idle);

        let request = controller
            .begin_login("ada@example.com", "pw")
            .expect("failed local bootstrap releases the controller");
        assert_eq!(controller.phase(), LoginPhase::Submitting);
        // 迟到的本地 bootstrap 成功响应必须被忽略，不能改变密码登录在途状态。
        assert_eq!(
            controller.apply_local_bootstrap(local_attempt, Ok(local_owner())),
            LoginApply::Stale
        );
        assert_eq!(controller.phase(), LoginPhase::Submitting);
        assert!(controller.current_user().is_none());

        let password_result = block_on(source.login(request.identifier(), "pw"));
        assert_eq!(
            controller.apply_login(request.attempt(), password_result),
            LoginApply::Applied
        );
        assert_eq!(controller.current_user(), Some(&user()));
    }

    #[test]
    fn local_sign_in_copy_is_localized_and_mentions_loopback() {
        let local_keys = [
            LoginText::LocalSignIn,
            LoginText::LocalSigningIn,
            LoginText::LocalSignInNote,
            LoginText::LocalUnavailable,
        ];
        for lang in Lang::ALL {
            for key in local_keys {
                assert!(
                    !login_text(*lang, key).trim().is_empty(),
                    "missing {key:?} for {lang:?}"
                );
            }
            let note = login_text(*lang, LoginText::LocalSignInNote).to_lowercase();
            let mentions_loopback = match lang {
                Lang::ZhCn => note.contains("本机") || note.contains("回环"),
                Lang::EnUs => note.contains("this machine") || note.contains("loopback"),
                Lang::Ar => note.contains("الجهاز") || note.contains("المحلي"),
            };
            assert!(
                mentions_loopback,
                "local-only note missing loopback hint for {lang:?}: {note}"
            );

            let unavailable = login_text(*lang, LoginText::LocalUnavailable).to_lowercase();
            let mentions_password_fallback = match lang {
                Lang::ZhCn => unavailable.contains("密码"),
                Lang::EnUs => unavailable.contains("password"),
                Lang::Ar => unavailable.contains("كلمة المرور"),
            };
            assert!(
                mentions_password_fallback,
                "local failure copy lacks password fallback for {lang:?}: {unavailable}"
            );
        }
    }

    #[test]
    #[allow(clippy::arc_with_non_send_sync)]
    fn remote_login_options_hide_local_owner_and_request_server_metadata() {
        let page = LoginPage::with_source_options(
            Arc::new(FakeSource::new()),
            DSH_DARK,
            Lang::ZhCn,
            false,
        );
        assert!(!page.local_owner_enabled);
        assert_eq!(page.server_meta, LoginServerMetaState::Loading);

        let page = LoginPage::with_source(Arc::new(FakeSource::new()), DSH_DARK, Lang::ZhCn);
        assert!(page.local_owner_enabled);
        assert_eq!(page.server_meta, LoginServerMetaState::Disabled);
        assert_eq!(page.phase(), LoginPhase::Idle);
    }
}
