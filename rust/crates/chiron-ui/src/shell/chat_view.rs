//! Chat 展示层：DSH 平铺助手正文、右对齐用户气泡、紧凑工具/思考流程行、
//! 只读历史工具卡、Composer 上方审批警告卡与 usage pill。
//!
//! `ChatState`、SSE、审批、停止与历史回放语义仍由 [`super::AppShell`] 的既有动作方法驱动。

use gpui_kit::base::{LogicalStyledExt as _, StyledExt as _};
use gpui_kit::prelude::{
    FluentBuilder as _, InteractiveElement as _, StatefulInteractiveElement as _,
};
use gpui_kit::*;

use chiron_client::MessageSummary;

use crate::chat::{
    ApprovalDecision, ChatFailure, ChatPhase, HistoryRow, HistoryToolCall, HistoryToolStatus,
    MessagePhase, ReplyFailure, ToolApprovalState, ToolCallCard, ToolCallStatus, history_rows,
    message_role_label,
};
use crate::components::{
    Button, ButtonSize, CodeBlock, DisclosureRow, TextareaField, apply_type, color,
};
use crate::dsh_tokens::{
    DSH_RADIUS_LG, DSH_RADIUS_XL, DSH_TYPE_BODY, DSH_TYPE_COMPACT, DSH_TYPE_CONTROL, DSH_TYPE_H4,
    DSH_TYPE_SMALL, DSH_TYPE_SMALL_STRONG, DSH_USER_BUBBLE_MAX_WIDTH_RATIO,
};
use crate::i18n::{Msg, tr};
use crate::icons::{Icon, IconKind};

use super::AppShell;
use super::chat_markdown::assistant_markdown;
use super::layout::{chat_column_width, composer_column_width, sidebar_width};

fn flat_text<T: Styled>(element: T) -> T {
    element.w_full().min_w_0().whitespace_normal()
}

impl AppShell {
    pub(super) fn chat_page(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        if self.client.is_some() {
            self.chat_page_with_client(window, cx).into_any_element()
        } else {
            self.chat_static_page(cx).into_any_element()
        }
    }

    fn chat_static_page(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = self.dsh.palette;
        let lang = self.lang;
        let _ = cx;
        div()
            .id("chat-page")
            .accessibility_id("chat-page")
            .v_flex()
            .flex_1()
            .min_h_0()
            .w_full()
            .items_center()
            .justify_center()
            .p(px(24.0))
            .child(
                div()
                    .v_flex()
                    .items_center()
                    .w_full()
                    .max_w(px(520.0))
                    .gap(px(10.0))
                    .child(
                        div()
                            .size(px(44.0))
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded(px(DSH_RADIUS_LG))
                            .bg(color(palette.bg.layer_2))
                            .child(
                                Icon::new(IconKind::Bot)
                                    .size(22.0)
                                    .color(color(palette.label.secondary)),
                            ),
                    )
                    .child(
                        apply_type(
                            div()
                                .min_w_0()
                                .text_center()
                                .whitespace_normal()
                                .text_color(color(palette.label.primary)),
                            DSH_TYPE_H4,
                        )
                        .child(tr(lang, Msg::ChatEmpty)),
                    )
                    .child(
                        apply_type(
                            div()
                                .min_w_0()
                                .text_center()
                                .whitespace_normal()
                                .text_color(color(palette.label.secondary)),
                            DSH_TYPE_SMALL,
                        )
                        .child(tr(lang, Msg::PagePreview)),
                    ),
            )
    }

    fn chat_page_with_client(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        div()
            .id("chat-page")
            .accessibility_id("chat-page")
            .v_flex()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .w_full()
            .overflow_hidden()
            .child(self.chat_detail_panel(window, cx))
    }

    /// 选中会话的 Chat 记录区：转录、错误、审批警告、usage 与 Composer。
    fn chat_detail_panel(&self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = self.dsh.palette;
        let lang = self.lang;
        let content: AnyElement = match self.chat.phase() {
            ChatPhase::Static => div().into_any_element(),
            ChatPhase::Loading => self
                .chat_loading_state("chat-detail-loading", tr(lang, Msg::ChatLoadingSessions))
                .into_any_element(),
            ChatPhase::Failed(failure) => self
                .chat_error_state(
                    "chat-detail-error",
                    tr(lang, failure.message(Msg::ChatLoadFailed)),
                    self.retry_hydration_button("chat-retry-hydration", cx),
                )
                .into_any_element(),
            ChatPhase::Ready => {
                let mut blocks: Vec<AnyElement> = Vec::new();
                if let Some(error) = self.chat.action_error() {
                    let retry = self
                        .retry_hydration_button("chat-retry-action", cx)
                        .into_any_element();
                    blocks.push(self.inline_error(
                        cx,
                        "chat-action-error",
                        tr(lang, error.message()),
                        retry,
                    ));
                }
                let detail: AnyElement = match self.chat.selected_session() {
                    Some(_) => self.chat_session_detail(window, cx),
                    None if self.chat.sessions().is_empty() => self
                        .chat_center_message(
                            "chat-detail-empty",
                            IconKind::Bot,
                            tr(lang, Msg::ChatEmpty),
                            tr(lang, Msg::ChatEmptySessions),
                            None,
                        )
                        .into_any_element(),
                    None => self
                        .chat_center_message(
                            "chat-detail-no-selection",
                            IconKind::Info,
                            tr(lang, Msg::ChatNoSelection),
                            tr(lang, Msg::ChatNoSelection),
                            None,
                        )
                        .into_any_element(),
                };
                blocks.push(detail);
                div()
                    .v_flex()
                    .flex_1()
                    .min_h_0()
                    .min_w_0()
                    .w_full()
                    .gap(px(6.0))
                    .children(blocks)
                    .into_any_element()
            }
        };
        div()
            .id("chat-detail-panel")
            .accessibility_id("chat-detail-panel")
            .v_flex()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .w_full()
            .overflow_hidden()
            .bg(color(palette.bg.base))
            .child(content)
    }

    fn chat_session_detail(&self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let palette = self.dsh.palette;
        let lang = self.lang;
        let available = (self.viewport_width - sidebar_width(self.sidebar_collapsed())).max(0.0);
        let composer_width = composer_column_width(available);
        let mut footer_blocks: Vec<AnyElement> = Vec::new();
        if let Some(failure) = self.chat.reply_error() {
            footer_blocks.push(self.reply_error_row(failure, cx));
        }
        if let Some(failure) = self.chat.send_error() {
            footer_blocks.push(self.send_error_row(failure, cx));
        }
        if let Some(failure) = self.chat.cancel_error() {
            footer_blocks.push(self.inline_error(
                cx,
                "chat-stop-error",
                tr(lang, failure.message()),
                div().into_any_element(),
            ));
        }
        if let Some(warnings) = self.chat_approval_warnings(cx) {
            footer_blocks.push(warnings);
        }
        footer_blocks.push(self.chat_composer(window, cx));
        let footer = div()
            .v_flex()
            .items_center()
            .flex_none()
            .w_full()
            .min_w_0()
            .px(px(16.0))
            .pb(px(10.0))
            .gap(px(6.0))
            .child(
                div()
                    .v_flex()
                    .w_full()
                    .max_w(px(composer_width))
                    .min_w_0()
                    .gap(px(6.0))
                    .children(footer_blocks),
            );
        div()
            .id("chat-session-detail")
            .accessibility_id("chat-session-detail")
            .v_flex()
            .flex_1()
            .min_h_0()
            .min_w_0()
            .w_full()
            .bg(color(palette.bg.base))
            .child(self.chat_transcript(cx))
            .child(footer)
            .into_any_element()
    }

    fn chat_transcript(&self, cx: &mut Context<Self>) -> AnyElement {
        let lang = self.lang;
        let available = (self.viewport_width - sidebar_width(self.sidebar_collapsed())).max(0.0);
        let column_width = chat_column_width(available);
        match self.chat.message_phase() {
            MessagePhase::Idle | MessagePhase::Loading => self
                .chat_loading_state("chat-messages-loading", tr(lang, Msg::ChatLoadingMessages))
                .into_any_element(),
            MessagePhase::Failed(failure) => self
                .chat_error_state(
                    "chat-messages-error",
                    tr(lang, failure.message(Msg::ChatMessagesLoadFailed)),
                    self.retry_messages_button("chat-messages-retry", cx),
                )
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
                    return self
                        .chat_center_message(
                            "chat-messages-empty",
                            IconKind::Bot,
                            tr(lang, Msg::ChatEmpty),
                            tr(lang, Msg::ChatEmptyMessages),
                            None,
                        )
                        .into_any_element();
                }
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
                for (index, card) in tools.iter().enumerate() {
                    rows.push(self.chat_tool_card(index, card, cx).into_any_element());
                }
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
                    .items_center()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .min_w_0()
                    .overflow_y_scroll()
                    .child(
                        div()
                            .v_flex()
                            .w_full()
                            .max_w(px(column_width))
                            .min_w_0()
                            .gap(px(6.0))
                            .px(px(16.0))
                            .py(px(16.0))
                            .children(rows),
                    )
                    .into_any_element()
            }
        }
    }

    fn chat_center_message(
        &self,
        id: &'static str,
        icon: IconKind,
        title: &'static str,
        description: &'static str,
        action: Option<AnyElement>,
    ) -> impl IntoElement {
        let palette = self.dsh.palette;
        div()
            .id(id)
            .accessibility_id(id)
            .v_flex()
            .items_center()
            .justify_center()
            .flex_1()
            .min_h_0()
            .w_full()
            .min_w_0()
            .px(px(24.0))
            .gap(px(10.0))
            .child(
                div()
                    .size(px(40.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(px(DSH_RADIUS_LG))
                    .bg(color(palette.bg.layer_2))
                    .child(
                        Icon::new(icon)
                            .size(20.0)
                            .color(color(palette.label.secondary)),
                    ),
            )
            .child(
                apply_type(
                    div()
                        .min_w_0()
                        .text_center()
                        .whitespace_normal()
                        .text_color(color(palette.label.primary)),
                    DSH_TYPE_H4,
                )
                .child(title),
            )
            .child(
                apply_type(
                    div()
                        .min_w_0()
                        .text_center()
                        .whitespace_normal()
                        .text_color(color(palette.label.secondary)),
                    DSH_TYPE_SMALL,
                )
                .child(description),
            )
            .when_some(action, |this, action| this.child(action))
    }

    fn chat_loading_state(&self, id: &'static str, text: &'static str) -> impl IntoElement {
        let palette = self.dsh.palette;
        div()
            .id(id)
            .accessibility_id(id)
            .v_flex()
            .items_center()
            .justify_center()
            .flex_1()
            .min_h_0()
            .w_full()
            .gap(px(8.0))
            .child(
                Icon::new(IconKind::Spinner)
                    .size(18.0)
                    .color(color(palette.label.tertiary)),
            )
            .child(
                apply_type(
                    div()
                        .min_w_0()
                        .whitespace_normal()
                        .text_center()
                        .text_color(color(palette.label.tertiary)),
                    DSH_TYPE_SMALL,
                )
                .child(text),
            )
    }

    fn chat_error_state(
        &self,
        id: &'static str,
        text: &'static str,
        action: impl IntoElement,
    ) -> impl IntoElement {
        let palette = self.dsh.palette;
        div()
            .id(id)
            .accessibility_id(id)
            .v_flex()
            .items_center()
            .justify_center()
            .flex_1()
            .min_h_0()
            .w_full()
            .min_w_0()
            .px(px(24.0))
            .gap(px(10.0))
            .child(
                Icon::new(IconKind::CircleAlert)
                    .size(20.0)
                    .color(color(palette.accessible.error)),
            )
            .child(
                apply_type(
                    div()
                        .min_w_0()
                        .text_center()
                        .whitespace_normal()
                        .text_color(color(palette.accessible.error)),
                    DSH_TYPE_CONTROL,
                )
                .child(text),
            )
            .child(action.into_any_element())
    }

    fn inline_error(
        &self,
        cx: &mut Context<Self>,
        id: &'static str,
        text: &'static str,
        action: AnyElement,
    ) -> AnyElement {
        let palette = self.dsh.palette;
        div()
            .id(id)
            .accessibility_id(id)
            .flex_row_dir(cx)
            .items_center()
            .w_full()
            .min_w_0()
            .gap(px(8.0))
            .child(
                div().flex_none().child(
                    Icon::new(IconKind::CircleAlert)
                        .size(14.0)
                        .color(color(palette.accessible.error)),
                ),
            )
            .child(
                apply_type(
                    div()
                        .min_w_0()
                        .flex_1()
                        .whitespace_normal()
                        .text_color(color(palette.accessible.error)),
                    DSH_TYPE_SMALL,
                )
                .child(text),
            )
            .child(action)
            .into_any_element()
    }

    fn retry_hydration_button(&self, id: &'static str, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = self.dsh.palette;
        let lang = self.lang;
        Button::outline(id, palette)
            .label(tr(lang, Msg::Retry))
            .icon(IconKind::Refresh)
            .size(ButtonSize::Sm)
            .accessibility_id(id)
            .on_click(cx.listener(Self::on_retry_hydration))
    }

    fn retry_messages_button(&self, id: &'static str, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = self.dsh.palette;
        let lang = self.lang;
        Button::outline(id, palette)
            .label(tr(lang, Msg::Retry))
            .icon(IconKind::Refresh)
            .size(ButtonSize::Sm)
            .accessibility_id(id)
            .on_click(cx.listener(Self::on_retry_messages))
    }

    fn reply_error_row(&self, failure: ReplyFailure, cx: &mut Context<Self>) -> AnyElement {
        let palette = self.dsh.palette;
        let lang = self.lang;
        let retry = Button::outline("chat-reply-retry", palette)
            .label(tr(lang, Msg::ChatRetryReply))
            .icon(IconKind::Refresh)
            .size(ButtonSize::Sm)
            .accessibility_id("chat-reply-retry")
            .on_click(cx.listener(Self::on_retry_reply));
        self.inline_error(
            cx,
            "chat-reply-error",
            tr(lang, failure.message()),
            retry.into_any_element(),
        )
    }

    fn send_error_row(&self, failure: ChatFailure, cx: &mut Context<Self>) -> AnyElement {
        let palette = self.dsh.palette;
        let lang = self.lang;
        let retry = Button::outline("chat-send-retry", palette)
            .label(tr(lang, Msg::Retry))
            .icon(IconKind::Refresh)
            .size(ButtonSize::Sm)
            .accessibility_id("chat-send-retry")
            .on_click(cx.listener(Self::on_send_click));
        self.inline_error(
            cx,
            "chat-send-error",
            tr(lang, failure.message(Msg::ChatSendFailed)),
            retry.into_any_element(),
        )
    }

    /// 单条消息：用户右对齐 DSH 气泡（纯文本），助手正文无边框平铺（安全 Markdown）。
    fn chat_message_row(
        &self,
        index: usize,
        message: &MessageSummary,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let palette = self.dsh.palette;
        let lang = self.lang;
        let role = message.role.trim().to_ascii_lowercase();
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
        let outer = div()
            .id(("chat-message", index))
            .role(Role::ListItem)
            .accessibility_id(format!("chat.message.{index}"))
            .aria_label(role_label.clone())
            .v_flex()
            .w_full()
            .min_w_0()
            .flex_none();
        match role.as_str() {
            "user" => {
                // 带附件的用户消息正文里含网关渲染的附件上下文块；气泡只展示用户输入的文字，
                // 附件本身由元数据 + 真实内容端点渲染。没有附件的消息保持原文不变。
                let visible_text = crate::chat::chat_attachments::user_message_text(
                    &message.content,
                    &message.attachments,
                );
                let mut bubble = div()
                    .min_w_0()
                    .rounded(px(DSH_RADIUS_XL))
                    .bg(color(palette.bg.bubble))
                    .px(px(16.0))
                    .py(px(10.0))
                    .v_flex()
                    .gap(px(6.0));
                if !visible_text.is_empty() {
                    bubble = bubble.child(flat_text(
                        apply_type(
                            div().text_color(color(palette.label.primary)),
                            DSH_TYPE_CONTROL,
                        )
                        .child(visible_text.to_owned()),
                    ));
                }
                if !message.attachments.is_empty() {
                    bubble =
                        bubble.child(self.chat_user_attachments(index, &message.attachments, cx));
                }
                outer.child(
                    div()
                        .w_full()
                        .min_w_0()
                        .flex()
                        .flex_row_dir(cx)
                        .justify_end()
                        .child(
                            div()
                                .max_w(relative(DSH_USER_BUBBLE_MAX_WIDTH_RATIO))
                                .flex()
                                .flex_row_dir(cx)
                                .justify_end()
                                .child(bubble),
                        ),
                )
            }
            "assistant" => outer.child(
                div()
                    .id(("message-markdown", index))
                    .w_full()
                    .min_w_0()
                    .accessibility_id(format!("message-markdown.{index}"))
                    .child(assistant_markdown(
                        format!("chat.markdown.{}", message.id),
                        message.content.clone(),
                        self.dsh,
                    )),
            ),
            _ => outer
                .child(
                    apply_type(
                        div()
                            .w_full()
                            .min_w_0()
                            .truncate()
                            .text_color(color(palette.label.tertiary)),
                        DSH_TYPE_SMALL,
                    )
                    .child(role_label),
                )
                .child(flat_text(
                    apply_type(
                        div().text_color(color(palette.label.secondary)),
                        DSH_TYPE_BODY,
                    )
                    .child(message.content.clone()),
                )),
        }
    }

    fn tool_details(
        &self,
        id_prefix: String,
        a11y_prefix: Option<String>,
        arguments: Option<&str>,
        result: Option<&str>,
    ) -> AnyElement {
        let palette = self.dsh.palette;
        let lang = self.lang;
        let mut details = div().v_flex().w_full().min_w_0().gap(px(8.0));
        if let Some(arguments) = arguments.filter(|text| !text.trim().is_empty()) {
            let arguments_wrap = div()
                .id(format!("{id_prefix}.arguments"))
                .w_full()
                .min_w_0();
            let arguments_wrap = if let Some(prefix) = &a11y_prefix {
                arguments_wrap.accessibility_id(format!("{prefix}.arguments"))
            } else {
                arguments_wrap
            };
            details = details.child(
                arguments_wrap.child(
                    CodeBlock::new(
                        format!("{id_prefix}.arguments.code"),
                        palette,
                        arguments.to_owned(),
                    )
                    .language(tr(lang, Msg::ChatToolArguments))
                    .copy_label(tr(lang, Msg::Copy))
                    .max_height(240.0),
                ),
            );
        }
        if let Some(result) = result {
            let result_wrap = div().id(format!("{id_prefix}.result")).w_full().min_w_0();
            let result_wrap = if let Some(prefix) = &a11y_prefix {
                result_wrap.accessibility_id(format!("{prefix}.result"))
            } else {
                result_wrap
            };
            details = details.child(
                result_wrap.child(
                    CodeBlock::new(
                        format!("{id_prefix}.result.code"),
                        palette,
                        result.to_owned(),
                    )
                    .language(tr(lang, Msg::ChatToolResult))
                    .copy_label(tr(lang, Msg::Copy))
                    .max_height(240.0),
                ),
            );
        }
        details.into_any_element()
    }

    fn history_status_color(&self, status: HistoryToolStatus) -> &'static str {
        match status {
            HistoryToolStatus::Succeeded => self.dsh.palette.accessible.success,
            HistoryToolStatus::Failed => self.dsh.palette.accessible.error,
            HistoryToolStatus::Incomplete => self.dsh.palette.accessible.warning,
        }
    }

    fn tool_status_color(&self, status: ToolCallStatus) -> &'static str {
        match status {
            ToolCallStatus::Running => self.dsh.palette.accessible.info,
            ToolCallStatus::AwaitingApproval => self.dsh.palette.accessible.warning,
            ToolCallStatus::Succeeded => self.dsh.palette.accessible.success,
            ToolCallStatus::Failed => self.dsh.palette.accessible.error,
        }
    }

    /// 持久化历史中的只读工具行：DisclosureRow 默认收起，展开只读参数/结果，
    /// 不绑定任何审批、编辑或发起请求的控件。
    fn chat_history_tool_card(
        &self,
        index: usize,
        call: &HistoryToolCall,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let palette = self.dsh.palette;
        let lang = self.lang;
        let status = call.status();
        let expanded = self.expanded_history_tools.contains(&index);
        let title = format!("{} · {}", tr(lang, Msg::ChatToolCall), call.name);
        let has_details = !call.arguments.trim().is_empty() || call.result().is_some();
        let mut row = DisclosureRow::new(
            format!("chat.history-tool.{index}.row"),
            palette,
            title.clone(),
        )
        .leading(IconKind::Wrench)
        .expanded(expanded)
        .accessory(
            apply_type(
                div()
                    .flex_none()
                    .text_color(color(self.history_status_color(status))),
                DSH_TYPE_SMALL,
            )
            .child(tr(lang, status.message())),
        );
        if has_details {
            let result_text = call.result().map(|result| result.content.as_str());
            let details = self.tool_details(
                format!("chat.history-tool.{index}"),
                Some(format!("chat.history-tool.{index}")),
                Some(call.arguments.as_str()),
                result_text,
            );
            row = row
                .content(details)
                .on_toggle(cx.listener(move |this, _, _, cx| {
                    this.toggle_history_tool(index);
                    cx.notify();
                }));
        } else {
            row = row.chevron(false);
        }
        div()
            .id(("chat-history-tool", index))
            .role(Role::ListItem)
            .accessibility_id(format!("chat.history-tool.{index}"))
            .aria_label(title)
            .w_full()
            .min_w_0()
            .flex_none()
            .child(row)
    }

    /// 当前回合工具行：仅展示流程状态与可展开的参数/结果；审批动作只出现在
    /// Composer 上方警告卡中。
    fn chat_tool_card(
        &self,
        index: usize,
        card: &ToolCallCard,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let palette = self.dsh.palette;
        let lang = self.lang;
        let status = card.status();
        let expanded = self.expanded_tool_cards.contains(card.id());
        let has_details = !card.arguments().trim().is_empty() || card.result().is_some();
        let title = card.name().to_owned();
        let mut row = DisclosureRow::new(format!("chat.tool.{index}.row"), palette, title.clone())
            .leading(IconKind::Wrench)
            .expanded(expanded)
            .accessory(
                apply_type(
                    div()
                        .flex_none()
                        .text_color(color(self.tool_status_color(status))),
                    DSH_TYPE_SMALL,
                )
                .child(tr(lang, status.message())),
            );
        if has_details {
            let details = self.tool_details(
                format!("chat.tool.{index}"),
                Some(format!("chat.tool.{index}")),
                Some(card.arguments()),
                card.result(),
            );
            let card_id = card.id().to_owned();
            row = row
                .content(details)
                .on_toggle(cx.listener(move |this, _, _, cx| {
                    this.toggle_tool_card(&card_id);
                    cx.notify();
                }));
        } else {
            row = row.chevron(false);
        }
        div()
            .id(("chat-tool", index))
            .role(Role::ListItem)
            .accessibility_id(format!("chat.tool.{index}"))
            .aria_label(format!("{} {}", tr(lang, Msg::ChatToolCall), card.name()))
            .w_full()
            .min_w_0()
            .flex_none()
            .child(row)
    }

    fn chat_thinking_row(&self, thinking: &str, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = self.dsh.palette;
        let lang = self.lang;
        let label = tr(lang, Msg::ChatThinking);
        let open = self.thinking_open;
        let body = flat_text(
            apply_type(
                div().text_color(color(palette.label.secondary)),
                DSH_TYPE_COMPACT,
            )
            .child(thinking.to_owned()),
        );
        div()
            .id("chat-thinking")
            .role(Role::ListItem)
            .accessibility_id("chat.thinking")
            .aria_label(label)
            .w_full()
            .min_w_0()
            .flex_none()
            .child(
                DisclosureRow::new("chat.thinking.disclosure", palette, label)
                    .leading(IconKind::Sparkles)
                    .expanded(open)
                    .content(
                        div()
                            .w_full()
                            .min_w_0()
                            .pl(px(22.0))
                            .pt(px(2.0))
                            .pb(px(2.0))
                            .child(body),
                    )
                    .on_toggle(cx.listener(Self::on_toggle_thinking)),
            )
    }

    fn chat_streaming_row(&self, text: &str, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = self.dsh.palette;
        let lang = self.lang;
        let body = assistant_markdown("chat-streaming-markdown", text.to_owned(), self.dsh);
        div()
            .id("chat-streaming")
            .role(Role::ListItem)
            .accessibility_id("chat.streaming")
            .aria_label(tr(lang, Msg::ChatRoleAssistant))
            .v_flex()
            .w_full()
            .min_w_0()
            .flex_none()
            .gap(px(4.0))
            .child(
                div()
                    .flex_row_dir(cx)
                    .items_center()
                    .gap(px(6.0))
                    .child(
                        Icon::new(IconKind::Spinner)
                            .size(14.0)
                            .color(color(palette.label.tertiary)),
                    )
                    .child(
                        apply_type(
                            div()
                                .min_w_0()
                                .truncate()
                                .text_color(color(palette.label.tertiary)),
                            DSH_TYPE_SMALL,
                        )
                        .child(tr(lang, Msg::ChatGenerating)),
                    ),
            )
            .when(!text.is_empty(), |this| {
                this.child(
                    div()
                        .id("message-markdown-streaming")
                        .w_full()
                        .min_w_0()
                        .accessibility_id("message-markdown.streaming")
                        .child(body),
                )
            })
    }

    /// 实时审批：全部放在 Composer 上方警告卡；工具行仍保留其只读参数与结果。
    fn chat_approval_warnings(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let cards: Vec<(usize, &ToolCallCard)> = self
            .chat
            .tool_cards()
            .iter()
            .enumerate()
            .filter(|(_, card)| card.status() == ToolCallStatus::AwaitingApproval)
            .collect();
        if cards.is_empty() {
            return None;
        }
        let warnings = cards
            .into_iter()
            .map(|(index, card)| self.chat_approval_warning(index, card, cx))
            .collect::<Vec<_>>();
        Some(
            div()
                .v_flex()
                .w_full()
                .min_w_0()
                .gap(px(6.0))
                .children(warnings)
                .into_any_element(),
        )
    }

    fn chat_approval_warning(
        &self,
        index: usize,
        card: &ToolCallCard,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let palette = self.dsh.palette;
        let lang = self.lang;
        let state = card.approval_state();
        let editing = self.chat.is_editing(card.id());
        let responding = matches!(
            state,
            ToolApprovalState::Idle | ToolApprovalState::Failed { .. }
        );
        let mut warning = div()
            .id(("chat-approval-warning", index))
            .accessibility_id(format!("chat.approval-warning.{index}"))
            .aria_label(format!(
                "{} {}",
                tr(lang, Msg::ChatToolAwaitingApproval),
                card.name()
            ))
            .v_flex()
            .w_full()
            .min_w_0()
            .gap(px(8.0))
            .p(px(12.0))
            .rounded(px(DSH_RADIUS_LG))
            .border(px(0.5))
            .border_color(color(palette.state.warn_primary))
            .bg(color(palette.state.warn_tertiary))
            .child(
                div()
                    .flex_row_dir(cx)
                    .items_center()
                    .w_full()
                    .min_w_0()
                    .gap(px(6.0))
                    .child(
                        div().flex_none().child(
                            Icon::new(IconKind::TriangleAlert)
                                .size(14.0)
                                .color(color(palette.accessible.warning)),
                        ),
                    )
                    .child(
                        apply_type(
                            div()
                                .flex_none()
                                .truncate()
                                .text_color(color(palette.label.primary)),
                            DSH_TYPE_SMALL_STRONG,
                        )
                        .child(tr(lang, Msg::ChatToolAwaitingApproval)),
                    )
                    .child(
                        apply_type(
                            div()
                                .min_w_0()
                                .flex_1()
                                .truncate()
                                .text_color(color(palette.label.secondary)),
                            DSH_TYPE_SMALL,
                        )
                        .child(card.name().to_owned()),
                    ),
            );
        if let ToolApprovalState::Failed { failure, .. } = state {
            warning = warning.child(
                apply_type(
                    div()
                        .w_full()
                        .min_w_0()
                        .whitespace_normal()
                        .text_color(color(palette.accessible.error)),
                    DSH_TYPE_SMALL,
                )
                .child(tr(lang, failure.message())),
            );
        }
        let pending_label = match state {
            ToolApprovalState::Submitting(_) => Some(Msg::ChatApprovalSubmitting),
            ToolApprovalState::Submitted(_) => Some(Msg::ChatApprovalSubmitted),
            ToolApprovalState::Idle | ToolApprovalState::Failed { .. } => None,
        };
        if let Some(label) = pending_label {
            warning = warning.child(
                apply_type(
                    div()
                        .w_full()
                        .min_w_0()
                        .whitespace_normal()
                        .text_color(color(palette.label.secondary)),
                    DSH_TYPE_SMALL,
                )
                .child(tr(lang, label)),
            );
        }
        if editing {
            warning = warning.child(self.chat_tool_editor(index, card, cx));
        } else if !matches!(state, ToolApprovalState::Submitted(_)) {
            let edit_enabled = responding && self.chat.editing_tool_call_id().is_none();
            let tool_call_id = card.id().to_owned();
            let approve_id = tool_call_id.clone();
            let reject_id = tool_call_id.clone();
            let edit_id = tool_call_id.clone();
            warning = warning.child(
                div()
                    .flex_row_dir(cx)
                    .items_center()
                    .flex_wrap()
                    .w_full()
                    .min_w_0()
                    .gap(px(6.0))
                    .child(
                        Button::primary(format!("chat-tool-approve-{index}"), palette)
                            .label(tr(lang, Msg::ChatApprove))
                            .icon(IconKind::Check)
                            .size(ButtonSize::Sm)
                            .disabled(!responding)
                            .accessibility_id(format!("chat.tool.{index}.approve"))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.start_approval(&approve_id, ApprovalDecision::Approve, cx);
                            })),
                    )
                    .child(
                        Button::outline(format!("chat-tool-reject-{index}"), palette)
                            .label(tr(lang, Msg::ChatReject))
                            .icon(IconKind::Close)
                            .size(ButtonSize::Sm)
                            .disabled(!responding)
                            .accessibility_id(format!("chat.tool.{index}.reject"))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.start_approval(&reject_id, ApprovalDecision::Reject, cx);
                            })),
                    )
                    .child(
                        Button::outline(format!("chat-tool-edit-{index}"), palette)
                            .label(tr(lang, Msg::ChatEdit))
                            .icon(IconKind::Pen)
                            .size(ButtonSize::Sm)
                            .disabled(!edit_enabled)
                            .accessibility_id(format!("chat.tool.{index}.edit"))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.start_edit(&edit_id, window, cx);
                            })),
                    ),
            );
        }
        warning.into_any_element()
    }

    fn chat_tool_editor(
        &self,
        index: usize,
        card: &ToolCallCard,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let palette = self.dsh.palette;
        let lang = self.lang;
        let state = card.approval_state();
        let submitting = matches!(state, ToolApprovalState::Submitting(ApprovalDecision::Edit));
        let arguments_label = tr(lang, Msg::ChatToolArguments);
        let mut editor = div()
            .id(("chat-tool-edit", index))
            .accessibility_id(format!("chat.tool.{index}.edit-panel"))
            .v_flex()
            .w_full()
            .min_w_0()
            .gap(px(6.0))
            .child(
                apply_type(
                    div()
                        .w_full()
                        .min_w_0()
                        .text_color(color(palette.label.secondary)),
                    DSH_TYPE_SMALL,
                )
                .child(arguments_label),
            );
        if let Some(input) = self
            .approval_edit_input
            .as_ref()
            .map(|input| input.state.clone())
        {
            editor = editor.child(
                TextareaField::new(&input, palette)
                    .min_height(72.0)
                    .disabled(submitting)
                    .aria_label(arguments_label)
                    .accessibility_id(format!("chat.tool.{index}.edit-input")),
            );
        }
        if let Some(error) = self.chat.edit_error() {
            editor = editor.child(
                apply_type(
                    div()
                        .id(("chat-tool-edit-error", index))
                        .accessibility_id(format!("chat.tool.{index}.edit-error"))
                        .w_full()
                        .min_w_0()
                        .whitespace_normal()
                        .text_color(color(palette.accessible.error)),
                    DSH_TYPE_SMALL,
                )
                .child(tr(lang, error.message())),
            );
        }
        let tool_call_id = card.id().to_owned();
        let apply_id = tool_call_id.clone();
        editor
            .child(
                div()
                    .flex_row_dir(cx)
                    .items_center()
                    .flex_wrap()
                    .w_full()
                    .min_w_0()
                    .gap(px(6.0))
                    .child(
                        Button::primary(format!("chat-tool-edit-apply-{index}"), palette)
                            .label(tr(lang, Msg::ChatApplyEdit))
                            .icon(IconKind::Check)
                            .size(ButtonSize::Sm)
                            .disabled(!(!submitting && card.can_respond()))
                            .accessibility_id(format!("chat.tool.{index}.edit-apply"))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.start_edit_approval(&apply_id, cx);
                            })),
                    )
                    .child(
                        Button::outline(format!("chat-tool-edit-cancel-{index}"), palette)
                            .label(tr(lang, Msg::ChatCancelEdit))
                            .icon(IconKind::Close)
                            .size(ButtonSize::Sm)
                            .disabled(submitting)
                            .accessibility_id(format!("chat.tool.{index}.edit-cancel"))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if this.chat.cancel_edit() {
                                    this.approval_edit_input = None;
                                }
                                cx.notify();
                            })),
                    ),
            )
            .into_any_element()
    }
}
