//! DSH 风格 Profile 页面（独立 GPUI 实体 + 纯状态控制器）。
//!
//! - 身份来自真实 `ChironClient::current_session()`（或调用方传入的真实 `AuthUser`）；
//! - 登出调用真实 `logout()`；失败后重新读取会话，按客户端真实本地状态决定是否结束；
//! - 偏好仅为 `get_preferences()` 的只读展示，不提供保存；
//! - 显示名更新与改密调用真实 `update_profile` / `change_password`；成功后刷新页面内的
//!   真实 `AuthUser`，并发出 `ProfileEvent::ProfileUpdated { user }` 供 Shell 同步当前用户
//!   与 Chat 用户缓存。
//! - 两步验证（TOTP）由真实网关端点提供：状态加载、setup、enable、一次性恢复码展示、
//!   口令复核后的重新生成与停用都在安全区完成；恢复码只在 enable/regenerate 响应后
//!   展示一次，关闭即丢弃，不缓存、不写日志。Windows Hello / API key 仍无客户端接口，
//!   页面继续明确标注且不提供控件。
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
    API_KEY_ALLOWED_SCOPES, API_KEY_DEFAULT_SCOPE, API_KEY_NAME_MAX_CHARS, ApiKey, AuthUser,
    ChangePasswordRequest, ChironClient, ClientError, CreatedApiKey, PROFILE_NAME_MAX_CHARS,
    TWO_FACTOR_ALREADY_ENABLED_CODE, TWO_FACTOR_INVALID_CODE, TWO_FACTOR_KEY_UNAVAILABLE_CODE,
    TWO_FACTOR_LOCAL_BOOTSTRAP_CODE, TWO_FACTOR_NOT_ENABLED_CODE, TWO_FACTOR_SETUP_REQUIRED_CODE,
    TWO_FACTOR_UNAVAILABLE_CODE, TransportErrorKind, TwoFactorRecoveryCodes, TwoFactorSetup,
    TwoFactorStatus, UpdateProfileRequest, UserPreferences, http_error_code,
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
use crate::pages::billing::format_utc_datetime;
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
/// 支持这些操作的 transport 才覆盖。故意没有偏好保存。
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
    /// 读取当前用户的两步验证状态；语义与 [`ChironClient::two_factor_status`] 一致。
    ///
    /// 默认实现声明不支持，避免测试替身或旧宿主被误认为支持 2FA。
    fn two_factor_status(&self) -> ProfileFuture<'_, Result<TwoFactorStatus, ClientError>> {
        Box::pin(async {
            Err(ClientError::Unsupported(
                "two-factor status is not supported by this profile source".to_owned(),
            ))
        })
    }
    /// 生成待启用的 TOTP 密钥与 otpauth URI（不会启用 2FA）。
    fn setup_two_factor(&self) -> ProfileFuture<'_, Result<TwoFactorSetup, ClientError>> {
        Box::pin(async {
            Err(ClientError::Unsupported(
                "two-factor setup is not supported by this profile source".to_owned(),
            ))
        })
    }
    /// 用 6 位 TOTP 启用 2FA；成功响应携带一次性明文恢复码。
    fn enable_two_factor<'a>(
        &'a self,
        code: &'a str,
    ) -> ProfileFuture<'a, Result<TwoFactorRecoveryCodes, ClientError>> {
        let _ = code;
        Box::pin(async {
            Err(ClientError::Unsupported(
                "enabling two-factor authentication is not supported by this profile source"
                    .to_owned(),
            ))
        })
    }
    /// 停用 2FA；有口令的账号必须提供当前口令，无口令账号传 `None`。
    fn disable_two_factor<'a>(
        &'a self,
        password: Option<&'a str>,
    ) -> ProfileFuture<'a, Result<TwoFactorStatus, ClientError>> {
        let _ = password;
        Box::pin(async {
            Err(ClientError::Unsupported(
                "disabling two-factor authentication is not supported by this profile source"
                    .to_owned(),
            ))
        })
    }
    /// 重新生成恢复码；有口令的账号必须提供当前口令，无口令账号传 `None`。
    fn regenerate_two_factor_recovery_codes<'a>(
        &'a self,
        password: Option<&'a str>,
    ) -> ProfileFuture<'a, Result<TwoFactorRecoveryCodes, ClientError>> {
        let _ = password;
        Box::pin(async {
            Err(ClientError::Unsupported(
                "regenerating two-factor recovery codes is not supported by this profile source"
                    .to_owned(),
            ))
        })
    }
    /// 读取当前用户的 API 密钥列表；语义与 [`ChironClient::list_api_keys`] 一致。
    fn list_api_keys(&self) -> ProfileFuture<'_, Result<Vec<ApiKey>, ClientError>> {
        Box::pin(async {
            Err(ClientError::Unsupported(
                "api key listing is not supported by this profile source".to_owned(),
            ))
        })
    }
    /// 创建 API 密钥；成功响应中的明文 key 只展示一次。
    fn create_api_key<'a>(
        &'a self,
        name: &'a str,
        scopes: &'a [String],
    ) -> ProfileFuture<'a, Result<CreatedApiKey, ClientError>> {
        let _ = (name, scopes);
        Box::pin(async {
            Err(ClientError::Unsupported(
                "api key creation is not supported by this profile source".to_owned(),
            ))
        })
    }
    /// 读取当前用户的一把 API 密钥的脱敏元数据。
    fn get_api_key<'a>(&'a self, id: &'a str) -> ProfileFuture<'a, Result<ApiKey, ClientError>> {
        let _ = id;
        Box::pin(async {
            Err(ClientError::Unsupported(
                "api key lookup is not supported by this profile source".to_owned(),
            ))
        })
    }
    /// 吊销当前用户的一把 API 密钥；成功只接受服务器回执。
    fn revoke_api_key<'a>(&'a self, id: &'a str) -> ProfileFuture<'a, Result<ApiKey, ClientError>> {
        let _ = id;
        Box::pin(async {
            Err(ClientError::Unsupported(
                "api key revocation is not supported by this profile source".to_owned(),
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

    fn two_factor_status(&self) -> ProfileFuture<'_, Result<TwoFactorStatus, ClientError>> {
        Box::pin(async move { self.client.two_factor_status().await })
    }

    fn setup_two_factor(&self) -> ProfileFuture<'_, Result<TwoFactorSetup, ClientError>> {
        Box::pin(async move { self.client.setup_two_factor().await })
    }

    fn enable_two_factor<'a>(
        &'a self,
        code: &'a str,
    ) -> ProfileFuture<'a, Result<TwoFactorRecoveryCodes, ClientError>> {
        Box::pin(async move { self.client.enable_two_factor(code).await })
    }

    fn disable_two_factor<'a>(
        &'a self,
        password: Option<&'a str>,
    ) -> ProfileFuture<'a, Result<TwoFactorStatus, ClientError>> {
        Box::pin(async move { self.client.disable_two_factor(password).await })
    }

    fn regenerate_two_factor_recovery_codes<'a>(
        &'a self,
        password: Option<&'a str>,
    ) -> ProfileFuture<'a, Result<TwoFactorRecoveryCodes, ClientError>> {
        Box::pin(async move {
            self.client
                .regenerate_two_factor_recovery_codes(password)
                .await
        })
    }

    fn list_api_keys(&self) -> ProfileFuture<'_, Result<Vec<ApiKey>, ClientError>> {
        Box::pin(async move { self.client.list_api_keys().await })
    }

    fn create_api_key<'a>(
        &'a self,
        name: &'a str,
        scopes: &'a [String],
    ) -> ProfileFuture<'a, Result<CreatedApiKey, ClientError>> {
        Box::pin(async move { self.client.create_api_key(name, scopes).await })
    }

    fn get_api_key<'a>(&'a self, id: &'a str) -> ProfileFuture<'a, Result<ApiKey, ClientError>> {
        Box::pin(async move { self.client.get_api_key(id).await })
    }

    fn revoke_api_key<'a>(&'a self, id: &'a str) -> ProfileFuture<'a, Result<ApiKey, ClientError>> {
        Box::pin(async move { self.client.revoke_api_key(id).await })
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

/// 两步验证状态的加载阶段。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TwoFactorStatusPhase {
    /// 尚未请求（身份就绪后自动开始一次）。
    NotLoaded,
    /// 正在调用 `two_factor_status`。
    Loading,
    /// 已拿到服务器返回的真实状态。
    Loaded(TwoFactorStatus),
    /// 读取失败（非 401）；可显式重试。
    Failed(ProfileError),
}

/// 进行中的两步验证动作。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TwoFactorOperation {
    /// 生成待启用的密钥。
    Setup,
    /// 提交 TOTP 启用。
    Enable,
    /// 重新生成恢复码。
    Regenerate,
    /// 停用 2FA。
    Disable,
}

/// 两步验证动作的稳定失败分类（不携带服务器消息、密码或验证码）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TwoFactorActionError {
    /// 本地校验或服务器 400 `two_factor_invalid`：验证码错误或已过期。
    InvalidCode,
    /// 服务器 409 `two_factor_already_enabled`。
    AlreadyEnabled,
    /// 服务器 409 `two_factor_not_enabled`。
    NotEnabled,
    /// 服务器 409 `two_factor_setup_required`。
    SetupRequired,
    /// 服务器 409 / 403 `local_bootstrap_two_factor_forbidden`。
    LocalBootstrapForbidden,
    /// 有口令账号本地未填写当前口令。
    CurrentPasswordRequired,
    /// 服务器 400 `invalid_current_password`。
    CurrentPasswordIncorrect,
    /// 服务器 429。
    RateLimited,
    /// 服务器 503 `two_factor_key_unavailable`。
    KeyUnavailable,
    /// 服务器 503 `two_factor_unavailable`。
    Unavailable,
    /// 服务器 403（例如 API 密钥不能管理 2FA）。
    Forbidden,
    /// 服务器 409（非上述稳定错误码）。
    Conflict,
    /// 会话缺失或失效；页面会同时切换到未认证状态。
    Unauthenticated,
    /// 其他错误；只保留脱敏后的类别与状态码。
    Client(ProfileError),
}

impl TwoFactorActionError {
    /// 把真实的客户端错误归类；丢弃服务器消息、密码与验证码文本。
    pub fn from_client(error: &ClientError) -> Self {
        let code = http_error_code(error);
        if let Some(code) = code {
            match code {
                TWO_FACTOR_INVALID_CODE => return Self::InvalidCode,
                TWO_FACTOR_ALREADY_ENABLED_CODE => return Self::AlreadyEnabled,
                TWO_FACTOR_NOT_ENABLED_CODE => return Self::NotEnabled,
                TWO_FACTOR_SETUP_REQUIRED_CODE => return Self::SetupRequired,
                TWO_FACTOR_LOCAL_BOOTSTRAP_CODE => return Self::LocalBootstrapForbidden,
                "invalid_current_password" => return Self::CurrentPasswordIncorrect,
                TWO_FACTOR_KEY_UNAVAILABLE_CODE => return Self::KeyUnavailable,
                TWO_FACTOR_UNAVAILABLE_CODE => return Self::Unavailable,
                _ => {}
            }
        }
        match error {
            ClientError::Unauthenticated(_) => Self::Unauthenticated,
            ClientError::HttpStatus { status, .. } => match status {
                401 => Self::Unauthenticated,
                403 => Self::Forbidden,
                409 => Self::Conflict,
                429 => Self::RateLimited,
                _ => Self::Client(ProfileError::from_client(error)),
            },
            other => Self::Client(ProfileError::from_client(other)),
        }
    }
}

/// API 密钥列表的加载阶段。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApiKeysPhase {
    /// 尚未请求（身份就绪后自动开始一次）。
    NotLoaded,
    /// 正在调用 `list_api_keys`。
    Loading,
    /// 已拿到服务器返回的脱敏元数据列表。
    Loaded(Vec<ApiKey>),
    /// 读取失败（非 401）；可显式重试。
    Failed(ApiKeyActionError),
}

/// 进行中的 API 密钥写操作。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApiKeyOperation {
    /// 创建一把新密钥。
    Create,
    /// 吊销一把已有密钥。
    Revoke,
}

/// API 密钥操作的稳定失败分类（不携带服务器原文或明文 key）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApiKeyActionError {
    /// 本地校验：名称为空。
    NameRequired,
    /// 本地校验：名称超过 128 个字符。
    NameTooLong,
    /// 本地校验：至少选择一个 scope。
    ScopesRequired,
    /// 本地校验：包含白名单之外的 scope。
    InvalidScope,
    /// 服务器 400。
    BadRequest,
    /// 服务器 403（例如使用 API Key 访问管理端点）。
    Forbidden,
    /// 服务器 404（不存在、不属于当前用户或已吊销）。
    NotFound,
    /// 服务器 409。
    Conflict,
    /// 服务器 429。
    RateLimited,
    /// 服务器 503。
    ServiceUnavailable,
    /// 会话缺失或失效；页面会同时切换到未认证状态。
    Unauthenticated,
    /// 其他错误；只保留脱敏后的类别与状态码。
    Client(ProfileError),
}

impl ApiKeyActionError {
    /// 把真实客户端错误归类；丢弃服务器消息与任何凭据文本。
    pub fn from_client(error: &ClientError) -> Self {
        match error {
            ClientError::Unauthenticated(_) => Self::Unauthenticated,
            ClientError::HttpStatus { status, .. } => match status {
                400 => Self::BadRequest,
                401 => Self::Unauthenticated,
                403 => Self::Forbidden,
                404 => Self::NotFound,
                409 => Self::Conflict,
                429 => Self::RateLimited,
                503 => Self::ServiceUnavailable,
                _ => Self::Client(ProfileError::from_client(error)),
            },
            other => Self::Client(ProfileError::from_client(other)),
        }
    }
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
    TwoFactorLoad,
    ApiKeysLoad,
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
    TwoFactorSetup,
    TwoFactorEnable,
    TwoFactorRegenerate,
    TwoFactorDisable,
    ApiKeyCreate,
    ApiKeyRevoke,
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
    two_factor_status: TwoFactorStatusPhase,
    two_factor_setup: Option<TwoFactorSetup>,
    two_factor_pending: Option<TwoFactorOperation>,
    two_factor_error: Option<TwoFactorActionError>,
    two_factor_recovery: Option<Vec<String>>,
    api_keys: ApiKeysPhase,
    api_key_pending: Option<ApiKeyOperation>,
    api_key_error: Option<ApiKeyActionError>,
    created_api_key: Option<CreatedApiKey>,
    api_key_scope_selection: [bool; 3],
    api_key_revoke_confirm: Option<String>,
    api_key_revoke_target: Option<String>,
    api_key_refresh_required: bool,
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
            two_factor_status: TwoFactorStatusPhase::NotLoaded,
            two_factor_setup: None,
            two_factor_pending: None,
            two_factor_error: None,
            two_factor_recovery: None,
            api_keys: ApiKeysPhase::NotLoaded,
            api_key_pending: None,
            api_key_error: None,
            created_api_key: None,
            api_key_scope_selection: default_api_key_scope_selection(),
            api_key_revoke_confirm: None,
            api_key_revoke_target: None,
            api_key_refresh_required: false,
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

    /// 两步验证状态的加载阶段。
    pub fn two_factor_status_phase(&self) -> &TwoFactorStatusPhase {
        &self.two_factor_status
    }

    /// 当前待启用的设置材料（仅 setup 成功后、enable 成功前存在）。
    pub fn two_factor_setup(&self) -> Option<&TwoFactorSetup> {
        self.two_factor_setup.as_ref()
    }

    /// 正在进行的两步验证动作。
    pub fn two_factor_pending(&self) -> Option<TwoFactorOperation> {
        self.two_factor_pending
    }

    /// 最近一次两步验证动作的失败分类（输入变化或新动作开始时清除）。
    pub fn two_factor_action_error(&self) -> Option<&TwoFactorActionError> {
        self.two_factor_error.as_ref()
    }

    /// 由 enable / regenerate 返回的一次性明文恢复码；关闭后不再存在。
    pub fn two_factor_recovery_codes(&self) -> Option<&[String]> {
        self.two_factor_recovery.as_deref()
    }

    /// 是否有两步验证动作在途。
    pub fn two_factor_busy(&self) -> bool {
        self.two_factor_pending.is_some()
    }

    /// API 密钥列表的加载阶段。
    pub fn api_keys_phase(&self) -> &ApiKeysPhase {
        &self.api_keys
    }

    /// 正在进行的 API 密钥写操作。
    pub fn api_key_pending(&self) -> Option<ApiKeyOperation> {
        self.api_key_pending
    }

    /// 最近一次 API 密钥操作的失败分类（新操作开始时清除）。
    pub fn api_key_action_error(&self) -> Option<&ApiKeyActionError> {
        self.api_key_error.as_ref()
    }

    /// 当前仅应展示一次的创建结果（含明文 key）；关闭、刷新或新操作后为空。
    pub fn api_key_created(&self) -> Option<&CreatedApiKey> {
        self.created_api_key.as_ref()
    }

    /// 创建表单的三个 scope 勾选状态，顺序与 [`API_KEY_ALLOWED_SCOPES`] 一致。
    pub fn api_key_scope_selection(&self) -> [bool; 3] {
        self.api_key_scope_selection
    }

    /// 当前勾选 scopes（按网关白名单顺序）。
    pub fn selected_api_key_scopes(&self) -> Vec<String> {
        API_KEY_ALLOWED_SCOPES
            .iter()
            .enumerate()
            .filter(|(index, _)| self.api_key_scope_selection[*index])
            .map(|(_, scope)| (*scope).to_owned())
            .collect()
    }

    /// 已请求但尚未确认吊销的 key id。
    pub fn api_key_revoke_confirm(&self) -> Option<&str> {
        self.api_key_revoke_confirm.as_deref()
    }

    /// 正在吊销请求中的 key id。
    pub fn api_key_revoke_target(&self) -> Option<&str> {
        self.api_key_revoke_target.as_deref()
    }

    /// 是否有 API 密钥写操作在途。
    pub fn api_key_busy(&self) -> bool {
        self.api_key_pending.is_some()
    }

    /// 调用方提供的复制回调；只有在一次性密钥仍被展示时才调用，并传入完整明文。
    ///
    /// 返回是否确实执行了复制回调。页面用它写入剪贴板，测试用它断言调用而不触碰系统剪贴板。
    pub fn copy_created_api_key<F>(&self, copy: F) -> bool
    where
        F: FnOnce(&str),
    {
        let Some(created) = &self.created_api_key else {
            return false;
        };
        copy(&created.key);
        true
    }

    /// 吊销回执成功后，页面应重新读取列表以取得服务器的完整最新状态。
    pub fn take_api_key_refresh_request(&mut self) -> bool {
        std::mem::take(&mut self.api_key_refresh_required)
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
            || self.two_factor_pending.is_some()
            || self.api_key_pending.is_some()
    }

    fn invalidate_forms(&mut self) {
        self.form_generation = self.form_generation.wrapping_add(1);
        self.name_update = NameUpdatePhase::Idle;
        self.password_change = PasswordChangePhase::Idle;
        self.two_factor_status = TwoFactorStatusPhase::NotLoaded;
        self.two_factor_setup = None;
        self.two_factor_pending = None;
        self.two_factor_error = None;
        self.two_factor_recovery = None;
        self.api_keys = ApiKeysPhase::NotLoaded;
        self.api_key_pending = None;
        self.api_key_error = None;
        self.created_api_key = None;
        self.api_key_scope_selection = default_api_key_scope_selection();
        self.api_key_revoke_confirm = None;
        self.api_key_revoke_target = None;
        self.api_key_refresh_required = false;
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
                if matches!(self.two_factor_status, TwoFactorStatusPhase::Loading) {
                    // 旧令牌下发出的 2FA 状态响应不再可信；重新读取会使用当前令牌。
                    self.two_factor_status = TwoFactorStatusPhase::NotLoaded;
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

    /// 开始读取两步验证状态；仅在 Ready 且没有其他账号写操作/2FA 动作时允许。
    ///
    /// 重新读取会丢弃旧的待启用密钥和尚未关闭的一次性恢复码显示，避免把旧材料当成
    /// 当前状态。读取结果本身不包含密钥或恢复码。
    pub fn begin_two_factor_load(&mut self) -> Option<ProfileTicket> {
        if self.phase != ProfilePhase::Ready || self.logout_pending() || self.forms_submitting() {
            return None;
        }
        self.two_factor_status = TwoFactorStatusPhase::Loading;
        self.two_factor_setup = None;
        self.two_factor_error = None;
        self.two_factor_recovery = None;
        Some(ProfileTicket {
            session: self.session_generation,
            logout: self.logout_generation,
            kind: ProfileTicketKind::TwoFactorLoad,
        })
    }

    /// 应用 `two_factor_status` 的结果。
    ///
    /// 401 会把整个页面切换到未认证并发出事件；其他失败只标记安全区，身份保持可用，
    /// 可显式重试。过期票据被忽略。
    pub fn finish_two_factor_load(
        &mut self,
        ticket: ProfileTicket,
        result: Result<TwoFactorStatus, ClientError>,
    ) -> Vec<ProfileEvent> {
        if ticket.kind != ProfileTicketKind::TwoFactorLoad
            || ticket.session != self.session_generation
            || self.phase != ProfilePhase::Ready
            || self.two_factor_status != TwoFactorStatusPhase::Loading
            || self.logout_pending()
        {
            return Vec::new();
        }
        match result {
            Ok(status) => {
                self.two_factor_status = TwoFactorStatusPhase::Loaded(status);
                Vec::new()
            }
            Err(error) => {
                let error = ProfileError::from_client(&error);
                if error.is_unauthenticated() {
                    self.fail_unauthenticated()
                } else {
                    self.two_factor_status = TwoFactorStatusPhase::Failed(error);
                    Vec::new()
                }
            }
        }
    }

    /// 开始生成待启用的 TOTP 密钥（`setup_two_factor`）；仅已加载且未启用时允许。
    pub fn begin_two_factor_setup(&mut self) -> Option<ProfileFormTicket> {
        if self.phase != ProfilePhase::Ready || self.logout_pending() || self.forms_submitting() {
            return None;
        }
        if !matches!(
            &self.two_factor_status,
            TwoFactorStatusPhase::Loaded(status) if !status.enabled
        ) {
            return None;
        }
        self.form_generation = self.form_generation.wrapping_add(1);
        self.two_factor_pending = Some(TwoFactorOperation::Setup);
        self.two_factor_setup = None;
        self.two_factor_error = None;
        self.two_factor_recovery = None;
        Some(ProfileFormTicket {
            form: self.form_generation,
            kind: ProfileFormTicketKind::TwoFactorSetup,
        })
    }

    /// 应用 setup 结果：成功后展示服务器返回的密钥与 URI（仍未启用）。
    pub fn finish_two_factor_setup(
        &mut self,
        ticket: ProfileFormTicket,
        result: Result<TwoFactorSetup, ClientError>,
    ) -> Vec<ProfileEvent> {
        if ticket.kind != ProfileFormTicketKind::TwoFactorSetup
            || ticket.form != self.form_generation
            || self.two_factor_pending != Some(TwoFactorOperation::Setup)
        {
            return Vec::new();
        }
        self.two_factor_pending = None;
        match result {
            Ok(setup) => {
                self.two_factor_setup = Some(setup);
                self.two_factor_error = None;
                Vec::new()
            }
            Err(error) => {
                if matches!(
                    TwoFactorActionError::from_client(&error),
                    TwoFactorActionError::Unauthenticated
                ) {
                    return self.fail_unauthenticated();
                }
                self.two_factor_error = Some(TwoFactorActionError::from_client(&error));
                Vec::new()
            }
        }
    }

    /// 开始用 6 位 TOTP 启用 2FA；必须在 setup 成功之后。
    ///
    /// 非 6 位数字会在本地失败并写入 [`TwoFactorActionError::InvalidCode`]，不发送请求。
    pub fn begin_two_factor_enable(&mut self, code: &str) -> Option<ProfileFormTicket> {
        if self.phase != ProfilePhase::Ready || self.logout_pending() || self.forms_submitting() {
            return None;
        }
        if !matches!(
            &self.two_factor_status,
            TwoFactorStatusPhase::Loaded(status) if !status.enabled
        ) {
            return None;
        }
        if self.two_factor_setup.is_none() {
            self.two_factor_error = Some(TwoFactorActionError::SetupRequired);
            return None;
        }
        let code = code.trim();
        if code.len() != 6 || !code.bytes().all(|byte| byte.is_ascii_digit()) {
            self.two_factor_error = Some(TwoFactorActionError::InvalidCode);
            return None;
        }
        self.form_generation = self.form_generation.wrapping_add(1);
        self.two_factor_pending = Some(TwoFactorOperation::Enable);
        self.two_factor_error = None;
        self.two_factor_recovery = None;
        Some(ProfileFormTicket {
            form: self.form_generation,
            kind: ProfileFormTicketKind::TwoFactorEnable,
        })
    }

    /// 应用 enable 结果：成功时 2FA 才被视为已启用，并保留本次响应的一次性恢复码。
    ///
    /// 失败不改变"未启用"状态，保留待启用密钥以便重试；409 `setup_required` 或
    /// `already_enabled` 会丢弃已失效的本地 setup，要求重新开始或刷新。
    pub fn finish_two_factor_enable(
        &mut self,
        ticket: ProfileFormTicket,
        result: Result<TwoFactorRecoveryCodes, ClientError>,
    ) -> Vec<ProfileEvent> {
        if ticket.kind != ProfileFormTicketKind::TwoFactorEnable
            || ticket.form != self.form_generation
            || self.two_factor_pending != Some(TwoFactorOperation::Enable)
        {
            return Vec::new();
        }
        self.two_factor_pending = None;
        match result {
            Ok(codes) => {
                self.record_recovery_codes(codes);
                Vec::new()
            }
            Err(error) => {
                let error = TwoFactorActionError::from_client(&error);
                match error {
                    TwoFactorActionError::Unauthenticated => self.fail_unauthenticated(),
                    TwoFactorActionError::SetupRequired | TwoFactorActionError::AlreadyEnabled => {
                        self.two_factor_setup = None;
                        self.two_factor_error = Some(error);
                        Vec::new()
                    }
                    error => {
                        self.two_factor_error = Some(error);
                        Vec::new()
                    }
                }
            }
        }
    }

    /// 开始重新生成恢复码；有口令账号必须先在本地提供当前口令。
    pub fn begin_two_factor_regenerate(&mut self, password: &str) -> Option<ProfileFormTicket> {
        if self.phase != ProfilePhase::Ready || self.logout_pending() || self.forms_submitting() {
            return None;
        }
        if !matches!(
            &self.two_factor_status,
            TwoFactorStatusPhase::Loaded(status) if status.enabled
        ) {
            return None;
        }
        if self.current_password_required() && password.is_empty() {
            self.two_factor_error = Some(TwoFactorActionError::CurrentPasswordRequired);
            return None;
        }
        self.form_generation = self.form_generation.wrapping_add(1);
        self.two_factor_pending = Some(TwoFactorOperation::Regenerate);
        self.two_factor_error = None;
        // 旧的一次性恢复码显示在发起新动作时立即丢弃；成功响应会带来新的一组。
        self.two_factor_recovery = None;
        Some(ProfileFormTicket {
            form: self.form_generation,
            kind: ProfileFormTicketKind::TwoFactorRegenerate,
        })
    }

    /// 应用 regenerate 结果：成功时旧恢复码已由服务器作废，新的一组只在此处交给界面。
    pub fn finish_two_factor_regenerate(
        &mut self,
        ticket: ProfileFormTicket,
        result: Result<TwoFactorRecoveryCodes, ClientError>,
    ) -> Vec<ProfileEvent> {
        if ticket.kind != ProfileFormTicketKind::TwoFactorRegenerate
            || ticket.form != self.form_generation
            || self.two_factor_pending != Some(TwoFactorOperation::Regenerate)
        {
            return Vec::new();
        }
        self.two_factor_pending = None;
        match result {
            Ok(codes) => {
                self.record_recovery_codes(codes);
                Vec::new()
            }
            Err(error) => {
                if matches!(
                    TwoFactorActionError::from_client(&error),
                    TwoFactorActionError::Unauthenticated
                ) {
                    return self.fail_unauthenticated();
                }
                self.two_factor_error = Some(TwoFactorActionError::from_client(&error));
                Vec::new()
            }
        }
    }

    /// 开始停用 2FA；有口令账号必须先在本地提供当前口令。
    pub fn begin_two_factor_disable(&mut self, password: &str) -> Option<ProfileFormTicket> {
        if self.phase != ProfilePhase::Ready || self.logout_pending() || self.forms_submitting() {
            return None;
        }
        if !matches!(
            &self.two_factor_status,
            TwoFactorStatusPhase::Loaded(status) if status.enabled
        ) {
            return None;
        }
        if self.current_password_required() && password.is_empty() {
            self.two_factor_error = Some(TwoFactorActionError::CurrentPasswordRequired);
            return None;
        }
        self.form_generation = self.form_generation.wrapping_add(1);
        self.two_factor_pending = Some(TwoFactorOperation::Disable);
        self.two_factor_error = None;
        self.two_factor_recovery = None;
        Some(ProfileFormTicket {
            form: self.form_generation,
            kind: ProfileFormTicketKind::TwoFactorDisable,
        })
    }

    /// 应用停用结果：成功时采用服务器返回的停用状态并丢弃所有恢复码显示。
    pub fn finish_two_factor_disable(
        &mut self,
        ticket: ProfileFormTicket,
        result: Result<TwoFactorStatus, ClientError>,
    ) -> Vec<ProfileEvent> {
        if ticket.kind != ProfileFormTicketKind::TwoFactorDisable
            || ticket.form != self.form_generation
            || self.two_factor_pending != Some(TwoFactorOperation::Disable)
        {
            return Vec::new();
        }
        self.two_factor_pending = None;
        match result {
            Ok(status) => {
                self.two_factor_status = TwoFactorStatusPhase::Loaded(status);
                self.two_factor_setup = None;
                self.two_factor_recovery = None;
                self.two_factor_error = None;
                Vec::new()
            }
            Err(error) => {
                if matches!(
                    TwoFactorActionError::from_client(&error),
                    TwoFactorActionError::Unauthenticated
                ) {
                    return self.fail_unauthenticated();
                }
                self.two_factor_error = Some(TwoFactorActionError::from_client(&error));
                Vec::new()
            }
        }
    }

    /// 关闭一次性恢复码显示；返回是否确实有恢复码被丢弃。
    pub fn dismiss_two_factor_recovery_codes(&mut self) -> bool {
        self.two_factor_recovery.take().is_some()
    }

    /// 输入变化时清除两步验证动作失败反馈；返回是否发生变化。
    pub fn clear_two_factor_action_error(&mut self) -> bool {
        self.two_factor_error.take().is_some()
    }

    /// 开始读取 API 密钥列表；重新读取会丢弃尚未关闭的一次性明文 key。
    pub fn begin_api_keys_load(&mut self) -> Option<ProfileTicket> {
        if self.phase != ProfilePhase::Ready
            || self.logout_pending()
            || self.forms_submitting()
            || self.api_keys == ApiKeysPhase::Loading
        {
            return None;
        }
        self.api_keys = ApiKeysPhase::Loading;
        self.api_key_error = None;
        self.created_api_key = None;
        self.api_key_revoke_confirm = None;
        self.api_key_revoke_target = None;
        self.api_key_refresh_required = false;
        Some(ProfileTicket {
            session: self.session_generation,
            logout: self.logout_generation,
            kind: ProfileTicketKind::ApiKeysLoad,
        })
    }

    /// 应用 `list_api_keys` 的结果；401 结束整个页面会话，其余失败可重试。
    pub fn finish_api_keys_load(
        &mut self,
        ticket: ProfileTicket,
        result: Result<Vec<ApiKey>, ClientError>,
    ) -> Vec<ProfileEvent> {
        if ticket.kind != ProfileTicketKind::ApiKeysLoad
            || ticket.session != self.session_generation
            || self.phase != ProfilePhase::Ready
            || self.api_keys != ApiKeysPhase::Loading
            || self.logout_pending()
        {
            return Vec::new();
        }
        match result {
            Ok(keys) => {
                self.api_keys = ApiKeysPhase::Loaded(keys);
                self.api_key_error = None;
                Vec::new()
            }
            Err(error) => {
                let error = ApiKeyActionError::from_client(&error);
                if error == ApiKeyActionError::Unauthenticated {
                    self.fail_unauthenticated()
                } else {
                    self.api_keys = ApiKeysPhase::Failed(error);
                    Vec::new()
                }
            }
        }
    }

    /// 在创建表单中切换一个白名单 scope；忙碌或未知 scope 时返回 `false`。
    pub fn toggle_api_key_scope(&mut self, scope: &str) -> bool {
        if self.phase != ProfilePhase::Ready || self.logout_pending() || self.forms_submitting() {
            return false;
        }
        let Some(index) = API_KEY_ALLOWED_SCOPES
            .iter()
            .position(|allowed| *allowed == scope)
        else {
            return false;
        };
        self.api_key_scope_selection[index] = !self.api_key_scope_selection[index];
        self.api_key_error = None;
        self.created_api_key = None;
        true
    }

    /// 关闭/丢弃一次性明文 key；返回是否确实丢弃了一个已展示的 key。
    pub fn dismiss_created_api_key(&mut self) -> bool {
        self.created_api_key.take().is_some()
    }

    /// 清除上一次 API 密钥操作失败反馈；返回是否发生变化。
    pub fn clear_api_key_action_error(&mut self) -> bool {
        self.api_key_error.take().is_some()
    }

    /// 开始创建 API 密钥；要求列表已成功加载且没有其他账号写操作。
    ///
    /// 本地校验失败会写入 [`ApiKeyActionError`] 且不发请求。任何新创建尝试都会先丢弃
    /// 上一次尚未关闭的一次性明文 key。
    pub fn begin_api_key_create(
        &mut self,
        raw_name: &str,
        scopes: &[String],
    ) -> Option<ProfileFormTicket> {
        if self.phase != ProfilePhase::Ready
            || self.logout_pending()
            || self.forms_submitting()
            || !matches!(self.api_keys, ApiKeysPhase::Loaded(_))
        {
            return None;
        }
        self.created_api_key = None;
        self.api_key_revoke_confirm = None;
        self.api_key_revoke_target = None;
        if let Err(error) = normalize_api_key_name_input(raw_name) {
            self.api_key_error = Some(error);
            return None;
        }
        if let Err(error) = normalize_api_key_scopes_input(scopes) {
            self.api_key_error = Some(error);
            return None;
        }
        self.form_generation = self.form_generation.wrapping_add(1);
        self.api_key_pending = Some(ApiKeyOperation::Create);
        self.api_key_error = None;
        Some(ProfileFormTicket {
            form: self.form_generation,
            kind: ProfileFormTicketKind::ApiKeyCreate,
        })
    }

    /// 应用 `create_api_key` 的结果；成功后保留元数据与一次性明文供界面展示。
    pub fn finish_api_key_create(
        &mut self,
        ticket: ProfileFormTicket,
        result: Result<CreatedApiKey, ClientError>,
    ) -> Vec<ProfileEvent> {
        if ticket.kind != ProfileFormTicketKind::ApiKeyCreate
            || ticket.form != self.form_generation
            || self.api_key_pending != Some(ApiKeyOperation::Create)
        {
            return Vec::new();
        }
        self.api_key_pending = None;
        match result {
            Ok(created) => {
                if !displayable_created_api_key(&created) {
                    self.api_key_error = Some(ApiKeyActionError::Client(ProfileError {
                        kind: ProfileErrorKind::InvalidResponse,
                        status: None,
                    }));
                    return Vec::new();
                }
                let metadata = created.api_key.clone();
                if let ApiKeysPhase::Loaded(keys) = &mut self.api_keys {
                    keys.retain(|key| key.id != metadata.id);
                    keys.insert(0, metadata);
                }
                self.api_key_scope_selection = default_api_key_scope_selection();
                self.created_api_key = Some(created);
                self.api_key_error = None;
                self.api_key_revoke_confirm = None;
                Vec::new()
            }
            Err(error) => {
                let error = ApiKeyActionError::from_client(&error);
                if error == ApiKeyActionError::Unauthenticated {
                    self.fail_unauthenticated()
                } else {
                    self.api_key_error = Some(error);
                    Vec::new()
                }
            }
        }
    }

    /// 第一次点击“吊销”：只进入待确认状态，不发送请求，同时丢弃一次性明文。
    pub fn request_api_key_revoke(&mut self, id: &str) -> bool {
        if self.phase != ProfilePhase::Ready || self.logout_pending() || self.forms_submitting() {
            return false;
        }
        let Some(keys) = (match &self.api_keys {
            ApiKeysPhase::Loaded(keys) => Some(keys),
            _ => None,
        }) else {
            return false;
        };
        if !keys.iter().any(|key| key.id == id && !key.revoked) {
            return false;
        }
        if self.api_key_revoke_confirm.as_deref() == Some(id) {
            return false;
        }
        self.created_api_key = None;
        self.api_key_error = None;
        self.api_key_revoke_confirm = Some(id.to_owned());
        true
    }

    /// 取消尚未确认的吊销；请求在途时不可取消。
    pub fn cancel_api_key_revoke(&mut self) -> bool {
        if self.api_key_pending.is_some() {
            return false;
        }
        self.api_key_revoke_confirm.take().is_some()
    }

    /// 第二次确认后开始吊销请求；没有待确认 id 或忙碌时返回 `None`。
    pub fn begin_api_key_revoke(&mut self) -> Option<ProfileFormTicket> {
        if self.phase != ProfilePhase::Ready || self.logout_pending() || self.forms_submitting() {
            return None;
        }
        let id = self.api_key_revoke_confirm.clone()?;
        let active = match &self.api_keys {
            ApiKeysPhase::Loaded(keys) => keys.iter().any(|key| key.id == id && !key.revoked),
            _ => false,
        };
        if !active {
            return None;
        }
        self.form_generation = self.form_generation.wrapping_add(1);
        self.created_api_key = None;
        self.api_key_pending = Some(ApiKeyOperation::Revoke);
        self.api_key_revoke_target = Some(id);
        self.api_key_error = None;
        Some(ProfileFormTicket {
            form: self.form_generation,
            kind: ProfileFormTicketKind::ApiKeyRevoke,
        })
    }

    /// 应用吊销结果；只有匹配目标且带 `revokedAt` 的服务器回执才会更新列表。
    ///
    /// 成功时列表项被服务器回执替换（包含已吊销标记与时间），并请求页面再刷新一次列表。
    /// 失败不乐观修改列表；401 会结束整个页面会话。
    pub fn finish_api_key_revoke(
        &mut self,
        ticket: ProfileFormTicket,
        result: Result<ApiKey, ClientError>,
    ) -> Vec<ProfileEvent> {
        if ticket.kind != ProfileFormTicketKind::ApiKeyRevoke
            || ticket.form != self.form_generation
            || self.api_key_pending != Some(ApiKeyOperation::Revoke)
        {
            return Vec::new();
        }
        self.api_key_pending = None;
        let target = self.api_key_revoke_target.take().unwrap_or_default();
        match result {
            Ok(receipt) => {
                let valid = receipt.id == target && receipt.revoked && receipt.revoked_at.is_some();
                let target_index = match &self.api_keys {
                    ApiKeysPhase::Loaded(keys) => keys.iter().position(|key| key.id == target),
                    _ => None,
                };
                let Some(index) = target_index else {
                    self.api_key_error = Some(ApiKeyActionError::Client(ProfileError {
                        kind: ProfileErrorKind::InvalidResponse,
                        status: None,
                    }));
                    return Vec::new();
                };
                if !valid {
                    self.api_key_error = Some(ApiKeyActionError::Client(ProfileError {
                        kind: ProfileErrorKind::InvalidResponse,
                        status: None,
                    }));
                    return Vec::new();
                }
                if let ApiKeysPhase::Loaded(keys) = &mut self.api_keys {
                    keys[index] = receipt;
                }
                self.api_key_revoke_confirm = None;
                self.api_key_error = None;
                self.api_key_refresh_required = true;
                Vec::new()
            }
            Err(error) => {
                let error = ApiKeyActionError::from_client(&error);
                if error == ApiKeyActionError::Unauthenticated {
                    self.fail_unauthenticated()
                } else {
                    self.api_key_error = Some(error);
                    Vec::new()
                }
            }
        }
    }

    fn current_password_required(&self) -> bool {
        self.user
            .as_ref()
            .and_then(|user| user.password_set)
            .unwrap_or(true)
    }

    fn record_recovery_codes(&mut self, codes: TwoFactorRecoveryCodes) {
        let (enabled_at, key_available) = match &self.two_factor_status {
            TwoFactorStatusPhase::Loaded(status) => (status.enabled_at, status.key_available),
            _ => (None, false),
        };
        self.two_factor_status = TwoFactorStatusPhase::Loaded(TwoFactorStatus {
            enabled: true,
            pending: false,
            recovery_codes_left: codes.recovery_codes_left,
            enabled_at,
            key_available,
        });
        self.two_factor_setup = None;
        self.two_factor_error = None;
        self.two_factor_recovery = Some(codes.recovery_codes);
    }

    fn fail_unauthenticated(&mut self) -> Vec<ProfileEvent> {
        self.phase = ProfilePhase::Unauthenticated;
        self.user = None;
        self.preferences = PreferencesPhase::NotLoaded;
        self.logout = LogoutPhase::Idle;
        self.logout_reason = None;
        self.invalidate_forms();
        vec![ProfileEvent::Unauthenticated]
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
        "两步验证与 API 密钥均由服务器真实提供；Windows Hello 仍没有客户端接口。API 密钥管理仅接受交互式登录会话，API Key 本身不能管理密钥。",
        "Two-factor authentication and API keys are provided by the server. Windows Hello still has no client interface. API key management accepts only interactive sessions; API keys themselves cannot manage keys.",
        "توفّر المصادقة الثنائية ومفاتيح API من الخادم. ما زالت Windows Hello بلا واجهة في العميل. تتطلب إدارة مفاتيح API جلسات تفاعلية فقط، ولا تستطيع مفاتيح API إدارة المفاتيح."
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
    TwoFactor => ("两步验证（2FA）", "Two-factor authentication (2FA)", "المصادقة الثنائية (2FA)"),
    TwoFactorDescription => (
        "使用身份验证器应用生成的一次性验证码保护登录。设置密钥和恢复码只在当前页面显示。",
        "Protect sign-in with one-time codes from an authenticator app. The setup secret and recovery codes are only shown on this page.",
        "احمِ تسجيل الدخول برموز مؤقتة من تطبيق مصادقة. يُعرض مفتاح الإعداد ورموز الاستعادة في هذه الصفحة فقط."
    ),
    TwoFactorLoading => (
        "正在加载两步验证状态…",
        "Loading two-factor status...",
        "جارٍ تحميل حالة المصادقة الثنائية..."
    ),
    TwoFactorLoadFailed => (
        "无法读取两步验证状态。",
        "Could not load the two-factor status.",
        "تعذّر تحميل حالة المصادقة الثنائية."
    ),
    TwoFactorEnabled => ("已启用", "Enabled", "مفعّلة"),
    TwoFactorDisabled => ("未启用", "Not enabled", "غير مفعّلة"),
    TwoFactorPending => ("设置待完成", "Setup pending", "الإعداد معلّق"),
    TwoFactorStatusLabel => ("当前状态", "Current status", "الحالة الحالية"),
    TwoFactorRemainingLabel => ("剩余恢复码", "Recovery codes left", "رموز الاستعادة المتبقية"),
    TwoFactorRefresh => ("刷新状态", "Refresh status", "تحديث الحالة"),
    TwoFactorStartSetup => ("开始设置", "Start setup", "بدء الإعداد"),
    TwoFactorRestartSetup => ("重新生成设置密钥", "Generate a new setup secret", "إنشاء مفتاح إعداد جديد"),
    TwoFactorSetupSubmitting => (
        "正在生成设置密钥…",
        "Generating setup secret...",
        "جارٍ إنشاء مفتاح الإعداد..."
    ),
    TwoFactorPendingHint => (
        "此账号已有待启用的设置，但服务器不会再次返回旧密钥。重新开始设置会生成新密钥，旧的待启用设置随即失效。",
        "This account has a pending setup, but the server will not return the old secret again. Starting setup again generates a new secret and invalidates the pending one.",
        "لهذا الحساب إعداد معلّق، لكن الخادم لن يعيد إرسال المفتاح القديم. بدء الإعداد مجددًا ينشئ مفتاحًا جديدًا ويُبطل الإعداد المعلّق."
    ),
    TwoFactorSetupTitle => ("1. 添加到身份验证器", "1. Add to your authenticator", "1. أضفها إلى تطبيق المصادقة"),
    TwoFactorSetupDescription => (
        "在身份验证器中手动输入下面的密钥，或导入 otpauth URI。请勿向他人分享该密钥。",
        "Enter the secret below in your authenticator app, or import the otpauth URI. Do not share this secret.",
        "أدخل المفتاح أدناه في تطبيق المصادقة، أو استورد عنوان otpauth URI. لا تشارك هذا المفتاح."
    ),
    TwoFactorSecretLabel => ("设置密钥", "Setup secret", "مفتاح الإعداد"),
    TwoFactorUriLabel => ("otpauth URI", "otpauth URI", "عنوان otpauth URI"),
    TwoFactorCopy => ("复制", "Copy", "نسخ"),
    TwoFactorCopyHint => (
        "密钥和 URI 不会自动复制，也不会保存到本机。复制操作只在你点击按钮时发生。",
        "The secret and URI are not copied automatically and are not saved on this device. Copying only happens when you press the button.",
        "لا يُنسخ المفتاح والعنوان تلقائيًا ولا يُحفظان على هذا الجهاز. يحدث النسخ فقط عند الضغط على الزر."
    ),
    TwoFactorEnableTitle => ("2. 输入验证码以启用", "2. Enter a code to enable", "2. أدخل رمزًا للتفعيل"),
    TwoFactorCodeLabel => ("6 位验证码", "6-digit code", "رمز من 6 أرقام"),
    TwoFactorCodePlaceholder => (
        "身份验证器中的 6 位数字",
        "6 digits from your authenticator",
        "6 أرقام من تطبيق المصادقة"
    ),
    TwoFactorEnable => ("启用两步验证", "Enable two-factor authentication", "تفعيل المصادقة الثنائية"),
    TwoFactorEnabling => ("正在启用…", "Enabling...", "جارٍ التفعيل..."),
    TwoFactorRecoveryTitle => ("恢复码", "Recovery codes", "رموز الاستعادة"),
    TwoFactorRecoveryWarning => (
        "这些恢复码仅显示这一次。请立即保存到安全的地方；关闭后无法再次查看。",
        "These recovery codes are shown only once. Save them somewhere safe now; after you close them they cannot be shown again.",
        "تُعرض رموز الاستعادة هذه مرة واحدة فقط. احفظها في مكان آمن الآن؛ بعد إغلاقها لا يمكن عرضها مجددًا."
    ),
    TwoFactorRecoveryDismiss => (
        "我已保存，关闭恢复码",
        "I saved them, close recovery codes",
        "حفظتها، أغلق رموز الاستعادة"
    ),
    TwoFactorRegenerate => ("重新生成恢复码", "Regenerate recovery codes", "إعادة إنشاء رموز الاستعادة"),
    TwoFactorRegenerating => ("正在重新生成…", "Regenerating...", "جارٍ إعادة الإنشاء..."),
    TwoFactorRegenerateHint => (
        "重新生成后，旧恢复码立即全部失效。",
        "Regenerating immediately invalidates all old recovery codes.",
        "إعادة الإنشاء تُبطل جميع رموز الاستعادة القديمة فورًا."
    ),
    TwoFactorDisable => ("停用两步验证", "Disable two-factor authentication", "تعطيل المصادقة الثنائية"),
    TwoFactorDisabling => ("正在停用…", "Disabling...", "جارٍ التعطيل..."),
    TwoFactorDisableHint => (
        "停用后，登录只需密码，现有恢复码全部失效。",
        "After disabling, sign-in only needs a password and all recovery codes stop working.",
        "بعد التعطيل، يكفي تسجيل الدخول بكلمة المرور فقط وتتوقف جميع رموز الاستعادة عن العمل."
    ),
    TwoFactorPasswordLabel => ("当前密码", "Current password", "كلمة المرور الحالية"),
    TwoFactorPasswordPlaceholder => (
        "输入当前密码以继续",
        "Enter your current password to continue",
        "أدخل كلمة المرور الحالية للمتابعة"
    ),
    TwoFactorPasswordRequiredHint => (
        "重新生成恢复码或停用需要验证当前密码。密码只随本次请求发送，不会保存。",
        "Regenerating recovery codes or disabling requires your current password. The password is sent only with this request and is not saved.",
        "تتطلب إعادة إنشاء رموز الاستعادة أو التعطيل كلمة المرور الحالية. تُرسل كلمة المرور مع هذا الطلب فقط ولا تُحفظ."
    ),
    TwoFactorPasswordlessHint => (
        "此账号没有密码，服务器会跳过口令复核。",
        "This account has no password, so the server skips password re-authentication.",
        "لا توجد كلمة مرور لهذا الحساب، لذا يتخطى الخادم إعادة التحقق بكلمة المرور."
    ),
    TwoFactorNoKeyHint => (
        "服务器当前没有可用的两步验证加密密钥：无法设置或启用 TOTP。已启用的账号仍可使用恢复码登录、重新生成恢复码或停用。",
        "The server has no usable two-factor encryption key right now, so TOTP setup and enabling are unavailable. Accounts with 2FA already enabled can still sign in with recovery codes, regenerate codes, or disable it.",
        "لا يوجد لدى الخادم حاليًا مفتاح تشفير صالح للمصادقة الثنائية، لذا يتعذّر إعداد TOTP أو تفعيله. يمكن للحسابات المفعّلة تسجيل الدخول برموز الاستعادة أو إعادة إنشائها أو تعطيل المصادقة."
    ),
    TwoFactorInvalidCode => (
        "验证码错误或已过期。请确认身份验证器的时间后重试。",
        "That verification code is wrong or expired. Check your authenticator's clock and try again.",
        "رمز التحقق غير صحيح أو منتهي الصلاحية. تحقّق من وقت تطبيق المصادقة وحاول مرة أخرى."
    ),
    TwoFactorAlreadyEnabled => (
        "两步验证已经启用。请刷新状态。",
        "Two-factor authentication is already enabled. Refresh the status.",
        "المصادقة الثنائية مفعّلة بالفعل. حدّث الحالة."
    ),
    TwoFactorNotEnabled => (
        "两步验证当前未启用。请刷新状态。",
        "Two-factor authentication is not enabled. Refresh the status.",
        "المصادقة الثنائية غير مفعّلة. حدّث الحالة."
    ),
    TwoFactorSetupRequired => (
        "请先开始设置，再输入验证码启用。",
        "Start setup first, then enter the code to enable it.",
        "ابدأ الإعداد أولًا ثم أدخل الرمز للتفعيل."
    ),
    TwoFactorLocalBootstrapForbidden => (
        "本地免密登录（local bootstrap）已开启，本地 owner 不能启用两步验证。请先关闭本地免密登录，为该账号设置密码，再用“密码 + 验证码”登录后启用。",
        "Local passwordless sign-in (local bootstrap) is active, so the local owner cannot enable two-factor authentication. Turn off local bootstrap, set a password for the account, then sign in with a password and verification code before enabling it.",
        "تسجيل الدخول المحلي بدون كلمة مرور (local bootstrap) مفعّل، لذا لا يمكن للمالك المحلي تفعيل المصادقة الثنائية. عطّل local bootstrap وعيّن كلمة مرور للحساب ثم سجّل الدخول بكلمة المرور ورمز التحقق قبل التفعيل."
    ),
    TwoFactorCurrentPasswordRequired => (
        "请输入当前密码。",
        "Enter your current password.",
        "أدخل كلمة المرور الحالية."
    ),
    TwoFactorCurrentPasswordIncorrect => (
        "当前密码不正确。",
        "Current password is incorrect.",
        "كلمة المرور الحالية غير صحيحة."
    ),
    TwoFactorRateLimited => (
        "操作过于频繁，请稍后再试。",
        "Too many attempts. Wait a moment and try again.",
        "محاولات كثيرة جدًا. انتظر قليلًا ثم حاول مرة أخرى."
    ),
    TwoFactorKeyUnavailable => (
        "服务器没有可用的两步验证加密密钥，无法完成该操作。",
        "The server's two-factor encryption key is unavailable, so this action cannot be completed.",
        "مفتاح تشفير المصادقة الثنائية غير متاح على الخادم، لذا يتعذّر إكمال هذا الإجراء."
    ),
    TwoFactorUnavailable => (
        "当前部署没有可用的两步验证存储，无法完成该操作。",
        "This deployment has no usable two-factor storage, so this action cannot be completed.",
        "لا يتوفر تخزين للمصادقة الثنائية في هذا النشر، لذا يتعذّر إكمال هذا الإجراء."
    ),
    TwoFactorForbidden => (
        "当前会话无权管理两步验证。API 密钥不能管理两步验证，请使用登录会话。",
        "This session cannot manage two-factor authentication. API keys cannot manage 2FA; use a signed-in session.",
        "لا تملك هذه الجلسة صلاحية إدارة المصادقة الثنائية. لا يمكن لمفاتيح API إدارة 2FA؛ استخدم جلسة تسجيل دخول."
    ),
    TwoFactorConflict => (
        "两步验证状态已变化，请刷新后重试。",
        "The two-factor state has changed. Refresh and try again.",
        "تغيّرت حالة المصادقة الثنائية. حدّث الحالة وحاول مرة أخرى."
    ),
    ApiKeysDescription => (
        "创建和管理此账号的 API 密钥。脚本只能使用所选权限；管理密钥需要交互式登录会话。",
        "Create and manage API keys for this account. Scripts receive only the selected scopes; managing keys requires an interactive signed-in session.",
        "أنشئ مفاتيح API لهذا الحساب وأدرها. تتلقى البرامج النصية النطاقات المختارة فقط، وتتطلب إدارة المفاتيح جلسة تسجيل دخول تفاعلية."
    ),
    ApiKeysSessionOnlyHint => (
        "管理操作仅接受交互式登录会话；使用 API Key 访问会返回 403。",
        "Management accepts only interactive sign-in sessions; an API key gets 403 here.",
        "تقبل الإدارة جلسات تسجيل الدخول التفاعلية فقط؛ ويحصل مفتاح API على 403 هنا."
    ),
    ApiKeysNoAdminHint => (
        "只提供 chat:read、chat:write、tools:execute，不提供管理员权限。",
        "Only chat:read, chat:write, and tools:execute are available; administrative permissions are never offered.",
        "تتوفر فقط chat:read وchat:write وtools:execute؛ ولا تُعرض صلاحيات إدارية أبدًا."
    ),
    ApiKeysLoading => (
        "正在加载 API 密钥…",
        "Loading API keys…",
        "جارٍ تحميل مفاتيح API…"
    ),
    ApiKeysLoadFailed => (
        "无法加载 API 密钥列表。",
        "Could not load the API key list.",
        "تعذّر تحميل قائمة مفاتيح API."
    ),
    ApiKeysEmpty => (
        "还没有 API 密钥。使用下方表单创建第一把。",
        "No API keys yet. Create your first key with the form below.",
        "لا توجد مفاتيح API بعد. أنشئ أول مفتاح باستخدام النموذج أدناه."
    ),
    ApiKeysRefresh => ("刷新列表", "Refresh list", "تحديث القائمة"),
    ApiKeysCreateTitle => ("创建 API 密钥", "Create an API key", "إنشاء مفتاح API"),
    ApiKeysNameLabel => ("密钥名称", "Key name", "اسم المفتاح"),
    ApiKeysNamePlaceholder => (
        "例如：笔记本电脑",
        "For example: laptop",
        "مثلًا: حاسوب محمول"
    ),
    ApiKeysScopesLabel => ("权限范围（scopes）", "Scopes", "النطاقات"),
    ApiKeysScopesHint => (
        "默认仅勾选 chat:read。只勾选脚本真正需要的权限。",
        "chat:read is selected by default. Select only the scopes your script actually needs.",
        "chat:read محدّد افتراضيًا. اختر فقط النطاقات التي يحتاجها البرنامج النصي فعلًا."
    ),
    ApiKeysCreate => ("创建密钥", "Create key", "إنشاء المفتاح"),
    ApiKeysCreating => ("正在创建…", "Creating…", "جارٍ الإنشاء…"),
    ApiKeysCreatedTitle => (
        "新 API 密钥（仅显示一次）",
        "New API key (shown once)",
        "مفتاح API الجديد (يُعرض مرة واحدة)"
    ),
    ApiKeysCreatedWarning => (
        "请立即复制并安全保存。关闭此面板、刷新或开始新的操作后，将无法再次查看完整密钥。",
        "Copy and store it securely now. Once you close this panel, refresh, or start another action, the full key cannot be viewed again.",
        "انسخه واحفظه بأمان الآن. بعد إغلاق هذه اللوحة أو التحديث أو بدء إجراء آخر، لن يمكن عرض المفتاح الكامل مرة أخرى."
    ),
    ApiKeysCreatedLabel => ("完整密钥", "Full key", "المفتاح الكامل"),
    ApiKeysCopy => ("复制密钥", "Copy key", "نسخ المفتاح"),
    ApiKeysDismiss => (
        "我已保存，关闭",
        "I saved it, close",
        "حفظته، أغلق"
    ),
    ApiKeysStatusActive => ("有效", "Active", "نشط"),
    ApiKeysStatusRevoked => ("已吊销", "Revoked", "ملغى"),
    ApiKeysScopes => ("权限范围", "Scopes", "النطاقات"),
    ApiKeysCreatedAt => ("创建时间", "Created", "تاريخ الإنشاء"),
    ApiKeysLastUsedAt => ("最近使用", "Last used", "آخر استخدام"),
    ApiKeysNeverUsed => ("从未使用", "Never used", "لم يُستخدم أبدًا"),
    ApiKeysRevokedAt => ("吊销时间", "Revoked at", "وقت الإلغاء"),
    ApiKeysRevoke => ("吊销", "Revoke", "إلغاء"),
    ApiKeysRevoking => ("正在吊销…", "Revoking…", "جارٍ الإلغاء…"),
    ApiKeysRevokeConfirmWarning => (
        "吊销会立即生效且不可恢复。确认吊销这把密钥？",
        "Revocation takes effect immediately and cannot be undone. Revoke this key?",
        "يسري الإلغاء فورًا ولا يمكن التراجع عنه. هل تريد إلغاء هذا المفتاح؟"
    ),
    ApiKeysRevokeConfirm => ("确认吊销", "Confirm revoke", "تأكيد الإلغاء"),
    ApiKeysRevokeCancel => ("取消", "Cancel", "إلغاء"),
    ApiKeysNameRequired => (
        "请输入密钥名称。",
        "Enter a key name.",
        "أدخل اسم المفتاح."
    ),
    ApiKeysNameTooLong => (
        "密钥名称不能超过 128 个字符。",
        "Key name must be at most 128 characters.",
        "يجب ألا يتجاوز اسم المفتاح 128 حرفًا."
    ),
    ApiKeysScopesRequired => (
        "至少选择一个权限范围。",
        "Select at least one scope.",
        "اختر نطاقًا واحدًا على الأقل."
    ),
    ApiKeysScopesInvalid => (
        "包含不支持的权限范围。",
        "The selection contains an unsupported scope.",
        "يتضمن الاختيار نطاقًا غير مدعوم."
    ),
    ApiKeysErrorBadRequest => (
        "服务器拒绝了该请求（例如达到有效密钥上限）。请检查输入后重试。",
        "The server rejected the request (for example, the active-key limit was reached). Check the input and try again.",
        "رفض الخادم الطلب (مثلًا بلغ عدد المفاتيح النشطة الحد). تحقّق من الإدخال وحاول مرة أخرى."
    ),
    ApiKeysErrorForbidden => (
        "当前会话无权管理 API 密钥；请使用交互式登录会话。",
        "This session cannot manage API keys; sign in with an interactive session.",
        "لا تستطيع هذه الجلسة إدارة مفاتيح API؛ سجّل الدخول بجلسة تفاعلية."
    ),
    ApiKeysErrorNotFound => (
        "找不到该 API 密钥，它可能已被吊销或删除。",
        "The API key could not be found; it may already be revoked or deleted.",
        "تعذّر العثور على مفتاح API؛ ربما أُلغي أو حُذف بالفعل."
    ),
    ApiKeysErrorConflict => (
        "API 密钥状态已变化，请刷新列表后重试。",
        "The API key state changed. Refresh the list and try again.",
        "تغيّرت حالة مفتاح API. حدّث القائمة وحاول مرة أخرى."
    ),
    ApiKeysErrorRateLimited => (
        "请求过于频繁，请稍后再试。",
        "Too many requests. Try again shortly.",
        "طلبات كثيرة جدًا. حاول مرة أخرى بعد قليل."
    ),
    ApiKeysErrorServiceUnavailable => (
        "API 密钥服务暂时不可用，请稍后重试。",
        "The API key service is temporarily unavailable. Try again later.",
        "خدمة مفاتيح API غير متاحة مؤقتًا. حاول مرة أخرى لاحقًا."
    ),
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

/// 两步验证动作失败的可读文案；只使用稳定分类，不回显服务器原文、密码或验证码。
fn two_factor_action_message(lang: Lang, error: &TwoFactorActionError) -> String {
    match error {
        TwoFactorActionError::InvalidCode => {
            text(lang, ProfileText::TwoFactorInvalidCode).to_owned()
        }
        TwoFactorActionError::AlreadyEnabled => {
            text(lang, ProfileText::TwoFactorAlreadyEnabled).to_owned()
        }
        TwoFactorActionError::NotEnabled => text(lang, ProfileText::TwoFactorNotEnabled).to_owned(),
        TwoFactorActionError::SetupRequired => {
            text(lang, ProfileText::TwoFactorSetupRequired).to_owned()
        }
        TwoFactorActionError::LocalBootstrapForbidden => {
            text(lang, ProfileText::TwoFactorLocalBootstrapForbidden).to_owned()
        }
        TwoFactorActionError::CurrentPasswordRequired => {
            text(lang, ProfileText::TwoFactorCurrentPasswordRequired).to_owned()
        }
        TwoFactorActionError::CurrentPasswordIncorrect => {
            text(lang, ProfileText::TwoFactorCurrentPasswordIncorrect).to_owned()
        }
        TwoFactorActionError::RateLimited => {
            text(lang, ProfileText::TwoFactorRateLimited).to_owned()
        }
        TwoFactorActionError::KeyUnavailable => {
            text(lang, ProfileText::TwoFactorKeyUnavailable).to_owned()
        }
        TwoFactorActionError::Unavailable => {
            text(lang, ProfileText::TwoFactorUnavailable).to_owned()
        }
        TwoFactorActionError::Forbidden => text(lang, ProfileText::TwoFactorForbidden).to_owned(),
        TwoFactorActionError::Conflict => text(lang, ProfileText::TwoFactorConflict).to_owned(),
        TwoFactorActionError::Unauthenticated => {
            text(lang, ProfileText::ErrorUnauthenticated).to_owned()
        }
        TwoFactorActionError::Client(error) => error_text(lang, error),
    }
}

fn default_api_key_scope_selection() -> [bool; 3] {
    let mut selected = [false; 3];
    if let Some(index) = API_KEY_ALLOWED_SCOPES
        .iter()
        .position(|scope| *scope == API_KEY_DEFAULT_SCOPE)
    {
        selected[index] = true;
    }
    selected
}

fn normalize_api_key_name_input(raw: &str) -> Result<String, ApiKeyActionError> {
    let name = raw.trim();
    if name.is_empty() {
        return Err(ApiKeyActionError::NameRequired);
    }
    if name.chars().count() > API_KEY_NAME_MAX_CHARS {
        return Err(ApiKeyActionError::NameTooLong);
    }
    Ok(name.to_owned())
}

fn normalize_api_key_scopes_input(scopes: &[String]) -> Result<Vec<String>, ApiKeyActionError> {
    if scopes.is_empty() {
        return Err(ApiKeyActionError::ScopesRequired);
    }
    if scopes
        .iter()
        .any(|scope| !API_KEY_ALLOWED_SCOPES.contains(&scope.as_str()))
    {
        return Err(ApiKeyActionError::InvalidScope);
    }
    Ok(API_KEY_ALLOWED_SCOPES
        .iter()
        .filter(|allowed| scopes.iter().any(|scope| scope == *allowed))
        .map(|allowed| (*allowed).to_owned())
        .collect())
}

fn lower_hex_byte(byte: u8) -> bool {
    byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)
}

fn displayable_created_api_key(created: &CreatedApiKey) -> bool {
    const PREFIX: &str = "chiron_ak_";
    let key = &created.key;
    key.len() == PREFIX.len() + 64
        && key.starts_with(PREFIX)
        && key[PREFIX.len()..].bytes().all(lower_hex_byte)
        && created.api_key.key_prefix == key[..16]
        && created.api_key.key_suffix == key[key.len() - 4..]
        && created.api_key.masked_key
            == format!(
                "{}...{}",
                created.api_key.key_prefix, created.api_key.key_suffix
            )
        && !created.api_key.id.trim().is_empty()
        && !created.api_key.name.trim().is_empty()
        && !created.api_key.scopes.is_empty()
        && created
            .api_key
            .scopes
            .iter()
            .all(|scope| API_KEY_ALLOWED_SCOPES.contains(&scope.as_str()))
        && !created.api_key.revoked
}

fn api_key_last_used_text(lang: Lang, last_used_at: Option<i64>) -> String {
    match last_used_at {
        Some(timestamp) => format_utc_datetime(timestamp),
        None => text(lang, ProfileText::ApiKeysNeverUsed).to_owned(),
    }
}

/// API 密钥操作失败的可读文案；只使用稳定分类，不回显服务器原文或 key。
fn api_key_action_message(lang: Lang, error: &ApiKeyActionError) -> String {
    match error {
        ApiKeyActionError::NameRequired => text(lang, ProfileText::ApiKeysNameRequired).to_owned(),
        ApiKeyActionError::NameTooLong => text(lang, ProfileText::ApiKeysNameTooLong).to_owned(),
        ApiKeyActionError::ScopesRequired => {
            text(lang, ProfileText::ApiKeysScopesRequired).to_owned()
        }
        ApiKeyActionError::InvalidScope => text(lang, ProfileText::ApiKeysScopesInvalid).to_owned(),
        ApiKeyActionError::BadRequest => text(lang, ProfileText::ApiKeysErrorBadRequest).to_owned(),
        ApiKeyActionError::Forbidden => text(lang, ProfileText::ApiKeysErrorForbidden).to_owned(),
        ApiKeyActionError::NotFound => text(lang, ProfileText::ApiKeysErrorNotFound).to_owned(),
        ApiKeyActionError::Conflict => text(lang, ProfileText::ApiKeysErrorConflict).to_owned(),
        ApiKeyActionError::RateLimited => {
            text(lang, ProfileText::ApiKeysErrorRateLimited).to_owned()
        }
        ApiKeyActionError::ServiceUnavailable => {
            text(lang, ProfileText::ApiKeysErrorServiceUnavailable).to_owned()
        }
        ApiKeyActionError::Unauthenticated => {
            text(lang, ProfileText::ErrorUnauthenticated).to_owned()
        }
        ApiKeyActionError::Client(error) => error_text(lang, error),
    }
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
    two_factor_code: Entity<InputState>,
    two_factor_password: Entity<InputState>,
    api_key_name: Entity<InputState>,
    placeholder_lang: Lang,
    _subscriptions: [Subscription; 7],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProfileInputKind {
    Name,
    CurrentPassword,
    NewPassword,
    ConfirmPassword,
    TwoFactorCode,
    TwoFactorPassword,
    ApiKeyName,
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

    /// 两步验证状态的加载阶段。
    pub fn two_factor_status_phase(&self) -> &TwoFactorStatusPhase {
        self.controller.two_factor_status_phase()
    }

    /// 当前待启用的两步验证设置材料（setup 成功后、enable 成功前）。
    pub fn two_factor_setup(&self) -> Option<&TwoFactorSetup> {
        self.controller.two_factor_setup()
    }

    /// 正在进行的两步验证动作。
    pub fn two_factor_pending(&self) -> Option<TwoFactorOperation> {
        self.controller.two_factor_pending()
    }

    /// 最近一次两步验证动作的失败分类。
    pub fn two_factor_action_error(&self) -> Option<&TwoFactorActionError> {
        self.controller.two_factor_action_error()
    }

    /// 一次性恢复码（仅 enable / regenerate 成功后存在，关闭或刷新即丢弃）。
    pub fn two_factor_recovery_codes(&self) -> Option<&[String]> {
        self.controller.two_factor_recovery_codes()
    }

    /// API 密钥列表的加载阶段。
    pub fn api_keys_phase(&self) -> &ApiKeysPhase {
        self.controller.api_keys_phase()
    }

    /// 正在进行中的 API 密钥写操作。
    pub fn api_key_pending(&self) -> Option<ApiKeyOperation> {
        self.controller.api_key_pending()
    }

    /// 最近一次 API 密钥操作失败分类（不含服务器原文或明文）。
    pub fn api_key_action_error(&self) -> Option<&ApiKeyActionError> {
        self.controller.api_key_action_error()
    }

    /// 当前仅应展示一次的创建结果；关闭、刷新或新操作后为空。
    pub fn created_api_key(&self) -> Option<&CreatedApiKey> {
        self.controller.api_key_created()
    }

    /// 当前勾选且将随创建请求发送的 scopes。
    pub fn selected_api_key_scopes(&self) -> Vec<String> {
        self.controller.selected_api_key_scopes()
    }

    /// 已经请求吊销、等待二次确认的 key id。
    pub fn api_key_revoke_confirm(&self) -> Option<&str> {
        self.controller.api_key_revoke_confirm()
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
        let two_factor_code_placeholder = text(lang, ProfileText::TwoFactorCodePlaceholder);
        let two_factor_password_placeholder = text(lang, ProfileText::TwoFactorPasswordPlaceholder);
        let api_key_name_placeholder = text(lang, ProfileText::ApiKeysNamePlaceholder);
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
        let two_factor_code =
            cx.new(|cx| InputState::new(window, cx).placeholder(two_factor_code_placeholder));
        let two_factor_password = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(two_factor_password_placeholder)
                .masked(true)
        });
        let api_key_name =
            cx.new(|cx| InputState::new(window, cx).placeholder(api_key_name_placeholder));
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
        let two_factor_code_subscription =
            cx.subscribe(&two_factor_code, |this: &mut Self, _input, event, cx| {
                this.on_form_input_event(ProfileInputKind::TwoFactorCode, event, cx);
            });
        let two_factor_password_subscription = cx.subscribe(
            &two_factor_password,
            |this: &mut Self, _input, event, cx| {
                this.on_form_input_event(ProfileInputKind::TwoFactorPassword, event, cx);
            },
        );
        let api_key_name_subscription =
            cx.subscribe(&api_key_name, |this: &mut Self, _input, event, cx| {
                this.on_form_input_event(ProfileInputKind::ApiKeyName, event, cx);
            });
        self.inputs = Some(ProfileInputs {
            name,
            current_password,
            new_password,
            confirm_password,
            two_factor_code,
            two_factor_password,
            api_key_name,
            placeholder_lang: lang,
            _subscriptions: [
                name_subscription,
                current_subscription,
                new_subscription,
                confirm_subscription,
                two_factor_code_subscription,
                two_factor_password_subscription,
                api_key_name_subscription,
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
        let two_factor_code = inputs.two_factor_code.clone();
        let two_factor_password = inputs.two_factor_password.clone();
        let api_key_name = inputs.api_key_name.clone();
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
                two_factor_code.update(cx, |state, cx| {
                    state.set_value("", window, cx);
                });
                two_factor_password.update(cx, |state, cx| {
                    state.set_value("", window, cx);
                    state.set_masked(true, window, cx);
                });
                api_key_name.update(cx, |state, cx| {
                    state.set_value("", window, cx);
                });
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
        let two_factor_code = inputs.two_factor_code.clone();
        let two_factor_password = inputs.two_factor_password.clone();
        let api_key_name = inputs.api_key_name.clone();
        let name_placeholder = text(lang, ProfileText::NamePlaceholder);
        let current_placeholder = text(lang, ProfileText::CurrentPasswordPlaceholder);
        let new_placeholder = text(lang, ProfileText::NewPasswordPlaceholder);
        let confirm_placeholder = text(lang, ProfileText::ConfirmPasswordPlaceholder);
        let two_factor_code_placeholder = text(lang, ProfileText::TwoFactorCodePlaceholder);
        let two_factor_password_placeholder = text(lang, ProfileText::TwoFactorPasswordPlaceholder);
        let api_key_name_placeholder = text(lang, ProfileText::ApiKeysNamePlaceholder);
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
            two_factor_code.update(cx, |state, cx| {
                state.set_placeholder(two_factor_code_placeholder, window, cx);
            });
            two_factor_password.update(cx, |state, cx| {
                state.set_placeholder(two_factor_password_placeholder, window, cx);
            });
            api_key_name.update(cx, |state, cx| {
                state.set_placeholder(api_key_name_placeholder, window, cx);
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
                ProfileInputKind::TwoFactorCode => self.submit_two_factor_enable(cx),
                // 停用/重新生成有破坏性，必须由按钮显式触发，不因回车误操作。
                ProfileInputKind::TwoFactorPassword => {}
                ProfileInputKind::ApiKeyName => self.submit_api_key_create(cx),
            },
            InputEvent::Change => {
                let changed = match kind {
                    ProfileInputKind::Name => self.controller.clear_name_error(),
                    ProfileInputKind::TwoFactorCode | ProfileInputKind::TwoFactorPassword => {
                        self.controller.clear_two_factor_action_error()
                    }
                    ProfileInputKind::ApiKeyName => {
                        let error_cleared = self.controller.clear_api_key_action_error();
                        let key_cleared = self.controller.dismiss_created_api_key();
                        error_cleared || key_cleared
                    }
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

    /// 显式读取/刷新两步验证状态；有其他账号写操作或 2FA 动作时拒绝。
    pub fn reload_two_factor(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(ticket) = self.controller.begin_two_factor_load() else {
            return false;
        };
        let source = self.source.clone();
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = source.two_factor_status().await;
            let _ = this.update(cx, |page, cx| {
                let events = page.controller.finish_two_factor_load(ticket, result);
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

    /// 生成待启用的 TOTP 密钥并展示给当前用户；不会自动复制或保存。
    fn submit_two_factor_setup(&mut self, cx: &mut Context<Self>) {
        let Some(ticket) = self.controller.begin_two_factor_setup() else {
            cx.notify();
            return;
        };
        let source = self.source.clone();
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = source.setup_two_factor().await;
            let _ = this.update(cx, |page, cx| {
                let events = page.controller.finish_two_factor_setup(ticket, result);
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
    }

    /// 提交 6 位 TOTP 启用 2FA；成功后恢复码只进入页面内存供一次性展示。
    fn submit_two_factor_enable(&mut self, cx: &mut Context<Self>) {
        let Some(code) = self
            .inputs
            .as_ref()
            .map(|inputs| inputs.two_factor_code.read(cx).value().trim().to_owned())
        else {
            return;
        };
        let Some(ticket) = self.controller.begin_two_factor_enable(&code) else {
            cx.notify();
            return;
        };
        let source = self.source.clone();
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = source.enable_two_factor(&code).await;
            let _ = this.update(cx, |page, cx| {
                let events = page.controller.finish_two_factor_enable(ticket, result);
                let auth_ended = events
                    .iter()
                    .any(|event| matches!(event, ProfileEvent::Unauthenticated));
                if auth_ended || page.controller.two_factor_recovery_codes().is_some() {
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

    /// 重新生成恢复码：仅在有口令账号且输入了口令，或账号无口令时发起请求。
    fn submit_two_factor_regenerate(&mut self, cx: &mut Context<Self>) {
        let Some(inputs) = self.inputs.as_ref() else {
            return;
        };
        let requires_password = self
            .controller
            .user()
            .and_then(|user| user.password_set)
            .unwrap_or(true);
        let password = inputs.two_factor_password.read(cx).value().to_string();
        let Some(ticket) = self.controller.begin_two_factor_regenerate(&password) else {
            cx.notify();
            return;
        };
        let source = self.source.clone();
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = if requires_password {
                source
                    .regenerate_two_factor_recovery_codes(Some(&password))
                    .await
            } else {
                source.regenerate_two_factor_recovery_codes(None).await
            };
            let _ = this.update(cx, |page, cx| {
                let events = page.controller.finish_two_factor_regenerate(ticket, result);
                let auth_ended = events
                    .iter()
                    .any(|event| matches!(event, ProfileEvent::Unauthenticated));
                if auth_ended || page.controller.two_factor_recovery_codes().is_some() {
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

    /// 停用 2FA：口令只随本次请求发送；成功后清空安全区的本地秘密与输入。
    fn submit_two_factor_disable(&mut self, cx: &mut Context<Self>) {
        let Some(inputs) = self.inputs.as_ref() else {
            return;
        };
        let requires_password = self
            .controller
            .user()
            .and_then(|user| user.password_set)
            .unwrap_or(true);
        let password = inputs.two_factor_password.read(cx).value().to_string();
        let Some(ticket) = self.controller.begin_two_factor_disable(&password) else {
            cx.notify();
            return;
        };
        let source = self.source.clone();
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = if requires_password {
                source.disable_two_factor(Some(&password)).await
            } else {
                source.disable_two_factor(None).await
            };
            let _ = this.update(cx, |page, cx| {
                let events = page.controller.finish_two_factor_disable(ticket, result);
                let auth_ended = events
                    .iter()
                    .any(|event| matches!(event, ProfileEvent::Unauthenticated));
                if auth_ended
                    || (page.controller.two_factor_pending().is_none()
                        && page.controller.two_factor_action_error().is_none())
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

    /// 关闭一次性恢复码展示；之后状态刷新不会把它们带回来。
    fn dismiss_two_factor_recovery_codes(&mut self, cx: &mut Context<Self>) {
        if self.controller.dismiss_two_factor_recovery_codes() {
            cx.notify();
        }
    }

    /// 显式读取/刷新 API 密钥列表；加载中、账号写操作中或未就绪时返回 `false`。
    pub fn reload_api_keys(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(ticket) = self.controller.begin_api_keys_load() else {
            return false;
        };
        let source = self.source.clone();
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = source.list_api_keys().await;
            let _ = this.update(cx, |page, cx| {
                let events = page.controller.finish_api_keys_load(ticket, result);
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

    /// 创建 API 密钥：成功后仅把一次性明文保留在页面状态中，供本次展示与复制。
    fn submit_api_key_create(&mut self, cx: &mut Context<Self>) {
        let Some(name_input) = self
            .inputs
            .as_ref()
            .map(|inputs| inputs.api_key_name.clone())
        else {
            return;
        };
        let name = name_input.read(cx).value().trim().to_owned();
        let scopes = self.controller.selected_api_key_scopes();
        let Some(ticket) = self.controller.begin_api_key_create(&name, &scopes) else {
            cx.notify();
            return;
        };
        let source = self.source.clone();
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = source.create_api_key(&name, &scopes).await;
            let _ = this.update(cx, |page, cx| {
                let events = page.controller.finish_api_key_create(ticket, result);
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
    }

    fn toggle_api_key_scope(&mut self, scope: &str, cx: &mut Context<Self>) {
        if self.controller.toggle_api_key_scope(scope) {
            cx.notify();
        }
    }

    /// 复制当前仍展示的一次性 key；没有展示项时不触碰剪贴板。
    fn copy_created_api_key(&mut self, cx: &mut Context<Self>) {
        let copied = self.controller.copy_created_api_key(|key| {
            cx.write_to_clipboard(ClipboardItem::new_string(key.to_owned()))
        });
        if copied {
            cx.notify();
        }
    }

    fn dismiss_created_api_key(&mut self, cx: &mut Context<Self>) {
        if self.controller.dismiss_created_api_key() {
            cx.notify();
        }
    }

    /// 第一次点击吊销：只记录待确认 id，不发出网络请求。
    fn request_api_key_revoke(&mut self, id: &str, cx: &mut Context<Self>) {
        if self.controller.request_api_key_revoke(id) {
            cx.notify();
        }
    }

    fn cancel_api_key_revoke(&mut self, cx: &mut Context<Self>) {
        if self.controller.cancel_api_key_revoke() {
            cx.notify();
        }
    }

    /// 二次确认后发送真实吊销请求；只有服务器回执成功才更新列表并再刷新一次。
    fn confirm_api_key_revoke(&mut self, cx: &mut Context<Self>) {
        let Some(id) = self.controller.api_key_revoke_confirm().map(str::to_owned) else {
            return;
        };
        let Some(ticket) = self.controller.begin_api_key_revoke() else {
            cx.notify();
            return;
        };
        let source = self.source.clone();
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = source.revoke_api_key(&id).await;
            let _ = this.update(cx, |page, cx| {
                let events = page.controller.finish_api_key_revoke(ticket, result);
                let refresh = page.controller.take_api_key_refresh_request();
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
                if refresh {
                    page.reload_api_keys(cx);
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
        if self.controller.phase() == &ProfilePhase::Ready
            && self.controller.two_factor_status_phase() == &TwoFactorStatusPhase::NotLoaded
            && !self.controller.account_busy()
        {
            self.reload_two_factor(cx);
        }
        if self.controller.phase() == &ProfilePhase::Ready
            && self.controller.api_keys_phase() == &ApiKeysPhase::NotLoaded
            && !self.controller.account_busy()
        {
            self.reload_api_keys(cx);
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
        Self::card(palette)
            .id("profile-security-card")
            .accessibility_id("profile-security-card")
            .p(px(DSH_SPACE_20))
            .gap(px(DSH_SPACE_16))
            .child(self.two_factor_section(palette, lang, cx))
            .child(Self::divider(palette))
            .child(self.api_keys_section(palette, lang, cx))
            .child(Self::divider(palette))
            .child(Self::unsupported_row(
                palette,
                lang,
                text(lang, ProfileText::WindowsHello),
                cx,
            ))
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

    /// 真实的两步验证安全区：状态、setup、enable、一次性恢复码、重新生成与停用。
    ///
    /// 所有状态来自 [`ProfileController`] 中的真实异步结果；未启用时不会显示"已启用"，
    /// 恢复码只在 enable / regenerate 成功后展示一次，关闭或重新加载后不再出现。
    fn two_factor_section(
        &self,
        palette: Palette,
        lang: Lang,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let status_phase = self.controller.two_factor_status_phase().clone();
        let setup = self.controller.two_factor_setup().cloned();
        let recovery = self
            .controller
            .two_factor_recovery_codes()
            .map(<[String]>::to_vec);
        let action_error = self.controller.two_factor_action_error().cloned();
        let account_busy = self.controller.account_busy();
        let requires_password = self
            .controller
            .user()
            .and_then(|user| user.password_set)
            .unwrap_or(true);

        let badges = match &status_phase {
            TwoFactorStatusPhase::Loaded(status) => {
                let (label, tone) = if status.enabled {
                    (ProfileText::TwoFactorEnabled, BadgeTone::Success)
                } else {
                    (ProfileText::TwoFactorDisabled, BadgeTone::Neutral)
                };
                let mut badges = div()
                    .flex_row_dir(cx)
                    .items_center()
                    .gap(px(DSH_SPACE_6))
                    .flex_none()
                    .child(Badge::new(palette, text(lang, label)).tone(tone));
                if status.pending {
                    badges = badges.child(
                        Badge::new(palette, text(lang, ProfileText::TwoFactorPending))
                            .tone(BadgeTone::Warning),
                    );
                }
                badges.into_any_element()
            }
            _ => div().into_any_element(),
        };

        let mut section = div()
            .v_flex()
            .w_full()
            .min_w_0()
            .gap(px(DSH_SPACE_12))
            .child(
                div()
                    .flex_row_dir(cx)
                    .items_center()
                    .justify_between()
                    .gap(px(DSH_SPACE_16))
                    .w_full()
                    .min_w_0()
                    .child(
                        apply_type(
                            div().min_w_0().text_color(color(palette.label.primary)),
                            DSH_TYPE_BASE_16_STRONG,
                        )
                        .child(text(lang, ProfileText::TwoFactor)),
                    )
                    .child(badges),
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
                .child(text(lang, ProfileText::TwoFactorDescription)),
            );

        if let Some(error) = &action_error {
            section = section.child(self.form_feedback(
                palette,
                false,
                two_factor_action_message(lang, error),
                cx,
            ));
        }

        match status_phase {
            TwoFactorStatusPhase::NotLoaded | TwoFactorStatusPhase::Loading => {
                section = section.child(
                    div()
                        .flex_row_dir(cx)
                        .items_center()
                        .gap(px(DSH_SPACE_8))
                        .w_full()
                        .min_w_0()
                        .min_h(px(PROFILE_ROW_MIN_HEIGHT))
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
                                DSH_TYPE_SMALL,
                            )
                            .child(text(lang, ProfileText::TwoFactorLoading)),
                        ),
                );
            }
            TwoFactorStatusPhase::Failed(error) => {
                let retry = Button::outline("profile-two-factor-retry", palette)
                    .label(tr(lang, Msg::Retry))
                    .size(ButtonSize::Sm)
                    .disabled(account_busy)
                    .accessibility_id("profile-two-factor-retry")
                    .on_click(cx.listener(|page, _: &ClickEvent, _, cx| {
                        page.reload_two_factor(cx);
                    }));
                section = section.child(
                    div()
                        .flex_row_dir(cx)
                        .items_center()
                        .gap(px(DSH_SPACE_8))
                        .w_full()
                        .min_w_0()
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
                                    .child(text(lang, ProfileText::TwoFactorLoadFailed)),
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
            TwoFactorStatusPhase::Loaded(status) => {
                section = section.child(Self::preference_row(
                    palette,
                    text(lang, ProfileText::TwoFactorStatusLabel),
                    text(
                        lang,
                        if status.enabled {
                            ProfileText::TwoFactorEnabled
                        } else {
                            ProfileText::TwoFactorDisabled
                        },
                    )
                    .to_owned(),
                    cx,
                ));
                if status.enabled {
                    section = section.child(Self::preference_row(
                        palette,
                        text(lang, ProfileText::TwoFactorRemainingLabel),
                        status.recovery_codes_left.to_string(),
                        cx,
                    ));
                }
                if !status.key_available {
                    section = section.child(
                        apply_type(
                            div()
                                .w_full()
                                .min_w_0()
                                .whitespace_normal()
                                .text_color(color(palette.accessible.warning)),
                            DSH_TYPE_SMALL,
                        )
                        .child(text(lang, ProfileText::TwoFactorNoKeyHint)),
                    );
                }

                let refresh = Button::outline("profile-two-factor-refresh", palette)
                    .label(text(lang, ProfileText::TwoFactorRefresh))
                    .size(ButtonSize::Sm)
                    .disabled(account_busy)
                    .accessibility_id("profile-two-factor-refresh")
                    .on_click(cx.listener(|page, _: &ClickEvent, _, cx| {
                        page.reload_two_factor(cx);
                    }));

                if status.enabled {
                    if let Some(codes) = &recovery {
                        let mut list = div().v_flex().w_full().min_w_0().gap(px(DSH_SPACE_4));
                        for code in codes {
                            list = list.child(
                                apply_type(
                                    div().min_w_0().text_color(color(palette.label.primary)),
                                    DSH_TYPE_CONTROL_STRONG,
                                )
                                .child(code.clone()),
                            );
                        }
                        let dismiss =
                            Button::outline("profile-two-factor-recovery-dismiss", palette)
                                .label(text(lang, ProfileText::TwoFactorRecoveryDismiss))
                                .size(ButtonSize::Sm)
                                .accessibility_id("profile-two-factor-recovery-dismiss")
                                .on_click(cx.listener(|page, _: &ClickEvent, _, cx| {
                                    page.dismiss_two_factor_recovery_codes(cx);
                                }));
                        section = section.child(
                            div()
                                .v_flex()
                                .w_full()
                                .min_w_0()
                                .gap(px(DSH_SPACE_8))
                                .p(px(DSH_SPACE_12))
                                .rounded(px(DSH_RADIUS_MD))
                                .bg(color(palette.bg.layer_2))
                                .child(
                                    apply_type(
                                        div().min_w_0().text_color(color(palette.label.primary)),
                                        DSH_TYPE_SMALL_STRONG,
                                    )
                                    .child(text(lang, ProfileText::TwoFactorRecoveryTitle)),
                                )
                                .child(
                                    apply_type(
                                        div()
                                            .min_w_0()
                                            .whitespace_normal()
                                            .text_color(color(palette.accessible.warning)),
                                        DSH_TYPE_SMALL_STRONG,
                                    )
                                    .child(text(lang, ProfileText::TwoFactorRecoveryWarning)),
                                )
                                .child(list)
                                .child(div().flex_none().child(dismiss)),
                        );
                    }

                    if let Some(inputs) = self.inputs.as_ref()
                        && requires_password
                    {
                        let password = InputField::new(&inputs.two_factor_password, palette)
                            .disabled(account_busy)
                            .aria_label(text(lang, ProfileText::TwoFactorPasswordLabel))
                            .accessibility_id("profile-two-factor-password");
                        section = section.child(Self::form_field(
                            palette,
                            text(lang, ProfileText::TwoFactorPasswordLabel),
                            password,
                        ));
                    }
                    section = section.child(
                        apply_type(
                            div()
                                .w_full()
                                .min_w_0()
                                .whitespace_normal()
                                .text_color(color(palette.label.tertiary)),
                            DSH_TYPE_SMALL,
                        )
                        .child(text(
                            lang,
                            if requires_password {
                                ProfileText::TwoFactorPasswordRequiredHint
                            } else {
                                ProfileText::TwoFactorPasswordlessHint
                            },
                        )),
                    );

                    let regenerating = self.controller.two_factor_pending()
                        == Some(TwoFactorOperation::Regenerate);
                    let disabling =
                        self.controller.two_factor_pending() == Some(TwoFactorOperation::Disable);
                    let mut regenerate = Button::outline("profile-two-factor-regenerate", palette)
                        .label(if regenerating {
                            text(lang, ProfileText::TwoFactorRegenerating)
                        } else {
                            text(lang, ProfileText::TwoFactorRegenerate)
                        })
                        .size(ButtonSize::Sm)
                        .disabled(account_busy)
                        .accessibility_id("profile-two-factor-regenerate")
                        .on_click(cx.listener(|page, _: &ClickEvent, _, cx| {
                            page.submit_two_factor_regenerate(cx);
                        }));
                    if regenerating {
                        regenerate = regenerate.icon(IconKind::Spinner);
                    }
                    let mut disable = Button::danger("profile-two-factor-disable", palette)
                        .label(if disabling {
                            text(lang, ProfileText::TwoFactorDisabling)
                        } else {
                            text(lang, ProfileText::TwoFactorDisable)
                        })
                        .size(ButtonSize::Sm)
                        .disabled(account_busy)
                        .accessibility_id("profile-two-factor-disable")
                        .on_click(cx.listener(|page, _: &ClickEvent, _, cx| {
                            page.submit_two_factor_disable(cx);
                        }));
                    if disabling {
                        disable = disable.icon(IconKind::Spinner);
                    }
                    section = section.child(
                        div()
                            .v_flex()
                            .w_full()
                            .min_w_0()
                            .gap(px(DSH_SPACE_4))
                            .child(
                                apply_type(
                                    div()
                                        .min_w_0()
                                        .whitespace_normal()
                                        .text_color(color(palette.label.tertiary)),
                                    DSH_TYPE_SMALL,
                                )
                                .child(text(lang, ProfileText::TwoFactorRegenerateHint)),
                            )
                            .child(
                                apply_type(
                                    div()
                                        .min_w_0()
                                        .whitespace_normal()
                                        .text_color(color(palette.label.tertiary)),
                                    DSH_TYPE_SMALL,
                                )
                                .child(text(lang, ProfileText::TwoFactorDisableHint)),
                            )
                            .child(
                                div()
                                    .flex_row_dir(cx)
                                    .flex_wrap()
                                    .items_center()
                                    .justify_end()
                                    .gap(px(DSH_SPACE_8))
                                    .w_full()
                                    .min_w_0()
                                    .child(div().flex_none().child(regenerate))
                                    .child(div().flex_none().child(disable))
                                    .child(div().flex_none().child(refresh)),
                            ),
                    );
                } else {
                    if status.pending && setup.is_none() {
                        section = section.child(
                            apply_type(
                                div()
                                    .w_full()
                                    .min_w_0()
                                    .whitespace_normal()
                                    .text_color(color(palette.label.secondary)),
                                DSH_TYPE_SMALL,
                            )
                            .child(text(lang, ProfileText::TwoFactorPendingHint)),
                        );
                    }

                    if let Some(setup) = &setup {
                        let secret = setup.secret.clone();
                        let uri = setup.otpauth_uri.clone();
                        let copy_secret =
                            Button::outline("profile-two-factor-copy-secret", palette)
                                .label(text(lang, ProfileText::TwoFactorCopy))
                                .size(ButtonSize::Sm)
                                .disabled(account_busy)
                                .accessibility_id("profile-two-factor-copy-secret")
                                .on_click(cx.listener(move |_page, _: &ClickEvent, _, cx| {
                                    cx.write_to_clipboard(ClipboardItem::new_string(
                                        secret.clone(),
                                    ));
                                    cx.notify();
                                }));
                        let copy_uri = Button::outline("profile-two-factor-copy-uri", palette)
                            .label(text(lang, ProfileText::TwoFactorCopy))
                            .size(ButtonSize::Sm)
                            .disabled(account_busy)
                            .accessibility_id("profile-two-factor-copy-uri")
                            .on_click(cx.listener(move |_page, _: &ClickEvent, _, cx| {
                                cx.write_to_clipboard(ClipboardItem::new_string(uri.clone()));
                                cx.notify();
                            }));
                        let secret_value = div()
                            .flex_row_dir(cx)
                            .items_center()
                            .gap(px(DSH_SPACE_8))
                            .w_full()
                            .min_w_0()
                            .child(
                                apply_type(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .whitespace_normal()
                                        .text_color(color(palette.label.primary)),
                                    DSH_TYPE_CONTROL_STRONG,
                                )
                                .child(setup.secret.clone()),
                            )
                            .child(div().flex_none().child(copy_secret));
                        let uri_value = div()
                            .flex_row_dir(cx)
                            .items_start()
                            .gap(px(DSH_SPACE_8))
                            .w_full()
                            .min_w_0()
                            .child(
                                apply_type(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .whitespace_normal()
                                        .text_color(color(palette.label.primary)),
                                    DSH_TYPE_SMALL,
                                )
                                .child(setup.otpauth_uri.clone()),
                            )
                            .child(div().flex_none().child(copy_uri));
                        section = section
                            .child(
                                apply_type(
                                    div().min_w_0().text_color(color(palette.label.primary)),
                                    DSH_TYPE_SMALL_STRONG,
                                )
                                .child(text(lang, ProfileText::TwoFactorSetupTitle)),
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
                                .child(text(lang, ProfileText::TwoFactorSetupDescription)),
                            )
                            .child(Self::form_field(
                                palette,
                                text(lang, ProfileText::TwoFactorSecretLabel),
                                secret_value,
                            ))
                            .child(Self::form_field(
                                palette,
                                text(lang, ProfileText::TwoFactorUriLabel),
                                uri_value,
                            ))
                            .child(
                                apply_type(
                                    div()
                                        .w_full()
                                        .min_w_0()
                                        .whitespace_normal()
                                        .text_color(color(palette.label.tertiary)),
                                    DSH_TYPE_SMALL,
                                )
                                .child(text(lang, ProfileText::TwoFactorCopyHint)),
                            )
                            .child(
                                apply_type(
                                    div().min_w_0().text_color(color(palette.label.primary)),
                                    DSH_TYPE_SMALL_STRONG,
                                )
                                .child(text(lang, ProfileText::TwoFactorEnableTitle)),
                            );
                        if let Some(inputs) = self.inputs.as_ref() {
                            let code = InputField::new(&inputs.two_factor_code, palette)
                                .disabled(account_busy)
                                .aria_label(text(lang, ProfileText::TwoFactorCodeLabel))
                                .accessibility_id("profile-two-factor-code");
                            section = section.child(Self::form_field(
                                palette,
                                text(lang, ProfileText::TwoFactorCodeLabel),
                                code,
                            ));
                        }
                    }

                    let enabling =
                        self.controller.two_factor_pending() == Some(TwoFactorOperation::Enable);
                    let setting_up =
                        self.controller.two_factor_pending() == Some(TwoFactorOperation::Setup);
                    let setup_unavailable = !status.key_available;
                    let mut setup_button = Button::outline("profile-two-factor-setup", palette)
                        .label(if setting_up {
                            text(lang, ProfileText::TwoFactorSetupSubmitting)
                        } else if setup.is_some() || status.pending {
                            text(lang, ProfileText::TwoFactorRestartSetup)
                        } else {
                            text(lang, ProfileText::TwoFactorStartSetup)
                        })
                        .size(ButtonSize::Sm)
                        .disabled(account_busy || setup_unavailable)
                        .accessibility_id("profile-two-factor-setup")
                        .on_click(cx.listener(|page, _: &ClickEvent, _, cx| {
                            page.submit_two_factor_setup(cx);
                        }));
                    if setting_up {
                        setup_button = setup_button.icon(IconKind::Spinner);
                    }
                    let mut actions = div()
                        .flex_row_dir(cx)
                        .flex_wrap()
                        .items_center()
                        .justify_end()
                        .gap(px(DSH_SPACE_8))
                        .w_full()
                        .min_w_0()
                        .child(div().flex_none().child(refresh))
                        .child(div().flex_none().child(setup_button));
                    if setup.is_some() {
                        let mut enable = Button::primary("profile-two-factor-enable", palette)
                            .label(if enabling {
                                text(lang, ProfileText::TwoFactorEnabling)
                            } else {
                                text(lang, ProfileText::TwoFactorEnable)
                            })
                            .size(ButtonSize::Sm)
                            .disabled(account_busy || setup_unavailable)
                            .accessibility_id("profile-two-factor-enable")
                            .on_click(cx.listener(|page, _: &ClickEvent, _, cx| {
                                page.submit_two_factor_enable(cx);
                            }));
                        if enabling {
                            enable = enable.icon(IconKind::Spinner);
                        }
                        actions = actions.child(div().flex_none().child(enable));
                    }
                    section = section.child(actions);
                }
            }
        }
        section.into_any_element()
    }

    /// 单把 API 密钥的脱敏元数据卡片，操作严格限于“吊销”且已吊销项没有按钮。
    fn api_key_item(
        &self,
        palette: Palette,
        lang: Lang,
        key: &ApiKey,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let busy = self.controller.account_busy();
        let pending_revoke = self.controller.api_key_pending() == Some(ApiKeyOperation::Revoke);
        let revoking_this =
            pending_revoke && self.controller.api_key_revoke_target() == Some(key.id.as_str());
        let confirming = self.controller.api_key_revoke_confirm() == Some(key.id.as_str());
        let (status_key, status_tone) = if key.revoked {
            (ProfileText::ApiKeysStatusRevoked, BadgeTone::Neutral)
        } else {
            (ProfileText::ApiKeysStatusActive, BadgeTone::Success)
        };

        let mut fields = div()
            .flex_row_dir(cx)
            .flex_wrap()
            .w_full()
            .min_w_0()
            .gap(px(DSH_SPACE_16))
            .child(Self::field(
                palette,
                text(lang, ProfileText::ApiKeysScopes),
                key.scopes.join(" · "),
            ))
            .child(Self::field(
                palette,
                text(lang, ProfileText::ApiKeysCreatedAt),
                format_utc_datetime(key.created_at),
            ))
            .child(Self::field(
                palette,
                text(lang, ProfileText::ApiKeysLastUsedAt),
                api_key_last_used_text(lang, key.last_used_at),
            ));
        if let Some(revoked_at) = key.revoked_at {
            fields = fields.child(Self::field(
                palette,
                text(lang, ProfileText::ApiKeysRevokedAt),
                format_utc_datetime(revoked_at),
            ));
        }

        let mut card = div()
            .id(format!("profile-api-key-item-{}", key.id))
            .accessibility_id(format!("profile-api-key-item-{}", key.id))
            .v_flex()
            .w_full()
            .min_w_0()
            .gap(px(DSH_SPACE_10))
            .p(px(DSH_SPACE_12))
            .rounded(px(DSH_RADIUS_MD))
            .border(px(DSH_HAIRLINE_WIDTH))
            .border_color(color(palette.border.l1))
            .bg(color(palette.bg.layer_2))
            .child(
                div()
                    .flex_row_dir(cx)
                    .items_center()
                    .justify_between()
                    .gap(px(DSH_SPACE_12))
                    .w_full()
                    .min_w_0()
                    .child(
                        apply_type(
                            div()
                                .min_w_0()
                                .truncate()
                                .text_color(color(palette.label.primary)),
                            DSH_TYPE_CONTROL_STRONG,
                        )
                        .child(key.name.clone()),
                    )
                    .child(
                        div()
                            .flex_none()
                            .child(Badge::new(palette, text(lang, status_key)).tone(status_tone)),
                    ),
            )
            .child(
                apply_type(
                    div()
                        .w_full()
                        .min_w_0()
                        .whitespace_normal()
                        .text_color(color(palette.label.secondary)),
                    DSH_TYPE_SMALL_STRONG,
                )
                .child(key.masked_key.clone()),
            )
            .child(fields);

        if !key.revoked {
            let id = key.id.clone();
            let action = if revoking_this {
                Button::danger(format!("profile-api-key-revoke-{}", key.id), palette)
                    .label(text(lang, ProfileText::ApiKeysRevoking))
                    .size(ButtonSize::Sm)
                    .icon(IconKind::Spinner)
                    .disabled(true)
                    .accessibility_id(format!("profile-api-key-revoke-{}", key.id))
                    .into_any_element()
            } else if confirming {
                let confirm = Button::danger(
                    format!("profile-api-key-revoke-confirm-{}", key.id),
                    palette,
                )
                .label(text(lang, ProfileText::ApiKeysRevokeConfirm))
                .size(ButtonSize::Sm)
                .disabled(busy)
                .accessibility_id(format!("profile-api-key-revoke-confirm-{}", key.id))
                .on_click(cx.listener(move |page, _: &ClickEvent, _, cx| {
                    page.confirm_api_key_revoke(cx);
                }));
                let cancel =
                    Button::outline(format!("profile-api-key-revoke-cancel-{}", key.id), palette)
                        .label(text(lang, ProfileText::ApiKeysRevokeCancel))
                        .size(ButtonSize::Sm)
                        .disabled(busy)
                        .accessibility_id(format!("profile-api-key-revoke-cancel-{}", key.id))
                        .on_click(cx.listener(|page, _: &ClickEvent, _, cx| {
                            page.cancel_api_key_revoke(cx);
                        }));
                div()
                    .v_flex()
                    .w_full()
                    .min_w_0()
                    .gap(px(DSH_SPACE_8))
                    .p(px(DSH_SPACE_10))
                    .rounded(px(DSH_RADIUS_MD))
                    .bg(color(palette.interactive.hover_danger))
                    .child(
                        apply_type(
                            div()
                                .min_w_0()
                                .whitespace_normal()
                                .text_color(color(palette.label.primary)),
                            DSH_TYPE_SMALL_STRONG,
                        )
                        .child(text(lang, ProfileText::ApiKeysRevokeConfirmWarning)),
                    )
                    .child(
                        div()
                            .flex_row_dir(cx)
                            .flex_wrap()
                            .items_center()
                            .justify_end()
                            .gap(px(DSH_SPACE_8))
                            .w_full()
                            .min_w_0()
                            .child(div().flex_none().child(cancel))
                            .child(div().flex_none().child(confirm)),
                    )
                    .into_any_element()
            } else {
                Button::outline(format!("profile-api-key-revoke-{}", key.id), palette)
                    .label(text(lang, ProfileText::ApiKeysRevoke))
                    .size(ButtonSize::Sm)
                    .disabled(busy)
                    .accessibility_id(format!("profile-api-key-revoke-{}", key.id))
                    .on_click(cx.listener(move |page, _: &ClickEvent, _, cx| {
                        page.request_api_key_revoke(&id, cx);
                    }))
                    .into_any_element()
            };
            card = card.child(
                div()
                    .flex_row_dir(cx)
                    .items_center()
                    .justify_end()
                    .w_full()
                    .min_w_0()
                    .child(div().flex_none().child(action)),
            );
        }

        card.into_any_element()
    }

    /// 真实的 API 密钥安全区：加载、空状态、创建、一次性明文、确认吊销与刷新。
    fn api_keys_section(&self, palette: Palette, lang: Lang, cx: &mut Context<Self>) -> AnyElement {
        let phase = self.controller.api_keys_phase().clone();
        let pending = self.controller.api_key_pending();
        let action_error = self.controller.api_key_action_error().cloned();
        let created = self.controller.api_key_created().cloned();
        let busy = self.controller.account_busy();
        let loading = matches!(phase, ApiKeysPhase::Loading);

        let refresh = Button::outline("profile-api-keys-refresh", palette)
            .label(text(lang, ProfileText::ApiKeysRefresh))
            .size(ButtonSize::Sm)
            .disabled(busy || loading)
            .accessibility_id("profile-api-keys-refresh")
            .on_click(cx.listener(|page, _: &ClickEvent, _, cx| {
                page.reload_api_keys(cx);
            }));
        let mut section = div()
            .id("profile-api-keys-section")
            .accessibility_id("profile-api-keys-section")
            .v_flex()
            .w_full()
            .min_w_0()
            .gap(px(DSH_SPACE_12))
            .child(
                div()
                    .flex_row_dir(cx)
                    .items_center()
                    .justify_between()
                    .gap(px(DSH_SPACE_16))
                    .w_full()
                    .min_w_0()
                    .child(
                        apply_type(
                            div().min_w_0().text_color(color(palette.label.primary)),
                            DSH_TYPE_BASE_16_STRONG,
                        )
                        .child(text(lang, ProfileText::ApiKeys)),
                    )
                    .child(div().flex_none().child(refresh)),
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
                .child(text(lang, ProfileText::ApiKeysDescription)),
            )
            .child(
                apply_type(
                    div()
                        .w_full()
                        .min_w_0()
                        .whitespace_normal()
                        .text_color(color(palette.label.tertiary)),
                    DSH_TYPE_SMALL,
                )
                .child(text(lang, ProfileText::ApiKeysSessionOnlyHint))
                .child(" ")
                .child(text(lang, ProfileText::ApiKeysNoAdminHint)),
            );

        if let Some(error) = &action_error {
            section = section.child(self.form_feedback(
                palette,
                false,
                api_key_action_message(lang, error),
                cx,
            ));
        }

        if let Some(created) = &created {
            let copy = Button::outline("profile-api-key-created-copy", palette)
                .label(text(lang, ProfileText::ApiKeysCopy))
                .size(ButtonSize::Sm)
                .icon(IconKind::Copy)
                .accessibility_id("profile-api-key-created-copy")
                .on_click(cx.listener(|page, _: &ClickEvent, _, cx| {
                    page.copy_created_api_key(cx);
                }));
            let dismiss = Button::outline("profile-api-key-created-dismiss", palette)
                .label(text(lang, ProfileText::ApiKeysDismiss))
                .size(ButtonSize::Sm)
                .accessibility_id("profile-api-key-created-dismiss")
                .on_click(cx.listener(|page, _: &ClickEvent, _, cx| {
                    page.dismiss_created_api_key(cx);
                }));
            section = section.child(
                div()
                    .id("profile-api-key-created-panel")
                    .accessibility_id("profile-api-key-created-panel")
                    .v_flex()
                    .w_full()
                    .min_w_0()
                    .gap(px(DSH_SPACE_8))
                    .p(px(DSH_SPACE_12))
                    .rounded(px(DSH_RADIUS_MD))
                    .border(px(DSH_HAIRLINE_WIDTH))
                    .border_color(color(palette.border.l2))
                    .bg(color(palette.bg.layer_2))
                    .child(
                        apply_type(
                            div().min_w_0().text_color(color(palette.label.primary)),
                            DSH_TYPE_SMALL_STRONG,
                        )
                        .child(text(lang, ProfileText::ApiKeysCreatedTitle)),
                    )
                    .child(
                        apply_type(
                            div()
                                .min_w_0()
                                .whitespace_normal()
                                .text_color(color(palette.accessible.warning)),
                            DSH_TYPE_SMALL_STRONG,
                        )
                        .child(text(lang, ProfileText::ApiKeysCreatedWarning)),
                    )
                    .child(Self::form_field(
                        palette,
                        text(lang, ProfileText::ApiKeysCreatedLabel),
                        div()
                            .flex_row_dir(cx)
                            .items_start()
                            .gap(px(DSH_SPACE_8))
                            .w_full()
                            .min_w_0()
                            .child(
                                apply_type(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .whitespace_normal()
                                        .text_color(color(palette.label.primary)),
                                    DSH_TYPE_SMALL_STRONG,
                                )
                                .child(created.key.clone()),
                            )
                            .child(div().flex_none().child(copy)),
                    ))
                    .child(
                        div()
                            .flex_row_dir(cx)
                            .justify_end()
                            .w_full()
                            .min_w_0()
                            .child(div().flex_none().child(dismiss)),
                    ),
            );
        }

        section = match phase {
            ApiKeysPhase::NotLoaded | ApiKeysPhase::Loading => section.child(
                div()
                    .flex_row_dir(cx)
                    .items_center()
                    .gap(px(DSH_SPACE_8))
                    .w_full()
                    .min_w_0()
                    .min_h(px(PROFILE_ROW_MIN_HEIGHT))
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
                            DSH_TYPE_SMALL,
                        )
                        .child(text(lang, ProfileText::ApiKeysLoading)),
                    ),
            ),
            ApiKeysPhase::Failed(error) => {
                let retry = Button::outline("profile-api-keys-retry", palette)
                    .label(tr(lang, Msg::Retry))
                    .size(ButtonSize::Sm)
                    .disabled(busy)
                    .accessibility_id("profile-api-keys-retry")
                    .on_click(cx.listener(|page, _: &ClickEvent, _, cx| {
                        page.reload_api_keys(cx);
                    }));
                section.child(
                    div()
                        .flex_row_dir(cx)
                        .items_center()
                        .gap(px(DSH_SPACE_8))
                        .w_full()
                        .min_w_0()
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
                                    .child(text(lang, ProfileText::ApiKeysLoadFailed)),
                                )
                                .child(
                                    apply_type(
                                        div()
                                            .min_w_0()
                                            .whitespace_normal()
                                            .text_color(color(palette.label.secondary)),
                                        DSH_TYPE_SMALL,
                                    )
                                    .child(api_key_action_message(lang, &error)),
                                ),
                        )
                        .child(div().flex_none().child(retry)),
                )
            }
            ApiKeysPhase::Loaded(keys) => {
                let mut body = div().v_flex().w_full().min_w_0().gap(px(DSH_SPACE_10));
                if keys.is_empty() {
                    body = body.child(
                        div()
                            .w_full()
                            .min_w_0()
                            .p(px(DSH_SPACE_12))
                            .rounded(px(DSH_RADIUS_MD))
                            .bg(color(palette.bg.layer_2))
                            .child(
                                apply_type(
                                    div()
                                        .min_w_0()
                                        .whitespace_normal()
                                        .text_color(color(palette.label.secondary)),
                                    DSH_TYPE_SMALL,
                                )
                                .child(text(lang, ProfileText::ApiKeysEmpty)),
                            ),
                    );
                } else {
                    for key in &keys {
                        body = body.child(self.api_key_item(palette, lang, key, cx));
                    }
                }

                if let Some(inputs) = self.inputs.as_ref() {
                    let name_input = InputField::new(&inputs.api_key_name, palette)
                        .disabled(busy)
                        .aria_label(text(lang, ProfileText::ApiKeysNameLabel))
                        .accessibility_id("profile-api-key-name-input");
                    let selection = self.controller.api_key_scope_selection();
                    let mut scope_row = div()
                        .flex_row_dir(cx)
                        .flex_wrap()
                        .items_center()
                        .gap(px(DSH_SPACE_8))
                        .w_full()
                        .min_w_0();
                    for (index, scope) in API_KEY_ALLOWED_SCOPES.iter().enumerate() {
                        let selected = selection[index];
                        let scope_for_click = *scope;
                        let mark = if selected {
                            div()
                                .size(px(16.0))
                                .flex()
                                .items_center()
                                .justify_center()
                                .rounded(px(4.0))
                                .bg(color(palette.button.primary_fill))
                                .child(
                                    Icon::new(IconKind::Check)
                                        .size(12.0)
                                        .color(color(palette.bg.base)),
                                )
                                .into_any_element()
                        } else {
                            div()
                                .size(px(16.0))
                                .rounded(px(4.0))
                                .border(px(DSH_HAIRLINE_WIDTH))
                                .border_color(color(palette.border.l3))
                                .into_any_element()
                        };
                        let checkbox = div()
                            .id(format!("profile-api-key-scope-{scope}"))
                            .accessibility_id(format!("profile-api-key-scope-{scope}"))
                            .role(Role::CheckBox)
                            .aria_label(*scope)
                            .aria_toggled(if selected {
                                Toggled::True
                            } else {
                                Toggled::False
                            })
                            .flex_row_dir(cx)
                            .items_center()
                            .gap(px(DSH_SPACE_6))
                            .px(px(DSH_SPACE_8))
                            .py(px(DSH_SPACE_6))
                            .rounded(px(DSH_RADIUS_MD))
                            .border(px(DSH_HAIRLINE_WIDTH))
                            .border_color(color(if selected {
                                palette.interactive.selected_border
                            } else {
                                palette.border.l2
                            }))
                            .bg(color(if selected {
                                palette.interactive.selected_fill
                            } else {
                                palette.bg.layer_1
                            }))
                            .child(mark)
                            .child(
                                apply_type(
                                    div().min_w_0().text_color(color(palette.label.primary)),
                                    DSH_TYPE_SMALL,
                                )
                                .child(*scope),
                            );
                        let checkbox = if busy {
                            checkbox.opacity(0.4)
                        } else {
                            checkbox.cursor_pointer().on_click(cx.listener(
                                move |page, _: &ClickEvent, _, cx| {
                                    page.toggle_api_key_scope(scope_for_click, cx);
                                },
                            ))
                        };
                        scope_row = scope_row.child(checkbox);
                    }

                    let creating = pending == Some(ApiKeyOperation::Create);
                    let mut create = Button::primary("profile-api-key-create", palette)
                        .label(if creating {
                            text(lang, ProfileText::ApiKeysCreating)
                        } else {
                            text(lang, ProfileText::ApiKeysCreate)
                        })
                        .size(ButtonSize::Sm)
                        .disabled(busy)
                        .accessibility_id("profile-api-key-create")
                        .on_click(cx.listener(|page, _: &ClickEvent, _, cx| {
                            page.submit_api_key_create(cx);
                        }));
                    if creating {
                        create = create.icon(IconKind::Spinner);
                    }
                    body = body.child(
                        div()
                            .id("profile-api-key-create-form")
                            .accessibility_id("profile-api-key-create-form")
                            .v_flex()
                            .w_full()
                            .min_w_0()
                            .gap(px(DSH_SPACE_10))
                            .p(px(DSH_SPACE_12))
                            .rounded(px(DSH_RADIUS_MD))
                            .border(px(DSH_HAIRLINE_WIDTH))
                            .border_color(color(palette.border.l1))
                            .child(
                                apply_type(
                                    div().min_w_0().text_color(color(palette.label.primary)),
                                    DSH_TYPE_SMALL_STRONG,
                                )
                                .child(text(lang, ProfileText::ApiKeysCreateTitle)),
                            )
                            .child(Self::form_field(
                                palette,
                                text(lang, ProfileText::ApiKeysNameLabel),
                                name_input,
                            ))
                            .child(
                                div()
                                    .v_flex()
                                    .w_full()
                                    .min_w_0()
                                    .gap(px(DSH_SPACE_4))
                                    .child(
                                        apply_type(
                                            div()
                                                .min_w_0()
                                                .text_color(color(palette.label.tertiary)),
                                            DSH_TYPE_SMALL,
                                        )
                                        .child(text(lang, ProfileText::ApiKeysScopesLabel)),
                                    )
                                    .child(scope_row)
                                    .child(
                                        apply_type(
                                            div()
                                                .min_w_0()
                                                .whitespace_normal()
                                                .text_color(color(palette.label.tertiary)),
                                            DSH_TYPE_SMALL,
                                        )
                                        .child(text(lang, ProfileText::ApiKeysScopesHint)),
                                    ),
                            )
                            .child(
                                div()
                                    .flex_row_dir(cx)
                                    .justify_end()
                                    .w_full()
                                    .min_w_0()
                                    .child(div().flex_none().child(create)),
                            ),
                    );
                }
                section.child(body)
            }
        };
        section.into_any_element()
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

    use chiron_client::{
        API_KEY_ALLOWED_SCOPES, ApiKey, AuthUser, ClientError, CreatedApiKey,
        TWO_FACTOR_ALREADY_ENABLED_CODE, TWO_FACTOR_INVALID_CODE, TWO_FACTOR_KEY_UNAVAILABLE_CODE,
        TWO_FACTOR_LOCAL_BOOTSTRAP_CODE, TWO_FACTOR_NOT_ENABLED_CODE,
        TWO_FACTOR_SETUP_REQUIRED_CODE, TWO_FACTOR_UNAVAILABLE_CODE, TransportErrorKind,
        TwoFactorRecoveryCodes, TwoFactorSetup, TwoFactorStatus, UserPreferences,
    };

    // 不 `use super::*`：gpui-kit 的 glob 会在测试构建中带入同名 `test` 宏并导致递归。
    use super::{
        ApiKeyActionError, ApiKeyOperation, ApiKeysPhase, LogoutOutcome, LogoutPhase, LogoutReason,
        NameUpdateError, NameUpdatePhase, PasswordChangeError, PasswordChangePhase,
        PasswordPolicyIssue, PreferencesPhase, ProfileController, ProfileError, ProfileErrorKind,
        ProfileEvent, ProfileFuture, ProfilePage, ProfilePhase, ProfileSource, ProfileText,
        TwoFactorActionError, TwoFactorOperation, TwoFactorStatusPhase, api_key_action_message,
        api_key_last_used_text, contact_text, display_name_text, language_text,
        name_update_message, password_change_message, perform_logout, role_text, text, theme_text,
        two_factor_action_message, value_or_placeholder,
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
        two_factor_status: Result<TwoFactorStatus, ClientError>,
        two_factor_setup: Result<TwoFactorSetup, ClientError>,
        two_factor_enable: Result<TwoFactorRecoveryCodes, ClientError>,
        two_factor_regenerate: Result<TwoFactorRecoveryCodes, ClientError>,
        two_factor_disable: Result<TwoFactorStatus, ClientError>,
        two_factor_status_calls: u32,
        two_factor_setup_calls: u32,
        two_factor_enable_calls: Vec<String>,
        two_factor_regenerate_calls: Vec<Option<String>>,
        two_factor_disable_calls: Vec<Option<String>>,
        api_keys: Result<Vec<ApiKey>, ClientError>,
        api_key_create: Result<CreatedApiKey, ClientError>,
        api_key_revoke: Result<ApiKey, ClientError>,
        api_key_list_calls: u32,
        api_key_create_calls: Vec<(String, Vec<String>)>,
        api_key_revoke_calls: Vec<String>,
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
                    two_factor_status: Ok(disabled_status()),
                    two_factor_setup: Ok(setup_fixture()),
                    two_factor_enable: Ok(recovery_fixture(&["REC1-AAAA-BBBB", "REC2-CCCC-DDDD"])),
                    two_factor_regenerate: Ok(recovery_fixture(&["NEW1-AAAA-BBBB"])),
                    two_factor_disable: Ok(disabled_status()),
                    two_factor_status_calls: 0,
                    two_factor_setup_calls: 0,
                    two_factor_enable_calls: Vec::new(),
                    two_factor_regenerate_calls: Vec::new(),
                    two_factor_disable_calls: Vec::new(),
                    api_keys: Ok(Vec::new()),
                    api_key_create: Ok(created_api_key_fixture("ak_created", "laptop")),
                    api_key_revoke: Ok(revoked_api_key_fixture("ak_active", "laptop")),
                    api_key_list_calls: 0,
                    api_key_create_calls: Vec::new(),
                    api_key_revoke_calls: Vec::new(),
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

        #[allow(dead_code, reason = "2FA 错误路径测试夹具，保留备用")]
        fn set_two_factor_status(&self, result: Result<TwoFactorStatus, ClientError>) {
            self.state.lock().expect("fake state").two_factor_status = result;
        }

        #[allow(dead_code, reason = "2FA 错误路径测试夹具，保留备用")]
        fn set_two_factor_enable_result(
            &self,
            result: Result<TwoFactorRecoveryCodes, ClientError>,
        ) {
            self.state.lock().expect("fake state").two_factor_enable = result;
        }

        #[allow(dead_code, reason = "2FA 错误路径测试夹具，保留备用")]
        fn set_two_factor_regenerate_result(
            &self,
            result: Result<TwoFactorRecoveryCodes, ClientError>,
        ) {
            self.state.lock().expect("fake state").two_factor_regenerate = result;
        }

        #[allow(dead_code, reason = "2FA 错误路径测试夹具，保留备用")]
        fn set_two_factor_disable_result(&self, result: Result<TwoFactorStatus, ClientError>) {
            self.state.lock().expect("fake state").two_factor_disable = result;
        }

        #[allow(dead_code, reason = "2FA 错误路径测试夹具，保留备用")]
        fn two_factor_setup_calls(&self) -> u32 {
            self.state
                .lock()
                .expect("fake state")
                .two_factor_setup_calls
        }

        fn two_factor_enable_calls(&self) -> Vec<String> {
            self.state
                .lock()
                .expect("fake state")
                .two_factor_enable_calls
                .clone()
        }

        fn two_factor_regenerate_calls(&self) -> Vec<Option<String>> {
            self.state
                .lock()
                .expect("fake state")
                .two_factor_regenerate_calls
                .clone()
        }

        fn two_factor_disable_calls(&self) -> Vec<Option<String>> {
            self.state
                .lock()
                .expect("fake state")
                .two_factor_disable_calls
                .clone()
        }

        fn set_api_keys_result(&self, result: Result<Vec<ApiKey>, ClientError>) {
            self.state.lock().expect("fake state").api_keys = result;
        }

        fn set_api_key_create_result(&self, result: Result<CreatedApiKey, ClientError>) {
            self.state.lock().expect("fake state").api_key_create = result;
        }

        fn set_api_key_revoke_result(&self, result: Result<ApiKey, ClientError>) {
            self.state.lock().expect("fake state").api_key_revoke = result;
        }

        fn api_key_list_calls(&self) -> u32 {
            self.state.lock().expect("fake state").api_key_list_calls
        }

        fn api_key_create_calls(&self) -> Vec<(String, Vec<String>)> {
            self.state
                .lock()
                .expect("fake state")
                .api_key_create_calls
                .clone()
        }

        fn api_key_revoke_calls(&self) -> Vec<String> {
            self.state
                .lock()
                .expect("fake state")
                .api_key_revoke_calls
                .clone()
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

        fn two_factor_status(&self) -> ProfileFuture<'_, Result<TwoFactorStatus, ClientError>> {
            Box::pin(async move {
                let mut state = self.state.lock().expect("fake state");
                state.two_factor_status_calls += 1;
                state.two_factor_status.clone()
            })
        }

        fn setup_two_factor(&self) -> ProfileFuture<'_, Result<TwoFactorSetup, ClientError>> {
            Box::pin(async move {
                let mut state = self.state.lock().expect("fake state");
                state.two_factor_setup_calls += 1;
                state.two_factor_setup.clone()
            })
        }

        fn enable_two_factor<'a>(
            &'a self,
            code: &'a str,
        ) -> ProfileFuture<'a, Result<TwoFactorRecoveryCodes, ClientError>> {
            Box::pin(async move {
                let mut state = self.state.lock().expect("fake state");
                state.two_factor_enable_calls.push(code.to_owned());
                state.two_factor_enable.clone()
            })
        }

        fn disable_two_factor<'a>(
            &'a self,
            password: Option<&'a str>,
        ) -> ProfileFuture<'a, Result<TwoFactorStatus, ClientError>> {
            Box::pin(async move {
                let mut state = self.state.lock().expect("fake state");
                state
                    .two_factor_disable_calls
                    .push(password.map(str::to_owned));
                state.two_factor_disable.clone()
            })
        }

        fn regenerate_two_factor_recovery_codes<'a>(
            &'a self,
            password: Option<&'a str>,
        ) -> ProfileFuture<'a, Result<TwoFactorRecoveryCodes, ClientError>> {
            Box::pin(async move {
                let mut state = self.state.lock().expect("fake state");
                state
                    .two_factor_regenerate_calls
                    .push(password.map(str::to_owned));
                state.two_factor_regenerate.clone()
            })
        }

        fn list_api_keys(&self) -> ProfileFuture<'_, Result<Vec<ApiKey>, ClientError>> {
            Box::pin(async move {
                let mut state = self.state.lock().expect("fake state");
                state.api_key_list_calls += 1;
                state.api_keys.clone()
            })
        }

        fn create_api_key<'a>(
            &'a self,
            name: &'a str,
            scopes: &'a [String],
        ) -> ProfileFuture<'a, Result<CreatedApiKey, ClientError>> {
            Box::pin(async move {
                let mut state = self.state.lock().expect("fake state");
                state
                    .api_key_create_calls
                    .push((name.to_owned(), scopes.to_vec()));
                state.api_key_create.clone()
            })
        }

        fn revoke_api_key<'a>(
            &'a self,
            id: &'a str,
        ) -> ProfileFuture<'a, Result<ApiKey, ClientError>> {
            Box::pin(async move {
                let mut state = self.state.lock().expect("fake state");
                state.api_key_revoke_calls.push(id.to_owned());
                state.api_key_revoke.clone()
            })
        }
    }

    fn disabled_status() -> TwoFactorStatus {
        TwoFactorStatus {
            enabled: false,
            pending: false,
            recovery_codes_left: 0,
            enabled_at: None,
            key_available: true,
        }
    }

    fn enabled_status() -> TwoFactorStatus {
        TwoFactorStatus {
            enabled: true,
            pending: false,
            recovery_codes_left: 2,
            enabled_at: Some(1_700_000_000_000),
            key_available: true,
        }
    }

    fn setup_fixture() -> TwoFactorSetup {
        TwoFactorSetup {
            secret: "JBSWY3DPEHPK3PXPJBSWY3DPEHPK3PXP".to_owned(),
            otpauth_uri:
                "otpauth://totp/Chiron:ada?secret=JBSWY3DPEHPK3PXPJBSWY3DPEHPK3PXP&issuer=Chiron"
                    .to_owned(),
            period: 30,
            digits: 6,
            algorithm: "SHA1".to_owned(),
        }
    }

    fn recovery_fixture(codes: &[&str]) -> TwoFactorRecoveryCodes {
        TwoFactorRecoveryCodes {
            enabled: true,
            recovery_codes: codes.iter().map(|code| (*code).to_owned()).collect(),
            recovery_codes_left: codes.len() as i64,
        }
    }

    const API_KEY_FIXTURE: &str =
        "chiron_ak_0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    fn api_key_fixture(id: &str, name: &str, revoked_at: Option<i64>) -> ApiKey {
        let prefix = &API_KEY_FIXTURE[..16];
        let suffix = &API_KEY_FIXTURE[API_KEY_FIXTURE.len() - 4..];
        ApiKey {
            id: id.to_owned(),
            name: name.to_owned(),
            key_prefix: prefix.to_owned(),
            key_suffix: suffix.to_owned(),
            masked_key: format!("{prefix}...{suffix}"),
            scopes: vec!["chat:read".to_owned()],
            created_at: 1_700_000_000_000,
            last_used_at: None,
            revoked_at,
            revoked: revoked_at.is_some(),
        }
    }

    fn created_api_key_fixture(id: &str, name: &str) -> CreatedApiKey {
        CreatedApiKey {
            api_key: api_key_fixture(id, name, None),
            key: API_KEY_FIXTURE.to_owned(),
        }
    }

    fn revoked_api_key_fixture(id: &str, name: &str) -> ApiKey {
        api_key_fixture(id, name, Some(1_700_000_000_500))
    }

    fn api_key_http(status: u16, code: &str) -> ClientError {
        ClientError::HttpStatus {
            status,
            code: Some(code.to_owned()),
            message: Some("raw-server-marker".to_owned()),
        }
    }

    fn ready_api_keys_controller(source: &Arc<FakeSource>) -> ProfileController {
        let mut controller = ready_controller(source);
        let ticket = controller
            .begin_api_keys_load()
            .expect("api keys load starts");
        let result = block_on(source.list_api_keys());
        assert!(controller.finish_api_keys_load(ticket, result).is_empty());
        controller
    }

    fn create_api_key_through_controller(
        controller: &mut ProfileController,
        source: &FakeSource,
        raw_name: &str,
        scopes: &[String],
    ) {
        let ticket = controller
            .begin_api_key_create(raw_name, scopes)
            .expect("valid create starts");
        let name = raw_name.trim();
        let result = block_on(source.create_api_key(name, scopes));
        assert!(controller.finish_api_key_create(ticket, result).is_empty());
    }

    fn two_factor_http(status: u16, code: &str) -> ClientError {
        ClientError::HttpStatus {
            status,
            code: Some(code.to_owned()),
            message: Some("raw-server-marker".to_owned()),
        }
    }

    fn ready_two_factor_controller(source: &Arc<FakeSource>) -> ProfileController {
        let mut controller = ready_controller(source);
        let ticket = controller
            .begin_two_factor_load()
            .expect("two-factor load starts");
        let result = block_on(source.two_factor_status());
        assert!(controller.finish_two_factor_load(ticket, result).is_empty());
        controller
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

    #[test]
    fn two_factor_status_setup_enable_reveals_recovery_codes_exactly_once() {
        let source = Arc::new(FakeSource::new(user()));
        let mut controller = ready_two_factor_controller(&source);
        assert_eq!(
            controller.two_factor_status_phase(),
            &TwoFactorStatusPhase::Loaded(disabled_status())
        );
        assert_eq!(
            source
                .state
                .lock()
                .expect("fake state")
                .two_factor_status_calls,
            1
        );
        assert!(controller.two_factor_setup().is_none());
        assert!(controller.two_factor_recovery_codes().is_none());

        let ticket = controller
            .begin_two_factor_setup()
            .expect("setup starts from a loaded, disabled status");
        assert_eq!(
            controller.two_factor_pending(),
            Some(TwoFactorOperation::Setup)
        );
        assert!(controller.account_busy());
        assert!(
            controller.begin_two_factor_setup().is_none(),
            "duplicate setup submission is rejected while busy"
        );
        let result = block_on(source.setup_two_factor());
        assert!(
            controller
                .finish_two_factor_setup(ticket, result)
                .is_empty()
        );
        assert_eq!(controller.two_factor_pending(), None);
        assert_eq!(controller.two_factor_setup(), Some(&setup_fixture()));
        assert!(
            matches!(controller.two_factor_status_phase(), TwoFactorStatusPhase::Loaded(status) if !status.enabled),
            "a pending setup must not be shown as enabled"
        );
        let setup_debug = format!("{:?}", controller.two_factor_setup());
        assert!(
            !setup_debug.contains("JBSWY3DPEHPK3PXP"),
            "setup debug leaked: {setup_debug}"
        );

        // Local validation: only six ASCII digits can start an enable request.
        for invalid in ["", "12345", "1234567", "12a456"] {
            assert!(controller.begin_two_factor_enable(invalid).is_none());
            assert_eq!(
                controller.two_factor_action_error(),
                Some(&TwoFactorActionError::InvalidCode)
            );
        }
        assert!(source.two_factor_enable_calls().is_empty());

        let ticket = controller
            .begin_two_factor_enable(" 123456 ")
            .expect("six digits start enable");
        assert_eq!(controller.two_factor_action_error(), None);
        assert_eq!(
            controller.two_factor_pending(),
            Some(TwoFactorOperation::Enable)
        );
        let result = block_on(source.enable_two_factor("123456"));
        assert!(
            controller
                .finish_two_factor_enable(ticket, result)
                .is_empty()
        );
        assert_eq!(source.two_factor_enable_calls(), vec!["123456"]);
        assert!(matches!(
            controller.two_factor_status_phase(),
            TwoFactorStatusPhase::Loaded(status)
                if status.enabled
                    && status.recovery_codes_left == 2
                    && status.enabled_at.is_none()
        ));
        assert_eq!(
            controller.two_factor_recovery_codes(),
            Some(&["REC1-AAAA-BBBB".to_owned(), "REC2-CCCC-DDDD".to_owned()][..])
        );
        assert!(controller.two_factor_setup().is_none());
        assert_eq!(controller.two_factor_action_error(), None);

        // Closing the one-time display discards the codes for the rest of the session.
        assert!(controller.dismiss_two_factor_recovery_codes());
        assert!(controller.two_factor_recovery_codes().is_none());
        assert!(!controller.dismiss_two_factor_recovery_codes());

        // A later refresh shows the server's enabled status but never replays old codes.
        source.state.lock().expect("fake state").two_factor_status = Ok(TwoFactorStatus {
            recovery_codes_left: 1,
            ..enabled_status()
        });
        let ticket = controller.begin_two_factor_load().expect("refresh starts");
        let result = block_on(source.two_factor_status());
        assert!(controller.finish_two_factor_load(ticket, result).is_empty());
        assert!(controller.two_factor_recovery_codes().is_none());
        assert!(
            matches!(controller.two_factor_status_phase(), TwoFactorStatusPhase::Loaded(status) if status.enabled && status.recovery_codes_left == 1)
        );
    }

    #[test]
    fn two_factor_actions_classify_errors_and_leave_the_section_retryable() {
        let cases = [
            (
                two_factor_http(400, TWO_FACTOR_INVALID_CODE),
                TwoFactorActionError::InvalidCode,
            ),
            (
                two_factor_http(409, TWO_FACTOR_ALREADY_ENABLED_CODE),
                TwoFactorActionError::AlreadyEnabled,
            ),
            (
                two_factor_http(409, TWO_FACTOR_NOT_ENABLED_CODE),
                TwoFactorActionError::NotEnabled,
            ),
            (
                two_factor_http(409, TWO_FACTOR_SETUP_REQUIRED_CODE),
                TwoFactorActionError::SetupRequired,
            ),
            (
                two_factor_http(409, TWO_FACTOR_LOCAL_BOOTSTRAP_CODE),
                TwoFactorActionError::LocalBootstrapForbidden,
            ),
            (
                two_factor_http(403, TWO_FACTOR_LOCAL_BOOTSTRAP_CODE),
                TwoFactorActionError::LocalBootstrapForbidden,
            ),
            (
                two_factor_http(400, "invalid_current_password"),
                TwoFactorActionError::CurrentPasswordIncorrect,
            ),
            (
                two_factor_http(429, "too_many_requests"),
                TwoFactorActionError::RateLimited,
            ),
            (
                two_factor_http(503, TWO_FACTOR_KEY_UNAVAILABLE_CODE),
                TwoFactorActionError::KeyUnavailable,
            ),
            (
                two_factor_http(503, TWO_FACTOR_UNAVAILABLE_CODE),
                TwoFactorActionError::Unavailable,
            ),
            (
                two_factor_http(403, "forbidden"),
                TwoFactorActionError::Forbidden,
            ),
            (
                two_factor_http(409, "conflict"),
                TwoFactorActionError::Conflict,
            ),
            (
                ClientError::Unauthenticated("expired".to_owned()),
                TwoFactorActionError::Unauthenticated,
            ),
            (
                two_factor_http(500, "internal_error"),
                TwoFactorActionError::Client(ProfileError {
                    kind: ProfileErrorKind::Server,
                    status: Some(500),
                }),
            ),
        ];
        for (error, expected) in cases {
            assert_eq!(
                TwoFactorActionError::from_client(&error),
                expected,
                "{error:?}"
            );
            for lang in [Lang::ZhCn, Lang::EnUs, Lang::Ar] {
                let message = two_factor_action_message(lang, &expected);
                assert!(!message.is_empty());
                assert!(!message.contains("raw-server-marker"));
            }
        }
        let english_enabled =
            two_factor_action_message(Lang::EnUs, &TwoFactorActionError::AlreadyEnabled);
        let english_local =
            two_factor_action_message(Lang::EnUs, &TwoFactorActionError::LocalBootstrapForbidden);
        assert!(
            english_enabled.contains("already enabled"),
            "{english_enabled}"
        );
        assert!(
            english_local.contains("local bootstrap") && english_local.contains("password"),
            "{english_local}"
        );

        // A rate-limited enable keeps the pending setup and reports the failure.
        let source = Arc::new(FakeSource::new(user()));
        let mut controller = ready_two_factor_controller(&source);
        let setup_ticket = controller.begin_two_factor_setup().expect("setup starts");
        let result = block_on(source.setup_two_factor());
        controller.finish_two_factor_setup(setup_ticket, result);
        source.state.lock().expect("fake state").two_factor_enable =
            Err(two_factor_http(429, "too_many_requests"));
        let ticket = controller
            .begin_two_factor_enable("123456")
            .expect("enable starts");
        let result = block_on(source.enable_two_factor("123456"));
        assert!(
            controller
                .finish_two_factor_enable(ticket, result)
                .is_empty()
        );
        assert_eq!(
            controller.two_factor_action_error(),
            Some(&TwoFactorActionError::RateLimited)
        );
        assert_eq!(controller.two_factor_pending(), None);
        assert!(
            controller.two_factor_setup().is_some(),
            "setup survives a retryable failure"
        );
        assert!(
            matches!(controller.two_factor_status_phase(), TwoFactorStatusPhase::Loaded(status) if !status.enabled)
        );

        // 503 key unavailable is equally visible and retryable.
        source.state.lock().expect("fake state").two_factor_enable =
            Err(two_factor_http(503, TWO_FACTOR_KEY_UNAVAILABLE_CODE));
        let ticket = controller
            .begin_two_factor_enable("123456")
            .expect("enable retries");
        let result = block_on(source.enable_two_factor("123456"));
        controller.finish_two_factor_enable(ticket, result);
        assert_eq!(
            controller.two_factor_action_error(),
            Some(&TwoFactorActionError::KeyUnavailable)
        );
        assert!(controller.two_factor_setup().is_some());
        assert!(controller.clear_two_factor_action_error());
        assert!(!controller.clear_two_factor_action_error());

        // A 409 setup_required means the local setup is stale and must be dropped.
        source.state.lock().expect("fake state").two_factor_enable =
            Err(two_factor_http(409, TWO_FACTOR_SETUP_REQUIRED_CODE));
        let ticket = controller
            .begin_two_factor_enable("123456")
            .expect("enable retries");
        let result = block_on(source.enable_two_factor("123456"));
        controller.finish_two_factor_enable(ticket, result);
        assert_eq!(
            controller.two_factor_action_error(),
            Some(&TwoFactorActionError::SetupRequired)
        );
        assert!(controller.two_factor_setup().is_none());
        assert!(
            matches!(controller.two_factor_status_phase(), TwoFactorStatusPhase::Loaded(status) if !status.enabled)
        );
    }

    #[test]
    fn two_factor_regenerate_and_disable_verify_the_password_only_when_one_exists() {
        let source = Arc::new(FakeSource::new(user()));
        source.state.lock().expect("fake state").two_factor_status = Ok(enabled_status());
        let mut controller = ready_two_factor_controller(&source);
        assert!(matches!(
            controller.two_factor_status_phase(),
            TwoFactorStatusPhase::Loaded(status) if status.enabled
        ));

        // Password-protected account: missing password fails locally with no request.
        assert!(controller.begin_two_factor_regenerate("").is_none());
        assert_eq!(
            controller.two_factor_action_error(),
            Some(&TwoFactorActionError::CurrentPasswordRequired)
        );
        assert!(source.two_factor_regenerate_calls().is_empty());

        let ticket = controller
            .begin_two_factor_regenerate("Confirm-Pass1!")
            .expect("password starts regenerate");
        assert_eq!(
            controller.two_factor_pending(),
            Some(TwoFactorOperation::Regenerate)
        );
        let result = block_on(source.regenerate_two_factor_recovery_codes(Some("Confirm-Pass1!")));
        assert!(
            controller
                .finish_two_factor_regenerate(ticket, result)
                .is_empty()
        );
        assert_eq!(
            source.two_factor_regenerate_calls(),
            vec![Some("Confirm-Pass1!".to_owned())]
        );
        assert_eq!(
            controller.two_factor_recovery_codes(),
            Some(&["NEW1-AAAA-BBBB".to_owned()][..])
        );
        assert!(matches!(
            controller.two_factor_status_phase(),
            TwoFactorStatusPhase::Loaded(status) if status.enabled && status.recovery_codes_left == 1
        ));

        // Disable also requires the password; 401 ends the whole session.
        assert!(controller.begin_two_factor_disable("").is_none());
        assert_eq!(
            controller.two_factor_action_error(),
            Some(&TwoFactorActionError::CurrentPasswordRequired)
        );
        assert!(source.two_factor_disable_calls().is_empty());
        source.state.lock().expect("fake state").two_factor_disable =
            Err(two_factor_http(401, "unauthorized"));
        let ticket = controller
            .begin_two_factor_disable("Confirm-Pass1!")
            .expect("password starts disable");
        let result = block_on(source.disable_two_factor(Some("Confirm-Pass1!")));
        let events = controller.finish_two_factor_disable(ticket, result);
        assert_eq!(events, vec![ProfileEvent::Unauthenticated]);
        assert_eq!(controller.phase(), &ProfilePhase::Unauthenticated);
        assert_eq!(
            controller.two_factor_status_phase(),
            &TwoFactorStatusPhase::NotLoaded
        );
        assert!(controller.two_factor_recovery_codes().is_none());

        // A fresh controller with a passwordless account skips re-authentication.
        let mut passwordless = user();
        passwordless.password_set = Some(false);
        let source = Arc::new(FakeSource::new(passwordless));
        source.state.lock().expect("fake state").two_factor_status = Ok(enabled_status());
        let mut controller = ready_two_factor_controller(&source);
        let ticket = controller
            .begin_two_factor_regenerate("")
            .expect("passwordless regenerate starts with no password");
        let result = block_on(source.regenerate_two_factor_recovery_codes(None));
        assert!(
            controller
                .finish_two_factor_regenerate(ticket, result)
                .is_empty()
        );
        let ticket = controller
            .begin_two_factor_disable("")
            .expect("passwordless disable starts with no password");
        let result = block_on(source.disable_two_factor(None));
        let events = controller.finish_two_factor_disable(ticket, result);
        assert!(events.is_empty());
        assert_eq!(controller.phase(), &ProfilePhase::Ready);
        assert!(matches!(
            controller.two_factor_status_phase(),
            TwoFactorStatusPhase::Loaded(status) if !status.enabled
        ));
        assert!(controller.two_factor_recovery_codes().is_none());
        assert_eq!(
            source.two_factor_regenerate_calls(),
            vec![None],
            "the passwordless path sends None"
        );
        assert_eq!(source.two_factor_disable_calls(), vec![None]);
    }

    #[test]
    fn two_factor_load_failures_are_retryable_and_401_ends_the_session() {
        let source = Arc::new(FakeSource::new(user()));
        let mut controller = ready_controller(&source);
        source.state.lock().expect("fake state").two_factor_status =
            Err(two_factor_http(429, "too_many_requests"));
        let ticket = controller.begin_two_factor_load().expect("load starts");
        let result = block_on(source.two_factor_status());
        assert!(controller.finish_two_factor_load(ticket, result).is_empty());
        assert_eq!(
            controller.two_factor_status_phase(),
            &TwoFactorStatusPhase::Failed(ProfileError {
                kind: ProfileErrorKind::RateLimited,
                status: Some(429),
            })
        );
        assert_eq!(controller.phase(), &ProfilePhase::Ready);
        assert!(
            controller.begin_two_factor_setup().is_none(),
            "setup is unavailable until a real status is loaded"
        );

        // Retry with a 503 key outage: still a visible, retryable status failure.
        source.state.lock().expect("fake state").two_factor_status =
            Err(two_factor_http(503, TWO_FACTOR_KEY_UNAVAILABLE_CODE));
        let ticket = controller.begin_two_factor_load().expect("retry starts");
        let result = block_on(source.two_factor_status());
        controller.finish_two_factor_load(ticket, result);
        assert!(matches!(
            controller.two_factor_status_phase(),
            TwoFactorStatusPhase::Failed(ProfileError {
                kind: ProfileErrorKind::Server,
                status: Some(503),
            })
        ));
        assert_eq!(controller.phase(), &ProfilePhase::Ready);

        // Retry succeeds and reports pending separately from enabled.
        source.state.lock().expect("fake state").two_factor_status = Ok(TwoFactorStatus {
            pending: true,
            key_available: false,
            ..disabled_status()
        });
        let ticket = controller.begin_two_factor_load().expect("retry starts");
        let result = block_on(source.two_factor_status());
        controller.finish_two_factor_load(ticket, result);
        assert!(matches!(
            controller.two_factor_status_phase(),
            TwoFactorStatusPhase::Loaded(status) if status.pending && !status.enabled && !status.key_available
        ));

        // A 401 on the status load ends the session and emits the auth event.
        let ticket = controller.begin_two_factor_load().expect("refresh starts");
        let events =
            controller.finish_two_factor_load(ticket, Err(two_factor_http(401, "unauthorized")));
        assert_eq!(events, vec![ProfileEvent::Unauthenticated]);
        assert_eq!(controller.phase(), &ProfilePhase::Unauthenticated);
        assert!(controller.user().is_none());
        assert_eq!(
            controller.two_factor_status_phase(),
            &TwoFactorStatusPhase::NotLoaded
        );
        assert!(controller.two_factor_recovery_codes().is_none());
    }

    #[test]
    fn api_keys_load_and_create_reveal_the_plaintext_only_until_closed() {
        let source = Arc::new(FakeSource::new(user()));
        source.set_api_keys_result(Ok(vec![
            api_key_fixture("ak_active", "laptop", None),
            revoked_api_key_fixture("ak_revoked", "old laptop"),
        ]));
        let mut controller = ready_controller(&source);
        assert_eq!(controller.api_keys_phase(), &ApiKeysPhase::NotLoaded);
        assert_eq!(controller.api_key_scope_selection(), [true, false, false]);

        let ticket = controller
            .begin_api_keys_load()
            .expect("ready controller can load API keys");
        assert_eq!(controller.api_keys_phase(), &ApiKeysPhase::Loading);
        assert!(
            controller.begin_api_keys_load().is_none(),
            "duplicate list loads are rejected while one is in flight"
        );
        let result = block_on(source.list_api_keys());
        assert!(controller.finish_api_keys_load(ticket, result).is_empty());
        assert_eq!(source.api_key_list_calls(), 1);
        match controller.api_keys_phase() {
            ApiKeysPhase::Loaded(keys) => {
                assert_eq!(keys.len(), 2);
                assert!(!keys[0].is_revoked());
                assert!(keys[1].is_revoked());
                assert_eq!(keys[0].name, "laptop");
                assert!(!keys[0].masked_key.is_empty());
                let debug = format!("{keys:?}");
                assert!(!debug.contains(API_KEY_FIXTURE));
                assert!(!debug.to_ascii_lowercase().contains("keyhash"));
                assert!(!debug.to_ascii_lowercase().contains("key_hash"));
            }
            other => panic!("expected loaded API keys, got {other:?}"),
        }
        assert_eq!(controller.selected_api_key_scopes(), ["chat:read"]);

        let scopes = controller.selected_api_key_scopes();
        let ticket = controller
            .begin_api_key_create("  laptop  ", &scopes)
            .expect("create starts with the default least-privilege scope");
        assert_eq!(controller.api_key_pending(), Some(ApiKeyOperation::Create));
        assert!(controller.account_busy());
        assert!(controller.api_key_created().is_none());
        assert!(
            controller
                .begin_api_key_create("another", &scopes)
                .is_none(),
            "duplicate create submission is rejected while busy"
        );
        assert!(
            controller.begin_api_keys_load().is_none(),
            "refresh is rejected while a create is in flight"
        );
        assert!(!controller.request_api_key_revoke("ak_active"));

        let result = block_on(source.create_api_key("laptop", &scopes));
        assert!(controller.finish_api_key_create(ticket, result).is_empty());
        assert_eq!(
            source.api_key_create_calls(),
            vec![("laptop".to_owned(), vec!["chat:read".to_owned()])]
        );
        assert_eq!(controller.api_key_pending(), None);
        assert!(!controller.account_busy());
        assert_eq!(controller.api_key_action_error(), None);
        let created = controller
            .api_key_created()
            .expect("successful create keeps the one-time key for display");
        assert_eq!(created.key, API_KEY_FIXTURE);
        assert_eq!(created.api_key.id, "ak_created");
        let created_debug = format!("{created:?}");
        assert!(!created_debug.contains(API_KEY_FIXTURE));
        assert!(created_debug.contains("<redacted>"));
        assert_eq!(controller.api_key_scope_selection(), [true, false, false]);
        match controller.api_keys_phase() {
            ApiKeysPhase::Loaded(keys) => {
                assert_eq!(keys.len(), 3);
                assert_eq!(keys[0].id, "ak_created");
                assert!(keys.iter().all(|key| key.id != "missing"));
            }
            other => panic!("created metadata must appear in the loaded list, got {other:?}"),
        }

        let mut copied = Vec::new();
        assert!(controller.copy_created_api_key(|key| copied.push(key.to_owned())));
        assert_eq!(copied, [API_KEY_FIXTURE.to_owned()]);

        assert!(controller.dismiss_created_api_key());
        assert!(controller.api_key_created().is_none());
        assert!(!controller.dismiss_created_api_key());
        let mut called = false;
        assert!(!controller.copy_created_api_key(|_| called = true));
        assert!(
            !called,
            "copy must not run after the one-time key is closed"
        );

        let ticket = controller
            .begin_api_keys_load()
            .expect("refresh after closing starts");
        let result = block_on(source.list_api_keys());
        controller.finish_api_keys_load(ticket, result);
        assert!(
            controller.api_key_created().is_none(),
            "a refreshed list must never replay a plaintext key"
        );
    }

    #[test]
    fn api_key_selection_validation_refresh_and_failures_never_reveal_a_key() {
        let source = Arc::new(FakeSource::new(user()));
        let mut controller = ready_api_keys_controller(&source);
        assert_eq!(
            controller.api_keys_phase(),
            &ApiKeysPhase::Loaded(Vec::new())
        );
        assert_eq!(controller.api_key_scope_selection(), [true, false, false]);

        assert!(controller.toggle_api_key_scope("tools:execute"));
        assert_eq!(controller.api_key_scope_selection(), [true, false, true]);
        assert_eq!(
            controller.selected_api_key_scopes(),
            ["chat:read", "tools:execute"]
        );
        assert!(controller.toggle_api_key_scope("chat:read"));
        assert_eq!(controller.api_key_scope_selection(), [false, false, true]);
        assert!(
            !controller.toggle_api_key_scope("admin:write"),
            "unknown or administrative scopes are not selectable"
        );
        assert_eq!(controller.api_key_scope_selection(), [false, false, true]);
        assert!(controller.toggle_api_key_scope("tools:execute"));
        assert_eq!(controller.selected_api_key_scopes(), Vec::<String>::new());

        assert!(
            controller.begin_api_key_create("laptop", &[]).is_none(),
            "a create with no scopes fails locally"
        );
        assert_eq!(
            controller.api_key_action_error(),
            Some(&ApiKeyActionError::ScopesRequired)
        );
        assert!(source.api_key_create_calls().is_empty());
        assert!(controller.api_key_created().is_none());

        assert!(controller.toggle_api_key_scope("chat:read"));
        let scopes = controller.selected_api_key_scopes();
        create_api_key_through_controller(&mut controller, &source, "  laptop  ", &scopes);
        assert!(controller.api_key_created().is_some());

        assert!(
            controller.toggle_api_key_scope("chat:write"),
            "changing the next operation's scopes clears the old reveal"
        );
        assert!(controller.api_key_created().is_none());
        assert_eq!(controller.api_key_scope_selection(), [true, true, false]);

        let scopes = controller.selected_api_key_scopes();
        create_api_key_through_controller(&mut controller, &source, "laptop", &scopes);
        assert!(controller.api_key_created().is_some());
        let ticket = controller.begin_api_keys_load().expect("refresh starts");
        assert!(
            controller.api_key_created().is_none(),
            "starting a refresh immediately drops the plaintext"
        );
        let result = block_on(source.list_api_keys());
        controller.finish_api_keys_load(ticket, result);
        assert_eq!(source.api_key_list_calls(), 2);

        let scopes = controller.selected_api_key_scopes();
        create_api_key_through_controller(&mut controller, &source, "laptop", &scopes);
        assert!(controller.api_key_created().is_some());
        let scopes = controller.selected_api_key_scopes();
        let ticket = controller
            .begin_api_key_create("second", &scopes)
            .expect("new create starts");
        assert!(
            controller.api_key_created().is_none(),
            "starting a new operation discards the prior plaintext"
        );
        source.set_api_key_create_result(Err(api_key_http(429, "too_many_requests")));
        let result = block_on(source.create_api_key("second", &scopes));
        assert!(controller.finish_api_key_create(ticket, result).is_empty());
        assert_eq!(
            controller.api_key_action_error(),
            Some(&ApiKeyActionError::RateLimited)
        );
        assert!(controller.api_key_created().is_none());
        assert!(!controller.copy_created_api_key(|_| panic!("must not copy")));

        let calls_before_local_validation = source.api_key_create_calls().len();
        let scopes = controller.selected_api_key_scopes();
        assert!(controller.begin_api_key_create("   ", &scopes).is_none());
        assert_eq!(
            controller.api_key_action_error(),
            Some(&ApiKeyActionError::NameRequired)
        );
        let too_long = "n".repeat(129);
        assert!(
            controller
                .begin_api_key_create(&too_long, &scopes)
                .is_none()
        );
        assert_eq!(
            controller.api_key_action_error(),
            Some(&ApiKeyActionError::NameTooLong)
        );
        assert_eq!(
            source.api_key_create_calls().len(),
            calls_before_local_validation,
            "invalid names fail locally without a request"
        );

        source.set_api_key_create_result(Ok(CreatedApiKey {
            api_key: api_key_fixture("ak_bad", "bad", None),
            key: "chiron_ak_not_a_complete_key".to_owned(),
        }));
        let ticket = controller
            .begin_api_key_create("bad", &scopes)
            .expect("create starts so the malformed result can be rejected");
        let result = block_on(source.create_api_key("bad", &scopes));
        assert!(controller.finish_api_key_create(ticket, result).is_empty());
        assert_eq!(
            controller.api_key_action_error(),
            Some(&ApiKeyActionError::Client(ProfileError {
                kind: ProfileErrorKind::InvalidResponse,
                status: None,
            }))
        );
        assert!(
            controller.api_key_created().is_none(),
            "a malformed create response with no valid complete key must not be revealed"
        );
        assert!(!controller.copy_created_api_key(|_| panic!("must not copy")));
    }

    #[test]
    fn api_key_revoke_requires_confirmation_and_only_applies_a_matching_server_receipt() {
        let source = Arc::new(FakeSource::new(user()));
        source.set_api_keys_result(Ok(vec![
            api_key_fixture("ak_active", "laptop", None),
            revoked_api_key_fixture("ak_revoked", "old laptop"),
            api_key_fixture("ak_second", "desktop", None),
        ]));
        let mut controller = ready_api_keys_controller(&source);

        assert!(
            !controller.request_api_key_revoke("ak_revoked"),
            "an already revoked key cannot enter the revoke flow"
        );
        assert!(controller.api_key_revoke_confirm().is_none());
        assert!(
            !controller.request_api_key_revoke("ak_missing"),
            "unknown ids cannot enter the revoke flow"
        );
        assert!(controller.request_api_key_revoke("ak_active"));
        assert_eq!(controller.api_key_revoke_confirm(), Some("ak_active"));
        assert!(
            source.api_key_revoke_calls().is_empty(),
            "the first click must not send a network request"
        );
        assert!(
            !controller.request_api_key_revoke("ak_active"),
            "the same pending confirmation is not queued twice"
        );

        let ticket = controller
            .begin_api_key_revoke()
            .expect("second confirmation starts the request");
        assert_eq!(controller.api_key_pending(), Some(ApiKeyOperation::Revoke));
        assert_eq!(controller.api_key_revoke_target(), Some("ak_active"));
        assert!(controller.account_busy());
        assert!(controller.begin_api_key_revoke().is_none());
        assert!(controller.begin_api_keys_load().is_none());
        assert!(!controller.cancel_api_key_revoke());
        assert!(!controller.request_api_key_revoke("ak_second"));

        let result = block_on(source.revoke_api_key("ak_active"));
        assert!(controller.finish_api_key_revoke(ticket, result).is_empty());
        assert_eq!(source.api_key_revoke_calls(), ["ak_active"]);
        assert_eq!(controller.api_key_pending(), None);
        assert_eq!(controller.api_key_revoke_confirm(), None);
        assert_eq!(controller.api_key_revoke_target(), None);
        assert!(controller.take_api_key_refresh_request());
        assert!(!controller.take_api_key_refresh_request());
        match controller.api_keys_phase() {
            ApiKeysPhase::Loaded(keys) => {
                let key = keys
                    .iter()
                    .find(|key| key.id == "ak_active")
                    .expect("revoked key stays in the server-backed list");
                assert!(key.revoked);
                assert_eq!(key.revoked_at, Some(1_700_000_000_500));
                assert!(!keys.iter().all(|key| key.revoked));
            }
            other => panic!("expected loaded list after receipt, got {other:?}"),
        }

        // A success-shaped response that does not actually confirm this revocation is rejected.
        assert!(controller.request_api_key_revoke("ak_second"));
        let ticket = controller.begin_api_key_revoke().expect("starts");
        source.set_api_key_revoke_result(Ok(api_key_fixture("ak_second", "desktop", None)));
        let result = block_on(source.revoke_api_key("ak_second"));
        assert!(controller.finish_api_key_revoke(ticket, result).is_empty());
        assert_eq!(
            controller.api_key_action_error(),
            Some(&ApiKeyActionError::Client(ProfileError {
                kind: ProfileErrorKind::InvalidResponse,
                status: None,
            }))
        );
        assert_eq!(controller.api_key_revoke_confirm(), Some("ak_second"));
        assert!(!controller.take_api_key_refresh_request());
        match controller.api_keys_phase() {
            ApiKeysPhase::Loaded(keys) => {
                let key = keys.iter().find(|key| key.id == "ak_second").expect("key");
                assert!(!key.revoked, "list must not change without a real receipt");
                assert!(key.revoked_at.is_none());
            }
            other => panic!("unexpected phase {other:?}"),
        }

        // A real 404 keeps the key active and surfaces its stable classification.
        controller.clear_api_key_action_error();
        let ticket = controller.begin_api_key_revoke().expect("retry starts");
        source.set_api_key_revoke_result(Err(api_key_http(404, "not_found")));
        let result = block_on(source.revoke_api_key("ak_second"));
        controller.finish_api_key_revoke(ticket, result);
        assert_eq!(
            controller.api_key_action_error(),
            Some(&ApiKeyActionError::NotFound)
        );
        assert_eq!(controller.api_key_revoke_confirm(), Some("ak_second"));
        assert!(
            matches!(controller.api_keys_phase(), ApiKeysPhase::Loaded(keys) if !keys.iter().any(|key| key.id == "ak_second" && key.revoked)),
            "a failed revoke never shows the key as revoked"
        );

        // 401 on revoke ends the whole session and clears the confirmation.
        controller.clear_api_key_action_error();
        let ticket = controller.begin_api_key_revoke().expect("next try starts");
        source.set_api_key_revoke_result(Err(ClientError::Unauthenticated(
            "session expired".to_owned(),
        )));
        let result = block_on(source.revoke_api_key("ak_second"));
        let events = controller.finish_api_key_revoke(ticket, result);
        assert_eq!(events, vec![ProfileEvent::Unauthenticated]);
        assert_eq!(controller.phase(), &ProfilePhase::Unauthenticated);
        assert_eq!(controller.api_key_pending(), None);
        assert_eq!(controller.api_key_revoke_confirm(), None);
        assert_eq!(controller.api_key_revoke_target(), None);
        assert_eq!(controller.api_keys_phase(), &ApiKeysPhase::NotLoaded);
        assert!(controller.api_key_created().is_none());
        assert!(!controller.take_api_key_refresh_request());
    }

    #[test]
    fn api_key_list_handles_empty_failures_retries_and_401() {
        let source = Arc::new(FakeSource::new(user()));
        source.set_api_keys_result(Ok(Vec::new()));
        let mut controller = ready_api_keys_controller(&source);
        assert_eq!(
            controller.api_keys_phase(),
            &ApiKeysPhase::Loaded(Vec::new())
        );
        assert!(matches!(
            controller.api_keys_phase(),
            ApiKeysPhase::Loaded(keys) if keys.is_empty()
        ));

        source.set_api_keys_result(Err(api_key_http(429, "too_many_requests")));
        let ticket = controller.begin_api_keys_load().expect("refresh starts");
        let result = block_on(source.list_api_keys());
        controller.finish_api_keys_load(ticket, result);
        assert_eq!(
            controller.api_keys_phase(),
            &ApiKeysPhase::Failed(ApiKeyActionError::RateLimited)
        );
        assert_eq!(controller.phase(), &ProfilePhase::Ready);
        assert!(
            controller
                .begin_api_key_create("laptop", &["chat:read".to_owned()])
                .is_none(),
            "create is unavailable until the list loads"
        );

        source.set_api_keys_result(Err(api_key_http(503, "service_unavailable")));
        let ticket = controller.begin_api_keys_load().expect("retry starts");
        let result = block_on(source.list_api_keys());
        controller.finish_api_keys_load(ticket, result);
        assert_eq!(
            controller.api_keys_phase(),
            &ApiKeysPhase::Failed(ApiKeyActionError::ServiceUnavailable)
        );
        assert_eq!(controller.phase(), &ProfilePhase::Ready);

        source.set_api_keys_result(Ok(vec![api_key_fixture("ak_active", "laptop", None)]));
        let ticket = controller.begin_api_keys_load().expect("retry starts");
        let result = block_on(source.list_api_keys());
        controller.finish_api_keys_load(ticket, result);
        assert!(matches!(
            controller.api_keys_phase(),
            ApiKeysPhase::Loaded(keys) if keys.len() == 1
        ));
        assert_eq!(source.api_key_list_calls(), 4);

        source.set_api_keys_result(Err(ClientError::Unauthenticated(
            "session expired".to_owned(),
        )));
        let ticket = controller.begin_api_keys_load().expect("refresh starts");
        let result = block_on(source.list_api_keys());
        let events = controller.finish_api_keys_load(ticket, result);
        assert_eq!(events, vec![ProfileEvent::Unauthenticated]);
        assert_eq!(controller.phase(), &ProfilePhase::Unauthenticated);
        assert_eq!(controller.api_keys_phase(), &ApiKeysPhase::NotLoaded);
        assert!(controller.api_key_created().is_none());
        assert!(controller.user().is_none());
    }

    #[test]
    fn api_key_errors_are_classified_and_localized_without_echoing_server_text() {
        let cases = [
            (400, "bad_request", ApiKeyActionError::BadRequest),
            (403, "forbidden", ApiKeyActionError::Forbidden),
            (404, "not_found", ApiKeyActionError::NotFound),
            (409, "conflict", ApiKeyActionError::Conflict),
            (429, "too_many_requests", ApiKeyActionError::RateLimited),
            (
                503,
                "service_unavailable",
                ApiKeyActionError::ServiceUnavailable,
            ),
            (401, "unauthorized", ApiKeyActionError::Unauthenticated),
            (
                500,
                "internal_error",
                ApiKeyActionError::Client(ProfileError {
                    kind: ProfileErrorKind::Server,
                    status: Some(500),
                }),
            ),
        ];
        for (status, code, expected) in cases {
            let error = api_key_http(status, code);
            assert_eq!(ApiKeyActionError::from_client(&error), expected);
            assert_eq!(ApiKeyActionError::from_client(&error), expected);
            for lang in [Lang::ZhCn, Lang::EnUs, Lang::Ar] {
                let message = api_key_action_message(lang, &expected);
                assert!(!message.trim().is_empty());
                assert!(
                    !message.contains("raw-server-marker"),
                    "server text leaked: {message}"
                );
                assert!(
                    !message.contains("sk-live-"),
                    "credential leaked: {message}"
                );
            }
        }
        assert!(
            api_key_action_message(Lang::EnUs, &ApiKeyActionError::Forbidden)
                .contains("manage API keys")
        );
        assert!(
            api_key_action_message(Lang::EnUs, &ApiKeyActionError::NotFound)
                .contains("could not be found")
        );
        assert!(
            api_key_action_message(Lang::EnUs, &ApiKeyActionError::RateLimited)
                .contains("Too many requests")
        );
        assert!(
            api_key_action_message(Lang::EnUs, &ApiKeyActionError::ServiceUnavailable)
                .contains("temporarily unavailable")
        );
        assert!(
            api_key_action_message(Lang::EnUs, &ApiKeyActionError::BadRequest)
                .contains("rejected the request")
        );
        assert_eq!(
            api_key_last_used_text(Lang::EnUs, Some(0)),
            "1970-01-01 00:00:00 UTC"
        );
        for lang in [Lang::ZhCn, Lang::EnUs, Lang::Ar] {
            assert_eq!(
                api_key_last_used_text(lang, None),
                text(lang, ProfileText::ApiKeysNeverUsed)
            );
        }
        assert_eq!(API_KEY_ALLOWED_SCOPES.len(), 3);
        assert!(API_KEY_ALLOWED_SCOPES.contains(&"chat:read"));
        assert!(API_KEY_ALLOWED_SCOPES.contains(&"chat:write"));
        assert!(API_KEY_ALLOWED_SCOPES.contains(&"tools:execute"));
        assert!(!API_KEY_ALLOWED_SCOPES.contains(&"admin:write"));
    }

    #[test]
    fn profile_source_api_key_get_default_fails_closed_as_unsupported() {
        let source = FakeSource::new(user());
        let result = block_on(source.get_api_key("ak_active"));
        assert!(
            matches!(result, Err(ClientError::Unsupported(_))),
            "unexpected API key get result: {result:?}"
        );
    }
}
