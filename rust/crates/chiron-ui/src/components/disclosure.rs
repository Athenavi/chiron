//! DSH DisclosureRow（24px 流程/工具行 + 展开收起）。
//!
//! 对应 `DisclosureRow.module.css`：header 高 24、gap 8、leading 盒 16（图标 14）、
//! 图标与标题间距 6、标题 13·24、默认 `label.tertiary`、hover `label.secondary`。
//! 展开内容位于 header 下方 4px（`DSH_FLOW_GAP`）。
//!
//! 这是**受控组件**：`expanded` 由调用方维护，点击/键盘激活时回调 `on_toggle`，
//! 调用方更新状态后重新渲染。chevron 用内嵌 SVG（[`IconKind::ChevronRight`] /
//! [`IconKind::ChevronDown`]），不使用字体字符；DSH 的 hover 时图标淡出/chevron
//! 淡入（opacity 过渡）在 GPUI 中降级为直接显示 chevron，无动画。
//!
//! 根节点宽度 100%；title 行是独立可点击区域（`flex_1`），右侧 accessory 槽不触发
//! 展开/收起（例如复制按钮）。

use std::rc::Rc;

use gpui_kit::prelude::{
    FluentBuilder as _, InteractiveElement as _, StatefulInteractiveElement as _,
};
use gpui_kit::*;

use crate::dsh_theme::DshPalette as Palette;
use crate::dsh_tokens::{DSH_FLOW_ROW_HEIGHT, DSH_TYPE_FLOW, DshTypeStyle};
use crate::icons::{Icon, IconKind};

use super::{apply_type, color, focus_key, focus_ring, keyed_focus_handle};

type ToggleHandler = Rc<dyn Fn(&ClickEvent, &mut Window, &mut App)>;

/// 由纯函数选择出的 DisclosureRow 样式。
#[derive(Debug, Clone, PartialEq)]
pub struct DisclosureRowStyle {
    /// header 高度（px，24）。
    pub row_height: f32,
    /// header 与 accessory 的间距（px，8）。
    pub header_gap: f32,
    /// leading 图标盒与 title 的间距（px，6）。
    pub icon_gap: f32,
    /// leading 图标盒边长（px，16）。
    pub leading_box: f32,
    /// 图标边长（px，14）。
    pub icon_size: f32,
    /// 标题字体角色（13·24·400）。
    pub title_role: DshTypeStyle,
    /// 默认标题/图标颜色。
    pub title_color: &'static str,
    /// hover 标题/图标颜色。
    pub title_hover_color: &'static str,
    /// 展开内容与 header 的间距（px，4）。
    pub content_gap: f32,
    /// 焦点环颜色。
    pub focus: &'static str,
    /// 展开时的 chevron。
    pub chevron_expanded: IconKind,
    /// 收起时的 chevron。
    pub chevron_collapsed: IconKind,
}

/// 选择 DSH DisclosureRow 样式。
pub fn disclosure_row_style(palette: Palette) -> DisclosureRowStyle {
    DisclosureRowStyle {
        row_height: DSH_FLOW_ROW_HEIGHT,
        header_gap: 8.0,
        icon_gap: 6.0,
        leading_box: 16.0,
        icon_size: 14.0,
        title_role: DSH_TYPE_FLOW,
        title_color: palette.label.tertiary,
        title_hover_color: palette.label.secondary,
        content_gap: 4.0,
        focus: palette.state.business_primary,
        chevron_expanded: IconKind::ChevronDown,
        chevron_collapsed: IconKind::ChevronRight,
    }
}

/// 展开/收起对应的 chevron 图标（不依赖字体字符）。
pub const fn disclosure_row_chevron(expanded: bool) -> IconKind {
    if expanded {
        IconKind::ChevronDown
    } else {
        IconKind::ChevronRight
    }
}

/// 受控的 DSH 披露行。
#[derive(IntoElement)]
pub struct DisclosureRow {
    id: SharedString,
    palette: Palette,
    title: SharedString,
    leading: Option<IconKind>,
    title_expanded_icon: Option<IconKind>,
    chevron: bool,
    expanded: bool,
    accessory: Option<AnyElement>,
    content: Option<AnyElement>,
    on_toggle: Option<ToggleHandler>,
}

impl DisclosureRow {
    /// 新建披露行（默认显示 chevron、收起）。
    pub fn new(
        id: impl Into<SharedString>,
        palette: Palette,
        title: impl Into<SharedString>,
    ) -> Self {
        Self {
            id: id.into(),
            palette,
            title: title.into(),
            leading: None,
            title_expanded_icon: None,
            chevron: true,
            expanded: false,
            accessory: None,
            content: None,
            on_toggle: None,
        }
    }

    /// 前置线性图标（如工具/终端/文档图标），显示在 chevron 之后、标题之前。
    pub fn leading(mut self, icon: IconKind) -> Self {
        self.leading = Some(icon);
        self
    }

    /// 覆盖展开态时的前置图标（例如文件夹打开/关闭；不影响 chevron）。
    pub fn leading_when_expanded(mut self, icon: IconKind) -> Self {
        self.title_expanded_icon = Some(icon);
        self
    }

    /// 是否显示 chevron；默认 true。
    pub fn chevron(mut self, show: bool) -> Self {
        self.chevron = show;
        self
    }

    /// 受控展开状态。
    pub fn expanded(mut self, expanded: bool) -> Self {
        self.expanded = expanded;
        self
    }

    /// 右侧 accessory 槽（不触发展开）。
    pub fn accessory(mut self, accessory: impl IntoElement) -> Self {
        self.accessory = Some(accessory.into_any_element());
        self
    }

    /// 展开后显示的内容。
    pub fn content(mut self, content: impl IntoElement) -> Self {
        self.content = Some(content.into_any_element());
        self
    }

    /// 点击/键盘（Enter、Space）切换回调。
    pub fn on_toggle(
        mut self,
        handler: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_toggle = Some(Rc::new(handler));
        self
    }

    /// 当前展开状态。
    pub fn is_expanded(&self) -> bool {
        self.expanded
    }
}

impl RenderOnce for DisclosureRow {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let style = disclosure_row_style(self.palette);
        let interactive = self.on_toggle.is_some();
        let row_id = format!("{}.row", self.id);
        let focus =
            interactive.then(|| keyed_focus_handle(window, cx, focus_key("disclosure", &row_id)));
        let hover_color = color(style.title_hover_color);
        let focus_color = color(style.focus);
        let leading_icon = if self.expanded {
            self.title_expanded_icon.or(self.leading)
        } else {
            self.leading
        };
        let chevron_kind = disclosure_row_chevron(self.expanded);
        let chevron = self.chevron.then_some(chevron_kind);
        let mut row = div()
            .id(row_id)
            .flex()
            .flex_row()
            .items_center()
            .gap(px(style.icon_gap))
            .h(px(style.row_height))
            .min_w_0()
            .flex_1()
            .text_color(color(style.title_color))
            .when_some(chevron, |this, kind| {
                this.child(
                    Icon::new(kind)
                        .size(style.icon_size)
                        .color(color(style.title_color)),
                )
            })
            .when_some(leading_icon, |this, kind| {
                this.child(
                    Icon::new(kind)
                        .size(style.icon_size)
                        .color(color(style.title_color)),
                )
            })
            .child(apply_type(div().min_w_0(), style.title_role).child(self.title.clone()));

        if interactive {
            let focus = focus.expect("interactive disclosure has a focus handle");
            let on_toggle = self.on_toggle.clone();
            row = row
                .role(Role::Button)
                .aria_label(self.title.clone())
                .aria_expanded(self.expanded)
                .track_focus(&focus)
                .tab_index(0)
                .cursor_pointer()
                .hover(move |s| s.text_color(hover_color))
                .focus_visible(move |s| s.shadow(vec![focus_ring(focus_color)]))
                .on_click(move |event, window, cx| {
                    if let Some(handler) = &on_toggle {
                        handler(event, window, cx);
                    }
                });
        }

        div()
            .flex()
            .flex_col()
            .w_full()
            .min_w_0()
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(style.header_gap))
                    .w_full()
                    .min_w_0()
                    .child(row)
                    .when_some(self.accessory, |this, accessory| this.child(accessory)),
            )
            .when(self.expanded, |this| {
                this.when_some(self.content, |this, content| {
                    this.child(div().mt(px(style.content_gap)).child(content))
                })
            })
    }
}

#[cfg(test)]
mod tests {
    use super::{DisclosureRow, disclosure_row_chevron, disclosure_row_style};
    use crate::dsh_theme::DSH_LIGHT;
    use crate::dsh_tokens::DSH_TYPE_FLOW;
    use crate::icons::IconKind;

    #[test]
    fn disclosure_row_is_24px_flow_row() {
        let style = disclosure_row_style(DSH_LIGHT.palette);
        assert_eq!(style.row_height, 24.0);
        assert_eq!(style.header_gap, 8.0);
        assert_eq!(style.icon_gap, 6.0);
        assert_eq!(style.leading_box, 16.0);
        assert_eq!(style.icon_size, 14.0);
        assert_eq!(style.title_role, DSH_TYPE_FLOW);
        assert_eq!(style.title_role.size_px, 13.0);
        assert_eq!(style.title_role.line_height_px, 24.0);
        assert_eq!(style.content_gap, 4.0);
    }

    #[test]
    fn disclosure_row_colors_and_chevron_semantics() {
        let palette = DSH_LIGHT.palette;
        let style = disclosure_row_style(palette);
        assert_eq!(style.title_color, palette.label.tertiary);
        assert_eq!(style.title_hover_color, palette.label.secondary);
        assert_eq!(style.focus, palette.state.business_primary);
        assert_eq!(style.chevron_collapsed, IconKind::ChevronRight);
        assert_eq!(style.chevron_expanded, IconKind::ChevronDown);
        assert_eq!(disclosure_row_chevron(false), IconKind::ChevronRight);
        assert_eq!(disclosure_row_chevron(true), IconKind::ChevronDown);
        assert_ne!(disclosure_row_chevron(false), disclosure_row_chevron(true));
    }

    #[test]
    fn disclosure_row_is_controlled() {
        let palette = DSH_LIGHT.palette;
        let row = DisclosureRow::new("flow.1", palette, "Tool output")
            .leading(IconKind::Terminal)
            .expanded(true);
        assert!(row.is_expanded());
        let collapsed = DisclosureRow::new("flow.2", palette, "Thinking").chevron(false);
        assert!(!collapsed.is_expanded());
    }
}
