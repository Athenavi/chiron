//! DSH Menu（R12 表面、R9/34px 行、13·20、分隔/禁用/hover）。
//!
//! 规格来自 `Menu.module.css` 与 `MenuSurface.module.css`：列表 padding 4、
//! 圆角 12、行最小高 34、行内边距 6×8、行圆角 9、13·20、行间 gap 6、hover
//! `interactive.hover`、禁用 opacity .4、分隔线 0.5px `border.l2`、菜单标签 11·15
//! + 6×8 padding、最小宽 144 / 最大宽 360（均含 4px 外 padding）。
//!
//! # 降级
//!
//! DSH 菜单是 70%/64% 半透明表面 + `backdrop-filter: blur(40px)`。GPUI 没有背景
//! 模糊，直接用半透明色会让底下的代码/文本透出影响可读性，因此这里用不透明的
//! `bg.layer_2` 作为回退表面，并保留 DSH 的 prominent elevation 与 L1 发丝描边。
//! enter/dismiss 动画、anchor 定位、子菜单与搜索行不在本原语内；本组件只负责
//! 菜单表面与行/分隔/标签，位置由调用方的 Popover/anchored 布局决定。

use std::rc::Rc;

use gpui_kit::prelude::{
    FluentBuilder as _, InteractiveElement as _, StatefulInteractiveElement as _,
};
use gpui_kit::*;

use crate::dsh_theme::DshPalette as Palette;
use crate::dsh_tokens::{
    DSH_HAIRLINE_WIDTH, DSH_MENU_PADDING, DSH_RADIUS_LG, DSH_RADIUS_MD, DshElevationKind,
    DshTypeStyle,
};
use crate::icons::{Icon, IconKind};

use super::{color, elevation_shadows, focus_key, focus_ring, keyed_focus_handle};

type ClickHandler = Rc<dyn Fn(&ClickEvent, &mut Window, &mut App)>;

const DEFAULT_MENU_MAX_HEIGHT: f32 = 480.0;

/// 由纯函数选择出的菜单表面样式。
#[derive(Debug, Clone, PartialEq)]
pub struct MenuStyle {
    /// 外框圆角（px，12）。
    pub radius: f32,
    /// 外框 padding（px，4）。
    pub padding: f32,
    /// 最小宽度（px，144，含 padding）。
    pub min_width: f32,
    /// 最大宽度（px，360，含 padding）。
    pub max_width: f32,
    /// 表面背景（GPUI 回退：不透明 layer_2）。
    pub background: &'static str,
    /// Elevation 种类（prominent）。
    pub elevation: DshElevationKind,
    /// Elevation 首层发丝描边颜色（DSH 菜单为 L1）。
    pub elevation_stroke: &'static str,
    /// 菜单标签水平内边距（px，8）。
    pub label_padding_x: f32,
    /// 菜单标签垂直内边距（px，6）。
    pub label_padding_y: f32,
    /// 菜单标签字号（px，11）。
    pub label_font_size: f32,
    /// 菜单标签行高（px，15）。
    pub label_line_height: f32,
    /// 菜单标签颜色。
    pub label_color: &'static str,
    /// 分隔线颜色。
    pub separator_color: &'static str,
    /// 分隔线高度（px，0.5）。
    pub separator_height: f32,
    /// 默认最大高度（px，480；DSH 的视口公式在 GPUI 中的固定回退）。
    pub max_height: f32,
}

/// 选择 DSH 菜单表面样式。
pub fn menu_style(palette: Palette) -> MenuStyle {
    MenuStyle {
        radius: DSH_RADIUS_LG,
        padding: DSH_MENU_PADDING,
        min_width: 144.0,
        max_width: 360.0,
        background: palette.bg.layer_2,
        elevation: DshElevationKind::Prominent,
        elevation_stroke: palette.border.l1,
        label_padding_x: 8.0,
        label_padding_y: 6.0,
        label_font_size: 11.0,
        label_line_height: 15.0,
        label_color: palette.label.tertiary,
        separator_color: palette.border.l2,
        separator_height: DSH_HAIRLINE_WIDTH,
        max_height: DEFAULT_MENU_MAX_HEIGHT,
    }
}

/// 由纯函数选择出的菜单行样式（34px）。
#[derive(Debug, Clone, PartialEq)]
pub struct MenuItemStyle {
    /// 最小高度（px，34）。
    pub min_height: f32,
    /// 圆角（px，9）。
    pub radius: f32,
    /// 水平内边距（px，8）。
    pub padding_x: f32,
    /// 垂直内边距（px，6）。
    pub padding_y: f32,
    /// 图标/文字间距（px，6）。
    pub gap: f32,
    /// 图标边长（px，14）。
    pub icon_size: f32,
    /// 字号（px，13）。
    pub font_size: f32,
    /// 行高（px，20）。
    pub line_height: f32,
    /// 快捷键字号（px，11）。
    pub shortcut_font_size: f32,
    /// 快捷键行高（px，16）。
    pub shortcut_line_height: f32,
    /// 固定背景（选中时）；`None` 表示透明。
    pub background: Option<&'static str>,
    /// hover 背景。
    pub hover_background: &'static str,
    /// 选中背景。
    pub selected_background: &'static str,
    /// 文字。
    pub foreground: &'static str,
    /// 图标。
    pub icon_color: &'static str,
    /// 快捷键文字。
    pub shortcut_color: &'static str,
    /// 选中勾选图标颜色。
    pub check_color: &'static str,
    /// 焦点环颜色。
    pub focus: &'static str,
    /// 禁用不透明度（0.4）。
    pub opacity: f32,
    /// 推导的字号角色。
    pub text_role: DshTypeStyle,
}

/// 选择 DSH 菜单行样式。`danger` 时文字/图标使用 AA 安全的 `accessible.error`。
pub fn menu_item_style(palette: Palette, danger: bool, disabled: bool) -> MenuItemStyle {
    let hover_background = if danger {
        palette.interactive.hover_danger
    } else {
        palette.interactive.hover
    };
    MenuItemStyle {
        min_height: 34.0,
        radius: DSH_RADIUS_MD,
        padding_x: 8.0,
        padding_y: 6.0,
        gap: 6.0,
        icon_size: 14.0,
        font_size: 13.0,
        line_height: 20.0,
        shortcut_font_size: 11.0,
        shortcut_line_height: 16.0,
        background: None,
        hover_background,
        selected_background: hover_background,
        foreground: if danger {
            palette.accessible.error
        } else {
            palette.label.primary
        },
        icon_color: if danger {
            palette.accessible.error
        } else {
            palette.label.menu_icon
        },
        shortcut_color: palette.label.caption,
        check_color: palette.label.primary,
        focus: palette.state.business_primary,
        opacity: if disabled { 0.4 } else { 1.0 },
        text_role: crate::dsh_tokens::DSH_TYPE_COMPACT,
    }
}

/// 菜单表面。
#[derive(IntoElement)]
pub struct Menu {
    id: SharedString,
    palette: Palette,
    children: Vec<AnyElement>,
    max_height: Option<f32>,
}

impl Menu {
    /// 新建菜单表面。
    pub fn new(id: impl Into<SharedString>, palette: Palette) -> Self {
        Self {
            id: id.into(),
            palette,
            children: Vec::new(),
            max_height: Some(DEFAULT_MENU_MAX_HEIGHT),
        }
    }

    /// 追加子项（[`MenuItem`]、[`MenuSeparator`]、[`MenuLabel`] 等）。
    pub fn child(mut self, child: impl IntoElement) -> Self {
        self.children.push(child.into_any_element());
        self
    }

    /// 追加多个子项。
    pub fn children(mut self, children: impl IntoIterator<Item = impl IntoElement>) -> Self {
        self.children
            .extend(children.into_iter().map(IntoElement::into_any_element));
        self
    }

    /// 最大高度（px）；超过后纵向滚动。`None` 表示不限制。
    pub fn max_height(mut self, max_height: Option<f32>) -> Self {
        self.max_height = max_height;
        self
    }

    /// 当前最大高度。
    pub fn max_height_value(&self) -> Option<f32> {
        self.max_height
    }
}

impl RenderOnce for Menu {
    fn render(self, _window: &mut Window, _cx: &mut App) -> impl IntoElement {
        let style = menu_style(self.palette);
        div()
            .id(self.id)
            .role(Role::Menu)
            .occlude()
            .flex()
            .flex_col()
            .min_w(px(style.min_width))
            .max_w(px(style.max_width))
            .when_some(self.max_height, |this, max_height| {
                this.max_h(px(max_height)).overflow_y_scroll()
            })
            .p(px(style.padding))
            .rounded(px(style.radius))
            .bg(color(style.background))
            .shadow(elevation_shadows(
                self.palette,
                style.elevation,
                style.elevation_stroke,
            ))
            .children(self.children)
    }
}

/// 菜单行（默认可点击）。
#[derive(IntoElement)]
pub struct MenuItem {
    id: SharedString,
    palette: Palette,
    label: SharedString,
    icon: Option<IconKind>,
    shortcut: Option<SharedString>,
    disabled: bool,
    danger: bool,
    selected: bool,
    on_click: Option<ClickHandler>,
}

impl MenuItem {
    /// 新建菜单行。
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
            shortcut: None,
            disabled: false,
            danger: false,
            selected: false,
            on_click: None,
        }
    }

    /// 前置图标（14px）。
    pub fn icon(mut self, icon: IconKind) -> Self {
        self.icon = Some(icon);
        self
    }

    /// 右侧快捷键提示（11·16）。
    pub fn shortcut(mut self, shortcut: impl Into<SharedString>) -> Self {
        self.shortcut = Some(shortcut.into());
        self
    }

    /// 禁用：opacity .4，无 hover/点击/Tab。
    pub fn disabled(mut self, disabled: bool) -> Self {
        self.disabled = disabled;
        self
    }

    /// 危险动作（危险文字/图标与危险 hover）。
    pub fn danger(mut self, danger: bool) -> Self {
        self.danger = danger;
        self
    }

    /// 选中项（hover 表面 + 右侧 check）。
    pub fn selected(mut self, selected: bool) -> Self {
        self.selected = selected;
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

    /// 是否禁用。
    pub fn is_disabled(&self) -> bool {
        self.disabled
    }
}

impl RenderOnce for MenuItem {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let style = menu_item_style(self.palette, self.danger, self.disabled);
        let interactive = self.on_click.is_some() && !self.disabled;
        let focus =
            interactive.then(|| keyed_focus_handle(window, cx, focus_key("menu-item", &self.id)));
        let hover = color(style.hover_background);
        let selected_bg = color(style.selected_background);
        let focus_color = color(style.focus);
        let mut row = div()
            .id(self.id)
            .role(Role::MenuItem)
            .aria_label(self.label.clone())
            .aria_selected(self.selected)
            .flex()
            .flex_row()
            .items_center()
            .gap(px(style.gap))
            .min_h(px(style.min_height))
            .min_w_0()
            .px(px(style.padding_x))
            .py(px(style.padding_y))
            .rounded(px(style.radius))
            .text_size(px(style.font_size))
            .line_height(px(style.line_height))
            .text_color(color(style.foreground))
            .opacity(style.opacity)
            .when(self.selected, |this| this.bg(selected_bg))
            .when_some(self.icon, |this, kind| {
                this.child(
                    Icon::new(kind)
                        .size(style.icon_size)
                        .color(color(style.icon_color)),
                )
            })
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .child(self.label.clone()),
            )
            .when_some(self.shortcut, |this, shortcut| {
                this.child(
                    div()
                        .flex_none()
                        .text_size(px(style.shortcut_font_size))
                        .line_height(px(style.shortcut_line_height))
                        .text_color(color(style.shortcut_color))
                        .child(shortcut),
                )
            })
            .when(self.selected, |this| {
                this.child(
                    Icon::new(IconKind::Check)
                        .size(style.icon_size)
                        .color(color(style.check_color)),
                )
            });
        if interactive {
            let focus = focus.expect("interactive menu item has a focus handle");
            let on_click = self.on_click.clone();
            row = row
                .track_focus(&focus)
                .tab_index(0)
                .cursor_pointer()
                .hover(move |s| s.bg(hover))
                .focus_visible(move |s| s.shadow(vec![focus_ring(focus_color)]))
                .on_click(move |event, window, cx| {
                    if let Some(handler) = &on_click {
                        handler(event, window, cx);
                    }
                });
        }
        row
    }
}

/// 菜单分隔线（0.5px 发丝线、`border.l2`）。
#[derive(IntoElement)]
pub struct MenuSeparator {
    palette: Palette,
}

impl MenuSeparator {
    /// 新建分隔线。
    pub fn new(palette: Palette) -> Self {
        Self { palette }
    }
}

impl RenderOnce for MenuSeparator {
    fn render(self, _window: &mut Window, _cx: &mut App) -> impl IntoElement {
        let style = menu_style(self.palette);
        div()
            .w_full()
            .h(px(style.separator_height))
            .bg(color(style.separator_color))
    }
}

/// 菜单分组标签（11·15、`label.tertiary`、6×8 padding）。
#[derive(IntoElement)]
pub struct MenuLabel {
    palette: Palette,
    label: SharedString,
}

impl MenuLabel {
    /// 新建分组标签。
    pub fn new(palette: Palette, label: impl Into<SharedString>) -> Self {
        Self {
            palette,
            label: label.into(),
        }
    }
}

impl RenderOnce for MenuLabel {
    fn render(self, _window: &mut Window, _cx: &mut App) -> impl IntoElement {
        let style = menu_style(self.palette);
        div()
            .px(px(style.label_padding_x))
            .py(px(style.label_padding_y))
            .text_size(px(style.label_font_size))
            .line_height(px(style.label_line_height))
            .text_color(color(style.label_color))
            .child(self.label)
    }
}

#[cfg(test)]
mod tests {
    use super::{Menu, MenuItem, menu_item_style, menu_style};
    use crate::dsh_theme::{DSH_DARK, DSH_LIGHT};
    use crate::dsh_tokens::DshElevationKind;
    use crate::icons::IconKind;

    #[test]
    fn menu_surface_is_r12_with_4px_padding_and_l1_elevation_stroke() {
        let style = menu_style(DSH_LIGHT.palette);
        assert_eq!(style.radius, 12.0);
        assert_eq!(style.padding, 4.0);
        assert_eq!(style.min_width, 144.0);
        assert_eq!(style.max_width, 360.0);
        assert_eq!(style.elevation, DshElevationKind::Prominent);
        assert_eq!(style.elevation_stroke, DSH_LIGHT.palette.border.l1);
        assert_eq!(style.separator_height, 0.5);
        assert_eq!(style.separator_color, DSH_LIGHT.palette.border.l2);
        assert_eq!(style.label_font_size, 11.0);
        assert_eq!(style.label_line_height, 15.0);
        assert_eq!(style.label_padding_x, 8.0);
        assert_eq!(style.label_padding_y, 6.0);
        assert_eq!(style.max_height, 480.0);
    }

    #[test]
    fn menu_uses_an_opaque_layer_2_backing_instead_of_blurred_alpha() {
        for theme in [DSH_LIGHT, DSH_DARK] {
            let style = menu_style(theme.palette);
            assert_eq!(style.background, theme.palette.bg.layer_2);
            // 菜单 70%/64% 半透明表面没有 blur 时不可读，GPUI 明确改用不透明 layer_2。
            assert_ne!(style.background, theme.palette.bg.menu);
        }
    }

    #[test]
    fn menu_item_is_34px_r9_13_20() {
        let style = menu_item_style(DSH_LIGHT.palette, false, false);
        assert_eq!(style.min_height, 34.0);
        assert_eq!(style.radius, 9.0);
        assert_eq!(style.padding_x, 8.0);
        assert_eq!(style.padding_y, 6.0);
        assert_eq!(style.gap, 6.0);
        assert_eq!(style.icon_size, 14.0);
        assert_eq!(style.font_size, 13.0);
        assert_eq!(style.line_height, 20.0);
        assert_eq!(style.text_role.size_px, 13.0);
        assert_eq!(style.text_role.line_height_px, 20.0);
        assert_eq!(style.shortcut_font_size, 11.0);
        assert_eq!(style.shortcut_line_height, 16.0);
    }

    #[test]
    fn menu_item_hover_danger_disabled_and_selected_semantics() {
        for theme in [DSH_LIGHT, DSH_DARK] {
            let palette = theme.palette;
            let normal = menu_item_style(palette, false, false);
            assert_eq!(normal.hover_background, palette.interactive.hover);
            assert_eq!(normal.selected_background, palette.interactive.hover);
            assert_eq!(normal.foreground, palette.label.primary);
            assert_eq!(normal.icon_color, palette.label.menu_icon);
            assert_eq!(normal.shortcut_color, palette.label.caption);
            assert_eq!(normal.check_color, palette.label.primary);
            assert_eq!(normal.focus, palette.state.business_primary);
            assert_eq!(normal.opacity, 1.0);

            let danger = menu_item_style(palette, true, false);
            assert_eq!(danger.foreground, palette.accessible.error);
            assert_eq!(danger.icon_color, palette.accessible.error);
            assert_eq!(danger.hover_background, palette.interactive.hover_danger);
            assert_eq!(danger.selected_background, palette.interactive.hover_danger);

            let disabled = menu_item_style(palette, false, true);
            assert_eq!(disabled.opacity, 0.4);
        }
    }

    #[test]
    fn menu_builder_defaults_and_item_state() {
        let palette = DSH_LIGHT.palette;
        let menu = Menu::new("menu.1", palette);
        assert_eq!(menu.max_height_value(), Some(480.0));
        assert_eq!(
            Menu::new("menu.2", palette)
                .max_height(None)
                .max_height_value(),
            None
        );
        let item = MenuItem::new("menu.item.1", palette, "Settings")
            .icon(IconKind::Settings)
            .shortcut("Ctrl+,")
            .danger(true)
            .selected(true);
        assert!(!item.is_disabled());
    }
}
