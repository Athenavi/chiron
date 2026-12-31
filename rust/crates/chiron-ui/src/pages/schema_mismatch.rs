//! 服务器协议不兼容（schema / protocol mismatch）阻塞页。
//!
//! 页面只消费真实的 `/v1/meta` 结果（[`ServerMetaProbe`]）：同名校验与协议版本校验由
//! `chiron_client::ServerMeta::compatibility_error` 负责，本模块不复制、不放宽兼容性规则。
//! 提供服务端/客户端版本与协议、不兼容原因，以及真实的重试与设置入口。Shell 在探测到
//! 不兼容时会把本页作为根级阻塞页或主内容区页面显示，不会绕过检查进入普通页面。

use chiron_client::{ClientError, SERVER_PROTOCOL_VERSION, ServerMeta};
use gpui_kit::base::{LogicalStyledExt as _, StyledExt as _};
use gpui_kit::prelude::{
    FluentBuilder as _, InteractiveElement as _, StatefulInteractiveElement as _,
};
use gpui_kit::*;

use crate::components::{Button, ButtonSize, apply_type, color};
use crate::dsh_theme::DshPalette;
use crate::dsh_tokens::{
    DSH_HAIRLINE_WIDTH, DSH_RADIUS_MD, DSH_RADIUS_XL, DSH_TYPE_BODY, DSH_TYPE_H1, DSH_TYPE_SMALL,
};
use crate::i18n::{Lang, Msg, tr};
use crate::icons::{Icon, IconKind};

/// 真实服务器元信息探测状态。
///
/// `Unavailable` 表示当前 client 不提供 `/v1/meta` 或探测失败；这不是“兼容”，也不是
/// “不兼容”。调用方应保留上一次已确认的阻塞状态，不得把无法探测当成通过检查。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ServerMetaProbe {
    /// 尚未得到结果（首次探测 / 等待回包）。
    Loading,
    /// 名称与协议版本均通过客户端兼容性检查。
    Compatible(ServerMeta),
    /// 服务端返回了元信息，但 `compatibility_error()` 明确判定不兼容。
    Incompatible { meta: ServerMeta, reason: String },
    /// 无法读取元信息（不支持、网络、解析或鉴权失败等）。
    Unavailable { message: String },
}

impl ServerMetaProbe {
    /// 把一次真实 `server_meta()` 结果分类；仅当 `compatibility_error()` 为空才算兼容。
    pub fn from_result(result: Result<ServerMeta, ClientError>) -> Self {
        match result {
            Ok(meta) => match meta.compatibility_error() {
                Some(reason) => Self::Incompatible { meta, reason },
                None => Self::Compatible(meta),
            },
            Err(error) => Self::Unavailable {
                message: error.to_string(),
            },
        }
    }

    /// 当前是否明确处于协议不兼容状态。
    pub fn is_incompatible(&self) -> bool {
        matches!(self, Self::Incompatible { .. })
    }

    /// 已返回的服务端元信息（兼容或不兼容时存在；Loading / Unavailable 时为 `None`）。
    pub fn meta(&self) -> Option<&ServerMeta> {
        match self {
            Self::Compatible(meta) | Self::Incompatible { meta, .. } => Some(meta),
            Self::Loading | Self::Unavailable { .. } => None,
        }
    }

    /// 明确的不兼容原因；其余状态为 `None`。
    pub fn incompatibility(&self) -> Option<&str> {
        match self {
            Self::Incompatible { reason, .. } => Some(reason.as_str()),
            _ => None,
        }
    }
}

/// 服务器元信息状态的三语短标签。
pub fn probe_status_label(probe: &ServerMetaProbe, lang: Lang) -> &'static str {
    match probe {
        ServerMetaProbe::Loading => tr(lang, Msg::ServerMetaLoading),
        ServerMetaProbe::Compatible(_) => tr(lang, Msg::ServerMetaCompatible),
        ServerMetaProbe::Incompatible { .. } => tr(lang, Msg::ServerMetaIncompatible),
        ServerMetaProbe::Unavailable { .. } => tr(lang, Msg::ServerMetaUnavailable),
    }
}

/// 服务器元信息状态的明文摘要（真实版本/协议或真实错误文本，不伪造）。
pub fn probe_detail(probe: &ServerMetaProbe, lang: Lang) -> String {
    match probe {
        ServerMetaProbe::Loading => tr(lang, Msg::ServerMetaLoading).to_owned(),
        ServerMetaProbe::Compatible(meta) => format!(
            "{} {} · protocol {} · {} v{}",
            meta.server_name,
            meta.server_version,
            meta.protocol_version,
            meta.contract,
            meta.contract_version
        ),
        ServerMetaProbe::Incompatible { meta, .. } => format!(
            "{} {} · server protocol {} · client protocol {}",
            meta.server_name, meta.server_version, meta.protocol_version, SERVER_PROTOCOL_VERSION
        ),
        ServerMetaProbe::Unavailable { message } => message.clone(),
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
                    .w(px(190.0))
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
                .max_w(px(760.0))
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

/// 协议不兼容页：`probe` 为最近一次真实探测状态，`refreshing` 表示正在重新探测。
///
/// 两种回调都由 Shell 接入真实动作：重试会重新请求 `server_meta()`；设置会导航到
/// 现有 Settings 页（未认证根视图下由 Shell 打开预认证设置根页）。
pub fn render_schema_mismatch(
    probe: &ServerMetaProbe,
    refreshing: bool,
    palette: DshPalette,
    lang: Lang,
    app: &App,
    on_retry: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    on_settings: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> AnyElement {
    let meta = probe.meta();
    let server_version = meta
        .map(|meta| meta.server_version.clone())
        .unwrap_or_else(|| "—".to_owned());
    let server_protocol = meta
        .map(|meta| meta.protocol_version.to_string())
        .unwrap_or_else(|| "—".to_owned());
    let reason = probe
        .incompatibility()
        .map(str::to_owned)
        .unwrap_or_else(|| "—".to_owned());
    let retry_disabled = refreshing || matches!(probe, ServerMetaProbe::Loading);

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
                .bg(color(palette.state.error_primary))
                .child(
                    Icon::new(IconKind::TriangleAlert)
                        .size(20.0)
                        .color(color(palette.label.on_color)),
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
            .child(tr(lang, Msg::SchemaMismatchTitle)),
        )
        .into_any_element();

    let rows = div()
        .v_flex()
        .w_full()
        .min_w_0()
        .gap(px(8.0))
        .child(info_row(
            app,
            palette,
            tr(lang, Msg::ServerVersionLabel),
            server_version,
        ))
        .child(info_row(
            app,
            palette,
            tr(lang, Msg::ServerProtocolLabel),
            server_protocol,
        ))
        .child(info_row(
            app,
            palette,
            tr(lang, Msg::ClientVersionLabel),
            format!("V{}", crate::VERSION),
        ))
        .child(info_row(
            app,
            palette,
            tr(lang, Msg::ClientProtocolLabel),
            SERVER_PROTOCOL_VERSION.to_string(),
        ))
        .child(info_row(
            app,
            palette,
            tr(lang, Msg::SchemaMismatchReason),
            reason,
        ))
        .into_any_element();

    let detail = apply_type(
        div()
            .w_full()
            .min_w_0()
            .whitespace_normal()
            .text_color(color(palette.label.tertiary)),
        DSH_TYPE_SMALL,
    )
    .child(probe_detail(probe, lang))
    .into_any_element();

    let actions = div()
        .flex_row_dir(app)
        .flex_wrap()
        .items_center()
        .w_full()
        .min_w_0()
        .gap(px(8.0))
        .child(
            Button::primary("schema-mismatch-retry", palette)
                .label(tr(lang, Msg::RetryConnection))
                .icon(IconKind::Refresh)
                .size(ButtonSize::Md)
                .accessibility_id("schema-mismatch-retry")
                .disabled(retry_disabled)
                .on_click(on_retry),
        )
        .child(
            Button::outline("schema-mismatch-settings", palette)
                .label(tr(lang, Msg::OpenSettings))
                .icon(IconKind::Settings)
                .size(ButtonSize::Md)
                .accessibility_id("schema-mismatch-settings")
                .on_click(on_settings),
        )
        .into_any_element();

    let body = apply_type(
        div()
            .w_full()
            .min_w_0()
            .whitespace_normal()
            .text_color(color(palette.label.secondary)),
        DSH_TYPE_BODY,
    )
    .child(tr(lang, Msg::SchemaMismatchBody))
    .into_any_element();

    page_shell(
        "schema-mismatch-page",
        palette,
        div()
            .v_flex()
            .w_full()
            .min_w_0()
            .gap(px(16.0))
            .child(header)
            .child(body)
            .child(rows)
            .child(detail)
            .when(refreshing, |this| {
                this.child(
                    apply_type(
                        div()
                            .w_full()
                            .min_w_0()
                            .text_color(color(palette.label.secondary)),
                        DSH_TYPE_SMALL,
                    )
                    .child(tr(lang, Msg::ServerMetaLoading)),
                )
            })
            .child(actions)
            .into_any_element(),
    )
}

#[cfg(test)]
mod tests {
    use chiron_client::{SERVER_NAME, SERVER_PROTOCOL_VERSION, ServerMeta};

    use super::{ServerMetaProbe, probe_detail, probe_status_label};
    use crate::i18n::{Lang, Msg, tr};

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

    #[test]
    fn only_a_compatible_meta_is_classified_as_compatible() {
        let meta = compatible();
        assert_eq!(
            ServerMetaProbe::from_result(Ok(meta.clone())),
            ServerMetaProbe::Compatible(meta.clone())
        );

        let mut wrong_protocol = compatible();
        wrong_protocol.protocol_version = SERVER_PROTOCOL_VERSION + 1;
        match ServerMetaProbe::from_result(Ok(wrong_protocol)) {
            ServerMetaProbe::Incompatible { meta, reason } => {
                assert_eq!(meta.server_version, "2.270101.1");
                assert!(reason.contains("protocol"), "{reason}");
                assert_eq!(meta.compatibility_error().as_deref(), Some(reason.as_str()));
            }
            other => panic!("expected incompatible, got {other:?}"),
        }

        let mut wrong_name = compatible();
        wrong_name.server_name = "not-chiron".to_owned();
        assert!(ServerMetaProbe::from_result(Ok(wrong_name)).is_incompatible());

        // A missing discovery endpoint / transport failure is "unavailable", never "compatible".
        let unavailable = ServerMetaProbe::from_result(Err(
            chiron_client::ClientError::Unsupported("no /v1/meta".to_owned()),
        ));
        match &unavailable {
            ServerMetaProbe::Unavailable { message } => assert!(message.contains("no /v1/meta")),
            other => panic!("expected unavailable, got {other:?}"),
        }
        assert!(unavailable.meta().is_none());
        assert!(!unavailable.is_incompatible());
    }

    #[test]
    fn status_and_detail_are_localized_without_pretending_to_be_compatible() {
        let meta = compatible();
        for lang in Lang::ALL {
            let compatible = ServerMetaProbe::Compatible(meta.clone());
            assert_eq!(
                probe_status_label(&compatible, *lang),
                tr(*lang, Msg::ServerMetaCompatible)
            );
            assert!(probe_detail(&compatible, *lang).contains(&meta.server_version));

            let wrong = ServerMetaProbe::Incompatible {
                meta: meta.clone(),
                reason: "unsupported server protocol version 2".to_owned(),
            };
            assert_eq!(
                probe_status_label(&wrong, *lang),
                tr(*lang, Msg::ServerMetaIncompatible)
            );
            assert!(
                probe_detail(&wrong, *lang).contains(&SERVER_PROTOCOL_VERSION.to_string()),
                "incompatible detail must show the client protocol requirement"
            );

            let unavailable = ServerMetaProbe::Unavailable {
                message: "gateway unreachable".to_owned(),
            };
            assert_eq!(
                probe_status_label(&unavailable, *lang),
                tr(*lang, Msg::ServerMetaUnavailable)
            );
            assert_eq!(probe_detail(&unavailable, *lang), "gateway unreachable");

            assert_eq!(
                probe_status_label(&ServerMetaProbe::Loading, *lang),
                tr(*lang, Msg::ServerMetaLoading)
            );
        }
    }
}
