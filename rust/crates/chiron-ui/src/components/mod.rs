//! DSH 基础组件（阶段 2：供 AppFrame / Sidebar / Chat / 各页面复用的原语）。
//!
//! 所有组件都显式接收 [`DshPalette`]（`DSH_LIGHT.palette` / `DSH_DARK.palette`）
//! 与尺寸参数，不读取 gpui-component 的 `ActiveTheme`，也不依赖隐藏的全局主题状态。
//! 因此同一页面可以混用浅色/深色片段做对比，也便于在无窗口测试中断言样式选择。
//!
//! # 复用与自建
//!
//! | 能力 | 来源 |
//! |---|---|
//! | SVG 绘制、图标着色 | `gpui_kit::component::Icon`（配合内嵌 Lucide 数据） |
//! | 输入编辑引擎 | `gpui_kit::component::input::{Input, Textarea}` 及其 State |
//! | 焦点陷阱 | `gpui_kit::component::FocusTrapElement` |
//! | 徽标/输入框外壳、按钮、菜单、模态、披露行、Tooltip、CodeBlock | 本模块用 GPUI 原生元素自建 |
//!
//! 没有复用 gpui-component 的 `Button`/`Badge`/`Menu`：它们绑定 `ActiveTheme` 与自有
//! 尺寸体系，无法在不改全局主题的前提下满足 DSH 的 H28/H36、单色反白、R6/R9 与
//! 禁用 opacity .4。这里只复用不涉及主题选择的底层能力（SVG、编辑引擎、焦点陷阱）。
//!
//! # GPUI 能力差异（明确降级）
//!
//! - **无 backdrop-filter**：菜单/模态表面使用 `bg.layer_2` 不透明底 + DSH elevation 阴影，
//!   不复刻 70%/64% 半透明菜单与毛玻璃；模态遮罩用 `mask.mask_1` 纯 alpha。
//! - **无 0.5px 精确发丝线保证**：DSH 发丝线以 `px(0.5)` 边框或 elevation 首层阴影实现；
//!   最终设备像素取后端/缩放的结果，记录在 [`crate::dsh_tokens::DSH_GPUI_GAPS`]。
//! - **无 CSS 过渡/关键帧**：hover/active/focus 即时切换；Tooltip 的淡入、菜单的
//!   enter/dismiss 动画不实现，只保留最终状态。
//! - **无 superellipse**：使用普通圆弧圆角（`DSH_RADIUS_*` 原值）。
//! - **无 `:focus-visible` 之外的浏览器焦点管理**：按钮/Tab 序由我们创建的稳定
//!   [`FocusHandle`] 与 GPUI 的键盘 click 合成提供；模态用 `FocusTrapElement` 把 Tab
//!   限制在卡片内，需要应用先调用 `gpui_kit::init(cx)`（会初始化陷阱管理器）。
//! - **Tooltip 没有独立浮层**：它是包在触发器外层的相对定位容器 + 绝对定位气泡，
//!   靠 group hover 显隐；不接管窗口级浮层，因此不会被父级 `overflow_hidden` 之外
//!   的内容遮挡，但也不做边界翻转。需要真正浮层的场景请改用 gpui-component 的
//!   Popover/Tooltip 体系。
//! - **文本输入的内部占位符/选区**由 gpui-component 的编辑引擎绘制，其颜色来自
//!   该引擎当前主题；本层能覆盖的是外壳（H32/R9/发丝线/焦点业务蓝）、输入文字颜色、
//!   字号与（通过 State）占位符文本。项目级 `ActiveTheme` 仍应由应用按 DSH 值初始化。
//!
//! # 快速用法
//!
//! ```ignore
//! use chiron_ui::components::{Button, ButtonVariant, IconButton, IconKind};
//! use chiron_ui::{DSH_LIGHT, DshPalette};
//! use gpui_kit::*;
//!
//! let palette = DSH_LIGHT.palette;
//! Button::primary("send", palette)
//!     .label("Send")
//!     .on_click(cx.listener(|this, _, _, cx| { /* ... */ cx.notify(); }));
//! IconButton::new("settings", palette, IconKind::Settings, "Settings");
//! ```

pub mod badge;
pub mod button;
pub mod code_block;
pub mod disclosure;
pub mod input;
pub mod menu;
pub mod modal;
pub mod tooltip;

pub use badge::{Badge, BadgeStyle, BadgeTone, Pill, PillStyle, badge_style, pill_style};
pub use button::{Button, ButtonSize, ButtonStyle, ButtonVariant, IconButton, button_style};
pub use code_block::{CODE_BLOCK_DEFAULT_MAX_HEIGHT, CodeBlock, CodeBlockStyle, code_block_style};
pub use disclosure::{
    DisclosureRow, DisclosureRowStyle, disclosure_row_chevron, disclosure_row_style,
};
pub use input::{
    Composer, ComposerStyle, InputField, InputShell, InputShellStyle, TextareaField,
    composer_style, input_shell_style,
};
pub use menu::{
    Menu, MenuItem, MenuItemStyle, MenuLabel, MenuSeparator, MenuStyle, menu_item_style, menu_style,
};
pub use modal::{Modal, ModalStyle, modal_style};
pub use tooltip::{Tooltip, TooltipStyle, tooltip_style};

use crate::dsh_theme::DshPalette;
use crate::dsh_tokens::{DSH_FOCUS_RING_WIDTH, DshElevationKind, DshShadowLayer, DshTypeStyle};
use gpui_kit::{App, BoxShadow, ElementId, FocusHandle, FontWeight, Hsla, Window, point, px};

/// 把 DSH 的 `#RRGGBB[AA]` 令牌转成 GPUI 颜色。非法值回退为透明（上游值已由
/// `dsh_theme` 的契约测试保证合法，这里只是防御性处理）。
pub(crate) fn color(hex: &str) -> Hsla {
    gpui_kit::rgba(crate::tokens::hex_to_u32(hex).unwrap_or(0)).into()
}

/// 把 DSH 的字体角色应用到 GPUI 元素：字号、行高（px）与字重。
pub(crate) fn apply_type<E: gpui_kit::Styled>(element: E, role: DshTypeStyle) -> E {
    element
        .text_size(px(role.size_px))
        .line_height(px(role.line_height_px))
        .font_weight(FontWeight(role.weight as f32))
}

/// 把一条 DSH 阴影层转换为 GPUI `BoxShadow`。
pub(crate) fn box_shadow(layer: DshShadowLayer) -> BoxShadow {
    BoxShadow {
        color: color(layer.color),
        offset: point(px(layer.offset_x), px(layer.offset_y)),
        blur_radius: px(layer.blur),
        spread_radius: px(layer.spread),
        inset: false,
    }
}

/// 不带描边的 DSH elevation 两层柔光（面板/浮层/弹窗）。
pub(crate) fn elevation_shadows(
    palette: DshPalette,
    kind: DshElevationKind,
    stroke_color: &'static str,
) -> Vec<BoxShadow> {
    palette
        .elevation_layers_with_stroke(kind, stroke_color)
        .into_iter()
        .map(box_shadow)
        .collect()
}

/// DSH 焦点环：业务蓝 2px 实心 spread 阴影（外扩，不改变布局）。
pub(crate) fn focus_ring(color: Hsla) -> BoxShadow {
    BoxShadow {
        color,
        offset: point(px(0.), px(0.)),
        blur_radius: px(0.),
        spread_radius: px(DSH_FOCUS_RING_WIDTH),
        inset: false,
    }
}

/// 为无状态原语取得跨帧稳定的 FocusHandle。
///
/// `window.use_keyed_state` 的生命周期与元素出现/消失绑定；不引入全局可变状态。
pub(crate) fn keyed_focus_handle(
    window: &mut Window,
    cx: &mut App,
    key: impl Into<ElementId>,
) -> FocusHandle {
    window
        .use_keyed_state(key, cx, |_window, cx| cx.focus_handle())
        .read(cx)
        .clone()
}

/// 生成组件内部焦点状态的唯一键，避免与元素 id 冲突。
pub(crate) fn focus_key(scope: &'static str, id: &str) -> ElementId {
    ElementId::Name(format!("__chiron_dsh_focus:{scope}:{id}").into())
}
