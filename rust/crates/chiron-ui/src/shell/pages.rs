//! AppFrame 主面板：Home、Settings、Workbench、空页与命令面板。
//!
//! 只迁移展示层与真实动作的接线；不替尚未实现的页面补假数据/假按钮。

use gpui_kit::base::{LogicalStyledExt as _, StyledExt as _};
use gpui_kit::prelude::{
    FluentBuilder as _, InteractiveElement as _, StatefulInteractiveElement as _,
};
use gpui_kit::*;

use crate::chat::ChatPhase;
use crate::components::{apply_type, color, elevation_shadows};
use crate::dsh_tokens::DshElevationKind;
use crate::dsh_tokens::{
    DSH_RADIUS_LG, DSH_RADIUS_MD, DSH_RADIUS_PANEL, DSH_RADIUS_SM, DSH_RADIUS_XL, DSH_TYPE_BODY,
    DSH_TYPE_CONTROL, DSH_TYPE_CONTROL_STRONG, DSH_TYPE_H1, DSH_TYPE_MICRO, DSH_TYPE_SMALL,
    DSH_TYPE_SMALL_STRONG,
};
use crate::i18n::{Lang, Msg, tr};
use crate::icons::{Icon, IconKind};
use crate::pages::not_found::render_not_found;
use crate::pages::schema_mismatch::{ServerMetaProbe, render_schema_mismatch};
use crate::pages::startup_center::render_startup_center;
use crate::pages::welcome::render_welcome;
use crate::theme::ThemeName;

use super::layout::nav_icon;
use super::{AppShell, session_time, session_title};

const PALETTE_WIDTH: f32 = 560.0;
const HOME_WIDTH: f32 = 960.0;
const SETTINGS_WIDTH: f32 = 720.0;

impl AppShell {
    pub(super) fn main_area(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let palette = self.dsh.palette;
        // 协议不兼容时阻塞所有普通页面；只有真实 Settings 页仍可打开，用于修改连接。
        let content: AnyElement = if self.schema_blocked && self.active != Msg::NavSettings {
            self.schema_mismatch_page(cx).into_any_element()
        } else {
            match self.active {
                Msg::NavHome => match self.pages.home.as_ref() {
                    Some(slot) => self.hosted_page(slot.entity.clone()),
                    None => self.home_page(cx).into_any_element(),
                },
                Msg::NavChat => self.chat_page(window, cx).into_any_element(),
                Msg::NavWorkbench => match self.pages.workbench.as_ref() {
                    Some(slot) => self.hosted_page(slot.entity.clone()),
                    None => self.workbench_page(cx).into_any_element(),
                },
                Msg::NavKnowledge => match self.pages.knowledge.as_ref() {
                    Some(slot) => self.hosted_page(slot.entity.clone()),
                    None => self.empty_page(cx).into_any_element(),
                },
                Msg::NavMemory => match self.pages.memory.as_ref() {
                    Some(slot) => self.hosted_page(slot.entity.clone()),
                    None => self.empty_page(cx).into_any_element(),
                },
                Msg::NavSkills => match self.pages.skills.as_ref() {
                    Some(slot) => self.hosted_page(slot.entity.clone()),
                    None => self.empty_page(cx).into_any_element(),
                },
                Msg::NavAgents => match self.pages.agents.as_ref() {
                    Some(slot) => self.hosted_page(slot.entity.clone()),
                    None => self.empty_page(cx).into_any_element(),
                },
                Msg::NavPlugins => match self.pages.plugins.as_ref() {
                    Some(slot) => self.hosted_page(slot.entity.clone()),
                    None => self.empty_page(cx).into_any_element(),
                },
                Msg::NavMarket => match self.pages.market.as_ref() {
                    Some(slot) => self.hosted_page(slot.entity.clone()),
                    None => self.empty_page(cx).into_any_element(),
                },
                Msg::NavSettings => match self.pages.settings.as_ref() {
                    Some(slot) => self.hosted_page(slot.entity.clone()),
                    None => self.settings_page(cx).into_any_element(),
                },
                Msg::NavProfile => match self.pages.profile.as_ref() {
                    Some(slot) => self.hosted_page(slot.entity.clone()),
                    None => self.empty_page(cx).into_any_element(),
                },
                Msg::NavBilling => match self.pages.billing.as_ref() {
                    Some(slot) => self.hosted_page(slot.entity.clone()),
                    None => self.empty_page(cx).into_any_element(),
                },
                Msg::NavNotifications => match self.pages.notifications.as_ref() {
                    Some(slot) => self.hosted_page(slot.entity.clone()),
                    None => self.empty_page(cx).into_any_element(),
                },
                Msg::NavModels => match self.pages.models.as_ref() {
                    Some(slot) => self.hosted_page(slot.entity.clone()),
                    None => self.empty_page(cx).into_any_element(),
                },
                Msg::NavAdmin => match self.pages.admin.as_ref() {
                    Some(slot) => self.hosted_page(slot.entity.clone()),
                    None => self.empty_page(cx).into_any_element(),
                },
                Msg::NavMedia => match self.pages.media.as_ref() {
                    Some(slot) => self.hosted_page(slot.entity.clone()),
                    None => self.empty_page(cx).into_any_element(),
                },
                Msg::Welcome => self.welcome_page(cx).into_any_element(),
                Msg::StartupCenter => self.startup_center_page(cx).into_any_element(),
                Msg::NotFound => self.not_found_page(cx).into_any_element(),
                _ => self.empty_page(cx).into_any_element(),
            }
        };
        div()
            .id("shell-main")
            .accessibility_id("shell-main")
            .v_flex()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .h_full()
            .w_full()
            .overflow_hidden()
            .bg(color(palette.bg.base))
            .child(self.header(cx))
            .child(
                div()
                    .id("shell-page")
                    .v_flex()
                    .flex_1()
                    .min_w_0()
                    .min_h_0()
                    .w_full()
                    .overflow_hidden()
                    .child(content),
            )
    }

    /// 页面实体挂载容器：占满 AppFrame 主面板剩余高度，页面自身负责内部滚动。
    fn hosted_page(&self, page: impl IntoElement) -> AnyElement {
        div()
            .v_flex()
            .flex_1()
            .min_h_0()
            .min_w_0()
            .w_full()
            .overflow_hidden()
            .child(page)
            .into_any_element()
    }

    /// 内建 Welcome/Onboarding 页：根级未认证引导与已认证零会话引导共用。
    ///
    /// 主按钮在未认证时只离开欢迎页进入真实登录页；已认证时进入 Chat。重试会重新请求
    /// `/v1/meta`；设置按钮在未认证根视图打开预认证 Settings，在已认证壳里导航到 Settings。
    pub(super) fn welcome_page(&self, cx: &mut Context<Self>) -> AnyElement {
        let palette = self.dsh.palette;
        let lang = self.lang;
        let state = self.welcome_state();
        let on_primary = cx.listener(|this, _: &ClickEvent, _, cx| {
            if this.auth_required {
                this.welcome_dismissed = true;
                // 根级欢迎页已经承担过首次引导，登录后不再自动抢占到 Welcome。
                this.welcome_auto_shown = true;
            } else {
                this.navigate_to(Msg::NavChat);
            }
            cx.notify();
        });
        let on_retry = cx.listener(|this, _: &ClickEvent, _, cx| {
            this.start_server_meta_probe(cx);
        });
        let on_settings = cx.listener(|this, _: &ClickEvent, _, cx| {
            if this.auth_required {
                if !this.open_pre_auth_settings() {
                    return;
                }
            } else {
                this.navigate_to(Msg::NavSettings);
            }
            cx.notify();
        });
        let on_admin = cx.listener(|this, _: &ClickEvent, _, cx| {
            if !this.auth_required {
                this.navigate_to(Msg::NavAdmin);
                cx.notify();
            }
        });
        render_welcome(
            &state,
            palette,
            lang,
            cx,
            on_primary,
            on_retry,
            on_settings,
            on_admin,
        )
    }

    /// 启动中心：展示真实版本/连接/元信息探测结果；重试与更新/设置入口由 Shell 接入。
    pub(super) fn startup_center_page(&self, cx: &mut Context<Self>) -> AnyElement {
        let palette = self.dsh.palette;
        let lang = self.lang;
        let state = self.startup_center_state();
        let on_retry = cx.listener(|this, _: &ClickEvent, _, cx| {
            this.start_server_meta_probe(cx);
        });
        let on_settings = cx.listener(|this, _: &ClickEvent, _, cx| {
            this.navigate_to(Msg::NavSettings);
            cx.notify();
        });
        // “检查更新”复用现有 Settings 页的真实更新区域（桌面宿主注入更新源后可用）。
        let on_updates = cx.listener(|this, _: &ClickEvent, _, cx| {
            this.navigate_to(Msg::NavSettings);
            cx.notify();
        });
        render_startup_center(&state, palette, lang, cx, on_retry, on_settings, on_updates)
    }

    /// 协议不兼容阻塞页；重试会重新探测 `/v1/meta`，设置入口在根级/壳内分别落位。
    pub(super) fn schema_mismatch_page(&self, cx: &mut Context<Self>) -> AnyElement {
        let palette = self.dsh.palette;
        let lang = self.lang;
        let probe = self.server_meta.clone();
        let refreshing =
            self.server_meta_refreshing || matches!(&self.server_meta, ServerMetaProbe::Loading);
        let on_retry = cx.listener(|this, _: &ClickEvent, _, cx| {
            this.start_server_meta_probe(cx);
        });
        let on_settings = cx.listener(|this, _: &ClickEvent, _, cx| {
            // 整页阻塞时设置是唯一允许的整页出口；保存连接后仍需重试并重新探测。
            if this.auth_required || this.schema_blocked {
                if !this.open_pre_auth_settings() {
                    return;
                }
            } else {
                this.navigate_to(Msg::NavSettings);
            }
            cx.notify();
        });
        render_schema_mismatch(&probe, refreshing, palette, lang, cx, on_retry, on_settings)
    }

    /// 404 页面：显示未知路由，提供返回首页与命令面板的真实动作。
    pub(super) fn not_found_page(&self, cx: &mut Context<Self>) -> AnyElement {
        let palette = self.dsh.palette;
        let lang = self.lang;
        let state = self.not_found.clone();
        let on_back_home = cx.listener(|this, _: &ClickEvent, _, cx| {
            this.navigate_to(Msg::NavHome);
            cx.notify();
        });
        let on_open_palette = cx.listener(|this, _: &ClickEvent, window, cx| {
            this.open_palette();
            this.focus_root(window, cx);
            cx.notify();
        });
        render_not_found(&state, palette, lang, cx, on_back_home, on_open_palette)
    }

    fn home_page(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = self.dsh.palette;
        let lang = self.lang;
        let recent = self.home_recent_sessions(cx);
        div()
            .id("home-page")
            .accessibility_id("home-page")
            .v_flex()
            .items_center()
            .flex_1()
            .min_h_0()
            .w_full()
            .overflow_y_scroll()
            .child(
                div()
                    .v_flex()
                    .w_full()
                    .max_w(px(HOME_WIDTH))
                    .min_w_0()
                    .gap(px(24.0))
                    .px(px(24.0))
                    .pt(px(28.0))
                    .pb(px(24.0))
                    .child(
                        div()
                            .v_flex()
                            .w_full()
                            .min_w_0()
                            .gap(px(6.0))
                            .child(
                                apply_type(
                                    div()
                                        .min_w_0()
                                        .truncate()
                                        .text_color(color(palette.label.tertiary)),
                                    DSH_TYPE_SMALL_STRONG,
                                )
                                .child(tr(lang, Msg::AppName)),
                            )
                            .child(
                                apply_type(
                                    div()
                                        .min_w_0()
                                        .whitespace_normal()
                                        .text_color(color(palette.label.primary)),
                                    DSH_TYPE_H1,
                                )
                                .child(tr(lang, Msg::HomeOverview)),
                            ),
                    )
                    .child(
                        div()
                            .flex_row_dir(cx)
                            .flex_wrap()
                            .w_full()
                            .min_w_0()
                            .gap(px(12.0))
                            .child(self.nav_tile("home.open-chat", Msg::NavChat, cx))
                            .child(self.nav_tile("home.open-workbench", Msg::NavWorkbench, cx))
                            .child(self.nav_tile("home.open-settings", Msg::NavSettings, cx)),
                    )
                    .when_some(recent, |this, recent| this.child(recent)),
            )
    }

    fn nav_tile(&self, id: &'static str, msg: Msg, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = self.dsh.palette;
        let lang = self.lang;
        div()
            .id(id)
            .role(Role::Button)
            .tab_index(0)
            .accessibility_id(id)
            .aria_label(tr(lang, msg))
            .flex()
            .flex_row_dir(cx)
            .items_center()
            .flex_1()
            .min_w(px(200.0))
            .gap(px(10.0))
            .px(px(14.0))
            .py(px(14.0))
            .rounded(px(DSH_RADIUS_XL))
            .border(px(0.5))
            .border_color(color(palette.border.l2))
            .bg(color(palette.bg.layer_1))
            .text_color(color(palette.label.primary))
            .cursor_pointer()
            .hover({
                let hover = palette.interactive.hover;
                move |style| style.bg(color(hover))
            })
            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                this.select(msg);
                this.close_palette();
                cx.notify();
            }))
            .child(
                div()
                    .size(px(36.0))
                    .flex()
                    .flex_none()
                    .items_center()
                    .justify_center()
                    .rounded(px(DSH_RADIUS_MD))
                    .bg(color(palette.bg.layer_2))
                    .child(
                        Icon::new(nav_icon(msg))
                            .size(18.0)
                            .color(color(palette.label.secondary)),
                    ),
            )
            .child(
                apply_type(
                    div()
                        .min_w_0()
                        .flex_1()
                        .truncate()
                        .text_color(color(palette.label.primary)),
                    DSH_TYPE_CONTROL,
                )
                .child(tr(lang, msg)),
            )
            .child(
                Icon::new(IconKind::ChevronRight)
                    .size(14.0)
                    .color(color(palette.label.tertiary)),
            )
    }

    /// Home 的最近会话卡片：仅在注入了 client 且列表已就绪时出现，最多展示三条。
    fn home_recent_sessions(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if self.client.is_none() || *self.chat.phase() != ChatPhase::Ready {
            return None;
        }
        let palette = self.dsh.palette;
        let lang = self.lang;
        let mut recent: Vec<&chiron_client::SessionSummary> = self.chat.sessions().iter().collect();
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
                let hover = palette.interactive.hover;
                div()
                    .id(("home-recent-session", index))
                    .role(Role::Button)
                    .tab_index(0)
                    .accessibility_id(format!("home.recent-session.{index}"))
                    .aria_label(title.clone())
                    .flex_row_dir(cx)
                    .items_center()
                    .w_full()
                    .min_w_0()
                    .gap(px(12.0))
                    .px(px(10.0))
                    .py(px(8.0))
                    .rounded(px(DSH_RADIUS_MD))
                    .cursor_pointer()
                    .hover(move |style| style.bg(color(hover)))
                    .child(
                        apply_type(
                            div()
                                .min_w_0()
                                .flex_1()
                                .truncate()
                                .text_color(color(palette.label.primary)),
                            DSH_TYPE_CONTROL,
                        )
                        .child(title),
                    )
                    .children(session_time(session).map(|time| {
                        apply_type(
                            div().flex_none().text_color(color(palette.label.tertiary)),
                            DSH_TYPE_MICRO,
                        )
                        .child(time)
                    }))
                    .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                        this.open_chat_session(&id, cx);
                    }))
                    .into_any_element()
            })
            .collect();
        let body: AnyElement = if rows.is_empty() {
            apply_type(
                div()
                    .px(px(10.0))
                    .py(px(8.0))
                    .whitespace_normal()
                    .text_color(color(palette.label.tertiary)),
                DSH_TYPE_SMALL,
            )
            .child(tr(lang, Msg::ChatEmptySessions))
            .into_any_element()
        } else {
            div()
                .v_flex()
                .w_full()
                .gap(px(1.0))
                .children(rows)
                .into_any_element()
        };
        Some(
            div()
                .id("home-recent-sessions")
                .accessibility_id("home-recent-sessions")
                .v_flex()
                .w_full()
                .min_w_0()
                .gap(px(6.0))
                .p(px(14.0))
                .rounded(px(DSH_RADIUS_XL))
                .border(px(0.5))
                .border_color(color(palette.border.l2))
                .bg(color(palette.bg.layer_1))
                .child(
                    apply_type(
                        div()
                            .min_w_0()
                            .truncate()
                            .text_color(color(palette.label.primary)),
                        DSH_TYPE_CONTROL_STRONG,
                    )
                    .child(tr(lang, Msg::HomeRecentSessions)),
                )
                .child(body)
                .into_any_element(),
        )
    }

    fn workbench_page(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = self.dsh.palette;
        let lang = self.lang;
        let _ = cx;
        div()
            .id("workbench-page")
            .accessibility_id("workbench-page")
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
                                Icon::new(IconKind::SquareTerminal)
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
                            DSH_TYPE_H1,
                        )
                        .child(tr(lang, Msg::WorkbenchEmpty)),
                    )
                    .child(
                        apply_type(
                            div()
                                .min_w_0()
                                .text_center()
                                .whitespace_normal()
                                .text_color(color(palette.label.secondary)),
                            DSH_TYPE_BODY,
                        )
                        .child(tr(lang, Msg::PagePreview)),
                    ),
            )
    }

    fn theme_choice(&self, name: ThemeName, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = self.dsh.palette;
        let selected = self.theme.name == name;
        div()
            .id(format!("theme-choice.{}", name.id()))
            .role(Role::Button)
            .tab_index(0)
            .accessibility_id(format!("theme.{}", name.id()))
            .aria_label(name.display_name())
            .aria_selected(selected)
            .flex_row_dir(cx)
            .items_center()
            .h(px(32.0))
            .px(px(12.0))
            .rounded(px(DSH_RADIUS_MD))
            .border(px(0.5))
            .border_color(color(if selected {
                palette.interactive.selected_border
            } else {
                palette.border.l2
            }))
            .when(selected, |this| {
                this.bg(color(palette.interactive.selected_fill))
            })
            .text_color(color(if selected {
                palette.label.primary
            } else {
                palette.label.secondary
            }))
            .cursor_pointer()
            .hover({
                let hover = palette.interactive.hover;
                move |style| style.bg(color(hover))
            })
            .child(
                apply_type(
                    div().min_w_0().truncate(),
                    if selected {
                        DSH_TYPE_CONTROL_STRONG
                    } else {
                        DSH_TYPE_CONTROL
                    },
                )
                .child(name.display_name()),
            )
            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                this.request_theme_preference(name, cx);
                cx.notify();
            }))
    }

    fn settings_language_choice(&self, lang: Lang, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = self.dsh.palette;
        let selected = self.lang == lang;
        div()
            .id(format!("settings-language.{}", lang.tag()))
            .role(Role::Button)
            .tab_index(0)
            .accessibility_id(format!("settings.language.{}", lang.tag()))
            .aria_label(lang.display_name())
            .aria_selected(selected)
            .flex_row_dir(cx)
            .items_center()
            .h(px(32.0))
            .px(px(12.0))
            .rounded(px(DSH_RADIUS_MD))
            .border(px(0.5))
            .border_color(color(if selected {
                palette.interactive.selected_border
            } else {
                palette.border.l2
            }))
            .when(selected, |this| {
                this.bg(color(palette.interactive.selected_fill))
            })
            .text_color(color(if selected {
                palette.label.primary
            } else {
                palette.label.secondary
            }))
            .cursor_pointer()
            .hover({
                let hover = palette.interactive.hover;
                move |style| style.bg(color(hover))
            })
            .child(
                apply_type(
                    div().min_w_0().truncate(),
                    if selected {
                        DSH_TYPE_CONTROL_STRONG
                    } else {
                        DSH_TYPE_CONTROL
                    },
                )
                .child(lang.display_name()),
            )
            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                this.request_language_preference(lang, cx);
                cx.notify();
            }))
    }

    fn settings_section(&self, title: Msg, body: AnyElement) -> AnyElement {
        let palette = self.dsh.palette;
        let lang = self.lang;
        div()
            .v_flex()
            .w_full()
            .min_w_0()
            .gap(px(12.0))
            .p(px(16.0))
            .rounded(px(DSH_RADIUS_XL))
            .border(px(0.5))
            .border_color(color(palette.border.l2))
            .bg(color(palette.bg.layer_1))
            .child(
                apply_type(
                    div()
                        .min_w_0()
                        .truncate()
                        .text_color(color(palette.label.primary)),
                    DSH_TYPE_CONTROL_STRONG,
                )
                .child(tr(lang, title)),
            )
            .child(body)
            .into_any_element()
    }

    fn settings_page(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme_choices = ThemeName::ALL
            .iter()
            .map(|name| self.theme_choice(*name, cx).into_any_element())
            .collect::<Vec<_>>();
        let language_choices = Lang::ALL
            .iter()
            .map(|lang| self.settings_language_choice(*lang, cx).into_any_element())
            .collect::<Vec<_>>();
        let theme_body = div()
            .flex_row_dir(cx)
            .items_center()
            .flex_wrap()
            .gap(px(8.0))
            .children(theme_choices)
            .into_any_element();
        let language_body = div()
            .flex_row_dir(cx)
            .items_center()
            .flex_wrap()
            .gap(px(8.0))
            .children(language_choices)
            .into_any_element();
        div()
            .id("settings-page")
            .accessibility_id("settings-page")
            .v_flex()
            .items_center()
            .flex_1()
            .min_h_0()
            .w_full()
            .overflow_y_scroll()
            .child(
                div()
                    .v_flex()
                    .w_full()
                    .max_w(px(SETTINGS_WIDTH))
                    .min_w_0()
                    .gap(px(24.0))
                    .px(px(24.0))
                    .pt(px(28.0))
                    .pb(px(24.0))
                    .child(self.settings_section(Msg::ThemeLabel, theme_body))
                    .child(self.settings_section(Msg::LanguageLabel, language_body)),
            )
    }

    fn empty_page(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = self.dsh.palette;
        let lang = self.lang;
        let _ = cx;
        div()
            .id("empty-page")
            .accessibility_id("empty-page")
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
                                Icon::new(IconKind::Info)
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
                            DSH_TYPE_H1,
                        )
                        .child(tr(lang, self.active)),
                    )
                    .child(
                        apply_type(
                            div()
                                .min_w_0()
                                .text_center()
                                .whitespace_normal()
                                .text_color(color(palette.label.secondary)),
                            DSH_TYPE_BODY,
                        )
                        .child(tr(lang, Msg::PagePreview)),
                    ),
            )
    }

    fn palette_row(&self, msg: Msg, selected: bool, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = self.dsh.palette;
        let lang = self.lang;
        div()
            .id(format!("palette-row.{}", msg.key()))
            .role(Role::ListItem)
            .accessibility_id(format!("command-palette.{}", msg.key()))
            .aria_label(tr(lang, msg))
            .aria_selected(selected)
            .flex_row_dir(cx)
            .items_center()
            .w_full()
            .min_w_0()
            .gap(px(8.0))
            .px(px(10.0))
            .py(px(7.0))
            .rounded(px(DSH_RADIUS_MD))
            .when(selected, |this| this.bg(color(palette.interactive.hover)))
            .text_color(color(palette.label.primary))
            .cursor_pointer()
            .hover({
                let hover = palette.interactive.hover;
                move |style| style.bg(color(hover))
            })
            .child(
                Icon::new(nav_icon(msg))
                    .size(16.0)
                    .color(color(palette.label.secondary)),
            )
            .child(
                apply_type(div().min_w_0().flex_1().truncate(), DSH_TYPE_CONTROL)
                    .child(tr(lang, msg)),
            )
            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                this.select(msg);
                this.close_palette();
                cx.notify();
            }))
    }

    pub(super) fn command_palette(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = self.dsh.palette;
        let lang = self.lang;
        let results = self.palette_results();
        let selected_index = self.palette_selected.min(results.len().saturating_sub(1));
        let result_list: AnyElement = if results.is_empty() {
            apply_type(
                div()
                    .px(px(10.0))
                    .py(px(14.0))
                    .text_color(color(palette.label.tertiary)),
                DSH_TYPE_CONTROL,
            )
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
                .accessibility_id("command-palette-results")
                .aria_label(tr(lang, Msg::CommandPalette))
                .v_flex()
                .w_full()
                .min_w_0()
                .max_h(px(360.0))
                .gap(px(1.0))
                .overflow_y_scroll()
                .children(rows)
                .into_any_element()
        };
        let query = if self.palette_query.is_empty() {
            apply_type(
                div().text_color(color(palette.label.tertiary)),
                DSH_TYPE_CONTROL,
            )
            .child(tr(lang, Msg::CommandSearchPlaceholder))
        } else {
            apply_type(
                div().min_w_0().text_color(color(palette.label.primary)),
                DSH_TYPE_CONTROL,
            )
            .child(self.palette_query.clone())
        };
        div()
            .id("command-palette-backdrop")
            .absolute()
            .inset_0()
            .flex()
            .items_start()
            .justify_center()
            .pt(px(64.0))
            .bg(color(palette.mask.mask_1))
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
                    .max_w(relative(0.92))
                    .min_w_0()
                    .gap(px(8.0))
                    .p(px(10.0))
                    .rounded(px(DSH_RADIUS_PANEL))
                    .border(px(0.5))
                    .border_color(color(palette.border.l3))
                    .bg(color(palette.bg.layer_2))
                    .text_color(color(palette.label.primary))
                    .shadow(elevation_shadows(
                        palette,
                        DshElevationKind::Soft,
                        palette.border.l2,
                    ))
                    .on_click(|_, _, cx| cx.stop_propagation())
                    .child(
                        div()
                            .flex_row_dir(cx)
                            .items_center()
                            .w_full()
                            .min_w_0()
                            .gap(px(8.0))
                            .px(px(6.0))
                            .child(
                                Icon::new(IconKind::Search)
                                    .size(16.0)
                                    .color(color(palette.label.secondary)),
                            )
                            .child(
                                apply_type(
                                    div()
                                        .min_w_0()
                                        .flex_1()
                                        .truncate()
                                        .text_color(color(palette.label.primary)),
                                    DSH_TYPE_CONTROL_STRONG,
                                )
                                .child(tr(lang, Msg::CommandPalette)),
                            )
                            .child(
                                div()
                                    .h(px(20.0))
                                    .px(px(6.0))
                                    .flex()
                                    .items_center()
                                    .rounded(px(DSH_RADIUS_SM))
                                    .bg(color(palette.bg.layer_3))
                                    .text_color(color(palette.label.tertiary))
                                    .child(apply_type(div(), DSH_TYPE_MICRO).child("Esc")),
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
                            .min_w_0()
                            .gap(px(2.0))
                            .px(px(8.0))
                            .py(px(8.0))
                            .rounded(px(DSH_RADIUS_MD))
                            .border(px(0.5))
                            .border_color(color(palette.border.l4))
                            .bg(color(palette.bg.base))
                            .child(div().min_w_0().flex_1().whitespace_normal().child(query))
                            .child(
                                div()
                                    .w(px(2.0))
                                    .h(px(16.0))
                                    .flex_none()
                                    .bg(color(palette.state.business_primary)),
                            ),
                    )
                    .child(result_list)
                    .child(
                        div()
                            .flex_row_dir(cx)
                            .items_center()
                            .w_full()
                            .min_w_0()
                            .gap(px(10.0))
                            .px(px(6.0))
                            .pb(px(2.0))
                            .text_color(color(palette.label.tertiary))
                            .child(
                                div()
                                    .flex_row_dir(cx)
                                    .items_center()
                                    .gap(px(2.0))
                                    .child(Icon::new(IconKind::ChevronUp).size(12.0))
                                    .child(Icon::new(IconKind::ChevronDown).size(12.0)),
                            )
                            .child(apply_type(div(), DSH_TYPE_MICRO).child("Enter"))
                            .child(apply_type(div(), DSH_TYPE_MICRO).child("Esc")),
                    ),
            )
    }
}
