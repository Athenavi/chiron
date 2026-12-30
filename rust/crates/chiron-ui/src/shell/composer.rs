//! Chat Composer：R20 浮动卡、真实 Textarea 与底部发送/停止工具行。

use gpui_kit::base::LogicalStyledExt as _;
use gpui_kit::prelude::{InteractiveElement as _, StatefulInteractiveElement as _};
use gpui_kit::*;

use crate::components::{Button, ButtonSize, Composer, Pill, apply_type, color, focus_ring};
use crate::dsh_tokens::{DSH_RADIUS_PANEL, DSH_TYPE_SMALL};
use crate::i18n::{Msg, tr};
use crate::icons::{Icon, IconKind};

use super::AppShell;

const SEND_BUTTON_SIZE: f32 = 32.0;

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
            .child(
                Composer::new("chat-input", palette, &input)
                    .disabled(sending)
                    .aria_label(placeholder)
                    .accessibility_id("chat-input")
                    .footer(footer),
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
