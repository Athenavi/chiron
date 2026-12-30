//! DSH 视觉设计令牌（只读参考：`D:\desket\compare\deepseek-harness`，commit `c66d0951`）。
//!
//! 本模块是**纯 Rust 数据层**，不依赖 DSH 仓库、React、Node，也不引入 DSH 品牌资产
//! （鲸鱼、字标、Montserrat 品牌字体等）。Chiron 保留自己的品牌；这里只复用 DSH 的
//! 颜色/排版/几何/动效设计值。
//!
//! # 数值来源
//!
//! - `packages/client/ui-theme/src/styles/design-platform.css`：静态色阶 `--dsw-static-*`、
//!   语义 alias `--dsw-alias-*` 与 `--dsw-specific-*`；
//! - `packages/client/ui-theme/src/styles/base.css`：圆角 `--dsw-radius-*` 与
//!   `--ds-transition-duration-*` / `--ds-ease-in-out`；
//! - `packages/client/ui-theme/src/styles/gradient-shadow-text.css`：字体阶梯
//!   `--dsw-font-*`、阴影 `--dsw-shadow-*` 与 `--dsw-elevation-*`；
//! - `packages/client/ui-theme/src/styles/focus.css`、`scrollbar.css`：焦点环与滚动条几何；
//! - `packages/client/ui-layout/src/client/columns.ts`、`AppFrame.module.css` 与
//!   `packages/client/ui-conversation/src/client/skeleton/*.module.css`：主布局尺寸；
//! - `docs/ui-radius.md`：按角色选取圆角与组件默认尺寸。
//!
//! 这些值是对该 commit 的**静态转录**，不是运行时同步，也不代表 DSH 后续版本。
//! 透明度按最近的 8-bit alpha 量化为 `#RRGGBBAA`（例如 `rgba(38, 49, 72, 0.06)` →
//! `#2631480F`，0.06 × 255 = 15.3 → 15）；这对 GPUI 的 8-bit 颜色模型是精确可表达的。
//! DSH 的 `--dsw-static-neutral-bluish-60` 在深色主题下被改写为 `#F9FAFB`，其余静态值
//! 两套主题相同，故见 [`DSH_STATIC_PALETTE_DARK_OVERRIDES`]。
//!
//! # 与旧 Chiron 令牌的关系
//!
//! [`crate::tokens`] 中的 `SPACE_*`、`RADIUS_*`、`FONT_SIZE_*`、`DURATION_*` 等是重构前
//! 的公共 API，**值保持不变**以兼容旧调用方。本模块的 `DSH_*` 常量与它们并存；新代码
//! 应使用 `DSH_*`，迁移期不要假设两套阶梯一一对应（例如旧默认圆角是 6，DSH 控件圆角是 9）。
//!
//! # GPUI 差异（记录而非伪造）
//!
//! DSH 的 CSS 依赖浏览器能力，其中一部分在 GPUI 中没有等价物。见 [`DSH_GPUI_GAPS`]：
//! 例如 `backdrop-filter` 模糊、`corner-shape: superellipse(1.5)`、CSS `anchor()` /
//! `position-try`、`color-mix()` / `light-dark()`、0.5px 发丝线在 box-shadow 内的描边、
//! `@property` 过渡与 mask keyframe 动画、浏览器字体回退栈与滚动条伪元素。这里只提供
//! 可移植的参数，不声称视觉与 DSH 像素一致。

/// 调色板/语义主题来源 commit。
pub const DSH_REFERENCE_COMMIT: &str = "c66d0951";

// ---------------------------------------------------------------------------
// 静态色阶（--dsw-static-*）
// ---------------------------------------------------------------------------

macro_rules! define_dsh_static_palette {
    ($(($const_name:ident, $name:literal, $value:literal)),+ $(,)?) => {
        $(
            #[doc = concat!("`--dsw-static-", $name, "` = `", $value, "`。")]
            pub const $const_name: &str = $value;
        )+
        /// 完整 DSH 静态色阶（CSS 名称去掉 `--dsw-static-` 前缀 → 十六进制值）。
        pub const DSH_STATIC_PALETTE: &[(&str, &str)] = &[$(($name, $const_name)),+];
    };
}

define_dsh_static_palette! {
    // amber
    (DSH_STATIC_AMBER_100, "amber-100", "#FEF5E7"),
    (DSH_STATIC_AMBER_400, "amber-400", "#F7AD31"),
    (DSH_STATIC_AMBER_500, "amber-500", "#F59E0B"),
    (DSH_STATIC_AMBER_600, "amber-600", "#DD8629"),
    (DSH_STATIC_AMBER_900, "amber-900", "#27241F"),
    // blue
    (DSH_STATIC_BLUE_50, "blue-50", "#EFF6FF"),
    (DSH_STATIC_BLUE_50P, "blue-50p", "#EAF3FF"),
    (DSH_STATIC_BLUE_75, "blue-75", "#E5F0FF"),
    (DSH_STATIC_BLUE_100, "blue-100", "#DBEAFE"),
    (DSH_STATIC_BLUE_300, "blue-300", "#93C5FD"),
    (DSH_STATIC_BLUE_400, "blue-400", "#60A5FA"),
    (DSH_STATIC_BLUE_450, "blue-450", "#4D93F8"),
    (DSH_STATIC_BLUE_500, "blue-500", "#3B82F6"),
    (DSH_STATIC_BLUE_600, "blue-600", "#2563EB"),
    (DSH_STATIC_BLUE_800, "blue-800", "#1E40AF"),
    (DSH_STATIC_BLUE_900, "blue-900", "#0E3074"),
    (DSH_STATIC_BLUE_950, "blue-950", "#172554"),
    // deepseek
    (DSH_STATIC_DEEPSEEK_50, "deepseek-50", "#EDF3FE"),
    (DSH_STATIC_DEEPSEEK_100, "deepseek-100", "#E4EDFD"),
    (DSH_STATIC_DEEPSEEK_200, "deepseek-200", "#D3E2FF"),
    (DSH_STATIC_DEEPSEEK_300, "deepseek-300", "#B7C8FE"),
    (DSH_STATIC_DEEPSEEK_400, "deepseek-400", "#7AAAFF"),
    (DSH_STATIC_DEEPSEEK_450, "deepseek-450", "#5686FE"),
    (DSH_STATIC_DEEPSEEK_500, "deepseek-500", "#4176E6"),
    (DSH_STATIC_DEEPSEEK_600, "deepseek-600", "#4868B2"),
    (DSH_STATIC_DEEPSEEK_700_DELETE, "deepseek-700-delete", "#2F4C8F"),
    (DSH_STATIC_DEEPSEEK_800, "deepseek-800", "#34415B"),
    (DSH_STATIC_DEEPSEEK_900, "deepseek-900", "#283142"),
    // green
    (DSH_STATIC_GREEN_100, "green-100", "#E6FAED"),
    (DSH_STATIC_GREEN_400, "green-400", "#4ED17E"),
    (DSH_STATIC_GREEN_500, "green-500", "#22C55E"),
    (DSH_STATIC_GREEN_500_A08, "green-500-a08", "#22C55E14"),
    (DSH_STATIC_GREEN_500_A12, "green-500-a12", "#22C55E1F"),
    (DSH_STATIC_GREEN_900, "green-900", "#233C2C"),
    // neutral
    (DSH_STATIC_NEUTRAL_00, "neutral-00", "#FFFFFF"),
    (DSH_STATIC_NEUTRAL_50, "neutral-50", "#FAFAFA"),
    (DSH_STATIC_NEUTRAL_100, "neutral-100", "#F5F5F5"),
    (DSH_STATIC_NEUTRAL_150, "neutral-150", "#EDEDED"),
    (DSH_STATIC_NEUTRAL_200, "neutral-200", "#E5E5E5"),
    (DSH_STATIC_NEUTRAL_250, "neutral-250", "#DCDCDC"),
    (DSH_STATIC_NEUTRAL_300, "neutral-300", "#D4D4D4"),
    (DSH_STATIC_NEUTRAL_400, "neutral-400", "#A2A4A6"),
    (DSH_STATIC_NEUTRAL_500, "neutral-500", "#7F8287"),
    (DSH_STATIC_NEUTRAL_550, "neutral-550", "#65676B"),
    (DSH_STATIC_NEUTRAL_600, "neutral-600", "#545557"),
    (DSH_STATIC_NEUTRAL_700, "neutral-700", "#3C3C3D"),
    (DSH_STATIC_NEUTRAL_800, "neutral-800", "#292929"),
    (DSH_STATIC_NEUTRAL_850, "neutral-850", "#212123"),
    (DSH_STATIC_NEUTRAL_900, "neutral-900", "#0F0F0F"),
    (DSH_STATIC_NEUTRAL_1000, "neutral-1000", "#000000"),
    // neutral-bluish
    (DSH_STATIC_NEUTRAL_BLUISH_00, "neutral-bluish-00", "#FFFFFF"),
    (DSH_STATIC_NEUTRAL_BLUISH_50, "neutral-bluish-50", "#F9FAFB"),
    (DSH_STATIC_NEUTRAL_BLUISH_55, "neutral-bluish-55", "#F5F7FA"),
    (DSH_STATIC_NEUTRAL_BLUISH_60, "neutral-bluish-60", "#F5F6F7"),
    (DSH_STATIC_NEUTRAL_BLUISH_75, "neutral-bluish-75", "#F1F3F5"),
    (DSH_STATIC_NEUTRAL_BLUISH_90, "neutral-bluish-90", "#EDF0F4"),
    (DSH_STATIC_NEUTRAL_BLUISH_100, "neutral-bluish-100", "#EBEEF2"),
    (DSH_STATIC_NEUTRAL_BLUISH_150, "neutral-bluish-150", "#E9ECF2"),
    (DSH_STATIC_NEUTRAL_BLUISH_200, "neutral-bluish-200", "#E1E5EE"),
    (DSH_STATIC_NEUTRAL_BLUISH_300, "neutral-bluish-300", "#CFD3D6"),
    (DSH_STATIC_NEUTRAL_BLUISH_310, "neutral-bluish-310", "#CAD2DB"),
    (DSH_STATIC_NEUTRAL_BLUISH_400, "neutral-bluish-400", "#ADB2B8"),
    (DSH_STATIC_NEUTRAL_BLUISH_500, "neutral-bluish-500", "#979DA6"),
    (DSH_STATIC_NEUTRAL_BLUISH_600, "neutral-bluish-600", "#81858C"),
    (DSH_STATIC_NEUTRAL_BLUISH_700, "neutral-bluish-700", "#61666B"),
    (DSH_STATIC_NEUTRAL_BLUISH_750, "neutral-bluish-750", "#43454A"),
    (DSH_STATIC_NEUTRAL_BLUISH_800, "neutral-bluish-800", "#353638"),
    (DSH_STATIC_NEUTRAL_BLUISH_850, "neutral-bluish-850", "#2C2C2E"),
    (DSH_STATIC_NEUTRAL_BLUISH_875, "neutral-bluish-875", "#232324"),
    (DSH_STATIC_NEUTRAL_BLUISH_900, "neutral-bluish-900", "#1B1B1C"),
    (DSH_STATIC_NEUTRAL_BLUISH_950, "neutral-bluish-950", "#151517"),
    (DSH_STATIC_NEUTRAL_BLUISH_1000, "neutral-bluish-1000", "#0F1115"),
    // red
    (DSH_STATIC_RED_50, "red-50", "#FEF2F2"),
    (DSH_STATIC_RED_100, "red-100", "#FEE2E2"),
    (DSH_STATIC_RED_400, "red-400", "#F25A5A"),
    (DSH_STATIC_RED_400_A12, "red-400-a12", "#F25A5A1F"),
    (DSH_STATIC_RED_500, "red-500", "#EF4444"),
    (DSH_STATIC_RED_600, "red-600", "#EC1313"),
    (DSH_STATIC_RED_600_A08, "red-600-a08", "#EC131314"),
    (DSH_STATIC_RED_900, "red-900", "#570C0C"),
    // violet
    (DSH_STATIC_VIOLET_400, "violet-400", "#A78BFA"),
    (DSH_STATIC_VIOLET_600, "violet-600", "#7C3AED"),
}

/// `--dsw-static-neutral-bluish-60` 在深色主题下的覆盖值（`design-platform.css`）。
pub const DSH_STATIC_NEUTRAL_BLUISH_60_DARK: &str = "#F9FAFB";

/// 深色主题对静态色阶的唯一覆盖（CSS 变量名去掉前缀 → 十六进制值）。
pub const DSH_STATIC_PALETTE_DARK_OVERRIDES: &[(&str, &str)] =
    &[("neutral-bluish-60", DSH_STATIC_NEUTRAL_BLUISH_60_DARK)];

// ---------------------------------------------------------------------------
// 字体阶梯（--dsw-font-*）
// ---------------------------------------------------------------------------

/// 字号（px）、固定行高（px）与字重组成的排版角色。
///
/// DSH 的字号设置会把正文与 Markdown 阶梯整体平移（`--dsh-content-font-delta`）；
/// 这里记录默认 14px 正文 / 11px 代码档的基准值。需要支持字号偏好时，由调用方在基准上
/// 应用相同的像素增量。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DshTypeStyle {
    /// 字号（px）。
    pub size_px: f32,
    /// 行高（px，固定值而非倍数）。
    pub line_height_px: f32,
    /// 字重（400 / 500 / 600 / 700 等）。
    pub weight: u16,
}

impl DshTypeStyle {
    /// 构造一个排版角色。
    pub const fn new(size_px: f32, line_height_px: f32, weight: u16) -> Self {
        Self {
            size_px,
            line_height_px,
            weight,
        }
    }
}

/// `--dsw-font-xl-24`：600 24px/32px。
pub const DSH_TYPE_DISPLAY: DshTypeStyle = DshTypeStyle::new(24.0, 32.0, 600);
/// `--dsw-font-l-20`：500 20px/28px。
pub const DSH_TYPE_TITLE_L: DshTypeStyle = DshTypeStyle::new(20.0, 28.0, 500);
/// `--dsw-font-m-18`（源码名字带 18，实际字号是 16px）：500 16px/28px。
pub const DSH_TYPE_TITLE_M: DshTypeStyle = DshTypeStyle::new(16.0, 28.0, 500);
/// `--dsw-font-base-16`：400 16px/24px。
pub const DSH_TYPE_BASE_16: DshTypeStyle = DshTypeStyle::new(16.0, 24.0, 400);
/// `--dsw-font-base-strong-16`：500 16px/24px。
pub const DSH_TYPE_BASE_16_STRONG: DshTypeStyle = DshTypeStyle::new(16.0, 24.0, 500);

/// `--dsw-font-s-14`：正文/控件默认 400 14px/22px。
pub const DSH_TYPE_CONTROL: DshTypeStyle = DshTypeStyle::new(14.0, 22.0, 400);
/// `--dsw-font-s-strong-14`：500 14px/22px。
pub const DSH_TYPE_CONTROL_STRONG: DshTypeStyle = DshTypeStyle::new(14.0, 22.0, 500);
/// `--dsw-font-xs-13`：400 13px/20px。
pub const DSH_TYPE_COMPACT: DshTypeStyle = DshTypeStyle::new(13.0, 20.0, 400);
/// `--dsw-font-xs-strong-13`：500 13px/20px。
pub const DSH_TYPE_COMPACT_STRONG: DshTypeStyle = DshTypeStyle::new(13.0, 20.0, 500);
/// `--dsw-font-xxs-12`：小信息 400 12px/18px。
pub const DSH_TYPE_SMALL: DshTypeStyle = DshTypeStyle::new(12.0, 18.0, 400);
/// `--dsw-font-xxs-strong-12`：500 12px/18px。
pub const DSH_TYPE_SMALL_STRONG: DshTypeStyle = DshTypeStyle::new(12.0, 18.0, 500);
/// `--dsw-font-xxxs-11`：微型 400 11px/14px。
pub const DSH_TYPE_MICRO: DshTypeStyle = DshTypeStyle::new(11.0, 14.0, 400);
/// `--dsw-font-xxxs-strong-11`：500 11px/14px。
pub const DSH_TYPE_MICRO_STRONG: DshTypeStyle = DshTypeStyle::new(11.0, 14.0, 500);

/// `--dsw-font-markdown-base`：正文 400 14px/24px。
pub const DSH_TYPE_BODY: DshTypeStyle = DshTypeStyle::new(14.0, 24.0, 400);
/// `--dsw-font-markdown-base-strong`：600 14px/24px（注意 DSH 正文强调是 600 而非 500）。
pub const DSH_TYPE_BODY_STRONG: DshTypeStyle = DshTypeStyle::new(14.0, 24.0, 600);
/// `--dsw-font-markdown-h1`：700 20px/28px。
pub const DSH_TYPE_H1: DshTypeStyle = DshTypeStyle::new(20.0, 28.0, 700);
/// `--dsw-font-markdown-h2`：700 17px/26px。
pub const DSH_TYPE_H2: DshTypeStyle = DshTypeStyle::new(17.0, 26.0, 700);
/// `--dsw-font-markdown-h3`：700 16px/24px。
pub const DSH_TYPE_H3: DshTypeStyle = DshTypeStyle::new(16.0, 24.0, 700);
/// `--dsw-font-markdown-h4`：600 14px/24px。
pub const DSH_TYPE_H4: DshTypeStyle = DshTypeStyle::new(14.0, 24.0, 600);
/// `--dsw-font-markdown-table`：400 13px/22px。
pub const DSH_TYPE_TABLE: DshTypeStyle = DshTypeStyle::new(13.0, 22.0, 400);
/// `--dsw-font-markdown-table-head`：500 13px/22px。
pub const DSH_TYPE_TABLE_HEAD: DshTypeStyle = DshTypeStyle::new(13.0, 22.0, 500);
/// `--dsw-font-markdown-small`：400 12px/20px。
pub const DSH_TYPE_MARKDOWN_SMALL: DshTypeStyle = DshTypeStyle::new(12.0, 20.0, 400);
/// `--dsw-font-markdown-small-strong`：600 12px/20px。
pub const DSH_TYPE_MARKDOWN_SMALL_STRONG: DshTypeStyle = DshTypeStyle::new(12.0, 20.0, 600);
/// `--dsw-font-markdown-code-block`：代码块 400 11px/19px。
pub const DSH_TYPE_CODE: DshTypeStyle = DshTypeStyle::new(11.0, 19.0, 400);
/// `--dsw-font-markdown-code`：行内代码 400 12px/19px。
pub const DSH_TYPE_CODE_INLINE: DshTypeStyle = DshTypeStyle::new(12.0, 19.0, 400);
/// `--dsw-font-markdown-code-block-small`：工具行展开卡片内的小号代码 400 11px/16px。
pub const DSH_TYPE_CODE_SMALL: DshTypeStyle = DshTypeStyle::new(11.0, 16.0, 400);

/// 工具/流程行标题（`DisclosureRow`、`ToolRow`）：400 13px/24px，行高 24px。
///
/// DSH 源码里流程行用的是 24px 行高；13/20 是通用 `--dsw-font-xs-13` 档
/// （[`DSH_TYPE_COMPACT`]），两者不要混用。
pub const DSH_TYPE_FLOW: DshTypeStyle = DshTypeStyle::new(13.0, 24.0, 400);

/// 纯度 400：普通文本。
pub const DSH_FONT_WEIGHT_REGULAR: u16 = 400;
/// 字重 500：中等强调、按钮/标签；DSH 注释里 Figma 510 在非可变字体上按 500 渲染。
pub const DSH_FONT_WEIGHT_MEDIUM: u16 = 500;
/// 字重 600：正文强调与 h4。
pub const DSH_FONT_WEIGHT_SEMIBOLD: u16 = 600;
/// 字重 700：h1–h3。
pub const DSH_FONT_WEIGHT_BOLD: u16 = 700;

/// 全部排版角色（名称, 角色），供守卫测试与文档/样式面板使用。
pub const DSH_TYPE_ROLES: &[(&str, DshTypeStyle)] = &[
    ("xl-24", DSH_TYPE_DISPLAY),
    ("l-20", DSH_TYPE_TITLE_L),
    ("m-16", DSH_TYPE_TITLE_M),
    ("base-16", DSH_TYPE_BASE_16),
    ("base-strong-16", DSH_TYPE_BASE_16_STRONG),
    ("s-14", DSH_TYPE_CONTROL),
    ("s-strong-14", DSH_TYPE_CONTROL_STRONG),
    ("xs-13", DSH_TYPE_COMPACT),
    ("xs-strong-13", DSH_TYPE_COMPACT_STRONG),
    ("xxs-12", DSH_TYPE_SMALL),
    ("xxs-strong-12", DSH_TYPE_SMALL_STRONG),
    ("xxxs-11", DSH_TYPE_MICRO),
    ("xxxs-strong-11", DSH_TYPE_MICRO_STRONG),
    ("markdown-base", DSH_TYPE_BODY),
    ("markdown-base-strong", DSH_TYPE_BODY_STRONG),
    ("markdown-h1", DSH_TYPE_H1),
    ("markdown-h2", DSH_TYPE_H2),
    ("markdown-h3", DSH_TYPE_H3),
    ("markdown-h4", DSH_TYPE_H4),
    ("markdown-table", DSH_TYPE_TABLE),
    ("markdown-table-head", DSH_TYPE_TABLE_HEAD),
    ("markdown-small", DSH_TYPE_MARKDOWN_SMALL),
    ("markdown-small-strong", DSH_TYPE_MARKDOWN_SMALL_STRONG),
    ("markdown-code-block", DSH_TYPE_CODE),
    ("markdown-code", DSH_TYPE_CODE_INLINE),
    ("markdown-code-block-small", DSH_TYPE_CODE_SMALL),
    ("tool-row", DSH_TYPE_FLOW),
];

// ---------------------------------------------------------------------------
// 圆角（--dsw-radius-*）
// ---------------------------------------------------------------------------

/// 小细节圆角 R3（`--dsw-radius-xs`）：H20 以下、keycap、行内代码、极小控件。
pub const DSH_RADIUS_XS: f32 = 3.0;
/// 紧凑控件圆角 R6（`--dsw-radius-sm`）：H20–28 小按钮、紧凑菜单项。
pub const DSH_RADIUS_SM: f32 = 6.0;
/// 标准控件/单行单元格圆角 R9（`--dsw-radius-md`）：按钮、输入框、选择器、导航行。
pub const DSH_RADIUS_MD: f32 = 9.0;
/// 大控件/分组内容圆角 R12（`--dsw-radius-lg`）：代码块、diff、预览卡、标准菜单外框。
pub const DSH_RADIUS_LG: f32 = 12.0;
/// 独立内容卡片圆角 R14（`--dsw-radius-xl`）：设置卡、用户气泡、指南入口卡。
pub const DSH_RADIUS_XL: f32 = 14.0;
/// 主包围面圆角 R20（`--dsw-radius-panel`）：composer、对话框、主/浮动面板。
pub const DSH_RADIUS_PANEL: f32 = 20.0;

/// DSH 圆角阶梯（严格递增）。这些是 CSS 中写下的普通圆角值，不含 superellipse 的
/// `1 / 0.72` 放大；GPUI 使用圆形圆角，直接采用这些值。
pub const DSH_RADIUS_SCALE: [f32; 6] = [
    DSH_RADIUS_XS,
    DSH_RADIUS_SM,
    DSH_RADIUS_MD,
    DSH_RADIUS_LG,
    DSH_RADIUS_XL,
    DSH_RADIUS_PANEL,
];

// ---------------------------------------------------------------------------
// 间距（观察值，不是 DSH 官方全局 token）
// ---------------------------------------------------------------------------

/// 间距 0px。
pub const DSH_SPACE_0: f32 = 0.0;
/// 间距 2px。
pub const DSH_SPACE_2: f32 = 2.0;
/// 间距 4px（流程行间距、菜单内边距）。
pub const DSH_SPACE_4: f32 = 4.0;
/// 间距 6px。
pub const DSH_SPACE_6: f32 = 6.0;
/// 间距 8px。
pub const DSH_SPACE_8: f32 = 8.0;
/// 间距 10px。
pub const DSH_SPACE_10: f32 = 10.0;
/// 间距 12px（回复间距、composer 控制组间距）。
pub const DSH_SPACE_12: f32 = 12.0;
/// 间距 14px。
pub const DSH_SPACE_14: f32 = 14.0;
/// 间距 16px（composer 侧留白、transcript 内边距）。
pub const DSH_SPACE_16: f32 = 16.0;
/// 间距 20px。
pub const DSH_SPACE_20: f32 = 20.0;
/// 间距 24px。
pub const DSH_SPACE_24: f32 = 24.0;
/// 间距 32px。
pub const DSH_SPACE_32: f32 = 32.0;
/// 间距 44px（回合尾槽在字号增量上的基准）。
pub const DSH_SPACE_44: f32 = 44.0;

/// DSH 组件 CSS 中实际使用的间距集合（严格递增）。
///
/// 注意：DSH 没有像 Chiron 旧 `SPACE_*` 那样的全局间距 token 表。这组数值是从
/// `ui-chat` / `ui-conversation` / `ui-layout` / `ui-primitives` 的 CSS 中归纳的
/// 常用交点值，不代表上游承诺的完整阶梯；遇到新布局仍应以组件源码为准。
pub const DSH_SPACE_SCALE: [f32; 13] = [
    DSH_SPACE_0,
    DSH_SPACE_2,
    DSH_SPACE_4,
    DSH_SPACE_6,
    DSH_SPACE_8,
    DSH_SPACE_10,
    DSH_SPACE_12,
    DSH_SPACE_14,
    DSH_SPACE_16,
    DSH_SPACE_20,
    DSH_SPACE_24,
    DSH_SPACE_32,
    DSH_SPACE_44,
];

// ---------------------------------------------------------------------------
// 动效（base.css + 组件中实际使用的时长/曲线）
// ---------------------------------------------------------------------------

/// 快速档 100ms（`base.css` 中 `--ds-transition-duration-fast: 0.1s`）。
pub const DSH_DURATION_FAST_MS: u32 = 100;
/// 组件观察时长 120ms（SegmentedControl、Switch、DropZone 等）。
pub const DSH_DURATION_120_MS: u32 = 120;
/// 组件观察时长 150ms（Tooltip 进入、Sidebar rail 过渡等）。
pub const DSH_DURATION_150_MS: u32 = 150;
/// 组件观察时长 160ms（chat 流式间距、SegmentedControl 指示器、Toast 等）。
pub const DSH_DURATION_160_MS: u32 = 160;
/// 基准档 200ms（`base.css` 中 `--ds-transition-duration: 0.2s`）。
pub const DSH_DURATION_BASE_MS: u32 = 200;
/// 慢速档 300ms（`base.css` 中 `--ds-transition-duration-slow: 0.3s`）。
pub const DSH_DURATION_SLOW_MS: u32 = 300;

/// DSH 动效时长阶梯（ms，严格递增）。
pub const DSH_MOTION_DURATION_SCALE_MS: [u32; 6] = [
    DSH_DURATION_FAST_MS,
    DSH_DURATION_120_MS,
    DSH_DURATION_150_MS,
    DSH_DURATION_160_MS,
    DSH_DURATION_BASE_MS,
    DSH_DURATION_SLOW_MS,
];

/// 标准曲线（`base.css` 的 `--ds-ease-in-out`）：`cubic-bezier(0.4, 0, 0.2, 1)`。
pub const DSH_EASE_IN_OUT: [f32; 4] = [0.4, 0.0, 0.2, 1.0];
/// CSS `ease-out` 关键字对应的曲线（多个组件使用 `ease-out`）：`cubic-bezier(0, 0, 0.58, 1)`。
pub const DSH_EASE_OUT: [f32; 4] = [0.0, 0.0, 0.58, 1.0];
/// CSS `ease` 关键字对应的曲线（chat 行颜色过渡使用 `ease`）：`cubic-bezier(0.25, 0.1, 0.25, 1)`。
pub const DSH_EASE: [f32; 4] = [0.25, 0.1, 0.25, 1.0];
/// 显式加速曲线（ZoomControls 使用 `cubic-bezier(0.4, 0, 1, 1)`）。
pub const DSH_EASE_IN: [f32; 4] = [0.4, 0.0, 1.0, 1.0];

/// 缓动曲线表（名称, `[x1, y1, x2, y2]`）。
///
/// `in-out` 来自 DSH 的 base token；其余三条是 DSH 组件实际使用的 CSS 关键字/显式
/// 曲线在 GPUI 里的等价表达，并非额外的 upstream 命名 token。
pub const DSH_EASING_CURVES: [(&str, [f32; 4]); 4] = [
    ("in-out", DSH_EASE_IN_OUT),
    ("ease-out", DSH_EASE_OUT),
    ("ease", DSH_EASE),
    ("ease-in", DSH_EASE_IN),
];

// ---------------------------------------------------------------------------
// 阴影与 Elevation（gradient-shadow-text.css）
// ---------------------------------------------------------------------------

/// 一条 GPUI 可用的阴影：偏移、模糊、扩散、颜色。
///
/// 对应 CSS `box-shadow: offset_x offset_y blur spread color`。GPUI 侧可直接映射为
/// `BoxShadow` 参数；颜色为量化后的 `#RRGGBBAA`。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DshShadowLayer {
    /// X 偏移（px）。
    pub offset_x: f32,
    /// Y 偏移（px）。
    pub offset_y: f32,
    /// 模糊半径（px）。
    pub blur: f32,
    /// 扩散半径（px）。
    pub spread: f32,
    /// 颜色（`#RRGGBBAA`）。
    pub color: &'static str,
}

impl DshShadowLayer {
    /// 构造一条阴影。
    pub const fn new(
        offset_x: f32,
        offset_y: f32,
        blur: f32,
        spread: f32,
        color: &'static str,
    ) -> Self {
        Self {
            offset_x,
            offset_y,
            blur,
            spread,
            color,
        }
    }
}

/// Elevation 的发丝描边宽度（px）；DSH 把这条描边作为 box-shadow 的第一层。
pub const DSH_ELEVATION_HAIRLINE_WIDTH: f32 = 0.5;

/// `--dsw-shadow-lv1`：`0 2px 4px rgba(0, 0, 0, .05)`。
pub const DSH_SHADOW_LV1: [DshShadowLayer; 1] =
    [DshShadowLayer::new(0.0, 2.0, 4.0, 0.0, "#0000000D")];
/// `--dsw-shadow-lv1-blur`：`0 4px 12px rgba(0, 0, 0, .02)`。
pub const DSH_SHADOW_LV1_BLUR: [DshShadowLayer; 1] =
    [DshShadowLayer::new(0.0, 4.0, 12.0, 0.0, "#00000005")];
/// `--dsw-shadow-lv2`：`0 4px 12px rgba(0, 0, 0, .02), 0 2px 8px rgba(0, 0, 0, .04)`。
pub const DSH_SHADOW_LV2: [DshShadowLayer; 2] = [
    DshShadowLayer::new(0.0, 4.0, 12.0, 0.0, "#00000005"),
    DshShadowLayer::new(0.0, 2.0, 8.0, 0.0, "#0000000A"),
];
/// `--dsw-shadow-lv3`：`0 0 1px rgba(0, 0, 0, .2), 0 0 4px rgba(0, 0, 0, .02), 0 12px 32px rgba(0, 0, 0, .08)`。
pub const DSH_SHADOW_LV3: [DshShadowLayer; 3] = [
    DshShadowLayer::new(0.0, 0.0, 1.0, 0.0, "#00000033"),
    DshShadowLayer::new(0.0, 0.0, 4.0, 0.0, "#00000005"),
    DshShadowLayer::new(0.0, 12.0, 32.0, 0.0, "#00000014"),
];

/// `--dsw-elevation-panel` 的两层柔光（发丝描边由 [`DshPalette::elevation_layers`] 补上）。
///
/// [`DshPalette::elevation_layers`]: crate::dsh_theme::DshPalette::elevation_layers
pub const DSH_ELEVATION_PANEL_LAYERS: [DshShadowLayer; 2] = [
    DshShadowLayer::new(0.0, 3.0, 8.0, 0.0, "#00000008"),
    DshShadowLayer::new(0.0, 0.0, 16.0, 0.0, "#00000005"),
];
/// `--dsw-elevation-prominent` 的两层柔光。
pub const DSH_ELEVATION_PROMINENT_LAYERS: [DshShadowLayer; 2] = [
    DshShadowLayer::new(0.0, 3.0, 8.0, 0.0, "#0000000A"),
    DshShadowLayer::new(0.0, 0.0, 20.0, 0.0, "#0000000D"),
];
/// `--dsw-elevation-soft` 的两层柔光（composer 使用，更大模糊、更低 alpha）。
pub const DSH_ELEVATION_SOFT_LAYERS: [DshShadowLayer; 2] = [
    DshShadowLayer::new(0.0, 4.0, 16.0, 0.0, "#00000008"),
    DshShadowLayer::new(0.0, 0.0, 24.0, 0.0, "#00000008"),
];

/// DSH Elevation 的三种面型。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DshElevationKind {
    /// `--dsw-elevation-panel`：菜单、弹层、面板。
    Panel,
    /// `--dsw-elevation-prominent`：更高一级的浮层/对话框/浮动按钮。
    Prominent,
    /// `--dsw-elevation-soft`：composer 的柔和投影。
    Soft,
}

/// 按 Elevation 种类返回两层柔光（不含发丝描边）。
pub const fn dsh_elevation_residual_layers(kind: DshElevationKind) -> [DshShadowLayer; 2] {
    match kind {
        DshElevationKind::Panel => DSH_ELEVATION_PANEL_LAYERS,
        DshElevationKind::Prominent => DSH_ELEVATION_PROMINENT_LAYERS,
        DshElevationKind::Soft => DSH_ELEVATION_SOFT_LAYERS,
    }
}

// ---------------------------------------------------------------------------
// 主布局尺寸（columns.ts / AppFrame / ConversationRoot / InputBar）
// ---------------------------------------------------------------------------

/// 侧栏默认宽度 280px（`SIDEBAR_DEFAULT`）。
pub const DSH_SIDEBAR_DEFAULT_WIDTH: f32 = 280.0;
/// 侧栏拖拽下限 264px（`SIDEBAR_MIN`）。
pub const DSH_SIDEBAR_MIN_WIDTH: f32 = 264.0;
/// 侧栏拖拽上限 420px（`SIDEBAR_MAX`）。
pub const DSH_SIDEBAR_MAX_WIDTH: f32 = 420.0;
/// 折叠后的图标栏宽度 56px（`SIDEBAR_COLLAPSED`）。
pub const DSH_SIDEBAR_COLLAPSED_WIDTH: f32 = 56.0;
/// 侧栏抽屉覆盖主内容的断点 768px（`SIDEBAR_DRAWER_BREAKPOINT`）。
pub const DSH_SIDEBAR_DRAWER_BREAKPOINT: f32 = 768.0;
/// 侧栏自动折叠到 rail 的视口宽度 1024px（`SIDEBAR_AUTO_COLLAPSE`）。
pub const DSH_SIDEBAR_AUTO_COLLAPSE: f32 = 1024.0;
/// 中间列保护的最小宽度 400px（`CENTER_MIN`）。
pub const DSH_CENTER_MIN_WIDTH: f32 = 400.0;
/// 右侧栏拖拽下限 300px（`RIGHTBAR_MIN`）。
pub const DSH_RIGHTBAR_MIN_WIDTH: f32 = 300.0;
/// 右侧栏最大占帧宽比例 0.70（`RIGHTBAR_MAX_RATIO`）。
pub const DSH_RIGHTBAR_MAX_RATIO: f32 = 0.70;
/// 右侧栏首次打开占帧宽比例 0.45（`RIGHTBAR_DEFAULT_RATIO`）。
pub const DSH_RIGHTBAR_DEFAULT_RATIO: f32 = 0.45;

/// 带标签页时的主标题区最小高度 76px（38px tab strip + 38px 标题行）。
///
/// 无标签页时 DSH 的 `ui-conversation` 会把 `min-height` 降为内容高度，因此 76px
/// 不是无条件的最小高度。
pub const DSH_HEADER_MIN_HEIGHT: f32 = 76.0;
/// 主标题区顶部内边距 10px。
pub const DSH_HEADER_PADDING_TOP: f32 = 10.0;
/// 主标题区起始侧内边距 20px（逻辑方向，RTL 时镜像）。
pub const DSH_HEADER_PADDING_START: f32 = 20.0;
/// 主标题区结束侧内边距 28px（逻辑方向）。
pub const DSH_HEADER_PADDING_END: f32 = 28.0;

/// 内容列最小宽度 680px（`clamp(680px, 64% × 列宽, 880px)` 的下限）。
pub const DSH_CONTENT_COLUMN_MIN_WIDTH: f32 = 680.0;
/// 内容列占会话列宽的比例 0.64。
pub const DSH_CONTENT_COLUMN_RATIO: f32 = 0.64;
/// 内容列最大宽度 880px。
pub const DSH_CONTENT_COLUMN_MAX_WIDTH: f32 = 880.0;
/// 用户自定义内容宽度后，气泡回退计算使用的 640px 下限
/// （`clamp(640px, 680px - 用户宽度, 680px)`）。
pub const DSH_CONTENT_COLUMN_MIN_WIDTH_COMPACT: f32 = 640.0;

/// composer 卡片最大宽度 = 内容列宽度 + 32px。
pub const DSH_COMPOSER_WIDTH_EXTRA: f32 = 32.0;
/// composer 桌面端单侧留白 16px（`--dsh-composer-side-clearance`）。
pub const DSH_COMPOSER_SIDE_CLEARANCE: f32 = 16.0;
/// composer 嵌入/窄屏回退上限：`min(100% - 16px, 912px)` 中的 912px。
pub const DSH_COMPOSER_EMBEDDED_MAX_WIDTH: f32 = 912.0;
/// 输入区展开后的文本滚动最大高度 336px（`--dsh-composer-text-max-height`）。
pub const DSH_COMPOSER_TEXT_MAX_HEIGHT: f32 = 336.0;

/// transcript 滚动区基础内边距 16px（`padding: 16px ...`）。
pub const DSH_CHAT_SCROLL_PADDING: f32 = 16.0;
/// 用户气泡最大宽度占内容列的比例 0.702（不是 72.2%）。
pub const DSH_USER_BUBBLE_MAX_WIDTH_RATIO: f32 = 0.702;
/// 用户气泡独立挂载时的回退上限比例 0.82（`min(748px × 0.702, 82%)` 中的 82%）。
pub const DSH_USER_BUBBLE_FALLBACK_MAX_RATIO: f32 = 0.82;
/// 用户气泡回退计算的参考内容宽度 748px。
pub const DSH_USER_BUBBLE_REFERENCE_WIDTH: f32 = 748.0;
/// 用户气泡水平内边距 16px。
pub const DSH_USER_BUBBLE_PADDING_X: f32 = 16.0;
/// 用户气泡垂直内边距 10px。
pub const DSH_USER_BUBBLE_PADDING_Y: f32 = 10.0;
/// 工具/流程行默认高度 24px（`DisclosureRow` 高度，随字号增量缩放）。
pub const DSH_FLOW_ROW_HEIGHT: f32 = 24.0;
/// 流程行之间的默认间距 4px（`--dsh-chat-flow-gap` 初值）。
pub const DSH_FLOW_GAP: f32 = 4.0;
/// Assistant 回复与相邻内容的间距 12px。
pub const DSH_RESPONSE_GAP: f32 = 12.0;
/// Turn 头与后续内容的间距 16px。
pub const DSH_TURN_HEADER_GAP: f32 = 16.0;
/// 回合尾槽（steering batch 起点）的基准间距 44px，另加字号增量。
pub const DSH_TURN_TAIL_GAP: f32 = 44.0;

/// 滚动条宽度 5px（`--dsh-scrollbar-width`）。
pub const DSH_SCROLLBAR_WIDTH: f32 = 5.0;
/// 焦点环宽度 2px（`--dsw-focus-ring-width`）。
pub const DSH_FOCUS_RING_WIDTH: f32 = 2.0;
/// 普通中性扁平边框的发丝宽度 0.5px（DSH 文档要求，Chromium 画成一个设备像素）。
pub const DSH_HAIRLINE_WIDTH: f32 = 0.5;

/// 按角色给出的按钮高度：`sm` H28（R6）。
pub const DSH_BUTTON_HEIGHT_SM: f32 = 28.0;
/// 按角色给出的按钮高度：`md` H36（R9）。
pub const DSH_BUTTON_HEIGHT_MD: f32 = 36.0;
/// 标准输入框高度 H32（R9，见 `docs/ui-radius.md`）。
pub const DSH_INPUT_HEIGHT: f32 = 32.0;
/// 标准菜单内边距 4px（外框 R12、菜单项 R9；紧凑菜单外框 R9、菜单项 R6）。
pub const DSH_MENU_PADDING: f32 = 4.0;
/// 卡片内的图标块边长 40px（R6）。
pub const DSH_ICON_TILE_SIZE: f32 = 40.0;

// ---------------------------------------------------------------------------
// GPUI 差异记录
// ---------------------------------------------------------------------------

/// 一条 DSH CSS 效果在 GPUI 中的实现差异。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DshGpuiGap {
    /// DSH 特性名。
    pub feature: &'static str,
    /// DSH 的做法。
    pub dsh: &'static str,
    /// GPUI 侧的处理方式/限制。
    pub gpui: &'static str,
}

/// DSH 设计系统里**不能原样搬到 GPUI** 的效果清单。
///
/// 这不是“待办列表”的借口：每一项都说明本 crate 采用了什么可移植近似——或者明确
/// 不实现。后续迁移页面时应以这里为边界，不要把 CSS 属性名/效果伪造成常量。
pub const DSH_GPUI_GAPS: &[DshGpuiGap] = &[
    DshGpuiGap {
        feature: "backdrop-filter / vibrancy",
        dsh: "菜单 `blur(40px) saturate(150%)`；macOS 侧栏半透明玻璃与水洗渐变；模态遮罩 `--dsw-mask-blur: none`。",
        gpui: "GPUI 没有 CSS backdrop-filter/饱和度合成；用不透明或高不透明度 surface + elevation 阴影，侧栏 vibrancy 不实现。遮罩保持纯 alpha 色。",
    },
    DshGpuiGap {
        feature: "corner-shape: superellipse(1.5)",
        dsh: "支持的引擎给所有圆角表面施加 superellipse，并把 `--dsw-radius-*` 乘以 1.3889（1/0.72）。",
        gpui: "GPUI 只画圆弧圆角；DSH_RADIUS_* 是 CSS 中写下的普通圆角值（3/6/9/12/14/20），不做 1/0.72 放大。",
    },
    DshGpuiGap {
        feature: "anchor() / position-try / container queries",
        dsh: "浮动面板用 CSS anchor 定位与 position-try fallback，菜单/侧栏用容器查询与逻辑内边距。",
        gpui: "GPUI 需自行测量和布局（anchored/deferred + 手写边界回退）；本 crate 只提供尺寸与间距，不提供定位引擎。",
    },
    DshGpuiGap {
        feature: "color-mix() / light-dark() / 变量继承",
        dsh: "语义 alias 通过 CSS 变量继承组合；部分颜色用 `color-mix()`、`light-dark()` 动态计算（如 tooltip key、shimmer、渐变）。",
        gpui: "颜色在 Rust 中按主题预先解析为十六进制；未暴露的 color-mix 衍生色（如 deep-diving shimmer、渐变 think 背景）需调用方按需插值，本 crate 不伪造。",
    },
    DshGpuiGap {
        feature: "0.5px 发丝线与 box-shadow 描边",
        dsh: "普通中性边框画 0.5px；elevation 把 0.5px 描边作为 box-shadow 第一层，组件设 border: 0。",
        gpui: "0.5px 边框在 GPUI 的最终设备像素表现取决于后端/缩放；用 DshPalette::elevation_layers* 生成包含发丝层的 shadow 列表，或退化为 1px 边框。本 crate 不强制 border: 0。",
    },
    DshGpuiGap {
        feature: "@property 过渡、keyframes 与 mask 动画",
        dsh: "grid-template-columns、自定义属性、margin-top 可过渡；运行中鲸鱼、shimmer、turn preview 用 keyframes/mask 动画；reduced-motion 媒体查询关闭动画。",
        gpui: "GPUI 没有 CSS 过渡/关键帧/遮罩动画；用定时器和状态驱动动画并尊重 reduce_motion。DSH 鲸鱼/品牌 mask 资产不引入。本 crate 只给时长与 cubic-bezier 参数。",
    },
    DshGpuiGap {
        feature: "字体回退栈 / 字体特性",
        dsh: "正文与代码使用多级 font-family 回退列表；品牌字体 Montserrat 只用于品牌字样；正文支持用户字体设置。",
        gpui: "GPUI 通过字体系统选择单个字体家族，不解析 CSS 回退栈；中文/代码的回退由应用字体配置负责。本 crate 不引入 Montserrat/DSH 字标，只提供字号、行高、字重角色。",
    },
    DshGpuiGap {
        feature: "浏览器交互与平台 chrome",
        dsh: "滚动条 ::-webkit-scrollbar 伪元素、user-select、overscroll-behavior、`:hover` 媒体查询、`-webkit-app-region: drag`、Windows 标题栏和 macOS 交通灯避让。",
        gpui: "这些需要原生窗口/元素实现；本 crate 提供滚动条/焦点环/发丝线颜色与宽度，以及布局常量，不提供窗口 drag region 或浏览器滚动条。",
    },
];

#[cfg(test)]
#[allow(clippy::assertions_on_constants)]
mod tests {
    use super::*;
    use crate::tokens::hex_to_rgba;

    #[test]
    fn static_palette_is_complete_and_valid() {
        assert_eq!(
            DSH_STATIC_PALETTE.len(),
            82,
            "DSH 静态色阶数量应与 design-platform.css 一致"
        );
        let mut names: Vec<&str> = DSH_STATIC_PALETTE.iter().map(|(name, _)| *name).collect();
        for (name, value) in DSH_STATIC_PALETTE {
            assert!(
                hex_to_rgba(value).is_ok(),
                "静态色 {name}={value} 不是合法十六进制"
            );
            assert!(value.starts_with('#'), "静态色 {name} 缺少 '#'");
        }
        names.sort_unstable();
        let total = names.len();
        names.dedup();
        assert_eq!(total, names.len(), "静态色名称重复");
        assert_eq!(DSH_STATIC_PALETTE_DARK_OVERRIDES.len(), 1);
        assert_eq!(DSH_STATIC_NEUTRAL_BLUISH_60, "#F5F6F7");
        assert_eq!(DSH_STATIC_NEUTRAL_BLUISH_60_DARK, "#F9FAFB");
        assert_eq!(DSH_REFERENCE_COMMIT, "c66d0951");
    }

    #[test]
    fn key_static_values_match_dsh_source() {
        assert_eq!(DSH_STATIC_DEEPSEEK_500, "#4176E6");
        assert_eq!(DSH_STATIC_DEEPSEEK_400, "#7AAAFF");
        assert_eq!(DSH_STATIC_DEEPSEEK_50, "#EDF3FE");
        assert_eq!(DSH_STATIC_DEEPSEEK_100, "#E4EDFD");
        assert_eq!(DSH_STATIC_BLUE_600, "#2563EB");
        assert_eq!(DSH_STATIC_NEUTRAL_BLUISH_1000, "#0F1115");
        assert_eq!(DSH_STATIC_NEUTRAL_BLUISH_950, "#151517");
        assert_eq!(DSH_STATIC_NEUTRAL_BLUISH_900, "#1B1B1C");
        assert_eq!(DSH_STATIC_NEUTRAL_BLUISH_875, "#232324");
        assert_eq!(DSH_STATIC_NEUTRAL_BLUISH_850, "#2C2C2E");
        assert_eq!(DSH_STATIC_NEUTRAL_BLUISH_800, "#353638");
        assert_eq!(DSH_STATIC_NEUTRAL_BLUISH_50, "#F9FAFB");
        assert_eq!(DSH_STATIC_NEUTRAL_BLUISH_300, "#CFD3D6");
        assert_eq!(DSH_STATIC_NEUTRAL_BLUISH_400, "#ADB2B8");
        assert_eq!(DSH_STATIC_NEUTRAL_BLUISH_600, "#81858C");
        assert_eq!(DSH_STATIC_NEUTRAL_BLUISH_700, "#61666B");
        assert_eq!(DSH_STATIC_NEUTRAL_BLUISH_750, "#43454A");
        assert_eq!(DSH_STATIC_RED_600, "#EC1313");
        assert_eq!(DSH_STATIC_RED_400, "#F25A5A");
        assert_eq!(DSH_STATIC_GREEN_500, "#22C55E");
        assert_eq!(DSH_STATIC_AMBER_500, "#F59E0B");
        // 透明度量化：8% → 0x14，12% → 0x1F。
        assert_eq!(DSH_STATIC_GREEN_500_A08, "#22C55E14");
        assert_eq!(DSH_STATIC_GREEN_500_A12, "#22C55E1F");
        assert_eq!(DSH_STATIC_RED_600_A08, "#EC131314");
        assert_eq!(DSH_STATIC_RED_400_A12, "#F25A5A1F");
    }

    #[test]
    fn typography_roles_match_dsh_source() {
        assert_eq!(DSH_TYPE_ROLES.len(), 27);
        let mut names: Vec<&str> = DSH_TYPE_ROLES.iter().map(|(name, _)| *name).collect();
        names.sort_unstable();
        let total = names.len();
        names.dedup();
        assert_eq!(total, names.len(), "排版角色名称重复");

        assert_eq!(DSH_TYPE_BODY, DshTypeStyle::new(14.0, 24.0, 400));
        assert_eq!(DSH_TYPE_CONTROL, DshTypeStyle::new(14.0, 22.0, 400));
        assert_eq!(DSH_TYPE_FLOW, DshTypeStyle::new(13.0, 24.0, 400));
        assert_eq!(DSH_TYPE_COMPACT, DshTypeStyle::new(13.0, 20.0, 400));
        assert_eq!(DSH_TYPE_SMALL, DshTypeStyle::new(12.0, 18.0, 400));
        assert_eq!(DSH_TYPE_MICRO, DshTypeStyle::new(11.0, 14.0, 400));
        assert_eq!(DSH_TYPE_CODE, DshTypeStyle::new(11.0, 19.0, 400));
        assert_eq!(DSH_TYPE_CODE_INLINE, DshTypeStyle::new(12.0, 19.0, 400));
        assert_eq!(DSH_TYPE_CODE_SMALL, DshTypeStyle::new(11.0, 16.0, 400));
        assert_eq!(DSH_TYPE_BODY_STRONG.weight, 600);
        assert_eq!(DSH_TYPE_H1, DshTypeStyle::new(20.0, 28.0, 700));
        assert_eq!(DSH_TYPE_H2, DshTypeStyle::new(17.0, 26.0, 700));
        assert_eq!(DSH_TYPE_H3, DshTypeStyle::new(16.0, 24.0, 700));
        assert_eq!(DSH_TYPE_H4, DshTypeStyle::new(14.0, 24.0, 600));
        assert_eq!(DSH_TYPE_TABLE, DshTypeStyle::new(13.0, 22.0, 400));
        assert_eq!(DSH_TYPE_TABLE_HEAD, DshTypeStyle::new(13.0, 22.0, 500));

        for (name, style) in DSH_TYPE_ROLES {
            assert!(
                (11.0..=24.0).contains(&style.size_px),
                "排版角色 {name} 字号 {} 超出 11–24px",
                style.size_px
            );
            assert!(
                style.line_height_px >= style.size_px,
                "排版角色 {name} 行高小于字号"
            );
            let ratio = style.line_height_px / style.size_px;
            assert!(
                (1.1..=2.0).contains(&ratio),
                "排版角色 {name} 行高倍数 {ratio} 超出合理区间"
            );
            assert!(
                matches!(style.weight, 400 | 500 | 600 | 700),
                "排版角色 {name} 使用了未登记的字重 {}",
                style.weight
            );
        }
        assert_eq!(DSH_FONT_WEIGHT_REGULAR, 400);
        assert_eq!(DSH_FONT_WEIGHT_MEDIUM, 500);
        assert_eq!(DSH_FONT_WEIGHT_SEMIBOLD, 600);
        assert_eq!(DSH_FONT_WEIGHT_BOLD, 700);
    }

    #[test]
    fn radius_scale_matches_dsh_source() {
        assert_eq!(DSH_RADIUS_SCALE, [3.0, 6.0, 9.0, 12.0, 14.0, 20.0]);
        assert_eq!(DSH_RADIUS_XS, 3.0);
        assert_eq!(DSH_RADIUS_SM, 6.0);
        assert_eq!(DSH_RADIUS_MD, 9.0);
        assert_eq!(DSH_RADIUS_LG, 12.0);
        assert_eq!(DSH_RADIUS_XL, 14.0);
        assert_eq!(DSH_RADIUS_PANEL, 20.0);
        for pair in DSH_RADIUS_SCALE.windows(2) {
            assert!(pair[1] > pair[0], "DSH 圆角阶梯必须严格递增");
        }
    }

    #[test]
    fn spacing_scale_is_monotonic_and_matches_observations() {
        for pair in DSH_SPACE_SCALE.windows(2) {
            assert!(pair[1] > pair[0], "DSH 间距集合必须严格递增");
        }
        assert_eq!(
            DSH_SPACE_SCALE,
            [
                0.0, 2.0, 4.0, 6.0, 8.0, 10.0, 12.0, 14.0, 16.0, 20.0, 24.0, 32.0, 44.0
            ]
        );
        assert_eq!(DSH_SPACE_12, 12.0);
        assert_eq!(DSH_SPACE_16, 16.0);
        assert_eq!(DSH_SPACE_44, 44.0);
    }

    #[test]
    fn motion_scale_matches_dsh_source() {
        assert_eq!(DSH_MOTION_DURATION_SCALE_MS, [100, 120, 150, 160, 200, 300]);
        for pair in DSH_MOTION_DURATION_SCALE_MS.windows(2) {
            assert!(pair[1] > pair[0], "DSH 动效时长必须严格递增");
        }
        assert_eq!(DSH_DURATION_FAST_MS, 100);
        assert_eq!(DSH_DURATION_BASE_MS, 200);
        assert_eq!(DSH_DURATION_SLOW_MS, 300);
        assert_eq!(DSH_EASE_IN_OUT, [0.4, 0.0, 0.2, 1.0]);
        assert_eq!(DSH_EASE_OUT, [0.0, 0.0, 0.58, 1.0]);
        assert_eq!(DSH_EASE, [0.25, 0.1, 0.25, 1.0]);
        assert_eq!(DSH_EASE_IN, [0.4, 0.0, 1.0, 1.0]);
        for (name, curve) in DSH_EASING_CURVES {
            let [x1, _, x2, _] = curve;
            assert!(
                (0.0..=1.0).contains(&x1) && (0.0..=1.0).contains(&x2),
                "缓动曲线 {name} 的 x 控制点越界: {curve:?}"
            );
            assert!(curve.iter().all(|value| value.is_finite()));
        }
    }

    #[test]
    fn layout_constants_match_dsh_source() {
        assert_eq!(DSH_SIDEBAR_DEFAULT_WIDTH, 280.0);
        assert_eq!(DSH_SIDEBAR_MIN_WIDTH, 264.0);
        assert_eq!(DSH_SIDEBAR_MAX_WIDTH, 420.0);
        assert_eq!(DSH_SIDEBAR_COLLAPSED_WIDTH, 56.0);
        assert_eq!(DSH_SIDEBAR_DRAWER_BREAKPOINT, 768.0);
        assert_eq!(DSH_SIDEBAR_AUTO_COLLAPSE, 1024.0);
        assert_eq!(DSH_CENTER_MIN_WIDTH, 400.0);
        assert_eq!(DSH_RIGHTBAR_MIN_WIDTH, 300.0);
        assert_eq!(DSH_RIGHTBAR_MAX_RATIO, 0.70);
        assert_eq!(DSH_RIGHTBAR_DEFAULT_RATIO, 0.45);
        assert_eq!(DSH_HEADER_MIN_HEIGHT, 76.0);
        assert_eq!(DSH_CONTENT_COLUMN_MIN_WIDTH, 680.0);
        assert_eq!(DSH_CONTENT_COLUMN_RATIO, 0.64);
        assert_eq!(DSH_CONTENT_COLUMN_MAX_WIDTH, 880.0);
        assert_eq!(DSH_CONTENT_COLUMN_MIN_WIDTH_COMPACT, 640.0);
        assert_eq!(DSH_COMPOSER_WIDTH_EXTRA, 32.0);
        assert_eq!(DSH_COMPOSER_SIDE_CLEARANCE, 16.0);
        assert_eq!(DSH_COMPOSER_EMBEDDED_MAX_WIDTH, 912.0);
        assert_eq!(DSH_CHAT_SCROLL_PADDING, 16.0);
        assert_eq!(DSH_USER_BUBBLE_MAX_WIDTH_RATIO, 0.702);
        assert_eq!(DSH_USER_BUBBLE_FALLBACK_MAX_RATIO, 0.82);
        assert_eq!(DSH_USER_BUBBLE_REFERENCE_WIDTH, 748.0);
        let reference_cap = DSH_USER_BUBBLE_REFERENCE_WIDTH * DSH_USER_BUBBLE_MAX_WIDTH_RATIO;
        assert!(
            (reference_cap - 525.096).abs() < 0.001,
            "748px × 0.702 ≈ 525.096px，实际 {reference_cap}"
        );
        assert_eq!(DSH_USER_BUBBLE_PADDING_X, 16.0);
        assert_eq!(DSH_USER_BUBBLE_PADDING_Y, 10.0);
        assert_eq!(DSH_FLOW_ROW_HEIGHT, 24.0);
        assert_eq!(DSH_FLOW_GAP, 4.0);
        assert_eq!(DSH_RESPONSE_GAP, 12.0);
        assert_eq!(DSH_TURN_HEADER_GAP, 16.0);
        assert_eq!(DSH_TURN_TAIL_GAP, 44.0);
        assert_eq!(DSH_SCROLLBAR_WIDTH, 5.0);
        assert_eq!(DSH_FOCUS_RING_WIDTH, 2.0);
        assert_eq!(DSH_HAIRLINE_WIDTH, 0.5);
        assert_eq!(DSH_BUTTON_HEIGHT_SM, 28.0);
        assert_eq!(DSH_BUTTON_HEIGHT_MD, 36.0);
        assert_eq!(DSH_INPUT_HEIGHT, 32.0);
        assert_eq!(DSH_MENU_PADDING, 4.0);
        assert_eq!(DSH_ICON_TILE_SIZE, 40.0);

        assert!(DSH_SIDEBAR_COLLAPSED_WIDTH < DSH_SIDEBAR_MIN_WIDTH);
        assert!(DSH_SIDEBAR_MIN_WIDTH < DSH_SIDEBAR_DEFAULT_WIDTH);
        assert!(DSH_SIDEBAR_DEFAULT_WIDTH < DSH_SIDEBAR_MAX_WIDTH);
        assert!(DSH_SIDEBAR_DRAWER_BREAKPOINT < DSH_SIDEBAR_AUTO_COLLAPSE);
        assert!(DSH_CENTER_MIN_WIDTH < DSH_RIGHTBAR_MIN_WIDTH + DSH_CONTENT_COLUMN_MIN_WIDTH);
        assert!(DSH_CONTENT_COLUMN_MIN_WIDTH_COMPACT < DSH_CONTENT_COLUMN_MIN_WIDTH);
        assert!(DSH_CONTENT_COLUMN_MIN_WIDTH < DSH_CONTENT_COLUMN_MAX_WIDTH);
        assert!(DSH_COMPOSER_SIDE_CLEARANCE * 2.0 < DSH_CONTENT_COLUMN_MIN_WIDTH);
        assert!(DSH_BUTTON_HEIGHT_SM < DSH_INPUT_HEIGHT);
        assert!(DSH_INPUT_HEIGHT < DSH_BUTTON_HEIGHT_MD);
    }

    #[test]
    fn elevation_layers_match_dsh_source() {
        assert_eq!(
            DSH_SHADOW_LV1,
            [DshShadowLayer::new(0.0, 2.0, 4.0, 0.0, "#0000000D")]
        );
        assert_eq!(
            DSH_SHADOW_LV1_BLUR,
            [DshShadowLayer::new(0.0, 4.0, 12.0, 0.0, "#00000005")]
        );
        assert_eq!(
            DSH_SHADOW_LV2,
            [
                DshShadowLayer::new(0.0, 4.0, 12.0, 0.0, "#00000005"),
                DshShadowLayer::new(0.0, 2.0, 8.0, 0.0, "#0000000A"),
            ]
        );
        assert_eq!(
            DSH_SHADOW_LV3,
            [
                DshShadowLayer::new(0.0, 0.0, 1.0, 0.0, "#00000033"),
                DshShadowLayer::new(0.0, 0.0, 4.0, 0.0, "#00000005"),
                DshShadowLayer::new(0.0, 12.0, 32.0, 0.0, "#00000014"),
            ]
        );
        assert_eq!(
            DSH_ELEVATION_PANEL_LAYERS,
            [
                DshShadowLayer::new(0.0, 3.0, 8.0, 0.0, "#00000008"),
                DshShadowLayer::new(0.0, 0.0, 16.0, 0.0, "#00000005"),
            ]
        );
        assert_eq!(
            DSH_ELEVATION_PROMINENT_LAYERS,
            [
                DshShadowLayer::new(0.0, 3.0, 8.0, 0.0, "#0000000A"),
                DshShadowLayer::new(0.0, 0.0, 20.0, 0.0, "#0000000D"),
            ]
        );
        assert_eq!(
            DSH_ELEVATION_SOFT_LAYERS,
            [
                DshShadowLayer::new(0.0, 4.0, 16.0, 0.0, "#00000008"),
                DshShadowLayer::new(0.0, 0.0, 24.0, 0.0, "#00000008"),
            ]
        );
        assert_eq!(DSH_ELEVATION_HAIRLINE_WIDTH, 0.5);
        assert_eq!(
            dsh_elevation_residual_layers(DshElevationKind::Panel),
            DSH_ELEVATION_PANEL_LAYERS
        );
        assert_eq!(
            dsh_elevation_residual_layers(DshElevationKind::Prominent),
            DSH_ELEVATION_PROMINENT_LAYERS
        );
        assert_eq!(
            dsh_elevation_residual_layers(DshElevationKind::Soft),
            DSH_ELEVATION_SOFT_LAYERS
        );
        for layer in DSH_SHADOW_LV1
            .iter()
            .chain(DSH_SHADOW_LV1_BLUR.iter())
            .chain(DSH_SHADOW_LV2.iter())
            .chain(DSH_SHADOW_LV3.iter())
            .chain(DSH_ELEVATION_PANEL_LAYERS.iter())
            .chain(DSH_ELEVATION_PROMINENT_LAYERS.iter())
            .chain(DSH_ELEVATION_SOFT_LAYERS.iter())
        {
            assert!(
                hex_to_rgba(layer.color).is_ok(),
                "阴影颜色非法: {}",
                layer.color
            );
            assert!(layer.blur >= 0.0 && layer.spread >= 0.0);
        }
    }

    #[test]
    fn gpui_gaps_are_documented_and_unique() {
        assert!(
            DSH_GPUI_GAPS.len() >= 8,
            "GPUI 差异清单应覆盖 blur/superellipse/anchor/color-mix/hairline/motion/font/window"
        );
        let mut features: Vec<&str> = DSH_GPUI_GAPS.iter().map(|gap| gap.feature).collect();
        for gap in DSH_GPUI_GAPS {
            assert!(!gap.dsh.is_empty() && !gap.gpui.is_empty());
        }
        features.sort_unstable();
        let total = features.len();
        features.dedup();
        assert_eq!(total, features.len(), "GPUI 差异条目重复");
    }
}
