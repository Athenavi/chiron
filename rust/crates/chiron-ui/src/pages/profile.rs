//! DSH 风格 Profile 页面（独立 GPUI 实体 + 纯状态控制器）。
//!
//! - 身份来自真实 `ChironClient::current_session()`（或调用方传入的真实 `AuthUser`）；
//! - 登出调用真实 `logout()`；失败后重新读取会话，按客户端真实本地状态决定是否结束；
//! - 偏好仅为 `get_preferences()` 的只读展示，不提供保存；
//! - 显示名更新与改密调用真实 `update_profile` / `change_password`；成功后刷新页面内的
//!   真实 `AuthUser`，并发出 `ProfileEvent::ProfileUpdated { user }` 供 Shell 同步当前用户
//!   与 Chat 用户缓存。
//! - 2FA / Windows Hello / API key 仍无后端，页面明确标注且不提供控件。
//!
//! 本模块不引用 `AppShell` 或 `shell::*` 的私有状态，可在桌面与 wasm 复用。
//!
//! # Shell 接入
//!
//! ```ignore
//! // 使用真实 client；也可以传 with_user(client, theme, lang, user) 复用已加载的 AuthUser。
//! let profile = cx.new(|cx| ProfilePage::new(client.clone(), theme_name, lang));
//! let _profile_subscription = cx.subscribe(
//!     &profile,
//!     |shell: &mut AppShell, _page, event: &ProfileEvent, cx| {
//!         match event {
//!             ProfileEvent::LoggedOut { .. } | ProfileEvent::Unauthenticated => {
//!                 // 本地会话已不存在：清理 shell 的认证 UI 并展示登录页。
//!             }
//!             ProfileEvent::LogoutFailed { .. } => {
//!                 // 会话仍然有效：留在 Profile，页面自己显示失败原因。
//!             }
//!             ProfileEvent::ProfileUpdated { user } => {
//!                 // 真实用户已更新：同步 shell 当前用户与 Chat 用户缓存；不切页。
//!             }
//!         }
//!         cx.notify();
//!     },
//! );
//! // 渲染 Profile 时：.child(profile.clone())
//! // 主题/语言变化时：
//! // let mut changed = page.set_theme(theme_name);
//! // changed |= page.set_lang(lang);
//! // if changed { cx.notify(); }
//! ```
//!
//! 显示名/改密成功后发出 `ProfileEvent::ProfileUpdated { user }`；`shell::page_host` 在
//! `handle_profile_event` 中用真实 `AuthUser` 同步 `auth_user` 与 `ChatState` 的用户缓存，
//! 后续 hydration 不会用旧的 `chat.user()` 回退侧栏/账户显示。本页仍不直接依赖
//! `AppShell` 或 `shell::*` 的私有状态。

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use chiron_client::{
    AuthUser, ChangePasswordRequest, ChironClient, ClientError, PROFILE_NAME_MAX_CHARS,
    TransportErrorKind, UpdateProfileRequest, UserPreferences,
};
use gpui_kit::base::{LogicalStyledExt as _, StyledExt as _};
use gpui_kit::component::input::{InputEvent, InputState};
use gpui_kit::prelude::{
    FluentBuilder as _, InteractiveElement as _, StatefulInteractiveElement as _,
};
use gpui_kit::*;

use crate::components::{Badge, BadgeTone, Button, ButtonSize, InputField, apply_type, color};
use crate::dsh_theme::{DshPalette as Palette, DshTheme, dsh_theme_for};
use crate::dsh_tokens::{
    DSH_HAIRLINE_WIDTH, DSH_RADIUS_MD, DSH_RADIUS_XL, DSH_SPACE_2, DSH_SPACE_4, DSH_SPACE_6,
    DSH_SPACE_8, DSH_SPACE_10, DSH_SPACE_12, DSH_SPACE_16, DSH_SPACE_20, DSH_SPACE_24,
    DSH_SPACE_32, DSH_TYPE_BASE_16_STRONG, DSH_TYPE_CONTROL, DSH_TYPE_CONTROL_STRONG,
    DSH_TYPE_SMALL, DSH_TYPE_SMALL_STRONG, DSH_TYPE_TITLE_L,
};
use crate::i18n::{Lang, Msg, tr};
use crate::icons::{Icon, IconKind};
use crate::theme::ThemeName;

/// DSH 设置内容列宽（720px）。
const PROFILE_CONTENT_MAX_WIDTH: f32 = 720.0;
/// 账号头像直径。
const PROFILE_AVATAR_SIZE: f32 = 44.0;
/// 加载/错误/未认证状态卡片的图标容器直径。
const PROFILE_STATE_ICON_SIZE: f32 = 44.0;
/// 字段网格的最小列宽；窄屏自动变为单列。
const PROFILE_FIELD_MIN_WIDTH: f32 = 210.0;
/// 设置行最小高度。
const PROFILE_ROW_MIN_HEIGHT: f32 = 44.0;
/// 新口令的最小 UTF-8 字节数；与网关既有策略一致，仅用于本地即时校验。
const PROFILE_PASSWORD_MIN_BYTES: usize = 8;
/// 新口令的最大 UTF-8 字节数；与网关既有策略一致，仅用于本地即时校验。
const PROFILE_PASSWORD_MAX_BYTES: usize = 128;

// ---------------------------------------------------------------------------
// 数据源抽象
// ---------------------------------------------------------------------------

/// Profile 页面需要的异步 future 类型。
///
/// native 上要求 `Send` 以便进入 GPUI 的异步调度；wasm 上 GPUI 使用本地 future，
/// 因此与 `chiron-client` 一样用 cfg 去掉 `Send` 约束。
#[cfg(not(target_arch = "wasm32"))]
pub type ProfileFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;
/// Profile 页面需要的异步 future 类型（wasm 版本）。
#[cfg(target_arch = "wasm32")]
pub type ProfileFuture<'a, T> = Pin<Box<dyn Future<Output = T> + 'a>>;

/// Profile 页的最小数据源。
///
/// 当前会话、登出、偏好读取必须由实现提供；显示名更新与改密提供默认拒绝实现，只有真实
/// 支持这些操作的 transport 才覆盖。故意没有偏好保存、2FA 或 API key 方法。
pub trait ProfileSource: Send + Sync {
    /// 读取当前登录会话；401 必须映射为 [`ClientError::Unauthenticated`]。
    fn current_session(&self) -> ProfileFuture<'_, Result<AuthUser, ClientError>>;
    /// 执行真实登出。
    ///
    /// 真实 `ChironClient` 的契约是在请求前先丢弃本地 token，因此即使这里返回错误，
    /// 本地会话也可能已经结束；[`perform_logout`] 会在失败后重新探测。
    fn logout(&self) -> ProfileFuture<'_, Result<(), ClientError>>;
    /// 读取当前用户的真实偏好（只读展示）。
    fn get_preferences(&self) -> ProfileFuture<'_, Result<UserPreferences, ClientError>>;
    /// 只更新当前登录用户的显示名（目标账号由当前会话决定，不存在 id 参数）。
    fn update_profile<'a>(
        &'a self,
        name: &'a str,
    ) -> ProfileFuture<'a, Result<AuthUser, ClientError>> {
        let _ = name;
        Box::pin(async {
            Err(ClientError::Unsupported(
                "profile updates are not supported by this profile source".to_owned(),
            ))
        })
    }
    /// 修改当前登录用户的口令；已有口令账号由网关校验旧口令。
    fn change_password<'a>(
        &'a self,
        old_password: &'a str,
        new_password: &'a str,
    ) -> ProfileFuture<'a, Result<AuthUser, ClientError>> {
        let _ = (old_password, new_password);
        Box::pin(async {
            Err(ClientError::Unsupported(
                "password changes are not supported by this profile source".to_owned(),
            ))
        })
    }
}

/// 用真实 [`ChironClient`] 实现 [`ProfileSource`] 的生产适配器。
pub struct ClientProfileSource {
    client: Arc<dyn ChironClient>,
}

impl ClientProfileSource {
    /// 包装真实 client；不缓存身份、不记录 token。
    pub fn new(client: Arc<dyn ChironClient>) -> Self {
        Self { client }
    }
}

impl ProfileSource for ClientProfileSource {
    fn current_session(&self) -> ProfileFuture<'_, Result<AuthUser, ClientError>> {
        Box::pin(async move { self.client.current_session().await })
    }

    fn logout(&self) -> ProfileFuture<'_, Result<(), ClientError>> {
        Box::pin(async move { self.client.logout().await })
    }

    fn get_preferences(&self) -> ProfileFuture<'_, Result<UserPreferences, ClientError>> {
        Box::pin(async move { self.client.get_preferences().await })
    }

    fn update_profile<'a>(
        &'a self,
        name: &'a str,
    ) -> ProfileFuture<'a, Result<AuthUser, ClientError>> {
        Box::pin(async move {
            self.client
                .update_profile(&UpdateProfileRequest::new(name))
                .await
        })
    }

    fn change_password<'a>(
        &'a self,
        old_password: &'a str,
        new_password: &'a str,
    ) -> ProfileFuture<'a, Result<AuthUser, ClientError>> {
        Box::pin(async move {
            self.client
                .change_password(&ChangePasswordRequest::new(old_password, new_password))
                .await
        })
    }
}

impl From<Arc<dyn ChironClient>> for ClientProfileSource {
    fn from(client: Arc<dyn ChironClient>) -> Self {
        Self::new(client)
    }
}

// ---------------------------------------------------------------------------
// 错误分类
// ---------------------------------------------------------------------------

/// 页面可展示的错误类别。
///
/// 只保留稳定的类别与 HTTP 状态码；**不保存** `ClientError` 中的服务器消息或错误码文本，
/// 从而不会把令牌、密码或服务端任意文本带入 UI / 日志 / 事件。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProfileErrorKind {
    /// 客户端配置错误。
    Configuration,
    /// 无法连接服务器，或请求/响应体传输失败。
    Network,
    /// 请求超时。
    Timeout,
    /// 会话缺失、失效，或服务器返回 401。
    Unauthenticated,
    /// 服务器返回 403。
    Forbidden,
    /// 服务器返回 404。
    NotFound,
    /// 服务器返回 429。
    RateLimited,
    /// 服务器返回 5xx。
    Server,
    /// 其他非成功 HTTP 状态。
    Http,
    /// 响应体超过客户端限制。
    ResponseTooLarge,
    /// 成功状态码但响应格式不符合契约。
    InvalidResponse,
    /// 当前环境不支持该操作。
    Unsupported,
}

/// 脱敏后的 Profile 错误分类（不含任何原始消息）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProfileError {
    /// 错误类别。
    pub kind: ProfileErrorKind,
    /// 仅对 HTTP 错误保留状态码。
    pub status: Option<u16>,
}

impl ProfileError {
    /// 把 client 错误归类；丢弃原始消息、错误码文本与字符串。
    pub fn from_client(error: &ClientError) -> Self {
        let (kind, status) = match error {
            ClientError::Config(_) => (ProfileErrorKind::Configuration, None),
            ClientError::Transport {
                kind: TransportErrorKind::Timeout,
                ..
            } => (ProfileErrorKind::Timeout, None),
            ClientError::Transport { .. } => (ProfileErrorKind::Network, None),
            ClientError::HttpStatus { status, .. } => {
                let kind = match status {
                    401 => ProfileErrorKind::Unauthenticated,
                    403 => ProfileErrorKind::Forbidden,
                    404 => ProfileErrorKind::NotFound,
                    429 => ProfileErrorKind::RateLimited,
                    500..=599 => ProfileErrorKind::Server,
                    _ => ProfileErrorKind::Http,
                };
                (kind, Some(*status))
            }
            ClientError::ResponseTooLarge { .. } => (ProfileErrorKind::ResponseTooLarge, None),
            ClientError::InvalidResponse(_) => (ProfileErrorKind::InvalidResponse, None),
            ClientError::Unauthenticated(_) => (ProfileErrorKind::Unauthenticated, None),
            ClientError::Unsupported(_) => (ProfileErrorKind::Unsupported, None),
        };
        Self { kind, status }
    }

    /// 是否表示当前会话已不可用（401 / `Unauthenticated`）。
    pub fn is_unauthenticated(&self) -> bool {
        self.kind == ProfileErrorKind::Unauthenticated
    }
}

impl From<&ClientError> for ProfileError {
    fn from(error: &ClientError) -> Self {
        Self::from_client(error)
    }
}

// ---------------------------------------------------------------------------
// 安全展示模型
// ---------------------------------------------------------------------------

/// Profile 页面的安全身份投影。
///
/// 只包含页面实际展示的字段；`password_set` / `must_change_password` 等与密码相关的标志
/// 和任何令牌、哈希都不在此结构中，因此无法被模板、日志或事件意外带出。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProfileIdentity {
    /// 展示名：`name` → `nickname` → `username` → `email`，全部为空时为 `None`。
    pub display_name: Option<String>,
    /// 登录邮箱（非空）。
    pub email: Option<String>,
    /// 登录名（非空）。
    pub username: Option<String>,
    /// 角色（原始值，非空）。
    pub role: Option<String>,
    /// 账号 id（非空）。
    pub account_id: Option<String>,
    /// 租户 id。
    pub tenant_id: Option<u64>,
    /// 头像首字母；没有可用展示名时为 `None`。
    pub initials: Option<String>,
}

impl ProfileIdentity {
    /// 从真实 `AuthUser` 投影出安全展示字段；不复制密码相关标志。
    pub fn from_user(user: &AuthUser) -> Self {
        let display_name = preferred_display_name(user);
        let initials = display_name.as_deref().and_then(initials_for);
        Self {
            display_name,
            email: non_empty(&user.email),
            username: user.username.as_deref().and_then(non_empty),
            role: non_empty(&user.role),
            account_id: non_empty(&user.id),
            tenant_id: user.tenant_id,
            initials,
        }
    }
}

fn non_empty(value: &str) -> Option<String> {
    let trimmed = value.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

fn preferred_display_name(user: &AuthUser) -> Option<String> {
    [
        Some(user.name.as_str()),
        user.nickname.as_deref(),
        user.username.as_deref(),
        Some(user.email.as_str()),
    ]
    .into_iter()
    .flatten()
    .find_map(non_empty)
}

fn initials_for(name: &str) -> Option<String> {
    let first = name.trim().chars().find(|ch| ch.is_alphanumeric())?;
    Some(first.to_uppercase().next().unwrap_or(first).to_string())
}

// ---------------------------------------------------------------------------
// 页面状态与事件
// ---------------------------------------------------------------------------

/// 当前登录会话的身份加载状态。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProfilePhase {
    /// 尚未开始加载（首次渲染会自动开始）。
    Idle,
    /// 正在调用 `current_session`。
    Loading,
    /// 已取得真实用户，可以使用页面动作。
    Ready,
    /// 当前会话不存在或已失效（401）。
    Unauthenticated,
    /// 页面主动登出后，本地会话已结束。
    LoggedOut,
    /// 身份加载失败（非 401）。
    Failed(ProfileError),
}

/// 真实偏好的只读加载状态。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PreferencesPhase {
    /// 尚未请求。
    NotLoaded,
    /// 正在调用 `get_preferences`。
    Loading,
    /// 已拿到真实偏好。
    Loaded(UserPreferences),
    /// 读取失败（非 401）。
    Failed(ProfileError),
}

/// 登出动作的状态。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LogoutPhase {
    /// 当前没有进行中的登出（可能从未尝试，也可能上次尝试尚未记录失败）。
    Idle,
    /// `logout()` 正在执行；按钮已禁用，重复提交会被拒绝。
    Pending,
    /// 登出请求失败，且探测确认当前会话仍然有效；页面保持登录并显示原因。
    Failed(ProfileError),
}

/// 新口令未通过既有强度/长度策略的原因（与网关策略保持一致）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PasswordPolicyIssue {
    /// 口令短于 8 UTF-8 字节。
    TooShort,
    /// 口令长于 128 UTF-8 字节。
    TooLong,
    /// 缺少大写字母。
    MissingUppercase,
    /// 缺少小写字母。
    MissingLowercase,
    /// 缺少数字。
    MissingDigit,
    /// 缺少特殊字符（标点、符号或空格）。
    MissingSpecial,
}

/// 显示名更新表单的客户端/服务端失败分类（不携带服务器原文）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NameUpdateError {
    /// 本地校验：trim 后为空。
    Empty,
    /// 本地校验：超过最大字符数。
    TooLong,
    /// 服务端以 400 `invalid_profile` 拒绝。
    Rejected,
    /// 服务端以 409 拒绝。
    Conflict,
    /// 其他错误；只保留脱敏后的类别与状态码。
    Client(ProfileError),
}

/// 显示名更新动作的状态。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NameUpdatePhase {
    /// 尚无进行中的动作，也没有成功/失败反馈。
    Idle,
    /// 真实 `update_profile` 正在执行；表单与相关动作禁用，重复提交被拒绝。
    Submitting,
    /// 已成功保存并刷新真实 `AuthUser`。
    Succeeded,
    /// 保存失败；页面保持登录并显示原因。
    Failed(NameUpdateError),
}

/// 口令修改表单的客户端/服务端失败分类（不携带口令或服务器原文）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PasswordChangeError {
    /// 已有口令账号未填写当前口令。
    CurrentPasswordRequired,
    /// 当前口令被服务端判定为不正确（或并发改密使旧摘要失效）。
    CurrentPasswordIncorrect,
    /// 未填写新口令。
    NewPasswordRequired,
    /// 两次输入的新口令不一致。
    ConfirmationMismatch,
    /// 新口令不满足本地/既有的长度与字符组成策略。
    WeakPassword(PasswordPolicyIssue),
    /// 新口令与当前口令相同。
    Unchanged,
    /// 服务端以 400 `invalid_password` 拒绝新口令。
    RejectedNewPassword,
    /// 其他错误；只保留脱敏后的类别与状态码。
    Client(ProfileError),
}

/// 口令修改动作的状态。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PasswordChangePhase {
    /// 尚无进行中的动作，也没有成功/失败反馈。
    Idle,
    /// 真实 `change_password` 正在执行；表单与相关动作禁用，重复提交被拒绝。
    Submitting,
    /// 已成功修改口令并刷新真实 `AuthUser`；其他会话令牌已由网关吊销。
    Succeeded {
        /// 本次是否为无口令账号的首设（决定成功文案）。
        first_set: bool,
    },
    /// 修改失败；当前会话与旧口令保持有效。
    Failed(PasswordChangeError),
}

/// 登出结束时本地会话的终结原因。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogoutReason {
    /// `DELETE /v1/auth/session` 成功。
    Confirmed,
    /// 登出调用返回未认证（401 / `Unauthenticated`），本地会话已不可用。
    AlreadyUnauthenticated,
    /// 登出请求失败，但重新探测确认客户端本地 token 已被清除（现有 `ChironClient` 的真实行为）。
    LocalSessionCleared,
}

impl LogoutReason {
    /// 是否获得了服务器的登出确认。
    pub fn is_server_confirmed(self) -> bool {
        matches!(self, Self::Confirmed)
    }
}

/// 登出异步流程的结果；由 [`perform_logout`] 产出并交给状态控制器。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LogoutOutcome {
    /// 服务器确认登出成功。
    Confirmed,
    /// 登出调用本身报告未认证。
    AlreadyUnauthenticated,
    /// 请求失败，但探测显示本地会话已被清除。
    LocalSessionCleared {
        /// 导致登出请求失败的错误分类。
        error: ProfileError,
    },
    /// 请求失败，且探测不到会话已结束；本地登录态应保留。
    Failed {
        /// 登出请求的错误分类。
        error: ProfileError,
        /// 失败后重新读取到的真实用户（探测成功时提供）。
        refreshed_user: Option<AuthUser>,
    },
}

/// 页面向上层发出的事件。
///
/// 只有 [`ProfileEvent::LoggedOut`] 与 [`ProfileEvent::Unauthenticated`] 表示本地会话已经结束，
/// Shell 应收起认证 UI 并展示登录页；[`ProfileEvent::LogoutFailed`] 明确表示会话仍有效；
/// [`ProfileEvent::ProfileUpdated`] 只表示显示名/口令更新成功，Shell 应同步当前用户与 Chat
/// 用户缓存，不应切换登录页。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProfileEvent {
    /// `current_session` 或偏好读取收到未认证；Shell 应展示登录页。
    Unauthenticated,
    /// 登出后本地会话已结束；Shell 应展示登录页。
    LoggedOut {
        /// 本地会话结束的原因。
        reason: LogoutReason,
    },
    /// 登出请求失败，且当前会话仍然有效；Shell 不应切换登录页。
    LogoutFailed {
        /// 登出失败分类。
        error: ProfileError,
    },
    /// 显示名或口令更新成功，携带后端返回的真实新版用户。
    ///
    /// Shell 应把 `auth_user` 与 Chat 缓存的用户更新为 `user`；该事件不改变登录态，也不
    /// 触发页面跳转。
    ProfileUpdated {
        /// 更新后的真实用户；不含口令、哈希或令牌。
        user: AuthUser,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProfileTicketKind {
    Load,
    Preferences,
    Logout,
}

/// 异步请求票据；必须由发起该请求的同一个控制器实例收回。
///
/// 票据用于丢弃过期响应（例如用户重试后旧的 `current_session` 才返回）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[must_use]
pub struct ProfileTicket {
    session: u64,
    logout: u64,
    kind: ProfileTicketKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProfileFormTicketKind {
    Name,
    Password,
}

/// 表单异步请求票据；用于丢弃过期的显示名/口令修改结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[must_use]
pub struct ProfileFormTicket {
    form: u64,
    kind: ProfileFormTicketKind,
}

// ---------------------------------------------------------------------------
// 纯状态控制器（不依赖 GPUI，可单测）
// ---------------------------------------------------------------------------

/// Profile 页面状态机。
///
/// 调用方负责把数据源的异步结果交给 [`finish_load`](Self::finish_load)、
/// [`finish_preferences_load`](Self::finish_preferences_load) 与
/// [`finish_logout`](Self::finish_logout)；本控制器不触碰网络、GPUI 或全局状态。
pub struct ProfileController {
    session_generation: u64,
    logout_generation: u64,
    form_generation: u64,
    phase: ProfilePhase,
    user: Option<AuthUser>,
    preferences: PreferencesPhase,
    logout: LogoutPhase,
    logout_reason: Option<LogoutReason>,
    name_update: NameUpdatePhase,
    password_change: PasswordChangePhase,
}

impl Default for ProfileController {
    fn default() -> Self {
        Self::new()
    }
}

impl ProfileController {
    /// 创建空闲控制器；首次 [`begin_load`](Self::begin_load) 前不会发出任何请求。
    pub fn new() -> Self {
        Self {
            session_generation: 0,
            logout_generation: 0,
            form_generation: 0,
            phase: ProfilePhase::Idle,
            user: None,
            preferences: PreferencesPhase::NotLoaded,
            logout: LogoutPhase::Idle,
            logout_reason: None,
            name_update: NameUpdatePhase::Idle,
            password_change: PasswordChangePhase::Idle,
        }
    }

    /// 当前身份阶段。
    pub fn phase(&self) -> &ProfilePhase {
        &self.phase
    }

    /// 原始真实用户（仅来自 `current_session` 或调用方传入的真实 `AuthUser`）。
    ///
    /// 页面 UI 只消费 [`identity`](Self::identity)；本 getter 供 Shell 同步自身认证状态。
    pub fn user(&self) -> Option<&AuthUser> {
        self.user.as_ref()
    }

    /// 当前用户的安全展示投影。
    pub fn identity(&self) -> Option<ProfileIdentity> {
        self.user.as_ref().map(ProfileIdentity::from_user)
    }

    /// 真实偏好的只读状态。
    pub fn preferences(&self) -> &PreferencesPhase {
        &self.preferences
    }

    /// 登出动作状态。
    pub fn logout_phase(&self) -> &LogoutPhase {
        &self.logout
    }

    /// 登出请求失败且会话仍有效时的错误分类。
    pub fn logout_error(&self) -> Option<&ProfileError> {
        match &self.logout {
            LogoutPhase::Failed(error) => Some(error),
            _ => None,
        }
    }

    /// 登出结束原因；仅在 [`ProfilePhase::LoggedOut`] 且已由 [`finish_logout`](Self::finish_logout)
    /// 记录时存在。
    pub fn logout_reason(&self) -> Option<LogoutReason> {
        self.logout_reason
    }

    /// 是否有登出请求正在进行。
    pub fn logout_pending(&self) -> bool {
        self.logout == LogoutPhase::Pending
    }

    /// 显示名更新表单的状态。
    pub fn name_update_phase(&self) -> &NameUpdatePhase {
        &self.name_update
    }

    /// 口令修改表单的状态。
    pub fn password_change_phase(&self) -> &PasswordChangePhase {
        &self.password_change
    }

    /// 是否有任何账号写操作（显示名、改密或登出）正在进行。
    ///
    /// 页面据此禁用三个动作及表单输入，避免并发改密/登出和重复提交。
    pub fn account_busy(&self) -> bool {
        self.logout_pending() || self.forms_submitting()
    }

    fn forms_submitting(&self) -> bool {
        self.name_update == NameUpdatePhase::Submitting
            || self.password_change == PasswordChangePhase::Submitting
    }

    fn invalidate_forms(&mut self) {
        self.form_generation = self.form_generation.wrapping_add(1);
        self.name_update = NameUpdatePhase::Idle;
        self.password_change = PasswordChangePhase::Idle;
    }

    /// 由调用方提供真实 `AuthUser`（例如复用 Shell 已加载的会话用户），直接进入 Ready。
    ///
    /// 这会取代任何进行中的加载/登出，并清空旧偏好与失败状态。
    pub fn set_user(&mut self, user: AuthUser) {
        self.session_generation = self.session_generation.wrapping_add(1);
        self.logout_generation = self.logout_generation.wrapping_add(1);
        self.phase = ProfilePhase::Ready;
        self.user = Some(user);
        self.preferences = PreferencesPhase::NotLoaded;
        self.logout = LogoutPhase::Idle;
        self.logout_reason = None;
        self.invalidate_forms();
    }

    /// 开始一次身份加载；上一次尚未完成的响应会被作废。
    ///
    /// 登出进行中时返回 `None`，避免把正在退出的会话重新显示出来。
    pub fn begin_load(&mut self) -> Option<ProfileTicket> {
        if self.logout_pending() || self.forms_submitting() {
            return None;
        }
        self.session_generation = self.session_generation.wrapping_add(1);
        self.phase = ProfilePhase::Loading;
        self.user = None;
        self.preferences = PreferencesPhase::NotLoaded;
        self.logout = LogoutPhase::Idle;
        self.logout_reason = None;
        self.invalidate_forms();
        Some(ProfileTicket {
            session: self.session_generation,
            logout: self.logout_generation,
            kind: ProfileTicketKind::Load,
        })
    }

    /// 应用 `current_session` 的结果。
    ///
    /// 成功进入 Ready；401 / `Unauthenticated` 进入 Unauthenticated 并发出事件；其他错误进入
    /// Failed 并允许重试。过期票据会被忽略。
    pub fn finish_load(
        &mut self,
        ticket: ProfileTicket,
        result: Result<AuthUser, ClientError>,
    ) -> Vec<ProfileEvent> {
        if ticket.kind != ProfileTicketKind::Load
            || ticket.session != self.session_generation
            || self.phase != ProfilePhase::Loading
        {
            return Vec::new();
        }
        match result {
            Ok(user) => {
                self.user = Some(user);
                self.phase = ProfilePhase::Ready;
                self.preferences = PreferencesPhase::NotLoaded;
                self.logout = LogoutPhase::Idle;
                self.logout_reason = None;
                Vec::new()
            }
            Err(error) => {
                let error = ProfileError::from_client(&error);
                self.user = None;
                self.preferences = PreferencesPhase::NotLoaded;
                self.logout = LogoutPhase::Idle;
                self.logout_reason = None;
                if error.is_unauthenticated() {
                    self.phase = ProfilePhase::Unauthenticated;
                    self.invalidate_forms();
                    vec![ProfileEvent::Unauthenticated]
                } else {
                    self.phase = ProfilePhase::Failed(error);
                    Vec::new()
                }
            }
        }
    }

    /// 开始读取真实偏好（仅 Ready 且尚未请求时）。
    ///
    /// 登出进行中、身份未就绪或偏好已加载/失败/加载中时返回 `None`；
    /// 失败后的显式重试请用 [`retry_preferences_load`](Self::retry_preferences_load)。
    pub fn begin_preferences_load(&mut self) -> Option<ProfileTicket> {
        if self.phase != ProfilePhase::Ready
            || self.preferences != PreferencesPhase::NotLoaded
            || self.logout_pending()
            || self.forms_submitting()
        {
            return None;
        }
        self.preferences = PreferencesPhase::Loading;
        Some(ProfileTicket {
            session: self.session_generation,
            logout: self.logout_generation,
            kind: ProfileTicketKind::Preferences,
        })
    }

    /// 显式重试偏好读取：失败后或已加载后都可以再次读取真实数据。
    pub fn retry_preferences_load(&mut self) -> Option<ProfileTicket> {
        if self.phase != ProfilePhase::Ready
            || self.preferences == PreferencesPhase::Loading
            || self.logout_pending()
            || self.forms_submitting()
        {
            return None;
        }
        self.preferences = PreferencesPhase::NotLoaded;
        self.begin_preferences_load()
    }

    /// 应用 `get_preferences` 的结果。
    ///
    /// 401 会把整个页面切换到 Unauthenticated；其他失败只影响偏好卡片，身份仍然可用。
    /// 登出进行中或票据已过期时不应用。
    pub fn finish_preferences_load(
        &mut self,
        ticket: ProfileTicket,
        result: Result<UserPreferences, ClientError>,
    ) -> Vec<ProfileEvent> {
        if ticket.kind != ProfileTicketKind::Preferences
            || ticket.session != self.session_generation
            || self.phase != ProfilePhase::Ready
            || self.preferences != PreferencesPhase::Loading
            || self.logout_pending()
            || self.password_change == PasswordChangePhase::Submitting
        {
            return Vec::new();
        }
        match result {
            Ok(preferences) => {
                self.preferences = PreferencesPhase::Loaded(preferences);
                Vec::new()
            }
            Err(error) => {
                let error = ProfileError::from_client(&error);
                if error.is_unauthenticated() {
                    self.phase = ProfilePhase::Unauthenticated;
                    self.user = None;
                    self.preferences = PreferencesPhase::NotLoaded;
                    self.logout = LogoutPhase::Idle;
                    self.logout_reason = None;
                    self.invalidate_forms();
                    vec![ProfileEvent::Unauthenticated]
                } else {
                    self.preferences = PreferencesPhase::Failed(error);
                    Vec::new()
                }
            }
        }
    }

    /// 开始真实登出；仅 Ready 且没有进行中的登出时允许。
    ///
    /// 重复调用（例如连续点击或网络尚未返回时再次提交）返回 `None`，不会发出第二次请求。
    pub fn begin_logout(&mut self) -> Option<ProfileTicket> {
        if self.phase != ProfilePhase::Ready || self.logout_pending() || self.forms_submitting() {
            return None;
        }
        self.logout_generation = self.logout_generation.wrapping_add(1);
        self.logout = LogoutPhase::Pending;
        self.logout_reason = None;
        Some(ProfileTicket {
            session: self.session_generation,
            logout: self.logout_generation,
            kind: ProfileTicketKind::Logout,
        })
    }

    /// 应用登出结果。
    ///
    /// [`LogoutOutcome::Failed`] 保留 Ready 会话并只发出 [`ProfileEvent::LogoutFailed`]；
    /// 其余结果都表示本地会话已结束，发出 [`ProfileEvent::LoggedOut`]。
    pub fn finish_logout(
        &mut self,
        ticket: ProfileTicket,
        outcome: LogoutOutcome,
    ) -> Vec<ProfileEvent> {
        if ticket.kind != ProfileTicketKind::Logout
            || ticket.logout != self.logout_generation
            || self.logout != LogoutPhase::Pending
        {
            return Vec::new();
        }
        match outcome {
            LogoutOutcome::Confirmed => self.complete_logout(LogoutReason::Confirmed),
            LogoutOutcome::AlreadyUnauthenticated => {
                self.complete_logout(LogoutReason::AlreadyUnauthenticated)
            }
            LogoutOutcome::LocalSessionCleared { .. } => {
                self.complete_logout(LogoutReason::LocalSessionCleared)
            }
            LogoutOutcome::Failed {
                error,
                refreshed_user,
            } => {
                if self.preferences == PreferencesPhase::Loading {
                    self.preferences = PreferencesPhase::NotLoaded;
                }
                if let Some(user) = refreshed_user {
                    self.user = Some(user);
                }
                self.logout = LogoutPhase::Failed(error.clone());
                self.logout_reason = None;
                vec![ProfileEvent::LogoutFailed { error }]
            }
        }
    }

    /// 开始显示名更新；仅 Ready 且没有其他账号写操作时允许。
    ///
    /// 本地校验失败会写入 [`NameUpdatePhase::Failed`] 并返回 `None`；忙碌时（包括重复
    /// 提交）直接返回 `None` 且不改变当前状态。
    pub fn begin_name_update(&mut self, raw_name: &str) -> Option<ProfileFormTicket> {
        if self.phase != ProfilePhase::Ready || self.logout_pending() || self.forms_submitting() {
            return None;
        }
        if let Err(error) = validate_profile_name_input(raw_name) {
            self.name_update = NameUpdatePhase::Failed(error);
            return None;
        }
        self.form_generation = self.form_generation.wrapping_add(1);
        self.name_update = NameUpdatePhase::Submitting;
        Some(ProfileFormTicket {
            form: self.form_generation,
            kind: ProfileFormTicketKind::Name,
        })
    }

    /// 应用 `update_profile` 的结果。
    ///
    /// 成功时更新页面持有的真实 [`AuthUser`]、进入 [`NameUpdatePhase::Succeeded`]，并发出
    /// [`ProfileEvent::ProfileUpdated`] 供 Shell 同步其当前用户与 Chat 用户缓存；401 会切换
    /// 到未认证并发出 [`ProfileEvent::Unauthenticated`]；其他失败只标记表单。
    pub fn finish_name_update(
        &mut self,
        ticket: ProfileFormTicket,
        result: Result<AuthUser, ClientError>,
    ) -> Vec<ProfileEvent> {
        if ticket.kind != ProfileFormTicketKind::Name
            || ticket.form != self.form_generation
            || self.name_update != NameUpdatePhase::Submitting
        {
            return Vec::new();
        }
        match result {
            Ok(user) => {
                let event_user = user.clone();
                self.user = Some(user);
                self.name_update = NameUpdatePhase::Succeeded;
                vec![ProfileEvent::ProfileUpdated { user: event_user }]
            }
            Err(error) => {
                if ProfileError::from_client(&error).is_unauthenticated() {
                    self.phase = ProfilePhase::Unauthenticated;
                    self.user = None;
                    self.preferences = PreferencesPhase::NotLoaded;
                    self.logout = LogoutPhase::Idle;
                    self.logout_reason = None;
                    self.invalidate_forms();
                    vec![ProfileEvent::Unauthenticated]
                } else {
                    self.name_update = NameUpdatePhase::Failed(name_error_from_client(&error));
                    Vec::new()
                }
            }
        }
    }

    /// 开始口令修改；仅 Ready 且没有其他账号写操作时允许。
    ///
    /// 已有口令的账号（`password_set` 缺失按契约视为 true）必须填写当前口令；新口令会按
    /// 既有 8–128 字节与字符组成策略在本地先校验。失败/忙碌返回 `None`，不发送请求。
    pub fn begin_password_change(
        &mut self,
        current_password: &str,
        new_password: &str,
        confirm_password: &str,
    ) -> Option<ProfileFormTicket> {
        if self.phase != ProfilePhase::Ready || self.logout_pending() || self.forms_submitting() {
            return None;
        }
        let requires_current = self
            .user
            .as_ref()
            .and_then(|user| user.password_set)
            .unwrap_or(true);
        if requires_current && current_password.is_empty() {
            self.password_change =
                PasswordChangePhase::Failed(PasswordChangeError::CurrentPasswordRequired);
            return None;
        }
        if new_password.is_empty() {
            self.password_change =
                PasswordChangePhase::Failed(PasswordChangeError::NewPasswordRequired);
            return None;
        }
        if new_password != confirm_password {
            self.password_change =
                PasswordChangePhase::Failed(PasswordChangeError::ConfirmationMismatch);
            return None;
        }
        if let Err(issue) = validate_new_password_policy(new_password) {
            self.password_change =
                PasswordChangePhase::Failed(PasswordChangeError::WeakPassword(issue));
            return None;
        }
        if requires_current && current_password == new_password {
            self.password_change = PasswordChangePhase::Failed(PasswordChangeError::Unchanged);
            return None;
        }
        self.form_generation = self.form_generation.wrapping_add(1);
        self.password_change = PasswordChangePhase::Submitting;
        Some(ProfileFormTicket {
            form: self.form_generation,
            kind: ProfileFormTicketKind::Password,
        })
    }

    /// 应用 `change_password` 的结果。
    ///
    /// 成功时更新页面持有的真实 [`AuthUser`]、进入 [`PasswordChangePhase::Succeeded`] 并
    /// 发出 [`ProfileEvent::ProfileUpdated`]（Shell 据此同步用户缓存）；同时使之前用旧令牌
    /// 发出的偏好读取响应过期（当前令牌仍由客户端/gateway 保留）。401 会切换到未认证并
    /// 发出事件；其他失败保留当前会话并写入脱敏后的表单失败分类。
    pub fn finish_password_change(
        &mut self,
        ticket: ProfileFormTicket,
        result: Result<AuthUser, ClientError>,
    ) -> Vec<ProfileEvent> {
        if ticket.kind != ProfileFormTicketKind::Password
            || ticket.form != self.form_generation
            || self.password_change != PasswordChangePhase::Submitting
        {
            return Vec::new();
        }
        match result {
            Ok(user) => {
                let event_user = user.clone();
                let first_set =
                    self.user.as_ref().and_then(|user| user.password_set) == Some(false);
                self.user = Some(user);
                self.password_change = PasswordChangePhase::Succeeded { first_set };
                // 旧令牌下的偏好响应不再可信；重新读取会使用当前（保留下来的）令牌。
                self.session_generation = self.session_generation.wrapping_add(1);
                if self.preferences == PreferencesPhase::Loading {
                    self.preferences = PreferencesPhase::NotLoaded;
                }
                vec![ProfileEvent::ProfileUpdated { user: event_user }]
            }
            Err(error) => {
                if ProfileError::from_client(&error).is_unauthenticated() {
                    self.phase = ProfilePhase::Unauthenticated;
                    self.user = None;
                    self.preferences = PreferencesPhase::NotLoaded;
                    self.logout = LogoutPhase::Idle;
                    self.logout_reason = None;
                    self.invalidate_forms();
                    vec![ProfileEvent::Unauthenticated]
                } else {
                    self.password_change =
                        PasswordChangePhase::Failed(password_error_from_client(&error));
                    Vec::new()
                }
            }
        }
    }

    /// 输入变化时清除上一次显示名更新的失败反馈；返回是否发生变化。
    pub fn clear_name_error(&mut self) -> bool {
        if matches!(self.name_update, NameUpdatePhase::Failed(_)) {
            self.name_update = NameUpdatePhase::Idle;
            true
        } else {
            false
        }
    }

    /// 输入变化时清除上一次口令修改的失败反馈；返回是否发生变化。
    pub fn clear_password_error(&mut self) -> bool {
        if matches!(self.password_change, PasswordChangePhase::Failed(_)) {
            self.password_change = PasswordChangePhase::Idle;
            true
        } else {
            false
        }
    }

    fn complete_logout(&mut self, reason: LogoutReason) -> Vec<ProfileEvent> {
        self.phase = ProfilePhase::LoggedOut;
        self.user = None;
        self.preferences = PreferencesPhase::NotLoaded;
        self.logout = LogoutPhase::Idle;
        self.logout_reason = Some(reason);
        self.invalidate_forms();
        vec![ProfileEvent::LoggedOut { reason }]
    }
}

/// 执行一次真实登出，并在失败时探测客户端本地会话是否仍然存在。
///
/// 关键语义：
/// - `Ok(())` → [`LogoutOutcome::Confirmed`]；
/// - `Unauthenticated`（或 401）→ [`LogoutOutcome::AlreadyUnauthenticated`]；
/// - 其他错误 → 调用 `current_session` 探测：仍能读到用户则 [`LogoutOutcome::Failed`]（保留会话）；
///   读到未认证则 [`LogoutOutcome::LocalSessionCleared`]（现有客户端在请求前先丢弃 token 的真实行为）；
///   探测本身失败（非 401）时保守地按 [`LogoutOutcome::Failed`] 处理，不假装退出。
pub async fn perform_logout(source: &dyn ProfileSource) -> LogoutOutcome {
    match source.logout().await {
        Ok(()) => LogoutOutcome::Confirmed,
        Err(error) => {
            let error = ProfileError::from_client(&error);
            if error.is_unauthenticated() {
                return LogoutOutcome::AlreadyUnauthenticated;
            }
            match source.current_session().await {
                Ok(user) => LogoutOutcome::Failed {
                    error,
                    refreshed_user: Some(user),
                },
                Err(probe) if ProfileError::from_client(&probe).is_unauthenticated() => {
                    LogoutOutcome::LocalSessionCleared { error }
                }
                Err(_) => LogoutOutcome::Failed {
                    error,
                    refreshed_user: None,
                },
            }
        }
    }
}

// ---------------------------------------------------------------------------
// 页面内三语表（不修改共享 i18n.rs）
// ---------------------------------------------------------------------------

macro_rules! profile_text {
    ($( $name:ident => ($zh:literal, $en:literal, $ar:literal) ),* $(,)?) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        enum ProfileText {
            $($name,)*
        }

        impl ProfileText {
            #[cfg(test)]
            const ALL: &'static [Self] = &[$(Self::$name),*];

            fn tr(self, lang: Lang) -> &'static str {
                let (zh, en, ar) = match self {
                    $(Self::$name => ($zh, $en, $ar),)*
                };
                match lang {
                    Lang::ZhCn => zh,
                    Lang::EnUs => en,
                    Lang::Ar => ar,
                }
            }
        }
    };
}

profile_text! {
    Subtitle => (
        "查看你的 Chiron 身份、会话和偏好。",
        "Review your Chiron identity, session, and preferences.",
        "راجع هويتك وجلستك وتفضيلاتك في Chiron."
    ),
    AccountTitle => ("账户", "Account", "الحساب"),
    DisplayNameLabel => ("显示名", "Display name", "اسم العرض"),
    EmailLabel => ("邮箱", "Email", "البريد الإلكتروني"),
    UsernameLabel => ("用户名", "Username", "اسم المستخدم"),
    RoleLabel => ("角色", "Role", "الدور"),
    AccountIdLabel => ("账号 ID", "Account ID", "معرّف الحساب"),
    TenantIdLabel => ("租户 ID", "Tenant ID", "معرّف المستأجر"),
    NotProvided => ("未提供", "Not provided", "غير متوفر"),
    UnnamedUser => ("未命名用户", "Unnamed user", "مستخدم بلا اسم"),
    SignedIn => ("已登录", "Signed in", "تم تسجيل الدخول"),
    Logout => ("退出登录", "Log out", "تسجيل الخروج"),
    LoggingOut => ("正在退出…", "Signing out…", "جارٍ تسجيل الخروج…"),
    LogoutFailedTitle => (
        "退出登录失败，你仍处于登录状态。",
        "Sign-out failed. You are still signed in.",
        "فشل تسجيل الخروج. ما زلت مسجّل الدخول."
    ),
    LoadingIdentity => (
        "正在加载你的账户…",
        "Loading your account…",
        "جارٍ تحميل حسابك…"
    ),
    ErrorTitle => ("无法加载你的账户", "Could not load your account", "تعذّر تحميل حسابك"),
    UnauthenticatedTitle => ("你尚未登录", "You are not signed in", "أنت غير مسجّل الدخول"),
    UnauthenticatedBody => (
        "请重新登录以查看个人资料。",
        "Sign in again to view your profile.",
        "سجّل الدخول مرة أخرى لعرض ملفك الشخصي."
    ),
    LoggedOutTitle => ("你已退出登录", "You have signed out", "لقد سجّلت الخروج"),
    LoggedOutBody => (
        "重新登录后即可继续使用 Chiron。",
        "Sign in again to continue using Chiron.",
        "سجّل الدخول مرة أخرى لمتابعة استخدام Chiron."
    ),
    LoggedOutLocallyBody => (
        "退出请求未成功，但此客户端的本地会话已清除。请重新登录。",
        "The sign-out request failed, but this client's local session was cleared. Sign in again.",
        "فشل طلب تسجيل الخروج، لكن جلسة هذا العميل المحلية مُسحت. سجّل الدخول مرة أخرى."
    ),
    PreferencesTitle => ("偏好", "Preferences", "التفضيلات"),
    PreferencesReadonly => (
        "只读。此页面不会修改偏好。",
        "Read-only. Preferences are not changed from this page.",
        "للقراءة فقط. لا تغيّر هذه الصفحة التفضيلات."
    ),
    PreferencesUnavailable => (
        "无法读取偏好。",
        "Could not load preferences.",
        "تعذّر تحميل التفضيلات."
    ),
    ThemeLight => ("浅色", "Light", "فاتح"),
    ThemeDark => ("深色", "Dark", "داكن"),
    ThemeUnknown => ("未知值", "Unknown value", "قيمة غير معروفة"),
    LanguageUnknown => ("未知语言", "Unknown language", "لغة غير معروفة"),
    SecurityTitle => ("账户与安全", "Account and security", "الحساب والأمان"),
    SecurityNote => (
        "以下能力尚未提供后端接口，因此此处只做说明，不提供按钮或保存。",
        "These capabilities have no backend yet; this page only documents them and offers no controls.",
        "هذه الإمكانات لا تملك واجهة خلفية بعد؛ تعرض هذه الصفحة شرحًا فقط دون أزرار."
    ),
    EditProfile => ("编辑资料", "Edit profile", "تعديل الملف الشخصي"),
    EditDescription => (
        "这个名称会显示在 Chiron 中。",
        "This name is shown in Chiron.",
        "يظهر هذا الاسم في Chiron."
    ),
    NamePlaceholder => ("输入显示名", "Enter display name", "أدخل اسم العرض"),
    SaveName => ("保存显示名", "Save display name", "حفظ اسم العرض"),
    SavingName => ("正在保存…", "Saving…", "جارٍ الحفظ…"),
    NameEmpty => (
        "显示名不能为空。",
        "Display name cannot be empty.",
        "لا يمكن أن يكون اسم العرض فارغًا."
    ),
    NameTooLong => (
        "显示名不能超过 128 个字符。",
        "Display name must be at most 128 characters.",
        "يجب ألا يتجاوز اسم العرض 128 حرفًا."
    ),
    NameRejected => (
        "服务器拒绝了该显示名。",
        "The server rejected this display name.",
        "رفض الخادم اسم العرض هذا."
    ),
    NameConflict => (
        "该显示名与其他账号冲突。",
        "This display name conflicts with another account.",
        "يتعارض اسم العرض هذا مع حساب آخر."
    ),
    NameUpdated => ("显示名已更新。", "Display name updated.", "تم تحديث اسم العرض."),
    ChangePassword => ("修改密码", "Change password", "تغيير كلمة المرور"),
    PasswordDescription => (
        "修改后，其他已登录会话将退出，当前会话会保留。",
        "After a change, other signed-in sessions are signed out; this session stays signed in.",
        "بعد التغيير، تُسجَّل جلسات أخرى الخروج وتبقى هذه الجلسة مسجّلة الدخول."
    ),
    PasswordPolicyHint => (
        "至少 8 个字符，并包含大写字母、小写字母、数字和特殊字符。",
        "Use at least 8 characters with uppercase and lowercase letters, a digit, and a symbol.",
        "استخدم 8 أحرف على الأقل تتضمن أحرفًا كبيرة وصغيرة ورقمًا ورمزًا."
    ),
    CurrentPasswordLabel => ("当前密码", "Current password", "كلمة المرور الحالية"),
    NewPasswordLabel => ("新密码", "New password", "كلمة المرور الجديدة"),
    ConfirmPasswordLabel => ("确认新密码", "Confirm new password", "تأكيد كلمة المرور الجديدة"),
    CurrentPasswordPlaceholder => (
        "输入当前密码",
        "Enter your current password",
        "أدخل كلمة المرور الحالية"
    ),
    NewPasswordPlaceholder => ("输入新密码", "Enter a new password", "أدخل كلمة مرور جديدة"),
    ConfirmPasswordPlaceholder => (
        "再次输入新密码",
        "Repeat the new password",
        "أعد إدخال كلمة المرور الجديدة"
    ),
    SetPassword => ("设置密码", "Set password", "تعيين كلمة المرور"),
    ChangePasswordBusy => ("正在修改…", "Updating…", "جارٍ التعديل…"),
    PasswordFirstSetHint => (
        "此账号尚未设置密码。设置后即可使用密码登录。",
        "This account has no password yet. Set one to enable password sign-in.",
        "لا توجد كلمة مرور لهذا الحساب بعد. عيّن واحدة لتمكين تسجيل الدخول بكلمة المرور."
    ),
    PasswordSet => (
        "密码已设置，其他会话已退出。",
        "Password set. Other sessions have been signed out.",
        "تم تعيين كلمة المرور. تم تسجيل خروج الجلسات الأخرى."
    ),
    PasswordChanged => (
        "密码已修改，其他会话已退出。",
        "Password changed. Other sessions have been signed out.",
        "تم تغيير كلمة المرور. تم تسجيل خروج الجلسات الأخرى."
    ),
    CurrentPasswordRequired => (
        "请输入当前密码。",
        "Enter your current password.",
        "أدخل كلمة المرور الحالية."
    ),
    CurrentPasswordIncorrect => (
        "当前密码不正确。",
        "Current password is incorrect.",
        "كلمة المرور الحالية غير صحيحة."
    ),
    NewPasswordRequired => ("请输入新密码。", "Enter a new password.", "أدخل كلمة مرور جديدة."),
    PasswordConfirmMismatch => (
        "两次输入的新密码不一致。",
        "The new passwords do not match.",
        "كلمتا المرور الجديدتان غير متطابقتين."
    ),
    PasswordTooShort => (
        "新密码长度不能少于 8 个字符。",
        "The new password must be at least 8 characters.",
        "يجب أن تتكون كلمة المرور الجديدة من 8 أحرف على الأقل."
    ),
    PasswordTooLong => (
        "新密码长度不能超过 128 个字符。",
        "The new password must be at most 128 characters.",
        "يجب ألا تتجاوز كلمة المرور الجديدة 128 حرفًا."
    ),
    PasswordMissingUppercase => (
        "新密码必须包含大写字母。",
        "The new password must contain an uppercase letter.",
        "يجب أن تحتوي كلمة المرور الجديدة على حرف كبير."
    ),
    PasswordMissingLowercase => (
        "新密码必须包含小写字母。",
        "The new password must contain a lowercase letter.",
        "يجب أن تحتوي كلمة المرور الجديدة على حرف صغير."
    ),
    PasswordMissingDigit => (
        "新密码必须包含数字。",
        "The new password must contain a digit.",
        "يجب أن تحتوي كلمة المرور الجديدة على رقم."
    ),
    PasswordMissingSpecial => (
        "新密码必须包含特殊字符。",
        "The new password must contain a special character.",
        "يجب أن تحتوي كلمة المرور الجديدة على رمز خاص."
    ),
    PasswordUnchanged => (
        "新密码不能与当前密码相同。",
        "The new password must differ from the current password.",
        "يجب أن تختلف كلمة المرور الجديدة عن كلمة المرور الحالية."
    ),
    PasswordRejected => (
        "服务器拒绝了该新密码。",
        "The server rejected the new password.",
        "رفض الخادم كلمة المرور الجديدة."
    ),
    TwoFactor => ("双重验证（2FA）", "Two-factor authentication (2FA)", "المصادقة الثنائية (2FA)"),
    WindowsHello => ("Windows Hello", "Windows Hello", "Windows Hello"),
    ApiKeys => ("API 密钥", "API keys", "مفاتيح API"),
    NotSupported => ("尚未支持", "Not supported yet", "غير مدعوم بعد"),
    RoleOwner => ("所有者", "Owner", "المالك"),
    RoleAdmin => ("管理员", "Admin", "مسؤول"),
    RoleMember => ("成员", "Member", "عضو"),
    RoleGuest => ("访客", "Guest", "ضيف"),
    ErrorUnauthenticated => (
        "登录已失效，请重新登录。",
        "Your session has expired. Sign in again.",
        "انتهت صلاحية جلستك. سجّل الدخول مرة أخرى."
    ),
    ErrorForbidden => (
        "你没有访问此账户的权限。",
        "You do not have permission to access this account.",
        "ليست لديك صلاحية للوصول إلى هذا الحساب."
    ),
    ErrorNotFound => ("找不到该账户。", "The account could not be found.", "تعذّر العثور على الحساب."),
    ErrorRateLimited => (
        "请求过于频繁，请稍后再试。",
        "Too many requests. Try again shortly.",
        "طلبات كثيرة جدًا. حاول مرة أخرى بعد قليل."
    ),
    ErrorServer => (
        "服务器无法处理该请求。",
        "The server could not handle the request.",
        "تعذّر على الخادم معالجة الطلب."
    ),
    ErrorNetwork => (
        "无法连接服务器，请检查网络后重试。",
        "Could not reach the server. Check your connection and try again.",
        "تعذّر الوصول إلى الخادم. تحقّق من اتصالك وحاول مرة أخرى."
    ),
    ErrorTimeout => ("请求超时，请重试。", "The request timed out. Try again.", "انتهت مهلة الطلب. حاول مرة أخرى."),
    ErrorConfiguration => (
        "Chiron 客户端配置有误。",
        "The Chiron client is not configured correctly.",
        "إعداد عميل Chiron غير صحيح."
    ),
    ErrorHttp => ("服务器拒绝了该请求。", "The server rejected the request.", "رفض الخادم الطلب."),
    ErrorResponseTooLarge => (
        "服务器响应过大，无法显示。",
        "The server response was too large to display.",
        "استجابة الخادم أكبر من أن تُعرض."
    ),
    ErrorInvalidResponse => (
        "服务器返回了无法识别的响应。",
        "The server returned an unexpected response.",
        "أعاد الخادم استجابة غير متوقعة."
    ),
    ErrorUnsupported => (
        "当前客户端不支持此操作。",
        "This action is not supported by this client.",
        "هذا الإجراء غير مدعوم في هذا العميل."
    ),
}

fn text(lang: Lang, key: ProfileText) -> &'static str {
    key.tr(lang)
}

fn value_or_placeholder(lang: Lang, value: Option<&str>) -> String {
    value
        .and_then(non_empty)
        .unwrap_or_else(|| text(lang, ProfileText::NotProvided).to_owned())
}

fn display_name_text(identity: &ProfileIdentity, lang: Lang) -> String {
    identity
        .display_name
        .clone()
        .unwrap_or_else(|| text(lang, ProfileText::UnnamedUser).to_owned())
}

fn contact_text(identity: &ProfileIdentity, lang: Lang) -> String {
    if let Some(email) = identity.email.as_deref() {
        return email.to_owned();
    }
    if let Some(username) = identity.username.as_deref() {
        return format!("@{username}");
    }
    text(lang, ProfileText::NotProvided).to_owned()
}

fn role_text(lang: Lang, role: &str) -> String {
    let trimmed = role.trim();
    match trimmed.to_ascii_lowercase().as_str() {
        "owner" => text(lang, ProfileText::RoleOwner).to_owned(),
        "admin" => text(lang, ProfileText::RoleAdmin).to_owned(),
        "member" => text(lang, ProfileText::RoleMember).to_owned(),
        "guest" => text(lang, ProfileText::RoleGuest).to_owned(),
        _ if trimmed.is_empty() => text(lang, ProfileText::NotProvided).to_owned(),
        _ => trimmed.to_owned(),
    }
}

fn theme_text(lang: Lang, wire: &str) -> &'static str {
    if wire == chiron_client::THEME_LIGHT {
        text(lang, ProfileText::ThemeLight)
    } else if wire == chiron_client::THEME_DARK {
        text(lang, ProfileText::ThemeDark)
    } else {
        text(lang, ProfileText::ThemeUnknown)
    }
}

fn language_text(lang: Lang, wire: &str) -> String {
    if wire == chiron_client::LANGUAGE_ZH_CN {
        Lang::ZhCn.display_name().to_owned()
    } else if wire == chiron_client::LANGUAGE_EN_US {
        Lang::EnUs.display_name().to_owned()
    } else if wire == chiron_client::LANGUAGE_AR {
        Lang::Ar.display_name().to_owned()
    } else {
        text(lang, ProfileText::LanguageUnknown).to_owned()
    }
}

fn error_text(lang: Lang, error: &ProfileError) -> String {
    let key = match error.kind {
        ProfileErrorKind::Configuration => ProfileText::ErrorConfiguration,
        ProfileErrorKind::Network => ProfileText::ErrorNetwork,
        ProfileErrorKind::Timeout => ProfileText::ErrorTimeout,
        ProfileErrorKind::Unauthenticated => ProfileText::ErrorUnauthenticated,
        ProfileErrorKind::Forbidden => ProfileText::ErrorForbidden,
        ProfileErrorKind::NotFound => ProfileText::ErrorNotFound,
        ProfileErrorKind::RateLimited => ProfileText::ErrorRateLimited,
        ProfileErrorKind::Server => ProfileText::ErrorServer,
        ProfileErrorKind::Http => ProfileText::ErrorHttp,
        ProfileErrorKind::ResponseTooLarge => ProfileText::ErrorResponseTooLarge,
        ProfileErrorKind::InvalidResponse => ProfileText::ErrorInvalidResponse,
        ProfileErrorKind::Unsupported => ProfileText::ErrorUnsupported,
    };
    text(lang, key).to_owned()
}

/// 将显示名输入归一化并校验；规则与网关一致（trim、非空、最多 128 字符）。
fn validate_profile_name_input(raw: &str) -> Result<String, NameUpdateError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(NameUpdateError::Empty);
    }
    if trimmed.chars().count() > PROFILE_NAME_MAX_CHARS {
        return Err(NameUpdateError::TooLong);
    }
    Ok(trimmed.to_owned())
}

/// 本地即时校验新口令；规则镜像网关既有策略（8–128 UTF-8 字节，大小写/数字/特殊字符）。
fn validate_new_password_policy(password: &str) -> Result<(), PasswordPolicyIssue> {
    if password.len() < PROFILE_PASSWORD_MIN_BYTES {
        return Err(PasswordPolicyIssue::TooShort);
    }
    if password.len() > PROFILE_PASSWORD_MAX_BYTES {
        return Err(PasswordPolicyIssue::TooLong);
    }
    let mut has_upper = false;
    let mut has_lower = false;
    let mut has_digit = false;
    let mut has_special = false;
    for ch in password.chars() {
        if ch.is_uppercase() {
            has_upper = true;
        } else if ch.is_lowercase() {
            has_lower = true;
        } else if ch.is_numeric() {
            has_digit = true;
        } else if ch.is_ascii_punctuation()
            || ch == ' '
            || (!ch.is_alphanumeric() && !ch.is_whitespace() && !ch.is_control())
        {
            has_special = true;
        }
    }
    if !has_upper {
        return Err(PasswordPolicyIssue::MissingUppercase);
    }
    if !has_lower {
        return Err(PasswordPolicyIssue::MissingLowercase);
    }
    if !has_digit {
        return Err(PasswordPolicyIssue::MissingDigit);
    }
    if !has_special {
        return Err(PasswordPolicyIssue::MissingSpecial);
    }
    Ok(())
}

fn name_error_from_client(error: &ClientError) -> NameUpdateError {
    if let ClientError::HttpStatus { status, code, .. } = error {
        if *status == 400 && code.as_deref() == Some("invalid_profile") {
            return NameUpdateError::Rejected;
        }
        if *status == 409 {
            return NameUpdateError::Conflict;
        }
    }
    NameUpdateError::Client(ProfileError::from_client(error))
}

fn password_error_from_client(error: &ClientError) -> PasswordChangeError {
    if let ClientError::HttpStatus {
        status: 400, code, ..
    } = error
    {
        match code.as_deref() {
            Some("invalid_current_password") => {
                return PasswordChangeError::CurrentPasswordIncorrect;
            }
            Some("invalid_password") => return PasswordChangeError::RejectedNewPassword,
            Some("password_unchanged") => return PasswordChangeError::Unchanged,
            _ => {}
        }
    }
    PasswordChangeError::Client(ProfileError::from_client(error))
}

/// 把显示名更新状态映射为 (是否成功, 本地化消息)；Idle/Submitting 不显示反馈。
fn name_update_message(lang: Lang, phase: &NameUpdatePhase) -> Option<(bool, String)> {
    match phase {
        NameUpdatePhase::Idle | NameUpdatePhase::Submitting => None,
        NameUpdatePhase::Succeeded => Some((true, text(lang, ProfileText::NameUpdated).to_owned())),
        NameUpdatePhase::Failed(error) => {
            let message = match error {
                NameUpdateError::Empty => text(lang, ProfileText::NameEmpty).to_owned(),
                NameUpdateError::TooLong => text(lang, ProfileText::NameTooLong).to_owned(),
                NameUpdateError::Rejected => text(lang, ProfileText::NameRejected).to_owned(),
                NameUpdateError::Conflict => text(lang, ProfileText::NameConflict).to_owned(),
                NameUpdateError::Client(error) => error_text(lang, error),
            };
            Some((false, message))
        }
    }
}

fn password_policy_message(lang: Lang, issue: PasswordPolicyIssue) -> &'static str {
    let key = match issue {
        PasswordPolicyIssue::TooShort => ProfileText::PasswordTooShort,
        PasswordPolicyIssue::TooLong => ProfileText::PasswordTooLong,
        PasswordPolicyIssue::MissingUppercase => ProfileText::PasswordMissingUppercase,
        PasswordPolicyIssue::MissingLowercase => ProfileText::PasswordMissingLowercase,
        PasswordPolicyIssue::MissingDigit => ProfileText::PasswordMissingDigit,
        PasswordPolicyIssue::MissingSpecial => ProfileText::PasswordMissingSpecial,
    };
    text(lang, key)
}

/// 把口令修改状态映射为 (是否成功, 本地化消息)；Idle/Submitting 不显示反馈。
fn password_change_message(lang: Lang, phase: &PasswordChangePhase) -> Option<(bool, String)> {
    match phase {
        PasswordChangePhase::Idle | PasswordChangePhase::Submitting => None,
        PasswordChangePhase::Succeeded { first_set } => {
            let key = if *first_set {
                ProfileText::PasswordSet
            } else {
                ProfileText::PasswordChanged
            };
            Some((true, text(lang, key).to_owned()))
        }
        PasswordChangePhase::Failed(error) => {
            let message = match error {
                PasswordChangeError::CurrentPasswordRequired => {
                    text(lang, ProfileText::CurrentPasswordRequired)
                }
                PasswordChangeError::CurrentPasswordIncorrect => {
                    text(lang, ProfileText::CurrentPasswordIncorrect)
                }
                PasswordChangeError::NewPasswordRequired => {
                    text(lang, ProfileText::NewPasswordRequired)
                }
                PasswordChangeError::ConfirmationMismatch => {
                    text(lang, ProfileText::PasswordConfirmMismatch)
                }
                PasswordChangeError::WeakPassword(issue) => password_policy_message(lang, *issue),
                PasswordChangeError::Unchanged => text(lang, ProfileText::PasswordUnchanged),
                PasswordChangeError::RejectedNewPassword => {
                    text(lang, ProfileText::PasswordRejected)
                }
                PasswordChangeError::Client(error) => {
                    return Some((false, error_text(lang, error)));
                }
            };
            Some((false, message.to_owned()))
        }
    }
}

// ---------------------------------------------------------------------------
// GPUI 页面实体
// ---------------------------------------------------------------------------

/// 表单的真实输入实体及其订阅；保持与页面生命周期一致，密码仅存在于输入/请求内。
struct ProfileInputs {
    name: Entity<InputState>,
    current_password: Entity<InputState>,
    new_password: Entity<InputState>,
    confirm_password: Entity<InputState>,
    placeholder_lang: Lang,
    _subscriptions: [Subscription; 4],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProfileInputKind {
    Name,
    CurrentPassword,
    NewPassword,
    ConfirmPassword,
}

/// 可独立挂载的 Profile 页面实体。
///
/// 通过 `cx.new(|cx| ProfilePage::new(client, theme, lang))` 创建，再以 `.child(profile)` 渲染；
/// 首次渲染自动调用一次真实 `current_session`。Shell 也可用
/// [`with_user`](Self::with_user) 传入已经由真实会话加载的用户，避免重复请求。
pub struct ProfilePage {
    source: Arc<dyn ProfileSource>,
    controller: ProfileController,
    theme: DshTheme,
    lang: Lang,
    auto_load_identity: bool,
    inputs: Option<ProfileInputs>,
    pending_password_clear: bool,
    pending_name_sync: Option<String>,
}

impl ProfilePage {
    /// 使用真实 `ChironClient` 创建页面；首次渲染加载 `current_session`，随后只读加载偏好。
    pub fn new(client: Arc<dyn ChironClient>, theme: ThemeName, lang: Lang) -> Self {
        Self::with_source(Arc::new(ClientProfileSource::new(client)), theme, lang)
    }

    /// 使用真实 client 并复用调用方已经加载的真实 `AuthUser`。
    ///
    /// 页面不会自动调用 `current_session`（偏好仍会在首次渲染时读取）；
    /// 需要重新核对会话时可显式调用 [`reload`](Self::reload)。
    pub fn with_user(
        client: Arc<dyn ChironClient>,
        theme: ThemeName,
        lang: Lang,
        user: AuthUser,
    ) -> Self {
        Self::with_source_and_user(
            Arc::new(ClientProfileSource::new(client)),
            theme,
            lang,
            user,
        )
    }

    /// 使用任意 [`ProfileSource`] 创建页面（测试、宿主自定义 transport）。
    pub fn with_source(source: Arc<dyn ProfileSource>, theme: ThemeName, lang: Lang) -> Self {
        Self {
            source,
            controller: ProfileController::new(),
            theme: dsh_theme_for(theme),
            lang,
            auto_load_identity: true,
            inputs: None,
            pending_password_clear: false,
            pending_name_sync: None,
        }
    }

    /// 使用任意 [`ProfileSource`] 并传入真实用户创建页面。
    pub fn with_source_and_user(
        source: Arc<dyn ProfileSource>,
        theme: ThemeName,
        lang: Lang,
        user: AuthUser,
    ) -> Self {
        let mut controller = ProfileController::new();
        controller.set_user(user);
        Self {
            source,
            controller,
            theme: dsh_theme_for(theme),
            lang,
            auto_load_identity: false,
            inputs: None,
            pending_password_clear: false,
            pending_name_sync: None,
        }
    }

    /// 只读访问内部状态控制器（用于集成测试或诊断，不提供绕过状态机的可变入口）。
    pub fn controller(&self) -> &ProfileController {
        &self.controller
    }

    /// 当前身份阶段。
    pub fn phase(&self) -> &ProfilePhase {
        self.controller.phase()
    }

    /// 原始真实用户（如果已加载）。
    pub fn user(&self) -> Option<&AuthUser> {
        self.controller.user()
    }

    /// 安全展示投影。
    pub fn identity(&self) -> Option<ProfileIdentity> {
        self.controller.identity()
    }

    /// 真实偏好状态。
    pub fn preferences(&self) -> &PreferencesPhase {
        self.controller.preferences()
    }

    /// 登出动作状态。
    pub fn logout_phase(&self) -> &LogoutPhase {
        self.controller.logout_phase()
    }

    /// 登出失败且会话仍有效时的错误分类。
    pub fn logout_error(&self) -> Option<&ProfileError> {
        self.controller.logout_error()
    }

    /// 登出结束原因。
    pub fn logout_reason(&self) -> Option<LogoutReason> {
        self.controller.logout_reason()
    }

    /// 显示名更新表单状态。
    pub fn name_update_phase(&self) -> &NameUpdatePhase {
        self.controller.name_update_phase()
    }

    /// 口令修改表单状态。
    pub fn password_change_phase(&self) -> &PasswordChangePhase {
        self.controller.password_change_phase()
    }

    /// 是否有账号写操作（显示名、改密或登出）正在进行。
    pub fn account_busy(&self) -> bool {
        self.controller.account_busy()
    }

    /// 当前 DSH 语义主题。
    pub fn dsh_theme(&self) -> DshTheme {
        self.theme
    }

    /// 当前主题名。
    pub fn theme_name(&self) -> ThemeName {
        self.theme.name
    }

    /// 当前界面语言。
    pub fn lang(&self) -> Lang {
        self.lang
    }

    /// 切换主题；返回是否有变化，便于 Shell 决定是否重绘。
    pub fn set_theme(&mut self, theme: ThemeName) -> bool {
        if self.theme.name == theme {
            return false;
        }
        self.theme = dsh_theme_for(theme);
        true
    }

    /// 切换语言（含 RTL 的阿拉伯语）；返回是否有变化。
    pub fn set_lang(&mut self, lang: Lang) -> bool {
        if self.lang == lang {
            return false;
        }
        self.lang = lang;
        true
    }

    /// 由 Shell 写入真实 `AuthUser`（例如登录或重新 hydration 后）；同时清空旧偏好与错误。
    pub fn set_user(&mut self, user: AuthUser) {
        self.pending_name_sync = Some(user.name.clone());
        self.pending_password_clear = true;
        self.controller.set_user(user);
    }

    /// 重新调用真实 `current_session`；登出进行中时拒绝并返回 `false`。
    pub fn reload(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(ticket) = self.controller.begin_load() else {
            return false;
        };
        let source = self.source.clone();
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = source.current_session().await;
            let _ = this.update(cx, |page, cx| {
                let events = page.controller.finish_load(ticket, result);
                if page.controller.phase() == &ProfilePhase::Ready {
                    page.pending_name_sync = page.controller.user().map(|user| user.name.clone());
                } else {
                    page.pending_password_clear = true;
                    page.pending_name_sync = None;
                }
                for event in events {
                    cx.emit(event);
                }
                cx.notify();
            });
        })
        .detach();
        true
    }

    /// 请求真实登出；进行中或未就绪时拒绝并返回 `false`，重复点击不会发出第二次请求。
    pub fn logout(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(ticket) = self.controller.begin_logout() else {
            return false;
        };
        let source = self.source.clone();
        cx.notify();
        cx.spawn(async move |this, cx| {
            let outcome = perform_logout(source.as_ref()).await;
            let _ = this.update(cx, |page, cx| {
                let events = page.controller.finish_logout(ticket, outcome);
                if events
                    .iter()
                    .any(|event| matches!(event, ProfileEvent::LoggedOut { .. }))
                {
                    page.pending_password_clear = true;
                    page.pending_name_sync = None;
                }
                for event in events {
                    cx.emit(event);
                }
                cx.notify();
            });
        })
        .detach();
        true
    }

    /// 显式重试偏好读取（失败或已加载后均可），登出进行中时拒绝。
    pub fn retry_preferences(&mut self, cx: &mut Context<Self>) -> bool {
        self.load_preferences(cx, true)
    }

    fn load_preferences(&mut self, cx: &mut Context<Self>, retry: bool) -> bool {
        let ticket = if retry {
            self.controller.retry_preferences_load()
        } else {
            self.controller.begin_preferences_load()
        };
        let Some(ticket) = ticket else {
            return false;
        };
        let source = self.source.clone();
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = source.get_preferences().await;
            let _ = this.update(cx, |page, cx| {
                let events = page.controller.finish_preferences_load(ticket, result);
                if events
                    .iter()
                    .any(|event| matches!(event, ProfileEvent::Unauthenticated))
                {
                    page.pending_password_clear = true;
                    page.pending_name_sync = None;
                }
                for event in events {
                    cx.emit(event);
                }
                cx.notify();
            });
        })
        .detach();
        true
    }

    /// 首次进入 Ready 时创建真实输入实体；已存在时不重建，令牌/输入不会被清空。
    fn ensure_inputs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.inputs.is_some() || self.controller.phase() != &ProfilePhase::Ready {
            return;
        }
        let lang = self.lang;
        let name_value = self
            .controller
            .user()
            .map(|user| user.name.clone())
            .unwrap_or_default();
        let name_placeholder = text(lang, ProfileText::NamePlaceholder);
        let current_placeholder = text(lang, ProfileText::CurrentPasswordPlaceholder);
        let new_placeholder = text(lang, ProfileText::NewPasswordPlaceholder);
        let confirm_placeholder = text(lang, ProfileText::ConfirmPasswordPlaceholder);
        let name = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(name_placeholder)
                .default_value(name_value)
        });
        let current_password = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(current_placeholder)
                .masked(true)
        });
        let new_password = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(new_placeholder)
                .masked(true)
        });
        let confirm_password = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(confirm_placeholder)
                .masked(true)
        });
        let name_subscription = cx.subscribe(&name, |this: &mut Self, _input, event, cx| {
            this.on_form_input_event(ProfileInputKind::Name, event, cx);
        });
        let current_subscription =
            cx.subscribe(&current_password, |this: &mut Self, _input, event, cx| {
                this.on_form_input_event(ProfileInputKind::CurrentPassword, event, cx);
            });
        let new_subscription = cx.subscribe(&new_password, |this: &mut Self, _input, event, cx| {
            this.on_form_input_event(ProfileInputKind::NewPassword, event, cx);
        });
        let confirm_subscription =
            cx.subscribe(&confirm_password, |this: &mut Self, _input, event, cx| {
                this.on_form_input_event(ProfileInputKind::ConfirmPassword, event, cx);
            });
        self.inputs = Some(ProfileInputs {
            name,
            current_password,
            new_password,
            confirm_password,
            placeholder_lang: lang,
            _subscriptions: [
                name_subscription,
                current_subscription,
                new_subscription,
                confirm_subscription,
            ],
        });
    }

    /// 在下一帧同步表单值：成功保存后写入服务端归一化后的显示名，或清空所有密码字段。
    fn flush_pending_inputs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(inputs) = self.inputs.as_ref() else {
            self.pending_password_clear = false;
            self.pending_name_sync = None;
            return;
        };
        let clear = self.pending_password_clear;
        let name_sync = self.pending_name_sync.clone();
        if !clear && name_sync.is_none() {
            return;
        }
        self.pending_password_clear = false;
        self.pending_name_sync = None;
        let name = inputs.name.clone();
        let current_password = inputs.current_password.clone();
        let new_password = inputs.new_password.clone();
        let confirm_password = inputs.confirm_password.clone();
        cx.defer_in(window, move |_page, window, cx| {
            if let Some(value) = name_sync {
                name.update(cx, |state, cx| {
                    state.set_value(value, window, cx);
                });
            }
            if clear {
                for input in [current_password, new_password, confirm_password] {
                    input.update(cx, |state, cx| {
                        state.set_value("", window, cx);
                        state.set_masked(true, window, cx);
                    });
                }
            }
        });
    }

    /// 语言切换时更新真实输入框的占位符；只在下一帧修改输入实体。
    fn sync_placeholders(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let lang = self.lang;
        let Some(inputs) = self.inputs.as_mut() else {
            return;
        };
        if inputs.placeholder_lang == lang {
            return;
        }
        inputs.placeholder_lang = lang;
        let name = inputs.name.clone();
        let current_password = inputs.current_password.clone();
        let new_password = inputs.new_password.clone();
        let confirm_password = inputs.confirm_password.clone();
        let name_placeholder = text(lang, ProfileText::NamePlaceholder);
        let current_placeholder = text(lang, ProfileText::CurrentPasswordPlaceholder);
        let new_placeholder = text(lang, ProfileText::NewPasswordPlaceholder);
        let confirm_placeholder = text(lang, ProfileText::ConfirmPasswordPlaceholder);
        cx.defer_in(window, move |_page, window, cx| {
            name.update(cx, |state, cx| {
                state.set_placeholder(name_placeholder, window, cx);
            });
            current_password.update(cx, |state, cx| {
                state.set_placeholder(current_placeholder, window, cx);
            });
            new_password.update(cx, |state, cx| {
                state.set_placeholder(new_placeholder, window, cx);
            });
            confirm_password.update(cx, |state, cx| {
                state.set_placeholder(confirm_placeholder, window, cx);
            });
        });
    }

    fn on_form_input_event(
        &mut self,
        kind: ProfileInputKind,
        event: &InputEvent,
        cx: &mut Context<Self>,
    ) {
        match event {
            InputEvent::PressEnter { .. } => match kind {
                ProfileInputKind::Name => self.submit_profile_form(cx),
                ProfileInputKind::CurrentPassword
                | ProfileInputKind::NewPassword
                | ProfileInputKind::ConfirmPassword => self.submit_password_form(cx),
            },
            InputEvent::Change => {
                let changed = match kind {
                    ProfileInputKind::Name => self.controller.clear_name_error(),
                    _ => self.controller.clear_password_error(),
                };
                if changed {
                    cx.notify();
                }
            }
            _ => {}
        }
    }

    /// 提交显示名更新：读取真实输入，防重复提交，成功后由 `finish_name_update` 刷新用户。
    fn submit_profile_form(&mut self, cx: &mut Context<Self>) {
        let Some(name_input) = self.inputs.as_ref().map(|inputs| inputs.name.clone()) else {
            return;
        };
        let name = name_input.read(cx).value().trim().to_owned();
        let Some(ticket) = self.controller.begin_name_update(&name) else {
            cx.notify();
            return;
        };
        let source = self.source.clone();
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = source.update_profile(&name).await;
            let _ = this.update(cx, |page, cx| {
                let events = page.controller.finish_name_update(ticket, result);
                if events.iter().any(|event| {
                    matches!(
                        event,
                        ProfileEvent::Unauthenticated | ProfileEvent::LoggedOut { .. }
                    )
                }) {
                    page.pending_password_clear = true;
                    page.pending_name_sync = None;
                } else if page.controller.name_update_phase() == &NameUpdatePhase::Succeeded {
                    page.pending_name_sync = page.controller.user().map(|user| user.name.clone());
                }
                for event in events {
                    cx.emit(event);
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 提交真实改密：只向 source 发送当前口令与新口令；确认值仅用于本地校验。
    fn submit_password_form(&mut self, cx: &mut Context<Self>) {
        let Some((current, new, confirm)) = self.inputs.as_ref().map(|inputs| {
            (
                inputs.current_password.clone(),
                inputs.new_password.clone(),
                inputs.confirm_password.clone(),
            )
        }) else {
            return;
        };
        let current_password = current.read(cx).value().to_string();
        let new_password = new.read(cx).value().to_string();
        let confirm_password = confirm.read(cx).value().to_string();
        let Some(ticket) = self.controller.begin_password_change(
            &current_password,
            &new_password,
            &confirm_password,
        ) else {
            cx.notify();
            return;
        };
        let source = self.source.clone();
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = source
                .change_password(&current_password, &new_password)
                .await;
            let _ = this.update(cx, |page, cx| {
                let events = page.controller.finish_password_change(ticket, result);
                let auth_ended = events.iter().any(|event| {
                    matches!(
                        event,
                        ProfileEvent::Unauthenticated | ProfileEvent::LoggedOut { .. }
                    )
                });
                if auth_ended
                    || matches!(
                        page.controller.password_change_phase(),
                        PasswordChangePhase::Succeeded { .. }
                    )
                {
                    page.pending_password_clear = true;
                }
                if auth_ended {
                    page.pending_name_sync = None;
                }
                for event in events {
                    cx.emit(event);
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 首次渲染触发一次身份加载；身份 Ready 后自动读取一次偏好（失败不会自动重试）。
    fn ensure_auto_actions(&mut self, cx: &mut Context<Self>) {
        if self.auto_load_identity && self.controller.phase() == &ProfilePhase::Idle {
            self.reload(cx);
        }
        if self.controller.phase() == &ProfilePhase::Ready
            && self.controller.preferences() == &PreferencesPhase::NotLoaded
            && !self.controller.account_busy()
        {
            self.load_preferences(cx, false);
        }
    }

    fn header(&self, palette: Palette, lang: Lang) -> Div {
        div()
            .v_flex()
            .w_full()
            .min_w_0()
            .gap(px(DSH_SPACE_6))
            .child(
                apply_type(
                    div()
                        .min_w_0()
                        .truncate()
                        .text_color(color(palette.label.tertiary)),
                    DSH_TYPE_SMALL_STRONG,
                )
                .child(tr(lang, Msg::AppName)),
            )
            .child(
                apply_type(
                    div()
                        .min_w_0()
                        .whitespace_normal()
                        .text_color(color(palette.label.primary)),
                    DSH_TYPE_TITLE_L,
                )
                .child(tr(lang, Msg::NavProfile)),
            )
            .child(
                apply_type(
                    div()
                        .min_w_0()
                        .whitespace_normal()
                        .text_color(color(palette.label.secondary)),
                    DSH_TYPE_CONTROL,
                )
                .child(text(lang, ProfileText::Subtitle)),
            )
    }

    fn card(palette: Palette) -> Div {
        div()
            .v_flex()
            .w_full()
            .min_w_0()
            .rounded(px(DSH_RADIUS_XL))
            .border(px(DSH_HAIRLINE_WIDTH))
            .border_color(color(palette.border.l2))
            .bg(color(palette.bg.layer_1))
    }

    fn divider(palette: Palette) -> Div {
        div()
            .w_full()
            .h(px(DSH_HAIRLINE_WIDTH))
            .bg(color(palette.border.l1))
    }

    fn section(palette: Palette, title: &'static str, child: impl IntoElement) -> Div {
        div()
            .v_flex()
            .w_full()
            .min_w_0()
            .gap(px(DSH_SPACE_8))
            .child(
                apply_type(
                    div()
                        .min_w_0()
                        .truncate()
                        .text_color(color(palette.label.primary)),
                    DSH_TYPE_BASE_16_STRONG,
                )
                .child(title),
            )
            .child(child)
    }

    fn field(palette: Palette, label: &'static str, value: String) -> Div {
        div()
            .v_flex()
            .flex_1()
            .min_w(px(PROFILE_FIELD_MIN_WIDTH))
            .gap(px(DSH_SPACE_2))
            .child(
                apply_type(
                    div()
                        .min_w_0()
                        .truncate()
                        .text_color(color(palette.label.tertiary)),
                    DSH_TYPE_SMALL,
                )
                .child(label),
            )
            .child(
                apply_type(
                    div()
                        .min_w_0()
                        .whitespace_normal()
                        .text_color(color(palette.label.primary)),
                    DSH_TYPE_CONTROL,
                )
                .child(value),
            )
    }

    fn preference_row(
        palette: Palette,
        label: &'static str,
        value: String,
        cx: &mut Context<Self>,
    ) -> Div {
        div()
            .flex_row_dir(cx)
            .items_center()
            .justify_between()
            .gap(px(DSH_SPACE_16))
            .w_full()
            .min_w_0()
            .min_h(px(PROFILE_ROW_MIN_HEIGHT))
            .child(
                apply_type(
                    div().min_w_0().text_color(color(palette.label.secondary)),
                    DSH_TYPE_CONTROL,
                )
                .child(label),
            )
            .child(
                apply_type(
                    div()
                        .min_w_0()
                        .whitespace_normal()
                        .text_color(color(palette.label.primary)),
                    DSH_TYPE_CONTROL_STRONG,
                )
                .child(value),
            )
    }

    fn unsupported_row(
        palette: Palette,
        lang: Lang,
        label: &'static str,
        cx: &mut Context<Self>,
    ) -> Div {
        div()
            .flex_row_dir(cx)
            .items_center()
            .justify_between()
            .gap(px(DSH_SPACE_16))
            .w_full()
            .min_w_0()
            .min_h(px(PROFILE_ROW_MIN_HEIGHT))
            .child(
                apply_type(
                    div()
                        .min_w_0()
                        .whitespace_normal()
                        .text_color(color(palette.label.primary)),
                    DSH_TYPE_CONTROL,
                )
                .child(label),
            )
            .child(div().flex_none().child(
                Badge::new(palette, text(lang, ProfileText::NotSupported)).tone(BadgeTone::Outline),
            ))
    }

    fn form_field(palette: Palette, label: &'static str, field: impl IntoElement) -> Div {
        div()
            .v_flex()
            .w_full()
            .min_w_0()
            .gap(px(DSH_SPACE_4))
            .child(
                apply_type(
                    div()
                        .min_w_0()
                        .truncate()
                        .text_color(color(palette.label.tertiary)),
                    DSH_TYPE_SMALL,
                )
                .child(label),
            )
            .child(field)
    }

    fn form_feedback(
        &self,
        palette: Palette,
        success: bool,
        message: String,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let (background, icon, icon_color) = if success {
            (
                palette.state.success_tertiary,
                IconKind::CircleCheck,
                palette.accessible.success,
            )
        } else {
            (
                palette.interactive.hover_danger,
                IconKind::TriangleAlert,
                palette.accessible.error,
            )
        };
        div()
            .flex_row_dir(cx)
            .items_start()
            .gap(px(DSH_SPACE_8))
            .w_full()
            .min_w_0()
            .p(px(DSH_SPACE_10))
            .rounded(px(DSH_RADIUS_MD))
            .bg(color(background))
            .child(Icon::new(icon).size(16.0).color(color(icon_color)))
            .child(
                apply_type(
                    div()
                        .flex_1()
                        .min_w_0()
                        .whitespace_normal()
                        .text_color(color(palette.label.primary)),
                    DSH_TYPE_SMALL_STRONG,
                )
                .child(message),
            )
            .into_any_element()
    }

    fn edit_profile_card(
        &self,
        palette: Palette,
        lang: Lang,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some(inputs) = self.inputs.as_ref() else {
            return Self::card(palette)
                .id("profile-edit-card")
                .p(px(DSH_SPACE_20))
                .into_any_element();
        };
        let busy = self.controller.account_busy();
        let submitting = self.controller.name_update_phase() == &NameUpdatePhase::Submitting;
        let feedback = name_update_message(lang, self.controller.name_update_phase());
        let input = InputField::new(&inputs.name, palette)
            .disabled(busy)
            .aria_label(text(lang, ProfileText::DisplayNameLabel))
            .accessibility_id("profile-edit-name-input");
        let mut save = Button::primary("profile-edit-name", palette)
            .label(if submitting {
                text(lang, ProfileText::SavingName)
            } else {
                text(lang, ProfileText::SaveName)
            })
            .disabled(busy)
            .accessibility_id("profile-edit-name")
            .on_click(cx.listener(|page, _: &ClickEvent, _, cx| {
                page.submit_profile_form(cx);
            }));
        if submitting {
            save = save.icon(IconKind::Spinner);
        }
        let mut card = Self::card(palette)
            .id("profile-edit-card")
            .accessibility_id("profile-edit-card")
            .p(px(DSH_SPACE_20))
            .gap(px(DSH_SPACE_12))
            .child(
                apply_type(
                    div().min_w_0().text_color(color(palette.label.primary)),
                    DSH_TYPE_BASE_16_STRONG,
                )
                .child(text(lang, ProfileText::EditProfile)),
            )
            .child(
                apply_type(
                    div()
                        .w_full()
                        .min_w_0()
                        .whitespace_normal()
                        .text_color(color(palette.label.secondary)),
                    DSH_TYPE_SMALL,
                )
                .child(text(lang, ProfileText::EditDescription)),
            )
            .child(Self::form_field(
                palette,
                text(lang, ProfileText::DisplayNameLabel),
                input,
            ));
        if let Some((success, message)) = feedback {
            card = card.child(self.form_feedback(palette, success, message, cx));
        }
        card.child(
            div()
                .flex_row_dir(cx)
                .items_center()
                .justify_end()
                .w_full()
                .min_w_0()
                .gap(px(DSH_SPACE_8))
                .child(div().flex_none().child(save)),
        )
        .into_any_element()
    }

    fn password_card(&self, palette: Palette, lang: Lang, cx: &mut Context<Self>) -> AnyElement {
        let Some(inputs) = self.inputs.as_ref() else {
            return Self::card(palette)
                .id("profile-password-card")
                .p(px(DSH_SPACE_20))
                .into_any_element();
        };
        let busy = self.controller.account_busy();
        let password_set = self
            .controller
            .user()
            .and_then(|user| user.password_set)
            .unwrap_or(true);
        let submitting =
            self.controller.password_change_phase() == &PasswordChangePhase::Submitting;
        let feedback = password_change_message(lang, self.controller.password_change_phase());
        let current = InputField::new(&inputs.current_password, palette)
            .disabled(busy)
            .aria_label(text(lang, ProfileText::CurrentPasswordLabel))
            .accessibility_id("profile-current-password");
        let new = InputField::new(&inputs.new_password, palette)
            .disabled(busy)
            .aria_label(text(lang, ProfileText::NewPasswordLabel))
            .accessibility_id("profile-new-password");
        let confirm = InputField::new(&inputs.confirm_password, palette)
            .disabled(busy)
            .aria_label(text(lang, ProfileText::ConfirmPasswordLabel))
            .accessibility_id("profile-confirm-password");
        let mut button = Button::primary("profile-change-password", palette)
            .label(if submitting {
                text(lang, ProfileText::ChangePasswordBusy)
            } else if password_set {
                text(lang, ProfileText::ChangePassword)
            } else {
                text(lang, ProfileText::SetPassword)
            })
            .disabled(busy)
            .accessibility_id("profile-change-password")
            .on_click(cx.listener(|page, _: &ClickEvent, _, cx| {
                page.submit_password_form(cx);
            }));
        if submitting {
            button = button.icon(IconKind::Spinner);
        }
        let title = if password_set {
            ProfileText::ChangePassword
        } else {
            ProfileText::SetPassword
        };
        let mut card = Self::card(palette)
            .id("profile-password-card")
            .accessibility_id("profile-password-card")
            .p(px(DSH_SPACE_20))
            .gap(px(DSH_SPACE_12))
            .child(
                apply_type(
                    div().min_w_0().text_color(color(palette.label.primary)),
                    DSH_TYPE_BASE_16_STRONG,
                )
                .child(text(lang, title)),
            )
            .child(
                apply_type(
                    div()
                        .w_full()
                        .min_w_0()
                        .whitespace_normal()
                        .text_color(color(palette.label.secondary)),
                    DSH_TYPE_SMALL,
                )
                .child(text(lang, ProfileText::PasswordDescription)),
            );
        if password_set {
            card = card.child(Self::form_field(
                palette,
                text(lang, ProfileText::CurrentPasswordLabel),
                current,
            ));
        } else {
            card = card.child(
                apply_type(
                    div()
                        .w_full()
                        .min_w_0()
                        .whitespace_normal()
                        .text_color(color(palette.label.secondary)),
                    DSH_TYPE_SMALL,
                )
                .child(text(lang, ProfileText::PasswordFirstSetHint)),
            );
        }
        card = card
            .child(
                apply_type(
                    div()
                        .w_full()
                        .min_w_0()
                        .whitespace_normal()
                        .text_color(color(palette.label.tertiary)),
                    DSH_TYPE_SMALL,
                )
                .child(text(lang, ProfileText::PasswordPolicyHint)),
            )
            .child(Self::form_field(
                palette,
                text(lang, ProfileText::NewPasswordLabel),
                new,
            ))
            .child(Self::form_field(
                palette,
                text(lang, ProfileText::ConfirmPasswordLabel),
                confirm,
            ));
        if let Some((success, message)) = feedback {
            card = card.child(self.form_feedback(palette, success, message, cx));
        }
        card.child(
            div()
                .flex_row_dir(cx)
                .items_center()
                .justify_end()
                .w_full()
                .min_w_0()
                .gap(px(DSH_SPACE_8))
                .child(div().flex_none().child(button)),
        )
        .into_any_element()
    }

    fn retry_button(palette: Palette, lang: Lang, cx: &mut Context<Self>) -> AnyElement {
        Button::primary("profile-retry", palette)
            .label(tr(lang, Msg::Retry))
            .accessibility_id("profile-retry")
            .on_click(cx.listener(|page, _: &ClickEvent, _, cx| {
                page.reload(cx);
            }))
            .into_any_element()
    }

    fn state_panel(
        palette: Palette,
        icon: IconKind,
        icon_color: &'static str,
        title: &'static str,
        body: String,
        action: Option<AnyElement>,
    ) -> AnyElement {
        Self::card(palette)
            .id("profile-state-card")
            .accessibility_id("profile-state-card")
            .items_center()
            .p(px(DSH_SPACE_24))
            .gap(px(DSH_SPACE_12))
            .child(
                div()
                    .size(px(PROFILE_STATE_ICON_SIZE))
                    .flex()
                    .flex_none()
                    .items_center()
                    .justify_center()
                    .rounded_full()
                    .bg(color(palette.bg.layer_2))
                    .child(Icon::new(icon).size(22.0).color(color(icon_color))),
            )
            .child(
                apply_type(
                    div()
                        .min_w_0()
                        .text_center()
                        .whitespace_normal()
                        .text_color(color(palette.label.primary)),
                    DSH_TYPE_BASE_16_STRONG,
                )
                .child(title),
            )
            .child(
                apply_type(
                    div()
                        .min_w_0()
                        .max_w(px(480.0))
                        .text_center()
                        .whitespace_normal()
                        .text_color(color(palette.label.secondary)),
                    DSH_TYPE_CONTROL,
                )
                .child(body),
            )
            .when_some(action, |this, action| this.child(action))
            .into_any_element()
    }

    fn loading_view(&self, palette: Palette, lang: Lang, cx: &mut Context<Self>) -> AnyElement {
        Self::card(palette)
            .id("profile-loading-card")
            .accessibility_id("profile-loading-card")
            .p(px(DSH_SPACE_20))
            .gap(px(DSH_SPACE_12))
            .child(
                div()
                    .flex_row_dir(cx)
                    .items_center()
                    .gap(px(DSH_SPACE_10))
                    .w_full()
                    .min_w_0()
                    .child(
                        Icon::new(IconKind::Spinner)
                            .size(16.0)
                            .color(color(palette.label.tertiary)),
                    )
                    .child(
                        apply_type(
                            div()
                                .min_w_0()
                                .whitespace_normal()
                                .text_color(color(palette.label.secondary)),
                            DSH_TYPE_CONTROL,
                        )
                        .child(text(lang, ProfileText::LoadingIdentity)),
                    ),
            )
            .into_any_element()
    }

    fn logout_error_banner(
        &self,
        palette: Palette,
        lang: Lang,
        error: &ProfileError,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        div()
            .flex_row_dir(cx)
            .items_start()
            .gap(px(DSH_SPACE_8))
            .w_full()
            .min_w_0()
            .p(px(DSH_SPACE_12))
            .rounded(px(DSH_RADIUS_MD))
            .bg(color(palette.interactive.hover_danger))
            .child(
                Icon::new(IconKind::TriangleAlert)
                    .size(16.0)
                    .color(color(palette.accessible.error)),
            )
            .child(
                div()
                    .v_flex()
                    .flex_1()
                    .min_w_0()
                    .gap(px(DSH_SPACE_2))
                    .child(
                        apply_type(
                            div()
                                .min_w_0()
                                .whitespace_normal()
                                .text_color(color(palette.label.primary)),
                            DSH_TYPE_CONTROL_STRONG,
                        )
                        .child(text(lang, ProfileText::LogoutFailedTitle)),
                    )
                    .child(
                        apply_type(
                            div()
                                .min_w_0()
                                .whitespace_normal()
                                .text_color(color(palette.label.secondary)),
                            DSH_TYPE_SMALL,
                        )
                        .child(error_text(lang, error)),
                    ),
            )
            .into_any_element()
    }

    fn account_card(&self, palette: Palette, lang: Lang, cx: &mut Context<Self>) -> AnyElement {
        let Some(identity) = self.controller.identity() else {
            return Self::card(palette).into_any_element();
        };
        let logout_pending = self.controller.logout_pending();
        let account_busy = self.controller.account_busy();
        let logout_error = self.controller.logout_error().cloned();
        let name_text = display_name_text(&identity, lang);
        let contact_text = contact_text(&identity, lang);
        let name_initial = identity.initials.clone();

        let avatar = match name_initial {
            Some(initial) => apply_type(
                div().text_color(color(palette.label.secondary)),
                DSH_TYPE_CONTROL_STRONG,
            )
            .child(initial)
            .into_any_element(),
            None => Icon::new(IconKind::User)
                .size(20.0)
                .color(color(palette.label.secondary))
                .into_any_element(),
        };

        let identity_row = div()
            .flex_row_dir(cx)
            .items_center()
            .gap(px(DSH_SPACE_12))
            .w_full()
            .min_w_0()
            .child(
                div()
                    .size(px(PROFILE_AVATAR_SIZE))
                    .flex()
                    .flex_none()
                    .items_center()
                    .justify_center()
                    .rounded_full()
                    .border(px(DSH_HAIRLINE_WIDTH))
                    .border_color(color(palette.border.l1))
                    .bg(color(palette.bg.skeleton))
                    .child(avatar),
            )
            .child(
                div()
                    .v_flex()
                    .flex_1()
                    .min_w_0()
                    .gap(px(DSH_SPACE_2))
                    .child(
                        apply_type(
                            div()
                                .min_w_0()
                                .truncate()
                                .text_color(color(palette.label.primary)),
                            DSH_TYPE_CONTROL_STRONG,
                        )
                        .child(name_text),
                    )
                    .child(
                        apply_type(
                            div()
                                .min_w_0()
                                .truncate()
                                .text_color(color(palette.label.secondary)),
                            DSH_TYPE_SMALL,
                        )
                        .child(contact_text),
                    ),
            )
            .when_some(identity.role.as_deref(), |this, role| {
                this.child(
                    div()
                        .flex_none()
                        .child(Badge::new(palette, role_text(lang, role)).tone(BadgeTone::Neutral)),
                )
            });

        let display_name_value = value_or_placeholder(lang, identity.display_name.as_deref());
        let email_value = value_or_placeholder(lang, identity.email.as_deref());
        let username_value = value_or_placeholder(lang, identity.username.as_deref());
        let role_value = value_or_placeholder(lang, identity.role.as_deref());
        let account_id_value = value_or_placeholder(lang, identity.account_id.as_deref());
        let tenant_text = identity.tenant_id.map(|id| id.to_string());
        let tenant_value = value_or_placeholder(lang, tenant_text.as_deref());

        let fields_row = div()
            .flex_row_dir(cx)
            .flex_wrap()
            .w_full()
            .min_w_0()
            .gap(px(DSH_SPACE_16))
            .child(Self::field(
                palette,
                text(lang, ProfileText::DisplayNameLabel),
                display_name_value,
            ))
            .child(Self::field(
                palette,
                text(lang, ProfileText::EmailLabel),
                email_value,
            ))
            .child(Self::field(
                palette,
                text(lang, ProfileText::UsernameLabel),
                username_value,
            ))
            .child(Self::field(
                palette,
                text(lang, ProfileText::RoleLabel),
                role_value,
            ))
            .child(Self::field(
                palette,
                text(lang, ProfileText::AccountIdLabel),
                account_id_value,
            ))
            .child(Self::field(
                palette,
                text(lang, ProfileText::TenantIdLabel),
                tenant_value,
            ));

        let mut logout_button = Button::primary("profile-logout", palette)
            .label(if logout_pending {
                text(lang, ProfileText::LoggingOut)
            } else {
                text(lang, ProfileText::Logout)
            })
            .disabled(account_busy)
            .accessibility_id("profile-logout")
            .on_click(cx.listener(|page, _: &ClickEvent, _, cx| {
                page.logout(cx);
            }));
        if logout_pending {
            logout_button = logout_button.icon(IconKind::Spinner);
        }

        let action_row = div()
            .flex_row_dir(cx)
            .items_center()
            .justify_between()
            .gap(px(DSH_SPACE_16))
            .w_full()
            .min_w_0()
            .child(
                div()
                    .flex_row_dir(cx)
                    .items_center()
                    .gap(px(DSH_SPACE_6))
                    .min_w_0()
                    .child(
                        Icon::new(IconKind::CircleCheck)
                            .size(16.0)
                            .color(color(palette.accessible.success)),
                    )
                    .child(
                        apply_type(
                            div().min_w_0().text_color(color(palette.label.secondary)),
                            DSH_TYPE_SMALL,
                        )
                        .child(text(lang, ProfileText::SignedIn)),
                    ),
            )
            .child(div().flex_none().child(logout_button));

        Self::card(palette)
            .id("profile-account-card")
            .accessibility_id("profile-account-card")
            .p(px(DSH_SPACE_20))
            .gap(px(DSH_SPACE_16))
            .child(identity_row)
            .child(Self::divider(palette))
            .child(fields_row)
            .child(Self::divider(palette))
            .when_some(logout_error, |this, error| {
                this.child(self.logout_error_banner(palette, lang, &error, cx))
            })
            .child(action_row)
            .into_any_element()
    }

    fn preferences_card(&self, palette: Palette, lang: Lang, cx: &mut Context<Self>) -> AnyElement {
        let pending = self.controller.account_busy();
        let state = self.controller.preferences().clone();
        let mut card = Self::card(palette)
            .id("profile-preferences-card")
            .accessibility_id("profile-preferences-card")
            .p(px(DSH_SPACE_20))
            .gap(px(DSH_SPACE_12));
        match state {
            PreferencesPhase::NotLoaded | PreferencesPhase::Loading => {
                card = card.child(
                    div()
                        .flex_row_dir(cx)
                        .items_center()
                        .gap(px(DSH_SPACE_8))
                        .min_h(px(PROFILE_ROW_MIN_HEIGHT))
                        .child(
                            Icon::new(IconKind::Spinner)
                                .size(16.0)
                                .color(color(palette.label.tertiary)),
                        )
                        .child(
                            apply_type(
                                div().min_w_0().text_color(color(palette.label.secondary)),
                                DSH_TYPE_SMALL,
                            )
                            .child(tr(lang, Msg::Loading)),
                        ),
                );
            }
            PreferencesPhase::Loaded(preferences) => {
                card = card
                    .child(Self::preference_row(
                        palette,
                        tr(lang, Msg::ThemeLabel),
                        theme_text(lang, &preferences.theme).to_owned(),
                        cx,
                    ))
                    .child(Self::divider(palette))
                    .child(Self::preference_row(
                        palette,
                        tr(lang, Msg::LanguageLabel),
                        language_text(lang, &preferences.language),
                        cx,
                    ));
            }
            PreferencesPhase::Failed(error) => {
                let retry = Button::outline("profile-preferences-retry", palette)
                    .label(tr(lang, Msg::Retry))
                    .size(ButtonSize::Sm)
                    .disabled(pending)
                    .accessibility_id("profile-preferences-retry")
                    .on_click(cx.listener(|page, _: &ClickEvent, _, cx| {
                        page.retry_preferences(cx);
                    }));
                card = card.child(
                    div()
                        .flex_row_dir(cx)
                        .items_center()
                        .gap(px(DSH_SPACE_8))
                        .w_full()
                        .min_w_0()
                        .min_h(px(PROFILE_ROW_MIN_HEIGHT))
                        .child(
                            Icon::new(IconKind::TriangleAlert)
                                .size(16.0)
                                .color(color(palette.accessible.error)),
                        )
                        .child(
                            div()
                                .v_flex()
                                .flex_1()
                                .min_w_0()
                                .gap(px(DSH_SPACE_2))
                                .child(
                                    apply_type(
                                        div()
                                            .min_w_0()
                                            .whitespace_normal()
                                            .text_color(color(palette.label.primary)),
                                        DSH_TYPE_SMALL_STRONG,
                                    )
                                    .child(text(lang, ProfileText::PreferencesUnavailable)),
                                )
                                .child(
                                    apply_type(
                                        div()
                                            .min_w_0()
                                            .whitespace_normal()
                                            .text_color(color(palette.label.secondary)),
                                        DSH_TYPE_SMALL,
                                    )
                                    .child(error_text(lang, &error)),
                                ),
                        )
                        .child(div().flex_none().child(retry)),
                );
            }
        }
        card.child(
            apply_type(
                div()
                    .w_full()
                    .min_w_0()
                    .whitespace_normal()
                    .text_color(color(palette.label.tertiary)),
                DSH_TYPE_SMALL,
            )
            .child(text(lang, ProfileText::PreferencesReadonly)),
        )
        .into_any_element()
    }

    fn security_card(&self, palette: Palette, lang: Lang, cx: &mut Context<Self>) -> AnyElement {
        let labels = [
            text(lang, ProfileText::TwoFactor),
            text(lang, ProfileText::WindowsHello),
            text(lang, ProfileText::ApiKeys),
        ];
        let mut rows = div().v_flex().w_full().min_w_0();
        for (index, label) in labels.into_iter().enumerate() {
            if index > 0 {
                rows = rows.child(Self::divider(palette));
            }
            rows = rows.child(Self::unsupported_row(palette, lang, label, cx));
        }
        Self::card(palette)
            .id("profile-security-card")
            .accessibility_id("profile-security-card")
            .p(px(DSH_SPACE_20))
            .gap(px(DSH_SPACE_16))
            .child(rows)
            .child(
                apply_type(
                    div()
                        .w_full()
                        .min_w_0()
                        .whitespace_normal()
                        .text_color(color(palette.label.tertiary)),
                    DSH_TYPE_SMALL,
                )
                .child(text(lang, ProfileText::SecurityNote)),
            )
            .into_any_element()
    }

    fn ready_view(&self, palette: Palette, lang: Lang, cx: &mut Context<Self>) -> AnyElement {
        let account = self.account_card(palette, lang, cx);
        let edit = self.edit_profile_card(palette, lang, cx);
        let preferences = self.preferences_card(palette, lang, cx);
        let password = self.password_card(palette, lang, cx);
        let security = self.security_card(palette, lang, cx);
        let account_body = div()
            .v_flex()
            .w_full()
            .min_w_0()
            .gap(px(DSH_SPACE_16))
            .child(account)
            .child(edit)
            .into_any_element();
        let security_body = div()
            .v_flex()
            .w_full()
            .min_w_0()
            .gap(px(DSH_SPACE_16))
            .child(password)
            .child(security)
            .into_any_element();
        div()
            .v_flex()
            .w_full()
            .min_w_0()
            .gap(px(DSH_SPACE_24))
            .child(Self::section(
                palette,
                text(lang, ProfileText::AccountTitle),
                account_body,
            ))
            .child(Self::section(
                palette,
                text(lang, ProfileText::PreferencesTitle),
                preferences,
            ))
            .child(Self::section(
                palette,
                text(lang, ProfileText::SecurityTitle),
                security_body,
            ))
            .into_any_element()
    }
}

impl EventEmitter<ProfileEvent> for ProfilePage {}

impl Render for ProfilePage {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.ensure_auto_actions(cx);
        self.ensure_inputs(window, cx);
        self.flush_pending_inputs(window, cx);
        self.sync_placeholders(window, cx);
        let palette = self.theme.palette;
        let lang = self.lang;
        let phase = self.controller.phase().clone();
        let content: AnyElement = match phase {
            ProfilePhase::Idle | ProfilePhase::Loading => self.loading_view(palette, lang, cx),
            ProfilePhase::Unauthenticated => {
                let retry = Self::retry_button(palette, lang, cx);
                Self::state_panel(
                    palette,
                    IconKind::CircleAlert,
                    palette.accessible.warning,
                    text(lang, ProfileText::UnauthenticatedTitle),
                    text(lang, ProfileText::UnauthenticatedBody).to_owned(),
                    Some(retry),
                )
            }
            ProfilePhase::LoggedOut => {
                let body = match self.controller.logout_reason() {
                    Some(LogoutReason::LocalSessionCleared) => {
                        text(lang, ProfileText::LoggedOutLocallyBody)
                    }
                    _ => text(lang, ProfileText::LoggedOutBody),
                };
                Self::state_panel(
                    palette,
                    IconKind::CircleCheck,
                    palette.accessible.success,
                    text(lang, ProfileText::LoggedOutTitle),
                    body.to_owned(),
                    None,
                )
            }
            ProfilePhase::Failed(error) => {
                let retry = Self::retry_button(palette, lang, cx);
                Self::state_panel(
                    palette,
                    IconKind::TriangleAlert,
                    palette.accessible.error,
                    text(lang, ProfileText::ErrorTitle),
                    error_text(lang, &error),
                    Some(retry),
                )
            }
            ProfilePhase::Ready => self.ready_view(palette, lang, cx),
        };

        div()
            .id("profile-page")
            .accessibility_id("profile-page")
            .v_flex()
            .items_center()
            .size_full()
            .min_h_0()
            .w_full()
            .overflow_y_scroll()
            .bg(color(palette.bg.base))
            .child(
                div()
                    .v_flex()
                    .w_full()
                    .max_w(px(PROFILE_CONTENT_MAX_WIDTH))
                    .min_w_0()
                    .gap(px(DSH_SPACE_24))
                    .px(px(DSH_SPACE_24))
                    .pt(px(28.0))
                    .pb(px(DSH_SPACE_32))
                    .child(self.header(palette, lang))
                    .child(content),
            )
    }
}

// ---------------------------------------------------------------------------
// 测试：仅使用本地 fake，无真实网络
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use std::future::Future;
    use std::pin::pin;
    use std::sync::{Arc, Mutex};
    use std::task::{Context, Poll, Waker};

    use chiron_client::{AuthUser, ClientError, TransportErrorKind, UserPreferences};

    // 不 `use super::*`：gpui-kit 的 glob 会在测试构建中带入同名 `test` 宏并导致递归。
    use super::{
        LogoutOutcome, LogoutPhase, LogoutReason, NameUpdateError, NameUpdatePhase,
        PasswordChangeError, PasswordChangePhase, PasswordPolicyIssue, PreferencesPhase,
        ProfileController, ProfileError, ProfileErrorKind, ProfileEvent, ProfileFuture,
        ProfilePage, ProfilePhase, ProfileSource, ProfileText, contact_text, display_name_text,
        language_text, name_update_message, password_change_message, perform_logout, role_text,
        text, theme_text, value_or_placeholder,
    };
    use crate::dsh_theme::dsh_theme_for;
    use crate::i18n::Lang;
    use crate::theme::ThemeName;

    #[derive(Debug)]
    struct FakeState {
        user: Result<AuthUser, ClientError>,
        logout: Result<(), ClientError>,
        preferences: Result<UserPreferences, ClientError>,
        local_token: bool,
        clear_local_on_logout: bool,
        current_session_calls: u32,
        logout_calls: u32,
        preference_calls: u32,
    }

    struct FakeSource {
        state: Mutex<FakeState>,
    }

    impl FakeSource {
        fn new(user: AuthUser) -> Self {
            Self {
                state: Mutex::new(FakeState {
                    user: Ok(user),
                    logout: Ok(()),
                    preferences: Ok(UserPreferences::default()),
                    local_token: true,
                    clear_local_on_logout: true,
                    current_session_calls: 0,
                    logout_calls: 0,
                    preference_calls: 0,
                }),
            }
        }

        fn set_user_result(&self, result: Result<AuthUser, ClientError>) {
            self.state.lock().expect("fake state").user = result;
        }

        fn set_logout_result(&self, result: Result<(), ClientError>) {
            self.state.lock().expect("fake state").logout = result;
        }

        fn set_preferences_result(&self, result: Result<UserPreferences, ClientError>) {
            self.state.lock().expect("fake state").preferences = result;
        }

        fn set_clear_local_on_logout(&self, clear: bool) {
            self.state.lock().expect("fake state").clear_local_on_logout = clear;
        }

        fn current_session_calls(&self) -> u32 {
            self.state.lock().expect("fake state").current_session_calls
        }

        fn logout_calls(&self) -> u32 {
            self.state.lock().expect("fake state").logout_calls
        }

        fn preference_calls(&self) -> u32 {
            self.state.lock().expect("fake state").preference_calls
        }
    }

    impl ProfileSource for FakeSource {
        fn current_session(&self) -> ProfileFuture<'_, Result<AuthUser, ClientError>> {
            Box::pin(async move {
                let mut state = self.state.lock().expect("fake state");
                state.current_session_calls += 1;
                if !state.local_token {
                    return Err(ClientError::Unauthenticated(
                        "local token cleared".to_owned(),
                    ));
                }
                state.user.clone()
            })
        }

        fn logout(&self) -> ProfileFuture<'_, Result<(), ClientError>> {
            Box::pin(async move {
                let mut state = self.state.lock().expect("fake state");
                state.logout_calls += 1;
                let result = state.logout.clone();
                if result.is_ok() || state.clear_local_on_logout {
                    state.local_token = false;
                }
                result
            })
        }

        fn get_preferences(&self) -> ProfileFuture<'_, Result<UserPreferences, ClientError>> {
            Box::pin(async move {
                let mut state = self.state.lock().expect("fake state");
                state.preference_calls += 1;
                if !state.local_token {
                    return Err(ClientError::Unauthenticated(
                        "local token cleared".to_owned(),
                    ));
                }
                state.preferences.clone()
            })
        }
    }

    fn user() -> AuthUser {
        AuthUser {
            id: "user-42".to_owned(),
            email: "ada@example.com".to_owned(),
            name: "Ada Lovelace".to_owned(),
            role: "owner".to_owned(),
            nickname: Some("Ada".to_owned()),
            username: Some("ada".to_owned()),
            tenant_id: Some(7),
            password_set: Some(true),
            must_change_password: Some(true),
        }
    }

    fn renamed(mut user: AuthUser, name: &str) -> AuthUser {
        user.name = name.to_owned();
        user.nickname = Some(name.to_owned());
        user
    }

    fn credentials_updated(mut user: AuthUser) -> AuthUser {
        user.password_set = Some(true);
        user.must_change_password = Some(false);
        user
    }

    fn block_on<F: Future>(future: F) -> F::Output {
        let waker = Waker::noop();
        let mut context = Context::from_waker(waker);
        let mut future = pin!(future);
        loop {
            match future.as_mut().poll(&mut context) {
                Poll::Ready(output) => return output,
                Poll::Pending => std::thread::yield_now(),
            }
        }
    }

    fn ready_controller(source: &Arc<FakeSource>) -> ProfileController {
        let mut controller = ProfileController::new();
        let ticket = controller.begin_load().expect("idle controller can load");
        let result = block_on(source.current_session());
        assert!(controller.finish_load(ticket, result).is_empty());
        assert_eq!(controller.phase(), &ProfilePhase::Ready);
        controller
    }

    fn error_kind_of(error: &ClientError) -> ProfileErrorKind {
        ProfileError::from_client(error).kind
    }

    #[test]
    fn loading_then_success_projects_only_safe_identity_fields() {
        let source = Arc::new(FakeSource::new(user()));
        let mut controller = ProfileController::new();
        assert_eq!(controller.phase(), &ProfilePhase::Idle);
        assert!(controller.identity().is_none());

        let ticket = controller.begin_load().expect("load starts");
        assert_eq!(controller.phase(), &ProfilePhase::Loading);
        assert!(controller.identity().is_none());

        let result = block_on(source.current_session());
        assert_eq!(source.current_session_calls(), 1);
        let events = controller.finish_load(ticket, result);
        assert!(events.is_empty());
        assert_eq!(controller.phase(), &ProfilePhase::Ready);

        let identity = controller.identity().expect("identity is available");
        assert_eq!(identity.display_name.as_deref(), Some("Ada Lovelace"));
        assert_eq!(identity.email.as_deref(), Some("ada@example.com"));
        assert_eq!(identity.username.as_deref(), Some("ada"));
        assert_eq!(identity.role.as_deref(), Some("owner"));
        assert_eq!(identity.account_id.as_deref(), Some("user-42"));
        assert_eq!(identity.tenant_id, Some(7));
        assert_eq!(identity.initials.as_deref(), Some("A"));

        // 页面投影不包含 AuthUser 的密码相关标志，也不包含任何令牌/哈希。
        let projected = format!("{identity:?}");
        assert!(!projected.contains("password"));
        assert!(!projected.contains("must_change"));
        assert!(!projected.to_ascii_lowercase().contains("token"));
        assert!(!projected.to_ascii_lowercase().contains("hash"));
    }

    #[test]
    fn missing_fields_use_placeholders_and_display_name_fallbacks() {
        let mut controller = ProfileController::new();
        let mut user = user();
        user.name.clear();
        controller.set_user(user.clone());
        assert_eq!(
            controller
                .identity()
                .expect("identity")
                .display_name
                .as_deref(),
            Some("Ada")
        );

        user.nickname = None;
        controller.set_user(user.clone());
        assert_eq!(
            controller
                .identity()
                .expect("identity")
                .display_name
                .as_deref(),
            Some("ada")
        );

        user.username = None;
        controller.set_user(user.clone());
        assert_eq!(
            controller
                .identity()
                .expect("identity")
                .display_name
                .as_deref(),
            Some("ada@example.com")
        );

        user.email.clear();
        controller.set_user(user);
        let identity = controller
            .identity()
            .expect("identity still exists for the id");
        assert_eq!(identity.display_name, None);
        assert_eq!(identity.initials, None);
        assert_eq!(identity.account_id.as_deref(), Some("user-42"));

        assert_eq!(
            value_or_placeholder(Lang::ZhCn, None),
            text(Lang::ZhCn, ProfileText::NotProvided)
        );
        assert_eq!(
            value_or_placeholder(Lang::EnUs, Some("  ")),
            text(Lang::EnUs, ProfileText::NotProvided)
        );
        assert_eq!(value_or_placeholder(Lang::EnUs, Some("  ada  ")), "ada");
        assert_eq!(
            display_name_text(&identity, Lang::EnUs),
            text(Lang::EnUs, ProfileText::UnnamedUser)
        );
        assert_eq!(
            contact_text(&identity, Lang::EnUs),
            text(Lang::EnUs, ProfileText::NotProvided)
        );
        assert_eq!(
            role_text(Lang::EnUs, "owner"),
            text(Lang::EnUs, ProfileText::RoleOwner)
        );
        assert_eq!(role_text(Lang::EnUs, "Auditor"), "Auditor");
    }

    #[test]
    fn client_errors_are_classified_without_echoing_text() {
        let error = ClientError::HttpStatus {
            status: 500,
            code: Some("internal".to_owned()),
            message: Some("password=topsecret token=abc".to_owned()),
        };
        let classified = ProfileError::from_client(&error);
        assert_eq!(classified.kind, ProfileErrorKind::Server);
        assert_eq!(classified.status, Some(500));
        let debug = format!("{classified:?}");
        assert!(!debug.contains("topsecret"));
        assert!(!debug.contains("token"));
        assert!(!debug.contains("internal"));

        let cases = [
            (
                ClientError::HttpStatus {
                    status: 401,
                    code: None,
                    message: Some("secret".to_owned()),
                },
                ProfileErrorKind::Unauthenticated,
                Some(401),
            ),
            (
                ClientError::HttpStatus {
                    status: 403,
                    code: None,
                    message: None,
                },
                ProfileErrorKind::Forbidden,
                Some(403),
            ),
            (
                ClientError::HttpStatus {
                    status: 404,
                    code: None,
                    message: None,
                },
                ProfileErrorKind::NotFound,
                Some(404),
            ),
            (
                ClientError::HttpStatus {
                    status: 429,
                    code: None,
                    message: None,
                },
                ProfileErrorKind::RateLimited,
                Some(429),
            ),
            (
                ClientError::HttpStatus {
                    status: 503,
                    code: None,
                    message: None,
                },
                ProfileErrorKind::Server,
                Some(503),
            ),
            (
                ClientError::HttpStatus {
                    status: 418,
                    code: None,
                    message: None,
                },
                ProfileErrorKind::Http,
                Some(418),
            ),
            (
                ClientError::Transport {
                    kind: TransportErrorKind::Timeout,
                    message: "secret".to_owned(),
                },
                ProfileErrorKind::Timeout,
                None,
            ),
            (
                ClientError::Transport {
                    kind: TransportErrorKind::Connect,
                    message: "secret".to_owned(),
                },
                ProfileErrorKind::Network,
                None,
            ),
            (
                ClientError::Config("secret".to_owned()),
                ProfileErrorKind::Configuration,
                None,
            ),
            (
                ClientError::ResponseTooLarge { limit: 1 },
                ProfileErrorKind::ResponseTooLarge,
                None,
            ),
            (
                ClientError::InvalidResponse("secret".to_owned()),
                ProfileErrorKind::InvalidResponse,
                None,
            ),
            (
                ClientError::Unauthenticated("secret".to_owned()),
                ProfileErrorKind::Unauthenticated,
                None,
            ),
            (
                ClientError::Unsupported("secret".to_owned()),
                ProfileErrorKind::Unsupported,
                None,
            ),
        ];
        for (error, kind, status) in cases {
            let classified = ProfileError::from_client(&error);
            assert_eq!(
                classified.kind, kind,
                "unexpected classification for {error:?}"
            );
            assert_eq!(classified.status, status);
            assert!(!format!("{classified:?}").contains("secret"));
        }
    }

    #[test]
    fn load_failure_stays_retryable_and_does_not_leak_server_text() {
        let source = Arc::new(FakeSource::new(user()));
        source.set_user_result(Err(ClientError::HttpStatus {
            status: 500,
            code: Some("internal".to_owned()),
            message: Some("password=topsecret".to_owned()),
        }));
        let mut controller = ProfileController::new();
        let ticket = controller.begin_load().expect("load starts");
        let result = block_on(source.current_session());
        let events = controller.finish_load(ticket, result);
        assert!(events.is_empty());
        assert_eq!(
            controller.phase(),
            &ProfilePhase::Failed(ProfileError {
                kind: ProfileErrorKind::Server,
                status: Some(500),
            })
        );
        assert!(controller.identity().is_none());
        assert!(!format!("{:?}", controller.phase()).contains("topsecret"));

        source.set_user_result(Ok(user()));
        let ticket = controller.begin_load().expect("retry starts");
        let result = block_on(source.current_session());
        assert!(controller.finish_load(ticket, result).is_empty());
        assert_eq!(controller.phase(), &ProfilePhase::Ready);
    }

    #[test]
    fn unauthenticated_load_and_http_401_emit_unauthenticated() {
        let errors = [
            ClientError::Unauthenticated("expired".to_owned()),
            ClientError::HttpStatus {
                status: 401,
                code: None,
                message: None,
            },
        ];
        for error in errors {
            let source = Arc::new(FakeSource::new(user()));
            source.set_user_result(Err(error));
            let mut controller = ProfileController::new();
            let ticket = controller.begin_load().expect("load starts");
            let result = block_on(source.current_session());
            let events = controller.finish_load(ticket, result);
            assert_eq!(events, vec![ProfileEvent::Unauthenticated]);
            assert_eq!(controller.phase(), &ProfilePhase::Unauthenticated);
            assert!(controller.identity().is_none());
            assert_eq!(controller.preferences(), &PreferencesPhase::NotLoaded);
            assert!(controller.begin_logout().is_none());
        }
    }

    #[test]
    fn stale_load_result_is_ignored() {
        let source = Arc::new(FakeSource::new(user()));
        let mut controller = ProfileController::new();
        let first = controller.begin_load().expect("first load");
        let second = controller.begin_load().expect("second load");
        let result = block_on(source.current_session());

        assert!(controller.finish_load(first, result.clone()).is_empty());
        assert_eq!(controller.phase(), &ProfilePhase::Loading);

        assert!(controller.finish_load(second, result).is_empty());
        assert_eq!(controller.phase(), &ProfilePhase::Ready);
    }

    #[test]
    fn logout_success_clears_identity_and_emits_logged_out() {
        let source = Arc::new(FakeSource::new(user()));
        source.set_preferences_result(Ok(UserPreferences::new("chiron-light", "en-US")));
        let mut controller = ready_controller(&source);
        let preferences_ticket = controller
            .begin_preferences_load()
            .expect("preferences start");
        let preferences = block_on(source.get_preferences());
        controller.finish_preferences_load(preferences_ticket, preferences);
        assert!(matches!(
            controller.preferences(),
            PreferencesPhase::Loaded(_)
        ));

        let ticket = controller.begin_logout().expect("ready can log out");
        assert_eq!(controller.logout_phase(), &LogoutPhase::Pending);
        assert!(controller.logout_error().is_none());

        let outcome = block_on(perform_logout(source.as_ref()));
        assert_eq!(outcome, LogoutOutcome::Confirmed);
        let events = controller.finish_logout(ticket, outcome);
        assert_eq!(
            events,
            vec![ProfileEvent::LoggedOut {
                reason: LogoutReason::Confirmed
            }]
        );
        assert_eq!(controller.phase(), &ProfilePhase::LoggedOut);
        assert_eq!(controller.logout_phase(), &LogoutPhase::Idle);
        assert_eq!(controller.logout_reason(), Some(LogoutReason::Confirmed));
        assert!(controller.user().is_none());
        assert_eq!(controller.preferences(), &PreferencesPhase::NotLoaded);
        assert_eq!(source.logout_calls(), 1);
        assert_eq!(source.current_session_calls(), 1);

        // 重复提交同一票据，或已退出后再次登出，都不会产生第二个请求/事件。
        assert!(
            controller
                .finish_logout(ticket, LogoutOutcome::Confirmed)
                .is_empty()
        );
        assert!(controller.begin_logout().is_none());
        assert_eq!(source.logout_calls(), 1);
    }

    #[test]
    fn logout_duplicate_submission_is_rejected_while_pending() {
        let source = Arc::new(FakeSource::new(user()));
        let mut controller = ready_controller(&source);
        let first = controller.begin_logout().expect("first logout starts");
        assert!(controller.begin_logout().is_none());
        assert!(controller.begin_logout().is_none());
        assert_eq!(source.logout_calls(), 0);

        let events = controller.finish_logout(first, LogoutOutcome::Confirmed);
        assert_eq!(
            events,
            vec![ProfileEvent::LoggedOut {
                reason: LogoutReason::Confirmed
            }]
        );
        assert!(controller.begin_logout().is_none());
    }

    #[test]
    fn logout_failure_keeps_session_when_client_is_still_authenticated() {
        let source = Arc::new(FakeSource::new(user()));
        source.set_clear_local_on_logout(false);
        source.set_logout_result(Err(ClientError::Transport {
            kind: TransportErrorKind::Timeout,
            message: "secret".to_owned(),
        }));
        let mut controller = ready_controller(&source);
        let calls_before = source.current_session_calls();

        let ticket = controller.begin_logout().expect("logout starts");
        let outcome = block_on(perform_logout(source.as_ref()));
        match &outcome {
            LogoutOutcome::Failed {
                error,
                refreshed_user,
            } => {
                assert_eq!(
                    error,
                    &ProfileError {
                        kind: ProfileErrorKind::Timeout,
                        status: None,
                    }
                );
                assert_eq!(
                    refreshed_user.as_ref().map(|user| user.id.as_str()),
                    Some("user-42")
                );
            }
            other => panic!("unexpected logout outcome: {other:?}"),
        }

        let events = controller.finish_logout(ticket, outcome);
        let expected_error = ProfileError {
            kind: ProfileErrorKind::Timeout,
            status: None,
        };
        assert_eq!(
            events,
            vec![ProfileEvent::LogoutFailed {
                error: expected_error.clone()
            }]
        );
        assert_eq!(controller.phase(), &ProfilePhase::Ready);
        assert_eq!(
            controller.user().map(|user| user.id.as_str()),
            Some("user-42")
        );
        assert_eq!(
            controller.logout_phase(),
            &LogoutPhase::Failed(expected_error)
        );
        assert!(controller.logout_error().is_some());
        assert_eq!(controller.logout_reason(), None);
        assert_eq!(source.logout_calls(), 1);
        assert_eq!(source.current_session_calls(), calls_before + 1);

        // 失败后允许再次提交真实登出；成功后仍然发出 LoggedOut。
        source.set_logout_result(Ok(()));
        let retry = controller.begin_logout().expect("logout can be retried");
        let outcome = block_on(perform_logout(source.as_ref()));
        assert_eq!(outcome, LogoutOutcome::Confirmed);
        let events = controller.finish_logout(retry, outcome);
        assert_eq!(
            events,
            vec![ProfileEvent::LoggedOut {
                reason: LogoutReason::Confirmed
            }]
        );
    }

    #[test]
    fn logout_failure_after_local_token_removal_is_distinguished_from_failed_logout() {
        let source = Arc::new(FakeSource::new(user()));
        // 默认 clear_local_on_logout = true，匹配真实 ChironClient 在请求前丢弃 token 的契约。
        source.set_logout_result(Err(ClientError::Transport {
            kind: TransportErrorKind::Connect,
            message: "offline".to_owned(),
        }));
        let mut controller = ready_controller(&source);
        let ticket = controller.begin_logout().expect("logout starts");

        let outcome = block_on(perform_logout(source.as_ref()));
        match &outcome {
            LogoutOutcome::LocalSessionCleared { error } => {
                assert_eq!(error.kind, ProfileErrorKind::Network);
            }
            other => panic!("unexpected logout outcome: {other:?}"),
        }
        let events = controller.finish_logout(ticket, outcome);
        assert_eq!(
            events,
            vec![ProfileEvent::LoggedOut {
                reason: LogoutReason::LocalSessionCleared
            }]
        );
        assert_eq!(controller.phase(), &ProfilePhase::LoggedOut);
        assert!(controller.identity().is_none());
        assert_eq!(
            controller.logout_reason(),
            Some(LogoutReason::LocalSessionCleared)
        );
        assert_eq!(source.current_session_calls(), 2);
    }

    #[test]
    fn logout_failure_with_inconclusive_probe_keeps_session() {
        let source = Arc::new(FakeSource::new(user()));
        source.set_clear_local_on_logout(false);
        source.set_logout_result(Err(ClientError::Transport {
            kind: TransportErrorKind::Connect,
            message: "offline".to_owned(),
        }));
        let mut controller = ready_controller(&source);
        source.set_user_result(Err(ClientError::Transport {
            kind: TransportErrorKind::Connect,
            message: "still offline".to_owned(),
        }));

        let ticket = controller.begin_logout().expect("logout starts");
        let outcome = block_on(perform_logout(source.as_ref()));
        match &outcome {
            LogoutOutcome::Failed {
                error,
                refreshed_user,
            } => {
                assert_eq!(error.kind, ProfileErrorKind::Network);
                assert!(refreshed_user.is_none());
            }
            other => panic!("unexpected logout outcome: {other:?}"),
        }
        let events = controller.finish_logout(ticket, outcome);
        assert_eq!(
            events,
            vec![ProfileEvent::LogoutFailed {
                error: ProfileError {
                    kind: ProfileErrorKind::Network,
                    status: None,
                }
            }]
        );
        assert_eq!(controller.phase(), &ProfilePhase::Ready);
        assert!(controller.identity().is_some());
        assert_eq!(controller.logout_reason(), None);
    }

    #[test]
    fn logout_unauthenticated_is_terminal_without_server_confirmation() {
        let source = Arc::new(FakeSource::new(user()));
        source.set_logout_result(Err(ClientError::Unauthenticated("expired".to_owned())));
        let mut controller = ready_controller(&source);
        let calls_before = source.current_session_calls();
        let ticket = controller.begin_logout().expect("logout starts");

        let outcome = block_on(perform_logout(source.as_ref()));
        assert_eq!(outcome, LogoutOutcome::AlreadyUnauthenticated);
        let events = controller.finish_logout(ticket, outcome);
        assert_eq!(
            events,
            vec![ProfileEvent::LoggedOut {
                reason: LogoutReason::AlreadyUnauthenticated
            }]
        );
        assert_eq!(controller.phase(), &ProfilePhase::LoggedOut);
        assert!(
            controller
                .logout_reason()
                .is_some_and(|reason| { !reason.is_server_confirmed() })
        );
        // 未认证的登出不再额外探测会话。
        assert_eq!(source.current_session_calls(), calls_before);
    }

    #[test]
    fn preferences_are_read_only_and_handle_success_failure_and_401() {
        let source = Arc::new(FakeSource::new(user()));
        source.set_preferences_result(Ok(UserPreferences::new("chiron-light", "ar")));
        let mut controller = ready_controller(&source);
        assert_eq!(controller.preferences(), &PreferencesPhase::NotLoaded);

        let ticket = controller
            .begin_preferences_load()
            .expect("preferences load starts");
        assert_eq!(controller.preferences(), &PreferencesPhase::Loading);
        let result = block_on(source.get_preferences());
        assert_eq!(source.preference_calls(), 1);
        assert!(
            controller
                .finish_preferences_load(ticket, result)
                .is_empty()
        );
        assert_eq!(
            controller.preferences(),
            &PreferencesPhase::Loaded(UserPreferences::new("chiron-light", "ar"))
        );
        assert_eq!(controller.phase(), &ProfilePhase::Ready);

        // 读取失败不改变身份，可通过显式重试恢复。
        source.set_preferences_result(Err(ClientError::InvalidResponse("secret".to_owned())));
        let ticket = controller
            .retry_preferences_load()
            .expect("failed preferences can be retried");
        let result = block_on(source.get_preferences());
        assert!(
            controller
                .finish_preferences_load(ticket, result)
                .is_empty()
        );
        match controller.preferences() {
            PreferencesPhase::Failed(error) => {
                assert_eq!(error.kind, ProfileErrorKind::InvalidResponse)
            }
            other => panic!("expected failed preferences, got {other:?}"),
        }
        assert_eq!(controller.phase(), &ProfilePhase::Ready);
        assert!(controller.identity().is_some());

        source.set_preferences_result(Ok(UserPreferences::new("chiron-dark", "zh-CN")));
        let ticket = controller
            .retry_preferences_load()
            .expect("retry after failure");
        let result = block_on(source.get_preferences());
        assert!(
            controller
                .finish_preferences_load(ticket, result)
                .is_empty()
        );
        assert_eq!(
            controller.preferences(),
            &PreferencesPhase::Loaded(UserPreferences::new("chiron-dark", "zh-CN"))
        );

        // 401 表示整个会话失效。
        let source = Arc::new(FakeSource::new(user()));
        source.set_preferences_result(Err(ClientError::HttpStatus {
            status: 401,
            code: None,
            message: None,
        }));
        let mut controller = ready_controller(&source);
        let ticket = controller
            .begin_preferences_load()
            .expect("preferences load starts");
        let result = block_on(source.get_preferences());
        let events = controller.finish_preferences_load(ticket, result);
        assert_eq!(events, vec![ProfileEvent::Unauthenticated]);
        assert_eq!(controller.phase(), &ProfilePhase::Unauthenticated);
        assert!(controller.identity().is_none());
        assert_eq!(controller.preferences(), &PreferencesPhase::NotLoaded);
    }

    #[test]
    fn page_constructors_setters_and_getters_work_without_rendering() {
        let source = Arc::new(FakeSource::new(user()));
        let page_source: Arc<dyn ProfileSource> = source.clone();
        let mut page = ProfilePage::with_source_and_user(
            page_source,
            ThemeName::ChironLight,
            Lang::ZhCn,
            user(),
        );
        assert_eq!(page.phase(), &ProfilePhase::Ready);
        assert_eq!(page.theme_name(), ThemeName::ChironLight);
        assert_eq!(page.lang(), Lang::ZhCn);
        assert_eq!(page.dsh_theme(), dsh_theme_for(ThemeName::ChironLight));
        assert_eq!(
            page.identity().expect("identity").account_id.as_deref(),
            Some("user-42")
        );

        assert!(!page.set_lang(Lang::ZhCn));
        assert!(page.set_lang(Lang::Ar));
        assert!(page.lang().is_rtl());
        assert!(!page.set_theme(ThemeName::ChironLight));
        assert!(page.set_theme(ThemeName::ChironDark));
        assert_eq!(page.dsh_theme(), dsh_theme_for(ThemeName::ChironDark));
        assert!(!page.set_theme(ThemeName::ChironDark));

        page.set_user(user());
        assert_eq!(page.phase(), &ProfilePhase::Ready);
        assert_eq!(page.logout_phase(), &LogoutPhase::Idle);
        assert_eq!(page.preferences(), &PreferencesPhase::NotLoaded);

        let lazy = ProfilePage::with_source(source, ThemeName::ChironLight, Lang::EnUs);
        assert_eq!(lazy.phase(), &ProfilePhase::Idle);
        assert_eq!(lazy.preferences(), &PreferencesPhase::NotLoaded);
        assert!(lazy.logout_reason().is_none());
    }

    #[test]
    fn all_profile_text_has_three_non_empty_languages() {
        for key in ProfileText::ALL {
            for lang in [Lang::ZhCn, Lang::EnUs, Lang::Ar] {
                assert!(
                    !key.tr(lang).trim().is_empty(),
                    "{key:?} is missing text for {lang:?}"
                );
            }
        }
    }

    #[test]
    fn unknown_preference_values_are_not_echoed() {
        assert_eq!(
            theme_text(Lang::EnUs, "neon-pink"),
            text(Lang::EnUs, ProfileText::ThemeUnknown)
        );
        assert_eq!(
            language_text(Lang::EnUs, "xx-EVIL"),
            text(Lang::EnUs, ProfileText::LanguageUnknown)
        );
        assert_eq!(
            language_text(Lang::EnUs, chiron_client::LANGUAGE_AR),
            Lang::Ar.display_name()
        );
    }

    #[test]
    fn error_kind_helper_is_stable_for_representative_errors() {
        assert_eq!(
            error_kind_of(&ClientError::HttpStatus {
                status: 401,
                code: None,
                message: None,
            }),
            ProfileErrorKind::Unauthenticated
        );
        assert_eq!(
            error_kind_of(&ClientError::HttpStatus {
                status: 403,
                code: None,
                message: None,
            }),
            ProfileErrorKind::Forbidden
        );
    }

    #[test]
    fn name_update_validates_guards_duplicates_and_refreshes_the_user() {
        let mut controller = ProfileController::new();
        controller.set_user(user());

        assert!(controller.begin_name_update("   ").is_none());
        assert_eq!(
            controller.name_update_phase(),
            &NameUpdatePhase::Failed(NameUpdateError::Empty)
        );
        assert!(controller.clear_name_error());
        assert_eq!(controller.name_update_phase(), &NameUpdatePhase::Idle);

        let too_long = "x".repeat(129);
        assert!(controller.begin_name_update(&too_long).is_none());
        assert_eq!(
            controller.name_update_phase(),
            &NameUpdatePhase::Failed(NameUpdateError::TooLong)
        );
        assert!(controller.clear_name_error());

        let ticket = controller
            .begin_name_update("  Ada Byron  ")
            .expect("valid display name");
        assert_eq!(controller.name_update_phase(), &NameUpdatePhase::Submitting);
        assert!(controller.account_busy());
        assert!(controller.begin_name_update("Another").is_none());
        assert_eq!(controller.name_update_phase(), &NameUpdatePhase::Submitting);
        assert!(
            controller.begin_logout().is_none(),
            "logout must wait for the form"
        );
        assert!(
            controller
                .begin_password_change("Old-Pass1!", "New-Pass2@", "New-Pass2@")
                .is_none()
        );
        assert_eq!(
            controller.password_change_phase(),
            &PasswordChangePhase::Idle
        );

        let updated = renamed(user(), "Ada Byron");
        let events = controller.finish_name_update(ticket, Ok(updated.clone()));
        assert_eq!(
            events,
            vec![ProfileEvent::ProfileUpdated {
                user: updated.clone()
            }]
        );
        assert_eq!(controller.name_update_phase(), &NameUpdatePhase::Succeeded);
        assert_eq!(
            controller.user().map(|user| user.name.as_str()),
            Some("Ada Byron")
        );
        assert!(!controller.account_busy());
        assert!(
            controller
                .finish_name_update(ticket, Ok(renamed(user(), "Stale")))
                .is_empty()
        );
        assert_eq!(
            controller.user().map(|user| user.name.as_str()),
            Some("Ada Byron")
        );

        let rejected = controller
            .begin_name_update("Ada Mary")
            .expect("another update");
        let events = controller.finish_name_update(
            rejected,
            Err(ClientError::HttpStatus {
                status: 400,
                code: Some("invalid_profile".to_owned()),
                message: Some("server secret text".to_owned()),
            }),
        );
        assert!(events.is_empty());
        assert_eq!(
            controller.name_update_phase(),
            &NameUpdatePhase::Failed(NameUpdateError::Rejected)
        );
        assert_eq!(
            controller.user().map(|user| user.name.as_str()),
            Some("Ada Byron")
        );
        assert!(!format!("{:?}", controller.name_update_phase()).contains("server secret"));
        assert!(controller.begin_logout().is_some());
    }

    #[test]
    fn form_unauthorized_results_end_the_session_and_clear_form_state() {
        let mut controller = ProfileController::new();
        controller.set_user(user());
        let ticket = controller
            .begin_name_update("Ada New")
            .expect("valid name update");
        let events = controller.finish_name_update(
            ticket,
            Err(ClientError::Unauthenticated("secret".to_owned())),
        );
        assert_eq!(events, vec![ProfileEvent::Unauthenticated]);
        assert_eq!(controller.phase(), &ProfilePhase::Unauthenticated);
        assert!(controller.user().is_none());
        assert_eq!(controller.name_update_phase(), &NameUpdatePhase::Idle);
        assert!(!controller.account_busy());

        let mut controller = ProfileController::new();
        controller.set_user(user());
        let ticket = controller
            .begin_password_change("Old-Pass1!", "New-Pass2@", "New-Pass2@")
            .expect("valid password update");
        let events = controller.finish_password_change(
            ticket,
            Err(ClientError::Unauthenticated("secret".to_owned())),
        );
        assert_eq!(events, vec![ProfileEvent::Unauthenticated]);
        assert_eq!(controller.phase(), &ProfilePhase::Unauthenticated);
        assert!(controller.user().is_none());
        assert_eq!(
            controller.password_change_phase(),
            &PasswordChangePhase::Idle
        );
    }

    #[test]
    fn password_change_enforces_policy_and_maps_server_rejections() {
        let mut controller = ProfileController::new();
        controller.set_user(user());

        assert!(
            controller
                .begin_password_change("", "New-Pass2@", "New-Pass2@")
                .is_none()
        );
        assert_eq!(
            controller.password_change_phase(),
            &PasswordChangePhase::Failed(PasswordChangeError::CurrentPasswordRequired)
        );
        assert!(controller.clear_password_error());

        assert!(
            controller
                .begin_password_change("Old-Pass1!", "", "")
                .is_none()
        );
        assert_eq!(
            controller.password_change_phase(),
            &PasswordChangePhase::Failed(PasswordChangeError::NewPasswordRequired)
        );
        assert!(controller.clear_password_error());

        assert!(
            controller
                .begin_password_change("Old-Pass1!", "New-Pass2@", "Different-Pass3#")
                .is_none()
        );
        assert_eq!(
            controller.password_change_phase(),
            &PasswordChangePhase::Failed(PasswordChangeError::ConfirmationMismatch)
        );
        assert!(controller.clear_password_error());

        let too_long = format!("Aa1!{}", "a".repeat(125));
        let weak_cases = [
            ("Aa1!".to_owned(), PasswordPolicyIssue::TooShort),
            (too_long, PasswordPolicyIssue::TooLong),
            (
                "abcdefg1!".to_owned(),
                PasswordPolicyIssue::MissingUppercase,
            ),
            (
                "ABCDEFG1!".to_owned(),
                PasswordPolicyIssue::MissingLowercase,
            ),
            ("Abcdefg!".to_owned(), PasswordPolicyIssue::MissingDigit),
            ("Abcdefg1".to_owned(), PasswordPolicyIssue::MissingSpecial),
        ];
        for (candidate, issue) in weak_cases {
            assert!(
                controller
                    .begin_password_change("Old-Pass1!", &candidate, &candidate)
                    .is_none()
            );
            assert_eq!(
                controller.password_change_phase(),
                &PasswordChangePhase::Failed(PasswordChangeError::WeakPassword(issue))
            );
            assert!(controller.clear_password_error());
        }

        assert!(
            controller
                .begin_password_change("Old-Pass1!", "Old-Pass1!", "Old-Pass1!")
                .is_none()
        );
        assert_eq!(
            controller.password_change_phase(),
            &PasswordChangePhase::Failed(PasswordChangeError::Unchanged)
        );
        assert!(controller.clear_password_error());

        let ticket = controller
            .begin_password_change("Old-Pass1!", "New-Pass2@", "New-Pass2@")
            .expect("valid password update");
        assert_eq!(
            controller.password_change_phase(),
            &PasswordChangePhase::Submitting
        );
        assert!(controller.account_busy());
        assert!(
            controller
                .begin_password_change("Old-Pass1!", "New-Pass2@", "New-Pass2@")
                .is_none()
        );
        assert!(controller.begin_name_update("Ada Byron").is_none());
        assert!(controller.begin_logout().is_none());

        let changed = credentials_updated(renamed(user(), "Ada Byron"));
        let events = controller.finish_password_change(ticket, Ok(changed.clone()));
        assert_eq!(
            events,
            vec![ProfileEvent::ProfileUpdated {
                user: changed.clone()
            }]
        );
        assert_eq!(
            controller.password_change_phase(),
            &PasswordChangePhase::Succeeded { first_set: false }
        );
        assert_eq!(
            controller.user().map(|user| user.name.as_str()),
            Some("Ada Byron")
        );
        assert_eq!(controller.user().unwrap().must_change_password, Some(false));
        assert!(!controller.account_busy());
        assert!(
            controller
                .finish_password_change(ticket, Ok(user()))
                .is_empty()
        );
        assert_eq!(
            controller.user().map(|user| user.name.as_str()),
            Some("Ada Byron")
        );

        let server_errors = [
            (
                ClientError::HttpStatus {
                    status: 400,
                    code: Some("invalid_current_password".to_owned()),
                    message: Some("secret".to_owned()),
                },
                PasswordChangeError::CurrentPasswordIncorrect,
            ),
            (
                ClientError::HttpStatus {
                    status: 400,
                    code: Some("invalid_password".to_owned()),
                    message: None,
                },
                PasswordChangeError::RejectedNewPassword,
            ),
            (
                ClientError::HttpStatus {
                    status: 400,
                    code: Some("password_unchanged".to_owned()),
                    message: None,
                },
                PasswordChangeError::Unchanged,
            ),
            (
                ClientError::HttpStatus {
                    status: 500,
                    code: None,
                    message: Some("secret".to_owned()),
                },
                PasswordChangeError::Client(ProfileError {
                    kind: ProfileErrorKind::Server,
                    status: Some(500),
                }),
            ),
        ];
        for (error, expected) in server_errors {
            let ticket = controller
                .begin_password_change("Old-Pass1!", "New-Pass2@", "New-Pass2@")
                .expect("valid password update");
            let events = controller.finish_password_change(ticket, Err(error));
            assert!(events.is_empty());
            assert_eq!(
                controller.password_change_phase(),
                &PasswordChangePhase::Failed(expected)
            );
            assert_eq!(controller.phase(), &ProfilePhase::Ready);
            assert_eq!(
                controller.user().map(|user| user.name.as_str()),
                Some("Ada Byron")
            );
            assert!(!format!("{:?}", controller.password_change_phase()).contains("secret"));
            assert!(controller.clear_password_error());
        }
    }

    #[test]
    fn password_success_invalidates_inflight_preferences() {
        let mut controller = ProfileController::new();
        controller.set_user(user());
        let preferences = controller
            .begin_preferences_load()
            .expect("preferences loading starts");
        assert_eq!(controller.preferences(), &PreferencesPhase::Loading);

        let ticket = controller
            .begin_password_change("Old-Pass1!", "New-Pass2@", "New-Pass2@")
            .expect("valid password update");
        let changed = credentials_updated(user());
        let events = controller.finish_password_change(ticket, Ok(changed.clone()));
        assert_eq!(events, vec![ProfileEvent::ProfileUpdated { user: changed }]);
        assert_eq!(controller.preferences(), &PreferencesPhase::NotLoaded);

        // A stale preferences response carrying an old token must not sign the user out.
        let events = controller.finish_preferences_load(
            preferences,
            Err(ClientError::Unauthenticated("old token".to_owned())),
        );
        assert!(events.is_empty());
        assert_eq!(controller.phase(), &ProfilePhase::Ready);
        assert_eq!(
            controller.password_change_phase(),
            &PasswordChangePhase::Succeeded { first_set: false }
        );
        assert_eq!(controller.preferences(), &PreferencesPhase::NotLoaded);
    }

    #[test]
    fn password_first_set_is_only_allowed_for_a_passwordless_account() {
        let mut passwordless = user();
        passwordless.password_set = Some(false);
        passwordless.must_change_password = Some(false);
        let mut controller = ProfileController::new();
        controller.set_user(passwordless);
        let ticket = controller
            .begin_password_change("", "First-Pass1!", "First-Pass1!")
            .expect("a passwordless account may set its first password");
        let changed = credentials_updated(user());
        let events = controller.finish_password_change(ticket, Ok(changed.clone()));
        assert_eq!(events, vec![ProfileEvent::ProfileUpdated { user: changed }]);
        assert_eq!(
            controller.password_change_phase(),
            &PasswordChangePhase::Succeeded { first_set: true }
        );
        assert_eq!(controller.user().unwrap().password_set, Some(true));

        // A missing password_set flag means "password is set" per the AuthUser contract.
        let mut unknown = user();
        unknown.password_set = None;
        let mut controller = ProfileController::new();
        controller.set_user(unknown);
        assert!(
            controller
                .begin_password_change("", "First-Pass1!", "First-Pass1!")
                .is_none()
        );
        assert_eq!(
            controller.password_change_phase(),
            &PasswordChangePhase::Failed(PasswordChangeError::CurrentPasswordRequired)
        );
    }

    #[test]
    fn form_feedback_messages_are_localized_and_drop_server_text() {
        assert_eq!(
            name_update_message(Lang::EnUs, &NameUpdatePhase::Submitting),
            None
        );
        assert_eq!(
            name_update_message(Lang::EnUs, &NameUpdatePhase::Failed(NameUpdateError::Empty)),
            Some((false, "Display name cannot be empty.".to_owned()))
        );
        assert_eq!(
            name_update_message(Lang::ZhCn, &NameUpdatePhase::Succeeded),
            Some((true, "显示名已更新。".to_owned()))
        );
        assert_eq!(
            password_change_message(
                Lang::EnUs,
                &PasswordChangePhase::Failed(PasswordChangeError::WeakPassword(
                    PasswordPolicyIssue::MissingDigit
                ))
            )
            .map(|(_, message)| message),
            Some(text(Lang::EnUs, ProfileText::PasswordMissingDigit).to_owned())
        );
        assert_eq!(
            password_change_message(
                Lang::EnUs,
                &PasswordChangePhase::Succeeded { first_set: true }
            )
            .map(|(_, message)| message),
            Some(text(Lang::EnUs, ProfileText::PasswordSet).to_owned())
        );

        let server = ClientError::HttpStatus {
            status: 500,
            code: None,
            message: Some("secret-text".to_owned()),
        };
        let message = name_update_message(
            Lang::EnUs,
            &NameUpdatePhase::Failed(NameUpdateError::Client(ProfileError::from_client(&server))),
        )
        .map(|(_, message)| message)
        .expect("server failure has a message");
        assert_eq!(message, text(Lang::EnUs, ProfileText::ErrorServer));
        assert!(!message.contains("secret-text"));
    }

    #[test]
    fn profile_source_defaults_fail_closed_for_profile_and_password() {
        let source = FakeSource::new(user());
        let profile = block_on(source.update_profile("Ada New"));
        assert!(
            matches!(profile, Err(ClientError::Unsupported(_))),
            "unexpected profile result: {profile:?}"
        );
        let password = block_on(source.change_password("Old-Pass1!", "New-Pass2@"));
        assert!(
            matches!(password, Err(ClientError::Unsupported(_))),
            "unexpected password result: {password:?}"
        );
    }
}
