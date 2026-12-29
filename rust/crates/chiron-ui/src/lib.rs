//! Chiron 设计系统基础层（`chiron-ui`）。
//!
//! 本 crate 承载 Chiron 桌面端与团队 Web（wasm）共用的设计系统基础（PRD §7.1、§7.9）：
//!
//! - [`tokens`]：颜色、间距、圆角、字号阶梯、行高、动效、z-index 层级、断点与尺寸等设计令牌。
//!   纯 Rust 数据层，不依赖 `gpui` / `gpui-kit`。
//! - [`theme`]：Chiron 品牌主题（Light / Dark）颜色契约、主题名解析与对比度守卫。
//! - [`i18n`]：`zh-CN` / `en-US` / `ar` 三语核心文案表、`Lang` 判定与 RTL 标志。
//! - [`shell`]：基于 gpui-kit 组件的最小应用壳占位视图（侧栏 + 标题 + 主区空态 + 状态栏）。
//!
//! 旧前端的 `check-z-index-tokens`、`check-theme-token-contract`、`check-motion-tokens`、
//! `check-font-size-ratchet`、`check-i18n-*`、`check-rtl-logical` 等设计守卫脚本，
//! 在本 crate 中以单元测试形式固化（见各模块的 `mod tests`）。

pub mod i18n;
pub mod shell;
pub mod theme;
pub mod tokens;

pub use i18n::{Lang, Msg, tr, tr_key};
pub use theme::{ChironTheme, ThemeMode, ThemeName, chiron_dark, chiron_light, theme_for};

/// 初始化 chiron-ui。
///
/// 设计令牌、主题与文案表都是编译期常量，当前无需运行时注册，因此本函数为占位实现；
/// 待全局主题/语言状态接入后，调用方应在此之后继续使用 `gpui_kit` 的窗口流程。
///
/// 约定：调用方在 `gpui_kit::init(cx)` 之后调用本函数。
pub fn init(_cx: &mut gpui_kit::App) {}
