//! DSH 风格的 Market 页面（自包含 GPUI 实体 + 无窗口状态控制器）。
//!
//! 本页是 Market 的第一个真实切片：
//!
//! - 目录来自真实 `ChironClient::list_market_catalog()`（`GET /v1/market/catalog`），即网关
//!   读取的**部署级本地 Market JSON 索引**；搜索 / kind 筛选 / 分页都由网关完成；
//! - 未配置索引、索引文件不可用、索引无效（严格 schema / checksum / 超限校验失败）、401、
//!   403、400、404、409、500 都展示真实的分类错误与重试，不伪造空目录或成功；
//! - 详情对话框展示网关返回的安全元数据与指令文本；指令永远是纯文本，不执行、不渲染为
//!   HTML，也不渲染为链接；
//! - 只有网关标记为 `installable` 的条目才显示安装动作；真实调用
//!   `ChironClient::install_market_skill()`（`POST /v1/market/items/{id}/install`），把
//!   校验通过的纯数据指令写进**当前认证用户**的 Skills（初始停用）。安装成功 / 失败均来自
//!   真实响应，重名 409 不覆盖；不会假报安装成功。
//! - 安装成功会发出 [`MarketEvent::SkillsChanged`]；宿主应使已缓存的 Skills 页失效，并在
//!   下次显示时重新读取真实 `/v1/skills`，避免把安装前的旧列表继续展示给用户。
//! - **未实现**：远程 HTTP 索引 / 来源管理、插件 / Agent / 代码安装、下载 / 升级 / 卸载、
//!   信任签名与管理后台。页面明确写明这些限制，不提供相应按钮。
//!
//! 使用页面内 `zh-CN` / `en-US` / `ar` 文案表、`DshPalette` / `dsh_tokens`、共享
//! DSH 组件与图标；行方向使用 `flex_row_dir`，RTL 文案右对齐。不引用 `AppShell` 私有状态，
//! 桌面与 wasm 共用。
//!
//! # Shell 接入
//!
//! ```ignore
//! let market = cx.new(|_| MarketPage::new(client.clone(), theme_name, lang));
//! let _sub = cx.subscribe(&market, |_shell: &mut AppShell, _page, event: &MarketEvent, cx| {
//!     if matches!(event, MarketEvent::Unauthenticated) {
//!         // 收起认证 UI / 切到登录流程；页面本身不内嵌登录表单。
//!     }
//!     cx.notify();
//! });
//! // 渲染：.child(market.clone())
//! // 主题 / 语言变化：
//! market.update(cx, |page, cx| {
//!     let mut changed = page.set_theme(theme_name);
//!     changed |= page.set_lang(lang);
//!     if changed { cx.notify(); }
//! });
//! ```
//!
//! 首次渲染自动加载一次（幂等），搜索 / 筛选由用户动作触发；`refresh` 可强制重新读取。

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use chiron_client::{
    ChironClient, ClientError, MARKET_SEARCH_MAX_CHARS, MarketEntry, MarketKind,
    MarketPage as MarketCatalogPage, MarketQuery, Skill,
};
use gpui_kit::base::{LogicalStyledExt as _, StyledExt as _};
use gpui_kit::component::input::{InputEvent, InputState};
use gpui_kit::prelude::{
    FluentBuilder as _, InteractiveElement as _, StatefulInteractiveElement as _,
};
use gpui_kit::*;

use crate::components::{
    Badge, BadgeTone, Button, ButtonSize, IconButton, InputField, Modal, apply_type, color,
};
use crate::dsh_theme::{DshPalette, DshTheme, dsh_theme_for};
use crate::dsh_tokens::{
    DSH_HAIRLINE_WIDTH, DSH_RADIUS_LG, DSH_RADIUS_MD, DSH_RADIUS_XL, DSH_SPACE_2, DSH_SPACE_4,
    DSH_SPACE_6, DSH_SPACE_8, DSH_SPACE_10, DSH_SPACE_12, DSH_SPACE_16, DSH_SPACE_24, DSH_SPACE_32,
    DSH_TYPE_CODE_SMALL, DSH_TYPE_CONTROL, DSH_TYPE_CONTROL_STRONG, DSH_TYPE_MICRO, DSH_TYPE_SMALL,
    DSH_TYPE_TITLE_L,
};
use crate::i18n::{Lang, Msg, tr};
use crate::icons::{Icon, IconKind};
use crate::theme::ThemeName;

/// 列表每页条数（与网关默认值一致）。
pub const MARKET_PAGE_LIMIT: u32 = 20;
/// 内容列最大宽度（DSH 页面容器 960px）。
const MARKET_CONTENT_WIDTH: f32 = 960.0;
/// 行首图标容器边长。
const MARKET_ICON_BOX: f32 = 48.0;
/// 详情对话框最大宽度。
const MARKET_DETAIL_WIDTH: f32 = 560.0;

// ---------------------------------------------------------------------------
// 数据源
// ---------------------------------------------------------------------------

/// 页面数据源 future。
#[cfg(not(target_arch = "wasm32"))]
pub type MarketFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;
/// 页面数据源 future（wasm 版本，不要求 `Send`）。
#[cfg(target_arch = "wasm32")]
pub type MarketFuture<'a, T> = Pin<Box<dyn Future<Output = T> + 'a>>;

/// Market 页面需要的最小数据源抽象。
///
/// 失败由调用方显式映射为错误态；实现不得把失败变成空目录或成功。安装默认返回
/// [`ClientError::Unsupported`]，因此没有安装能力的宿主不会得到“假安装”。
pub trait MarketSource: Send + Sync {
    /// 拉取一页目录（`GET /v1/market/catalog`）。
    fn list_catalog(
        &self,
        query: MarketQuery,
    ) -> MarketFuture<'_, Result<MarketCatalogPage, ClientError>>;

    /// 安装一个纯数据技能（`POST /v1/market/items/{id}/install`）。
    fn install_skill(&self, id: String) -> MarketFuture<'_, Result<Skill, ClientError>> {
        let _ = id;
        Box::pin(async {
            Err(ClientError::Unsupported(
                "market installation is not supported by this source".to_owned(),
            ))
        })
    }
}

/// 包装真实 [`ChironClient`] 的 Market 数据源。
pub struct ClientMarketSource {
    client: Arc<dyn ChironClient>,
}

impl ClientMarketSource {
    /// 用真实客户端创建数据源；不读取环境变量、不选择索引路径。
    pub fn new(client: Arc<dyn ChironClient>) -> Self {
        Self { client }
    }

    /// 底层客户端。
    pub fn client(&self) -> &Arc<dyn ChironClient> {
        &self.client
    }
}

impl MarketSource for ClientMarketSource {
    fn list_catalog(
        &self,
        query: MarketQuery,
    ) -> MarketFuture<'_, Result<MarketCatalogPage, ClientError>> {
        let client = self.client.clone();
        Box::pin(async move { client.list_market_catalog(&query).await })
    }

    fn install_skill(&self, id: String) -> MarketFuture<'_, Result<Skill, ClientError>> {
        let client = self.client.clone();
        Box::pin(async move { client.install_market_skill(&id).await })
    }
}

// ---------------------------------------------------------------------------
// 失败分类
// ---------------------------------------------------------------------------

/// 页面可展示的真实失败类别。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MarketFailure {
    /// 401 / 本地未认证。
    Unauthenticated,
    /// 403，缺少读取或安装权限。
    Forbidden,
    /// 503 `market_not_configured`：部署没有配置索引。
    NotConfigured,
    /// 503 `market_index_unavailable`：配置了索引但文件不存在 / 不可读。
    IndexUnavailable,
    /// 422 `market_index_invalid`：索引 JSON / schema / 字段 / 大小 / checksum 校验失败。
    IndexInvalid,
    /// 400：查询参数非法，或安装内容被 Skills 校验拒绝。
    InvalidRequest,
    /// 404：条目不在当前索引中。
    NotFound,
    /// 409：同名技能冲突。
    Conflict,
    /// 400 `not_installable`：目录展示条目不可安装。
    NotInstallable,
    /// 当前客户端不支持。
    Unsupported,
    /// 5xx：网关 / 存储内部错误。
    Storage,
    /// 传输错误 / 超时。
    Network,
    /// 其它无法归类的错误。
    Other,
}

impl MarketFailure {
    /// 把真实客户端错误映射为页面错误类别；不保留服务端自由文本。
    pub fn from_client_error(error: &ClientError) -> Self {
        match error {
            ClientError::Unauthenticated(_) => Self::Unauthenticated,
            ClientError::HttpStatus { status, code, .. } => match *status {
                400 if code.as_deref() == Some("not_installable") => Self::NotInstallable,
                400 => Self::InvalidRequest,
                401 => Self::Unauthenticated,
                403 => Self::Forbidden,
                404 => Self::NotFound,
                409 => Self::Conflict,
                422 => Self::IndexInvalid,
                503 if code.as_deref() == Some("market_not_configured") => Self::NotConfigured,
                503 if code.as_deref() == Some("market_index_unavailable") => {
                    Self::IndexUnavailable
                }
                500..=599 => Self::Storage,
                _ => Self::Other,
            },
            ClientError::Unsupported(_) => Self::Unsupported,
            ClientError::Transport { .. } => Self::Network,
            ClientError::Config(_)
            | ClientError::ResponseTooLarge { .. }
            | ClientError::InvalidResponse(_) => Self::Other,
        }
    }

    /// 是否表示会话已不可用。
    pub fn is_unauthenticated(self) -> bool {
        self == Self::Unauthenticated
    }
}

impl From<&ClientError> for MarketFailure {
    fn from(error: &ClientError) -> Self {
        Self::from_client_error(error)
    }
}

// ---------------------------------------------------------------------------
// 状态与控制器
// ---------------------------------------------------------------------------

/// 第一页的加载阶段。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MarketLoad {
    /// 尚未加载。
    #[default]
    Idle,
    /// 正在加载第一页；旧条目已清空，避免展示过期目录。
    Loading,
    /// 已取得真实目录（空 / 非空都算成功）。
    Ready,
    /// 第一页加载失败（含未配置与索引损坏）。
    Failed(MarketFailure),
}

/// 页面发往宿主的事件。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MarketEvent {
    /// 目录读取或安装收到 401；Shell 应切到登录流程。
    Unauthenticated,
    /// 一个纯数据技能已真实安装到当前用户的 Skills；宿主应使已缓存的 Skills 页失效。
    ///
    /// 宿主不需要在此事件内立即发网络请求；更推荐标记缓存失效，并在 Skills 页下次激活时
    /// 调用其 `refresh`，避免隐藏页请求或在 render 中循环刷新。
    SkillsChanged,
}

/// 真实落库结果是否应通知宿主刷新 Skills 缓存；失败 / 401 / 过期响应不会改变已安装记录。
fn skills_changed_event(
    previous_skill_id: Option<&str>,
    current_skill_id: Option<&str>,
) -> Option<MarketEvent> {
    (previous_skill_id != current_skill_id).then_some(MarketEvent::SkillsChanged)
}

/// 无 GPUI 依赖的 Market 状态机。
///
/// 所有异步结果都带 generation / epoch；过期响应被忽略。目录第一页与加载更多均从真实
/// 数据源取得，搜索 / kind 过滤由服务端执行。
pub struct MarketController {
    source: Arc<dyn MarketSource>,
    phase: MarketLoad,
    items: Vec<MarketEntry>,
    total: u64,
    loading_more: bool,
    load_more_error: Option<MarketFailure>,
    generation: u64,
    kind: Option<MarketKind>,
    search: String,
    selected_id: Option<String>,
    install_epoch: u64,
    installing_id: Option<String>,
    installed_entry_id: Option<String>,
    installed_skill: Option<Skill>,
    install_error: Option<MarketFailure>,
}

impl MarketController {
    /// 用数据源创建控制器；初始为 [`MarketLoad::Idle`]。
    pub fn new(source: Arc<dyn MarketSource>) -> Self {
        Self {
            source,
            phase: MarketLoad::Idle,
            items: Vec::new(),
            total: 0,
            loading_more: false,
            load_more_error: None,
            generation: 0,
            kind: None,
            search: String::new(),
            selected_id: None,
            install_epoch: 0,
            installing_id: None,
            installed_entry_id: None,
            installed_skill: None,
            install_error: None,
        }
    }

    /// 底层数据源。
    pub fn source(&self) -> &Arc<dyn MarketSource> {
        &self.source
    }

    /// 第一页加载阶段。
    pub fn phase(&self) -> MarketLoad {
        self.phase
    }

    /// 当前已加载条目（保持网关顺序）。
    pub fn items(&self) -> &[MarketEntry] {
        &self.items
    }

    /// 当前过滤条件下网关返回的总数。
    pub fn total(&self) -> u64 {
        self.total
    }

    /// 是否还有下一页。
    pub fn has_more(&self) -> bool {
        (self.items.len() as u64) < self.total
    }

    /// 是否正在加载下一页。
    pub fn loading_more(&self) -> bool {
        self.loading_more
    }

    /// 加载下一页失败的原因。
    pub fn load_more_error(&self) -> Option<MarketFailure> {
        self.load_more_error
    }

    /// 当前 kind 过滤。
    pub fn kind(&self) -> Option<MarketKind> {
        self.kind
    }

    /// 当前生效的关键词（已 trim，最多 200 字符）。
    pub fn search(&self) -> &str {
        &self.search
    }

    /// 是否有生效的搜索 / kind 过滤。
    pub fn has_active_filters(&self) -> bool {
        self.kind.is_some() || !self.search.is_empty()
    }

    /// 当前打开详情的条目 id。
    pub fn selected_id(&self) -> Option<&str> {
        self.selected_id.as_deref()
    }

    /// 当前详情条目（从已加载目录中解析）。
    pub fn selected_entry(&self) -> Option<&MarketEntry> {
        let selected = self.selected_id.as_deref()?;
        self.items.iter().find(|entry| entry.id == selected)
    }

    /// 正在安装的条目 id。
    pub fn installing_id(&self) -> Option<&str> {
        self.installing_id.as_deref()
    }

    /// 当前实例中最近一次安装成功对应的目录条目 id。
    pub fn installed_entry_id(&self) -> Option<&str> {
        self.installed_entry_id.as_deref()
    }

    /// 最近一次安装成功后真实落库的 Skills 记录。
    pub fn installed_skill(&self) -> Option<&Skill> {
        self.installed_skill.as_ref()
    }

    /// 最近一次安装失败的原因。
    pub fn install_error(&self) -> Option<MarketFailure> {
        self.install_error
    }

    /// 是否正在安装。
    pub fn is_installing(&self) -> bool {
        self.installing_id.is_some()
    }

    /// 指定条目是否正在安装。
    pub fn is_installing_entry(&self, id: &str) -> bool {
        self.installing_id.as_deref() == Some(id)
    }

    /// 设置 kind 过滤（下一次刷新生效）。
    pub fn set_kind(&mut self, kind: Option<MarketKind>) {
        self.kind = kind;
    }

    /// 设置关键词（trim 后最多 200 字符；空串表示不过滤）。
    pub fn set_search(&mut self, raw: &str) {
        self.search = raw
            .trim()
            .chars()
            .take(MARKET_SEARCH_MAX_CHARS)
            .collect::<String>();
    }

    /// 清除搜索与 kind 过滤。
    pub fn clear_filters(&mut self) {
        self.kind = None;
        self.search.clear();
    }

    /// 构造当前过滤条件的一页查询。
    pub fn query(&self, offset: u32) -> MarketQuery {
        MarketQuery {
            search: (!self.search.is_empty()).then(|| self.search.clone()),
            kind: self.kind,
            limit: MARKET_PAGE_LIMIT,
            offset,
        }
    }

    /// 开始刷新第一页；正在安装时拒绝并返回 `None`。
    pub fn begin_refresh(&mut self) -> Option<u64> {
        if self.installing_id.is_some() {
            return None;
        }
        self.generation = self.generation.wrapping_add(1);
        self.phase = MarketLoad::Loading;
        self.items.clear();
        self.total = 0;
        self.loading_more = false;
        self.load_more_error = None;
        self.selected_id = None;
        self.install_error = None;
        self.installed_entry_id = None;
        self.installed_skill = None;
        Some(self.generation)
    }

    /// 开始加载下一页；仅在 Ready、尚有更多且没有安装进行时返回 `(generation, offset)`。
    pub fn begin_load_more(&mut self) -> Option<(u64, u32)> {
        if self.phase != MarketLoad::Ready
            || self.loading_more
            || self.installing_id.is_some()
            || !self.has_more()
        {
            return None;
        }
        self.loading_more = true;
        self.load_more_error = None;
        Some((self.generation, self.items.len() as u32))
    }

    /// 应用目录结果。`offset == 0` 为刷新，其余为加载更多；过期 generation 被忽略。
    pub fn apply_list(
        &mut self,
        generation: u64,
        offset: u32,
        result: Result<MarketCatalogPage, MarketFailure>,
    ) -> Option<MarketEvent> {
        if generation != self.generation {
            return None;
        }
        if offset == 0 {
            self.loading_more = false;
            self.load_more_error = None;
            match result {
                Ok(page) => {
                    self.items = page.items;
                    self.total = page.total;
                    self.phase = MarketLoad::Ready;
                }
                Err(failure) => {
                    self.items.clear();
                    self.total = 0;
                    self.phase = MarketLoad::Failed(failure);
                    self.selected_id = None;
                    self.installing_id = None;
                    self.installed_entry_id = None;
                    self.installed_skill = None;
                    self.install_error = None;
                    if failure.is_unauthenticated() {
                        return Some(MarketEvent::Unauthenticated);
                    }
                }
            }
            return None;
        }
        self.loading_more = false;
        match result {
            Ok(page) => {
                for item in page.items {
                    if !self.items.iter().any(|existing| existing.id == item.id) {
                        self.items.push(item);
                    }
                }
                self.total = page.total;
                self.load_more_error = None;
            }
            Err(failure) => {
                self.load_more_error = Some(failure);
                if failure.is_unauthenticated() {
                    self.items.clear();
                    self.total = 0;
                    self.phase = MarketLoad::Failed(failure);
                    self.selected_id = None;
                    self.installing_id = None;
                    self.installed_entry_id = None;
                    self.installed_skill = None;
                    self.install_error = None;
                    return Some(MarketEvent::Unauthenticated);
                }
            }
        }
        None
    }

    /// 打开一个已加载条目的详情；安装进行中或条目不存在时拒绝。
    pub fn open_detail(&mut self, id: &str) -> bool {
        if self.installing_id.is_some() || !self.items.iter().any(|entry| entry.id == id) {
            return false;
        }
        self.selected_id = Some(id.to_owned());
        self.install_error = None;
        if self.installed_entry_id.as_deref() != Some(id) {
            self.installed_entry_id = None;
            self.installed_skill = None;
        }
        true
    }

    /// 关闭详情；安装进行中时拒绝（避免丢失真实进行中的请求状态）。
    pub fn close_detail(&mut self) -> bool {
        if self.installing_id.is_some() {
            return false;
        }
        self.selected_id = None;
        self.install_error = None;
        true
    }

    /// 开始安装当前详情中的条目；非 `installable` 或已在安装时拒绝。
    pub fn begin_install(&mut self, id: &str) -> Option<(u64, String)> {
        if self.installing_id.is_some() || self.installed_entry_id.as_deref() == Some(id) {
            return None;
        }
        if self.selected_id.as_deref() != Some(id) {
            return None;
        }
        let entry = self.items.iter().find(|entry| entry.id == id)?;
        if !entry.installable {
            return None;
        }
        self.install_epoch = self.install_epoch.wrapping_add(1);
        self.installing_id = Some(id.to_owned());
        self.install_error = None;
        if self.installed_entry_id.as_deref() != Some(id) {
            self.installed_entry_id = None;
            self.installed_skill = None;
        }
        Some((self.install_epoch, id.to_owned()))
    }

    /// 应用安装结果；过期 epoch / 非安装中的条目被忽略。
    pub fn apply_install(
        &mut self,
        epoch: u64,
        id: &str,
        result: Result<Skill, MarketFailure>,
    ) -> Option<MarketEvent> {
        if epoch != self.install_epoch || self.installing_id.as_deref() != Some(id) {
            return None;
        }
        self.installing_id = None;
        match result {
            Ok(skill) => {
                self.installed_entry_id = Some(id.to_owned());
                self.installed_skill = Some(skill);
                self.install_error = None;
                None
            }
            Err(failure) => {
                self.install_error = Some(failure);
                if failure.is_unauthenticated() {
                    self.items.clear();
                    self.total = 0;
                    self.phase = MarketLoad::Failed(failure);
                    self.selected_id = None;
                    self.installed_entry_id = None;
                    self.installed_skill = None;
                    return Some(MarketEvent::Unauthenticated);
                }
                None
            }
        }
    }
}

// ---------------------------------------------------------------------------
// 页内文案（zh-CN / en-US / ar）
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy)]
struct MarketText {
    title: &'static str,
    subtitle: &'static str,
    search_placeholder: &'static str,
    search_action: &'static str,
    clear_search_action: &'static str,
    filter_all: &'static str,
    kind_skill: &'static str,
    kind_agent: &'static str,
    kind_plugin: &'static str,
    clear_filters: &'static str,
    refresh: &'static str,
    retry: &'static str,
    loading: &'static str,
    loading_more: &'static str,
    load_more: &'static str,
    loaded_all: &'static str,
    count_label: &'static str,
    empty_title: &'static str,
    empty_body: &'static str,
    no_results_title: &'static str,
    no_results_body: &'static str,
    catalog_note: &'static str,
    remote_note: &'static str,
    error_title: &'static str,
    not_configured_title: &'static str,
    index_unavailable_title: &'static str,
    index_invalid_title: &'static str,
    install_failed_title: &'static str,
    error_unauthenticated: &'static str,
    error_forbidden: &'static str,
    error_not_configured: &'static str,
    error_index_unavailable: &'static str,
    error_index_invalid: &'static str,
    error_invalid_query: &'static str,
    error_not_found: &'static str,
    error_conflict: &'static str,
    error_not_installable: &'static str,
    error_unsupported: &'static str,
    error_storage: &'static str,
    error_network: &'static str,
    error_other: &'static str,
    details: &'static str,
    close: &'static str,
    version_label: &'static str,
    id_label: &'static str,
    checksum_label: &'static str,
    instructions_label: &'static str,
    no_instructions: &'static str,
    installable: &'static str,
    metadata_only: &'static str,
    install_action: &'static str,
    installing: &'static str,
    installed_title: &'static str,
    installed_body: &'static str,
    install_note: &'static str,
}

fn market_text(lang: Lang) -> MarketText {
    match lang {
        Lang::ZhCn => MarketText {
            title: "市场",
            subtitle: "浏览部署配置的本地 Market 目录。目录来自本机索引，不抓取远程源。",
            search_placeholder: "搜索名称、描述或标签",
            search_action: "搜索",
            clear_search_action: "清除",
            filter_all: "全部",
            kind_skill: "技能",
            kind_agent: "Agent",
            kind_plugin: "插件",
            clear_filters: "清除筛选",
            refresh: "刷新",
            retry: "重试",
            loading: "正在读取 Market 目录…",
            loading_more: "正在加载更多…",
            load_more: "加载更多",
            loaded_all: "已加载全部条目",
            count_label: "条目",
            empty_title: "索引中没有条目",
            empty_body: "部署配置的本地索引有效但为空。管理员更新索引后可刷新。",
            no_results_title: "没有匹配的条目",
            no_results_body: "尝试其他关键词或清除筛选。",
            catalog_note: "目录仅来自部署配置的本地索引；不会从网络抓取。",
            remote_note: "尚未实现：远程 HTTP 源、插件/Agent 安装、升级与卸载。只有校验通过的纯数据技能可以安装。",
            error_title: "无法读取 Market",
            not_configured_title: "Market 未配置",
            index_unavailable_title: "索引不可用",
            index_invalid_title: "索引无效",
            install_failed_title: "安装失败",
            error_unauthenticated: "会话缺失或已过期。请登录后重试。",
            error_forbidden: "当前角色无法读取或安装 Market 条目。",
            error_not_configured: "此部署没有配置本地 Market 索引。请联系管理员。",
            error_index_unavailable: "已配置的本地索引不存在或无法读取。请联系管理员。",
            error_index_invalid: "本地索引未通过格式校验。请联系管理员。",
            error_invalid_query: "搜索或筛选参数无效。",
            error_not_found: "该条目已不在当前索引中。",
            error_conflict: "你的 Skills 中已有同名技能。请先在 Skills 页面重命名或删除它。",
            error_not_installable: "该条目仅供目录展示，或缺少通过校验的校验和，无法安装。",
            error_unsupported: "当前客户端不支持此 Market 操作。",
            error_storage: "网关处理请求时发生内部错误。",
            error_network: "无法连接网关。请检查连接后重试。",
            error_other: "网关返回了无法归类的错误。",
            details: "详情",
            close: "关闭",
            version_label: "版本",
            id_label: "ID",
            checksum_label: "校验和",
            instructions_label: "指令",
            no_instructions: "该条目没有可安装的指令文本。",
            installable: "可安装",
            metadata_only: "仅目录展示",
            install_action: "安装到 Skills",
            installing: "正在安装…",
            installed_title: "已安装到 Skills",
            installed_body: "新技能默认停用。请到 Skills 页面检查并启用；它只会作为文本指令用于后续对话。",
            install_note: "安装只会把校验通过的指令文本写入当前用户的 Skills，默认停用；不会安装或执行任何代码、插件或 Agent。",
        },
        Lang::EnUs => MarketText {
            title: "Market",
            subtitle: "Browse the local Market catalog configured by this deployment. The catalog comes from a local index; no remote source is fetched.",
            search_placeholder: "Search name, description, or tags",
            search_action: "Search",
            clear_search_action: "Clear",
            filter_all: "All",
            kind_skill: "Skill",
            kind_agent: "Agent",
            kind_plugin: "Plugin",
            clear_filters: "Clear filters",
            refresh: "Refresh",
            retry: "Retry",
            loading: "Loading the Market catalog…",
            loading_more: "Loading more…",
            load_more: "Load more",
            loaded_all: "All entries loaded",
            count_label: "Entries",
            empty_title: "The configured index has no entries",
            empty_body: "The deployment's local index is valid but empty. Refresh after an administrator updates it.",
            no_results_title: "No matching entries",
            no_results_body: "Try another search or clear the filters.",
            catalog_note: "The catalog comes only from the deployment's local index; nothing is fetched from the network.",
            remote_note: "Not implemented: remote HTTP sources, plugin/agent installation, upgrades, and uninstall. Only verified pure-data skills can be installed.",
            error_title: "Could not load Market",
            not_configured_title: "Market is not configured",
            index_unavailable_title: "Index unavailable",
            index_invalid_title: "Index is invalid",
            install_failed_title: "Install failed",
            error_unauthenticated: "Your session is missing or expired. Sign in and try again.",
            error_forbidden: "This account cannot read or install Market entries.",
            error_not_configured: "This deployment has no local Market index configured. Contact an administrator.",
            error_index_unavailable: "The configured local index is missing or unreadable. Contact an administrator.",
            error_index_invalid: "The local index failed format validation. Contact an administrator.",
            error_invalid_query: "The search or filter parameters are invalid.",
            error_not_found: "This entry is no longer in the configured index.",
            error_conflict: "You already have a skill with this name in Skills. Rename or delete it in Skills first.",
            error_not_installable: "This entry is catalog-only or lacks a verified checksum, so it cannot be installed.",
            error_unsupported: "This client does not support this Market action.",
            error_storage: "The gateway reported an internal error while handling the request.",
            error_network: "Could not reach the gateway. Check the connection and try again.",
            error_other: "The gateway returned an error Market could not classify.",
            details: "Details",
            close: "Close",
            version_label: "Version",
            id_label: "ID",
            checksum_label: "Checksum",
            instructions_label: "Instructions",
            no_instructions: "This entry has no installable instruction text.",
            installable: "Installable",
            metadata_only: "Catalog only",
            install_action: "Install to Skills",
            installing: "Installing…",
            installed_title: "Installed to Skills",
            installed_body: "The new skill starts disabled. Review and enable it in Skills; it is only used as instruction text in later chats.",
            install_note: "Installation only adds verified instruction text to your Skills, disabled by default; no code, plugin, or agent is installed or executed.",
        },
        Lang::Ar => MarketText {
            title: "السوق",
            subtitle: "استعرض فهرس السوق المحلي المُهيّأ في هذا النشر. يأتي الفهرس من ملف محلي ولا يتم جلب مصدر بعيد.",
            search_placeholder: "ابحث في الاسم أو الوصف أو الوسوم",
            search_action: "بحث",
            clear_search_action: "مسح",
            filter_all: "الكل",
            kind_skill: "مهارة",
            kind_agent: "وكيل",
            kind_plugin: "إضافة",
            clear_filters: "مسح عوامل التصفية",
            refresh: "تحديث",
            retry: "إعادة المحاولة",
            loading: "جارٍ تحميل فهرس السوق…",
            loading_more: "جارٍ تحميل المزيد…",
            load_more: "تحميل المزيد",
            loaded_all: "تم تحميل جميع العناصر",
            count_label: "العناصر",
            empty_title: "لا يحتوي الفهرس المُهيّأ على عناصر",
            empty_body: "الفهرس المحلي صالح لكنه فارغ. حدّثه بعد أن يحدّثه المسؤول.",
            no_results_title: "لا توجد عناصر مطابقة",
            no_results_body: "جرّب بحثًا آخر أو امسح عوامل التصفية.",
            catalog_note: "يأتي الفهرس فقط من فهرس محلي مُهيّأ في النشر؛ لا يتم جلب شيء من الشبكة.",
            remote_note: "غير منفذ: مصادر HTTP البعيدة، وتثبيت الإضافات/الوكلاء، والترقية وإزالة التثبيت. يمكن تثبيت المهارات النصية الموثقة فقط.",
            error_title: "تعذر تحميل السوق",
            not_configured_title: "السوق غير مُهيّأ",
            index_unavailable_title: "الفهرس غير متاح",
            index_invalid_title: "الفهرس غير صالح",
            install_failed_title: "فشل التثبيت",
            error_unauthenticated: "جلستك مفقودة أو منتهية. سجّل الدخول ثم أعد المحاولة.",
            error_forbidden: "لا يستطيع هذا الحساب قراءة عناصر السوق أو تثبيتها.",
            error_not_configured: "لم يُهيّأ فهرس سوق محلي لهذا النشر. تواصل مع المسؤول.",
            error_index_unavailable: "الفهرس المحلي المُهيّأ مفقود أو غير قابل للقراءة. تواصل مع المسؤول.",
            error_index_invalid: "فشل الفهرس المحلي في التحقق من التنسيق. تواصل مع المسؤول.",
            error_invalid_query: "معلمات البحث أو التصفية غير صالحة.",
            error_not_found: "لم يعد هذا العنصر موجودًا في الفهرس المُهيّأ.",
            error_conflict: "لديك مهارة تحمل الاسم نفسه في Skills. أعد تسميتها أو احذفها أولًا.",
            error_not_installable: "هذا العنصر للعرض فقط أو تنقصه بصمة تحقق صالحة، لذا لا يمكن تثبيته.",
            error_unsupported: "هذا العميل لا يدعم إجراء السوق هذا.",
            error_storage: "أبلغت البوابة عن خطأ داخلي أثناء معالجة الطلب.",
            error_network: "تعذر الوصول إلى البوابة. تحقق من الاتصال وأعد المحاولة.",
            error_other: "أعادت البوابة خطأً يتعذر تصنيفه.",
            details: "التفاصيل",
            close: "إغلاق",
            version_label: "الإصدار",
            id_label: "المعرّف",
            checksum_label: "بصمة التحقق",
            instructions_label: "التعليمات",
            no_instructions: "لا يحتوي هذا العنصر على تعليمات قابلة للتثبيت.",
            installable: "قابل للتثبيت",
            metadata_only: "للعرض فقط",
            install_action: "تثبيت في Skills",
            installing: "جارٍ التثبيت…",
            installed_title: "تم التثبيت في Skills",
            installed_body: "تبدأ المهارة الجديدة معطلة. راجعها وفعّلها من Skills؛ تُستخدم كنص تعليمات فقط في المحادثات اللاحقة.",
            install_note: "يضيف التثبيت نص التعليمات الموثق فقط إلى Skills الخاص بك، معطّلًا افتراضيًا؛ لا يتم تثبيت أو تنفيذ أي شيفرة أو إضافة أو وكيل.",
        },
    }
}

fn failure_title(text: MarketText, failure: MarketFailure) -> &'static str {
    match failure {
        MarketFailure::NotConfigured => text.not_configured_title,
        MarketFailure::IndexUnavailable => text.index_unavailable_title,
        MarketFailure::IndexInvalid => text.index_invalid_title,
        _ => text.error_title,
    }
}

fn failure_body(text: MarketText, failure: MarketFailure) -> &'static str {
    match failure {
        MarketFailure::Unauthenticated => text.error_unauthenticated,
        MarketFailure::Forbidden => text.error_forbidden,
        MarketFailure::NotConfigured => text.error_not_configured,
        MarketFailure::IndexUnavailable => text.error_index_unavailable,
        MarketFailure::IndexInvalid => text.error_index_invalid,
        MarketFailure::InvalidRequest => text.error_invalid_query,
        MarketFailure::NotFound => text.error_not_found,
        MarketFailure::Conflict => text.error_conflict,
        MarketFailure::NotInstallable => text.error_not_installable,
        MarketFailure::Unsupported => text.error_unsupported,
        MarketFailure::Storage => text.error_storage,
        MarketFailure::Network => text.error_network,
        MarketFailure::Other => text.error_other,
    }
}

fn failure_icon(failure: MarketFailure) -> IconKind {
    match failure {
        MarketFailure::Unauthenticated => IconKind::User,
        MarketFailure::NotConfigured
        | MarketFailure::IndexUnavailable
        | MarketFailure::IndexInvalid => IconKind::TriangleAlert,
        MarketFailure::Forbidden => IconKind::CircleX,
        MarketFailure::Conflict => IconKind::CircleAlert,
        MarketFailure::Unsupported => IconKind::Info,
        MarketFailure::Network => IconKind::Globe,
        _ => IconKind::CircleAlert,
    }
}

fn kind_text(text: MarketText, kind: MarketKind) -> &'static str {
    match kind {
        MarketKind::Skill => text.kind_skill,
        MarketKind::Agent => text.kind_agent,
        MarketKind::Plugin => text.kind_plugin,
    }
}

fn kind_icon(kind: MarketKind) -> IconKind {
    match kind {
        MarketKind::Skill => IconKind::Sparkles,
        MarketKind::Agent => IconKind::Bot,
        MarketKind::Plugin => IconKind::Wrench,
    }
}

fn kind_tone(kind: MarketKind) -> BadgeTone {
    match kind {
        MarketKind::Skill => BadgeTone::Info,
        MarketKind::Agent => BadgeTone::Neutral,
        MarketKind::Plugin => BadgeTone::Outline,
    }
}

fn align_text<E: Styled>(element: E, lang: Lang) -> E {
    if lang.is_rtl() {
        element.text_right()
    } else {
        element.text_left()
    }
}

// ---------------------------------------------------------------------------
// GPUI 页面
// ---------------------------------------------------------------------------

/// Market 页面实体。Shell 用 `cx.new(|_| MarketPage::new(client, theme_name, lang))` 创建。
pub struct MarketPage {
    controller: MarketController,
    theme: DshTheme,
    lang: Lang,
    search_input: Option<Entity<InputState>>,
    input_lang: Option<Lang>,
    _search_subscription: Option<Subscription>,
}

impl EventEmitter<MarketEvent> for MarketPage {}

impl MarketPage {
    /// 用真实客户端创建页面。
    pub fn new(client: Arc<dyn ChironClient>, theme: ThemeName, lang: Lang) -> Self {
        Self::with_source(
            Arc::new(ClientMarketSource::new(client)),
            dsh_theme_for(theme),
            lang,
        )
    }

    /// 用任意 [`MarketSource`] 创建页面（测试 / 宿主自定义 transport）。
    pub fn with_source(source: Arc<dyn MarketSource>, theme: DshTheme, lang: Lang) -> Self {
        Self {
            controller: MarketController::new(source),
            theme,
            lang,
            search_input: None,
            input_lang: None,
            _search_subscription: None,
        }
    }

    /// 只读控制器（诊断 / 无窗口测试）。
    pub fn controller(&self) -> &MarketController {
        &self.controller
    }

    /// 当前 DSH 主题。
    pub fn theme(&self) -> DshTheme {
        self.theme
    }

    /// 当前主题名。
    pub fn theme_name(&self) -> ThemeName {
        self.theme.name
    }

    /// 切换主题；返回是否有变化。
    pub fn set_theme(&mut self, theme: ThemeName) -> bool {
        if self.theme.name == theme {
            return false;
        }
        self.theme = dsh_theme_for(theme);
        true
    }

    /// 按主题名设置的别名，便于与其它页面/Skills 的接入代码保持一致。
    pub fn set_theme_name(&mut self, theme: ThemeName) -> bool {
        self.set_theme(theme)
    }

    /// 当前语言。
    pub fn lang(&self) -> Lang {
        self.lang
    }

    /// 切换语言；返回是否有变化。
    pub fn set_lang(&mut self, lang: Lang) -> bool {
        if self.lang == lang {
            return false;
        }
        self.lang = lang;
        true
    }

    /// 首次渲染自动加载（幂等）。
    pub fn ensure_loaded(&mut self, cx: &mut Context<Self>) {
        if self.controller.phase() == MarketLoad::Idle {
            self.start_refresh(cx);
        }
    }

    /// 重新加载当前搜索 / kind 过滤下的第一页；正在安装时为空操作。
    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        self.start_refresh(cx);
    }

    fn start_refresh(&mut self, cx: &mut Context<Self>) {
        let Some(generation) = self.controller.begin_refresh() else {
            return;
        };
        let query = self.controller.query(0);
        let source = self.controller.source().clone();
        cx.spawn(async move |this, cx| {
            let result = source
                .list_catalog(query)
                .await
                .map_err(|error| MarketFailure::from_client_error(&error));
            let _ = this.update(cx, |page, cx| {
                if let Some(event) = page.controller.apply_list(generation, 0, result) {
                    cx.emit(event);
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn start_load_more(&mut self, cx: &mut Context<Self>) {
        let Some((generation, offset)) = self.controller.begin_load_more() else {
            return;
        };
        let query = self.controller.query(offset);
        let source = self.controller.source().clone();
        cx.spawn(async move |this, cx| {
            let result = source
                .list_catalog(query)
                .await
                .map_err(|error| MarketFailure::from_client_error(&error));
            let _ = this.update(cx, |page, cx| {
                if let Some(event) = page.controller.apply_list(generation, offset, result) {
                    cx.emit(event);
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 安装当前详情中的条目。只有 `installable` 条目能开始真实请求。
    pub fn install_selected(&mut self, cx: &mut Context<Self>) {
        let Some(id) = self.controller.selected_id().map(str::to_owned) else {
            return;
        };
        let Some((epoch, id)) = self.controller.begin_install(&id) else {
            return;
        };
        let source = self.controller.source().clone();
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = source
                .install_skill(id.clone())
                .await
                .map_err(|error| MarketFailure::from_client_error(&error));
            let _ = this.update(cx, |page, cx| {
                // 控制器只会在本次 epoch 被接受时把 installed_skill 从 None 更新为真实落库
                // 记录；失败、401 或过期响应都不会改变它，因此不能伪造安装成功事件。
                let previous_installed = page
                    .controller
                    .installed_skill()
                    .map(|skill| skill.id.clone());
                if let Some(event) = page.controller.apply_install(epoch, &id, result) {
                    cx.emit(event);
                } else if let Some(event) = skills_changed_event(
                    previous_installed.as_deref(),
                    page.controller
                        .installed_skill()
                        .map(|skill| skill.id.as_str()),
                ) {
                    cx.emit(event);
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn open_detail(&mut self, id: String, cx: &mut Context<Self>) {
        if self.controller.open_detail(&id) {
            cx.notify();
        }
    }

    fn close_detail(&mut self, cx: &mut Context<Self>) {
        self.controller.close_detail();
        cx.notify();
    }

    fn ensure_inputs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let text = market_text(self.lang);
        if self.search_input.is_none() {
            let input =
                cx.new(|cx| InputState::new(window, cx).placeholder(text.search_placeholder));
            let subscription = cx.subscribe(
                &input,
                |this: &mut MarketPage, _input, event: &InputEvent, cx| {
                    if matches!(event, InputEvent::PressEnter { .. }) {
                        this.apply_search(cx);
                    }
                },
            );
            self.search_input = Some(input);
            self._search_subscription = Some(subscription);
        }
        if self.input_lang != Some(self.lang)
            && let Some(input) = &self.search_input
        {
            let placeholder = text.search_placeholder;
            input.update(cx, |state, cx| {
                state.set_placeholder(placeholder, window, cx);
            });
            self.input_lang = Some(self.lang);
        }
    }

    fn search_text(&self, cx: &App) -> String {
        self.search_input
            .as_ref()
            .map(|input| input.read(cx).value().to_string())
            .unwrap_or_default()
    }

    fn set_search_value(&self, value: &str, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(input) = &self.search_input {
            let value = value.to_owned();
            input.update(cx, |state, cx| state.set_value(value, window, cx));
        }
    }

    fn apply_search(&mut self, cx: &mut Context<Self>) {
        let text = self.search_text(cx);
        self.controller.set_search(&text);
        self.start_refresh(cx);
    }

    fn on_search_click(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.apply_search(cx);
    }

    fn on_clear_search_click(
        &mut self,
        _: &ClickEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.set_search_value("", window, cx);
        self.controller.set_search("");
        self.start_refresh(cx);
    }

    fn on_kind_click(&mut self, kind: Option<MarketKind>, cx: &mut Context<Self>) {
        self.controller.set_kind(kind);
        self.start_refresh(cx);
    }

    fn on_clear_filters_click(
        &mut self,
        _: &ClickEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.set_search_value("", window, cx);
        self.controller.clear_filters();
        self.start_refresh(cx);
    }

    fn on_refresh_click(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.start_refresh(cx);
    }

    fn on_load_more_click(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.start_load_more(cx);
    }

    fn on_install_click(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.install_selected(cx);
    }

    // ------------------------------------------------------------------ 视觉

    fn header(&self, palette: DshPalette, lang: Lang) -> Div {
        let text = market_text(lang);
        div()
            .v_flex()
            .w_full()
            .min_w_0()
            .gap(px(DSH_SPACE_6))
            .child(
                align_text(
                    apply_type(
                        div()
                            .min_w_0()
                            .truncate()
                            .text_color(color(palette.label.tertiary)),
                        DSH_TYPE_SMALL,
                    ),
                    lang,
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
                .child(text.title),
            )
            .child(
                align_text(
                    apply_type(
                        div()
                            .min_w_0()
                            .whitespace_normal()
                            .text_color(color(palette.label.secondary)),
                        DSH_TYPE_CONTROL,
                    ),
                    lang,
                )
                .child(text.subtitle),
            )
    }

    fn card(palette: DshPalette) -> Div {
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

    fn divider(palette: DshPalette) -> Div {
        div()
            .w_full()
            .h(px(DSH_HAIRLINE_WIDTH))
            .bg(color(palette.border.l1))
    }

    fn count_text(text: MarketText, total: u64) -> String {
        format!("{}: {total}", text.count_label)
    }

    fn kind_chip(
        &self,
        palette: DshPalette,
        kind: Option<MarketKind>,
        label: &'static str,
        icon: IconKind,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let active = self.controller.kind() == kind;
        let disabled = self.controller.is_installing();
        let base = if active {
            Button::outline(
                format!(
                    "market-filter-{}",
                    kind.map(MarketKind::as_str).unwrap_or("all")
                ),
                palette,
            )
        } else {
            Button::ghost(
                format!(
                    "market-filter-{}",
                    kind.map(MarketKind::as_str).unwrap_or("all")
                ),
                palette,
            )
        };
        base.size(ButtonSize::Sm)
            .icon(if active { IconKind::Check } else { icon })
            .label(label)
            .disabled(disabled)
            .accessibility_id(format!(
                "market.filter.{}",
                kind.map(MarketKind::as_str).unwrap_or("all")
            ))
            .on_click(cx.listener(move |this, _, _, cx| this.on_kind_click(kind, cx)))
            .into_any_element()
    }

    fn toolbar(
        &self,
        window: &mut Window,
        palette: DshPalette,
        lang: Lang,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let text = market_text(lang);
        let refreshing = self.controller.phase() == MarketLoad::Loading;
        let busy = refreshing || self.controller.is_installing();
        let has_search = !self.controller.search().is_empty();
        let has_active = self.controller.has_active_filters();
        let search_slot: AnyElement = match &self.search_input {
            Some(input) => div()
                .flex_1()
                .min_w_0()
                .child(
                    InputField::new(input, palette)
                        .aria_label(text.search_placeholder)
                        .accessibility_id("market.search"),
                )
                .into_any_element(),
            None => div().flex_1().min_w_0().into_any_element(),
        };
        let _ = window;

        div()
            .v_flex()
            .w_full()
            .min_w_0()
            .gap(px(DSH_SPACE_8))
            .child(
                div()
                    .flex_row_dir(cx)
                    .items_center()
                    .w_full()
                    .min_w_0()
                    .gap(px(DSH_SPACE_8))
                    .child(search_slot)
                    .child(
                        Button::outline("market-search", palette)
                            .size(ButtonSize::Sm)
                            .icon(IconKind::Search)
                            .label(text.search_action)
                            .disabled(busy)
                            .on_click(cx.listener(Self::on_search_click)),
                    )
                    .when(has_search, |this| {
                        this.child(
                            Button::ghost("market-clear-search", palette)
                                .size(ButtonSize::Sm)
                                .icon(IconKind::Close)
                                .label(text.clear_search_action)
                                .disabled(busy)
                                .on_click(cx.listener(Self::on_clear_search_click)),
                        )
                    }),
            )
            .child(
                div()
                    .flex_row_dir(cx)
                    .items_center()
                    .flex_wrap()
                    .w_full()
                    .min_w_0()
                    .gap(px(DSH_SPACE_6))
                    .child(self.kind_chip(palette, None, text.filter_all, IconKind::Filter, cx))
                    .child(self.kind_chip(
                        palette,
                        Some(MarketKind::Skill),
                        text.kind_skill,
                        IconKind::Sparkles,
                        cx,
                    ))
                    .child(self.kind_chip(
                        palette,
                        Some(MarketKind::Agent),
                        text.kind_agent,
                        IconKind::Bot,
                        cx,
                    ))
                    .child(self.kind_chip(
                        palette,
                        Some(MarketKind::Plugin),
                        text.kind_plugin,
                        IconKind::Wrench,
                        cx,
                    ))
                    .when(has_active, |this| {
                        this.child(
                            Button::ghost("market-clear-filters", palette)
                                .size(ButtonSize::Sm)
                                .icon(IconKind::Close)
                                .label(text.clear_filters)
                                .disabled(busy)
                                .on_click(cx.listener(Self::on_clear_filters_click)),
                        )
                    }),
            )
            .child(align_text(
                apply_type(
                    div()
                        .w_full()
                        .min_w_0()
                        .whitespace_normal()
                        .text_color(color(palette.label.tertiary))
                        .child(text.catalog_note),
                    DSH_TYPE_MICRO,
                ),
                lang,
            ))
            .child(align_text(
                apply_type(
                    div()
                        .w_full()
                        .min_w_0()
                        .whitespace_normal()
                        .text_color(color(palette.label.tertiary))
                        .child(text.remote_note),
                    DSH_TYPE_MICRO,
                ),
                lang,
            ))
            .into_any_element()
    }

    fn state_panel(
        palette: DshPalette,
        icon: IconKind,
        icon_color: &'static str,
        title: &'static str,
        body: &'static str,
        action: Option<AnyElement>,
    ) -> AnyElement {
        Self::card(palette)
            .id("market-state-card")
            .accessibility_id("market-state-card")
            .items_center()
            .p(px(DSH_SPACE_24))
            .gap(px(DSH_SPACE_10))
            .child(
                div()
                    .size(px(40.0))
                    .flex()
                    .flex_none()
                    .items_center()
                    .justify_center()
                    .rounded(px(DSH_RADIUS_LG))
                    .bg(color(palette.bg.layer_2))
                    .child(Icon::new(icon).size(18.0).color(color(icon_color))),
            )
            .child(apply_type(
                div()
                    .text_center()
                    .whitespace_normal()
                    .text_color(color(palette.label.primary))
                    .child(title),
                DSH_TYPE_CONTROL_STRONG,
            ))
            .when(!body.is_empty(), |this| {
                this.child(apply_type(
                    div()
                        .text_center()
                        .whitespace_normal()
                        .text_color(color(palette.label.secondary))
                        .child(body),
                    DSH_TYPE_SMALL,
                ))
            })
            .when_some(action, |this, action| this.child(action))
            .into_any_element()
    }

    fn retry_button(palette: DshPalette, lang: Lang, cx: &mut Context<Self>) -> AnyElement {
        let text = market_text(lang);
        Button::outline("market-retry", palette)
            .size(ButtonSize::Sm)
            .icon(IconKind::Refresh)
            .label(text.retry)
            .on_click(cx.listener(Self::on_refresh_click))
            .into_any_element()
    }

    fn body(&self, palette: DshPalette, lang: Lang, cx: &mut Context<Self>) -> AnyElement {
        let text = market_text(lang);
        let phase = self.controller.phase();
        if let MarketLoad::Failed(failure) = phase {
            return Self::state_panel(
                palette,
                failure_icon(failure),
                if failure == MarketFailure::Unauthenticated {
                    palette.label.secondary
                } else {
                    palette.accessible.error
                },
                failure_title(text, failure),
                failure_body(text, failure),
                Some(Self::retry_button(palette, lang, cx)),
            );
        }
        let items = self.controller.items();
        if items.is_empty() {
            if matches!(phase, MarketLoad::Idle | MarketLoad::Loading) {
                return Self::state_panel(
                    palette,
                    IconKind::Spinner,
                    palette.label.tertiary,
                    text.loading,
                    "",
                    None,
                );
            }
            if self.controller.has_active_filters() {
                return Self::state_panel(
                    palette,
                    IconKind::Search,
                    palette.label.secondary,
                    text.no_results_title,
                    text.no_results_body,
                    Some(
                        Button::outline("market-no-results-clear", palette)
                            .size(ButtonSize::Sm)
                            .icon(IconKind::Close)
                            .label(text.clear_filters)
                            .on_click(cx.listener(Self::on_clear_filters_click))
                            .into_any_element(),
                    ),
                );
            }
            return Self::state_panel(
                palette,
                IconKind::Folder,
                palette.label.secondary,
                text.empty_title,
                text.empty_body,
                Some(
                    Button::outline("market-empty-refresh", palette)
                        .size(ButtonSize::Sm)
                        .icon(IconKind::Refresh)
                        .label(text.refresh)
                        .on_click(cx.listener(Self::on_refresh_click))
                        .into_any_element(),
                ),
            );
        }

        let refreshing = phase == MarketLoad::Loading;
        let mut rows: Vec<AnyElement> = Vec::with_capacity(items.len());
        for (index, entry) in items.iter().enumerate() {
            if index > 0 {
                rows.push(Self::divider(palette).into_any_element());
            }
            rows.push(self.entry_row(palette, lang, cx, index, entry));
        }
        let load_more_error = self
            .controller
            .load_more_error()
            .map(|failure| failure_body(text, failure));
        let footer: AnyElement = if let Some(error) = load_more_error {
            div()
                .flex_row_dir(cx)
                .items_center()
                .flex_wrap()
                .w_full()
                .min_w_0()
                .gap(px(DSH_SPACE_8))
                .px(px(DSH_SPACE_12))
                .py(px(DSH_SPACE_8))
                .child(align_text(
                    apply_type(
                        div()
                            .flex_1()
                            .min_w_0()
                            .whitespace_normal()
                            .text_color(color(palette.accessible.error))
                            .child(error),
                        DSH_TYPE_SMALL,
                    ),
                    lang,
                ))
                .child(
                    Button::outline("market-load-more-retry", palette)
                        .size(ButtonSize::Sm)
                        .icon(IconKind::Refresh)
                        .label(text.load_more)
                        .on_click(cx.listener(Self::on_load_more_click)),
                )
                .into_any_element()
        } else if self.controller.loading_more() {
            div()
                .flex_row_dir(cx)
                .items_center()
                .gap(px(DSH_SPACE_6))
                .px(px(DSH_SPACE_12))
                .py(px(DSH_SPACE_8))
                .child(
                    Icon::new(IconKind::Spinner)
                        .size(14.0)
                        .color(color(palette.label.tertiary)),
                )
                .child(apply_type(
                    div()
                        .text_color(color(palette.label.tertiary))
                        .child(text.loading_more),
                    DSH_TYPE_MICRO,
                ))
                .into_any_element()
        } else if self.controller.has_more() {
            div()
                .flex_row_dir(cx)
                .items_center()
                .px(px(DSH_SPACE_8))
                .py(px(DSH_SPACE_6))
                .child(
                    Button::ghost("market-load-more", palette)
                        .size(ButtonSize::Sm)
                        .icon(IconKind::ChevronDown)
                        .label(text.load_more)
                        .disabled(self.controller.is_installing())
                        .on_click(cx.listener(Self::on_load_more_click)),
                )
                .into_any_element()
        } else {
            div()
                .px(px(DSH_SPACE_12))
                .py(px(DSH_SPACE_8))
                .child(apply_type(
                    div()
                        .text_color(color(palette.label.tertiary))
                        .child(text.loaded_all),
                    DSH_TYPE_MICRO,
                ))
                .into_any_element()
        };

        div()
            .id("market-list")
            .v_flex()
            .w_full()
            .min_w_0()
            .rounded(px(DSH_RADIUS_XL))
            .border(px(DSH_HAIRLINE_WIDTH))
            .border_color(color(palette.border.l2))
            .bg(color(palette.bg.layer_1))
            .child(
                div()
                    .flex_row_dir(cx)
                    .items_center()
                    .gap(px(DSH_SPACE_8))
                    .w_full()
                    .min_w_0()
                    .px(px(DSH_SPACE_12))
                    .py(px(DSH_SPACE_10))
                    .child(align_text(
                        apply_type(
                            div()
                                .flex_1()
                                .min_w_0()
                                .text_color(color(palette.label.primary))
                                .child(Self::count_text(text, self.controller.total())),
                            DSH_TYPE_CONTROL_STRONG,
                        ),
                        lang,
                    ))
                    .when(refreshing || self.controller.is_installing(), |this| {
                        this.child(
                            Icon::new(IconKind::Spinner)
                                .size(14.0)
                                .color(color(palette.label.tertiary)),
                        )
                    })
                    .child(
                        IconButton::new("market-refresh", palette, IconKind::Refresh, text.refresh)
                            .size(ButtonSize::Sm)
                            .disabled(refreshing || self.controller.is_installing())
                            .on_click(cx.listener(Self::on_refresh_click)),
                    ),
            )
            .child(Self::divider(palette))
            .children(rows)
            .child(Self::divider(palette))
            .child(footer)
            .into_any_element()
    }

    fn entry_row(
        &self,
        palette: DshPalette,
        lang: Lang,
        cx: &mut Context<Self>,
        index: usize,
        entry: &MarketEntry,
    ) -> AnyElement {
        let text = market_text(lang);
        let detail_id = entry.id.clone();
        let icon = kind_icon(entry.kind);
        let mut tags_row = div()
            .flex_row_dir(cx)
            .items_center()
            .flex_wrap()
            .min_w_0()
            .gap(px(DSH_SPACE_6));
        for tag in &entry.tags {
            tags_row = tags_row.child(Badge::new(palette, tag.clone()).tone(BadgeTone::Outline));
        }

        div()
            .id(format!("market-row-{index}"))
            .flex_row_dir(cx)
            .items_start()
            .w_full()
            .min_w_0()
            .gap(px(DSH_SPACE_12))
            .px(px(DSH_SPACE_12))
            .py(px(DSH_SPACE_12))
            .child(
                div()
                    .size(px(MARKET_ICON_BOX))
                    .flex()
                    .flex_none()
                    .items_center()
                    .justify_center()
                    .rounded(px(DSH_RADIUS_LG))
                    .border(px(DSH_HAIRLINE_WIDTH))
                    .border_color(color(palette.border.l2))
                    .bg(color(palette.bg.layer_2))
                    .child(
                        Icon::new(icon)
                            .size(20.0)
                            .color(color(palette.label.secondary)),
                    ),
            )
            .child(
                div()
                    .v_flex()
                    .flex_1()
                    .min_w_0()
                    .gap(px(DSH_SPACE_4))
                    .child(align_text(
                        apply_type(
                            div()
                                .min_w_0()
                                .truncate()
                                .text_color(color(palette.label.primary))
                                .child(entry.name.clone()),
                            DSH_TYPE_CONTROL_STRONG,
                        ),
                        lang,
                    ))
                    .child(align_text(
                        apply_type(
                            div()
                                .min_w_0()
                                .whitespace_normal()
                                .text_color(color(palette.label.secondary))
                                .child(entry.description.clone()),
                            DSH_TYPE_SMALL,
                        ),
                        lang,
                    ))
                    .when(!entry.tags.is_empty(), |this| this.child(tags_row)),
            )
            .child(
                div()
                    .v_flex()
                    .flex_none()
                    .items_end()
                    .gap(px(DSH_SPACE_6))
                    .child(
                        div()
                            .flex_row_dir(cx)
                            .items_center()
                            .gap(px(DSH_SPACE_6))
                            .child(
                                Badge::new(palette, kind_text(text, entry.kind))
                                    .tone(kind_tone(entry.kind)),
                            )
                            .when(entry.installable, |this| {
                                this.child(
                                    Badge::new(palette, text.installable).tone(BadgeTone::Success),
                                )
                            }),
                    )
                    .child(apply_type(
                        div()
                            .flex_none()
                            .text_color(color(palette.label.tertiary))
                            .child(format!("{} {}", text.version_label, entry.version)),
                        DSH_TYPE_MICRO,
                    ))
                    .child(
                        IconButton::new(
                            format!("market-detail-{index}"),
                            palette,
                            IconKind::Info,
                            text.details,
                        )
                        .size(ButtonSize::Sm)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.open_detail(detail_id.clone(), cx);
                        })),
                    ),
            )
            .into_any_element()
    }

    fn modal_meta_row(
        palette: DshPalette,
        lang: Lang,
        label: &'static str,
        value: impl Into<SharedString>,
        code: bool,
        cx: &mut Context<Self>,
    ) -> Div {
        let value = value.into();
        div()
            .flex_row_dir(cx)
            .items_start()
            .w_full()
            .min_w_0()
            .gap(px(DSH_SPACE_8))
            .child(apply_type(
                div()
                    .flex_none()
                    .text_color(color(palette.label.secondary))
                    .child(label),
                DSH_TYPE_SMALL,
            ))
            .child(align_text(
                apply_type(
                    div()
                        .flex_1()
                        .min_w_0()
                        .whitespace_normal()
                        .text_color(color(palette.label.primary))
                        .child(value),
                    if code {
                        DSH_TYPE_CODE_SMALL
                    } else {
                        DSH_TYPE_SMALL
                    },
                ),
                lang,
            ))
    }

    fn detail_error_block(
        palette: DshPalette,
        title: &'static str,
        body: &'static str,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        div()
            .flex_row_dir(cx)
            .items_start()
            .w_full()
            .min_w_0()
            .gap(px(DSH_SPACE_8))
            .p(px(DSH_SPACE_10))
            .rounded(px(DSH_RADIUS_MD))
            .bg(color(palette.bg.layer_2))
            .child(
                Icon::new(IconKind::CircleAlert)
                    .size(16.0)
                    .color(color(palette.accessible.error)),
            )
            .child(
                div()
                    .v_flex()
                    .flex_1()
                    .min_w_0()
                    .gap(px(DSH_SPACE_2))
                    .child(apply_type(
                        div()
                            .whitespace_normal()
                            .text_color(color(palette.accessible.error))
                            .child(title),
                        DSH_TYPE_SMALL,
                    ))
                    .child(apply_type(
                        div()
                            .whitespace_normal()
                            .text_color(color(palette.label.secondary))
                            .child(body),
                        DSH_TYPE_SMALL,
                    )),
            )
            .into_any_element()
    }

    fn detail_modal(
        &self,
        palette: DshPalette,
        lang: Lang,
        entry: MarketEntry,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let text = market_text(lang);
        let installing = self.controller.is_installing_entry(&entry.id);
        let installed_here = self.controller.installed_entry_id() == Some(entry.id.as_str());
        let install_error = self.controller.install_error();
        let installed_skill = if installed_here {
            self.controller.installed_skill().cloned()
        } else {
            None
        };

        let mut tags_row = div()
            .flex_row_dir(cx)
            .items_center()
            .flex_wrap()
            .min_w_0()
            .gap(px(DSH_SPACE_6));
        for tag in &entry.tags {
            tags_row = tags_row.child(Badge::new(palette, tag.clone()).tone(BadgeTone::Outline));
        }

        let instructions = entry.instructions.as_deref().map(str::to_owned);
        let body = div()
            .v_flex()
            .w_full()
            .min_w_0()
            .gap(px(DSH_SPACE_12))
            .child(
                div()
                    .flex_row_dir(cx)
                    .items_center()
                    .flex_wrap()
                    .gap(px(DSH_SPACE_6))
                    .child(
                        Badge::new(palette, kind_text(text, entry.kind))
                            .tone(kind_tone(entry.kind)),
                    )
                    .when(entry.installable, |this| {
                        this.child(Badge::new(palette, text.installable).tone(BadgeTone::Success))
                    })
                    .when(!entry.installable, |this| {
                        this.child(Badge::new(palette, text.metadata_only).tone(BadgeTone::Outline))
                    }),
            )
            .child(align_text(
                apply_type(
                    div()
                        .w_full()
                        .min_w_0()
                        .whitespace_normal()
                        .text_color(color(palette.label.secondary))
                        .child(entry.description.clone()),
                    DSH_TYPE_SMALL,
                ),
                lang,
            ))
            .when(!entry.tags.is_empty(), |this| this.child(tags_row))
            .child(Self::modal_meta_row(
                palette,
                lang,
                text.id_label,
                entry.id.clone(),
                true,
                cx,
            ))
            .child(Self::modal_meta_row(
                palette,
                lang,
                text.version_label,
                entry.version.clone(),
                false,
                cx,
            ))
            .when_some(entry.checksum.clone(), |this, checksum| {
                this.child(Self::modal_meta_row(
                    palette,
                    lang,
                    text.checksum_label,
                    checksum,
                    true,
                    cx,
                ))
            })
            .child(
                div()
                    .v_flex()
                    .w_full()
                    .min_w_0()
                    .gap(px(DSH_SPACE_4))
                    .child(apply_type(
                        div()
                            .text_color(color(palette.label.secondary))
                            .child(text.instructions_label),
                        DSH_TYPE_MICRO,
                    ))
                    .when_some(instructions, |this, instructions| {
                        this.child(
                            div()
                                .id("market-detail-instructions")
                                .w_full()
                                .min_w_0()
                                .max_h(px(180.0))
                                .overflow_y_scroll()
                                .p(px(DSH_SPACE_10))
                                .rounded(px(DSH_RADIUS_MD))
                                .bg(color(palette.bg.layer_2))
                                .child(align_text(
                                    apply_type(
                                        div()
                                            .w_full()
                                            .min_w_0()
                                            .whitespace_normal()
                                            .text_color(color(palette.label.primary))
                                            .child(instructions),
                                        DSH_TYPE_SMALL,
                                    ),
                                    lang,
                                )),
                        )
                    })
                    .when(entry.instructions.is_none(), |this| {
                        this.child(apply_type(
                            div()
                                .whitespace_normal()
                                .text_color(color(palette.label.tertiary))
                                .child(text.no_instructions),
                            DSH_TYPE_SMALL,
                        ))
                    }),
            )
            .child(align_text(
                apply_type(
                    div()
                        .w_full()
                        .min_w_0()
                        .whitespace_normal()
                        .text_color(color(palette.label.tertiary))
                        .child(text.install_note),
                    DSH_TYPE_MICRO,
                ),
                lang,
            ))
            .when_some(installed_skill, |this, skill| {
                this.child(
                    div()
                        .v_flex()
                        .w_full()
                        .min_w_0()
                        .gap(px(DSH_SPACE_2))
                        .p(px(DSH_SPACE_10))
                        .rounded(px(DSH_RADIUS_MD))
                        .bg(color(palette.bg.layer_2))
                        .child(
                            div()
                                .flex_row_dir(cx)
                                .items_center()
                                .gap(px(DSH_SPACE_6))
                                .child(
                                    Icon::new(IconKind::CircleCheck)
                                        .size(16.0)
                                        .color(color(palette.accessible.success)),
                                )
                                .child(apply_type(
                                    div()
                                        .min_w_0()
                                        .whitespace_normal()
                                        .text_color(color(palette.accessible.success))
                                        .child(text.installed_title),
                                    DSH_TYPE_SMALL,
                                )),
                        )
                        .child(apply_type(
                            div()
                                .whitespace_normal()
                                .text_color(color(palette.label.secondary))
                                .child(skill.name.clone()),
                            DSH_TYPE_SMALL,
                        ))
                        .child(apply_type(
                            div()
                                .whitespace_normal()
                                .text_color(color(palette.label.secondary))
                                .child(text.installed_body),
                            DSH_TYPE_SMALL,
                        )),
                )
            })
            .when(installing, |this| {
                this.child(
                    div()
                        .flex_row_dir(cx)
                        .items_center()
                        .gap(px(DSH_SPACE_6))
                        .child(
                            Icon::new(IconKind::Spinner)
                                .size(14.0)
                                .color(color(palette.label.tertiary)),
                        )
                        .child(apply_type(
                            div()
                                .text_color(color(palette.label.secondary))
                                .child(text.installing),
                            DSH_TYPE_SMALL,
                        )),
                )
            })
            .when_some(install_error, |this, failure| {
                this.child(Self::detail_error_block(
                    palette,
                    text.install_failed_title,
                    failure_body(text, failure),
                    cx,
                ))
            })
            .into_any_element();

        let footer = div()
            .flex_row_dir(cx)
            .items_center()
            .justify_end()
            .flex_wrap()
            .gap(px(DSH_SPACE_8))
            .when(entry.installable && !installed_here, |this| {
                this.child(
                    Button::primary("market-install", palette)
                        .size(ButtonSize::Sm)
                        .icon(if installing {
                            IconKind::Spinner
                        } else {
                            IconKind::Download
                        })
                        .label(if installing {
                            text.installing
                        } else {
                            text.install_action
                        })
                        .disabled(installing)
                        .accessibility_id("market.detail.install")
                        .on_click(cx.listener(Self::on_install_click)),
                )
            })
            .child(
                Button::outline("market-detail-close", palette)
                    .size(ButtonSize::Sm)
                    .icon(IconKind::Close)
                    .label(text.close)
                    .disabled(installing)
                    .accessibility_id("market.detail.close")
                    .on_click(cx.listener(|this, _, _, cx| this.close_detail(cx))),
            )
            .into_any_element();

        let entity = cx.entity();
        Modal::new("market-detail", palette)
            .title(entry.name)
            .max_width(MARKET_DETAIL_WIDTH)
            .close_label(text.close)
            .on_close(move |_window, cx| {
                entity.update(cx, |page, cx| page.close_detail(cx));
            })
            .child(body)
            .footer(footer)
            .into_any_element()
    }

    fn content(
        &self,
        window: &mut Window,
        palette: DshPalette,
        lang: Lang,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        div()
            .v_flex()
            .w_full()
            .max_w(px(MARKET_CONTENT_WIDTH))
            .min_w_0()
            .gap(px(DSH_SPACE_16))
            .px(px(DSH_SPACE_24))
            .pt(px(DSH_SPACE_24))
            .pb(px(DSH_SPACE_32))
            .child(self.header(palette, lang))
            .child(self.toolbar(window, palette, lang, cx))
            .child(self.body(palette, lang, cx))
            .into_any_element()
    }
}

impl Render for MarketPage {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.ensure_inputs(window, cx);
        self.ensure_loaded(cx);
        let palette = self.theme.palette;
        let lang = self.lang;
        let content = self.content(window, palette, lang, cx);
        let modal = self
            .controller
            .selected_entry()
            .cloned()
            .map(|entry| self.detail_modal(palette, lang, entry, cx));
        div()
            .id("market-page")
            .accessibility_id("market-page")
            .relative()
            .v_flex()
            .flex_1()
            .min_h_0()
            .w_full()
            .overflow_hidden()
            .bg(color(palette.bg.base))
            .child(
                div()
                    .id("market-scroll")
                    .v_flex()
                    .items_center()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .overflow_y_scroll()
                    .child(content),
            )
            .when_some(modal, |this, modal| this.child(modal))
    }
}

// ---------------------------------------------------------------------------
// 测试：本地 fake，无网络、无窗口
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::future::Future;
    use std::pin::pin;
    use std::sync::{Arc, Mutex};
    use std::task::{Context, Poll, Waker};

    use chiron_client::{
        ClientError, MarketEntry, MarketKind, MarketPage as MarketCatalogPage, MarketQuery, Skill,
    };

    use super::{
        MARKET_PAGE_LIMIT, MarketController, MarketEvent, MarketFailure, MarketFuture, MarketLoad,
        MarketPage, MarketSource, MarketText, failure_body, failure_title, kind_icon, kind_text,
        market_text, skills_changed_event,
    };
    use crate::dsh_theme::dsh_theme_for;
    use crate::i18n::Lang;
    use crate::theme::ThemeName;

    struct FakeState {
        lists: VecDeque<Result<MarketCatalogPage, ClientError>>,
        installs: VecDeque<Result<Skill, ClientError>>,
        queries: Vec<MarketQuery>,
        install_ids: Vec<String>,
    }

    struct FakeSource {
        state: Mutex<FakeState>,
    }

    impl FakeSource {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                state: Mutex::new(FakeState {
                    lists: VecDeque::new(),
                    installs: VecDeque::new(),
                    queries: Vec::new(),
                    install_ids: Vec::new(),
                }),
            })
        }

        fn push_list(&self, result: Result<MarketCatalogPage, ClientError>) {
            self.state.lock().unwrap().lists.push_back(result);
        }

        fn push_install(&self, result: Result<Skill, ClientError>) {
            self.state.lock().unwrap().installs.push_back(result);
        }

        fn queries(&self) -> Vec<MarketQuery> {
            self.state.lock().unwrap().queries.clone()
        }

        fn install_ids(&self) -> Vec<String> {
            self.state.lock().unwrap().install_ids.clone()
        }
    }

    impl MarketSource for FakeSource {
        fn list_catalog(
            &self,
            query: MarketQuery,
        ) -> MarketFuture<'_, Result<MarketCatalogPage, ClientError>> {
            let mut state = self.state.lock().unwrap();
            state.queries.push(query);
            let result = state
                .lists
                .pop_front()
                .unwrap_or_else(|| Ok(MarketCatalogPage::default()));
            Box::pin(async move { result })
        }

        fn install_skill(&self, id: String) -> MarketFuture<'_, Result<Skill, ClientError>> {
            let mut state = self.state.lock().unwrap();
            state.install_ids.push(id);
            let result = state
                .installs
                .pop_front()
                .unwrap_or_else(|| Err(ClientError::Unsupported("no scripted install".to_owned())));
            Box::pin(async move { result })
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

    fn entry(id: &str, kind: MarketKind, installable: bool) -> MarketEntry {
        MarketEntry {
            id: id.to_owned(),
            name: format!("Entry {id}"),
            description: "A catalog entry".to_owned(),
            version: "1.0.0".to_owned(),
            kind,
            tags: vec!["test".to_owned()],
            instructions: installable.then(|| "Follow these instructions.".to_owned()),
            checksum: installable.then(|| format!("sha256:{}", "a".repeat(64))),
            installable,
        }
    }

    fn page(items: Vec<MarketEntry>, total: u64, offset: u32) -> MarketCatalogPage {
        MarketCatalogPage {
            items,
            total,
            limit: MARKET_PAGE_LIMIT,
            offset,
        }
    }

    fn installed_skill(id: &str, name: &str, enabled: bool) -> Skill {
        Skill {
            id: id.to_owned(),
            name: name.to_owned(),
            description: "A catalog entry".to_owned(),
            instructions: "Follow these instructions.".to_owned(),
            source: "manual".to_owned(),
            tags: vec!["test".to_owned()],
            enabled,
            created_at: 10,
            updated_at: 10,
        }
    }

    fn list_now(
        controller: &mut MarketController,
        source: &Arc<FakeSource>,
        offset: u32,
    ) -> Option<MarketEvent> {
        let generation = controller.begin_refresh().expect("refresh may start");
        let result = block_on(source.list_catalog(controller.query(offset)))
            .map_err(|error| MarketFailure::from_client_error(&error));
        controller.apply_list(generation, offset, result)
    }

    fn ready_controller(
        entries: Vec<MarketEntry>,
        total: u64,
    ) -> (MarketController, Arc<FakeSource>) {
        let source = FakeSource::new();
        source.push_list(Ok(page(entries, total, 0)));
        let mut controller = MarketController::new(source.clone());
        let event = list_now(&mut controller, &source, 0);
        assert!(event.is_none());
        assert_eq!(controller.phase(), MarketLoad::Ready);
        (controller, source)
    }

    fn status(status: u16, code: Option<&str>) -> ClientError {
        ClientError::HttpStatus {
            status,
            code: code.map(str::to_owned),
            message: None,
        }
    }

    #[test]
    fn texts_are_complete_in_all_three_languages() {
        for lang in [Lang::ZhCn, Lang::EnUs, Lang::Ar] {
            let text = market_text(lang);
            for value in [
                text.title,
                text.subtitle,
                text.search_placeholder,
                text.empty_title,
                text.empty_body,
                text.no_results_title,
                text.catalog_note,
                text.remote_note,
                text.error_title,
                text.error_not_configured,
                text.error_index_invalid,
                text.install_action,
                text.installed_title,
                text.install_note,
            ] {
                assert!(!value.trim().is_empty(), "empty text in {lang:?}");
            }
        }
        let zh = market_text(Lang::ZhCn);
        let en = market_text(Lang::EnUs);
        let ar = market_text(Lang::Ar);
        assert_eq!(zh.title, "市场");
        assert_eq!(en.title, "Market");
        assert_eq!(ar.title, "السوق");
        assert!(Lang::Ar.is_rtl());
        assert!(zh.remote_note.contains("尚未实现"));
        assert!(en.remote_note.contains("Not implemented"));
        assert_eq!(kind_text(en, MarketKind::Skill), "Skill");
        assert_eq!(kind_text(ar, MarketKind::Agent), "وكيل");
        assert_eq!(
            kind_icon(MarketKind::Skill),
            crate::icons::IconKind::Sparkles
        );
        assert_eq!(kind_icon(MarketKind::Agent), crate::icons::IconKind::Bot);
        assert_eq!(
            kind_icon(MarketKind::Plugin),
            crate::icons::IconKind::Wrench
        );
    }

    #[test]
    fn failure_mapping_separates_unconfigured_index_invalid_and_auth_states() {
        assert_eq!(
            MarketFailure::from_client_error(&status(503, Some("market_not_configured"))),
            MarketFailure::NotConfigured
        );
        assert_eq!(
            MarketFailure::from_client_error(&status(503, Some("market_index_unavailable"))),
            MarketFailure::IndexUnavailable
        );
        assert_eq!(
            MarketFailure::from_client_error(&status(422, Some("market_index_invalid"))),
            MarketFailure::IndexInvalid
        );
        assert_eq!(
            MarketFailure::from_client_error(&status(400, Some("not_installable"))),
            MarketFailure::NotInstallable
        );
        assert_eq!(
            MarketFailure::from_client_error(&status(400, None)),
            MarketFailure::InvalidRequest
        );
        assert_eq!(
            MarketFailure::from_client_error(&status(403, None)),
            MarketFailure::Forbidden
        );
        assert_eq!(
            MarketFailure::from_client_error(&status(401, None)),
            MarketFailure::Unauthenticated
        );
        assert_eq!(
            MarketFailure::from_client_error(&status(404, None)),
            MarketFailure::NotFound
        );
        assert_eq!(
            MarketFailure::from_client_error(&status(409, Some("conflict"))),
            MarketFailure::Conflict
        );
        assert_eq!(
            MarketFailure::from_client_error(&status(500, None)),
            MarketFailure::Storage
        );
        assert_eq!(
            MarketFailure::from_client_error(&status(503, None)),
            MarketFailure::Storage
        );
        assert_eq!(
            MarketFailure::from_client_error(&ClientError::Transport {
                kind: chiron_client::TransportErrorKind::Connect,
                message: "x".to_owned(),
            }),
            MarketFailure::Network
        );
        assert_eq!(
            MarketFailure::from_client_error(&ClientError::Unsupported("x".to_owned())),
            MarketFailure::Unsupported
        );
        let text: MarketText = market_text(Lang::EnUs);
        assert_eq!(
            failure_title(text, MarketFailure::NotConfigured),
            text.not_configured_title
        );
        assert_eq!(
            failure_body(text, MarketFailure::IndexInvalid),
            text.error_index_invalid
        );
        assert_eq!(
            failure_body(text, MarketFailure::Conflict),
            text.error_conflict
        );
    }

    #[test]
    fn catalog_search_filters_pagination_and_errors_are_real() {
        let source = FakeSource::new();
        source.push_list(Ok(page(
            vec![
                entry("one", MarketKind::Skill, true),
                entry("two", MarketKind::Agent, false),
            ],
            3,
            0,
        )));
        let mut controller = MarketController::new(source.clone());
        assert_eq!(controller.phase(), MarketLoad::Idle);
        assert!(controller.begin_load_more().is_none());
        assert_eq!(list_now(&mut controller, &source, 0), None);
        assert_eq!(controller.phase(), MarketLoad::Ready);
        assert_eq!(controller.total(), 3);
        assert!(controller.has_more());
        assert_eq!(controller.items().len(), 2);
        assert_eq!(
            source.queries().last(),
            Some(&MarketQuery::new().with_pagination(MARKET_PAGE_LIMIT, 0))
        );

        // Real server-side filter params are sent on the next request.
        controller.set_search("  review ");
        controller.set_kind(Some(MarketKind::Agent));
        source.push_list(Ok(page(vec![entry("two", MarketKind::Agent, false)], 1, 0)));
        let event = list_now(&mut controller, &source, 0);
        assert!(event.is_none());
        let query = source.queries().last().cloned().expect("query");
        assert_eq!(query.search.as_deref(), Some("review"));
        assert_eq!(query.kind, Some(MarketKind::Agent));
        assert_eq!(query.limit, MARKET_PAGE_LIMIT);
        assert!(!controller.has_more());
        controller.clear_filters();
        assert!(!controller.has_active_filters());

        // Load-more uses the current item count as offset and appends without duplicates.
        source.push_list(Ok(page(
            vec![
                entry("one", MarketKind::Skill, true),
                entry("two", MarketKind::Agent, false),
            ],
            3,
            0,
        )));
        list_now(&mut controller, &source, 0);
        let (generation, offset) = controller.begin_load_more().expect("more available");
        assert_eq!(offset, 2);
        assert!(controller.begin_load_more().is_none(), "single-flight");
        source.push_list(Ok(page(
            vec![
                entry("two", MarketKind::Agent, false),
                entry("three", MarketKind::Plugin, false),
            ],
            3,
            0,
        )));
        let result = block_on(source.list_catalog(controller.query(offset)))
            .map_err(|error| MarketFailure::from_client_error(&error));
        controller.apply_list(generation, offset, result);
        assert_eq!(controller.items().len(), 3);
        assert_eq!(controller.items()[2].id, "three");
        assert!(!controller.loading_more());
        assert!(!controller.has_more());
        assert_eq!(source.queries().last().expect("query").offset, 2);

        // An explicit unconfigured index is a failure, never a fake empty catalog.
        source.push_list(Err(status(503, Some("market_not_configured"))));
        let generation = controller.begin_refresh().expect("refresh");
        let result = block_on(source.list_catalog(controller.query(0)))
            .map_err(|error| MarketFailure::from_client_error(&error));
        assert_eq!(controller.apply_list(generation, 0, result), None);
        assert_eq!(
            controller.phase(),
            MarketLoad::Failed(MarketFailure::NotConfigured)
        );
        assert!(controller.items().is_empty());
        assert_eq!(controller.total(), 0);

        // 401 emits the host event and clears the page.
        source.push_list(Err(status(401, Some("unauthorized"))));
        let generation = controller.begin_refresh().expect("refresh");
        let result = block_on(source.list_catalog(controller.query(0)))
            .map_err(|error| MarketFailure::from_client_error(&error));
        assert_eq!(
            controller.apply_list(generation, 0, result),
            Some(MarketEvent::Unauthenticated)
        );
        assert_eq!(
            controller.phase(),
            MarketLoad::Failed(MarketFailure::Unauthenticated)
        );
        assert!(controller.items().is_empty());
    }

    #[test]
    fn stale_responses_are_ignored() {
        let source = FakeSource::new();
        let mut controller = MarketController::new(source);
        let old = controller.begin_refresh().expect("old generation");
        let _new = controller.begin_refresh().expect("new generation");
        assert_eq!(
            controller.apply_list(
                old,
                0,
                Ok(page(vec![entry("old", MarketKind::Skill, false)], 1, 0))
            ),
            None
        );
        assert_eq!(controller.phase(), MarketLoad::Loading);
        assert!(controller.items().is_empty());
    }

    #[test]
    fn detail_and_install_state_machine_persists_only_real_results() {
        let (mut controller, source) = ready_controller(
            vec![
                entry("skill-one", MarketKind::Skill, true),
                entry("agent-one", MarketKind::Agent, false),
            ],
            2,
        );
        assert!(!controller.open_detail("missing"));
        assert!(controller.open_detail("agent-one"));
        assert!(
            controller.begin_install("agent-one").is_none(),
            "a non-installable entry must never start an install request"
        );
        assert!(
            controller.begin_install("skill-one").is_none(),
            "only the detail entry may be installed"
        );
        assert!(controller.open_detail("skill-one"));
        let (epoch, id) = controller
            .begin_install("skill-one")
            .expect("real install may start");
        assert_eq!(id, "skill-one");
        assert!(controller.is_installing_entry("skill-one"));
        assert!(
            controller.begin_install("skill-one").is_none(),
            "install is single-flight"
        );
        assert!(
            controller.begin_refresh().is_none(),
            "catalog refresh must not overwrite an in-flight install"
        );
        assert!(
            !controller.close_detail(),
            "detail stays open while installing"
        );

        source.push_install(Ok(installed_skill("skill_new", "Entry skill-one", false)));
        let result = block_on(source.install_skill(id.clone()))
            .map_err(|error| MarketFailure::from_client_error(&error));
        let previous_installed = controller.installed_skill().map(|skill| skill.id.clone());
        assert_eq!(controller.apply_install(epoch, &id, result), None);
        assert_eq!(
            skills_changed_event(
                previous_installed.as_deref(),
                controller.installed_skill().map(|skill| skill.id.as_str()),
            ),
            Some(MarketEvent::SkillsChanged),
            "real install success must produce the cross-page cache event"
        );
        assert_eq!(controller.installed_entry_id(), Some("skill-one"));
        let installed = controller.installed_skill().expect("real installed skill");
        assert_eq!(installed.id, "skill_new");
        assert!(!installed.enabled, "installed skills start disabled");
        assert_eq!(source.install_ids(), vec!["skill-one".to_owned()]);
        assert!(
            controller.begin_install("skill-one").is_none(),
            "a successful install is not offered again in this page instance"
        );

        // A real conflict is an error and never replaces the existing skill.
        let (mut conflicting, conflict_source) =
            ready_controller(vec![entry("skill-one", MarketKind::Skill, true)], 1);
        assert!(conflicting.open_detail("skill-one"));
        let (epoch, id) = conflicting
            .begin_install("skill-one")
            .expect("install may start");
        conflict_source.push_install(Err(status(409, Some("conflict"))));
        let result = block_on(conflict_source.install_skill(id.clone()))
            .map_err(|error| MarketFailure::from_client_error(&error));
        assert_eq!(conflicting.apply_install(epoch, &id, result), None);
        assert_eq!(
            skills_changed_event(
                None,
                conflicting.installed_skill().map(|skill| skill.id.as_str())
            ),
            None,
            "a conflict must not claim Skills changed"
        );
        assert_eq!(conflicting.install_error(), Some(MarketFailure::Conflict));
        assert!(conflicting.installed_skill().is_none());
        assert_eq!(conflicting.installed_entry_id(), None);
        assert!(!conflicting.is_installing());

        // 401 during install emits the auth event and drops the visible catalog.
        let (mut unauthorized, auth_source) =
            ready_controller(vec![entry("skill-one", MarketKind::Skill, true)], 1);
        assert!(unauthorized.open_detail("skill-one"));
        let (epoch, id) = unauthorized
            .begin_install("skill-one")
            .expect("install may start");
        auth_source.push_install(Err(status(401, Some("unauthorized"))));
        let result = block_on(auth_source.install_skill(id.clone()))
            .map_err(|error| MarketFailure::from_client_error(&error));
        assert_eq!(
            unauthorized.apply_install(epoch, &id, result),
            Some(MarketEvent::Unauthenticated)
        );
        assert_eq!(
            unauthorized.phase(),
            MarketLoad::Failed(MarketFailure::Unauthenticated)
        );
        assert!(unauthorized.items().is_empty());
        assert!(unauthorized.selected_id().is_none());
    }

    #[test]
    fn page_exposes_theme_language_setters_and_source_controller() {
        let source = FakeSource::new();
        let mut page = MarketPage::with_source(
            source.clone(),
            dsh_theme_for(ThemeName::ChironDark),
            Lang::EnUs,
        );
        assert_eq!(page.theme_name(), ThemeName::ChironDark);
        assert!(!page.set_theme(ThemeName::ChironDark));
        assert!(page.set_theme(ThemeName::ChironLight));
        assert_eq!(page.theme_name(), ThemeName::ChironLight);
        assert!(!page.set_lang(Lang::EnUs));
        assert!(page.set_lang(Lang::Ar));
        assert_eq!(page.controller().phase(), MarketLoad::Idle);
    }
}
