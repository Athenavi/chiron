//! AppFrame 的 Header、Sidebar 与账号区。
//!
//! 侧栏默认 280px，可折叠为 56px rail（`<1024` 自动折叠）。会话列表从
//! Chat 页迁入侧栏，仍复用 [`super::AppShell`] 的 `ChatState` 选择、新建与
//! 消息加载流程；16 个页面入口保持全部可访问。

use gpui_kit::base::{LogicalStyledExt as _, StyledExt as _};
use gpui_kit::prelude::{
    FluentBuilder as _, InteractiveElement as _, StatefulInteractiveElement as _,
};
use gpui_kit::*;

use crate::chat::{ChatPhase, format_session_time, user_display_name};
use crate::components::{
    Button, ButtonSize, IconButton, InputField, apply_type, color, focus_ring,
};
use crate::dsh_tokens::{
    DSH_HAIRLINE_WIDTH, DSH_HEADER_MIN_HEIGHT, DSH_HEADER_PADDING_END, DSH_HEADER_PADDING_START,
    DSH_RADIUS_MD, DSH_RADIUS_SM, DSH_TYPE_CONTROL, DSH_TYPE_CONTROL_STRONG, DSH_TYPE_MICRO,
    DSH_TYPE_SMALL, DSH_TYPE_SMALL_STRONG,
};
use crate::i18n::{Msg, tr};
use crate::icons::{Icon, IconKind};

use super::layout::{NAV_GROUPS, nav_icon, sidebar_width};
use super::{AppShell, SessionRenameInput, session_time, session_title};

fn sidebar_focus(window: &mut Window, cx: &mut App, key: String) -> FocusHandle {
    crate::components::keyed_focus_handle(
        window,
        cx,
        ElementId::Name(format!("__chiron_shell_focus:{key}").into()),
    )
}

impl AppShell {
    /// Header：约 76px，展示当前页面或当前会话标题，保留命令面板与主题操作。
    pub(super) fn header(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = self.dsh.palette;
        let lang = self.lang;
        let title = self.header_title();
        let subtitle = self.header_subtitle();
        let theme_icon = if self.dsh.is_dark() {
            IconKind::Sun
        } else {
            IconKind::Moon
        };
        let theme_label = format!(
            "{}: {}",
            tr(lang, Msg::ThemeLabel),
            self.theme.name.display_name()
        );
        div()
            .id("shell-header")
            .accessibility_id("shell-header")
            .flex_row_dir(cx)
            .items_center()
            .justify_between()
            .flex_none()
            .w_full()
            .h(px(DSH_HEADER_MIN_HEIGHT))
            .pl(px(DSH_HEADER_PADDING_START))
            .pr(px(DSH_HEADER_PADDING_END))
            .gap(px(16.0))
            .bg(color(palette.bg.base))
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
                            DSH_TYPE_CONTROL_STRONG,
                        )
                        .child(title),
                    )
                    .when_some(subtitle, |this, subtitle| {
                        this.child(
                            apply_type(
                                div()
                                    .min_w_0()
                                    .truncate()
                                    .text_color(color(palette.label.tertiary)),
                                DSH_TYPE_SMALL,
                            )
                            .child(subtitle),
                        )
                    }),
            )
            .child(
                div()
                    .flex_row_dir(cx)
                    .items_center()
                    .flex_none()
                    .gap(px(6.0))
                    .child(
                        Button::ghost("open-command-palette", palette)
                            .label(tr(lang, Msg::CommandPalette))
                            .icon(IconKind::Search)
                            .size(ButtonSize::Sm)
                            .aria_label(tr(lang, Msg::CommandPalette))
                            .accessibility_id("open-command-palette")
                            .on_click(cx.listener(Self::on_open_palette_click)),
                    )
                    .child(
                        div()
                            .h(px(20.0))
                            .px(px(6.0))
                            .flex()
                            .items_center()
                            .rounded(px(DSH_RADIUS_SM))
                            .bg(color(palette.bg.layer_2))
                            .text_color(color(palette.label.tertiary))
                            .child(apply_type(div(), DSH_TYPE_MICRO).child("Ctrl K")),
                    )
                    .child(
                        IconButton::new("header-toggle-theme", palette, theme_icon, theme_label)
                            .size(ButtonSize::Sm)
                            .accessibility_id("toggle-theme")
                            .on_click(cx.listener(|this, _, _, cx| {
                                let next = this.next_theme();
                                this.request_theme_preference(next, cx);
                                cx.notify();
                            })),
                    ),
            )
    }

    fn header_title(&self) -> String {
        if self.active == Msg::NavChat
            && let Some(session) = self.chat.selected_session()
        {
            return session_title(session);
        }
        tr(self.lang, self.active).to_owned()
    }

    fn header_subtitle(&self) -> Option<String> {
        match self.active {
            Msg::NavChat => self
                .chat
                .selected_session()
                .and_then(session_time)
                .or_else(|| match self.chat.phase() {
                    ChatPhase::Loading => Some(tr(self.lang, Msg::ChatLoadingSessions).to_owned()),
                    _ => None,
                }),
            Msg::NavHome => Some(tr(self.lang, Msg::HomeOverview).to_owned()),
            _ => None,
        }
    }

    /// 三栏 AppFrame 的左侧栏；宽度与折叠由 [`super::layout`] 的纯函数决定。
    pub(super) fn sidebar(&self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = self.dsh.palette;
        let collapsed = self.sidebar_collapsed();
        let width = sidebar_width(collapsed);
        div()
            .id("shell-sidebar")
            .accessibility_id("shell-sidebar")
            .v_flex()
            .flex_none()
            .h_full()
            .w(px(width))
            .bg(color(palette.bg.sidebar))
            .border_e(px(DSH_HAIRLINE_WIDTH), cx)
            .border_color(color(palette.border.l3))
            .when(collapsed, |this| this.px(px(10.0)).py(px(18.0)))
            .when(!collapsed, |this| this.px(px(8.0)).py(px(6.0)))
            .child(self.brand_row(collapsed, cx))
            .child(self.new_session_button(collapsed, cx))
            .child(self.navigation_region(window, collapsed, cx))
            .child(self.sidebar_footer(collapsed, cx))
    }

    fn brand_row(&self, collapsed: bool, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = self.dsh.palette;
        let lang = self.lang;
        let toggle_icon = if collapsed {
            IconKind::PanelLeft
        } else {
            IconKind::PanelLeftClose
        };
        let toggle_label = if collapsed {
            tr(lang, Msg::SidebarExpand)
        } else {
            tr(lang, Msg::SidebarCollapse)
        };
        div()
            .id("sidebar-brand-row")
            .flex_row_dir(cx)
            .items_center()
            .flex_none()
            .w_full()
            .gap(px(8.0))
            .when(collapsed, |this| {
                this.h(px(36.0)).justify_center().child(
                    IconButton::new("sidebar-toggle", palette, toggle_icon, toggle_label)
                        .size(ButtonSize::Sm)
                        .accessibility_id("sidebar-toggle")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.toggle_sidebar();
                            cx.notify();
                        })),
                )
            })
            .when(!collapsed, |this| {
                this.h(px(60.0))
                    .pl(px(8.0))
                    .child(
                        div()
                            .size(px(28.0))
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded(px(DSH_RADIUS_MD))
                            .bg(color(palette.button.primary_fill))
                            .text_color(color(palette.label.primary_foreground))
                            .child(apply_type(div(), DSH_TYPE_CONTROL_STRONG).child("C")),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_color(color(palette.label.primary))
                            .child(
                                apply_type(div(), DSH_TYPE_CONTROL_STRONG)
                                    .child(tr(lang, Msg::AppName)),
                            ),
                    )
                    .child(
                        IconButton::new("sidebar-toggle", palette, toggle_icon, toggle_label)
                            .size(ButtonSize::Sm)
                            .accessibility_id("sidebar-toggle")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.toggle_sidebar();
                                cx.notify();
                            })),
                    )
            })
    }

    fn new_session_button(&self, collapsed: bool, cx: &mut Context<Self>) -> AnyElement {
        let palette = self.dsh.palette;
        let lang = self.lang;
        let creating = self.chat.is_creating();
        let busy = self.chat.is_session_operation_active();
        let enabled = *self.chat.phase() == ChatPhase::Ready && !creating && !busy;
        let label = if creating {
            tr(lang, Msg::ChatCreating)
        } else {
            tr(lang, Msg::NewSession)
        };
        let button: AnyElement = if collapsed {
            IconButton::new("chat-new-session", palette, IconKind::Plus, label)
                .variant(crate::components::ButtonVariant::Primary)
                .size(ButtonSize::Md)
                .disabled(!enabled)
                .accessibility_id("chat-new-session")
                .on_click(cx.listener(Self::on_new_session_click))
                .into_any_element()
        } else {
            Button::primary("chat-new-session", palette)
                .label(label)
                .icon(IconKind::Plus)
                .size(ButtonSize::Md)
                .disabled(!enabled)
                .accessibility_id("chat-new-session")
                .on_click(cx.listener(Self::on_new_session_click))
                .into_any_element()
        };
        div()
            .w_full()
            .flex_none()
            .when(collapsed, |this| {
                this.flex().flex_row_dir(cx).justify_center().mb(px(12.0))
            })
            .when(!collapsed, |this| this.mt(px(6.0)).mb(px(6.0)))
            .child(button)
            .into_any_element()
    }

    fn navigation_region(
        &self,
        window: &mut Window,
        collapsed: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let mut region = div()
            .id("sidebar-scroll")
            .flex_1()
            .min_h_0()
            .w_full()
            .overflow_y_scroll();
        if collapsed {
            region = region
                .v_flex()
                .items_center()
                .gap(px(12.0))
                .child(self.navigation(window, true, cx));
        } else {
            region = region
                .v_flex()
                .gap(px(4.0))
                .child(self.sidebar_sessions(window, cx))
                .child(self.navigation(window, false, cx));
        }
        region
    }

    fn sidebar_sessions(&self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let palette = self.dsh.palette;
        let lang = self.lang;
        let body: AnyElement = match self.chat.phase() {
            ChatPhase::Static | ChatPhase::Failed(_) => div().into_any_element(),
            ChatPhase::Loading => self
                .sidebar_message("chat-sessions-loading", tr(lang, Msg::ChatLoadingSessions))
                .into_any_element(),
            ChatPhase::Ready => {
                if self.chat.sessions().is_empty() {
                    self.sidebar_message("chat-sessions-empty", tr(lang, Msg::ChatEmptySessions))
                        .into_any_element()
                } else {
                    let rows = self
                        .chat
                        .sessions()
                        .iter()
                        .enumerate()
                        .map(|(index, session)| {
                            let selected = self.chat.selected_id() == Some(session.id.as_str());
                            self.session_row(window, index, session, selected, cx)
                                .into_any_element()
                        })
                        .collect::<Vec<_>>();
                    div()
                        .id("chat-session-list")
                        .role(Role::List)
                        .accessibility_id("chat-session-list")
                        .aria_label(tr(lang, Msg::ChatSessions))
                        .v_flex()
                        .w_full()
                        .min_w_0()
                        .flex_none()
                        .max_h(px(172.0))
                        .gap(px(1.0))
                        .overflow_y_scroll()
                        .children(rows)
                        .into_any_element()
                }
            }
        };
        div()
            .v_flex()
            .w_full()
            .min_w_0()
            .flex_none()
            .gap(px(2.0))
            .child(
                div()
                    .flex_row_dir(cx)
                    .items_center()
                    .flex_none()
                    .w_full()
                    .pt(px(2.0))
                    .pb(px(2.0))
                    .pl(px(12.0))
                    .pr(px(12.0))
                    .child(
                        apply_type(
                            div()
                                .min_w_0()
                                .truncate()
                                .text_color(color(palette.label.tertiary)),
                            DSH_TYPE_SMALL_STRONG,
                        )
                        .child(tr(lang, Msg::ChatSessions)),
                    ),
            )
            .child(body)
            .into_any_element()
    }

    fn sidebar_message(&self, id: &'static str, text: &'static str) -> impl IntoElement {
        let palette = self.dsh.palette;
        div()
            .id(id)
            .accessibility_id(id)
            .w_full()
            .min_w_0()
            .px(px(12.0))
            .py(px(6.0))
            .whitespace_normal()
            .text_color(color(palette.label.tertiary))
            .child(apply_type(div(), DSH_TYPE_SMALL).child(text))
    }

    fn session_row(
        &self,
        window: &mut Window,
        index: usize,
        session: &chiron_client::SessionSummary,
        selected: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let palette = self.dsh.palette;
        let lang = self.lang;
        let id = session.id.clone();

        if self.chat.renaming_session_id() == Some(id.as_str())
            && let Some(input) = self
                .session_rename_input
                .as_ref()
                .filter(|input| input.session_id == id)
        {
            return self.session_rename_row(index, session, selected, input, cx);
        }
        if self.chat.deleting_session_id() == Some(id.as_str()) {
            return self.session_delete_row(index, session, selected, cx);
        }

        let click_id = id.clone();
        let title = session_title(session);
        let time = format_session_time(session.updated_at)
            .or_else(|| format_session_time(session.created_at));
        let focus = sidebar_focus(window, cx, format!("session:{id}"));
        let hover = if selected {
            palette.bg.sidebar_nav_active
        } else {
            palette.interactive.hover
        };
        let focus_color = color(palette.state.business_primary);
        let actions_visible = self.chat.can_rename_session(&id);
        let can_delete = self.chat.can_delete_session(&id);
        let delete_label = if self.chat.is_delete_blocked_for_session(&id) {
            format!("{}: {}", tr(lang, Msg::ChatSessionDeleteBlocked), title)
        } else {
            format!("{}: {}", tr(lang, Msg::ChatSessionDelete), title)
        };
        let rename_label = format!("{}: {}", tr(lang, Msg::ChatSessionRename), title);
        let rename_click_id = id.clone();
        let delete_click_id = id.clone();
        div()
            .id(("chat-session", index))
            .role(Role::ListItem)
            .tab_index(0)
            .accessibility_id(format!("chat.session.{index}"))
            .aria_label(title.clone())
            .aria_selected(selected)
            .track_focus(&focus)
            .v_flex()
            .w_full()
            .min_w_0()
            .flex_none()
            .gap(px(1.0))
            .px(px(12.0))
            .py(px(6.0))
            .rounded(px(DSH_RADIUS_MD))
            .when(selected, |this| {
                this.bg(color(palette.bg.sidebar_nav_active))
            })
            .cursor_pointer()
            .hover(move |style| style.bg(color(hover)))
            .focus_visible(move |style| style.shadow(vec![focus_ring(focus_color)]))
            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                this.open_chat_session(&click_id, cx);
            }))
            .on_key_down(cx.listener(move |this, event: &KeyDownEvent, _, cx| {
                if matches!(event.keystroke.key.as_str(), "enter" | "space") {
                    this.open_chat_session(&id, cx);
                    cx.stop_propagation();
                }
            }))
            .child(
                div()
                    .flex_row_dir(cx)
                    .items_center()
                    .w_full()
                    .min_w_0()
                    .gap(px(4.0))
                    .child(
                        div()
                            .v_flex()
                            .flex_1()
                            .min_w_0()
                            .gap(px(1.0))
                            .child(
                                apply_type(
                                    div().min_w_0().w_full().truncate().text_color(color(
                                        if selected {
                                            palette.label.primary
                                        } else {
                                            palette.label.secondary
                                        },
                                    )),
                                    DSH_TYPE_CONTROL,
                                )
                                .child(title),
                            )
                            .when_some(time, |this, time| {
                                this.child(
                                    apply_type(
                                        div()
                                            .min_w_0()
                                            .truncate()
                                            .text_color(color(palette.label.tertiary)),
                                        DSH_TYPE_MICRO,
                                    )
                                    .child(time),
                                )
                            }),
                    )
                    .when(actions_visible, |this| {
                        this.child(
                            div()
                                .id(format!("chat-session-actions-{index}"))
                                .flex_row_dir(cx)
                                .items_center()
                                .flex_none()
                                .gap(px(0.0))
                                // 图标按钮独立响应 Enter/Space，不让按键冒泡成整行选择。
                                .on_key_down(cx.listener(|_this, _: &KeyDownEvent, _, cx| {
                                    cx.stop_propagation()
                                }))
                                .child(
                                    IconButton::new(
                                        format!("chat-session-rename-action-{index}"),
                                        palette,
                                        IconKind::Pen,
                                        rename_label,
                                    )
                                    .size(ButtonSize::Sm)
                                    .accessibility_id(format!("session-rename.{index}"))
                                    .on_click(cx.listener(
                                        move |this, _, window, cx| {
                                            cx.stop_propagation();
                                            this.open_session_rename(
                                                rename_click_id.clone(),
                                                window,
                                                cx,
                                            );
                                        },
                                    )),
                                )
                                .child(
                                    IconButton::new(
                                        format!("chat-session-delete-action-{index}"),
                                        palette,
                                        IconKind::Trash,
                                        delete_label,
                                    )
                                    .size(ButtonSize::Sm)
                                    .disabled(!can_delete)
                                    .accessibility_id(format!("session-delete.{index}"))
                                    .on_click(cx.listener(
                                        move |this, _, _, cx| {
                                            cx.stop_propagation();
                                            this.open_session_delete(delete_click_id.clone(), cx);
                                        },
                                    )),
                                ),
                        )
                    }),
            )
            .into_any_element()
    }

    /// 侧栏行内重命名：真实 InputField + 保存/取消，错误留在本行且不清空草稿。
    fn session_rename_row(
        &self,
        index: usize,
        session: &chiron_client::SessionSummary,
        selected: bool,
        input: &SessionRenameInput,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let palette = self.dsh.palette;
        let lang = self.lang;
        let submitting = self.chat.is_rename_submitting();
        let error = self.chat.rename_error();
        let save_label = if submitting {
            tr(lang, Msg::ChatSessionSaving)
        } else {
            tr(lang, Msg::Save)
        };
        let background = if selected {
            palette.bg.sidebar_nav_active
        } else {
            palette.bg.layer_2
        };
        div()
            .id(("chat-session-rename", index))
            .role(Role::ListItem)
            .accessibility_id(format!("chat.session.{}.rename", session.id))
            .v_flex()
            .w_full()
            .min_w_0()
            .flex_none()
            .gap(px(4.0))
            .rounded(px(DSH_RADIUS_MD))
            .bg(color(background))
            .px(px(12.0))
            .py(px(6.0))
            .child(
                InputField::new(&input.state, palette)
                    .aria_label(tr(lang, Msg::ChatSessionRename))
                    .accessibility_id(format!("session-rename-input.{index}"))
                    .disabled(submitting),
            )
            .when_some(error, |this, error| {
                this.child(
                    apply_type(
                        div()
                            .id(format!("chat-session-rename-error-{index}"))
                            .min_w_0()
                            .w_full()
                            .whitespace_normal()
                            .text_color(color(palette.accessible.error)),
                        DSH_TYPE_MICRO,
                    )
                    .accessibility_id(format!("session-rename-error.{index}"))
                    .child(tr(lang, error.message())),
                )
            })
            .child(
                div()
                    .flex_row_dir(cx)
                    .items_center()
                    .justify_end()
                    .w_full()
                    .min_w_0()
                    .gap(px(4.0))
                    .child(
                        Button::primary(format!("chat-session-rename-save-{index}"), palette)
                            .label(save_label)
                            .size(ButtonSize::Sm)
                            .disabled(submitting)
                            .accessibility_id(format!("session-rename-save.{index}"))
                            .on_click(cx.listener(|this, _, _, cx| {
                                cx.stop_propagation();
                                this.submit_session_rename(cx);
                            })),
                    )
                    .child(
                        Button::ghost(format!("chat-session-rename-cancel-{index}"), palette)
                            .label(tr(lang, Msg::Cancel))
                            .size(ButtonSize::Sm)
                            .disabled(submitting)
                            .accessibility_id(format!("session-rename-cancel.{index}"))
                            .on_click(cx.listener(|this, _, _, cx| {
                                cx.stop_propagation();
                                this.cancel_session_operation(cx);
                            })),
                    ),
            )
            .into_any_element()
    }

    /// 删除确认行：先确认，再调用真实 DELETE；失败保留确认态与本地化错误。
    fn session_delete_row(
        &self,
        index: usize,
        session: &chiron_client::SessionSummary,
        selected: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let palette = self.dsh.palette;
        let lang = self.lang;
        let submitting = self.chat.is_delete_submitting();
        let error = self.chat.delete_error();
        let title = session_title(session);
        let button_label = if submitting {
            tr(lang, Msg::ChatSessionDeleting)
        } else {
            tr(lang, Msg::Delete)
        };
        let background = if selected {
            palette.bg.sidebar_nav_active
        } else {
            palette.bg.layer_2
        };
        div()
            .id(("chat-session-delete", index))
            .role(Role::ListItem)
            .accessibility_id(format!("chat.session.{}.delete", session.id))
            .v_flex()
            .w_full()
            .min_w_0()
            .flex_none()
            .gap(px(4.0))
            .rounded(px(DSH_RADIUS_MD))
            .bg(color(background))
            .px(px(12.0))
            .py(px(6.0))
            .child(
                apply_type(
                    div()
                        .w_full()
                        .min_w_0()
                        .truncate()
                        .text_color(color(palette.label.secondary)),
                    DSH_TYPE_SMALL,
                )
                .child(title),
            )
            .child(
                apply_type(
                    div()
                        .w_full()
                        .min_w_0()
                        .whitespace_normal()
                        .text_color(color(palette.label.primary)),
                    DSH_TYPE_SMALL_STRONG,
                )
                .child(tr(lang, Msg::ChatSessionDeleteConfirm)),
            )
            .child(
                apply_type(
                    div()
                        .w_full()
                        .min_w_0()
                        .whitespace_normal()
                        .text_color(color(palette.label.tertiary)),
                    DSH_TYPE_MICRO,
                )
                .child(tr(lang, Msg::ChatSessionDeleteDetail)),
            )
            .when_some(error, |this, error| {
                this.child(
                    apply_type(
                        div()
                            .id(format!("chat-session-delete-error-{index}"))
                            .min_w_0()
                            .w_full()
                            .whitespace_normal()
                            .text_color(color(palette.accessible.error)),
                        DSH_TYPE_MICRO,
                    )
                    .accessibility_id(format!("session-delete-error.{index}"))
                    .child(tr(lang, error.message())),
                )
            })
            .child(
                div()
                    .flex_row_dir(cx)
                    .items_center()
                    .justify_end()
                    .w_full()
                    .min_w_0()
                    .gap(px(4.0))
                    .child(
                        Button::danger(format!("chat-session-delete-confirm-{index}"), palette)
                            .label(button_label)
                            .size(ButtonSize::Sm)
                            .disabled(submitting)
                            .accessibility_id(format!("session-delete-confirm.{index}"))
                            .on_click(cx.listener(|this, _, _, cx| {
                                cx.stop_propagation();
                                this.submit_session_delete(cx);
                            })),
                    )
                    .child(
                        Button::ghost(format!("chat-session-delete-cancel-{index}"), palette)
                            .label(tr(lang, Msg::Cancel))
                            .size(ButtonSize::Sm)
                            .disabled(submitting)
                            .accessibility_id(format!("session-delete-cancel.{index}"))
                            .on_click(cx.listener(|this, _, _, cx| {
                                cx.stop_propagation();
                                this.cancel_session_operation(cx);
                            })),
                    ),
            )
            .into_any_element()
    }

    fn navigation(&self, window: &mut Window, rail: bool, cx: &mut Context<Self>) -> AnyElement {
        let mut region = div().v_flex().w_full().min_w_0().gap(px(2.0));
        for (group_index, group) in NAV_GROUPS.iter().enumerate() {
            let group_collapsed = self.is_nav_group_collapsed(group_index);
            if rail {
                let items = group
                    .items
                    .iter()
                    .map(|msg| self.nav_item(window, *msg, true, cx).into_any_element())
                    .collect::<Vec<_>>();
                region = region.child(
                    div()
                        .v_flex()
                        .items_center()
                        .flex_none()
                        .gap(px(2.0))
                        .children(items),
                );
            } else {
                let palette = self.dsh.palette;
                let lang = self.lang;
                let group_label = format!(
                    "{}: {}",
                    tr(lang, group.title),
                    if group_collapsed {
                        tr(lang, Msg::SidebarExpand)
                    } else {
                        tr(lang, Msg::SidebarCollapse)
                    }
                );
                let toggle_icon = if group_collapsed {
                    IconKind::ChevronRight
                } else {
                    IconKind::ChevronDown
                };
                let header = div()
                    .flex_row_dir(cx)
                    .items_center()
                    .w_full()
                    .min_w_0()
                    .gap(px(2.0))
                    .pt(px(4.0))
                    .child(
                        IconButton::new(
                            format!("nav-group-toggle.{}", group.title.key()),
                            palette,
                            toggle_icon,
                            group_label,
                        )
                        .size(ButtonSize::Sm)
                        .accessibility_id(format!("nav.group.{}", group.title.key()))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.toggle_nav_group(group_index);
                            cx.notify();
                        })),
                    )
                    .child(
                        apply_type(
                            div()
                                .min_w_0()
                                .truncate()
                                .text_color(color(palette.label.tertiary)),
                            DSH_TYPE_MICRO,
                        )
                        .child(tr(lang, group.title)),
                    );
                let items = group
                    .items
                    .iter()
                    .map(|msg| self.nav_item(window, *msg, false, cx).into_any_element())
                    .collect::<Vec<_>>();
                region = region.child(
                    div()
                        .v_flex()
                        .w_full()
                        .min_w_0()
                        .flex_none()
                        .gap(px(1.0))
                        .child(header)
                        .when(!group_collapsed, |this| {
                            this.child(
                                div()
                                    .v_flex()
                                    .w_full()
                                    .min_w_0()
                                    .gap(px(1.0))
                                    .children(items),
                            )
                        }),
                );
            }
        }
        region.into_any_element()
    }

    fn nav_item(
        &self,
        window: &mut Window,
        msg: Msg,
        rail: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let palette = self.dsh.palette;
        let lang = self.lang;
        let is_active = self.active == msg;
        let index = super::NAV_ITEMS
            .iter()
            .position(|item| *item == msg)
            .unwrap_or(0);
        let focus = sidebar_focus(window, cx, format!("nav:{}", msg.key()));
        let foreground = if is_active {
            palette.label.primary
        } else {
            palette.label.secondary
        };
        let icon_foreground = if is_active {
            palette.label.primary
        } else {
            palette.label.secondary
        };
        let hover = if is_active {
            palette.bg.sidebar_nav_active
        } else {
            palette.interactive.hover
        };
        let hover_fg = palette.label.primary;
        let focus_color = color(palette.state.business_primary);
        let text_style = if is_active {
            DSH_TYPE_CONTROL_STRONG
        } else {
            DSH_TYPE_CONTROL
        };
        let unread_badge = if msg == Msg::NavNotifications {
            self.pages
                .notifications
                .as_ref()
                .and_then(|slot| slot.entity.read(cx).unread_badge_label())
        } else {
            None
        };
        let aria_label = match unread_badge.as_deref() {
            Some(badge) => format!("{} ({badge})", tr(lang, msg)),
            None => tr(lang, msg).to_owned(),
        };
        apply_type(div(), text_style)
            .id(("nav-item", index))
            .role(Role::Button)
            .tab_index(0)
            .accessibility_id(msg.key())
            .aria_label(aria_label)
            .aria_selected(is_active)
            .track_focus(&focus)
            .flex_row_dir(cx)
            .items_center()
            .gap(px(6.0))
            .flex_none()
            .h(px(if rail { 36.0 } else { 32.0 }))
            .rounded(px(DSH_RADIUS_MD))
            .text_color(color(foreground))
            .cursor_pointer()
            .when(is_active, |this| {
                this.bg(color(palette.bg.sidebar_nav_active))
            })
            .when(rail, |this| this.w(px(36.0)).justify_center())
            .when(!rail, |this| this.w_full().min_w_0().px(px(12.0)))
            .hover(move |style| style.bg(color(hover)).text_color(color(hover_fg)))
            .focus_visible(move |style| style.shadow(vec![focus_ring(focus_color)]))
            .child(
                Icon::new(nav_icon(msg))
                    .size(16.0)
                    .color(color(icon_foreground)),
            )
            .when(!rail, move |this| {
                let this = this.child(div().min_w_0().flex_1().truncate().child(tr(lang, msg)));
                if let Some(badge) = unread_badge {
                    this.child(
                        div()
                            .flex_none()
                            .h(px(18.0))
                            .px(px(6.0))
                            .flex()
                            .items_center()
                            .rounded(px(999.0))
                            .bg(color(palette.bg.layer_3))
                            .text_color(color(palette.label.secondary))
                            .child(apply_type(div(), DSH_TYPE_SMALL).child(badge)),
                    )
                } else {
                    this
                }
            })
            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                this.select(msg);
                this.close_palette();
                cx.notify();
            }))
            .on_key_down(cx.listener(move |this, event: &KeyDownEvent, _, cx| {
                if matches!(event.keystroke.key.as_str(), "enter" | "space") {
                    this.select(msg);
                    this.close_palette();
                    cx.notify();
                    cx.stop_propagation();
                }
            }))
    }

    fn sidebar_footer(&self, collapsed: bool, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = self.dsh.palette;
        let lang = self.lang;
        let theme_icon = if self.dsh.is_dark() {
            IconKind::Sun
        } else {
            IconKind::Moon
        };
        let theme_label = format!(
            "{}: {}",
            tr(lang, Msg::ThemeLabel),
            self.theme.name.display_name()
        );
        let language_label = format!("{}: {}", tr(lang, Msg::LanguageLabel), lang.display_name());

        let account: AnyElement =
            if let Some(user) = self.auth_user.as_ref().or_else(|| self.chat.user()) {
                let name = user_display_name(user);
                let identity = if name.is_empty() {
                    "—".to_owned()
                } else {
                    name
                };
                let role = user.role.trim();
                let secondary = if role.is_empty() {
                    user.email.trim().to_owned()
                } else {
                    role.to_owned()
                };
                let avatar = div()
                    .size(px(32.0))
                    .flex()
                    .flex_none()
                    .items_center()
                    .justify_center()
                    .rounded(px(DSH_RADIUS_MD))
                    .bg(color(palette.bg.layer_3))
                    .child(
                        Icon::new(IconKind::User)
                            .size(16.0)
                            .color(color(palette.label.secondary)),
                    );
                if collapsed {
                    div()
                        .id("chat-account")
                        .accessibility_id("chat-account")
                        .aria_label(identity)
                        .child(avatar)
                        .into_any_element()
                } else {
                    div()
                        .id("chat-account")
                        .accessibility_id("chat-account")
                        .aria_label(identity.clone())
                        .flex_row_dir(cx)
                        .items_center()
                        .w_full()
                        .min_w_0()
                        .gap(px(8.0))
                        .child(avatar)
                        .child(
                            div()
                                .v_flex()
                                .flex_1()
                                .min_w_0()
                                .gap(px(0.0))
                                .child(
                                    apply_type(
                                        div()
                                            .min_w_0()
                                            .truncate()
                                            .text_color(color(palette.label.primary)),
                                        DSH_TYPE_SMALL_STRONG,
                                    )
                                    .child(tr(lang, Msg::ChatAccount)),
                                )
                                .when(!secondary.is_empty(), |this| {
                                    this.child(
                                        apply_type(
                                            div()
                                                .min_w_0()
                                                .truncate()
                                                .text_color(color(palette.label.tertiary)),
                                            DSH_TYPE_MICRO,
                                        )
                                        .child(secondary.clone()),
                                    )
                                })
                                .child(
                                    apply_type(
                                        div()
                                            .min_w_0()
                                            .truncate()
                                            .text_color(color(palette.label.secondary)),
                                        DSH_TYPE_SMALL,
                                    )
                                    .child(identity),
                                ),
                        )
                        .into_any_element()
                }
            } else if collapsed {
                div()
                    .id("chat-account")
                    .accessibility_id("chat-account")
                    .aria_label(tr(lang, Msg::AppName))
                    .size(px(32.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(px(DSH_RADIUS_MD))
                    .bg(color(palette.bg.layer_3))
                    .child(
                        Icon::new(IconKind::User)
                            .size(16.0)
                            .color(color(palette.label.tertiary)),
                    )
                    .into_any_element()
            } else {
                div()
                    .id("chat-account")
                    .accessibility_id("chat-account")
                    .aria_label(tr(lang, Msg::AppName))
                    .flex_row_dir(cx)
                    .items_center()
                    .w_full()
                    .min_w_0()
                    .gap(px(8.0))
                    .child(
                        div()
                            .size(px(32.0))
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded(px(DSH_RADIUS_MD))
                            .bg(color(palette.bg.layer_3))
                            .child(
                                Icon::new(IconKind::User)
                                    .size(16.0)
                                    .color(color(palette.label.tertiary)),
                            ),
                    )
                    .child(
                        apply_type(
                            div()
                                .min_w_0()
                                .truncate()
                                .text_color(color(palette.label.secondary)),
                            DSH_TYPE_SMALL_STRONG,
                        )
                        .child(tr(lang, Msg::AppName)),
                    )
                    .into_any_element()
            };

        let controls: AnyElement = if collapsed {
            div()
                .v_flex()
                .items_center()
                .gap(px(6.0))
                .child(
                    IconButton::new("sidebar-toggle-theme", palette, theme_icon, theme_label)
                        .size(ButtonSize::Sm)
                        .accessibility_id("sidebar-toggle-theme")
                        .on_click(cx.listener(|this, _, _, cx| {
                            let next = this.next_theme();
                            this.request_theme_preference(next, cx);
                            cx.notify();
                        })),
                )
                .child(
                    IconButton::new(
                        "sidebar-cycle-language",
                        palette,
                        IconKind::Globe,
                        language_label,
                    )
                    .size(ButtonSize::Sm)
                    .accessibility_id("sidebar-cycle-language")
                    .on_click(cx.listener(|this, _, _, cx| {
                        let next = this.next_language();
                        this.request_language_preference(next, cx);
                        cx.notify();
                    })),
                )
                .into_any_element()
        } else {
            div()
                .flex_row_dir(cx)
                .items_center()
                .w_full()
                .min_w_0()
                .gap(px(2.0))
                .child(
                    Button::ghost("sidebar-toggle-theme", palette)
                        .label(self.theme.name.display_name())
                        .icon(theme_icon)
                        .size(ButtonSize::Sm)
                        .aria_label(theme_label)
                        .accessibility_id("sidebar-toggle-theme")
                        .on_click(cx.listener(|this, _, _, cx| {
                            let next = this.next_theme();
                            this.request_theme_preference(next, cx);
                            cx.notify();
                        })),
                )
                .child(
                    Button::ghost("sidebar-cycle-language", palette)
                        .label(lang.tag())
                        .icon(IconKind::Globe)
                        .size(ButtonSize::Sm)
                        .aria_label(language_label)
                        .accessibility_id("sidebar-cycle-language")
                        .on_click(cx.listener(|this, _, _, cx| {
                            let next = this.next_language();
                            this.request_language_preference(next, cx);
                            cx.notify();
                        })),
                )
                .into_any_element()
        };

        div()
            .v_flex()
            .w_full()
            .min_w_0()
            .flex_none()
            .gap(px(6.0))
            .pt(px(6.0))
            .border_t_1()
            .border_color(color(palette.border.l2))
            .when(collapsed, |this| this.items_center())
            .child(account)
            .child(controls)
    }
}
