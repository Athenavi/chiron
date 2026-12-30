//! DSH 语义主题（颜色契约）。
//!
//! 本模块把 DSH `packages/client/ui-theme/src/styles/design-platform.css` 的
//! `--dsw-alias-*` / `--dsw-specific-*` 值按用途分组，供 Chiron 桌面端、Web（wasm）与
//! 后续组件迁移共用。数值来源、透明度量化规则与 GPUI 差异见 [`crate::dsh_tokens`]。
//!
//! # 与旧主题的关系
//!
//! [`crate::theme::ChironTheme`] 是重构前的 23 字段公共契约，继续保留；其 23 个颜色值现在
//! 由 [`DshTheme::compat`] 从本模块的主题按表映射生成，旧 `shell.rs` 不改也会换到 DSH
//! 色板。新代码应直接使用 [`DshTheme`] / [`DshPalette`]：
//!
//! - `DSH_LIGHT.palette.label.primary`：主文本；
//! - `DSH_DARK.palette.bg.sidebar`：侧栏底色；
//! - `DSH_LIGHT.palette.state.business_primary`：业务蓝/焦点（`#4176E6`）；
//! - `DSH_LIGHT.palette.border.l2`：普通边框；
//! - `DSH_LIGHT.palette.interactive.hover`：真正的半透明 hover 填充；
//! - `DSH_LIGHT.palette.accessible.link`：用于正文链接的 AA 安全蓝。
//!
//! # 语义分组
//!
//! [`DshPalette`] 分为 `bg`、`label`、`border`、`state`、`button`、`interactive`、`mask`、
//! `scrollbar`、`markdown` 与 `accessible`。除 `accessible` 与 `border.*_opaque`（旧
//! `ChironTheme` 的不透明兼容合成值）外，所有值都是 DSH 源码原值（透明度按 8-bit 量化）。
//! 排版、圆角、间距、动效、阴影与布局尺寸不随主题变化，位于 [`crate::dsh_tokens`]。
//!
//! # 可访问性偏离（明示，不悄悄降低门槛）
//!
//! DSH 原值中有几处用于小字号正文/状态文本时不满足 WCAG AA（正文 4.5:1）或非文本 3:1：
//!
//! | 角色 | DSH 原值（浅/深） | 实测对比度 | 本层处理 |
//! |---|---|---|---|
//! | `label.link` | `#4176E6` / `#7AAAFF` | 浅色白底 4.23:1 | 原值保留；正文链接用 `accessible.link` |
//! | `state.business_primary` | `#4176E6` / `#7AAAFF` | 浅色白底 4.23:1（非文本 ≥3:1 达标） | 原值保留，用于焦点/图形；文本用 `accessible.info` |
//! | `state.success_primary` | `#22C55E` / `#22C55E` | 浅色白底 2.28:1（<3:1） | 原值保留；状态文本/图标用 `accessible.success` |
//! | `state.warn_primary` | `#F59E0B` / `#F59E0B` | 浅色白底 2.15:1（<3:1） | 原值保留；状态文本/图标用 `accessible.warning` |
//! | `state.error_primary` | `#EC1313` / `#F25A5A` | 浅色白底 4.50:1；深色 `#2C2C2E` 上 4.24:1 | 原值保留；错误正文用 `accessible.error` |
//!
//! `accessible` 组是 **Chiron 的可访问文本扩展**，不是 DSH 上游 token：
//!
//! - 浅色 `accessible.link` / `accessible.info` = `#2563EB`（DSH 静态 `blue-600`；白底 5.17:1，
//!   `#F9FAFB` 上 4.95:1）；
//! - 浅色 `accessible.success` = `#15803D`、`accessible.warning` = `#B45309`、
//!   `accessible.error` = `#DC2626`（沿用 Chiron 旧主题已通过 AA 的文本色；DSH 原值更亮）；
//! - 深色 `accessible.link` / `info` / `success` / `warning` 与 DSH 原值相同（它们在深色
//!   面板上均 ≥4.5:1）；`accessible.error` = `#FF8787`（DSH `red-400` 的提亮变体，`#353638`
//!   上 5.22:1）。
//!
//! 因此 [`crate::theme::ChironTheme`] 的 `link` / `success` / `warning` / `danger` / `info`
//! 兼容字段映射到 `accessible.*`，而 `accent` / `focus_ring` 等仍映射 DSH 原值。相应地，
//! `label.tertiary` 与 `label.caption` 也保留 DSH 原值：浅色白底分别约 3.71:1 / 2.13:1，
//! 未达正文 AA，只应用于非关键的元信息/占位符；正文请用 `label.primary` / `label.secondary`。
//! 所有这些偏离都在测试中被钉住，改变数值必须同步更新测试与文档。

use crate::dsh_tokens::{DshElevationKind, DshShadowLayer, dsh_elevation_residual_layers};
use crate::theme::{ThemeMode, ThemeName};

// ---------------------------------------------------------------------------
// 分组语义色结构体
// ---------------------------------------------------------------------------

/// 背景/表面语义色。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DshBgColors {
    /// 页面/应用最外层背景（`--dsw-alias-bg-base`）。
    pub base: &'static str,
    /// 第 1 层表面（`--dsw-alias-bg-layer-1`）。
    pub layer_1: &'static str,
    /// 第 2 层表面（`--dsw-alias-bg-layer-2`，设置卡默认填充）。
    pub layer_2: &'static str,
    /// 第 3 层表面（`--dsw-alias-bg-layer-3`）。
    pub layer_3: &'static str,
    /// 侧栏填充（`--dsw-specific-sidebar-fill`）。
    pub sidebar: &'static str,
    /// 侧栏导航当前项填充（`--dsw-specific-sidebar-nav-item-active`）。
    pub sidebar_nav_active: &'static str,
    /// 侧栏导航当前项强调填充（`--dsw-specific-sidebar-nav-item-active-accent`）。
    pub sidebar_nav_active_accent: &'static str,
    /// 用户消息气泡（`--dsw-specific-bubble`）。
    pub bubble: &'static str,
    /// 用户气泡高亮/选中背景（`--dsw-specific-bubble-highlight`）。
    pub bubble_highlight: &'static str,
    /// 代码块背景（`--dsw-alias-markdown-code-block`）。
    pub code: &'static str,
    /// 代码块顶部 banner 背景（`--dsw-alias-markdown-code-block-banner`）。
    pub code_banner: &'static str,
    /// 行内代码背景（`--dsw-alias-markdown-inline-code`）。
    pub inline_code: &'static str,
    /// 菜单表面（`--dsw-specific-menu`，含 alpha；macOS 深色/浅色另有 94% 不透明回退）。
    pub menu: &'static str,
    /// 菜单分组头（`--dsw-alias-menu-group-header-fill`，含 alpha）。
    pub menu_group_header: &'static str,
    /// 输入框主表面（`--dsw-specific-input-major`）。
    pub input: &'static str,
    /// 登录输入框表面（`--dsw-specific-login-input`）。
    pub login_input: &'static str,
    /// 覆盖层表面（`--dsw-alias-bg-overlay`）。
    pub overlay: &'static str,
    /// 骨架屏填充（`--dsw-alias-bg-skeleton`）。
    pub skeleton: &'static str,
    /// 平台模块填充（`--dsw-alias-bg-module-platform`）。
    pub module_platform: &'static str,
    /// 多选背景（`--dsw-alias-bg-multi-select`）。
    pub multi_select: &'static str,
    /// 选择器项背景（`--dsw-specific-selector`）。
    pub selector: &'static str,
    /// 提示背景（`--dsw-specific-tip`）。
    pub tip: &'static str,
    /// Toast 背景（`--dsw-alias-toast-bg`）。
    pub toast: &'static str,
    /// Tooltip 背景（`--dsw-alias-tooltip-bg`）。
    pub tooltip: &'static str,
    /// HoverCard 背景（`--dsw-alias-hovercard-bg`）。
    pub hovercard: &'static str,
    /// 独立卡片填充（`--dsw-alias-card-fill`）。
    pub card: &'static str,
    /// 卡片悬停填充（`--dsw-alias-card-fill-hover`）。
    pub card_hover: &'static str,
    /// 卡片内的半透明瓦片（`--dsw-alias-card-tile-fill`）。
    pub card_tile: &'static str,
    /// 指南入口主视觉背景（`--dsw-specific-guide-hero`）。
    pub guide_hero: &'static str,
    /// 文档预览背景（`--dsw-alias-bg-document-preview`）。
    pub document_preview: &'static str,
    /// 文件上传轨道（`--dsw-specific-file-upload-track`，两主题相同）。
    pub file_upload_track: &'static str,
}

/// 文本/图标语义色。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DshLabelColors {
    /// 主文本（`--dsw-alias-label-primary`）。
    pub primary: &'static str,
    /// 次要文本（`--dsw-alias-label-secondary`）。
    pub secondary: &'static str,
    /// 三级文本（`--dsw-alias-label-tertiary`）。
    pub tertiary: &'static str,
    /// 说明/标题小字（`--dsw-alias-label-caption`）。
    pub caption: &'static str,
    /// 低对比/淡化标签（`--dsw-alias-label-dimmed`）。
    pub dimmed: &'static str,
    /// DSH 链接色（`--dsw-alias-link`；浅色白底 4.23:1，正文链接请用 `accessible.link`）。
    pub link: &'static str,
    /// 彩色表面上的文本/图标（`--dsw-alias-label-on-color`）。
    pub on_color: &'static str,
    /// 主色按钮上的文本（`--dsw-alias-label-primary-foreground`）。
    pub primary_foreground: &'static str,
    /// 反色主文本（`--dsw-alias-label-primary-inverted`）。
    pub primary_inverted: &'static str,
    /// 淡化主文本（`--dsw-alias-label-primary-dimmed`）。
    pub primary_dimmed: &'static str,
    /// 偏蓝主文本（`--dsw-alias-label-primary-bluish`）。
    pub primary_bluish: &'static str,
    /// 菜单图标色（`--dsw-alias-menu-icon`）。
    pub menu_icon: &'static str,
    /// 微光/骨架高光（`--dsw-alias-label-shimmer`，含 alpha）。
    pub shimmer: &'static str,
}

/// 边框语义色（均含 alpha）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DshBorderColors {
    /// 最浅边框 L1（浅色黑 4% / 深色白 6%）。
    pub l1: &'static str,
    /// 普通边框 L2（浅色黑 10% / 深色白 12%）。
    pub l2: &'static str,
    /// 强边框 L3（浅色黑 12% / 深色白 16%）。
    pub l3: &'static str,
    /// 最强边框 L4（浅色黑 16% / 深色白 20%）。
    pub l4: &'static str,
    /// 深色主题细边框（浅色同 L2，深色为白 6%；`--dsw-alias-border-l2-darkmode-thin`）。
    pub l2_thin: &'static str,
    /// 选中态边框（`--dsw-alias-border-selected`）。
    pub selected: &'static str,
    /// 旧 `ChironTheme::border` 的不透明兼容值：把 `l2` 合成到 `bg.base` 上。
    ///
    /// **不是 DSH 上游 token**。旧 shell 用 `hex_to_rgb_u32` 读取 `border`（丢弃 alpha），
    /// 直接给 `#0000001A` 会画成纯黑。按 8-bit 合成：浅色 `#E5E5E5`（白底黑 10%），
    /// 深色 `#313133`（`#151517` 上白 12%）。
    pub l2_opaque: &'static str,
    /// 旧 `ChironTheme::border_strong` 的不透明兼容值：把 `l4` 合成到 `bg.base` 上。
    ///
    /// 浅色 `#D6D6D6`（白底黑 16%），深色 `#444445`（`#151517` 上白 20%）。
    pub l4_opaque: &'static str,
}

/// 状态语义色（业务、成功、警告、错误、完成、空闲、diff）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DshStateColors {
    /// 业务蓝/焦点（`--dsw-alias-state-business-primary`）。
    pub business_primary: &'static str,
    /// 业务浅底（`--dsw-alias-state-business-tertiary`）。
    pub business_tertiary: &'static str,
    /// 成功主色（`--dsw-alias-state-success-primary`）。
    pub success_primary: &'static str,
    /// 成功次色（`--dsw-alias-state-success-secondary`）。
    pub success_secondary: &'static str,
    /// 成功浅底（`--dsw-alias-state-success-tertiary`）。
    pub success_tertiary: &'static str,
    /// 警告主色（`--dsw-alias-state-warn-primary`）。
    pub warn_primary: &'static str,
    /// 警告次色（`--dsw-alias-state-warn-secondary`）。
    pub warn_secondary: &'static str,
    /// 警告浅底（`--dsw-alias-state-warn-tertiary`）。
    pub warn_tertiary: &'static str,
    /// 警告标签色（`--dsw-alias-state-warn-label`）。
    pub warn_label: &'static str,
    /// 错误主色（`--dsw-alias-state-error-primary`）。
    pub error_primary: &'static str,
    /// 错误次色（`--dsw-alias-state-error-secondary`）。
    pub error_secondary: &'static str,
    /// 完成主色（`--dsw-alias-state-done-primary`，紫色系）。
    pub done_primary: &'static str,
    /// 空闲主色（`--dsw-alias-state-idle-primary`）。
    pub idle_primary: &'static str,
    /// diff 新增背景（`--dsw-alias-code-diff-added`）。
    pub diff_added: &'static str,
    /// diff 删除背景（`--dsw-alias-code-diff-deleted`）。
    pub diff_deleted: &'static str,
}

/// 按钮语义色。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DshButtonColors {
    /// 主按钮填充（`--dsw-alias-button-primary-fill`，DSH 为黑白主色而非蓝）。
    pub primary_fill: &'static str,
    /// 主按钮悬停（`--dsw-alias-button-primary-hover`）。
    pub primary_hover: &'static str,
    /// 主按钮淡化（`--dsw-alias-button-primary-dimmed`）。
    pub primary_dimmed: &'static str,
    /// 对比按钮填充（`--dsw-alias-button-contrast-fill`）。
    pub contrast_fill: &'static str,
    /// 抬升按钮填充（`--dsw-alias-button-elevated-fill`）。
    pub elevated_fill: &'static str,
    /// 浮动按钮填充（`--dsw-alias-button-floating-fill`）。
    pub floating_fill: &'static str,
    /// 浮动按钮悬停（`--dsw-alias-button-floating-hover`）。
    pub floating_hover: &'static str,
    /// Ghost 激活填充（`--dsw-alias-button-ghost-active-fill`）。
    pub ghost_active_fill: &'static str,
    /// Ghost 激活悬停（`--dsw-alias-button-ghost-active-hover`）。
    pub ghost_active_hover: &'static str,
    /// Ghost 激活边框（`--dsw-alias-button-ghost-active-border`）。
    pub ghost_active_border: &'static str,
    /// 信息按钮填充（`--dsw-alias-button-info-fill`）。
    pub info_fill: &'static str,
    /// 信息按钮悬停（`--dsw-alias-button-info-hover`）。
    pub info_hover: &'static str,
    /// 工具条按钮半透明填充（`--dsw-alias-button-tool-bar-fill`）。
    pub toolbar_fill: &'static str,
    /// 工具条按钮半透明悬停（`--dsw-alias-button-tool-bar-hover`）。
    pub toolbar_hover: &'static str,
    /// 工具条隐藏/不可见按钮填充（`--dsw-alias-button-tool-bar-fill-invisible`）。
    pub toolbar_fill_invisible: &'static str,
}

/// 交互状态语义色（hover/active/选中/回合触发）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DshInteractiveColors {
    /// 悬停填充（`--dsw-alias-interactive-bg-hover`，含 alpha）。
    pub hover: &'static str,
    /// 按下/激活填充（`--dsw-alias-interactive-bg-active`，含 alpha）。
    pub active: &'static str,
    /// 强调悬停（`--dsw-alias-interactive-bg-hover-accent`，含 alpha）。
    pub hover_accent: &'static str,
    /// 危险悬停（`--dsw-alias-interactive-bg-hover-danger`，含 alpha）。
    pub hover_danger: &'static str,
    /// 不透明悬停填充（`--dsw-alias-interactive-bg-hover-solid`）。
    pub hover_solid: &'static str,
    /// 外观选中填充（`--dsw-alias-appearance-selected-fill`）。
    pub selected_fill: &'static str,
    /// 外观选中边框（`--dsw-alias-appearance-selected-border`）。
    pub selected_border: &'static str,
    /// 回合触发背景（`--dsw-alias-turn-trigger-bg`）。
    pub turn_trigger_bg: &'static str,
    /// 回合触发背景悬停（`--dsw-alias-turn-trigger-bg-hover`）。
    pub turn_trigger_bg_hover: &'static str,
}

/// 遮罩/蒙层语义色（含 alpha）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DshMaskColors {
    /// 主遮罩（`--dsw-alias-bg-mask-1`；Modal 与抽屉使用；浅色 24%，深色 50%）。
    pub mask_1: &'static str,
    /// 次遮罩（`--dsw-alias-bg-mask-2`）。
    pub mask_2: &'static str,
    /// 重遮罩（`--dsw-alias-bg-mask-3`，两主题均 48% 黑）。
    pub mask_3: &'static str,
    /// 照片查看遮罩（`--dsw-alias-bg-mask-photo`，88% 黑）。
    pub photo: &'static str,
    /// 拖放遮罩（`--dsw-alias-bg-mask-drop`）。
    pub drop: &'static str,
}

/// 滚动条语义色（只提供颜色；宽度见 [`crate::dsh_tokens::DSH_SCROLLBAR_WIDTH`]）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DshScrollbarColors {
    /// 基础表面滑块（`--dsw-alias-scrollbar-bg-l1`）。
    pub thumb_l1: &'static str,
    /// 抬高表面滑块（`--dsw-alias-scrollbar-bg-l2`）。
    pub thumb_l2: &'static str,
    /// 基础表面滑块悬停（`--dsw-alias-scrollbar-hover-l1`）。
    pub thumb_hover_l1: &'static str,
    /// 抬高表面滑块悬停（`--dsw-alias-scrollbar-hover-l2`）。
    pub thumb_hover_l2: &'static str,
}

/// Markdown 专用语义色（代码块/行内代码背景在 `bg` 组）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DshMarkdownColors {
    /// 引用块背景（`--dsw-alias-markdown-citation`）。
    pub citation: &'static str,
    /// 引用条（`--dsw-alias-markdown-quote-bar`）。
    pub quote_bar: &'static str,
    /// 占位符背景（`--dsw-alias-markdown-placeholder`）。
    pub placeholder: &'static str,
    /// 标签背景（`--dsw-alias-markdown-tag`）。
    pub tag: &'static str,
    /// 代码分段选中背景（`--dsw-alias-markdown-code-segment-selected`）。
    pub code_segment_selected: &'static str,
    /// 代码分段未选中背景（`--dsw-alias-markdown-code-segment-unselected`）。
    pub code_segment_unselected: &'static str,
}

/// Chiron 的可访问文本扩展色（**不是** DSH 上游 token）。
///
/// 用于 DSH 原值在相应主题/表面上达不到 WCAG AA 的小字号文本与状态图标。详见模块文档
/// 的偏离表；测试要求这些颜色在 base、sidebar、layer 1–3、card、code 上 ≥4.5:1。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DshAccessibleTextColors {
    /// AA 安全链接/信息蓝。
    pub link: &'static str,
    /// AA 安全成功文本/图标。
    pub success: &'static str,
    /// AA 安全警告文本/图标。
    pub warning: &'static str,
    /// AA 安全危险/错误文本。
    pub error: &'static str,
    /// AA 安全信息文本/图标。
    pub info: &'static str,
}

/// 一套完整的 DSH 语义颜色。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DshPalette {
    /// 背景/表面。
    pub bg: DshBgColors,
    /// 文本/图标。
    pub label: DshLabelColors,
    /// 边框。
    pub border: DshBorderColors,
    /// 业务/状态。
    pub state: DshStateColors,
    /// 按钮。
    pub button: DshButtonColors,
    /// 交互状态。
    pub interactive: DshInteractiveColors,
    /// 遮罩。
    pub mask: DshMaskColors,
    /// 滚动条。
    pub scrollbar: DshScrollbarColors,
    /// Markdown 专用。
    pub markdown: DshMarkdownColors,
    /// 可访问文本扩展（Chiron 补充）。
    pub accessible: DshAccessibleTextColors,
}

/// [`DshPalette::entries`] 返回的颜色条目数。
pub const DSH_PALETTE_COLOR_COUNT: usize = 111;

impl DshPalette {
    /// 全部语义色（`组.字段` 名称, 十六进制值），顺序固定。
    ///
    /// 用于守卫测试、文档/诊断面板与主题对比度审计。名称唯一，值可能是 `#RRGGBB` 或
    /// 带 alpha 的 `#RRGGBBAA`。
    pub fn entries(&self) -> Vec<(&'static str, &'static str)> {
        vec![
            ("bg.base", self.bg.base),
            ("bg.layer_1", self.bg.layer_1),
            ("bg.layer_2", self.bg.layer_2),
            ("bg.layer_3", self.bg.layer_3),
            ("bg.sidebar", self.bg.sidebar),
            ("bg.sidebar_nav_active", self.bg.sidebar_nav_active),
            (
                "bg.sidebar_nav_active_accent",
                self.bg.sidebar_nav_active_accent,
            ),
            ("bg.bubble", self.bg.bubble),
            ("bg.bubble_highlight", self.bg.bubble_highlight),
            ("bg.code", self.bg.code),
            ("bg.code_banner", self.bg.code_banner),
            ("bg.inline_code", self.bg.inline_code),
            ("bg.menu", self.bg.menu),
            ("bg.menu_group_header", self.bg.menu_group_header),
            ("bg.input", self.bg.input),
            ("bg.login_input", self.bg.login_input),
            ("bg.overlay", self.bg.overlay),
            ("bg.skeleton", self.bg.skeleton),
            ("bg.module_platform", self.bg.module_platform),
            ("bg.multi_select", self.bg.multi_select),
            ("bg.selector", self.bg.selector),
            ("bg.tip", self.bg.tip),
            ("bg.toast", self.bg.toast),
            ("bg.tooltip", self.bg.tooltip),
            ("bg.hovercard", self.bg.hovercard),
            ("bg.card", self.bg.card),
            ("bg.card_hover", self.bg.card_hover),
            ("bg.card_tile", self.bg.card_tile),
            ("bg.guide_hero", self.bg.guide_hero),
            ("bg.document_preview", self.bg.document_preview),
            ("bg.file_upload_track", self.bg.file_upload_track),
            ("label.primary", self.label.primary),
            ("label.secondary", self.label.secondary),
            ("label.tertiary", self.label.tertiary),
            ("label.caption", self.label.caption),
            ("label.dimmed", self.label.dimmed),
            ("label.link", self.label.link),
            ("label.on_color", self.label.on_color),
            ("label.primary_foreground", self.label.primary_foreground),
            ("label.primary_inverted", self.label.primary_inverted),
            ("label.primary_dimmed", self.label.primary_dimmed),
            ("label.primary_bluish", self.label.primary_bluish),
            ("label.menu_icon", self.label.menu_icon),
            ("label.shimmer", self.label.shimmer),
            ("border.l1", self.border.l1),
            ("border.l2", self.border.l2),
            ("border.l3", self.border.l3),
            ("border.l4", self.border.l4),
            ("border.l2_thin", self.border.l2_thin),
            ("border.selected", self.border.selected),
            ("border.l2_opaque", self.border.l2_opaque),
            ("border.l4_opaque", self.border.l4_opaque),
            ("state.business_primary", self.state.business_primary),
            ("state.business_tertiary", self.state.business_tertiary),
            ("state.success_primary", self.state.success_primary),
            ("state.success_secondary", self.state.success_secondary),
            ("state.success_tertiary", self.state.success_tertiary),
            ("state.warn_primary", self.state.warn_primary),
            ("state.warn_secondary", self.state.warn_secondary),
            ("state.warn_tertiary", self.state.warn_tertiary),
            ("state.warn_label", self.state.warn_label),
            ("state.error_primary", self.state.error_primary),
            ("state.error_secondary", self.state.error_secondary),
            ("state.done_primary", self.state.done_primary),
            ("state.idle_primary", self.state.idle_primary),
            ("state.diff_added", self.state.diff_added),
            ("state.diff_deleted", self.state.diff_deleted),
            ("button.primary_fill", self.button.primary_fill),
            ("button.primary_hover", self.button.primary_hover),
            ("button.primary_dimmed", self.button.primary_dimmed),
            ("button.contrast_fill", self.button.contrast_fill),
            ("button.elevated_fill", self.button.elevated_fill),
            ("button.floating_fill", self.button.floating_fill),
            ("button.floating_hover", self.button.floating_hover),
            ("button.ghost_active_fill", self.button.ghost_active_fill),
            ("button.ghost_active_hover", self.button.ghost_active_hover),
            (
                "button.ghost_active_border",
                self.button.ghost_active_border,
            ),
            ("button.info_fill", self.button.info_fill),
            ("button.info_hover", self.button.info_hover),
            ("button.toolbar_fill", self.button.toolbar_fill),
            ("button.toolbar_hover", self.button.toolbar_hover),
            (
                "button.toolbar_fill_invisible",
                self.button.toolbar_fill_invisible,
            ),
            ("interactive.hover", self.interactive.hover),
            ("interactive.active", self.interactive.active),
            ("interactive.hover_accent", self.interactive.hover_accent),
            ("interactive.hover_danger", self.interactive.hover_danger),
            ("interactive.hover_solid", self.interactive.hover_solid),
            ("interactive.selected_fill", self.interactive.selected_fill),
            (
                "interactive.selected_border",
                self.interactive.selected_border,
            ),
            (
                "interactive.turn_trigger_bg",
                self.interactive.turn_trigger_bg,
            ),
            (
                "interactive.turn_trigger_bg_hover",
                self.interactive.turn_trigger_bg_hover,
            ),
            ("mask.mask_1", self.mask.mask_1),
            ("mask.mask_2", self.mask.mask_2),
            ("mask.mask_3", self.mask.mask_3),
            ("mask.photo", self.mask.photo),
            ("mask.drop", self.mask.drop),
            ("scrollbar.thumb_l1", self.scrollbar.thumb_l1),
            ("scrollbar.thumb_l2", self.scrollbar.thumb_l2),
            ("scrollbar.thumb_hover_l1", self.scrollbar.thumb_hover_l1),
            ("scrollbar.thumb_hover_l2", self.scrollbar.thumb_hover_l2),
            ("markdown.citation", self.markdown.citation),
            ("markdown.quote_bar", self.markdown.quote_bar),
            ("markdown.placeholder", self.markdown.placeholder),
            ("markdown.tag", self.markdown.tag),
            (
                "markdown.code_segment_selected",
                self.markdown.code_segment_selected,
            ),
            (
                "markdown.code_segment_unselected",
                self.markdown.code_segment_unselected,
            ),
            ("accessible.link", self.accessible.link),
            ("accessible.success", self.accessible.success),
            ("accessible.warning", self.accessible.warning),
            ("accessible.error", self.accessible.error),
            ("accessible.info", self.accessible.info),
        ]
    }

    /// 某条语义色；名称格式为 `"bg.base"` / `"label.primary"`。
    pub fn get(&self, name: &str) -> Option<&'static str> {
        self.entries()
            .into_iter()
            .find(|(entry, _)| *entry == name)
            .map(|(_, value)| value)
    }

    /// 生成 GPUI 可用的 Elevation 阴影列表：第 1 层是 DSH 的发丝描边
    /// `0 0 0 0.5px border.l4`，后两层是该 Elevation 的两层柔光。
    ///
    /// DSH 默认把描边色绑定到 `--dsw-alias-border-l4`；菜单材质在深色主题改用 L3，输入框
    /// 绑定 L2。需要这些变体时调用 [`Self::elevation_layers_with_stroke`]。
    pub const fn elevation_layers(&self, kind: DshElevationKind) -> [DshShadowLayer; 3] {
        self.elevation_layers_with_stroke(kind, self.border.l4)
    }

    /// 同 [`Self::elevation_layers`]，但显式指定发丝描边颜色。
    pub const fn elevation_layers_with_stroke(
        &self,
        kind: DshElevationKind,
        stroke_color: &'static str,
    ) -> [DshShadowLayer; 3] {
        let residual = dsh_elevation_residual_layers(kind);
        [
            DshShadowLayer::new(
                0.0,
                0.0,
                0.0,
                crate::dsh_tokens::DSH_ELEVATION_HAIRLINE_WIDTH,
                stroke_color,
            ),
            residual[0],
            residual[1],
        ]
    }
}

// ---------------------------------------------------------------------------
// 主题
// ---------------------------------------------------------------------------

/// 一套 DSH 语义主题：主题名、明暗模式与完整颜色板。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DshTheme {
    /// 主题名（复用开放前的 [`ThemeName`] 枚举，不新增变体）。
    pub name: ThemeName,
    /// 明暗模式。
    pub mode: ThemeMode,
    /// 该主题的全部语义颜色。
    pub palette: DshPalette,
}

impl DshTheme {
    /// 主题名。
    pub const fn name(&self) -> ThemeName {
        self.name
    }

    /// 是否深色主题。
    pub const fn is_dark(&self) -> bool {
        self.mode.is_dark()
    }

    /// 全部颜色条目（`组.字段` 名称, 十六进制值）。
    pub fn entries(&self) -> Vec<(&'static str, &'static str)> {
        self.palette.entries()
    }

    /// 某条语义色，见 [`DshPalette::get`]。
    pub fn color(&self, name: &str) -> Option<&'static str> {
        self.palette.get(name)
    }
}

impl From<ThemeName> for DshTheme {
    fn from(name: ThemeName) -> Self {
        dsh_theme_for(name)
    }
}

/// DSH 浅色主题（Chiron 品牌主题的浅色槽位）。
pub const DSH_LIGHT: DshTheme = DshTheme {
    name: ThemeName::ChironLight,
    mode: ThemeMode::Light,
    palette: DshPalette {
        bg: DshBgColors {
            base: "#FFFFFF",
            layer_1: "#FFFFFF",
            layer_2: "#FFFFFF",
            layer_3: "#FFFFFF",
            sidebar: "#F9FAFB",
            sidebar_nav_active: "#EBEEF2",
            sidebar_nav_active_accent: "#E4EDFD",
            bubble: "#EDF3FE",
            bubble_highlight: "#D3E2FF",
            code: "#F9FAFB",
            code_banner: "#F9FAFB",
            inline_code: "#EDEDED",
            menu: "#FCFDFEB3",
            menu_group_header: "#F8F9FAF0",
            input: "#FFFFFF",
            login_input: "#F9FAFB",
            overlay: "#E9ECF2",
            skeleton: "#0000000A",
            module_platform: "#F5F6F7",
            multi_select: "#F5F6F7",
            selector: "#F5F6F7",
            tip: "#F5F6F7",
            toast: "#353638",
            tooltip: "#2C2C2E",
            hovercard: "#2C2C2E",
            card: "#FAFAFA",
            card_hover: "#F5F5F5",
            card_tile: "#FFFFFF80",
            guide_hero: "#E5E5E5",
            document_preview: "#FFFFFF",
            file_upload_track: "#00000014",
        },
        label: DshLabelColors {
            primary: "#0F1115",
            secondary: "#61666B",
            tertiary: "#81858C",
            caption: "#ADB2B8",
            dimmed: "#E1E5EE",
            link: "#4176E6",
            on_color: "#FFFFFF",
            primary_foreground: "#FFFFFF",
            primary_inverted: "#FFFFFF",
            primary_dimmed: "#151517",
            primary_bluish: "#0E3074",
            menu_icon: "#353638",
            shimmer: "#0000004D",
        },
        border: DshBorderColors {
            l1: "#0000000A",
            l2: "#0000001A",
            l3: "#0000001F",
            l4: "#00000029",
            l2_thin: "#0000001A",
            selected: "#ADB2B8",
            l2_opaque: "#E5E5E5",
            l4_opaque: "#D6D6D6",
        },
        state: DshStateColors {
            business_primary: "#4176E6",
            business_tertiary: "#E4EDFD",
            success_primary: "#22C55E",
            success_secondary: "#4ED17E",
            success_tertiary: "#E6FAED",
            warn_primary: "#F59E0B",
            warn_secondary: "#F7AD31",
            warn_tertiary: "#FEF5E7",
            warn_label: "#DD8629",
            error_primary: "#EC1313",
            error_secondary: "#F25A5A",
            done_primary: "#7C3AED",
            idle_primary: "#D4D4D4",
            diff_added: "#22C55E14",
            diff_deleted: "#EC131314",
        },
        button: DshButtonColors {
            primary_fill: "#0F1115",
            primary_hover: "#43454A",
            primary_dimmed: "#EBEEF2",
            contrast_fill: "#61666B",
            elevated_fill: "#FFFFFF",
            floating_fill: "#FFFFFF",
            floating_hover: "#F1F3F5",
            ghost_active_fill: "#EBEEF2",
            ghost_active_hover: "#E9ECF2",
            ghost_active_border: "#979DA6",
            info_fill: "#4176E6",
            info_hover: "#7AAAFF",
            toolbar_fill: "#54555780",
            toolbar_hover: "#54555799",
            toolbar_fill_invisible: "#1F1F1F5C",
        },
        interactive: DshInteractiveColors {
            hover: "#2631480F",
            active: "#2631481A",
            hover_accent: "#26314824",
            hover_danger: "#EC13130D",
            hover_solid: "#F1F3F5",
            selected_fill: "#EBEEF2",
            selected_border: "#61666B",
            turn_trigger_bg: "#F9FAFB",
            turn_trigger_bg_hover: "#2631480F",
        },
        mask: DshMaskColors {
            mask_1: "#0000003D",
            mask_2: "#0000001F",
            mask_3: "#0000007A",
            photo: "#000000E0",
            drop: "#FFFFFFB3",
        },
        scrollbar: DshScrollbarColors {
            thumb_l1: "#E5E5E5",
            thumb_l2: "#E5E5E5",
            thumb_hover_l1: "#D4D4D4",
            thumb_hover_l2: "#D4D4D4",
        },
        markdown: DshMarkdownColors {
            citation: "#EBEEF2",
            quote_bar: "#CFD3D6",
            placeholder: "#F5F6F7",
            tag: "#F1F3F5",
            code_segment_selected: "#FFFFFF",
            code_segment_unselected: "#F1F3F5",
        },
        accessible: DshAccessibleTextColors {
            link: "#2563EB",
            success: "#15803D",
            warning: "#B45309",
            error: "#DC2626",
            info: "#2563EB",
        },
    },
};

/// DSH 深色主题（Chiron 品牌主题的深色槽位）。
pub const DSH_DARK: DshTheme = DshTheme {
    name: ThemeName::ChironDark,
    mode: ThemeMode::Dark,
    palette: DshPalette {
        bg: DshBgColors {
            base: "#151517",
            layer_1: "#232324",
            layer_2: "#2C2C2E",
            layer_3: "#353638",
            sidebar: "#1B1B1C",
            sidebar_nav_active: "#43454A",
            sidebar_nav_active_accent: "#353638",
            bubble: "#2C2C2E",
            bubble_highlight: "#43454A",
            code: "#1B1B1C",
            code_banner: "#2C2C2E",
            inline_code: "#3C3C3D",
            menu: "#303136A3",
            menu_group_header: "#303136F0",
            input: "#2C2C2E",
            login_input: "#1B1B1C",
            overlay: "#61666B",
            skeleton: "#FFFFFF14",
            module_platform: "#353638",
            multi_select: "#212123",
            selector: "#353638",
            tip: "#353638",
            toast: "#43454A",
            tooltip: "#43454A",
            hovercard: "#2C2C2E",
            card: "#212123",
            card_hover: "#292929",
            card_tile: "#FFFFFF0D",
            guide_hero: "#3C3C3D",
            document_preview: "#151517",
            file_upload_track: "#00000014",
        },
        label: DshLabelColors {
            primary: "#F9FAFB",
            secondary: "#CFD3D6",
            tertiary: "#ADB2B8",
            caption: "#81858C",
            dimmed: "#43454A",
            link: "#7AAAFF",
            on_color: "#FFFFFF",
            primary_foreground: "#0F1115",
            primary_inverted: "#353638",
            primary_dimmed: "#EBEEF2",
            primary_bluish: "#F9FAFB",
            menu_icon: "#EBEEF2",
            shimmer: "#FFFFFF73",
        },
        border: DshBorderColors {
            l1: "#FFFFFF0F",
            l2: "#FFFFFF1F",
            l3: "#FFFFFF29",
            l4: "#FFFFFF33",
            l2_thin: "#FFFFFF0F",
            selected: "#ADB2B8",
            l2_opaque: "#313133",
            l4_opaque: "#444445",
        },
        state: DshStateColors {
            business_primary: "#7AAAFF",
            business_tertiary: "#34415B",
            success_primary: "#22C55E",
            success_secondary: "#4ED17E",
            success_tertiary: "#233C2C",
            warn_primary: "#F59E0B",
            warn_secondary: "#F7AD31",
            warn_tertiary: "#27241F",
            warn_label: "#DD8629",
            error_primary: "#F25A5A",
            error_secondary: "#F25A5A",
            done_primary: "#A78BFA",
            idle_primary: "#545557",
            diff_added: "#22C55E1F",
            diff_deleted: "#F25A5A1F",
        },
        button: DshButtonColors {
            primary_fill: "#F9FAFB",
            primary_hover: "#EBEEF2",
            primary_dimmed: "#43454A",
            contrast_fill: "#F9FAFB",
            elevated_fill: "#43454A",
            floating_fill: "#2C2C2E",
            floating_hover: "#353638",
            ghost_active_fill: "#43454A",
            ghost_active_hover: "#61666B",
            ghost_active_border: "#81858C",
            info_fill: "#7AAAFF",
            info_hover: "#4176E6",
            toolbar_fill: "#54555780",
            toolbar_hover: "#54555799",
            toolbar_fill_invisible: "#1F1F1F5C",
        },
        interactive: DshInteractiveColors {
            hover: "#FFFFFF14",
            active: "#FFFFFF24",
            hover_accent: "#FFFFFF3D",
            hover_danger: "#F25A5A26",
            hover_solid: "#353638",
            selected_fill: "#43454A",
            selected_border: "#979DA6",
            turn_trigger_bg: "#FFFFFF14",
            turn_trigger_bg_hover: "#FFFFFF24",
        },
        mask: DshMaskColors {
            mask_1: "#00000080",
            mask_2: "#00000033",
            mask_3: "#0000007A",
            photo: "#000000E0",
            drop: "#272730B3",
        },
        scrollbar: DshScrollbarColors {
            thumb_l1: "#3C3C3D",
            thumb_l2: "#545557",
            thumb_hover_l1: "#545557",
            thumb_hover_l2: "#65676B",
        },
        markdown: DshMarkdownColors {
            citation: "#353638",
            quote_bar: "#61666B",
            placeholder: "#2C2C2E",
            tag: "#2C2C2E",
            code_segment_selected: "#353638",
            code_segment_unselected: "#1B1B1C",
        },
        accessible: DshAccessibleTextColors {
            link: "#7AAAFF",
            success: "#22C55E",
            warning: "#F59E0B",
            error: "#FF8787",
            info: "#7AAAFF",
        },
    },
};

/// 返回 DSH 浅色主题。
pub const fn dsh_light() -> DshTheme {
    DSH_LIGHT
}

/// 返回 DSH 深色主题。
pub const fn dsh_dark() -> DshTheme {
    DSH_DARK
}

/// 按开放前的主题名取 DSH 主题。
pub const fn dsh_theme_for(name: ThemeName) -> DshTheme {
    match name {
        ThemeName::ChironLight => DSH_LIGHT,
        ThemeName::ChironDark => DSH_DARK,
    }
}

#[cfg(test)]
#[allow(clippy::assertions_on_constants)]
mod tests {
    use super::*;
    use crate::dsh_tokens::{
        DSH_ELEVATION_HAIRLINE_WIDTH, DSH_ELEVATION_PANEL_LAYERS, DSH_ELEVATION_PROMINENT_LAYERS,
        DSH_ELEVATION_SOFT_LAYERS, DSH_STATIC_BLUE_600,
    };
    use crate::theme::{chiron_dark, chiron_light};
    use crate::tokens::{contrast_ratio_hex, hex_to_rgba};

    fn dsh_themes() -> [DshTheme; 2] {
        [dsh_light(), dsh_dark()]
    }

    fn contrast(foreground: &str, background: &str) -> f64 {
        contrast_ratio_hex(foreground, background)
            .unwrap_or_else(|err| panic!("对比度计算失败（{foreground} / {background}）: {err}"))
    }

    fn assert_valid_entries(theme: DshTheme) {
        let entries = theme.entries();
        assert_eq!(
            entries.len(),
            DSH_PALETTE_COLOR_COUNT,
            "主题 {} 的颜色条目数量与契约不一致",
            theme.name.id()
        );
        let mut names: Vec<&str> = entries.iter().map(|(name, _)| *name).collect();
        for (name, value) in &entries {
            assert!(
                value.starts_with('#'),
                "主题 {} 的 {name} 缺少 '#' 前缀",
                theme.name.id()
            );
            assert!(
                hex_to_rgba(value).is_ok(),
                "主题 {} 的 {name}={value} 不是合法十六进制",
                theme.name.id()
            );
        }
        names.sort_unstable();
        let total = names.len();
        names.dedup();
        assert_eq!(total, names.len(), "语义色名称重复");
    }

    #[test]
    fn every_palette_entry_is_valid_hex_and_unique() {
        for theme in dsh_themes() {
            assert_valid_entries(theme);
            assert!(theme.color("bg.base").is_some());
            assert!(theme.color("not.a.color").is_none());
            assert_eq!(
                theme.color("label.primary"),
                Some(theme.palette.label.primary)
            );
        }
        assert_eq!(DSH_LIGHT.name, ThemeName::ChironLight);
        assert_eq!(DSH_DARK.name, ThemeName::ChironDark);
        assert_eq!(DSH_LIGHT.mode, ThemeMode::Light);
        assert_eq!(DSH_DARK.mode, ThemeMode::Dark);
        assert!(!DSH_LIGHT.is_dark());
        assert!(DSH_DARK.is_dark());
        assert_eq!(DshTheme::from(ThemeName::ChironLight), DSH_LIGHT);
        assert_eq!(DshTheme::from(ThemeName::ChironDark), DSH_DARK);
    }

    #[test]
    fn core_values_match_dsh_source() {
        let l = DSH_LIGHT.palette;
        let d = DSH_DARK.palette;

        // 页面 / 侧栏 / 三层表面。
        assert_eq!((l.bg.base, d.bg.base), ("#FFFFFF", "#151517"));
        assert_eq!((l.bg.sidebar, d.bg.sidebar), ("#F9FAFB", "#1B1B1C"));
        assert_eq!(
            (l.bg.layer_1, l.bg.layer_2, l.bg.layer_3),
            ("#FFFFFF", "#FFFFFF", "#FFFFFF")
        );
        assert_eq!(
            (d.bg.layer_1, d.bg.layer_2, d.bg.layer_3),
            ("#232324", "#2C2C2E", "#353638")
        );

        // 文本四级 + 链接 + 主色按钮上的文字。
        assert_eq!(
            (
                l.label.primary,
                l.label.secondary,
                l.label.tertiary,
                l.label.caption
            ),
            ("#0F1115", "#61666B", "#81858C", "#ADB2B8")
        );
        assert_eq!(
            (
                d.label.primary,
                d.label.secondary,
                d.label.tertiary,
                d.label.caption
            ),
            ("#F9FAFB", "#CFD3D6", "#ADB2B8", "#81858C")
        );
        assert_eq!((l.label.link, d.label.link), ("#4176E6", "#7AAAFF"));
        assert_eq!(
            (l.label.primary_foreground, d.label.primary_foreground),
            ("#FFFFFF", "#0F1115")
        );

        // 业务蓝/焦点、hover、active。
        assert_eq!(
            (l.state.business_primary, d.state.business_primary),
            ("#4176E6", "#7AAAFF")
        );
        assert_eq!(
            (l.interactive.hover, d.interactive.hover),
            ("#2631480F", "#FFFFFF14")
        );
        assert_eq!(
            (l.interactive.active, d.interactive.active),
            ("#2631481A", "#FFFFFF24")
        );
        assert_eq!(
            (l.interactive.hover_accent, d.interactive.hover_accent),
            ("#26314824", "#FFFFFF3D")
        );
        assert_eq!(
            (l.interactive.hover_danger, d.interactive.hover_danger),
            ("#EC13130D", "#F25A5A26")
        );

        // 边框 L1–L4（含 l2-darkmode-thin）。
        assert_eq!(
            (l.border.l1, l.border.l2, l.border.l3, l.border.l4),
            ("#0000000A", "#0000001A", "#0000001F", "#00000029")
        );
        assert_eq!(
            (d.border.l1, d.border.l2, d.border.l3, d.border.l4),
            ("#FFFFFF0F", "#FFFFFF1F", "#FFFFFF29", "#FFFFFF33")
        );
        assert_eq!(
            (l.border.l2_thin, d.border.l2_thin),
            ("#0000001A", "#FFFFFF0F")
        );
        assert_eq!(
            (l.border.selected, d.border.selected),
            ("#ADB2B8", "#ADB2B8")
        );
        // 旧 RGB-only 兼容值：l2/l4 合成到 bg.base 的 8-bit 结果。
        assert_eq!(
            (l.border.l2_opaque, l.border.l4_opaque),
            ("#E5E5E5", "#D6D6D6")
        );
        assert_eq!(
            (d.border.l2_opaque, d.border.l4_opaque),
            ("#313133", "#444445")
        );

        // 气泡 / 代码 / 菜单 / 输入 / 覆盖层。
        assert_eq!((l.bg.bubble, d.bg.bubble), ("#EDF3FE", "#2C2C2E"));
        assert_eq!((l.bg.code, d.bg.code), ("#F9FAFB", "#1B1B1C"));
        assert_eq!((l.bg.code_banner, d.bg.code_banner), ("#F9FAFB", "#2C2C2E"));
        assert_eq!((l.bg.inline_code, d.bg.inline_code), ("#EDEDED", "#3C3C3D"));
        assert_eq!((l.bg.menu, d.bg.menu), ("#FCFDFEB3", "#303136A3"));
        assert_eq!((l.bg.input, d.bg.input), ("#FFFFFF", "#2C2C2E"));
        assert_eq!((l.bg.overlay, d.bg.overlay), ("#E9ECF2", "#61666B"));

        // 状态色与按钮主色。
        assert_eq!(
            (l.state.error_primary, d.state.error_primary),
            ("#EC1313", "#F25A5A")
        );
        assert_eq!(
            (l.state.success_primary, d.state.success_primary),
            ("#22C55E", "#22C55E")
        );
        assert_eq!(
            (l.state.warn_primary, d.state.warn_primary),
            ("#F59E0B", "#F59E0B")
        );
        assert_eq!(
            (l.button.primary_fill, d.button.primary_fill),
            ("#0F1115", "#F9FAFB")
        );
        assert_eq!(
            (l.button.ghost_active_fill, d.button.ghost_active_fill),
            ("#EBEEF2", "#43454A")
        );
        assert_eq!(
            (l.interactive.hover_solid, d.interactive.hover_solid),
            ("#F1F3F5", "#353638")
        );

        // 遮罩 / 滚动条。
        assert_eq!((l.mask.mask_1, d.mask.mask_1), ("#0000003D", "#00000080"));
        assert_eq!(
            (l.scrollbar.thumb_l1, d.scrollbar.thumb_l1),
            ("#E5E5E5", "#3C3C3D")
        );
        assert_eq!(
            (l.scrollbar.thumb_hover_l2, d.scrollbar.thumb_hover_l2),
            ("#D4D4D4", "#65676B")
        );
    }

    #[test]
    fn accessible_text_extension_matches_documented_values() {
        let l = DSH_LIGHT.palette.accessible;
        let d = DSH_DARK.palette.accessible;
        assert_eq!(l.link, DSH_STATIC_BLUE_600);
        assert_eq!(l.link, "#2563EB");
        assert_eq!(l.info, "#2563EB");
        assert_eq!(l.success, "#15803D");
        assert_eq!(l.warning, "#B45309");
        assert_eq!(l.error, "#DC2626");
        assert_eq!(d.link, "#7AAAFF");
        assert_eq!(d.info, "#7AAAFF");
        assert_eq!(d.success, "#22C55E");
        assert_eq!(d.warning, "#F59E0B");
        assert_eq!(d.error, "#FF8787");
    }

    #[test]
    fn primary_and_secondary_text_meet_wcag_aaa_or_aa_on_all_reading_surfaces() {
        for theme in dsh_themes() {
            let p = theme.palette;
            let surfaces = [
                ("bg.base", p.bg.base),
                ("bg.sidebar", p.bg.sidebar),
                ("bg.layer_1", p.bg.layer_1),
                ("bg.layer_2", p.bg.layer_2),
                ("bg.layer_3", p.bg.layer_3),
                ("bg.code", p.bg.code),
                ("bg.code_banner", p.bg.code_banner),
                ("bg.bubble", p.bg.bubble),
                ("bg.input", p.bg.input),
                ("bg.card", p.bg.card),
            ];
            for (slot, background) in surfaces {
                let primary = contrast(p.label.primary, background);
                assert!(
                    primary >= 7.0,
                    "主题 {} 的 label.primary/{slot} 对比度仅 {primary:.2}，要求 ≥ 7.0（AAA）",
                    theme.name.id()
                );
                let secondary = contrast(p.label.secondary, background);
                assert!(
                    secondary >= 4.5,
                    "主题 {} 的 label.secondary/{slot} 对比度仅 {secondary:.2}，要求 ≥ 4.5（AA）",
                    theme.name.id()
                );
            }
            let button_label = contrast(p.label.primary_foreground, p.button.primary_fill);
            assert!(
                button_label >= 4.5,
                "主题 {} 的主按钮文字对比度仅 {button_label:.2}，要求 ≥ 4.5",
                theme.name.id()
            );
        }
    }

    #[test]
    fn accessible_text_meets_wcag_aa_on_neutral_surfaces() {
        for theme in dsh_themes() {
            let p = theme.palette;
            let surfaces = [
                ("bg.base", p.bg.base),
                ("bg.sidebar", p.bg.sidebar),
                ("bg.layer_1", p.bg.layer_1),
                ("bg.layer_2", p.bg.layer_2),
                ("bg.layer_3", p.bg.layer_3),
                ("bg.code", p.bg.code),
                ("bg.card", p.bg.card),
            ];
            for (role, foreground) in [
                ("accessible.link", p.accessible.link),
                ("accessible.success", p.accessible.success),
                ("accessible.warning", p.accessible.warning),
                ("accessible.error", p.accessible.error),
                ("accessible.info", p.accessible.info),
            ] {
                for (slot, background) in surfaces {
                    let ratio = contrast(foreground, background);
                    assert!(
                        ratio >= 4.5,
                        "主题 {} 的 {role}/{slot} 对比度仅 {ratio:.2}，要求 ≥ 4.5",
                        theme.name.id()
                    );
                }
            }
        }
    }

    #[test]
    fn business_focus_ring_meets_non_text_contrast() {
        for theme in dsh_themes() {
            let p = theme.palette;
            for (slot, background) in [
                ("bg.base", p.bg.base),
                ("bg.sidebar", p.bg.sidebar),
                ("bg.layer_2", p.bg.layer_2),
            ] {
                let ratio = contrast(p.state.business_primary, background);
                assert!(
                    ratio >= 3.0,
                    "主题 {} 的 state.business_primary/{slot} 对比度仅 {ratio:.2}，要求 ≥ 3.0",
                    theme.name.id()
                );
            }
        }
    }

    #[test]
    fn legacy_fields_match_dsh_semantic_mapping() {
        for (legacy, dsh) in [(chiron_light(), DSH_LIGHT), (chiron_dark(), DSH_DARK)] {
            let p = dsh.palette;
            assert_eq!(legacy.name, dsh.name);
            assert_eq!(legacy.mode, dsh.mode);
            assert_eq!(legacy.bg, p.bg.base, "bg → bg.base");
            assert_eq!(legacy.base, p.bg.base, "base → bg.base");
            assert_eq!(
                legacy.surface, p.bg.sidebar,
                "surface → bg.sidebar（旧 shell 同时用 surface 画侧栏）"
            );
            assert_eq!(legacy.elevated, p.bg.layer_3, "elevated → bg.layer_3");
            assert_eq!(
                legacy.border, p.border.l2_opaque,
                "border → border.l2_opaque（旧 shell 丢弃 alpha）"
            );
            assert_eq!(
                legacy.border_strong, p.border.l4_opaque,
                "border_strong → border.l4_opaque（旧 shell 丢弃 alpha）"
            );
            assert_eq!(legacy.text, p.label.primary, "text → label.primary");
            assert_eq!(legacy.muted, p.label.secondary, "muted → label.secondary");
            assert_eq!(
                legacy.primary, p.button.primary_fill,
                "primary → button.primary_fill"
            );
            assert_eq!(
                legacy.on_primary, p.label.primary_foreground,
                "on_primary → label.primary_foreground"
            );
            assert_eq!(
                legacy.accent, p.state.business_primary,
                "accent → state.business_primary"
            );
            assert_eq!(
                legacy.success, p.accessible.success,
                "success → accessible.success"
            );
            assert_eq!(
                legacy.warning, p.accessible.warning,
                "warning → accessible.warning"
            );
            assert_eq!(
                legacy.danger, p.accessible.error,
                "danger → accessible.error"
            );
            assert_eq!(legacy.info, p.accessible.info, "info → accessible.info");
            assert_eq!(
                legacy.selection, p.bg.sidebar_nav_active,
                "selection → bg.sidebar_nav_active"
            );
            assert_eq!(
                legacy.focus_ring, p.state.business_primary,
                "focus_ring → state.business_primary"
            );
            assert_eq!(
                legacy.hover, p.interactive.hover_solid,
                "hover → interactive.hover_solid（旧 shell 的颜色转换器丢弃 alpha）"
            );
            assert_eq!(
                legacy.active, p.button.ghost_active_hover,
                "active → button.ghost_active_hover（旧 shell 的颜色转换器丢弃 alpha）"
            );
            assert_eq!(legacy.disabled, p.label.dimmed, "disabled → label.dimmed");
            assert_eq!(legacy.overlay, p.mask.mask_1, "overlay → mask.mask_1");
            assert_eq!(legacy.link, p.accessible.link, "link → accessible.link");
            assert_eq!(legacy.code_bg, p.bg.code, "code_bg → bg.code");
        }
    }

    #[test]
    fn legacy_color_fields_used_as_opaque_rgb_stay_six_digit() {
        // shell.rs 旧代码用 hex_to_rgb_u32 读取以下字段（丢弃 alpha）；若映射进带 alpha
        // 的 DSH 值，会被当成不透明色画错。overlay 走 hex_to_u32，允许 8 位。
        for theme in [chiron_light(), chiron_dark()] {
            for (field, value) in theme.colors() {
                if field == "overlay" {
                    assert_eq!(value.len(), 9, "overlay 应保留 alpha: {value}");
                    let rgba = hex_to_rgba(value).expect("overlay 合法");
                    assert!(rgba[3] < 0xFF, "overlay 必须带透明度");
                } else {
                    assert_eq!(
                        value.len(),
                        7,
                        "旧字段 {field}={value} 必须是不透明 #RRGGBB，旧 shell 用 rgb() 读取"
                    );
                }
            }
        }
    }

    #[test]
    fn elevation_layers_prepend_hairline_with_dsh_stroke_color() {
        let p = DSH_LIGHT.palette;
        for (kind, residual) in [
            (DshElevationKind::Panel, DSH_ELEVATION_PANEL_LAYERS),
            (DshElevationKind::Prominent, DSH_ELEVATION_PROMINENT_LAYERS),
            (DshElevationKind::Soft, DSH_ELEVATION_SOFT_LAYERS),
        ] {
            let layers = p.elevation_layers(kind);
            assert_eq!(layers.len(), 3);
            assert_eq!(layers[0].offset_x, 0.0);
            assert_eq!(layers[0].offset_y, 0.0);
            assert_eq!(layers[0].blur, 0.0);
            assert_eq!(layers[0].spread, DSH_ELEVATION_HAIRLINE_WIDTH);
            assert_eq!(layers[0].color, p.border.l4);
            assert_eq!(&layers[1..], &residual);
            assert_eq!(hex_to_rgba(layers[0].color).map(|c| c[3]), Ok(0x29));

            let dark = DSH_DARK
                .palette
                .elevation_layers_with_stroke(kind, DSH_DARK.palette.border.l3);
            assert_eq!(dark[0].color, DSH_DARK.palette.border.l3);
            assert_eq!(&dark[1..], &residual);
        }
    }

    #[test]
    fn opaque_border_compat_values_are_composited_over_base() {
        fn composite_over(over: &str, base: &str) -> String {
            let over = hex_to_rgba(over).expect("over 合法");
            let base = hex_to_rgba(base).expect("base 合法");
            let alpha = u32::from(over[3]);
            let channels: Vec<u8> = (0..3)
                .map(|index| {
                    let blended = u32::from(over[index]) * alpha
                        + u32::from(base[index]) * (255 - alpha)
                        + 127;
                    u8::try_from(blended / 255).expect("合成结果在 u8 范围内")
                })
                .collect();
            format!("#{:02X}{:02X}{:02X}", channels[0], channels[1], channels[2])
        }

        for theme in dsh_themes() {
            let p = theme.palette;
            assert_eq!(
                p.border.l2_opaque,
                composite_over(p.border.l2, p.bg.base),
                "主题 {} 的 border.l2_opaque 必须是 border.l2 合成到 bg.base 的结果",
                theme.name.id()
            );
            assert_eq!(
                p.border.l4_opaque,
                composite_over(p.border.l4, p.bg.base),
                "主题 {} 的 border.l4_opaque 必须是 border.l4 合成到 bg.base 的结果",
                theme.name.id()
            );
            assert_eq!(p.border.l2_opaque.len(), 7);
            assert_eq!(p.border.l4_opaque.len(), 7);
        }
    }
}
