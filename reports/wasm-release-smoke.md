# chiron-web release wasm 构建与浏览器 smoke 报告

- 日期：2026-12-30（Asia/Shanghai）；原始 CDP 时间戳为 UTC 2026-12-29T19:42Z。
- 基线：分支 `gpui-kit`，HEAD `8139860` 加工作区当前未提交改动。本次只修改了
  `rust/crates/chiron-web/scripts/build-wasm.ps1`、`rust/crates/chiron-web/src/lib.rs`，
  并新增 `reports/wasm-release-*`；未改其他 crate、根 `Cargo.toml`、docs、`.gitignore`；未 commit/stash。
- **结论：通过（自动化运行时 smoke，不是人工交互验收）**。真实 release 构建成功；
  Chrome 153 与 Edge 159 的 headless 模式都真实加载了 18.716 MiB 的 release wasm、
  由平台创建 canvas、经 **WebGPU**（`BrowserWebGpu`）初始化并渲染出 `chiron-ui` 的 `AppShell`。
  无脚本异常/panic、无 http 404、无图形失败提示；截图与上一轮 dev 最终截图逐字节相同。
- 本轮发现并修复了 1 个 **release-only 构建脚本缺陷**（首次 release 构建 3.15s 失败），修复后
  完整构建成功。未发现 release-only 运行时问题。

## 环境

- Windows；`rustc 1.100.1 (20ddd0171 2026-11-25)` / `cargo 1.100.1 (3acc79c0b 2026-11-05)`；
  已装 `wasm32-unknown-unknown`；`wasm-bindgen 0.2.130`。
- 静态服务器：Python 3.14.4；浏览器驱动：Node v25.2.1（原生 WebSocket + 手写 CDP，无 npm 依赖）。
- 浏览器：Chrome **153.0.8010.53**（`%LOCALAPPDATA%\Google\Chrome\Application\chrome.exe`）、
  Edge **159.0.4402.78**（`C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe`）。
- 图形环境：headless 下 `navigator.gpu.requestAdapter()` 返回 NVIDIA adapter（vendor `nvidia`，
  architecture `blackwell`，RTX 5070 Ti Laptop GPU）；WebGL2 可用（ANGLE，D3D11）。
- 构建 profile：根 `rust/Cargo.toml` 没有任何 `[profile.*]` 覆盖，release 走 Cargo/rustc 默认配置
  （opt-level 3、LTO 关闭、codegen-units 16、无额外 strip）；构建脚本不运行 `wasm-opt`。
  **未为减小体积改动任何范围外配置。**

## 构建命令、耗时与资源

```powershell
# 仓库根；Windows PowerShell 5.1；脚本默认参数即 release，这里显式传入
powershell -NoProfile -ExecutionPolicy Bypass -File rust/crates/chiron-web/scripts/build-wasm.ps1 -BuildProfile release
```

- **第 1 次执行（修复前，release-only 失败）**：3.15s、exit 1，未进入编译。错误要点
  （完整原始日志含 Windows PowerShell 5.1 本地化错误记录，保存在
  `reports/wasm-release-build-first-attempt-failed.txt`）：

  ```
  [chiron-web] cargo build -p chiron-web --target wasm32-unknown-unknown (release)
  error: unexpected argument '-' found
  Usage: cargo.exe build [OPTIONS]

  For more information, try '--help'.
  cargo build failed (exit code 1)
  At D:\desket\compare\chiron\rust\crates\chiron-web\scripts\build-wasm.ps1:77 char:5
  ```

- **第 2 次执行（修复后，成功）**：脚本墙钟 **658.02s（10m58.02s）**，exit 0；
  cargo 输出 `Finished release profile [optimized] target(s) in 10m 42s`；随后 wasm-bindgen
  生成 dist、复制 `index.html`。成功日志保存在 `reports/wasm-release-build.txt`。
  日志内 386 条 `Compiling`，0 条 `Blocking waiting`（无构建锁等待），无 rustc warning/error。
- **资源占用（编译期间一次采样）**：单个 rustc 进程工作集约 695 MiB（当时正在编译大依赖），
  cargo 约 140 MiB；系统剩余物理内存约 10.1 GiB / 32 GiB；D 盘剩余约 173.5 GiB。
  无 OOM、无崩溃、无重试。
- 上一轮 dev 构建日志显示 cargo 用时 1m00s（当时有 file lock 等待，且是 dev profile），
  不能与本次 release 冷编译（全部 386 个单元）直接对比；release 增量构建耗时未测。

## Release dist 产物（`rust/crates/chiron-web/dist/`，已 gitignore）

| 文件 | 字节 | MiB | SHA-256 |
| --- | ---: | ---: | --- |
| `chiron_web_bg.wasm` | 19,625,442 | 18.7163 | `13624f96fc1c3e932eb480e1235d487b79f7e7531efb14c5d22f31bc68480aa5` |
| `chiron_web.js` | 171,700 | 0.1637 | `444beb16d30a2712b98e5d2c210fbd4049140688a11a015899da174f61c09d69` |
| `index.html` | 3,988 | 0.0038 | `eb72efda4a15c7eee3d585c1b61d65d7f42b27e843a1cd1690e0994537a757c8` |
| **合计** | **19,801,130** | **18.8838** | |

- cargo 直接产物 `rust/target/wasm32-unknown-unknown/release/chiron_web.wasm` 为 21,898,034 字节；
  经 `wasm-bindgen --target web --no-typescript` 后 dist 中 wasm 为 19,625,442 字节。
- 仅供参考（实际服务器未启用压缩，smoke 走原始字节）：Python `gzip.compress(..., 6, mtime=0)`
  得到 wasm **5,756,245 字节（5.4896 MiB）**。
- CDP 观测到的实际传输字节（`encodedDataLength`，含响应头）：html 4,215、js 171,935、
  wasm 19,625,665。

### 与 dev（上一轮报告）对比

| 指标 | dev | release | 变化 |
| --- | ---: | ---: | --- |
| wasm 字节 / MiB | 156,838,459 / 149.573 | 19,625,442 / 18.716 | **−137,213,017 字节（−87.487%，约 7.99× 更小）** |
| js 字节 / MiB | 187,481 / 0.179 | 171,700 / 0.164 | −15,781 字节（−8.417%） |
| html 字节 | 3,988 | 3,988 | 0（SHA-256 相同） |
| 合计字节 / MiB | 157,029,928 / 149.755 | 19,801,130 / 18.884 | −137,228,798 字节（−87.39%） |
| Chrome：boot 日志出现（相对导航） | 5,475 ms | 942 ms | — |
| Chrome：图形成功日志（相对导航） | 6,751 ms | 2,889 ms | 约 2.3× 更早 |
| Chrome：smoke settle 总时长 | 10,348 ms | 5,843 ms | 含固定 4.5s 观察等待，受轮询粒度影响 |
| Edge：boot 日志出现（相对导航） | 6,566 ms | 970 ms | — |
| Edge：图形成功日志（相对导航） | 7,800 ms | 3,096 ms | — |
| Edge：smoke settle 总时长 | 11,491 ms | 10,436 ms | 同上 |

- 时间数据来自各次 smoke 的 CDP JSON（`timeline` 与 `consoleEvents[].at`）；为 headless 本机 loopback
  的墙钟值，含 400ms 轮询粒度，**不是性能基准**。
- 同一浏览器的 release 截图与 dev 最终截图的 SHA-256 **完全相同**（见下），说明 UI 像素级一致。

## 浏览器 smoke 的设置

- 复用并复制了上一轮临时目录中的两个无依赖脚本到 `%TEMP%\chiron-wasm-smoke\release-run\`
  （未入库）：`serve.py`（Python `ThreadingHTTPServer`，仅绑定 `127.0.0.1` 的临时端口）与
  `smoke.mjs`（Node 原生 WebSocket 手写 CDP）。本轮服务器端口 **36705**。
- 静态服务器对 dist 提供 `.wasm → application/wasm`、`.js → text/javascript; charset=utf-8`、
  全部响应 `Cache-Control: no-store`。`curl.exe -I` 直接校验：
  `/` → 200、3988、`text/html; charset=utf-8`；`/chiron_web.js` → 200、171700、`text/javascript`；
  `/chiron_web_bg.wasm` → 200、19625442、`application/wasm`；
  故意请求 `/does-not-exist` → 404（仅探测服务器，不属于浏览器请求）。访问日志确认每个浏览器
  只发起 `GET /`、`GET /chiron_web.js`、`GET /chiron_web_bg.wasm` 三个请求，全部 200。
- 浏览器以 `--headless --remote-debugging-port=<临时端口> --user-data-dir=<临时目录>
  --window-size=1440,900 --force-device-scale-factor=1 --hide-scrollbars
  --disable-extensions --disable-background-networking --disable-component-update
  --disable-default-apps --disable-sync --metrics-recording-only --no-first-run
  --no-default-browser-check --mute-audio
  --disable-features=Translate,OptimizationHints,MediaRouter about:blank` 启动
  （Chrome CDP 端口 48874，Edge 端口 32558；完整命令见 JSON 的 `browserCommand`）。
- CDP 连接初始空白页，启用 `Runtime/Log/Network/Page`（及可选 `Accessibility`），注入
  `Page.addScriptToEvaluateOnNewDocument` 钩子收集 `window.error`、`unhandledrejection`、console，
  再 `Page.navigate` 到 `http://127.0.0.1:36705/`；轮询直到 `canvas`、图形失败 `<p>` 或 wasm
  加载错误出现，canvas 出现后再等 4.5s 截图（`Page.captureScreenshot`），随后额外探测
  `WebGL2/WebGL1/WebGPU` 能力与 AX 树，最后再取一次页面状态（与首次探测完全一致）。
- 命令：
  `node smoke.mjs <Chrome/Edge 路径> http://127.0.0.1:36705/ reports/wasm-release-smoke[-edge].png reports/wasm-release-smoke[-edge].json <label>`。

## 实际运行时结果

| 检查项 | Chrome 153 headless | Edge 159 headless |
| --- | --- | --- |
| URL / 页面标题 | `http://127.0.0.1:36705/` / **Chiron Web** | 同左 / **Chiron Web** |
| `document.readyState` | `complete` | `complete` |
| UA | `HeadlessChrome/153.0.0.0` | `HeadlessChrome/159.0.0.0 … Edg/159.0.0.0` |
| 视口 / DPR | 1418×802 / 1 | 1410×805 / 1 |
| wasm 启动日志 | `[INFO] chiron_web: [chiron-web] Chiron: wasm 入口启动，准备加载 Chiron AppShell` | 同左 |
| 图形初始化日志 | `requested=WebGpu, selected=BrowserWebGpu`；`Browser graphics initialized successfully with BrowserWebGpu` | 同左 |
| 图形能力探测 | `webgpu=true`（NVIDIA、blackwell）、`webgl2=true`、`webgl1=true`；WebGL2 renderer 为 ANGLE NVIDIA RTX 5070 Ti Laptop GPU (D3D11) | 同左 |
| canvas | **1 个**，无 id/class，父节点 `BODY`，`1418×802` 精确铺满视口，内联 `display: block` | **1 个**，父节点 `BODY`，`1410×805` 精确铺满视口 |
| 状态元素 `#chiron-status` | `data-state=loaded`；canvas 出现后 `hidden=true`、`display:none`、rect 为 0 | 同左 |
| 图形失败提示 `body > p` | 0 个；无 `Failed to initialize browser graphics` 日志 | 同左 |
| 脚本层错误 | 0 exception、0 `window.error`、0 `unhandledrejection`、0 `console.error` | 同左 |
| console 事件数 | 8：3 info + 5 warning（仅 5 个 mono 字体族缺失探测，见下） | 8：同样 3 info + 5 warning |
| Chromium `Log.entryAdded` | 1 条 warning：`powerPreference option is currently ignored … on Windows`（无害） | 同左 |
| 网络 | 3 个请求全部 200：`/`（`text/html`，4215）、`chiron_web.js`（`text/javascript`，171935）、`chiron_web_bg.wasm`（`application/wasm`，19625665）；无 loadingFailed、无 404 | 同左（逐项字节数相同） |
| AX 树 | 仅 `RootWebArea "Chiron Web"`（AppShell 画在 canvas 上，DOM 无文本） | 同左 |
| 浏览器退出 | `browserExitCode=0`，`browserClosedByUs=true` | 同左 |
| 截图 | `reports/wasm-release-smoke.png`，30,486 B，SHA-256 `88617487999f1a278bfd8cd7b33bd709042aa6eee7c3d4bd79ded62e8f9f40b2` | `reports/wasm-release-smoke-edge.png`，30,491 B，SHA-256 `e44c82ef0493a0a7277b6197eae5ebd3c6d9ff954a3cfd89b8cdeab5cc4984d1` |
| 原始 JSON | `reports/wasm-release-smoke.json` | `reports/wasm-release-smoke-edge.json` |

- 与上一轮 dev 最终截图对比：Chrome 截图 SHA-256 与 `reports/wasm-smoke.png` **完全相同**
  （`886174…`），Edge 截图与 `reports/wasm-smoke-edge.png` **完全相同**（`e44c82…`）。
- **AppShell 渲染证据**：自动截图 + agent 目视检查。截图可见顶栏 `Chiron`、`命令面板 Ctrl+K`、
  `Chiron Dark`、`zh-CN`（高亮）、`en-US`、`ar`；左侧栏 16 项导航（首页选中、对话、工作台、
  知识库、记忆、技能、代理、插件、市场、媒体、通知、计费、模型、个人资料、设置、管理）；
  主区 `首页`、`工作区概览` 与 `对话`/`工作台`/`设置` 三张卡片；底栏左侧 `首页`、右侧
  `Chiron Dark  zh-CN`。截图像素与 dev 完全一致。
- 注意：AppShell 画在 canvas 上，隐藏状态条后 `body.innerText` 为空，AX 树只有 `RootWebArea`；
  “渲染出 AppShell”的依据是截图像素/哈希与目视检查，**不是 DOM 文本或可访问性断言**。
- 时间线（相对 `navigateRequestedAt`）：Chrome `documentComplete` 151ms、boot 日志 942ms、
  图形成功 2,889ms、settle 5,843ms；Edge `documentComplete` 254ms、boot 970ms、图形成功 3,096ms、
  settle 10,436ms。settle 包含检测到 canvas 后的固定 4.5s 观察等待。
- 残留 console warning：5 条 `failed to load font`（`DejaVu Sans Mono`、
  `gpui-kit-font-that-is-not-installed`、`Noto Sans Mono`、`Liberation Mono`、`Ubuntu Mono`），
  来自既有 mono 字体探测，与上一轮 dev 相同，web 端未内嵌等宽字体。
  dev 中 49 条 `cosmic_text` `[Han]` debug fallback 行在 release 的 console 中为 0 条
  （推测 release 构建的日志级别过滤掉了 debug 行），不是错误，中文显示正常。

## 发现并修复的问题

### 1. Release-only：构建脚本把 `--release` 拆成单字符参数（阻断 release 构建）

- **现象**：`-BuildProfile release` 在 Windows PowerShell 5.1 下执行到 cargo 即失败：
  `error: unexpected argument '-' found`，脚本抛出 `cargo build failed (exit code 1)`，3.15s 退出，
  未生成任何 release 产物。上一轮只跑过 dev，而 dev 路径恰好掩盖了该问题。
- **根因**：脚本第 61 行原为
  `$ProfileArgs = if ($BuildProfile -eq 'release') { @('--release') } else { @() }`。
  PowerShell 的 `if` 表达式会把单元素数组“展开”为标量输出，因此 release 时 `$ProfileArgs`
  实际是 `System.String` 而不是数组；Windows PowerShell 5.1 下 `@ProfileArgs` 对字符串做 splat
  会按字符拆分，实测 cargo 收到的参数为 `['-', '-', 'r', 'e', 'l', 'e', 'a', 's', 'e']`。
  dev 时 `@()` 输出为空（`$null`），splat 不产生任何参数，所以 dev 一直能构建。
- **修复**（`rust/crates/chiron-web/scripts/build-wasm.ps1`）：声明为强类型数组
  `[string[]]$ProfileArgs = …`，保证 release 时仍是单元素字符串数组；dev/release 的公开参数与
  构建步骤不变。修复后用同一 Python 参数打印脚本验证：dev 不传 profile 参数；
  release 只传一个 `--release`，随后真实 release 构建成功。
- **回归测试**：`rust/crates/chiron-web/src/lib.rs` 新增
  `build_script_keeps_release_flag_as_an_array`，断言脚本包含 `[string[]]$ProfileArgs`。
- **范围**：只改上述两个文件；未修改其他 crate、根 `Cargo.toml`、docs、`.gitignore`；
  未修改构建/测试脚本的公开接口。

### 2. Release 运行时问题

未发现。release 包与 dev 包在同一 Chrome/Edge headless 流程下行为一致（除加载更快、日志更少），
首屏渲染像素完全一致，无异常/panic/404/图形失败。

## 校验结果（均在 `rust/` 目录执行，退出码均为 0）

| 命令 | 结果 | 墙钟 |
| --- | --- | ---: |
| `cargo test -p chiron-web` | **7 passed, 0 failed**（含新增回归测试） | 45.43s |
| `cargo clippy -p chiron-web --all-targets -- -D warnings` | 通过，0 warning | 8.95s |
| `cargo check -p chiron-web --target wasm32-unknown-unknown` | 通过 | 11.27s |
| `cargo fmt -p chiron-web -- --check` | 通过 | 0.88s |

未运行全 workspace fmt/test。

## 未验证部分与风险

- **包体仍偏大**：release wasm 18.716 MiB 原始 / 5.49 MiB gzip，远大于普通网页资源。
  本轮未启用 `wasm-opt`、LTO、strip 或 `[profile.release]` 优化（这些不在允许修改范围内，
  根 `Cargo.toml` 也没有 profile 配置）。建议后续单独立项做体积优化并复测加载耗时。
- **仅本机 loopback 静态服务器**：未测真实网络/CDN、HTTP 压缩、缓存策略、Service Worker、
  跨源隔离（web-threads 固定关闭）。传输耗时数字不代表线上体验。
- **仅 Chromium（Chrome 153 / Edge 159）headless + 有 GPU**：Firefox/WebKit/Safari、macOS/Linux、
  移动端、无 GPU/软件渲染环境均未测；未做真实桌面窗口人工验收。
- **仅验证 WebGPU 成功路径**：WebGL2 回退与“图形不可用”失败 `<p>` 的运行时切换/显示
  本轮没有被触发（能力探测仅确认 WebGL2 可用，应用实际选择了 WebGPU）。
- 仅自动化首屏截图 + 目视检查；**未测**点击、键盘、命令面板、语言/RTL 切换、IME、窗口缩放、
  DPR>1、长时间运行与内存增长。release 下未观察到 `[Han]` debug fallback 行（推测日志级别过滤），
  不代表字体回退路径已被完整验证；5 条 mono 字体缺失 warning 仍存在。
- 只测了一次完整冷 release 构建耗时；增量 release、不同机器/工具链版本耗时未测。
- 未验证 wasm 首次编译缓存（V8 code cache）对首屏的影响。

## 证据文件

- `reports/wasm-release-smoke.md`（本报告）
- `reports/wasm-release-smoke.json`（Chrome 153 原始 CDP：console/exception/log/network/图形探测/截图信息）
- `reports/wasm-release-smoke.png`（Chrome 153，release 构建）
- `reports/wasm-release-smoke-edge.json`、`reports/wasm-release-smoke-edge.png`（Edge 159，额外证据）
- `reports/wasm-release-build.txt`（修复后成功构建的完整原始日志，含墙钟标记）
- `reports/wasm-release-build-first-attempt-failed.txt`（修复前首次 release 构建失败的完整原始日志）
- `dist/` 与 `target/` 为已忽略的本地构建产物，未纳入版本库；CDP/服务器临时脚本未入库。

## 清理状态

- 静态服务器（pid 29420，端口 36705）已停止；端口 36705 无监听，旧端口 53451 也无监听。
- 两次 smoke 的临时浏览器用户数据目录已删除（`chiron-smoke-profile-*` 残留 0 个）；
  无遗留的 smoke Chrome/Edge/Node 进程；浏览器均以 `browserExitCode=0` 正常退出。
- 仅保留上述报告/截图/日志与已被忽略的 `dist/`、`target/` 构建产物。
