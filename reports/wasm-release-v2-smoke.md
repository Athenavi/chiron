# chiron-web release wasm 重建与浏览器 smoke 报告（v2）

- 日期：2026-12-30（Asia/Shanghai）；原始 CDP 时间戳为 UTC 2026-12-29T22:02Z–22:09Z。
- 基线：分支 `gpui-kit`，HEAD `9db4217`（`feat(agent): add tool approvals, cancellation, and chat tool cards`，提交时间 05:57:37 +08:00）。
- **输入状态**：任务开始时（05:58）`git status --porcelain` 为空；06:00:19（构建前）与 06:02:03（构建后）两次快照中 `chiron-client` / `chiron-ui` / `chiron-web` 的聚合 SHA-256 及 `rust/Cargo.lock` 哈希完全相同（见下文），即本轮 release 构建对应的是 **HEAD 9db4217 的已提交代码，没有额外的未提交第十轮改动**。构建与 smoke 期间工作区干净；之后（最终校验时）其他 agent 才修改了 `chiron-gateway` / `chiron-store` / `chiron-desktop`（不含 `chiron-client` / `chiron-ui` / `chiron-web`）。本任务未改任何源文件，只新增 `reports/wasm-release-v2-*` 证据；未修改其他 crate、根 `Cargo.toml`、docs、`.gitignore`；未 commit/checkout/stash；`dist/` 保持被 `.gitignore` 第 201 行忽略。
- **结论：通过（自动化运行时 smoke，不是人工交互验收）**。在最新 client/UI 代码（含 Chat 消息、流式事件归约、工具卡/审批/取消 UI）上重新完成了 release 构建与真实 Chrome/Edge headless 验证：
  - 无网关降级路径：两个浏览器都加载了 **24.067 MiB** 的 release wasm，由平台创建 canvas，经 **WebGPU（BrowserWebGpu）** 初始化并渲染 Home；同源客户端注入成功日志存在；`POST /v1/auth/session` 得到静态服务器 501 后，Chat 页显示本地化的「加载会话失败」与「重试」，无异常/404/崩溃。
  - 额外真实网关成功路径：用仓库真实 `chiron-gateway` 库（从 HEAD 9db4217 快照在临时目录构建的 harness，不改仓库）加同源反向代理，两个浏览器均得到 bootstrap 200、会话列表 200、消息列表 200，Chat 显示预置的真实会话与 user/assistant/tool 消息。
  - **未发现 release/浏览器专属的 chiron-web 问题，无需修改源码。**

## 环境与工具

- Windows；`rustc 1.100.1 (20ddd0171 2026-11-25)`、`cargo 1.100.1 (3acc79c0c 2026-11-05)`、`wasm-bindgen 0.2.130`、`wasm32-unknown-unknown`。
- 浏览器：Chrome **153.0.8010.53**（`%LOCALAPPDATA%\Google\Chrome\Application\chrome.exe`）、Edge **159.0.4402.78**（`C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe`）。
- 驱动与服务器：Node **v25.2.1** 原生 WebSocket 手写 CDP（无 npm 依赖）；Python **3.14.4** 的 `ThreadingHTTPServer`。
- 图形：两次运行日志均为 `requested=WebGpu, selected=BrowserWebGpu` + `Browser graphics initialized successfully with BrowserWebGpu`；沿用上一轮记录的本机 NVIDIA RTX 5070 Ti Laptop GPU 环境（本轮 smoke 脚本未重新做 adapter 能力探测）。

## 基线检查（构建前）

| 命令（在 `rust/` 下） | 结果 | 墙钟 |
| --- | --- | ---: |
| `cargo test -p chiron-web` | 退出 0，**10 passed, 0 failed** | 7.94s（含少量编译） |
| `cargo check -p chiron-web --target wasm32-unknown-unknown` | 退出 0 | 0.89s |

本轮没有修改源码，因此没有新增单测；原有 10 个测试全部通过。

## Release 构建

```powershell
# 仓库根；Windows PowerShell 5.1；脚本未修改
powershell -NoProfile -ExecutionPolicy Bypass -File rust/crates/chiron-web/scripts/build-wasm.ps1 -BuildProfile release
```

- **输入校验**（构建前后）：
  - `chiron-client` 17 个源文件聚合 SHA-256：`b0566c385acc17898adf408a93e9392a369b4e0ad0c4377ba44b403de510b9c5`（前后相同）
  - `chiron-ui` 7 个文件：`70d3dd25bb15265c89b666a90b9bb6e3c3bb7f12319643b0974f3fee9f854fe8`（前后相同）
  - `chiron-web` 6 个文件：`9b1feb094d6aa02d0eca758b9f2680f7d2b5edec60939bbd28a203ba165232c4`（前后相同）
  - `rust/Cargo.lock`：`0a0763b527ffe4a56869fb368510c592c7f112ca187a22b676ec4d83cd1ba8a4`（前后相同）
- **第 1 次（主构建，release 产物部分缓存）**：脚本墙钟 **69.81s**，cargo 输出 `Finished release profile [optimized] target(s) in 1m 06s`；19 条 `Compiling`、0 条 `Blocking waiting`、无 warning/error；随后 wasm-bindgen 和复制页面都完成，脚本输出 `done, output directory: ...`。
  - 说明：本轮用 `Start-Process` 记录墙钟，包装脚本未取到子进程退出码（日志中 `exit=` 为空）；成功由 cargo/wasm-bindgen 完成输出、脚本最终 `done` 行以及实际生成的 dist 证明。
- **第 2 次（同一命令立即复跑，验证退出码/可复现性）**：**exit 0**，墙钟 **4.05s**，cargo `Finished ... in 0.74s`，wasm SHA-256 与第 1 次完全相同。
- 本轮不是冷编译：rust/target 中已有上一轮 release 依赖产物，只重编了 19 个单元。上一轮报告中的冷 release 全量构建（10m58s，386 个单元）来自更早提交，不能与本轮直接对比。本轮脚本与构建配置未改，未启用 `wasm-opt`、LTO、strip 或任何 `[profile.*]` 覆盖。

### Release dist 产物（`rust/crates/chiron-web/dist/`，3 个文件）

| 文件 | 字节 | MiB | SHA-256 |
| --- | ---: | ---: | --- |
| `chiron_web_bg.wasm` | 25,236,082 | 24.0669 | `6ccfe5341e10d8054a1bae6de81706fa4b8d57788f976236092f2e8b34ad6a34` |
| `chiron_web.js` | 176,091 | 0.1679 | `737307e373dffecc1459045dec86ab74bab4c00da74aac50b32737ee8d208caa` |
| `index.html` | 3,988 | 0.0038 | `eb72efda4a15c7eee3d585c1b61d65d7f42b27e843a1cd1690e0994537a757c8` |
| **合计** | **25,416,161** | **24.2387** | |

- `index.html` 与 `rust/crates/chiron-web/web/index.html` 逐字节相同（哈希 `eb72ef…` 与上一轮相同）。
- cargo 直接产物 `rust/target/wasm32-unknown-unknown/release/chiron_web.wasm`：27,031,811 字节，SHA-256 `884dff775d23fbb2b5f8fe98d000aedb49d4c8f2f24074d55918eee54fb12bc2`；经 wasm-bindgen 后 dist wasm 为 25,236,082 字节。
- 参考压缩体积：Python `gzip.compress(wasm, 6, mtime=0)` 为 **7,049,921 字节（6.7233 MiB）**（静态服务器实际未启用压缩）。

### 与上一轮 release / dev 对比

上一轮 release（提交 `8139860` 时期）与上一轮 dev（提交 `3006894` 时期）数值取自 `reports/wasm-release-smoke.md`、`reports/web-client-injection-smoke.md`，本轮没有重建这两个旧版本：

| 指标 | 上一轮 release | 本轮 release（9db4217） | 变化 |
| --- | ---: | ---: | --- |
| wasm 字节 / MiB | 19,625,442 / 18.7163 | 25,236,082 / 24.0669 | **+5,610,640 字节（+28.589%，约 1.286×）** |
| js 字节 | 171,700 | 176,091 | +4,391（+2.557%） |
| html 字节 | 3,988 | 3,988 | 0（哈希相同） |
| 合计字节 | 19,801,130 | 25,416,161 | +5,615,031（+28.357%） |
| cargo 直接 wasm | 21,898,034 | 27,031,811 | +5,133,777（+23.444%） |
| gzip-6 wasm | 5,756,245 | 7,049,921 | +1,293,676（+22.474%） |
| 上一轮 dev wasm（旧提交） | 158,025,365（150.70 MiB） | 25,236,082（24.0669 MiB） | −132,789,283（−84.03%，约 6.26× 更小） |

- 体积增长与自上一轮 release 以来新增的 client/UI/Chat/流式/工具卡代码方向一致；仍明显小于上一轮 dev。构建脚本与压缩配置未变，本轮未做体积优化，不能把增长归因于构建选项。
- gzip 压后约 6.72 MiB 仍偏大，见“未验证与风险”。

## 浏览器 smoke 设置

### 1）无网关降级路径（必需基线）

- 复用上一轮 `serve.py`（未修改，仅服务 `dist` 的静态文件，`.wasm → application/wasm`、`.js → text/javascript`、`Cache-Control: no-store`，仅绑定 `127.0.0.1` 临时端口，本轮端口 **38485**）。不实现任何 API 路由，因此 `POST /v1/auth/session` 按 Python 默认行为返回 501。
- 浏览器以 `--headless --remote-debugging-port=<临时端口> --user-data-dir=<临时目录> --window-size=1440,900 --force-device-scale-factor=1 --hide-scrollbars --disable-extensions --disable-background-networking --disable-component-update --disable-default-apps --disable-sync --metrics-recording-only --no-first-run --no-default-browser-check --mute-audio --disable-features=Translate,OptimizationHints,MediaRouter about:blank` 启动。
- CDP 驱动基于上一轮 `web-client-injection-smoke` 的 `smoke.mjs`（临时目录副本，仅增加 `CHIRON_CHAT_WAIT_MS` 环境变量，本轮用 4000ms）：连接 page target，启用 `Page/Runtime/Log/Network`，注入 error/unhandledrejection 钩子，导航后等 canvas 出现并静置 5s 取 Home 探针/截图，随后用 CDP 鼠标点击侧栏「对话」（(70,107)），等 4s 取 Chat 探针/截图。
- 命令（仓库根）：
  ```powershell
  node smoke.mjs <chrome.exe|msedge.exe> http://127.0.0.1:38485/ <临时输出目录> <label>
  ```
- 命令墙钟：Chrome 14.05s、Edge 14.26s（含浏览器启动/退出、静置 5s + 点击后 4s）。浏览器均以 `browserExitCode=0` 正常退出、`browserClosedByUs=true`，临时 profile 已删除。

### 2）真实本地网关成功路径（额外）

- 为验证最新 Web 客户端在真实 gateway 下的 bootstrap/列表/消息成功路径，在系统临时目录 `%TEMP%\chiron-wasm-smoke\release-v2\gateway-harness` 写了一个**不入库的临时 harness**：用 `git archive HEAD` 导出 HEAD `9db4217` 的源码快照，通过 path 依赖复用真实 `chiron-gateway` / `chiron-store` 库（不是 mock 响应），以 `SqliteStore`（schema 4）+ `AppState::with_sqlite_store` 启动真实 router，`local_bootstrap=true`。启动前用 `SessionStore` 写入真实本地 owner、1 个会话「Release v2 真实网关验证」以及 3 条消息（user / assistant / tool，tool 文本为 `tool read_file completed: Cargo.toml`）。未注入 provider/agent，因此 `POST /v1/sessions/{id}/turns` 预期为 503，本轮未调用。
- 因 gateway 不提供静态文件路由，另在临时目录使用 `proxy.py`：对非 `/v1/*` 路径直接服务同一份 `dist`，对 `/v1/*`、`/healthz` 转发到 gateway（网关端口 **53186**；代理端口 **4956**）；JSON 响应带 `Content-Length`，SSE 采用 chunked 流式转发。浏览器页面 origin 就是代理 origin，所以 Web 客户端的 `location.origin` 注入与 API 请求保持同源。**真实的是网关 API；静态资源和同源入口由本地临时代理承载**。
- 直接对 gateway 校验：`GET /healthz` 200；`POST /v1/auth/session` `{"mode":"local"}` 返回 200、owner 为 `owner@chiron.local`/`role=owner`；`GET /v1/sessions` 返回 1 个会话；`GET /v1/sessions/{id}/messages` 返回 3 条（seq 1 user、2 assistant、3 tool）。
- 浏览器与 CDP 驱动同上，URL 为 `http://127.0.0.1:4956/`；命令墙钟 Chrome 13.91s、Edge 14.10s。
- 过程说明：第一次临时代理返回 HTTP/1.0 且不带 `Content-Length`，页面 UI 实际加载成功但 CDP 把 3 个 API 请求标成 `net::ERR_ABORTED`；修正临时代理为带长度/HTTP/1.1 后 Chrome、Edge 各重跑一次，最终证据（下方 JSON）均为 **0 loadingFailed**。这是临时测试代理的问题，不是应用问题，也未修改任何仓库代码。

## 实际运行结果：无网关降级路径

| 检查项 | Chrome 153 headless | Edge 159 headless |
| --- | --- | --- |
| URL / 标题 / readyState | `http://127.0.0.1:38485/` / **Chiron Web** / `complete` | 同左 / **Chiron Web** / `complete` |
| UA | `HeadlessChrome/153.0.0.0` | `HeadlessChrome/159.0.0.0 … Edg/159.0.0.0` |
| 视口 / DPR / canvas | `1418×802` / 1 / **1 个**，父 `BODY`，`1418×802` 精确铺满 | `1410×805` / 1 / **1 个**，父 `BODY`，`1410×805` 精确铺满 |
| `#chiron-status` | `data-state=loaded`；canvas 出现后 `hidden=true`、`display:none` | 同左 |
| 图形失败提示 `body > p` | 0 个；无 `Failed to initialize browser graphics` 日志 | 同左 |
| 图形成功证据 | `requested=WebGpu, selected=BrowserWebGpu`；`Browser graphics initialized successfully with BrowserWebGpu` | 同左 |
| 同源客户端注入日志 | `[INFO] chiron_web::web: [chiron-web] same-origin browser client ready: base_url=http://127.0.0.1:38485/` | 同左 |
| 脚本层错误 | 0 `Runtime.exceptionThrown`、0 `window.error`、0 `unhandledrejection`、0 `console.error` | 同左 |
| console 事件数 | **9**：4 info（boot、client ready、wgpu 初始化、图形成功）+ 5 warning（mono 字体族缺失） | 同左（9） |
| Chromium `Log.entryAdded` | **2**：`powerPreference` Windows 忽略警告；`POST /v1/auth/session` 的 501 资源错误 | 同左（2） |
| 网络（CDP） | 4 个请求：`GET /` 200 `text/html`、`GET chiron_web.js` 200 `text/javascript`、`GET chiron_web_bg.wasm` 200 `application/wasm`、`POST /v1/auth/session` 501 `text/html`；**无 404、无 loadingFailed** | 同左（4 个，状态/类型一致） |
| 存储 | `localStorage` keys `[]`、`sessionStorage` keys `[]`、`document.cookie` `""` | 同左 |
| Chat 点击后 | 左侧「会话 / 新会话」，右侧红色 **「加载会话失败」** 与 **「重试」**；应用未崩溃 | 同左 |
| Home 截图 | `wasm-release-v2-smoke.png`，30,486 B，SHA-256 `88617487999f1a278bfd8cd7b33bd709042aa6eee7c3d4bd79ded62e8f9f40b2` | `wasm-release-v2-smoke-edge.png`，30,491 B，SHA-256 `e44c82ef0493a0a7277b6197eae5ebd3c6d9ff954a3cfd89b8cdeab5cc4984d1` |
| Chat 截图 | `wasm-release-v2-smoke-chat.png`，32,602 B，SHA-256 `f902afc881045b8a22382a0d9eb9270368daf1a24051504ac7f1c4eeaa13fe9e` | `wasm-release-v2-smoke-edge-chat.png`，32,624 B，SHA-256 `b333bb113a1b1d34300f7b277df3cadb367a02e1b73c0ba8ef814fb745d6f53f` |
| 原始 JSON | `wasm-release-v2-smoke.json`，11,094 B，SHA-256 `a7bc9f4e1ddc8b53ecf53fdf97be93bfdea7004c5a3714438756cd72df8deaa0` | `wasm-release-v2-smoke-edge.json`，11,516 B，SHA-256 `8bcde23ba8254fc5b6a66600b7ff5c1d58fb1eccfc2d001c24e5c121e88aed00` |
| 时间线（相对导航，UTC） | 导航 `22:02:55.272Z` → canvas `+258ms` → Home 探针 `22:03:00.535Z` → Chat 探针 `22:03:04.620Z` | 导航 `22:03:16.262Z` → canvas `+322ms` → Home 探针 `22:03:21.588Z` → Chat 探针 `22:03:25.693Z` |

- Chrome/Edge 的 Home 截图分别与上一轮 release/dev Home 截图 **逐字节相同**（`886174…` / `e44c82…`）；Chat 失败态截图与上一轮注入 smoke 的 Chat 截图相同（`f902af…`）。说明本轮 release 的 Home 渲染和 Chat 无网关错误态与既有基线一致。
- 说明：`POST /v1/auth/session` 501 是无网关静态服务器的预期结果（bootstrap 失败），不是 404，也不是应用崩溃；Chat 错误文案来自截图目视检查（AppShell 画在 canvas 上）。
- 时间线只用于说明加载/等待顺序，含 400ms 轮询粒度与固定的 5s + 4s 静置等待，**不是性能基准**。

## 实际运行结果：真实网关成功路径（额外）

| 检查项 | Chrome 153 headless | Edge 159 headless |
| --- | --- | --- |
| URL / 标题 / readyState | `http://127.0.0.1:4956/` / Chiron Web / `complete` | 同左 |
| canvas / 视口 / 状态条 | 1 个，`1418×802` 铺满；`#chiron-status` loaded + hidden | 1 个，`1410×805` 铺满；同左 |
| 同源客户端注入日志 | `same-origin browser client ready: base_url=http://127.0.0.1:4956/` | 同左 |
| 网络（CDP） | 6 个请求全部 **200**：`GET /`、`GET chiron_web.js`、`GET chiron_web_bg.wasm`、`POST /v1/auth/session`、`GET /v1/sessions?limit=100&offset=0`、`GET /v1/sessions/sess_114ac759d853e6acfe0e27f369cfa307/messages`；**0 loadingFailed、0 404** | 同左（6 个全部 200，0 loadingFailed） |
| Chromium `Log.entryAdded` | 仅 1 条 `powerPreference` Windows 警告（无 501/404 错误） | 同左 |
| 异常/console | 0 exception、0 window.error、0 rejection；console 9 条（4 info + 5 字体 warning） | 同左 |
| 存储 | localStorage/sessionStorage/cookie 均为空 | 同左 |
| Home | 可见「最近会话」卡片，含真实会话「Release v2 真实网关验证」及时间 `2026-12-29 22:07 UTC` | 同左 |
| Chat | 左侧会话列表选中真实会话；右侧显示当前用户 `Local · owner` / `owner@chiron.local`、会话标题，以及 3 条真实消息：`你`（user）、`助手`（assistant）、`工具`（tool）与输入框「向 Chiron 发送消息…」 | 同左 |
| 截图 | Home `wasm-release-v2-gateway.png` 37,418 B / `9719f2f25fb47575c261e0c67c82f5bd8e41993c7a563376215b510d6b74d1c2`；Chat `wasm-release-v2-gateway-chat.png` 77,541 B / `c8fa4d1c379999d88b6a7239b7a3a03ed362752d31bcea32257e0266cff9a914` | Home `wasm-release-v2-gateway-edge.png` 37,436 B / `bdaf24055095f9a2a7f269cc3a10addfe19614e2409bcd00b7bfe3d3172cc814`；Chat `wasm-release-v2-gateway-edge-chat.png` 77,387 B / `3527a762ea2603de05696fa260f8ff4066d8776ba9c5bc047558dc77805036c0` |
| 原始 JSON | `wasm-release-v2-gateway.json`，11,906 B，SHA-256 `531ba55a26630c5328023e1d9ed51fc2127e07066e0b9a0397f6218c1a9ef436` | `wasm-release-v2-gateway-edge.json`，12,333 B，SHA-256 `66cf7885972370131c43f1bf3f1f2b4e31a87d2f0917335578566390d588e87a` |
| 时间线（UTC） | 导航 `22:09:09.455Z` → canvas `+253ms` → Home 探针 `22:09:14.710Z` → Chat 探针 `22:09:18.790Z` | 导航 `22:09:29.432Z` → canvas `+303ms` → Home 探针 `22:09:34.737Z` → Chat 探针 `22:09:38.846Z` |

- 真实网关路径验证了 release wasm 中最新 `chiron-client` 的浏览器 Fetch 实现完成：本地 owner bootstrap（POST 200）、带 Bearer 的会话列表、消息列表 JSON 解析和 UI 渲染；也验证了 Web 注入的 `base_url` 为页面 origin，经过同源代理可达真实 gateway。
- 未验证任何正在运行的 Agent：harness 没有 provider，`run_turn` 会返回 503，本轮没有触发。流式 SSE 文本、工具卡/审批/取消、发送消息、重试按钮点击等因此**没有被本轮执行**；不能把本报告当作这些交互的运行时证据。

## 发现与修复

### chiron-web release/浏览器问题

**未发现**。release 构建脚本在上一轮修复后正常执行（`-BuildProfile release` 实际构建成功、wasm-bindgen 产物可加载），release 在 Chrome 153/Edge 159 的加载、WebGPU 初始化、同源注入、无网关错误态及真实网关成功路径均无异常；本轮没有修改 `rust/crates/chiron-web/**` 任何源文件，也无需修复或重测。

### 范围外观察（未修改，供对应 owner 参考）

1. **长 assistant 消息在真实网关截图中被右侧裁切**：Chrome 与 Edge 的 `wasm-release-v2-gateway-chat.png` 都显示 assistant 长文本只绘制为单行，右端在内容面板边缘被截断（无换行/滚动条可见）。这项在真实网关成功路径才出现；本轮 release 的 wasm 中已包含最新 `chiron-ui`，但 `chiron-ui` 不在本任务修改范围。是否为已知/仅长消息触发的问题需 UI owner 复核。
2. **Release 体积较上一轮增长 28.6%**：wasm 24.067 MiB 原始 / 6.723 MiB gzip；仍比旧 dev 小约 6.26×。本轮未改构建配置、未加 `wasm-opt`/LTO/strip，属于后续体积优化议题，不是 release 构建失败或运行时缺陷。
3. **既有告警仍在**：5 条 mono 字体族缺失 warning（DejaVu Sans Mono 等，且 Web 端未内嵌等宽字体）、1 条 Windows `powerPreference` 忽略警告；release 下无 `[Han]` debug fallback 行。均不影响本轮 smoke。
4. 临时代理首个版本的 `ERR_ABORTED` 已定位为测试代理 HTTP/1.0 无长度导致，修正后最终证据 0 失败；不涉及仓库代码。

## 最终校验（均在 `rust/` 下）

| 命令 | 结果 | 墙钟 |
| --- | --- | ---: |
| `cargo test -p chiron-web` | 退出 0，**10 passed, 0 failed** | 2.62s |
| `cargo check -p chiron-web --target wasm32-unknown-unknown` | 退出 0 | 0.86s |
| `cargo clippy -p chiron-web --all-targets -- -D warnings` | 退出 0，无 warning | 1.31s |
| `cargo clippy -p chiron-web --target wasm32-unknown-unknown --all-targets -- -D warnings` | 退出 0，无 warning | 3.27s |
| `cargo fmt -p chiron-web -- --check` | 退出 0 | 0.14s |

未运行全 workspace fmt/test。最终校验时其他 agent 正在修改 `chiron-gateway`/`chiron-store`/`chiron-desktop`，这些修改不进入 wasm 构建，也不影响 `chiron-web` 的校验结果；`chiron-web` 与 `chiron-client`/`chiron-ui` 在最终校验前后均无未提交改动。

## 未验证部分与风险

- **无网关路径只验证了降级**：静态服务器对 POST 返回 501 是预期场景；登录、密码认证、401/403、多用户/租户隔离、真实网络/CORS、SSE 心跳/重连、取消请求均未验证。
- **真实网关的边界**：成功路径来自临时 harness（真实 gateway 库 + SQLite + 预置数据）和临时同源代理，不是仓库中可直接运行的 gateway binary，也不是网关自身托管 Web 静态资源的生产部署。没有注入 provider/agent，因此未验证 `run_turn`、流式文本 SSE、工具调用/工具卡、审批、停止/取消、消息发送与失败重试。真实网关会话里只有启动时预置的消息。
- **浏览器/环境**：只测了 Windows 上本机 Chrome 153 与 Edge 159 的 headless 有 GPU/WebGPU 路径；Firefox/WebKit/Safari、macOS/Linux、真实桌面窗口、人工交互、IME、键盘/命令面板、RTL、窗口缩放、DPR>1、长时间运行和内存均未测。无 GPU/软件渲染、WebGPU→WebGL2 回退以及图形失败 `<p>` 的运行时显示未被触发（仅确认当前环境走 WebGPU 成功）。
- **构建耗时**：本轮 release 是缓存后的增量构建（69.81s），不是冷构建；不同机器/工具链、冷构建和wasm-bindgen 之外的二进制优化耗时未测。主构建子进程退出码未被包装脚本捕获（同命令复跑 exit 0 且哈希相同）。
- **性能**：未做基准测试；加载时间线含固定静置/轮询，不能代表首屏或线上体验。未验证 V8 code cache、CDN、HTTP 压缩/缓存。
- **体积**：24.07 MiB 原始 / 6.72 MiB gzip 对普通网页仍很大；本轮按要求没有在 chiron-web 之外改 profile 或加 wasm-opt。
- **范围外 UI 观察**：真实网关 Chat 的长 assistant 消息裁切问题未在本任务修复，需 UI owner 评估。

## 证据文件

- `reports/wasm-release-v2-smoke.md`（本报告）
- 无网关降级（Chrome/Edge，release 9db4217）：`wasm-release-v2-smoke.png`、`wasm-release-v2-smoke-chat.png`、`wasm-release-v2-smoke.json`、`wasm-release-v2-smoke-edge.png`、`wasm-release-v2-smoke-edge-chat.png`、`wasm-release-v2-smoke-edge.json`
- 真实网关成功路径（Chrome/Edge，release 9db4217）：`wasm-release-v2-gateway.png`、`wasm-release-v2-gateway-chat.png`、`wasm-release-v2-gateway.json`、`wasm-release-v2-gateway-edge.png`、`wasm-release-v2-gateway-edge-chat.png`、`wasm-release-v2-gateway-edge.json`
- 构建与校验：`reports/wasm-release-v2-build.txt`（主构建 + 复跑日志，非 ignored）、`reports/wasm-release-v2-final-checks.txt`；原始 `reports/wasm-release-v2-*.log`（构建/测试/check/clippy/fmt 原始日志；`*.log` 被根 `.gitignore` 第 99 行忽略，本地保留）。
- 旧的 `reports/wasm-release-smoke*`、`reports/wasm-smoke*`、`reports/web-client-injection-smoke*` 均未改动。
- 临时服务器/CDP/代理脚本、`gateway-harness` 源码与 HEAD 源码快照仍在 `%TEMP%\chiron-wasm-smoke\release-v2\`；其临时编译 `target`、含一次性 token 的 SQLite 临时库与 seed JSON 已删除；这些均未加入仓库。`dist/` 与 `target/` 仍为 gitignore 的本地构建产物。

## 清理状态

- 静态服务器（pid 40428，端口 38485）、同源代理（pid 41236，端口 4956）、真实网关 harness（pid 41460，端口 53186）以及更早的临时代理（pid 34484）均已停止；38485 / 4956 / 53186 / 23813 以及浏览器 CDP 端口 38527 / 5417 均无监听。
- 本轮所有浏览器 smoke（含一次被修正后的临时代理试跑）均为 `browserExitCode=0`、`browserClosedByUs=true`；临时 `chiron-web-client-profile-*` profile 已由 CDP 脚本删除，`%TEMP%` 下无残留 `chiron-*profile-*` 目录；无遗留 Chrome/Edge/Node smoke 进程。
