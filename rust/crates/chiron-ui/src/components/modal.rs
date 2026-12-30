//! DSH Modal 容器（最大宽 380、R20、遮罩、Esc 与焦点约束）。
//!
//! 规格来自 `Modal.module.css`：全屏层左右/上下至少 24px 留白、遮罩
//! `mask.mask_1`、卡片 `width: min(380px, 100%)`、R20、`bg.layer_2`、prominent
//! elevation、header 22×24×12、标题 16·24·500、body 左右 24、footer 右对齐 gap 8、
//! 底部留白 24、关闭按钮 28×28 / R6。
//!
//! # 行为
//!
//! - 卡片通过 `FocusTrapElement` 把 Tab/Shift-Tab 限制在模态内（要求应用已调用
//!   `gpui_kit::init(cx)` 初始化陷阱管理器）。
//! - 第一次绘制时自动把焦点放到卡片；Esc 调用 `on_close`（仅在传入时）。
//! - 关闭按钮是 [`IconButton`]，其可访问名称由 `close_label` 提供（默认英文 `Close`，
//!   页面应传入本地化文案）。
//!
//! # 放置约定与限制
//!
//! 本组件不是 portal：它渲染为 `absolute; inset: 0` 的全屏层，**应作为窗口根级
//! 容器的最后一个子元素渲染**（根容器需建立定位上下文，通常已有）。若嵌入页面
//! 局部容器，它只会覆盖那个容器而不是整个窗口。GPUI 没有 CSS 的 `position: fixed`、
//! 遮罩模糊、进入动画与滚动锁定；遮罩保持纯 alpha 色，不实现 `modalEnter` 淡入。
//! 点击遮罩关闭（click-outside）未实现，避免误关闭；需要时可在层内增加点击区域。

use std::cell::Cell;
use std::rc::Rc;

use gpui_kit::component::{ElementExt as _, FocusTrapElement as _};
use gpui_kit::prelude::{
    FluentBuilder as _, InteractiveElement as _, StatefulInteractiveElement as _,
};
use gpui_kit::*;

use crate::dsh_theme::DshPalette as Palette;
use crate::dsh_tokens::{DSH_FOCUS_RING_WIDTH, DSH_RADIUS_PANEL, DSH_RADIUS_SM, DshElevationKind};
use crate::icons::IconKind;

use super::button::{ButtonSize, IconButton};
use super::{color, elevation_shadows, focus_key};

type CloseHandler = Rc<dyn Fn(&mut Window, &mut App)>;

/// 由纯函数选择出的 Modal 样式。
#[derive(Debug, Clone, PartialEq)]
pub struct ModalStyle {
    /// 卡片圆角（px，20）。
    pub radius: f32,
    /// 最大宽度（px，380）。
    pub max_width: f32,
    /// 全屏层四周最小留白（px，24）。
    pub overlay_padding: f32,
    /// 卡片背景。
    pub background: &'static str,
    /// 遮罩颜色。
    pub mask: &'static str,
    /// 标题颜色。
    pub title_color: &'static str,
    /// 正文/描述颜色。
    pub text_color: &'static str,
    /// 内容左右内边距（px，24）。
    pub content_padding_x: f32,
    /// 标题字号（px，16）。
    pub title_font_size: f32,
    /// 标题行高（px，24）。
    pub title_line_height: f32,
    /// 标题字重（500）。
    pub title_font_weight: u16,
    /// Header 顶部内边距（px，22）。
    pub header_padding_top: f32,
    /// Header 底部内边距（px，12）。
    pub header_padding_bottom: f32,
    /// 描述行高（px，22）。
    pub description_line_height: f32,
    /// Header 与正文的间距（px，8）。
    pub header_body_gap: f32,
    /// 无 header 时正文的顶部间距（px，20）。
    pub body_top_gap: f32,
    /// Footer 与正文的间距（px，20）。
    pub footer_top_gap: f32,
    /// Footer 子项间距（px，8）。
    pub footer_gap: f32,
    /// 底部留白（px，24）。
    pub bottom_padding: f32,
    /// 关闭按钮边长（px，28）。
    pub close_size: f32,
    /// 关闭按钮圆角（px，6）。
    pub close_radius: f32,
    /// Elevation 种类（prominent）。
    pub elevation: DshElevationKind,
    /// Elevation 发丝描边颜色。
    pub elevation_stroke: &'static str,
    /// 焦点环宽度（px，2）。
    pub focus_ring_width: f32,
    /// 焦点环颜色。
    pub focus: &'static str,
}

/// 选择 DSH Modal 样式。
pub fn modal_style(palette: Palette) -> ModalStyle {
    ModalStyle {
        radius: DSH_RADIUS_PANEL,
        max_width: 380.0,
        overlay_padding: 24.0,
        background: palette.bg.layer_2,
        mask: palette.mask.mask_1,
        title_color: palette.label.primary,
        text_color: palette.label.primary,
        content_padding_x: 24.0,
        title_font_size: 16.0,
        title_line_height: 24.0,
        title_font_weight: 500,
        header_padding_top: 22.0,
        header_padding_bottom: 12.0,
        description_line_height: 22.0,
        header_body_gap: 8.0,
        body_top_gap: 20.0,
        footer_top_gap: 20.0,
        footer_gap: 8.0,
        bottom_padding: 24.0,
        close_size: 28.0,
        close_radius: DSH_RADIUS_SM,
        elevation: DshElevationKind::Prominent,
        elevation_stroke: palette.border.l4,
        focus_ring_width: DSH_FOCUS_RING_WIDTH,
        focus: palette.state.business_primary,
    }
}

struct ModalFocusState {
    handle: FocusHandle,
    first_focus: Rc<Cell<bool>>,
}

/// DSH 模态卡片/遮罩容器。
#[derive(IntoElement)]
pub struct Modal {
    id: SharedString,
    palette: Palette,
    title: Option<SharedString>,
    description: Option<SharedString>,
    children: Vec<AnyElement>,
    footer: Option<AnyElement>,
    on_close: Option<CloseHandler>,
    close_label: SharedString,
    max_width: Option<f32>,
    mask: bool,
}

impl Modal {
    /// 新建模态；在传入 `on_close` 前不会显示关闭按钮/响应 Esc。
    pub fn new(id: impl Into<SharedString>, palette: Palette) -> Self {
        Self {
            id: id.into(),
            palette,
            title: None,
            description: None,
            children: Vec::new(),
            footer: None,
            on_close: None,
            close_label: "Close".into(),
            max_width: None,
            mask: true,
        }
    }

    /// 标题（16·24·500）。
    pub fn title(mut self, title: impl Into<SharedString>) -> Self {
        self.title = Some(title.into());
        self
    }

    /// 标题下的说明文字（14·22）。
    pub fn description(mut self, description: impl Into<SharedString>) -> Self {
        self.description = Some(description.into());
        self
    }

    /// 追加正文内容。
    pub fn child(mut self, child: impl IntoElement) -> Self {
        self.children.push(child.into_any_element());
        self
    }

    /// 追加多个正文内容。
    pub fn children(mut self, children: impl IntoIterator<Item = impl IntoElement>) -> Self {
        self.children
            .extend(children.into_iter().map(IntoElement::into_any_element));
        self
    }

    /// Footer 操作区（右对齐、gap 8）。
    pub fn footer(mut self, footer: impl IntoElement) -> Self {
        self.footer = Some(footer.into_any_element());
        self
    }

    /// 关闭回调（Esc 与关闭按钮）。回调自身负责把 `is_open` 置 false 并 `cx.notify()`。
    pub fn on_close(mut self, handler: impl Fn(&mut Window, &mut App) + 'static) -> Self {
        self.on_close = Some(Rc::new(handler));
        self
    }

    /// 关闭按钮的可访问名称（默认英文 `Close`）。
    pub fn close_label(mut self, label: impl Into<SharedString>) -> Self {
        self.close_label = label.into();
        self
    }

    /// 覆盖最大宽度（默认 380）。
    pub fn max_width(mut self, max_width: f32) -> Self {
        self.max_width = Some(max_width);
        self
    }

    /// 是否绘制遮罩（默认 true）。无遮罩时仍会以全屏层拦截背景点击。
    pub fn mask(mut self, mask: bool) -> Self {
        self.mask = mask;
        self
    }
}

impl RenderOnce for Modal {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let Modal {
            id,
            palette,
            title,
            description,
            children,
            footer,
            on_close,
            close_label,
            max_width,
            mask,
        } = self;
        let style = modal_style(palette);
        let focus_state =
            window.use_keyed_state(focus_key("modal", &id), cx, |_window, cx| ModalFocusState {
                handle: cx.focus_handle(),
                first_focus: Rc::new(Cell::new(true)),
            });
        let (focus_handle, first_focus) = {
            let state = focus_state.read(cx);
            (state.handle.clone(), state.first_focus.clone())
        };
        let max_width = max_width.unwrap_or(style.max_width);
        let close = on_close.as_ref().map(|handler| {
            let close_handler = handler.clone();
            IconButton::new(
                format!("{id}.close"),
                palette,
                IconKind::Close,
                close_label.clone(),
            )
            .size(ButtonSize::Sm)
            .on_click(move |_event, window, cx| close_handler(window, cx))
        });
        let has_header = title.is_some() || close.is_some();
        let title_for_aria = title.clone().unwrap_or_else(|| id.clone());
        let focus_for_prepaint = focus_handle.clone();
        let mut card = div()
            .id(format!("{id}.card"))
            .role(Role::Dialog)
            .aria_label(title_for_aria)
            .flex()
            .flex_col()
            .w_full()
            .max_w(px(max_width))
            .max_h_full()
            .rounded(px(style.radius))
            .bg(color(style.background))
            .shadow(elevation_shadows(
                palette,
                style.elevation,
                style.elevation_stroke,
            ))
            .overflow_hidden()
            .pb(px(style.bottom_padding))
            .on_prepaint(move |_bounds, window, cx| {
                if first_focus.replace(false) {
                    window.focus(&focus_for_prepaint, cx);
                }
            });
        if let Some(handler) = on_close {
            card = card.on_key_down(move |event, window, cx| {
                if event.keystroke.key == "escape" {
                    window.prevent_default();
                    cx.stop_propagation();
                    handler(window, cx);
                }
            });
        }
        if has_header {
            card = card.child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(8.))
                    .w_full()
                    .min_w_0()
                    .px(px(style.content_padding_x))
                    .pt(px(style.header_padding_top))
                    .pb(px(style.header_padding_bottom))
                    .when_some(title, |this, title| {
                        this.child(
                            div()
                                .min_w_0()
                                .text_size(px(style.title_font_size))
                                .line_height(px(style.title_line_height))
                                .font_weight(FontWeight(style.title_font_weight as f32))
                                .text_color(color(style.title_color))
                                .child(title),
                        )
                    })
                    .when_some(close, |this, close| this.child(close)),
            );
        }
        if let Some(description) = description {
            card = card.child(
                div()
                    .px(px(style.content_padding_x))
                    .when(has_header, |this| this.mt(px(style.header_body_gap)))
                    .when(!has_header, |this| this.mt(px(style.body_top_gap)))
                    .text_size(px(14.0))
                    .line_height(px(style.description_line_height))
                    .text_color(color(style.text_color))
                    .child(description),
            );
        }
        if !children.is_empty() {
            card = card.child(
                div()
                    .flex()
                    .flex_col()
                    .w_full()
                    .min_w_0()
                    .px(px(style.content_padding_x))
                    .mt(px(if has_header {
                        style.header_body_gap
                    } else {
                        style.body_top_gap
                    }))
                    .children(children),
            );
        }
        if let Some(footer) = footer {
            card = card.child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_end()
                    .gap(px(style.footer_gap))
                    .w_full()
                    .min_w_0()
                    .px(px(style.content_padding_x))
                    .mt(px(style.footer_top_gap))
                    .child(footer),
            );
        }

        div()
            .id(format!("{id}.overlay"))
            .absolute()
            .top_0()
            .left_0()
            .size_full()
            .occlude()
            .flex()
            .items_center()
            .justify_center()
            .px(px(style.overlay_padding))
            .py(px(style.overlay_padding))
            .when(mask, |this| this.bg(color(style.mask)))
            .child(card.focus_trap(format!("{id}.trap"), &focus_handle))
    }
}

#[cfg(test)]
mod tests {
    use super::{Modal, modal_style};
    use crate::dsh_theme::{DSH_DARK, DSH_LIGHT};
    use crate::dsh_tokens::DshElevationKind;

    #[test]
    fn modal_is_380_r20_with_24px_overlay_padding() {
        let style = modal_style(DSH_LIGHT.palette);
        assert_eq!(style.max_width, 380.0);
        assert_eq!(style.radius, 20.0);
        assert_eq!(style.overlay_padding, 24.0);
        assert_eq!(style.content_padding_x, 24.0);
        assert_eq!(style.bottom_padding, 24.0);
    }

    #[test]
    fn modal_header_body_footer_metrics_match_dsh() {
        let style = modal_style(DSH_LIGHT.palette);
        assert_eq!(style.header_padding_top, 22.0);
        assert_eq!(style.header_padding_bottom, 12.0);
        assert_eq!(style.title_font_size, 16.0);
        assert_eq!(style.title_line_height, 24.0);
        assert_eq!(style.title_font_weight, 500);
        assert_eq!(style.description_line_height, 22.0);
        assert_eq!(style.header_body_gap, 8.0);
        assert_eq!(style.body_top_gap, 20.0);
        assert_eq!(style.footer_top_gap, 20.0);
        assert_eq!(style.footer_gap, 8.0);
        assert_eq!(style.close_size, 28.0);
        assert_eq!(style.close_radius, 6.0);
    }

    #[test]
    fn modal_elevation_mask_and_palette() {
        for theme in [DSH_LIGHT, DSH_DARK] {
            let palette = theme.palette;
            let style = modal_style(palette);
            assert_eq!(style.background, palette.bg.layer_2);
            assert_eq!(style.mask, palette.mask.mask_1);
            assert_eq!(style.title_color, palette.label.primary);
            assert_eq!(style.text_color, palette.label.primary);
            assert_eq!(style.elevation, DshElevationKind::Prominent);
            assert_eq!(style.elevation_stroke, palette.border.l4);
            assert_eq!(style.focus_ring_width, 2.0);
            assert_eq!(style.focus, palette.state.business_primary);
        }
        assert_ne!(
            modal_style(DSH_LIGHT.palette).mask,
            modal_style(DSH_DARK.palette).mask
        );
    }

    #[test]
    fn modal_builder_defaults() {
        let palette = DSH_LIGHT.palette;
        let modal = Modal::new("modal.1", palette)
            .title("Confirm")
            .description("Proceed?")
            .close_label("Close")
            .mask(true)
            .max_width(420.0);
        assert_eq!(modal.close_label.as_ref(), "Close");
        assert!(modal.mask);
        assert_eq!(modal.max_width, Some(420.0));
    }
}
