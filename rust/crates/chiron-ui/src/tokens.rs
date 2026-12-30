//! 设计令牌（design tokens）。
//!
//! 纯 Rust 数据层：不依赖 `gpui` / `gpui-kit`，桌面端、wasm 与后续 CLI/测试都能直接引用。
//!
//! 分组：
//!
//! - 颜色：调色板十六进制常量（`COLOR_*`）与解析/对比度工具（[`hex_to_rgba`] 等）。
//! - 间距：`SPACE_*` 阶梯（4px 基准）。
//! - 圆角：`RADIUS_*` 阶梯。
//! - 字号与行高：`FONT_SIZE_*` / `LINE_HEIGHT_*` 阶梯。
//! - 动效：`DURATION_*_MS` 时长与 `EASE_*` cubic-bezier 曲线。
//! - 层级：`Z_*` 与 [`Z_INDEX_ORDER`]（严格递增、唯一）。
//! - 断点与尺寸：`BREAKPOINT_*`、面板/控件/图标尺寸常量。
//!
//! 所有色值均为 `#RRGGBB`（或带 alpha 的 `#RRGGBBAA`）大写十六进制字符串。
//!
//! DSH 视觉重构新增的令牌（静态色阶、排版角色、DSH 圆角/动效/阴影/布局尺寸）位于
//! [`crate::dsh_tokens`]，分组语义主题位于 [`crate::dsh_theme`]。本模块的旧常量与阶梯
//! 为兼容层保留，数值不变；新代码不要假设新旧阶梯一一对应。

use std::fmt;

/// 令牌解析错误。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TokenError {
    /// 缺少 `#` 前缀。
    MissingHash,
    /// 十六进制位数既不是 6 也不是 8。
    BadLength(usize),
    /// 含非十六进制字符。
    BadDigit(char),
}

impl fmt::Display for TokenError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingHash => write!(f, "颜色令牌必须以 '#' 开头"),
            Self::BadLength(len) => write!(f, "颜色令牌位数为 {len}，应为 6 或 8"),
            Self::BadDigit(ch) => write!(f, "颜色令牌含非法字符 '{ch}'"),
        }
    }
}

impl std::error::Error for TokenError {}

/// 把 `#RRGGBB` 或 `#RRGGBBAA` 解析为 RGBA 字节（alpha 缺省为 `0xFF`）。
///
/// # Errors
/// 令牌缺少 `#`、位数不为 6/8 或含非十六进制字符时返回 [`TokenError`]。
pub fn hex_to_rgba(hex: &str) -> Result<[u8; 4], TokenError> {
    let digits = hex.strip_prefix('#').ok_or(TokenError::MissingHash)?;
    if digits.len() != 6 && digits.len() != 8 {
        return Err(TokenError::BadLength(digits.len()));
    }
    if let Some(ch) = digits.chars().find(|ch| !ch.is_ascii_hexdigit()) {
        return Err(TokenError::BadDigit(ch));
    }

    let mut channels = [0u8, 0u8, 0u8, 0xFFu8];
    for (index, slot) in channels.iter_mut().enumerate().take(digits.len() / 2) {
        let start = index * 2;
        let pair = &digits[start..start + 2];
        *slot = u8::from_str_radix(pair, 16).map_err(|_| TokenError::BadLength(digits.len()))?;
    }
    Ok(channels)
}

/// 把令牌解析为 `0xRRGGBBAA`。
///
/// # Errors
/// 同 [`hex_to_rgba`]。
pub fn hex_to_u32(hex: &str) -> Result<u32, TokenError> {
    let [r, g, b, a] = hex_to_rgba(hex)?;
    Ok(u32::from_be_bytes([r, g, b, a]))
}

/// 把令牌解析为 `0x00RRGGBB`，便于直接喂给 `gpui::rgb`。
///
/// # Errors
/// 同 [`hex_to_rgba`]。
pub fn hex_to_rgb_u32(hex: &str) -> Result<u32, TokenError> {
    let [r, g, b, _] = hex_to_rgba(hex)?;
    Ok(u32::from_be_bytes([0, r, g, b]))
}

/// sRGB 单通道线性化（WCAG 2.1 阈值 0.04045）。
fn linear_channel(value: u8) -> f64 {
    let srgb = f64::from(value) / 255.0;
    if srgb <= 0.040_45 {
        srgb / 12.92
    } else {
        ((srgb + 0.055) / 1.055).powf(2.4)
    }
}

/// 计算 WCAG 2.x 相对亮度（`0.0`–`1.0`），忽略 alpha。
pub fn relative_luminance(rgba: [u8; 4]) -> f64 {
    let [r, g, b, _] = rgba;
    0.2126 * linear_channel(r) + 0.7152 * linear_channel(g) + 0.0722 * linear_channel(b)
}

/// 计算两个颜色的 WCAG 对比度（`1.0`–`21.0`），忽略 alpha。
pub fn contrast_ratio(a: [u8; 4], b: [u8; 4]) -> f64 {
    let la = relative_luminance(a);
    let lb = relative_luminance(b);
    let (lighter, darker) = if la >= lb { (la, lb) } else { (lb, la) };
    (lighter + 0.05) / (darker + 0.05)
}

/// 直接由十六进制令牌计算对比度（`foreground` 对 `background`）。
///
/// # Errors
/// 任一令牌不是合法的 `#RRGGBB` / `#RRGGBBAA` 时返回 [`TokenError`]。
pub fn contrast_ratio_hex(foreground: &str, background: &str) -> Result<f64, TokenError> {
    Ok(contrast_ratio(
        hex_to_rgba(foreground)?,
        hex_to_rgba(background)?,
    ))
}

// ---------------------------------------------------------------------------
// 调色板（原始色阶）
// ---------------------------------------------------------------------------

/// 品牌蓝 100（浅色主题选区背景）。
pub const COLOR_BRAND_100: &str = "#DCE7FE";
/// 品牌蓝 300。
pub const COLOR_BRAND_300: &str = "#8FB3FA";
/// 品牌蓝 400。
pub const COLOR_BRAND_400: &str = "#5D8FF5";
/// 品牌蓝 500（深色主题主色）。
pub const COLOR_BRAND_500: &str = "#3B82F6";
/// 品牌蓝 600（浅色主题焦点环）。
pub const COLOR_BRAND_600: &str = "#2563EB";
/// 品牌蓝 700（浅色主题主色）。
pub const COLOR_BRAND_700: &str = "#1D4ED8";
/// 品牌蓝 800（深色主题选区背景）。
pub const COLOR_BRAND_800: &str = "#1E3A8A";

/// 中性色 0（纯白）。
pub const COLOR_NEUTRAL_0: &str = "#FFFFFF";
/// 中性色 50。
pub const COLOR_NEUTRAL_50: &str = "#F5F6F8";
/// 中性色 100。
pub const COLOR_NEUTRAL_100: &str = "#EEF0F4";
/// 中性色 200。
pub const COLOR_NEUTRAL_200: &str = "#DDE1E8";
/// 中性色 300。
pub const COLOR_NEUTRAL_300: &str = "#C3C9D4";
/// 中性色 400。
pub const COLOR_NEUTRAL_400: &str = "#9AA2B1";
/// 中性色 500（浅色主题次要文本）。
pub const COLOR_NEUTRAL_500: &str = "#5A6270";
/// 中性色 600。
pub const COLOR_NEUTRAL_600: &str = "#4C5361";
/// 中性色 700。
pub const COLOR_NEUTRAL_700: &str = "#2A2F38";
/// 中性色 800。
pub const COLOR_NEUTRAL_800: &str = "#21252C";
/// 中性色 850。
pub const COLOR_NEUTRAL_850: &str = "#181B21";
/// 中性色 900（浅色主题主文本）。
pub const COLOR_NEUTRAL_900: &str = "#11141A";
/// 中性色 950（深色主题窗口背景）。
pub const COLOR_NEUTRAL_950: &str = "#0B0E12";
/// 深色主题主文本（浅灰白）。
pub const COLOR_TEXT_ON_DARK: &str = "#E8EAEE";
/// 浅色主题代码块/内联代码背景。
pub const COLOR_CODE_BG_LIGHT: &str = "#F1F3F7";
/// 深色主题代码块/内联代码背景。
pub const COLOR_CODE_BG_DARK: &str = "#14171D";

/// 青色强调 400（深色主题强调色）。
pub const COLOR_TEAL_400: &str = "#2DD4BF";
/// 青色强调 600（浅色主题强调色）。
pub const COLOR_TEAL_600: &str = "#0D9488";
/// 绿色 400（深色主题成功色）。
pub const COLOR_GREEN_400: &str = "#4ADE80";
/// 绿色 700（浅色主题成功色）。
pub const COLOR_GREEN_700: &str = "#15803D";
/// 琥珀 400（深色主题警告色）。
pub const COLOR_AMBER_400: &str = "#FBBF24";
/// 琥珀 700（浅色主题警告色）。
pub const COLOR_AMBER_700: &str = "#B45309";
/// 红色 400（深色主题危险色）。
pub const COLOR_RED_400: &str = "#F87171";
/// 红色 600（浅色主题危险色）。
pub const COLOR_RED_600: &str = "#DC2626";
/// 天蓝 400（深色主题信息色/链接色/焦点环）。
pub const COLOR_SKY_400: &str = "#60A5FA";
/// 天蓝 700（浅色主题信息色）。
pub const COLOR_SKY_700: &str = "#0369A1";

/// 浅色浮层遮罩（`#RRGGBBAA`，约 50% 不透明）。
pub const COLOR_OVERLAY_LIGHT: &str = "#0B0E1280";
/// 深色浮层遮罩（`#RRGGBBAA`，约 60% 不透明）。
pub const COLOR_OVERLAY_DARK: &str = "#05070A99";

/// 完整调色板（名称, 十六进制），用于守卫测试与调色板展示。
pub const COLOR_PALETTE: &[(&str, &str)] = &[
    ("brand-100", COLOR_BRAND_100),
    ("brand-300", COLOR_BRAND_300),
    ("brand-400", COLOR_BRAND_400),
    ("brand-500", COLOR_BRAND_500),
    ("brand-600", COLOR_BRAND_600),
    ("brand-700", COLOR_BRAND_700),
    ("brand-800", COLOR_BRAND_800),
    ("neutral-0", COLOR_NEUTRAL_0),
    ("neutral-50", COLOR_NEUTRAL_50),
    ("neutral-100", COLOR_NEUTRAL_100),
    ("neutral-200", COLOR_NEUTRAL_200),
    ("neutral-300", COLOR_NEUTRAL_300),
    ("neutral-400", COLOR_NEUTRAL_400),
    ("neutral-500", COLOR_NEUTRAL_500),
    ("neutral-600", COLOR_NEUTRAL_600),
    ("neutral-700", COLOR_NEUTRAL_700),
    ("neutral-800", COLOR_NEUTRAL_800),
    ("neutral-850", COLOR_NEUTRAL_850),
    ("neutral-900", COLOR_NEUTRAL_900),
    ("neutral-950", COLOR_NEUTRAL_950),
    ("text-on-dark", COLOR_TEXT_ON_DARK),
    ("code-bg-light", COLOR_CODE_BG_LIGHT),
    ("code-bg-dark", COLOR_CODE_BG_DARK),
    ("teal-400", COLOR_TEAL_400),
    ("teal-600", COLOR_TEAL_600),
    ("green-400", COLOR_GREEN_400),
    ("green-700", COLOR_GREEN_700),
    ("amber-400", COLOR_AMBER_400),
    ("amber-700", COLOR_AMBER_700),
    ("red-400", COLOR_RED_400),
    ("red-600", COLOR_RED_600),
    ("sky-400", COLOR_SKY_400),
    ("sky-700", COLOR_SKY_700),
    ("overlay-light", COLOR_OVERLAY_LIGHT),
    ("overlay-dark", COLOR_OVERLAY_DARK),
];

// ---------------------------------------------------------------------------
// 间距阶梯（px，4px 基准）
// ---------------------------------------------------------------------------

/// 间距 0。
pub const SPACE_0: f32 = 0.0;
/// 间距 1（2px，发丝间隙）。
pub const SPACE_1: f32 = 2.0;
/// 间距 2（4px）。
pub const SPACE_2: f32 = 4.0;
/// 间距 3（6px）。
pub const SPACE_3: f32 = 6.0;
/// 间距 4（8px）。
pub const SPACE_4: f32 = 8.0;
/// 间距 5（12px）。
pub const SPACE_5: f32 = 12.0;
/// 间距 6（16px，默认内边距）。
pub const SPACE_6: f32 = 16.0;
/// 间距 7（20px）。
pub const SPACE_7: f32 = 20.0;
/// 间距 8（24px）。
pub const SPACE_8: f32 = 24.0;
/// 间距 9（32px）。
pub const SPACE_9: f32 = 32.0;
/// 间距 10（40px）。
pub const SPACE_10: f32 = 40.0;
/// 间距 11（48px）。
pub const SPACE_11: f32 = 48.0;
/// 间距 12（64px）。
pub const SPACE_12: f32 = 64.0;
/// 间距阶梯（严格递增）。
pub const SPACE_SCALE: [f32; 13] = [
    SPACE_0, SPACE_1, SPACE_2, SPACE_3, SPACE_4, SPACE_5, SPACE_6, SPACE_7, SPACE_8, SPACE_9,
    SPACE_10, SPACE_11, SPACE_12,
];

// ---------------------------------------------------------------------------
// 圆角阶梯（px）
// ---------------------------------------------------------------------------

/// 圆角 0（直角）。
pub const RADIUS_NONE: f32 = 0.0;
/// 圆角 XS（2px）。
pub const RADIUS_XS: f32 = 2.0;
/// 圆角 SM（4px）。
pub const RADIUS_SM: f32 = 4.0;
/// 圆角 MD（6px，默认控件）。
pub const RADIUS_MD: f32 = 6.0;
/// 圆角 LG（8px，卡片/面板）。
pub const RADIUS_LG: f32 = 8.0;
/// 圆角 XL（12px，浮层/弹窗）。
pub const RADIUS_XL: f32 = 12.0;
/// 圆角 2XL（16px）。
pub const RADIUS_2XL: f32 = 16.0;
/// 圆角全圆（胶囊/圆形）。
pub const RADIUS_FULL: f32 = 9999.0;
/// 圆角阶梯（严格递增）。
pub const RADIUS_SCALE: [f32; 8] = [
    RADIUS_NONE,
    RADIUS_XS,
    RADIUS_SM,
    RADIUS_MD,
    RADIUS_LG,
    RADIUS_XL,
    RADIUS_2XL,
    RADIUS_FULL,
];

// ---------------------------------------------------------------------------
// 字号与行高阶梯
// ---------------------------------------------------------------------------

/// 字号 XS（11px，最小允许字号）。
pub const FONT_SIZE_XS: f32 = 11.0;
/// 字号 SM（12px）。
pub const FONT_SIZE_SM: f32 = 12.0;
/// 字号 BASE（13px，正文默认）。
pub const FONT_SIZE_BASE: f32 = 13.0;
/// 字号 MD（14px）。
pub const FONT_SIZE_MD: f32 = 14.0;
/// 字号 LG（16px）。
pub const FONT_SIZE_LG: f32 = 16.0;
/// 字号 XL（18px）。
pub const FONT_SIZE_XL: f32 = 18.0;
/// 字号 2XL（22px）。
pub const FONT_SIZE_2XL: f32 = 22.0;
/// 字号 3XL（28px）。
pub const FONT_SIZE_3XL: f32 = 28.0;
/// 字号 4XL（34px，最大允许字号）。
pub const FONT_SIZE_4XL: f32 = 34.0;
/// 字号阶梯（严格递增）。
pub const FONT_SIZE_SCALE: [f32; 9] = [
    FONT_SIZE_XS,
    FONT_SIZE_SM,
    FONT_SIZE_BASE,
    FONT_SIZE_MD,
    FONT_SIZE_LG,
    FONT_SIZE_XL,
    FONT_SIZE_2XL,
    FONT_SIZE_3XL,
    FONT_SIZE_4XL,
];
/// 允许字号下限（旧 `check-font-size-ratchet` 守卫等价物）。
pub const FONT_SIZE_MIN: f32 = FONT_SIZE_XS;
/// 允许字号上限。
pub const FONT_SIZE_MAX: f32 = FONT_SIZE_4XL;

/// 行高倍数：紧凑（代码/列表）。
pub const LINE_HEIGHT_TIGHT: f32 = 1.2;
/// 行高倍数：略紧（标题）。
pub const LINE_HEIGHT_SNUG: f32 = 1.35;
/// 行高倍数：正文默认。
pub const LINE_HEIGHT_NORMAL: f32 = 1.5;
/// 行高倍数：宽松（长文阅读）。
pub const LINE_HEIGHT_RELAXED: f32 = 1.7;
/// 行高阶梯（严格递增）。
pub const LINE_HEIGHT_SCALE: [f32; 4] = [
    LINE_HEIGHT_TIGHT,
    LINE_HEIGHT_SNUG,
    LINE_HEIGHT_NORMAL,
    LINE_HEIGHT_RELAXED,
];

// ---------------------------------------------------------------------------
// 动效
// ---------------------------------------------------------------------------

/// 时长：即时（0ms，无过渡）。
pub const DURATION_INSTANT_MS: u32 = 0;
/// 时长：快（120ms，悬停/焦点）。
pub const DURATION_FAST_MS: u32 = 120;
/// 时长：基准（180ms，显隐/展开）。
pub const DURATION_BASE_MS: u32 = 180;
/// 时长：慢（280ms，浮层/面板）。
pub const DURATION_SLOW_MS: u32 = 280;
/// 时长：更慢（420ms，页面级过渡）。
pub const DURATION_SLOWER_MS: u32 = 420;
/// 动效时长阶梯（严格递增，首位为 0）。
pub const MOTION_DURATION_SCALE_MS: [u32; 5] = [
    DURATION_INSTANT_MS,
    DURATION_FAST_MS,
    DURATION_BASE_MS,
    DURATION_SLOW_MS,
    DURATION_SLOWER_MS,
];

/// 缓动曲线：标准（多数状态变化）。
pub const EASE_STANDARD: [f32; 4] = [0.2, 0.0, 0.0, 1.0];
/// 缓动曲线：减速（进入/出现）。
pub const EASE_DECELERATE: [f32; 4] = [0.0, 0.0, 0.2, 1.0];
/// 缓动曲线：加速（离开/消失）。
pub const EASE_ACCELERATE: [f32; 4] = [0.4, 0.0, 1.0, 1.0];
/// 缓动曲线：线性（进度/滚动条）。
pub const EASE_LINEAR: [f32; 4] = [0.0, 0.0, 1.0, 1.0];

/// 缓动曲线表（名称, cubic-bezier 控制点 `[x1, y1, x2, y2]`）。
pub const EASING_CURVES: [(&str, [f32; 4]); 4] = [
    ("standard", EASE_STANDARD),
    ("decelerate", EASE_DECELERATE),
    ("accelerate", EASE_ACCELERATE),
    ("linear", EASE_LINEAR),
];

/// 按 `reduce_motion` 偏好折算实际时长：偏好开启时一律降为 0ms（PRD §7.8）。
pub const fn effective_duration_ms(base_ms: u32, reduce_motion: bool) -> u32 {
    if reduce_motion { 0 } else { base_ms }
}

// ---------------------------------------------------------------------------
// z-index 层级（严格递增、唯一）
// ---------------------------------------------------------------------------

/// 层级：窗口内容根。
pub const Z_BASE: i32 = 0;
/// 层级：吸顶元素。
pub const Z_STICKY: i32 = 10;
/// 层级：侧栏与固定面板。
pub const Z_SIDEBAR: i32 = 20;
/// 层级：标题栏与顶栏。
pub const Z_HEADER: i32 = 30;
/// 层级：下拉菜单与上下文菜单。
pub const Z_DROPDOWN: i32 = 40;
/// 层级：浮层遮罩。
pub const Z_BACKDROP: i32 = 50;
/// 层级：对话框/Sheet。
pub const Z_DIALOG: i32 = 60;
/// 层级：Popover/HoverCard。
pub const Z_POPOVER: i32 = 70;
/// 层级：全局通知（Toast）。
pub const Z_TOAST: i32 = 80;
/// 层级：Tooltip。
pub const Z_TOOLTIP: i32 = 90;
/// 层级：调试叠层（Inspector/Profiler）。
pub const Z_DEBUG: i32 = 100;

/// 层级出栈顺序（名称, z-index），要求严格递增且唯一。
pub const Z_INDEX_ORDER: [(&str, i32); 11] = [
    ("base", Z_BASE),
    ("sticky", Z_STICKY),
    ("sidebar", Z_SIDEBAR),
    ("header", Z_HEADER),
    ("dropdown", Z_DROPDOWN),
    ("backdrop", Z_BACKDROP),
    ("dialog", Z_DIALOG),
    ("popover", Z_POPOVER),
    ("toast", Z_TOAST),
    ("tooltip", Z_TOOLTIP),
    ("debug", Z_DEBUG),
];

// ---------------------------------------------------------------------------
// 断点与尺寸常量（px）
// ---------------------------------------------------------------------------

/// 断点 SM（640）。
pub const BREAKPOINT_SM: f32 = 640.0;
/// 断点 MD（768）。
pub const BREAKPOINT_MD: f32 = 768.0;
/// 断点 LG（1024）。
pub const BREAKPOINT_LG: f32 = 1024.0;
/// 断点 XL（1280）。
pub const BREAKPOINT_XL: f32 = 1280.0;
/// 断点 2XL（1536）。
pub const BREAKPOINT_2XL: f32 = 1536.0;
/// 断点表（名称, 宽度），严格递增。
pub const BREAKPOINTS: [(&str, f32); 5] = [
    ("sm", BREAKPOINT_SM),
    ("md", BREAKPOINT_MD),
    ("lg", BREAKPOINT_LG),
    ("xl", BREAKPOINT_XL),
    ("2xl", BREAKPOINT_2XL),
];

/// 侧栏展开宽度。
pub const SIDEBAR_WIDTH: f32 = 248.0;
/// 侧栏折叠宽度（仅图标）。
pub const SIDEBAR_WIDTH_COLLAPSED: f32 = 56.0;
/// 检查器/右侧面板宽度。
pub const INSPECTOR_WIDTH: f32 = 288.0;
/// 自定义标题栏高度。
pub const TITLE_BAR_HEIGHT: f32 = 36.0;
/// 工具栏高度。
pub const TOOLBAR_HEIGHT: f32 = 40.0;
/// 标签栏高度。
pub const TAB_BAR_HEIGHT: f32 = 34.0;
/// 状态栏高度。
pub const STATUS_BAR_HEIGHT: f32 = 26.0;
/// 控件高度：小。
pub const CONTROL_HEIGHT_SM: f32 = 24.0;
/// 控件高度：中（默认）。
pub const CONTROL_HEIGHT_MD: f32 = 28.0;
/// 控件高度：大。
pub const CONTROL_HEIGHT_LG: f32 = 32.0;
/// 图标尺寸：小。
pub const ICON_SIZE_SM: f32 = 14.0;
/// 图标尺寸：中（默认）。
pub const ICON_SIZE_MD: f32 = 16.0;
/// 图标尺寸：大。
pub const ICON_SIZE_LG: f32 = 20.0;
/// 焦点环宽度。
pub const FOCUS_RING_WIDTH: f32 = 2.0;
/// 默认边框宽度。
pub const BORDER_WIDTH: f32 = 1.0;
/// 窗口最小宽度（PRD §7.8 高 DPI 验收基线）。
pub const WINDOW_MIN_WIDTH: f32 = 960.0;
/// 窗口最小高度。
pub const WINDOW_MIN_HEIGHT: f32 = 640.0;

#[cfg(test)]
#[allow(clippy::assertions_on_constants)] // 令牌守卫刻意对编译期常量断言。
mod tests {
    use super::*;

    fn assert_strictly_increasing(scale: &[f32], name: &str) {
        assert!(scale.len() >= 2, "{name} 阶梯过短");
        for pair in scale.windows(2) {
            assert!(
                pair[1] > pair[0],
                "{name} 必须严格递增，但出现 {} >= {}",
                pair[0],
                pair[1]
            );
        }
    }

    #[test]
    fn hex_parsing_accepts_rgb_and_rgba() {
        assert_eq!(hex_to_rgba("#FFFFFF").unwrap(), [0xFF, 0xFF, 0xFF, 0xFF]);
        assert_eq!(hex_to_rgba("#000000").unwrap(), [0x00, 0x00, 0x00, 0xFF]);
        assert_eq!(hex_to_rgba("#2f6feb").unwrap(), [0x2F, 0x6F, 0xEB, 0xFF]);
        assert_eq!(hex_to_rgba("#0B0E1280").unwrap(), [0x0B, 0x0E, 0x12, 0x80]);
        assert_eq!(hex_to_u32("#FF8000").unwrap(), 0xFF80_00FF);
        assert_eq!(hex_to_rgb_u32("#FF8000").unwrap(), 0x00FF_8000);
    }

    #[test]
    fn hex_parsing_rejects_bad_input() {
        assert_eq!(hex_to_rgba("FFFFFF"), Err(TokenError::MissingHash));
        assert_eq!(hex_to_rgba("#FFF"), Err(TokenError::BadLength(3)));
        assert_eq!(hex_to_rgba("#FFFFFFFFF"), Err(TokenError::BadLength(9)));
        assert_eq!(hex_to_rgba("#GGGGGG"), Err(TokenError::BadDigit('G')));
        assert_eq!(hex_to_rgba("#12 345"), Err(TokenError::BadDigit(' ')));
        // 错误文案非空，便于日志。
        assert!(!TokenError::MissingHash.to_string().is_empty());
    }

    #[test]
    fn palette_entries_are_valid_hex_with_unique_names() {
        let mut names: Vec<&str> = Vec::with_capacity(COLOR_PALETTE.len());
        for &(name, value) in COLOR_PALETTE {
            assert!(
                hex_to_rgba(value).is_ok(),
                "调色板 {name} 的色值 {value} 不合法"
            );
            assert!(value.starts_with('#'), "调色板 {name} 缺少 '#' 前缀");
            names.push(name);
        }
        names.sort_unstable();
        let total = names.len();
        names.dedup();
        assert_eq!(total, names.len(), "调色板名称存在重复");
        assert!(total >= 30, "调色板条目过少: {total}");
    }

    #[test]
    fn palette_neutral_ramp_darkens_monotonically() {
        let ramp: Vec<f64> = [
            COLOR_NEUTRAL_0,
            COLOR_NEUTRAL_50,
            COLOR_NEUTRAL_100,
            COLOR_NEUTRAL_200,
            COLOR_NEUTRAL_300,
            COLOR_NEUTRAL_400,
            COLOR_NEUTRAL_500,
            COLOR_NEUTRAL_600,
            COLOR_NEUTRAL_700,
            COLOR_NEUTRAL_800,
            COLOR_NEUTRAL_850,
            COLOR_NEUTRAL_900,
            COLOR_NEUTRAL_950,
        ]
        .into_iter()
        .map(|hex| relative_luminance(hex_to_rgba(hex).expect("中性色合法")))
        .collect();
        for pair in ramp.windows(2) {
            assert!(
                pair[1] < pair[0],
                "中性色阶应由浅到深单调递减，但出现 {} >= {}",
                pair[0],
                pair[1]
            );
        }
    }

    #[test]
    fn contrast_ratio_matches_wcag_reference_points() {
        let white = hex_to_rgba("#FFFFFF").unwrap();
        let black = hex_to_rgba("#000000").unwrap();
        assert!((relative_luminance(white) - 1.0).abs() < 1e-9);
        assert!(relative_luminance(black).abs() < 1e-9);
        assert!((contrast_ratio(white, black) - 21.0).abs() < 1e-6);
        assert!((contrast_ratio(white, white) - 1.0).abs() < 1e-9);
        let ratio = contrast_ratio_hex("#000000", "#FFFFFF").unwrap();
        assert!((ratio - 21.0).abs() < 1e-6);
        assert_eq!(
            contrast_ratio_hex("nope", "#FFFFFF"),
            Err(TokenError::MissingHash)
        );
    }

    #[test]
    fn z_index_levels_are_unique_and_ordered() {
        let mut previous = i32::MIN;
        let mut names: Vec<&str> = Vec::with_capacity(Z_INDEX_ORDER.len());
        for (name, level) in Z_INDEX_ORDER {
            assert!(
                level > previous,
                "层级 {name}={level} 必须严格大于前一层级 {previous}"
            );
            previous = level;
            names.push(name);
        }
        let total = names.len();
        names.sort_unstable();
        names.dedup();
        assert_eq!(total, names.len(), "层级名称存在重复");
        assert_eq!(Z_INDEX_ORDER[0].1, Z_BASE);
        assert_eq!(Z_INDEX_ORDER.last().expect("非空").1, Z_DEBUG);
    }

    #[test]
    fn space_scale_is_monotonic() {
        assert_strictly_increasing(&SPACE_SCALE, "SPACE_SCALE");
        assert!(SPACE_0.abs() < f32::EPSILON, "间距基准应为 0");
    }

    #[test]
    fn radius_scale_is_monotonic() {
        assert_strictly_increasing(&RADIUS_SCALE, "RADIUS_SCALE");
        assert!(RADIUS_NONE.abs() < f32::EPSILON, "圆角基准应为 0");
    }

    #[test]
    fn font_size_scale_is_monotonic_and_bounded() {
        assert_strictly_increasing(&FONT_SIZE_SCALE, "FONT_SIZE_SCALE");
        assert!((FONT_SIZE_SCALE[0] - FONT_SIZE_MIN).abs() < f32::EPSILON);
        assert!((FONT_SIZE_SCALE[FONT_SIZE_SCALE.len() - 1] - FONT_SIZE_MAX).abs() < f32::EPSILON);
        assert!(
            FONT_SIZE_MIN >= 11.0,
            "最小字号守卫：不低于 11px，实际 {}",
            FONT_SIZE_MIN
        );
        assert!(
            FONT_SIZE_MAX <= 48.0,
            "最大字号守卫：不超过 48px，实际 {}",
            FONT_SIZE_MAX
        );
        assert!(
            FONT_SIZE_SCALE.contains(&FONT_SIZE_BASE),
            "正文基准字号必须属于阶梯"
        );
    }

    #[test]
    fn line_height_scale_is_monotonic() {
        assert_strictly_increasing(&LINE_HEIGHT_SCALE, "LINE_HEIGHT_SCALE");
        assert!(
            LINE_HEIGHT_TIGHT >= 1.1 && LINE_HEIGHT_RELAXED <= 2.0,
            "行高区间应在 1.1–2.0 之间"
        );
    }

    #[test]
    fn motion_durations_are_ordered_and_bounded() {
        assert_eq!(
            MOTION_DURATION_SCALE_MS[0], DURATION_INSTANT_MS,
            "首位应为 0ms 即时档"
        );
        for pair in MOTION_DURATION_SCALE_MS.windows(2) {
            assert!(
                pair[1] > pair[0],
                "动效时长必须严格递增，但出现 {} >= {}",
                pair[0],
                pair[1]
            );
        }
        assert!(
            *MOTION_DURATION_SCALE_MS.last().expect("非空") <= 600,
            "最长动效不超过 600ms"
        );
    }

    #[test]
    fn easing_curves_have_x_control_points_in_unit_range() {
        for (name, curve) in EASING_CURVES {
            let [x1, _y1, x2, _y2] = curve;
            assert!(
                (0.0..=1.0).contains(&x1) && (0.0..=1.0).contains(&x2),
                "缓动曲线 {name} 的 x 控制点必须落在 0..=1: {curve:?}"
            );
            assert!(
                curve.iter().all(|value| value.is_finite()),
                "缓动曲线 {name} 含非有限值"
            );
        }
    }

    #[test]
    fn reduce_motion_short_circuits_durations() {
        assert_eq!(effective_duration_ms(DURATION_SLOW_MS, true), 0);
        assert_eq!(
            effective_duration_ms(DURATION_SLOW_MS, false),
            DURATION_SLOW_MS
        );
        assert_eq!(effective_duration_ms(DURATION_INSTANT_MS, false), 0);
    }

    #[test]
    fn breakpoints_are_ordered() {
        assert!(BREAKPOINTS.len() >= 4);
        for pair in BREAKPOINTS.windows(2) {
            assert!(
                pair[1].1 > pair[0].1,
                "断点 {}={} 必须大于 {}={}",
                pair[1].0,
                pair[1].1,
                pair[0].0,
                pair[0].1
            );
        }
        assert!(BREAKPOINT_SM >= 480.0, "最小断点过低");
    }

    #[test]
    fn layout_sizes_are_consistent() {
        assert!(SIDEBAR_WIDTH_COLLAPSED < SIDEBAR_WIDTH);
        assert!(SIDEBAR_WIDTH_COLLAPSED >= ICON_SIZE_LG * 2.0);
        assert!(CONTROL_HEIGHT_SM < CONTROL_HEIGHT_MD);
        assert!(CONTROL_HEIGHT_MD < CONTROL_HEIGHT_LG);
        assert!(ICON_SIZE_SM < ICON_SIZE_MD);
        assert!(ICON_SIZE_MD < ICON_SIZE_LG);
        assert!(TITLE_BAR_HEIGHT >= CONTROL_HEIGHT_LG);
        assert!(STATUS_BAR_HEIGHT <= TITLE_BAR_HEIGHT);
        assert!(WINDOW_MIN_WIDTH >= BREAKPOINT_SM);
        assert!(WINDOW_MIN_HEIGHT >= 480.0);
        assert!(FOCUS_RING_WIDTH >= 2.0);
        assert!(BORDER_WIDTH > 0.0 && BORDER_WIDTH <= 2.0);
        assert!(INSPECTOR_WIDTH > SIDEBAR_WIDTH_COLLAPSED);
    }
}
