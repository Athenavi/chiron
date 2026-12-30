//! DSH 输入框 / 文本域 / Composer 外壳，并封装 gpui-kit 的真实输入控件。
//!
//! - [`InputShell`]：纯视觉外壳（H32 / R9 / 0.5px `border.l4` / 水平 8 / gap 6 /
//!   `bg.layer_1`；`focused` 时边框切到 `state.business_primary`）。
//! - [`InputField`]：真实 `gpui_kit::component::input::Input`（内部 `InputState`）
//!   外套 DSH 外壳；可聚焦、可编辑、受 IME/选区/撤销等编辑引擎能力支持。
//! - [`TextareaField`]：真实 `Textarea`（内部 `TextareaState`）外套同款外壳；高度由
//!   State 的 `auto_grow` 或调用方决定。
//! - [`Composer`]：对话输入卡的 DSH 外壳（R20 / `bg.input` / soft elevation /
//!   最大文本高度 336 / 纵向滚动），内部同样是真实 `Textarea`，`footer` 槽放模型/发送等。
//!
//! # 明确限制
//!
//! 文字颜色、字号、行高与外壳由本层控制；**占位符文字颜色、选区颜色、输入法候选
//! 框、右键菜单**由 gpui-component 的编辑引擎按其 `ActiveTheme` 绘制，本层不会在
//! 渲染路径里改写 `InputState` 的编辑器样式（那会引入隐藏的每帧状态写入）。
//! 应用仍应在启动时用 DSH 值初始化 gpui-component 的 `ActiveTheme`，才能让这些
//! 内部绘制与 DSH 一致。占位符文本请通过 `InputState` / `TextareaState` 的构造
//! builder 设置（例如 `TextareaState::new(window, cx).placeholder("…")`）。
//!
//! GPUI 没有 CSS `:focus-within`；[`InputField`]/[`TextareaField`] 通过 State 的
//! `FocusHandle::is_focused(window)` 计算焦点边框，[`InputShell`] 则由调用方传入
//! `focused`。没有过渡动画。

use gpui_kit::Focusable as _;
use gpui_kit::component::input::{Input, InputState, Textarea, TextareaState};
use gpui_kit::prelude::{
    FluentBuilder as _, InteractiveElement as _, StatefulInteractiveElement as _,
};
use gpui_kit::*;

use crate::dsh_theme::DshPalette as Palette;
use crate::dsh_tokens::{
    DSH_COMPOSER_TEXT_MAX_HEIGHT, DSH_HAIRLINE_WIDTH, DSH_INPUT_HEIGHT, DSH_RADIUS_MD,
    DSH_RADIUS_PANEL, DSH_TYPE_CONTROL,
};

use super::{color, elevation_shadows};

/// 由纯函数选择出的 Input 外壳样式。
#[derive(Debug, Clone, PartialEq)]
pub struct InputShellStyle {
    /// 固定高度（px）；`None` 表示由内容/调用方决定（文本域）。
    pub height: Option<f32>,
    /// 圆角（px，9）。
    pub radius: f32,
    /// 水平内边距（px，8）。
    pub padding_x: f32,
    /// 垂直内边距（px）。
    pub padding_y: f32,
    /// 子项间距（px，6）。
    pub gap: f32,
    /// 背景。
    pub background: &'static str,
    /// 默认边框。
    pub border: &'static str,
    /// 聚焦边框（业务蓝）。
    pub focus_border: &'static str,
    /// 边框宽度（px，0.5）。
    pub border_width: f32,
    /// 输入文字颜色。
    pub text_color: &'static str,
    /// 占位符目标颜色（编码在样式契约中；内部绘制见模块限制）。
    pub placeholder_color: &'static str,
    /// 字号（px，14）。
    pub font_size: f32,
    /// 行高（px，22）。
    pub line_height: f32,
}

/// 选择 DSH Input 外壳样式（来自 `Input.module.css`）。
pub fn input_shell_style(palette: Palette) -> InputShellStyle {
    InputShellStyle {
        height: Some(DSH_INPUT_HEIGHT),
        radius: DSH_RADIUS_MD,
        padding_x: 8.0,
        padding_y: 0.0,
        gap: 6.0,
        background: palette.bg.layer_1,
        border: palette.border.l4,
        focus_border: palette.state.business_primary,
        border_width: DSH_HAIRLINE_WIDTH,
        text_color: palette.label.primary,
        placeholder_color: palette.label.tertiary,
        font_size: DSH_TYPE_CONTROL.size_px,
        line_height: DSH_TYPE_CONTROL.line_height_px,
    }
}

/// Composer 输入卡样式（来自 `InputBar.module.css`）。
#[derive(Debug, Clone, PartialEq)]
pub struct ComposerStyle {
    /// 卡片圆角（px，20）。
    pub radius: f32,
    /// 卡片背景（`bg.input`）。
    pub background: &'static str,
    /// 文本前景。
    pub foreground: &'static str,
    /// 占位符目标颜色。
    pub muted_foreground: &'static str,
    /// 文本字号（px，14）。
    pub font_size: f32,
    /// 文本行高（px，24）。
    pub line_height: f32,
    /// 文本滚动区最大高度（px，336）。
    pub max_text_height: f32,
    /// 文本滚动的水平内边距（px，14）。
    pub text_padding_x: f32,
    /// 文本滚动的顶部内边距（px，4）。
    pub text_padding_top: f32,
    /// footer 的水平内边距（px，8）。
    pub footer_padding_x: f32,
    /// footer 的顶部内边距（px，4）。
    pub footer_padding_top: f32,
    /// footer 的底部内边距（px，8）。
    pub footer_padding_bottom: f32,
}

/// 选择 DSH Composer 样式。
pub fn composer_style(palette: Palette) -> ComposerStyle {
    ComposerStyle {
        radius: DSH_RADIUS_PANEL,
        background: palette.bg.input,
        foreground: palette.label.primary,
        muted_foreground: palette.label.tertiary,
        font_size: DSH_TYPE_CONTROL.size_px,
        line_height: 24.0,
        max_text_height: DSH_COMPOSER_TEXT_MAX_HEIGHT,
        text_padding_x: 14.0,
        text_padding_top: 4.0,
        footer_padding_x: 8.0,
        footer_padding_top: 4.0,
        footer_padding_bottom: 8.0,
    }
}

fn shell_base(style: &InputShellStyle, focused: bool, disabled: bool) -> Div {
    div()
        .flex()
        .flex_row()
        .items_center()
        .w_full()
        .min_w_0()
        .when_some(style.height, |this, height| this.h(px(height)))
        .px(px(style.padding_x))
        .py(px(style.padding_y))
        .gap(px(style.gap))
        .rounded(px(style.radius))
        .border(px(style.border_width))
        .border_color(color(if focused {
            style.focus_border
        } else {
            style.border
        }))
        .bg(color(style.background))
        .text_color(color(style.text_color))
        .text_size(px(style.font_size))
        .line_height(px(style.line_height))
        .when(disabled, |this| this.opacity(0.4))
}

/// 可复用的 DSH 输入外壳；内容（包括真实的 Input/Textarea 元素）由调用方提供。
///
/// 用法：`InputShell::new(palette).focused(has_focus).leading(icon).child(input_element)`。
#[derive(IntoElement)]
pub struct InputShell {
    palette: Palette,
    focused: bool,
    disabled: bool,
    leading: Option<AnyElement>,
    trailing: Option<AnyElement>,
    children: Vec<AnyElement>,
}

impl InputShell {
    /// 新建 H32 外壳。
    pub fn new(palette: Palette) -> Self {
        Self {
            palette,
            focused: false,
            disabled: false,
            leading: None,
            trailing: None,
            children: Vec::new(),
        }
    }

    /// 聚焦态（边框切换为业务蓝）。
    pub fn focused(mut self, focused: bool) -> Self {
        self.focused = focused;
        self
    }

    /// 禁用态（opacity .4；真实控件的禁用仍须由控件自身 State/参数承担）。
    pub fn disabled(mut self, disabled: bool) -> Self {
        self.disabled = disabled;
        self
    }

    /// 前置槽（例如搜索图标）。
    pub fn leading(mut self, leading: impl IntoElement) -> Self {
        self.leading = Some(leading.into_any_element());
        self
    }

    /// 后置槽（例如清除按钮）。
    pub fn trailing(mut self, trailing: impl IntoElement) -> Self {
        self.trailing = Some(trailing.into_any_element());
        self
    }

    /// 追加内容。
    pub fn child(mut self, child: impl IntoElement) -> Self {
        self.children.push(child.into_any_element());
        self
    }

    /// 当前是否聚焦。
    pub fn is_focused(&self) -> bool {
        self.focused
    }

    /// 当前是否禁用。
    pub fn is_disabled(&self) -> bool {
        self.disabled
    }
}

impl RenderOnce for InputShell {
    fn render(self, _window: &mut Window, _cx: &mut App) -> impl IntoElement {
        let style = input_shell_style(self.palette);
        shell_base(&style, self.focused, self.disabled)
            .when_some(self.leading, |this, leading| this.child(leading))
            .children(self.children)
            .when_some(self.trailing, |this, trailing| this.child(trailing))
    }
}

/// 真实单行输入控件 + DSH 外壳。
#[derive(IntoElement)]
pub struct InputField {
    state: Entity<InputState>,
    palette: Palette,
    prefix: Option<AnyElement>,
    suffix: Option<AnyElement>,
    disabled: bool,
    aria_label: Option<SharedString>,
    accessibility_id: Option<SharedString>,
}

impl InputField {
    /// 包装一个已有的 `InputState`。
    pub fn new(state: &Entity<InputState>, palette: Palette) -> Self {
        Self {
            state: state.clone(),
            palette,
            prefix: None,
            suffix: None,
            disabled: false,
            aria_label: None,
            accessibility_id: None,
        }
    }

    /// 前置槽（在输入光标之前显示）。
    pub fn prefix(mut self, prefix: impl IntoElement) -> Self {
        self.prefix = Some(prefix.into_any_element());
        self
    }

    /// 后置槽（在输入文字之后显示）。
    pub fn suffix(mut self, suffix: impl IntoElement) -> Self {
        self.suffix = Some(suffix.into_any_element());
        self
    }

    /// 禁用输入（同时作用于 State 的渲染器与外壳）。
    pub fn disabled(mut self, disabled: bool) -> Self {
        self.disabled = disabled;
        self
    }

    /// 可访问名称（传给真实 Input）。
    pub fn aria_label(mut self, label: impl Into<SharedString>) -> Self {
        self.aria_label = Some(label.into());
        self
    }

    /// 可访问性 id（传给真实 Input）。
    pub fn accessibility_id(mut self, id: impl Into<SharedString>) -> Self {
        self.accessibility_id = Some(id.into());
        self
    }
}

impl RenderOnce for InputField {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let style = input_shell_style(self.palette);
        let focused = !self.disabled && self.state.read(cx).focus_handle(cx).is_focused(window);
        let input = Input::new(&self.state)
            .appearance(false)
            .bordered(false)
            .disabled(self.disabled)
            .h_full()
            .w_full()
            .min_w_0()
            .flex_1()
            .px(px(0.))
            .py(px(0.))
            .text_color(color(style.text_color))
            .text_size(px(style.font_size))
            .line_height(px(style.line_height))
            .when_some(self.aria_label, |this, label| this.aria_label(label))
            .when_some(self.accessibility_id, |this, id| this.accessibility_id(id));
        shell_base(&style, focused, self.disabled)
            .when_some(self.prefix, |this, prefix| this.child(prefix))
            .child(input)
            .when_some(self.suffix, |this, suffix| this.child(suffix))
    }
}

/// 真实多行文本域 + DSH 外壳。
#[derive(IntoElement)]
pub struct TextareaField {
    state: Entity<TextareaState>,
    palette: Palette,
    disabled: bool,
    min_height: f32,
    aria_label: Option<SharedString>,
    accessibility_id: Option<SharedString>,
}

impl TextareaField {
    /// 包装一个已有的 `TextareaState`。高度由 State 的 `auto_grow` 或调用方决定，
    /// 默认至少 72px。
    pub fn new(state: &Entity<TextareaState>, palette: Palette) -> Self {
        Self {
            state: state.clone(),
            palette,
            disabled: false,
            min_height: 72.0,
            aria_label: None,
            accessibility_id: None,
        }
    }

    /// 最小高度（px）。
    pub fn min_height(mut self, min_height: f32) -> Self {
        self.min_height = min_height;
        self
    }

    /// 禁用文本域。
    pub fn disabled(mut self, disabled: bool) -> Self {
        self.disabled = disabled;
        self
    }

    /// 可访问名称（传给真实 Textarea）。
    pub fn aria_label(mut self, label: impl Into<SharedString>) -> Self {
        self.aria_label = Some(label.into());
        self
    }

    /// 可访问性 id（传给真实 Textarea）。
    pub fn accessibility_id(mut self, id: impl Into<SharedString>) -> Self {
        self.accessibility_id = Some(id.into());
        self
    }
}

impl RenderOnce for TextareaField {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let mut style = input_shell_style(self.palette);
        style.height = None;
        style.padding_y = 8.0;
        let focused = !self.disabled && self.state.read(cx).focus_handle(cx).is_focused(window);
        let textarea = Textarea::new(&self.state)
            .appearance(false)
            .bordered(false)
            .disabled(self.disabled)
            .w_full()
            .min_w_0()
            .flex_1()
            .px(px(0.))
            .py(px(0.))
            .text_color(color(style.text_color))
            .text_size(px(style.font_size))
            .line_height(px(style.line_height))
            .when_some(self.aria_label, |this, label| this.aria_label(label))
            .when_some(self.accessibility_id, |this, id| this.accessibility_id(id));
        shell_base(&style, focused, self.disabled)
            .items_start()
            .min_h(px(self.min_height))
            .child(textarea)
    }
}

/// DSH 对话 Composer 卡片（真实 Textarea + footer 槽）。
#[derive(IntoElement)]
pub struct Composer {
    id: SharedString,
    palette: Palette,
    state: Entity<TextareaState>,
    max_editor_height: f32,
    disabled: bool,
    footer: Option<AnyElement>,
    aria_label: Option<SharedString>,
    accessibility_id: Option<SharedString>,
}

impl Composer {
    /// 用真实 `TextareaState` 构造 Composer 卡片。
    pub fn new(
        id: impl Into<SharedString>,
        palette: Palette,
        state: &Entity<TextareaState>,
    ) -> Self {
        Self {
            id: id.into(),
            palette,
            state: state.clone(),
            max_editor_height: DSH_COMPOSER_TEXT_MAX_HEIGHT,
            disabled: false,
            footer: None,
            aria_label: None,
            accessibility_id: None,
        }
    }

    /// 文本滚动区最大高度（px，默认 336）。
    pub fn max_editor_height(mut self, max_editor_height: f32) -> Self {
        self.max_editor_height = max_editor_height;
        self
    }

    /// 禁用文本域。
    pub fn disabled(mut self, disabled: bool) -> Self {
        self.disabled = disabled;
        self
    }

    /// 底部操作行（模型选择、附件、发送按钮等）。
    pub fn footer(mut self, footer: impl IntoElement) -> Self {
        self.footer = Some(footer.into_any_element());
        self
    }

    /// 传给真实多行文本域的可访问名称。
    pub fn aria_label(mut self, label: impl Into<SharedString>) -> Self {
        self.aria_label = Some(label.into());
        self
    }

    /// 传给真实多行文本域的可访问性 id。
    pub fn accessibility_id(mut self, id: impl Into<SharedString>) -> Self {
        self.accessibility_id = Some(id.into());
        self
    }

    /// 当前最大文本高度（供测试/组合组件读取）。
    pub fn max_editor_height_value(&self) -> f32 {
        self.max_editor_height
    }
}

impl RenderOnce for Composer {
    fn render(self, _window: &mut Window, _cx: &mut App) -> impl IntoElement {
        let style = composer_style(self.palette);
        let editor = Textarea::new(&self.state)
            .appearance(false)
            .bordered(false)
            .disabled(self.disabled)
            .w_full()
            .min_w_0()
            .px(px(0.))
            .py(px(0.))
            .text_color(color(style.foreground))
            .text_size(px(style.font_size))
            .line_height(px(style.line_height))
            .when_some(self.aria_label, |this, label| this.aria_label(label))
            .when_some(self.accessibility_id, |this, id| this.accessibility_id(id));
        let scroll_id = format!("{}.scroll", self.id);
        let card_id = self.id.clone();
        div()
            .id(card_id)
            .flex()
            .flex_col()
            .w_full()
            .min_w_0()
            .rounded(px(style.radius))
            .bg(color(style.background))
            .overflow_hidden()
            .shadow(elevation_shadows(
                self.palette,
                crate::dsh_tokens::DshElevationKind::Soft,
                self.palette.border.l4,
            ))
            .child(
                div()
                    .id(scroll_id)
                    .w_full()
                    .min_w_0()
                    .max_h(px(self.max_editor_height))
                    .overflow_y_scroll()
                    .pl(px(style.text_padding_x))
                    .pr(px(style.text_padding_x))
                    .pt(px(style.text_padding_top))
                    .child(editor),
            )
            .when_some(self.footer, |this, footer| {
                this.child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(8.))
                        .w_full()
                        .min_w_0()
                        .px(px(style.footer_padding_x))
                        .pt(px(style.footer_padding_top))
                        .pb(px(style.footer_padding_bottom))
                        .child(footer),
                )
            })
    }
}

#[cfg(test)]
mod tests {
    use super::{InputShell, composer_style, input_shell_style};
    use crate::dsh_theme::{DSH_DARK, DSH_LIGHT};

    #[test]
    fn input_shell_matches_dsh_32_9_hairline() {
        let style = input_shell_style(DSH_LIGHT.palette);
        assert_eq!(style.height, Some(32.0));
        assert_eq!(style.radius, 9.0);
        assert_eq!(style.padding_x, 8.0);
        assert_eq!(style.padding_y, 0.0);
        assert_eq!(style.gap, 6.0);
        assert_eq!(style.border_width, 0.5);
        assert_eq!(style.font_size, 14.0);
        assert_eq!(style.line_height, 22.0);
    }

    #[test]
    fn input_shell_selects_palette_and_focus_tokens() {
        for theme in [DSH_LIGHT, DSH_DARK] {
            let palette = theme.palette;
            let style = input_shell_style(palette);
            assert_eq!(style.background, palette.bg.layer_1);
            assert_eq!(style.border, palette.border.l4);
            assert_eq!(style.focus_border, palette.state.business_primary);
            assert_eq!(style.text_color, palette.label.primary);
            assert_eq!(style.placeholder_color, palette.label.tertiary);
        }
        assert_ne!(
            input_shell_style(DSH_LIGHT.palette).background,
            input_shell_style(DSH_DARK.palette).background
        );
    }

    #[test]
    fn composer_uses_r20_input_surface_and_max_text_height() {
        for theme in [DSH_LIGHT, DSH_DARK] {
            let palette = theme.palette;
            let style = composer_style(palette);
            assert_eq!(style.radius, 20.0);
            assert_eq!(style.background, palette.bg.input);
            assert_eq!(style.foreground, palette.label.primary);
            assert_eq!(style.muted_foreground, palette.label.tertiary);
            assert_eq!(style.max_text_height, 336.0);
            assert_eq!(style.font_size, 14.0);
            assert_eq!(style.line_height, 24.0);
            assert_eq!(style.text_padding_x, 14.0);
            assert_eq!(style.footer_padding_x, 8.0);
            assert_eq!(style.footer_padding_bottom, 8.0);
        }
    }

    #[test]
    fn input_shell_builder_carries_focus_and_disabled_state() {
        let palette = DSH_LIGHT.palette;
        let shell = InputShell::new(palette).focused(true).disabled(false);
        assert!(shell.is_focused());
        assert!(!shell.is_disabled());
    }
}
