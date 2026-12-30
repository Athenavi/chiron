//! Chiron 设计系统基础层（`chiron-ui`）。
//!
//! 本 crate 承载 Chiron 桌面端与团队 Web（wasm）共用的设计系统基础（PRD §7.1、§7.9）：
//!
//! - [`tokens`]：颜色、间距、圆角、字号阶梯、行高、动效、z-index 层级、断点与尺寸等设计令牌。
//!   纯 Rust 数据层，不依赖 `gpui` / `gpui-kit`。
//! - [`dsh_tokens`]：DSH 视觉重构的静态色阶、排版角色、DSH 圆角、动效时长/曲线、阴影/
//!   elevation 参数、GPUI 差异清单与主布局尺寸（DSH 只读参考 commit `c66d0951`）。
//! - [`dsh_theme`]：DSH 分组语义主题 [`DshTheme`] / [`DshPalette`]（bg / label / border /
//!   state / button / interactive / mask / scrollbar / markdown / accessible）。
//! - [`theme`]：Chiron 品牌主题（Light / Dark）的**兼容颜色契约**。23 个旧字段保留，值由
//!   [`compat_theme`] 从 DSH 主题映射；新代码应优先使用 [`DshTheme`]。
//! - [`i18n`]：`zh-CN` / `en-US` / `ar` 三语核心文案表、`Lang` 判定与 RTL 标志。
//! - [`shell`]：可交互应用壳（导航、主题/语言切换、RTL、命令面板与页面骨架）。
//! - [`chat`]：Chat 页的会话/用户/消息加载、发送、自动回复状态机、会话级 SSE 流式草稿、
//!   临时工具卡/审批与运行中取消、持久化消息的历史工具卡归约与只读展示，以及
//!   `chiron-client` 异步结果映射。
//! - [`components`]：DSH 基础组件（阶段 2）——按钮/图标按钮、Pill/徽标、输入框/文本域/
//!   Composer 外壳（封装真实 gpui-kit 输入控件）、披露行、代码块/工具输出、Tooltip、
//!   菜单与模态容器。全部显式接收 [`DshPalette`]，可用 GPUI 原生元素在 native 与 wasm
//!   渲染，供后续 AppFrame / Sidebar / Chat 与页面迁移复用。
//! - [`icons`]：内嵌 Lucide 线性 SVG 的 Chiron 语义图标层（[`IconKind`] / [`Icon`]），
//!   不依赖应用注册的资产源，不引入 DSH 鲸鱼/字标。
//!
//! 旧前端的 `check-z-index-tokens`、`check-theme-token-contract`、`check-motion-tokens`、
//! `check-font-size-ratchet`、`check-i18n-*`、`check-rtl-logical` 等设计守卫脚本，
//! 在本 crate 中以单元测试形式固化（见各模块的 `mod tests`）。
//!
//! # DSH 视觉重构（第一波基础）
//!
//! [`tokens`]、[`theme`] 是重构前的公共 API，**值/字段保持不变**以兼容既有调用方；
//! [`dsh_tokens`]、[`dsh_theme`] 是新的设计系统层，供后续 Shell / Sidebar / Header /
//! Chat 与基础组件迁移使用。DSH 只是设计值参考，不是本仓库依赖；本 crate 不引入 React、
//! Node、DSH 鲸鱼/字标或 Montserrat 品牌字体，也不声称与 DSH 像素级一致。
//! 不能映射到 GPUI 的 CSS 效果（模糊、superellipse、anchor、0.5px box-shadow 发丝线、
//! keyframe/mask 动画、字体回退栈等）记录在 [`dsh_tokens::DSH_GPUI_GAPS`]。

pub mod chat;
pub mod components;
pub mod dsh_theme;
pub mod dsh_tokens;
pub mod i18n;
pub mod icons;
pub mod pages;
pub mod shell;
pub mod theme;
pub mod tokens;

/// Version compiled into both the native desktop UI and browser WASM build.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

pub use chat::{
    ApprovalDecision, ApprovalEditError, ApprovalFailure, ApprovalRequest, CancelFailure,
    CancelRequest, ChatActionError, ChatFailure, ChatPhase, ChatState, CreateOutcome, HistoryRow,
    HistoryToolCall, HistoryToolResult, HistoryToolStatus, HydrationOutcome, MessageLoadRequest,
    MessagePhase, ReplyFailure, SendRequest, TokenUsage, ToolApprovalState, ToolCallCard,
    ToolCallStatus, TurnRequest, history_rows,
};
pub use components::{
    Badge, BadgeStyle, BadgeTone, Button, ButtonSize, ButtonStyle, ButtonVariant, CodeBlock,
    CodeBlockStyle, Composer, ComposerStyle, DisclosureRow, DisclosureRowStyle, IconButton,
    InputField, InputShell, InputShellStyle, Menu, MenuItem, MenuItemStyle, MenuLabel,
    MenuSeparator, MenuStyle, Modal, ModalStyle, Pill, PillStyle, TextareaField, Tooltip,
    TooltipStyle,
};
pub use dsh_theme::{
    DSH_DARK, DSH_LIGHT, DshPalette, DshTheme, dsh_dark, dsh_light, dsh_theme_for,
};
pub use dsh_tokens::{DshElevationKind, DshShadowLayer, DshTypeStyle};
pub use i18n::{Lang, Msg, tr, tr_key};
pub use icons::{Icon, IconKind};
pub use shell::{AppShell, NAV_ITEMS};
pub use theme::{
    ChironTheme, ThemeMode, ThemeName, chiron_dark, chiron_light, compat_theme, theme_for,
};

/// 初始化 chiron-ui。
///
/// 注册应用壳的全局快捷键（`Ctrl+K` / `Ctrl+Shift+P` 打开命令面板）。
/// `AppShell` 首次渲染时也会幂等注册，未显式调用本函数的旧调用方仍可使用快捷键。
///
/// 约定：调用方在 `gpui_kit::init(cx)` 之后调用本函数。
pub fn init(cx: &mut gpui_kit::App) {
    shell::install_bindings(cx);
}
