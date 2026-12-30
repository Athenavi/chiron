//! Chiron 品牌主题颜色契约（DSH 视觉语汇）。
//!
//! PRD §7.8 的 `Chiron Light` / `Chiron Dark` 仍是默认品牌主题，并与
//! gpui-kit 内置主题共存。当前没有跟随系统明暗的自动模式，启动默认由各入口的
//! `ShellSeed` 决定（见 [`ThemeName::DEFAULT`] 与 client 默认值的一致性测试）。经过“DSH 全量视觉重构”后，主题的数值层由
//! [`crate::dsh_theme::DshTheme`] 提供；本模块的 [`ChironTheme`] 是**兼容层**：
//!
//! - 23 个颜色字段与 [`ThemeName`] / [`ThemeMode`] 均保持重构前的公共 API；
//! - 字段值由 [`compat_theme`] 从 [`crate::dsh_theme::DSH_LIGHT`] /
//!   [`crate::dsh_theme::DSH_DARK`] 生成，旧 `shell.rs` 不改即可换到 DSH 色板；
//! - 新代码应直接使用 [`crate::dsh_theme::DshTheme`] / [`crate::dsh_theme::DshPalette`]，
//!   它们提供分组完整的语义字段（`label` / `border` / `state` / `button` / `interactive` /
//!   `mask` / `scrollbar` / `markdown` / `accessible`）。
//!
//! # 旧字段 → DSH 语义映射
//!
//! | 旧字段 | DSH 语义字段 | 说明 |
//! |---|---|---|
//! | `bg`、`base` | `bg.base` | 页面/内容底色（`#FFFFFF` / `#151517`） |
//! | `surface` | `bg.sidebar` | 旧 shell 同时拿它画侧栏与卡片；映射侧栏色可立即得到 DSH 的 `#F9FAFB` / `#1B1B1C` 侧栏对比 |
//! | `elevated` | `bg.layer_3` | 最高浮层表面 |
//! | `border`、`border_strong` | `border.l2_opaque`、`border.l4_opaque` | 旧 shell 丢弃 alpha，故取 l2/l4 合成到 `bg.base` 的不透明兼容值；原始半透明边框见 `border.l2` / `border.l4` |
//! | `text`、`muted`、`disabled` | `label.primary`、`label.secondary`、`label.dimmed` | 主/次/禁用文本 |
//! | `primary`、`on_primary` | `button.primary_fill`、`label.primary_foreground` | DSH 主按钮是黑白主色，不是业务蓝 |
//! | `accent`、`focus_ring` | `state.business_primary` | 业务蓝/焦点，浅 `#4176E6` / 深 `#7AAAFF` |
//! | `success`、`warning`、`danger`、`info` | `accessible.success`、`accessible.warning`、`accessible.error`、`accessible.info` | 为保证旧测试的 AA/非文本门槛，使用可访问文本扩展 |
//! | `link` | `accessible.link` | DSH 浅色原链接 `#4176E6` 在白底仅 4.23:1；扩展值 `#2563EB` 为 DSH 静态 `blue-600` |
//! | `selection` | `bg.sidebar_nav_active` | 选中导航/行背景 |
//! | `hover`、`active` | `interactive.hover_solid`、`button.ghost_active_hover` | **不透明**近似：旧 shell 的 `hex_to_rgb_u32` 丢弃 alpha，直接映射半透明 DSH 值会画成不透明错误颜色；DSH 半透明 hover/active 在新 API 的 `interactive.hover` / `interactive.active` |
//! | `overlay` | `mask.mask_1` | 带 alpha；旧 shell 用 `hex_to_u32` 读取 |
//! | `code_bg` | `bg.code` | 代码块背景 |
//!
//! 这是刻意的兼容取舍，不代表 DSH 只有这些颜色。完整分组与数值见
//! [`crate::dsh_theme::DshPalette`]；DSH 原值中不满足 AA 的项与 Chiron 的可访问近似见
//! [`crate::dsh_theme`] 模块文档的偏离表。
//!
//! # 单元测试守卫
//!
//! - 字段齐全（Light / Dark 使用同一结构体，编译期强制）；
//! - 所有色值为合法十六进制令牌；
//! - 正文文本对比度（WCAG AA 正文 4.5:1，本主题实测 ≥ 7:1）；
//! - 次要文本 ≥ 4.5:1；主色上的文本 ≥ 4.5:1；
//! - 语义色/强调色/焦点环对背景 ≥ 3:1（WCAG 非文本对比要求；兼容层映射到可访问扩展色）；
//! - 旧字段与新语义映射逐项一致（[`compat_theme`]）。
//!
//! 语法高亮与终端 ANSI 色板将在后续批次通过 `SyntaxPalette` 追加。

use crate::dsh_theme::{DSH_DARK, DSH_LIGHT, DshTheme};
use crate::tokens::{self, TokenError};
use serde::{Deserialize, Serialize};

/// 主题颜色字段数量（[`ChironTheme::colors`] 的数组长度）。
pub const COLOR_FIELD_COUNT: usize = 23;

/// 主题名。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ThemeName {
    /// Chiron 浅色品牌主题。
    ChironLight,
    /// Chiron 深色品牌主题。
    ChironDark,
}

impl ThemeName {
    /// 全部内置品牌主题名。
    pub const ALL: &'static [ThemeName] = &[Self::ChironLight, Self::ChironDark];

    /// 默认品牌主题（与服务端/client 的 `DEFAULT_THEME` 一致；入口 seed 应引用它）。
    pub const DEFAULT: ThemeName = Self::ChironDark;

    /// 稳定标识（配置持久化用，与 serde 序列化结果一致）。
    pub const fn id(self) -> &'static str {
        match self {
            Self::ChironLight => "chiron-light",
            Self::ChironDark => "chiron-dark",
        }
    }

    /// 显示名（未本地化；设置页本地化文案后续由 `i18n` 提供）。
    pub const fn display_name(self) -> &'static str {
        match self {
            Self::ChironLight => "Chiron Light",
            Self::ChironDark => "Chiron Dark",
        }
    }

    /// 主题明暗模式。
    pub const fn mode(self) -> ThemeMode {
        match self {
            Self::ChironLight => ThemeMode::Light,
            Self::ChironDark => ThemeMode::Dark,
        }
    }

    /// 按稳定标识解析主题名；大小写不敏感，无法识别时返回 `None`。
    pub fn from_id(id: &str) -> Option<Self> {
        let normalized = id.trim().to_ascii_lowercase();
        Self::ALL
            .iter()
            .copied()
            .find(|name| name.id() == normalized)
    }
}

/// 主题明暗模式。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ThemeMode {
    /// 浅色。
    Light,
    /// 深色。
    Dark,
}

impl ThemeMode {
    /// 是否为深色模式。
    pub const fn is_dark(self) -> bool {
        matches!(self, Self::Dark)
    }
}

/// 预留的 gpui-kit 内置主题家族名（PRD §7.4/§7.8：设置页可切换到 gpui-kit 30+ 主题）。
///
/// 实际主题标识与颜色由 gpui-kit 的 `Theme` 全局状态提供（1.0 已有 `Theme::global(cx)` 与主题
/// 注册表），本常量仅作为设置页“内置主题分组”的占位展示列表，不参与主题解析。
pub const GPUI_KIT_THEME_FAMILIES: &[&str] = &[
    "Catppuccin",
    "Tokyo Night",
    "Gruvbox",
    "Solarized",
    "macOS Classic",
    "One Dark",
    "Dracula",
    "Nord",
    "GitHub",
];

/// 兼容层主题的一套完整颜色 token（全部为 `#RRGGBB` / `#RRGGBBAA` 十六进制令牌）。
///
/// 字段值与 [`crate::dsh_theme::DshTheme`] 的映射见模块文档。新代码请优先使用
/// `DshTheme::palette` 的分组语义色，而不是这个 23 字段的旧契约。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChironTheme {
    /// 主题名。
    pub name: ThemeName,
    /// 明暗模式。
    pub mode: ThemeMode,
    /// 窗口/应用最外层背景（DSH：`bg.base`）。
    pub bg: &'static str,
    /// 基础内容区背景（DSH：`bg.base`）。
    pub base: &'static str,
    /// 卡片/面板表面（DSH：`bg.sidebar`；旧 shell 用它画侧栏）。
    pub surface: &'static str,
    /// 浮层/弹窗/菜单表面（DSH：`bg.layer_3`）。
    pub elevated: &'static str,
    /// 默认边框（DSH：`border.l2_opaque`，`border.l2` 在页面底色上的不透明合成近似）。
    pub border: &'static str,
    /// 强调边框（DSH：`border.l4_opaque`，`border.l4` 在页面底色上的不透明合成近似）。
    pub border_strong: &'static str,
    /// 主文本（DSH：`label.primary`）。
    pub text: &'static str,
    /// 次要/说明文本（DSH：`label.secondary`）。
    pub muted: &'static str,
    /// 主色（主按钮、活动指示；DSH：`button.primary_fill`）。
    pub primary: &'static str,
    /// 主色之上的文本/图标色（DSH：`label.primary_foreground`）。
    pub on_primary: &'static str,
    /// 强调色（DSH：`state.business_primary`）。
    pub accent: &'static str,
    /// 成功态（DSH：`accessible.success`）。
    pub success: &'static str,
    /// 警告态（DSH：`accessible.warning`）。
    pub warning: &'static str,
    /// 危险/破坏性操作态（DSH：`accessible.error`）。
    pub danger: &'static str,
    /// 信息态（DSH：`accessible.info`）。
    pub info: &'static str,
    /// 文本选区/选中行背景（DSH：`bg.sidebar_nav_active`）。
    pub selection: &'static str,
    /// 焦点环（DSH：`state.business_primary`）。
    pub focus_ring: &'static str,
    /// 悬停背景（DSH：`interactive.hover_solid`，不透明）。
    pub hover: &'static str,
    /// 按下/激活背景（DSH：`button.ghost_active_hover`，不透明）。
    pub active: &'static str,
    /// 禁用态前景（DSH：`label.dimmed`）。
    pub disabled: &'static str,
    /// 模态遮罩（含 alpha；DSH：`mask.mask_1`）。
    pub overlay: &'static str,
    /// 链接色（DSH：`accessible.link`）。
    pub link: &'static str,
    /// 代码块背景（DSH：`bg.code`）。
    pub code_bg: &'static str,
}

impl ChironTheme {
    /// 主题名。
    pub const fn name(&self) -> ThemeName {
        self.name
    }

    /// 是否深色主题。
    pub const fn is_dark(&self) -> bool {
        self.mode.is_dark()
    }

    /// 全部颜色字段（字段名, 十六进制令牌），顺序固定，供守卫测试与调色板/诊断面板使用。
    pub const fn colors(&self) -> [(&'static str, &'static str); COLOR_FIELD_COUNT] {
        [
            ("bg", self.bg),
            ("base", self.base),
            ("surface", self.surface),
            ("elevated", self.elevated),
            ("border", self.border),
            ("border_strong", self.border_strong),
            ("text", self.text),
            ("muted", self.muted),
            ("primary", self.primary),
            ("on_primary", self.on_primary),
            ("accent", self.accent),
            ("success", self.success),
            ("warning", self.warning),
            ("danger", self.danger),
            ("info", self.info),
            ("selection", self.selection),
            ("focus_ring", self.focus_ring),
            ("hover", self.hover),
            ("active", self.active),
            ("disabled", self.disabled),
            ("overlay", self.overlay),
            ("link", self.link),
            ("code_bg", self.code_bg),
        ]
    }

    /// 把颜色字段的十六进制令牌换算为 RGBA 字节（供 gpui 侧 `rgb()`/`rgba()` 使用）。
    ///
    /// # Errors
    /// 传入的令牌不是合法十六进制时返回 [`TokenError`]。
    pub fn rgba(value: &str) -> Result<[u8; 4], TokenError> {
        tokens::hex_to_rgba(value)
    }
}

/// 把一套 DSH 语义主题按兼容表转换为旧的 23 字段 [`ChironTheme`]。
///
/// 这是旧字段映射的唯一实现；[`CHIRON_LIGHT`] / [`CHIRON_DARK`] 与 [`theme_for`] 都由它
/// 生成，测试逐项校验映射。映射说明见模块文档。
pub const fn compat_theme(dsh: &DshTheme) -> ChironTheme {
    let palette = &dsh.palette;
    ChironTheme {
        name: dsh.name,
        mode: dsh.mode,
        bg: palette.bg.base,
        base: palette.bg.base,
        surface: palette.bg.sidebar,
        elevated: palette.bg.layer_3,
        border: palette.border.l2_opaque,
        border_strong: palette.border.l4_opaque,
        text: palette.label.primary,
        muted: palette.label.secondary,
        primary: palette.button.primary_fill,
        on_primary: palette.label.primary_foreground,
        accent: palette.state.business_primary,
        success: palette.accessible.success,
        warning: palette.accessible.warning,
        danger: palette.accessible.error,
        info: palette.accessible.info,
        selection: palette.bg.sidebar_nav_active,
        focus_ring: palette.state.business_primary,
        hover: palette.interactive.hover_solid,
        active: palette.button.ghost_active_hover,
        disabled: palette.label.dimmed,
        overlay: palette.mask.mask_1,
        link: palette.accessible.link,
        code_bg: palette.bg.code,
    }
}

impl DshTheme {
    /// 按兼容表转成旧的 [`ChironTheme`]（等价于 [`compat_theme`]）。
    pub const fn compat(&self) -> ChironTheme {
        compat_theme(self)
    }
}

/// Chiron 浅色品牌主题（兼容层；数值来自 [`DSH_LIGHT`]）。
pub const CHIRON_LIGHT: ChironTheme = compat_theme(&DSH_LIGHT);

/// Chiron 深色品牌主题（兼容层；数值来自 [`DSH_DARK`]）。
pub const CHIRON_DARK: ChironTheme = compat_theme(&DSH_DARK);

/// 返回 Chiron 浅色品牌主题。
pub const fn chiron_light() -> ChironTheme {
    CHIRON_LIGHT
}

/// 返回 Chiron 深色品牌主题。
pub const fn chiron_dark() -> ChironTheme {
    CHIRON_DARK
}

/// 按主题名取预置品牌主题；未实现的名称回退到同模式的品牌主题。
pub const fn theme_for(name: ThemeName) -> ChironTheme {
    match name {
        ThemeName::ChironLight => CHIRON_LIGHT,
        ThemeName::ChironDark => CHIRON_DARK,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn contrast(foreground: &str, background: &str) -> f64 {
        tokens::contrast_ratio_hex(foreground, background)
            .unwrap_or_else(|err| panic!("对比度计算失败（{foreground} / {background}）: {err}"))
    }

    fn brand_themes() -> [ChironTheme; 2] {
        [chiron_light(), chiron_dark()]
    }

    #[test]
    fn ui_defaults_and_wire_sets_match_client_contract() {
        use crate::i18n::Lang;

        // UI 只保留一份默认值；它们必须与 client/gateway/store 的 wire 默认值一致。
        assert_eq!(ThemeName::DEFAULT.id(), chiron_client::DEFAULT_THEME);
        assert_eq!(Lang::DEFAULT.tag(), chiron_client::DEFAULT_LANGUAGE);

        let theme_ids: Vec<&str> = ThemeName::ALL.iter().map(|theme| theme.id()).collect();
        assert_eq!(
            theme_ids.as_slice(),
            chiron_client::AVAILABLE_THEMES.as_slice()
        );
        let language_tags: Vec<&str> = Lang::ALL.iter().map(|lang| lang.tag()).collect();
        assert_eq!(
            language_tags.as_slice(),
            chiron_client::AVAILABLE_LANGUAGES.as_slice()
        );
    }

    #[test]
    fn every_color_field_is_a_valid_hex_token() {
        for theme in brand_themes() {
            let colors = theme.colors();
            assert_eq!(colors.len(), COLOR_FIELD_COUNT, "颜色字段数量与契约不一致");
            let mut names: Vec<&str> = Vec::with_capacity(colors.len());
            for (field, value) in colors {
                tokens::hex_to_rgba(value).unwrap_or_else(|err| {
                    panic!(
                        "主题 {} 的字段 {field}={value} 非法: {err}",
                        theme.name.id()
                    )
                });
                assert!(
                    value.starts_with('#'),
                    "主题 {} 的字段 {field} 缺少 '#' 前缀",
                    theme.name.id()
                );
                names.push(field);
            }
            let total = names.len();
            names.sort_unstable();
            names.dedup();
            assert_eq!(total, names.len(), "颜色字段名存在重复");
        }
    }

    #[test]
    fn light_and_dark_share_the_same_contract() {
        let light = chiron_light();
        let dark = chiron_dark();
        assert_eq!(light.name, ThemeName::ChironLight);
        assert_eq!(dark.name, ThemeName::ChironDark);
        assert_eq!(light.mode, ThemeMode::Light);
        assert_eq!(dark.mode, ThemeMode::Dark);
        assert!(!light.is_dark());
        assert!(dark.is_dark());
        assert_eq!(light.colors().len(), dark.colors().len());
        // 主题契约的 parity 守卫：两套主题的核心语义字段都非空。
        for theme in brand_themes() {
            let colors = theme.colors();
            let empty_fields: Vec<&str> = colors
                .iter()
                .filter(|(_, value)| value.is_empty())
                .map(|(field, _)| *field)
                .collect();
            assert!(empty_fields.is_empty(), "主题字段为空: {empty_fields:?}");
        }
        // Light/Dark 必须真实不同（否则 token 映射写反）。
        assert_ne!(light.base, dark.base);
        assert_ne!(light.text, dark.text);
    }

    #[test]
    fn body_text_meets_wcag_aaa_large_margin() {
        for theme in brand_themes() {
            for (slot, background) in [
                ("base", theme.base),
                ("bg", theme.bg),
                ("surface", theme.surface),
                ("elevated", theme.elevated),
            ] {
                let ratio = contrast(theme.text, background);
                assert!(
                    ratio >= 7.0,
                    "主题 {} 的 text/{slot} 对比度仅 {ratio:.2}，要求 ≥ 7.0",
                    theme.name.id()
                );
            }
            // 正文文本标准下限（WCAG AA 4.5:1）。
            assert!(contrast(theme.text, theme.base) >= 4.5);
        }
    }

    #[test]
    fn secondary_text_meets_wcag_aa() {
        for theme in brand_themes() {
            for (slot, background) in [
                ("base", theme.base),
                ("bg", theme.bg),
                ("surface", theme.surface),
                ("elevated", theme.elevated),
            ] {
                let ratio = contrast(theme.muted, background);
                assert!(
                    ratio >= 4.5,
                    "主题 {} 的 muted/{slot} 对比度仅 {ratio:.2}，要求 ≥ 4.5",
                    theme.name.id()
                );
            }
        }
    }

    #[test]
    fn primary_surface_text_meets_wcag_aa() {
        for theme in brand_themes() {
            let ratio = contrast(theme.on_primary, theme.primary);
            assert!(
                ratio >= 4.5,
                "主题 {} 的 on_primary/primary 对比度仅 {ratio:.2}，要求 ≥ 4.5",
                theme.name.id()
            );
        }
    }

    #[test]
    fn links_and_focus_ring_meet_non_text_contrast() {
        for theme in brand_themes() {
            for (slot, foreground) in [("link", theme.link), ("focus_ring", theme.focus_ring)] {
                for (name, background) in [("base", theme.base), ("surface", theme.surface)] {
                    let ratio = contrast(foreground, background);
                    assert!(
                        ratio >= 3.0,
                        "主题 {} 的 {slot}/{name} 对比度仅 {ratio:.2}，要求 ≥ 3.0",
                        theme.name.id()
                    );
                }
            }
            // 链接为正文级文本，按 4.5:1 校验。
            assert!(contrast(theme.link, theme.base) >= 4.5);
        }
    }

    #[test]
    fn semantic_colors_meet_non_text_contrast() {
        for theme in brand_themes() {
            for (slot, foreground) in [
                ("accent", theme.accent),
                ("success", theme.success),
                ("warning", theme.warning),
                ("danger", theme.danger),
                ("info", theme.info),
            ] {
                let ratio = contrast(foreground, theme.base);
                assert!(
                    ratio >= 3.0,
                    "主题 {} 的 {slot}/base 对比度仅 {ratio:.2}，要求 ≥ 3.0（非文本口径）",
                    theme.name.id()
                );
            }
        }
    }

    #[test]
    fn theme_names_round_trip_through_ids() {
        for name in ThemeName::ALL {
            assert_eq!(ThemeName::from_id(name.id()), Some(*name));
            assert_eq!(
                ThemeName::from_id(&name.id().to_ascii_uppercase()),
                Some(*name)
            );
            assert_eq!(
                ThemeName::from_id(&format!("  {}  ", name.id())),
                Some(*name)
            );
            assert_eq!(theme_for(*name).name, *name);
            assert_eq!(theme_for(*name).mode, name.mode());
            assert!(!name.display_name().is_empty());
        }
        assert_eq!(ThemeName::from_id(""), None);
        assert_eq!(ThemeName::from_id("chiron-light-extra"), None);
        assert_eq!(ThemeName::from_id("solarized-dark"), None);
        assert_eq!(ThemeName::ALL.len(), 2);
    }

    #[test]
    fn serde_ids_match_stable_ids() {
        for name in ThemeName::ALL {
            let json = serde_json::to_string(name).expect("主题名可序列化");
            let id = format!("\"{}\"", name.id());
            assert_eq!(json, id);
            let parsed: ThemeName = serde_json::from_str(&json).expect("主题名可反序列化");
            assert_eq!(parsed, *name);
        }
        let dark = serde_json::to_string(&ThemeMode::Dark).expect("模式可序列化");
        assert_eq!(dark, "\"dark\"");
    }

    #[test]
    fn reserved_gpui_kit_theme_families_are_unique() {
        let mut families = GPUI_KIT_THEME_FAMILIES.to_vec();
        assert!(!families.is_empty());
        let total = families.len();
        families.sort_unstable();
        families.dedup();
        assert_eq!(total, families.len(), "预留 gpui-kit 主题家族名重复");
    }

    #[test]
    fn rgba_helper_parses_theme_fields() {
        let theme = chiron_dark();
        let rgba = ChironTheme::rgba(theme.bg).expect("背景色合法");
        assert_eq!(rgba[3], 0xFF);
        // overlay 带 alpha。
        let overlay = ChironTheme::rgba(theme.overlay).expect("遮罩色合法");
        assert!(overlay[3] < 0xFF, "遮罩应带透明度");
        assert_eq!(ChironTheme::rgba("nope"), Err(TokenError::MissingHash));
    }

    #[test]
    fn compatibility_theme_is_derived_from_dsh_theme() {
        for name in ThemeName::ALL {
            let dsh = crate::dsh_theme::dsh_theme_for(*name);
            let legacy = theme_for(*name);
            assert_eq!(legacy, compat_theme(&dsh));
            assert_eq!(legacy, dsh.compat());
            assert_eq!(legacy.name, dsh.name);
            assert_eq!(legacy.mode, dsh.mode);
            assert_eq!(legacy.bg, dsh.palette.bg.base);
            assert_eq!(legacy.base, dsh.palette.bg.base);
            assert_eq!(legacy.surface, dsh.palette.bg.sidebar);
            assert_eq!(legacy.text, dsh.palette.label.primary);
            assert_eq!(legacy.muted, dsh.palette.label.secondary);
            assert_eq!(legacy.primary, dsh.palette.button.primary_fill);
            assert_eq!(legacy.on_primary, dsh.palette.label.primary_foreground);
            assert_eq!(legacy.success, dsh.palette.accessible.success);
            assert_eq!(legacy.link, dsh.palette.accessible.link);
            assert_eq!(legacy.overlay, dsh.palette.mask.mask_1);
            assert_eq!(legacy.code_bg, dsh.palette.bg.code);
            assert_eq!(legacy.colors().len(), COLOR_FIELD_COUNT);
        }
        assert_eq!(CHIRON_LIGHT, DSH_LIGHT.compat());
        assert_eq!(CHIRON_DARK, DSH_DARK.compat());
    }
}
