//! 集中管理 web 端（wasm32）入口的硬编码常量。
//!
//! 这里列出的是「同一份事实出现在多个文件里」的那些字符串：
//! `web/index.html`（页面标题、DOM 元素 id）、`scripts/build-wasm.ps1`
//! （构建输出目录名、wasm 产物文件名、页面路径）以及 Rust 侧日志前缀。
//! 修改时必须三处同步：本文件、`web/index.html`、`scripts/build-wasm.ps1`。

/// 应用名，用于日志前缀拼接。
pub const APP_NAME: &str = "Chiron";

/// 浏览器标签页标题，必须与 `web/index.html` 的 `<title>` 一致。
pub const PAGE_TITLE: &str = "Chiron · gpui-kit 1.0.0 (web)";

/// 承载 wasm 画布的容器元素 id，对应 `web/index.html` 中的 `#chiron-root`。
pub const ROOT_ELEMENT_ID: &str = "chiron-root";

/// 渲染用 canvas 元素 id，对应 `web/index.html` 中的 `#chiron-canvas`。
pub const CANVAS_ELEMENT_ID: &str = "chiron-canvas";

/// 启动状态提示元素 id，对应 `web/index.html` 中的 `#chiron-status`。
pub const STATUS_ELEMENT_ID: &str = "chiron-status";

/// 构建输出目录名（相对 crate 根目录），脚本中为 `dist`。
pub const BUILD_OUTPUT_DIR_NAME: &str = "dist";

/// wasm 产物（`.wasm` / `.js` 绑定的共同文件名主干）。
///
/// 由 crate 名 `chiron-web` 的 cdylib 产物名决定的：`-` 变成 `_`。
pub const WASM_ARTIFACT_STEM: &str = "chiron_web";

/// 页面文件相对 crate 根目录的路径。
pub const INDEX_PAGE_RELATIVE_PATH: &str = "web/index.html";

/// 构建目标三元组，不使用 `web-threads`（保持 `wasm32-unknown-unknown` + 稳定版）。
pub const WASM_TARGET: &str = "wasm32-unknown-unknown";

/// 所有 Rust 侧日志行的统一前缀。
pub const LOG_PREFIX: &str = "[chiron-web]";

/// wasm 入口启动完成后的日志内容（与 [`LOG_PREFIX`] 一起使用）。
pub const BOOT_LOG_MESSAGE: &str = "wasm 入口已启动";
