//! DSH 风格 Models 页面（独立 GPUI 实体 + 无窗口状态控制器）。
//!
//! 本页是 Models 的第一切片：**只读当前配置 + 真实连通性探活**。
//!
//! - 配置来自真实 `ChironClient::get_models()`（`GET /v1/models`）：Provider 家族、协议、
//!   模型名、是否已配置凭据（仅布尔）、端点 origin、是否支持真实探活；
//! - “测试连接”来自真实 `ChironClient::probe_models()`（`POST /v1/models/probe`）：网关用
//!   已注入的真实 Provider 发出一次最小 Chat Completions 请求；成功、上游失败、网关错误
//!   与超时分别展示，不伪装成功，也不把上游 401 当成网关会话失效；
//! - 不包含 API key 输入框、新增/编辑/删除 Provider、切换模型或任何“仅内存生效”的管理
//!   控件。多 Provider 管理、密钥存储、模型目录、会话/按 Agent 模型选择尚未实现；
//! - 文案使用页面内 `zh-CN` / `en-US` / `ar` 小表，不改共享 `i18n.rs`；颜色、字体、圆角、
//!   间距来自 `DshPalette` / `dsh_tokens`，按钮与徽标复用共享 DSH 组件。
//! - 不引用 `AppShell` 或 `shell::*` 的私有状态，桌面与 wasm 共用。
//!
//! # Shell 接入
//!
//! ```ignore
//! // 真实 client；进入 Models 页面时创建一次（或用 Option<Entity<ModelsPage>> 懒加载）：
//! let models = cx.new(|_| ModelsPage::new(client.clone(), theme_name, lang));
//! // 未认证事件：本页不内嵌登录表单，通知 Shell 切到登录流程。
//! let _sub = cx.subscribe(&models, |_shell: &mut AppShell, _page, event: &ModelsEvent, cx| {
//!     match event {
//!         ModelsEvent::Unauthenticated => { /* 收起认证 UI / 切到登录页 */ }
//!     }
//!     cx.notify();
//! });
//! // 渲染页面：.child(models.clone())
//! // 每次主题或语言变化后：
//! let mut changed = false;
//! models.update(cx, |page, cx| {
//!     changed |= page.set_theme(theme_name);
//!     changed |= page.set_lang(lang);
//!     if changed { cx.notify(); }
//! });
//! // 需要重新读取配置（例如服务重启后）时：models.update(cx, |page, cx| { page.refresh(cx); });
//! ```
//!
//! 首次渲染会自动读取一次配置（幂等）；探活只在用户点击或宿主调用 [`ModelsPage::probe`]
//! 时执行。主题切换、语言切换不丢配置或探活结果；刷新会清空旧探活结果。

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use chiron_client::{
    ChironClient, ClientError, ModelProbeResult, ModelProbeStatus, ModelProviderInfo, ModelsInfo,
    TransportErrorKind,
};
use gpui_kit::base::{LogicalStyledExt as _, StyledExt as _};
use gpui_kit::prelude::{
    FluentBuilder as _, InteractiveElement as _, StatefulInteractiveElement as _,
};
use gpui_kit::*;

use crate::components::{Badge, BadgeTone, Button, ButtonSize, apply_type, color};
use crate::dsh_theme::{DshPalette as Palette, DshTheme, dsh_theme_for};
use crate::dsh_tokens::{
    DSH_HAIRLINE_WIDTH, DSH_RADIUS_LG, DSH_RADIUS_XL, DSH_SPACE_2, DSH_SPACE_6, DSH_SPACE_8,
    DSH_SPACE_10, DSH_SPACE_12, DSH_SPACE_24, DSH_SPACE_32, DSH_TYPE_BASE_16_STRONG,
    DSH_TYPE_CODE_SMALL, DSH_TYPE_CONTROL, DSH_TYPE_CONTROL_STRONG, DSH_TYPE_MICRO, DSH_TYPE_SMALL,
    DSH_TYPE_TITLE_L,
};
use crate::i18n::{Lang, Msg, tr};
use crate::icons::{Icon, IconKind};
use crate::theme::ThemeName;

/// Models 内容列最大宽度（DSH ModelsSection：720px）。
const MODELS_CONTENT_WIDTH: f32 = 720.0;
/// 状态卡片中的图标容器边长。
const MODELS_STATE_ICON_SIZE: f32 = 40.0;
/// Provider 卡片头部图标容器边长。
const MODELS_PROVIDER_ICON_SIZE: f32 = 36.0;
/// 信息行最小高度。
const MODELS_ROW_MIN_HEIGHT: f32 = 44.0;
/// 卡片内边距。
const MODELS_CARD_PADDING: f32 = 14.0;

// ---------------------------------------------------------------------------
// 数据源抽象
// ---------------------------------------------------------------------------

/// Models 页面需要的异步 future 类型（native 要求 `Send`，wasm 不要求）。
#[cfg(not(target_arch = "wasm32"))]
pub type ModelsFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;
/// Models 页面需要的异步 future 类型（wasm 版本）。
#[cfg(target_arch = "wasm32")]
pub type ModelsFuture<'a, T> = Pin<Box<dyn Future<Output = T> + 'a>>;

/// Models 页面的最小数据源。
///
/// 只有两个真实能力：读取当前配置、执行真实探活。故意没有保存/新增/删除 Provider 或写入
/// 密钥的方法——这些后端能力尚不存在，页面不能伪装成功。
pub trait ModelsSource: Send + Sync {
    /// `GET /v1/models`：当前 Provider 的安全只读描述。
    fn get_models(&self) -> ModelsFuture<'_, Result<ModelsInfo, ClientError>>;
    /// `POST /v1/models/probe`：一次真实探活。
    fn probe_models(&self) -> ModelsFuture<'_, Result<ModelProbeResult, ClientError>>;
}

/// 用真实 `ChironClient` 实现 [`ModelsSource`]。
pub struct ClientModelsSource {
    client: Arc<dyn ChironClient>,
}

impl ClientModelsSource {
    /// 包装真实客户端；不缓存密钥、不读取任何环境变量。
    pub fn new(client: Arc<dyn ChironClient>) -> Self {
        Self { client }
    }
}

impl ModelsSource for ClientModelsSource {
    fn get_models(&self) -> ModelsFuture<'_, Result<ModelsInfo, ClientError>> {
        Box::pin(async move { self.client.get_models().await })
    }

    fn probe_models(&self) -> ModelsFuture<'_, Result<ModelProbeResult, ClientError>> {
        Box::pin(async move { self.client.probe_models().await })
    }
}

impl From<Arc<dyn ChironClient>> for ClientModelsSource {
    fn from(client: Arc<dyn ChironClient>) -> Self {
        Self::new(client)
    }
}

// ---------------------------------------------------------------------------
// 错误分类（只保留稳定类别与 HTTP 状态，不保存服务端自由文本）
// ---------------------------------------------------------------------------

/// 页面可展示的加载/请求错误类别。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModelsErrorKind {
    /// 客户端自身的配置错误。
    Configuration,
    /// 无法连接网关或传输失败。
    Network,
    /// 请求超时。
    Timeout,
    /// 会话缺失、失效或 401。
    Unauthenticated,
    /// 当前角色缺少所需权限（403）。
    Forbidden,
    /// 网关没有 Models 接口（404）。
    NotFound,
    /// 429：请求过于频繁，或已有探活正在进行。
    RateLimited,
    /// 503：网关没有注入 Provider。
    ProviderUnavailable,
    /// 500–599：网关内部错误。
    Server,
    /// 其他非成功 HTTP 状态。
    Http,
    /// 响应体超过客户端上限。
    ResponseTooLarge,
    /// 成功状态码但响应格式不符合契约。
    InvalidResponse,
    /// 当前客户端不支持该操作。
    Unsupported,
}

/// 脱敏后的错误分类；不保存 `ClientError` 中的服务器消息或错误码文本。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelsError {
    /// 错误类别。
    pub kind: ModelsErrorKind,
    /// 仅 HTTP 错误保留状态码。
    pub status: Option<u16>,
}

impl ModelsError {
    /// 把客户端错误归类；丢弃原始消息与任意文本。
    pub fn from_client(error: &ClientError) -> Self {
        let (kind, status) = match error {
            ClientError::Config(_) => (ModelsErrorKind::Configuration, None),
            ClientError::Transport {
                kind: TransportErrorKind::Timeout,
                ..
            } => (ModelsErrorKind::Timeout, None),
            ClientError::Transport { .. } => (ModelsErrorKind::Network, None),
            ClientError::HttpStatus { status, code, .. } => {
                let kind = match status {
                    401 => ModelsErrorKind::Unauthenticated,
                    403 => ModelsErrorKind::Forbidden,
                    404 => ModelsErrorKind::NotFound,
                    429 => ModelsErrorKind::RateLimited,
                    503 if matches!(
                        code.as_deref(),
                        Some("provider_unavailable" | "service_unavailable")
                    ) =>
                    {
                        ModelsErrorKind::ProviderUnavailable
                    }
                    500..=599 => ModelsErrorKind::Server,
                    _ => ModelsErrorKind::Http,
                };
                (kind, Some(*status))
            }
            ClientError::ResponseTooLarge { .. } => (ModelsErrorKind::ResponseTooLarge, None),
            ClientError::InvalidResponse(_) => (ModelsErrorKind::InvalidResponse, None),
            ClientError::Unauthenticated(_) => (ModelsErrorKind::Unauthenticated, None),
            ClientError::Unsupported(_) => (ModelsErrorKind::Unsupported, None),
        };
        Self { kind, status }
    }

    /// 是否表示会话已不可用。
    pub fn is_unauthenticated(&self) -> bool {
        self.kind == ModelsErrorKind::Unauthenticated
    }
}

impl From<&ClientError> for ModelsError {
    fn from(error: &ClientError) -> Self {
        Self::from_client(error)
    }
}

// ---------------------------------------------------------------------------
// 页面状态与事件
// ---------------------------------------------------------------------------

/// 当前 Provider 配置的加载阶段。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ModelsLoad {
    /// 尚未开始（首次渲染会自动开始）。
    Idle,
    /// 正在读取；旧配置会被清空，避免展示过期信息。
    Loading,
    /// 已取得真实结果（可能明确为未配置）。
    Ready,
    /// 读取失败（含 401）。
    Failed(ModelsError),
}

/// 探活阶段。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProbePhase {
    /// 尚未测试（或配置刚刷新）。
    Idle,
    /// 正在等待网关/上游；按钮禁用，重复点击被控制器拒绝。
    Running,
    /// 网关已执行探活并返回真实结果（可能成功、上游失败或不支持）。
    Done(ModelProbeResult),
    /// 探活请求本身失败（网关 401/403/429/500/503、传输或解析错误）。
    Failed(ModelsError),
}

/// 页面发往宿主的唯一事件。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ModelsEvent {
    /// 配置读取或探活收到 401；Shell 应切到登录流程。
    Unauthenticated,
}

// ---------------------------------------------------------------------------
// 无窗口状态控制器
// ---------------------------------------------------------------------------

/// Models 页面状态机；不依赖 GPUI，可在无窗口测试中直接驱动。
pub struct ModelsController {
    source: Arc<dyn ModelsSource>,
    load: ModelsLoad,
    config: Option<ModelsInfo>,
    probe: ProbePhase,
    load_epoch: u64,
    probe_epoch: u64,
}

impl ModelsController {
    /// 创建空闲控制器；在 [`ModelsController::begin_load`] 前不会发出请求。
    pub fn new(source: Arc<dyn ModelsSource>) -> Self {
        Self {
            source,
            load: ModelsLoad::Idle,
            config: None,
            probe: ProbePhase::Idle,
            load_epoch: 0,
            probe_epoch: 0,
        }
    }

    /// 数据源。
    pub fn source(&self) -> &Arc<dyn ModelsSource> {
        &self.source
    }

    /// 配置加载阶段。
    pub fn load(&self) -> &ModelsLoad {
        &self.load
    }

    /// 最近一次成功读取的真实配置。
    pub fn config(&self) -> Option<&ModelsInfo> {
        self.config.as_ref()
    }

    /// 当前探活阶段。
    pub fn probe_phase(&self) -> &ProbePhase {
        &self.probe
    }

    /// 是否正在探活。
    pub fn is_probe_running(&self) -> bool {
        matches!(self.probe, ProbePhase::Running)
    }

    /// 当前是否允许发起探活：已加载、Provider 已配置且支持真实探活、没有进行中的探活。
    pub fn can_probe(&self) -> bool {
        if self.load != ModelsLoad::Ready || self.is_probe_running() {
            return false;
        }
        self.config.as_ref().is_some_and(|info| {
            info.configured && info.provider.as_ref().is_some_and(|p| p.probe_supported)
        })
    }

    /// 开始（或重新）读取配置；正在加载时拒绝并返回 `None`。
    ///
    /// 刷新会清空旧配置与旧探活结果，并让尚未返回的探活结果失效。
    pub fn begin_load(&mut self) -> Option<u64> {
        if self.load == ModelsLoad::Loading {
            return None;
        }
        self.load_epoch = self.load_epoch.wrapping_add(1);
        self.probe_epoch = self.probe_epoch.wrapping_add(1);
        self.load = ModelsLoad::Loading;
        self.config = None;
        self.probe = ProbePhase::Idle;
        Some(self.load_epoch)
    }

    /// 收回一次配置读取结果；过期 epoch 或非加载态的结果被丢弃。
    ///
    /// 返回需要发给宿主的事件（仅 401 时存在）。
    pub fn apply_load(
        &mut self,
        epoch: u64,
        result: Result<ModelsInfo, ModelsError>,
    ) -> Option<ModelsEvent> {
        if epoch != self.load_epoch || self.load != ModelsLoad::Loading {
            return None;
        }
        let failure = match result {
            Ok(info) if info.configured == info.provider.is_some() => {
                self.config = Some(info);
                self.load = ModelsLoad::Ready;
                self.probe = ProbePhase::Idle;
                return None;
            }
            // 配置与 Provider 描述矛盾：按契约错误处理，不渲染半真半假的状态。
            Ok(_) => ModelsError {
                kind: ModelsErrorKind::InvalidResponse,
                status: None,
            },
            Err(error) => error,
        };
        let unauthenticated = failure.is_unauthenticated();
        self.config = None;
        self.load = ModelsLoad::Failed(failure);
        self.probe = ProbePhase::Idle;
        unauthenticated.then_some(ModelsEvent::Unauthenticated)
    }

    /// 开始一次真实探活；条件不满足或已有探活进行中时返回 `None`。
    pub fn begin_probe(&mut self) -> Option<u64> {
        if !self.can_probe() {
            return None;
        }
        self.probe_epoch = self.probe_epoch.wrapping_add(1);
        self.probe = ProbePhase::Running;
        Some(self.probe_epoch)
    }

    /// 收回一次探活结果；过期 epoch 或非运行态的结果被丢弃。
    ///
    /// 探活请求本身 401 时会清空配置并返回 [`ModelsEvent::Unauthenticated`]；上游 401 属于
    /// 正常的 [`ProbePhase::Done`] 结果，不会触发该事件。
    pub fn apply_probe(
        &mut self,
        epoch: u64,
        result: Result<ModelProbeResult, ModelsError>,
    ) -> Option<ModelsEvent> {
        if epoch != self.probe_epoch || self.probe != ProbePhase::Running {
            return None;
        }
        match result {
            Ok(report) => {
                self.probe = ProbePhase::Done(report);
                None
            }
            Err(error) if error.is_unauthenticated() => {
                self.config = None;
                self.probe = ProbePhase::Idle;
                self.load = ModelsLoad::Failed(error);
                Some(ModelsEvent::Unauthenticated)
            }
            Err(error) => {
                self.probe = ProbePhase::Failed(error);
                None
            }
        }
    }
}

// ---------------------------------------------------------------------------
// 文案（页面内 zh-CN / en-US / ar 小表，不改共享 i18n.rs）
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ModelsTextKey {
    Subtitle,
    ConfigTitle,
    Configured,
    Provider,
    Protocol,
    Model,
    Credentials,
    CredentialsConfigured,
    CredentialsMissing,
    Endpoint,
    ProbeSupport,
    Supported,
    NotSupported,
    NotProvided,
    Unknown,
    MockNote,
    NotConfiguredTitle,
    NotConfiguredBody,
    ProbeTitle,
    ProbeDescription,
    ProbeAction,
    ProbeRunning,
    ProbeRunningBody,
    ProbeNotTested,
    ProbeOk,
    ProbeOkBody,
    ProbeFailed,
    ProbeUnsupported,
    ProbeUnsupportedBody,
    ProbeError,
    ProbePersistenceNote,
    Latency,
    LoadingBody,
    ErrorTitle,
    AuthRequiredTitle,
    AuthRequiredBody,
    ErrorForbidden,
    ErrorNotFound,
    ErrorRateLimited,
    ErrorProviderUnavailable,
    ErrorTimeout,
    ErrorNetwork,
    ErrorServer,
    ErrorConfiguration,
    ErrorHttp,
    ErrorResponseTooLarge,
    ErrorInvalidResponse,
    ErrorUnsupported,
    ScopeTitle,
    ScopeBody,
    Refresh,
    ProbeFailureUnauthorized,
    ProbeFailureForbidden,
    ProbeFailureNotFound,
    ProbeFailureBadRequest,
    ProbeFailureRateLimited,
    ProbeFailureServer,
    ProbeFailureHttp,
    ProbeFailureTimeout,
    ProbeFailureTransport,
    ProbeFailureInvalidResponse,
    ProbeFailureInvalidConfig,
    ProbeFailureStream,
    ProbeFailureUnknown,
}

#[cfg(test)]
impl ModelsTextKey {
    const ALL: &'static [ModelsTextKey] = &[
        Self::Subtitle,
        Self::ConfigTitle,
        Self::Configured,
        Self::Provider,
        Self::Protocol,
        Self::Model,
        Self::Credentials,
        Self::CredentialsConfigured,
        Self::CredentialsMissing,
        Self::Endpoint,
        Self::ProbeSupport,
        Self::Supported,
        Self::NotSupported,
        Self::NotProvided,
        Self::Unknown,
        Self::MockNote,
        Self::NotConfiguredTitle,
        Self::NotConfiguredBody,
        Self::ProbeTitle,
        Self::ProbeDescription,
        Self::ProbeAction,
        Self::ProbeRunning,
        Self::ProbeRunningBody,
        Self::ProbeNotTested,
        Self::ProbeOk,
        Self::ProbeOkBody,
        Self::ProbeFailed,
        Self::ProbeUnsupported,
        Self::ProbeUnsupportedBody,
        Self::ProbeError,
        Self::ProbePersistenceNote,
        Self::Latency,
        Self::LoadingBody,
        Self::ErrorTitle,
        Self::AuthRequiredTitle,
        Self::AuthRequiredBody,
        Self::ErrorForbidden,
        Self::ErrorNotFound,
        Self::ErrorRateLimited,
        Self::ErrorProviderUnavailable,
        Self::ErrorTimeout,
        Self::ErrorNetwork,
        Self::ErrorServer,
        Self::ErrorConfiguration,
        Self::ErrorHttp,
        Self::ErrorResponseTooLarge,
        Self::ErrorInvalidResponse,
        Self::ErrorUnsupported,
        Self::ScopeTitle,
        Self::ScopeBody,
        Self::Refresh,
        Self::ProbeFailureUnauthorized,
        Self::ProbeFailureForbidden,
        Self::ProbeFailureNotFound,
        Self::ProbeFailureBadRequest,
        Self::ProbeFailureRateLimited,
        Self::ProbeFailureServer,
        Self::ProbeFailureHttp,
        Self::ProbeFailureTimeout,
        Self::ProbeFailureTransport,
        Self::ProbeFailureInvalidResponse,
        Self::ProbeFailureInvalidConfig,
        Self::ProbeFailureStream,
        Self::ProbeFailureUnknown,
    ];
}

/// (key, zh-CN, en-US, ar)。新增 key 时三语都必须补全（测试守卫）。
const MODELS_TEXT: &[(ModelsTextKey, &str, &str, &str)] = &[
    (
        ModelsTextKey::Subtitle,
        "查看网关当前注入的模型 Provider，并执行一次真实连通性测试。",
        "Inspect the model provider configured on the gateway and run a real connectivity test.",
        "اعرض مزوّد النماذج المُهيّأ حاليًا في البوابة وشغّل اختبار اتصال حقيقيًا.",
    ),
    (
        ModelsTextKey::ConfigTitle,
        "当前配置",
        "Current configuration",
        "الإعداد الحالي",
    ),
    (ModelsTextKey::Configured, "已配置", "Configured", "مُهيّأ"),
    (ModelsTextKey::Provider, "Provider", "Provider", "المزوّد"),
    (ModelsTextKey::Protocol, "协议", "Protocol", "البروتوكول"),
    (ModelsTextKey::Model, "模型", "Model", "النموذج"),
    (
        ModelsTextKey::Credentials,
        "凭据",
        "Credential",
        "بيانات الاعتماد",
    ),
    (
        ModelsTextKey::CredentialsConfigured,
        "已配置（仅显示状态，不显示密钥）",
        "Configured (status only, key not shown)",
        "مُهيّأة (الحالة فقط، دون عرض المفتاح)",
    ),
    (
        ModelsTextKey::CredentialsMissing,
        "未配置",
        "Not configured",
        "غير مُهيّأة",
    ),
    (
        ModelsTextKey::Endpoint,
        "端点来源",
        "Endpoint origin",
        "أصل نقطة النهاية",
    ),
    (
        ModelsTextKey::ProbeSupport,
        "真实探活",
        "Live probe",
        "اختبار مباشر",
    ),
    (ModelsTextKey::Supported, "支持", "Supported", "مدعوم"),
    (
        ModelsTextKey::NotSupported,
        "不支持",
        "Not supported",
        "غير مدعوم",
    ),
    (
        ModelsTextKey::NotProvided,
        "未提供",
        "Not provided",
        "غير متوفر",
    ),
    (ModelsTextKey::Unknown, "未知", "Unknown", "غير معروف"),
    (
        ModelsTextKey::MockNote,
        "当前为测试用 Mock Provider：它不是真实上游，不支持连通性测试。",
        "This is a Mock Provider used for tests: it is not a real upstream and cannot be probed.",
        "هذا مزوّد Mock للاختبار فقط: ليس خدمة خارجية حقيقية ولا يدعم اختبار الاتصال.",
    ),
    (
        ModelsTextKey::NotConfiguredTitle,
        "尚未配置模型 Provider",
        "No model provider configured",
        "لم يتم تهيئة مزوّد نماذج",
    ),
    (
        ModelsTextKey::NotConfiguredBody,
        "网关启动时没有注入 Provider。桌面端与 CLI 通过环境变量 CHIRON_OPENAI_API_KEY、CHIRON_OPENAI_MODEL（可选 CHIRON_OPENAI_BASE_URL）配置后重启服务。",
        "The gateway started without a provider. Desktop and CLI deployments configure CHIRON_OPENAI_API_KEY and CHIRON_OPENAI_MODEL (optionally CHIRON_OPENAI_BASE_URL), then restart the service.",
        "بدأت البوابة دون مزوّد. يتم تهيئة تطبيقات سطح المكتب وسطر الأوامر عبر CHIRON_OPENAI_API_KEY و CHIRON_OPENAI_MODEL (واختياريًا CHIRON_OPENAI_BASE_URL)، ثم أعد تشغيل الخدمة.",
    ),
    (
        ModelsTextKey::ProbeTitle,
        "连接测试",
        "Connectivity test",
        "اختبار الاتصال",
    ),
    (
        ModelsTextKey::ProbeDescription,
        "向当前上游发送一次最小 Chat Completions 请求；成功表示已收到真实响应流的首个事件。",
        "Sends one minimal Chat Completions request to the upstream. Success means the first real stream event was received.",
        "يرسل طلب Chat Completions مصغّرًا واحدًا إلى المزوّد؛ النجاح يعني استلام أول حدث حقيقي من البث.",
    ),
    (
        ModelsTextKey::ProbeAction,
        "测试连接",
        "Test connection",
        "اختبار الاتصال",
    ),
    (
        ModelsTextKey::ProbeRunning,
        "测试中…",
        "Testing…",
        "جارٍ الاختبار…",
    ),
    (
        ModelsTextKey::ProbeRunningBody,
        "正在发送最小请求并等待上游响应…",
        "Sending a minimal request and waiting for the upstream response…",
        "يُرسل طلب مصغّر وينتظر استجابة المزوّد…",
    ),
    (
        ModelsTextKey::ProbeNotTested,
        "尚未测试",
        "Not tested",
        "لم يُختبر",
    ),
    (
        ModelsTextKey::ProbeOk,
        "连接正常",
        "Connected",
        "الاتصال ناجح",
    ),
    (
        ModelsTextKey::ProbeOkBody,
        "已收到上游的真实响应。",
        "A real upstream response was received.",
        "تم استلام استجابة حقيقية من المزوّد.",
    ),
    (
        ModelsTextKey::ProbeFailed,
        "连接失败",
        "Connection failed",
        "فشل الاتصال",
    ),
    (
        ModelsTextKey::ProbeUnsupported,
        "不支持测试",
        "Probe unsupported",
        "الاختبار غير مدعوم",
    ),
    (
        ModelsTextKey::ProbeUnsupportedBody,
        "当前 Provider 不支持安全探活；本页只展示真实配置，不会伪造连接成功。",
        "This provider does not support a safe probe. The page shows the real configuration only and never fakes a successful connection.",
        "هذا المزوّد لا يدعم اختبارًا آمنًا. تعرض الصفحة الإعداد الحقيقي فقط ولا تُظهر نجاحًا وهميًا.",
    ),
    (
        ModelsTextKey::ProbeError,
        "测试请求失败",
        "Probe request failed",
        "فشل طلب الاختبار",
    ),
    (
        ModelsTextKey::ProbePersistenceNote,
        "测试结果仅保存在当前页面会话中，不会持久化；刷新后需要重新测试。",
        "The result only lives in this page session and is not persisted; refresh and test again.",
        "تبقى النتيجة في جلسة الصفحة الحالية فقط ولا تُحفظ؛ أعد الاختبار بعد التحديث.",
    ),
    (ModelsTextKey::Latency, "耗时", "Latency", "زمن الاستجابة"),
    (
        ModelsTextKey::LoadingBody,
        "正在读取网关当前的 Provider 配置。",
        "Reading the gateway's current provider configuration.",
        "جارٍ قراءة إعداد المزوّد الحالي من البوابة.",
    ),
    (
        ModelsTextKey::ErrorTitle,
        "加载失败",
        "Failed to load",
        "تعذّر التحميل",
    ),
    (
        ModelsTextKey::AuthRequiredTitle,
        "需要登录",
        "Sign in required",
        "يلزم تسجيل الدخول",
    ),
    (
        ModelsTextKey::AuthRequiredBody,
        "请先登录；登录后返回本页并重试。",
        "Sign in first, then return to this page and retry.",
        "سجّل الدخول أولًا ثم عُد إلى هذه الصفحة وأعد المحاولة.",
    ),
    (
        ModelsTextKey::ErrorForbidden,
        "当前账号没有权限读取或测试模型配置。",
        "This account cannot read or test the model configuration.",
        "لا يملك هذا الحساب صلاحية قراءة إعداد النماذج أو اختباره.",
    ),
    (
        ModelsTextKey::ErrorNotFound,
        "当前网关没有提供 Models 接口，可能是版本或路径不匹配。",
        "This gateway does not expose the Models endpoint; the version or path may differ.",
        "لا توفّر هذه البوابة واجهة Models؛ قد يختلف الإصدار أو المسار.",
    ),
    (
        ModelsTextKey::ErrorRateLimited,
        "请求过于频繁，或已有连接测试正在进行，请稍后再试。",
        "Too many requests, or another connection test is already running. Try again later.",
        "طلبات كثيرة جدًا، أو يوجد اختبار اتصال قيد التنفيذ. أعد المحاولة لاحقًا.",
    ),
    (
        ModelsTextKey::ErrorProviderUnavailable,
        "网关当前没有注入可用的 Provider。",
        "The gateway has no provider configured.",
        "لا يوجد مزوّد مُهيّأ في البوابة حاليًا.",
    ),
    (
        ModelsTextKey::ErrorTimeout,
        "请求超时，请稍后重试。",
        "The request timed out. Try again later.",
        "انتهت مهلة الطلب. أعد المحاولة لاحقًا.",
    ),
    (
        ModelsTextKey::ErrorNetwork,
        "无法连接网关，请检查服务是否正在运行。",
        "Could not reach the gateway. Check that it is running.",
        "تعذّر الوصول إلى البوابة. تحقق من أنها تعمل.",
    ),
    (
        ModelsTextKey::ErrorServer,
        "网关返回内部错误，请稍后重试。",
        "The gateway returned an internal error. Try again later.",
        "أعادت البوابة خطأً داخليًا. أعد المحاولة لاحقًا.",
    ),
    (
        ModelsTextKey::ErrorConfiguration,
        "客户端配置无效，无法发起请求。",
        "The client configuration is invalid, so no request was sent.",
        "إعداد العميل غير صالح، لذلك لم يُرسل أي طلب.",
    ),
    (
        ModelsTextKey::ErrorHttp,
        "请求失败，请稍后重试。",
        "The request failed. Try again later.",
        "فشل الطلب. أعد المحاولة لاحقًا.",
    ),
    (
        ModelsTextKey::ErrorResponseTooLarge,
        "网关响应超过客户端上限。",
        "The gateway response exceeded the client limit.",
        "تجاوزت استجابة البوابة الحد المسموح في العميل.",
    ),
    (
        ModelsTextKey::ErrorInvalidResponse,
        "网关返回了无法识别的响应。",
        "The gateway returned an unrecognized response.",
        "أعادت البوابة استجابة غير معروفة.",
    ),
    (
        ModelsTextKey::ErrorUnsupported,
        "当前客户端不支持此操作。",
        "This client does not support the operation.",
        "هذا العميل لا يدعم هذا الإجراء.",
    ),
    (
        ModelsTextKey::ScopeTitle,
        "当前范围",
        "Current scope",
        "النطاق الحالي",
    ),
    (
        ModelsTextKey::ScopeBody,
        "本页只读展示网关当前 Provider 并执行真实探活。多 Provider 增删改与切换、密钥写入/存储、模型目录以及按会话选择模型尚未实现。",
        "This page only shows the gateway's current provider and runs a real probe. Multiple-provider management and switching, credential entry/storage, a model catalog, and per-session model selection are not implemented yet.",
        "تعرض هذه الصفحة مزوّد البوابة الحالي وتشغّل اختبارًا حقيقيًا فقط. إدارة عدة مزوّدين وتبديلها، وإدخال بيانات الاعتماد وتخزينها، وفهرس النماذج، واختيار النموذج لكل جلسة لم تُنفَّذ بعد.",
    ),
    (ModelsTextKey::Refresh, "刷新", "Refresh", "تحديث"),
    (
        ModelsTextKey::ProbeFailureUnauthorized,
        "上游拒绝了凭据（HTTP 401）。请检查服务端配置的 API key。",
        "The upstream rejected the credential (HTTP 401). Check the API key configured on the server.",
        "رفض المزوّد بيانات الاعتماد (HTTP 401). تحقق من مفتاح API المُهيّأ على الخادم.",
    ),
    (
        ModelsTextKey::ProbeFailureForbidden,
        "上游拒绝访问（HTTP 403）。请检查服务端凭据权限。",
        "The upstream denied access (HTTP 403). Check the server credential's permissions.",
        "منع المزوّد الوصول (HTTP 403). تحقق من صلاحيات بيانات الاعتماد على الخادم.",
    ),
    (
        ModelsTextKey::ProbeFailureNotFound,
        "上游端点或模型不存在（HTTP 404）。请检查 Base URL 与模型名。",
        "The upstream endpoint or model was not found (HTTP 404). Check the base URL and model name.",
        "لم يُعثر على نقطة نهاية المزوّد أو النموذج (HTTP 404). تحقق من Base URL واسم النموذج.",
    ),
    (
        ModelsTextKey::ProbeFailureBadRequest,
        "上游拒绝了请求（HTTP 400/422）。请检查模型名与接口兼容性。",
        "The upstream rejected the request (HTTP 400/422). Check the model name and API compatibility.",
        "رفض المزوّد الطلب (HTTP 400/422). تحقق من اسم النموذج وتوافق الواجهة.",
    ),
    (
        ModelsTextKey::ProbeFailureRateLimited,
        "上游限流（HTTP 429），请稍后重试。",
        "The upstream rate-limited the request (HTTP 429). Try again later.",
        "قيّد المزوّد الطلبات (HTTP 429). أعد المحاولة لاحقًا.",
    ),
    (
        ModelsTextKey::ProbeFailureServer,
        "上游服务出错（HTTP 5xx），请稍后重试。",
        "The upstream service failed (HTTP 5xx). Try again later.",
        "فشل المزوّد (HTTP 5xx). أعد المحاولة لاحقًا.",
    ),
    (
        ModelsTextKey::ProbeFailureHttp,
        "上游返回了错误状态。",
        "The upstream returned an error status.",
        "أعاد المزوّد حالة خطأ.",
    ),
    (
        ModelsTextKey::ProbeFailureTimeout,
        "等待上游响应超时。",
        "Timed out waiting for the upstream response.",
        "انتهت مهلة انتظار استجابة المزوّد.",
    ),
    (
        ModelsTextKey::ProbeFailureTransport,
        "无法连接上游服务。",
        "Could not reach the upstream service.",
        "تعذّر الوصول إلى خدمة المزوّد.",
    ),
    (
        ModelsTextKey::ProbeFailureInvalidResponse,
        "上游响应无效或不完整。",
        "The upstream response is invalid or incomplete.",
        "استجابة المزوّد غير صالحة أو غير مكتملة.",
    ),
    (
        ModelsTextKey::ProbeFailureInvalidConfig,
        "Provider 配置无效。",
        "The provider configuration is invalid.",
        "إعداد المزوّد غير صالح.",
    ),
    (
        ModelsTextKey::ProbeFailureStream,
        "上游在响应流内报告错误。",
        "The upstream reported an error inside the response stream.",
        "أبلغ المزوّد عن خطأ داخل بث الاستجابة.",
    ),
    (
        ModelsTextKey::ProbeFailureUnknown,
        "连接测试失败。",
        "The connectivity test failed.",
        "فشل اختبار الاتصال.",
    ),
];

fn text(lang: Lang, key: ModelsTextKey) -> &'static str {
    match MODELS_TEXT.iter().find(|(entry, ..)| *entry == key) {
        Some((_, zh, en, ar)) => match lang {
            Lang::ZhCn => zh,
            Lang::EnUs => en,
            Lang::Ar => ar,
        },
        None => "—",
    }
}

fn provider_type_text(lang: Lang, provider_type: &str) -> &'static str {
    match provider_type {
        "openai_compatible" => "OpenAI-compatible",
        "mock" => "Mock",
        _ => text(lang, ModelsTextKey::Unknown),
    }
}

fn protocol_text(lang: Lang, protocol: &str) -> &'static str {
    match protocol {
        "openai_chat_completions" => "OpenAI Chat Completions",
        "mock" => "Mock",
        _ => text(lang, ModelsTextKey::Unknown),
    }
}

fn error_text(lang: Lang, error: &ModelsError) -> String {
    let key = match error.kind {
        ModelsErrorKind::Configuration => ModelsTextKey::ErrorConfiguration,
        ModelsErrorKind::Network => ModelsTextKey::ErrorNetwork,
        ModelsErrorKind::Timeout => ModelsTextKey::ErrorTimeout,
        ModelsErrorKind::Unauthenticated => ModelsTextKey::AuthRequiredBody,
        ModelsErrorKind::Forbidden => ModelsTextKey::ErrorForbidden,
        ModelsErrorKind::NotFound => ModelsTextKey::ErrorNotFound,
        ModelsErrorKind::RateLimited => ModelsTextKey::ErrorRateLimited,
        ModelsErrorKind::ProviderUnavailable => ModelsTextKey::ErrorProviderUnavailable,
        ModelsErrorKind::Server => ModelsTextKey::ErrorServer,
        ModelsErrorKind::Http => ModelsTextKey::ErrorHttp,
        ModelsErrorKind::ResponseTooLarge => ModelsTextKey::ErrorResponseTooLarge,
        ModelsErrorKind::InvalidResponse => ModelsTextKey::ErrorInvalidResponse,
        ModelsErrorKind::Unsupported => ModelsTextKey::ErrorUnsupported,
    };
    let mut message = text(lang, key).to_owned();
    if let Some(status) = error.status {
        message.push_str(&format!(" (HTTP {status})"));
    }
    message
}

fn probe_failure_key(code: &str) -> ModelsTextKey {
    match code {
        "upstream_unauthorized" => ModelsTextKey::ProbeFailureUnauthorized,
        "upstream_forbidden" => ModelsTextKey::ProbeFailureForbidden,
        "upstream_not_found" => ModelsTextKey::ProbeFailureNotFound,
        "upstream_bad_request" => ModelsTextKey::ProbeFailureBadRequest,
        "upstream_rate_limited" => ModelsTextKey::ProbeFailureRateLimited,
        "upstream_server_error" => ModelsTextKey::ProbeFailureServer,
        "upstream_status" => ModelsTextKey::ProbeFailureHttp,
        "timeout" => ModelsTextKey::ProbeFailureTimeout,
        "transport" => ModelsTextKey::ProbeFailureTransport,
        "invalid_response" => ModelsTextKey::ProbeFailureInvalidResponse,
        "invalid_config" => ModelsTextKey::ProbeFailureInvalidConfig,
        "stream_error" => ModelsTextKey::ProbeFailureStream,
        _ => ModelsTextKey::ProbeFailureUnknown,
    }
}

fn probe_failure_text(lang: Lang, result: &ModelProbeResult) -> String {
    let key = probe_failure_key(&result.code);
    let mut message = text(lang, key).to_owned();
    if key == ModelsTextKey::ProbeFailureHttp
        && let Some(status) = result.http_status
    {
        message.push_str(&format!(" (HTTP {status})"));
    }
    message
}

// ---------------------------------------------------------------------------
// GPUI 页面实体
// ---------------------------------------------------------------------------

/// 可独立挂载的 Models 页面实体。
///
/// 用 `cx.new(|_| ModelsPage::new(client, theme, lang))` 创建；首次渲染自动读取配置，
/// 探活只在点击“测试连接”或宿主调用 [`ModelsPage::probe`] 时执行。
pub struct ModelsPage {
    controller: ModelsController,
    theme: DshTheme,
    lang: Lang,
}

impl EventEmitter<ModelsEvent> for ModelsPage {}

impl ModelsPage {
    /// 用真实客户端创建页面。
    pub fn new(client: Arc<dyn ChironClient>, theme: ThemeName, lang: Lang) -> Self {
        Self::with_source(Arc::new(ClientModelsSource::new(client)), theme, lang)
    }

    /// 用任意 [`ModelsSource`] 创建页面（测试或宿主自定义 transport）。
    pub fn with_source(source: Arc<dyn ModelsSource>, theme: ThemeName, lang: Lang) -> Self {
        Self {
            controller: ModelsController::new(source),
            theme: dsh_theme_for(theme),
            lang,
        }
    }

    /// 只读控制器（用于测试、诊断或宿主读取状态）。
    pub fn controller(&self) -> &ModelsController {
        &self.controller
    }

    /// 当前 DSH 主题。
    pub fn dsh_theme(&self) -> DshTheme {
        self.theme
    }

    /// 当前主题名。
    pub fn theme_name(&self) -> ThemeName {
        self.theme.name
    }

    /// 当前语言。
    pub fn lang(&self) -> Lang {
        self.lang
    }

    /// 切换主题；返回是否有变化。
    pub fn set_theme(&mut self, theme: ThemeName) -> bool {
        if self.theme.name == theme {
            return false;
        }
        self.theme = dsh_theme_for(theme);
        true
    }

    /// 切换语言；返回是否有变化。
    pub fn set_lang(&mut self, lang: Lang) -> bool {
        if self.lang == lang {
            return false;
        }
        self.lang = lang;
        true
    }

    /// 首次渲染自动读取配置（幂等）。
    fn ensure_loaded(&mut self, cx: &mut Context<Self>) {
        if *self.controller.load() == ModelsLoad::Idle {
            self.refresh(cx);
        }
    }

    /// 重新读取配置（清空旧配置与旧探活结果）；正在加载时返回 `false`。
    pub fn refresh(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(epoch) = self.controller.begin_load() else {
            return false;
        };
        let source = self.controller.source().clone();
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = source
                .get_models()
                .await
                .map_err(|error| ModelsError::from_client(&error));
            let _ = this.update(cx, |page, cx| {
                if let Some(event) = page.controller.apply_load(epoch, result) {
                    cx.emit(event);
                }
                cx.notify();
            });
        })
        .detach();
        true
    }

    /// 发起一次真实探活；条件不满足或已有探活进行中时返回 `false`。
    pub fn probe(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(epoch) = self.controller.begin_probe() else {
            return false;
        };
        let source = self.controller.source().clone();
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = source
                .probe_models()
                .await
                .map_err(|error| ModelsError::from_client(&error));
            let _ = this.update(cx, |page, cx| {
                if let Some(event) = page.controller.apply_probe(epoch, result) {
                    cx.emit(event);
                }
                cx.notify();
            });
        })
        .detach();
        true
    }

    fn on_refresh_click(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.refresh(cx);
    }

    fn on_probe_click(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.probe(cx);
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
                    DSH_TYPE_SMALL,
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
                .child(tr(lang, Msg::NavModels)),
            )
            .child(
                apply_type(
                    div()
                        .min_w_0()
                        .whitespace_normal()
                        .text_color(color(palette.label.secondary)),
                    DSH_TYPE_CONTROL,
                )
                .child(text(lang, ModelsTextKey::Subtitle)),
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
            .overflow_hidden()
    }

    fn divider(palette: Palette) -> Div {
        div()
            .w_full()
            .h(px(DSH_HAIRLINE_WIDTH))
            .bg(color(palette.border.l1))
    }

    fn section<E: IntoElement>(palette: Palette, title: &'static str, child: E) -> Div {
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

    fn state_panel(
        palette: Palette,
        icon: IconKind,
        icon_color: &'static str,
        title: &'static str,
        body: String,
        action: Option<AnyElement>,
    ) -> AnyElement {
        Self::card(palette)
            .id("models-state-card")
            .accessibility_id("models-state-card")
            .items_center()
            .p(px(DSH_SPACE_24))
            .gap(px(DSH_SPACE_12))
            .child(
                div()
                    .size(px(MODELS_STATE_ICON_SIZE))
                    .flex()
                    .flex_none()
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
                    .child(body),
                )
            })
            .when_some(action, |this, action| this.child(action))
            .into_any_element()
    }

    fn refresh_action(
        palette: Palette,
        primary: bool,
        id: &'static str,
        label: &'static str,
        icon: IconKind,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let button = if primary {
            Button::primary(id, palette)
        } else {
            Button::outline(id, palette)
        };
        button
            .size(ButtonSize::Sm)
            .icon(icon)
            .label(label)
            .accessibility_id(id)
            .on_click(cx.listener(Self::on_refresh_click))
            .into_any_element()
    }

    fn loading_view(palette: Palette, lang: Lang) -> AnyElement {
        Self::card(palette)
            .id("models-loading-card")
            .accessibility_id("models-loading-card")
            .items_center()
            .p(px(DSH_SPACE_24))
            .gap(px(DSH_SPACE_10))
            .child(
                Icon::new(IconKind::Spinner)
                    .size(18.0)
                    .color(color(palette.label.tertiary)),
            )
            .child(
                apply_type(
                    div()
                        .text_center()
                        .whitespace_normal()
                        .text_color(color(palette.label.primary)),
                    DSH_TYPE_CONTROL_STRONG,
                )
                .child(tr(lang, Msg::Loading)),
            )
            .child(
                apply_type(
                    div()
                        .text_center()
                        .whitespace_normal()
                        .text_color(color(palette.label.secondary)),
                    DSH_TYPE_SMALL,
                )
                .child(text(lang, ModelsTextKey::LoadingBody)),
            )
            .into_any_element()
    }

    fn info_row(
        palette: Palette,
        label: &'static str,
        value: impl Into<SharedString>,
        value_text_type: crate::dsh_tokens::DshTypeStyle,
        icon: IconKind,
        cx: &mut Context<Self>,
    ) -> Div {
        let value = value.into();
        div()
            .flex_row_dir(cx)
            .items_center()
            .w_full()
            .min_w_0()
            .gap(px(DSH_SPACE_10))
            .min_h(px(MODELS_ROW_MIN_HEIGHT))
            .px(px(MODELS_CARD_PADDING))
            .py(px(DSH_SPACE_8))
            .child(
                Icon::new(icon)
                    .size(16.0)
                    .color(color(palette.label.tertiary)),
            )
            .child(
                apply_type(
                    div()
                        .flex_none()
                        .whitespace_normal()
                        .text_color(color(palette.label.secondary)),
                    DSH_TYPE_SMALL,
                )
                .child(label),
            )
            .child(
                apply_type(
                    div()
                        .flex_1()
                        .min_w_0()
                        .whitespace_normal()
                        .text_color(color(palette.label.primary)),
                    value_text_type,
                )
                .child(value),
            )
    }

    fn notice_row(
        palette: Palette,
        message: &'static str,
        icon: IconKind,
        icon_color: &'static str,
        cx: &mut Context<Self>,
    ) -> Div {
        div()
            .flex_row_dir(cx)
            .items_start()
            .w_full()
            .min_w_0()
            .gap(px(DSH_SPACE_8))
            .px(px(MODELS_CARD_PADDING))
            .py(px(DSH_SPACE_10))
            .bg(color(palette.bg.layer_2))
            .child(Icon::new(icon).size(14.0).color(color(icon_color)))
            .child(
                apply_type(
                    div()
                        .flex_1()
                        .min_w_0()
                        .whitespace_normal()
                        .text_color(color(palette.label.secondary)),
                    DSH_TYPE_SMALL,
                )
                .child(message),
            )
    }

    fn config_card(
        &self,
        palette: Palette,
        lang: Lang,
        provider: &ModelProviderInfo,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let provider_name = provider_type_text(lang, &provider.provider_type);
        let header = div()
            .flex_row_dir(cx)
            .items_center()
            .w_full()
            .min_w_0()
            .gap(px(DSH_SPACE_12))
            .px(px(MODELS_CARD_PADDING))
            .py(px(DSH_SPACE_12))
            .child(
                div()
                    .size(px(MODELS_PROVIDER_ICON_SIZE))
                    .flex()
                    .flex_none()
                    .items_center()
                    .justify_center()
                    .rounded(px(DSH_RADIUS_LG))
                    .bg(color(palette.bg.layer_2))
                    .child(
                        Icon::new(IconKind::Cpu)
                            .size(18.0)
                            .color(color(palette.label.secondary)),
                    ),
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
                .child(provider_name),
            )
            .child(
                Badge::new(palette, text(lang, ModelsTextKey::Configured)).tone(BadgeTone::Success),
            );

        let model = provider
            .model
            .as_deref()
            .filter(|model| !model.trim().is_empty())
            .map(str::to_owned);
        let endpoint = provider
            .endpoint_origin
            .as_deref()
            .filter(|origin| !origin.trim().is_empty())
            .map(str::to_owned);
        let credentials = if provider.credentials_configured {
            text(lang, ModelsTextKey::CredentialsConfigured)
        } else {
            text(lang, ModelsTextKey::CredentialsMissing)
        };
        let probe_support = if provider.probe_supported {
            text(lang, ModelsTextKey::Supported)
        } else {
            text(lang, ModelsTextKey::NotSupported)
        };
        let not_provided = text(lang, ModelsTextKey::NotProvided);

        let rows: Vec<AnyElement> = vec![
            Self::info_row(
                palette,
                text(lang, ModelsTextKey::Provider),
                provider_name,
                DSH_TYPE_CONTROL,
                IconKind::Cpu,
                cx,
            )
            .into_any_element(),
            Self::info_row(
                palette,
                text(lang, ModelsTextKey::Protocol),
                protocol_text(lang, &provider.protocol),
                DSH_TYPE_CONTROL,
                IconKind::Globe,
                cx,
            )
            .into_any_element(),
            Self::info_row(
                palette,
                text(lang, ModelsTextKey::Model),
                model.unwrap_or_else(|| not_provided.to_owned()),
                DSH_TYPE_CONTROL,
                IconKind::Sparkles,
                cx,
            )
            .into_any_element(),
            Self::info_row(
                palette,
                text(lang, ModelsTextKey::Credentials),
                credentials,
                DSH_TYPE_CONTROL,
                IconKind::EyeOff,
                cx,
            )
            .into_any_element(),
            Self::info_row(
                palette,
                text(lang, ModelsTextKey::Endpoint),
                endpoint.unwrap_or_else(|| not_provided.to_owned()),
                DSH_TYPE_CODE_SMALL,
                IconKind::Link,
                cx,
            )
            .into_any_element(),
            Self::info_row(
                palette,
                text(lang, ModelsTextKey::ProbeSupport),
                probe_support,
                DSH_TYPE_CONTROL,
                IconKind::Zap,
                cx,
            )
            .into_any_element(),
        ];
        let mut body: Vec<AnyElement> = vec![
            header.into_any_element(),
            Self::divider(palette).into_any_element(),
            div()
                .v_flex()
                .w_full()
                .min_w_0()
                .children(rows)
                .into_any_element(),
        ];
        if provider.provider_type == "mock" {
            body.push(Self::divider(palette).into_any_element());
            body.push(
                Self::notice_row(
                    palette,
                    text(lang, ModelsTextKey::MockNote),
                    IconKind::Info,
                    palette.accessible.warning,
                    cx,
                )
                .into_any_element(),
            );
        }
        Self::card(palette)
            .id("models-config-card")
            .accessibility_id("models-config-card")
            .children(body)
            .into_any_element()
    }

    fn probe_block(
        palette: Palette,
        badge: Badge,
        body: Option<String>,
        detail: Option<String>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let mut status_line = div()
            .flex_row_dir(cx)
            .items_center()
            .flex_wrap()
            .gap(px(DSH_SPACE_8))
            .child(badge);
        if let Some(detail) = detail {
            status_line = status_line.child(
                apply_type(
                    div().flex_none().text_color(color(palette.label.tertiary)),
                    DSH_TYPE_MICRO,
                )
                .child(detail),
            );
        }
        div()
            .v_flex()
            .w_full()
            .min_w_0()
            .gap(px(DSH_SPACE_6))
            .child(status_line)
            .when_some(body, |this, body| {
                this.child(
                    apply_type(
                        div()
                            .w_full()
                            .min_w_0()
                            .whitespace_normal()
                            .text_color(color(palette.label.secondary)),
                        DSH_TYPE_SMALL,
                    )
                    .child(body),
                )
            })
            .into_any_element()
    }

    fn probe_status(
        &self,
        palette: Palette,
        lang: Lang,
        provider: &ModelProviderInfo,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let phase = self.controller.probe_phase().clone();
        if matches!(phase, ProbePhase::Idle) && !provider.probe_supported {
            return Self::probe_block(
                palette,
                Badge::new(palette, text(lang, ModelsTextKey::ProbeUnsupported))
                    .tone(BadgeTone::Outline),
                Some(text(lang, ModelsTextKey::ProbeUnsupportedBody).to_owned()),
                None,
                cx,
            );
        }
        match phase {
            ProbePhase::Idle => Self::probe_block(
                palette,
                Badge::new(palette, text(lang, ModelsTextKey::ProbeNotTested))
                    .tone(BadgeTone::Outline),
                None,
                None,
                cx,
            ),
            ProbePhase::Running => Self::probe_block(
                palette,
                Badge::new(palette, text(lang, ModelsTextKey::ProbeRunning))
                    .tone(BadgeTone::Info)
                    .icon(IconKind::Spinner),
                Some(text(lang, ModelsTextKey::ProbeRunningBody).to_owned()),
                None,
                cx,
            ),
            ProbePhase::Done(result) => {
                let latency = format!(
                    "{}: {} ms",
                    text(lang, ModelsTextKey::Latency),
                    result.latency_ms
                );
                match result.status {
                    ModelProbeStatus::Ok => Self::probe_block(
                        palette,
                        Badge::new(palette, text(lang, ModelsTextKey::ProbeOk))
                            .tone(BadgeTone::Success)
                            .icon(IconKind::CircleCheck),
                        Some(text(lang, ModelsTextKey::ProbeOkBody).to_owned()),
                        Some(latency),
                        cx,
                    ),
                    ModelProbeStatus::Failed => Self::probe_block(
                        palette,
                        Badge::new(palette, text(lang, ModelsTextKey::ProbeFailed))
                            .tone(BadgeTone::Danger)
                            .icon(IconKind::CircleX),
                        Some(probe_failure_text(lang, &result)),
                        Some(latency),
                        cx,
                    ),
                    ModelProbeStatus::Unsupported => Self::probe_block(
                        palette,
                        Badge::new(palette, text(lang, ModelsTextKey::ProbeUnsupported))
                            .tone(BadgeTone::Outline),
                        Some(text(lang, ModelsTextKey::ProbeUnsupportedBody).to_owned()),
                        None,
                        cx,
                    ),
                }
            }
            ProbePhase::Failed(error) => Self::probe_block(
                palette,
                Badge::new(palette, text(lang, ModelsTextKey::ProbeError))
                    .tone(BadgeTone::Danger)
                    .icon(IconKind::CircleAlert),
                Some(error_text(lang, &error)),
                None,
                cx,
            ),
        }
    }

    fn probe_card(
        &self,
        palette: Palette,
        lang: Lang,
        provider: &ModelProviderInfo,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let running = self.controller.is_probe_running();
        let can_probe = self.controller.can_probe();
        let probe_label = if running {
            text(lang, ModelsTextKey::ProbeRunning)
        } else {
            text(lang, ModelsTextKey::ProbeAction)
        };
        let probe_icon = if running {
            IconKind::Spinner
        } else {
            IconKind::Zap
        };
        let action_row = div()
            .flex_row_dir(cx)
            .items_center()
            .flex_wrap()
            .justify_end()
            .w_full()
            .min_w_0()
            .gap(px(DSH_SPACE_8))
            .child(
                Button::outline("models-refresh", palette)
                    .size(ButtonSize::Sm)
                    .icon(IconKind::Refresh)
                    .label(text(lang, ModelsTextKey::Refresh))
                    .disabled(running)
                    .accessibility_id("models-refresh")
                    .on_click(cx.listener(Self::on_refresh_click)),
            )
            .child(
                Button::primary("models-probe", palette)
                    .size(ButtonSize::Sm)
                    .icon(probe_icon)
                    .label(probe_label)
                    .disabled(!can_probe)
                    .accessibility_id("models-probe")
                    .on_click(cx.listener(Self::on_probe_click)),
            );
        Self::card(palette)
            .id("models-probe-card")
            .accessibility_id("models-probe-card")
            .child(
                div()
                    .v_flex()
                    .w_full()
                    .min_w_0()
                    .gap(px(DSH_SPACE_12))
                    .p(px(MODELS_CARD_PADDING))
                    .child(
                        apply_type(
                            div()
                                .w_full()
                                .min_w_0()
                                .whitespace_normal()
                                .text_color(color(palette.label.secondary)),
                            DSH_TYPE_SMALL,
                        )
                        .child(text(lang, ModelsTextKey::ProbeDescription)),
                    )
                    .child(self.probe_status(palette, lang, provider, cx))
                    .child(action_row)
                    .child(
                        apply_type(
                            div()
                                .w_full()
                                .min_w_0()
                                .whitespace_normal()
                                .text_color(color(palette.label.tertiary)),
                            DSH_TYPE_MICRO,
                        )
                        .child(text(lang, ModelsTextKey::ProbePersistenceNote)),
                    ),
            )
            .into_any_element()
    }

    fn scope_note(palette: Palette, lang: Lang, cx: &mut Context<Self>) -> AnyElement {
        div()
            .flex_row_dir(cx)
            .items_start()
            .w_full()
            .min_w_0()
            .gap(px(DSH_SPACE_8))
            .px(px(DSH_SPACE_2))
            .child(
                Icon::new(IconKind::Info)
                    .size(14.0)
                    .color(color(palette.label.tertiary)),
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
                                .whitespace_normal()
                                .text_color(color(palette.label.secondary)),
                            DSH_TYPE_SMALL,
                        )
                        .child(text(lang, ModelsTextKey::ScopeTitle)),
                    )
                    .child(
                        apply_type(
                            div()
                                .whitespace_normal()
                                .text_color(color(palette.label.tertiary)),
                            DSH_TYPE_SMALL,
                        )
                        .child(text(lang, ModelsTextKey::ScopeBody)),
                    ),
            )
            .into_any_element()
    }

    fn ready_view(
        &self,
        palette: Palette,
        lang: Lang,
        provider: &ModelProviderInfo,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        div()
            .v_flex()
            .w_full()
            .min_w_0()
            .gap(px(DSH_SPACE_24))
            .child(Self::section(
                palette,
                text(lang, ModelsTextKey::ConfigTitle),
                self.config_card(palette, lang, provider, cx),
            ))
            .child(Self::section(
                palette,
                text(lang, ModelsTextKey::ProbeTitle),
                self.probe_card(palette, lang, provider, cx),
            ))
            .child(Self::scope_note(palette, lang, cx))
            .into_any_element()
    }

    fn content(&self, palette: Palette, lang: Lang, cx: &mut Context<Self>) -> AnyElement {
        match self.controller.load().clone() {
            ModelsLoad::Idle | ModelsLoad::Loading => Self::loading_view(palette, lang),
            ModelsLoad::Failed(error) => {
                let unauthenticated = error.is_unauthenticated();
                let action = Self::refresh_action(
                    palette,
                    true,
                    "models-error-retry",
                    tr(lang, Msg::Retry),
                    IconKind::Refresh,
                    cx,
                );
                if unauthenticated {
                    Self::state_panel(
                        palette,
                        IconKind::User,
                        palette.label.secondary,
                        text(lang, ModelsTextKey::AuthRequiredTitle),
                        text(lang, ModelsTextKey::AuthRequiredBody).to_owned(),
                        Some(action),
                    )
                } else {
                    Self::state_panel(
                        palette,
                        IconKind::CircleAlert,
                        palette.accessible.error,
                        text(lang, ModelsTextKey::ErrorTitle),
                        error_text(lang, &error),
                        Some(action),
                    )
                }
            }
            ModelsLoad::Ready => {
                let Some(info) = self.controller.config().cloned() else {
                    return Self::loading_view(palette, lang);
                };
                if info.configured {
                    match info.provider.as_ref() {
                        Some(provider) => self.ready_view(palette, lang, provider, cx),
                        None => {
                            let action = Self::refresh_action(
                                palette,
                                true,
                                "models-error-retry",
                                tr(lang, Msg::Retry),
                                IconKind::Refresh,
                                cx,
                            );
                            Self::state_panel(
                                palette,
                                IconKind::CircleAlert,
                                palette.accessible.error,
                                text(lang, ModelsTextKey::ErrorTitle),
                                error_text(
                                    lang,
                                    &ModelsError {
                                        kind: ModelsErrorKind::InvalidResponse,
                                        status: None,
                                    },
                                ),
                                Some(action),
                            )
                        }
                    }
                } else {
                    let action = Self::refresh_action(
                        palette,
                        false,
                        "models-unconfigured-refresh",
                        text(lang, ModelsTextKey::Refresh),
                        IconKind::Refresh,
                        cx,
                    );
                    Self::state_panel(
                        palette,
                        IconKind::Cpu,
                        palette.label.secondary,
                        text(lang, ModelsTextKey::NotConfiguredTitle),
                        text(lang, ModelsTextKey::NotConfiguredBody).to_owned(),
                        Some(action),
                    )
                }
            }
        }
    }
}

impl Render for ModelsPage {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.ensure_loaded(cx);
        let palette = self.theme.palette;
        let lang = self.lang;
        let content = self.content(palette, lang, cx);
        div()
            .id("models-page")
            .accessibility_id("models-page")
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
                    .max_w(px(MODELS_CONTENT_WIDTH))
                    .min_w_0()
                    .gap(px(DSH_SPACE_24))
                    .px(px(DSH_SPACE_24))
                    .pt(px(DSH_SPACE_24))
                    .pb(px(DSH_SPACE_32))
                    .child(self.header(palette, lang))
                    .child(content),
            )
    }
}

// ---------------------------------------------------------------------------
// 测试：本地 fake，无网络、无窗口
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use std::future::Future;
    use std::pin::pin;
    use std::sync::{Arc, Mutex};
    use std::task::{Context, Poll, Waker};

    use chiron_client::{
        ClientError, ModelProbeResult, ModelProbeStatus, ModelProviderInfo, ModelsInfo,
        TransportErrorKind,
    };

    // 不 `use super::*`：gpui-kit 的 glob 会在测试构建中带入同名 `test` 宏并导致递归。
    use super::{
        ModelsController, ModelsError, ModelsErrorKind, ModelsEvent, ModelsFuture, ModelsLoad,
        ModelsPage, ModelsSource, ModelsTextKey, ProbePhase, error_text, probe_failure_key,
        probe_failure_text, protocol_text, provider_type_text, text,
    };
    use crate::dsh_theme::dsh_theme_for;
    use crate::i18n::Lang;
    use crate::theme::ThemeName;

    const MODEL: &str = "gpt-test";
    const SECRET_TEXT: &str = "upstream secret sk-do-not-show-0123456789";

    struct FakeState {
        models: Result<ModelsInfo, ClientError>,
        probe: Result<ModelProbeResult, ClientError>,
        models_calls: u32,
        probe_calls: u32,
    }

    struct FakeSource {
        state: Mutex<FakeState>,
    }

    impl FakeSource {
        fn new(models: Result<ModelsInfo, ClientError>) -> Self {
            Self {
                state: Mutex::new(FakeState {
                    models,
                    probe: Ok(ok_probe()),
                    models_calls: 0,
                    probe_calls: 0,
                }),
            }
        }

        fn set_models(&self, result: Result<ModelsInfo, ClientError>) {
            self.state.lock().expect("fake state").models = result;
        }

        fn set_probe(&self, result: Result<ModelProbeResult, ClientError>) {
            self.state.lock().expect("fake state").probe = result;
        }

        fn models_calls(&self) -> u32 {
            self.state.lock().expect("fake state").models_calls
        }

        fn probe_calls(&self) -> u32 {
            self.state.lock().expect("fake state").probe_calls
        }
    }

    impl ModelsSource for FakeSource {
        fn get_models(&self) -> ModelsFuture<'_, Result<ModelsInfo, ClientError>> {
            Box::pin(async move {
                let mut state = self.state.lock().expect("fake state");
                state.models_calls += 1;
                state.models.clone()
            })
        }

        fn probe_models(&self) -> ModelsFuture<'_, Result<ModelProbeResult, ClientError>> {
            Box::pin(async move {
                let mut state = self.state.lock().expect("fake state");
                state.probe_calls += 1;
                state.probe.clone()
            })
        }
    }

    fn provider(probe_supported: bool) -> ModelProviderInfo {
        ModelProviderInfo {
            provider_type: "openai_compatible".to_owned(),
            protocol: "openai_chat_completions".to_owned(),
            model: Some(MODEL.to_owned()),
            credentials_configured: true,
            endpoint_origin: Some("https://api.example.test".to_owned()),
            probe_supported,
        }
    }

    fn configured_info(probe_supported: bool) -> ModelsInfo {
        ModelsInfo {
            configured: true,
            provider: Some(provider(probe_supported)),
            reason: None,
        }
    }

    fn unconfigured_info() -> ModelsInfo {
        ModelsInfo {
            configured: false,
            provider: None,
            reason: Some("provider_not_configured".to_owned()),
        }
    }

    fn ok_probe() -> ModelProbeResult {
        ModelProbeResult {
            status: ModelProbeStatus::Ok,
            code: "ok".to_owned(),
            retryable: false,
            http_status: None,
            latency_ms: 37,
            model: Some(MODEL.to_owned()),
        }
    }

    fn failed_probe() -> ModelProbeResult {
        ModelProbeResult {
            status: ModelProbeStatus::Failed,
            code: "upstream_unauthorized".to_owned(),
            retryable: false,
            http_status: Some(401),
            latency_ms: 12,
            model: Some(MODEL.to_owned()),
        }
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

    fn load(source: &Arc<FakeSource>) -> Result<ModelsInfo, ModelsError> {
        block_on(source.get_models()).map_err(|error| ModelsError::from_client(&error))
    }

    fn probe(source: &Arc<FakeSource>) -> Result<ModelProbeResult, ModelsError> {
        block_on(source.probe_models()).map_err(|error| ModelsError::from_client(&error))
    }

    fn ready_controller(source: &Arc<FakeSource>) -> ModelsController {
        let mut controller = ModelsController::new(source.clone());
        assert_eq!(controller.load(), &ModelsLoad::Idle);
        let ticket = controller.begin_load().expect("idle controller can load");
        assert_eq!(controller.load(), &ModelsLoad::Loading);
        let result = load(source);
        let event = controller.apply_load(ticket, result);
        assert!(event.is_none());
        assert_eq!(controller.load(), &ModelsLoad::Ready);
        controller
    }

    #[test]
    fn load_starts_idle_then_loading_then_ready_with_configured_provider() {
        let source = Arc::new(FakeSource::new(Ok(configured_info(true))));
        let mut controller = ModelsController::new(source.clone());
        assert_eq!(controller.load(), &ModelsLoad::Idle);
        assert!(controller.config().is_none());
        assert!(!controller.can_probe());
        assert!(controller.begin_probe().is_none());
        assert_eq!(source.probe_calls(), 0);

        let ticket = controller.begin_load().expect("load starts");
        assert_eq!(controller.load(), &ModelsLoad::Loading);
        assert!(
            controller.begin_load().is_none(),
            "loading is single-flight"
        );
        assert!(!controller.can_probe());

        let result = load(&source);
        assert_eq!(source.models_calls(), 1);
        assert!(controller.apply_load(ticket, result).is_none());
        assert_eq!(controller.load(), &ModelsLoad::Ready);
        assert_eq!(controller.config(), Some(&configured_info(true)));
        assert_eq!(source.models_calls(), 1, "loading must not auto-probe");
        assert!(controller.can_probe());
        assert_eq!(controller.probe_phase(), &ProbePhase::Idle);
    }

    #[test]
    fn unconfigured_provider_is_ready_but_never_probeable() {
        let source = Arc::new(FakeSource::new(Ok(unconfigured_info())));
        let mut controller = ready_controller(&source);
        let info = controller.config().expect("explicit unconfigured state");
        assert!(!info.configured);
        assert!(info.provider.is_none());
        assert_eq!(info.reason.as_deref(), Some("provider_not_configured"));
        assert!(!controller.can_probe());
        assert!(controller.begin_probe().is_none());
        assert_eq!(source.probe_calls(), 0);
    }

    #[test]
    fn provider_without_probe_support_is_ready_but_not_probeable() {
        let source = Arc::new(FakeSource::new(Ok(configured_info(false))));
        let mut controller = ready_controller(&source);
        assert!(!controller.can_probe());
        assert!(controller.begin_probe().is_none());
        assert_eq!(source.probe_calls(), 0);
    }

    #[test]
    fn inconsistent_configured_payload_is_rejected_instead_of_rendered() {
        let source = Arc::new(FakeSource::new(Ok(ModelsInfo {
            configured: true,
            provider: None,
            reason: None,
        })));
        let mut controller = ModelsController::new(source.clone());
        let ticket = controller.begin_load().expect("load starts");
        let result = load(&source);
        assert!(controller.apply_load(ticket, result).is_none());
        assert!(controller.config().is_none());
        assert!(matches!(
            controller.load(),
            ModelsLoad::Failed(ModelsError {
                kind: ModelsErrorKind::InvalidResponse,
                ..
            })
        ));
        assert!(!controller.can_probe());
    }

    #[test]
    fn load_errors_are_classified_without_storing_server_text() {
        let cases: Vec<(ClientError, ModelsErrorKind, Option<u16>)> = vec![
            (
                ClientError::HttpStatus {
                    status: 403,
                    code: Some("forbidden".to_owned()),
                    message: Some(SECRET_TEXT.to_owned()),
                },
                ModelsErrorKind::Forbidden,
                Some(403),
            ),
            (
                ClientError::HttpStatus {
                    status: 500,
                    code: Some("internal_error".to_owned()),
                    message: Some(SECRET_TEXT.to_owned()),
                },
                ModelsErrorKind::Server,
                Some(500),
            ),
            (
                ClientError::HttpStatus {
                    status: 503,
                    code: Some("provider_unavailable".to_owned()),
                    message: None,
                },
                ModelsErrorKind::ProviderUnavailable,
                Some(503),
            ),
            (
                ClientError::HttpStatus {
                    status: 503,
                    code: Some("service_unavailable".to_owned()),
                    message: None,
                },
                ModelsErrorKind::ProviderUnavailable,
                Some(503),
            ),
            (
                ClientError::HttpStatus {
                    status: 404,
                    code: None,
                    message: None,
                },
                ModelsErrorKind::NotFound,
                Some(404),
            ),
            (
                ClientError::HttpStatus {
                    status: 429,
                    code: Some("probe_in_progress".to_owned()),
                    message: None,
                },
                ModelsErrorKind::RateLimited,
                Some(429),
            ),
            (
                ClientError::Transport {
                    kind: TransportErrorKind::Timeout,
                    message: SECRET_TEXT.to_owned(),
                },
                ModelsErrorKind::Timeout,
                None,
            ),
            (
                ClientError::Transport {
                    kind: TransportErrorKind::Connect,
                    message: SECRET_TEXT.to_owned(),
                },
                ModelsErrorKind::Network,
                None,
            ),
            (
                ClientError::InvalidResponse(SECRET_TEXT.to_owned()),
                ModelsErrorKind::InvalidResponse,
                None,
            ),
            (
                ClientError::ResponseTooLarge { limit: 128 },
                ModelsErrorKind::ResponseTooLarge,
                None,
            ),
            (
                ClientError::Unsupported(SECRET_TEXT.to_owned()),
                ModelsErrorKind::Unsupported,
                None,
            ),
            (
                ClientError::Config(SECRET_TEXT.to_owned()),
                ModelsErrorKind::Configuration,
                None,
            ),
        ];
        for (error, expected_kind, expected_status) in cases {
            let classified = ModelsError::from_client(&error);
            assert_eq!(classified.kind, expected_kind);
            assert_eq!(classified.status, expected_status);
            let debug = format!("{classified:?}");
            assert!(
                !debug.contains("sk-do-not-show"),
                "classified error leaked server text: {debug}"
            );
            for lang in Lang::ALL {
                let rendered = error_text(*lang, &classified);
                assert!(
                    !rendered.contains("sk-do-not-show"),
                    "rendered error leaked server text: {rendered}"
                );
            }
        }

        let source = Arc::new(FakeSource::new(Ok(configured_info(true))));
        source.set_models(Err(ClientError::HttpStatus {
            status: 403,
            code: Some("forbidden".to_owned()),
            message: Some(SECRET_TEXT.to_owned()),
        }));
        let mut controller = ModelsController::new(source.clone());
        let ticket = controller.begin_load().expect("load starts");
        let result = load(&source);
        assert!(controller.apply_load(ticket, result).is_none());
        assert!(controller.config().is_none());
        assert_eq!(controller.probe_phase(), &ProbePhase::Idle);
        assert!(matches!(
            controller.load(),
            ModelsLoad::Failed(ModelsError {
                kind: ModelsErrorKind::Forbidden,
                status: Some(403)
            })
        ));
        assert!(!controller.can_probe());
    }

    #[test]
    fn load_401_emits_unauthenticated_and_clears_the_page_state() {
        let source = Arc::new(FakeSource::new(Ok(configured_info(true))));
        source.set_models(Err(ClientError::Unauthenticated(SECRET_TEXT.to_owned())));
        let mut controller = ModelsController::new(source.clone());
        let ticket = controller.begin_load().expect("load starts");
        let result = load(&source);
        assert_eq!(
            controller.apply_load(ticket, result),
            Some(ModelsEvent::Unauthenticated)
        );
        assert!(controller.config().is_none());
        assert!(matches!(
            controller.load(),
            ModelsLoad::Failed(ModelsError {
                kind: ModelsErrorKind::Unauthenticated,
                ..
            })
        ));

        // HTTP 401 在 client 中通常已转成 Unauthenticated；即使直接给出也要归类为未认证。
        let direct = ModelsError::from_client(&ClientError::HttpStatus {
            status: 401,
            code: None,
            message: None,
        });
        assert_eq!(direct.kind, ModelsErrorKind::Unauthenticated);
        assert!(direct.is_unauthenticated());
    }

    #[test]
    fn probe_runs_only_when_allowed_single_flight_and_records_real_result() {
        let source = Arc::new(FakeSource::new(Ok(configured_info(true))));
        let mut controller = ready_controller(&source);

        let epoch = controller.begin_probe().expect("ready provider can probe");
        assert_eq!(controller.probe_phase(), &ProbePhase::Running);
        assert!(!controller.can_probe());
        assert!(controller.begin_probe().is_none(), "probe is single-flight");
        assert_eq!(
            source.probe_calls(),
            0,
            "no request before the page starts it"
        );

        let result = probe(&source);
        assert_eq!(source.probe_calls(), 1);
        assert!(controller.apply_probe(epoch, result).is_none());
        assert_eq!(controller.probe_phase(), &ProbePhase::Done(ok_probe()));
        assert!(controller.can_probe(), "a finished probe may be retried");
        assert_eq!(controller.load(), &ModelsLoad::Ready);

        let epoch = controller.begin_probe().expect("retry is allowed");
        source.set_probe(Ok(failed_probe()));
        let result = probe(&source);
        assert_eq!(source.probe_calls(), 2);
        assert!(controller.apply_probe(epoch, result).is_none());
        assert_eq!(controller.probe_phase(), &ProbePhase::Done(failed_probe()));
        assert_eq!(controller.load(), &ModelsLoad::Ready);

        let epoch = controller
            .begin_probe()
            .expect("failed upstream can be retried");
        source.set_probe(Ok(ModelProbeResult {
            status: ModelProbeStatus::Unsupported,
            code: "probe_unsupported".to_owned(),
            retryable: false,
            http_status: None,
            latency_ms: 0,
            model: None,
        }));
        let result = probe(&source);
        assert!(controller.apply_probe(epoch, result).is_none());
        assert!(matches!(
            controller.probe_phase(),
            ProbePhase::Done(ModelProbeResult {
                status: ModelProbeStatus::Unsupported,
                ..
            })
        ));
    }

    #[test]
    fn probe_request_errors_keep_config_except_session_401() {
        let source = Arc::new(FakeSource::new(Ok(configured_info(true))));
        let mut controller = ready_controller(&source);

        let epoch = controller.begin_probe().expect("probe starts");
        assert!(
            controller
                .apply_probe(
                    epoch,
                    Err(ModelsError {
                        kind: ModelsErrorKind::Forbidden,
                        status: Some(403),
                    }),
                )
                .is_none()
        );
        assert_eq!(
            controller.probe_phase(),
            &ProbePhase::Failed(ModelsError {
                kind: ModelsErrorKind::Forbidden,
                status: Some(403),
            })
        );
        assert_eq!(controller.load(), &ModelsLoad::Ready);
        assert!(controller.config().is_some());
        assert!(controller.can_probe(), "a forbidden probe can be retried");

        let epoch = controller.begin_probe().expect("probe starts");
        assert!(
            controller
                .apply_probe(
                    epoch,
                    Err(ModelsError {
                        kind: ModelsErrorKind::RateLimited,
                        status: Some(429),
                    }),
                )
                .is_none()
        );
        assert!(matches!(
            controller.probe_phase(),
            ProbePhase::Failed(ModelsError {
                kind: ModelsErrorKind::RateLimited,
                status: Some(429)
            })
        ));
        assert!(controller.config().is_some());

        let epoch = controller.begin_probe().expect("probe starts");
        assert_eq!(
            controller.apply_probe(
                epoch,
                Err(ModelsError {
                    kind: ModelsErrorKind::Unauthenticated,
                    status: None,
                }),
            ),
            Some(ModelsEvent::Unauthenticated)
        );
        assert!(controller.config().is_none());
        assert_eq!(controller.probe_phase(), &ProbePhase::Idle);
        assert!(matches!(
            controller.load(),
            ModelsLoad::Failed(ModelsError {
                kind: ModelsErrorKind::Unauthenticated,
                ..
            })
        ));
        assert!(!controller.can_probe());
    }

    #[test]
    fn stale_epochs_and_refresh_never_apply_old_results() {
        let source = Arc::new(FakeSource::new(Ok(configured_info(true))));
        let mut controller = ModelsController::new(source.clone());
        let first_load = controller.begin_load().expect("first load");
        let first_result = load(&source);
        assert!(controller.apply_load(first_load, first_result).is_none());
        assert_eq!(controller.load(), &ModelsLoad::Ready);

        let second_load = controller.begin_load().expect("refresh starts");
        assert_eq!(controller.load(), &ModelsLoad::Loading);
        assert!(controller.config().is_none());
        // 第一轮结果已经用过；即使再次提交也必须被丢弃。
        assert!(
            controller
                .apply_load(first_load, Ok(configured_info(true)))
                .is_none()
        );
        assert_eq!(controller.load(), &ModelsLoad::Loading);
        assert!(
            controller
                .apply_load(second_load, Ok(configured_info(true)))
                .is_none()
        );
        assert_eq!(controller.load(), &ModelsLoad::Ready);

        let first_probe = controller.begin_probe().expect("probe starts");
        let result = probe(&source);
        assert!(controller.apply_probe(first_probe, result).is_none());
        let second_probe = controller.begin_probe().expect("probe starts again");
        assert!(
            controller
                .apply_probe(first_probe, Ok(ok_probe()))
                .is_none()
        );
        assert_eq!(controller.probe_phase(), &ProbePhase::Running);
        assert!(
            controller
                .apply_probe(second_probe, Ok(failed_probe()))
                .is_none()
        );
        assert_eq!(controller.probe_phase(), &ProbePhase::Done(failed_probe()));

        // 刷新会清除探活结果，并让仍在进行的探活结果失效。
        let running_probe = controller.begin_probe().expect("probe starts");
        let refresh = controller.begin_load().expect("refresh starts");
        assert_eq!(controller.probe_phase(), &ProbePhase::Idle);
        assert!(
            controller
                .apply_probe(running_probe, Ok(ok_probe()))
                .is_none()
        );
        assert_eq!(controller.probe_phase(), &ProbePhase::Idle);
        let result = load(&source);
        assert!(controller.apply_load(refresh, result).is_none());
        assert_eq!(controller.load(), &ModelsLoad::Ready);
        assert_eq!(controller.probe_phase(), &ProbePhase::Idle);
        assert!(controller.config().is_some());
    }

    #[test]
    fn page_constructors_setters_and_getters_work_without_rendering() {
        let source = Arc::new(FakeSource::new(Ok(configured_info(true))));
        let dynamic: Arc<dyn ModelsSource> = source.clone();
        let mut page = ModelsPage::with_source(dynamic, ThemeName::ChironLight, Lang::EnUs);
        assert_eq!(page.controller().load(), &ModelsLoad::Idle);
        assert_eq!(page.theme_name(), ThemeName::ChironLight);
        assert_eq!(page.dsh_theme(), dsh_theme_for(ThemeName::ChironLight));
        assert_eq!(page.lang(), Lang::EnUs);
        assert!(page.controller().config().is_none());
        assert!(!page.controller().can_probe());

        assert!(!page.set_lang(Lang::EnUs));
        assert!(page.set_lang(Lang::Ar));
        assert!(page.lang().is_rtl());
        assert!(!page.set_theme(ThemeName::ChironLight));
        assert!(page.set_theme(ThemeName::ChironDark));
        assert_eq!(page.dsh_theme(), dsh_theme_for(ThemeName::ChironDark));
    }

    #[test]
    fn all_models_text_has_three_non_empty_languages() {
        for key in ModelsTextKey::ALL {
            for lang in Lang::ALL {
                let value = text(*lang, *key);
                assert!(
                    !value.trim().is_empty() && value != "—",
                    "{key:?} is missing text for {lang:?}"
                );
            }
        }
    }

    #[test]
    fn probe_failure_codes_and_display_names_are_mapped() {
        let cases = [
            (
                "upstream_unauthorized",
                ModelsTextKey::ProbeFailureUnauthorized,
            ),
            ("upstream_forbidden", ModelsTextKey::ProbeFailureForbidden),
            ("upstream_not_found", ModelsTextKey::ProbeFailureNotFound),
            (
                "upstream_bad_request",
                ModelsTextKey::ProbeFailureBadRequest,
            ),
            (
                "upstream_rate_limited",
                ModelsTextKey::ProbeFailureRateLimited,
            ),
            ("upstream_server_error", ModelsTextKey::ProbeFailureServer),
            ("upstream_status", ModelsTextKey::ProbeFailureHttp),
            ("timeout", ModelsTextKey::ProbeFailureTimeout),
            ("transport", ModelsTextKey::ProbeFailureTransport),
            (
                "invalid_response",
                ModelsTextKey::ProbeFailureInvalidResponse,
            ),
            ("invalid_config", ModelsTextKey::ProbeFailureInvalidConfig),
            ("stream_error", ModelsTextKey::ProbeFailureStream),
            ("something-new", ModelsTextKey::ProbeFailureUnknown),
        ];
        for (code, expected) in cases {
            assert_eq!(probe_failure_key(code), expected, "code {code}");
        }

        let mut result = failed_probe();
        result.code = "upstream_status".to_owned();
        result.http_status = Some(418);
        let rendered = probe_failure_text(Lang::EnUs, &result);
        assert!(rendered.contains("(HTTP 418)"), "{rendered}");
        assert_eq!(
            probe_failure_key("upstream_unauthorized"),
            ModelsTextKey::ProbeFailureUnauthorized
        );
        assert_eq!(
            probe_failure_text(Lang::ZhCn, &failed_probe()),
            text(Lang::ZhCn, ModelsTextKey::ProbeFailureUnauthorized)
        );

        assert_eq!(
            provider_type_text(Lang::EnUs, "openai_compatible"),
            "OpenAI-compatible"
        );
        assert_eq!(provider_type_text(Lang::EnUs, "mock"), "Mock");
        assert_eq!(
            provider_type_text(Lang::EnUs, "something-unknown"),
            text(Lang::EnUs, ModelsTextKey::Unknown)
        );
        assert_eq!(
            protocol_text(Lang::EnUs, "openai_chat_completions"),
            "OpenAI Chat Completions"
        );
        assert_eq!(
            protocol_text(Lang::EnUs, "evil-protocol"),
            text(Lang::EnUs, ModelsTextKey::Unknown)
        );
    }

    #[test]
    fn error_text_appends_http_status_and_auth_uses_the_login_copy() {
        let forbidden = ModelsError {
            kind: ModelsErrorKind::Forbidden,
            status: Some(403),
        };
        let rendered = error_text(Lang::EnUs, &forbidden);
        assert!(rendered.ends_with("(HTTP 403)"), "{rendered}");
        assert!(rendered.contains(text(Lang::EnUs, ModelsTextKey::ErrorForbidden)));

        let unauthenticated = ModelsError {
            kind: ModelsErrorKind::Unauthenticated,
            status: None,
        };
        assert_eq!(
            error_text(Lang::ZhCn, &unauthenticated),
            text(Lang::ZhCn, ModelsTextKey::AuthRequiredBody)
        );
        for lang in Lang::ALL {
            assert!(!error_text(*lang, &forbidden).contains("sk-do-not-show"));
        }
    }
}
