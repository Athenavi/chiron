//! 404 页面：由 Shell 的路由解析在遇到未知页面 id/路由时显示。
//!
//! 旧前端链接、失效的页面 id 以及宿主传入的未知路由都通过
//! [`crate::shell::AppShell::open_route`] 落到这里；页面本身只负责展示请求的路由并提供
//! “返回首页”和“打开命令面板”两个真实动作，不假装路由存在。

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

/// 当前 404 的请求信息。空路由显示为“未知”，不伪造一个具体页面名。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NotFoundState {
    route: String,
}

impl NotFoundState {
    /// 记录宿主传入但无法解析的原始路由/页面 id（只裁剪首尾空白）。
    pub fn new(route: impl Into<String>) -> Self {
        Self {
            route: route.into().trim().to_owned(),
        }
    }

    /// 原始请求；空串返回 `None`，由视图显示“未知”。
    pub fn route(&self) -> Option<&str> {
        if self.route.is_empty() {
            None
        } else {
            Some(self.route.as_str())
        }
    }
}

/// 把稳定的页面 id / 路由解析为现有 Shell 页面。
///
/// 根路径 `/` 等同首页；允许前后 `/`、查询串与 fragment。未知 id 返回 `None`，调用方
/// （[`crate::shell::AppShell::open_route`]）必须显示 404，而不是回退到某个页面。
pub fn resolve_route(route: &str) -> Option<Msg> {
    let trimmed = route.trim();
    // 兼容宿主传入的 hash 路由（`#/settings`）以及普通路径/查询串/fragment。
    let hash_route = trimmed.strip_prefix('#').unwrap_or(trimmed);
    let without_query = hash_route.split('?').next().unwrap_or_default();
    let without_tail = without_query.split('#').next().unwrap_or_default();
    let path = without_tail.trim_matches('/');
    if path.is_empty() {
        if hash_route.starts_with('?') {
            return None;
        }
        return Some(Msg::NavHome);
    }
    let normalized = path.to_ascii_lowercase();
    // 同时接受稳定文案 key（`nav.settings` / `onboarding.welcome` / `page.startup_center`）
    // 作为页面 id，便于旧链接和宿主路由表复用同一份稳定标识。
    let route = normalized
        .strip_prefix("nav.")
        .unwrap_or(normalized.as_str());
    match route {
        "home" => Some(Msg::NavHome),
        "chat" => Some(Msg::NavChat),
        "workbench" => Some(Msg::NavWorkbench),
        "knowledge" => Some(Msg::NavKnowledge),
        "memory" => Some(Msg::NavMemory),
        "skills" => Some(Msg::NavSkills),
        "agents" => Some(Msg::NavAgents),
        "plugins" => Some(Msg::NavPlugins),
        "market" => Some(Msg::NavMarket),
        "media" => Some(Msg::NavMedia),
        "notifications" => Some(Msg::NavNotifications),
        "billing" => Some(Msg::NavBilling),
        "models" => Some(Msg::NavModels),
        "profile" => Some(Msg::NavProfile),
        "settings" => Some(Msg::NavSettings),
        "admin" => Some(Msg::NavAdmin),
        "welcome" | "onboarding" | "onboarding.welcome" => Some(Msg::Welcome),
        "startup" | "startup-center" | "startup_center" | "page.startup_center" => {
            Some(Msg::StartupCenter)
        }
        _ => None,
    }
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
                .max_w(px(560.0))
                .min_w_0()
                .items_center()
                .gap(px(14.0))
                .p(px(24.0))
                .rounded(px(DSH_RADIUS_XL))
                .border(px(DSH_HAIRLINE_WIDTH))
                .border_color(color(palette.border.l2))
                .bg(color(palette.bg.layer_1))
                .child(child),
        )
        .into_any_element()
}

/// 404 页面。回调由 Shell 接到真实动作（首页导航 / 命令面板）。
pub fn render_not_found(
    state: &NotFoundState,
    palette: DshPalette,
    lang: Lang,
    app: &App,
    on_back_home: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    on_open_palette: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> AnyElement {
    let requested = state
        .route()
        .map(str::to_owned)
        .unwrap_or_else(|| tr(lang, Msg::NotFoundUnknownRoute).to_owned());
    let icon = div()
        .size(px(44.0))
        .flex()
        .items_center()
        .justify_center()
        .rounded(px(DSH_RADIUS_MD))
        .bg(color(palette.bg.layer_2))
        .child(
            Icon::new(IconKind::CircleHelp)
                .size(22.0)
                .color(color(palette.label.secondary)),
        )
        .into_any_element();
    let title = apply_type(
        div()
            .min_w_0()
            .whitespace_normal()
            .text_center()
            .text_color(color(palette.label.primary)),
        DSH_TYPE_H1,
    )
    .child(tr(lang, Msg::NotFound))
    .into_any_element();
    let body = apply_type(
        div()
            .min_w_0()
            .whitespace_normal()
            .text_center()
            .text_color(color(palette.label.secondary)),
        DSH_TYPE_BODY,
    )
    .child(tr(lang, Msg::NotFoundBody))
    .into_any_element();
    let route_row = div()
        .flex_row_dir(app)
        .items_start()
        .w_full()
        .min_w_0()
        .gap(px(12.0))
        .child(
            apply_type(
                div()
                    .flex_none()
                    .whitespace_normal()
                    .text_color(color(palette.label.tertiary)),
                DSH_TYPE_SMALL,
            )
            .child(tr(lang, Msg::NotFoundRequestedRoute)),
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
            .child(requested),
        )
        .into_any_element();
    let actions = div()
        .flex_row_dir(app)
        .flex_wrap()
        .items_center()
        .w_full()
        .min_w_0()
        .gap(px(8.0))
        .child(
            Button::primary("not-found-home", palette)
                .label(tr(lang, Msg::BackHome))
                .icon(IconKind::ArrowLeft)
                .size(ButtonSize::Md)
                .accessibility_id("not-found-home")
                .on_click(on_back_home),
        )
        .child(
            Button::outline("not-found-command-palette", palette)
                .label(tr(lang, Msg::OpenCommandPalette))
                .icon(IconKind::Search)
                .size(ButtonSize::Md)
                .accessibility_id("not-found-command-palette")
                .on_click(on_open_palette),
        )
        .into_any_element();

    page_shell(
        "not-found-page",
        palette,
        div()
            .v_flex()
            .w_full()
            .min_w_0()
            .items_center()
            .gap(px(14.0))
            .child(icon)
            .child(title)
            .child(body)
            .child(
                div()
                    .v_flex()
                    .w_full()
                    .min_w_0()
                    .p(px(12.0))
                    .rounded(px(DSH_RADIUS_MD))
                    .bg(color(palette.bg.layer_2))
                    .child(route_row),
            )
            .child(actions)
            .into_any_element(),
    )
}

#[cfg(test)]
mod tests {
    use super::{NotFoundState, resolve_route};
    use crate::i18n::Msg;

    #[test]
    fn every_sidebar_page_resolves_from_its_stable_route_id() {
        for (route, msg) in [
            ("home", Msg::NavHome),
            ("chat", Msg::NavChat),
            ("workbench", Msg::NavWorkbench),
            ("knowledge", Msg::NavKnowledge),
            ("memory", Msg::NavMemory),
            ("skills", Msg::NavSkills),
            ("agents", Msg::NavAgents),
            ("plugins", Msg::NavPlugins),
            ("market", Msg::NavMarket),
            ("media", Msg::NavMedia),
            ("notifications", Msg::NavNotifications),
            ("billing", Msg::NavBilling),
            ("models", Msg::NavModels),
            ("profile", Msg::NavProfile),
            ("settings", Msg::NavSettings),
            ("admin", Msg::NavAdmin),
        ] {
            assert_eq!(resolve_route(route), Some(msg), "route {route}");
            assert_eq!(
                resolve_route(&format!("/{route}/?from=old#section")),
                Some(msg),
                "route with decorations {route}"
            );
            assert_eq!(resolve_route(&format!("#/{route}")), Some(msg));
        }
        assert_eq!(resolve_route("/"), Some(Msg::NavHome));
        assert_eq!(resolve_route(""), Some(Msg::NavHome));
        assert_eq!(resolve_route("welcome"), Some(Msg::Welcome));
        assert_eq!(resolve_route("onboarding"), Some(Msg::Welcome));
        assert_eq!(resolve_route("onboarding.welcome"), Some(Msg::Welcome));
        assert_eq!(resolve_route("nav.settings"), Some(Msg::NavSettings));
        assert_eq!(
            resolve_route("page.startup_center"),
            Some(Msg::StartupCenter)
        );
        assert_eq!(resolve_route("startup-center"), Some(Msg::StartupCenter));
        assert_eq!(resolve_route("Startup_Center"), Some(Msg::StartupCenter));
    }

    #[test]
    fn unknown_routes_do_not_fall_back_to_a_real_page() {
        assert_eq!(resolve_route("admin/missing-section"), None);
        assert_eq!(resolve_route("share/abc"), None);
        assert_eq!(resolve_route("admin/../settings"), None);
        assert_eq!(resolve_route("???"), None);
    }

    #[test]
    fn not_found_state_keeps_the_requested_route_or_marks_it_unknown() {
        let state = NotFoundState::new("  legacy/share?id=1  ");
        assert_eq!(state.route(), Some("legacy/share?id=1"));
        assert_eq!(NotFoundState::new("   ").route(), None);
        assert_eq!(NotFoundState::default().route(), None);
    }
}
