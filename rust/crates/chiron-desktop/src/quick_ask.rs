//! Quick Ask：全局快捷键唤起的独立轻量弹窗。
//!
//! 边界（设计约定）：
//!
//! - 弹窗是一个独立的 GPUI `WindowKind::PopUp` 窗口（Windows 上为无边框、置顶工具窗口），
//!   不复用主窗口的 Chat UI，也不修改 `chiron-ui` 的 AppShell。
//! - 发送完全走与主窗口相同的 `Arc<dyn ChironClient>`：先用 `is_authenticated()` 检查登录，
//!   再 `list_sessions` 复用标题为 [`QUICK_ASK_SESSION_TITLE`] 的会话（没有则
//!   `create_session`），随后 `send_message` 并 `run_turn`。不读写 token，不绕过登录/权限；
//!   `ClientError::Unauthenticated` 只提示登录，不重试、不伪造成功。
//! - 输入状态机 [`QuickAskState`] 是纯逻辑：校验、提交快照、代数守卫、取消/过期结果丢弃，
//!   以及结果回写都可无窗口测试。
//! - Esc 关闭窗口并把焦点还给主窗口；Enter 提交；没有登录时显示登录提示。
//! - 已知限制：主窗口的 Chat 输入框聚焦需要 `chiron-ui` 的私有状态，本实现不改
//!   `chiron-ui`，因此“聚焦 Chat”热键只恢复/激活主窗口并切到 Chat 页面，不保证把光标
//!   放进 Chat 输入框；Quick Ask 自身不复用主窗口的 Chat 草稿状态。

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use chiron_client::{
    ChironClient, ClientError, CreateSessionRequest, MessageSummary, SessionListResponse,
    TurnResult,
};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::prelude::{InteractiveElement as _, StatefulInteractiveElement as _};
use gpui_kit::*;

/// 复用的 Chat 会话标题。用户在 Chat 中可以继续同一个会话。
pub(crate) const QUICK_ASK_SESSION_TITLE: &str = "Quick Ask";
/// 查找可复用会话时读取的最大会话数（按服务端的最近更新顺序）。
pub(crate) const QUICK_ASK_SESSION_LOOKUP_LIMIT: u32 = 100;
/// Quick Ask 单条问题允许的最大字符数（去除首尾空白后）。
pub(crate) const QUICK_ASK_MAX_CHARS: usize = 4_000;
/// 弹窗内回答预览的最大字符数；完整回答保留在 Chat 会话中。
pub(crate) const QUICK_ASK_ANSWER_PREVIEW_CHARS: usize = 600;
/// 弹窗初始尺寸（逻辑像素）。
const QUICK_ASK_WIDTH: f32 = 680.0;
const QUICK_ASK_HEIGHT: f32 = 440.0;

const COLOR_BG: u32 = 0x14161b;
const COLOR_INPUT_BG: u32 = 0x1c1f26;
const COLOR_BORDER: u32 = 0x2e333e;
const COLOR_TEXT: u32 = 0xe8eaed;
const COLOR_MUTED: u32 = 0x9aa2ad;
const COLOR_ACCENT: u32 = 0x4c8dff;
const COLOR_WARN: u32 = 0xf0b45b;
const COLOR_ERROR: u32 = 0xf17a7a;

/// 输入校验错误。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub(crate) enum QuickAskInputError {
    /// 问题为空或只有空白。
    #[error("请输入问题")]
    Empty,
    /// 问题过长。
    #[error("问题过长（最多 {max} 个字符）")]
    TooLong {
        /// 允许的最大字符数。
        max: usize,
    },
    /// 上一次提交仍在进行。
    #[error("正在发送中，请稍候")]
    Busy,
}

/// 已通过本地校验的一次提交快照；`generation` 用于丢弃过期结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct QuickAskSubmission {
    prompt: String,
    generation: u64,
}

impl QuickAskSubmission {
    /// 校验并规范化后的问题文本（已去除首尾空白）。
    pub(crate) fn prompt(&self) -> &str {
        &self.prompt
    }

    /// 提交时的状态代数（测试用于断言过期提交被丢弃）。
    #[cfg(test)]
    pub(crate) fn generation(&self) -> u64 {
        self.generation
    }
}

/// 一次 Quick Ask 的最终结果（状态机输入）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum QuickAskResult {
    /// 未登录或会话已失效；未发送任何消息。
    NeedsLogin,
    /// 消息已发送；本轮助手回答可能成功，也可能失败（失败时 `notice` 携带原因）。
    Sent {
        session_id: String,
        reused_session: bool,
        answer: Option<String>,
        notice: Option<String>,
    },
    /// 消息未发送（会话查找/创建或发送本身失败）。
    Failed { message: String },
}

/// Quick Ask 状态。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) enum QuickAskStatus {
    /// 等待输入。
    #[default]
    Idle,
    /// 正在发送/等待回答。
    Submitting { prompt: String },
    /// 需要登录。
    NeedsLogin,
    /// 消息已发送（可能已显示回答或本轮失败说明）。
    Completed {
        session_id: String,
        reused_session: bool,
        answer: Option<String>,
        notice: Option<String>,
    },
    /// 本地校验或网络请求失败；输入保留，可重试。
    Failed { message: String },
}

/// 纯逻辑 Quick Ask 状态机；不依赖 GPUI 窗口或网络。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct QuickAskState {
    prompt: String,
    status: QuickAskStatus,
    generation: u64,
}

impl QuickAskState {
    /// 当前输入（可能与用户键入的原始文本一致，成功后清空）。
    pub(crate) fn prompt(&self) -> &str {
        &self.prompt
    }

    /// 当前状态。
    pub(crate) fn status(&self) -> &QuickAskStatus {
        &self.status
    }

    /// 是否正在提交。
    pub(crate) fn is_submitting(&self) -> bool {
        matches!(self.status, QuickAskStatus::Submitting { .. })
    }

    /// 当前是否可以提交（非提交中且有非空白输入）。
    pub(crate) fn can_submit(&self) -> bool {
        !self.is_submitting() && !self.prompt.trim().is_empty()
    }

    /// 更新输入。提交进行中拒绝修改并返回 `false`；修改会清除上一次的结果/错误提示。
    pub(crate) fn set_prompt(&mut self, value: impl Into<String>) -> bool {
        if self.is_submitting() {
            return false;
        }
        let value = value.into();
        if value != self.prompt {
            self.prompt = value;
            self.status = QuickAskStatus::Idle;
        }
        true
    }

    /// 本地校验并开始一次提交。失败时会写入 `Failed` 状态（`Busy` 除外，它保持提交中），
    /// 成功则返回带代数的提交快照。
    pub(crate) fn begin_submit(&mut self) -> Result<QuickAskSubmission, QuickAskInputError> {
        if self.is_submitting() {
            return Err(QuickAskInputError::Busy);
        }
        let prompt = self.prompt.trim();
        let error = if prompt.is_empty() {
            Some(QuickAskInputError::Empty)
        } else if prompt.chars().count() > QUICK_ASK_MAX_CHARS {
            Some(QuickAskInputError::TooLong {
                max: QUICK_ASK_MAX_CHARS,
            })
        } else {
            None
        };
        if let Some(error) = error {
            self.status = QuickAskStatus::Failed {
                message: error.to_string(),
            };
            return Err(error);
        }
        self.generation = self.generation.wrapping_add(1);
        let prompt = prompt.to_owned();
        self.status = QuickAskStatus::Submitting {
            prompt: prompt.clone(),
        };
        Ok(QuickAskSubmission {
            prompt,
            generation: self.generation,
        })
    }

    /// 回写一次提交结果。只有代数与“提交中”状态都匹配时才生效；成功发送会清空输入，
    /// 失败/需登录则保留输入便于重试。返回是否实际应用。
    pub(crate) fn apply_result(
        &mut self,
        submission: &QuickAskSubmission,
        result: QuickAskResult,
    ) -> bool {
        if submission.generation != self.generation || !self.is_submitting() {
            return false;
        }
        self.status = match result {
            QuickAskResult::NeedsLogin => QuickAskStatus::NeedsLogin,
            QuickAskResult::Sent {
                session_id,
                reused_session,
                answer,
                notice,
            } => {
                self.prompt.clear();
                QuickAskStatus::Completed {
                    session_id,
                    reused_session,
                    answer,
                    notice,
                }
            }
            QuickAskResult::Failed { message } => QuickAskStatus::Failed { message },
        };
        true
    }

    /// 取消当前操作（Esc/关闭窗口）：清空输入、回到空闲，并让在途结果过期。
    pub(crate) fn cancel(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.prompt.clear();
        self.status = QuickAskStatus::Idle;
    }
}

/// Quick Ask 依赖的最小客户端接口；生产实现直接转发到 [`ChironClient`]，
/// 测试使用内存假实现覆盖创建/复用/发送/登录/失败路径。
#[async_trait::async_trait]
pub(crate) trait QuickAskTransport: Send + Sync {
    /// 与 `ChironClient::is_authenticated` 相同：本地是否持有可用会话。
    fn is_authenticated(&self) -> bool;
    /// 列出会话。
    async fn list_sessions(
        &self,
        limit: u32,
        offset: u32,
    ) -> Result<SessionListResponse, ClientError>;
    /// 创建会话。
    async fn create_session(
        &self,
        request: &CreateSessionRequest,
    ) -> Result<chiron_client::SessionSummary, ClientError>;
    /// 发送消息。
    async fn send_message(
        &self,
        session_id: &str,
        content: &str,
    ) -> Result<MessageSummary, ClientError>;
    /// 运行一个回合。
    async fn run_turn(&self, session_id: &str) -> Result<TurnResult, ClientError>;
}

#[async_trait::async_trait]
impl QuickAskTransport for Arc<dyn ChironClient> {
    fn is_authenticated(&self) -> bool {
        (**self).is_authenticated()
    }

    async fn list_sessions(
        &self,
        limit: u32,
        offset: u32,
    ) -> Result<SessionListResponse, ClientError> {
        (**self).list_sessions(limit, offset).await
    }

    async fn create_session(
        &self,
        request: &CreateSessionRequest,
    ) -> Result<chiron_client::SessionSummary, ClientError> {
        (**self).create_session(request).await
    }

    async fn send_message(
        &self,
        session_id: &str,
        content: &str,
    ) -> Result<MessageSummary, ClientError> {
        (**self).send_message(session_id, content).await
    }

    async fn run_turn(&self, session_id: &str) -> Result<TurnResult, ClientError> {
        (**self).run_turn(session_id).await
    }
}

/// 发送一次 Quick Ask：检查登录 → 复用/创建 “Quick Ask” 会话 → 发送 → 运行回合。
///
/// 任何需要认证的步骤都由 `ChironClient` 自己携带会话凭据；本函数不接触 token。
pub(crate) async fn submit_prompt<T: QuickAskTransport + ?Sized>(
    transport: &T,
    submission: &QuickAskSubmission,
) -> QuickAskResult {
    if !transport.is_authenticated() {
        return QuickAskResult::NeedsLogin;
    }
    let (session_id, reused_session) = match find_or_create_session(transport).await {
        Ok(session) => session,
        Err(error) => return QuickAskResult::from_client_error(error),
    };
    if let Err(error) = transport
        .send_message(&session_id, submission.prompt())
        .await
    {
        return QuickAskResult::from_client_error(error);
    }
    match transport.run_turn(&session_id).await {
        Ok(turn) => {
            let answer = turn
                .messages
                .iter()
                .rev()
                .find(|message| message.role == "assistant" && !message.content.trim().is_empty())
                .map(|message| message.content.clone());
            let notice = if turn.status == "completed" {
                None
            } else {
                Some(
                    turn.error
                        .filter(|error| !error.trim().is_empty())
                        .unwrap_or_else(|| format!("本轮回答未完成（{}）", turn.status)),
                )
            };
            QuickAskResult::Sent {
                session_id,
                reused_session,
                answer,
                notice,
            }
        }
        Err(error) => QuickAskResult::Sent {
            session_id,
            reused_session,
            answer: None,
            notice: Some(format!("消息已发送，但获取回答失败：{error}")),
        },
    }
}

impl QuickAskResult {
    fn from_client_error(error: ClientError) -> Self {
        match error {
            ClientError::Unauthenticated(_) => Self::NeedsLogin,
            other => Self::Failed {
                message: format!("请求失败：{other}"),
            },
        }
    }
}

async fn find_or_create_session<T: QuickAskTransport + ?Sized>(
    transport: &T,
) -> Result<(String, bool), ClientError> {
    let page = transport
        .list_sessions(QUICK_ASK_SESSION_LOOKUP_LIMIT, 0)
        .await?;
    if let Some(session) = page
        .sessions
        .into_iter()
        .find(|session| session.title == QUICK_ASK_SESSION_TITLE && !session.id.is_empty())
    {
        return Ok((session.id, true));
    }
    let created = transport
        .create_session(&CreateSessionRequest::new(QUICK_ASK_SESSION_TITLE))
        .await?;
    Ok((created.id, false))
}

/// 把回答裁剪成适合弹窗预览的文本；完整内容仍在会话中。
pub(crate) fn preview_answer(answer: &str) -> String {
    let trimmed = answer.trim();
    if trimmed.chars().count() <= QUICK_ASK_ANSWER_PREVIEW_CHARS {
        return trimmed.to_owned();
    }
    let mut preview: String = trimmed
        .chars()
        .take(QUICK_ASK_ANSWER_PREVIEW_CHARS)
        .collect();
    preview.push('…');
    preview
}

/// 打开 Quick Ask 弹窗；窗口创建失败时由调用方的任务重置 `open_flag`。
pub(crate) fn open_quick_ask_window(
    cx: &mut App,
    client: Arc<dyn ChironClient>,
    main_window: Option<AnyWindowHandle>,
    open_flag: Arc<AtomicBool>,
) {
    let options = WindowOptions {
        titlebar: None,
        window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
            None,
            size(px(QUICK_ASK_WIDTH), px(QUICK_ASK_HEIGHT)),
            cx,
        ))),
        kind: WindowKind::PopUp,
        focus: true,
        show: true,
        is_resizable: false,
        is_minimizable: false,
        ..WindowOptions::default()
    };
    let open_flag_for_view = Arc::clone(&open_flag);
    let opened = gpui_kit::open_window(options, cx, move |window, cx| {
        cx.new(|cx| QuickAskView::new(client, main_window, open_flag_for_view, window, cx))
    });
    // `open_window` resolves after the window and view exist, or with an error. On failure
    // release the singleton flag so the next hotkey press can retry.
    cx.spawn(async move |_| {
        if let Err(error) = opened.await {
            open_flag.store(false, Ordering::SeqCst);
            tracing::warn!(%error, "failed to open the Quick Ask window");
        }
    })
    .detach();
}

struct QuickAskView {
    client: Arc<dyn ChironClient>,
    main_window: Option<AnyWindowHandle>,
    open_flag: Arc<AtomicBool>,
    state: QuickAskState,
    input: Entity<InputState>,
    focus_handle: FocusHandle,
    _subscription: Subscription,
    task: Option<Task<()>>,
    focus_pending: bool,
    pending_input_clear: bool,
}

impl QuickAskView {
    fn new(
        client: Arc<dyn ChironClient>,
        main_window: Option<AnyWindowHandle>,
        open_flag: Arc<AtomicBool>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let input = cx.new(|cx| InputState::new(window, cx).placeholder("向 Chiron 提问…"));
        let subscription = cx.subscribe(
            &input,
            |this: &mut Self, input, event: &InputEvent, cx| match event {
                InputEvent::Change => {
                    let value = input.read(cx).value().to_string();
                    if this.state.set_prompt(value) {
                        cx.notify();
                    }
                }
                InputEvent::PressEnter { shift: false, .. } => this.submit(cx),
                _ => {}
            },
        );
        Self {
            client,
            main_window,
            open_flag,
            state: QuickAskState::default(),
            input,
            focus_handle: cx.focus_handle(),
            _subscription: subscription,
            task: None,
            focus_pending: true,
            pending_input_clear: false,
        }
    }

    fn submit(&mut self, cx: &mut Context<Self>) {
        if self.state.prompt().trim().is_empty() {
            // Enter on an empty box is a no-op; keep any previous answer/status visible.
            return;
        }
        let submission = match self.state.begin_submit() {
            Ok(submission) => submission,
            Err(_) => {
                cx.notify();
                return;
            }
        };
        let client = Arc::clone(&self.client);
        cx.notify();
        self.task = Some(cx.spawn(async move |this, cx| {
            let result = submit_prompt(&client, &submission).await;
            let _ = this.update(cx, |view, cx| {
                if view.state.apply_result(&submission, result) {
                    view.pending_input_clear = view.state.prompt().is_empty();
                }
                cx.notify();
            });
        }));
    }

    fn on_send_click(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.submit(cx);
    }

    fn on_cancel_click(&mut self, _: &ClickEvent, window: &mut Window, cx: &mut Context<Self>) {
        self.close_window(window, cx);
    }

    fn on_key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if event.keystroke.key.as_str() == "escape" {
            cx.stop_propagation();
            self.close_window(window, cx);
        }
    }

    fn close_window(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.open_flag.store(false, Ordering::SeqCst);
        self.state.cancel();
        self.task = None;
        // Return focus to the main window before removing the topmost popup. The activation is
        // scheduled by GPUI's platform window, so removing the popup does not steal it back.
        if let Some(main_window) = self.main_window {
            let _ = main_window.update(cx, |_, window, _| window.activate_window());
        }
        window.remove_window();
    }

    fn render_status(&self) -> AnyElement {
        let (primary_color, primary, secondary_color, secondary): (
            u32,
            String,
            Option<u32>,
            Option<String>,
        ) = match self.state.status() {
            QuickAskStatus::Idle => {
                if self.client.is_authenticated() {
                    (
                        COLOR_MUTED,
                        "问题会发送到 Chat 的 “Quick Ask” 会话，并在 Chat 中保留。".to_owned(),
                        None,
                        None,
                    )
                } else {
                    (
                        COLOR_WARN,
                        "请先登录 Chiron，再使用 Quick Ask。".to_owned(),
                        Some(COLOR_MUTED),
                        Some("当前未登录；登录后重新按快捷键打开 Quick Ask。".to_owned()),
                    )
                }
            }
            QuickAskStatus::Submitting { .. } => (
                COLOR_MUTED,
                "正在发送到 Chat 并等待回答…".to_owned(),
                None,
                None,
            ),
            QuickAskStatus::NeedsLogin => (
                COLOR_WARN,
                "请先登录 Chiron，再使用 Quick Ask。".to_owned(),
                Some(COLOR_MUTED),
                Some("登录后可再次按 Enter 重试。".to_owned()),
            ),
            QuickAskStatus::Failed { message } => (
                COLOR_ERROR,
                message.clone(),
                Some(COLOR_MUTED),
                Some("修改后可按 Enter 重试。".to_owned()),
            ),
            QuickAskStatus::Completed {
                session_id,
                reused_session,
                answer,
                notice,
            } => {
                let _ = (session_id, reused_session);
                let preview = answer
                    .as_deref()
                    .map(preview_answer)
                    .filter(|text| !text.is_empty());
                match (preview, notice) {
                    (Some(answer), Some(notice)) => {
                        (COLOR_TEXT, answer, Some(COLOR_WARN), Some(notice.clone()))
                    }
                    (Some(answer), None) => (
                        COLOR_TEXT,
                        answer,
                        Some(COLOR_MUTED),
                        Some("消息已发送。可在 Chat 的 “Quick Ask” 会话查看完整对话。".to_owned()),
                    ),
                    (None, Some(notice)) => (
                        COLOR_WARN,
                        "消息已发送，但本轮没有生成回答。".to_owned(),
                        Some(COLOR_WARN),
                        Some(notice.clone()),
                    ),
                    (None, None) => (
                        COLOR_MUTED,
                        "消息已发送，本轮没有返回可显示的回答。".to_owned(),
                        Some(COLOR_MUTED),
                        Some("可在 Chat 的 “Quick Ask” 会话查看完整对话。".to_owned()),
                    ),
                }
            }
        };
        let mut status = div()
            .id("quick-ask-status")
            .w_full()
            .min_w_0()
            .flex()
            .flex_col()
            .gap(px(6.0))
            .text_size(px(13.0))
            .line_height(relative(1.45))
            .text_color(rgb(primary_color))
            .child(primary);
        if let Some(secondary) = secondary {
            status = status.child(
                div()
                    .w_full()
                    .min_w_0()
                    .whitespace_normal()
                    .text_color(rgb(secondary_color.unwrap_or(COLOR_MUTED)))
                    .child(secondary),
            );
        }
        status.into_any_element()
    }
}

impl Render for QuickAskView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.focus_pending {
            self.focus_pending = false;
            let input = self.input.clone();
            cx.defer_in(window, move |_view, window, cx| {
                input.update(cx, |state, cx| state.focus(window, cx));
            });
        }
        if self.pending_input_clear {
            self.pending_input_clear = false;
            let input = self.input.clone();
            cx.defer_in(window, move |view, window, cx| {
                if view.state.prompt().is_empty() {
                    input.update(cx, |state, cx| state.set_value("", window, cx));
                }
            });
        }

        let submitting = self.state.is_submitting();
        let can_submit = self.state.can_submit();
        let input = Input::new(&self.input)
            .appearance(false)
            .bordered(false)
            .disabled(submitting)
            .w_full()
            .h(px(40.0))
            .px(px(0.0))
            .text_color(rgb(COLOR_TEXT))
            .text_size(px(14.0));

        let mut send = div()
            .id("quick-ask-send")
            .role(Role::Button)
            .aria_label("发送")
            .flex()
            .items_center()
            .justify_center()
            .h(px(32.0))
            .px(px(14.0))
            .rounded(px(8.0))
            .bg(rgb(COLOR_ACCENT))
            .text_color(rgb(0xffffff))
            .text_size(px(13.0))
            .child("发送 (Enter)");
        if can_submit {
            send = send
                .cursor_pointer()
                .on_click(cx.listener(Self::on_send_click));
        } else {
            send = send.opacity(0.45);
        }
        let cancel = div()
            .id("quick-ask-cancel")
            .role(Role::Button)
            .aria_label("取消")
            .flex()
            .items_center()
            .justify_center()
            .h(px(32.0))
            .px(px(12.0))
            .rounded(px(8.0))
            .bg(rgb(COLOR_INPUT_BG))
            .text_color(rgb(COLOR_MUTED))
            .text_size(px(13.0))
            .cursor_pointer()
            .child("取消 (Esc)")
            .on_click(cx.listener(Self::on_cancel_click));

        div()
            .id("quick-ask-root")
            .track_focus(&self.focus_handle)
            .on_key_down(cx.listener(Self::on_key_down))
            .flex()
            .flex_col()
            .size_full()
            .overflow_hidden()
            .gap(px(12.0))
            .p(px(18.0))
            .rounded(px(14.0))
            .border(px(1.0))
            .border_color(rgb(COLOR_BORDER))
            .bg(rgb(COLOR_BG))
            .text_color(rgb(COLOR_TEXT))
            .child(
                div()
                    .w_full()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_size(px(16.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .child("Quick Ask"),
                    )
                    .child(
                        div()
                            .text_size(px(11.0))
                            .text_color(rgb(COLOR_MUTED))
                            .child("Enter 发送 · Esc 关闭"),
                    ),
            )
            .child(
                div()
                    .w_full()
                    .min_w_0()
                    .flex()
                    .items_center()
                    .px(px(12.0))
                    .rounded(px(10.0))
                    .border(px(1.0))
                    .border_color(rgb(COLOR_BORDER))
                    .bg(rgb(COLOR_INPUT_BG))
                    .child(input),
            )
            .child(
                div()
                    .w_full()
                    .min_w_0()
                    .flex_1()
                    .overflow_hidden()
                    .child(self.render_status()),
            )
            .child(
                div()
                    .w_full()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_size(px(11.0))
                            .text_color(rgb(COLOR_MUTED))
                            .child(format!("快捷键可在 config.json 的 hotkeys 中配置 · 上限 {QUICK_ASK_MAX_CHARS} 字")),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.0))
                            .child(cancel)
                            .child(send),
                    ),
            )
    }
}

impl Drop for QuickAskView {
    fn drop(&mut self) {
        self.open_flag.store(false, Ordering::SeqCst);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    use chiron_client::SessionSummary;

    #[derive(Default)]
    struct FakeInner {
        authenticated: bool,
        sessions: Vec<SessionSummary>,
        created: Vec<String>,
        sent: Vec<(String, String)>,
        ran_turns: Vec<String>,
        list_error: Option<ClientError>,
        create_error: Option<ClientError>,
        send_error: Option<ClientError>,
        turn_result: Option<Result<TurnResult, ClientError>>,
    }

    struct FakeTransport {
        inner: Mutex<FakeInner>,
    }

    impl FakeTransport {
        fn new(authenticated: bool) -> Self {
            Self {
                inner: Mutex::new(FakeInner {
                    authenticated,
                    ..FakeInner::default()
                }),
            }
        }
    }

    fn assistant_turn(status: &str, content: &str, error: Option<&str>) -> TurnResult {
        TurnResult {
            turn_id: "turn-1".into(),
            status: status.into(),
            messages: vec![MessageSummary {
                id: "message-1".into(),
                session_id: "session-quick".into(),
                seq: 2,
                role: "assistant".into(),
                content: content.into(),
                created_at: 1,
                tool_calls: Vec::new(),
                tool_call_id: None,
                is_error: None,
                attachments: Vec::new(),
            }],
            input_tokens: 1,
            output_tokens: 1,
            error: error.map(str::to_owned),
        }
    }

    fn existing_session(id: &str, title: &str) -> SessionSummary {
        SessionSummary {
            id: id.into(),
            title: title.into(),
            model: None,
            created_at: 1,
            updated_at: 2,
        }
    }

    #[async_trait::async_trait]
    impl QuickAskTransport for FakeTransport {
        fn is_authenticated(&self) -> bool {
            self.inner.lock().unwrap().authenticated
        }

        async fn list_sessions(
            &self,
            _limit: u32,
            _offset: u32,
        ) -> Result<SessionListResponse, ClientError> {
            let inner = self.inner.lock().unwrap();
            if let Some(error) = &inner.list_error {
                return Err(error.clone());
            }
            Ok(SessionListResponse::new(inner.sessions.clone()))
        }

        async fn create_session(
            &self,
            request: &CreateSessionRequest,
        ) -> Result<SessionSummary, ClientError> {
            let mut inner = self.inner.lock().unwrap();
            if let Some(error) = &inner.create_error {
                return Err(error.clone());
            }
            inner.created.push(request.title.clone());
            let session = existing_session("session-new", &request.title);
            inner.sessions.push(session.clone());
            Ok(session)
        }

        async fn send_message(
            &self,
            session_id: &str,
            content: &str,
        ) -> Result<MessageSummary, ClientError> {
            let mut inner = self.inner.lock().unwrap();
            if let Some(error) = &inner.send_error {
                return Err(error.clone());
            }
            inner.sent.push((session_id.to_owned(), content.to_owned()));
            Ok(MessageSummary {
                id: "message-user".into(),
                session_id: session_id.to_owned(),
                seq: 1,
                role: "user".into(),
                content: content.to_owned(),
                created_at: 1,
                tool_calls: Vec::new(),
                tool_call_id: None,
                is_error: None,
                attachments: Vec::new(),
            })
        }

        async fn run_turn(&self, session_id: &str) -> Result<TurnResult, ClientError> {
            let mut inner = self.inner.lock().unwrap();
            inner.ran_turns.push(session_id.to_owned());
            inner
                .turn_result
                .clone()
                .unwrap_or_else(|| Ok(assistant_turn("completed", "assistant answer", None)))
        }
    }

    fn submission(prompt: &str) -> QuickAskSubmission {
        let mut state = QuickAskState::default();
        assert!(state.set_prompt(prompt));
        state.begin_submit().expect("valid submission")
    }

    #[core::prelude::v1::test]
    fn empty_whitespace_and_blank_inputs_are_rejected() {
        for prompt in ["", "   ", "\t\n ", "\u{3000}"] {
            let mut state = QuickAskState::default();
            state.set_prompt(prompt);
            assert!(!state.can_submit(), "blank prompt must not be submittable");
            assert_eq!(state.begin_submit(), Err(QuickAskInputError::Empty));
            assert!(matches!(state.status(), QuickAskStatus::Failed { .. }));
            assert_eq!(state.generation, 0);
        }
    }

    #[core::prelude::v1::test]
    fn oversized_input_is_rejected_but_exactly_the_limit_is_accepted() {
        let mut state = QuickAskState::default();
        state.set_prompt("a".repeat(QUICK_ASK_MAX_CHARS + 1));
        assert_eq!(
            state.begin_submit(),
            Err(QuickAskInputError::TooLong {
                max: QUICK_ASK_MAX_CHARS
            })
        );

        let mut state = QuickAskState::default();
        state.set_prompt(format!("  {}  ", "a".repeat(QUICK_ASK_MAX_CHARS)));
        let submission = state.begin_submit().expect("trimmed input fits the limit");
        assert_eq!(submission.prompt().chars().count(), QUICK_ASK_MAX_CHARS);
        assert_eq!(submission.prompt(), "a".repeat(QUICK_ASK_MAX_CHARS));
    }

    #[core::prelude::v1::test]
    fn submit_trims_input_moves_to_submitting_and_rejects_a_second_submit() {
        let mut state = QuickAskState::default();
        assert!(state.set_prompt("  explain this error  "));
        assert!(state.can_submit());
        let submission = state.begin_submit().expect("submit");
        assert_eq!(submission.prompt(), "explain this error");
        assert_eq!(submission.generation(), 1);
        assert!(state.is_submitting());
        assert!(!state.can_submit());
        assert_eq!(state.begin_submit(), Err(QuickAskInputError::Busy));
        assert_eq!(
            state.status(),
            &QuickAskStatus::Submitting {
                prompt: "explain this error".into()
            }
        );
        assert!(
            !state.set_prompt("edited while sending"),
            "input is read-only while submitting"
        );
        assert_eq!(state.prompt(), "  explain this error  ");
    }

    #[core::prelude::v1::test]
    fn successful_send_clears_input_and_completes() {
        let mut state = QuickAskState::default();
        state.set_prompt("  hello  ");
        let submission = state.begin_submit().expect("submit");
        let result = QuickAskResult::Sent {
            session_id: "session-quick".into(),
            reused_session: true,
            answer: Some("hi".into()),
            notice: None,
        };
        assert!(state.apply_result(&submission, result));
        assert_eq!(state.prompt(), "");
        assert!(!state.is_submitting());
        assert_eq!(
            state.status(),
            &QuickAskStatus::Completed {
                session_id: "session-quick".into(),
                reused_session: true,
                answer: Some("hi".into()),
                notice: None,
            }
        );
        assert!(!state.can_submit());
    }

    #[core::prelude::v1::test]
    fn failed_or_needs_login_result_keeps_the_prompt_for_retry() {
        let mut state = QuickAskState::default();
        state.set_prompt("  retry me  ");
        let first = state.begin_submit().expect("submit");
        assert!(state.apply_result(
            &first,
            QuickAskResult::Failed {
                message: "network down".into()
            }
        ));
        assert_eq!(
            state.status(),
            &QuickAskStatus::Failed {
                message: "network down".into()
            }
        );
        assert_eq!(state.prompt(), "  retry me  ");
        assert!(state.can_submit(), "a failed send can be retried");

        let second = state.begin_submit().expect("retry");
        assert!(state.apply_result(&second, QuickAskResult::NeedsLogin));
        assert_eq!(state.status(), &QuickAskStatus::NeedsLogin);
        assert_eq!(state.prompt(), "  retry me  ");
    }

    #[core::prelude::v1::test]
    fn editing_after_a_result_clears_the_stale_status() {
        let mut state = QuickAskState::default();
        state.set_prompt("first");
        let submission = state.begin_submit().expect("submit");
        state.apply_result(
            &submission,
            QuickAskResult::Failed {
                message: "failed".into(),
            },
        );
        assert!(state.set_prompt("second"));
        assert_eq!(state.status(), &QuickAskStatus::Idle);
        assert_eq!(state.prompt(), "second");

        let mut state = QuickAskState::default();
        state.set_prompt("first");
        let submission = state.begin_submit().expect("submit");
        state.apply_result(
            &submission,
            QuickAskResult::Sent {
                session_id: "s".into(),
                reused_session: false,
                answer: None,
                notice: None,
            },
        );
        assert!(matches!(state.status(), QuickAskStatus::Completed { .. }));
        assert!(state.set_prompt("next question"));
        assert_eq!(state.status(), &QuickAskStatus::Idle);
    }

    #[core::prelude::v1::test]
    fn cancel_clears_input_and_invalidates_in_flight_results() {
        let mut state = QuickAskState::default();
        state.set_prompt("in flight");
        let submission = state.begin_submit().expect("submit");
        state.cancel();
        assert_eq!(state.status(), &QuickAskStatus::Idle);
        assert_eq!(state.prompt(), "");
        assert!(!state.is_submitting());
        assert!(
            !state.apply_result(
                &submission,
                QuickAskResult::Sent {
                    session_id: "s".into(),
                    reused_session: false,
                    answer: Some("late".into()),
                    notice: None,
                }
            ),
            "a result arriving after Esc must be discarded"
        );
        assert_eq!(state.status(), &QuickAskStatus::Idle);
    }

    #[core::prelude::v1::test]
    fn stale_result_from_an_older_submission_is_ignored() {
        let mut state = QuickAskState::default();
        state.set_prompt("first");
        let first = state.begin_submit().expect("submit");
        state.cancel();
        state.set_prompt("second");
        let second = state.begin_submit().expect("second submit");
        assert_ne!(first.generation(), second.generation());
        assert!(
            !state.apply_result(
                &first,
                QuickAskResult::Failed {
                    message: "late failure".into()
                }
            ),
            "only the current submission may write state"
        );
        assert!(state.is_submitting());
        assert!(state.apply_result(
            &second,
            QuickAskResult::Failed {
                message: "current failure".into()
            }
        ));
        assert_eq!(
            state.status(),
            &QuickAskStatus::Failed {
                message: "current failure".into()
            }
        );
    }

    #[core::prelude::v1::test]
    fn answer_preview_truncates_on_char_boundaries() {
        let short = "你好，世界";
        assert_eq!(preview_answer(short), short);
        let long = "猫".repeat(QUICK_ASK_ANSWER_PREVIEW_CHARS + 10);
        let preview = preview_answer(&long);
        assert_eq!(preview.chars().count(), QUICK_ASK_ANSWER_PREVIEW_CHARS + 1);
        assert!(preview.ends_with('…'));
    }

    #[tokio::test]
    async fn unauthenticated_quick_ask_never_touches_sessions_or_sends() {
        let transport = FakeTransport::new(false);
        let result = submit_prompt(&transport, &submission("hello")).await;
        assert_eq!(result, QuickAskResult::NeedsLogin);
        let inner = transport.inner.lock().unwrap();
        assert!(inner.created.is_empty());
        assert!(inner.sent.is_empty());
        assert!(inner.ran_turns.is_empty());
    }

    #[tokio::test]
    async fn quick_ask_creates_the_session_on_first_use_then_sends_and_reads_the_answer() {
        let transport = FakeTransport::new(true);
        let result = submit_prompt(&transport, &submission("  what is this project?  ")).await;
        assert_eq!(
            result,
            QuickAskResult::Sent {
                session_id: "session-new".into(),
                reused_session: false,
                answer: Some("assistant answer".into()),
                notice: None,
            }
        );
        let inner = transport.inner.lock().unwrap();
        assert_eq!(inner.created, vec![QUICK_ASK_SESSION_TITLE.to_owned()]);
        assert_eq!(
            inner.sent,
            vec![("session-new".to_owned(), "what is this project?".to_owned())]
        );
        assert_eq!(inner.ran_turns, vec!["session-new".to_owned()]);
    }

    #[tokio::test]
    async fn quick_ask_reuses_the_existing_quick_ask_session_instead_of_creating() {
        let transport = FakeTransport::new(true);
        transport.inner.lock().unwrap().sessions = vec![
            existing_session("other", "Unrelated chat"),
            existing_session("session-quick", QUICK_ASK_SESSION_TITLE),
        ];
        let result = submit_prompt(&transport, &submission("follow-up")).await;
        assert_eq!(
            result,
            QuickAskResult::Sent {
                session_id: "session-quick".into(),
                reused_session: true,
                answer: Some("assistant answer".into()),
                notice: None,
            }
        );
        let inner = transport.inner.lock().unwrap();
        assert!(inner.created.is_empty());
        assert_eq!(
            inner.sent,
            vec![("session-quick".to_owned(), "follow-up".to_owned())]
        );
    }

    #[tokio::test]
    async fn quick_ask_surfaces_authentication_loss_during_session_lookup() {
        let transport = FakeTransport::new(true);
        transport.inner.lock().unwrap().list_error =
            Some(ClientError::Unauthenticated("session expired".into()));
        let result = submit_prompt(&transport, &submission("hello")).await;
        assert_eq!(result, QuickAskResult::NeedsLogin);
        let inner = transport.inner.lock().unwrap();
        assert!(inner.sent.is_empty());
        assert!(inner.created.is_empty());
    }

    #[tokio::test]
    async fn send_failure_does_not_run_a_turn_or_forge_success() {
        let transport = FakeTransport::new(true);
        transport.inner.lock().unwrap().send_error =
            Some(ClientError::Unauthenticated("token revoked".into()));
        let result = submit_prompt(&transport, &submission("hello")).await;
        assert_eq!(result, QuickAskResult::NeedsLogin);
        let inner = transport.inner.lock().unwrap();
        assert!(inner.ran_turns.is_empty());
        assert!(inner.sent.is_empty());
    }

    #[tokio::test]
    async fn turn_failure_after_send_is_reported_as_sent_with_a_notice() {
        let transport = FakeTransport::new(true);
        transport.inner.lock().unwrap().sessions =
            vec![existing_session("session-quick", QUICK_ASK_SESSION_TITLE)];
        transport.inner.lock().unwrap().turn_result = Some(Err(ClientError::HttpStatus {
            status: 503,
            code: Some("provider_unavailable".into()),
            message: Some("no provider".into()),
        }));
        let result = submit_prompt(&transport, &submission("hello")).await;
        match result {
            QuickAskResult::Sent {
                session_id,
                reused_session,
                answer,
                notice,
            } => {
                assert_eq!(session_id, "session-quick");
                assert!(reused_session);
                assert!(answer.is_none());
                let notice = notice.expect("turn failure notice");
                assert!(notice.contains("消息已发送"), "{notice}");
                assert!(notice.contains("503"), "{notice}");
            }
            other => panic!("expected Sent with notice, got {other:?}"),
        }
        let inner = transport.inner.lock().unwrap();
        assert_eq!(
            inner.sent,
            vec![("session-quick".to_owned(), "hello".to_owned())]
        );
    }

    #[tokio::test]
    async fn failed_turn_result_without_error_message_gets_a_default_notice() {
        let transport = FakeTransport::new(true);
        transport.inner.lock().unwrap().sessions =
            vec![existing_session("session-quick", QUICK_ASK_SESSION_TITLE)];
        transport.inner.lock().unwrap().turn_result =
            Some(Ok(assistant_turn("cancelled", "partial", None)));
        let result = submit_prompt(&transport, &submission("hello")).await;
        match result {
            QuickAskResult::Sent { answer, notice, .. } => {
                assert_eq!(answer.as_deref(), Some("partial"));
                assert_eq!(notice.as_deref(), Some("本轮回答未完成（cancelled）"));
            }
            other => panic!("expected Sent, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn session_creation_failure_keeps_the_question_unsent() {
        let transport = FakeTransport::new(true);
        transport.inner.lock().unwrap().create_error = Some(ClientError::HttpStatus {
            status: 500,
            code: None,
            message: Some("boom".into()),
        });
        let result = submit_prompt(&transport, &submission("hello")).await;
        assert!(matches!(result, QuickAskResult::Failed { .. }));
        let inner = transport.inner.lock().unwrap();
        assert!(inner.sent.is_empty());
        assert!(inner.ran_turns.is_empty());
    }
}
