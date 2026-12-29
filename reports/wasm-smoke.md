# chiron-web wasm 浏览器 smoke 报告

- 日期：2026-12-30（Asia/Shanghai）；原始 CDP 时间戳为 UTC 2026-12-29T18:28Z。
- 基线：分支 `gpui-kit`，HEAD `905464d`（开始时工作区干净）。本次只改了
  `rust/crates/chiron-web/{scripts/build-wasm.ps1,web/index.html,src/lib.rs}`，新增 `reports/wasm-smoke*`。
- **结论：通过（自动化运行时 smoke，不是人工交互验收）**。Chrome 153 与 Edge 159 的 headless 模式
  都真实加载了 wasm、由 `gpui_platform_web` 创建 canvas、经 **WebGPU** 初始化并画出 `chiron-ui` 的
  `AppShell`。无脚本异常/panic、无 http 404、无图形失败提示。

## 环境

- Windows；`rustc 1.100.1` / `cargo 1.100.1`；已装 `wasm32-unknown-unknown`；`wasm-bindgen 0.2.130`。
- 静态服务器：Python 3.14.4；浏览器驱动：Node 25.2.1（原生 WebSocket + 手写 CDP，无 npm 依赖）。
- 浏览器探测：Chrome **153.0.8010.53**（`%LOCALAPPDATA%\Google\Chrome\Application\chrome.exe`）、
  Edge **159.0.4402.78**（`C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe`）；
  Playwright 缓存的 Chromium 159.0.8154.6 / headless shell 也在（未使用）；**未找到 Firefox**。
- 图形环境：headless 下 `navigator.gpu.requestAdapter()` 返回 NVIDIA adapter（vendor `nvidia`，
  architecture `blackwell`）；WebGL2 可用（ANGLE，`NVIDIA GeForce RTX 5070 Ti Laptop GPU ... D3D11`）。
  因此本次**不存在“环境无 GPU 导致图形失败”**的情况。

## 实际命令

```powershell
# 仓库根；dev profile 便于快速 smoke（release 未构建，见“未验证”）
powershell -NoProfile -ExecutionPolicy Bypass -File rust/crates/chiron-web/scripts/build-wasm.ps1 -BuildProfile dev
wasm-bindgen --version   # wasm-bindgen 0.2.130
```

- 静态服务器：临时 Python 脚本用 `ThreadingHTTPServer` + `SimpleHTTPRequestHandler(directory=dist)`，
  **仅绑定 `127.0.0.1` 的临时端口 53451**；`.wasm` → `application/wasm`，`.js` → `text/javascript`，
  `Cache-Control: no-store`，并记录访问日志。`GET /`、`HEAD /chiron_web.js`、
  `HEAD /chiron_web_bg.wasm` 均为 200 且长度正确；探测不存在的路径得到 404。
- 浏览器：以 `--headless --remote-debugging-port=<临时端口> --user-data-dir=<临时目录>
  --window-size=1440,900 --force-device-scale-factor=1 --hide-scrollbars ... about:blank` 启动
  Chrome/Edge（完整命令行见 JSON 的 `browserCommand`）。CDP 连接初始空白页，启用
  `Runtime/Log/Network/Page`，注入 `Page.addScriptToEvaluateOnNewDocument` 钩子收集
  `window.error` / `unhandledrejection` / console，再 `Page.navigate` 到 `http://127.0.0.1:53451/`；
  等待 canvas 或平台失败 `<p>` 出现后再等 4.5s 截图（`Page.captureScreenshot`）。
- CDP 临时脚本未入库；全量 console/log/异常/网络事件保存在同目录的 `wasm-smoke*.json`。

## dist 产物（dev，未优化）

| 文件 | 字节 | MiB | SHA-256 |
| --- | ---: | ---: | --- |
| `chiron_web_bg.wasm` | 156,838,459 | 149.573 | `82283e5721c3d4c82c8a06e86ae9fe0c735879215894ffcde87a7e77fbdeb78e` |
| `chiron_web.js` | 187,481 | 0.179 | `32c8dcef437cc73c9c8ea407e2988c19c2c1ecf88311e449b69562ec02bbaf8b` |
| `index.html` | 3,988 | 0.004 | `eb72efda4a15c7eee3d585c1b61d65d7f42b27e843a1cd1690e0994537a757c8` |
| **合计** | **157,029,928** | **149.755** | |

`dist/` 被根 `.gitignore` 忽略（本次核对为第 201 行），未加入版本库。dev 包体很大，不代表 release 体积。

## 实际看到的状态

| 检查项 | Chrome 153 headless | Edge 159 headless |
| --- | --- | --- |
| URL / 页面标题 | `http://127.0.0.1:53451/` / **Chiron Web** | 同左 / **Chiron Web** |
| `document.readyState` | `complete` | `complete` |
| wasm 启动日志（console） | `[chiron-web] Chiron: wasm 入口启动，准备加载 Chiron AppShell` | 同左 |
| 图形初始化证据 | `Browser graphics initialized successfully with BrowserWebGpu`；另有 `selected=BrowserWebGpu` | 同左 |
| canvas | **1 个**，无 id/class，父节点 `BODY`，内联样式来自平台；`1418×802` 与视口一致 | **1 个**，父节点 `BODY`；`1410×805` 与视口一致 |
| 加载状态 `#chiron-status` | `data-state=loaded`，文本 `...wasm loaded; initializing browser graphics…`；canvas 出现后 `hidden=true`、`display:none` | 同左 |
| 图形失败提示 | `body > p` 数量 0；无 `Failed to initialize browser graphics` 日志 | 同左 |
| 脚本层错误 | 0 exception、0 `window.error`、0 `unhandledrejection`、0 `console.error` | 同左 |
| 网络 | 3 个请求全部 200：`/`、`chiron_web.js`（`text/javascript`）、`chiron_web_bg.wasm`（`application/wasm`）；**无 404**、无 loadingFailed | 同左 |
| 截图 / 原始证据 | `wasm-smoke.png` / `wasm-smoke.json` | `wasm-smoke-edge.png` / `wasm-smoke-edge.json` |

**AppShell 是否渲染**：是（依据自动化截图 + agent 目视检查）。截图可见：顶栏左侧 `Chiron`，右侧
`命令面板 Ctrl+K`、`Chiron Dark`、`zh-CN`（高亮）、`en-US`、`ar`；左侧栏 16 项导航（首页选中、
对话、工作台、知识库、记忆、技能、代理、插件、市场、媒体、通知、计费、模型、个人资料、设置、管理）；
主区标题 `首页`、`工作区概览` 与 `对话`/`工作台`/`设置` 三张卡片；底栏左侧 `首页`、右侧
`Chiron Dark  zh-CN`。页面静态 HTML 不含 canvas，canvas 是运行时由平台创建并追加的。

注意：AppShell 画在 canvas 上，隐藏状态条后 DOM `body.innerText` 为空，CDP 无障碍树只剩
`RootWebArea "Chiron Web"`。因此“渲染出 AppShell”的证据是截图像素与目视检查，**不是 DOM 文本或
可访问性树断言**。

## 发现并修复的问题

1. **构建脚本在 Windows PowerShell 5.1 下解析失败**（阻断 dist 生成）。原脚本是无 BOM 的 UTF-8，
   含中文注释/字符串；5.1 按 ANSI 代码页读入导致引号被吞，报 `字符串缺少终止符`（line 77）与
   `Missing closing '}'`（line 62），根本到不了 cargo。仓库 `scripts/check_source_encoding.py`
   明确禁止 BOM，因此**没有加 BOM**，而是把脚本重写为纯 ASCII（注释/日志/异常文案改为英文，
   变量、路径与构建行为不变）。复核：字节数 4,792、非 ASCII 字节 0、解析错误 0，dev 构建成功。
2. **加载提示永久遮挡 AppShell 底栏**。修复前 `#chiron-status` 一直可见（rect `x=12,y=765,345×25`），
   压在底栏“首页”上（见 `wasm-smoke-before-fix.png`）。现在 wasm 加载完成后用 `MutationObserver`
   监听 `body > canvas` 出现，随后 `status.hidden = true` 并断开观察；平台失败时追加的 `body > p`
   CSS 未改，仍会显示。修复后 `hidden=true`、`display:none`、rect 为 0，截图底栏完整。
3. **`/favicon.ico` 404 与 console 错误**。修复前 Chrome 请求 `/favicon.ico` 得到 404，并产生
   `Log.entryAdded: error ... 404`。HTML 加入 `<link rel="icon" href="data:," />` 后，该请求与
   404/错误消失，网络只剩 3 个 200。
4. 配套在 `src/lib.rs` 新增静态守卫测试 `page_hides_loading_notice_after_platform_canvas_appears`。
   首次运行时它触发了既有测试 `!PAGE.contains("<canvas")`（我新加的注释里写了 `<canvas` 字样）；
   改写注释后通过。

## 校验结果

- `cargo fmt --package chiron-web -- --check`：通过。
- `cargo test -p chiron-web -p chiron-ui`：`chiron-ui` 48 passed；修复注释后
  `cargo test -p chiron-web` **6 passed, 0 failed**。
- `cargo check -p chiron-web --target wasm32-unknown-unknown`：通过（44.98s）。
- `cargo clippy -p chiron-web --target wasm32-unknown-unknown -- -D warnings`：通过（12.89s）。
- `cargo clippy -p chiron-web --all-targets -- -D warnings`：通过（22.73s）。
- 未改 `chiron-ui/src/**`；未改其他 crate、根 Cargo.toml、docs；未 commit / checkout / stash。

## 未验证部分与风险

- **仅构建了 dev**。`-BuildProfile release` 未实际执行；release wasm 体积、加载时间、性能均未测。
  dev wasm 149.6 MiB 不是可发布体积，下一步应构建 release 并复跑本 smoke。
- **仅 Chrome/Edge（Chromium）headless**。Firefox 未安装；Safari/WebKit、macOS/Linux 未测。
- **仅验证了 WebGPU 成功路径**。本机 WebGPU/WebGL2 都可用，WebGL2 回退与“图形不可用”失败 `<p>` 的
  实际显示这次没有被触发（代码路径存在，但未做运行时验证）。
- 仅自动化首屏截图 + 目视检查；**未做真实桌面浏览器人工验收**，未测点击、键盘、命令面板、语言/RTL
  切换、IME、窗口缩放/DPR>1、长时间运行与内存。
- **残留 console 警告（不影响本次首屏）**：5 条 `failed to load font`（`DejaVu Sans Mono`、
  `gpui-kit-font-that-is-not-installed`、`Noto Sans Mono`、`Liberation Mono`、`Ubuntu Mono`）来自
  `gpui-component 1.2.0` 的默认 mono 字体探测（web 无系统字体，回退 `.SystemUIFont`）；另有 49 条
  `cosmic_text` 的 `[Han]` debug fallback 行。中文字符在截图中显示正常（CanvasFontFallback::EmojiAndCjk），
  但 web 端**没有内嵌等宽字体**，代码/终端等 mono 文本的观感未达到 PRD 预期，建议后续补字体。
- 1 条 Chromium 自身 Log 警告：`powerPreference option is currently ignored ... on Windows`（无害）。
- 无头环境 `--window-size=1440,900` 实际视口为 1418×802（Chrome）/1410×805（Edge），canvas 均精确铺满
  视口，无裁切；与桌面真实窗口尺寸行为仍可能不同。

## 证据文件

- `reports/wasm-smoke.md`（本报告）
- `reports/wasm-smoke.png`（Chrome 153，修复后）、`reports/wasm-smoke-edge.png`（Edge 159，修复后）
- `reports/wasm-smoke-before-fix.png`（修复前，状态条遮挡底栏）
- `reports/wasm-smoke.json`、`reports/wasm-smoke-edge.json`（CDP 原始事件与检查值）

清理状态：静态服务器与浏览器进程均已关闭；仅保留上述报告/截图与已被忽略的 `dist/`、`target/` 构建产物。
