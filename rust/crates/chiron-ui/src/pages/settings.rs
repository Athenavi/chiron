//! DSH 风格 Settings 页面（Appearance / Language / 账户）。
//!
//! 本文件是 Settings 页面在 DSH 全量视觉重构中的**自包含实现**：不读取 [`crate::shell::AppShell`]
//! 的任何私有字段，只依赖传入的 `ChironClient`、当前 `ThemeName` 与 `Lang`。桌面端与 wasm
//! 复用同一实现（仅 boxed future 的 `Send` 约束按目标端切换）。
//!
//! # 真实行为
//!
//! - 页面创建时若拿到 client，会立刻调用 `get_preferences()`；失败不会把默认值写回状态。
//! - 主题/语言切换先更新选项的选中态（[`SettingsState::selected_theme`] /
//!   [`SettingsState::selected_language`]），再调用 `save_preferences()`。只有保存成功且服务端返回的
//!   DTO 才成为新的已保存值（[`SettingsState::theme`] / [`SettingsState::language`]）；失败
//!   （400/401/403/500/网络/非法返回值）回滚到上次已保存值并保留可读错误。
//! - `Unauthenticated` 会触发 [`SettingsEvent::AuthRequired`]，登录流程仍由 Shell 负责。
//! - 账户区块只在 `current_session()` 返回了真实 `AuthUser` 且包含邮箱/姓名/角色时出现。
//!   带 `client: None` 时页面只显示不可用错误，不提供任何假保存。
//!
//! # Shell 接入
//!
//! ```ignore
//! // Shell 应新增一个字段：settings: Entity<SettingsPage>（或其 Option）。进入 Settings 时创建：
//! let settings = cx.new(|cx| SettingsPage::new(self.client.clone(), self.dsh.name, self.lang, cx));
//! // 创建后立刻订阅；加载结果是异步事件，不会在 cx.new 返回前同步触发。
//! let subscription = cx.subscribe(&settings, |shell: &mut AppShell, _page, event: &SettingsEvent, cx| {
//!     match event {
//!         SettingsEvent::PreferencesLoaded { theme, language }
//!         | SettingsEvent::PreferencesSaved { theme, language } => {
//!             // 使用页面确认后的值同步应用根主题与语言。
//!             shell.set_theme(*theme);
//!             shell.set_lang(*language);
//!             // 阿拉伯语需要 RTL：沿用 Shell 现有 sync_layout_direction(*language, cx)。
//!             sync_layout_direction(*language, cx);
//!             cx.notify();
//!         }
//!         SettingsEvent::AuthRequired => {
//!             // 打开登录流程 / 跳转登录页；页面自身保持 401 错误态。
//!         }
//!     }
//! });
//! // 渲染：root 为 size_full，会填满 AppShell 的页面容器并自行滚动。
//! // self.settings.update(cx, |_page, cx| cx.notify()) 由页面自己的监听器触发。
//! ```
//!
//! 说明：示例中的 `sync_layout_direction` 是现 `shell.rs` 内的私有辅助函数，Shell owner 需调用
//! 自己的等价逻辑（`Lang::Ar` 对应 `LayoutDirection::Rtl`）。本页面的行/选项布局使用
//! `flex_row_dir(cx)`，因此依赖 Shell 把全局布局方向同步为当前已确认语言的方向。
//!
//! # 明确未提供
//!
//! 2FA、字体缩放、键盘快捷键没有真实后端；页面不渲染假开关，只在页尾说明。
//! Provider/模型配置不在本页重复，真实入口是独立的 Models 页面。
//! 账户编辑、登出、头像上传与安全设置属于 Profile/登录流程，未在此页实现。

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use chiron_client::{
    AuthUser, ChironClient, ClientError, LANGUAGE_AR, LANGUAGE_EN_US, LANGUAGE_ZH_CN, ServerMeta,
    UserPreferences,
};
use gpui_kit::base::{LogicalStyledExt as _, StyledExt as _};
use gpui_kit::component::input::InputState;
use gpui_kit::prelude::{
    FluentBuilder as _, InteractiveElement as _, StatefulInteractiveElement as _,
};
use gpui_kit::*;

use crate::VERSION;
use crate::components::{
    Button, ButtonSize, ButtonVariant, InputField, apply_type, color, focus_ring,
};
use crate::dsh_theme::{DshPalette, dsh_theme_for};
use crate::dsh_tokens::{
    DSH_HAIRLINE_WIDTH, DSH_RADIUS_LG, DSH_RADIUS_XL, DSH_SPACE_4, DSH_SPACE_6, DSH_SPACE_8,
    DSH_SPACE_10, DSH_SPACE_12, DSH_SPACE_16, DSH_SPACE_20, DSH_SPACE_24, DSH_TYPE_COMPACT_STRONG,
    DSH_TYPE_CONTROL_STRONG, DSH_TYPE_MICRO, DSH_TYPE_MICRO_STRONG, DSH_TYPE_SMALL,
    DSH_TYPE_SMALL_STRONG, DSH_TYPE_TITLE_L,
};
use crate::i18n::{Lang, Msg, tr};
use crate::icons::{Icon, IconKind};
use crate::theme::ThemeName;

/// Settings 内容列最大宽度（DSH `ModelsSection`/General section 的 720px）。
const SETTINGS_CONTENT_WIDTH: f32 = 720.0;

// ---------------------------------------------------------------------------
// 数据源抽象
// ---------------------------------------------------------------------------

/// Settings 页面需要的 boxed future。
///
/// native（含桌面）上的 `ChironClient` future 是 `Send`，wasm 上不是；这里与
/// `ChironClient` 保持同样的目标端约束，页面因此可以在双端共用。
#[cfg(not(target_arch = "wasm32"))]
pub type SettingsFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;
/// Settings 页面需要的 boxed future（wasm 版，不要求 `Send`）。
#[cfg(target_arch = "wasm32")]
pub type SettingsFuture<'a, T> = Pin<Box<dyn Future<Output = T> + 'a>>;

/// 页面依赖的最小数据源抽象（三个真实调用）。
///
/// 生产环境由 [`SettingsPage::new`] 把 `Option<Arc<dyn ChironClient>>` 包成实现；测试可用本地
/// 最小 fake 实现本 trait，不需要网络或真实 UI 替身。
pub trait SettingsDataSource: Send + Sync {
    /// 对应 `ChironClient::get_preferences`（`GET /v1/preferences`）。
    fn get_preferences<'a>(&'a self) -> SettingsFuture<'a, Result<UserPreferences, ClientError>>;
    /// 对应 `ChironClient::save_preferences`（`PUT /v1/preferences`）。
    fn save_preferences<'a>(
        &'a self,
        preferences: &'a UserPreferences,
    ) -> SettingsFuture<'a, Result<UserPreferences, ClientError>>;
    /// 对应 `ChironClient::current_session`（`GET /v1/auth/session`），仅用于可选账户区块。
    fn current_user<'a>(&'a self) -> SettingsFuture<'a, Result<AuthUser, ClientError>>;

    /// 对应 `ChironClient::server_meta`（未认证的 `GET /v1/meta`）。默认实现声明不可用，
    /// 仅供真实客户端适配器覆盖；设置页不会因此显示伪造的服务器信息。
    fn server_meta<'a>(&'a self) -> SettingsFuture<'a, Result<ServerMeta, ClientError>> {
        Box::pin(async {
            Err(ClientError::Unsupported(
                "server metadata is not available from this settings source".to_owned(),
            ))
        })
    }
}

struct ClientSettingsSource(Arc<dyn ChironClient>);

impl SettingsDataSource for ClientSettingsSource {
    fn get_preferences<'a>(&'a self) -> SettingsFuture<'a, Result<UserPreferences, ClientError>> {
        Box::pin(async move { self.0.get_preferences().await })
    }

    fn save_preferences<'a>(
        &'a self,
        preferences: &'a UserPreferences,
    ) -> SettingsFuture<'a, Result<UserPreferences, ClientError>> {
        Box::pin(async move { self.0.save_preferences(preferences).await })
    }

    fn current_user<'a>(&'a self) -> SettingsFuture<'a, Result<AuthUser, ClientError>> {
        Box::pin(async move { self.0.current_session().await })
    }

    fn server_meta<'a>(&'a self) -> SettingsFuture<'a, Result<ServerMeta, ClientError>> {
        Box::pin(async move { self.0.server_meta().await })
    }
}

// ---------------------------------------------------------------------------
// 桌面连接设置（config.json v2 的连接槽）
// ---------------------------------------------------------------------------

/// 连接模式；与桌面配置的 `connection.mode` 一一对应。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ConnectionMode {
    /// 使用内嵌回环网关。
    #[default]
    Local,
    /// 显式连接远程服务器。
    Remote,
}

impl ConnectionMode {
    /// 两种模式的展示顺序。
    pub const ALL: [Self; 2] = [Self::Local, Self::Remote];

    /// 稳定的配置/无障碍标识。
    pub const fn id(self) -> &'static str {
        match self {
            Self::Local => "local",
            Self::Remote => "remote",
        }
    }
}

/// 桌面 `config.json` v2 的 `connection` 槽。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ConnectionSettings {
    /// local 或 remote。
    pub mode: ConnectionMode,
    /// remote 模式下必填的服务器基址；local 模式下必须为 `None`。
    pub api_url: Option<String>,
    /// 仅 remote 模式的明文 HTTP 显式选择；HTTPS/local 必须为 `false`。
    pub allow_insecure: bool,
}

impl ConnectionSettings {
    /// 构造一组连接值。
    pub fn new(mode: ConnectionMode, api_url: Option<String>, allow_insecure: bool) -> Self {
        Self {
            mode,
            api_url,
            allow_insecure,
        }
    }
}

/// 宿主提供的连接配置读写接口。
///
/// 桌面端用真实 `config.json` v2 实现；浏览器壳没有该文件，因此不注入本接口，页面也
/// 不显示连接设置，而不是渲染一个假开关。保存只更新 `connection` 槽，不改动用户的其他
/// 桌面配置；下次启动时生效。
pub trait ConnectionSettingsSource: Send + Sync {
    /// 读取当前生效的连接配置。
    fn load(&self) -> Result<ConnectionSettings, String>;
    /// 校验并持久化连接配置，返回实际写入的值。
    fn save(&self, settings: &ConnectionSettings) -> Result<ConnectionSettings, String>;
}

/// 连接设置保存后的用户可见状态。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConnectionNotice {
    /// 已真实写入 `config.json`。
    Saved,
    /// 宿主拒绝或写入失败，文本已由宿主给出（不含凭据）。
    Error(String),
}

/// 连接设置的可编辑草稿；已保存值只有在宿主确认后才会更新。
#[derive(Debug, Clone, PartialEq, Eq)]
struct ConnectionEditor {
    draft: ConnectionSettings,
    saved: ConnectionSettings,
    notice: Option<ConnectionNotice>,
}

impl ConnectionEditor {
    fn from_saved(saved: ConnectionSettings) -> Self {
        Self {
            draft: saved.clone(),
            saved,
            notice: None,
        }
    }

    fn set_mode(&mut self, mode: ConnectionMode) {
        self.draft.mode = mode;
        self.notice = None;
    }

    fn set_allow_insecure(&mut self, allow: bool) {
        self.draft.allow_insecure = allow;
        self.notice = None;
    }

    /// 把当前草稿与 URL 输入变成真实提交值：local 模式绝不携带远程字段。
    fn target(&self, raw_url: &str) -> ConnectionSettings {
        let api_url = match self.draft.mode {
            ConnectionMode::Local => None,
            ConnectionMode::Remote => {
                let trimmed = raw_url.trim();
                (!trimmed.is_empty()).then(|| trimmed.to_owned())
            }
        };
        ConnectionSettings {
            mode: self.draft.mode,
            api_url,
            allow_insecure: self.draft.mode == ConnectionMode::Remote && self.draft.allow_insecure,
        }
    }

    fn apply_save(&mut self, result: Result<ConnectionSettings, String>) {
        match result {
            Ok(saved) => {
                self.draft = saved.clone();
                self.saved = saved;
                self.notice = Some(ConnectionNotice::Saved);
            }
            Err(error) => self.notice = Some(ConnectionNotice::Error(error)),
        }
    }

    fn saved(&self) -> &ConnectionSettings {
        &self.saved
    }
}

// ---------------------------------------------------------------------------
// 已校验的偏好值与错误
// ---------------------------------------------------------------------------

/// 通过服务端契约校验后的主题 + 语言。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SettingsValues {
    /// 已确认/待保存的主题。
    pub theme: ThemeName,
    /// 已确认/待保存的语言。
    pub language: Lang,
}

impl SettingsValues {
    /// 构造一组值。
    pub const fn new(theme: ThemeName, language: Lang) -> Self {
        Self { theme, language }
    }

    /// 转为传给 `save_preferences` 的 DTO。
    pub fn to_preferences(self) -> UserPreferences {
        UserPreferences::new(self.theme.id(), self.language.tag())
    }

    /// 校验服务端返回的 DTO。
    ///
    /// 只接受契约里的精确 wire 值（`chiron-dark`/`chiron-light` 与 `zh-CN`/`en-US`/`ar`）。
    /// 无法识别的值返回 `None`，调用方据此报错并保留旧值，**不会**回退到默认值。
    pub fn from_preferences(preferences: &UserPreferences) -> Option<Self> {
        Some(Self {
            theme: ThemeName::from_id(&preferences.theme)?,
            language: language_from_wire(&preferences.language)?,
        })
    }
}

fn language_from_wire(value: &str) -> Option<Lang> {
    match value {
        LANGUAGE_ZH_CN => Some(Lang::ZhCn),
        LANGUAGE_EN_US => Some(Lang::EnUs),
        LANGUAGE_AR => Some(Lang::Ar),
        _ => None,
    }
}

/// 可读错误分类。渲染层按分类给出三语原因；`status` 另显示 `HTTP xxx`。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SettingsErrorKind {
    /// 未登录或会话失效（401）。
    Unauthenticated,
    /// 无权限（403）。
    Forbidden,
    /// 请求值被拒绝（400/422）。
    BadRequest,
    /// 请求或响应过大（413 / `ResponseTooLarge`）。
    TooLarge,
    /// 服务端失败（5xx）。
    Server,
    /// 网络/超时等传输失败。
    Network,
    /// 服务端返回了无法识别的内容或非法偏好值。
    InvalidResponse,
    /// 当前没有可用的 client/能力（未连接、配置或 unsupported）。
    Unavailable,
    /// 其他未归类的服务端错误。
    Unexpected,
}

/// Settings 读写错误（结构化分类 + 已脱敏的细节）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SettingsError {
    kind: SettingsErrorKind,
    status: Option<u16>,
    detail: String,
}

impl SettingsError {
    /// 从 `ChironClient` 的错误映射；不改写或重试请求。
    pub fn from_client_error(error: &ClientError) -> Self {
        match error {
            ClientError::Unauthenticated(message) => Self {
                kind: SettingsErrorKind::Unauthenticated,
                status: Some(401),
                detail: message.clone(),
            },
            ClientError::HttpStatus {
                status,
                message,
                code,
            } => {
                let kind = match status {
                    400 | 422 => SettingsErrorKind::BadRequest,
                    401 => SettingsErrorKind::Unauthenticated,
                    403 => SettingsErrorKind::Forbidden,
                    413 => SettingsErrorKind::TooLarge,
                    500..=599 => SettingsErrorKind::Server,
                    _ => SettingsErrorKind::Unexpected,
                };
                let detail = match (message, code) {
                    (Some(message), Some(code)) => format!("[{code}] {message}"),
                    (Some(message), None) => message.clone(),
                    (None, Some(code)) => format!("[{code}]"),
                    (None, None) => String::new(),
                };
                Self {
                    kind,
                    status: Some(*status),
                    detail,
                }
            }
            ClientError::Transport { message, .. } => Self {
                kind: SettingsErrorKind::Network,
                status: None,
                detail: message.clone(),
            },
            ClientError::ResponseTooLarge { limit } => Self {
                kind: SettingsErrorKind::TooLarge,
                status: None,
                detail: format!("response exceeds the configured limit of {limit} bytes"),
            },
            ClientError::InvalidResponse(message) => Self {
                kind: SettingsErrorKind::InvalidResponse,
                status: None,
                detail: message.clone(),
            },
            ClientError::Unsupported(message) => Self {
                kind: SettingsErrorKind::Unavailable,
                status: None,
                detail: message.clone(),
            },
            ClientError::Config(message) => Self {
                kind: SettingsErrorKind::Unavailable,
                status: None,
                detail: message.clone(),
            },
        }
    }

    /// 页面没有拿到 client 时使用（不发出网络请求）。
    pub fn unavailable(detail: impl Into<String>) -> Self {
        Self {
            kind: SettingsErrorKind::Unavailable,
            status: None,
            detail: detail.into(),
        }
    }

    fn invalid_response(detail: impl Into<String>) -> Self {
        Self {
            kind: SettingsErrorKind::InvalidResponse,
            status: None,
            detail: detail.into(),
        }
    }

    /// 错误分类。
    pub fn kind(&self) -> SettingsErrorKind {
        self.kind
    }

    /// HTTP 状态码（仅 HTTP 失败时存在）。
    pub fn status(&self) -> Option<u16> {
        self.status
    }

    /// 客户端已脱敏/截断的细节，供诊断与测试；页面只显示本地化原因与状态码。
    pub fn detail(&self) -> &str {
        &self.detail
    }

    /// 是否需要 Shell 交给登录流程处理。
    pub fn requires_auth(&self) -> bool {
        self.kind == SettingsErrorKind::Unauthenticated
    }
}

impl From<ClientError> for SettingsError {
    fn from(error: ClientError) -> Self {
        Self::from_client_error(&error)
    }
}

// ---------------------------------------------------------------------------
// 状态机
// ---------------------------------------------------------------------------

/// 初始偏好加载阶段。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingsLoadPhase {
    /// 尚未触发过加载。
    Idle,
    /// `get_preferences()` 正在进行。
    Loading,
    /// 已成功加载；可编辑。
    Loaded,
    /// 加载失败；不可编辑，可重试。
    Failed,
}

/// 可选账户区块的状态。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SettingsAccountState {
    /// 未开始加载。
    Idle,
    /// `current_session()` 正在进行（区块保持隐藏）。
    Loading,
    /// 已取得真实身份（区块只在 DTO 含非空邮箱/姓名/角色时渲染）。
    Loaded(AuthUser),
    /// 身份不可用（失败或 DTO 为空）；区块隐藏。
    Unavailable,
}

impl SettingsAccountState {
    /// 已加载的真实身份。
    pub fn user(&self) -> Option<&AuthUser> {
        match self {
            Self::Loaded(user) => Some(user),
            _ => None,
        }
    }
}

/// 一次加载请求的令牌（用于丢弃过期/重复回包）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SettingsLoadToken {
    generation: u64,
}

/// 一次保存请求的令牌。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SettingsSaveToken {
    generation: u64,
}

/// 一次账户信息请求的令牌。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SettingsAccountToken {
    generation: u64,
}

/// 已开始的一次保存：目标 DTO 与令牌。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SettingsSaveRequest {
    token: SettingsSaveToken,
    target: UserPreferences,
}

impl SettingsSaveRequest {
    /// 传给 `save_preferences` 的目标 DTO。
    pub fn target(&self) -> &UserPreferences {
        &self.target
    }

    /// 保存令牌（测试/诊断）。
    pub fn token(&self) -> SettingsSaveToken {
        self.token
    }
}

/// 状态机动作的结果；页面据此发事件并通知重绘。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SettingsEffect {
    /// 过期/重复的回包，或当前不允许该动作（无状态变化）。
    Ignored,
    /// 偏好已加载，值来自服务端 DTO。
    Loaded(SettingsValues),
    /// 偏好加载失败，值保持不变。
    LoadFailed(SettingsError),
    /// 偏好已保存，值为服务端返回的 DTO。
    Saved(SettingsValues),
    /// 保存失败，选中态已回滚到上次已保存值。
    SaveFailed(SettingsError),
    /// 已加载真实账户信息。
    AccountLoaded,
    /// `current_session()` 成功但没有可展示的真实身份字段。
    AccountUnavailable,
    /// 账户信息加载失败（区块隐藏）；`Unauthenticated` 时 `requires_auth()` 为真。
    AccountFailed(SettingsError),
}

impl SettingsEffect {
    /// 成功加载/保存后的已确认值。
    pub fn values(&self) -> Option<SettingsValues> {
        match self {
            Self::Loaded(values) | Self::Saved(values) => Some(*values),
            _ => None,
        }
    }

    /// 是否需要交给登录流程。
    pub fn requires_auth(&self) -> bool {
        match self {
            Self::LoadFailed(error) | Self::SaveFailed(error) | Self::AccountFailed(error) => {
                error.requires_auth()
            }
            _ => false,
        }
    }
}

/// 顶栏/侧栏等外部入口请求切换偏好后的状态机结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SettingsRequestOutcome {
    /// 没有变化，或正有保存在途（避免并发写入互相覆盖）。
    Ignored,
    /// 首次加载正在进行；请求已暂存，加载成功后会自动保存。
    Queued,
    /// 尚未加载（或上次加载失败）；调用方应触发一次真实加载。
    NeedsLoad,
    /// 立即开始保存，调用方把 `save_preferences` 结果交回 `apply_save`。
    Saving(SettingsSaveRequest),
}

/// 与 GPUI 解耦的 Settings 状态机。
///
/// 不发起 I/O：调用方用 [`Self::begin_load`]/[`Self::begin_theme`]/[`Self::begin_language`]
/// 取得令牌与目标 DTO，完成真实调用后把结果交给对应的 `apply_*`。所有回包都按令牌/在途请求
/// 校验，重复点击与过期结果不会二次应用。
///
/// 状态里同时保存两组值：
/// - 已保存/已确认（[`Self::theme`]、[`Self::language`]）：根主题应使用的值；
/// - 选中的交互状态（[`Self::selected_theme`]、[`Self::selected_language`]）：保存进行中
///   先乐观更新，失败时回到已保存值。
#[derive(Debug, Clone)]
pub struct SettingsState {
    selected: SettingsValues,
    saved: SettingsValues,
    phase: SettingsLoadPhase,
    load_error: Option<SettingsError>,
    save_error: Option<SettingsError>,
    save_success: bool,
    load_flight: Option<SettingsLoadToken>,
    save_flight: Option<SettingsSaveRequest>,
    account: SettingsAccountState,
    account_flight: Option<SettingsAccountToken>,
    /// 加载完成前由外部入口（顶栏/侧栏/静态 Settings）请求的主题。
    pending_theme: Option<ThemeName>,
    /// 加载完成前由外部入口请求的语言。
    pending_language: Option<Lang>,
    next_generation: u64,
}

impl SettingsState {
    /// 用 Shell 当前的主题/语言作为初始“已保存/已确认”值创建状态（此时尚未加载）。
    pub fn new(theme: ThemeName, lang: Lang) -> Self {
        let values = SettingsValues::new(theme, lang);
        Self {
            selected: values,
            saved: values,
            phase: SettingsLoadPhase::Idle,
            load_error: None,
            save_error: None,
            save_success: false,
            load_flight: None,
            save_flight: None,
            account: SettingsAccountState::Idle,
            account_flight: None,
            pending_theme: None,
            pending_language: None,
            next_generation: 0,
        }
    }

    /// 已保存/已确认的主题（服务端最后返回的值，或尚未加载时的构造函数值）。
    pub fn theme(&self) -> ThemeName {
        self.saved.theme
    }

    /// 已保存/已确认的语言。
    pub fn language(&self) -> Lang {
        self.saved.language
    }

    /// 已保存/已确认的值。
    pub fn values(&self) -> SettingsValues {
        self.saved
    }

    /// 当前交互选中（可能是保存进行中的乐观值）的主题。
    pub fn selected_theme(&self) -> ThemeName {
        self.selected.theme
    }

    /// 当前交互选中的语言。
    pub fn selected_language(&self) -> Lang {
        self.selected.language
    }

    /// 当前交互选中的值。
    pub fn selected_values(&self) -> SettingsValues {
        self.selected
    }

    /// 当前加载阶段。
    pub fn load_phase(&self) -> SettingsLoadPhase {
        self.phase
    }

    /// 上次加载失败的可读错误；成功后清空。
    pub fn load_error(&self) -> Option<&SettingsError> {
        self.load_error.as_ref()
    }

    /// 上次保存失败的可读错误；下一次保存开始或成功后清空。
    pub fn save_error(&self) -> Option<&SettingsError> {
        self.save_error.as_ref()
    }

    /// 上一次保存是否成功（仅成功回包后为真；下一次保存开始或重新加载时清空）。
    pub fn save_success(&self) -> bool {
        self.save_success
    }

    /// 可选账户区块状态。
    pub fn account(&self) -> &SettingsAccountState {
        &self.account
    }

    /// 是否已成功加载偏好。
    pub fn is_loaded(&self) -> bool {
        self.phase == SettingsLoadPhase::Loaded
    }

    /// 是否有保存在途（用于“正在保存…”与禁用选项）。
    pub fn is_saving(&self) -> bool {
        self.save_flight.is_some()
    }

    /// 是否允许发起新的选择/保存（已加载、无在途加载/保存）。
    pub fn can_edit(&self) -> bool {
        self.phase == SettingsLoadPhase::Loaded
            && self.load_flight.is_none()
            && self.save_flight.is_none()
    }

    fn next_generation(&mut self) -> u64 {
        self.next_generation = self.next_generation.wrapping_add(1);
        self.next_generation
    }

    /// 开始加载。已在加载/保存中时返回 `None`。
    pub fn begin_load(&mut self) -> Option<SettingsLoadToken> {
        if self.load_flight.is_some() || self.save_flight.is_some() {
            return None;
        }
        let token = SettingsLoadToken {
            generation: self.next_generation(),
        };
        self.load_flight = Some(token);
        self.phase = SettingsLoadPhase::Loading;
        self.load_error = None;
        self.save_error = None;
        self.save_success = false;
        // 重新加载意味着重新确认会话；旧账户信息（包括可能属于上一个会话的）立即隐藏。
        self.account = SettingsAccountState::Idle;
        self.account_flight = None;
        Some(token)
    }

    /// 应用加载结果；失败时保留现有 `saved`/`selected`，绝不写入默认值。
    pub fn apply_load(
        &mut self,
        token: SettingsLoadToken,
        result: Result<UserPreferences, SettingsError>,
    ) -> SettingsEffect {
        if self.load_flight != Some(token) {
            return SettingsEffect::Ignored;
        }
        self.load_flight = None;
        match result {
            Ok(preferences) => match SettingsValues::from_preferences(&preferences) {
                Some(values) => {
                    self.saved = values;
                    self.selected = values;
                    self.phase = SettingsLoadPhase::Loaded;
                    self.load_error = None;
                    self.save_error = None;
                    self.save_success = false;
                    SettingsEffect::Loaded(values)
                }
                None => self.fail_load(SettingsError::invalid_response(
                    "preferences contained an unsupported theme or language",
                )),
            },
            Err(error) => self.fail_load(error),
        }
    }

    fn fail_load(&mut self, error: SettingsError) -> SettingsEffect {
        self.phase = SettingsLoadPhase::Failed;
        self.load_error = Some(error.clone());
        // 加载失败时丢弃排队请求：不能把用户点击“记到”下一次无关的重试上。
        self.pending_theme = None;
        self.pending_language = None;
        SettingsEffect::LoadFailed(error)
    }

    /// 选择主题：未加载、正在保存、或选择与当前选中值相同时返回 `None`（不提交）。
    pub fn begin_theme(&mut self, theme: ThemeName) -> Option<SettingsSaveRequest> {
        let target = SettingsValues {
            theme,
            ..self.selected
        };
        self.begin_save(target)
    }

    /// 选择语言：规则同 [`Self::begin_theme`]。
    pub fn begin_language(&mut self, language: Lang) -> Option<SettingsSaveRequest> {
        let target = SettingsValues {
            language,
            ..self.selected
        };
        self.begin_save(target)
    }

    /// 顶栏/侧栏请求切换主题。
    ///
    /// - 已加载且空闲：走既有 `begin_theme`（乐观选中、单在途保存）。
    /// - 首次加载中：暂存，加载成功后由 [`Self::take_pending_save`] 合并保存。
    /// - 尚未加载/上次失败：返回 [`SettingsRequestOutcome::NeedsLoad`]，由调用方重试加载。
    /// - 保存进行中：忽略，避免并发写入以最后回包为准造成覆盖。
    pub fn request_theme(&mut self, theme: ThemeName) -> SettingsRequestOutcome {
        self.request_change(Some(theme), None)
    }

    /// 顶栏/侧栏请求切换语言；规则同 [`Self::request_theme`]。
    pub fn request_language(&mut self, language: Lang) -> SettingsRequestOutcome {
        self.request_change(None, Some(language))
    }

    fn request_change(
        &mut self,
        theme: Option<ThemeName>,
        language: Option<Lang>,
    ) -> SettingsRequestOutcome {
        if self.save_flight.is_some() {
            return SettingsRequestOutcome::Ignored;
        }
        // 与“当前有效目标”比较：加载中可能已有排队值，用户点回 seed 值必须能撤销它。
        let effective = SettingsValues {
            theme: self.pending_theme.unwrap_or(self.selected.theme),
            language: self.pending_language.unwrap_or(self.selected.language),
        };
        let target = SettingsValues {
            theme: theme.unwrap_or(effective.theme),
            language: language.unwrap_or(effective.language),
        };
        if target == effective {
            return SettingsRequestOutcome::Ignored;
        }
        if self.can_edit() {
            let request = self
                .begin_save(target)
                .expect("can_edit() 且 target 与 selected 不同");
            return SettingsRequestOutcome::Saving(request);
        }
        if let Some(theme) = theme {
            self.pending_theme = Some(theme);
        }
        if let Some(language) = language {
            self.pending_language = Some(language);
        }
        if self.load_flight.is_some() {
            SettingsRequestOutcome::Queued
        } else {
            SettingsRequestOutcome::NeedsLoad
        }
    }

    /// 加载成功后取出排队请求，合并服务端返回的另一个字段并开始保存。
    ///
    /// 只在 `apply_load` 成功返回 `Loaded` 后调用；没有排队请求或合并后与服务端值
    /// 相同（用户要的正是已保存值）时不发起请求。
    pub fn take_pending_save(&mut self) -> Option<SettingsSaveRequest> {
        if !self.can_edit() {
            return None;
        }
        if self.pending_theme.is_none() && self.pending_language.is_none() {
            return None;
        }
        let mut target = self.selected;
        if let Some(theme) = self.pending_theme.take() {
            target.theme = theme;
        }
        if let Some(language) = self.pending_language.take() {
            target.language = language;
        }
        if target == self.selected {
            return None;
        }
        self.begin_save(target)
    }

    fn begin_save(&mut self, target: SettingsValues) -> Option<SettingsSaveRequest> {
        if !self.can_edit() || target == self.selected {
            return None;
        }
        let token = SettingsSaveToken {
            generation: self.next_generation(),
        };
        let request = SettingsSaveRequest {
            token,
            target: target.to_preferences(),
        };
        // 先更新交互状态（乐观），再等真实 save_preferences 的结果。
        self.selected = target;
        self.save_flight = Some(request.clone());
        self.save_error = None;
        self.save_success = false;
        Some(request)
    }

    /// 应用保存结果。
    ///
    /// 成功：服务端返回的 DTO 成为新的已保存值，选中态也同步为它（即使与请求目标不同）。
    /// 失败：选中态回滚到上次已保存值。
    pub fn apply_save(
        &mut self,
        request: SettingsSaveRequest,
        result: Result<UserPreferences, SettingsError>,
    ) -> SettingsEffect {
        if self.save_flight.as_ref() != Some(&request) {
            return SettingsEffect::Ignored;
        }
        self.save_flight = None;
        match result {
            Ok(preferences) => match SettingsValues::from_preferences(&preferences) {
                Some(values) => {
                    self.saved = values;
                    self.selected = values;
                    self.save_success = true;
                    self.save_error = None;
                    SettingsEffect::Saved(values)
                }
                None => self.fail_save(SettingsError::invalid_response(
                    "saved preferences contained an unsupported theme or language",
                )),
            },
            Err(error) => self.fail_save(error),
        }
    }

    fn fail_save(&mut self, error: SettingsError) -> SettingsEffect {
        self.selected = self.saved;
        self.save_error = Some(error.clone());
        self.save_success = false;
        SettingsEffect::SaveFailed(error)
    }

    /// 开始加载账户信息；Loading/Loaded 或已有在途请求时返回 `None`。
    pub fn begin_account_load(&mut self) -> Option<SettingsAccountToken> {
        if self.account_flight.is_some()
            || matches!(
                self.account,
                SettingsAccountState::Loading | SettingsAccountState::Loaded(_)
            )
        {
            return None;
        }
        let token = SettingsAccountToken {
            generation: self.next_generation(),
        };
        self.account = SettingsAccountState::Loading;
        self.account_flight = Some(token);
        Some(token)
    }

    /// 应用账户信息结果；失败或空 DTO 只让区块隐藏，不影响偏好状态。
    pub fn apply_account(
        &mut self,
        token: SettingsAccountToken,
        result: Result<AuthUser, SettingsError>,
    ) -> SettingsEffect {
        if self.account_flight != Some(token) {
            return SettingsEffect::Ignored;
        }
        self.account_flight = None;
        match result {
            Ok(user) if account_has_identity(&user) => {
                self.account = SettingsAccountState::Loaded(user);
                SettingsEffect::AccountLoaded
            }
            Ok(_) => {
                self.account = SettingsAccountState::Unavailable;
                SettingsEffect::AccountUnavailable
            }
            Err(error) => {
                self.account = SettingsAccountState::Unavailable;
                SettingsEffect::AccountFailed(error)
            }
        }
    }
}

fn account_has_identity(user: &AuthUser) -> bool {
    !user.email.trim().is_empty() || !user.name.trim().is_empty() || !user.role.trim().is_empty()
}

// ---------------------------------------------------------------------------
// 页面事件与 GPUI 实体
// ---------------------------------------------------------------------------

/// 页面对外事件，供 Shell 同步真实主题/语言或转入登录流程。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingsEvent {
    /// `get_preferences()` 成功；`theme`/`language` 是服务端返回的已确认值。
    PreferencesLoaded {
        /// 已确认的主题。
        theme: ThemeName,
        /// 已确认的语言。
        language: Lang,
    },
    /// `save_preferences()` 成功；值是服务端返回的 DTO（不是请求目标）。
    PreferencesSaved {
        /// 已确认的主题。
        theme: ThemeName,
        /// 已确认的语言。
        language: Lang,
    },
    /// 任一请求返回 `Unauthenticated`；Shell 应打开登录流程。
    AuthRequired,
}

/// 独立的 Settings 页面实体。
///
/// 构造：`cx.new(|cx| SettingsPage::new(client, theme, lang, cx))`；
/// client 为 `None` 时页面显示“未连接/不可用”错误，不提供可保存的假控件。
/// 创建时会自动开始加载并触发 `get_preferences()`（client 存在时）。
pub struct SettingsPage {
    state: SettingsState,
    source: Option<Arc<dyn SettingsDataSource>>,
    theme_focus: [FocusHandle; 2],
    language_focus: [FocusHandle; 3],
    connection_source: Option<Arc<dyn ConnectionSettingsSource>>,
    connection: Option<ConnectionEditor>,
    connection_load_error: Option<String>,
    connection_url_input: Option<Entity<InputState>>,
    server_meta: ServerMetaState,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ServerMetaState {
    Disabled,
    Loading,
    Loaded(ServerMeta),
    Failed(SettingsError),
}

impl EventEmitter<SettingsEvent> for SettingsPage {}

impl SettingsPage {
    /// 生产构造：传入真实 client、当前主题与语言。`client` 为 `None` 时显示不可用错误。
    ///
    /// 构造时自动加载偏好；Shell 应在 `cx.new` 返回后立即订阅 [`SettingsEvent`]。
    pub fn new(
        client: Option<Arc<dyn ChironClient>>,
        theme: ThemeName,
        lang: Lang,
        cx: &mut Context<Self>,
    ) -> Self {
        let source = client
            .map(|client| Arc::new(ClientSettingsSource(client)) as Arc<dyn SettingsDataSource>);
        Self::with_source(source, theme, lang, cx)
    }

    /// 桌面构造：偏好来源与连接配置来源均由宿主注入。
    ///
    /// `connection_source` 为 `None` 时不显示连接设置（浏览器壳没有桌面 config.json）。
    pub fn new_with_connection(
        client: Option<Arc<dyn ChironClient>>,
        theme: ThemeName,
        lang: Lang,
        connection_source: Option<Arc<dyn ConnectionSettingsSource>>,
        cx: &mut Context<Self>,
    ) -> Self {
        let source = client
            .map(|client| Arc::new(ClientSettingsSource(client)) as Arc<dyn SettingsDataSource>);
        Self::with_sources(source, connection_source, theme, lang, cx)
    }

    /// 可注入数据源的构造（Shell 嵌入/测试替身用）；行为同 [`Self::new`]。
    pub fn with_source(
        source: Option<Arc<dyn SettingsDataSource>>,
        theme: ThemeName,
        lang: Lang,
        cx: &mut Context<Self>,
    ) -> Self {
        Self::with_sources(source, None, theme, lang, cx)
    }

    fn with_sources(
        source: Option<Arc<dyn SettingsDataSource>>,
        connection_source: Option<Arc<dyn ConnectionSettingsSource>>,
        theme: ThemeName,
        lang: Lang,
        cx: &mut Context<Self>,
    ) -> Self {
        let (connection, connection_load_error) = match connection_source.as_ref() {
            Some(connection_source) => match connection_source.load() {
                Ok(settings) => (Some(ConnectionEditor::from_saved(settings)), None),
                Err(error) => (None, Some(error)),
            },
            None => (None, None),
        };
        let server_meta = if connection
            .as_ref()
            .is_some_and(|editor| editor.saved().mode == ConnectionMode::Remote)
        {
            ServerMetaState::Loading
        } else {
            ServerMetaState::Disabled
        };
        let mut page = Self {
            state: SettingsState::new(theme, lang),
            source,
            theme_focus: [cx.focus_handle(), cx.focus_handle()],
            language_focus: [cx.focus_handle(), cx.focus_handle(), cx.focus_handle()],
            connection_source,
            connection,
            connection_load_error,
            connection_url_input: None,
            server_meta,
        };
        page.reload(cx);
        if page.server_meta == ServerMetaState::Loading {
            page.start_server_meta_load(cx);
        }
        page
    }

    /// 当前状态（测试/诊断）。
    pub fn state(&self) -> &SettingsState {
        &self.state
    }

    /// 已确认的主题（Shell 应使用事件或本 getter 同步根主题）。
    pub fn theme(&self) -> ThemeName {
        self.state.theme()
    }

    /// 已确认的语言。
    pub fn language(&self) -> Lang {
        self.state.language()
    }

    /// 保存进行中的乐观主题（未确认，不应作为根主题）。
    pub fn selected_theme(&self) -> ThemeName {
        self.state.selected_theme()
    }

    /// 保存进行中的乐观语言（未确认）。
    pub fn selected_language(&self) -> Lang {
        self.state.selected_language()
    }

    /// 是否配置了真实数据源（`false` 时页面显示不可用错误且不提供重试）。
    pub fn has_source(&self) -> bool {
        self.source.is_some()
    }

    /// 重新加载偏好（加载失败后的重试；加载/保存进行中时忽略）。
    pub fn reload(&mut self, cx: &mut Context<Self>) {
        let Some(token) = self.state.begin_load() else {
            return;
        };
        cx.notify();
        let Some(source) = self.source.clone() else {
            let result = Err(SettingsError::unavailable(
                "no settings client is configured",
            ));
            self.apply_load(token, result, cx);
            return;
        };
        cx.spawn(async move |this, cx| {
            let result = source.get_preferences().await.map_err(SettingsError::from);
            let _ = this.update(cx, |page, cx| page.apply_load(token, result, cx));
        })
        .detach();
    }

    fn apply_load(
        &mut self,
        token: SettingsLoadToken,
        result: Result<UserPreferences, SettingsError>,
        cx: &mut Context<Self>,
    ) {
        let effect = self.state.apply_load(token, result);
        self.handle_effect(effect, cx);
    }

    /// 首次渲染时创建 URL 输入框（仅注入了连接配置来源的桌面宿主）。
    fn ensure_connection_input(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.connection_url_input.is_some() {
            return;
        }
        let Some(editor) = self.connection.as_ref() else {
            return;
        };
        let value = editor.draft.api_url.clone().unwrap_or_default();
        let input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("https://chiron.example.com")
                .default_value(value)
        });
        self.connection_url_input = Some(input);
    }

    fn reload_connection(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(source) = self.connection_source.clone() else {
            return;
        };
        match source.load() {
            Ok(settings) => {
                let remote = settings.mode == ConnectionMode::Remote;
                let value = settings.api_url.clone().unwrap_or_default();
                self.connection = Some(ConnectionEditor::from_saved(settings));
                self.connection_load_error = None;
                if let Some(input) = self.connection_url_input.as_ref() {
                    input.update(cx, |state, cx| state.set_value(value, window, cx));
                }
                if remote {
                    self.start_server_meta_load(cx);
                } else {
                    self.server_meta = ServerMetaState::Disabled;
                }
            }
            Err(error) => {
                self.connection = None;
                self.connection_load_error = Some(error);
                self.server_meta = ServerMetaState::Disabled;
            }
        }
        cx.notify();
    }

    /// 提交当前连接草稿；成功值以宿主返回值为准，失败保留草稿并显示错误。
    fn save_connection(&mut self, raw_url: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(source) = self.connection_source.clone() else {
            return;
        };
        let Some(editor) = self.connection.as_mut() else {
            return;
        };
        let target = editor.target(raw_url);
        let result = source.save(&target);
        editor.apply_save(result);
        if let Some(input) = self.connection_url_input.as_ref() {
            let value = editor.draft.api_url.clone().unwrap_or_default();
            input.update(cx, |state, cx| state.set_value(value, window, cx));
        }
        cx.notify();
    }

    fn start_server_meta_load(&mut self, cx: &mut Context<Self>) {
        self.server_meta = ServerMetaState::Loading;
        let Some(source) = self.source.clone() else {
            self.server_meta = ServerMetaState::Failed(SettingsError::unavailable(
                "no settings client is configured",
            ));
            return;
        };
        cx.spawn(async move |this, cx| {
            let result = source.server_meta().await;
            let _ = this.update(cx, |page, cx| {
                page.server_meta = match result {
                    Ok(meta) => match meta.compatibility_error() {
                        Some(error) => {
                            ServerMetaState::Failed(SettingsError::invalid_response(error))
                        }
                        None => ServerMetaState::Loaded(meta),
                    },
                    Err(error) => ServerMetaState::Failed(SettingsError::from(error)),
                };
                cx.notify();
            });
        })
        .detach();
    }

    fn choose_theme(&mut self, theme: ThemeName, cx: &mut Context<Self>) {
        if let Some(request) = self.state.begin_theme(theme) {
            self.save(request, cx);
        }
    }

    fn choose_language(&mut self, language: Lang, cx: &mut Context<Self>) {
        if let Some(request) = self.state.begin_language(language) {
            self.save(request, cx);
        }
    }

    /// 顶栏/侧栏/静态 Settings 的统一偏好入口：主题切换。
    ///
    /// 必须经过本页状态机，成功后由 [`SettingsEvent::PreferencesSaved`] 通知 Shell
    /// 应用服务端确认值；失败时状态机回滚，Shell 保持上次确认值。
    pub fn request_theme(&mut self, theme: ThemeName, cx: &mut Context<Self>) {
        let outcome = self.state.request_theme(theme);
        self.handle_request(outcome, cx);
    }

    /// 顶栏/侧栏/静态 Settings 的统一偏好入口：语言切换。
    pub fn request_language(&mut self, language: Lang, cx: &mut Context<Self>) {
        let outcome = self.state.request_language(language);
        self.handle_request(outcome, cx);
    }

    fn handle_request(&mut self, outcome: SettingsRequestOutcome, cx: &mut Context<Self>) {
        match outcome {
            SettingsRequestOutcome::Ignored | SettingsRequestOutcome::Queued => {}
            SettingsRequestOutcome::NeedsLoad => self.reload(cx),
            SettingsRequestOutcome::Saving(request) => self.save(request, cx),
        }
    }

    fn save(&mut self, request: SettingsSaveRequest, cx: &mut Context<Self>) {
        let Some(source) = self.source.clone() else {
            // can_edit() 只有在已加载时（必已有 source）才为真；这里仍防御性回滚。
            let result = Err(SettingsError::unavailable(
                "no settings client is configured",
            ));
            let effect = self.state.apply_save(request, result);
            self.handle_effect(effect, cx);
            return;
        };
        cx.notify();
        cx.spawn(async move |this, cx| {
            let target = request.target().clone();
            let result = source
                .save_preferences(&target)
                .await
                .map_err(SettingsError::from);
            let _ = this.update(cx, |page, cx| {
                let effect = page.state.apply_save(request, result);
                page.handle_effect(effect, cx);
            });
        })
        .detach();
    }

    fn handle_effect(&mut self, effect: SettingsEffect, cx: &mut Context<Self>) {
        match effect {
            SettingsEffect::Ignored => {}
            SettingsEffect::Loaded(values) => {
                cx.emit(SettingsEvent::PreferencesLoaded {
                    theme: values.theme,
                    language: values.language,
                });
                self.start_account_load(cx);
                // 顶栏/侧栏在首次加载期间点的偏好，现在与服务端值合并后真实保存。
                if let Some(request) = self.state.take_pending_save() {
                    self.save(request, cx);
                }
                cx.notify();
            }
            SettingsEffect::Saved(values) => {
                cx.emit(SettingsEvent::PreferencesSaved {
                    theme: values.theme,
                    language: values.language,
                });
                cx.notify();
            }
            SettingsEffect::LoadFailed(error)
            | SettingsEffect::SaveFailed(error)
            | SettingsEffect::AccountFailed(error) => {
                if error.requires_auth() {
                    cx.emit(SettingsEvent::AuthRequired);
                }
                cx.notify();
            }
            SettingsEffect::AccountLoaded | SettingsEffect::AccountUnavailable => {
                cx.notify();
            }
        }
    }

    fn start_account_load(&mut self, cx: &mut Context<Self>) {
        let Some(source) = self.source.clone() else {
            return;
        };
        let Some(token) = self.state.begin_account_load() else {
            return;
        };
        cx.spawn(async move |this, cx| {
            let result = source.current_user().await.map_err(SettingsError::from);
            let _ = this.update(cx, |page, cx| {
                let effect = page.state.apply_account(token, result);
                page.handle_effect(effect, cx);
            });
        })
        .detach();
    }

    // -----------------------------------------------------------------------
    // 渲染
    // -----------------------------------------------------------------------

    fn render_content(
        &self,
        palette: DshPalette,
        lang: Lang,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let status = self.status_area(palette, lang, cx);
        let account = self.account_section(palette, lang, cx);
        div()
            .v_flex()
            .w_full()
            .max_w(px(SETTINGS_CONTENT_WIDTH))
            .min_w_0()
            .gap(px(DSH_SPACE_24))
            .px(px(DSH_SPACE_24))
            .pt(px(DSH_SPACE_24))
            .pb(px(DSH_SPACE_24))
            .child(self.page_heading(palette, lang))
            .when_some(status, |this, status| this.child(status))
            .child(self.theme_section(palette, lang, cx))
            .child(self.language_section(palette, lang, cx))
            .when_some(
                self.connection_section(palette, lang, cx),
                |this, section| this.child(section),
            )
            .child(self.about_section(palette, lang))
            .when_some(account, |this, account| this.child(account))
            .child(self.unsupported_section(palette, lang))
    }

    fn about_section(&self, palette: DshPalette, lang: Lang) -> impl IntoElement {
        let version = format!("V{VERSION}");
        div()
            .v_flex()
            .w_full()
            .min_w_0()
            .gap(px(DSH_SPACE_10))
            .child(group_heading(palette, lang, T::AboutSection))
            .child(
                settings_card(palette).child(setting_row(
                    palette,
                    lang,
                    T::VersionLabel,
                    T::VersionDescription,
                    apply_type(
                        div().min_w_0().text_color(color(palette.label.tertiary)),
                        DSH_TYPE_SMALL_STRONG,
                    )
                    .child(version),
                )),
            )
    }

    fn page_heading(&self, palette: DshPalette, lang: Lang) -> impl IntoElement {
        div()
            .v_flex()
            .w_full()
            .min_w_0()
            .gap(px(DSH_SPACE_4))
            .child(
                apply_type(
                    div().min_w_0().text_color(color(palette.label.tertiary)),
                    DSH_TYPE_MICRO_STRONG,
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
                .child(text(lang, T::PageTitle)),
            )
    }

    fn theme_section(
        &self,
        palette: DshPalette,
        lang: Lang,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let enabled = self.state.can_edit();
        let tiles: Vec<AnyElement> = ThemeName::ALL
            .iter()
            .map(|theme| {
                self.theme_tile(palette, lang, *theme, enabled, cx)
                    .into_any_element()
            })
            .collect();
        let body = div()
            .flex_row_dir(cx)
            .flex_wrap()
            .w_full()
            .min_w_0()
            .gap(px(DSH_SPACE_8))
            .children(tiles);
        div()
            .v_flex()
            .w_full()
            .min_w_0()
            .gap(px(DSH_SPACE_10))
            .child(group_heading(palette, lang, T::AppearanceSection))
            .child(settings_card(palette).child(setting_row(
                palette,
                lang,
                T::ThemeRow,
                T::ThemeDescription,
                body,
            )))
    }

    fn language_section(
        &self,
        palette: DshPalette,
        lang: Lang,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let enabled = self.state.can_edit();
        let tiles: Vec<AnyElement> = Lang::ALL
            .iter()
            .map(|language| {
                self.language_tile(palette, *language, enabled, cx)
                    .into_any_element()
            })
            .collect();
        let body = div()
            .flex_row_dir(cx)
            .flex_wrap()
            .w_full()
            .min_w_0()
            .gap(px(DSH_SPACE_8))
            .children(tiles);
        div()
            .v_flex()
            .w_full()
            .min_w_0()
            .gap(px(DSH_SPACE_10))
            .child(group_heading(palette, lang, T::LanguageSection))
            .child(settings_card(palette).child(setting_row(
                palette,
                lang,
                T::LanguageRow,
                T::LanguageDescription,
                body,
            )))
    }

    fn connection_section(
        &self,
        palette: DshPalette,
        lang: Lang,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        self.connection_source.as_ref()?;
        let mut section = div()
            .v_flex()
            .w_full()
            .min_w_0()
            .gap(px(DSH_SPACE_10))
            .child(group_heading(palette, lang, T::ConnectionSection));

        if let Some(error) = &self.connection_load_error {
            let card = settings_card(palette)
                .child(
                    apply_type(
                        div()
                            .min_w_0()
                            .whitespace_normal()
                            .text_color(color(palette.accessible.error)),
                        DSH_TYPE_CONTROL_STRONG,
                    )
                    .child(text(lang, T::ConnectionLoadErrorTitle)),
                )
                .child(
                    apply_type(
                        div()
                            .min_w_0()
                            .whitespace_normal()
                            .text_color(color(palette.label.secondary)),
                        DSH_TYPE_SMALL,
                    )
                    .child(error.clone()),
                )
                .child(
                    Button::outline("settings-connection-retry", palette)
                        .label(text(lang, T::ConnectionRetry))
                        .size(ButtonSize::Sm)
                        .accessibility_id("settings-connection-retry")
                        .on_click(cx.listener(
                            |this: &mut SettingsPage,
                             _event: &ClickEvent,
                             window: &mut Window,
                             cx: &mut Context<SettingsPage>| {
                                this.reload_connection(window, cx);
                            },
                        )),
                );
            return Some(section.child(card).into_any_element());
        }

        let editor = self.connection.as_ref()?;
        let draft = &editor.draft;
        let saved_remote = editor.saved().mode == ConnectionMode::Remote;

        let mode_buttons: Vec<AnyElement> = ConnectionMode::ALL
            .iter()
            .map(|mode| {
                let mode = *mode;
                let selected = draft.mode == mode;
                let label = match mode {
                    ConnectionMode::Local => text(lang, T::ModeLocal),
                    ConnectionMode::Remote => text(lang, T::ModeRemote),
                };
                let id = format!("settings-connection-mode-{}", mode.id());
                let mut button = Button::new(id.clone(), palette)
                    .variant(if selected {
                        ButtonVariant::Primary
                    } else {
                        ButtonVariant::Outline
                    })
                    .label(label)
                    .size(ButtonSize::Sm)
                    .accessibility_id(id)
                    .aria_label(label)
                    .on_click(cx.listener(
                        move |this: &mut SettingsPage,
                              _event: &ClickEvent,
                              _window: &mut Window,
                              cx: &mut Context<SettingsPage>| {
                            if let Some(editor) = this.connection.as_mut() {
                                editor.set_mode(mode);
                            }
                            cx.notify();
                        },
                    ));
                if selected {
                    button = button.icon(IconKind::Check);
                }
                button.into_any_element()
            })
            .collect();

        let mut card = settings_card(palette).child(setting_row(
            palette,
            lang,
            T::ConnectionModeRow,
            T::ConnectionModeDescription,
            div()
                .flex_row_dir(cx)
                .flex_wrap()
                .gap(px(DSH_SPACE_8))
                .children(mode_buttons),
        ));

        if draft.mode == ConnectionMode::Remote {
            if let Some(input) = self.connection_url_input.as_ref() {
                card = card.child(setting_row(
                    palette,
                    lang,
                    T::ApiUrlRow,
                    T::ApiUrlDescription,
                    InputField::new(input, palette)
                        .aria_label(text(lang, T::ApiUrlRow))
                        .accessibility_id("settings-connection-api-url"),
                ));
            }
            let allow_label = if draft.allow_insecure {
                text(lang, T::AllowInsecureOn)
            } else {
                text(lang, T::AllowInsecureOff)
            };
            card = card.child(setting_row(
                palette,
                lang,
                T::AllowInsecureRow,
                T::AllowInsecureDescription,
                Button::outline("settings-connection-allow-insecure", palette)
                    .label(allow_label)
                    .size(ButtonSize::Sm)
                    .accessibility_id("settings-connection-allow-insecure")
                    .aria_label(text(lang, T::AllowInsecureRow))
                    .when(draft.allow_insecure, |button| button.icon(IconKind::Check))
                    .on_click(cx.listener(
                        |this: &mut SettingsPage,
                         _event: &ClickEvent,
                         _window: &mut Window,
                         cx: &mut Context<SettingsPage>| {
                            if let Some(editor) = this.connection.as_mut() {
                                editor.set_allow_insecure(!editor.draft.allow_insecure);
                            }
                            cx.notify();
                        },
                    )),
            ));
        }

        card = card.child(
            apply_type(
                div()
                    .min_w_0()
                    .whitespace_normal()
                    .text_color(color(palette.label.secondary)),
                DSH_TYPE_SMALL,
            )
            .child(text(lang, T::ConnectionRestartNote)),
        );

        if draft.mode != editor.saved().mode
            || draft.api_url != editor.saved().api_url
            || draft.allow_insecure != editor.saved().allow_insecure
        {
            card = card.child(
                apply_type(
                    div()
                        .min_w_0()
                        .whitespace_normal()
                        .text_color(color(palette.label.secondary)),
                    DSH_TYPE_SMALL,
                )
                .child(text(lang, T::UnsavedChanges)),
            );
        }

        match &editor.notice {
            Some(ConnectionNotice::Saved) => {
                card = card.child(status_line(
                    lang,
                    cx,
                    IconKind::Check,
                    T::ConnectionSaved,
                    palette.accessible.success,
                ));
            }
            Some(ConnectionNotice::Error(error)) => {
                card = card.child(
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
                                    .text_color(color(palette.accessible.error)),
                                DSH_TYPE_SMALL_STRONG,
                            )
                            .child(text(lang, T::ConnectionSaveFailed)),
                        )
                        .child(
                            apply_type(
                                div()
                                    .min_w_0()
                                    .whitespace_normal()
                                    .text_color(color(palette.label.secondary)),
                                DSH_TYPE_SMALL,
                            )
                            .child(error.clone()),
                        ),
                );
            }
            None => {}
        }

        card = card.child(
            Button::primary("settings-connection-save", palette)
                .label(text(lang, T::SaveConnection))
                .size(ButtonSize::Sm)
                .accessibility_id("settings-connection-save")
                .on_click(cx.listener(
                    |this: &mut SettingsPage,
                     _event: &ClickEvent,
                     window: &mut Window,
                     cx: &mut Context<SettingsPage>| {
                        let raw_url = this
                            .connection_url_input
                            .as_ref()
                            .map(|input| input.read(cx).value().to_string())
                            .unwrap_or_default();
                        this.save_connection(&raw_url, window, cx);
                    },
                )),
        );

        if saved_remote {
            let mut server_info = div()
                .v_flex()
                .w_full()
                .min_w_0()
                .gap(px(DSH_SPACE_6))
                .pt(px(DSH_SPACE_12))
                .border_t(px(DSH_HAIRLINE_WIDTH))
                .border_color(color(palette.border.l2))
                .child(
                    apply_type(
                        div().text_color(color(palette.label.primary)),
                        DSH_TYPE_SMALL_STRONG,
                    )
                    .child(text(lang, T::ServerInfoTitle)),
                );
            match &self.server_meta {
                ServerMetaState::Disabled | ServerMetaState::Loading => {
                    server_info = server_info.child(status_line(
                        lang,
                        cx,
                        IconKind::Spinner,
                        T::ServerInfoLoading,
                        palette.label.secondary,
                    ));
                }
                ServerMetaState::Loaded(meta) => {
                    let version = format!(
                        "{} {} · protocol {} · {} v{}",
                        meta.server_name,
                        meta.server_version,
                        meta.protocol_version,
                        meta.contract,
                        meta.contract_version
                    );
                    server_info = server_info
                        .child(info_line(palette, lang, cx, T::ServerInfoVersion, version))
                        .child(info_line(
                            palette,
                            lang,
                            cx,
                            T::ServerInfoEnabled,
                            join_features(meta.features.enabled()),
                        ))
                        .child(info_line(
                            palette,
                            lang,
                            cx,
                            T::ServerInfoUnavailable,
                            join_features(meta.features.unavailable()),
                        ));
                }
                ServerMetaState::Failed(error) => {
                    server_info = server_info.child(
                        apply_type(
                            div()
                                .min_w_0()
                                .whitespace_normal()
                                .text_color(color(palette.accessible.error)),
                            DSH_TYPE_SMALL,
                        )
                        .child(format!(
                            "{}: {}",
                            text(lang, T::ServerInfoLoadFailed),
                            error_reason(lang, error.kind())
                        )),
                    );
                    server_info = server_info.child(
                        Button::outline("settings-server-info-retry", palette)
                            .label(text(lang, T::ServerInfoRetry))
                            .size(ButtonSize::Sm)
                            .accessibility_id("settings-server-info-retry")
                            .on_click(cx.listener(
                                |this: &mut SettingsPage,
                                 _event: &ClickEvent,
                                 _window: &mut Window,
                                 cx: &mut Context<SettingsPage>| {
                                    this.start_server_meta_load(cx);
                                    cx.notify();
                                },
                            )),
                    );
                }
            }
            card = card.child(server_info);
        }

        section = section.child(card);
        Some(section.into_any_element())
    }

    fn theme_tile(
        &self,
        palette: DshPalette,
        lang: Lang,
        theme: ThemeName,
        enabled: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let selected = self.state.selected_theme() == theme;
        let focus = self.theme_focus[theme_index(theme)].clone();
        let id = format!("settings-theme-{}", theme.id());
        let label = text(lang, theme_label(theme));
        let aria = format!("{label} — {}", theme.id());
        let on_click = cx.listener(
            move |this: &mut SettingsPage,
                  _event: &ClickEvent,
                  _window: &mut Window,
                  cx: &mut Context<SettingsPage>| {
                this.choose_theme(theme, cx);
            },
        );
        let focus_color = color(palette.state.business_primary);
        let hover_bg = color(palette.interactive.hover);
        div()
            .id(id.clone())
            .accessibility_id(id)
            .role(Role::Button)
            .aria_label(aria)
            .aria_selected(selected)
            .v_flex()
            .flex_1()
            .min_w(px(200.0))
            .items_center()
            .justify_center()
            .gap(px(DSH_SPACE_4))
            .px(px(DSH_SPACE_12))
            .py(px(DSH_SPACE_20))
            .rounded(px(DSH_RADIUS_XL))
            .border(px(DSH_HAIRLINE_WIDTH))
            .border_color(color(if selected {
                palette.interactive.selected_border
            } else {
                palette.border.l1
            }))
            .bg(color(if selected {
                palette.interactive.selected_fill
            } else {
                palette.bg.module_platform
            }))
            .text_color(color(palette.label.primary))
            .opacity(if enabled { 1.0 } else { 0.4 })
            .when(enabled, |this| {
                this.track_focus(&focus)
                    .tab_index(0)
                    .cursor_pointer()
                    .focus_visible(move |style| style.shadow(vec![focus_ring(focus_color)]))
                    .when(!selected, |this| {
                        this.hover(move |style| style.bg(hover_bg))
                    })
                    .on_click(on_click)
            })
            .child(
                div()
                    .flex_row_dir(cx)
                    .items_center()
                    .gap(px(DSH_SPACE_6))
                    .child(
                        Icon::new(theme_icon(theme))
                            .size(18.0)
                            .color(color(palette.label.primary)),
                    )
                    .child(
                        apply_type(
                            div().text_color(color(palette.label.primary)),
                            DSH_TYPE_CONTROL_STRONG,
                        )
                        .child(label),
                    )
                    .when(selected, |this| {
                        this.child(
                            Icon::new(IconKind::Check)
                                .size(14.0)
                                .color(color(palette.accessible.info)),
                        )
                    }),
            )
            .child(
                apply_type(
                    div().text_color(color(palette.label.tertiary)),
                    DSH_TYPE_MICRO,
                )
                .child(theme.id()),
            )
    }

    fn language_tile(
        &self,
        palette: DshPalette,
        language: Lang,
        enabled: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let selected = self.state.selected_language() == language;
        let focus = self.language_focus[language_index(language)].clone();
        let code = language.tag();
        let id = format!("settings-language-{code}");
        let label = native_language_name(language);
        let aria = format!("{label} — {code}");
        let on_click = cx.listener(
            move |this: &mut SettingsPage,
                  _event: &ClickEvent,
                  _window: &mut Window,
                  cx: &mut Context<SettingsPage>| {
                this.choose_language(language, cx);
            },
        );
        let focus_color = color(palette.state.business_primary);
        let hover_bg = color(palette.interactive.hover);
        div()
            .id(id.clone())
            .accessibility_id(id)
            .role(Role::Button)
            .aria_label(aria)
            .aria_selected(selected)
            .v_flex()
            .flex_1()
            .min_w(px(160.0))
            .items_center()
            .justify_center()
            .gap(px(DSH_SPACE_4))
            .px(px(DSH_SPACE_12))
            .py(px(DSH_SPACE_20))
            .rounded(px(DSH_RADIUS_XL))
            .border(px(DSH_HAIRLINE_WIDTH))
            .border_color(color(if selected {
                palette.interactive.selected_border
            } else {
                palette.border.l1
            }))
            .bg(color(if selected {
                palette.interactive.selected_fill
            } else {
                palette.bg.module_platform
            }))
            .text_color(color(palette.label.primary))
            .opacity(if enabled { 1.0 } else { 0.4 })
            .when(enabled, |this| {
                this.track_focus(&focus)
                    .tab_index(0)
                    .cursor_pointer()
                    .focus_visible(move |style| style.shadow(vec![focus_ring(focus_color)]))
                    .when(!selected, |this| {
                        this.hover(move |style| style.bg(hover_bg))
                    })
                    .on_click(on_click)
            })
            .child(
                div()
                    .flex_row_dir(cx)
                    .items_center()
                    .gap(px(DSH_SPACE_6))
                    .child(
                        Icon::new(IconKind::Globe)
                            .size(18.0)
                            .color(color(palette.label.primary)),
                    )
                    .child(
                        apply_type(
                            div().text_color(color(palette.label.primary)),
                            DSH_TYPE_CONTROL_STRONG,
                        )
                        .child(label),
                    )
                    .when(selected, |this| {
                        this.child(
                            Icon::new(IconKind::Check)
                                .size(14.0)
                                .color(color(palette.accessible.info)),
                        )
                    }),
            )
            .child(
                apply_type(
                    div().text_color(color(palette.label.tertiary)),
                    DSH_TYPE_MICRO,
                )
                .child(code),
            )
    }

    fn unsupported_section(&self, palette: DshPalette, lang: Lang) -> impl IntoElement {
        div()
            .v_flex()
            .w_full()
            .min_w_0()
            .gap(px(DSH_SPACE_4))
            .child(
                apply_type(
                    div().text_color(color(palette.label.secondary)),
                    DSH_TYPE_SMALL_STRONG,
                )
                .child(text(lang, T::UnsupportedTitle)),
            )
            .child(
                apply_type(
                    div()
                        .whitespace_normal()
                        .text_color(color(palette.label.tertiary)),
                    DSH_TYPE_SMALL,
                )
                .child(text(lang, T::UnsupportedBody)),
            )
    }

    fn status_area(
        &self,
        palette: DshPalette,
        lang: Lang,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        if self.state.load_phase() == SettingsLoadPhase::Loading {
            return Some(status_line(
                lang,
                cx,
                IconKind::Spinner,
                T::LoadingPreferences,
                palette.label.secondary,
            ));
        }
        if self.state.is_saving() {
            return Some(status_line(
                lang,
                cx,
                IconKind::Spinner,
                T::SavingPreferences,
                palette.label.secondary,
            ));
        }
        if let Some(error) = self.state.load_error() {
            return Some(error_banner(
                palette,
                lang,
                T::LoadErrorTitle,
                error,
                self.source.is_some(),
                cx,
            ));
        }
        if let Some(error) = self.state.save_error() {
            return Some(error_banner(
                palette,
                lang,
                T::SaveErrorTitle,
                error,
                false,
                cx,
            ));
        }
        if self.state.save_success() {
            return Some(status_line(
                lang,
                cx,
                IconKind::Check,
                T::SavedPreferences,
                palette.accessible.success,
            ));
        }
        None
    }

    fn account_section(
        &self,
        palette: DshPalette,
        lang: Lang,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let user = self.state.account().user()?;
        let email = user.email.trim();
        let name = user.name.trim();
        let role = user.role.trim();
        let mut entries: Vec<(T, &str)> = Vec::new();
        if !name.is_empty() && name != email {
            entries.push((T::NameLabel, name));
        }
        if !email.is_empty() {
            entries.push((T::EmailLabel, email));
        }
        if !role.is_empty() {
            entries.push((T::RoleLabel, role));
        }
        if entries.is_empty() {
            return None;
        }
        let rows: Vec<AnyElement> = entries
            .into_iter()
            .enumerate()
            .map(|(index, (label, value))| {
                let mut row = div()
                    .flex_row_dir(cx)
                    .items_start()
                    .justify_between()
                    .gap(px(DSH_SPACE_12))
                    .py(px(DSH_SPACE_12));
                if index > 0 {
                    row = row
                        .border_t(px(DSH_HAIRLINE_WIDTH))
                        .border_color(color(palette.border.l2));
                }
                row.child(
                    apply_type(
                        div().flex_none().text_color(color(palette.label.secondary)),
                        DSH_TYPE_SMALL,
                    )
                    .child(text(lang, label)),
                )
                .child(
                    apply_type(
                        div()
                            .flex_1()
                            .min_w_0()
                            .whitespace_normal()
                            .text_color(color(palette.label.primary)),
                        DSH_TYPE_CONTROL_STRONG,
                    )
                    .child(value.to_owned()),
                )
                .into_any_element()
            })
            .collect();
        Some(
            div()
                .v_flex()
                .w_full()
                .min_w_0()
                .gap(px(DSH_SPACE_10))
                .child(group_heading(palette, lang, T::AccountSection))
                .child(settings_card(palette).children(rows))
                .into_any_element(),
        )
    }
}

impl Render for SettingsPage {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // 页面自身的配色/文案只跟随**已确认**的主题/语言；保存进行中的乐观值只影响选项选中态。
        let palette = dsh_theme_for(self.state.theme()).palette;
        let lang = self.state.language();
        self.ensure_connection_input(window, cx);
        let content = self.render_content(palette, lang, cx);
        div()
            .id("settings-page")
            .accessibility_id("settings-page")
            .v_flex()
            .items_center()
            .size_full()
            .min_h_0()
            .overflow_y_scroll()
            .bg(color(palette.bg.base))
            .child(content)
    }
}

// ---------------------------------------------------------------------------
// DSH 视觉辅助
// ---------------------------------------------------------------------------

fn group_heading(palette: DshPalette, lang: Lang, key: T) -> impl IntoElement {
    apply_type(
        div().min_w_0().text_color(color(palette.label.primary)),
        DSH_TYPE_COMPACT_STRONG,
    )
    .child(text(lang, key))
}

/// DSH 设置卡：0.5px 中性发丝边 + R14 + layer 2 填充（不使用旧 1px 大卡片）。
fn settings_card(palette: DshPalette) -> Div {
    div()
        .v_flex()
        .w_full()
        .min_w_0()
        .gap(px(DSH_SPACE_12))
        .px(px(DSH_SPACE_16))
        .py(px(DSH_SPACE_16))
        .rounded(px(DSH_RADIUS_XL))
        .border(px(DSH_HAIRLINE_WIDTH))
        .border_color(color(palette.border.l2))
        .bg(color(palette.bg.layer_2))
}

fn setting_row(
    palette: DshPalette,
    lang: Lang,
    title: T,
    description: T,
    body: impl IntoElement,
) -> impl IntoElement {
    div()
        .v_flex()
        .w_full()
        .min_w_0()
        .gap(px(DSH_SPACE_8))
        .child(
            apply_type(
                div().min_w_0().text_color(color(palette.label.primary)),
                DSH_TYPE_CONTROL_STRONG,
            )
            .child(text(lang, title)),
        )
        .child(
            apply_type(
                div()
                    .min_w_0()
                    .whitespace_normal()
                    .text_color(color(palette.label.secondary)),
                DSH_TYPE_SMALL,
            )
            .child(text(lang, description)),
        )
        .child(body)
}

fn status_line(
    lang: Lang,
    cx: &App,
    icon: IconKind,
    key: T,
    foreground: &'static str,
) -> AnyElement {
    div()
        .w_full()
        .min_w_0()
        .flex_row_dir(cx)
        .items_center()
        .gap(px(DSH_SPACE_8))
        .child(Icon::new(icon).size(14.0).color(color(foreground)))
        .child(
            apply_type(
                div()
                    .min_w_0()
                    .whitespace_normal()
                    .text_color(color(foreground)),
                DSH_TYPE_SMALL,
            )
            .child(text(lang, key)),
        )
        .into_any_element()
}

fn info_line(palette: DshPalette, lang: Lang, cx: &App, label: T, value: String) -> AnyElement {
    div()
        .flex_row_dir(cx)
        .items_start()
        .gap(px(DSH_SPACE_8))
        .w_full()
        .min_w_0()
        .child(
            apply_type(
                div().flex_none().text_color(color(palette.label.secondary)),
                DSH_TYPE_SMALL,
            )
            .child(text(lang, label)),
        )
        .child(
            apply_type(
                div()
                    .flex_1()
                    .min_w_0()
                    .whitespace_normal()
                    .text_color(color(palette.label.primary)),
                DSH_TYPE_SMALL,
            )
            .child(value),
        )
        .into_any_element()
}

fn join_features(features: Vec<&'static str>) -> String {
    if features.is_empty() {
        "—".to_owned()
    } else {
        features.join(", ")
    }
}

fn error_banner(
    palette: DshPalette,
    lang: Lang,
    title: T,
    error: &SettingsError,
    allow_retry: bool,
    cx: &mut Context<SettingsPage>,
) -> AnyElement {
    let retry = allow_retry.then(|| {
        Button::outline("settings-retry-button", palette)
            .label(tr(lang, Msg::Retry))
            .size(ButtonSize::Sm)
            .on_click(cx.listener(
                |this: &mut SettingsPage,
                 _event: &ClickEvent,
                 _window: &mut Window,
                 cx: &mut Context<SettingsPage>| {
                    this.reload(cx);
                },
            ))
    });
    let mut banner = div()
        .id("settings-error-banner")
        .v_flex()
        .w_full()
        .min_w_0()
        .gap(px(DSH_SPACE_8))
        .p(px(DSH_SPACE_12))
        .rounded(px(DSH_RADIUS_LG))
        .bg(color(palette.interactive.hover_danger))
        .child(
            div()
                .flex_row_dir(cx)
                .items_center()
                .gap(px(DSH_SPACE_8))
                .child(
                    Icon::new(IconKind::CircleAlert)
                        .size(16.0)
                        .color(color(palette.accessible.error)),
                )
                .child(
                    apply_type(
                        div()
                            .min_w_0()
                            .whitespace_normal()
                            .text_color(color(palette.accessible.error)),
                        DSH_TYPE_CONTROL_STRONG,
                    )
                    .child(text(lang, title)),
                ),
        )
        .child(
            apply_type(
                div()
                    .min_w_0()
                    .whitespace_normal()
                    .text_color(color(palette.label.secondary)),
                DSH_TYPE_SMALL,
            )
            .child(error_reason(lang, error.kind())),
        );
    if let Some(status) = error.status() {
        banner = banner.child(
            apply_type(
                div().text_color(color(palette.label.tertiary)),
                DSH_TYPE_MICRO,
            )
            .child(format!("HTTP {status}")),
        );
    }
    if let Some(retry) = retry {
        banner = banner.child(retry);
    }
    banner.into_any_element()
}

fn theme_label(theme: ThemeName) -> T {
    match theme {
        ThemeName::ChironLight => T::ThemeLight,
        ThemeName::ChironDark => T::ThemeDark,
    }
}

fn theme_icon(theme: ThemeName) -> IconKind {
    match theme {
        ThemeName::ChironLight => IconKind::Sun,
        ThemeName::ChironDark => IconKind::Moon,
    }
}

fn theme_index(theme: ThemeName) -> usize {
    match theme {
        ThemeName::ChironLight => 0,
        ThemeName::ChironDark => 1,
    }
}

fn language_index(lang: Lang) -> usize {
    match lang {
        Lang::ZhCn => 0,
        Lang::EnUs => 1,
        Lang::Ar => 2,
    }
}

fn native_language_name(lang: Lang) -> &'static str {
    match lang {
        Lang::ZhCn => "简体中文",
        Lang::EnUs => "English",
        Lang::Ar => "العربية",
    }
}

fn error_reason(lang: Lang, kind: SettingsErrorKind) -> &'static str {
    let key = match kind {
        SettingsErrorKind::Unauthenticated => T::Unauthenticated,
        SettingsErrorKind::Forbidden => T::Forbidden,
        SettingsErrorKind::BadRequest => T::BadRequest,
        SettingsErrorKind::TooLarge => T::TooLarge,
        SettingsErrorKind::Server => T::ServerError,
        SettingsErrorKind::Network => T::NetworkError,
        SettingsErrorKind::InvalidResponse => T::InvalidResponse,
        SettingsErrorKind::Unavailable => T::Unavailable,
        SettingsErrorKind::Unexpected => T::UnexpectedError,
    };
    text(lang, key)
}

// ---------------------------------------------------------------------------
// 本文件内的三语小表（不改共享 i18n.rs；通用按钮复用 Msg/tr）
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum T {
    PageTitle,
    AppearanceSection,
    ThemeRow,
    ThemeDescription,
    ThemeLight,
    ThemeDark,
    LanguageSection,
    LanguageRow,
    LanguageDescription,
    AccountSection,
    EmailLabel,
    NameLabel,
    RoleLabel,
    LoadingPreferences,
    SavingPreferences,
    SavedPreferences,
    LoadErrorTitle,
    SaveErrorTitle,
    Unauthenticated,
    Forbidden,
    BadRequest,
    TooLarge,
    ServerError,
    NetworkError,
    InvalidResponse,
    Unavailable,
    UnexpectedError,
    UnsupportedTitle,
    UnsupportedBody,
    AboutSection,
    VersionLabel,
    VersionDescription,
    ConnectionSection,
    ConnectionModeRow,
    ConnectionModeDescription,
    ModeLocal,
    ModeRemote,
    ApiUrlRow,
    ApiUrlDescription,
    AllowInsecureRow,
    AllowInsecureDescription,
    AllowInsecureOn,
    AllowInsecureOff,
    SaveConnection,
    ConnectionRestartNote,
    UnsavedChanges,
    ConnectionSaved,
    ConnectionSaveFailed,
    ConnectionLoadErrorTitle,
    ConnectionRetry,
    ServerInfoTitle,
    ServerInfoLoading,
    ServerInfoVersion,
    ServerInfoEnabled,
    ServerInfoUnavailable,
    ServerInfoLoadFailed,
    ServerInfoRetry,
}

impl T {
    #[cfg(test)]
    const ALL: &'static [T] = &[
        Self::PageTitle,
        Self::AppearanceSection,
        Self::ThemeRow,
        Self::ThemeDescription,
        Self::ThemeLight,
        Self::ThemeDark,
        Self::LanguageSection,
        Self::LanguageRow,
        Self::LanguageDescription,
        Self::AccountSection,
        Self::EmailLabel,
        Self::NameLabel,
        Self::RoleLabel,
        Self::LoadingPreferences,
        Self::SavingPreferences,
        Self::SavedPreferences,
        Self::LoadErrorTitle,
        Self::SaveErrorTitle,
        Self::Unauthenticated,
        Self::Forbidden,
        Self::BadRequest,
        Self::TooLarge,
        Self::ServerError,
        Self::NetworkError,
        Self::InvalidResponse,
        Self::Unavailable,
        Self::UnexpectedError,
        Self::UnsupportedTitle,
        Self::UnsupportedBody,
        Self::AboutSection,
        Self::VersionLabel,
        Self::VersionDescription,
        Self::ConnectionSection,
        Self::ConnectionModeRow,
        Self::ConnectionModeDescription,
        Self::ModeLocal,
        Self::ModeRemote,
        Self::ApiUrlRow,
        Self::ApiUrlDescription,
        Self::AllowInsecureRow,
        Self::AllowInsecureDescription,
        Self::AllowInsecureOn,
        Self::AllowInsecureOff,
        Self::SaveConnection,
        Self::ConnectionRestartNote,
        Self::UnsavedChanges,
        Self::ConnectionSaved,
        Self::ConnectionSaveFailed,
        Self::ConnectionLoadErrorTitle,
        Self::ConnectionRetry,
        Self::ServerInfoTitle,
        Self::ServerInfoLoading,
        Self::ServerInfoVersion,
        Self::ServerInfoEnabled,
        Self::ServerInfoUnavailable,
        Self::ServerInfoLoadFailed,
        Self::ServerInfoRetry,
    ];
}

/// 顺序：`[zh-CN, en-US, ar]`。
const TEXT: &[(T, [&str; 3])] = &[
    (T::PageTitle, ["设置", "Settings", "الإعدادات"]),
    (T::AppearanceSection, ["外观", "Appearance", "المظهر"]),
    (T::ThemeRow, ["主题", "Theme", "السمة"]),
    (
        T::ThemeDescription,
        [
            "选择 Chiron 主题，更改会保存到你的账户。",
            "Choose a Chiron theme. The change is saved to your account.",
            "اختر سمة Chiron. يُحفظ التغيير في حسابك.",
        ],
    ),
    (T::ThemeLight, ["浅色", "Light", "فاتح"]),
    (T::ThemeDark, ["深色", "Dark", "داكن"]),
    (T::LanguageSection, ["语言", "Language", "اللغة"]),
    (
        T::LanguageRow,
        ["界面语言", "Interface language", "لغة الواجهة"],
    ),
    (
        T::LanguageDescription,
        [
            "选择 Chiron 界面的语言，更改会保存到你的账户。",
            "Choose the language for Chiron. The change is saved to your account.",
            "اختر لغة واجهة Chiron. يُحفظ التغيير في حسابك.",
        ],
    ),
    (T::AccountSection, ["账户", "Account", "الحساب"]),
    (T::EmailLabel, ["邮箱", "Email", "البريد الإلكتروني"]),
    (T::NameLabel, ["姓名", "Name", "الاسم"]),
    (T::RoleLabel, ["角色", "Role", "الدور"]),
    (
        T::LoadingPreferences,
        [
            "正在加载偏好设置…",
            "Loading preferences…",
            "جارٍ تحميل التفضيلات…",
        ],
    ),
    (T::SavingPreferences, ["正在保存…", "Saving…", "جارٍ الحفظ…"]),
    (
        T::SavedPreferences,
        ["偏好设置已保存。", "Preferences saved.", "تم حفظ التفضيلات."],
    ),
    (
        T::LoadErrorTitle,
        [
            "无法加载偏好设置",
            "Couldn't load preferences",
            "تعذّر تحميل التفضيلات",
        ],
    ),
    (
        T::SaveErrorTitle,
        [
            "无法保存更改",
            "Couldn't save changes",
            "تعذّر حفظ التغييرات",
        ],
    ),
    (
        T::Unauthenticated,
        [
            "登录已失效。请重新登录后再试。",
            "Your session has expired. Sign in again and try again.",
            "انتهت صلاحية جلستك. سجّل الدخول مرة أخرى ثم أعد المحاولة.",
        ],
    ),
    (
        T::Forbidden,
        [
            "你没有权限更改这些偏好设置。",
            "You don't have permission to change these preferences.",
            "ليس لديك إذن لتغيير هذه التفضيلات.",
        ],
    ),
    (
        T::BadRequest,
        [
            "服务器拒绝了这些偏好设置值。",
            "The server rejected these preference values.",
            "رفض الخادم قيم التفضيلات هذه.",
        ],
    ),
    (
        T::TooLarge,
        [
            "偏好设置数据过大，服务器无法保存。",
            "The preferences are too large for the server to save.",
            "بيانات التفضيلات أكبر من أن يحفظها الخادم.",
        ],
    ),
    (
        T::ServerError,
        [
            "服务器无法完成请求，请稍后重试。",
            "The server couldn't complete the request. Try again shortly.",
            "تعذّر على الخادم إكمال الطلب. أعد المحاولة بعد قليل.",
        ],
    ),
    (
        T::NetworkError,
        [
            "无法连接到服务器，请检查网络后重试。",
            "Couldn't reach the server. Check your connection and try again.",
            "تعذّر الوصول إلى الخادم. تحقق من اتصالك ثم أعد المحاولة.",
        ],
    ),
    (
        T::InvalidResponse,
        [
            "服务器返回了 Chiron 无法识别的内容。",
            "The server returned a response Chiron couldn't read.",
            "أعاد الخادم ردًا لا يستطيع Chiron قراءته.",
        ],
    ),
    (
        T::Unavailable,
        [
            "Chiron 尚未连接到服务器，暂时无法读取或保存设置。",
            "Chiron isn't connected to a server, so settings can't be loaded or saved yet.",
            "Chiron غير متصل بخادم، لذا لا يمكن تحميل الإعدادات أو حفظها بعد.",
        ],
    ),
    (
        T::UnexpectedError,
        [
            "发生了意外错误，请重试。",
            "Something went wrong. Try again.",
            "حدث خطأ غير متوقع. أعد المحاولة.",
        ],
    ),
    (
        T::UnsupportedTitle,
        [
            "更多设置尚未提供",
            "More settings aren't available yet",
            "إعدادات إضافية غير متاحة بعد",
        ],
    ),
    (
        T::UnsupportedBody,
        [
            "字号、键盘快捷键和两步验证目前没有真实后端支持，因此这里不提供这些开关；模型服务商（Provider）与模型配置请前往「模型」页面。",
            "Font size, keyboard shortcuts and two-factor authentication don't have a real backend yet, so no controls are shown for them. Model providers and models are configured on the Models page.",
            "حجم الخط واختصارات لوحة المفاتيح والمصادقة الثنائية ليست مدعومة بخادم حقيقي بعد، لذا لا تظهر لها عناصر تحكم؛ يمكن إعداد مزوّدي النماذج والنماذج من صفحة النماذج.",
        ],
    ),
    (T::AboutSection, ["关于", "About", "حول"]),
    (T::VersionLabel, ["版本", "Version", "الإصدار"]),
    (
        T::VersionDescription,
        [
            "当前安装的 Chiron 桌面版本。",
            "The installed Chiron desktop version.",
            "إصدار Chiron Desktop المثبّت حاليًا.",
        ],
    ),
    (T::ConnectionSection, ["连接", "Connection", "الاتصال"]),
    (
        T::ConnectionModeRow,
        ["连接模式", "Connection mode", "وضع الاتصال"],
    ),
    (
        T::ConnectionModeDescription,
        [
            "本地模式使用内嵌网关；远程模式连接到指定服务器，不启动内嵌网关或数据库。保存后需要重启 Chiron。",
            "Local uses the embedded gateway; remote connects to the configured server without starting the embedded gateway or database. Restart Chiron after saving.",
            "يستخدم الوضع المحلي البوابة المدمجة؛ يتصل الوضع البعيد بالخادم المحدد دون تشغيل البوابة أو قاعدة البيانات المدمجة. أعد تشغيل Chiron بعد الحفظ.",
        ],
    ),
    (T::ModeLocal, ["本地", "Local", "محلي"]),
    (T::ModeRemote, ["远程", "Remote", "بعيد"]),
    (T::ApiUrlRow, ["服务器地址", "Server URL", "عنوان الخادم"]),
    (
        T::ApiUrlDescription,
        [
            "远程模式必填，例如 https://chiron.example.com；不要把用户名或密码写进 URL。",
            "Required for remote mode, for example https://chiron.example.com. Never put credentials in the URL.",
            "مطلوب في الوضع البعيد، مثل https://chiron.example.com. لا تضع بيانات الدخول في العنوان.",
        ],
    ),
    (
        T::AllowInsecureRow,
        [
            "允许不安全的 HTTP",
            "Allow insecure HTTP",
            "السماح بـ HTTP غير الآمن",
        ],
    ),
    (
        T::AllowInsecureDescription,
        [
            "仅用于明确接受的远程明文 HTTP；HTTPS 和本地模式必须关闭。生产环境请使用 HTTPS。",
            "Only for explicitly accepted remote plaintext HTTP; it must stay off for HTTPS and local mode. Use HTTPS in production.",
            "فقط لـ HTTP النصي البعيد المقبول صراحةً؛ يجب إيقافه مع HTTPS والوضع المحلي. استخدم HTTPS في الإنتاج.",
        ],
    ),
    (
        T::AllowInsecureOn,
        [
            "已允许（仅明文 HTTP）",
            "Allowed (plain HTTP only)",
            "مسموح (HTTP فقط)",
        ],
    ),
    (T::AllowInsecureOff, ["未允许", "Not allowed", "غير مسموح"]),
    (
        T::SaveConnection,
        ["保存连接设置", "Save connection", "حفظ الاتصال"],
    ),
    (
        T::ConnectionRestartNote,
        [
            "保存会写入桌面 config.json 的连接设置；重启 Chiron 后生效。",
            "Saving writes the connection settings to desktop config.json; restart Chiron to apply them.",
            "يحفظ الإعداد في connection داخل config.json لسطح المكتب؛ أعد تشغيل Chiron للتطبيق.",
        ],
    ),
    (
        T::UnsavedChanges,
        [
            "有尚未保存的更改。",
            "You have unsaved changes.",
            "لديك تغييرات غير محفوظة.",
        ],
    ),
    (
        T::ConnectionSaved,
        [
            "已写入桌面 config.json；重启后生效。",
            "Saved to desktop config.json; restart to apply.",
            "تم الحفظ في config.json لسطح المكتب؛ أعد التشغيل للتطبيق.",
        ],
    ),
    (
        T::ConnectionSaveFailed,
        [
            "保存连接设置失败：",
            "Couldn't save connection settings: ",
            "تعذّر حفظ إعدادات الاتصال: ",
        ],
    ),
    (
        T::ConnectionLoadErrorTitle,
        [
            "无法读取连接设置",
            "Couldn't load connection settings",
            "تعذّر تحميل إعدادات الاتصال",
        ],
    ),
    (T::ConnectionRetry, ["重试", "Retry", "إعادة المحاولة"]),
    (
        T::ServerInfoTitle,
        [
            "服务器信息（来自 /v1/meta）",
            "Server information (from /v1/meta)",
            "معلومات الخادم (من /v1/meta)",
        ],
    ),
    (
        T::ServerInfoLoading,
        [
            "正在读取服务器信息…",
            "Loading server information...",
            "جارٍ تحميل معلومات الخادم...",
        ],
    ),
    (
        T::ServerInfoVersion,
        ["服务器与协议", "Server and protocol", "الخادم والبروتوكول"],
    ),
    (
        T::ServerInfoEnabled,
        ["可用能力", "Available capabilities", "القدرات المتاحة"],
    ),
    (
        T::ServerInfoUnavailable,
        [
            "不可用能力",
            "Unavailable capabilities",
            "القدرات غير المتاحة",
        ],
    ),
    (
        T::ServerInfoLoadFailed,
        [
            "无法读取服务器信息",
            "Couldn't load server information",
            "تعذّر تحميل معلومات الخادم",
        ],
    ),
    (T::ServerInfoRetry, ["重试读取", "Retry", "إعادة المحاولة"]),
];

fn text(lang: Lang, key: T) -> &'static str {
    let column = match lang {
        Lang::ZhCn => 0,
        Lang::EnUs => 1,
        Lang::Ar => 2,
    };
    TEXT.iter()
        .find(|(candidate, _)| *candidate == key)
        .map(|(_, translations)| translations[column])
        .unwrap_or("")
}

// ---------------------------------------------------------------------------
// 测试
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    // 只做选择性导入：`use super::*` 会把父模块的 `gpui_kit::*`（含 `test` 宏）带进来，
    // 导致 `#[test]` 被解析成 gpui-kit 的宏并触发递归展开。测试不需要任何 GPUI 项。
    use super::{
        ConnectionEditor, ConnectionMode, ConnectionNotice, ConnectionSettings,
        SettingsAccountState, SettingsDataSource, SettingsEffect, SettingsError, SettingsErrorKind,
        SettingsFuture, SettingsLoadPhase, SettingsRequestOutcome, SettingsState, SettingsValues,
        T, error_reason, join_features, language_index, native_language_name, text, theme_icon,
        theme_index, theme_label,
    };
    use crate::i18n::Lang;
    use crate::icons::IconKind;
    use crate::theme::ThemeName;
    use chiron_client::{
        AuthUser, ClientError, LANGUAGE_AR, LANGUAGE_EN_US, LANGUAGE_ZH_CN, THEME_DARK,
        THEME_LIGHT, TransportErrorKind, UserPreferences,
    };
    use futures_util::FutureExt as _;
    use std::collections::VecDeque;
    use std::sync::Mutex;

    const LIGHT_EN: SettingsValues = SettingsValues::new(ThemeName::ChironLight, Lang::EnUs);
    const DARK_ZH: SettingsValues = SettingsValues::new(ThemeName::ChironDark, Lang::ZhCn);

    /// 本地最小数据源：按队列返回结果，并记录真实传给 `save_preferences` 的 DTO。
    /// 不触网、不依赖 GPUI 窗口或私有 UI 测试替身。
    struct FakeSource {
        loads: Mutex<VecDeque<Result<UserPreferences, ClientError>>>,
        saves: Mutex<VecDeque<Result<UserPreferences, ClientError>>>,
        users: Mutex<VecDeque<Result<AuthUser, ClientError>>>,
        saved_requests: Mutex<Vec<UserPreferences>>,
    }

    impl FakeSource {
        fn new() -> Self {
            Self {
                loads: Mutex::new(VecDeque::new()),
                saves: Mutex::new(VecDeque::new()),
                users: Mutex::new(VecDeque::new()),
                saved_requests: Mutex::new(Vec::new()),
            }
        }

        fn push_load(&self, result: Result<UserPreferences, ClientError>) {
            self.loads.lock().expect("loads lock").push_back(result);
        }

        fn push_save(&self, result: Result<UserPreferences, ClientError>) {
            self.saves.lock().expect("saves lock").push_back(result);
        }

        fn push_user(&self, result: Result<AuthUser, ClientError>) {
            self.users.lock().expect("users lock").push_back(result);
        }

        fn saved_requests(&self) -> Vec<UserPreferences> {
            self.saved_requests
                .lock()
                .expect("saved requests lock")
                .clone()
        }
    }

    impl SettingsDataSource for FakeSource {
        fn get_preferences<'a>(
            &'a self,
        ) -> SettingsFuture<'a, Result<UserPreferences, ClientError>> {
            let result = self
                .loads
                .lock()
                .expect("loads lock")
                .pop_front()
                .expect("unexpected get_preferences() call");
            Box::pin(async move { result })
        }

        fn save_preferences<'a>(
            &'a self,
            preferences: &'a UserPreferences,
        ) -> SettingsFuture<'a, Result<UserPreferences, ClientError>> {
            self.saved_requests
                .lock()
                .expect("saved requests lock")
                .push(preferences.clone());
            let result = self
                .saves
                .lock()
                .expect("saves lock")
                .pop_front()
                .expect("unexpected save_preferences() call");
            Box::pin(async move { result })
        }

        fn current_user<'a>(&'a self) -> SettingsFuture<'a, Result<AuthUser, ClientError>> {
            let result = self
                .users
                .lock()
                .expect("users lock")
                .pop_front()
                .expect("unexpected current_session() call");
            Box::pin(async move { result })
        }
    }

    fn ready<T>(future: SettingsFuture<'_, T>) -> T {
        future
            .now_or_never()
            .expect("the local fake future resolves immediately")
    }

    fn prefs(theme: &str, language: &str) -> UserPreferences {
        UserPreferences::new(theme, language)
    }

    fn http_error(status: u16) -> ClientError {
        ClientError::HttpStatus {
            status,
            code: None,
            message: None,
        }
    }

    fn server_error() -> SettingsError {
        SettingsError::from_client_error(&http_error(500))
    }

    /// 构造一个已经加载成功（服务端返回 `values`）的状态；种子值与 `values` 故意不同。
    fn loaded_state(values: SettingsValues) -> SettingsState {
        let mut state = SettingsState::new(LIGHT_EN.theme, LIGHT_EN.language);
        let token = state.begin_load().expect("idle state can start a load");
        let effect = state.apply_load(token, Ok(values.to_preferences()));
        assert_eq!(effect, SettingsEffect::Loaded(values));
        state
    }

    #[test]
    fn initial_load_calls_get_preferences_and_applies_returned_values() {
        let source = FakeSource::new();
        source.push_load(Ok(prefs(THEME_DARK, LANGUAGE_AR)));
        let mut state = SettingsState::new(LIGHT_EN.theme, LIGHT_EN.language);
        assert_eq!(state.load_phase(), SettingsLoadPhase::Idle);
        assert!(!state.can_edit());

        let token = state.begin_load().expect("first load starts");
        assert!(
            state.begin_load().is_none(),
            "a second load while one is in flight is ignored"
        );
        assert_eq!(state.load_phase(), SettingsLoadPhase::Loading);
        assert!(!state.can_edit());

        let result = ready(source.get_preferences()).map_err(SettingsError::from);
        let effect = state.apply_load(token, result);
        assert_eq!(
            effect,
            SettingsEffect::Loaded(SettingsValues::new(ThemeName::ChironDark, Lang::Ar))
        );
        assert_eq!(state.theme(), ThemeName::ChironDark);
        assert_eq!(state.language(), Lang::Ar);
        assert_eq!(
            state.selected_values(),
            SettingsValues::new(ThemeName::ChironDark, Lang::Ar)
        );
        assert_eq!(state.load_phase(), SettingsLoadPhase::Loaded);
        assert!(state.load_error().is_none());
        assert!(!state.save_success());
        assert!(state.can_edit());
    }

    #[test]
    fn load_failure_keeps_previous_values_without_writing_defaults() {
        let source = FakeSource::new();
        source.push_load(Err(http_error(500)));
        // 种子是 Chiron Light + en-US，而网关默认值是 Chiron Dark + zh-CN；
        // 失败后必须仍是种子值，不能“回退”成默认值。
        let mut state = SettingsState::new(LIGHT_EN.theme, LIGHT_EN.language);
        let token = state.begin_load().expect("load starts");
        let result = ready(source.get_preferences()).map_err(SettingsError::from);
        let effect = state.apply_load(token, result);
        match effect {
            SettingsEffect::LoadFailed(error) => {
                assert_eq!(error.kind(), SettingsErrorKind::Server);
                assert_eq!(error.status(), Some(500));
                assert!(!error.requires_auth());
            }
            other => panic!("expected LoadFailed, got {other:?}"),
        }
        assert_eq!(state.load_phase(), SettingsLoadPhase::Failed);
        assert!(!state.can_edit());
        assert_eq!(state.values(), LIGHT_EN);
        assert_eq!(state.selected_values(), LIGHT_EN);
        assert!(state.load_error().is_some());
        assert!(state.begin_theme(ThemeName::ChironDark).is_none());
    }

    #[test]
    fn save_success_adopts_the_server_returned_dto() {
        let source = FakeSource::new();
        let mut state = loaded_state(DARK_ZH);
        let request = state
            .begin_theme(ThemeName::ChironLight)
            .expect("a different theme starts a save");
        assert_eq!(request.target(), &prefs(THEME_LIGHT, LANGUAGE_ZH_CN));
        // 先乐观更新选中态；已保存/已确认值仍是旧值。
        assert_eq!(state.selected_theme(), ThemeName::ChironLight);
        assert_eq!(state.theme(), ThemeName::ChironDark);
        assert!(state.is_saving());
        assert!(!state.can_edit());

        // 服务端返回的 DTO 与请求目标不同（语言被规范成 ar）：以返回值为准。
        source.push_save(Ok(prefs(THEME_LIGHT, LANGUAGE_AR)));
        let target = request.target().clone();
        let result = ready(source.save_preferences(&target)).map_err(SettingsError::from);
        let effect = state.apply_save(request, result);
        assert_eq!(
            effect,
            SettingsEffect::Saved(SettingsValues::new(ThemeName::ChironLight, Lang::Ar))
        );
        assert_eq!(state.theme(), ThemeName::ChironLight);
        assert_eq!(state.language(), Lang::Ar);
        assert_eq!(
            state.selected_values(),
            SettingsValues::new(ThemeName::ChironLight, Lang::Ar)
        );
        assert!(state.save_success());
        assert!(state.save_error().is_none());
        assert!(!state.is_saving());
        assert!(state.can_edit());
        assert_eq!(source.saved_requests(), vec![target]);
    }

    #[test]
    fn save_failure_rolls_back_to_the_last_saved_value() {
        let source = FakeSource::new();
        let mut state = loaded_state(DARK_ZH);
        let request = state
            .begin_language(Lang::EnUs)
            .expect("a different language starts a save");
        assert_eq!(state.selected_language(), Lang::EnUs);
        assert_eq!(state.language(), Lang::ZhCn);

        source.push_save(Err(http_error(400)));
        let target = request.target().clone();
        let result = ready(source.save_preferences(&target)).map_err(SettingsError::from);
        let effect = state.apply_save(request, result);
        match effect {
            SettingsEffect::SaveFailed(error) => {
                assert_eq!(error.kind(), SettingsErrorKind::BadRequest);
                assert_eq!(error.status(), Some(400));
                assert!(!error.requires_auth());
            }
            other => panic!("expected SaveFailed, got {other:?}"),
        }
        assert_eq!(state.selected_language(), Lang::ZhCn);
        assert_eq!(state.values(), DARK_ZH);
        assert!(state.save_error().is_some());
        assert!(!state.save_success());
        assert!(!state.is_saving());
        assert!(state.can_edit());
    }

    #[test]
    fn external_request_before_load_is_queued_then_merged_with_server_values() {
        let mut state = SettingsState::new(LIGHT_EN.theme, LIGHT_EN.language);
        assert_eq!(
            state.request_theme(ThemeName::ChironDark),
            SettingsRequestOutcome::NeedsLoad
        );
        assert_eq!(
            state.request_language(Lang::Ar),
            SettingsRequestOutcome::NeedsLoad
        );
        assert!(!state.is_saving());

        let token = state.begin_load().expect("first load starts");
        assert_eq!(
            state.request_theme(ThemeName::ChironDark),
            SettingsRequestOutcome::Ignored,
            "the same theme is already queued before the load finishes"
        );
        assert_eq!(
            state.apply_load(token, Ok(prefs(THEME_DARK, LANGUAGE_ZH_CN))),
            SettingsEffect::Loaded(DARK_ZH)
        );

        // 加载返回的 zh-CN 保留；用户排队的 Ar 与之合并后真实保存，而不是先本地改。
        let request = state
            .take_pending_save()
            .expect("queued request starts saving");
        assert_eq!(request.target(), &prefs(THEME_DARK, LANGUAGE_AR));
        assert_eq!(state.values(), DARK_ZH);
        assert_eq!(
            state.selected_values(),
            SettingsValues::new(ThemeName::ChironDark, Lang::Ar)
        );
        // 旧加载令牌的迟到回包不能再覆盖保存中的状态。
        assert_eq!(
            state.apply_load(token, Ok(prefs(THEME_LIGHT, LANGUAGE_EN_US))),
            SettingsEffect::Ignored
        );
        assert_eq!(
            state.apply_save(request, Ok(prefs(THEME_DARK, LANGUAGE_AR))),
            SettingsEffect::Saved(SettingsValues::new(ThemeName::ChironDark, Lang::Ar))
        );
        assert_eq!(
            state.values(),
            SettingsValues::new(ThemeName::ChironDark, Lang::Ar)
        );
    }

    #[test]
    fn a_later_queued_selection_overrides_the_earlier_one() {
        let mut state = SettingsState::new(LIGHT_EN.theme, LIGHT_EN.language);
        let token = state.begin_load().expect("first load starts");
        assert_eq!(
            state.request_theme(ThemeName::ChironDark),
            SettingsRequestOutcome::Queued
        );
        // 加载期间再点回 seed 值：覆盖早先排队值，而不是保留旧请求稍后偷偷写回。
        assert_eq!(
            state.request_theme(ThemeName::ChironLight),
            SettingsRequestOutcome::Queued
        );
        assert_eq!(
            state.apply_load(token, Ok(prefs(THEME_LIGHT, LANGUAGE_EN_US))),
            SettingsEffect::Loaded(LIGHT_EN)
        );
        assert!(state.take_pending_save().is_none());
        assert_eq!(state.values(), LIGHT_EN);
    }

    #[test]
    fn request_while_saving_is_ignored_and_stale_save_tokens_do_not_apply() {
        let mut state = loaded_state(DARK_ZH);
        let request = match state.request_theme(ThemeName::ChironLight) {
            SettingsRequestOutcome::Saving(request) => request,
            other => panic!("expected a save request, got {other:?}"),
        };
        assert_eq!(
            state.request_language(Lang::Ar),
            SettingsRequestOutcome::Ignored,
            "a second write while saving must not race the in-flight request"
        );
        assert_eq!(
            state.apply_save(request.clone(), Ok(prefs(THEME_LIGHT, LANGUAGE_ZH_CN))),
            SettingsEffect::Saved(SettingsValues::new(ThemeName::ChironLight, Lang::ZhCn))
        );
        // 同一令牌重复/迟到回包必须被忽略。
        assert_eq!(
            state.apply_save(request, Ok(prefs(THEME_DARK, LANGUAGE_AR))),
            SettingsEffect::Ignored
        );
        assert_eq!(
            state.values(),
            SettingsValues::new(ThemeName::ChironLight, Lang::ZhCn)
        );

        // 通过同一入口再次请求并失败：写入口的乐观值回滚，Shell 的已确认值不变。
        let request = match state.request_language(Lang::Ar) {
            SettingsRequestOutcome::Saving(request) => request,
            other => panic!("expected a save request, got {other:?}"),
        };
        assert_eq!(state.selected_language(), Lang::Ar);
        let effect = state.apply_save(request, Err(server_error()));
        assert!(matches!(effect, SettingsEffect::SaveFailed(_)));
        assert_eq!(
            state.values(),
            SettingsValues::new(ThemeName::ChironLight, Lang::ZhCn)
        );
        assert_eq!(state.selected_values(), state.values());
        assert!(state.can_edit());
    }

    #[test]
    fn queued_external_request_is_dropped_when_load_fails() {
        let mut state = SettingsState::new(LIGHT_EN.theme, LIGHT_EN.language);
        let token = state.begin_load().expect("load starts");
        assert_eq!(
            state.request_theme(ThemeName::ChironDark),
            SettingsRequestOutcome::Queued
        );
        assert!(matches!(
            state.apply_load(token, Err(server_error())),
            SettingsEffect::LoadFailed(_)
        ));
        assert!(!state.can_edit());

        let token = state.begin_load().expect("retry starts");
        assert_eq!(
            state.apply_load(token, Ok(prefs(THEME_LIGHT, LANGUAGE_EN_US))),
            SettingsEffect::Loaded(LIGHT_EN)
        );
        assert!(
            state.take_pending_save().is_none(),
            "a failed load must not silently apply a stale queued click"
        );
        assert_eq!(state.values(), LIGHT_EN);
    }

    #[test]
    fn unauthenticated_save_rolls_back_and_requires_auth() {
        let source = FakeSource::new();
        let mut state = loaded_state(DARK_ZH);
        let request = state
            .begin_theme(ThemeName::ChironLight)
            .expect("a different theme starts a save");
        source.push_save(Err(ClientError::Unauthenticated(
            "token expired".to_owned(),
        )));
        let target = request.target().clone();
        let result = ready(source.save_preferences(&target)).map_err(SettingsError::from);
        let effect = state.apply_save(request, result);
        assert!(matches!(
            &effect,
            SettingsEffect::SaveFailed(error)
                if error.kind() == SettingsErrorKind::Unauthenticated && error.status() == Some(401)
        ));
        assert!(effect.requires_auth());
        assert_eq!(state.values(), DARK_ZH);
        assert_eq!(state.selected_values(), DARK_ZH);
        assert!(state.save_error().is_some_and(SettingsError::requires_auth));
        assert!(state.can_edit());
    }

    #[test]
    fn unauthenticated_load_fails_without_changing_values() {
        let source = FakeSource::new();
        source.push_load(Err(ClientError::Unauthenticated(
            "token expired".to_owned(),
        )));
        let mut state = SettingsState::new(LIGHT_EN.theme, LIGHT_EN.language);
        let token = state.begin_load().expect("load starts");
        let result = ready(source.get_preferences()).map_err(SettingsError::from);
        let effect = state.apply_load(token, result);
        assert!(matches!(
            &effect,
            SettingsEffect::LoadFailed(error)
                if error.kind() == SettingsErrorKind::Unauthenticated
        ));
        assert!(effect.requires_auth());
        assert_eq!(state.load_phase(), SettingsLoadPhase::Failed);
        assert!(!state.can_edit());
        assert_eq!(state.values(), LIGHT_EN);
        assert_eq!(state.selected_values(), LIGHT_EN);
        assert!(state.load_error().is_some_and(SettingsError::requires_auth));
    }

    #[test]
    fn duplicate_submissions_are_refused_while_a_save_is_in_flight() {
        let mut state = loaded_state(DARK_ZH);
        let first = state
            .begin_theme(ThemeName::ChironLight)
            .expect("first change starts a save");

        // 保存还在途：所有新选择/加载与再次提交都必须被拒绝，目标不能被改写。
        assert!(state.begin_theme(ThemeName::ChironDark).is_none());
        assert!(state.begin_theme(ThemeName::ChironLight).is_none());
        assert!(state.begin_language(Lang::EnUs).is_none());
        assert!(state.begin_load().is_none());
        assert_eq!(
            state.selected_values(),
            SettingsValues::new(ThemeName::ChironLight, Lang::ZhCn)
        );

        let target = first.target().clone();
        let effect = state.apply_save(first.clone(), Ok(target));
        assert!(matches!(effect, SettingsEffect::Saved(_)));
        // 重新点已保存的值不是一次更改，不发起保存。
        assert!(state.begin_theme(ThemeName::ChironLight).is_none());

        let second = state
            .begin_theme(ThemeName::ChironDark)
            .expect("a new change after completion starts a new save");
        // 上一个保存的迟到回包必须被丢弃，不能覆盖第二个保存的乐观选中态。
        let late = state.apply_save(first, Ok(prefs(THEME_LIGHT, LANGUAGE_ZH_CN)));
        assert_eq!(late, SettingsEffect::Ignored);
        assert_eq!(
            state.selected_values(),
            SettingsValues::new(ThemeName::ChironDark, Lang::ZhCn)
        );
        assert!(state.is_saving());

        let target = second.target().clone();
        let effect = state.apply_save(second, Ok(target));
        assert_eq!(
            effect,
            SettingsEffect::Saved(SettingsValues::new(ThemeName::ChironDark, Lang::ZhCn))
        );
    }

    #[test]
    fn duplicate_load_responses_are_ignored_and_reload_gets_a_new_token() {
        let mut state = SettingsState::new(LIGHT_EN.theme, LIGHT_EN.language);
        let first = state.begin_load().expect("first load starts");
        assert!(state.begin_load().is_none());

        let effect = state.apply_load(first, Ok(prefs(THEME_DARK, LANGUAGE_AR)));
        assert_eq!(
            effect,
            SettingsEffect::Loaded(SettingsValues::new(ThemeName::ChironDark, Lang::Ar))
        );
        // 同一个令牌的重复回包不再应用。
        let repeated = state.apply_load(first, Ok(prefs(THEME_LIGHT, LANGUAGE_EN_US)));
        assert_eq!(repeated, SettingsEffect::Ignored);
        assert_eq!(
            state.values(),
            SettingsValues::new(ThemeName::ChironDark, Lang::Ar)
        );

        let retry = state.begin_load().expect("reload after completion starts");
        assert_ne!(retry, first);
        let effect = state.apply_load(retry, Err(server_error()));
        assert!(matches!(effect, SettingsEffect::LoadFailed(_)));
        assert_eq!(
            state.values(),
            SettingsValues::new(ThemeName::ChironDark, Lang::Ar),
            "a reload failure keeps the last confirmed values"
        );

        let third = state.begin_load().expect("retry after failure starts");
        assert_ne!(third, retry);
    }

    #[test]
    fn client_errors_map_to_error_kinds_and_statuses() {
        let cases: Vec<(ClientError, SettingsErrorKind, Option<u16>)> = vec![
            (http_error(400), SettingsErrorKind::BadRequest, Some(400)),
            (http_error(422), SettingsErrorKind::BadRequest, Some(422)),
            (
                http_error(401),
                SettingsErrorKind::Unauthenticated,
                Some(401),
            ),
            (http_error(403), SettingsErrorKind::Forbidden, Some(403)),
            (http_error(413), SettingsErrorKind::TooLarge, Some(413)),
            (http_error(500), SettingsErrorKind::Server, Some(500)),
            (http_error(503), SettingsErrorKind::Server, Some(503)),
            (http_error(418), SettingsErrorKind::Unexpected, Some(418)),
            (
                ClientError::Transport {
                    kind: TransportErrorKind::Timeout,
                    message: "timed out".to_owned(),
                },
                SettingsErrorKind::Network,
                None,
            ),
            (
                ClientError::Transport {
                    kind: TransportErrorKind::Connect,
                    message: "connection refused".to_owned(),
                },
                SettingsErrorKind::Network,
                None,
            ),
            (
                ClientError::ResponseTooLarge { limit: 1024 },
                SettingsErrorKind::TooLarge,
                None,
            ),
            (
                ClientError::InvalidResponse("malformed body".to_owned()),
                SettingsErrorKind::InvalidResponse,
                None,
            ),
            (
                ClientError::Unsupported("not available".to_owned()),
                SettingsErrorKind::Unavailable,
                None,
            ),
            (
                ClientError::Config("invalid config".to_owned()),
                SettingsErrorKind::Unavailable,
                None,
            ),
            (
                ClientError::Unauthenticated("session expired".to_owned()),
                SettingsErrorKind::Unauthenticated,
                Some(401),
            ),
        ];

        for (error, kind, status) in cases {
            let mapped = SettingsError::from_client_error(&error);
            assert_eq!(mapped.kind(), kind, "mapping for {error:?}");
            assert_eq!(mapped.status(), status, "status for {error:?}");
            assert_eq!(
                mapped.requires_auth(),
                kind == SettingsErrorKind::Unauthenticated
            );
            for lang in Lang::ALL {
                assert!(
                    !error_reason(*lang, kind).trim().is_empty(),
                    "missing localized reason for {kind:?} in {lang:?}"
                );
            }
        }
    }

    #[test]
    fn invalid_wire_values_are_rolled_back_instead_of_defaulting() {
        let mut state = SettingsState::new(LIGHT_EN.theme, LIGHT_EN.language);
        let token = state.begin_load().expect("load starts");
        let effect = state.apply_load(token, Ok(prefs("solarized-dark", LANGUAGE_AR)));
        assert!(matches!(
            &effect,
            SettingsEffect::LoadFailed(error) if error.kind() == SettingsErrorKind::InvalidResponse
        ));
        assert_eq!(state.load_phase(), SettingsLoadPhase::Failed);
        assert_eq!(
            state.values(),
            LIGHT_EN,
            "an invalid load response must not replace current values with defaults"
        );
        assert_eq!(state.selected_values(), LIGHT_EN);

        let mut state = loaded_state(DARK_ZH);
        let request = state
            .begin_theme(ThemeName::ChironLight)
            .expect("a different theme starts a save");
        let effect = state.apply_save(request, Ok(prefs(THEME_LIGHT, "xx-YY")));
        assert!(matches!(
            &effect,
            SettingsEffect::SaveFailed(error) if error.kind() == SettingsErrorKind::InvalidResponse
        ));
        assert_eq!(state.values(), DARK_ZH);
        assert_eq!(state.selected_values(), DARK_ZH);
        assert!(state.save_error().is_some());
        assert!(state.can_edit());
    }

    #[test]
    fn settings_values_round_trip_the_client_wire_contract() {
        for theme in ThemeName::ALL {
            for lang in Lang::ALL {
                let values = SettingsValues::new(*theme, *lang);
                let dto = values.to_preferences();
                assert_eq!(dto, UserPreferences::new(theme.id(), lang.tag()));
                assert_eq!(SettingsValues::from_preferences(&dto), Some(values));
            }
        }
        assert_eq!(
            LIGHT_EN.to_preferences(),
            UserPreferences::new(THEME_LIGHT, LANGUAGE_EN_US)
        );
        assert_eq!(
            DARK_ZH.to_preferences(),
            UserPreferences::new(THEME_DARK, LANGUAGE_ZH_CN)
        );
        assert_eq!(
            SettingsValues::from_preferences(&prefs("chiron-light", LANGUAGE_ZH_CN)),
            Some(SettingsValues::new(ThemeName::ChironLight, Lang::ZhCn))
        );
        // 语言只接受契约里的精确 wire 值；主题只接受 Chiron 的两个品牌主题。
        assert_eq!(
            SettingsValues::from_preferences(&prefs(THEME_DARK, "en")),
            None
        );
        assert_eq!(
            SettingsValues::from_preferences(&prefs(THEME_DARK, "fr")),
            None
        );
        assert_eq!(
            SettingsValues::from_preferences(&prefs("solarized-dark", LANGUAGE_AR)),
            None
        );
    }

    #[test]
    fn every_settings_string_is_translated_in_all_three_languages() {
        for key in T::ALL {
            for lang in Lang::ALL {
                let value = text(*lang, *key);
                assert!(!value.trim().is_empty(), "{key:?} has no text for {lang:?}");
                match lang {
                    Lang::ZhCn => assert!(
                        value
                            .chars()
                            .any(|ch| ('\u{4E00}'..='\u{9FFF}').contains(&ch)),
                        "{key:?} zh-CN text has no CJK characters: {value:?}"
                    ),
                    Lang::EnUs => assert!(
                        value.chars().any(|ch| ch.is_ascii_alphabetic()),
                        "{key:?} en-US text has no Latin letters: {value:?}"
                    ),
                    Lang::Ar => assert!(
                        value
                            .chars()
                            .any(|ch| ('\u{0600}'..='\u{06FF}').contains(&ch)),
                        "{key:?} ar text has no Arabic characters: {value:?}"
                    ),
                }
            }
            assert_ne!(
                text(Lang::ZhCn, *key),
                text(Lang::EnUs, *key),
                "{key:?} should not reuse the English text for zh-CN"
            );
        }
    }

    #[test]
    fn theme_and_language_labels_cover_every_value_in_every_language() {
        for theme in ThemeName::ALL {
            assert!(!theme.id().is_empty());
            for lang in Lang::ALL {
                assert!(
                    !text(*lang, theme_label(*theme)).trim().is_empty(),
                    "missing theme label for {} in {lang:?}",
                    theme.id()
                );
            }
            assert!(matches!(theme_icon(*theme), IconKind::Sun | IconKind::Moon));
        }
        for language in Lang::ALL {
            assert!(!native_language_name(*language).trim().is_empty());
            assert!(!language.tag().is_empty());
            assert!(language_index(*language) < Lang::ALL.len());
        }
        assert_eq!(native_language_name(Lang::ZhCn), "简体中文");
        assert_eq!(native_language_name(Lang::EnUs), "English");
        assert_eq!(native_language_name(Lang::Ar), "العربية");
        assert_eq!(theme_index(ThemeName::ChironLight), 0);
        assert_eq!(theme_index(ThemeName::ChironDark), 1);
        assert_eq!(language_index(Lang::ZhCn), 0);
        assert_eq!(language_index(Lang::EnUs), 1);
        assert_eq!(language_index(Lang::Ar), 2);
    }

    #[test]
    fn account_info_is_shown_only_for_real_identity_data() {
        let source = FakeSource::new();
        let mut state = loaded_state(DARK_ZH);
        assert_eq!(state.account(), &SettingsAccountState::Idle);
        let token = state.begin_account_load().expect("account load starts");
        assert!(
            state.begin_account_load().is_none(),
            "a second account load while one is in flight is ignored"
        );

        source.push_user(Ok(AuthUser {
            email: "owner@example.test".to_owned(),
            name: "Owner".to_owned(),
            role: "owner".to_owned(),
            ..AuthUser::default()
        }));
        let result = ready(source.current_user()).map_err(SettingsError::from);
        let effect = state.apply_account(token, result);
        assert_eq!(effect, SettingsEffect::AccountLoaded);
        let user = state.account().user().expect("loaded identity is visible");
        assert_eq!(user.email, "owner@example.test");
        assert_eq!(user.role, "owner");
        // 同一令牌的重复/迟到回包不能覆盖已加载身份。
        assert_eq!(
            state.apply_account(token, Ok(AuthUser::default())),
            SettingsEffect::Ignored
        );
        assert!(matches!(
            state.account(),
            SettingsAccountState::Loaded(user) if user.email == "owner@example.test"
        ));

        let mut state = loaded_state(DARK_ZH);
        let token = state.begin_account_load().expect("account load starts");
        let effect = state.apply_account(token, Ok(AuthUser::default()));
        assert_eq!(effect, SettingsEffect::AccountUnavailable);
        assert_eq!(state.account().user(), None);
        assert_eq!(state.account(), &SettingsAccountState::Unavailable);

        let mut state = loaded_state(DARK_ZH);
        let token = state.begin_account_load().expect("account load starts");
        let missing =
            SettingsError::from_client_error(&ClientError::Unauthenticated("expired".to_owned()));
        let effect = state.apply_account(token, Err(missing));
        assert!(matches!(effect, SettingsEffect::AccountFailed(_)));
        assert!(effect.requires_auth());
        assert_eq!(state.account().user(), None);
        assert_eq!(state.account(), &SettingsAccountState::Unavailable);
    }

    #[test]
    fn about_section_has_all_translations_and_exposes_the_compile_time_version() {
        for lang in [Lang::ZhCn, Lang::EnUs, Lang::Ar] {
            assert!(!text(lang, T::AboutSection).is_empty());
            assert!(!text(lang, T::VersionLabel).is_empty());
            assert!(!text(lang, T::VersionDescription).is_empty());
        }
        assert_eq!(crate::VERSION, env!("CARGO_PKG_VERSION"));
        assert_eq!(crate::VERSION, "2.270101.1");
    }

    #[test]
    fn connection_target_omits_remote_fields_in_local_mode() {
        let mut editor = ConnectionEditor::from_saved(ConnectionSettings::new(
            ConnectionMode::Remote,
            Some("https://gateway.example.test".to_owned()),
            true,
        ));
        editor.set_mode(ConnectionMode::Local);
        let local = editor.target("https://leftover.example.test");
        assert_eq!(local.mode, ConnectionMode::Local);
        assert_eq!(local.api_url, None);
        assert!(!local.allow_insecure);

        editor.set_mode(ConnectionMode::Remote);
        editor.set_allow_insecure(true);
        let remote = editor.target("  https://gateway.example.test  ");
        assert_eq!(remote.mode, ConnectionMode::Remote);
        assert_eq!(
            remote.api_url.as_deref(),
            Some("https://gateway.example.test")
        );
        assert!(remote.allow_insecure);
        assert_eq!(editor.target("   ").api_url, None);
    }

    #[test]
    fn connection_editor_only_adopts_values_after_successful_host_save() {
        let mut editor = ConnectionEditor::from_saved(ConnectionSettings::new(
            ConnectionMode::Local,
            None,
            false,
        ));
        editor.set_mode(ConnectionMode::Remote);
        editor.set_allow_insecure(true);
        let target = editor.target("http://gateway.example.test");
        assert_eq!(
            target.api_url.as_deref(),
            Some("http://gateway.example.test")
        );
        editor.apply_save(Err("plaintext rejected".to_owned()));
        assert_eq!(editor.saved().mode, ConnectionMode::Local);
        assert_eq!(editor.saved().api_url, None);
        // The URL stays in the input; the draft records only edits that can be persisted.
        assert_eq!(editor.draft.mode, ConnectionMode::Remote);
        assert!(editor.draft.allow_insecure);
        assert_eq!(editor.draft.api_url, None);
        assert_eq!(
            editor.notice,
            Some(ConnectionNotice::Error("plaintext rejected".to_owned()))
        );

        let saved = ConnectionSettings::new(
            ConnectionMode::Remote,
            Some("https://normalized.example.test".to_owned()),
            false,
        );
        editor.apply_save(Ok(saved.clone()));
        assert_eq!(editor.saved(), &saved);
        assert_eq!(editor.draft, saved);
        assert_eq!(editor.notice, Some(ConnectionNotice::Saved));
    }

    #[test]
    fn server_feature_lists_do_not_hide_missing_capabilities() {
        assert_eq!(join_features(Vec::new()), "—");
        assert_eq!(join_features(vec!["sessions", "turns"]), "sessions, turns");
        for lang in Lang::ALL {
            for key in [
                T::ConnectionSection,
                T::SaveConnection,
                T::ServerInfoTitle,
                T::ServerInfoUnavailable,
            ] {
                assert!(!text(*lang, key).trim().is_empty(), "{key:?} in {lang:?}");
            }
        }
    }
}
