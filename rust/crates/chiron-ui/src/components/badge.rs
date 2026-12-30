//! DSH Pill / Tag（徽标）原语。
//!
//! - [`Pill`]：`Pill.module.css` 的 24px 胶囊，H24 / 水平 8 / 12·18 / R999，
//!   默认 `bg.layer_2` + `label.secondary`；可交互、可 active（`button.ghost_active_*`）。
//! - [`Badge`]：`Tag.module.css` 的 19px 胶囊，padding 1×8 / 11·17 / 500；
//!   支持 neutral/quiet/outline/solid 与四种状态色。
//!
//! # 可访问性偏离
//!
//! DSH Tag 的状态色用 `color-mix()` 取 `state.*-primary` 的文字色；其中 success/warning
//! 在浅色底上不满足小字号 AA。本层使用已通过对比度契约的 `accessible.*` 文本色，
//! 底色使用同一状态族的 `state.*-tertiary`（danger 使用 `interactive.hover_danger`），
//! 不伪造 `color-mix()` 的中间值。这是主题文档中已声明的 Chiron 可访问性扩展。

use std::rc::Rc;

use gpui_kit::prelude::{
    FluentBuilder as _, InteractiveElement as _, StatefulInteractiveElement as _,
};
use gpui_kit::*;

use crate::dsh_theme::DshPalette as Palette;
use crate::dsh_tokens::{DSH_HAIRLINE_WIDTH, DshTypeStyle};
use crate::icons::{Icon, IconKind};

use super::{color, focus_key, focus_ring, keyed_focus_handle};

/// 徽标色调（对应 DSH Tag 的 tone）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BadgeTone {
    /// `bg.module_platform` + `label.secondary`。
    Neutral,
    /// 透明底 + `label.tertiary`。
    Quiet,
    /// 0.5px `border.l4` 描边 + `label.tertiary`。
    Outline,
    /// `label.primary` 填充 + `bg.layer_3` 文字。
    Solid,
    /// 成功状态浅底 + AA 安全成功文字。
    Success,
    /// 信息状态浅底 + AA 安全信息蓝。
    Info,
    /// 警告状态浅底 + AA 安全警告文字。
    Warning,
    /// 危险状态浅底 + AA 安全危险文字。
    Danger,
}

/// 由纯函数选择出的徽标视觉参数（固定 11·17 / 500 几何）。
#[derive(Debug, Clone, PartialEq)]
pub struct BadgeStyle {
    /// 高度（px）。
    pub height: f32,
    /// 圆角（px），999 表示胶囊。
    pub radius: f32,
    /// 水平内边距（px）。
    pub padding_x: f32,
    /// 垂直内边距（px）。
    pub padding_y: f32,
    /// 图标与文字间距（px）。
    pub gap: f32,
    /// 图标边长（px）。
    pub icon_size: f32,
    /// 字号（px）。
    pub font_size: f32,
    /// 行高（px）。
    pub line_height: f32,
    /// 字重。
    pub font_weight: u16,
    /// 背景。
    pub background: Option<&'static str>,
    /// 文字。
    pub foreground: &'static str,
    /// 边框色。
    pub border: Option<&'static str>,
    /// 边框宽度（px）。
    pub border_width: f32,
}

impl BadgeTone {
    fn colors(
        self,
        palette: Palette,
    ) -> (Option<&'static str>, &'static str, Option<&'static str>) {
        match self {
            BadgeTone::Neutral => (
                Some(palette.bg.module_platform),
                palette.label.secondary,
                None,
            ),
            BadgeTone::Quiet => (None, palette.label.tertiary, None),
            BadgeTone::Outline => (None, palette.label.tertiary, Some(palette.border.l4)),
            BadgeTone::Solid => (Some(palette.label.primary), palette.bg.layer_3, None),
            BadgeTone::Success => (
                Some(palette.state.success_tertiary),
                palette.accessible.success,
                None,
            ),
            BadgeTone::Info => (
                Some(palette.state.business_tertiary),
                palette.accessible.info,
                None,
            ),
            BadgeTone::Warning => (
                Some(palette.state.warn_tertiary),
                palette.accessible.warning,
                None,
            ),
            BadgeTone::Danger => (
                Some(palette.interactive.hover_danger),
                palette.accessible.error,
                None,
            ),
        }
    }
}

/// 选择 DSH Tag 徽标样式。
pub fn badge_style(tone: BadgeTone, palette: Palette) -> BadgeStyle {
    let (background, foreground, border) = tone.colors(palette);
    BadgeStyle {
        height: 19.0,
        radius: 999.0,
        padding_x: 8.0,
        padding_y: 1.0,
        gap: 4.0,
        icon_size: 12.0,
        font_size: 11.0,
        line_height: 17.0,
        font_weight: 500,
        background,
        foreground,
        border,
        border_width: DSH_HAIRLINE_WIDTH,
    }
}

/// 静态状态徽标（无交互）。需要可点击胶囊请用 [`Pill`]。
#[derive(IntoElement)]
pub struct Badge {
    palette: Palette,
    label: SharedString,
    tone: BadgeTone,
    icon: Option<IconKind>,
}

impl Badge {
    /// 新建徽标，默认 [`BadgeTone::Neutral`]。
    pub fn new(palette: Palette, label: impl Into<SharedString>) -> Self {
        Self {
            palette,
            label: label.into(),
            tone: BadgeTone::Neutral,
            icon: None,
        }
    }

    /// 设置色调。
    pub fn tone(mut self, tone: BadgeTone) -> Self {
        self.tone = tone;
        self
    }

    /// 前置小图标（12px）。
    pub fn icon(mut self, icon: IconKind) -> Self {
        self.icon = Some(icon);
        self
    }

    /// 当前色调（供测试/组合组件读取）。
    pub fn tone_value(&self) -> BadgeTone {
        self.tone
    }
}

impl RenderOnce for Badge {
    fn render(self, _window: &mut Window, _cx: &mut App) -> impl IntoElement {
        let style = badge_style(self.tone, self.palette);
        let foreground = color(style.foreground);
        let icon = self
            .icon
            .map(|kind| Icon::new(kind).size(style.icon_size).color(foreground));
        div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(style.gap))
            .h(px(style.height))
            .px(px(style.padding_x))
            .py(px(style.padding_y))
            .rounded_full()
            .text_size(px(style.font_size))
            .line_height(px(style.line_height))
            .font_weight(FontWeight(style.font_weight as f32))
            .text_color(foreground)
            .when_some(style.background, |this, hex| this.bg(color(hex)))
            .when_some(style.border, |this, hex| {
                this.border(px(style.border_width)).border_color(color(hex))
            })
            .when_some(icon, |this, icon| this.child(icon))
            .child(self.label)
    }
}

/// Pill 的视觉参数（H24 / R999 / 12·18；可交互/active/禁用）。
#[derive(Debug, Clone, PartialEq)]
pub struct PillStyle {
    /// 高度（px）。
    pub height: f32,
    /// 圆角（px）。
    pub radius: f32,
    /// 水平内边距（px）。
    pub padding_x: f32,
    /// 图标与文字间距（px）。
    pub gap: f32,
    /// 图标边长（px）。
    pub icon_size: f32,
    /// 字号（px）。
    pub font_size: f32,
    /// 行高（px）。
    pub line_height: f32,
    /// 默认背景。
    pub background: Option<&'static str>,
    /// hover 背景。
    pub hover_background: Option<&'static str>,
    /// 文字。
    pub foreground: &'static str,
    /// 边框色。
    pub border: Option<&'static str>,
    /// 边框宽度（px）。
    pub border_width: f32,
    /// 焦点环颜色。
    pub focus: &'static str,
    /// 禁用不透明度。
    pub opacity: f32,
    /// 推导该样式的字体角色（12·18）。
    pub text_role: DshTypeStyle,
}

/// 选择 DSH Pill 样式。
pub fn pill_style(palette: Palette, active: bool, disabled: bool) -> PillStyle {
    if active {
        PillStyle {
            height: 24.0,
            radius: 999.0,
            padding_x: 8.0,
            gap: 4.0,
            icon_size: 14.0,
            font_size: 12.0,
            line_height: 18.0,
            background: Some(palette.button.ghost_active_fill),
            hover_background: None,
            foreground: palette.label.primary,
            border: Some(palette.button.ghost_active_border),
            border_width: 1.0,
            focus: palette.state.business_primary,
            opacity: if disabled { 0.4 } else { 1.0 },
            text_role: crate::dsh_tokens::DSH_TYPE_SMALL,
        }
    } else {
        PillStyle {
            height: 24.0,
            radius: 999.0,
            padding_x: 8.0,
            gap: 4.0,
            icon_size: 14.0,
            font_size: 12.0,
            line_height: 18.0,
            background: Some(palette.bg.layer_2),
            hover_background: Some(palette.interactive.hover),
            foreground: palette.label.secondary,
            border: None,
            border_width: 0.0,
            focus: palette.state.business_primary,
            opacity: if disabled { 0.4 } else { 1.0 },
            text_role: crate::dsh_tokens::DSH_TYPE_SMALL,
        }
    }
}

type ClickHandler = Rc<dyn Fn(&ClickEvent, &mut Window, &mut App)>;

/// 可交互/可切换的 DSH Pill（24px 胶囊）。
#[derive(IntoElement)]
pub struct Pill {
    id: SharedString,
    palette: Palette,
    label: SharedString,
    icon: Option<IconKind>,
    active: bool,
    disabled: bool,
    on_click: Option<ClickHandler>,
}

impl Pill {
    /// 新建 Pill；默认为非 active、次级文本胶囊。绑定 `on_click` 后才可交互。
    pub fn new(
        id: impl Into<SharedString>,
        palette: Palette,
        label: impl Into<SharedString>,
    ) -> Self {
        Self {
            id: id.into(),
            palette,
            label: label.into(),
            icon: None,
            active: false,
            disabled: false,
            on_click: None,
        }
    }

    /// 是否选中（使用 ghost-active 填充与边框）。
    pub fn active(mut self, active: bool) -> Self {
        self.active = active;
        self
    }

    /// 禁用。
    pub fn disabled(mut self, disabled: bool) -> Self {
        self.disabled = disabled;
        self
    }

    /// 前置图标。
    pub fn icon(mut self, icon: IconKind) -> Self {
        self.icon = Some(icon);
        self
    }

    /// 点击回调。
    pub fn on_click(
        mut self,
        handler: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_click = Some(Rc::new(handler));
        self
    }

    /// 当前是否 active。
    pub fn is_active(&self) -> bool {
        self.active
    }

    /// 是否禁用。
    pub fn is_disabled(&self) -> bool {
        self.disabled
    }
}

impl RenderOnce for Pill {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let style = pill_style(self.palette, self.active, self.disabled);
        let interactive = self.on_click.is_some() && !self.disabled;
        let focus =
            interactive.then(|| keyed_focus_handle(window, cx, focus_key("pill", &self.id)));
        let foreground = color(style.foreground);
        let icon = self
            .icon
            .map(|kind| Icon::new(kind).size(style.icon_size).color(foreground));
        let hover = style.hover_background.map(color);
        let focus_color = color(style.focus);
        let on_click = self.on_click.filter(|_| interactive);
        div()
            .id(self.id)
            .aria_label(self.label.clone())
            .flex()
            .flex_row()
            .items_center()
            .gap(px(style.gap))
            .h(px(style.height))
            .px(px(style.padding_x))
            .rounded_full()
            .text_size(px(style.font_size))
            .line_height(px(style.line_height))
            .text_color(foreground)
            .opacity(style.opacity)
            .when_some(style.background, |this, hex| this.bg(color(hex)))
            .when_some(style.border, |this, hex| {
                this.border(px(style.border_width)).border_color(color(hex))
            })
            .when_some(icon, |this, icon| this.child(icon))
            .child(self.label)
            .when(interactive, |this| {
                let focus = focus.expect("interactive pill has a focus handle");
                this.role(Role::Button)
                    .aria_selected(self.active)
                    .track_focus(&focus)
                    .tab_index(0)
                    .cursor_pointer()
                    .focus_visible(move |s| s.shadow(vec![focus_ring(focus_color)]))
                    .when_some(hover, |this, hover| this.hover(move |s| s.bg(hover)))
                    .when_some(on_click, |this, handler| {
                        this.on_click(move |event, window, cx| handler(event, window, cx))
                    })
            })
    }
}

#[cfg(test)]
mod tests {
    use super::{Badge, BadgeTone, Pill, badge_style, pill_style};
    use crate::dsh_theme::{DSH_DARK, DSH_LIGHT};
    use crate::dsh_tokens::DSH_HAIRLINE_WIDTH;
    use crate::icons::IconKind;

    #[test]
    fn tag_geometry_matches_dsh_11_17_500() {
        let style = badge_style(BadgeTone::Neutral, DSH_LIGHT.palette);
        assert_eq!(style.height, 19.0);
        assert_eq!(style.radius, 999.0);
        assert_eq!(style.padding_x, 8.0);
        assert_eq!(style.padding_y, 1.0);
        assert_eq!(style.font_size, 11.0);
        assert_eq!(style.line_height, 17.0);
        assert_eq!(style.font_weight, 500);
    }

    #[test]
    fn tag_tones_select_dsh_and_accessible_tokens() {
        let palette = DSH_DARK.palette;
        let neutral = badge_style(BadgeTone::Neutral, palette);
        assert_eq!(neutral.background, Some(palette.bg.module_platform));
        assert_eq!(neutral.foreground, palette.label.secondary);

        let outline = badge_style(BadgeTone::Outline, palette);
        assert_eq!(outline.background, None);
        assert_eq!(outline.border, Some(palette.border.l4));
        assert_eq!(outline.border_width, DSH_HAIRLINE_WIDTH);
        assert_eq!(outline.foreground, palette.label.tertiary);

        let solid = badge_style(BadgeTone::Solid, palette);
        assert_eq!(solid.background, Some(palette.label.primary));
        assert_eq!(solid.foreground, palette.bg.layer_3);

        let quiet = badge_style(BadgeTone::Quiet, palette);
        assert_eq!(quiet.background, None);
        assert_eq!(quiet.foreground, palette.label.tertiary);
    }

    #[test]
    fn status_badges_use_aa_safe_text() {
        for theme in [DSH_LIGHT, DSH_DARK] {
            let palette = theme.palette;
            assert_eq!(
                badge_style(BadgeTone::Success, palette).foreground,
                palette.accessible.success
            );
            assert_eq!(
                badge_style(BadgeTone::Info, palette).foreground,
                palette.accessible.info
            );
            assert_eq!(
                badge_style(BadgeTone::Warning, palette).foreground,
                palette.accessible.warning
            );
            assert_eq!(
                badge_style(BadgeTone::Danger, palette).foreground,
                palette.accessible.error
            );
            assert_eq!(
                badge_style(BadgeTone::Success, palette).background,
                Some(palette.state.success_tertiary)
            );
            assert_eq!(
                badge_style(BadgeTone::Info, palette).background,
                Some(palette.state.business_tertiary)
            );
            assert_eq!(
                badge_style(BadgeTone::Warning, palette).background,
                Some(palette.state.warn_tertiary)
            );
            assert_eq!(
                badge_style(BadgeTone::Danger, palette).background,
                Some(palette.interactive.hover_danger)
            );
        }
    }

    #[test]
    fn pill_states_follow_dsh() {
        let palette = DSH_LIGHT.palette;
        let idle = pill_style(palette, false, false);
        assert_eq!(idle.height, 24.0);
        assert_eq!(idle.radius, 999.0);
        assert_eq!(idle.padding_x, 8.0);
        assert_eq!(idle.font_size, 12.0);
        assert_eq!(idle.line_height, 18.0);
        assert_eq!(idle.background, Some(palette.bg.layer_2));
        assert_eq!(idle.foreground, palette.label.secondary);
        assert_eq!(idle.hover_background, Some(palette.interactive.hover));
        assert_eq!(idle.border, None);
        assert_eq!(idle.opacity, 1.0);

        let active = pill_style(palette, true, false);
        assert_eq!(active.background, Some(palette.button.ghost_active_fill));
        assert_eq!(active.foreground, palette.label.primary);
        assert_eq!(active.border, Some(palette.button.ghost_active_border));
        assert_eq!(active.border_width, 1.0);
        assert_eq!(active.hover_background, None);
        assert_eq!(active.focus, palette.state.business_primary);
    }

    #[test]
    fn pill_interactive_states_and_builder() {
        let palette = DSH_LIGHT.palette;
        let disabled = pill_style(palette, false, true);
        assert_eq!(disabled.opacity, 0.4);
        let pill = Pill::new("tab.1", palette, "Chat")
            .active(true)
            .disabled(false)
            .icon(IconKind::Bot);
        assert!(pill.is_active());
        assert!(!pill.is_disabled());

        let badge = Badge::new(palette, "Beta").tone(BadgeTone::Info);
        assert_eq!(badge.tone_value(), BadgeTone::Info);
    }
}
