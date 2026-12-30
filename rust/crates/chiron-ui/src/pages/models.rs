//! DSH 风格 Models 页面：部署级 Provider 管理 + 真实探活 + 默认运行时切换。
//!
//! - 列表来自真实 `GET /v1/models/providers`：名称、类型、模型、base URL、凭据**环境变量名**、
//!   是否已配置凭据（bool）、启用、默认与当前生效来源；**绝不显示或提交 API key 明文**；
//! - 新增/编辑/删除/设默认/测试连接全部走真实 client 方法；仅 `canManage`（owner/admin）显示
//!   动作，非管理员显示清晰的只读权限说明；
//! - 默认 Provider 由 `POST .../{id}/default` 切换，网关在下一次回合开始时按注册表默认选择
//!   Provider 与模型（无需重启）；没有默认时回退旧环境变量 Provider；
//! - 页面内自带 zh-CN / en-US / ar 文案表，主题/字号/圆角/间距使用 `DshPalette` / `dsh_tokens`；
//! - 凭据只引用环境变量名；服务端修改环境变量后需要重启网关才能在探活/运行时生效（页面明确提示）。
//! - 不做密钥输入、密钥池、模型目录自动发现或会话级模型选择。
//!
//! # Shell 接入
//!
//! Shell 的 PageHost 懒创建本页，订阅 [`ModelsEvent`]：`Unauthenticated` 回退登录流程；主题/语言
//! 变化调用 [`ModelsPage::set_theme`] / [`ModelsPage::set_lang`]。本模块不引用 `AppShell` 私有字段。
//!
//! ```ignore
//! let models = cx.new(|_| ModelsPage::new(client.clone(), theme_name, lang));
//! let _sub = cx.subscribe(&models, |shell: &mut AppShell, _page, event: &ModelsEvent, cx| {
//!     match event { ModelsEvent::Unauthenticated => { /* 回退登录 */ } }
//!     cx.notify();
//! });
//! // .child(models.clone())
//! // models.update(cx, |page, cx| { let mut changed = page.set_theme(theme); changed |= page.set_lang(lang); if changed { cx.notify(); } });
//! ```

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use chiron_client::{
    ChironClient, ClientError, MODEL_PROVIDER_KIND_OPENAI_COMPATIBLE, ModelProbeResult,
    ModelProbeStatus, ModelProviderInput, ModelProviderList, ModelProviderRecord,
    TransportErrorKind,
};
use gpui_kit::base::{LogicalStyledExt as _, StyledExt as _};
use gpui_kit::component::input::InputState;
use gpui_kit::prelude::{
    FluentBuilder as _, InteractiveElement as _, StatefulInteractiveElement as _,
};
use gpui_kit::*;

use crate::components::{Badge, BadgeTone, Button, ButtonSize, InputField, apply_type, color};
use crate::dsh_theme::{DshPalette as Palette, DshTheme, dsh_theme_for};
use crate::dsh_tokens::{
    DSH_HAIRLINE_WIDTH, DSH_RADIUS_LG, DSH_RADIUS_XL, DSH_SPACE_4, DSH_SPACE_6, DSH_SPACE_8,
    DSH_SPACE_10, DSH_SPACE_12, DSH_SPACE_16, DSH_SPACE_24, DSH_SPACE_32, DSH_TYPE_BASE_16_STRONG,
    DSH_TYPE_CODE_SMALL, DSH_TYPE_CONTROL, DSH_TYPE_CONTROL_STRONG, DSH_TYPE_MICRO, DSH_TYPE_SMALL,
    DSH_TYPE_SMALL_STRONG, DSH_TYPE_TITLE_L,
};
use crate::i18n::{Lang, Msg, tr};
use crate::icons::{Icon, IconKind};
use crate::theme::ThemeName;

const MODELS_CONTENT_WIDTH: f32 = 720.0;
const MODELS_STATE_ICON_SIZE: f32 = 40.0;
const MODELS_PROVIDER_ICON_SIZE: f32 = 36.0;
const MODELS_CARD_PADDING: f32 = 14.0;

// ---------------------------------------------------------------------------
// 数据源
// ---------------------------------------------------------------------------

/// Models 页面的异步 future 类型（native 要求 `Send`，wasm 不要求）。
#[cfg(not(target_arch = "wasm32"))]
pub type ModelsFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;
/// Models 页面的异步 future 类型（wasm 版本）。
#[cfg(target_arch = "wasm32")]
pub type ModelsFuture<'a, T> = Pin<Box<dyn Future<Output = T> + 'a>>;

/// Models 页面的真实数据源；全部方法对应 `ChironClient` 的真实 Provider 注册表 API。
pub trait ModelsSource: Send + Sync {
    /// 列出部署级 Provider 注册表与运行时来源。
    fn get_providers(&self) -> ModelsFuture<'_, Result<ModelProviderList, ClientError>>;
    /// 创建 Provider（owner/admin）。
    fn create_provider(
        &self,
        input: ModelProviderInput,
    ) -> ModelsFuture<'_, Result<ModelProviderRecord, ClientError>>;
    /// 全量更新 Provider（owner/admin）。
    fn update_provider(
        &self,
        id: String,
        input: ModelProviderInput,
    ) -> ModelsFuture<'_, Result<ModelProviderRecord, ClientError>>;
    /// 删除 Provider（owner/admin）。
    fn delete_provider(&self, id: String) -> ModelsFuture<'_, Result<(), ClientError>>;
    /// 设默认 Provider（owner/admin）；下一次回合开始生效。
    fn set_default_provider(
        &self,
        id: String,
    ) -> ModelsFuture<'_, Result<ModelProviderRecord, ClientError>>;
    /// 对指定 Provider 做真实探活（owner/admin）。
    fn probe_provider(&self, id: String)
    -> ModelsFuture<'_, Result<ModelProbeResult, ClientError>>;
}

/// 用真实 `ChironClient` 实现 [`ModelsSource`]。
pub struct ClientModelsSource {
    client: Arc<dyn ChironClient>,
}

impl ClientModelsSource {
    /// 包装真实客户端；不读取环境变量、不缓存任何密钥。
    pub fn new(client: Arc<dyn ChironClient>) -> Self {
        Self { client }
    }
}

impl ModelsSource for ClientModelsSource {
    fn get_providers(&self) -> ModelsFuture<'_, Result<ModelProviderList, ClientError>> {
        let client = self.client.clone();
        Box::pin(async move { client.get_providers().await })
    }

    fn create_provider(
        &self,
        input: ModelProviderInput,
    ) -> ModelsFuture<'_, Result<ModelProviderRecord, ClientError>> {
        let client = self.client.clone();
        Box::pin(async move { client.create_provider(&input).await })
    }

    fn update_provider(
        &self,
        id: String,
        input: ModelProviderInput,
    ) -> ModelsFuture<'_, Result<ModelProviderRecord, ClientError>> {
        let client = self.client.clone();
        Box::pin(async move { client.update_provider(&id, &input).await })
    }

    fn delete_provider(&self, id: String) -> ModelsFuture<'_, Result<(), ClientError>> {
        let client = self.client.clone();
        Box::pin(async move { client.delete_provider(&id).await })
    }

    fn set_default_provider(
        &self,
        id: String,
    ) -> ModelsFuture<'_, Result<ModelProviderRecord, ClientError>> {
        let client = self.client.clone();
        Box::pin(async move { client.set_default_provider(&id).await })
    }

    fn probe_provider(
        &self,
        id: String,
    ) -> ModelsFuture<'_, Result<ModelProbeResult, ClientError>> {
        let client = self.client.clone();
        Box::pin(async move { client.probe_provider(&id).await })
    }
}

impl From<Arc<dyn ChironClient>> for ClientModelsSource {
    fn from(client: Arc<dyn ChironClient>) -> Self {
        Self::new(client)
    }
}

// ---------------------------------------------------------------------------
// 错误分类
// ---------------------------------------------------------------------------

/// 页面可展示的错误类别。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModelsErrorKind {
    /// 客户端配置错误。
    Configuration,
    /// 无法连接网关或传输失败。
    Network,
    /// 请求超时。
    Timeout,
    /// 会话缺失、失效或 401。
    Unauthenticated,
    /// 403（含非管理员调用管理动作）。
    Forbidden,
    /// 404（Provider 不存在或接口不存在）。
    NotFound,
    /// 409（重名、默认可禁用约束等）。
    Conflict,
    /// 400（Provider 配置/字段校验失败）。
    Validation,
    /// 429（请求频繁或已有探活）。
    RateLimited,
    /// 503（注册表/Provider 服务不可用）。
    ProviderUnavailable,
    /// 5xx 网关内部错误。
    Server,
    /// 其他非成功 HTTP 状态。
    Http,
    /// 响应体超过客户端上限。
    ResponseTooLarge,
    /// 成功状态码但响应格式不符合契约。
    InvalidResponse,
    /// 当前客户端不支持。
    Unsupported,
}

/// 脱敏后的错误分类；不保存服务器消息文本。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ModelsError {
    /// 错误类别。
    pub kind: ModelsErrorKind,
    /// 仅 HTTP 错误保留状态码。
    pub status: Option<u16>,
}

impl ModelsError {
    /// 把客户端错误归类；丢弃原始消息。
    pub fn from_client(error: &ClientError) -> Self {
        let (kind, status) = match error {
            ClientError::Config(_) => (ModelsErrorKind::Configuration, None),
            ClientError::Transport {
                kind: TransportErrorKind::Timeout,
                ..
            } => (ModelsErrorKind::Timeout, None),
            ClientError::Transport { .. } => (ModelsErrorKind::Network, None),
            ClientError::HttpStatus { status, .. } => {
                let kind = match status {
                    400 => ModelsErrorKind::Validation,
                    401 => ModelsErrorKind::Unauthenticated,
                    403 => ModelsErrorKind::Forbidden,
                    404 => ModelsErrorKind::NotFound,
                    409 => ModelsErrorKind::Conflict,
                    429 => ModelsErrorKind::RateLimited,
                    503 => ModelsErrorKind::ProviderUnavailable,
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
    pub fn is_unauthenticated(self) -> bool {
        self.kind == ModelsErrorKind::Unauthenticated
    }
}

impl From<&ClientError> for ModelsError {
    fn from(error: &ClientError) -> Self {
        Self::from_client(error)
    }
}

// ---------------------------------------------------------------------------
// 表单输入校验
// ---------------------------------------------------------------------------

/// 本地表单校验失败原因（不发起网络请求）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderFormProblem {
    /// 名称为空。
    NameRequired,
    /// 名称超过 100 字符。
    NameTooLong,
    /// Base URL 形式非法。
    BaseUrlInvalid,
    /// 凭据引用不是合法的大写环境变量名。
    ApiKeyEnvInvalid,
    /// 模型列表为空/过多/单个过长。
    ModelsInvalid,
    /// 默认模型不在模型列表中。
    DefaultModelInvalid,
}

fn valid_base_url(value: &str) -> bool {
    let Some(rest) = value
        .strip_prefix("http://")
        .or_else(|| value.strip_prefix("https://"))
    else {
        return false;
    };
    if rest.is_empty()
        || value.trim() != value
        || value
            .chars()
            .any(|ch| ch.is_whitespace() || ch.is_control())
        || value.contains('?')
        || value.contains('#')
        || value.contains('@')
    {
        return false;
    }
    let authority = rest.split('/').next().unwrap_or_default();
    !authority.is_empty()
}

fn valid_api_key_env(value: &str) -> bool {
    if value.is_empty() || value.chars().count() > 64 {
        return false;
    }
    let mut chars = value.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first.is_ascii_uppercase() || first == '_')
        && chars.all(|ch| ch.is_ascii_uppercase() || ch.is_ascii_digit() || ch == '_')
}

/// 把表单原始字符串解析成真实 [`ModelProviderInput`]；仅做本地校验，服务端仍会最终校验。
///
/// 凭据字段只接受环境变量名；任何看起来像 API key 明文的值都被拒绝。模型列表按逗号、
/// 中文逗号或换行拆分，去空白、去重，至少 1 个、最多 32 个、单个最多 200 字符。
pub fn build_provider_input(
    name: &str,
    base_url: &str,
    api_key_env: &str,
    models_text: &str,
    default_model: &str,
    enabled: bool,
) -> Result<ModelProviderInput, ProviderFormProblem> {
    let name = name.trim();
    if name.is_empty() {
        return Err(ProviderFormProblem::NameRequired);
    }
    if name.chars().count() > 100 {
        return Err(ProviderFormProblem::NameTooLong);
    }
    let base_url = base_url.trim();
    if !valid_base_url(base_url) {
        return Err(ProviderFormProblem::BaseUrlInvalid);
    }
    let api_key_env = api_key_env.trim();
    if !api_key_env.is_empty() && !valid_api_key_env(api_key_env) {
        return Err(ProviderFormProblem::ApiKeyEnvInvalid);
    }
    let mut models: Vec<String> = Vec::new();
    for raw in models_text.split([',', '，', '\n', '\r']) {
        let model = raw.trim();
        if model.is_empty() {
            continue;
        }
        if model.chars().count() > 200 || model.contains('\0') {
            return Err(ProviderFormProblem::ModelsInvalid);
        }
        if !models.iter().any(|existing| existing == model) {
            models.push(model.to_owned());
        }
    }
    if models.is_empty() || models.len() > 32 {
        return Err(ProviderFormProblem::ModelsInvalid);
    }
    let default_model = default_model.trim();
    let default_model = if default_model.is_empty() {
        None
    } else if models.iter().any(|model| model == default_model) {
        Some(default_model.to_owned())
    } else {
        return Err(ProviderFormProblem::DefaultModelInvalid);
    };
    Ok(ModelProviderInput {
        name: name.to_owned(),
        kind: MODEL_PROVIDER_KIND_OPENAI_COMPATIBLE.to_owned(),
        base_url: base_url.to_owned(),
        api_key_env: (!api_key_env.is_empty()).then(|| api_key_env.to_owned()),
        models,
        default_model,
        enabled,
    })
}

// ---------------------------------------------------------------------------
// 控制器状态
// ---------------------------------------------------------------------------

/// 注册表列表的加载阶段。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ModelsLoad {
    /// 尚未开始。
    #[default]
    Idle,
    /// 正在读取；旧列表已清空，避免展示过期状态。
    Loading,
    /// 已取得真实列表。
    Ready,
    /// 读取失败。
    Failed(ModelsError),
}

/// 正在进行的真实管理动作（同时只允许一个）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ModelsAction {
    /// 创建 Provider。
    Create,
    /// 更新指定 Provider。
    Update(String),
    /// 删除指定 Provider。
    Delete(String),
    /// 把指定 Provider 设为默认。
    SetDefault(String),
    /// 探活指定 Provider。
    Probe(String),
}

/// 一次真实动作的成功结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ModelsActionOutcome {
    /// 创建/更新/设默认成功。
    Saved,
    /// 删除成功。
    Deleted,
    /// 探活返回真实结果（可能是上游失败/unsupported，但调用本身成功）。
    Probed(ModelProbeResult),
}

/// 动作完成后的页面效果。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ModelsEffect {
    /// 需要发给宿主的事件。
    pub event: Option<ModelsEvent>,
    /// 是否需要重新读取注册表（创建/更新/删除/设默认后）。
    pub reload: bool,
}

/// 打开中的编辑器目标；`revision` 变化时页面重新填充输入框。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderEditor {
    /// 编辑已有 Provider 的 id；`None` 表示新增。
    pub id: Option<String>,
    /// 每次打开编辑器递增；页面据此重新初始化输入框。
    pub revision: u64,
}

/// 页面事件。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModelsEvent {
    /// 会话失效（401）；Shell 应回退登录流程。
    Unauthenticated,
}

impl From<ModelsEvent> for ModelsEffect {
    fn from(event: ModelsEvent) -> Self {
        Self {
            event: Some(event),
            reload: false,
        }
    }
}

/// Models 无窗口控制器。
pub struct ModelsController {
    source: Arc<dyn ModelsSource>,
    load: ModelsLoad,
    list: Option<ModelProviderList>,
    busy: Option<ModelsAction>,
    action_error: Option<ModelsError>,
    form_problem: Option<ProviderFormProblem>,
    editor: Option<ProviderEditor>,
    pending_delete: Option<String>,
    probes: HashMap<String, Result<ModelProbeResult, ModelsError>>,
    load_epoch: u64,
    action_epoch: u64,
    editor_revision: u64,
}

impl ModelsController {
    /// 创建空闲控制器。
    pub fn new(source: Arc<dyn ModelsSource>) -> Self {
        Self {
            source,
            load: ModelsLoad::Idle,
            list: None,
            busy: None,
            action_error: None,
            form_problem: None,
            editor: None,
            pending_delete: None,
            probes: HashMap::new(),
            load_epoch: 0,
            action_epoch: 0,
            editor_revision: 0,
        }
    }

    /// 数据源。
    pub fn source(&self) -> &Arc<dyn ModelsSource> {
        &self.source
    }

    /// 当前加载阶段。
    pub fn load(&self) -> ModelsLoad {
        self.load
    }

    /// 最近一次真实列表。
    pub fn list(&self) -> Option<&ModelProviderList> {
        self.list.as_ref()
    }

    /// 当前是否允许管理动作（owner/admin）。
    pub fn can_manage(&self) -> bool {
        self.list.as_ref().is_some_and(|list| list.can_manage)
    }

    /// 正在进行中的动作。
    pub fn busy(&self) -> Option<&ModelsAction> {
        self.busy.as_ref()
    }

    /// 是否正在执行动作。
    pub fn is_busy(&self) -> bool {
        self.busy.is_some()
    }

    /// 最近一次管理动作的失败分类（探活失败保存在每 Provider 的结果里）。
    pub fn action_error(&self) -> Option<ModelsError> {
        self.action_error
    }

    /// 本地表单校验失败原因。
    pub fn form_problem(&self) -> Option<ProviderFormProblem> {
        self.form_problem
    }

    /// 当前打开的编辑器目标。
    pub fn editor(&self) -> Option<&ProviderEditor> {
        self.editor.as_ref()
    }

    /// 等待第二次确认删除的 Provider id。
    pub fn pending_delete(&self) -> Option<&str> {
        self.pending_delete.as_deref()
    }

    /// 指定 Provider 最近一次探活结果（含网关错误）。
    pub fn probe_result(&self, id: &str) -> Option<&Result<ModelProbeResult, ModelsError>> {
        self.probes.get(id)
    }

    /// 开始（或重新）读取 Provider 注册表；加载中或动作进行中返回 `None`。
    ///
    /// 读取会清空旧列表、编辑器、确认删除状态与探活结果。
    pub fn begin_load(&mut self) -> Option<u64> {
        if self.load == ModelsLoad::Loading || self.busy.is_some() {
            return None;
        }
        self.load_epoch = self.load_epoch.wrapping_add(1);
        self.load = ModelsLoad::Loading;
        self.list = None;
        self.editor = None;
        self.form_problem = None;
        self.action_error = None;
        self.pending_delete = None;
        self.probes.clear();
        Some(self.load_epoch)
    }

    /// 收回列表读取结果；过期 epoch 或非加载态被忽略。
    pub fn apply_load(
        &mut self,
        epoch: u64,
        result: Result<ModelProviderList, ModelsError>,
    ) -> Option<ModelsEvent> {
        if epoch != self.load_epoch || self.load != ModelsLoad::Loading {
            return None;
        }
        match result {
            Ok(list) => {
                self.list = Some(list);
                self.load = ModelsLoad::Ready;
                self.action_error = None;
                None
            }
            Err(error) => {
                self.list = None;
                self.load = ModelsLoad::Failed(error);
                error
                    .is_unauthenticated()
                    .then_some(ModelsEvent::Unauthenticated)
            }
        }
    }

    /// 打开新增表单；非 Ready、动作中或非管理员时拒绝。
    pub fn open_create(&mut self) -> bool {
        if self.load != ModelsLoad::Ready || self.busy.is_some() || !self.can_manage() {
            return false;
        }
        self.editor_revision = self.editor_revision.wrapping_add(1);
        self.editor = Some(ProviderEditor {
            id: None,
            revision: self.editor_revision,
        });
        self.form_problem = None;
        self.action_error = None;
        self.pending_delete = None;
        true
    }

    /// 打开编辑表单；Provider 必须存在于当前列表。
    pub fn open_edit(&mut self, id: &str) -> bool {
        if self.load != ModelsLoad::Ready || self.busy.is_some() || !self.can_manage() {
            return false;
        }
        let exists = self
            .list
            .as_ref()
            .is_some_and(|list| list.items.iter().any(|item| item.id == id));
        if !exists {
            return false;
        }
        self.editor_revision = self.editor_revision.wrapping_add(1);
        self.editor = Some(ProviderEditor {
            id: Some(id.to_owned()),
            revision: self.editor_revision,
        });
        self.form_problem = None;
        self.action_error = None;
        self.pending_delete = None;
        true
    }

    /// 关闭编辑器（不发起请求）。
    pub fn close_editor(&mut self) {
        self.editor = None;
        self.form_problem = None;
    }

    /// 设置本地表单校验问题。
    pub fn set_form_problem(&mut self, problem: Option<ProviderFormProblem>) {
        self.form_problem = problem;
    }

    /// 强制清除编辑器（用于刷新/删除确认打开时）。
    fn clear_form(&mut self) {
        self.editor = None;
        self.form_problem = None;
    }

    /// 第一次点击删除：进入待确认状态；不会发起请求。
    pub fn request_delete(&mut self, id: &str) -> bool {
        if self.load != ModelsLoad::Ready || self.busy.is_some() || !self.can_manage() {
            return false;
        }
        if !self
            .list
            .as_ref()
            .is_some_and(|list| list.items.iter().any(|item| item.id == id))
        {
            return false;
        }
        self.pending_delete = Some(id.to_owned());
        self.action_error = None;
        self.clear_form();
        true
    }

    /// 取消待确认删除。
    pub fn cancel_delete(&mut self, id: &str) -> bool {
        if self.pending_delete.as_deref() == Some(id) {
            self.pending_delete = None;
            true
        } else {
            false
        }
    }

    /// 开始保存编辑器内容（新增或全量更新）。
    pub fn begin_save(&mut self, _input: ModelProviderInput) -> Option<u64> {
        if self.load != ModelsLoad::Ready || self.busy.is_some() || !self.can_manage() {
            return None;
        }
        let editor = self.editor.as_ref()?.clone();
        self.action_epoch = self.action_epoch.wrapping_add(1);
        self.busy = Some(match editor.id {
            Some(id) => ModelsAction::Update(id),
            None => ModelsAction::Create,
        });
        self.action_error = None;
        self.form_problem = None;
        Some(self.action_epoch)
    }

    /// 第二次点击删除：开始真实删除。
    pub fn begin_delete(&mut self, id: &str) -> Option<u64> {
        if self.load != ModelsLoad::Ready
            || self.busy.is_some()
            || !self.can_manage()
            || self.pending_delete.as_deref() != Some(id)
        {
            return None;
        }
        self.pending_delete = None;
        self.action_epoch = self.action_epoch.wrapping_add(1);
        self.busy = Some(ModelsAction::Delete(id.to_owned()));
        self.action_error = None;
        Some(self.action_epoch)
    }

    /// 开始把指定 Provider 设为默认。
    pub fn begin_set_default(&mut self, id: &str) -> Option<u64> {
        if self.load != ModelsLoad::Ready || self.busy.is_some() || !self.can_manage() {
            return None;
        }
        if !self
            .list
            .as_ref()
            .is_some_and(|list| list.items.iter().any(|item| item.id == id))
        {
            return None;
        }
        self.action_epoch = self.action_epoch.wrapping_add(1);
        self.busy = Some(ModelsAction::SetDefault(id.to_owned()));
        self.action_error = None;
        Some(self.action_epoch)
    }

    /// 开始对指定 Provider 做真实探活。
    pub fn begin_probe(&mut self, id: &str) -> Option<u64> {
        if self.load != ModelsLoad::Ready || self.busy.is_some() || !self.can_manage() {
            return None;
        }
        if !self
            .list
            .as_ref()
            .is_some_and(|list| list.items.iter().any(|item| item.id == id))
        {
            return None;
        }
        self.action_epoch = self.action_epoch.wrapping_add(1);
        self.busy = Some(ModelsAction::Probe(id.to_owned()));
        self.action_error = None;
        self.probes.remove(id);
        Some(self.action_epoch)
    }

    /// 收回管理动作结果；过期 epoch 被忽略。
    ///
    /// 成功保存/删除/设默认会关闭编辑器并请求重新加载列表；探活结果按 Provider 保存。
    /// 401 会清空列表/编辑器并返回 [`ModelsEvent::Unauthenticated`]。
    pub fn apply_action(
        &mut self,
        epoch: u64,
        result: Result<ModelsActionOutcome, ModelsError>,
    ) -> ModelsEffect {
        if epoch != self.action_epoch {
            return ModelsEffect::default();
        }
        let Some(action) = self.busy.take() else {
            return ModelsEffect::default();
        };
        match result {
            Ok(outcome) => {
                let matches = matches!(
                    (&action, &outcome),
                    (
                        ModelsAction::Create | ModelsAction::Update(_),
                        ModelsActionOutcome::Saved
                    ) | (ModelsAction::Delete(_), ModelsActionOutcome::Deleted)
                        | (ModelsAction::SetDefault(_), ModelsActionOutcome::Saved)
                        | (ModelsAction::Probe(_), ModelsActionOutcome::Probed(_))
                );
                if !matches {
                    return ModelsEffect::default();
                }
                if let ModelsAction::Probe(id) = &action
                    && let ModelsActionOutcome::Probed(probe) = outcome
                {
                    self.probes.insert(id.clone(), Ok(probe));
                    return ModelsEffect::default();
                }
                self.action_error = None;
                self.form_problem = None;
                self.pending_delete = None;
                if matches!(action, ModelsAction::Create | ModelsAction::Update(_)) {
                    self.editor = None;
                }
                ModelsEffect {
                    event: None,
                    reload: true,
                }
            }
            Err(error) => {
                if error.is_unauthenticated() {
                    self.list = None;
                    self.load = ModelsLoad::Failed(error);
                    self.clear_form();
                    self.pending_delete = None;
                    self.probes.clear();
                    self.action_error = None;
                    return ModelsEvent::Unauthenticated.into();
                }
                match action {
                    ModelsAction::Probe(id) => {
                        self.probes.insert(id, Err(error));
                    }
                    _ => self.action_error = Some(error),
                }
                ModelsEffect::default()
            }
        }
    }
}

// ---------------------------------------------------------------------------
// 本地文案
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ModelsTextKey {
    Subtitle,
    CurrentEffective,
    EffectiveRegistry,
    EffectiveEnvironment,
    EffectiveNone,
    PermissionNotice,
    AddProvider,
    Refresh,
    LoadingBody,
    EmptyTitle,
    EmptyBody,
    ErrorTitle,
    AuthRequiredTitle,
    AuthRequiredBody,
    ScopeNote,
    FormTitleAdd,
    FormTitleEdit,
    NameLabel,
    BaseUrlLabel,
    ApiKeyEnvLabel,
    ApiKeyEnvHelp,
    ModelsLabel,
    ModelsHelp,
    DefaultModelLabel,
    EnabledLabel,
    EnableAction,
    DisableAction,
    SaveProvider,
    Saving,
    FormNameRequired,
    FormNameTooLong,
    FormBaseUrlInvalid,
    FormApiKeyEnvInvalid,
    FormModelsInvalid,
    FormDefaultModelInvalid,
    KindLabel,
    CredentialLabel,
    CredentialSet,
    CredentialUnset,
    CredentialNone,
    BadgeDefault,
    BadgeDisabled,
    BadgeCredentialMissing,
    SetDefault,
    ProbeAction,
    Probing,
    EditAction,
    DeleteAction,
    ConfirmDelete,
    CancelDelete,
    ProbeOk,
    ProbeFailed,
    ProbeUnsupported,
    ProbeUnsupportedBody,
    ProbeError,
    Latency,
    ProbeFailureAuth,
    ProbeFailureNotFound,
    ProbeFailureRateOrServer,
    ProbeFailureTimeoutOrTransport,
    ProbeFailureInvalid,
    ProbeFailureCredential,
    ProbeFailureOther,
    ErrConfiguration,
    ErrNetwork,
    ErrTimeout,
    ErrForbidden,
    ErrNotFound,
    ErrConflict,
    ErrValidation,
    ErrRateLimited,
    ErrProviderUnavailable,
    ErrServer,
    ErrHttp,
    ErrResponseTooLarge,
    ErrInvalidResponse,
    ErrUnsupported,
}

#[cfg(test)]
impl ModelsTextKey {
    const ALL: &'static [ModelsTextKey] = &[
        Self::Subtitle,
        Self::CurrentEffective,
        Self::EffectiveRegistry,
        Self::EffectiveEnvironment,
        Self::EffectiveNone,
        Self::PermissionNotice,
        Self::AddProvider,
        Self::Refresh,
        Self::LoadingBody,
        Self::EmptyTitle,
        Self::EmptyBody,
        Self::ErrorTitle,
        Self::AuthRequiredTitle,
        Self::AuthRequiredBody,
        Self::ScopeNote,
        Self::FormTitleAdd,
        Self::FormTitleEdit,
        Self::NameLabel,
        Self::BaseUrlLabel,
        Self::ApiKeyEnvLabel,
        Self::ApiKeyEnvHelp,
        Self::ModelsLabel,
        Self::ModelsHelp,
        Self::DefaultModelLabel,
        Self::EnabledLabel,
        Self::EnableAction,
        Self::DisableAction,
        Self::SaveProvider,
        Self::Saving,
        Self::FormNameRequired,
        Self::FormNameTooLong,
        Self::FormBaseUrlInvalid,
        Self::FormApiKeyEnvInvalid,
        Self::FormModelsInvalid,
        Self::FormDefaultModelInvalid,
        Self::KindLabel,
        Self::CredentialLabel,
        Self::CredentialSet,
        Self::CredentialUnset,
        Self::CredentialNone,
        Self::BadgeDefault,
        Self::BadgeDisabled,
        Self::BadgeCredentialMissing,
        Self::SetDefault,
        Self::ProbeAction,
        Self::Probing,
        Self::EditAction,
        Self::DeleteAction,
        Self::ConfirmDelete,
        Self::CancelDelete,
        Self::ProbeOk,
        Self::ProbeFailed,
        Self::ProbeUnsupported,
        Self::ProbeUnsupportedBody,
        Self::ProbeError,
        Self::Latency,
        Self::ProbeFailureAuth,
        Self::ProbeFailureNotFound,
        Self::ProbeFailureRateOrServer,
        Self::ProbeFailureTimeoutOrTransport,
        Self::ProbeFailureInvalid,
        Self::ProbeFailureCredential,
        Self::ProbeFailureOther,
        Self::ErrConfiguration,
        Self::ErrNetwork,
        Self::ErrTimeout,
        Self::ErrForbidden,
        Self::ErrNotFound,
        Self::ErrConflict,
        Self::ErrValidation,
        Self::ErrRateLimited,
        Self::ErrProviderUnavailable,
        Self::ErrServer,
        Self::ErrHttp,
        Self::ErrResponseTooLarge,
        Self::ErrInvalidResponse,
        Self::ErrUnsupported,
    ];
}

/// (key, zh-CN, en-US, ar)。所有键必须三语非空（测试守卫）。
const MODELS_TEXT: &[(ModelsTextKey, &str, &str, &str)] = &[
    (
        ModelsTextKey::Subtitle,
        "管理部署级 OpenAI-compatible Provider，并选择下一回合使用的默认 Provider。",
        "Manage deployment-level OpenAI-compatible providers and choose the default provider for upcoming turns.",
        "أدر مزوّدي OpenAI المتوافقين على مستوى النشر واختر المزوّد الافتراضي للأدوار القادمة.",
    ),
    (
        ModelsTextKey::CurrentEffective,
        "当前生效",
        "Active now",
        "المستخدم حاليًا",
    ),
    (
        ModelsTextKey::EffectiveRegistry,
        "注册表默认 Provider",
        "Registry default provider",
        "المزوّد الافتراضي من السجل",
    ),
    (
        ModelsTextKey::EffectiveEnvironment,
        "旧环境变量 Provider（回退）",
        "Legacy environment provider (fallback)",
        "مزوّد متغيرات البيئة القديم (احتياطي)",
    ),
    (
        ModelsTextKey::EffectiveNone,
        "未配置 Provider",
        "No provider configured",
        "لا يوجد مزوّد مُهيّأ",
    ),
    (
        ModelsTextKey::PermissionNotice,
        "仅 owner/admin 可以新增、编辑、删除、设默认或测试连接；当前账号为只读。",
        "Only owners/admins can add, edit, delete, set the default, or test connections; this account is read-only.",
        "يمكن للمالك/المدير فقط إضافة المزوّدين أو تعديلهم أو حذفهم أو تعيين الافتراضي أو اختبار الاتصال؛ هذا الحساب للقراءة فقط.",
    ),
    (
        ModelsTextKey::AddProvider,
        "新增 Provider",
        "Add provider",
        "إضافة مزوّد",
    ),
    (ModelsTextKey::Refresh, "刷新", "Refresh", "تحديث"),
    (
        ModelsTextKey::LoadingBody,
        "正在读取 Provider 注册表与当前生效状态。",
        "Loading the provider registry and active routing state.",
        "جارٍ تحميل سجل المزوّدين وحالة التوجيه النشطة.",
    ),
    (
        ModelsTextKey::EmptyTitle,
        "尚未添加 Provider",
        "No providers yet",
        "لا يوجد مزوّدون بعد",
    ),
    (
        ModelsTextKey::EmptyBody,
        "添加一个 OpenAI-compatible Provider 后可在本页设为默认；未设置默认时，运行时继续回退到旧环境变量 Provider。",
        "Add an OpenAI-compatible provider and set it as default here. Without a default, runtime turns keep using the legacy environment provider.",
        "أضف مزوّدًا متوافقًا مع OpenAI وعيّنه افتراضيًا هنا. دون افتراضي، تستمر الأدوار في استخدام مزوّد متغيرات البيئة القديم.",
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
        ModelsTextKey::ScopeNote,
        "凭据只接受环境变量名引用，不保存、不显示明文 API key；服务端修改环境变量后需要重启网关才能在探活/运行时生效。注册表是部署级的；会话级模型选择与密钥池尚未实现。",
        "Credentials are referenced only by environment-variable name; plaintext API keys are never stored or displayed. Changing the server environment requires a gateway restart to affect probes/runtime. The registry is deployment-wide; per-session model selection and a key pool are not implemented yet.",
        "تُشار إلى بيانات الاعتماد باسم متغير بيئة فقط؛ لا يُخزَّن مفتاح API النصي ولا يُعرض. يتطلب تغيير بيئة الخادم إعادة تشغيل البوابة ليسري على الاختبار والتشغيل. السجل على مستوى النشر؛ اختيار النموذج لكل جلسة ومجموعة المفاتيح غير منفَّذين بعد.",
    ),
    (
        ModelsTextKey::FormTitleAdd,
        "新增 Provider",
        "Add provider",
        "إضافة مزوّد",
    ),
    (
        ModelsTextKey::FormTitleEdit,
        "编辑 Provider",
        "Edit provider",
        "تعديل المزوّد",
    ),
    (ModelsTextKey::NameLabel, "名称", "Name", "الاسم"),
    (
        ModelsTextKey::BaseUrlLabel,
        "Base URL",
        "Base URL",
        "عنوان Base URL",
    ),
    (
        ModelsTextKey::ApiKeyEnvLabel,
        "API key 环境变量名（可选）",
        "API key environment variable (optional)",
        "متغير بيئة مفتاح API (اختياري)",
    ),
    (
        ModelsTextKey::ApiKeyEnvHelp,
        "只填写环境变量名（例如 CHIRON_OPENAI_API_KEY），不要粘贴密钥；留空表示无密钥端点。",
        "Enter an environment variable name (for example CHIRON_OPENAI_API_KEY), never the key itself. Leave blank for a keyless endpoint.",
        "أدخل اسم متغير بيئة (مثل CHIRON_OPENAI_API_KEY) وليس المفتاح نفسه. اتركه فارغًا لنقطة نهاية بلا مفتاح.",
    ),
    (
        ModelsTextKey::ModelsLabel,
        "模型（逗号或换行分隔）",
        "Models (comma or newline separated)",
        "النماذج (مفصولة بفواصل أو أسطر)",
    ),
    (
        ModelsTextKey::ModelsHelp,
        "至少一个模型名；默认模型必须是其中之一。",
        "At least one model name; the default model must be one of them.",
        "اسم نموذج واحد على الأقل؛ يجب أن يكون النموذج الافتراضي أحدها.",
    ),
    (
        ModelsTextKey::DefaultModelLabel,
        "默认模型（可选）",
        "Default model (optional)",
        "النموذج الافتراضي (اختياري)",
    ),
    (ModelsTextKey::EnabledLabel, "启用", "Enabled", "مُفعَّل"),
    (ModelsTextKey::EnableAction, "启用", "Enable", "تفعيل"),
    (ModelsTextKey::DisableAction, "停用", "Disable", "تعطيل"),
    (
        ModelsTextKey::SaveProvider,
        "保存 Provider",
        "Save provider",
        "حفظ المزوّد",
    ),
    (ModelsTextKey::Saving, "保存中…", "Saving…", "جارٍ الحفظ…"),
    (
        ModelsTextKey::FormNameRequired,
        "名称不能为空。",
        "Name is required.",
        "الاسم مطلوب.",
    ),
    (
        ModelsTextKey::FormNameTooLong,
        "名称最多 100 个字符。",
        "Name must be at most 100 characters.",
        "يجب ألا يتجاوز الاسم 100 حرف.",
    ),
    (
        ModelsTextKey::FormBaseUrlInvalid,
        "Base URL 必须是以 http:// 或 https:// 开头、无空白/凭据/query 的有效地址。",
        "Base URL must be a valid http:// or https:// URL without whitespace, credentials, or a query.",
        "يجب أن يكون Base URL عنوانًا صالحًا يبدأ بـ http:// أو https:// دون مسافات أو بيانات اعتماد أو استعلام.",
    ),
    (
        ModelsTextKey::FormApiKeyEnvInvalid,
        "凭据引用必须是大写环境变量名（A-Z、0-9、_），不能是 API key 明文。",
        "Credential reference must be an uppercase environment variable name (A-Z, 0-9, _), not a plaintext API key.",
        "يجب أن تكون إشارة بيانات الاعتماد اسم متغير بيئة بالأحرف الكبيرة (A-Z و0-9 و_) وليس مفتاح API نصيًا.",
    ),
    (
        ModelsTextKey::FormModelsInvalid,
        "模型列表无效：至少 1 个、最多 32 个，每个最多 200 字符。",
        "Invalid model list: at least 1 and at most 32 models, each at most 200 characters.",
        "قائمة النماذج غير صالحة: نموذج واحد على الأقل و32 كحد أقصى، وكل اسم حتى 200 حرف.",
    ),
    (
        ModelsTextKey::FormDefaultModelInvalid,
        "默认模型必须是模型列表中的一项。",
        "The default model must be one of the listed models.",
        "يجب أن يكون النموذج الافتراضي أحد النماذج المذكورة.",
    ),
    (ModelsTextKey::KindLabel, "类型", "Kind", "النوع"),
    (
        ModelsTextKey::CredentialLabel,
        "凭据",
        "Credential",
        "بيانات الاعتماد",
    ),
    (ModelsTextKey::CredentialSet, "已设置", "set", "مُهيّأة"),
    (
        ModelsTextKey::CredentialUnset,
        "未设置",
        "not set",
        "غير مُهيّأة",
    ),
    (
        ModelsTextKey::CredentialNone,
        "未引用环境变量（无密钥）",
        "No environment reference (keyless)",
        "لا إشارة إلى متغير بيئة (بلا مفتاح)",
    ),
    (ModelsTextKey::BadgeDefault, "默认", "Default", "افتراضي"),
    (ModelsTextKey::BadgeDisabled, "已停用", "Disabled", "معطّل"),
    (
        ModelsTextKey::BadgeCredentialMissing,
        "凭据未设置",
        "Credential not set",
        "بيانات الاعتماد غير مُهيّأة",
    ),
    (
        ModelsTextKey::SetDefault,
        "设为默认",
        "Set default",
        "تعيين كافتراضي",
    ),
    (
        ModelsTextKey::ProbeAction,
        "测试连接",
        "Test connection",
        "اختبار الاتصال",
    ),
    (
        ModelsTextKey::Probing,
        "测试中…",
        "Testing…",
        "جارٍ الاختبار…",
    ),
    (ModelsTextKey::EditAction, "编辑", "Edit", "تعديل"),
    (ModelsTextKey::DeleteAction, "删除", "Delete", "حذف"),
    (
        ModelsTextKey::ConfirmDelete,
        "确认删除",
        "Confirm delete",
        "تأكيد الحذف",
    ),
    (ModelsTextKey::CancelDelete, "取消删除", "Cancel", "إلغاء"),
    (
        ModelsTextKey::ProbeOk,
        "连接正常",
        "Connected",
        "الاتصال ناجح",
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
        "该 Provider 不支持安全探活；仅展示真实配置。",
        "This provider does not support a safe probe; only its real configuration is shown.",
        "هذا المزوّد لا يدعم اختبارًا آمنًا؛ يُعرض إعداده الحقيقي فقط.",
    ),
    (
        ModelsTextKey::ProbeError,
        "测试请求失败",
        "Probe request failed",
        "فشل طلب الاختبار",
    ),
    (ModelsTextKey::Latency, "耗时", "Latency", "زمن الاستجابة"),
    (
        ModelsTextKey::ProbeFailureAuth,
        "上游拒绝了凭据或权限。",
        "The upstream rejected the credential or permissions.",
        "رفض المزوّد بيانات الاعتماد أو الصلاحيات.",
    ),
    (
        ModelsTextKey::ProbeFailureNotFound,
        "上游端点或模型不存在，或请求被拒绝（检查 Base URL 与模型名）。",
        "The upstream endpoint or model was not found, or the request was rejected (check the base URL and model).",
        "لم يُعثر على نقطة النهاية أو النموذج، أو رُفض الطلب (تحقق من Base URL والنموذج).",
    ),
    (
        ModelsTextKey::ProbeFailureRateOrServer,
        "上游限流或服务出错，请稍后重试。",
        "The upstream rate-limited the request or failed; try again later.",
        "قيّد المزوّد الطلبات أو فشل؛ أعد المحاولة لاحقًا.",
    ),
    (
        ModelsTextKey::ProbeFailureTimeoutOrTransport,
        "无法连接上游或等待超时。",
        "Could not reach the upstream or it timed out.",
        "تعذّر الوصول إلى المزوّد أو انتهت المهلة.",
    ),
    (
        ModelsTextKey::ProbeFailureInvalid,
        "上游响应无效、流错误或 Provider 配置无效。",
        "The upstream response was invalid, the stream failed, or the provider configuration is invalid.",
        "استجابة المزوّد غير صالحة أو فشل البث أو الإعداد غير صالح.",
    ),
    (
        ModelsTextKey::ProbeFailureCredential,
        "环境变量中未找到该 Provider 的凭据。",
        "The provider credential environment variable is missing or empty.",
        "متغير بيئة بيانات اعتماد المزوّد مفقود أو فارغ.",
    ),
    (
        ModelsTextKey::ProbeFailureOther,
        "连接测试失败。",
        "The connectivity test failed.",
        "فشل اختبار الاتصال.",
    ),
    (
        ModelsTextKey::ErrConfiguration,
        "客户端配置无效。",
        "The client configuration is invalid.",
        "إعداد العميل غير صالح.",
    ),
    (
        ModelsTextKey::ErrNetwork,
        "无法连接网关。",
        "Could not reach the gateway.",
        "تعذّر الوصول إلى البوابة.",
    ),
    (
        ModelsTextKey::ErrTimeout,
        "请求超时。",
        "The request timed out.",
        "انتهت مهلة الطلب.",
    ),
    (
        ModelsTextKey::ErrForbidden,
        "当前账号没有执行该操作的权限（管理 Provider 需要 owner/admin）。",
        "This account is not allowed to perform this action (provider management requires an owner/admin).",
        "هذا الحساب غير مسموح له بتنفيذ هذا الإجراء (إدارة المزوّدين تتطلب مالكًا/مديرًا).",
    ),
    (
        ModelsTextKey::ErrNotFound,
        "资源或接口不存在（可能已被删除，或当前网关版本不支持）。",
        "The resource or endpoint does not exist (it may have been deleted, or this gateway version does not support it).",
        "المورد أو نقطة النهاية غير موجودة (ربما حُذفت أو أن إصدار البوابة لا يدعمها).",
    ),
    (
        ModelsTextKey::ErrConflict,
        "与已有配置冲突（名称重复，或默认/停用约束未满足）。",
        "The action conflicts with the existing configuration (duplicate name or default/disabled constraint).",
        "يتعارض الإجراء مع الإعداد الحالي (اسم مكرر أو قيد افتراضي/معطّل).",
    ),
    (
        ModelsTextKey::ErrValidation,
        "提交的 Provider 配置未通过校验。",
        "The submitted provider configuration failed validation.",
        "فشل التحقق من إعداد المزوّد المُرسل.",
    ),
    (
        ModelsTextKey::ErrRateLimited,
        "请求过于频繁，或已有测试正在进行。",
        "Too many requests, or another probe is already running.",
        "طلبات كثيرة جدًا أو يوجد اختبار قيد التنفيذ.",
    ),
    (
        ModelsTextKey::ErrProviderUnavailable,
        "网关没有可用的模型注册表或 Provider 服务。",
        "The gateway has no available model provider registry/service.",
        "لا توجد خدمة سجل مزوّدين متاحة في البوابة.",
    ),
    (
        ModelsTextKey::ErrServer,
        "网关内部错误。",
        "The gateway returned an internal error.",
        "أعادت البوابة خطأً داخليًا.",
    ),
    (
        ModelsTextKey::ErrHttp,
        "请求失败。",
        "The request failed.",
        "فشل الطلب.",
    ),
    (
        ModelsTextKey::ErrResponseTooLarge,
        "网关响应过大。",
        "The gateway response is too large.",
        "استجابة البوابة كبيرة جدًا.",
    ),
    (
        ModelsTextKey::ErrInvalidResponse,
        "网关返回了无法识别的响应。",
        "The gateway returned an unrecognized response.",
        "أعادت البوابة استجابة غير معروفة.",
    ),
    (
        ModelsTextKey::ErrUnsupported,
        "当前客户端不支持该操作。",
        "This client does not support the operation.",
        "هذا العميل لا يدعم الإجراء.",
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

fn form_problem_text(lang: Lang, problem: ProviderFormProblem) -> &'static str {
    let key = match problem {
        ProviderFormProblem::NameRequired => ModelsTextKey::FormNameRequired,
        ProviderFormProblem::NameTooLong => ModelsTextKey::FormNameTooLong,
        ProviderFormProblem::BaseUrlInvalid => ModelsTextKey::FormBaseUrlInvalid,
        ProviderFormProblem::ApiKeyEnvInvalid => ModelsTextKey::FormApiKeyEnvInvalid,
        ProviderFormProblem::ModelsInvalid => ModelsTextKey::FormModelsInvalid,
        ProviderFormProblem::DefaultModelInvalid => ModelsTextKey::FormDefaultModelInvalid,
    };
    text(lang, key)
}

fn error_text(lang: Lang, error: ModelsError) -> String {
    let key = match error.kind {
        ModelsErrorKind::Configuration => ModelsTextKey::ErrConfiguration,
        ModelsErrorKind::Network => ModelsTextKey::ErrNetwork,
        ModelsErrorKind::Timeout => ModelsTextKey::ErrTimeout,
        ModelsErrorKind::Unauthenticated => ModelsTextKey::AuthRequiredBody,
        ModelsErrorKind::Forbidden => ModelsTextKey::ErrForbidden,
        ModelsErrorKind::NotFound => ModelsTextKey::ErrNotFound,
        ModelsErrorKind::Conflict => ModelsTextKey::ErrConflict,
        ModelsErrorKind::Validation => ModelsTextKey::ErrValidation,
        ModelsErrorKind::RateLimited => ModelsTextKey::ErrRateLimited,
        ModelsErrorKind::ProviderUnavailable => ModelsTextKey::ErrProviderUnavailable,
        ModelsErrorKind::Server => ModelsTextKey::ErrServer,
        ModelsErrorKind::Http => ModelsTextKey::ErrHttp,
        ModelsErrorKind::ResponseTooLarge => ModelsTextKey::ErrResponseTooLarge,
        ModelsErrorKind::InvalidResponse => ModelsTextKey::ErrInvalidResponse,
        ModelsErrorKind::Unsupported => ModelsTextKey::ErrUnsupported,
    };
    let mut message = text(lang, key).to_owned();
    if let Some(status) = error.status {
        message.push_str(&format!(" (HTTP {status})"));
    }
    message
}

fn probe_failure_text(lang: Lang, result: &ModelProbeResult) -> String {
    let key = match result.code.as_str() {
        "upstream_unauthorized" | "upstream_forbidden" => ModelsTextKey::ProbeFailureAuth,
        "upstream_not_found" | "upstream_bad_request" => ModelsTextKey::ProbeFailureNotFound,
        "upstream_rate_limited" | "upstream_server_error" => {
            ModelsTextKey::ProbeFailureRateOrServer
        }
        "timeout" | "transport" => ModelsTextKey::ProbeFailureTimeoutOrTransport,
        "invalid_response" | "stream_error" | "invalid_config" => {
            ModelsTextKey::ProbeFailureInvalid
        }
        "credential_unavailable" => ModelsTextKey::ProbeFailureCredential,
        _ => ModelsTextKey::ProbeFailureOther,
    };
    let mut message = text(lang, key).to_owned();
    if key == ModelsTextKey::ProbeFailureOther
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
pub struct ModelsPage {
    controller: ModelsController,
    theme: DshTheme,
    lang: Lang,
    name_input: Option<Entity<InputState>>,
    base_url_input: Option<Entity<InputState>>,
    api_key_env_input: Option<Entity<InputState>>,
    models_input: Option<Entity<InputState>>,
    default_model_input: Option<Entity<InputState>>,
    input_lang: Option<Lang>,
    filled_editor_revision: Option<u64>,
    form_enabled: bool,
}

impl EventEmitter<ModelsEvent> for ModelsPage {}

impl ModelsPage {
    /// 用真实客户端创建页面。
    pub fn new(client: Arc<dyn ChironClient>, theme: ThemeName, lang: Lang) -> Self {
        Self::with_source(Arc::new(ClientModelsSource::new(client)), theme, lang)
    }

    /// 用任意 [`ModelsSource`] 创建页面（测试/宿主注入）。
    pub fn with_source(source: Arc<dyn ModelsSource>, theme: ThemeName, lang: Lang) -> Self {
        Self {
            controller: ModelsController::new(source),
            theme: dsh_theme_for(theme),
            lang,
            name_input: None,
            base_url_input: None,
            api_key_env_input: None,
            models_input: None,
            default_model_input: None,
            input_lang: None,
            filled_editor_revision: None,
            form_enabled: true,
        }
    }

    /// 只读控制器。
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

    fn ensure_loaded(&mut self, cx: &mut Context<Self>) {
        if self.controller.load() == ModelsLoad::Idle {
            self.start_load(cx);
        }
    }

    /// 重新读取 Provider 注册表；正在加载/执行动作时返回 `false`。
    pub fn refresh(&mut self, cx: &mut Context<Self>) -> bool {
        self.start_load(cx)
    }

    fn start_load(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(epoch) = self.controller.begin_load() else {
            return false;
        };
        let source = self.controller.source().clone();
        self.filled_editor_revision = None;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = source
                .get_providers()
                .await
                .map_err(|error| ModelsError::from_client(&error));
            let _ = this.update(cx, |page, cx| {
                if let Some(event) = page.controller.apply_load(epoch, result) {
                    cx.emit(event);
                }
                // 编辑器可能已被刷新关闭。
                page.filled_editor_revision = None;
                cx.notify();
            });
        })
        .detach();
        true
    }

    fn apply_effect(&mut self, effect: ModelsEffect, cx: &mut Context<Self>) {
        if let Some(event) = effect.event {
            cx.emit(event);
        }
        if effect.reload {
            self.start_load(cx);
        }
        cx.notify();
    }

    fn input_value(input: &Option<Entity<InputState>>, cx: &App) -> String {
        input
            .as_ref()
            .map(|input| input.read(cx).value().to_string())
            .unwrap_or_default()
    }

    fn save_from_editor(&mut self, cx: &mut Context<Self>) {
        let built = build_provider_input(
            &Self::input_value(&self.name_input, cx),
            &Self::input_value(&self.base_url_input, cx),
            &Self::input_value(&self.api_key_env_input, cx),
            &Self::input_value(&self.models_input, cx),
            &Self::input_value(&self.default_model_input, cx),
            self.form_enabled,
        );
        let input = match built {
            Ok(input) => input,
            Err(problem) => {
                self.controller.set_form_problem(Some(problem));
                cx.notify();
                return;
            }
        };
        let editor_id = self
            .controller
            .editor()
            .and_then(|editor| editor.id.clone());
        let Some(epoch) = self.controller.begin_save(input.clone()) else {
            return;
        };
        let source = self.controller.source().clone();
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = match editor_id {
                Some(id) => source.update_provider(id, input).await,
                None => source.create_provider(input).await,
            };
            let result = result
                .map(|_| ModelsActionOutcome::Saved)
                .map_err(|error| ModelsError::from_client(&error));
            let _ = this.update(cx, |page, cx| {
                let effect = page.controller.apply_action(epoch, result);
                page.apply_effect(effect, cx);
            });
        })
        .detach();
    }

    fn start_delete(&mut self, id: String, cx: &mut Context<Self>) {
        let Some(epoch) = self.controller.begin_delete(&id) else {
            cx.notify();
            return;
        };
        let source = self.controller.source().clone();
        cx.spawn(async move |this, cx| {
            let result = source
                .delete_provider(id)
                .await
                .map(|_| ModelsActionOutcome::Deleted)
                .map_err(|error| ModelsError::from_client(&error));
            let _ = this.update(cx, |page, cx| {
                let effect = page.controller.apply_action(epoch, result);
                page.apply_effect(effect, cx);
            });
        })
        .detach();
        cx.notify();
    }

    fn start_set_default(&mut self, id: String, cx: &mut Context<Self>) {
        let Some(epoch) = self.controller.begin_set_default(&id) else {
            return;
        };
        let source = self.controller.source().clone();
        cx.spawn(async move |this, cx| {
            let result = source
                .set_default_provider(id)
                .await
                .map(|_| ModelsActionOutcome::Saved)
                .map_err(|error| ModelsError::from_client(&error));
            let _ = this.update(cx, |page, cx| {
                let effect = page.controller.apply_action(epoch, result);
                page.apply_effect(effect, cx);
            });
        })
        .detach();
        cx.notify();
    }

    fn start_probe(&mut self, id: String, cx: &mut Context<Self>) {
        let Some(epoch) = self.controller.begin_probe(&id) else {
            return;
        };
        let source = self.controller.source().clone();
        cx.spawn(async move |this, cx| {
            let result = source
                .probe_provider(id)
                .await
                .map(ModelsActionOutcome::Probed)
                .map_err(|error| ModelsError::from_client(&error));
            let _ = this.update(cx, |page, cx| {
                let effect = page.controller.apply_action(epoch, result);
                page.apply_effect(effect, cx);
            });
        })
        .detach();
        cx.notify();
    }

    // ------------------------------------------------------------------ 事件

    fn on_refresh_click(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.start_load(cx);
    }

    fn on_new_click(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.controller.open_create();
        cx.notify();
    }

    fn on_cancel_click(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.controller.close_editor();
        cx.notify();
    }

    fn on_toggle_enabled_click(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.form_enabled = !self.form_enabled;
        cx.notify();
    }

    fn on_save_click(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.save_from_editor(cx);
    }

    fn on_edit_click(&mut self, id: String, cx: &mut Context<Self>) {
        self.controller.open_edit(&id);
        cx.notify();
    }

    fn on_probe_click(&mut self, id: String, cx: &mut Context<Self>) {
        self.start_probe(id, cx);
    }

    fn on_set_default_click(&mut self, id: String, cx: &mut Context<Self>) {
        self.start_set_default(id, cx);
    }

    fn on_delete_click(&mut self, id: String, cx: &mut Context<Self>) {
        if self.controller.pending_delete() == Some(id.as_str()) {
            self.start_delete(id, cx);
        } else {
            self.controller.request_delete(&id);
            cx.notify();
        }
    }

    fn on_cancel_delete_click(&mut self, id: String, cx: &mut Context<Self>) {
        self.controller.cancel_delete(&id);
        cx.notify();
    }

    // ------------------------------------------------------------------ 输入框

    fn ensure_inputs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let labels = [
            ModelsTextKey::NameLabel,
            ModelsTextKey::BaseUrlLabel,
            ModelsTextKey::ApiKeyEnvLabel,
            ModelsTextKey::ModelsLabel,
            ModelsTextKey::DefaultModelLabel,
        ];
        if self.name_input.is_none() {
            let placeholder = text(self.lang, labels[0]);
            self.name_input =
                Some(cx.new(|cx| InputState::new(window, cx).placeholder(placeholder)));
        }
        if self.base_url_input.is_none() {
            let placeholder = text(self.lang, labels[1]);
            self.base_url_input =
                Some(cx.new(|cx| InputState::new(window, cx).placeholder(placeholder)));
        }
        if self.api_key_env_input.is_none() {
            let placeholder = text(self.lang, labels[2]);
            self.api_key_env_input =
                Some(cx.new(|cx| InputState::new(window, cx).placeholder(placeholder)));
        }
        if self.models_input.is_none() {
            let placeholder = text(self.lang, labels[3]);
            self.models_input =
                Some(cx.new(|cx| InputState::new(window, cx).placeholder(placeholder)));
        }
        if self.default_model_input.is_none() {
            let placeholder = text(self.lang, labels[4]);
            self.default_model_input =
                Some(cx.new(|cx| InputState::new(window, cx).placeholder(placeholder)));
        }
        if self.input_lang != Some(self.lang) {
            for (input, key) in [
                (&self.name_input, labels[0]),
                (&self.base_url_input, labels[1]),
                (&self.api_key_env_input, labels[2]),
                (&self.models_input, labels[3]),
                (&self.default_model_input, labels[4]),
            ] {
                if let Some(input) = input {
                    let placeholder = text(self.lang, key);
                    input.update(cx, |state, cx| {
                        state.set_placeholder(placeholder, window, cx)
                    });
                }
            }
            self.input_lang = Some(self.lang);
        }
    }

    fn set_input_value(
        input: &Option<Entity<InputState>>,
        value: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(input) = input {
            let value = value.to_owned();
            input.update(cx, |state, cx| state.set_value(value, window, cx));
        }
    }

    fn clear_form_inputs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        Self::set_input_value(&self.name_input, "", window, cx);
        Self::set_input_value(&self.base_url_input, "", window, cx);
        Self::set_input_value(&self.api_key_env_input, "", window, cx);
        Self::set_input_value(&self.models_input, "", window, cx);
        Self::set_input_value(&self.default_model_input, "", window, cx);
        self.form_enabled = true;
    }

    fn fill_editor_inputs(
        &mut self,
        record: &ModelProviderRecord,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        Self::set_input_value(&self.name_input, &record.name, window, cx);
        Self::set_input_value(&self.base_url_input, &record.base_url, window, cx);
        Self::set_input_value(
            &self.api_key_env_input,
            record.api_key_env.as_deref().unwrap_or(""),
            window,
            cx,
        );
        Self::set_input_value(&self.models_input, &record.models.join(", "), window, cx);
        Self::set_input_value(&self.default_model_input, &record.default_model, window, cx);
        self.form_enabled = record.enabled;
    }

    fn sync_editor_inputs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(editor) = self.controller.editor().cloned() else {
            self.filled_editor_revision = None;
            return;
        };
        if self.filled_editor_revision == Some(editor.revision) {
            return;
        }
        match editor.id.as_deref() {
            None => {
                self.clear_form_inputs(window, cx);
                self.filled_editor_revision = Some(editor.revision);
            }
            Some(id) => {
                let record = self
                    .controller
                    .list()
                    .and_then(|list| list.items.iter().find(|item| item.id == id))
                    .cloned();
                match record {
                    Some(record) => {
                        self.fill_editor_inputs(&record, window, cx);
                        self.filled_editor_revision = Some(editor.revision);
                    }
                    None => {
                        // 列表刷新后记录已不存在：关闭编辑器，避免编辑幽灵记录。
                        self.controller.close_editor();
                        self.filled_editor_revision = None;
                        cx.notify();
                    }
                }
            }
        }
    }

    // ------------------------------------------------------------------ 渲染辅助

    fn header(&self, palette: Palette, lang: Lang, cx: &mut Context<Self>) -> AnyElement {
        let busy = self.controller.is_busy();
        let can_manage = self.controller.can_manage();
        let can_add = can_manage && !busy && self.controller.editor().is_none();
        div()
            .flex_row_dir(cx)
            .items_start()
            .flex_wrap()
            .gap(px(DSH_SPACE_12))
            .w_full()
            .min_w_0()
            .child(
                div()
                    .v_flex()
                    .flex_1()
                    .min_w(px(220.0))
                    .gap(px(DSH_SPACE_4))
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
                    ),
            )
            .child(
                div()
                    .flex_row_dir(cx)
                    .items_center()
                    .flex_wrap()
                    .gap(px(DSH_SPACE_8))
                    .child(
                        Button::outline("models-refresh", palette)
                            .size(ButtonSize::Sm)
                            .icon(IconKind::Refresh)
                            .label(text(lang, ModelsTextKey::Refresh))
                            .disabled(busy)
                            .accessibility_id("models-refresh")
                            .on_click(cx.listener(Self::on_refresh_click)),
                    )
                    .child(
                        Button::primary("models-add-provider", palette)
                            .size(ButtonSize::Sm)
                            .icon(IconKind::Plus)
                            .label(text(lang, ModelsTextKey::AddProvider))
                            .disabled(!can_add)
                            .accessibility_id("models-add-provider")
                            .on_click(cx.listener(Self::on_new_click)),
                    ),
            )
            .into_any_element()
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

    fn notice_row(
        palette: Palette,
        icon: IconKind,
        icon_color: &'static str,
        message: impl Into<SharedString>,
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
                .child(message.into()),
            )
    }

    fn loading_view(palette: Palette, lang: Lang) -> AnyElement {
        Self::card(palette)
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
                    div().text_color(color(palette.label.primary)),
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

    fn state_panel(
        palette: Palette,
        icon: IconKind,
        icon_color: &'static str,
        title: &'static str,
        body: String,
        action: Option<AnyElement>,
    ) -> AnyElement {
        Self::card(palette)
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

    fn retry_action(&self, palette: Palette, lang: Lang, cx: &mut Context<Self>) -> AnyElement {
        Button::primary("models-retry", palette)
            .size(ButtonSize::Sm)
            .icon(IconKind::Refresh)
            .label(tr(lang, Msg::Retry))
            .accessibility_id("models-retry")
            .on_click(cx.listener(Self::on_refresh_click))
            .into_any_element()
    }

    fn input_field(
        input: &Entity<InputState>,
        palette: Palette,
        accessibility_id: &'static str,
        label: &'static str,
        disabled: bool,
    ) -> InputField {
        InputField::new(input, palette)
            .disabled(disabled)
            .aria_label(label)
            .accessibility_id(accessibility_id)
    }

    fn editor_card(&self, palette: Palette, lang: Lang, cx: &mut Context<Self>) -> AnyElement {
        let Some(editor) = self.controller.editor() else {
            return div().into_any_element();
        };
        let busy = self.controller.is_busy();
        let title = if editor.id.is_some() {
            text(lang, ModelsTextKey::FormTitleEdit)
        } else {
            text(lang, ModelsTextKey::FormTitleAdd)
        };
        let name_label = text(lang, ModelsTextKey::NameLabel);
        let base_label = text(lang, ModelsTextKey::BaseUrlLabel);
        let env_label = text(lang, ModelsTextKey::ApiKeyEnvLabel);
        let models_label = text(lang, ModelsTextKey::ModelsLabel);
        let default_label = text(lang, ModelsTextKey::DefaultModelLabel);
        let enabled_label = text(lang, ModelsTextKey::EnabledLabel);
        let mut form = div()
            .v_flex()
            .w_full()
            .min_w_0()
            .gap(px(DSH_SPACE_12))
            .p(px(MODELS_CARD_PADDING))
            .child(
                apply_type(
                    div().text_color(color(palette.label.primary)),
                    DSH_TYPE_BASE_16_STRONG,
                )
                .child(title),
            );
        if let Some(input) = &self.name_input {
            form = form.child(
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
                        .child(name_label),
                    )
                    .child(Self::input_field(
                        input,
                        palette,
                        "models-provider-name",
                        name_label,
                        busy,
                    )),
            );
        }
        if let Some(input) = &self.base_url_input {
            form = form.child(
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
                        .child(base_label),
                    )
                    .child(Self::input_field(
                        input,
                        palette,
                        "models-provider-base-url",
                        base_label,
                        busy,
                    )),
            );
        }
        if let Some(input) = &self.api_key_env_input {
            form = form.child(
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
                        .child(env_label),
                    )
                    .child(Self::input_field(
                        input,
                        palette,
                        "models-provider-api-key-env",
                        env_label,
                        busy,
                    ))
                    .child(
                        apply_type(
                            div()
                                .whitespace_normal()
                                .text_color(color(palette.label.tertiary)),
                            DSH_TYPE_MICRO,
                        )
                        .child(text(lang, ModelsTextKey::ApiKeyEnvHelp)),
                    ),
            );
        }
        if let Some(input) = &self.models_input {
            form = form.child(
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
                        .child(models_label),
                    )
                    .child(Self::input_field(
                        input,
                        palette,
                        "models-provider-models",
                        models_label,
                        busy,
                    ))
                    .child(
                        apply_type(
                            div()
                                .whitespace_normal()
                                .text_color(color(palette.label.tertiary)),
                            DSH_TYPE_MICRO,
                        )
                        .child(text(lang, ModelsTextKey::ModelsHelp)),
                    ),
            );
        }
        if let Some(input) = &self.default_model_input {
            form = form.child(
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
                        .child(default_label),
                    )
                    .child(Self::input_field(
                        input,
                        palette,
                        "models-provider-default-model",
                        default_label,
                        busy,
                    )),
            );
        }
        form = form.child(
            div()
                .flex_row_dir(cx)
                .items_center()
                .flex_wrap()
                .gap(px(DSH_SPACE_8))
                .child(
                    Button::outline("models-provider-enabled", palette)
                        .size(ButtonSize::Sm)
                        .icon(if self.form_enabled {
                            IconKind::CircleCheck
                        } else {
                            IconKind::CircleX
                        })
                        .label(if self.form_enabled {
                            text(lang, ModelsTextKey::DisableAction)
                        } else {
                            text(lang, ModelsTextKey::EnableAction)
                        })
                        .aria_label(enabled_label)
                        .disabled(busy)
                        .accessibility_id("models-provider-enabled")
                        .on_click(cx.listener(Self::on_toggle_enabled_click)),
                ),
        );
        if let Some(problem) = self.controller.form_problem() {
            form = form.child(
                div()
                    .flex_row_dir(cx)
                    .items_center()
                    .gap(px(DSH_SPACE_8))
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
                        .child(form_problem_text(lang, problem)),
                    ),
            );
        }
        form = form.child(
            div()
                .flex_row_dir(cx)
                .items_center()
                .justify_end()
                .flex_wrap()
                .gap(px(DSH_SPACE_8))
                .child(
                    Button::outline("models-cancel-editor", palette)
                        .size(ButtonSize::Sm)
                        .label(tr(lang, Msg::Cancel))
                        .disabled(busy)
                        .accessibility_id("models-cancel-editor")
                        .on_click(cx.listener(Self::on_cancel_click)),
                )
                .child(
                    Button::primary("models-save-provider", palette)
                        .size(ButtonSize::Sm)
                        .icon(if busy {
                            IconKind::Spinner
                        } else {
                            IconKind::Check
                        })
                        .label(if busy {
                            text(lang, ModelsTextKey::Saving)
                        } else {
                            text(lang, ModelsTextKey::SaveProvider)
                        })
                        .disabled(busy)
                        .accessibility_id("models-save-provider")
                        .on_click(cx.listener(Self::on_save_click)),
                ),
        );
        Self::card(palette).child(form).into_any_element()
    }

    fn info_row(
        palette: Palette,
        label: &'static str,
        value: String,
        value_type: crate::dsh_tokens::DshTypeStyle,
    ) -> Div {
        div()
            .flex()
            .items_start()
            .w_full()
            .min_w_0()
            .gap(px(DSH_SPACE_8))
            .px(px(MODELS_CARD_PADDING))
            .py(px(DSH_SPACE_4))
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
                    value_type,
                )
                .child(value),
            )
    }

    fn credential_text(lang: Lang, item: &ModelProviderRecord) -> String {
        match item.api_key_env.as_deref() {
            Some(env) => format!(
                "{env} ({})",
                if item.credential_configured {
                    text(lang, ModelsTextKey::CredentialSet)
                } else {
                    text(lang, ModelsTextKey::CredentialUnset)
                }
            ),
            None => text(lang, ModelsTextKey::CredentialNone).to_owned(),
        }
    }

    fn provider_probe_view(
        &self,
        palette: Palette,
        lang: Lang,
        item: &ModelProviderRecord,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let result = self.controller.probe_result(&item.id)?;
        let content = match result {
            Ok(probe) => match probe.status {
                ModelProbeStatus::Ok => div()
                    .flex_row_dir(cx)
                    .items_center()
                    .flex_wrap()
                    .gap(px(DSH_SPACE_8))
                    .child(
                        Badge::new(palette, text(lang, ModelsTextKey::ProbeOk))
                            .tone(BadgeTone::Success)
                            .icon(IconKind::CircleCheck),
                    )
                    .child(
                        apply_type(
                            div().text_color(color(palette.label.tertiary)),
                            DSH_TYPE_MICRO,
                        )
                        .child(format!(
                            "{}: {} ms",
                            text(lang, ModelsTextKey::Latency),
                            probe.latency_ms
                        )),
                    ),
                ModelProbeStatus::Failed => div()
                    .v_flex()
                    .w_full()
                    .min_w_0()
                    .gap(px(DSH_SPACE_6))
                    .child(
                        Badge::new(palette, text(lang, ModelsTextKey::ProbeFailed))
                            .tone(BadgeTone::Danger)
                            .icon(IconKind::CircleX),
                    )
                    .child(
                        apply_type(
                            div()
                                .w_full()
                                .whitespace_normal()
                                .text_color(color(palette.label.secondary)),
                            DSH_TYPE_SMALL,
                        )
                        .child(probe_failure_text(lang, probe)),
                    ),
                ModelProbeStatus::Unsupported => div()
                    .v_flex()
                    .w_full()
                    .min_w_0()
                    .gap(px(DSH_SPACE_6))
                    .child(
                        Badge::new(palette, text(lang, ModelsTextKey::ProbeUnsupported))
                            .tone(BadgeTone::Outline),
                    )
                    .child(
                        apply_type(
                            div()
                                .w_full()
                                .whitespace_normal()
                                .text_color(color(palette.label.secondary)),
                            DSH_TYPE_SMALL,
                        )
                        .child(text(lang, ModelsTextKey::ProbeUnsupportedBody)),
                    ),
            },
            Err(error) => div()
                .v_flex()
                .w_full()
                .min_w_0()
                .gap(px(DSH_SPACE_6))
                .child(
                    Badge::new(palette, text(lang, ModelsTextKey::ProbeError))
                        .tone(BadgeTone::Danger)
                        .icon(IconKind::CircleAlert),
                )
                .child(
                    apply_type(
                        div()
                            .w_full()
                            .whitespace_normal()
                            .text_color(color(palette.label.secondary)),
                        DSH_TYPE_SMALL,
                    )
                    .child(error_text(lang, *error)),
                ),
        };
        Some(
            div()
                .w_full()
                .min_w_0()
                .px(px(MODELS_CARD_PADDING))
                .pb(px(DSH_SPACE_12))
                .child(content)
                .into_any_element(),
        )
    }

    fn provider_card(
        &self,
        palette: Palette,
        lang: Lang,
        item: &ModelProviderRecord,
        can_manage: bool,
        busy: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let default_badge = item.is_default.then(|| {
            Badge::new(palette, text(lang, ModelsTextKey::BadgeDefault)).tone(BadgeTone::Success)
        });
        let disabled_badge = (!item.enabled).then(|| {
            Badge::new(palette, text(lang, ModelsTextKey::BadgeDisabled)).tone(BadgeTone::Outline)
        });
        let credential_missing =
            (item.api_key_env.is_some() && !item.credential_configured).then(|| {
                Badge::new(palette, text(lang, ModelsTextKey::BadgeCredentialMissing))
                    .tone(BadgeTone::Warning)
            });
        let mut badges = div()
            .flex_row_dir(cx)
            .items_center()
            .flex_wrap()
            .gap(px(DSH_SPACE_6));
        if let Some(badge) = default_badge {
            badges = badges.child(badge);
        }
        if let Some(badge) = disabled_badge {
            badges = badges.child(badge);
        }
        if let Some(badge) = credential_missing {
            badges = badges.child(badge);
        }
        let kind_label = if item.kind == MODEL_PROVIDER_KIND_OPENAI_COMPATIBLE {
            "OpenAI-compatible".to_owned()
        } else {
            item.kind.clone()
        };
        let mut card = Self::card(palette)
            .id(format!("models-provider-card-{}", item.id))
            .child(
                div()
                    .flex_row_dir(cx)
                    .items_center()
                    .flex_wrap()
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
                                .min_w(px(120.0))
                                .whitespace_normal()
                                .text_color(color(palette.label.primary)),
                            DSH_TYPE_CONTROL_STRONG,
                        )
                        .child(item.name.clone()),
                    )
                    .child(badges),
            )
            .child(
                div()
                    .v_flex()
                    .w_full()
                    .min_w_0()
                    .py(px(DSH_SPACE_4))
                    .child(Self::info_row(
                        palette,
                        text(lang, ModelsTextKey::KindLabel),
                        kind_label,
                        DSH_TYPE_CONTROL,
                    ))
                    .child(Self::info_row(
                        palette,
                        text(lang, ModelsTextKey::ModelsLabel),
                        item.models.join(", "),
                        DSH_TYPE_CONTROL,
                    ))
                    .child(Self::info_row(
                        palette,
                        text(lang, ModelsTextKey::DefaultModelLabel),
                        item.default_model.clone(),
                        DSH_TYPE_CONTROL,
                    ))
                    .child(Self::info_row(
                        palette,
                        text(lang, ModelsTextKey::BaseUrlLabel),
                        item.base_url.clone(),
                        DSH_TYPE_CODE_SMALL,
                    ))
                    .child(Self::info_row(
                        palette,
                        text(lang, ModelsTextKey::CredentialLabel),
                        Self::credential_text(lang, item),
                        DSH_TYPE_CONTROL,
                    )),
            );
        if can_manage {
            let probing_this = matches!(
                self.controller.busy(),
                Some(ModelsAction::Probe(id)) if id == &item.id
            );
            let pending_delete = self.controller.pending_delete() == Some(item.id.as_str());
            let set_default_id = item.id.clone();
            let probe_id = item.id.clone();
            let edit_id = item.id.clone();
            let delete_id = item.id.clone();
            let cancel_delete_id = item.id.clone();
            let mut actions = div()
                .flex_row_dir(cx)
                .items_center()
                .flex_wrap()
                .justify_end()
                .gap(px(DSH_SPACE_8))
                .px(px(MODELS_CARD_PADDING))
                .pb(px(DSH_SPACE_10))
                .child(
                    Button::outline(format!("models-set-default-{}", item.id), palette)
                        .size(ButtonSize::Sm)
                        .icon(IconKind::Check)
                        .label(text(lang, ModelsTextKey::SetDefault))
                        .disabled(busy || item.is_default || !item.enabled)
                        .accessibility_id(format!("models-set-default-{}", item.id))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.on_set_default_click(set_default_id.clone(), cx);
                        })),
                )
                .child(
                    Button::outline(format!("models-probe-provider-{}", item.id), palette)
                        .size(ButtonSize::Sm)
                        .icon(if probing_this {
                            IconKind::Spinner
                        } else {
                            IconKind::Zap
                        })
                        .label(if probing_this {
                            text(lang, ModelsTextKey::Probing)
                        } else {
                            text(lang, ModelsTextKey::ProbeAction)
                        })
                        .disabled(busy)
                        .accessibility_id(format!("models-probe-provider-{}", item.id))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.on_probe_click(probe_id.clone(), cx);
                        })),
                )
                .child(
                    Button::outline(format!("models-edit-provider-{}", item.id), palette)
                        .size(ButtonSize::Sm)
                        .icon(IconKind::Pen)
                        .label(text(lang, ModelsTextKey::EditAction))
                        .disabled(busy)
                        .accessibility_id(format!("models-edit-provider-{}", item.id))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.on_edit_click(edit_id.clone(), cx);
                        })),
                );
            if pending_delete {
                let delete_button_id = item.id.clone();
                actions = actions
                    .child(
                        Button::danger(format!("models-confirm-delete-{}", item.id), palette)
                            .size(ButtonSize::Sm)
                            .icon(IconKind::Trash)
                            .label(text(lang, ModelsTextKey::ConfirmDelete))
                            .disabled(busy)
                            .accessibility_id(format!("models-confirm-delete-{}", item.id))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.on_delete_click(delete_button_id.clone(), cx);
                            })),
                    )
                    .child(
                        Button::ghost(format!("models-cancel-delete-{}", item.id), palette)
                            .size(ButtonSize::Sm)
                            .label(text(lang, ModelsTextKey::CancelDelete))
                            .disabled(busy)
                            .accessibility_id(format!("models-cancel-delete-{}", item.id))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.on_cancel_delete_click(cancel_delete_id.clone(), cx);
                            })),
                    );
            } else {
                actions = actions.child(
                    Button::danger(format!("models-delete-provider-{}", item.id), palette)
                        .size(ButtonSize::Sm)
                        .icon(IconKind::Trash)
                        .label(text(lang, ModelsTextKey::DeleteAction))
                        .disabled(busy)
                        .accessibility_id(format!("models-delete-provider-{}", item.id))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.on_delete_click(delete_id.clone(), cx);
                        })),
                );
            }
            card = card.child(div().w_full().min_w_0().child(actions));
        }
        if let Some(probe) = self.provider_probe_view(palette, lang, item, cx) {
            card = card.child(probe);
        }
        card.into_any_element()
    }

    fn effective_notice(
        &self,
        palette: Palette,
        lang: Lang,
        list: &ModelProviderList,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let value = match list.effective_source.as_str() {
            "registry" => list
                .effective_provider_id
                .as_deref()
                .and_then(|id| {
                    list.items
                        .iter()
                        .find(|item| item.id == id)
                        .map(|item| item.name.clone())
                })
                .unwrap_or_else(|| text(lang, ModelsTextKey::EffectiveRegistry).to_owned()),
            "environment" => text(lang, ModelsTextKey::EffectiveEnvironment).to_owned(),
            _ => text(lang, ModelsTextKey::EffectiveNone).to_owned(),
        };
        Self::card(palette)
            .id("models-effective-card")
            .px(px(MODELS_CARD_PADDING))
            .py(px(DSH_SPACE_10))
            .child(
                div()
                    .flex_row_dir(cx)
                    .items_center()
                    .flex_wrap()
                    .gap(px(DSH_SPACE_8))
                    .child(
                        Icon::new(IconKind::Info)
                            .size(14.0)
                            .color(color(palette.label.secondary)),
                    )
                    .child(
                        apply_type(
                            div().text_color(color(palette.label.secondary)),
                            DSH_TYPE_SMALL,
                        )
                        .child(text(lang, ModelsTextKey::CurrentEffective)),
                    )
                    .child(
                        apply_type(
                            div()
                                .min_w_0()
                                .whitespace_normal()
                                .text_color(color(palette.label.primary)),
                            DSH_TYPE_SMALL_STRONG,
                        )
                        .child(value),
                    ),
            )
            .into_any_element()
    }

    fn content(&self, palette: Palette, lang: Lang, cx: &mut Context<Self>) -> AnyElement {
        match self.controller.load() {
            ModelsLoad::Idle | ModelsLoad::Loading => Self::loading_view(palette, lang),
            ModelsLoad::Failed(error) => {
                let retry = self.retry_action(palette, lang, cx);
                if error.is_unauthenticated() {
                    Self::state_panel(
                        palette,
                        IconKind::User,
                        palette.label.secondary,
                        text(lang, ModelsTextKey::AuthRequiredTitle),
                        text(lang, ModelsTextKey::AuthRequiredBody).to_owned(),
                        Some(retry),
                    )
                } else {
                    Self::state_panel(
                        palette,
                        IconKind::CircleAlert,
                        palette.accessible.error,
                        text(lang, ModelsTextKey::ErrorTitle),
                        error_text(lang, error),
                        Some(retry),
                    )
                }
            }
            ModelsLoad::Ready => {
                let Some(list) = self.controller.list().cloned() else {
                    return Self::loading_view(palette, lang);
                };
                let mut stack = div()
                    .v_flex()
                    .w_full()
                    .min_w_0()
                    .gap(px(DSH_SPACE_16))
                    .child(self.effective_notice(palette, lang, &list, cx));
                if !list.can_manage {
                    stack = stack.child(Self::card(palette).id("models-permission-notice").child(
                        Self::notice_row(
                            palette,
                            IconKind::Info,
                            palette.accessible.warning,
                            text(lang, ModelsTextKey::PermissionNotice),
                            cx,
                        ),
                    ));
                }
                if let Some(error) = self.controller.action_error() {
                    stack = stack.child(Self::card(palette).id("models-action-error").child(
                        Self::notice_row(
                            palette,
                            IconKind::CircleAlert,
                            palette.accessible.error,
                            error_text(lang, error),
                            cx,
                        ),
                    ));
                }
                if self.controller.editor().is_some() {
                    stack = stack.child(self.editor_card(palette, lang, cx));
                }
                if list.items.is_empty() {
                    stack = stack.child(Self::state_panel(
                        palette,
                        IconKind::Cpu,
                        palette.label.secondary,
                        text(lang, ModelsTextKey::EmptyTitle),
                        text(lang, ModelsTextKey::EmptyBody).to_owned(),
                        None,
                    ));
                } else {
                    let can_manage = list.can_manage;
                    let busy = self.controller.is_busy();
                    let rows: Vec<AnyElement> = list
                        .items
                        .iter()
                        .map(|item| self.provider_card(palette, lang, item, can_manage, busy, cx))
                        .collect();
                    stack = stack.child(
                        div()
                            .v_flex()
                            .w_full()
                            .min_w_0()
                            .gap(px(DSH_SPACE_12))
                            .children(rows),
                    );
                }
                stack
                    .child(
                        div()
                            .flex_row_dir(cx)
                            .items_start()
                            .w_full()
                            .min_w_0()
                            .gap(px(DSH_SPACE_8))
                            .child(
                                Icon::new(IconKind::Info)
                                    .size(14.0)
                                    .color(color(palette.label.tertiary)),
                            )
                            .child(
                                apply_type(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .whitespace_normal()
                                        .text_color(color(palette.label.tertiary)),
                                    DSH_TYPE_SMALL,
                                )
                                .child(text(lang, ModelsTextKey::ScopeNote)),
                            ),
                    )
                    .into_any_element()
            }
        }
    }
}

impl Render for ModelsPage {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.ensure_loaded(cx);
        self.ensure_inputs(window, cx);
        self.sync_editor_inputs(window, cx);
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
                    .child(self.header(palette, lang, cx))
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
        ClientError, ModelProbeResult, ModelProbeStatus, ModelProviderInput, ModelProviderList,
        ModelProviderRecord, TransportErrorKind,
    };

    // 不 `use super::*`：gpui-kit 的 glob 会在测试构建中带入同名 `test` 宏并导致递归。
    use super::{
        ModelsActionOutcome, ModelsController, ModelsError, ModelsErrorKind, ModelsEvent,
        ModelsFuture, ModelsLoad, ModelsPage, ModelsSource, ModelsTextKey, ProviderFormProblem,
        build_provider_input, error_text, form_problem_text, probe_failure_text, text,
    };
    use crate::dsh_theme::dsh_theme_for;
    use crate::i18n::Lang;
    use crate::theme::ThemeName;

    struct FakeState {
        list: Result<ModelProviderList, ClientError>,
        create: Result<ModelProviderRecord, ClientError>,
        update: Result<ModelProviderRecord, ClientError>,
        delete: Result<(), ClientError>,
        set_default: Result<ModelProviderRecord, ClientError>,
        probe: Result<ModelProbeResult, ClientError>,
        calls: Vec<String>,
    }

    struct FakeSource {
        state: Mutex<FakeState>,
    }

    impl FakeSource {
        fn new(list: Result<ModelProviderList, ClientError>) -> Arc<Self> {
            let record = record("prov_1", false, true);
            Arc::new(Self {
                state: Mutex::new(FakeState {
                    list,
                    create: Ok(record.clone()),
                    update: Ok(record.clone()),
                    delete: Ok(()),
                    set_default: Ok(record),
                    probe: Ok(ok_probe()),
                    calls: Vec::new(),
                }),
            })
        }

        fn calls(&self) -> Vec<String> {
            self.state.lock().expect("fake state").calls.clone()
        }
    }

    impl ModelsSource for FakeSource {
        fn get_providers(&self) -> ModelsFuture<'_, Result<ModelProviderList, ClientError>> {
            Box::pin(async move {
                let mut state = self.state.lock().expect("fake state");
                state.calls.push("get_providers".to_owned());
                state.list.clone()
            })
        }

        fn create_provider(
            &self,
            _input: ModelProviderInput,
        ) -> ModelsFuture<'_, Result<ModelProviderRecord, ClientError>> {
            Box::pin(async move {
                let mut state = self.state.lock().expect("fake state");
                state.calls.push("create_provider".to_owned());
                state.create.clone()
            })
        }

        fn update_provider(
            &self,
            id: String,
            _input: ModelProviderInput,
        ) -> ModelsFuture<'_, Result<ModelProviderRecord, ClientError>> {
            Box::pin(async move {
                let mut state = self.state.lock().expect("fake state");
                state.calls.push(format!("update_provider:{id}"));
                state.update.clone()
            })
        }

        fn delete_provider(&self, id: String) -> ModelsFuture<'_, Result<(), ClientError>> {
            Box::pin(async move {
                let mut state = self.state.lock().expect("fake state");
                state.calls.push(format!("delete_provider:{id}"));
                state.delete.clone()
            })
        }

        fn set_default_provider(
            &self,
            id: String,
        ) -> ModelsFuture<'_, Result<ModelProviderRecord, ClientError>> {
            Box::pin(async move {
                let mut state = self.state.lock().expect("fake state");
                state.calls.push(format!("set_default_provider:{id}"));
                state.set_default.clone()
            })
        }

        fn probe_provider(
            &self,
            id: String,
        ) -> ModelsFuture<'_, Result<ModelProbeResult, ClientError>> {
            Box::pin(async move {
                let mut state = self.state.lock().expect("fake state");
                state.calls.push(format!("probe_provider:{id}"));
                state.probe.clone()
            })
        }
    }

    fn record(id: &str, is_default: bool, enabled: bool) -> ModelProviderRecord {
        ModelProviderRecord {
            id: id.to_owned(),
            name: format!("Provider {id}"),
            kind: "openai_compatible".to_owned(),
            base_url: "http://127.0.0.1:9/v1".to_owned(),
            api_key_env: Some("TEST_PROVIDER_KEY".to_owned()),
            credential_configured: false,
            models: vec!["m1".to_owned(), "m2".to_owned()],
            default_model: "m1".to_owned(),
            enabled,
            is_default,
            created_at: 1,
            updated_at: 1,
        }
    }

    fn list(can_manage: bool, source: &str, items: Vec<ModelProviderRecord>) -> ModelProviderList {
        ModelProviderList {
            can_manage,
            effective_source: source.to_owned(),
            effective_provider_id: (source == "registry")
                .then(|| {
                    items
                        .iter()
                        .find(|item| item.is_default)
                        .map(|item| item.id.clone())
                })
                .flatten(),
            legacy_provider: None,
            items,
        }
    }

    fn ok_probe() -> ModelProbeResult {
        ModelProbeResult {
            status: ModelProbeStatus::Ok,
            code: "ok".to_owned(),
            retryable: false,
            http_status: None,
            latency_ms: 37,
            model: Some("m1".to_owned()),
        }
    }

    fn failed_probe() -> ModelProbeResult {
        ModelProbeResult {
            status: ModelProbeStatus::Failed,
            code: "upstream_unauthorized".to_owned(),
            retryable: false,
            http_status: Some(401),
            latency_ms: 12,
            model: Some("m1".to_owned()),
        }
    }

    fn provider_input() -> ModelProviderInput {
        ModelProviderInput::new("Provider", "http://127.0.0.1:9/v1", vec!["m1".to_owned()])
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

    fn load_result(source: &Arc<FakeSource>) -> Result<ModelProviderList, ModelsError> {
        block_on(source.get_providers()).map_err(|error| ModelsError::from_client(&error))
    }

    fn ready_controller(source: &Arc<FakeSource>) -> ModelsController {
        let mut controller = ModelsController::new(source.clone());
        let epoch = controller.begin_load().expect("idle controller loads");
        assert_eq!(controller.load(), ModelsLoad::Loading);
        let result = load_result(source);
        assert!(controller.apply_load(epoch, result).is_none());
        assert_eq!(controller.load(), ModelsLoad::Ready);
        controller
    }

    #[test]
    fn load_is_single_flight_stale_safe_and_reports_unauthenticated() {
        let source = FakeSource::new(Ok(list(
            true,
            "registry",
            vec![record("prov_1", true, true)],
        )));
        let mut controller = ModelsController::new(source.clone());
        assert_eq!(controller.load(), ModelsLoad::Idle);
        assert!(controller.list().is_none());
        assert!(!controller.can_manage());

        let first = controller.begin_load().expect("first load");
        assert!(
            controller.begin_load().is_none(),
            "loading is single flight"
        );
        let result = load_result(&source);
        assert!(controller.apply_load(first, result).is_none());
        assert_eq!(controller.load(), ModelsLoad::Ready);
        assert!(controller.can_manage());
        let snapshot = controller.list().expect("list");
        assert_eq!(snapshot.effective_provider_id.as_deref(), Some("prov_1"));
        assert!(snapshot.items[0].is_default);

        let second = controller.begin_load().expect("refresh starts");
        // 旧 epoch 的结果必须被忽略（此时仍为 Loading）。
        assert!(
            controller
                .apply_load(first, Ok(list(true, "registry", vec![])))
                .is_none()
        );
        assert_eq!(controller.load(), ModelsLoad::Loading);
        source.state.lock().expect("fake state").list = Err(ClientError::HttpStatus {
            status: 403,
            code: None,
            message: Some("server text".to_owned()),
        });
        let result = load_result(&source);
        assert!(controller.apply_load(second, result).is_none());
        assert!(matches!(
            controller.load(),
            ModelsLoad::Failed(ModelsError {
                kind: ModelsErrorKind::Forbidden,
                status: Some(403)
            })
        ));
        assert!(controller.list().is_none());

        // 401 读取会清空列表并返回事件。
        let source = FakeSource::new(Err(ClientError::Unauthenticated(
            "session expired".to_owned(),
        )));
        let mut controller = ModelsController::new(source.clone());
        let epoch = controller.begin_load().expect("load");
        assert_eq!(
            controller.apply_load(epoch, load_result(&source)),
            Some(ModelsEvent::Unauthenticated)
        );
        assert!(controller.list().is_none());
        assert!(matches!(
            controller.load(),
            ModelsLoad::Failed(ModelsError {
                kind: ModelsErrorKind::Unauthenticated,
                ..
            })
        ));
    }

    #[test]
    fn read_only_users_cannot_open_editors_or_start_actions() {
        let source = FakeSource::new(Ok(list(
            false,
            "environment",
            vec![record("prov_1", false, true)],
        )));
        let mut controller = ready_controller(&source);
        let calls_before = source.calls();
        assert!(!controller.can_manage());
        assert!(!controller.open_create());
        assert!(!controller.open_edit("prov_1"));
        assert!(controller.editor().is_none());
        assert!(controller.begin_save(provider_input()).is_none());
        assert!(!controller.request_delete("prov_1"));
        assert!(controller.begin_delete("prov_1").is_none());
        assert!(controller.begin_set_default("prov_1").is_none());
        assert!(controller.begin_probe("prov_1").is_none());
        assert!(!controller.cancel_delete("prov_1"));
        assert!(controller.busy().is_none());
        assert_eq!(
            source.calls(),
            calls_before,
            "read-only rejected actions must not reach the client"
        );
    }

    #[test]
    fn save_update_default_delete_are_single_flight_and_request_reload() {
        let source = FakeSource::new(Ok(list(
            true,
            "registry",
            vec![record("prov_1", true, true), record("prov_2", false, true)],
        )));
        let mut controller = ready_controller(&source);
        assert_eq!(block_on(source.get_providers()).unwrap().items.len(), 2);

        assert!(controller.open_create());
        let epoch = controller
            .begin_save(provider_input())
            .expect("save starts");
        assert!(controller.is_busy());
        assert!(!controller.open_create(), "no second editor while busy");
        assert!(controller.begin_save(provider_input()).is_none());
        assert!(controller.begin_load().is_none());
        let effect = controller.apply_action(epoch, Ok(ModelsActionOutcome::Saved));
        assert!(effect.event.is_none());
        assert!(effect.reload);
        assert!(!controller.is_busy());
        assert!(controller.editor().is_none());
        assert!(controller.action_error().is_none());

        assert!(controller.open_edit("prov_1"));
        let epoch = controller
            .begin_save(provider_input())
            .expect("update starts");
        assert!(matches!(
            controller.busy(),
            Some(super::ModelsAction::Update(id)) if id == "prov_1"
        ));
        assert!(controller.probe_result("prov_1").is_none());
        let effect = controller.apply_action(epoch, Ok(ModelsActionOutcome::Saved));
        assert!(effect.reload && effect.event.is_none());
        assert!(controller.editor().is_none());

        let epoch = controller
            .begin_set_default("prov_2")
            .expect("set default starts");
        assert!(controller.begin_probe("prov_1").is_none(), "single action");
        let effect = controller.apply_action(epoch, Ok(ModelsActionOutcome::Saved));
        assert!(effect.reload);
        assert!(!controller.is_busy());

        assert!(controller.request_delete("prov_1"));
        assert_eq!(controller.pending_delete(), Some("prov_1"));
        assert!(controller.cancel_delete("prov_1"));
        assert!(controller.pending_delete().is_none());
        assert!(controller.begin_delete("prov_1").is_none());
        assert!(controller.request_delete("prov_1"));
        let epoch = controller.begin_delete("prov_1").expect("delete starts");
        assert!(controller.pending_delete().is_none());
        let effect = controller.apply_action(epoch, Ok(ModelsActionOutcome::Deleted));
        assert!(effect.reload);
        assert!(!controller.is_busy());

        // 不存在的记录不能打开编辑/删除/设默认/探活。
        assert!(!controller.open_edit("prov_missing"));
        assert!(!controller.request_delete("prov_missing"));
        assert!(controller.begin_set_default("prov_missing").is_none());
        assert!(controller.begin_probe("prov_missing").is_none());
    }

    #[test]
    fn probe_results_errors_and_session_expiry_are_isolated() {
        let source = FakeSource::new(Ok(list(
            true,
            "registry",
            vec![record("prov_1", true, true), record("prov_2", false, true)],
        )));
        let mut controller = ready_controller(&source);

        let epoch = controller.begin_probe("prov_1").expect("probe starts");
        assert!(matches!(
            controller.busy(),
            Some(super::ModelsAction::Probe(id)) if id == "prov_1"
        ));
        let effect = controller.apply_action(epoch, Ok(ModelsActionOutcome::Probed(ok_probe())));
        assert!(!effect.reload);
        assert!(controller.action_error().is_none());
        assert!(matches!(
            controller.probe_result("prov_1"),
            Some(Ok(result)) if result.status == ModelProbeStatus::Ok
        ));

        let epoch = controller.begin_probe("prov_1").expect("probe restarts");
        assert!(
            controller.probe_result("prov_1").is_none(),
            "old result cleared"
        );
        let effect =
            controller.apply_action(epoch, Ok(ModelsActionOutcome::Probed(failed_probe())));
        assert!(!effect.reload);
        assert!(matches!(
            controller.probe_result("prov_1"),
            Some(Ok(result)) if result.status == ModelProbeStatus::Failed
        ));

        let epoch = controller.begin_probe("prov_2").expect("probe starts");
        let effect = controller.apply_action(
            epoch,
            Err(ModelsError {
                kind: ModelsErrorKind::Conflict,
                status: Some(409),
            }),
        );
        assert!(!effect.reload);
        assert!(controller.action_error().is_none());
        assert!(matches!(
            controller.probe_result("prov_2"),
            Some(Err(ModelsError {
                kind: ModelsErrorKind::Conflict,
                status: Some(409)
            }))
        ));

        // 非探活动作错误保存在 action_error，并保留列表。
        let epoch = controller
            .begin_set_default("prov_2")
            .expect("default starts");
        let effect = controller.apply_action(
            epoch,
            Err(ModelsError {
                kind: ModelsErrorKind::Conflict,
                status: Some(409),
            }),
        );
        assert!(!effect.reload);
        assert_eq!(
            controller.action_error(),
            Some(ModelsError {
                kind: ModelsErrorKind::Conflict,
                status: Some(409),
            })
        );
        assert!(controller.list().is_some());
        assert!(!controller.is_busy());

        // 401 清空列表、编辑器与探活结果，并发事件。
        assert!(controller.open_edit("prov_2"));
        let epoch = controller
            .begin_save(provider_input())
            .expect("save starts");
        let effect = controller.apply_action(
            epoch,
            Err(ModelsError {
                kind: ModelsErrorKind::Unauthenticated,
                status: None,
            }),
        );
        assert_eq!(effect.event, Some(ModelsEvent::Unauthenticated));
        assert!(!effect.reload);
        assert!(controller.list().is_none());
        assert!(controller.editor().is_none());
        assert!(controller.probe_result("prov_1").is_none());
        assert!(!controller.is_busy());
    }

    #[test]
    fn provider_form_validation_and_input_building_are_safe() {
        let input = build_provider_input(
            "  Provider  ",
            " http://127.0.0.1:8080/v1 ",
            " TEST_PROVIDER_KEY ",
            "m1, m2\n m1, ",
            " m2 ",
            true,
        )
        .expect("valid form");
        assert_eq!(input.name, "Provider");
        assert_eq!(input.kind, "openai_compatible");
        assert_eq!(input.base_url, "http://127.0.0.1:8080/v1");
        assert_eq!(input.api_key_env.as_deref(), Some("TEST_PROVIDER_KEY"));
        assert_eq!(input.models, vec!["m1", "m2"]);
        assert_eq!(input.default_model.as_deref(), Some("m2"));
        assert!(input.enabled);

        let no_default = build_provider_input("P", "https://example.test/v1", "", "m1", "", false)
            .expect("keyless form");
        assert_eq!(no_default.api_key_env, None);
        assert_eq!(no_default.default_model, None);
        assert!(!no_default.enabled);

        assert_eq!(
            build_provider_input("", "http://127.0.0.1/v1", "", "m", "", true),
            Err(ProviderFormProblem::NameRequired)
        );
        assert_eq!(
            build_provider_input(&"n".repeat(101), "http://127.0.0.1/v1", "", "m", "", true),
            Err(ProviderFormProblem::NameTooLong)
        );
        for base_url in [
            "",
            "ftp://example.test/v1",
            "https://user:password@example.test/v1",
            "https://example.test/v1?api_key=x",
            "https://example.test/v1#frag",
        ] {
            assert_eq!(
                build_provider_input("P", base_url, "", "m", "", true),
                Err(ProviderFormProblem::BaseUrlInvalid),
                "{base_url}"
            );
        }
        for env in [
            "sk-live-secret-0123456789",
            "lowercase",
            "1START",
            "HAS-DASH",
            "HAS SPACE",
        ] {
            assert_eq!(
                build_provider_input("P", "http://127.0.0.1/v1", env, "m", "", true),
                Err(ProviderFormProblem::ApiKeyEnvInvalid),
                "{env}"
            );
        }
        assert_eq!(
            build_provider_input("P", "http://127.0.0.1/v1", "", " , \n", "", true),
            Err(ProviderFormProblem::ModelsInvalid)
        );
        let too_many = (0..33)
            .map(|index| format!("m{index}"))
            .collect::<Vec<_>>()
            .join(", ");
        assert_eq!(
            build_provider_input("P", "http://127.0.0.1/v1", "", &too_many, "", true),
            Err(ProviderFormProblem::ModelsInvalid)
        );
        let long_model = "m".repeat(201);
        assert_eq!(
            build_provider_input("P", "http://127.0.0.1/v1", "", &long_model, "", true),
            Err(ProviderFormProblem::ModelsInvalid)
        );
        assert_eq!(
            build_provider_input("P", "http://127.0.0.1/v1", "", "m1,m2", "not-listed", true),
            Err(ProviderFormProblem::DefaultModelInvalid)
        );
    }

    #[test]
    fn all_local_text_has_three_languages_and_error_mapping_is_stable() {
        for key in ModelsTextKey::ALL {
            for lang in Lang::ALL {
                let value = text(*lang, *key);
                assert!(
                    !value.trim().is_empty() && value != "—",
                    "{key:?} is missing text for {lang:?}"
                );
            }
        }
        for problem in [
            ProviderFormProblem::NameRequired,
            ProviderFormProblem::NameTooLong,
            ProviderFormProblem::BaseUrlInvalid,
            ProviderFormProblem::ApiKeyEnvInvalid,
            ProviderFormProblem::ModelsInvalid,
            ProviderFormProblem::DefaultModelInvalid,
        ] {
            for lang in Lang::ALL {
                assert!(!form_problem_text(*lang, problem).trim().is_empty());
            }
        }

        let cases = [
            (
                ClientError::HttpStatus {
                    status: 403,
                    code: None,
                    message: Some("secret server text".to_owned()),
                },
                ModelsErrorKind::Forbidden,
                Some(403),
            ),
            (
                ClientError::HttpStatus {
                    status: 409,
                    code: None,
                    message: None,
                },
                ModelsErrorKind::Conflict,
                Some(409),
            ),
            (
                ClientError::HttpStatus {
                    status: 400,
                    code: None,
                    message: None,
                },
                ModelsErrorKind::Validation,
                Some(400),
            ),
            (
                ClientError::HttpStatus {
                    status: 429,
                    code: None,
                    message: None,
                },
                ModelsErrorKind::RateLimited,
                Some(429),
            ),
            (
                ClientError::HttpStatus {
                    status: 503,
                    code: Some("model_provider_store_unavailable".to_owned()),
                    message: None,
                },
                ModelsErrorKind::ProviderUnavailable,
                Some(503),
            ),
            (
                ClientError::Transport {
                    kind: TransportErrorKind::Timeout,
                    message: "secret".to_owned(),
                },
                ModelsErrorKind::Timeout,
                None,
            ),
            (
                ClientError::Transport {
                    kind: TransportErrorKind::Connect,
                    message: "secret".to_owned(),
                },
                ModelsErrorKind::Network,
                None,
            ),
            (
                ClientError::InvalidResponse("secret".to_owned()),
                ModelsErrorKind::InvalidResponse,
                None,
            ),
            (
                ClientError::Unsupported("secret".to_owned()),
                ModelsErrorKind::Unsupported,
                None,
            ),
        ];
        for (error, kind, status) in cases {
            let classified = ModelsError::from_client(&error);
            assert_eq!(classified.kind, kind);
            assert_eq!(classified.status, status);
            let rendered = error_text(Lang::EnUs, classified);
            assert!(
                !rendered.contains("secret"),
                "server text leaked: {rendered}"
            );
        }
        assert!(
            error_text(
                Lang::EnUs,
                ModelsError {
                    kind: ModelsErrorKind::Conflict,
                    status: Some(409),
                }
            )
            .contains("HTTP 409")
        );

        let mut failed = failed_probe();
        failed.code = "upstream_unauthorized".to_owned();
        assert_eq!(
            probe_failure_text(Lang::EnUs, &failed),
            text(Lang::EnUs, ModelsTextKey::ProbeFailureAuth)
        );
        failed.code = "credential_unavailable".to_owned();
        assert_eq!(
            probe_failure_text(Lang::EnUs, &failed),
            text(Lang::EnUs, ModelsTextKey::ProbeFailureCredential)
        );
        failed.code = "upstream_status".to_owned();
        failed.http_status = Some(418);
        assert!(probe_failure_text(Lang::EnUs, &failed).contains("(HTTP 418)"));
    }

    #[test]
    fn page_constructors_setters_and_getters_work_without_rendering() {
        let source = FakeSource::new(Ok(list(true, "environment", vec![])));
        let dynamic: Arc<dyn ModelsSource> = source.clone();
        let mut page = ModelsPage::with_source(dynamic, ThemeName::ChironLight, Lang::EnUs);
        assert_eq!(page.controller().load(), ModelsLoad::Idle);
        assert_eq!(page.theme_name(), ThemeName::ChironLight);
        assert_eq!(page.dsh_theme(), dsh_theme_for(ThemeName::ChironLight));
        assert_eq!(page.lang(), Lang::EnUs);
        assert!(!page.set_lang(Lang::EnUs));
        assert!(page.set_lang(Lang::Ar));
        assert!(page.lang().is_rtl());
        assert!(!page.set_theme(ThemeName::ChironLight));
        assert!(page.set_theme(ThemeName::ChironDark));
        assert_eq!(page.dsh_theme(), dsh_theme_for(ThemeName::ChironDark));
    }
}
