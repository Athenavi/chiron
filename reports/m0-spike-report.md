# M0 运行时 Spike 报告

日期：2026-12-15。环境：Windows amd64，rustc/cargo 1.100.1，rustfmt 1.11.0，clippy 0.1.100，
`sccache` 未安装，`cargo-nextest` 未安装。依赖：`gpui-kit 1.0.0`、`gpui-webview 1.0.0`、`wry 0.57.4`。
Spike 工程位于会话临时目录（`gpui-spike`、`gpui-wasm-spike`），未进入仓库。

## 结论摘要

- 编译与基础运行：**go**。Windows 原生可构建并启动窗口；wasm 目标（Web 版）可编译。
- WebView2：**有条件 go**。必须用独立窗口或 Popup；Windows 上 WebView2 会覆盖其边界内的 GPUI 内容，
  不支持 GPUI overlay 绘制在页面之上。
- 富媒体：**混合策略**。Markdown、代码编辑、表格有原生示例；Mermaid/KaTeX/ECharts/3D 需 WebView2 或自研。
- Windows 平台能力（托盘/全局快捷键/单实例/系统通知）：gpui-kit 不内置，需接独立 crate，尚未集成验证。
- 仍未自动验证：中文 IME、RTL 视觉、托盘/快捷键/通知、WebView2 运行时加载与 CDP、wasm 运行与打包。

## 逐项结果

| Spike | 证据 | 结论 |
| --- | --- | --- |
| 基础窗口运行 | `gpui-spike.exe` 启动后存活 6 秒，日志输出 `Clicked!`，随后已终止 | 窗口创建路径可运行 |
| 编译工期 | 冷 `cargo check` 2m48s；含 WebView 依赖的增量 `cargo build` 2m27s（debug exe 61,634,560 字节）；独立 target 的 wasm check 2m25s | Windows runner 可用；冷构建需缓存/CI 预算 |
| Windows 平台能力 | 源码检索 gpui-kit/base/component 无 tray、global-hotkey、single-instance、系统 notification API（仅 dock 内部事件） | 需 `tray-icon`、`global-hotkey`、`single-instance`、`notify-rust` 或 Windows toast，加 `windows` crate |
| 文本输入 | gpui-base input 实现 `ime_marked_range` 与 IME underline 分割；组件按 `LayoutDirection::global`/`is_rtl` 处理 RTL | IME 与 RTL 有基础设施；需人工运行 `examples/input` 验证中文/阿拉伯语、选择、撤销 |
| 富媒体 | gpui-kit examples：`markdown`、`markdown_table`、`stream-markdown`、`editor`、`syntect`、`html`、`webview`、`speech`、`system_monitor`、`table_in_scrollable` 等 | 原生覆盖 Markdown/编辑器/表格；无 Mermaid/KaTeX/ECharts/Three.js 组件 |
| WebView2 | `gpui-webview 1.0.0` + `wry 0.57.4` 在 Windows MSVC 编译通过（含依赖 3m20s）；README 明确 Windows 上 WebView 覆盖 overlay | 仅在独立窗口/Popup 使用；API：`WebView::build(wry::WebViewBuilder::new(), window, cx)`；`inspector` feature 可开 devtools |
| wasm / Web 版 | 安装 `wasm32-unknown-unknown`；`gpui-kit` 关闭默认 features、启用 `gpui-pre/component/assets`；`cargo check --target wasm32-unknown-unknown` 通过（2m25s，含 `gpui_platform_web 0.3.0`、`gpui_renderer_wgpu`、`web-sys`） | 可编译；未启用 `web-threads`（stable 可用，启用需 nightly + build-std）；未验证运行与打包 |

## 关键事实

1. `gpui-kit` 默认 features 为 `gpui-pre, component, assets, x11, web-threads`。wasm 编译必须关闭默认 features，
   不要启用 `web-threads`（其注释说明需要 nightly + build-std + atomics）。
2. `gpui-webview` README 的平台表：macOS 可通过 GPUI Fast composition 让 GPUI overlay 在页面上方；
   Windows 为 WebView2，标注 “Not yet; the WebView covers overlays”；Linux 需 X11/XWayland，不支持 Wayland。
3. 本仓库的 5 个运行时验证项中，真正需要人工或 `gpui-kit` user driver 的项是：托盘/全局快捷键/单实例/
   系统通知、中文 IME 与 RTL 交互、WebView2 实际页面加载与 OAuth 流程、wasm 构建产物运行。

## 后续动作

- 手动或 driver 验收：`examples/input`（IME/RTL/选择/撤销）、托盘与全局快捷键集成、
  WebView2 独立窗口加载与 CDP。
- CI：安装 `sccache` 与 `cargo-nextest`（或第一阶段用 `cargo test`），Windows runner 缓存 Cargo registry/target。
- 骨架：`rust/` workspace + `chiron-contract`（校验 `contracts/*.json`）+ `chiron-desktop` 最小窗口 +
  `chiron-web` wasm crate。
