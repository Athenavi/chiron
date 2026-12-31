//! Welcome / Onboarding 页面：真实连接状态与下一步入口。
//!
//! 该页由 Shell 内建引导使用，不依赖 `AppShell` 私有字段：
//!
//! - 首次启动或没有有效会话时作为根级欢迎页出现（在 Login 之前）；点击“登录”后进入
//!   现有登录页。
//! - 已认证但没有会话时也可由 Shell 自动选中（见 `AppShell::maybe_show_welcome`）。
//!
//! 页面展示的连接方式来自宿主 `ConnectionSettingsSource`，服务状态来自真实
//! `ChironClient::server_meta()` 探测；没有任何虚构的完成进度、遥测或自动完成的检查。
//! 所有按钮由 Shell 注入真实动作。

use gpui_kit::base::{LogicalStyledExt as _, StyledExt as _};
use gpui_kit::prelude::{
    FluentBuilder as _, InteractiveElement as _, StatefulInteractiveElement as _,
};
use gpui_kit::*;

use crate::components::{Button, ButtonSize, apply_type, color};
use crate::dsh_theme::DshPalette;
use crate::dsh_tokens::{
    DSH_HAIRLINE_WIDTH, DSH_RADIUS_MD, DSH_RADIUS_XL, DSH_TYPE_BODY, DSH_TYPE_CONTROL_STRONG,
    DSH_TYPE_H1, DSH_TYPE_SMALL,
};
use crate::i18n::{Lang, Msg, tr};
use crate::icons::{Icon, IconKind};

use super::schema_mismatch::{ServerMetaProbe, probe_detail, probe_status_label};
use super::startup_center::ConnectionView;

/// 欢迎页状态（纯数据，可在无窗口环境测试）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WelcomeState {
    /// 是否处于未认证根视图（决定主按钮是登录还是继续使用）。
    pub auth_required: bool,
    /// 已认证时展示的真实显示名。
    pub signed_in_as: Option<String>,
    /// 运行中的连接方式。
    pub connection: ConnectionView,
    /// 最近一次真实 `/v1/meta` 探测状态。
    pub server_meta: ServerMetaProbe,
    /// 是否正在重新探测服务器信息。
    pub probe_refreshing: bool,
}

impl WelcomeState {
    /// 主动作文案：未认证时是登录，已认证时是继续使用。
    pub fn primary_label(&self, lang: Lang) -> &'static str {
        if self.auth_required {
            tr(lang, Msg::SignIn)
        } else {
            tr(lang, Msg::WelcomeContinue)
        }
    }

    /// 探测是否仍在进行。
    pub fn probe_in_flight(&self) -> bool {
        self.probe_refreshing || matches!(&self.server_meta, ServerMetaProbe::Loading)
    }
}

fn info_row(app: &App, palette: DshPalette, label: &'static str, value: String) -> AnyElement {
    div()
        .flex_row_dir(app)
        .items_start()
        .w_full()
        .min_w_0()
        .gap(px(16.0))
        .child(
            apply_type(
                div()
                    .flex_none()
                    .w(px(150.0))
                    .whitespace_normal()
                    .text_color(color(palette.label.tertiary)),
                DSH_TYPE_SMALL,
            )
            .child(label),
        )
        .child(
            apply_type(
                div()
                    .min_w_0()
                    .flex_1()
                    .whitespace_normal()
                    .text_color(color(palette.label.primary)),
                DSH_TYPE_SMALL,
            )
            .child(value),
        )
        .into_any_element()
}

fn page_shell(id: &'static str, palette: DshPalette, child: AnyElement) -> AnyElement {
    div()
        .id(id)
        .accessibility_id(id)
        .v_flex()
        .flex_1()
        .min_h_0()
        .min_w_0()
        .w_full()
        .items_center()
        .justify_center()
        .overflow_y_scroll()
        .bg(color(palette.bg.base))
        .p(px(24.0))
        .child(
            div()
                .v_flex()
                .w_full()
                .max_w(px(720.0))
                .min_w_0()
                .gap(px(16.0))
                .p(px(24.0))
                .rounded(px(DSH_RADIUS_XL))
                .border(px(DSH_HAIRLINE_WIDTH))
                .border_color(color(palette.border.l2))
                .bg(color(palette.bg.layer_1))
                .child(child),
        )
        .into_any_element()
}

/// Welcome / Onboarding 页面。
///
/// 回调由 Shell 注入：`on_primary` 在未认证时进入登录页、已认证时进入 Chat；
/// `on_retry` 重新探测 `/v1/meta`；`on_settings` 打开真实设置；`on_admin` 仅在已认证时
/// 显示并导航到现有 Admin 页。
#[allow(clippy::too_many_arguments)]
pub fn render_welcome(
    state: &WelcomeState,
    palette: DshPalette,
    lang: Lang,
    app: &App,
    on_primary: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    on_retry: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    on_settings: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    on_admin: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> AnyElement {
    let in_flight = state.probe_in_flight();
    let connection_value = match state.connection.detail() {
        Some(detail) => format!("{} · {}", state.connection.label(lang), detail),
        None => state.connection.label(lang).to_owned(),
    };
    let service_value = format!(
        "{} · {}",
        probe_status_label(&state.server_meta, lang),
        probe_detail(&state.server_meta, lang)
    );

    let header = div()
        .v_flex()
        .w_full()
        .min_w_0()
        .items_center()
        .gap(px(10.0))
        .child(
            div()
                .size(px(44.0))
                .flex()
                .items_center()
                .justify_center()
                .rounded(px(DSH_RADIUS_MD))
                .bg(color(palette.button.primary_fill))
                .text_color(color(palette.label.primary_foreground))
                .child(apply_type(div(), DSH_TYPE_CONTROL_STRONG).child("C")),
        )
        .child(
            apply_type(
                div()
                    .min_w_0()
                    .whitespace_normal()
                    .text_center()
                    .text_color(color(palette.label.primary)),
                DSH_TYPE_H1,
            )
            .child(tr(lang, Msg::Welcome)),
        )
        .child(
            apply_type(
                div()
                    .min_w_0()
                    .whitespace_normal()
                    .text_center()
                    .text_color(color(palette.label.secondary)),
                DSH_TYPE_BODY,
            )
            .child(tr(lang, Msg::WelcomeSubtitle)),
        )
        .into_any_element();

    let status = div()
        .v_flex()
        .w_full()
        .min_w_0()
        .gap(px(8.0))
        .p(px(14.0))
        .rounded(px(DSH_RADIUS_MD))
        .bg(color(palette.bg.layer_2))
        .child(
            apply_type(
                div()
                    .w_full()
                    .min_w_0()
                    .text_color(color(palette.label.primary)),
                DSH_TYPE_CONTROL_STRONG,
            )
            .child(tr(lang, Msg::WelcomeStatusTitle)),
        )
        .child(info_row(
            app,
            palette,
            tr(lang, Msg::ConnectionModeLabel),
            connection_value,
        ))
        .child(info_row(
            app,
            palette,
            tr(lang, Msg::ServiceStatusLabel),
            service_value,
        ))
        .when_some(state.signed_in_as.clone(), |this, name| {
            this.child(info_row(
                app,
                palette,
                tr(lang, Msg::WelcomeSignedInAs),
                name,
            ))
        })
        .into_any_element();

    let note = apply_type(
        div()
            .w_full()
            .min_w_0()
            .whitespace_normal()
            .text_color(color(palette.label.tertiary)),
        DSH_TYPE_SMALL,
    )
    .child(tr(lang, Msg::WelcomeFirstRunNote))
    .into_any_element();

    let primary_icon = IconKind::ArrowRight;
    let primary_label = state.primary_label(lang);
    let actions = div()
        .flex_row_dir(app)
        .flex_wrap()
        .items_center()
        .w_full()
        .min_w_0()
        .gap(px(8.0))
        .child(
            Button::primary("welcome-primary", palette)
                .label(primary_label)
                .icon(primary_icon)
                .size(ButtonSize::Md)
                .accessibility_id("welcome-primary")
                .on_click(on_primary),
        )
        .child(
            Button::outline("welcome-retry", palette)
                .label(tr(lang, Msg::RetryConnection))
                .icon(IconKind::Refresh)
                .size(ButtonSize::Md)
                .accessibility_id("welcome-retry")
                .disabled(in_flight)
                .on_click(on_retry),
        )
        .child(
            Button::outline("welcome-settings", palette)
                .label(tr(lang, Msg::OpenSettings))
                .icon(IconKind::Settings)
                .size(ButtonSize::Md)
                .accessibility_id("welcome-settings")
                .on_click(on_settings),
        )
        .when(!state.auth_required, |this| {
            this.child(
                Button::outline("welcome-admin", palette)
                    .label(tr(lang, Msg::OpenAdmin))
                    .icon(IconKind::Database)
                    .size(ButtonSize::Md)
                    .accessibility_id("welcome-admin")
                    .on_click(on_admin),
            )
        })
        .into_any_element();

    let error_detail = match &state.server_meta {
        ServerMetaProbe::Unavailable { message } => Some(message.clone()),
        ServerMetaProbe::Incompatible { reason, .. } => Some(reason.clone()),
        _ => None,
    };
    let detail = error_detail.map(|message| {
        apply_type(
            div()
                .w_full()
                .min_w_0()
                .whitespace_normal()
                .text_color(color(palette.accessible.error)),
            DSH_TYPE_SMALL,
        )
        .child(message)
        .into_any_element()
    });

    let body = div()
        .v_flex()
        .w_full()
        .min_w_0()
        .gap(px(16.0))
        .child(header)
        .child(status)
        .when_some(detail, |this, detail| this.child(detail))
        .child(note)
        .child(actions)
        .into_any_element();
    page_shell("welcome-page", palette, body)
}

#[cfg(test)]
mod tests {
    use super::WelcomeState;
    use crate::i18n::{Lang, Msg, tr};
    use crate::pages::schema_mismatch::ServerMetaProbe;
    use crate::pages::startup_center::ConnectionView;
    use chiron_client::{SERVER_NAME, SERVER_PROTOCOL_VERSION, ServerMeta};

    fn compatible() -> ServerMeta {
        ServerMeta {
            server_name: SERVER_NAME.to_owned(),
            server_version: "2.270101.1".to_owned(),
            protocol_version: SERVER_PROTOCOL_VERSION,
            ..ServerMeta::default()
        }
    }

    fn state(auth_required: bool, probe: ServerMetaProbe) -> WelcomeState {
        WelcomeState {
            auth_required,
            signed_in_as: (!auth_required).then(|| "Ada".to_owned()),
            connection: ConnectionView::Local,
            server_meta: probe,
            probe_refreshing: false,
        }
    }

    #[test]
    fn welcome_primary_action_differs_between_sign_in_and_continue() {
        let probe = ServerMetaProbe::Compatible(compatible());
        let signed_out = state(true, probe.clone());
        let signed_in = state(false, probe);

        for lang in Lang::ALL {
            assert_eq!(
                signed_out.primary_label(*lang),
                tr(*lang, Msg::SignIn),
                "signed-out welcome must offer real sign-in"
            );
            assert_eq!(
                signed_in.primary_label(*lang),
                tr(*lang, Msg::WelcomeContinue),
                "signed-in welcome must continue into the app"
            );
            assert!(!signed_in.primary_label(*lang).is_empty());
        }
        assert!(signed_out.signed_in_as.is_none());
        assert_eq!(signed_in.signed_in_as.as_deref(), Some("Ada"));
    }

    #[test]
    fn retry_enablement_follows_real_probe_state() {
        assert!(state(true, ServerMetaProbe::Loading).probe_in_flight());
        assert!(
            state(
                false,
                ServerMetaProbe::Unavailable {
                    message: "unreachable".to_owned()
                }
            )
            .probe_refreshing
                == false
        );
        let refreshing = WelcomeState {
            probe_refreshing: true,
            ..state(false, ServerMetaProbe::Compatible(compatible()))
        };
        assert!(refreshing.probe_in_flight());
    }
}
