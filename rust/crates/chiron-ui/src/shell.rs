//! 可交互应用壳：DSH AppFrame 的 Header / Sidebar / 页面区域、主题/语言切换、
//! RTL 与命令面板。展示层拆分在 `shell/{sidebar,pages,chat_view,composer,layout}.rs`。
//!
//! 控件消费 [`crate::dsh_theme`] 的 [`DshTheme`]/[`crate::dsh_theme::DshPalette`]、
//! `dsh_tokens` 几何角色与 `components` 原语；[`ChironTheme`] 仅保留为兼容公共 API。
//! 桌面端与 wasm 共用同一份状态与渲染逻辑。

use std::collections::HashSet;
use std::sync::Arc;

use chiron_client::{AuthUser, ChironClient, SessionSummary};
use gpui_kit::base::{LayoutDirection, LogicalStyledExt as _, StyledExt as _};
use gpui_kit::component::input::{InputEvent, InputState, TextareaState};
use gpui_kit::prelude::{
    FluentBuilder as _, InteractiveElement as _, StatefulInteractiveElement as _,
};
use gpui_kit::*;

use crate::chat::chat_attachments::{
    self, AttachmentContentOutcome, AttachmentContentTicket, AttachmentFailure, AttachmentLabel,
    AttachmentOrphan, AttachmentPreviewCache, AttachmentProblem, AttachmentUploadOutcome,
    AttachmentUploadTicket,
};
use crate::chat::{
    self, ApprovalDecision, ApprovalRequest, ChatState, TurnRequest, format_session_time,
};
use crate::dsh_theme::{DshTheme, dsh_theme_for};
use crate::i18n::{Lang, Msg, tr};
use crate::pages::not_found::{NotFoundState, resolve_route};
use crate::pages::schema_mismatch::ServerMetaProbe;
use crate::pages::settings::{ConnectionMode, ConnectionSettingsSource};
use crate::pages::startup_center::{ConnectionView, StartupCenterState};
use crate::pages::welcome::WelcomeState;
use crate::theme::{ChironTheme, ThemeName, theme_for};
#[cfg(test)]
use crate::tokens::{LINE_HEIGHT_NORMAL, hex_to_rgb_u32, hex_to_u32};

mod chat_attachment_picker;
mod chat_attachment_view;
mod chat_markdown;
mod chat_view;
mod composer;
mod layout;
mod page_host;
mod pages;
mod sidebar;

use chat_attachment_picker::PickedOutcome;
use page_host::PageHost;

actions!(chiron_ui, [ToggleCommandPalette]);

/// 侧栏主导航项（顺序与 PRD §7.3 页面矩阵一致）。
pub const NAV_ITEMS: &[Msg] = &[
    Msg::NavHome,
    Msg::NavChat,
    Msg::NavWorkbench,
    Msg::NavKnowledge,
    Msg::NavMemory,
    Msg::NavSkills,
    Msg::NavAgents,
    Msg::NavPlugins,
    Msg::NavMarket,
    Msg::NavMedia,
    Msg::NavNotifications,
    Msg::NavBilling,
    Msg::NavModels,
    Msg::NavProfile,
    Msg::NavSettings,
    Msg::NavAdmin,
];

/// 可由 Shell 路由/命令面板打开、但不出现在侧栏 16 项里的补充页面。
/// `NotFound` 只能经未知路由进入，不能作为普通导航命令。
const EXTRA_NAV_ITEMS: &[Msg] = &[Msg::Welcome, Msg::StartupCenter, Msg::NotFound];

/// 命令面板里可搜索的补充命令。仅在输入非空且匹配时追加，保证空查询仍严格等于
/// [`NAV_ITEMS`]（16 项）的既有契约。
const COMMAND_PAGES: &[Msg] = &[Msg::Welcome, Msg::StartupCenter];

struct ShellBindingsInstalled;
impl Global for ShellBindingsInstalled {}

/// 注册命令面板快捷键；幂等，供 [`crate::init`] 与壳首次渲染共用。
pub(crate) fn install_bindings(cx: &mut App) {
    if cx.has_global::<ShellBindingsInstalled>() {
        return;
    }
    cx.bind_keys([
        KeyBinding::new("ctrl-k", ToggleCommandPalette, None),
        KeyBinding::new("ctrl-shift-p", ToggleCommandPalette, None),
    ]);
    cx.set_global(ShellBindingsInstalled);
}

/// 把界面的 RTL 状态同步到 gpui-kit 的全局布局方向。
fn sync_layout_direction(lang: Lang, cx: &mut App) {
    let direction = if lang.is_rtl() {
        LayoutDirection::Rtl
    } else {
        LayoutDirection::Ltr
    };
    direction.set_global(cx);
}

/// 十六进制令牌 → `gpui::rgb` 需要的 `0x00RRGGBB`；非法令牌回退为黑色。
#[cfg(test)]
fn color_u32(hex: &str) -> u32 {
    hex_to_rgb_u32(hex).unwrap_or(0)
}

/// 十六进制令牌 → `gpui::rgba` 需要的 `0xRRGGBBAA`；非法令牌回退为透明。
#[cfg(test)]
fn color_rgba(hex: &str) -> u32 {
    hex_to_u32(hex).unwrap_or(0)
}

/// 会话标题；服务端返回空标题时回退显示会话 id，不编造标题。
fn session_title(session: &SessionSummary) -> String {
    let title = session.title.trim();
    if title.is_empty() {
        session.id.clone()
    } else {
        title.to_owned()
    }
}

/// 会话时间：优先最后更新时间，缺失时回退创建时间。
fn session_time(session: &SessionSummary) -> Option<String> {
    format_session_time(session.updated_at).or_else(|| format_session_time(session.created_at))
}

/// 工具卡中长参数/结果的展示摘要：保留前 `max_chars` 个字符并追加省略号。
///
/// 完整文本仍保存在 [`ToolCallCard`] 中，这里只限制单张卡片占用的渲染空间。
#[cfg(test)]
fn tool_text_summary(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        text.to_owned()
    } else {
        let mut summary: String = text.chars().take(max_chars).collect();
        summary.push('…');
        summary
    }
}

/// 共享的长文本换行样式：显式 `whitespace_normal`、相对行高、填满宽度并允许 flex 收缩。
///
/// GPUI 0.3（gpui-kit 1.2）在 `WhiteSpace::Normal` 且可用宽度确定时按 UAX #14 断行；
/// URL、路径、连续 ASCII 等没有断行机会的超长 token 会按字素边界应急断行，因此不需要额外
/// 的 CSS `word-break` 能力。前提是外层 flex 链每级都有确定宽度（`min_w_0`），否则文本的
/// 最小内容宽度会把右侧详情面板撑出视口，再被父级 `overflow_hidden` 横向裁掉。
#[cfg(test)]
fn wrap_text_block<T: gpui_kit::Styled>(element: T, line_height: f32) -> T {
    element
        .w_full()
        .min_w_0()
        .whitespace_normal()
        .line_height(relative(line_height))
}

fn page_matches(lang: Lang, msg: Msg, query: &str) -> bool {
    let haystack = format!("{} {}", tr(lang, msg), msg.key()).to_lowercase();
    query
        .split_whitespace()
        .all(|term| haystack.contains(&term.to_lowercase()))
}

/// 应用壳视图。
///
/// 纯状态可在无窗口环境测试；[`Render`] 把状态映射为可点击、可键盘操作的界面。
pub struct AppShell {
    theme: ChironTheme,
    dsh: DshTheme,
    lang: Lang,
    active: Msg,
    palette_open: bool,
    palette_query: String,
    palette_selected: usize,
    focus_handle: Option<FocusHandle>,
    client: Option<Arc<dyn ChironClient>>,
    /// Remote deployments have no local-owner bootstrap endpoint.
    disable_local_owner_login: bool,
    /// Desktop-only config.json connection editor; web leaves this unset.
    connection_settings_source: Option<Arc<dyn ConnectionSettingsSource>>,
    chat: ChatState,
    hydration_started: bool,
    /// 当前 hydration 的代号；登出/新登录后旧请求结果必须被丢弃。
    hydration_serial: u64,
    chat_scroll: ScrollHandle,
    input_state: Option<Entity<TextareaState>>,
    input_placeholder_lang: Option<Lang>,
    pending_input_clear: bool,
    _input_subscription: Option<Subscription>,
    /// 当前审批参数编辑框；一次只允许编辑一张工具卡。
    approval_edit_input: Option<ApprovalEditInput>,
    /// 侧栏会话行内重命名输入框；同一时刻最多一个。
    session_rename_input: Option<SessionRenameInput>,
    /// 当前回合的会话级 SSE 消费任务；丢弃任务会取消 future 并关闭其订阅流。
    stream_task: Option<Task<()>>,
    /// 当前生成回合的思考过程块是否展开；新回合开始时重置为展开。
    thinking_open: bool,
    /// 历史消息附件真实内容的加载缓存（按会话隔离；迟到的下载结果由 token 丢弃）。
    chat_attachment_previews: AttachmentPreviewCache,
    /// 侧栏显式折叠覆盖；`None` 表示按窗口宽度自动折叠（`<1024`）。
    sidebar_collapsed_override: Option<bool>,
    /// 最近一次渲染/显式设置的窗口宽度，用于无窗口测试与窄视口自动折叠。
    viewport_width: f32,
    /// 导航分组收起位图；一个分组一个 bit。
    nav_groups_collapsed: u8,
    /// 当前回合临时工具行按工具调用 id 记录展开状态。
    expanded_tool_cards: HashSet<String>,
    /// 历史工具行按渲染行索引记录展开状态。
    expanded_history_tools: HashSet<usize>,
    /// 已认证用户；登录事件与 Chat hydration 都会同步该字段。
    auth_user: Option<AuthUser>,
    /// 本地会话是否已结束；为真时根视图挂载完整登录页而不是 AppFrame。
    auth_required: bool,
    /// 独立页面实体宿主（Home/Settings/Workbench/Profile/Billing/Models/
    /// Notifications/Knowledge/Memory/Skills/Agents/Plugins/Market/Admin/Media/Login）。
    pages: PageHost,
    /// 最近一次真实 `/v1/meta` 探测状态（Shell 启动探测、重试与页面状态共用）。
    server_meta: ServerMetaProbe,
    /// 是否正在重新探测；保留上次结果直到新回包落地。
    server_meta_refreshing: bool,
    /// 探测代号；登出/重试后的迟到回包必须被丢弃。
    server_meta_serial: u64,
    /// 首次渲染是否已经启动探测。
    server_meta_started: bool,
    /// 明确探测到协议不兼容后阻塞普通页面；仅真正兼容的结果解除（未知结果不解除）。
    schema_blocked: bool,
    /// 未认证根视图是否已经离开 Welcome 进入登录页。
    welcome_dismissed: bool,
    /// 已认证零会话时 Welcome 是否已经自动显示过，避免重复抢占导航。
    welcome_auto_shown: bool,
    /// 未认证根视图是否显示预认证设置（来自 Welcome/SchemaMismatch 的真实设置入口）。
    auth_settings_open: bool,
    /// 最近一次未知路由请求，供 404 页面展示。
    not_found: NotFoundState,
}

/// 一张工具卡的审批参数编辑输入框及其文本订阅。
struct ApprovalEditInput {
    tool_call_id: String,
    state: Entity<TextareaState>,
    placeholder_lang: Lang,
    _subscription: Subscription,
}

/// 侧栏行内重命名输入框及其文本订阅。
struct SessionRenameInput {
    session_id: String,
    state: Entity<InputState>,
    placeholder_lang: Lang,
    _subscription: Subscription,
}

impl AppShell {
    /// 按主题名与语言创建壳视图；默认选中首页。
    pub fn new(theme: ThemeName, lang: Lang) -> Self {
        let theme = theme_for(theme);
        let dsh = dsh_theme_for(theme.name);
        Self {
            theme,
            dsh,
            lang,
            active: NAV_ITEMS.first().copied().unwrap_or(Msg::NavHome),
            palette_open: false,
            palette_query: String::new(),
            palette_selected: 0,
            focus_handle: None,
            client: None,
            disable_local_owner_login: false,
            connection_settings_source: None,
            chat: ChatState::new(),
            hydration_started: false,
            hydration_serial: 0,
            chat_scroll: ScrollHandle::new(),
            input_state: None,
            input_placeholder_lang: None,
            pending_input_clear: false,
            _input_subscription: None,
            approval_edit_input: None,
            session_rename_input: None,
            stream_task: None,
            thinking_open: true,
            chat_attachment_previews: AttachmentPreviewCache::default(),
            sidebar_collapsed_override: None,
            viewport_width: 1440.0,
            nav_groups_collapsed: 0,
            expanded_tool_cards: HashSet::new(),
            expanded_history_tools: HashSet::new(),
            auth_user: None,
            auth_required: false,
            pages: PageHost::default(),
            server_meta: ServerMetaProbe::Unavailable {
                message: "no client is attached".to_owned(),
            },
            server_meta_refreshing: false,
            server_meta_serial: 0,
            server_meta_started: false,
            schema_blocked: false,
            welcome_dismissed: false,
            welcome_auto_shown: false,
            auth_settings_open: false,
            not_found: NotFoundState::default(),
        }
    }

    /// 创建注入 `client` 的壳视图：首次渲染时自动异步加载当前用户、会话列表，
    /// 以及默认选中会话的消息转录。
    ///
    /// 未调用本构造函数的旧调用方保持 [`AppShell::new`] 的静态行为，不发出任何请求。
    /// `client` 以 trait object 注入，测试可使用内存实现；浏览器环境缺少必要传输能力时，
    /// 加载失败会在 Chat 页显示可重试的错误。
    pub fn with_client(theme: ThemeName, lang: Lang, client: Arc<dyn ChironClient>) -> Self {
        Self {
            client: Some(client),
            chat: ChatState::loading(),
            server_meta: ServerMetaProbe::Loading,
            ..Self::new(theme, lang)
        }
    }

    /// Configure whether the login page may offer loopback local-owner bootstrap.
    ///
    /// Remote connections must pass `false`; local desktop and web keep `true`.
    pub fn set_local_owner_login_enabled(&mut self, enabled: bool) {
        self.disable_local_owner_login = !enabled;
    }

    /// Inject the desktop host's real `config.json` connection settings source.
    ///
    /// Without a source the Settings page does not render connection controls.
    pub fn set_connection_settings_source(&mut self, source: Arc<dyn ConnectionSettingsSource>) {
        self.connection_settings_source = Some(source);
    }

    /// 当前主题。
    pub fn theme(&self) -> &ChironTheme {
        &self.theme
    }

    /// 应用一个已确认/本地的主题（不发起持久化）。UI 入口应调用
    /// `PageHost` 的偏好请求方法，由 SettingsPage 统一保存。
    pub fn set_theme(&mut self, name: ThemeName) {
        self.theme = theme_for(name);
        self.dsh = dsh_theme_for(name);
    }

    /// 下一次主题切换的目标（`Chiron Light` ↔ `Chiron Dark`）。
    fn next_theme(&self) -> ThemeName {
        if self.theme.is_dark() {
            ThemeName::ChironLight
        } else {
            ThemeName::ChironDark
        }
    }

    /// 当前语言。
    pub fn lang(&self) -> Lang {
        self.lang
    }

    /// 应用一个已确认/本地的语言（不发起持久化）；UI 入口应调用 `PageHost`
    /// 的偏好请求方法。`ar` 由 [`Lang::is_rtl`] 标记为 RTL。
    pub fn set_lang(&mut self, lang: Lang) {
        self.lang = lang;
    }

    /// 当前选中的导航项。
    pub fn active(&self) -> Msg {
        self.active
    }

    /// 选中一个导航项。
    pub fn select(&mut self, msg: Msg) {
        self.active = msg;
    }

    /// 按 `Msg` 切换到导航页面；接受 `NAV_ITEMS` 中的 16 个页面与 Welcome/StartupCenter/404
    /// 等补充页面，并收起命令面板。`Send` 等非页面消息仍返回 `false`。
    ///
    /// 返回是否真的切换了当前页。页面实体/回调可把目标 `Msg` 交回壳的这一入口。
    pub fn navigate_to(&mut self, msg: Msg) -> bool {
        if !NAV_ITEMS.contains(&msg) && !EXTRA_NAV_ITEMS.contains(&msg) {
            return false;
        }
        let changed = self.active != msg;
        self.active = msg;
        if msg != Msg::NotFound {
            self.not_found = NotFoundState::default();
        }
        self.close_palette();
        changed
    }

    /// 解析一个页面路由/id 并导航；未知路由进入明确的 404 页面。
    ///
    /// 返回最终选中的页面消息（已知页面或 [`Msg::NotFound`]）。旧链接/失效页面 id 的宿主
    /// 入口应调用本方法，而不是静默回退到首页。
    pub fn open_route(&mut self, route: &str) -> Msg {
        match resolve_route(route) {
            Some(msg) => {
                self.navigate_to(msg);
                msg
            }
            None => self.show_not_found(route),
        }
    }

    /// 直接显示 404 并记录请求的路由；供无法解析的页面 id 使用。
    pub fn show_not_found(&mut self, route: impl Into<String>) -> Msg {
        self.not_found = NotFoundState::new(route);
        self.active = Msg::NotFound;
        self.close_palette();
        Msg::NotFound
    }

    /// 最近一次 404 请求的路由（空/无则 `None`）。
    pub fn not_found_route(&self) -> Option<&str> {
        self.not_found.route()
    }

    /// 最近一次 `/v1/meta` 探测状态。
    pub fn server_meta_probe(&self) -> &ServerMetaProbe {
        &self.server_meta
    }

    /// 是否因明确的协议不兼容而阻塞普通页面（仅“真正兼容”的结果会解除）。
    pub fn schema_blocked(&self) -> bool {
        self.schema_blocked
    }

    /// 打开一个已有会话并切到 Chat：选中、必要时加载消息、滚到底部。
    ///
    /// 供 Home/Notifications 等页面的导航回调调用（页面本身不持有 `Context<AppShell>`，
    /// 因此页面应暴露“打开会话”事件，由 root/集成层在监听器里调用本方法）。返回 `false`
    /// 表示会话 id 不在当前列表中或尚未加载会话列表，调用方应显示真实失败或空态。
    pub fn open_chat_session(&mut self, session_id: &str, cx: &mut Context<Self>) -> bool {
        if self.auth_required {
            return false;
        }
        let Some(changed) = self.stage_chat_session(session_id) else {
            return false;
        };
        let needs_load = changed
            || !matches!(
                self.chat.message_phase(),
                chat::MessagePhase::Ready | chat::MessagePhase::Loading
            );
        if needs_load {
            self.start_message_load(cx);
        }
        self.chat_scroll.scroll_to_bottom();
        cx.notify();
        true
    }

    /// 只更新导航与选中态，不派发异步加载；供 [`Self::open_chat_session`] 与无窗口测试复用。
    fn stage_chat_session(&mut self, session_id: &str) -> Option<bool> {
        let changed = self.chat.selected_id() != Some(session_id);
        if !self.chat.select(session_id) {
            return None;
        }
        self.navigate_to(Msg::NavChat);
        Some(changed)
    }

    /// 已认证且真实会话列表为空时，把首次启动/首次使用引导带到内建 Welcome 页。
    ///
    /// 只在一次 Shell 生命周期内自动触发一次，且只从初始的 Home/Chat 自动切走；
    /// 用户主动导航到其他页面或已看过欢迎页后，不再抢占当前导航。是否真的“零会话”
    /// 来自 hydration 的真实 `list_sessions` 结果，不在本地伪造。
    fn maybe_show_welcome(&mut self) {
        if self.welcome_auto_shown || self.auth_required {
            return;
        }
        if !matches!(self.chat.phase(), chat::ChatPhase::Ready) || !self.chat.sessions().is_empty()
        {
            return;
        }
        if !matches!(self.active, Msg::NavHome | Msg::NavChat) {
            return;
        }
        self.welcome_auto_shown = true;
        self.active = Msg::Welcome;
        self.close_palette();
    }

    /// 当前 Chat 页的用户/会话加载状态；未注入 client 时为
    /// [`crate::chat::ChatPhase::Static`]。
    pub fn chat_state(&self) -> &ChatState {
        &self.chat
    }

    /// 注入的真实客户端句柄；未注入（静态壳）时为 `None`。页面集成可据此构造
    /// 独立页面实体，或把同一句柄传给不持有导航状态的页面视图函数。
    pub fn client(&self) -> Option<Arc<dyn ChironClient>> {
        self.client.clone()
    }

    /// 运行中进程的连接方式（来自桌面宿主注入的真实 config.json 读取器）。
    fn connection_view(&self) -> ConnectionView {
        match self.connection_settings_source.as_ref() {
            Some(source) => match source.load() {
                Ok(settings) => match settings.mode {
                    ConnectionMode::Local => ConnectionView::Local,
                    ConnectionMode::Remote => ConnectionView::Remote {
                        api_url: settings.api_url,
                    },
                },
                Err(error) => ConnectionView::Unknown {
                    reason: Some(error),
                },
            },
            None => ConnectionView::Unknown { reason: None },
        }
    }

    /// Welcome 页面状态快照：只包含真实连接/探测/身份信息。
    fn welcome_state(&self) -> WelcomeState {
        let signed_in_as = if self.auth_required {
            None
        } else {
            self.auth_user
                .as_ref()
                .map(crate::chat::user_display_name)
                .or_else(|| self.chat.user().map(crate::chat::user_display_name))
                .filter(|name| !name.trim().is_empty())
        };
        WelcomeState {
            auth_required: self.auth_required,
            signed_in_as,
            connection: self.connection_view(),
            server_meta: self.server_meta.clone(),
            probe_refreshing: self.server_meta_refreshing
                || matches!(&self.server_meta, ServerMetaProbe::Loading),
        }
    }

    /// StartupCenter 页面状态快照。宿主目前没有最近启动记录，因此诚实为 `None`。
    fn startup_center_state(&self) -> StartupCenterState {
        StartupCenterState {
            version: crate::VERSION.to_owned(),
            connection: self.connection_view(),
            server_meta: self.server_meta.clone(),
            probe_refreshing: self.server_meta_refreshing
                || matches!(&self.server_meta, ServerMetaProbe::Loading),
            recent_startup: None,
        }
    }

    /// 是否处于未认证/已登出状态；为真时根视图挂载完整 LoginPage。
    pub fn auth_required(&self) -> bool {
        self.auth_required
    }

    /// 当前已记录的真实认证用户（登录事件或 Chat hydration 同步）。
    pub fn auth_user(&self) -> Option<&AuthUser> {
        self.auth_user.as_ref()
    }

    /// 最近一次渲染使用的窗口宽度（逻辑像素），供页面布局复用同一断点。
    pub fn viewport_width(&self) -> f32 {
        self.viewport_width
    }

    /// 当前 DSH 语义主题（颜色/明暗），新渲染层直接消费它。
    pub fn dsh_theme(&self) -> DshTheme {
        self.dsh
    }

    /// 侧栏当前是否处于 rail；宽度由 `<1024` 自动折叠或显式覆盖决定。
    pub fn sidebar_collapsed(&self) -> bool {
        layout::sidebar_collapsed_for_width(self.viewport_width, self.sidebar_collapsed_override)
    }

    /// 显式折叠/展开侧栏；覆盖窗口宽度触发的自动折叠。
    pub fn set_sidebar_collapsed(&mut self, collapsed: bool) {
        self.sidebar_collapsed_override = Some(collapsed);
    }

    /// 在展开与 56px rail 之间切换。
    pub fn toggle_sidebar(&mut self) {
        let next = !self.sidebar_collapsed();
        self.set_sidebar_collapsed(next);
    }

    /// 更新布局使用的窗口宽度（渲染时自动同步；无窗口测试可直接调用）。
    pub fn set_viewport_width(&mut self, width: f32) {
        self.viewport_width = width.max(0.0);
    }

    /// 侧栏导航分组是否收起。
    pub(super) fn is_nav_group_collapsed(&self, index: usize) -> bool {
        index < 8 && (self.nav_groups_collapsed & (1u8 << index)) != 0
    }

    /// 切换指定导航分组的收起状态。
    pub(super) fn toggle_nav_group(&mut self, index: usize) {
        if index < 8 {
            self.nav_groups_collapsed ^= 1u8 << index;
        }
    }

    /// 切换历史工具行的只读详情展开状态。
    pub(super) fn toggle_history_tool(&mut self, index: usize) {
        if !self.expanded_history_tools.remove(&index) {
            self.expanded_history_tools.insert(index);
        }
    }

    /// 切换当前回合工具行的详情展开状态。
    pub(super) fn toggle_tool_card(&mut self, id: &str) {
        if self.expanded_tool_cards.contains(id) {
            self.expanded_tool_cards.remove(id);
        } else {
            self.expanded_tool_cards.insert(id.to_owned());
        }
    }

    /// 下一种支持的语言（保持 `Lang::ALL` 顺序）。
    fn next_language(&self) -> Lang {
        let index = Lang::ALL
            .iter()
            .position(|lang| *lang == self.lang)
            .unwrap_or(0);
        Lang::ALL[(index + 1) % Lang::ALL.len()]
    }

    /// 命令面板是否展开。
    pub fn palette_open(&self) -> bool {
        self.palette_open
    }

    /// 命令面板当前查询串。
    pub fn palette_query(&self) -> &str {
        &self.palette_query
    }

    /// 命令面板当前高亮结果的索引。
    pub fn palette_selected(&self) -> usize {
        self.palette_selected
    }

    /// 展开命令面板并清空上次查询。
    pub fn open_palette(&mut self) {
        self.palette_open = true;
        self.palette_query.clear();
        self.palette_selected = 0;
    }

    /// 收起命令面板并清空查询。
    pub fn close_palette(&mut self) {
        self.palette_open = false;
        self.palette_query.clear();
        self.palette_selected = 0;
    }

    /// 在展开与收起之间切换。
    pub fn toggle_palette(&mut self) {
        if self.palette_open {
            self.close_palette();
        } else {
            self.open_palette();
        }
    }

    /// 更新筛选串，并把高亮重置到第一条。
    pub fn set_palette_query(&mut self, query: impl Into<String>) {
        self.palette_query = query.into();
        self.palette_selected = 0;
    }

    /// 当前语言下按页面标题或稳定 key 过滤出的导航项。
    pub fn palette_results(&self) -> Vec<Msg> {
        let mut results: Vec<Msg> = NAV_ITEMS
            .iter()
            .copied()
            .filter(|msg| page_matches(self.lang, *msg, &self.palette_query))
            .collect();
        if !self.palette_query.trim().is_empty() {
            results.extend(
                COMMAND_PAGES
                    .iter()
                    .copied()
                    .filter(|msg| page_matches(self.lang, *msg, &self.palette_query)),
            );
        }
        results
    }

    /// 上下移动高亮项，首尾循环；无结果时停在 0。
    pub fn move_palette_selection(&mut self, delta: isize) {
        let count = self.palette_results().len();
        if count == 0 {
            self.palette_selected = 0;
            return;
        }
        let current = self.palette_selected.min(count - 1) as isize;
        self.palette_selected = (current + delta).rem_euclid(count as isize) as usize;
    }

    /// 确认高亮项：跳到对应页面、收起面板并返回该页面。
    pub fn confirm_palette_selection(&mut self) -> Option<Msg> {
        let selected = self.palette_results().get(self.palette_selected).copied()?;
        if selected != Msg::NotFound {
            self.not_found = NotFoundState::default();
        }
        self.select(selected);
        self.close_palette();
        Some(selected)
    }

    fn focus_root(&self, window: &mut Window, cx: &mut App) {
        if let Some(handle) = &self.focus_handle {
            window.focus(handle, cx);
        }
    }

    /// 取消当前会话级 SSE 消费任务（同时丢弃其持有的订阅流与 `run_turn` future）。
    fn stop_stream(&mut self) {
        self.stream_task = None;
    }

    /// 释放已经不在 ChatState 编辑态中的参数输入框（提交成功、取消或会话/回合切换后）。
    fn drop_closed_approval_edit_input(&mut self) {
        if self.approval_edit_input.as_ref().is_some_and(|input| {
            Some(input.tool_call_id.as_str()) != self.chat.editing_tool_call_id()
        }) {
            self.approval_edit_input = None;
        }
    }

    /// 让审批参数编辑框与 ChatState 的当前编辑会话保持一致。
    ///
    /// 进入编辑时按工具卡原始 arguments JSON 创建真实 `TextareaState`，并把
    /// `InputEvent::Change` 写回 ChatState；编辑态结束（提交成功、取消、切换会话/新回合/
    /// 最终响应或工具结果到达）后立即释放实体与订阅。一次只允许存在一个编辑框。
    fn sync_approval_edit_input(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(tool_call_id) = self.chat.editing_tool_call_id().map(str::to_owned) else {
            self.approval_edit_input = None;
            return;
        };
        if let Some(input) = self.approval_edit_input.as_mut()
            && input.tool_call_id == tool_call_id
        {
            if input.placeholder_lang != self.lang {
                input.placeholder_lang = self.lang;
                let placeholder = tr(self.lang, Msg::ChatApprovalEditPlaceholder);
                let state = input.state.clone();
                cx.defer_in(window, move |_shell, window, cx| {
                    state.update(cx, |state, cx| {
                        state.set_placeholder(placeholder, window, cx);
                    });
                });
            }
            return;
        }
        let draft = self.chat.edit_draft().unwrap_or_default().to_owned();
        let placeholder = tr(self.lang, Msg::ChatApprovalEditPlaceholder);
        let state = cx.new(|cx| {
            TextareaState::new(window, cx)
                .placeholder(placeholder)
                .auto_grow(3, 12)
                .default_value(draft)
        });
        let subscription =
            cx.subscribe(&state, |this: &mut Self, state, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    let value = state.read(cx).value().to_string();
                    if this.chat.set_edit_draft(value) {
                        cx.notify();
                    }
                }
            });
        self.approval_edit_input = Some(ApprovalEditInput {
            tool_call_id,
            state,
            placeholder_lang: self.lang,
            _subscription: subscription,
        });
    }

    /// 释放已经不在重命名态的侧栏输入框（提交成功、取消、切换/清理后）。
    fn drop_closed_session_rename_input(&mut self) {
        if self
            .session_rename_input
            .as_ref()
            .is_some_and(|input| Some(input.session_id.as_str()) != self.chat.renaming_session_id())
        {
            self.session_rename_input = None;
        }
    }

    /// 让侧栏行内重命名输入框跟随 ChatState 的重命名目标与语言。
    ///
    /// 进入重命名时用当前标题创建真实 `InputState`，文本变化写回 ChatState；
    /// 提交中保留输入框但由界面禁用，退出重命名后释放实体与订阅。
    fn sync_session_rename_input(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(session_id) = self.chat.renaming_session_id().map(str::to_owned) else {
            self.session_rename_input = None;
            return;
        };
        if let Some(input) = self.session_rename_input.as_mut()
            && input.session_id == session_id
        {
            if input.placeholder_lang != self.lang {
                input.placeholder_lang = self.lang;
                let placeholder = tr(self.lang, Msg::ChatSessionRenamePlaceholder);
                let state = input.state.clone();
                cx.defer_in(window, move |_shell, window, cx| {
                    state.update(cx, |state, cx| {
                        state.set_placeholder(placeholder, window, cx);
                    });
                });
            }
            return;
        }
        let draft = self.chat.rename_draft().unwrap_or_default().to_owned();
        let placeholder = tr(self.lang, Msg::ChatSessionRenamePlaceholder);
        let state = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(placeholder)
                .default_value(draft)
        });
        let subscription = cx.subscribe(
            &state,
            |this: &mut Self, state, event: &InputEvent, cx| match event {
                InputEvent::Change => {
                    let value = state.read(cx).value().to_string();
                    if this.chat.set_rename_draft(value) {
                        cx.notify();
                    }
                }
                InputEvent::PressEnter { shift: false, .. } => this.submit_session_rename(cx),
                _ => {}
            },
        );
        self.session_rename_input = Some(SessionRenameInput {
            session_id,
            state,
            placeholder_lang: self.lang,
            _subscription: subscription,
        });
    }

    /// 进入某会话的行内重命名、创建并聚焦真实输入框。
    fn open_session_rename(
        &mut self,
        session_id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.chat.begin_rename(&session_id) {
            return;
        }
        self.sync_session_rename_input(window, cx);
        if let Some(input) = self.session_rename_input.as_ref() {
            let state = input.state.clone();
            state.update(cx, |state, cx| state.focus(window, cx));
        }
        cx.notify();
    }

    /// 提交行内重命名：只通过真实 `PATCH /v1/sessions/{id}` 更新，成功响应覆盖列表。
    fn submit_session_rename(&mut self, cx: &mut Context<Self>) {
        let Some(client) = self.client.clone() else {
            return;
        };
        let Some(request) = self.chat.begin_rename_submit() else {
            cx.notify();
            return;
        };
        cx.notify();
        cx.spawn(async move |this, cx| {
            let outcome =
                chat::rename_session(client.as_ref(), request.session_id(), request.title()).await;
            let _ = this.update(cx, |shell, cx| {
                let unauthenticated =
                    matches!(&outcome, Err(chat::SessionActionFailure::Unauthenticated));
                if !shell.chat.apply_rename(&request, outcome) {
                    return;
                }
                if unauthenticated {
                    shell.mark_auth_required(cx);
                } else {
                    shell.drop_closed_session_rename_input();
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// 进入删除确认态；真正的 DELETE 只在侧栏点击确认按钮后发出。
    fn open_session_delete(&mut self, session_id: String, cx: &mut Context<Self>) {
        if self.chat.begin_delete(&session_id) {
            self.drop_closed_session_rename_input();
            cx.notify();
        }
    }

    /// 确认删除：成功后按真实响应移除会话；删除当前会话后立即加载相邻会话的消息或清空。
    fn submit_session_delete(&mut self, cx: &mut Context<Self>) {
        let Some(client) = self.client.clone() else {
            return;
        };
        let Some(request) = self.chat.begin_delete_submit() else {
            cx.notify();
            return;
        };
        cx.notify();
        cx.spawn(async move |this, cx| {
            let outcome = chat::delete_session(client.as_ref(), request.session_id()).await;
            let _ = this.update(cx, |shell, cx| {
                let was_selected = shell.chat.selected_id() == Some(request.session_id());
                let deleted = outcome.is_ok();
                let unauthenticated =
                    matches!(&outcome, Err(chat::SessionActionFailure::Unauthenticated));
                if !shell.chat.apply_delete(&request, outcome) {
                    return;
                }
                if unauthenticated {
                    shell.mark_auth_required(cx);
                } else {
                    if deleted && was_selected {
                        shell.start_message_load(cx);
                    }
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// 取消当前会话重命名/删除确认；提交中的请求不会被取消或伪造结果。
    fn cancel_session_operation(&mut self, cx: &mut Context<Self>) {
        let changed = self.chat.cancel_rename() || self.chat.cancel_delete();
        self.drop_closed_session_rename_input();
        if changed {
            cx.notify();
        }
    }

    /// 启动（或重试）hydration：在 UI 线程派发 future，完成后回到 UI 线程写状态并重绘。
    fn start_hydration(&mut self, cx: &mut Context<Self>) {
        self.stop_stream();
        self.chat_attachment_previews.clear();
        let Some(client) = self.client.clone() else {
            return;
        };
        self.chat.begin_hydration();
        self.drain_orphan_attachments(cx);
        self.approval_edit_input = None;
        self.session_rename_input = None;
        self.hydration_serial = self.hydration_serial.wrapping_add(1);
        let serial = self.hydration_serial;
        cx.spawn(async move |this, cx| {
            let outcome = chat::hydrate(client.as_ref()).await;
            let _ = this.update(cx, |shell, cx| {
                if shell.hydration_serial != serial {
                    return;
                }
                shell.chat.apply_hydration(outcome);
                shell.auth_user = shell.chat.user().cloned();
                if matches!(
                    shell.chat.phase(),
                    chat::ChatPhase::Failed(chat::ChatFailure::Unauthenticated)
                ) {
                    shell.mark_auth_required(cx);
                } else {
                    // 默认选中项（或保留的选中项）确定后立即加载其消息；空列表不会发请求。
                    shell.start_message_load(cx);
                    // 零会话的真实结果 → 首次使用引导（只自动一次）。
                    shell.maybe_show_welcome();
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Agents one-shot 返回真实新会话后，真实刷新 Chat 侧栏的会话列表。
    ///
    /// Chat 已就绪时只发 `GET /v1/sessions` 并替换列表，不扰动当前选中会话、转录、草稿或
    /// 运行中的回合；尚未就绪时改走已有的完整 hydration，确保拿到服务端最新列表。新会话
    /// 只能来自服务端响应，不在本地预置。过期结果由 ChatState 的刷新令牌丢弃。
    fn refresh_chat_sessions_from_agent(&mut self, cx: &mut Context<Self>) {
        if self.auth_required {
            return;
        }
        if !matches!(self.chat.phase(), chat::ChatPhase::Ready) {
            if self.client.is_some() {
                self.hydration_started = true;
                self.start_hydration(cx);
                cx.notify();
            }
            return;
        }
        let Some(client) = self.client.clone() else {
            return;
        };
        let Some(request) = self.chat.begin_session_list_refresh() else {
            return;
        };
        let hydration_serial = self.hydration_serial;
        cx.spawn(async move |this, cx| {
            let outcome = chat::refresh_sessions(client.as_ref()).await;
            let _ = this.update(cx, |shell, cx| {
                if shell.hydration_serial != hydration_serial {
                    return;
                }
                let unauthenticated = matches!(&outcome, Err(chat::ChatFailure::Unauthenticated));
                if !shell.chat.apply_session_list_refresh(&request, outcome) {
                    return;
                }
                if unauthenticated {
                    shell.mark_auth_required(cx);
                } else {
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// 加载当前选中会话的消息；响应回来时由 [`ChatState`] 的代数守卫决定是否应用。
    fn start_message_load(&mut self, cx: &mut Context<Self>) {
        // 切换会话、新建会话、hydration 与重新加载都会走到这里：旧回合的流式订阅必须先丢弃。
        self.stop_stream();
        // 历史附件内容按会话重新加载；旧会话的下载结果随后会被 token / 会话校验丢弃。
        self.chat_attachment_previews.clear();
        let Some(client) = self.client.clone() else {
            return;
        };
        let request = self.chat.begin_message_load();
        // 切换 / 重新加载使旧待发送附件作废；已上传未绑定的 id 立即尽力删除。
        self.drain_orphan_attachments(cx);
        self.drop_closed_approval_edit_input();
        let Some(request) = request else {
            return;
        };
        let session_id = request.session_id().to_owned();
        cx.spawn(async move |this, cx| {
            let outcome = chat::load_messages(client.as_ref(), &session_id).await;
            let _ = this.update(cx, |shell, cx| {
                let loaded = outcome.is_ok();
                if shell.chat.apply_message_load(&request, outcome) && loaded {
                    shell.chat_scroll.scroll_to_bottom();
                    shell.refresh_chat_attachment_previews(cx);
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 发送当前输入；成功后自动启动一次 `run_turn`，并在下一次渲染清空真实输入组件。
    fn start_send(&mut self, cx: &mut Context<Self>) {
        let Some(client) = self.client.clone() else {
            return;
        };
        let Some(request) = self.chat.begin_send() else {
            return;
        };
        let session_id = request.session_id().to_owned();
        let content = request.content().to_owned();
        let attachment_ids = request.attachment_ids().to_vec();
        cx.notify();
        cx.spawn(async move |this, cx| {
            let outcome = chat::send_message_with_attachments(
                client.as_ref(),
                &session_id,
                &content,
                &attachment_ids,
            )
            .await;
            let _ = this.update(cx, |shell, cx| {
                let succeeded = outcome.is_ok();
                if shell.chat.apply_send(&request, outcome) && succeeded {
                    // 仅当 ChatState 确实按发送成功清空了输入时才同步清空真实输入组件。
                    if shell.chat.draft().is_empty() {
                        shell.pending_input_clear = true;
                    }
                    shell.chat_scroll.scroll_to_bottom();
                    shell.refresh_chat_attachment_previews(cx);
                    // 发送成功才启动回复；发送失败保留草稿且不会触发 run_turn。
                    shell.start_turn(cx);
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 尽力删除已上传但不再需要（移除 / 切换会话 / 登出 / 迟到成功）的服务端孤儿附件。
    ///
    /// 失败（网络、404、登出后的 401）被静默忽略：这些附件尚未绑定任何消息，不会影响
    /// Transcript；下一次渲染也会继续清理此前清空队列时留下的 id。
    fn drain_orphan_attachments(&mut self, cx: &mut Context<Self>) {
        if self.auth_required {
            self.chat_attachment_previews.clear();
        }
        let orphans = self.chat.take_orphaned_attachments();
        if orphans.is_empty() {
            return;
        }
        let Some(client) = self.client.clone() else {
            return;
        };
        cx.spawn(async move |_this, _cx| {
            for orphan in orphans {
                let _ = client
                    .delete_attachment(&orphan.session_id, &orphan.attachment_id)
                    .await;
            }
        })
        .detach();
    }

    /// 同步当前会话历史消息里的附件元数据，并为图片缩略图 / 已展开的文本自动发起真实下载。
    ///
    /// 只在消息成功加载或发送成功后调用；纯状态缓存按会话与 token 丢弃迟到结果。
    fn refresh_chat_attachment_previews(&mut self, cx: &mut Context<Self>) {
        let Some(client) = self.client.clone() else {
            self.chat_attachment_previews.clear();
            return;
        };
        let Some(session_id) = self.chat.selected_id().map(str::to_owned) else {
            self.chat_attachment_previews.clear();
            return;
        };
        let attachments: Vec<chiron_client::MessageAttachment> = self
            .chat
            .messages()
            .iter()
            .filter(|message| message.role.eq_ignore_ascii_case("user"))
            .flat_map(|message| message.attachments.iter().cloned())
            .collect();
        self.chat_attachment_previews
            .sync(&session_id, &attachments);
        let requests = self
            .chat_attachment_previews
            .take_auto_requests(&session_id);
        for ticket in requests {
            self.spawn_attachment_content(client.clone(), ticket, cx);
        }
    }

    /// 派发一次附件真实内容下载；结果由 [`AttachmentPreviewCache::apply_load`] 按 token 校验。
    fn spawn_attachment_content(
        &mut self,
        client: Arc<dyn ChironClient>,
        ticket: AttachmentContentTicket,
        cx: &mut Context<Self>,
    ) {
        cx.spawn(async move |this, cx| {
            let outcome =
                chat_attachments::download_attachment_content(client.as_ref(), &ticket).await;
            let _ = this.update(cx, |shell, cx| {
                if shell.chat_attachment_previews.apply_load(&ticket, outcome)
                    == AttachmentContentOutcome::Applied
                {
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// 打开本地文件选择器（真实读取字节）；选择期间会话切换 / 登出 / 开始发送时丢弃结果。
    fn on_attach_click(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        let Some(client) = self.client.clone() else {
            return;
        };
        if !self.chat.can_attach() {
            return;
        }
        let Some(session_id) = self.chat.selected_id().map(str::to_owned) else {
            return;
        };
        let prompt: SharedString =
            chat_attachments::attachment_label(self.lang, AttachmentLabel::AttachFiles).into();
        let picked = chat_attachment_picker::pick_attachment_files(cx, prompt);
        cx.spawn(async move |this, cx| {
            let outcome = picked.await;
            let _ = this.update(cx, |shell, cx| {
                shell.handle_picked_attachments(client, session_id, outcome, cx);
            });
        })
        .detach();
    }

    /// 校验选择器返回的真实文件并加入待发送队列；每个成功的文件立即发起真实上传。
    fn handle_picked_attachments(
        &mut self,
        client: Arc<dyn ChironClient>,
        session_id: String,
        outcome: Result<Vec<PickedOutcome>, AttachmentProblem>,
        cx: &mut Context<Self>,
    ) {
        // 对话框打开期间会话可能切换 / 登出 / 开始发送：只丢弃，不写入任何状态。
        if self.auth_required
            || self.chat.selected_id() != Some(session_id.as_str())
            || !self.chat.can_attach()
        {
            return;
        }
        let outcomes = match outcome {
            Ok(outcomes) => outcomes,
            Err(problem) => {
                self.chat.report_attachment_problem(problem);
                cx.notify();
                return;
            }
        };
        let mut first_problem = None;
        for outcome in outcomes {
            match outcome {
                PickedOutcome::Problem(problem) => {
                    first_problem.get_or_insert(problem);
                }
                PickedOutcome::File(file) => {
                    match chat_attachments::prepare_picked_attachment(&file.filename, file.bytes) {
                        Ok(prepared) => match self.chat.begin_attachment_upload(
                            &prepared.filename,
                            prepared.media_type,
                            prepared.bytes,
                        ) {
                            Ok(ticket) => self.spawn_attachment_upload(client.clone(), ticket, cx),
                            Err(problem) => {
                                first_problem.get_or_insert(problem);
                            }
                        },
                        Err(problem) => {
                            first_problem.get_or_insert(problem);
                        }
                    }
                }
            }
        }
        if let Some(problem) = first_problem {
            self.chat.report_attachment_problem(problem);
        }
        cx.notify();
    }

    /// 派发一次真实 `upload_attachment`；结果按会话 / token 写回，迟到成功转服务端孤儿清理。
    fn spawn_attachment_upload(
        &mut self,
        client: Arc<dyn ChironClient>,
        ticket: AttachmentUploadTicket,
        cx: &mut Context<Self>,
    ) {
        cx.spawn(async move |this, cx| {
            let outcome = chat_attachments::upload_attachment(client.as_ref(), &ticket).await;
            let _ = this.update(cx, |shell, cx| {
                let unauthenticated = matches!(&outcome, Err(AttachmentFailure::Unauthenticated));
                let applied = shell.chat.apply_attachment_upload(&ticket, outcome);
                match applied {
                    AttachmentUploadOutcome::Applied => {
                        if unauthenticated {
                            shell.mark_auth_required(cx);
                        } else {
                            cx.notify();
                        }
                    }
                    AttachmentUploadOutcome::Orphan(attachment) => {
                        // 结果迟到但服务端已创建附件：保留当前状态，尽力删除这个孤儿。
                        shell.spawn_delete_attachments(
                            client.clone(),
                            vec![AttachmentOrphan {
                                session_id: ticket.session_id().to_owned(),
                                attachment_id: attachment.id,
                            }],
                            cx,
                        );
                    }
                    AttachmentUploadOutcome::Stale => {}
                }
            });
        })
        .detach();
    }

    /// 后台尽力删除一组未绑定附件（不阻塞 UI、不影响当前会话状态）。
    fn spawn_delete_attachments(
        &mut self,
        client: Arc<dyn ChironClient>,
        orphans: Vec<AttachmentOrphan>,
        cx: &mut Context<Self>,
    ) {
        if orphans.is_empty() {
            return;
        }
        cx.spawn(async move |_this, _cx| {
            for orphan in orphans {
                let _ = client
                    .delete_attachment(&orphan.session_id, &orphan.attachment_id)
                    .await;
            }
        })
        .detach();
    }

    /// 重试一个上传失败的待发送附件。
    fn on_retry_attachment_click(&mut self, key: u64, cx: &mut Context<Self>) {
        let Some(client) = self.client.clone() else {
            return;
        };
        let Some(ticket) = self.chat.retry_attachment_upload(key) else {
            cx.notify();
            return;
        };
        self.spawn_attachment_upload(client, ticket, cx);
        cx.notify();
    }

    /// 移除一个待发送附件；已上传成功的 id 由孤儿清理尽力从服务端删除。
    fn on_remove_attachment_click(&mut self, key: u64, cx: &mut Context<Self>) {
        if self.chat.remove_attachment(key) {
            self.drain_orphan_attachments(cx);
            cx.notify();
        }
    }

    /// 关闭 Composer 上的本地选择 / 校验提示。
    fn on_dismiss_attachment_problem(
        &mut self,
        _: &ClickEvent,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.chat.dismiss_attachment_problem();
        cx.notify();
    }

    /// 展开 / 收起历史消息里的文本 / JSON 附件；首次展开时按需下载真实内容。
    fn on_toggle_history_attachment(&mut self, attachment_id: String, cx: &mut Context<Self>) {
        let Some(session_id) = self.chat.selected_id().map(str::to_owned) else {
            return;
        };
        let expanded = self
            .chat_attachment_previews
            .toggle_expanded(&session_id, &attachment_id);
        if expanded {
            if let Some(client) = self.client.clone() {
                if let Some(ticket) = self
                    .chat_attachment_previews
                    .begin_load(&session_id, &attachment_id)
                {
                    self.spawn_attachment_content(client, ticket, cx);
                }
            }
        }
        cx.notify();
    }

    /// 重试一条历史附件内容下载（图片缩略图或展开的文本 / JSON）。
    fn on_retry_history_attachment(&mut self, attachment_id: String, cx: &mut Context<Self>) {
        let Some(client) = self.client.clone() else {
            return;
        };
        let Some(session_id) = self.chat.selected_id().map(str::to_owned) else {
            return;
        };
        if let Some(ticket) = self
            .chat_attachment_previews
            .begin_load(&session_id, &attachment_id)
        {
            self.spawn_attachment_content(client, ticket, cx);
            cx.notify();
        }
    }

    /// 为当前会话启动一次自动回复；重复触发由 [`ChatState::begin_turn`] 的令牌守卫拒绝。
    fn start_turn(&mut self, cx: &mut Context<Self>) {
        let Some(client) = self.client.clone() else {
            return;
        };
        let Some(request) = self.chat.begin_turn() else {
            return;
        };
        self.drop_closed_approval_edit_input();
        self.spawn_turn(client, request, cx);
    }

    /// 重试失败的回复：只再次调用 `run_turn`，不会重发用户消息。
    fn on_retry_reply(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        let Some(client) = self.client.clone() else {
            return;
        };
        let Some(request) = self.chat.begin_reply_retry() else {
            return;
        };
        self.spawn_turn(client, request, cx);
    }

    /// 派发带会话级 SSE 的 `run_turn`；响应由 [`ChatState::apply_turn`] 的会话/代数/回合守卫
    /// 决定是否落地，流式增量由 [`ChatState::apply_stream_event`] 同样校验后写入草稿。
    ///
    /// 任务句柄保存在 `stream_task`：开始新回合、切换/新建/重新加载会话、hydration 或外壳被
    /// 丢弃时都会取消旧任务，从而关闭旧订阅；即使取消前已有事件排队，旧令牌也会被状态机拒绝。
    fn spawn_turn(
        &mut self,
        client: Arc<dyn ChironClient>,
        request: TurnRequest,
        cx: &mut Context<Self>,
    ) {
        self.stop_stream();
        self.thinking_open = true;
        let session_id = request.session_id().to_owned();
        cx.notify();
        let task = cx.spawn(async move |this, cx| {
            let outcome = chat::run_turn_streaming(client.as_ref(), &session_id, |event| {
                let _ = this.update(cx, |shell, cx| {
                    if shell.chat.apply_stream_event(&request, event) {
                        shell.drop_closed_approval_edit_input();
                        shell.chat_scroll.scroll_to_bottom();
                        cx.notify();
                    }
                });
            })
            .await;
            let _ = this.update(cx, |shell, cx| {
                if shell.chat.apply_turn(&request, outcome) {
                    shell.drop_closed_approval_edit_input();
                    shell.chat_scroll.scroll_to_bottom();
                }
                cx.notify();
            });
        });
        self.stream_task = Some(task);
    }

    /// 提交一次工具审批（批准/拒绝）；重复点击由 [`ChatState::begin_approval`] 的令牌守卫拒绝。
    ///
    /// 结果只更新临时工具卡的审批状态：成功后等待后续 `tool_result` 事件，失败保留工具卡
    /// 原状态并显示本地化错误，允许再次点击重试；不会伪造工具执行结果。
    fn start_approval(
        &mut self,
        tool_call_id: &str,
        decision: ApprovalDecision,
        cx: &mut Context<Self>,
    ) {
        if self.client.is_none() {
            return;
        }
        let Some(request) = self.chat.begin_approval(tool_call_id, decision) else {
            return;
        };
        self.submit_approval(request, cx);
    }

    /// 进入某张工具卡的参数编辑态，并立即创建/聚焦真实输入框。
    fn start_edit(&mut self, tool_call_id: &str, window: &mut Window, cx: &mut Context<Self>) {
        if !self.chat.begin_edit(tool_call_id) {
            return;
        }
        self.sync_approval_edit_input(window, cx);
        if let Some(input) = self.approval_edit_input.as_ref() {
            input.state.update(cx, |state, cx| state.focus(window, cx));
        }
        cx.notify();
    }

    /// 校验当前编辑草稿并提交 `edit` 审批；非法 JSON/非对象只在本地报错，不发请求。
    fn start_edit_approval(&mut self, tool_call_id: &str, cx: &mut Context<Self>) {
        if self.client.is_none() {
            return;
        }
        let Some(request) = self.chat.begin_edit_approval(tool_call_id) else {
            // 本地校验失败：编辑态与错误由 ChatState 保存，重绘即可展示。
            cx.notify();
            return;
        };
        self.submit_approval(request, cx);
    }

    /// 把一份审批令牌交给 `ChironClient::respond_approval`；编辑决定携带解析后的 JSON object。
    ///
    /// 结果回写由 `ChatState::apply_approval` 的会话/回合/令牌守卫决定；成功结束编辑态并等待
    /// 后续 `tool_result`，失败保留草稿并允许重试。提交中重复点击由状态机拒绝。
    fn submit_approval(&mut self, request: ApprovalRequest, cx: &mut Context<Self>) {
        let Some(client) = self.client.clone() else {
            return;
        };
        let session_id = request.session_id().to_owned();
        let tool_call_id = request.tool_call_id().to_owned();
        let decision = request.decision().as_str();
        let arguments = request.arguments().cloned();
        cx.notify();
        cx.spawn(async move |this, cx| {
            let outcome = chat::respond_approval(
                client.as_ref(),
                &session_id,
                &tool_call_id,
                decision,
                arguments,
            )
            .await;
            let _ = this.update(cx, |shell, cx| {
                if shell.chat.apply_approval(&request, outcome) {
                    shell.drop_closed_approval_edit_input();
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// 请求取消当前回合；重复点击由 [`ChatState::begin_cancel`] 拒绝。
    ///
    /// 取消请求不持有 `stream_task`：`run_turn` 的最终响应仍由原来的订阅任务接收，成功
    /// 后继续显示“停止中”直到最终 `cancelled` 响应经现有失败/重试路径收尾；失败时恢复
    /// 停止按钮并显示本地化错误。
    fn start_cancel(&mut self, cx: &mut Context<Self>) {
        let Some(client) = self.client.clone() else {
            return;
        };
        let Some(request) = self.chat.begin_cancel() else {
            return;
        };
        let session_id = request.session_id().to_owned();
        cx.notify();
        cx.spawn(async move |this, cx| {
            let outcome = chat::cancel_turn(client.as_ref(), &session_id).await;
            let _ = this.update(cx, |shell, cx| {
                if shell.chat.apply_cancel(&request, outcome) {
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn on_retry_hydration(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.start_hydration(cx);
        cx.notify();
    }

    fn on_retry_messages(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.start_message_load(cx);
        cx.notify();
    }

    fn on_send_click(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.start_send(cx);
    }

    fn on_stop_click(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.start_cancel(cx);
    }

    /// 折叠/展开当前回合的思考过程块；内容仍由 `ChatState::thinking_draft()` 生成。
    fn on_toggle_thinking(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.thinking_open = !self.thinking_open;
        cx.notify();
    }

    fn on_new_session_click(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        let Some(client) = self.client.clone() else {
            return;
        };
        if !self.chat.begin_create() {
            return;
        }
        cx.notify();
        cx.spawn(async move |this, cx| {
            let outcome = chat::create_session(client.as_ref()).await;
            let created = matches!(&outcome, chat::CreateOutcome::Created { .. });
            let _ = this.update(cx, |shell, cx| {
                shell.chat.apply_create(outcome);
                if created {
                    // 新会话的转录应为空，同样走加载流程（空结果也是 Ready）。
                    shell.select(Msg::NavChat);
                    shell.close_palette();
                    shell.start_message_load(cx);
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 首次渲染时创建真实输入组件（仅注入 client 后），订阅文本变化与提交键。
    ///
    /// 这里只创建组件，不发起任何会话请求；语言变化时同步占位文案。
    fn ensure_chat_input(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.client.is_none() {
            return;
        }
        if let Some(input) = self.input_state.clone() {
            if self.input_placeholder_lang != Some(self.lang) {
                self.input_placeholder_lang = Some(self.lang);
                let placeholder = tr(self.lang, Msg::ChatPlaceholder);
                // 在本次渲染效果周期结束后再改另一个实体，避免渲染期间重入通知。
                cx.defer_in(window, move |_shell, window, cx| {
                    input.update(cx, |state, cx| {
                        state.set_placeholder(placeholder, window, cx);
                    });
                });
            }
            return;
        }
        let placeholder = tr(self.lang, Msg::ChatPlaceholder);
        let state = cx.new(|cx| {
            TextareaState::new(window, cx)
                .placeholder(placeholder)
                .auto_grow(1, 6)
                .submit_on_enter(true)
        });
        let subscription = cx.subscribe(
            &state,
            |this: &mut Self, state, event: &InputEvent, cx| match event {
                InputEvent::Change => {
                    let value = state.read(cx).value().to_string();
                    this.chat.set_draft(value);
                    cx.notify();
                }
                // submit_on_enter 开启后 Enter 与 Ctrl/Cmd+Enter 都触发提交；
                // Shift+Enter 仍插入换行，不应误发。
                InputEvent::PressEnter { shift: false, .. } => this.start_send(cx),
                _ => {}
            },
        );
        self.input_state = Some(state);
        self.input_placeholder_lang = Some(self.lang);
        self._input_subscription = Some(subscription);
    }

    fn on_toggle_palette(
        &mut self,
        _: &ToggleCommandPalette,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.toggle_palette();
        if self.palette_open {
            self.focus_root(window, cx);
        }
        cx.notify();
    }

    fn on_open_palette_click(
        &mut self,
        _: &ClickEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_palette();
        self.focus_root(window, cx);
        cx.notify();
    }

    fn on_root_key_down(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.palette_open {
            return;
        }
        match event.keystroke.key.as_str() {
            "escape" => {
                self.close_palette();
                cx.stop_propagation();
                cx.notify();
                return;
            }
            "enter" => {
                self.confirm_palette_selection();
                cx.stop_propagation();
                cx.notify();
                return;
            }
            "up" => {
                self.move_palette_selection(-1);
                cx.stop_propagation();
                cx.notify();
                return;
            }
            "down" => {
                self.move_palette_selection(1);
                cx.stop_propagation();
                cx.notify();
                return;
            }
            "backspace" => {
                if self.palette_query.pop().is_some() {
                    self.palette_selected = 0;
                    cx.notify();
                }
                cx.stop_propagation();
                return;
            }
            _ => {}
        }
        let modifiers = &event.keystroke.modifiers;
        if modifiers.control || modifiers.platform || modifiers.alt || modifiers.function {
            return;
        }
        let Some(text) = event.keystroke.key_char.as_deref() else {
            return;
        };
        if text.is_empty() || text.chars().any(char::is_control) {
            return;
        }
        self.set_palette_query(format!("{}{}", self.palette_query, text));
        self.focus_root(window, cx);
        cx.stop_propagation();
        cx.notify();
    }
}

impl Render for AppShell {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        install_bindings(cx);
        sync_layout_direction(self.lang, cx);
        // 清理切换会话 / 登出 / 移除 / 迟到成功留下的未绑定附件（后台尽力删除）。
        self.drain_orphan_attachments(cx);
        self.viewport_width = window.viewport_size().width.as_f32().max(0.0);
        self.sync_page_theme_lang(cx);
        // 启动时读取一次真实 /v1/meta；结果只影响兼容性提示/阻塞页，不阻塞登录或 Chat。
        self.ensure_server_meta_probe(cx);

        let element: AnyElement = if self.auth_required {
            if self.client.is_none() {
                self.auth_placeholder()
            } else if self.auth_settings_open {
                self.pre_auth_settings_root(cx)
            } else if self.schema_blocked {
                self.schema_mismatch_root(cx)
            } else if !self.welcome_dismissed {
                self.auth_welcome_root(cx)
            } else if let Some(login) = self.ensure_login_page(cx) {
                self.auth_root(login)
            } else {
                self.auth_placeholder()
            }
        } else if self.auth_settings_open {
            // 协议不兼容时唯一允许的整页出口：真实 Settings（修改连接/更新）。
            // 关闭后若已恢复兼容则回到 Shell；否则回到阻塞页。
            self.pre_auth_settings_root(cx)
        } else if self.schema_blocked {
            // 不显示侧栏/Header/命令面板，避免通过其他入口绕过兼容检查。
            self.schema_mismatch_root(cx)
        } else {
            self.ensure_active_page(cx);
            self.preload_authenticated_pages(cx);
            // 真实输入组件只在首次渲染创建一次；重复渲染不会重复创建或发请求。
            self.ensure_chat_input(&mut *window, cx);
            // 审批参数编辑框跟随 ChatState 的编辑会话创建/释放；编辑态结束时同步丢弃实体。
            self.sync_approval_edit_input(&mut *window, cx);
            // 侧栏行内重命名输入框同理：只在重命名态存在，真实文本写回 ChatState。
            self.sync_session_rename_input(&mut *window, cx);
            // 发送成功清空 ChatState.draft 后，在下一次渲染同步清空真实输入组件。
            if self.pending_input_clear {
                self.pending_input_clear = false;
                cx.defer_in(window, |shell, window, cx| {
                    if let Some(input) = shell.input_state.clone() {
                        input.update(cx, |state, cx| {
                            state.set_value("", window, cx);
                        });
                    }
                });
            }
            // 只在首次渲染启动一次 hydration；重试由错误态的按钮显式触发。
            if self.client.is_some() && !self.hydration_started {
                self.hydration_started = true;
                self.start_hydration(cx);
            }
            let focus_handle = match &self.focus_handle {
                Some(handle) => handle.clone(),
                None => {
                    let handle = cx.focus_handle();
                    window.focus(&handle, cx);
                    self.focus_handle = Some(handle.clone());
                    handle
                }
            };
            div()
                .id("chiron-shell")
                .track_focus(&focus_handle)
                .accessibility_id("chiron-shell")
                .on_action(cx.listener(Self::on_toggle_palette))
                .on_key_down(cx.listener(Self::on_root_key_down))
                .v_flex()
                .relative()
                .size_full()
                .bg(crate::components::color(self.dsh.palette.bg.base))
                .child(
                    div()
                        .flex_row_dir(cx)
                        .flex_1()
                        .min_h_0()
                        .w_full()
                        .overflow_hidden()
                        .child(self.sidebar(&mut *window, cx))
                        .child(self.main_area(&mut *window, cx)),
                )
                .when(self.palette_open, |this| {
                    this.child(self.command_palette(cx))
                })
                .into_any_element()
        };
        element
    }
}

#[cfg(test)]
mod tests {
    // gpui-kit 的 glob 会在测试构建中带入同名 `test` 宏，测试模块只显式导入被测项。
    use std::future::Future;
    use std::pin::pin;
    use std::sync::Arc;
    use std::task::{Context, Poll, Waker};

    use async_trait::async_trait;
    use chiron_client::{
        AuthUser, ChironClient, ClientError, CreateSessionRequest, EventStream, SERVER_NAME,
        SERVER_PROTOCOL_VERSION, ServerMeta, SessionListResponse, SessionSummary, TurnResult,
    };

    use super::{AppShell, NAV_ITEMS, chat, color_rgba, color_u32};
    use crate::chat::{ChatPhase, HydrationOutcome};
    use crate::i18n::{Lang, Msg};
    use crate::pages::schema_mismatch::ServerMetaProbe;
    use crate::pages::settings::{ConnectionMode, ConnectionSettings, ConnectionSettingsSource};
    use crate::pages::startup_center::ConnectionView;
    use crate::theme::ThemeName;

    struct StubClient;

    fn unsupported() -> ClientError {
        ClientError::Unsupported("not exercised by this shell test".to_owned())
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

    #[async_trait]
    impl ChironClient for StubClient {
        async fn bootstrap_local(&self) -> Result<AuthUser, ClientError> {
            Ok(AuthUser {
                id: "owner-1".to_owned(),
                email: "owner@chiron.local".to_owned(),
                name: "Owner".to_owned(),
                role: "owner".to_owned(),
                ..AuthUser::default()
            })
        }

        async fn login(&self, _identifier: &str, _password: &str) -> Result<AuthUser, ClientError> {
            Err(unsupported())
        }

        async fn current_session(&self) -> Result<AuthUser, ClientError> {
            Err(unsupported())
        }

        async fn logout(&self) -> Result<(), ClientError> {
            Ok(())
        }

        async fn list_sessions(
            &self,
            _limit: u32,
            _offset: u32,
        ) -> Result<SessionListResponse, ClientError> {
            Ok(SessionListResponse::new(vec![SessionSummary {
                id: "sess-1".to_owned(),
                title: "Desktop chat".to_owned(),
                model: None,
                created_at: 1_700_000_000_000,
                updated_at: 1_700_000_001_000,
            }]))
        }

        async fn create_session(
            &self,
            _request: &CreateSessionRequest,
        ) -> Result<SessionSummary, ClientError> {
            Err(unsupported())
        }

        async fn get_session(&self, _id: &str) -> Result<SessionSummary, ClientError> {
            Err(unsupported())
        }

        async fn delete_session(&self, _id: &str) -> Result<(), ClientError> {
            Err(unsupported())
        }

        async fn rename_session(
            &self,
            _id: &str,
            _title: &str,
        ) -> Result<SessionSummary, ClientError> {
            Err(unsupported())
        }

        async fn get_preferences(&self) -> Result<chiron_client::UserPreferences, ClientError> {
            Err(unsupported())
        }

        async fn save_preferences(
            &self,
            _preferences: &chiron_client::UserPreferences,
        ) -> Result<chiron_client::UserPreferences, ClientError> {
            Err(unsupported())
        }

        async fn list_messages(
            &self,
            _session_id: &str,
        ) -> Result<chiron_client::MessageListResponse, ClientError> {
            Err(unsupported())
        }

        async fn send_message(
            &self,
            _session_id: &str,
            _content: &str,
        ) -> Result<chiron_client::MessageSummary, ClientError> {
            Err(unsupported())
        }

        async fn run_turn(&self, _session_id: &str) -> Result<TurnResult, ClientError> {
            Err(unsupported())
        }

        async fn cancel_turn(&self, _session_id: &str) -> Result<(), ClientError> {
            Err(unsupported())
        }

        async fn respond_approval(
            &self,
            _session_id: &str,
            _tool_call_id: &str,
            _decision: &str,
            _arguments: Option<serde_json::Value>,
            _reason: Option<&str>,
        ) -> Result<(), ClientError> {
            Err(unsupported())
        }

        async fn subscribe_events(&self) -> Result<EventStream, ClientError> {
            Err(unsupported())
        }

        async fn subscribe_events_for_session(
            &self,
            _session_id: &str,
        ) -> Result<EventStream, ClientError> {
            Err(unsupported())
        }

        fn is_authenticated(&self) -> bool {
            false
        }
    }

    #[test]
    fn with_client_shell_drives_injected_client_state_from_loading_to_ready() {
        let client: Arc<dyn ChironClient> = Arc::new(StubClient);
        let mut shell =
            AppShell::with_client(ThemeName::ChironDark, Lang::ZhCn, Arc::clone(&client));
        assert_eq!(shell.chat_state().phase(), &ChatPhase::Loading);
        assert!(shell.chat_state().sessions().is_empty());
        assert!(shell.chat_state().user().is_none());

        let outcome = block_on(chat::hydrate(client.as_ref()));
        shell.chat.apply_hydration(outcome);

        assert_eq!(shell.chat_state().phase(), &ChatPhase::Ready);
        assert_eq!(
            shell.chat_state().user().map(|user| user.id.as_str()),
            Some("owner-1")
        );
        assert_eq!(shell.chat_state().sessions().len(), 1);
        assert_eq!(shell.chat_state().selected_id(), Some("sess-1"));
    }

    #[test]
    fn new_shell_starts_on_home_with_requested_theme_and_language() {
        let shell = AppShell::new(ThemeName::ChironDark, Lang::ZhCn);
        assert_eq!(shell.active(), Msg::NavHome);
        assert_eq!(shell.lang(), Lang::ZhCn);
        assert!(shell.theme().is_dark());
        assert_eq!(shell.theme().name, ThemeName::ChironDark);
        assert!(!shell.palette_open());
        assert!(shell.palette_query().is_empty());
        assert_eq!(shell.palette_selected(), 0);
    }

    #[test]
    fn theme_and_language_switching_updates_state() {
        let mut shell = AppShell::new(ThemeName::ChironLight, Lang::EnUs);
        assert!(!shell.theme().is_dark());

        shell.set_theme(ThemeName::ChironDark);
        shell.set_lang(Lang::Ar);
        shell.select(Msg::NavChat);

        assert!(shell.theme().is_dark());
        assert_eq!(shell.theme().name, ThemeName::ChironDark);
        assert!(shell.lang().is_rtl());
        assert_eq!(shell.active(), Msg::NavChat);
    }

    #[test]
    fn nav_items_cover_every_navigation_message_once() {
        let mut keys: Vec<&str> = NAV_ITEMS.iter().map(|msg| msg.key()).collect();
        let total = keys.len();
        keys.sort_unstable();
        keys.dedup();
        assert_eq!(total, keys.len(), "侧栏导航存在重复项");
        assert_eq!(total, 16, "侧栏导航项数量与契约不一致");

        for msg in NAV_ITEMS {
            assert!(
                msg.key().starts_with("nav."),
                "侧栏只应包含导航类文案，实际为 {}",
                msg.key()
            );
        }
    }

    #[test]
    fn color_helper_maps_tokens_to_rgb() {
        assert_eq!(color_u32("#FFFFFF"), 0x00FF_FFFF);
        assert_eq!(color_u32("#000000"), 0);
        // 非法令牌回退为黑色而不是 panic。
        assert_eq!(color_u32("not-a-color"), 0);
        // 带 alpha 的令牌只取 RGB 部分。
        assert_eq!(color_u32("#0B0E1280"), 0x000B_0E12);
        assert_eq!(color_rgba("#0B0E1280"), 0x0B0E_1280);
        assert_eq!(color_rgba("not-a-color"), 0);
    }

    #[test]
    fn tool_text_summary_truncates_on_char_boundaries() {
        assert_eq!(super::tool_text_summary("short", 10), "short");
        assert_eq!(super::tool_text_summary("abcdef", 3), "abc…");
        assert_eq!(super::tool_text_summary("工具调用参数", 2), "工具…");
    }

    #[test]
    fn wrap_text_block_pins_normal_wrapping_and_width_constraints() {
        use gpui_kit::{Length, Styled as _, WhiteSpace, div, px, relative};

        let mut block = super::wrap_text_block(div(), super::LINE_HEIGHT_NORMAL);
        let style = block.style();
        assert_eq!(
            style.text.white_space,
            Some(WhiteSpace::Normal),
            "长文本必须显式允许自动换行"
        );
        assert_eq!(
            style.text.line_height,
            Some(relative(super::LINE_HEIGHT_NORMAL)),
            "正文行高使用设计令牌"
        );
        assert_eq!(
            style.size.width,
            Some(Length::Definite(relative(1.0))),
            "正文填满气泡宽度"
        );
        assert_eq!(
            style.min_size.width,
            Some(Length::Definite(px(0.0).into())),
            "min_w_0 允许正文在 flex 链中收缩到可用宽度，从而触发换行"
        );
    }

    #[test]
    fn every_nav_item_can_be_selected() {
        let mut shell = AppShell::new(ThemeName::ChironLight, Lang::EnUs);
        for msg in NAV_ITEMS {
            shell.select(*msg);
            assert_eq!(shell.active(), *msg);
        }
    }

    #[test]
    fn theme_toggle_cycles_light_and_dark() {
        let mut shell = AppShell::new(ThemeName::ChironLight, Lang::EnUs);
        let next = shell.next_theme();
        shell.set_theme(next);
        assert_eq!(shell.theme().name, ThemeName::ChironDark);
        assert!(shell.theme().is_dark());
        let next = shell.next_theme();
        shell.set_theme(next);
        assert_eq!(shell.theme().name, ThemeName::ChironLight);
        assert!(!shell.theme().is_dark());
    }

    #[test]
    fn language_cycle_follows_the_settings_order() {
        let mut shell = AppShell::new(ThemeName::ChironDark, Lang::ZhCn);
        assert_eq!(shell.next_language(), Lang::EnUs);
        shell.set_lang(shell.next_language());
        assert_eq!(shell.next_language(), Lang::Ar);
        shell.set_lang(shell.next_language());
        assert_eq!(shell.next_language(), Lang::ZhCn);
    }

    #[test]
    fn all_languages_can_be_selected_and_only_arabic_is_rtl() {
        let mut shell = AppShell::new(ThemeName::ChironLight, Lang::EnUs);
        for lang in Lang::ALL {
            shell.set_lang(*lang);
            assert_eq!(shell.lang(), *lang);
            assert_eq!(shell.lang().is_rtl(), *lang == Lang::Ar);
        }
        assert_eq!(Lang::ALL.len(), 3);
    }

    #[test]
    fn palette_opens_and_filters_by_title_key_and_language() {
        let mut shell = AppShell::new(ThemeName::ChironLight, Lang::EnUs);
        shell.open_palette();
        assert!(shell.palette_open());
        assert_eq!(shell.palette_results().len(), NAV_ITEMS.len());

        shell.set_palette_query("work");
        assert_eq!(shell.palette_results(), vec![Msg::NavWorkbench]);
        assert_eq!(shell.palette_selected(), 0);

        shell.set_palette_query("NAV.CHAT");
        assert_eq!(shell.palette_results(), vec![Msg::NavChat]);

        shell.set_palette_query("chat work");
        assert!(shell.palette_results().is_empty());

        shell.set_palette_query("");
        shell.set_lang(Lang::Ar);
        shell.set_palette_query("المحادثة");
        assert_eq!(shell.palette_results(), vec![Msg::NavChat]);
    }

    #[test]
    fn palette_selection_moves_wraps_and_confirms_a_page_jump() {
        let mut shell = AppShell::new(ThemeName::ChironLight, Lang::EnUs);
        shell.open_palette();
        shell.set_palette_query("nav.");
        assert_eq!(shell.palette_results().len(), NAV_ITEMS.len());

        shell.move_palette_selection(-1);
        assert_eq!(shell.palette_selected(), NAV_ITEMS.len() - 1);
        assert_eq!(
            shell.confirm_palette_selection(),
            Some(*NAV_ITEMS.last().expect("导航非空"))
        );
        assert_eq!(shell.active(), *NAV_ITEMS.last().expect("导航非空"));
        assert!(!shell.palette_open());
        assert!(shell.palette_query().is_empty());

        shell.open_palette();
        shell.move_palette_selection(1);
        assert_eq!(shell.palette_selected(), 1);
        assert_eq!(shell.confirm_palette_selection(), Some(Msg::NavChat));
        assert_eq!(shell.active(), Msg::NavChat);
    }

    #[test]
    fn palette_confirmation_without_results_keeps_state() {
        let mut shell = AppShell::new(ThemeName::ChironLight, Lang::EnUs);
        shell.select(Msg::NavMemory);
        shell.open_palette();
        shell.set_palette_query("definitely-no-such-page");
        assert!(shell.palette_results().is_empty());
        assert_eq!(shell.confirm_palette_selection(), None);
        assert!(shell.palette_open());
        assert_eq!(shell.active(), Msg::NavMemory);
    }

    #[test]
    fn palette_toggle_and_close_reset_transient_state() {
        let mut shell = AppShell::new(ThemeName::ChironLight, Lang::EnUs);
        shell.toggle_palette();
        assert!(shell.palette_open());
        shell.set_palette_query("settings");
        shell.move_palette_selection(1);
        shell.close_palette();
        assert!(!shell.palette_open());
        assert!(shell.palette_query().is_empty());
        assert_eq!(shell.palette_selected(), 0);

        shell.toggle_palette();
        assert!(shell.palette_open());
        assert_eq!(shell.palette_results().len(), NAV_ITEMS.len());
        shell.toggle_palette();
        assert!(!shell.palette_open());
    }

    #[test]
    fn sidebar_collapses_below_1024_and_toggle_overrides_the_breakpoint() {
        let mut shell = AppShell::new(ThemeName::ChironLight, Lang::EnUs);
        assert!(!shell.sidebar_collapsed());
        shell.set_viewport_width(800.0);
        assert!(shell.sidebar_collapsed());

        shell.toggle_sidebar();
        assert!(!shell.sidebar_collapsed());
        shell.set_viewport_width(1440.0);
        assert!(!shell.sidebar_collapsed());

        shell.toggle_sidebar();
        assert!(shell.sidebar_collapsed());
        assert_eq!(super::layout::sidebar_width(true), 56.0);

        let narrow = {
            let mut shell = AppShell::new(ThemeName::ChironLight, Lang::EnUs);
            shell.set_viewport_width(768.0);
            shell
        };
        assert!(narrow.sidebar_collapsed());
    }

    #[test]
    fn navigation_groups_and_tool_details_toggle_independently() {
        let mut shell = AppShell::new(ThemeName::ChironLight, Lang::EnUs);
        for index in 0..super::layout::NAV_GROUPS.len() {
            assert!(!shell.is_nav_group_collapsed(index));
        }
        shell.toggle_nav_group(0);
        shell.toggle_nav_group(2);
        assert!(shell.is_nav_group_collapsed(0));
        assert!(!shell.is_nav_group_collapsed(1));
        assert!(shell.is_nav_group_collapsed(2));
        shell.toggle_nav_group(0);
        assert!(!shell.is_nav_group_collapsed(0));

        shell.toggle_history_tool(4);
        shell.toggle_history_tool(4);
        shell.toggle_history_tool(7);
        assert!(!shell.expanded_history_tools.contains(&4));
        assert!(shell.expanded_history_tools.contains(&7));

        shell.toggle_tool_card("tool-1");
        shell.toggle_tool_card("tool-2");
        shell.toggle_tool_card("tool-1");
        assert!(!shell.expanded_tool_cards.contains("tool-1"));
        assert!(shell.expanded_tool_cards.contains("tool-2"));
    }

    #[test]
    fn dsh_theme_tracks_the_legacy_theme_switch() {
        let mut shell = AppShell::new(ThemeName::ChironLight, Lang::EnUs);
        assert_eq!(shell.dsh_theme().name, ThemeName::ChironLight);
        assert!(!shell.dsh_theme().is_dark());
        shell.set_theme(ThemeName::ChironDark);
        assert_eq!(shell.dsh_theme().name, ThemeName::ChironDark);
        assert!(shell.dsh_theme().is_dark());
        assert_eq!(shell.theme().name, ThemeName::ChironDark);
    }

    #[test]
    fn page_navigation_and_session_handoff_keep_chat_state_in_sync() {
        let mut shell = AppShell::new(ThemeName::ChironLight, Lang::EnUs);
        assert!(!shell.navigate_to(Msg::Send));
        shell.open_palette();
        assert!(shell.navigate_to(Msg::NavChat));
        assert_eq!(shell.active(), Msg::NavChat);
        assert!(!shell.palette_open());
        assert!(!shell.navigate_to(Msg::NavChat));

        shell.chat.apply_hydration(HydrationOutcome::Ready {
            user: AuthUser {
                id: "owner-1".to_owned(),
                email: "owner@local".to_owned(),
                name: "Owner".to_owned(),
                role: "owner".to_owned(),
                ..AuthUser::default()
            },
            sessions: vec![
                SessionSummary {
                    id: "sess-1".to_owned(),
                    title: "First".to_owned(),
                    model: None,
                    created_at: 1,
                    updated_at: 1,
                },
                SessionSummary {
                    id: "sess-2".to_owned(),
                    title: "Second".to_owned(),
                    model: None,
                    created_at: 2,
                    updated_at: 2,
                },
            ],
        });
        assert_eq!(shell.chat.selected_id(), Some("sess-1"));

        shell.select(Msg::NavHome);
        assert_eq!(shell.stage_chat_session("sess-2"), Some(true));
        assert_eq!(shell.active(), Msg::NavChat);
        assert_eq!(shell.chat.selected_id(), Some("sess-2"));
        assert_eq!(shell.stage_chat_session("sess-2"), Some(false));
        assert_eq!(shell.stage_chat_session("missing"), None);
        assert_eq!(shell.chat.selected_id(), Some("sess-2"));
    }

    #[test]
    fn auth_required_state_clears_shell_and_chat_session_caches() {
        let client: Arc<dyn ChironClient> = Arc::new(StubClient);
        let mut shell = AppShell::with_client(ThemeName::ChironLight, Lang::EnUs, client);
        shell.chat.apply_hydration(HydrationOutcome::Ready {
            user: AuthUser {
                id: "owner-1".to_owned(),
                email: "owner@local".to_owned(),
                name: "Owner".to_owned(),
                role: "owner".to_owned(),
                ..AuthUser::default()
            },
            sessions: vec![SessionSummary {
                id: "sess-1".to_owned(),
                title: "First".to_owned(),
                model: None,
                created_at: 1,
                updated_at: 1,
            }],
        });
        shell.auth_user = shell.chat.user().cloned();
        shell.chat.set_draft("draft from the signed-in user");
        shell.open_palette();

        shell.require_authentication_state();

        assert!(shell.auth_required());
        assert!(shell.auth_user().is_none());
        assert!(!shell.palette_open());
        assert_eq!(shell.chat.phase(), &ChatPhase::Static);
        assert!(shell.chat.user().is_none());
        assert!(shell.chat.sessions().is_empty());
        assert!(shell.chat.messages().is_empty());
        assert!(shell.chat.draft().is_empty());
        assert!(shell.pages.home.is_none());
        assert!(shell.pages.settings.is_none());
        assert!(shell.pages.profile.is_none());
        assert!(shell.pages.billing.is_none());
        assert!(shell.pages.workbench.is_none());
        assert!(shell.pages.models.is_none());
        assert!(shell.pages.notifications.is_none());
        assert!(shell.pages.knowledge.is_none());
        assert!(shell.pages.memory.is_none());
        assert!(shell.pages.skills.is_none());
        assert!(shell.pages.agents.is_none());
        assert!(shell.pages.plugins.is_none());
        assert!(shell.pages.market.is_none());
        assert!(shell.pages.admin.is_none());
        assert!(shell.pages.media.is_none());
        // 登录实体不由该清理函数丢弃，登录页自身的 SignedOut 事件可继续使用它。
        assert!(shell.pages.login.is_none());
    }

    struct StubConnectionSource;

    impl ConnectionSettingsSource for StubConnectionSource {
        fn load(&self) -> Result<ConnectionSettings, String> {
            Ok(ConnectionSettings::new(ConnectionMode::Local, None, false))
        }

        fn save(&self, settings: &ConnectionSettings) -> Result<ConnectionSettings, String> {
            Ok(settings.clone())
        }
    }

    struct RemoteConnectionSource;

    impl ConnectionSettingsSource for RemoteConnectionSource {
        fn load(&self) -> Result<ConnectionSettings, String> {
            Ok(ConnectionSettings::new(
                ConnectionMode::Remote,
                Some("https://chiron.example.com".to_owned()),
                false,
            ))
        }

        fn save(&self, settings: &ConnectionSettings) -> Result<ConnectionSettings, String> {
            Ok(settings.clone())
        }
    }

    #[test]
    fn login_local_owner_visibility_defaults_on_and_can_be_disabled_for_remote() {
        let mut shell = AppShell::new(ThemeName::ChironDark, Lang::ZhCn);
        assert!(!shell.disable_local_owner_login);

        shell.set_local_owner_login_enabled(false);
        assert!(shell.disable_local_owner_login);

        shell.set_local_owner_login_enabled(true);
        assert!(!shell.disable_local_owner_login);
    }

    #[test]
    fn desktop_connection_source_is_optional_and_injected_by_the_host() {
        let mut shell =
            AppShell::with_client(ThemeName::ChironDark, Lang::ZhCn, Arc::new(StubClient));
        assert!(shell.connection_settings_source.is_none());
        shell.set_connection_settings_source(Arc::new(StubConnectionSource));
        assert!(shell.connection_settings_source.is_some());
        let loaded = shell
            .connection_settings_source
            .as_ref()
            .expect("injected source")
            .load()
            .expect("local defaults");
        assert_eq!(loaded.mode, ConnectionMode::Local);
        assert_eq!(loaded.api_url, None);
        assert!(!loaded.allow_insecure);
    }

    fn server_meta(protocol_version: u32) -> ServerMeta {
        ServerMeta {
            server_name: SERVER_NAME.to_owned(),
            server_version: "2.270101.1".to_owned(),
            protocol_version,
            contract: "chiron".to_owned(),
            contract_version: 7,
            ..ServerMeta::default()
        }
    }

    #[test]
    fn startup_center_and_welcome_are_searchable_commands_without_changing_nav_palette() {
        let mut shell = AppShell::new(ThemeName::ChironLight, Lang::EnUs);
        shell.open_palette();
        assert_eq!(
            shell.palette_results(),
            NAV_ITEMS.to_vec(),
            "empty query must keep the 16-item nav contract"
        );

        shell.set_palette_query("startup");
        assert!(shell.palette_results().contains(&Msg::StartupCenter));
        shell.set_palette_query("welcome");
        assert!(shell.palette_results().contains(&Msg::Welcome));
        shell.set_palette_query("nav.");
        assert_eq!(shell.palette_results().len(), NAV_ITEMS.len());
        shell.set_palette_query("definitely-no-such-page");
        assert!(shell.palette_results().is_empty());

        shell.set_palette_query("startup");
        assert_eq!(shell.confirm_palette_selection(), Some(Msg::StartupCenter));
        assert_eq!(shell.active(), Msg::StartupCenter);
        assert!(!shell.palette_open());
    }

    #[test]
    fn routes_resolve_to_real_pages_and_unknown_routes_show_not_found() {
        let mut shell = AppShell::new(ThemeName::ChironLight, Lang::EnUs);
        assert_eq!(shell.open_route("/settings?tab=updates"), Msg::NavSettings);
        assert_eq!(shell.active(), Msg::NavSettings);
        assert!(shell.not_found_route().is_none());

        assert_eq!(shell.open_route("startup-center"), Msg::StartupCenter);
        assert_eq!(shell.active(), Msg::StartupCenter);

        assert_eq!(shell.open_route("legacy/share/abc"), Msg::NotFound);
        assert_eq!(shell.active(), Msg::NotFound);
        assert_eq!(shell.not_found_route(), Some("legacy/share/abc"));

        assert!(shell.navigate_to(Msg::NavHome));
        assert_eq!(shell.active(), Msg::NavHome);
        assert!(shell.not_found_route().is_none());
        assert!(!shell.navigate_to(Msg::Send));
    }

    #[test]
    fn incompatible_server_meta_blocks_pages_until_a_real_compatible_result() {
        let mut shell =
            AppShell::with_client(ThemeName::ChironDark, Lang::EnUs, Arc::new(StubClient));
        assert_eq!(shell.server_meta_probe(), &ServerMetaProbe::Loading);
        assert!(!shell.schema_blocked());

        shell.apply_server_meta_probe(ServerMetaProbe::from_result(Ok(server_meta(
            SERVER_PROTOCOL_VERSION + 1,
        ))));
        assert!(shell.schema_blocked());
        assert!(matches!(
            shell.server_meta_probe(),
            ServerMetaProbe::Incompatible { .. }
        ));

        // A failed probe cannot clear a confirmed incompatibility.
        shell.apply_server_meta_probe(ServerMetaProbe::from_result(Err(ClientError::Unsupported(
            "metadata endpoint unavailable".to_owned(),
        ))));
        assert!(shell.schema_blocked());
        assert!(matches!(
            shell.server_meta_probe(),
            ServerMetaProbe::Unavailable { .. }
        ));

        // Only a genuinely compatible server meta releases the block.
        shell.apply_server_meta_probe(ServerMetaProbe::from_result(Ok(server_meta(
            SERVER_PROTOCOL_VERSION,
        ))));
        assert!(!shell.schema_blocked());
        assert!(matches!(
            shell.server_meta_probe(),
            ServerMetaProbe::Compatible(_)
        ));
    }

    #[test]
    fn empty_ready_conversation_list_shows_welcome_once() {
        let mut shell =
            AppShell::with_client(ThemeName::ChironDark, Lang::EnUs, Arc::new(StubClient));
        let owner = AuthUser {
            id: "owner-1".to_owned(),
            email: "owner@local".to_owned(),
            name: "Owner".to_owned(),
            role: "owner".to_owned(),
            ..AuthUser::default()
        };
        shell.chat.apply_hydration(HydrationOutcome::Ready {
            user: owner.clone(),
            sessions: Vec::new(),
        });
        shell.maybe_show_welcome();
        assert_eq!(shell.active(), Msg::Welcome);
        assert_eq!(shell.welcome_state().signed_in_as.as_deref(), Some("Owner"));

        shell.select(Msg::NavHome);
        shell.maybe_show_welcome();
        assert_eq!(
            shell.active(),
            Msg::NavHome,
            "welcome must not steal navigation a second time"
        );

        let mut with_session =
            AppShell::with_client(ThemeName::ChironDark, Lang::EnUs, Arc::new(StubClient));
        with_session.chat.apply_hydration(HydrationOutcome::Ready {
            user: owner,
            sessions: vec![SessionSummary {
                id: "sess-1".to_owned(),
                title: "Existing".to_owned(),
                model: None,
                created_at: 1,
                updated_at: 1,
            }],
        });
        with_session.maybe_show_welcome();
        assert_eq!(with_session.active(), Msg::NavHome);
    }

    #[test]
    fn pre_auth_welcome_can_open_settings_and_close_it_without_a_session() {
        let mut shell =
            AppShell::with_client(ThemeName::ChironDark, Lang::EnUs, Arc::new(StubClient));
        shell.require_authentication_state();
        assert!(shell.auth_required());
        assert!(
            !shell.welcome_dismissed,
            "a first run without a session starts on the welcome page"
        );
        assert!(!shell.auth_settings_open);
        assert!(shell.open_pre_auth_settings());
        assert!(shell.auth_settings_open);
        shell.close_pre_auth_settings();
        assert!(!shell.auth_settings_open);
        assert!(shell.pages.settings.is_none());

        // Signing in from the root Welcome records that the welcome was already dismissed.
        shell.welcome_dismissed = true;
        shell.require_authentication_state();
        assert!(shell.welcome_dismissed);
    }

    #[test]
    fn welcome_and_startup_center_use_the_real_connection_source_and_client_version() {
        let mut shell =
            AppShell::with_client(ThemeName::ChironDark, Lang::EnUs, Arc::new(StubClient));
        assert_eq!(
            shell.welcome_state().connection,
            ConnectionView::Unknown { reason: None },
            "without a host connection source the mode is unknown, not guessed"
        );
        shell.set_connection_settings_source(Arc::new(RemoteConnectionSource));

        assert_eq!(
            shell.welcome_state().connection,
            ConnectionView::Remote {
                api_url: Some("https://chiron.example.com".to_owned())
            }
        );
        let startup = shell.startup_center_state();
        assert_eq!(startup.version, crate::VERSION);
        assert_eq!(startup.connection, shell.welcome_state().connection);
        assert!(
            startup.recent_startup.is_none(),
            "the current host provides no startup diagnostics; the page must say so"
        );
    }
}
