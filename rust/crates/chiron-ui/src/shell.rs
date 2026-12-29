//! 最小应用壳占位视图（PRD §7.2 壳骨架的第一版）。
//!
//! 只使用 gpui-kit 1.0 中已在 `chiron-desktop` 验证过的组件与布局方法：
//! 顶部标题栏 + 左侧导航列 + 主区域空态 + 底部状态栏。
//! 完整的壳（TitleBar / AppMenuBar / Sidebar / TabBar / Dock / Inspector / StatusBar
//! 与命令面板、对话框等叠加层）在后续批次替换本占位视图。
//!
//! 本模块的样式全部来自 [`crate::theme`] 与 [`crate::tokens`]，文案来自 [`crate::i18n`]，
//! 因此接入 `gpui_kit::open_window` 后即可直接观察主题/语言切换效果。

use gpui_kit::component::button::*;
use gpui_kit::component::label::Label;
use gpui_kit::component::*;
use gpui_kit::*;

use crate::i18n::{Lang, Msg, tr};
use crate::theme::{ChironTheme, ThemeName, theme_for};
use crate::tokens::{
    SIDEBAR_WIDTH, STATUS_BAR_HEIGHT, TITLE_BAR_HEIGHT, hex_to_rgb_u32,
};

/// 侧栏主导航项（顺序与 PRD §7.3 页面矩阵一致）。
pub const NAV_ITEMS: &[Msg] = &[
    Msg::NavHome,
    Msg::NavChat,
    Msg::NavWorkbench,
    Msg::NavKnowledge,
    Msg::NavMemory,
    Msg::NavSkills,
    Msg::NavAgents,
    Msg::NavPlugins,
    Msg::NavMarket,
    Msg::NavMedia,
    Msg::NavNotifications,
    Msg::NavBilling,
    Msg::NavModels,
    Msg::NavProfile,
    Msg::NavSettings,
    Msg::NavAdmin,
];

/// 十六进制令牌 → `gpui::rgb` 需要的 `0x00RRGGBB`；非法令牌回退为黑色。
fn color_u32(hex: &str) -> u32 {
    hex_to_rgb_u32(hex).unwrap_or(0)
}

/// 最小应用壳占位视图。
///
/// 持有当前主题、语言与选中的导航项；渲染一个静态壳骨架。
pub struct AppShell {
    theme: ChironTheme,
    lang: Lang,
    active: Msg,
}

impl AppShell {
    /// 按主题名与语言创建壳视图。
    ///
    /// 默认选中侧栏第一项（首页）。
    pub fn new(theme: ThemeName, lang: Lang) -> Self {
        Self {
            theme: theme_for(theme),
            lang,
            active: NAV_ITEMS.first().copied().unwrap_or(Msg::NavHome),
        }
    }

    /// 当前主题。
    pub fn theme(&self) -> &ChironTheme {
        &self.theme
    }

    /// 切换主题（`Chiron Light` / `Chiron Dark`）。
    pub fn set_theme(&mut self, name: ThemeName) {
        self.theme = theme_for(name);
    }

    /// 当前语言。
    pub fn lang(&self) -> Lang {
        self.lang
    }

    /// 切换语言；`ar` 由 [`Lang::is_rtl`] 标记为 RTL。
    pub fn set_lang(&mut self, lang: Lang) {
        self.lang = lang;
    }

    /// 当前选中的导航项。
    pub fn active(&self) -> Msg {
        self.active
    }

    /// 选中一个导航项（后续由侧栏点击/命令面板调用）。
    pub fn select(&mut self, msg: Msg) {
        self.active = msg;
    }

    /// 顶部标题栏：应用名 + 当前主题名。
    fn title_bar(&self) -> impl IntoElement {
        div()
            .h_flex()
            .w_full()
            .flex_none()
            .h(px(TITLE_BAR_HEIGHT))
            .px_3()
            .gap_2()
            .bg(gpui_kit::rgb(color_u32(self.theme.base)))
            .child(Label::new(tr(self.lang, Msg::AppName)))
            .child(Label::new(self.theme.name.display_name()))
    }

    /// 单个导航项（选中项用 `selection` 底色与 `text` 前景，其余用 `muted`）。
    fn nav_item(&self, msg: Msg) -> impl IntoElement {
        let is_active = self.active == msg;
        let background = if is_active {
            self.theme.selection
        } else {
            self.theme.surface
        };
        let foreground = if is_active {
            self.theme.text
        } else {
            self.theme.muted
        };

        div()
            .h_flex()
            .w_full()
            .gap_2()
            .px_3()
            .py_2()
            .rounded_md()
            .bg(gpui_kit::rgb(color_u32(background)))
            .text_sm()
            .text_color(gpui_kit::rgb(color_u32(foreground)))
            .child(gpui_kit::SharedString::from(tr(self.lang, msg)))
    }

    /// 左侧导航列。
    fn sidebar(&self) -> impl IntoElement {
        div()
            .v_flex()
            .flex_none()
            .h_full()
            .w(px(SIDEBAR_WIDTH))
            .p_3()
            .gap_1()
            .bg(gpui_kit::rgb(color_u32(self.theme.surface)))
            .children(NAV_ITEMS.iter().map(|msg| self.nav_item(*msg)))
    }

    /// 主区域空态：欢迎语 + 主按钮占位。
    fn main_area(&self) -> impl IntoElement {
        div()
            .v_flex()
            .flex_1()
            .h_full()
            .items_center()
            .justify_center()
            .gap_4()
            .bg(gpui_kit::rgb(color_u32(self.theme.bg)))
            .child(Label::new(tr(self.lang, Msg::Welcome)))
            .child(Label::new(tr(self.lang, Msg::FirstRun)))
            .child(
                Button::new("placeholder-primary")
                    .primary()
                    .label(tr(self.lang, Msg::NewSession))
                    // 交互接入（`cx.listener` / 动作分发）在下一批次替换占位闭包。
                    .on_click(|_, _, _| {}),
            )
    }

    /// 底部状态栏：主题名 + 语言标签 + 就绪状态。
    fn status_bar(&self) -> impl IntoElement {
        div()
            .h_flex()
            .w_full()
            .flex_none()
            .h(px(STATUS_BAR_HEIGHT))
            .px_3()
            .gap_3()
            .bg(gpui_kit::rgb(color_u32(self.theme.base)))
            .text_xs()
            .text_color(gpui_kit::rgb(color_u32(self.theme.muted)))
            .child(gpui_kit::SharedString::from(
                self.theme.name.display_name(),
            ))
            .child(gpui_kit::SharedString::from(self.lang.tag()))
            .child(gpui_kit::SharedString::from(tr(self.lang, Msg::Completed)))
    }
}

impl Render for AppShell {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
            .v_flex()
            .size_full()
            .bg(gpui_kit::rgb(color_u32(self.theme.bg)))
            .child(self.title_bar())
            .child(
                div()
                    .flex()
                    .flex_row()
                    .flex_1()
                    .w_full()
                    .child(self.sidebar())
                    .child(self.main_area()),
            )
            .child(self.status_bar())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_shell_starts_on_home_with_requested_theme_and_language() {
        let shell = AppShell::new(ThemeName::ChironDark, Lang::ZhCn);
        assert_eq!(shell.active(), Msg::NavHome);
        assert_eq!(shell.lang(), Lang::ZhCn);
        assert!(shell.theme().is_dark());
        assert_eq!(shell.theme().name, ThemeName::ChironDark);
    }

    #[test]
    fn theme_and_language_switching_updates_state() {
        let mut shell = AppShell::new(ThemeName::ChironLight, Lang::EnUs);
        assert!(!shell.theme().is_dark());

        shell.set_theme(ThemeName::ChironDark);
        shell.set_lang(Lang::Ar);
        shell.select(Msg::NavChat);

        assert!(shell.theme().is_dark());
        assert_eq!(shell.theme().name, ThemeName::ChironDark);
        assert!(shell.lang().is_rtl());
        assert_eq!(shell.active(), Msg::NavChat);
    }

    #[test]
    fn nav_items_cover_every_navigation_message_once() {
        let mut keys: Vec<&str> = NAV_ITEMS.iter().map(|msg| msg.key()).collect();
        let total = keys.len();
        keys.sort_unstable();
        keys.dedup();
        assert_eq!(total, keys.len(), "侧栏导航存在重复项");
        assert_eq!(total, 16, "侧栏导航项数量与契约不一致");

        for msg in NAV_ITEMS {
            assert!(
                msg.key().starts_with("nav."),
                "侧栏只应包含导航类文案，实际为 {}",
                msg.key()
            );
        }
    }

    #[test]
    fn color_helper_maps_tokens_to_rgb() {
        assert_eq!(color_u32("#FFFFFF"), 0x00FF_FFFF);
        assert_eq!(color_u32("#000000"), 0);
        // 非法令牌回退为黑色而不是 panic。
        assert_eq!(color_u32("not-a-color"), 0);
        // 带 alpha 的令牌只取 RGB 部分。
        assert_eq!(color_u32("#0B0E1280"), 0x000B_0E12);
    }
}
