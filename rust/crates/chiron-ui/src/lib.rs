//! Chiron 设计系统基础层（`chiron-ui`）。
//!
//! 本 crate 承载 Chiron 桌面端与团队 Web（wasm）共用的设计系统基础（PRD §7.1、§7.9）：
//!
//! - [`tokens`]：颜色、间距、圆角、字号阶梯、行高、动效、z-index 层级、断点与尺寸等设计令牌。
//!   纯 Rust 数据层，不依赖 `gpui` / `gpui-kit`。
//! - [`theme`]：Chiron 品牌主题（Light / Dark）颜色契约、主题名解析与对比度守卫。
//! - [`i18n`]：`zh-CN` / `en-US` / `ar` 三语核心文案表、`Lang` 判定与 RTL 标志。
//! - [`shell`]：可交互应用壳（导航、主题/语言切换、RTL、命令面板与页面骨架）。
//! - [`chat`]：Chat 页的会话/用户/消息加载、发送、自动回复状态机、会话级 SSE 流式草稿、
//!   临时工具卡/审批与运行中取消、持久化消息的历史工具卡归约与只读展示，以及
//!   `chiron-client` 异步结果映射。
//!
//! 旧前端的 `check-z-index-tokens`、`check-theme-token-contract`、`check-motion-tokens`、
//! `check-font-size-ratchet`、`check-i18n-*`、`check-rtl-logical` 等设计守卫脚本，
//! 在本 crate 中以单元测试形式固化（见各模块的 `mod tests`）。

pub mod chat;
pub mod i18n;
pub mod shell;
pub mod theme;
pub mod tokens;

pub use chat::{
    ApprovalDecision, ApprovalEditError, ApprovalFailure, ApprovalRequest, CancelFailure,
    CancelRequest, ChatActionError, ChatFailure, ChatPhase, ChatState, CreateOutcome, HistoryRow,
    HistoryToolCall, HistoryToolResult, HistoryToolStatus, HydrationOutcome, MessageLoadRequest,
    MessagePhase, ReplyFailure, SendRequest, TokenUsage, ToolApprovalState, ToolCallCard,
    ToolCallStatus, TurnRequest, history_rows,
};
pub use i18n::{Lang, Msg, tr, tr_key};
pub use shell::{AppShell, NAV_ITEMS};
pub use theme::{ChironTheme, ThemeMode, ThemeName, chiron_dark, chiron_light, theme_for};

/// 初始化 chiron-ui。
///
/// 注册应用壳的全局快捷键（`Ctrl+K` / `Ctrl+Shift+P` 打开命令面板）。
/// `AppShell` 首次渲染时也会幂等注册，未显式调用本函数的旧调用方仍可使用快捷键。
///
/// 约定：调用方在 `gpui_kit::init(cx)` 之后调用本函数。
pub fn init(cx: &mut gpui_kit::App) {
    shell::install_bindings(cx);
}
