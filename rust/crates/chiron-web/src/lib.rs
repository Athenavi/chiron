//! Chiron 的 web/wasm 入口与构建骨架。
//!
//! 这个 crate 有两种用法：
//!
//! - 桌面/其他平台把它当普通库用，调用 [`boot`] 初始化 gpui-kit 的各个层；
//! - wasm32 目标下，`#[wasm_bindgen(start)]` 的 [`wasm_entry`] 会在模块实例化时
//!   自动执行，先安装 panic hook，再交给 gpui-kit。
//!
//! 所有页面标题、DOM 元素 id、构建输出目录名、日志前缀等硬编码都集中在
//! [`config`] 模块。

pub mod config;

use gpui_kit::*;

/// 初始化 gpui-kit 的各个层（base / component / assets）。
///
/// 必须在使用任何组件或打开窗口之前调用一次。桌面端与后续的 wasm 入口共用。
pub fn boot(cx: &mut App) {
    gpui_kit::init(cx);
}

/// 浏览器 (wasm32) 入口：`wasm-bindgen` 生成的 start 函数。
///
/// 目前只做两件不依赖 gpui-kit 未确认 API 的最小动作：
///
/// 1. `console_error_panic_hook::set_once()`，让 Rust panic 在浏览器控制台
///    显示可读的堆栈信息；
/// 2. 打一行统一前缀的启动日志（经 std 的 wasm sink，当前为 no-op）。
///
/// **限制 / 待接线**：gpui-kit 1.0.0 在 wasm 上的应用启动路径未在本仓库内确认
/// （`gpui_kit::application().with_assets(...).run(...)` 是桌面端用法；web 侧
/// 后端由 `gpui_kit::web`（`gpui_platform_web`）提供，是否需要单独的初始化入口
/// 还没有验证）。因此这里故意不调用 `application()` / `open_window()`：
/// 若在未验证的情况下接上，会让整个 wasm 构建失败。确定 API 后，在此处加上
/// `with_assets(...).run(|cx| { boot(cx); open_window(...) })` 即可，
/// [`boot`] 已经是为复用准备的。
///
/// 另外注意：若依赖链上的 web 后端自带 `#[wasm_bindgen(start)]`，本函数会与它
/// 产生重复 start；届时需要去掉本函数的 `start` 属性，改为在页面里显式调用
/// 导出的入口。
#[cfg(target_arch = "wasm32")]
#[wasm_bindgen::prelude::wasm_bindgen(start)]
pub fn wasm_entry() {
    console_error_panic_hook::set_once();
    // 目前只落到 std 的 wasm sink（浏览器控制台看不到）；接上 `web_sys::console`
    // 或 gpui-kit 的日志器后这行就会真正可见。
    println!(
        "{}{}: {}",
        config::LOG_PREFIX,
        config::APP_NAME,
        config::BOOT_LOG_MESSAGE
    );
}
