//! Chiron 品牌主题 token 集合。
//!
//! PRD §7.8 要求 `Chiron Light` / `Chiron Dark` 作为默认品牌主题（跟随系统明暗），
//! 并与 gpui-kit 内置主题共存。本模块是主题的**颜色契约**：两套主题字段完全一致，
//! 色值取自 [`crate::tokens`] 的调色板，并在单元测试中守卫：
//!
//! - 字段齐全（Light / Dark 使用同一结构体，编译期强制）；
//! - 所有色值为合法十六进制令牌；
//! - 正文文本对比度（WCAG AA 正文 4.5:1，本主题实测 ≥ 7:1）；
//! - 次要文本 ≥ 4.5:1；主色上的文本 ≥ 4.5:1；
//! - 语义色/强调色/焦点环对背景 ≥ 3:1（WCAG 非文本对比要求；danger 等语义色既作
//!   图标也作小面积填充，故按非文本口径校验）。
//!
//! 语法高亮与终端 ANSI 色板将在后续批次通过 `SyntaxPalette` 追加。

use crate::tokens::{
    self, COLOR_AMBER_400, COLOR_AMBER_700, COLOR_BRAND_100, COLOR_BRAND_500, COLOR_BRAND_600,
    COLOR_BRAND_700, COLOR_BRAND_800, COLOR_CODE_BG_DARK, COLOR_CODE_BG_LIGHT, COLOR_GREEN_400,
    COLOR_GREEN_700, COLOR_NEUTRAL_0, COLOR_NEUTRAL_50, COLOR_NEUTRAL_100, COLOR_NEUTRAL_200,
    COLOR_NEUTRAL_300, COLOR_NEUTRAL_400, COLOR_NEUTRAL_500, COLOR_NEUTRAL_600, COLOR_NEUTRAL_700,
    COLOR_NEUTRAL_800, COLOR_NEUTRAL_850, COLOR_NEUTRAL_900, COLOR_NEUTRAL_950, COLOR_OVERLAY_DARK,
    COLOR_OVERLAY_LIGHT, COLOR_RED_400, COLOR_RED_600, COLOR_SKY_400, COLOR_SKY_700,
    COLOR_TEAL_400, COLOR_TEAL_600, COLOR_TEXT_ON_DARK, TokenError,
};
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

/// Chiron 品牌主题的一套完整颜色 token（全部为 `#RRGGBB` / `#RRGGBBAA` 十六进制令牌）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChironTheme {
    /// 主题名。
    pub name: ThemeName,
    /// 明暗模式。
    pub mode: ThemeMode,
    /// 窗口/应用最外层背景。
    pub bg: &'static str,
    /// 基础内容区背景。
    pub base: &'static str,
    /// 卡片/面板表面。
    pub surface: &'static str,
    /// 浮层/弹窗/菜单表面。
    pub elevated: &'static str,
    /// 默认边框。
    pub border: &'static str,
    /// 强调边框（分隔、聚焦区域边界）。
    pub border_strong: &'static str,
    /// 主文本。
    pub text: &'static str,
    /// 次要/说明文本。
    pub muted: &'static str,
    /// 主色（主按钮、活动指示）。
    pub primary: &'static str,
    /// 主色之上的文本/图标色。
    pub on_primary: &'static str,
    /// 强调色（品牌渐变、图表主系列）。
    pub accent: &'static str,
    /// 成功态。
    pub success: &'static str,
    /// 警告态。
    pub warning: &'static str,
    /// 危险/破坏性操作态。
    pub danger: &'static str,
    /// 信息态。
    pub info: &'static str,
    /// 文本选区/选中行背景。
    pub selection: &'static str,
    /// 焦点环。
    pub focus_ring: &'static str,
    /// 悬停背景。
    pub hover: &'static str,
    /// 按下/激活背景。
    pub active: &'static str,
    /// 禁用态前景。
    pub disabled: &'static str,
    /// 模态遮罩（含 alpha）。
    pub overlay: &'static str,
    /// 链接色。
    pub link: &'static str,
    /// 代码块/内联代码背景。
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

/// Chiron 浅色品牌主题。
pub const CHIRON_LIGHT: ChironTheme = ChironTheme {
    name: ThemeName::ChironLight,
    mode: ThemeMode::Light,
    bg: COLOR_NEUTRAL_50,
    base: COLOR_NEUTRAL_0,
    surface: COLOR_NEUTRAL_0,
    elevated: COLOR_NEUTRAL_0,
    border: COLOR_NEUTRAL_200,
    border_strong: COLOR_NEUTRAL_300,
    text: COLOR_NEUTRAL_900,
    muted: COLOR_NEUTRAL_500,
    primary: COLOR_BRAND_700,
    on_primary: COLOR_NEUTRAL_0,
    accent: COLOR_TEAL_600,
    success: COLOR_GREEN_700,
    warning: COLOR_AMBER_700,
    danger: COLOR_RED_600,
    info: COLOR_SKY_700,
    selection: COLOR_BRAND_100,
    focus_ring: COLOR_BRAND_600,
    hover: COLOR_NEUTRAL_100,
    active: COLOR_NEUTRAL_200,
    disabled: COLOR_NEUTRAL_400,
    overlay: COLOR_OVERLAY_LIGHT,
    link: COLOR_BRAND_600,
    code_bg: COLOR_CODE_BG_LIGHT,
};

/// Chiron 深色品牌主题。
pub const CHIRON_DARK: ChironTheme = ChironTheme {
    name: ThemeName::ChironDark,
    mode: ThemeMode::Dark,
    bg: COLOR_NEUTRAL_950,
    base: COLOR_NEUTRAL_900,
    surface: COLOR_NEUTRAL_850,
    elevated: COLOR_NEUTRAL_800,
    border: COLOR_NEUTRAL_700,
    border_strong: COLOR_NEUTRAL_600,
    text: COLOR_TEXT_ON_DARK,
    muted: COLOR_NEUTRAL_400,
    primary: COLOR_BRAND_500,
    on_primary: COLOR_NEUTRAL_950,
    accent: COLOR_TEAL_400,
    success: COLOR_GREEN_400,
    warning: COLOR_AMBER_400,
    danger: COLOR_RED_400,
    info: COLOR_SKY_400,
    selection: COLOR_BRAND_800,
    focus_ring: COLOR_SKY_400,
    hover: COLOR_NEUTRAL_800,
    active: COLOR_NEUTRAL_700,
    disabled: COLOR_NEUTRAL_600,
    overlay: COLOR_OVERLAY_DARK,
    link: COLOR_SKY_400,
    code_bg: COLOR_CODE_BG_DARK,
};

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
}
