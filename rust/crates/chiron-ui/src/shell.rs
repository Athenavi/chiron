//! 可交互应用壳：侧栏导航、页面骨架、主题/语言切换、RTL 与命令面板。
//!
//! 控件只依赖 gpui-kit 的 prelude、键盘事件与原生元素，样式和文案来自
//! [`crate::theme`] 与 [`crate::i18n`]，因此桌面端与 wasm 共用同一份状态逻辑。

use std::sync::Arc;

use chiron_client::{ChironClient, MessageSummary, SessionSummary};
use gpui_kit::base::{LayoutDirection, LogicalStyledExt as _, StyledExt as _};
use gpui_kit::component::input::{InputEvent, Textarea, TextareaState};
use gpui_kit::prelude::{
    FluentBuilder as _, InteractiveElement as _, StatefulInteractiveElement as _,
};
use gpui_kit::*;

use crate::chat::{
    self, ApprovalDecision, ApprovalRequest, ChatFailure, ChatPhase, ChatState, HistoryRow,
    HistoryToolCall, HistoryToolStatus, MessagePhase, ReplyFailure, ToolApprovalState,
    ToolCallCard, ToolCallStatus, TurnRequest, format_session_time, history_rows,
    message_role_label, user_display_name,
};
use crate::i18n::{Lang, Msg, tr};
use crate::theme::{ChironTheme, ThemeName, theme_for};
use crate::tokens::{
    CONTROL_HEIGHT_SM, FONT_SIZE_2XL, FONT_SIZE_BASE, FONT_SIZE_LG, FONT_SIZE_SM, FONT_SIZE_XS,
    LINE_HEIGHT_NORMAL, LINE_HEIGHT_SNUG, SIDEBAR_WIDTH, STATUS_BAR_HEIGHT, TITLE_BAR_HEIGHT,
    hex_to_rgb_u32, hex_to_u32,
};

actions!(chiron_ui, [ToggleCommandPalette]);

const PALETTE_WIDTH: f32 = 560.0;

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
fn color_u32(hex: &str) -> u32 {
    hex_to_rgb_u32(hex).unwrap_or(0)
}

/// 十六进制令牌 → `gpui::rgba` 需要的 `0xRRGGBBAA`；非法令牌回退为透明。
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
    lang: Lang,
    active: Msg,
    palette_open: bool,
    palette_query: String,
    palette_selected: usize,
    focus_handle: Option<FocusHandle>,
    client: Option<Arc<dyn ChironClient>>,
    chat: ChatState,
    hydration_started: bool,
    chat_scroll: ScrollHandle,
    input_state: Option<Entity<TextareaState>>,
    input_placeholder_lang: Option<Lang>,
    pending_input_clear: bool,
    _input_subscription: Option<Subscription>,
    /// 当前审批参数编辑框；一次只允许编辑一张工具卡。
    approval_edit_input: Option<ApprovalEditInput>,
    /// 当前回合的会话级 SSE 消费任务；丢弃任务会取消 future 并关闭其订阅流。
    stream_task: Option<Task<()>>,
    /// 当前生成回合的思考过程块是否展开；新回合开始时重置为展开。
    thinking_open: bool,
}

/// 一张工具卡的审批参数编辑输入框及其文本订阅。
struct ApprovalEditInput {
    tool_call_id: String,
    state: Entity<TextareaState>,
    placeholder_lang: Lang,
    _subscription: Subscription,
}

/// 工具卡编辑区的操作按钮。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EditAction {
    Apply,
    Cancel,
}

impl AppShell {
    /// 按主题名与语言创建壳视图；默认选中首页。
    pub fn new(theme: ThemeName, lang: Lang) -> Self {
        Self {
            theme: theme_for(theme),
            lang,
            active: NAV_ITEMS.first().copied().unwrap_or(Msg::NavHome),
            palette_open: false,
            palette_query: String::new(),
            palette_selected: 0,
            focus_handle: None,
            client: None,
            chat: ChatState::new(),
            hydration_started: false,
            chat_scroll: ScrollHandle::new(),
            input_state: None,
            input_placeholder_lang: None,
            pending_input_clear: false,
            _input_subscription: None,
            approval_edit_input: None,
            stream_task: None,
            thinking_open: true,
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
            ..Self::new(theme, lang)
        }
    }

    /// 当前主题。
    pub fn theme(&self) -> &ChironTheme {
        &self.theme
    }

    /// 切换主题（`Chiron Light` / `Chiron Dark`）。
    pub fn set_theme(&mut self, name: ThemeName) {
        self.theme = theme_for(name);
    }

    /// 在 `Chiron Light` 与 `Chiron Dark` 之间切换。
    pub fn toggle_theme(&mut self) {
        let next = if self.theme.is_dark() {
            ThemeName::ChironLight
        } else {
            ThemeName::ChironDark
        };
        self.set_theme(next);
    }

    /// 当前语言。
    pub fn lang(&self) -> Lang {
        self.lang
    }

    /// 切换语言；`ar` 由 [`Lang::is_rtl`] 标记为 RTL。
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

    /// 当前 Chat 页的用户/会话加载状态；未注入 client 时为
    /// [`ChatPhase::Static`]。
    pub fn chat_state(&self) -> &ChatState {
        &self.chat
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
        NAV_ITEMS
            .iter()
            .copied()
            .filter(|msg| page_matches(self.lang, *msg, &self.palette_query))
            .collect()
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

    /// 启动（或重试）hydration：在 UI 线程派发 future，完成后回到 UI 线程写状态并重绘。
    fn start_hydration(&mut self, cx: &mut Context<Self>) {
        self.stop_stream();
        let Some(client) = self.client.clone() else {
            return;
        };
        self.chat.begin_hydration();
        self.approval_edit_input = None;
        cx.spawn(async move |this, cx| {
            let outcome = chat::hydrate(client.as_ref()).await;
            let _ = this.update(cx, |shell, cx| {
                shell.chat.apply_hydration(outcome);
                // 默认选中项（或保留的选中项）确定后立即加载其消息；空列表不会发请求。
                shell.start_message_load(cx);
                cx.notify();
            });
        })
        .detach();
    }

    /// 加载当前选中会话的消息；响应回来时由 [`ChatState`] 的代数守卫决定是否应用。
    fn start_message_load(&mut self, cx: &mut Context<Self>) {
        // 切换会话、新建会话、hydration 与重新加载都会走到这里：旧回合的流式订阅必须先丢弃。
        self.stop_stream();
        let Some(client) = self.client.clone() else {
            return;
        };
        let request = self.chat.begin_message_load();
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
        cx.notify();
        cx.spawn(async move |this, cx| {
            let outcome = chat::send_message(client.as_ref(), &session_id, &content).await;
            let _ = this.update(cx, |shell, cx| {
                let succeeded = outcome.is_ok();
                if shell.chat.apply_send(&request, outcome) && succeeded {
                    // 仅当 ChatState 确实按发送成功清空了输入时才同步清空真实输入组件。
                    if shell.chat.draft().is_empty() {
                        shell.pending_input_clear = true;
                    }
                    shell.chat_scroll.scroll_to_bottom();
                    // 发送成功才启动回复；发送失败保留草稿且不会触发 run_turn。
                    shell.start_turn(cx);
                }
                cx.notify();
            });
        })
        .detach();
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

    fn title_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = self.theme;
        let lang = self.lang;
        let language_buttons = Lang::ALL
            .iter()
            .map(|lang| {
                self.language_button("titlebar.language", *lang, cx)
                    .into_any_element()
            })
            .collect::<Vec<_>>();
        div()
            .id("shell-titlebar")
            .flex_row_dir(cx)
            .items_center()
            .w_full()
            .flex_none()
            .h(px(TITLE_BAR_HEIGHT))
            .px_3()
            .gap_2()
            .bg(gpui_kit::rgb(color_u32(theme.base)))
            .border_b_1()
            .border_color(gpui_kit::rgb(color_u32(theme.border)))
            .text_size(px(FONT_SIZE_SM))
            .text_color(gpui_kit::rgb(color_u32(theme.text)))
            .child(div().font_semibold().child(tr(lang, Msg::AppName)))
            .child(div().flex_1())
            .child(
                div()
                    .id("open-command-palette")
                    .role(Role::Button)
                    .tab_index(0)
                    .accessibility_id("open-command-palette")
                    .aria_label(tr(lang, Msg::CommandPalette))
                    .aria_keyshortcuts("Ctrl+K")
                    .flex_row_dir(cx)
                    .items_center()
                    .gap_2()
                    .h(px(CONTROL_HEIGHT_SM))
                    .px_2()
                    .rounded_md()
                    .border_1()
                    .border_color(gpui_kit::rgb(color_u32(theme.border)))
                    .bg(gpui_kit::rgb(color_u32(theme.surface)))
                    .text_size(px(FONT_SIZE_XS))
                    .text_color(gpui_kit::rgb(color_u32(theme.muted)))
                    .cursor_pointer()
                    .hover({
                        let hover = theme.hover;
                        move |style| style.bg(gpui_kit::rgb(color_u32(hover)))
                    })
                    .child(tr(lang, Msg::CommandPalette))
                    .child(
                        div()
                            .px_1()
                            .rounded_sm()
                            .bg(gpui_kit::rgb(color_u32(theme.active)))
                            .text_color(gpui_kit::rgb(color_u32(theme.text)))
                            .child("Ctrl+K"),
                    )
                    .on_click(cx.listener(Self::on_open_palette_click)),
            )
            .child(
                div()
                    .id("toggle-theme")
                    .role(Role::Button)
                    .tab_index(0)
                    .accessibility_id("toggle-theme")
                    .aria_label(format!(
                        "{}: {}",
                        tr(lang, Msg::ThemeLabel),
                        theme.name.display_name()
                    ))
                    .h_flex()
                    .items_center()
                    .h(px(CONTROL_HEIGHT_SM))
                    .px_2()
                    .rounded_md()
                    .border_1()
                    .border_color(gpui_kit::rgb(color_u32(theme.border)))
                    .bg(gpui_kit::rgb(color_u32(theme.surface)))
                    .text_size(px(FONT_SIZE_XS))
                    .text_color(gpui_kit::rgb(color_u32(theme.text)))
                    .cursor_pointer()
                    .hover({
                        let hover = theme.hover;
                        move |style| style.bg(gpui_kit::rgb(color_u32(hover)))
                    })
                    .child(theme.name.display_name())
                    .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                        this.toggle_theme();
                        cx.notify();
                    })),
            )
            .children(language_buttons)
    }

    fn language_button(
        &self,
        scope: &'static str,
        lang: Lang,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let theme = self.theme;
        let selected = self.lang == lang;
        let background = if selected {
            theme.selection
        } else {
            theme.surface
        };
        let foreground = if selected { theme.text } else { theme.muted };
        div()
            .id(format!("{scope}.{}", lang.tag()))
            .role(Role::Button)
            .tab_index(0)
            .accessibility_id(format!("{scope}.{}", lang.tag()))
            .aria_label(lang.display_name())
            .aria_selected(selected)
            .h_flex()
            .items_center()
            .h(px(CONTROL_HEIGHT_SM))
            .px_2()
            .rounded_md()
            .border_1()
            .border_color(gpui_kit::rgb(color_u32(if selected {
                theme.primary
            } else {
                theme.border
            })))
            .bg(gpui_kit::rgb(color_u32(background)))
            .text_size(px(FONT_SIZE_XS))
            .text_color(gpui_kit::rgb(color_u32(foreground)))
            .cursor_pointer()
            .hover({
                let hover = theme.hover;
                move |style| style.bg(gpui_kit::rgb(color_u32(hover)))
            })
            .child(lang.tag())
            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                this.set_lang(lang);
                sync_layout_direction(lang, cx);
                cx.notify();
            }))
    }

    fn nav_item(&self, index: usize, msg: Msg, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = self.theme;
        let lang = self.lang;
        let is_active = self.active == msg;
        let background = if is_active {
            theme.selection
        } else {
            theme.surface
        };
        let foreground = if is_active { theme.text } else { theme.muted };
        let hover = if is_active { theme.active } else { theme.hover };
        div()
            .id(("nav-item", index))
            .role(Role::Button)
            .tab_index(0)
            .accessibility_id(msg.key())
            .aria_label(tr(lang, msg))
            .aria_selected(is_active)
            .h_flex()
            .items_center()
            .w_full()
            .px_3()
            .py_2()
            .rounded_md()
            .bg(gpui_kit::rgb(color_u32(background)))
            .text_size(px(FONT_SIZE_BASE))
            .text_color(gpui_kit::rgb(color_u32(foreground)))
            .cursor_pointer()
            .hover(move |style| style.bg(gpui_kit::rgb(color_u32(hover))))
            .child(tr(lang, msg))
            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                this.select(msg);
                this.close_palette();
                cx.notify();
            }))
    }

    fn sidebar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = self.theme;
        let items = NAV_ITEMS
            .iter()
            .enumerate()
            .map(|(index, msg)| self.nav_item(index, *msg, cx).into_any_element())
            .collect::<Vec<_>>();
        div()
            .id("shell-sidebar")
            .v_flex()
            .flex_none()
            .h_full()
            .w(px(SIDEBAR_WIDTH))
            .p_3()
            .gap_1()
            .bg(gpui_kit::rgb(color_u32(theme.surface)))
            .border_e(px(1.0), cx)
            .border_color(gpui_kit::rgb(color_u32(theme.border)))
            .children(items)
    }

    fn nav_tile(&self, id: &'static str, msg: Msg, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = self.theme;
        let lang = self.lang;
        div()
            .id(id)
            .role(Role::Button)
            .tab_index(0)
            .accessibility_id(id)
            .aria_label(tr(lang, msg))
            .flex_1()
            .h_flex()
            .items_center()
            .justify_center()
            .px_4()
            .py_4()
            .rounded_lg()
            .border_1()
            .border_color(gpui_kit::rgb(color_u32(theme.border)))
            .bg(gpui_kit::rgb(color_u32(theme.surface)))
            .text_size(px(FONT_SIZE_BASE))
            .text_color(gpui_kit::rgb(color_u32(theme.text)))
            .cursor_pointer()
            .hover({
                let hover = theme.hover;
                move |style| style.bg(gpui_kit::rgb(color_u32(hover)))
            })
            .child(tr(lang, msg))
            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                this.select(msg);
                cx.notify();
            }))
    }

    fn home_page(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = self.theme;
        let lang = self.lang;
        let recent = self.home_recent_sessions(cx);
        div()
            .v_flex()
            .flex_1()
            .gap_3()
            .child(
                div()
                    .text_size(px(FONT_SIZE_SM))
                    .text_color(gpui_kit::rgb(color_u32(theme.muted)))
                    .child(tr(lang, Msg::HomeOverview)),
            )
            .child(
                div()
                    .flex_row_dir(cx)
                    .gap_3()
                    .child(self.nav_tile("home.open-chat", Msg::NavChat, cx))
                    .child(self.nav_tile("home.open-workbench", Msg::NavWorkbench, cx))
                    .child(self.nav_tile("home.open-settings", Msg::NavSettings, cx)),
            )
            .when_some(recent, |this, recent| this.child(recent))
    }

    /// Home 的最近会话卡片：仅在注入了 client 且列表已就绪时出现，最多展示三条。
    fn home_recent_sessions(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if self.client.is_none() || *self.chat.phase() != ChatPhase::Ready {
            return None;
        }
        let theme = self.theme;
        let lang = self.lang;
        let mut recent: Vec<&SessionSummary> = self.chat.sessions().iter().collect();
        recent.sort_by(|a, b| {
            b.updated_at
                .cmp(&a.updated_at)
                .then_with(|| b.created_at.cmp(&a.created_at))
        });
        let rows: Vec<AnyElement> = recent
            .iter()
            .take(3)
            .enumerate()
            .map(|(index, session)| {
                let id = session.id.clone();
                let title = session_title(session);
                let hover = theme.hover;
                div()
                    .id(("home-recent-session", index))
                    .role(Role::Button)
                    .tab_index(0)
                    .accessibility_id(format!("home.recent-session.{index}"))
                    .aria_label(title.clone())
                    .flex_row_dir(cx)
                    .items_center()
                    .gap_3()
                    .w_full()
                    .px_3()
                    .py_2()
                    .rounded_md()
                    .border_1()
                    .border_color(gpui_kit::rgb(color_u32(theme.border)))
                    .bg(gpui_kit::rgb(color_u32(theme.surface)))
                    .cursor_pointer()
                    .hover(move |style| style.bg(gpui_kit::rgb(color_u32(hover))))
                    .child(
                        div()
                            .flex_1()
                            .text_size(px(FONT_SIZE_BASE))
                            .text_color(gpui_kit::rgb(color_u32(theme.text)))
                            .child(title),
                    )
                    .children(session_time(session).map(|time| {
                        div()
                            .text_size(px(FONT_SIZE_XS))
                            .text_color(gpui_kit::rgb(color_u32(theme.muted)))
                            .child(time)
                    }))
                    .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                        let changed = this.chat.selected_id() != Some(id.as_str());
                        if this.chat.select(&id) {
                            if changed {
                                this.start_message_load(cx);
                            }
                            this.select(Msg::NavChat);
                            cx.notify();
                        }
                    }))
                    .into_any_element()
            })
            .collect();
        let body: AnyElement = if rows.is_empty() {
            div()
                .text_size(px(FONT_SIZE_SM))
                .text_color(gpui_kit::rgb(color_u32(theme.muted)))
                .child(tr(lang, Msg::ChatEmptySessions))
                .into_any_element()
        } else {
            div().v_flex().gap_2().children(rows).into_any_element()
        };
        Some(
            div()
                .id("home-recent-sessions")
                .accessibility_id("home-recent-sessions")
                .v_flex()
                .gap_3()
                .p_4()
                .rounded_lg()
                .border_1()
                .border_color(gpui_kit::rgb(color_u32(theme.border)))
                .bg(gpui_kit::rgb(color_u32(theme.surface)))
                .child(
                    div()
                        .text_size(px(FONT_SIZE_SM))
                        .font_semibold()
                        .text_color(gpui_kit::rgb(color_u32(theme.text)))
                        .child(tr(lang, Msg::HomeRecentSessions)),
                )
                .child(body)
                .into_any_element(),
        )
    }

    fn chat_page(&self, cx: &mut Context<Self>) -> impl IntoElement {
        if self.client.is_some() {
            self.chat_page_with_client(cx).into_any_element()
        } else {
            self.chat_static_page(cx).into_any_element()
        }
    }

    fn chat_static_page(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = self.theme;
        let lang = self.lang;
        div()
            .v_flex()
            .flex_1()
            .gap_4()
            .justify_between()
            .child(
                div()
                    .v_flex()
                    .flex_1()
                    .items_center()
                    .justify_center()
                    .gap_2()
                    .p_6()
                    .rounded_lg()
                    .border_1()
                    .border_color(gpui_kit::rgb(color_u32(theme.border)))
                    .bg(gpui_kit::rgb(color_u32(theme.surface)))
                    .child(
                        div()
                            .text_size(px(FONT_SIZE_LG))
                            .font_semibold()
                            .text_color(gpui_kit::rgb(color_u32(theme.text)))
                            .child(tr(lang, Msg::ChatEmpty)),
                    )
                    .child(
                        div()
                            .text_size(px(FONT_SIZE_SM))
                            .text_color(gpui_kit::rgb(color_u32(theme.muted)))
                            .text_center()
                            .child(tr(lang, Msg::PagePreview)),
                    ),
            )
            // 静态输入区骨架：发送与附件接入会话运行时前不假装可交互。
            .child(
                div()
                    .v_flex()
                    .w_full()
                    .gap_3()
                    .p_4()
                    .rounded_xl()
                    .border_1()
                    .border_color(gpui_kit::rgb(color_u32(theme.border)))
                    .bg(gpui_kit::rgb(color_u32(theme.surface)))
                    .child(
                        div()
                            .text_size(px(FONT_SIZE_BASE))
                            .text_color(gpui_kit::rgb(color_u32(theme.muted)))
                            .child(tr(lang, Msg::ChatPlaceholder)),
                    )
                    .child(
                        div()
                            .flex_row_dir(cx)
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .px_2()
                                    .py_1()
                                    .rounded_md()
                                    .bg(gpui_kit::rgb(color_u32(theme.code_bg)))
                                    .text_size(px(FONT_SIZE_XS))
                                    .text_color(gpui_kit::rgb(color_u32(theme.muted)))
                                    .child(tr(lang, Msg::Attach)),
                            )
                            .child(div().flex_1())
                            .child(
                                div()
                                    .px_3()
                                    .py_1()
                                    .rounded_md()
                                    .bg(gpui_kit::rgb(color_u32(theme.primary)))
                                    .text_size(px(FONT_SIZE_XS))
                                    .text_color(gpui_kit::rgb(color_u32(theme.on_primary)))
                                    .child(tr(lang, Msg::Send)),
                            ),
                    ),
            )
    }

    fn chat_page_with_client(&self, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .id("chat-page")
            .flex_row_dir(cx)
            .flex_1()
            .min_w_0()
            .min_h_0()
            .w_full()
            .gap_4()
            .overflow_hidden()
            .child(self.chat_sessions_panel(cx))
            .child(self.chat_detail_panel(cx))
    }

    fn chat_sessions_panel(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = self.theme;
        let lang = self.lang;
        let body: AnyElement = match self.chat.phase() {
            ChatPhase::Static | ChatPhase::Failed(_) => div().flex_1().into_any_element(),
            ChatPhase::Loading => self
                .chat_panel_message("chat-sessions-loading", tr(lang, Msg::ChatLoadingSessions))
                .into_any_element(),
            ChatPhase::Ready => {
                if self.chat.sessions().is_empty() {
                    self.chat_panel_message("chat-sessions-empty", tr(lang, Msg::ChatEmptySessions))
                        .into_any_element()
                } else {
                    let rows = self
                        .chat
                        .sessions()
                        .iter()
                        .enumerate()
                        .map(|(index, session)| {
                            let selected = self.chat.selected_id() == Some(session.id.as_str());
                            self.session_row(index, session, selected, cx)
                                .into_any_element()
                        })
                        .collect::<Vec<_>>();
                    div()
                        .id("chat-session-list")
                        .role(Role::List)
                        .accessibility_id("chat-session-list")
                        .aria_label(tr(lang, Msg::ChatSessions))
                        .v_flex()
                        .flex_1()
                        .gap_2()
                        .overflow_y_scroll()
                        .children(rows)
                        .into_any_element()
                }
            }
        };
        div()
            .id("chat-sessions-panel")
            .v_flex()
            .flex_none()
            .w(px(260.0))
            .h_full()
            .gap_3()
            .p_3()
            .rounded_lg()
            .border_1()
            .border_color(gpui_kit::rgb(color_u32(theme.border)))
            .bg(gpui_kit::rgb(color_u32(theme.surface)))
            .child(
                div()
                    .flex_row_dir(cx)
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        div()
                            .text_size(px(FONT_SIZE_SM))
                            .font_semibold()
                            .text_color(gpui_kit::rgb(color_u32(theme.text)))
                            .child(tr(lang, Msg::ChatSessions)),
                    )
                    .child(self.chat_new_session_button(cx)),
            )
            .child(body)
    }

    fn chat_detail_panel(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = self.theme;
        let lang = self.lang;
        let mut header: Vec<AnyElement> = Vec::new();
        if let Some(user) = self.chat.user() {
            let name = user_display_name(user);
            let name = if name.is_empty() {
                "—".to_owned()
            } else {
                name
            };
            let role = user.role.trim();
            let identity = if role.is_empty() {
                name.clone()
            } else {
                format!("{name} · {role}")
            };
            let email = user.email.trim();
            let show_email = !email.is_empty() && email != name.as_str();
            header.push(
                div()
                    .id("chat-account")
                    .accessibility_id("chat-account")
                    .v_flex()
                    .w_full()
                    .min_w_0()
                    .gap_1()
                    .child(
                        div()
                            .text_size(px(FONT_SIZE_XS))
                            .text_color(gpui_kit::rgb(color_u32(theme.muted)))
                            .child(tr(lang, Msg::ChatAccount)),
                    )
                    .child(
                        div()
                            .w_full()
                            .min_w_0()
                            .whitespace_normal()
                            .text_size(px(FONT_SIZE_BASE))
                            .font_semibold()
                            .text_color(gpui_kit::rgb(color_u32(theme.text)))
                            .child(identity),
                    )
                    .when(show_email, |this| {
                        this.child(
                            div()
                                .w_full()
                                .min_w_0()
                                .whitespace_normal()
                                .text_size(px(FONT_SIZE_XS))
                                .text_color(gpui_kit::rgb(color_u32(theme.muted)))
                                .child(email.to_owned()),
                        )
                    })
                    .into_any_element(),
            );
        }
        let content: AnyElement = match self.chat.phase() {
            ChatPhase::Static => div().into_any_element(),
            ChatPhase::Loading => self
                .chat_panel_message("chat-detail-loading", tr(lang, Msg::ChatLoadingSessions))
                .into_any_element(),
            ChatPhase::Failed(failure) => div()
                .id("chat-detail-error")
                .accessibility_id("chat-detail-error")
                .v_flex()
                .items_start()
                .gap_3()
                .child(
                    div()
                        .text_size(px(FONT_SIZE_BASE))
                        .text_color(gpui_kit::rgb(color_u32(theme.danger)))
                        .child(tr(lang, failure.message(Msg::ChatLoadFailed))),
                )
                .child(self.chat_retry_button("chat-retry-hydration", cx))
                .into_any_element(),
            ChatPhase::Ready => {
                let mut blocks: Vec<AnyElement> = Vec::new();
                if let Some(error) = self.chat.action_error() {
                    blocks.push(
                        div()
                            .id("chat-action-error")
                            .accessibility_id("chat-action-error")
                            .flex_row_dir(cx)
                            .items_center()
                            .gap_3()
                            .child(
                                div()
                                    .text_size(px(FONT_SIZE_SM))
                                    .text_color(gpui_kit::rgb(color_u32(theme.danger)))
                                    .child(tr(lang, error.message())),
                            )
                            .child(self.chat_retry_button("chat-retry-action", cx))
                            .into_any_element(),
                    );
                }
                let detail: AnyElement = match self.chat.selected_session() {
                    Some(session) => self.chat_session_detail(session, cx),
                    None if self.chat.sessions().is_empty() => self
                        .chat_panel_message("chat-detail-empty", tr(lang, Msg::ChatEmptySessions))
                        .into_any_element(),
                    None => self
                        .chat_panel_message(
                            "chat-detail-no-selection",
                            tr(lang, Msg::ChatNoSelection),
                        )
                        .into_any_element(),
                };
                blocks.push(detail);
                div()
                    .v_flex()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .min_w_0()
                    .gap_4()
                    .children(blocks)
                    .into_any_element()
            }
        };
        div()
            .id("chat-detail-panel")
            .v_flex()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .h_full()
            .gap_4()
            .p_4()
            .rounded_lg()
            .border_1()
            .border_color(gpui_kit::rgb(color_u32(theme.border)))
            .bg(gpui_kit::rgb(color_u32(theme.surface)))
            .overflow_hidden()
            .children(header)
            .child(
                div()
                    .v_flex()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .min_w_0()
                    .child(content),
            )
    }

    /// 选中会话的详情：标题、可滚动转录、发送错误与真实输入区。
    fn chat_session_detail(&self, session: &SessionSummary, cx: &mut Context<Self>) -> AnyElement {
        let theme = self.theme;
        let lang = self.lang;
        let mut blocks: Vec<AnyElement> = Vec::new();
        blocks.push(
            div()
                .v_flex()
                .w_full()
                .min_w_0()
                .flex_none()
                .gap_1()
                .child(
                    wrap_text_block(
                        div()
                            .text_size(px(FONT_SIZE_LG))
                            .font_semibold()
                            .text_color(gpui_kit::rgb(color_u32(theme.text))),
                        LINE_HEIGHT_NORMAL,
                    )
                    .child(session_title(session)),
                )
                .children(session_time(session).map(|time| {
                    div()
                        .text_size(px(FONT_SIZE_XS))
                        .text_color(gpui_kit::rgb(color_u32(theme.muted)))
                        .child(time)
                }))
                .into_any_element(),
        );
        if let Some(usage) = self.chat.usage() {
            let text = usage.label(lang);
            blocks.push(
                div()
                    .id("chat-usage")
                    .accessibility_id("chat.usage")
                    .aria_label(text.clone())
                    .flex_none()
                    .w_full()
                    .min_w_0()
                    .child(
                        wrap_text_block(
                            div()
                                .text_size(px(FONT_SIZE_XS))
                                .text_color(gpui_kit::rgb(color_u32(theme.muted))),
                            LINE_HEIGHT_SNUG,
                        )
                        .child(text),
                    )
                    .into_any_element(),
            );
        }
        blocks.push(self.chat_transcript(cx));
        if let Some(failure) = self.chat.reply_error() {
            blocks.push(self.chat_reply_error(failure, cx).into_any_element());
        }
        if let Some(failure) = self.chat.send_error() {
            blocks.push(self.chat_send_error(failure, cx).into_any_element());
        }
        blocks.push(self.chat_composer(cx).into_any_element());
        div()
            .id("chat-session-detail")
            .accessibility_id("chat-session-detail")
            .v_flex()
            .flex_1()
            .min_h_0()
            .min_w_0()
            .w_full()
            .gap_3()
            .children(blocks)
            .into_any_element()
    }

    /// 转录区：加载/空/错误重试/真实消息列表，长列表在自身容器内纵向滚动。
    fn chat_transcript(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = self.theme;
        let lang = self.lang;
        match self.chat.message_phase() {
            MessagePhase::Idle | MessagePhase::Loading => div()
                .id("chat-messages-loading")
                .accessibility_id("chat-messages-loading")
                .v_flex()
                .flex_1()
                .min_h_0()
                .w_full()
                .min_w_0()
                .px_3()
                .py_4()
                .whitespace_normal()
                .text_size(px(FONT_SIZE_SM))
                .text_color(gpui_kit::rgb(color_u32(theme.muted)))
                .child(tr(lang, Msg::ChatLoadingMessages))
                .into_any_element(),
            MessagePhase::Failed(failure) => div()
                .id("chat-messages-error")
                .accessibility_id("chat-messages-error")
                .v_flex()
                .flex_1()
                .min_h_0()
                .w_full()
                .min_w_0()
                .items_start()
                .gap_3()
                .px_3()
                .py_4()
                .child(
                    div()
                        .text_size(px(FONT_SIZE_SM))
                        .text_color(gpui_kit::rgb(color_u32(theme.danger)))
                        .child(tr(lang, failure.message(Msg::ChatMessagesLoadFailed))),
                )
                .child(self.chat_text_button(
                    "chat-messages-retry",
                    tr(lang, Msg::Retry),
                    true,
                    Self::on_retry_messages,
                    cx,
                ))
                .into_any_element(),
            MessagePhase::Ready => {
                let streaming = self.chat.streaming_draft();
                let thinking = self.chat.thinking_draft();
                let tools = self.chat.tool_cards();
                if self.chat.messages().is_empty()
                    && tools.is_empty()
                    && streaming.is_none()
                    && thinking.is_none()
                {
                    div()
                        .v_flex()
                        .flex_1()
                        .min_h_0()
                        .w_full()
                        .min_w_0()
                        .child(self.chat_panel_message(
                            "chat-messages-empty",
                            tr(lang, Msg::ChatEmptyMessages),
                        ))
                        .into_any_element()
                } else {
                    let history = history_rows(self.chat.messages());
                    let mut rows = history
                        .into_iter()
                        .enumerate()
                        .map(|(index, row)| match row {
                            HistoryRow::Message(message) => {
                                self.chat_message_row(index, message, cx).into_any_element()
                            }
                            HistoryRow::ToolCall(call) => self
                                .chat_history_tool_card(index, &call, cx)
                                .into_any_element(),
                        })
                        .collect::<Vec<_>>();
                    // 临时工具卡只用于展示当前生成回合的 tool_call/approval/tool_result；
                    // 最终响应落地后清空，由持久化的 assistant/tool 消息取代，不会重复显示。
                    for (index, card) in tools.iter().enumerate() {
                        rows.push(self.chat_tool_card(index, card, cx).into_any_element());
                    }
                    // 思考过程块位于 streaming assistant 气泡正上方，只在当前回合有非空思考
                    // 增量时出现；它由独立的 thinking 草稿渲染，不会混入正文或持久化消息。
                    if let Some(thinking) = thinking {
                        rows.push(self.chat_thinking_row(thinking, cx).into_any_element());
                    }
                    if let Some(text) = streaming {
                        rows.push(self.chat_streaming_row(text, cx).into_any_element());
                    }
                    div()
                        .id("chat-messages-scroll")
                        .role(Role::List)
                        .track_scroll(&self.chat_scroll)
                        .accessibility_id("chat-messages-list")
                        .aria_label(tr(lang, Msg::ChatMessages))
                        .v_flex()
                        .flex_1()
                        .min_h_0()
                        .w_full()
                        .min_w_0()
                        .gap_2()
                        .overflow_y_scroll()
                        .children(rows)
                        .into_any_element()
                }
            }
        }
    }

    /// 单条消息：区分角色、显示时间，内容按原文纯文本渲染（不解析 Markdown/HTML）。
    fn chat_message_row(
        &self,
        index: usize,
        message: &MessageSummary,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let theme = self.theme;
        let lang = self.lang;
        let role = message.role.trim().to_ascii_lowercase();
        let (background, border, accent) = match role.as_str() {
            "user" => (theme.selection, theme.primary, theme.primary),
            "assistant" => (theme.base, theme.border, theme.accent),
            "tool" => (theme.code_bg, theme.border, theme.info),
            _ => (theme.elevated, theme.border, theme.muted),
        };
        let role_label = match message_role_label(&message.role) {
            Some(label) => tr(lang, label).to_owned(),
            None => {
                let raw = message.role.trim();
                if raw.is_empty() {
                    "—".to_owned()
                } else {
                    raw.to_owned()
                }
            }
        };
        div()
            .id(("chat-message", index))
            .role(Role::ListItem)
            .accessibility_id(format!("chat.message.{index}"))
            .aria_label(role_label.clone())
            .v_flex()
            .w_full()
            .min_w_0()
            // 转录容器纵向滚动：每条消息保持自然高度，不允许被 flex 压缩后裁切。
            .flex_none()
            .gap_1()
            .px_3()
            .py_2()
            .rounded_md()
            .border_1()
            .border_color(gpui_kit::rgb(color_u32(border)))
            .bg(gpui_kit::rgb(color_u32(background)))
            .child(
                div()
                    .flex_row_dir(cx)
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .text_size(px(FONT_SIZE_XS))
                            .font_semibold()
                            .text_color(gpui_kit::rgb(color_u32(accent)))
                            .child(role_label),
                    )
                    .children(format_session_time(message.created_at).map(|time| {
                        div()
                            .text_size(px(FONT_SIZE_XS))
                            .text_color(gpui_kit::rgb(color_u32(theme.muted)))
                            .child(time)
                    })),
            )
            // 原文纯文本：GPUI 文本元素不会把内容解释为 Markdown、HTML 或可点击组件。
            // 宽度约束 + 自动换行让长消息随气泡宽度折行；GPUI 0.3 对无断行机会的超长 token
            // 也有按字素边界的应急断行，见 `wrap_text_block`。
            .child(
                wrap_text_block(
                    div()
                        .text_size(px(FONT_SIZE_BASE))
                        .text_color(gpui_kit::rgb(color_u32(theme.text))),
                    LINE_HEIGHT_NORMAL,
                )
                .child(message.content.clone()),
            )
    }

    /// 持久化历史中的只读工具卡：工具名、状态、参数与配对结果。
    ///
    /// 与当前回合的 [`Self::chat_tool_card`] 不同：这里不渲染 Approve / Reject / Edit
    /// 按钮，也不绑定任何点击、审批或编辑逻辑；没有结果时状态明确显示“未完成”。长参数/
    /// 结果沿用 400/600 字符摘要与自动换行，accessibility id 使用独立前缀与行索引，避免与
    /// 实时工具卡冲突。
    fn chat_history_tool_card(
        &self,
        index: usize,
        call: &HistoryToolCall,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let theme = self.theme;
        let lang = self.lang;
        let status = call.status();
        let status_color = match status {
            HistoryToolStatus::Succeeded => theme.success,
            HistoryToolStatus::Failed => theme.danger,
            HistoryToolStatus::Incomplete => theme.warning,
        };
        let mut view = div()
            .id(("chat-history-tool", index))
            .role(Role::ListItem)
            .accessibility_id(format!("chat.history-tool.{index}"))
            .aria_label(format!("{} {}", tr(lang, Msg::ChatToolCall), call.name))
            .v_flex()
            .w_full()
            .min_w_0()
            .flex_none()
            .gap_2()
            .px_3()
            .py_2()
            .rounded_md()
            .border_1()
            .border_color(gpui_kit::rgb(color_u32(theme.border)))
            .bg(gpui_kit::rgb(color_u32(theme.code_bg)))
            .child(
                div()
                    .flex_row_dir(cx)
                    .items_center()
                    .gap_2()
                    .w_full()
                    .min_w_0()
                    .child(
                        div()
                            .text_size(px(FONT_SIZE_XS))
                            .font_semibold()
                            .text_color(gpui_kit::rgb(color_u32(theme.info)))
                            .flex_none()
                            .child(tr(lang, Msg::ChatToolCall)),
                    )
                    .child(
                        div()
                            .min_w_0()
                            .whitespace_normal()
                            .text_size(px(FONT_SIZE_SM))
                            .font_semibold()
                            .text_color(gpui_kit::rgb(color_u32(theme.text)))
                            .child(call.name.clone()),
                    )
                    .child(div().flex_1())
                    .child(
                        div()
                            .text_size(px(FONT_SIZE_XS))
                            .text_color(gpui_kit::rgb(color_u32(status_color)))
                            .flex_none()
                            .child(tr(lang, status.message())),
                    ),
            );
        if !call.arguments.trim().is_empty() {
            view = view.child(
                div()
                    .id(("chat-history-tool-arguments", index))
                    .v_flex()
                    .w_full()
                    .min_w_0()
                    .gap_1()
                    .accessibility_id(format!("chat.history-tool.{index}.arguments"))
                    .child(
                        div()
                            .text_size(px(FONT_SIZE_XS))
                            .text_color(gpui_kit::rgb(color_u32(theme.muted)))
                            .child(tr(lang, Msg::ChatToolArguments)),
                    )
                    .child(
                        wrap_text_block(
                            div()
                                .text_size(px(FONT_SIZE_XS))
                                .text_color(gpui_kit::rgb(color_u32(theme.text))),
                            LINE_HEIGHT_SNUG,
                        )
                        .child(tool_text_summary(&call.arguments, 400)),
                    ),
            );
        }
        if let Some(result) = call.result() {
            let result_color = if status == HistoryToolStatus::Failed {
                theme.danger
            } else {
                theme.text
            };
            view = view.child(
                div()
                    .id(("chat-history-tool-result", index))
                    .v_flex()
                    .w_full()
                    .min_w_0()
                    .gap_1()
                    .accessibility_id(format!("chat.history-tool.{index}.result"))
                    .child(
                        div()
                            .text_size(px(FONT_SIZE_XS))
                            .text_color(gpui_kit::rgb(color_u32(theme.muted)))
                            .child(tr(lang, Msg::ChatToolResult)),
                    )
                    .child(
                        wrap_text_block(
                            div()
                                .text_size(px(FONT_SIZE_XS))
                                .text_color(gpui_kit::rgb(color_u32(result_color))),
                            LINE_HEIGHT_SNUG,
                        )
                        .child(tool_text_summary(&result.content, 600)),
                    ),
            );
        }
        view
    }

    /// 当前生成回合的临时工具卡：工具名/状态、参数、结果，以及等待审批时的
    /// Approve / Reject / Edit 按钮与参数编辑区（真实 on_click/Textarea；提交中禁用防重入；
    /// 失败显示本地化错误并可重试；提交成功后只显示已提交并等待 tool_result）。
    fn chat_tool_card(
        &self,
        index: usize,
        card: &ToolCallCard,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let theme = self.theme;
        let lang = self.lang;
        let status_color = match card.status() {
            ToolCallStatus::Running => theme.info,
            ToolCallStatus::AwaitingApproval => theme.warning,
            ToolCallStatus::Succeeded => theme.success,
            ToolCallStatus::Failed => theme.danger,
        };
        let mut view = div()
            .id(("chat-tool", index))
            .role(Role::ListItem)
            .accessibility_id(format!("chat.tool.{index}"))
            .aria_label(format!("{} {}", tr(lang, Msg::ChatToolCall), card.name()))
            .v_flex()
            .w_full()
            .min_w_0()
            .flex_none()
            .gap_2()
            .px_3()
            .py_2()
            .rounded_md()
            .border_1()
            .border_color(gpui_kit::rgb(color_u32(theme.border)))
            .bg(gpui_kit::rgb(color_u32(theme.code_bg)))
            .child(
                div()
                    .flex_row_dir(cx)
                    .items_center()
                    .gap_2()
                    .w_full()
                    .min_w_0()
                    .child(
                        div()
                            .text_size(px(FONT_SIZE_XS))
                            .font_semibold()
                            .text_color(gpui_kit::rgb(color_u32(theme.info)))
                            .flex_none()
                            .child(tr(lang, Msg::ChatToolCall)),
                    )
                    .child(
                        div()
                            .min_w_0()
                            .whitespace_normal()
                            .text_size(px(FONT_SIZE_SM))
                            .font_semibold()
                            .text_color(gpui_kit::rgb(color_u32(theme.text)))
                            .child(card.name().to_owned()),
                    )
                    .child(div().flex_1())
                    .child(
                        div()
                            .text_size(px(FONT_SIZE_XS))
                            .text_color(gpui_kit::rgb(color_u32(status_color)))
                            .flex_none()
                            .child(tr(lang, card.status().message())),
                    ),
            );
        if !card.arguments().trim().is_empty() {
            view = view.child(
                div()
                    .v_flex()
                    .w_full()
                    .min_w_0()
                    .gap_1()
                    .child(
                        div()
                            .text_size(px(FONT_SIZE_XS))
                            .text_color(gpui_kit::rgb(color_u32(theme.muted)))
                            .child(tr(lang, Msg::ChatToolArguments)),
                    )
                    .child(
                        wrap_text_block(
                            div()
                                .text_size(px(FONT_SIZE_XS))
                                .text_color(gpui_kit::rgb(color_u32(theme.text))),
                            LINE_HEIGHT_SNUG,
                        )
                        .child(tool_text_summary(card.arguments(), 400)),
                    ),
            );
        }
        if let Some(result) = card.result() {
            let result_color = if card.status() == ToolCallStatus::Failed {
                theme.danger
            } else {
                theme.text
            };
            view = view.child(
                div()
                    .v_flex()
                    .w_full()
                    .min_w_0()
                    .gap_1()
                    .child(
                        div()
                            .text_size(px(FONT_SIZE_XS))
                            .text_color(gpui_kit::rgb(color_u32(theme.muted)))
                            .child(tr(lang, Msg::ChatToolResult)),
                    )
                    .child(
                        wrap_text_block(
                            div()
                                .text_size(px(FONT_SIZE_XS))
                                .text_color(gpui_kit::rgb(color_u32(result_color))),
                            LINE_HEIGHT_SNUG,
                        )
                        .child(tool_text_summary(result, 600)),
                    ),
            );
        }
        if card.status() == ToolCallStatus::AwaitingApproval {
            let state = card.approval_state();
            let editing = self.chat.is_editing(card.id());
            if let ToolApprovalState::Failed { failure, .. } = state {
                view = view.child(
                    div()
                        .id(("chat-tool-error", index))
                        .accessibility_id(format!("chat.tool.{index}.error"))
                        .w_full()
                        .min_w_0()
                        .whitespace_normal()
                        .text_size(px(FONT_SIZE_XS))
                        .text_color(gpui_kit::rgb(color_u32(theme.danger)))
                        .child(tr(lang, failure.message())),
                );
            }
            let pending_label = match state {
                ToolApprovalState::Submitting(_) => Some(Msg::ChatApprovalSubmitting),
                ToolApprovalState::Submitted(_) => Some(Msg::ChatApprovalSubmitted),
                ToolApprovalState::Idle | ToolApprovalState::Failed { .. } => None,
            };
            if let Some(label) = pending_label {
                view = view.child(
                    div()
                        .w_full()
                        .min_w_0()
                        .whitespace_normal()
                        .text_size(px(FONT_SIZE_XS))
                        .text_color(gpui_kit::rgb(color_u32(theme.muted)))
                        .child(tr(lang, label)),
                );
            }
            // 编辑中只显示输入区与应用/取消按钮；已提交成功时只显示“已提交，等待后续
            // 事件”，不再提供可点击按钮；提交中保留禁用的按钮以体现防重复；空闲/失败时
            // 按钮可点击（失败即可重试）。同时只允许编辑一张卡，其他卡的 Edit 禁用。
            if editing {
                view = view.child(self.chat_tool_editor(index, card, cx));
            } else if !matches!(state, ToolApprovalState::Submitted(_)) {
                let responding = matches!(
                    state,
                    ToolApprovalState::Idle | ToolApprovalState::Failed { .. }
                );
                let edit_enabled = responding && self.chat.editing_tool_call_id().is_none();
                view = view.child(
                    div()
                        .flex_row_dir(cx)
                        .items_center()
                        .gap_2()
                        .w_full()
                        .min_w_0()
                        .flex_wrap()
                        .child(self.chat_approval_button(
                            index,
                            ApprovalDecision::Approve,
                            card.id(),
                            responding,
                            cx,
                        ))
                        .child(self.chat_approval_button(
                            index,
                            ApprovalDecision::Reject,
                            card.id(),
                            responding,
                            cx,
                        ))
                        .child(self.chat_approval_button(
                            index,
                            ApprovalDecision::Edit,
                            card.id(),
                            edit_enabled,
                            cx,
                        )),
                );
            }
        }
        view
    }

    /// 工具卡里的参数编辑区：真实 GPUI `Textarea` + “应用编辑/取消编辑”按钮。
    ///
    /// 只有当前编辑卡会渲染；输入框、错误与按钮都有按卡索引唯一的 accessibility_id。
    fn chat_tool_editor(
        &self,
        index: usize,
        card: &ToolCallCard,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let theme = self.theme;
        let lang = self.lang;
        let state = card.approval_state();
        let submitting = matches!(state, ToolApprovalState::Submitting(ApprovalDecision::Edit));
        let mut editor = div()
            .id(("chat-tool-edit", index))
            .accessibility_id(format!("chat.tool.{index}.edit-panel"))
            .v_flex()
            .w_full()
            .min_w_0()
            .gap_2()
            .child(
                div()
                    .w_full()
                    .min_w_0()
                    .text_size(px(FONT_SIZE_XS))
                    .text_color(gpui_kit::rgb(color_u32(theme.muted)))
                    .child(tr(lang, Msg::ChatToolArguments)),
            );
        if let Some(input) = self
            .approval_edit_input
            .as_ref()
            .map(|input| input.state.clone())
        {
            editor = editor.child(
                Textarea::new(&input)
                    .w_full()
                    .min_w_0()
                    // 提交中禁用输入，避免界面草稿与已发出的参数不一致。
                    .disabled(submitting)
                    .accessibility_id(format!("chat.tool.{index}.edit-input"))
                    .aria_label(tr(lang, Msg::ChatToolArguments)),
            );
        }
        if let Some(error) = self.chat.edit_error() {
            editor = editor.child(
                div()
                    .id(("chat-tool-edit-error", index))
                    .accessibility_id(format!("chat.tool.{index}.edit-error"))
                    .w_full()
                    .min_w_0()
                    .whitespace_normal()
                    .text_size(px(FONT_SIZE_XS))
                    .text_color(gpui_kit::rgb(color_u32(theme.danger)))
                    .child(tr(lang, error.message())),
            );
        }
        editor.child(
            div()
                .flex_row_dir(cx)
                .items_center()
                .gap_2()
                .w_full()
                .min_w_0()
                .flex_wrap()
                .child(self.chat_edit_action_button(
                    index,
                    EditAction::Apply,
                    card.id(),
                    !submitting && card.can_respond(),
                    cx,
                ))
                .child(self.chat_edit_action_button(
                    index,
                    EditAction::Cancel,
                    card.id(),
                    !submitting,
                    cx,
                )),
        )
    }

    /// 工具卡上的审批按钮；仅在 `enabled` 时绑定真实 on_click 监听。
    ///
    /// 批准/拒绝走 `start_approval` → `ChironClient::respond_approval(session, tool_call_id,
    /// decision, None, None)`；编辑先进入参数编辑态（`start_edit`），由“应用编辑”再提交
    /// `edit` 决定与解析后的 JSON object 参数。
    fn chat_approval_button(
        &self,
        index: usize,
        decision: ApprovalDecision,
        tool_call_id: &str,
        enabled: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let theme = self.theme;
        let lang = self.lang;
        let label = match decision {
            ApprovalDecision::Approve => tr(lang, Msg::ChatApprove),
            ApprovalDecision::Reject => tr(lang, Msg::ChatReject),
            ApprovalDecision::Edit => tr(lang, Msg::ChatEdit),
        };
        let id = match decision {
            ApprovalDecision::Approve => ("chat-tool-approve", index),
            ApprovalDecision::Reject => ("chat-tool-reject", index),
            ApprovalDecision::Edit => ("chat-tool-edit-trigger", index),
        };
        let suffix = match decision {
            ApprovalDecision::Approve => "approve",
            ApprovalDecision::Reject => "reject",
            ApprovalDecision::Edit => "edit",
        };
        let (background, foreground) = if enabled {
            match decision {
                ApprovalDecision::Approve => (theme.primary, theme.on_primary),
                // 拒绝使用带危险色文字的次要按钮样式，避免与批准按钮混淆。
                ApprovalDecision::Reject => (theme.surface, theme.danger),
                ApprovalDecision::Edit => (theme.surface, theme.text),
            }
        } else {
            (theme.active, theme.muted)
        };
        let hover = theme.hover;
        let tool_call_id = tool_call_id.to_owned();
        div()
            .id(id)
            .role(Role::Button)
            .tab_index(0)
            .accessibility_id(format!("chat.tool.{index}.{suffix}"))
            .aria_label(label)
            .px_3()
            .py_1()
            .rounded_md()
            .border_1()
            .border_color(gpui_kit::rgb(color_u32(theme.border)))
            .bg(gpui_kit::rgb(color_u32(background)))
            .text_size(px(FONT_SIZE_XS))
            .text_color(gpui_kit::rgb(color_u32(foreground)))
            .when(enabled, |this| {
                this.cursor_pointer()
                    .hover(move |style| style.bg(gpui_kit::rgb(color_u32(hover))))
                    .on_click(
                        cx.listener(move |this, _: &ClickEvent, window, cx| match decision {
                            ApprovalDecision::Edit => {
                                this.start_edit(&tool_call_id, window, cx);
                            }
                            ApprovalDecision::Approve | ApprovalDecision::Reject => {
                                this.start_approval(&tool_call_id, decision, cx);
                            }
                        }),
                    )
            })
            .child(label)
    }

    /// 编辑区的“应用编辑 / 取消编辑”按钮；禁用时不绑定 on_click，状态机同时拒绝重入。
    fn chat_edit_action_button(
        &self,
        index: usize,
        action: EditAction,
        tool_call_id: &str,
        enabled: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let theme = self.theme;
        let lang = self.lang;
        let (label, id, suffix, primary) = match action {
            EditAction::Apply => (
                tr(lang, Msg::ChatApplyEdit),
                ("chat-tool-edit-apply", index),
                "edit-apply",
                true,
            ),
            EditAction::Cancel => (
                tr(lang, Msg::ChatCancelEdit),
                ("chat-tool-edit-cancel", index),
                "edit-cancel",
                false,
            ),
        };
        let (background, foreground) = if enabled {
            if primary {
                (theme.primary, theme.on_primary)
            } else {
                (theme.surface, theme.text)
            }
        } else {
            (theme.active, theme.muted)
        };
        let hover = theme.hover;
        let tool_call_id = tool_call_id.to_owned();
        div()
            .id(id)
            .role(Role::Button)
            .tab_index(0)
            .accessibility_id(format!("chat.tool.{index}.{suffix}"))
            .aria_label(label)
            .px_3()
            .py_1()
            .rounded_md()
            .border_1()
            .border_color(gpui_kit::rgb(color_u32(theme.border)))
            .bg(gpui_kit::rgb(color_u32(background)))
            .text_size(px(FONT_SIZE_XS))
            .text_color(gpui_kit::rgb(color_u32(foreground)))
            .when(enabled, |this| {
                this.cursor_pointer()
                    .hover(move |style| style.bg(gpui_kit::rgb(color_u32(hover))))
                    .on_click(
                        cx.listener(
                            move |this, _: &ClickEvent, _: &mut Window, cx| match action {
                                EditAction::Apply => this.start_edit_approval(&tool_call_id, cx),
                                EditAction::Cancel => {
                                    if this.chat.cancel_edit() {
                                        this.approval_edit_input = None;
                                    }
                                    cx.notify();
                                }
                            },
                        ),
                    )
            })
            .child(label)
    }

    /// 发送失败提示与重试按钮；输入内容仍保留在输入组件中。
    fn chat_send_error(&self, failure: ChatFailure, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = self.theme;
        let lang = self.lang;
        div()
            .id("chat-send-error")
            .accessibility_id("chat-send-error")
            .flex_row_dir(cx)
            .items_center()
            .gap_3()
            .w_full()
            .child(
                div()
                    .min_w(px(0.0))
                    .flex_1()
                    .text_size(px(FONT_SIZE_SM))
                    .text_color(gpui_kit::rgb(color_u32(theme.danger)))
                    .child(tr(lang, failure.message(Msg::ChatSendFailed))),
            )
            .child(self.chat_text_button(
                "chat-send-retry",
                tr(lang, Msg::Retry),
                true,
                Self::on_send_click,
                cx,
            ))
    }

    /// 正在生成回合的“思考过程”块：位于 streaming assistant 气泡上方，默认展开、可点击折叠。
    ///
    /// 仅在 `ChatState::thinking_draft()` 为 `Some` 时渲染；最终响应落地、失败/取消或切换会话
    /// 后由状态机清空草稿，此块随之消失，不写入持久化转录。
    fn chat_thinking_row(&self, thinking: &str, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = self.theme;
        let lang = self.lang;
        let label = tr(lang, Msg::ChatThinking);
        let toggle_label = if self.thinking_open {
            tr(lang, Msg::ChatThinkingHide)
        } else {
            tr(lang, Msg::ChatThinkingShow)
        };
        let hover = theme.hover;
        div()
            .id("chat-thinking")
            .role(Role::ListItem)
            .accessibility_id("chat.thinking")
            .aria_label(label)
            .v_flex()
            .w_full()
            .min_w_0()
            .flex_none()
            .gap_1()
            .px_3()
            .py_2()
            .rounded_md()
            .border_1()
            .border_color(gpui_kit::rgb(color_u32(theme.border)))
            .bg(gpui_kit::rgb(color_u32(theme.surface)))
            .child(
                div()
                    .id("chat-thinking-toggle")
                    .role(Role::Button)
                    .tab_index(0)
                    .accessibility_id("chat.thinking.toggle")
                    .aria_label(toggle_label)
                    .aria_expanded(self.thinking_open)
                    .flex_row_dir(cx)
                    .items_center()
                    .gap_1()
                    .w_full()
                    .min_w_0()
                    .cursor_pointer()
                    .hover(move |style| style.bg(gpui_kit::rgb(color_u32(hover))))
                    .on_click(cx.listener(Self::on_toggle_thinking))
                    .child(
                        div()
                            .flex_none()
                            .text_size(px(FONT_SIZE_XS))
                            .text_color(gpui_kit::rgb(color_u32(theme.muted)))
                            .child(if self.thinking_open { "▾" } else { "▸" }),
                    )
                    .child(
                        div()
                            .text_size(px(FONT_SIZE_XS))
                            .font_semibold()
                            .text_color(gpui_kit::rgb(color_u32(theme.muted)))
                            .child(label),
                    ),
            )
            .when(self.thinking_open, |this| {
                this.child(
                    wrap_text_block(
                        div()
                            .text_size(px(FONT_SIZE_SM))
                            .text_color(gpui_kit::rgb(color_u32(theme.text))),
                        LINE_HEIGHT_NORMAL,
                    )
                    .child(thinking.to_owned()),
                )
            })
    }

    /// 正在生成的 assistant 草稿气泡：显示已累积文本与“正在生成”状态。
    ///
    /// 仅在 `ChatState::streaming_draft()` 为 `Some` 时出现在转录末尾；最终响应落地后由
    /// 持久化消息替换，不会与同一条 assistant 消息并存。
    fn chat_streaming_row(&self, text: &str, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = self.theme;
        let lang = self.lang;
        let role_label = tr(lang, Msg::ChatRoleAssistant);
        div()
            .id("chat-streaming")
            .role(Role::ListItem)
            .accessibility_id("chat.streaming")
            .aria_label(role_label)
            .v_flex()
            .w_full()
            .min_w_0()
            .flex_none()
            .gap_1()
            .px_3()
            .py_2()
            .rounded_md()
            .border_1()
            .border_color(gpui_kit::rgb(color_u32(theme.border)))
            .bg(gpui_kit::rgb(color_u32(theme.base)))
            .child(
                div()
                    .flex_row_dir(cx)
                    .items_center()
                    .gap_2()
                    .w_full()
                    .min_w_0()
                    .child(
                        div()
                            .flex_none()
                            .text_size(px(FONT_SIZE_XS))
                            .font_semibold()
                            .text_color(gpui_kit::rgb(color_u32(theme.accent)))
                            .child(role_label),
                    )
                    .child(
                        div()
                            .flex_none()
                            .text_size(px(FONT_SIZE_XS))
                            .text_color(gpui_kit::rgb(color_u32(theme.muted)))
                            .child(tr(lang, Msg::ChatGenerating)),
                    ),
            )
            .child(
                wrap_text_block(
                    div()
                        .text_size(px(FONT_SIZE_BASE))
                        .text_color(gpui_kit::rgb(color_u32(theme.text))),
                    LINE_HEIGHT_NORMAL,
                )
                .child(text.to_owned()),
            )
    }

    /// 自动回复失败提示与“重试回复”按钮；重试只再次调用 `run_turn`，不重发用户消息。
    fn chat_reply_error(&self, failure: ReplyFailure, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = self.theme;
        let lang = self.lang;
        div()
            .id("chat-reply-error")
            .accessibility_id("chat-reply-error")
            .flex_row_dir(cx)
            .items_center()
            .gap_3()
            .w_full()
            .child(
                div()
                    .min_w(px(0.0))
                    .flex_1()
                    .text_size(px(FONT_SIZE_SM))
                    .text_color(gpui_kit::rgb(color_u32(theme.danger)))
                    .child(tr(lang, failure.message())),
            )
            .child(self.chat_text_button(
                "chat-reply-retry",
                tr(lang, Msg::ChatRetryReply),
                true,
                Self::on_retry_reply,
                cx,
            ))
    }

    /// 底部真实输入区：gpui-component Textarea + 发送按钮。
    fn chat_composer(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = self.theme;
        let lang = self.lang;
        let sending = self.chat.is_sending();
        let generating = self.chat.is_generating();
        let can_cancel = self.chat.can_cancel();
        let stopping = self.chat.is_cancelling();
        let enabled = self.chat.can_send();
        let placeholder = tr(lang, Msg::ChatPlaceholder);
        let label = if generating {
            tr(lang, Msg::ChatGenerating)
        } else if sending {
            tr(lang, Msg::ChatSending)
        } else {
            tr(lang, Msg::Send)
        };
        div()
            .id("chat-composer")
            .accessibility_id("chat-composer")
            .v_flex()
            .flex_none()
            .w_full()
            .min_w_0()
            .gap_2()
            .p_3()
            .rounded_lg()
            .border_1()
            .border_color(gpui_kit::rgb(color_u32(theme.border)))
            .bg(gpui_kit::rgb(color_u32(theme.base)))
            .when_some(self.input_state.clone(), |this, input| {
                this.child(
                    Textarea::new(&input)
                        .w_full()
                        .min_w_0()
                        // 发送请求期间禁用输入；回复生成期间仍可继续编辑下一条草稿，
                        // 发送按钮由 can_send() 禁用，状态机也会拒绝重复发送。
                        .disabled(sending)
                        .accessibility_id("chat-input")
                        .aria_label(placeholder),
                )
            })
            .when_some(self.chat.cancel_error(), |this, failure| {
                this.child(
                    div()
                        .id("chat-stop-error")
                        .accessibility_id("chat-stop-error")
                        .w_full()
                        .min_w_0()
                        .whitespace_normal()
                        .text_size(px(FONT_SIZE_XS))
                        .text_color(gpui_kit::rgb(color_u32(theme.danger)))
                        .child(tr(lang, failure.message())),
                )
            })
            .child(
                div()
                    .flex_row_dir(cx)
                    .items_center()
                    .gap_2()
                    .w_full()
                    .min_w_0()
                    .child(div().flex_1())
                    // 生成/等待审批期间提供真实可用的停止按钮；停止请求提交中或已接受、
                    // 等待 run_turn 最终响应时显示“停止中…”并禁用防重复。
                    .when(generating, |this| {
                        this.child(self.chat_text_button(
                            "chat-stop",
                            if stopping {
                                tr(lang, Msg::ChatStopping)
                            } else {
                                tr(lang, Msg::Stop)
                            },
                            can_cancel,
                            Self::on_stop_click,
                            cx,
                        ))
                    })
                    .child(self.chat_text_button(
                        "chat-send",
                        label,
                        enabled,
                        Self::on_send_click,
                        cx,
                    )),
            )
    }

    /// 转录/发送操作按钮：禁用时仅保留视觉禁用态，点击由状态机的令牌守卫拒绝。
    fn chat_text_button(
        &self,
        id: &'static str,
        label: &'static str,
        enabled: bool,
        handler: impl Fn(&mut Self, &ClickEvent, &mut Window, &mut Context<Self>) + 'static,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let theme = self.theme;
        let hover = theme.hover;
        let background = if enabled { theme.primary } else { theme.active };
        let foreground = if enabled {
            theme.on_primary
        } else {
            theme.muted
        };
        div()
            .id(id)
            .role(Role::Button)
            .tab_index(0)
            .accessibility_id(id)
            .aria_label(label)
            .px_3()
            .py_1()
            .rounded_md()
            .border_1()
            .border_color(gpui_kit::rgb(color_u32(theme.border)))
            .bg(gpui_kit::rgb(color_u32(background)))
            .text_size(px(FONT_SIZE_XS))
            .text_color(gpui_kit::rgb(color_u32(foreground)))
            .when(enabled, |this| {
                this.cursor_pointer()
                    .hover(move |style| style.bg(gpui_kit::rgb(color_u32(hover))))
                    .on_click(cx.listener(handler))
            })
            .child(label)
    }

    fn chat_new_session_button(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = self.theme;
        let lang = self.lang;
        let creating = self.chat.is_creating();
        let enabled = *self.chat.phase() == ChatPhase::Ready && !creating;
        let label = if creating {
            tr(lang, Msg::ChatCreating)
        } else {
            tr(lang, Msg::NewSession)
        };
        let background = if enabled { theme.primary } else { theme.active };
        let foreground = if enabled {
            theme.on_primary
        } else {
            theme.muted
        };
        div()
            .id("chat-new-session")
            .role(Role::Button)
            .tab_index(0)
            .accessibility_id("chat-new-session")
            .aria_label(label)
            .px_3()
            .py_1()
            .rounded_md()
            .border_1()
            .border_color(gpui_kit::rgb(color_u32(theme.border)))
            .bg(gpui_kit::rgb(color_u32(background)))
            .text_size(px(FONT_SIZE_XS))
            .text_color(gpui_kit::rgb(color_u32(foreground)))
            .when(enabled, |this| this.cursor_pointer())
            .child(label)
            .on_click(cx.listener(Self::on_new_session_click))
    }

    fn chat_retry_button(&self, id: &'static str, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = self.theme;
        let lang = self.lang;
        let hover = theme.hover;
        div()
            .id(id)
            .role(Role::Button)
            .tab_index(0)
            .accessibility_id(id)
            .aria_label(tr(lang, Msg::Retry))
            .px_3()
            .py_1()
            .rounded_md()
            .border_1()
            .border_color(gpui_kit::rgb(color_u32(theme.border)))
            .bg(gpui_kit::rgb(color_u32(theme.surface)))
            .text_size(px(FONT_SIZE_XS))
            .text_color(gpui_kit::rgb(color_u32(theme.text)))
            .cursor_pointer()
            .hover(move |style| style.bg(gpui_kit::rgb(color_u32(hover))))
            .child(tr(lang, Msg::Retry))
            .on_click(cx.listener(Self::on_retry_hydration))
    }

    fn chat_panel_message(&self, id: &'static str, text: &'static str) -> impl IntoElement {
        let theme = self.theme;
        div()
            .id(id)
            .accessibility_id(id)
            .w_full()
            .min_w_0()
            .whitespace_normal()
            .px_3()
            .py_4()
            .text_size(px(FONT_SIZE_SM))
            .text_color(gpui_kit::rgb(color_u32(theme.muted)))
            .child(text)
    }

    fn session_row(
        &self,
        index: usize,
        session: &SessionSummary,
        selected: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let theme = self.theme;
        let id = session.id.clone();
        let title = session_title(session);
        let hover = if selected { theme.active } else { theme.hover };
        div()
            .id(("chat-session", index))
            .role(Role::ListItem)
            .tab_index(0)
            .accessibility_id(format!("chat.session.{index}"))
            .aria_label(title.clone())
            .aria_selected(selected)
            .v_flex()
            .w_full()
            .min_w_0()
            .gap_1()
            .px_3()
            .py_2()
            .rounded_md()
            .border_1()
            .border_color(gpui_kit::rgb(color_u32(if selected {
                theme.primary
            } else {
                theme.border
            })))
            .bg(gpui_kit::rgb(color_u32(if selected {
                theme.selection
            } else {
                theme.surface
            })))
            .cursor_pointer()
            .hover(move |style| style.bg(gpui_kit::rgb(color_u32(hover))))
            .child(
                div()
                    .w_full()
                    .min_w_0()
                    .whitespace_normal()
                    .text_size(px(FONT_SIZE_BASE))
                    .text_color(gpui_kit::rgb(color_u32(theme.text)))
                    .child(title),
            )
            .children(session_time(session).map(|time| {
                div()
                    .text_size(px(FONT_SIZE_XS))
                    .text_color(gpui_kit::rgb(color_u32(theme.muted)))
                    .child(time)
            }))
            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                let changed = this.chat.selected_id() != Some(id.as_str());
                if this.chat.select(&id) {
                    // 只有选中项真正变化时才加载；重复点击当前会话保持转录不变。
                    if changed {
                        this.start_message_load(cx);
                    }
                    cx.notify();
                }
            }))
    }

    fn workbench_page(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = self.theme;
        let lang = self.lang;
        let skeleton_line = |width: f32| {
            div()
                .h(px(8.0))
                .w(px(width))
                .rounded_sm()
                .bg(gpui_kit::rgb(color_u32(theme.active)))
        };
        div()
            .flex_row_dir(cx)
            .flex_1()
            .gap_3()
            .child(
                div()
                    .v_flex()
                    .flex_none()
                    .w(px(180.0))
                    .gap_3()
                    .p_3()
                    .rounded_lg()
                    .border_1()
                    .border_color(gpui_kit::rgb(color_u32(theme.border)))
                    .bg(gpui_kit::rgb(color_u32(theme.surface)))
                    .child(skeleton_line(120.0))
                    .child(skeleton_line(88.0))
                    .child(skeleton_line(136.0))
                    .child(skeleton_line(104.0)),
            )
            .child(
                div()
                    .v_flex()
                    .flex_1()
                    .items_center()
                    .justify_center()
                    .gap_2()
                    .p_6()
                    .rounded_lg()
                    .border_1()
                    .border_color(gpui_kit::rgb(color_u32(theme.border)))
                    .bg(gpui_kit::rgb(color_u32(theme.surface)))
                    .child(
                        div()
                            .text_size(px(FONT_SIZE_LG))
                            .font_semibold()
                            .text_color(gpui_kit::rgb(color_u32(theme.text)))
                            .child(tr(lang, Msg::WorkbenchEmpty)),
                    )
                    .child(
                        div()
                            .text_size(px(FONT_SIZE_SM))
                            .text_color(gpui_kit::rgb(color_u32(theme.muted)))
                            .text_center()
                            .child(tr(lang, Msg::PagePreview)),
                    ),
            )
    }

    fn theme_choice(&self, name: ThemeName, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = self.theme;
        let selected = theme.name == name;
        let background = if selected {
            theme.selection
        } else {
            theme.surface
        };
        let foreground = if selected { theme.text } else { theme.muted };
        div()
            .id(format!("theme-choice.{}", name.id()))
            .role(Role::Button)
            .tab_index(0)
            .accessibility_id(format!("theme.{}", name.id()))
            .aria_label(name.display_name())
            .aria_selected(selected)
            .h_flex()
            .items_center()
            .h(px(CONTROL_HEIGHT_SM))
            .px_3()
            .rounded_md()
            .border_1()
            .border_color(gpui_kit::rgb(color_u32(if selected {
                theme.primary
            } else {
                theme.border
            })))
            .bg(gpui_kit::rgb(color_u32(background)))
            .text_size(px(FONT_SIZE_SM))
            .text_color(gpui_kit::rgb(color_u32(foreground)))
            .cursor_pointer()
            .child(name.display_name())
            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                this.set_theme(name);
                cx.notify();
            }))
    }

    fn settings_page(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = self.theme;
        let lang = self.lang;
        let theme_choices = ThemeName::ALL
            .iter()
            .map(|name| self.theme_choice(*name, cx).into_any_element())
            .collect::<Vec<_>>();
        let language_choices = Lang::ALL
            .iter()
            .map(|lang| {
                self.language_button("settings.language", *lang, cx)
                    .into_any_element()
            })
            .collect::<Vec<_>>();
        div()
            .v_flex()
            .flex_1()
            .gap_4()
            .child(
                div()
                    .v_flex()
                    .gap_3()
                    .p_4()
                    .rounded_lg()
                    .border_1()
                    .border_color(gpui_kit::rgb(color_u32(theme.border)))
                    .bg(gpui_kit::rgb(color_u32(theme.surface)))
                    .child(
                        div()
                            .text_size(px(FONT_SIZE_SM))
                            .text_color(gpui_kit::rgb(color_u32(theme.muted)))
                            .child(tr(lang, Msg::ThemeLabel)),
                    )
                    .child(div().flex_row_dir(cx).gap_2().children(theme_choices)),
            )
            .child(
                div()
                    .v_flex()
                    .gap_3()
                    .p_4()
                    .rounded_lg()
                    .border_1()
                    .border_color(gpui_kit::rgb(color_u32(theme.border)))
                    .bg(gpui_kit::rgb(color_u32(theme.surface)))
                    .child(
                        div()
                            .text_size(px(FONT_SIZE_SM))
                            .text_color(gpui_kit::rgb(color_u32(theme.muted)))
                            .child(tr(lang, Msg::LanguageLabel)),
                    )
                    .child(div().flex_row_dir(cx).gap_2().children(language_choices)),
            )
    }

    fn empty_page(&self) -> impl IntoElement {
        let theme = self.theme;
        let lang = self.lang;
        div()
            .v_flex()
            .flex_1()
            .items_center()
            .justify_center()
            .p_6()
            .rounded_lg()
            .border_1()
            .border_color(gpui_kit::rgb(color_u32(theme.border)))
            .bg(gpui_kit::rgb(color_u32(theme.surface)))
            .child(
                div()
                    .text_size(px(FONT_SIZE_BASE))
                    .text_color(gpui_kit::rgb(color_u32(theme.muted)))
                    .text_center()
                    .child(tr(lang, Msg::PagePreview)),
            )
    }

    fn main_area(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = self.theme;
        let lang = self.lang;
        let content: AnyElement = match self.active {
            Msg::NavHome => self.home_page(cx).into_any_element(),
            Msg::NavChat => self.chat_page(cx).into_any_element(),
            Msg::NavWorkbench => self.workbench_page(cx).into_any_element(),
            Msg::NavSettings => self.settings_page(cx).into_any_element(),
            _ => self.empty_page().into_any_element(),
        };
        div()
            .v_flex()
            .flex_1()
            .min_w_0()
            .h_full()
            .overflow_hidden()
            .p_6()
            .gap_4()
            .bg(gpui_kit::rgb(color_u32(theme.bg)))
            .child(
                div()
                    .text_size(px(FONT_SIZE_2XL))
                    .font_semibold()
                    .text_color(gpui_kit::rgb(color_u32(theme.text)))
                    .child(tr(lang, self.active)),
            )
            .child(content)
    }

    fn palette_row(&self, msg: Msg, selected: bool, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = self.theme;
        let lang = self.lang;
        let background = if selected {
            theme.selection
        } else {
            theme.elevated
        };
        let hover = theme.hover;
        div()
            .id(format!("palette-row.{}", msg.key()))
            .role(Role::ListItem)
            .accessibility_id(format!("command-palette.{}", msg.key()))
            .aria_label(tr(lang, msg))
            .aria_selected(selected)
            .flex_row_dir(cx)
            .items_center()
            .w_full()
            .px_3()
            .py_2()
            .rounded_md()
            .bg(gpui_kit::rgb(color_u32(background)))
            .text_size(px(FONT_SIZE_BASE))
            .text_color(gpui_kit::rgb(color_u32(theme.text)))
            .cursor_pointer()
            .hover(move |style| style.bg(gpui_kit::rgb(color_u32(hover))))
            .child(tr(lang, msg))
            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                this.select(msg);
                this.close_palette();
                cx.notify();
            }))
    }

    fn command_palette(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = self.theme;
        let lang = self.lang;
        let results = self.palette_results();
        let selected_index = self.palette_selected.min(results.len().saturating_sub(1));
        let result_list: AnyElement = if results.is_empty() {
            div()
                .v_flex()
                .px_3()
                .py_4()
                .text_size(px(FONT_SIZE_BASE))
                .text_color(gpui_kit::rgb(color_u32(theme.muted)))
                .child(tr(lang, Msg::CommandEmpty))
                .into_any_element()
        } else {
            let rows = results
                .into_iter()
                .enumerate()
                .map(|(index, msg)| {
                    self.palette_row(msg, index == selected_index, cx)
                        .into_any_element()
                })
                .collect::<Vec<_>>();
            div()
                .id("command-palette-results")
                .role(Role::List)
                .aria_label(tr(lang, Msg::CommandPalette))
                .v_flex()
                .gap_1()
                .children(rows)
                .into_any_element()
        };
        let query = if self.palette_query.is_empty() {
            div()
                .text_color(gpui_kit::rgb(color_u32(theme.muted)))
                .child(tr(lang, Msg::CommandSearchPlaceholder))
        } else {
            div().child(self.palette_query.clone())
        };
        div()
            .id("command-palette-backdrop")
            .absolute()
            .inset_0()
            .flex()
            .items_start()
            .justify_center()
            .pt(px(64.0))
            .bg(gpui_kit::rgba(color_rgba(theme.overlay)))
            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                this.close_palette();
                cx.notify();
            }))
            .child(
                div()
                    .id("command-palette")
                    .role(Role::Dialog)
                    .accessibility_id("command-palette")
                    .aria_label(tr(lang, Msg::CommandPalette))
                    .v_flex()
                    .w(px(PALETTE_WIDTH))
                    .gap_3()
                    .p_3()
                    .rounded_xl()
                    .border_1()
                    .border_color(gpui_kit::rgb(color_u32(theme.border_strong)))
                    .bg(gpui_kit::rgb(color_u32(theme.elevated)))
                    .text_color(gpui_kit::rgb(color_u32(theme.text)))
                    .on_click(|_, _, cx| cx.stop_propagation())
                    .child(
                        div()
                            .flex_row_dir(cx)
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .text_size(px(FONT_SIZE_LG))
                                    .font_semibold()
                                    .child(tr(lang, Msg::CommandPalette)),
                            )
                            .child(div().flex_1())
                            .child(
                                div()
                                    .text_size(px(FONT_SIZE_XS))
                                    .text_color(gpui_kit::rgb(color_u32(theme.muted)))
                                    .child("Esc"),
                            ),
                    )
                    .child(
                        div()
                            .id("command-palette-query")
                            .role(Role::TextInput)
                            .accessibility_id("command-palette-query")
                            .aria_label(tr(lang, Msg::CommandSearchPlaceholder))
                            .flex_row_dir(cx)
                            .items_center()
                            .w_full()
                            .gap_1()
                            .px_3()
                            .py_2()
                            .rounded_md()
                            .border_1()
                            .border_color(gpui_kit::rgb(color_u32(theme.primary)))
                            .bg(gpui_kit::rgb(color_u32(theme.bg)))
                            .text_size(px(FONT_SIZE_BASE))
                            .child(query)
                            .child(
                                div()
                                    .w(px(2.0))
                                    .h(px(16.0))
                                    .bg(gpui_kit::rgb(color_u32(theme.primary))),
                            ),
                    )
                    .child(result_list)
                    .child(
                        div()
                            .flex_row_dir(cx)
                            .items_center()
                            .gap_3()
                            .text_size(px(FONT_SIZE_XS))
                            .text_color(gpui_kit::rgb(color_u32(theme.muted)))
                            .child("↑ ↓")
                            .child("Enter")
                            .child("Esc"),
                    ),
            )
    }

    fn status_bar(&self) -> impl IntoElement {
        let theme = self.theme;
        let lang = self.lang;
        div()
            .id("shell-status-bar")
            .accessibility_id("shell-status-bar")
            .h_flex()
            .items_center()
            .w_full()
            .flex_none()
            .h(px(STATUS_BAR_HEIGHT))
            .px_3()
            .gap_3()
            .bg(gpui_kit::rgb(color_u32(theme.base)))
            .border_t_1()
            .border_color(gpui_kit::rgb(color_u32(theme.border)))
            .text_size(px(FONT_SIZE_XS))
            .text_color(gpui_kit::rgb(color_u32(theme.muted)))
            .child(
                div()
                    .text_color(gpui_kit::rgb(color_u32(theme.text)))
                    .child(tr(lang, self.active)),
            )
            .child(div().flex_1())
            .child(theme.name.display_name())
            .child(lang.tag())
    }
}

impl Render for AppShell {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        install_bindings(cx);
        sync_layout_direction(self.lang, cx);
        // 真实输入组件只在首次渲染创建一次；重复渲染不会重复创建或发请求。
        self.ensure_chat_input(&mut *window, cx);
        // 审批参数编辑框跟随 ChatState 的编辑会话创建/释放；编辑态结束时同步丢弃实体。
        self.sync_approval_edit_input(&mut *window, cx);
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
            .bg(gpui_kit::rgb(color_u32(self.theme.bg)))
            .child(self.title_bar(cx))
            .child(
                div()
                    .flex_row_dir(cx)
                    .flex_1()
                    .w_full()
                    .overflow_hidden()
                    .child(self.sidebar(cx))
                    .child(self.main_area(cx)),
            )
            .child(self.status_bar())
            .when(self.palette_open, |this| {
                this.child(self.command_palette(cx))
            })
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
        AuthUser, ChironClient, ClientError, CreateSessionRequest, EventStream,
        SessionListResponse, SessionSummary, TurnResult,
    };

    use super::{AppShell, NAV_ITEMS, chat, color_rgba, color_u32};
    use crate::chat::ChatPhase;
    use crate::i18n::{Lang, Msg};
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
        shell.toggle_theme();
        assert_eq!(shell.theme().name, ThemeName::ChironDark);
        assert!(shell.theme().is_dark());
        shell.toggle_theme();
        assert_eq!(shell.theme().name, ThemeName::ChironLight);
        assert!(!shell.theme().is_dark());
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
}
