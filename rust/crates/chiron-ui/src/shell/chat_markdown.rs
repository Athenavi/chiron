//! 助手消息的 Markdown 展示层（复用 gpui-kit/gpui-base 的真实解析与渲染）。
//!
//! 只对助手消息和历史流式草稿启用 Markdown；用户消息仍由 `chat_view` 按纯文本渲染。
//! 颜色、排版和表面全部来自 [`DshTheme`]，不依赖 gpui-component 的 `ActiveTheme`：
//! - 原始 HTML 一律按文本显示（`markdown_raw_html(false)`），不挂载 HTML/DOM；
//! - 只保留 http/https 链接，并在点击时再次校验；
//! - 图片统一替换为内嵌的透明 1×1 PNG，不发起任何远程或本地路径读取。
//!
//! gpui-kit 自带的代码高亮主题来自 gpui-component 的 `ActiveTheme`（Chiron 未同步该全局
//! 主题）。为避免深色 DSH 代码块上出现浅色高亮，这里固定使用空高亮器，代码块仍按 DSH
//! token 渲染。

use std::ops::Range;
use std::sync::{Arc, OnceLock};

use gpui_kit::base::text::CodeBlock;
use gpui_kit::base::{TextView, TextViewStyle};
use gpui_kit::prelude::Styled as _;
use gpui_kit::*;

use crate::components::color;
use crate::dsh_theme::DshTheme;
use crate::dsh_tokens::{
    DSH_RADIUS_SM, DSH_RADIUS_XS, DSH_SPACE_4, DSH_SPACE_12, DSH_TYPE_BODY, DSH_TYPE_BODY_STRONG,
    DSH_TYPE_CODE, DSH_TYPE_CODE_INLINE, DSH_TYPE_H1, DSH_TYPE_H2, DSH_TYPE_H3, DSH_TYPE_H4,
    DshTypeStyle,
};

/// Markdown 中的原始 HTML 只能作为文本显示，绝不作为 HTML 渲染。
const MARKDOWN_RAW_HTML: bool = false;

/// 所有 Markdown 图片都解析为这张 1×1 透明 PNG（内联 data URL，不访问网络）。
const SAFE_MARKDOWN_IMAGE_URI: &str = "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=";

type CodeBlockHighlighter =
    Arc<dyn Fn(&CodeBlock) -> Vec<(Range<usize>, HighlightStyle)> + Send + Sync>;

/// 固定复用一个空高亮器，避免每帧新建 `Arc` 让 TextView 认为高亮配置变化而重排。
fn unhighlighted_code_blocks() -> CodeBlockHighlighter {
    static HIGHLIGHTER: OnceLock<CodeBlockHighlighter> = OnceLock::new();
    HIGHLIGHTER
        .get_or_init(|| {
            Arc::new(|_: &CodeBlock| -> Vec<(Range<usize>, HighlightStyle)> { Vec::new() })
        })
        .clone()
}

/// 只允许外部打开的 http/https URL；其余 scheme、相对路径、空白和控制字符一律拒绝。
pub(crate) fn safe_markdown_url(raw: &str) -> Option<&str> {
    let url = raw.trim();
    if url.is_empty()
        || url
            .chars()
            .any(|character| character.is_whitespace() || character.is_control())
    {
        return None;
    }
    let scheme_end = url.find(':')?;
    let scheme = &url[..scheme_end];
    if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
        return None;
    }
    url[scheme_end + 1..].starts_with("//").then_some(url)
}

/// Markdown 标题层级 → DSH 排版角色（h1–h3 用专属档，h4–h6 统一为 h4）。
pub(crate) fn markdown_heading_role(level: u8) -> DshTypeStyle {
    match level {
        1 => DSH_TYPE_H1,
        2 => DSH_TYPE_H2,
        3 => DSH_TYPE_H3,
        _ => DSH_TYPE_H4,
    }
}

fn typography(role: DshTypeStyle) -> StyleRefinement {
    StyleRefinement::default()
        .text_size(px(role.size_px))
        .line_height(px(role.line_height_px))
        .font_weight(FontWeight(role.weight as f32))
}

/// 由 DSH 语义 token 构造 TextView 样式；不读取 gpui-component 的 ActiveTheme。
pub(crate) fn markdown_style(theme: DshTheme) -> TextViewStyle {
    let palette = theme.palette;
    let inline_code = HighlightStyle {
        color: Some(color(palette.label.primary)),
        font_weight: Some(FontWeight(DSH_TYPE_CODE_INLINE.weight as f32)),
        background_color: Some(color(palette.bg.inline_code)),
        ..Default::default()
    };
    let inline_code_style = StyleRefinement::default()
        .text_size(px(DSH_TYPE_CODE_INLINE.size_px))
        .text_color(color(palette.label.primary))
        .bg(color(palette.bg.inline_code))
        .rounded(px(DSH_RADIUS_XS))
        .px(px(DSH_SPACE_4));
    let code_block = typography(DSH_TYPE_CODE)
        .bg(color(palette.bg.code))
        .text_color(color(palette.label.primary))
        .rounded(px(DSH_RADIUS_SM))
        .p(px(DSH_SPACE_12));
    let list = StyleRefinement::default().text_color(color(palette.label.secondary));
    let blockquote = StyleRefinement::default()
        .bg(color(palette.markdown.citation))
        .text_color(color(palette.label.secondary))
        .border_color(color(palette.markdown.quote_bar));
    // gpui-base 的表框在未设置样式时会回落到 gpui-component 的 `Theme` surface（Chiron 未同步
    // 该全局主题，暗色下会变成浅色底）。显式设置 DSH 表体表面；表体单元格保持透明以继承
    // 表框背景，同时让表头行自己的 DSH 背景仍然可见（table_cell 同时作用于表头与表体）。
    // gpui-base 1.2.0 只暴露 table / table_head / table_cell / table_row_hover，没有逐行
    // 交替背景的样式入口，因此这里不伪造无法生效的斑马纹；正文行统一使用 DSH 表体背景。
    let table = StyleRefinement::default()
        .bg(color(palette.bg.layer_1))
        .rounded(px(DSH_RADIUS_SM));
    let table_head = StyleRefinement::default()
        .bg(color(palette.bg.layer_2))
        .text_color(color(palette.label.primary))
        .font_weight(FontWeight(DSH_TYPE_BODY_STRONG.weight as f32));
    let table_cell = StyleRefinement::default().text_color(color(palette.label.primary));
    let strong = HighlightStyle {
        font_weight: Some(FontWeight(DSH_TYPE_BODY_STRONG.weight as f32)),
        ..Default::default()
    };

    TextViewStyle::default()
        .with_foreground(color(palette.label.primary))
        .with_muted_foreground(color(palette.label.secondary))
        .with_link(color(palette.accessible.link))
        .with_link_hover(color(palette.state.business_primary))
        .with_selection(color(palette.bg.bubble_highlight))
        .with_code_background(color(palette.bg.code))
        .with_border(color(palette.border.l2))
        .with_paragraph_gap(rems(0.75))
        .with_heading(move |level| typography(markdown_heading_role(level)))
        .with_strong(strong)
        .with_code_block(code_block)
        .with_inline_code(inline_code)
        .with_inline_code_style(inline_code_style)
        .with_list_style(list)
        .with_blockquote_style(blockquote)
        .with_table(table)
        .with_table_head(table_head)
        .with_table_cell(table_cell)
        .with_table_row_hover(color(palette.interactive.hover))
        .with_dark(theme.is_dark())
}

/// 助手消息的真实 Markdown 视图：可选中文本、自动换行、跟随全局 RTL 方向。
pub(super) fn assistant_markdown(
    id: impl Into<ElementId>,
    source: impl Into<SharedString>,
    theme: DshTheme,
) -> TextView {
    let palette = theme.palette;
    TextView::markdown(id, source)
        .style(markdown_style(theme))
        .text_color(color(palette.label.primary))
        .text_size(px(DSH_TYPE_BODY.size_px))
        .line_height(px(DSH_TYPE_BODY.line_height_px))
        .font_weight(FontWeight(DSH_TYPE_BODY.weight as f32))
        .whitespace_normal()
        .w_full()
        .min_w_0()
        .flex_none()
        .markdown_raw_html(MARKDOWN_RAW_HTML)
        .shared_code_block_highlighter(unhighlighted_code_blocks())
        .image_source(|_| ImageSource::from(SAFE_MARKDOWN_IMAGE_URI))
        .link(|link, _| safe_markdown_url(link.url.as_ref()).map(|_| link.clone()))
        .on_link_click(|url, _, _, cx| {
            if let Some(url) = safe_markdown_url(url.as_ref()) {
                cx.open_url(url);
            }
        })
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::{
        MARKDOWN_RAW_HTML, SAFE_MARKDOWN_IMAGE_URI, markdown_heading_role, markdown_style,
        safe_markdown_url,
    };
    use crate::components::color;
    use crate::dsh_theme::{DSH_DARK, DSH_LIGHT};
    use crate::dsh_tokens::{
        DSH_TYPE_CODE_INLINE, DSH_TYPE_H1, DSH_TYPE_H2, DSH_TYPE_H3, DSH_TYPE_H4,
    };
    use gpui_kit::base::text::MarkdownExtensions;
    use gpui_kit::base::text::editor_host::{BlockNode, parse_markdown};
    use gpui_kit::{FontWeight, Hsla, StyleRefinement, px};

    fn solid_background(style: &StyleRefinement) -> Option<Hsla> {
        style
            .background
            .as_ref()
            .and_then(|fill| fill.color())
            .and_then(|background| background.as_solid())
    }

    #[test]
    fn markdown_style_uses_dsh_tokens_in_both_themes() {
        for theme in [DSH_LIGHT, DSH_DARK] {
            let palette = theme.palette;
            let style = markdown_style(theme);
            assert_eq!(style.foreground(), color(palette.label.primary));
            assert_eq!(style.muted_foreground(), color(palette.label.secondary));
            assert_eq!(style.link(), color(palette.accessible.link));
            assert_eq!(style.link_hover(), color(palette.state.business_primary));
            assert_eq!(style.code_background(), color(palette.bg.code));
            assert_eq!(style.border(), color(palette.border.l2));
            assert_eq!(style.is_dark(), theme.is_dark());
            assert_eq!(
                style.inline_code().background_color,
                Some(color(palette.bg.inline_code))
            );
            assert_eq!(
                style.inline_code().font_weight,
                Some(FontWeight(DSH_TYPE_CODE_INLINE.weight as f32))
            );
        }
    }

    #[test]
    fn markdown_tables_use_dsh_surfaces_and_never_fall_back_to_the_theme_surface() {
        for theme in [DSH_LIGHT, DSH_DARK] {
            let palette = theme.palette;
            let style = markdown_style(theme);

            // Body rows inherit the table frame; header cells also use table_cell, so setting
            // table_cell's own background would hide the header surface.
            assert_eq!(
                solid_background(style.table()),
                Some(color(palette.bg.layer_1)),
                "table body/frame must use the DSH surface, not gpui-base's theme fallback"
            );
            assert_eq!(
                solid_background(style.table_head()),
                Some(color(palette.bg.layer_2))
            );
            assert_eq!(solid_background(style.table_cell()), None);
            assert_eq!(
                style.table_head().text.color,
                Some(color(palette.label.primary))
            );
            assert_eq!(style.table_head().text.font_weight, Some(FontWeight(600.0)));
            assert_eq!(
                style.table_cell().text.color,
                Some(color(palette.label.primary))
            );
            assert_eq!(
                style.table_row_hover(),
                Some(color(palette.interactive.hover))
            );

            // Code block and inline code keep their explicit DSH surfaces alongside tables.
            assert_eq!(
                solid_background(style.code_block()),
                Some(color(palette.bg.code))
            );
            assert_eq!(
                style.code_block().text.color,
                Some(color(palette.label.primary))
            );
            assert_eq!(
                style.inline_code().color,
                Some(color(palette.label.primary))
            );
        }

        let dark = markdown_style(DSH_DARK);
        assert_ne!(
            solid_background(dark.table()),
            Some(color(DSH_LIGHT.palette.bg.layer_1)),
            "dark Markdown tables must not fall back to the light surface"
        );
    }

    #[test]
    fn markdown_headings_follow_the_dsh_typography_scale() {
        assert_eq!(markdown_heading_role(1), DSH_TYPE_H1);
        assert_eq!(markdown_heading_role(2), DSH_TYPE_H2);
        assert_eq!(markdown_heading_role(3), DSH_TYPE_H3);
        for level in 4..=6 {
            assert_eq!(markdown_heading_role(level), DSH_TYPE_H4);
        }

        let style = markdown_style(DSH_LIGHT);
        assert_eq!(
            style.heading(1).text.font_size,
            Some(px(DSH_TYPE_H1.size_px).into())
        );
        assert_eq!(
            style.heading(2).text.line_height,
            Some(px(DSH_TYPE_H2.line_height_px).into())
        );
        assert_eq!(
            style.heading(3).text.font_weight,
            Some(FontWeight(DSH_TYPE_H3.weight as f32))
        );
    }

    #[test]
    fn raw_html_is_disabled_and_images_cannot_reach_remote_urls() {
        assert!(!std::hint::black_box(MARKDOWN_RAW_HTML));
        assert!(SAFE_MARKDOWN_IMAGE_URI.starts_with("data:image/png;base64,"));
        assert!(!SAFE_MARKDOWN_IMAGE_URI.contains("http"));
    }

    #[test]
    fn real_markdown_parser_covers_required_syntax_and_keeps_html_as_text() {
        let source = r##"# Title

- first
- second

1. ordered

```rust
fn main() {}
```

**bold** *italic* `code` [docs](https://example.com)
"##;
        let extensions = Arc::new(MarkdownExtensions::default().raw_html(MARKDOWN_RAW_HTML));
        let blocks = parse_markdown(source, extensions.clone())
            .expect("真实 Markdown 解析器应接受这些常用语法");

        assert!(
            blocks
                .iter()
                .any(|block| matches!(block, BlockNode::Heading { level: 1, .. }))
        );
        assert!(
            blocks
                .iter()
                .any(|block| matches!(block, BlockNode::List { ordered: false, .. }))
        );
        assert!(
            blocks
                .iter()
                .any(|block| matches!(block, BlockNode::List { ordered: true, .. }))
        );
        assert!(blocks.iter().any(|block| matches!(
            block,
            BlockNode::CodeBlock(code)
                if code.lang().as_deref() == Some("rust")
                    && code.code().as_ref() == "fn main() {}"
        )));

        let paragraph = blocks
            .iter()
            .find_map(|block| match block {
                BlockNode::Paragraph(paragraph)
                    if paragraph
                        .children()
                        .iter()
                        .any(|run| run.text().contains("bold")) =>
                {
                    Some(paragraph)
                }
                _ => None,
            })
            .expect("粗体段落应被解析为真实 Paragraph");
        let marks = paragraph
            .children()
            .iter()
            .flat_map(|run| run.mark_runs())
            .collect::<Vec<_>>();
        assert!(marks.iter().any(|(_, mark)| mark.bold));
        assert!(marks.iter().any(|(_, mark)| mark.italic));
        assert!(marks.iter().any(|(_, mark)| mark.code));
        assert!(marks.iter().any(|(_, mark)| {
            mark.link
                .as_ref()
                .is_some_and(|link| link.url.as_ref() == "https://example.com")
        }));

        let raw = parse_markdown("<div>block</div>", extensions).expect("原始 HTML 应可解析");
        let BlockNode::Paragraph(paragraph) = &raw[0] else {
            panic!("禁用原始 HTML 后，标签应按普通段落显示: {raw:#?}");
        };
        let html = paragraph
            .children()
            .iter()
            .map(|run| run.text())
            .collect::<String>();
        assert_eq!(html, "<div>block</div>");
    }

    #[test]
    fn only_http_and_https_links_survive_validation() {
        assert_eq!(
            safe_markdown_url("  https://example.com/docs?q=1  "),
            Some("https://example.com/docs?q=1")
        );
        assert_eq!(
            safe_markdown_url("HTTP://example.com/path"),
            Some("HTTP://example.com/path")
        );
        for unsafe_url in [
            "",
            "   ",
            "javascript:alert(1)",
            "JavaScript:alert(1)",
            "data:text/html,<script>alert(1)</script>",
            "file:///C:/Windows/win.ini",
            "mailto:owner@example.com",
            "example.com/docs",
            "//evil.example/path",
            "https://example.com/has space",
            "https://example.com/line\nbreak",
            "http:example.com",
            "https://example.com/\u{0000}",
        ] {
            assert_eq!(safe_markdown_url(unsafe_url), None, "{unsafe_url:?}");
        }
    }
}
