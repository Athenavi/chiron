//! 启动中心：当前版本、连接方式、服务状态与最近探测/启动信息。
//!
//! 诊断数据只来自宿主注入的真实 `ConnectionSettingsSource`、真实的
//! `ChironClient::server_meta()` 探测与客户端构建版本。当前宿主若没有提供“最近一次启动”
//! 记录，本页明确显示“宿主未提供启动诊断记录”，绝不编造成功启动、健康检查或遥测数字。
//! “检查更新”入口跳转到现有 Settings 页的真实更新区域（由桌面宿主注入更新源后生效）。

use gpui_kit::base::{LogicalStyledExt as _, StyledExt as _};
use gpui_kit::prelude::{
    FluentBuilder as _, InteractiveElement as _, StatefulInteractiveElement as _,
};
use gpui_kit::*;

use crate::components::{Button, ButtonSize, apply_type, color};
use crate::dsh_theme::DshPalette;
use crate::dsh_tokens::{
    DSH_HAIRLINE_WIDTH, DSH_RADIUS_MD, DSH_RADIUS_XL, DSH_TYPE_BODY, DSH_TYPE_CONTROL_STRONG,
    DSH_TYPE_H1, DSH_TYPE_MICRO, DSH_TYPE_SMALL,
};
use crate::i18n::{Lang, Msg, tr};
use crate::icons::{Icon, IconKind};

use super::schema_mismatch::{ServerMetaProbe, probe_detail, probe_status_label};

/// 运行中进程的连接方式视图。
///
/// `Unknown` 表示宿主没有注入连接配置（例如浏览器只提供了 client）或读取配置失败；
/// `reason` 只在宿主返回真实错误时展示，不把未知当成“本地”或“远程”。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConnectionView {
    /// 本地内嵌服务。
    Local,
    /// 远程服务器；`api_url` 为配置中真实保存的地址（若存在）。
    Remote { api_url: Option<String> },
    /// 连接方式不可用，附带宿主给出的真实错误（若有）。
    Unknown { reason: Option<String> },
}

impl ConnectionView {
    /// 三语连接方式标签。
    pub fn label(&self, lang: Lang) -> &'static str {
        match self {
            Self::Local => tr(lang, Msg::ConnectionLocal),
            Self::Remote { .. } => tr(lang, Msg::ConnectionRemote),
            Self::Unknown { .. } => tr(lang, Msg::ConnectionUnknown),
        }
    }

    /// 额外真实信息：远程地址或配置读取错误。
    pub fn detail(&self) -> Option<&str> {
        match self {
            Self::Remote {
                api_url: Some(api_url),
            } if !api_url.trim().is_empty() => Some(api_url.as_str()),
            Self::Unknown {
                reason: Some(reason),
            } if !reason.trim().is_empty() => Some(reason.as_str()),
            _ => None,
        }
    }
}

/// 启动中心的一次快照（无 GPUI 依赖，可在无窗口环境中测试）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StartupCenterState {
    /// 当前运行版本（来自 `CARGO_PKG_VERSION`）。
    pub version: String,
    /// 当前连接方式。
    pub connection: ConnectionView,
    /// 最近一次真实 `/v1/meta` 探测结果。
    pub server_meta: ServerMetaProbe,
    /// 是否正在重新探测服务器信息。
    pub probe_refreshing: bool,
    /// 宿主提供的最近启动记录；当前宿主未提供时为 `None`，页面诚实显示不可用。
    pub recent_startup: Option<String>,
}

impl StartupCenterState {
    /// 服务状态标签：连接方式未知时显示不可用，而不是猜一个服务类型。
    pub fn service_label(&self, lang: Lang) -> &'static str {
        match self.connection {
            ConnectionView::Local => tr(lang, Msg::StartupEmbeddedService),
            ConnectionView::Remote { .. } => tr(lang, Msg::StartupRemoteService),
            ConnectionView::Unknown { .. } => tr(lang, Msg::StartupServiceUnknown),
        }
    }

    /// 最近启动记录；没有宿主记录时诚实显示不可用。
    pub fn recent_startup_text(&self, lang: Lang) -> String {
        self.recent_startup
            .clone()
            .unwrap_or_else(|| tr(lang, Msg::StartupDiagnosticsUnavailable).to_owned())
    }

    /// 最近错误：来自真实元信息探测；成功/未完成时用准确措辞说明。
    pub fn recent_error_text(&self, lang: Lang) -> String {
        match &self.server_meta {
            ServerMetaProbe::Loading => tr(lang, Msg::StartupProbePending).to_owned(),
            ServerMetaProbe::Incompatible { reason, .. } => reason.clone(),
            ServerMetaProbe::Unavailable { message } => message.clone(),
            ServerMetaProbe::Compatible(_) => tr(lang, Msg::StartupNoProbeError).to_owned(),
        }
    }

    /// 探测是否仍在进行（首次加载或显式重试）。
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
                    .w(px(170.0))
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
        .overflow_y_scroll()
        .bg(color(palette.bg.base))
        .p(px(24.0))
        .child(
            div()
                .v_flex()
                .w_full()
                .max_w(px(820.0))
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

/// 启动中心页面。
///
/// `on_retry` 触发真实 `/v1/meta` 重试；`on_settings` 与 `on_updates` 由 Shell 接入真实
/// Shell 导航（设置页/更新区域），页面本身不持有 client，也不会伪造状态变化。
pub fn render_startup_center(
    state: &StartupCenterState,
    palette: DshPalette,
    lang: Lang,
    app: &App,
    on_retry: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    on_settings: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    on_updates: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> AnyElement {
    let in_flight = state.probe_in_flight();
    let connection_value = match state.connection.detail() {
        Some(detail) => format!("{} · {}", state.connection.label(lang), detail),
        None => state.connection.label(lang).to_owned(),
    };
    let server_value = match &state.server_meta {
        ServerMetaProbe::Compatible(meta) => format!(
            "{} {} · protocol {} · {} v{}",
            meta.server_name,
            meta.server_version,
            meta.protocol_version,
            meta.contract,
            meta.contract_version
        ),
        ServerMetaProbe::Incompatible { meta, reason } => format!(
            "{} {} · protocol {} · {}",
            meta.server_name, meta.server_version, meta.protocol_version, reason
        ),
        ServerMetaProbe::Loading => tr(lang, Msg::ServerMetaLoading).to_owned(),
        ServerMetaProbe::Unavailable { message } => message.clone(),
    };
    let server_status = format!(
        "{} · {}",
        probe_status_label(&state.server_meta, lang),
        probe_detail(&state.server_meta, lang)
    );

    let header = div()
        .flex_row_dir(app)
        .items_center()
        .w_full()
        .min_w_0()
        .gap(px(12.0))
        .child(
            div()
                .size(px(40.0))
                .flex()
                .flex_none()
                .items_center()
                .justify_center()
                .rounded(px(DSH_RADIUS_MD))
                .bg(color(palette.bg.layer_2))
                .child(
                    Icon::new(IconKind::HardDrive)
                        .size(20.0)
                        .color(color(palette.label.secondary)),
                ),
        )
        .child(
            apply_type(
                div()
                    .min_w_0()
                    .flex_1()
                    .whitespace_normal()
                    .text_color(color(palette.label.primary)),
                DSH_TYPE_H1,
            )
            .child(tr(lang, Msg::StartupCenter)),
        )
        .into_any_element();

    let summary = div()
        .v_flex()
        .w_full()
        .min_w_0()
        .gap(px(8.0))
        .child(info_row(
            app,
            palette,
            tr(lang, Msg::StartupVersionLabel),
            format!("V{}", state.version),
        ))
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
            state.service_label(lang).to_owned(),
        ))
        .child(info_row(
            app,
            palette,
            tr(lang, Msg::StartupServerInfoLabel),
            server_status,
        ))
        .into_any_element();

    let diagnostics = div()
        .v_flex()
        .w_full()
        .min_w_0()
        .gap(px(8.0))
        .child(
            apply_type(
                div()
                    .w_full()
                    .min_w_0()
                    .text_color(color(palette.label.primary)),
                DSH_TYPE_CONTROL_STRONG,
            )
            .child(tr(lang, Msg::StartupDiagnosticsLabel)),
        )
        .child(info_row(
            app,
            palette,
            tr(lang, Msg::StartupRecentLabel),
            state.recent_startup_text(lang),
        ))
        .child(info_row(
            app,
            palette,
            tr(lang, Msg::StartupErrorLabel),
            state.recent_error_text(lang),
        ))
        .into_any_element();

    let actions = div()
        .flex_row_dir(app)
        .flex_wrap()
        .items_center()
        .w_full()
        .min_w_0()
        .gap(px(8.0))
        .child(
            Button::primary("startup-center-retry", palette)
                .label(tr(lang, Msg::RetryConnection))
                .icon(IconKind::Refresh)
                .size(ButtonSize::Md)
                .accessibility_id("startup-center-retry")
                .disabled(in_flight)
                .on_click(on_retry),
        )
        .child(
            Button::outline("startup-center-settings", palette)
                .label(tr(lang, Msg::OpenSettings))
                .icon(IconKind::Settings)
                .size(ButtonSize::Md)
                .accessibility_id("startup-center-settings")
                .on_click(on_settings),
        )
        .child(
            Button::outline("startup-center-check-updates", palette)
                .label(tr(lang, Msg::CheckUpdates))
                .icon(IconKind::Download)
                .size(ButtonSize::Md)
                .accessibility_id("startup-center-check-updates")
                .on_click(on_updates),
        )
        .into_any_element();

    let footer = apply_type(
        div()
            .w_full()
            .min_w_0()
            .whitespace_normal()
            .text_color(color(palette.label.tertiary)),
        DSH_TYPE_MICRO,
    )
    .child(tr(lang, Msg::StartupUpdateHint))
    .into_any_element();

    let server_detail = apply_type(
        div()
            .w_full()
            .min_w_0()
            .whitespace_normal()
            .text_color(color(palette.label.secondary)),
        DSH_TYPE_SMALL,
    )
    .child(tr(lang, Msg::StartupServerInfoLabel))
    .child(": ")
    .child(server_value)
    .into_any_element();

    page_shell(
        "startup-center-page",
        palette,
        div()
            .v_flex()
            .w_full()
            .min_w_0()
            .gap(px(16.0))
            .child(header)
            .child(
                apply_type(
                    div()
                        .w_full()
                        .min_w_0()
                        .whitespace_normal()
                        .text_color(color(palette.label.secondary)),
                    DSH_TYPE_BODY,
                )
                .child(tr(lang, Msg::StartupDiagnosticsDetail)),
            )
            .child(summary)
            .child(diagnostics)
            .child(server_detail)
            .child(actions)
            .child(footer)
            .into_any_element(),
    )
}

#[cfg(test)]
mod tests {
    use chiron_client::{SERVER_NAME, SERVER_PROTOCOL_VERSION, ServerMeta};

    use super::{ConnectionView, StartupCenterState};
    use crate::i18n::{Lang, Msg, tr};
    use crate::pages::schema_mismatch::ServerMetaProbe;

    fn compatible() -> ServerMeta {
        ServerMeta {
            server_name: SERVER_NAME.to_owned(),
            server_version: "2.270101.1".to_owned(),
            protocol_version: SERVER_PROTOCOL_VERSION,
            contract: "chiron".to_owned(),
            contract_version: 7,
            ..ServerMeta::default()
        }
    }

    fn state(connection: ConnectionView, probe: ServerMetaProbe) -> StartupCenterState {
        StartupCenterState {
            version: "0.1.0".to_owned(),
            connection,
            server_meta: probe,
            probe_refreshing: false,
            recent_startup: None,
        }
    }

    #[test]
    fn unknown_connection_and_missing_startup_record_are_reported_honestly() {
        let local = state(
            ConnectionView::Local,
            ServerMetaProbe::Compatible(compatible()),
        );
        assert_eq!(
            local.service_label(Lang::EnUs),
            tr(Lang::EnUs, Msg::StartupEmbeddedService)
        );
        assert_eq!(
            local.recent_startup_text(Lang::EnUs),
            tr(Lang::EnUs, Msg::StartupDiagnosticsUnavailable)
        );
        assert_eq!(
            local.recent_error_text(Lang::EnUs),
            tr(Lang::EnUs, Msg::StartupNoProbeError)
        );

        let unknown = state(
            ConnectionView::Unknown {
                reason: Some("config unreadable".to_owned()),
            },
            ServerMetaProbe::Unavailable {
                message: "runtime metadata is not available".to_owned(),
            },
        );
        assert_eq!(
            unknown.service_label(Lang::ZhCn),
            tr(Lang::ZhCn, Msg::StartupServiceUnknown)
        );
        assert_eq!(unknown.connection.detail(), Some("config unreadable"));
        assert_eq!(
            unknown.recent_error_text(Lang::ZhCn),
            "runtime metadata is not available"
        );
        assert!(unknown.recent_startup_text(Lang::EnUs).contains("host"));
    }

    #[test]
    fn host_supplied_startup_record_and_remote_url_are_preserved() {
        let remote = ConnectionView::Remote {
            api_url: Some("https://chiron.example.com".to_owned()),
        };
        assert_eq!(remote.label(Lang::EnUs), "Remote server");
        assert_eq!(remote.detail(), Some("https://chiron.example.com"));

        let with_record = StartupCenterState {
            recent_startup: Some("2026-12-31 09:00 · embedded service started".to_owned()),
            ..state(remote, ServerMetaProbe::Loading)
        };
        assert_eq!(
            with_record.recent_startup_text(Lang::EnUs),
            "2026-12-31 09:00 · embedded service started"
        );
        assert_eq!(
            with_record.recent_error_text(Lang::EnUs),
            tr(Lang::EnUs, Msg::StartupProbePending)
        );
        assert!(with_record.probe_in_flight());

        let refreshing = StartupCenterState {
            probe_refreshing: true,
            ..state(
                ConnectionView::Local,
                ServerMetaProbe::Compatible(compatible()),
            )
        };
        assert!(refreshing.probe_in_flight());

        let incompatible = state(
            ConnectionView::Local,
            ServerMetaProbe::Incompatible {
                meta: compatible(),
                reason: "unsupported server protocol version 2".to_owned(),
            },
        );
        assert_eq!(
            incompatible.recent_error_text(Lang::EnUs),
            "unsupported server protocol version 2"
        );
    }
}
