//! Chat Composer：R20 浮动卡、真实 Textarea 与底部发送/停止工具行。

use std::sync::Arc;

use gpui_kit::base::{LogicalStyledExt as _, StyledExt as _};
use gpui_kit::prelude::{InteractiveElement as _, StatefulInteractiveElement as _};
use gpui_kit::*;

use crate::chat::chat_attachments::{
    self, AttachmentLabel, PendingAttachment, PendingAttachmentPhase, attachment_size_label,
    failed_attachments_notice,
};
use crate::components::{Button, ButtonSize, Composer, Pill, apply_type, color, focus_ring};
use crate::dsh_tokens::{DSH_RADIUS_PANEL, DSH_TYPE_SMALL};
use crate::i18n::{Msg, tr};
use crate::icons::{Icon, IconKind};

use super::AppShell;

const SEND_BUTTON_SIZE: f32 = 32.0;
/// 待发送图片附件缩略图边长。
const ATTACHMENT_THUMBNAIL_SIZE: f32 = 36.0;

fn attachment_image_format(media_type: &str) -> Option<ImageFormat> {
    match media_type {
        "image/png" => Some(ImageFormat::Png),
        "image/jpeg" => Some(ImageFormat::Jpeg),
        "image/webp" => Some(ImageFormat::Webp),
        "image/gif" => Some(ImageFormat::Gif),
        _ => None,
    }
}

fn composer_focus(window: &mut Window, cx: &mut App, key: String) -> FocusHandle {
    crate::components::keyed_focus_handle(
        window,
        cx,
        ElementId::Name(format!("__chiron_shell_focus:{key}").into()),
    )
}

impl AppShell {
    /// DSH Composer 卡片与 footer。`input_state` 在 `ensure_chat_input` 中创建。
    pub(super) fn chat_composer(&self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let palette = self.dsh.palette;
        let lang = self.lang;
        let sending = self.chat.is_sending();
        let placeholder = tr(lang, Msg::ChatPlaceholder);
        let footer = self.composer_footer(window, cx);
        let Some(input) = self.input_state.clone() else {
            // 无真实输入组件时不伪装可输入：保留静态说明，等待首次渲染创建 State。
            return div()
                .id("chat-composer")
                .accessibility_id("chat-composer")
                .w_full()
                .min_w_0()
                .p(px(14.0))
                .rounded(px(DSH_RADIUS_PANEL))
                .border(px(0.5))
                .border_color(color(palette.border.l2))
                .bg(color(palette.bg.input))
                .child(
                    apply_type(
                        div().text_color(color(palette.label.tertiary)),
                        DSH_TYPE_SMALL,
                    )
                    .child(placeholder),
                )
                .into_any_element();
        };
        div()
            .id("chat-composer")
            .accessibility_id("chat-composer")
            .w_full()
            .min_w_0()
            .v_flex()
            .gap(px(6.0))
            .child(self.chat_attachment_strip(cx))
            .child(
                Composer::new("chat-input", palette, &input)
                    .disabled(sending)
                    .aria_label(placeholder)
                    .accessibility_id("chat-input")
                    .footer(footer),
            )
            .into_any_element()
    }

    /// 待发送附件区：本地校验提示、附件 chip（名称 / 大小 / 缩略图 / 状态 / 移除 / 重试）
    /// 与“有附件失败时不会附带发送”的明确提示。没有任何待发送内容时不占布局。
    fn chat_attachment_strip(&self, cx: &mut Context<Self>) -> AnyElement {
        let palette = self.dsh.palette;
        let lang = self.lang;
        let items = self.chat.pending_attachments();
        let problem = self.chat.attachment_problem();
        let failed = self.chat.failed_attachment_count();
        if items.is_empty() && problem.is_none() && failed == 0 {
            return div().into_any_element();
        }
        let mut strip = div()
            .id("chat-attachment-strip")
            .accessibility_id("chat.attachment-strip")
            .v_flex()
            .w_full()
            .min_w_0()
            .gap(px(6.0));
        if let Some(problem) = problem {
            strip = strip.child(
                div()
                    .id("chat-attachment-problem")
                    .accessibility_id("chat.attachment-problem")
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
                        .child(problem.label(lang)),
                    )
                    .child(
                        Button::outline("chat-attachment-problem-dismiss", palette)
                            .icon(IconKind::Close)
                            .aria_label(chat_attachments::attachment_label(
                                lang,
                                AttachmentLabel::Dismiss,
                            ))
                            .size(ButtonSize::Sm)
                            .accessibility_id("chat.attachment-problem.dismiss")
                            .on_click(cx.listener(Self::on_dismiss_attachment_problem)),
                    ),
            );
        }
        if failed > 0 {
            strip = strip.child(
                apply_type(
                    div()
                        .id("chat-attachment-failed-notice")
                        .accessibility_id("chat.attachment-failed-notice")
                        .w_full()
                        .min_w_0()
                        .whitespace_normal()
                        .text_color(color(palette.accessible.warning)),
                    DSH_TYPE_SMALL,
                )
                .child(failed_attachments_notice(lang, failed)),
            );
        }
        if !items.is_empty() {
            let chips = items
                .iter()
                .enumerate()
                .map(|(index, item)| self.pending_attachment_chip(index, item, cx))
                .collect::<Vec<_>>();
            strip = strip.child(
                div()
                    .id("chat-attachment-chips")
                    .accessibility_id("chat.attachment-chips")
                    .flex_row_dir(cx)
                    .flex_wrap()
                    .items_center()
                    .w_full()
                    .min_w_0()
                    .gap(px(6.0))
                    .children(chips),
            );
        }
        strip.into_any_element()
    }

    fn pending_attachment_chip(
        &self,
        index: usize,
        item: &PendingAttachment,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let palette = self.dsh.palette;
        let lang = self.lang;
        let locked = self.chat.is_sending();
        let key = item.key;
        let status = match &item.phase {
            PendingAttachmentPhase::Uploading => {
                chat_attachments::attachment_label(lang, AttachmentLabel::Uploading).to_owned()
            }
            PendingAttachmentPhase::Ready { .. } => {
                chat_attachments::attachment_label(lang, AttachmentLabel::Uploaded).to_owned()
            }
            PendingAttachmentPhase::Failed(failure) => failure.label(lang).to_owned(),
        };
        let status_color = match &item.phase {
            PendingAttachmentPhase::Failed(_) => palette.accessible.error,
            PendingAttachmentPhase::Uploading => palette.label.tertiary,
            PendingAttachmentPhase::Ready { .. } => palette.accessible.success,
        };
        let mut chip = div()
            .id(("chat-attachment-chip", index))
            .accessibility_id(format!("chat.attachment.chip.{index}"))
            .flex_row_dir(cx)
            .items_center()
            .min_w_0()
            .gap(px(6.0))
            .p(px(6.0))
            .rounded(px(8.0))
            .border(px(0.5))
            .border_color(color(palette.border.l1))
            .bg(color(palette.bg.layer_2));
        if item.is_image()
            && let Some(format) = attachment_image_format(&item.media_type)
        {
            chip = chip.child(
                div()
                    .flex_none()
                    .size(px(ATTACHMENT_THUMBNAIL_SIZE))
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(px(6.0))
                    .overflow_hidden()
                    .bg(color(palette.bg.input))
                    .child(
                        img(Arc::new(Image::from_bytes(format, item.bytes.clone())))
                            .w(px(ATTACHMENT_THUMBNAIL_SIZE))
                            .h(px(ATTACHMENT_THUMBNAIL_SIZE))
                            .object_fit(ObjectFit::Contain),
                    ),
            );
        } else {
            chip = chip.child(
                div().flex_none().child(
                    Icon::new(if item.media_type == "application/json" {
                        IconKind::FileText
                    } else if item.is_image() {
                        IconKind::Image
                    } else {
                        IconKind::File
                    })
                    .size(16.0)
                    .color(color(palette.label.secondary)),
                ),
            );
        }
        chip = chip.child(
            div()
                .v_flex()
                .min_w_0()
                .gap(px(1.0))
                .child(
                    apply_type(
                        div()
                            .max_w(px(180.0))
                            .truncate()
                            .text_color(color(palette.label.primary)),
                        DSH_TYPE_SMALL,
                    )
                    .child(item.filename.clone()),
                )
                .child(
                    apply_type(
                        div()
                            .min_w_0()
                            .whitespace_normal()
                            .text_color(color(status_color)),
                        DSH_TYPE_SMALL,
                    )
                    .child(format!("{} · {status}", attachment_size_label(item.size))),
                ),
        );
        if let PendingAttachmentPhase::Failed(_) = &item.phase {
            chip = chip.child(
                Button::outline(format!("chat-attachment-retry-{key}"), palette)
                    .label(chat_attachments::attachment_label(
                        lang,
                        AttachmentLabel::Retry,
                    ))
                    .icon(IconKind::Refresh)
                    .size(ButtonSize::Sm)
                    .disabled(locked)
                    .accessibility_id(format!("chat.attachment.retry.{index}"))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.on_retry_attachment_click(key, cx);
                    })),
            );
        }
        chip.child(
            Button::outline(format!("chat-attachment-remove-{key}"), palette)
                .icon(IconKind::Close)
                .aria_label(chat_attachments::attachment_label(
                    lang,
                    AttachmentLabel::Remove,
                ))
                .size(ButtonSize::Sm)
                .disabled(locked)
                .accessibility_id(format!("chat.attachment.remove.{index}"))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.on_remove_attachment_click(key, cx);
                })),
        )
        .into_any_element()
    }

    fn composer_footer(&self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let palette = self.dsh.palette;
        let lang = self.lang;
        let generating = self.chat.is_generating();
        let can_cancel = self.chat.can_cancel();
        let stopping = self.chat.is_cancelling();
        let mut row = div()
            .flex_row_dir(cx)
            .items_center()
            .w_full()
            .min_w_0()
            .gap(px(8.0));
        let attach_label = chat_attachments::attachment_label(lang, AttachmentLabel::AttachFiles);
        row = row.child(
            Button::outline("chat-attach", palette)
                .label(attach_label)
                .icon(IconKind::Paperclip)
                .size(ButtonSize::Sm)
                .disabled(!self.chat.can_attach())
                .accessibility_id("chat-attach")
                .on_click(cx.listener(Self::on_attach_click)),
        );
        if let Some(usage) = self.chat.usage() {
            let text = usage.label(lang);
            row = row.child(
                div()
                    .id("chat-usage")
                    .accessibility_id("chat-usage")
                    .aria_label(text.clone())
                    .child(Pill::new("chat-usage-pill", palette, text).icon(IconKind::Zap)),
            );
        }
        row = row.child(div().flex_1());
        if generating {
            row = row.child(
                Button::outline("chat-stop", palette)
                    .label(if stopping {
                        tr(lang, Msg::ChatStopping)
                    } else {
                        tr(lang, Msg::Stop)
                    })
                    .icon(IconKind::Stop)
                    .size(ButtonSize::Sm)
                    .disabled(!can_cancel)
                    .accessibility_id("chat-stop")
                    .on_click(cx.listener(Self::on_stop_click)),
            );
        }
        row.child(self.send_control(window, cx)).into_any_element()
    }

    fn send_control(&self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let palette = self.dsh.palette;
        let lang = self.lang;
        let sending = self.chat.is_sending();
        let generating = self.chat.is_generating();
        let enabled = self.chat.can_send();
        let label = if generating {
            tr(lang, Msg::ChatGenerating)
        } else if sending {
            tr(lang, Msg::ChatSending)
        } else {
            tr(lang, Msg::Send)
        };
        let focus = composer_focus(window, cx, "chat-send".to_owned());
        let focus_color = color(palette.state.business_primary);
        let mut button = div()
            .id("chat-send")
            .role(Role::Button)
            .accessibility_id("chat-send")
            .aria_label(label)
            .track_focus(&focus)
            .flex()
            .items_center()
            .justify_center()
            .flex_none()
            .size(px(SEND_BUTTON_SIZE))
            .rounded(px(999.0))
            .bg(color(palette.button.info_fill))
            .focus_visible(move |style| style.shadow(vec![focus_ring(focus_color)]))
            .child(
                Icon::new(IconKind::ArrowUp)
                    .size(16.0)
                    .color(color(palette.label.on_color)),
            );
        if enabled {
            button = button
                .tab_index(0)
                .cursor_pointer()
                .hover({
                    let hover = palette.button.info_hover;
                    move |style| style.bg(color(hover))
                })
                .on_click(cx.listener(Self::on_send_click))
                .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                    if matches!(event.keystroke.key.as_str(), "enter" | "space") {
                        this.start_send(cx);
                        cx.stop_propagation();
                    }
                }));
        } else {
            button = button.opacity(0.4);
        }
        button.into_any_element()
    }
}
