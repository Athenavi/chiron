//! DSH Tooltip 原语（13·20、3×7、R6、tooltip 表面）。
//!
//! 对应 `Tooltip.module.css`：`padding: 3px 7px`、`border-radius: 6px`、
//! 背景 `bg.tooltip`、文字 `label.on_color`、字号 13/20、最大宽度不超过半视口。
//! GPUI 版本用「相对定位包装器 + 绝对定位气泡 + group hover」实现，**不使用窗口级
//! 浮层**：气泡在触发器下方 6px、左对齐，隐藏时 `opacity 0` 但仍在布局树中。
//!
//! # 降级与限制
//!
//! - 没有 150ms 淡入（DSH `tooltip-in` 动画）与 `max-width: 50vw` 的视口测量；固定
//!   最大宽度 360px 作为可移植回退。
//! - 仅 hover 触发，不支持键盘 focus 触发、触摸长按或 pinned tooltip；需要这些能力
//!   或边界翻转时请使用 gpui-component 的 Popover/Tooltip 浮层。
//! - 若父容器 `overflow_hidden`，气泡会被裁切；调用方需为它留出空间。
//!
//! # 用法
//!
//! ```ignore
//! Tooltip::new(
//!     "tip.copy",
//!     palette,
//!     "Copy code",
//!     IconButton::new("copy", palette, IconKind::Copy, "Copy code"),
//! );
//! ```

use gpui_kit::prelude::InteractiveElement as _;
use gpui_kit::*;

use crate::dsh_theme::DshPalette as Palette;
use crate::dsh_tokens::DSH_RADIUS_SM;

use super::color;

/// 由纯函数选择出的 Tooltip 气泡样式。
#[derive(Debug, Clone, PartialEq)]
pub struct TooltipStyle {
    /// 圆角（px，6）。
    pub radius: f32,
    /// 水平内边距（px，7）。
    pub padding_x: f32,
    /// 垂直内边距（px，3）。
    pub padding_y: f32,
    /// 字号（px，13）。
    pub font_size: f32,
    /// 行高（px，20）。
    pub line_height: f32,
    /// 背景。
    pub background: &'static str,
    /// 文字。
    pub foreground: &'static str,
    /// 最大宽度（px，360；DSH 为 min(50vw, 100vw-24) 的 GPUI 固定回退）。
    pub max_width: f32,
    /// 气泡与触发器的垂直间距（px，6）。
    pub offset_y: f32,
}

/// 选择 DSH Tooltip 样式。
pub fn tooltip_style(palette: Palette) -> TooltipStyle {
    TooltipStyle {
        radius: DSH_RADIUS_SM,
        padding_x: 7.0,
        padding_y: 3.0,
        font_size: 13.0,
        line_height: 20.0,
        background: palette.bg.tooltip,
        foreground: palette.label.on_color,
        max_width: 360.0,
        offset_y: 6.0,
    }
}

/// 悬停显示的 DSH 提示气泡。`trigger` 在构造时必填。
#[derive(IntoElement)]
pub struct Tooltip {
    id: SharedString,
    palette: Palette,
    label: SharedString,
    trigger: AnyElement,
}

impl Tooltip {
    /// 新建 Tooltip。`id` 需在页面内唯一（用于 group 名与气泡元素 id）。
    pub fn new(
        id: impl Into<SharedString>,
        palette: Palette,
        label: impl Into<SharedString>,
        trigger: impl IntoElement,
    ) -> Self {
        Self {
            id: id.into(),
            palette,
            label: label.into(),
            trigger: trigger.into_any_element(),
        }
    }

    /// 提示文字（气泡内容）。
    pub fn label(&self) -> &SharedString {
        &self.label
    }
}

impl RenderOnce for Tooltip {
    fn render(self, _window: &mut Window, _cx: &mut App) -> impl IntoElement {
        let style = tooltip_style(self.palette);
        let group = format!("{}.group", self.id);
        let bubble_id = format!("{}.bubble", self.id);
        div()
            .relative()
            .flex()
            .items_center()
            .group(group.clone())
            .child(self.trigger)
            .child(
                div()
                    .id(bubble_id)
                    .absolute()
                    .top_full()
                    .left_0()
                    .mt(px(style.offset_y))
                    .opacity(0.0)
                    .group_hover(group, |s| s.opacity(1.0))
                    .role(Role::Tooltip)
                    .rounded(px(style.radius))
                    .px(px(style.padding_x))
                    .py(px(style.padding_y))
                    .bg(color(style.background))
                    .text_color(color(style.foreground))
                    .text_size(px(style.font_size))
                    .line_height(px(style.line_height))
                    .max_w(px(style.max_width))
                    .whitespace_normal()
                    .child(self.label),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::tooltip_style;
    use crate::dsh_theme::{DSH_DARK, DSH_LIGHT};

    #[test]
    fn tooltip_geometry_matches_dsh() {
        let style = tooltip_style(DSH_LIGHT.palette);
        assert_eq!(style.radius, 6.0);
        assert_eq!(style.padding_x, 7.0);
        assert_eq!(style.padding_y, 3.0);
        assert_eq!(style.font_size, 13.0);
        assert_eq!(style.line_height, 20.0);
        assert_eq!(style.max_width, 360.0);
        assert_eq!(style.offset_y, 6.0);
    }

    #[test]
    fn tooltip_colors_follow_theme() {
        for theme in [DSH_LIGHT, DSH_DARK] {
            let style = tooltip_style(theme.palette);
            assert_eq!(style.background, theme.palette.bg.tooltip);
            assert_eq!(style.foreground, theme.palette.label.on_color);
        }
        assert_ne!(
            tooltip_style(DSH_LIGHT.palette).background,
            tooltip_style(DSH_DARK.palette).background
        );
    }
}
