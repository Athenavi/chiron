//! Chat 消息气泡里的用户附件视图：图片缩略图、文本 / Markdown / JSON 真实内容预览。
//!
//! 内容全部来自真实附件元数据 + `GET .../attachments/{id}/content` 下载的真实字节，由
//! [`AppShell`] 的 `chat_attachment_previews` 缓存持有；没有附件时 Chat 气泡保持原样。
//! 图片在内容就绪前显示“加载中”，失败时提供重试；文本 / JSON 只在用户展开后按需下载。

use std::sync::Arc;

use chiron_client::MessageAttachment;
use gpui_kit::base::{LogicalStyledExt as _, StyledExt as _};
use gpui_kit::prelude::{
    FluentBuilder as _, InteractiveElement as _, StatefulInteractiveElement as _,
};
use gpui_kit::*;

use crate::chat::chat_attachments::{
    self, AttachmentContentPhase, AttachmentFailure, AttachmentLabel, attachment_label,
    attachment_size_label,
};
use crate::components::{Button, ButtonSize, CodeBlock, apply_type, color};
use crate::dsh_tokens::{DSH_RADIUS_LG, DSH_TYPE_SMALL, DSH_TYPE_SMALL_STRONG};
use crate::i18n::{Msg, tr};
use crate::icons::{Icon, IconKind};

use super::AppShell;

/// 历史图片附件缩略图高度。
const CHAT_ATTACHMENT_IMAGE_HEIGHT: f32 = 160.0;
/// 历史文本 / JSON 附件内容区最大高度。
const CHAT_ATTACHMENT_TEXT_MAX_HEIGHT: f32 = 220.0;

fn chat_image_format(media_type: &str) -> Option<ImageFormat> {
    match media_type {
        "image/png" => Some(ImageFormat::Png),
        "image/jpeg" => Some(ImageFormat::Jpeg),
        "image/webp" => Some(ImageFormat::Webp),
        "image/gif" => Some(ImageFormat::Gif),
        _ => None,
    }
}

impl AppShell {
    /// 用户消息里的附件列表；没有附件时不会调用（调用方只在 `attachments` 非空时渲染）。
    pub(super) fn chat_user_attachments(
        &self,
        message_index: usize,
        attachments: &[MessageAttachment],
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let rows = attachments
            .iter()
            .enumerate()
            .map(|(attachment_index, attachment)| {
                self.chat_history_attachment(message_index, attachment_index, attachment, cx)
            })
            .collect::<Vec<_>>();
        div()
            .id(format!("chat-user-attachments-{message_index}"))
            .accessibility_id(format!("chat.message.{message_index}.attachments"))
            .v_flex()
            .w_full()
            .min_w_0()
            .gap(px(6.0))
            .children(rows)
            .into_any_element()
    }

    fn chat_history_attachment(
        &self,
        message_index: usize,
        attachment_index: usize,
        attachment: &MessageAttachment,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let palette = self.dsh.palette;
        let lang = self.lang;
        let entry = self.chat_attachment_previews.entry(&attachment.id);
        let expanded = entry.is_some_and(|entry| entry.expanded);
        let phase = entry
            .map(|entry| entry.phase.clone())
            .unwrap_or(AttachmentContentPhase::Idle);
        let is_image = attachment.is_image();
        let type_label = if is_image {
            AttachmentLabel::ImageLabel
        } else if attachment.is_json() {
            AttachmentLabel::JsonLabel
        } else {
            AttachmentLabel::TextLabel
        };
        let icon = if is_image {
            IconKind::Image
        } else if attachment.is_json() {
            IconKind::FileText
        } else {
            IconKind::File
        };
        let id_prefix = format!("chat-history-attachment-{message_index}-{attachment_index}");

        let mut header = div()
            .flex_row_dir(cx)
            .items_center()
            .w_full()
            .min_w_0()
            .gap(px(8.0))
            .child(
                div().flex_none().child(
                    Icon::new(icon)
                        .size(16.0)
                        .color(color(palette.label.secondary)),
                ),
            )
            .child(
                div()
                    .v_flex()
                    .flex_1()
                    .min_w_0()
                    .gap(px(1.0))
                    .child(
                        apply_type(
                            div()
                                .min_w_0()
                                .truncate()
                                .text_color(color(palette.label.primary)),
                            DSH_TYPE_SMALL_STRONG,
                        )
                        .child(attachment.filename.clone()),
                    )
                    .child(
                        apply_type(
                            div()
                                .min_w_0()
                                .whitespace_normal()
                                .text_color(color(palette.label.tertiary)),
                            DSH_TYPE_SMALL,
                        )
                        .child(format!(
                            "{} · {}",
                            attachment_label(lang, type_label),
                            attachment_size_label(attachment.size as usize)
                        )),
                    ),
            );
        if !is_image {
            let toggle_label = attachment_label(
                lang,
                if expanded {
                    AttachmentLabel::HideContent
                } else {
                    AttachmentLabel::ShowContent
                },
            );
            let attachment_id = attachment.id.clone();
            header = header.child(
                Button::outline(format!("{id_prefix}-toggle"), palette)
                    .label(toggle_label)
                    .icon(if expanded {
                        IconKind::EyeOff
                    } else {
                        IconKind::Eye
                    })
                    .size(ButtonSize::Sm)
                    .accessibility_id(format!(
                        "chat.message.{message_index}.attachment.{attachment_index}.toggle"
                    ))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.on_toggle_history_attachment(attachment_id.clone(), cx);
                    })),
            );
        }

        let mut card = div()
            .id(id_prefix.clone())
            .accessibility_id(format!(
                "chat.message.{message_index}.attachment.{attachment_index}"
            ))
            .v_flex()
            .w_full()
            .min_w_0()
            .gap(px(6.0))
            .p(px(8.0))
            .rounded(px(DSH_RADIUS_LG))
            .border(px(0.5))
            .border_color(color(palette.border.l1))
            .bg(color(palette.bg.layer_2))
            .child(header);

        if is_image {
            let content = match phase {
                AttachmentContentPhase::Ready { data } => {
                    match chat_image_format(&attachment.media_type) {
                        Some(format) => div()
                            .w_full()
                            .min_w_0()
                            .rounded(px(DSH_RADIUS_LG))
                            .overflow_hidden()
                            .bg(color(palette.bg.input))
                            .child(
                                img(Arc::new(Image::from_bytes(format, data)))
                                    .w_full()
                                    .h(px(CHAT_ATTACHMENT_IMAGE_HEIGHT))
                                    .object_fit(ObjectFit::Contain),
                            )
                            .into_any_element(),
                        None => self.chat_attachment_failure(
                            format!("{id_prefix}-unsupported"),
                            attachment.id.clone(),
                            AttachmentFailure::Invalid,
                            false,
                            cx,
                        ),
                    }
                }
                AttachmentContentPhase::Failed(failure) => self.chat_attachment_failure(
                    format!("{id_prefix}-error"),
                    attachment.id.clone(),
                    failure,
                    true,
                    cx,
                ),
                AttachmentContentPhase::Idle | AttachmentContentPhase::Loading { .. } => {
                    self.chat_attachment_loading()
                }
            };
            card = card.child(content);
        } else if expanded {
            let content = match phase {
                AttachmentContentPhase::Ready { data } => {
                    let raw = String::from_utf8_lossy(&data).into_owned();
                    let (text, language) = if attachment.is_json() {
                        let pretty = serde_json::from_slice::<serde_json::Value>(&data)
                            .ok()
                            .and_then(|value| serde_json::to_string_pretty(&value).ok())
                            .unwrap_or(raw);
                        (pretty, "JSON")
                    } else if attachment.media_type == "text/markdown" {
                        (raw, "Markdown")
                    } else {
                        (raw, "Text")
                    };
                    div()
                        .w_full()
                        .min_w_0()
                        .child(
                            CodeBlock::new(format!("{id_prefix}-content"), palette, text)
                                .language(language)
                                .copy_label(tr(lang, Msg::Copy))
                                .max_height(CHAT_ATTACHMENT_TEXT_MAX_HEIGHT),
                        )
                        .into_any_element()
                }
                AttachmentContentPhase::Failed(failure) => self.chat_attachment_failure(
                    format!("{id_prefix}-error"),
                    attachment.id.clone(),
                    failure,
                    true,
                    cx,
                ),
                AttachmentContentPhase::Idle | AttachmentContentPhase::Loading { .. } => {
                    self.chat_attachment_loading()
                }
            };
            card = card.child(content);
        }
        card.into_any_element()
    }

    fn chat_attachment_loading(&self) -> AnyElement {
        let palette = self.dsh.palette;
        let lang = self.lang;
        div()
            .w_full()
            .min_w_0()
            .flex()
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
                        .whitespace_normal()
                        .text_color(color(palette.label.tertiary)),
                    DSH_TYPE_SMALL,
                )
                .child(chat_attachments::attachment_label(
                    lang,
                    AttachmentLabel::LoadingContent,
                )),
            )
            .into_any_element()
    }

    fn chat_attachment_failure(
        &self,
        id_suffix: String,
        attachment_id: String,
        failure: AttachmentFailure,
        retry: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let palette = self.dsh.palette;
        let lang = self.lang;
        let mut row = div()
            .id(id_suffix.clone())
            .accessibility_id(format!("{id_suffix}.error"))
            .flex_row_dir(cx)
            .items_center()
            .w_full()
            .min_w_0()
            .gap(px(6.0))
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
                .child(failure.label(lang)),
            );
        if retry {
            row = row.child(
                Button::outline(format!("{id_suffix}.retry"), palette)
                    .label(chat_attachments::attachment_label(
                        lang,
                        AttachmentLabel::Retry,
                    ))
                    .icon(IconKind::Refresh)
                    .size(ButtonSize::Sm)
                    .accessibility_id(format!("{id_suffix}.retry"))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.on_retry_history_attachment(attachment_id.clone(), cx);
                    })),
            );
        }
        row.into_any_element()
    }
}
