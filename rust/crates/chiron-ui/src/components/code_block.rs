//! DSH 代码块 / 工具输出容器。
//!
//! 几何与配色来自 `markdown/CodeBlock.module.css`：R12、整体代码背景
//! `bg.code`、banner `bg.code_banner`（9×14、11·18）、内容 16px 内边距、
//! 内容背景 `bg.code`、前景 `label.primary`。GPUI 没有 CSS 的 sticky banner，
//! 这里让 banner 固定在滚动容器上方；代码内容默认在最大高度内纵向滚动，
//! 超出 `max_height`（默认 320）即出现滚动条。
//!
//! 默认复制按钮是**真实可用的**：点击调用 `App::write_to_clipboard` 写入代码原文；
//! 需要自定义（例如埋点、降级提示）时用 `on_copy` 覆盖。复制按钮的可访问名称默认
//! 为英文 `Copy`，页面应通过 `copy_label` 传入本地化文案。
//!
//! # 降级
//!
//! DSH 用 `pre-wrap` + `word-break: break-all`；GPUI 默认使用可移植的自动换行，
//! 调用方可用 `wrap(false)` 切到不换行 + 横向滚动。DSH 的 sticky banner、Shiki
//! 语法高亮与行号属于后续 Markdown/代码查看器的工作，本原语只承担容器与滚动约束。

use std::rc::Rc;

use gpui_kit::prelude::{
    FluentBuilder as _, InteractiveElement as _, StatefulInteractiveElement as _,
};
use gpui_kit::*;

use crate::dsh_theme::DshPalette as Palette;
use crate::dsh_tokens::{DSH_RADIUS_LG, DSH_RADIUS_SM, DSH_TYPE_MARKDOWN_SMALL, DshTypeStyle};
use crate::icons::{Icon, IconKind};

use super::{color, focus_key, focus_ring, keyed_focus_handle};

/// 代码块默认最大高度（px）。
pub const CODE_BLOCK_DEFAULT_MAX_HEIGHT: f32 = 320.0;

/// DSH `CodeBlock.module.css` 的 banner 字体（11·18；`DSH_TYPE_MICRO` 是 11·14，
/// 不适用）。
const CODE_BANNER_TYPE: DshTypeStyle = DshTypeStyle::new(11.0, 18.0, 400);

type CopyHandler = Rc<dyn Fn(&ClickEvent, &mut Window, &mut App)>;

/// 由纯函数选择出的代码块样式。
#[derive(Debug, Clone, PartialEq)]
pub struct CodeBlockStyle {
    /// 外框圆角（px，12）。
    pub radius: f32,
    /// 内容背景。
    pub background: &'static str,
    /// Banner 背景。
    pub banner_background: &'static str,
    /// Banner 水平内边距（px，14）。
    pub banner_padding_x: f32,
    /// Banner 垂直内边距（px，9）。
    pub banner_padding_y: f32,
    /// Banner 字号（px，11）。
    pub banner_font_size: f32,
    /// Banner 行高（px，18）。
    pub banner_line_height: f32,
    /// 内容水平/垂直内边距（px，16）。
    pub content_padding: f32,
    /// 内容字号（px，12）。
    pub content_font_size: f32,
    /// 内容行高（px，20）。
    pub content_line_height: f32,
    /// 正文/代码前景。
    pub foreground: &'static str,
    /// 语言标签使用的次级前景。
    pub muted_foreground: &'static str,
    /// 默认最大高度（px）。
    pub max_height: f32,
}

/// 选择 DSH 代码块样式。
///
/// 内容字号采用 `DSH_TYPE_MARKDOWN_SMALL`（12·20）；DSH 的
/// `--dsw-font-markdown-code-block` 未包含在阶段 1 的字体角色表里，这是明确的
/// Chiron 取值，而不是声称与 DSH 完全一致。
pub fn code_block_style(palette: Palette) -> CodeBlockStyle {
    CodeBlockStyle {
        radius: DSH_RADIUS_LG,
        background: palette.bg.code,
        banner_background: palette.bg.code_banner,
        banner_padding_x: 14.0,
        banner_padding_y: 9.0,
        banner_font_size: CODE_BANNER_TYPE.size_px,
        banner_line_height: CODE_BANNER_TYPE.line_height_px,
        content_padding: 16.0,
        content_font_size: DSH_TYPE_MARKDOWN_SMALL.size_px,
        content_line_height: DSH_TYPE_MARKDOWN_SMALL.line_height_px,
        foreground: palette.label.primary,
        muted_foreground: palette.label.secondary,
        max_height: CODE_BLOCK_DEFAULT_MAX_HEIGHT,
    }
}

/// 代码块 / 工具输出容器。
#[derive(IntoElement)]
pub struct CodeBlock {
    id: SharedString,
    palette: Palette,
    code: SharedString,
    language: Option<SharedString>,
    banner: bool,
    copyable: bool,
    copy_label: SharedString,
    wrap: bool,
    max_height: f32,
    font_family: Option<SharedString>,
    on_copy: Option<CopyHandler>,
}

impl CodeBlock {
    /// 新建代码块（默认显示 banner 与复制按钮、自动换行、最大高度 320）。
    pub fn new(
        id: impl Into<SharedString>,
        palette: Palette,
        code: impl Into<SharedString>,
    ) -> Self {
        Self {
            id: id.into(),
            palette,
            code: code.into(),
            language: None,
            banner: true,
            copyable: true,
            copy_label: "Copy".into(),
            wrap: true,
            max_height: CODE_BLOCK_DEFAULT_MAX_HEIGHT,
            font_family: None,
            on_copy: None,
        }
    }

    /// 工具输出变体：无 banner、无复制按钮，仅代码背景 + 最大高度滚动。
    pub fn tool_output(
        id: impl Into<SharedString>,
        palette: Palette,
        output: impl Into<SharedString>,
    ) -> Self {
        Self::new(id, palette, output).banner(false).copyable(false)
    }

    /// 语言/类型标签（显示在 banner 左侧）。
    pub fn language(mut self, language: impl Into<SharedString>) -> Self {
        self.language = Some(language.into());
        self
    }

    /// 是否显示 banner（语言标签 + 复制按钮）。
    pub fn banner(mut self, banner: bool) -> Self {
        self.banner = banner;
        self
    }

    /// 是否显示复制按钮；仅 banner 显示时有效。
    pub fn copyable(mut self, copyable: bool) -> Self {
        self.copyable = copyable;
        self
    }

    /// 复制按钮的可访问名称（默认英文 `Copy`）。
    pub fn copy_label(mut self, label: impl Into<SharedString>) -> Self {
        self.copy_label = label.into();
        self
    }

    /// 是否自动换行；默认 true。false 时改为横向滚动。
    pub fn wrap(mut self, wrap: bool) -> Self {
        self.wrap = wrap;
        self
    }

    /// 最大高度（px）；超过后纵向滚动。
    pub fn max_height(mut self, max_height: f32) -> Self {
        self.max_height = max_height;
        self
    }

    /// 代码字体族（由应用字体配置提供；例如 `Cascadia Mono`、`Menlo`）。
    pub fn font_family(mut self, family: impl Into<SharedString>) -> Self {
        self.font_family = Some(family.into());
        self
    }

    /// 覆盖默认的复制到剪贴板行为。
    pub fn on_copy(
        mut self,
        handler: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_copy = Some(Rc::new(handler));
        self
    }

    /// 当前最大高度（供测试/组合组件读取）。
    pub fn max_height_value(&self) -> f32 {
        self.max_height
    }

    /// 是否自动换行（供测试/组合组件读取）。
    pub fn wraps(&self) -> bool {
        self.wrap
    }
}

impl RenderOnce for CodeBlock {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let style = code_block_style(self.palette);
        let copy = if self.copyable {
            Some(self.on_copy.unwrap_or_else(|| {
                let code = self.code.clone();
                Rc::new(
                    move |_event: &ClickEvent, _window: &mut Window, cx: &mut App| {
                        cx.write_to_clipboard(ClipboardItem::new_string(code.to_string()));
                    },
                )
            }))
        } else {
            None
        };
        let copy_button = copy.map(|handler| {
            let focus = keyed_focus_handle(window, cx, focus_key("code-copy", &self.id));
            let hover = color(self.palette.interactive.hover);
            let focus_color = color(self.palette.state.business_primary);
            div()
                // 18px 命中区 + 9px banner 上下内边距 = DSH 的 36px banner 高度。
                .id(format!("{}.copy", self.id))
                .role(Role::Button)
                .aria_label(self.copy_label.clone())
                .flex()
                .items_center()
                .justify_center()
                .size(px(18.))
                .rounded(px(DSH_RADIUS_SM))
                .cursor_pointer()
                .track_focus(&focus)
                .tab_index(0)
                .hover(move |s| s.bg(hover))
                .focus_visible(move |s| s.shadow(vec![focus_ring(focus_color)]))
                .on_click(move |event, window, cx| handler(event, window, cx))
                .child(
                    Icon::new(IconKind::Copy)
                        .size(16.0)
                        .color(color(self.palette.label.primary)),
                )
        });
        let content_id = format!("{}.scroll", self.id);
        let font_family = self.font_family.clone();

        let mut content = div()
            .id(content_id)
            .w_full()
            .min_w_0()
            .px(px(style.content_padding))
            .py(px(style.content_padding))
            .text_size(px(style.content_font_size))
            .line_height(px(style.content_line_height))
            .text_color(color(style.foreground))
            .bg(color(style.background))
            .whitespace_normal()
            .when(!self.wrap, |this| this.whitespace_nowrap())
            .max_h(px(self.max_height))
            .overflow_y_scroll()
            .when(!self.wrap, |this| this.overflow_x_scroll())
            .child(self.code.clone());
        if let Some(family) = font_family {
            content = content.font_family(family);
        }

        div()
            .w_full()
            .min_w_0()
            .flex()
            .flex_col()
            .rounded(px(style.radius))
            .overflow_hidden()
            .bg(color(style.background))
            .when(self.banner, |this| {
                this.child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap(px(12.))
                        .w_full()
                        .min_w_0()
                        .px(px(style.banner_padding_x))
                        .py(px(style.banner_padding_y))
                        .bg(color(style.banner_background))
                        .text_size(px(style.banner_font_size))
                        .line_height(px(style.banner_line_height))
                        .text_color(color(style.foreground))
                        .when_some(self.language.clone(), |this, language| {
                            this.child(div().min_w_0().truncate().child(language))
                        })
                        .when_some(copy_button, |this, button| this.child(button)),
                )
            })
            .child(content)
    }
}

#[cfg(test)]
mod tests {
    use super::{CODE_BLOCK_DEFAULT_MAX_HEIGHT, CodeBlock, code_block_style};
    use crate::dsh_theme::{DSH_DARK, DSH_LIGHT};

    #[test]
    fn code_block_geometry_matches_dsh() {
        let style = code_block_style(DSH_LIGHT.palette);
        assert_eq!(style.radius, 12.0);
        assert_eq!(style.banner_padding_x, 14.0);
        assert_eq!(style.banner_padding_y, 9.0);
        assert_eq!(style.banner_font_size, 11.0);
        assert_eq!(style.banner_line_height, 18.0);
        assert_eq!(style.content_padding, 16.0);
        assert_eq!(style.content_font_size, 12.0);
        assert_eq!(style.content_line_height, 20.0);
        assert_eq!(style.max_height, CODE_BLOCK_DEFAULT_MAX_HEIGHT);
    }

    #[test]
    fn code_block_colors_follow_palette_in_both_modes() {
        for theme in [DSH_LIGHT, DSH_DARK] {
            let style = code_block_style(theme.palette);
            assert_eq!(style.background, theme.palette.bg.code);
            assert_eq!(style.banner_background, theme.palette.bg.code_banner);
            assert_eq!(style.foreground, theme.palette.label.primary);
            assert_eq!(style.muted_foreground, theme.palette.label.secondary);
        }
        assert_ne!(
            code_block_style(DSH_LIGHT.palette).background,
            code_block_style(DSH_DARK.palette).background
        );
    }

    #[test]
    fn code_block_builder_defaults_and_tool_output() {
        let palette = DSH_LIGHT.palette;
        let block = CodeBlock::new("code.1", palette, "fn main() {}");
        assert_eq!(block.max_height_value(), 320.0);
        assert!(block.wraps());

        let tall = CodeBlock::new("code.2", palette, "x")
            .max_height(640.0)
            .wrap(false);
        assert_eq!(tall.max_height_value(), 640.0);
        assert!(!tall.wraps());

        let output = CodeBlock::tool_output("tool.1", palette, "ok");
        assert!(output.wraps());
        assert_eq!(output.max_height_value(), 320.0);
    }
}
