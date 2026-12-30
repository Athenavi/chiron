//! DSH 按钮与图标按钮。
//!
//! 规格来自 DSH `Button.module.css`：md 高 36 / R9 / 水平 14 / 14·22 字号，
//! sm 高 28 / R6 / 水平 10 / 12·18；单色反白主按钮（填充 `button.primary_fill`，
//! 文字 `label.primary_foreground`）；ghost/outline 的 hover 用
//! `interactive.hover`，active 用 `interactive.active`；outline 是 0.5px
//! `border.l3`；禁用 `opacity .4`。danger 采用 DSH 危险菜单项的语义
//! （`accessible.error` 文字 + `interactive.hover_danger` hover），不虚构红色填充主按钮。

use std::rc::Rc;

use gpui_kit::prelude::{
    FluentBuilder as _, InteractiveElement as _, StatefulInteractiveElement as _,
};
use gpui_kit::*;

use crate::dsh_theme::DshPalette as Palette;
use crate::dsh_tokens::{
    DSH_HAIRLINE_WIDTH, DSH_RADIUS_MD, DSH_RADIUS_SM, DSH_TYPE_CONTROL, DSH_TYPE_SMALL,
    DshTypeStyle,
};
use crate::icons::{Icon, IconKind};

use super::{color, focus_key, focus_ring, keyed_focus_handle};

/// DSH 按钮视觉变体。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ButtonVariant {
    /// 单色反白主按钮（浅色黑底白字，深色白底黑字）。
    Primary,
    /// 无边框、无底色，hover/active 时显示交互填充。
    Ghost,
    /// 0.5px 发丝边框，hover 显示交互填充。
    Outline,
    /// 危险动作：危险文字色与危险 hover 填充（不虚构红色填充主按钮）。
    Danger,
}

/// DSH 按钮尺寸。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ButtonSize {
    /// H28 / R6 / 水平 10 / 12·18。
    Sm,
    /// H36 / R9 / 水平 14 / 14·22。
    Md,
}

/// 由纯函数选择出的按钮视觉参数。
///
/// 颜色保持令牌字符串（而不是 GPUI 颜色）以便无窗口测试直接断言 token 选择；
/// `background`/`hover_background`/`active_background`/`border` 为 `None` 表示不设置。
#[derive(Debug, Clone, PartialEq)]
pub struct ButtonStyle {
    /// 固定高度（px）。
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
    /// 字重（400/500/...）。
    pub font_weight: u16,
    /// 默认背景。
    pub background: Option<&'static str>,
    /// hover 背景。
    pub hover_background: Option<&'static str>,
    /// active 背景。
    pub active_background: Option<&'static str>,
    /// 文字/图标颜色。
    pub foreground: &'static str,
    /// 边框颜色。
    pub border: Option<&'static str>,
    /// 边框宽度（px）。
    pub border_width: f32,
    /// 键盘焦点环颜色（业务蓝）。
    pub focus: &'static str,
    /// 整体不透明度；禁用为 0.4。
    pub opacity: f32,
    /// 推导该样式的 DSH 字体角色。
    pub text_role: DshTypeStyle,
}

/// 选择 DSH 按钮样式。
///
/// 纯函数，不读取 GPUI 主题或全局状态。
pub fn button_style(
    variant: ButtonVariant,
    size: ButtonSize,
    palette: Palette,
    disabled: bool,
) -> ButtonStyle {
    let (height, radius, padding_x, text_role) = match size {
        ButtonSize::Sm => (28.0, DSH_RADIUS_SM, 10.0, DSH_TYPE_SMALL),
        ButtonSize::Md => (36.0, DSH_RADIUS_MD, 14.0, DSH_TYPE_CONTROL),
    };
    let (background, hover_background, active_background, foreground, border) = match variant {
        ButtonVariant::Primary => (
            Some(palette.button.primary_fill),
            Some(palette.button.primary_hover),
            Some(palette.button.primary_hover),
            palette.label.primary_foreground,
            None,
        ),
        ButtonVariant::Ghost => (
            None,
            Some(palette.interactive.hover),
            Some(palette.interactive.active),
            palette.label.primary,
            None,
        ),
        ButtonVariant::Outline => (
            None,
            Some(palette.interactive.hover),
            Some(palette.interactive.active),
            palette.label.primary,
            Some(palette.border.l3),
        ),
        ButtonVariant::Danger => (
            None,
            Some(palette.interactive.hover_danger),
            Some(palette.interactive.hover_danger),
            palette.accessible.error,
            None,
        ),
    };
    ButtonStyle {
        height,
        radius,
        padding_x,
        gap: 4.0,
        icon_size: 16.0,
        font_size: text_role.size_px,
        line_height: text_role.line_height_px,
        font_weight: text_role.weight,
        background,
        hover_background,
        active_background,
        foreground,
        border,
        border_width: DSH_HAIRLINE_WIDTH,
        focus: palette.state.business_primary,
        opacity: if disabled { 0.4 } else { 1.0 },
        text_role,
    }
}

type ClickHandler = Rc<dyn Fn(&ClickEvent, &mut Window, &mut App)>;

/// 自建的有状态按钮（hover/active/focus/键盘 Enter·Space 激活）。
#[derive(IntoElement)]
pub struct Button {
    id: SharedString,
    palette: Palette,
    variant: ButtonVariant,
    size: ButtonSize,
    label: Option<SharedString>,
    icon: Option<IconKind>,
    disabled: bool,
    aria_label: Option<SharedString>,
    accessibility_id: Option<SharedString>,
    on_click: Option<ClickHandler>,
}

impl Button {
    fn with_variant(id: impl Into<SharedString>, palette: Palette, variant: ButtonVariant) -> Self {
        Self {
            id: id.into(),
            palette,
            variant,
            size: ButtonSize::Md,
            label: None,
            icon: None,
            disabled: false,
            aria_label: None,
            accessibility_id: None,
            on_click: None,
        }
    }

    /// 主按钮：DSH 单色反白填充。
    pub fn primary(id: impl Into<SharedString>, palette: Palette) -> Self {
        Self::with_variant(id, palette, ButtonVariant::Primary)
    }

    /// Ghost 按钮（默认变体）。
    pub fn ghost(id: impl Into<SharedString>, palette: Palette) -> Self {
        Self::with_variant(id, palette, ButtonVariant::Ghost)
    }

    /// 发丝线描边按钮。
    pub fn outline(id: impl Into<SharedString>, palette: Palette) -> Self {
        Self::with_variant(id, palette, ButtonVariant::Outline)
    }

    /// 危险动作按钮。
    pub fn danger(id: impl Into<SharedString>, palette: Palette) -> Self {
        Self::with_variant(id, palette, ButtonVariant::Danger)
    }

    /// 默认构造：ghost + md。使用 [`Button::primary`] 等构造器可显式指定变体。
    pub fn new(id: impl Into<SharedString>, palette: Palette) -> Self {
        Self::with_variant(id, palette, ButtonVariant::Ghost)
    }

    /// 按钮文字。
    pub fn label(mut self, label: impl Into<SharedString>) -> Self {
        self.label = Some(label.into());
        self
    }

    /// 前置线性图标。
    pub fn icon(mut self, icon: IconKind) -> Self {
        self.icon = Some(icon);
        self
    }

    /// 覆盖视觉变体。
    pub fn variant(mut self, variant: ButtonVariant) -> Self {
        self.variant = variant;
        self
    }

    /// 覆盖尺寸。
    pub fn size(mut self, size: ButtonSize) -> Self {
        self.size = size;
        self
    }

    /// 禁用：opacity .4，不绑定点击、不进入 Tab 序、不显示指针。
    pub fn disabled(mut self, disabled: bool) -> Self {
        self.disabled = disabled;
        self
    }

    /// 可访问名称；缺省依次回退到文字、id。仅图标按钮请使用 [`IconButton`]。
    pub fn aria_label(mut self, label: impl Into<SharedString>) -> Self {
        self.aria_label = Some(label.into());
        self
    }

    /// 可访问性 id；缺省等于元素 id。
    pub fn accessibility_id(mut self, id: impl Into<SharedString>) -> Self {
        self.accessibility_id = Some(id.into());
        self
    }

    /// 点击回调。可直接传入 `cx.listener(...)`。
    pub fn on_click(
        mut self,
        handler: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_click = Some(Rc::new(handler));
        self
    }

    /// 当前变体（供测试/组合组件读取）。
    pub fn variant_value(&self) -> ButtonVariant {
        self.variant
    }

    /// 当前尺寸（供测试/组合组件读取）。
    pub fn size_value(&self) -> ButtonSize {
        self.size
    }

    /// 是否禁用（供测试/组合组件读取）。
    pub fn is_disabled(&self) -> bool {
        self.disabled
    }

    fn into_content(self) -> ButtonContent {
        ButtonContent {
            id: self.id,
            palette: self.palette,
            variant: self.variant,
            size: self.size,
            label: self.label,
            icon: self.icon,
            disabled: self.disabled,
            aria_label: self.aria_label,
            accessibility_id: self.accessibility_id,
            on_click: self.on_click,
            icon_only: false,
        }
    }
}

/// 仅图标按钮。
///
/// 与 [`Button`] 共用同一套变体/尺寸与状态语义，但为正方形（H28/H36），
/// 且构造时必须提供可访问名称（`aria_label`），避免无标签的纯图标按钮。
#[derive(IntoElement)]
pub struct IconButton {
    id: SharedString,
    palette: Palette,
    icon: IconKind,
    aria_label: SharedString,
    variant: ButtonVariant,
    size: ButtonSize,
    disabled: bool,
    accessibility_id: Option<SharedString>,
    on_click: Option<ClickHandler>,
}

impl IconButton {
    /// 新建图标按钮，默认 ghost + md。`aria_label` 为必填。
    pub fn new(
        id: impl Into<SharedString>,
        palette: Palette,
        icon: IconKind,
        aria_label: impl Into<SharedString>,
    ) -> Self {
        Self {
            id: id.into(),
            palette,
            icon,
            aria_label: aria_label.into(),
            variant: ButtonVariant::Ghost,
            size: ButtonSize::Md,
            disabled: false,
            accessibility_id: None,
            on_click: None,
        }
    }

    /// 覆盖视觉变体。
    pub fn variant(mut self, variant: ButtonVariant) -> Self {
        self.variant = variant;
        self
    }

    /// 覆盖尺寸。
    pub fn size(mut self, size: ButtonSize) -> Self {
        self.size = size;
        self
    }

    /// 禁用状态。
    pub fn disabled(mut self, disabled: bool) -> Self {
        self.disabled = disabled;
        self
    }

    /// 可访问性 id；缺省等于元素 id。
    pub fn accessibility_id(mut self, id: impl Into<SharedString>) -> Self {
        self.accessibility_id = Some(id.into());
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

    /// 可访问名称（永远存在）。
    pub fn aria_label_value(&self) -> &SharedString {
        &self.aria_label
    }

    /// 当前图标。
    pub fn icon_value(&self) -> IconKind {
        self.icon
    }

    fn into_content(self) -> ButtonContent {
        ButtonContent {
            id: self.id,
            palette: self.palette,
            variant: self.variant,
            size: self.size,
            label: None,
            icon: Some(self.icon),
            disabled: self.disabled,
            aria_label: Some(self.aria_label),
            accessibility_id: self.accessibility_id,
            on_click: self.on_click,
            icon_only: true,
        }
    }
}

struct ButtonContent {
    id: SharedString,
    palette: Palette,
    variant: ButtonVariant,
    size: ButtonSize,
    label: Option<SharedString>,
    icon: Option<IconKind>,
    disabled: bool,
    aria_label: Option<SharedString>,
    accessibility_id: Option<SharedString>,
    on_click: Option<ClickHandler>,
    icon_only: bool,
}

fn render_button(content: ButtonContent, window: &mut Window, cx: &mut App) -> impl IntoElement {
    let ButtonContent {
        id,
        palette,
        variant,
        size,
        label,
        icon,
        disabled,
        aria_label,
        accessibility_id,
        on_click,
        icon_only,
    } = content;
    let style = button_style(variant, size, palette, disabled);
    let focus: FocusHandle = keyed_focus_handle(window, cx, focus_key("button", &id));
    let accessible_name = aria_label
        .or_else(|| label.clone())
        .unwrap_or_else(|| id.clone());
    let accessibility_id = accessibility_id.unwrap_or_else(|| id.clone());
    let hover = style.hover_background.map(color);
    let active = style.active_background.map(color);
    let foreground = color(style.foreground);
    let focus_color = color(style.focus);
    let icon_element = icon.map(|kind| Icon::new(kind).size(style.icon_size).color(foreground));

    div()
        .id(id)
        .accessibility_id(accessibility_id)
        .aria_label(accessible_name)
        .role(Role::Button)
        .flex()
        .flex_row()
        .items_center()
        .justify_center()
        .gap(px(style.gap))
        .h(px(style.height))
        .when(icon_only, |this| this.w(px(style.height)).px(px(0.)))
        .when(!icon_only, |this| this.px(px(style.padding_x)))
        .rounded(px(style.radius))
        .text_size(px(style.font_size))
        .line_height(px(style.line_height))
        .font_weight(FontWeight(style.font_weight as f32))
        .text_color(foreground)
        .opacity(style.opacity)
        .when_some(style.background, |this, hex| this.bg(color(hex)))
        .when_some(style.border, |this, hex| {
            this.border(px(style.border_width)).border_color(color(hex))
        })
        .when(!disabled, |this| {
            this.track_focus(&focus)
                .tab_index(0)
                .cursor_pointer()
                .focus_visible(move |s| s.shadow(vec![focus_ring(focus_color)]))
                .when_some(hover, |this, hover| this.hover(move |s| s.bg(hover)))
                .when_some(active, |this, active| this.active(move |s| s.bg(active)))
                .when_some(on_click, move |this, handler| {
                    this.on_click(move |event, window, cx| handler(event, window, cx))
                })
        })
        .when_some(icon_element, |this, icon| this.child(icon))
        .when_some(label, |this, label| this.child(label))
}

impl RenderOnce for Button {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        render_button(self.into_content(), window, cx)
    }
}

impl RenderOnce for IconButton {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        render_button(self.into_content(), window, cx)
    }
}

#[cfg(test)]
mod tests {
    use super::{Button, ButtonSize, ButtonVariant, IconButton, button_style};
    use crate::dsh_theme::{DSH_DARK, DSH_LIGHT};
    use crate::dsh_tokens::{DSH_HAIRLINE_WIDTH, DSH_RADIUS_MD, DSH_RADIUS_SM};
    use crate::icons::IconKind;

    #[test]
    fn md_button_uses_dsh_36_9_14() {
        let style = button_style(
            ButtonVariant::Primary,
            ButtonSize::Md,
            DSH_LIGHT.palette,
            false,
        );
        assert_eq!(style.height, 36.0);
        assert_eq!(style.radius, DSH_RADIUS_MD);
        assert_eq!(style.radius, 9.0);
        assert_eq!(style.padding_x, 14.0);
        assert_eq!(style.gap, 4.0);
        assert_eq!(style.font_size, 14.0);
        assert_eq!(style.line_height, 22.0);
        assert_eq!(style.font_weight, 400);
        assert_eq!(style.icon_size, 16.0);
    }

    #[test]
    fn sm_button_uses_dsh_28_6_10_and_small_type() {
        let style = button_style(
            ButtonVariant::Outline,
            ButtonSize::Sm,
            DSH_LIGHT.palette,
            false,
        );
        assert_eq!(style.height, 28.0);
        assert_eq!(style.radius, DSH_RADIUS_SM);
        assert_eq!(style.radius, 6.0);
        assert_eq!(style.padding_x, 10.0);
        assert_eq!(style.font_size, 12.0);
        assert_eq!(style.line_height, 18.0);
    }

    #[test]
    fn primary_button_is_monochrome_in_large_and_dark() {
        let light = button_style(
            ButtonVariant::Primary,
            ButtonSize::Md,
            DSH_LIGHT.palette,
            false,
        );
        assert_eq!(
            light.background,
            Some(DSH_LIGHT.palette.button.primary_fill)
        );
        assert_eq!(light.foreground, DSH_LIGHT.palette.label.primary_foreground);
        assert_eq!(
            light.hover_background,
            Some(DSH_LIGHT.palette.button.primary_hover)
        );
        assert_eq!(
            light.active_background,
            Some(DSH_LIGHT.palette.button.primary_hover)
        );
        assert_eq!(light.border, None);

        let dark = button_style(
            ButtonVariant::Primary,
            ButtonSize::Md,
            DSH_DARK.palette,
            false,
        );
        assert_eq!(dark.background, Some(DSH_DARK.palette.button.primary_fill));
        assert_eq!(dark.foreground, DSH_DARK.palette.label.primary_foreground);
        assert_ne!(dark.background, light.background);
        assert_ne!(dark.foreground, light.foreground);
    }

    #[test]
    fn ghost_and_outline_follow_interactive_and_hairline_tokens() {
        let palette = DSH_LIGHT.palette;
        let ghost = button_style(ButtonVariant::Ghost, ButtonSize::Md, palette, false);
        assert_eq!(ghost.background, None);
        assert_eq!(ghost.hover_background, Some(palette.interactive.hover));
        assert_eq!(ghost.active_background, Some(palette.interactive.active));
        assert_eq!(ghost.border, None);
        assert_eq!(ghost.foreground, palette.label.primary);

        let outline = button_style(ButtonVariant::Outline, ButtonSize::Sm, palette, false);
        assert_eq!(outline.background, None);
        assert_eq!(outline.border, Some(palette.border.l3));
        assert_eq!(outline.border_width, DSH_HAIRLINE_WIDTH);
        assert_eq!(outline.foreground, palette.label.primary);
    }

    #[test]
    fn danger_uses_accessible_text_and_danger_hover() {
        let palette = DSH_DARK.palette;
        let danger = button_style(ButtonVariant::Danger, ButtonSize::Md, palette, false);
        assert_eq!(danger.foreground, palette.accessible.error);
        assert_eq!(
            danger.hover_background,
            Some(palette.interactive.hover_danger)
        );
        assert_eq!(
            danger.active_background,
            Some(palette.interactive.hover_danger)
        );
        assert_eq!(danger.background, None);
    }

    #[test]
    fn focus_uses_business_primary_and_disabled_is_0_4() {
        for theme in [DSH_LIGHT, DSH_DARK] {
            let enabled =
                button_style(ButtonVariant::Primary, ButtonSize::Md, theme.palette, false);
            assert_eq!(enabled.focus, theme.palette.state.business_primary);
            assert_eq!(enabled.opacity, 1.0);

            let disabled =
                button_style(ButtonVariant::Primary, ButtonSize::Md, theme.palette, true);
            assert_eq!(disabled.opacity, 0.4);
            assert_eq!(disabled.focus, theme.palette.state.business_primary);
        }
    }

    #[test]
    fn builders_carry_variant_size_and_disabled_state() {
        let palette = DSH_LIGHT.palette;
        let button = Button::primary("send", palette)
            .label("Send")
            .icon(IconKind::Send)
            .size(ButtonSize::Sm)
            .disabled(true);
        assert_eq!(button.variant_value(), ButtonVariant::Primary);
        assert_eq!(button.size_value(), ButtonSize::Sm);
        assert!(button.is_disabled());

        let icon_button = IconButton::new("close", palette, IconKind::Close, "Close")
            .variant(ButtonVariant::Ghost);
        assert_eq!(icon_button.aria_label_value().as_ref(), "Close");
        assert_eq!(icon_button.icon_value(), IconKind::Close);
    }
}
