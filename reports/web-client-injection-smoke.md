# chiron-web 同源真实客户端注入与浏览器 smoke 报告

- 日期：2026-12-30（Asia/Shanghai）；最终 CDP 原始时间戳为 UTC 2026-12-29T20:59:10Z–20:59:19Z。
- 基线：分支 `gpui-kit`，HEAD `3006894`。任务开始时工作区干净；执行期间其他 agent 并行修改
  `chiron-client` / `chiron-ui`（详见“并发编辑说明”）。本任务只改
  `rust/crates/chiron-web/{Cargo.toml,src/lib.rs}`，并新增本报告与 `reports/web-client-injection-smoke*`；
  新增依赖使 `rust/Cargo.lock` 中 `chiron-web` 的依赖边机械增加 `chiron-client`、`web-sys` 两行，
  未改其他包条目、根 `Cargo.toml`、其他 crate 或 docs；未 commit/checkout/stash。
- **结论：通过（自动化运行时 smoke，不是人工交互验收）**。在并行 UI 工作收尾后重新完成了
  dev wasm 构建与 headless Chrome 验证：真实加载 wasm、由平台创建 canvas 并渲染 Home；
  日志确认以页面 origin 构造了真实 `HttpChironClient`；在没有网关的临时 Python 静态服务器下，
  Chat 页显示可本地化的“加载会话失败”与“重试”按钮，无 panic、无脚本异常、无崩溃；
  Home 首屏截图与既有 release smoke 的截图逐字节相同。

## 注入链路

1. `web::page_origin()`：通过 `web_sys::window()?.location().origin()` 读取页面 origin；
   window/location 不可得时返回可记录的原因。
2. `client_config_from_origin(origin)`（`src/lib.rs` 纯函数）：调用
   `chiron_client::ClientConfig::new(origin)` 校验并规范化同源 API base。`location.origin()`
   对 `about:blank`、`file:` 等不透明来源返回 `"null"` 或非 `http(s)` 值，配置构造会以
   `ClientError::Config` 拒绝；query/fragment/userinfo 同样会被拒绝。
3. `web::same_origin_client()`：`chiron_client::HttpChironClient::new(config)`（wasm 目标下是
   浏览器 Fetch + `ReadableStream` 的真实 HTTP/SSE 实现），成功后记录日志
   `same-origin browser client ready: base_url=<origin>/`，并转为 `Arc<dyn ChironClient>`。
4. `web::run()` 把 `Option<Arc<dyn ChironClient>>` 传入 `cx.new`，由
   `shell_from_seed_with_client(SHELL_SEED, client)` 构造壳：
   - `Some(client)` → `AppShell::with_client(SHELL_SEED.theme, SHELL_SEED.lang, client)`，
     即 `ChironDark` / `ZhCn`，Chat 进入加载态并在首次渲染时启动 hydration；
   - `None` → `shell_from_seed(SHELL_SEED)` → `AppShell::new(...)` 静态壳。
5. 失败降级：读取 origin、构造 `ClientConfig`、构造 `HttpChironClient` 任一步失败都会
   `log::warn!` 并返回 `None`，窗口仍以无 client 的静态 `AppShell` 启动，不 panic；
   `AppShell::new` 的静态路径保留不变。

依赖变更（`rust/crates/chiron-web/Cargo.toml`）：

- wasm32 目标依赖新增 `chiron-client = { path = "../chiron-client" }`；
- wasm32 目标依赖新增 `web-sys = { version = "0.3", features = ["Location", "Window"] }`
  （`web-sys` 已由 `chiron-client` 的 wasm 依赖树引入，这里只额外启用 `Location`）；
- dev-dependencies 新增 `chiron-client` 供原生单测构造配置与壳，不启动平台、不发网络请求。

## 同源部署语义与本地静态服务器行为

- API base 就是页面的 `window.location.origin()`：Rust 网关托管 Web 资源时，请求天然同源；
  未加入任何 API 路径前缀或跨域改动。
- token 由 `chiron-client` 私有内存态持有，只放在 `Authorization` 请求头；本任务不读/写
  URL query、`localStorage`、`sessionStorage` 或 cookie。smoke 核对了三者均为空。
- 本地 smoke 使用未修改的临时 Python 静态服务器（无网关）：页面、JS、wasm 三个 GET 均为
  200；应用按同源 base 发出的 `POST /v1/auth/session` 得到 Python 默认行为 501
  （`Unsupported method ('POST')`）。`chiron-client` 把非 2xx 映射为错误，UI 的 hydration
  失败后显示本地化错误与“重试”按钮；Home 首屏不受影响。未为 smoke 修改服务端或 CORS 策略。

## 构建命令与产物（最终 UI 稳定后）

```powershell
# 仓库根；Windows PowerShell 5.1；复用原有构建脚本，未改脚本
powershell -NoProfile -ExecutionPolicy Bypass -File rust/crates/chiron-web/scripts/build-wasm.ps1 -BuildProfile dev
```

- 退出码 0；脚本墙钟约 31.48s，cargo 输出 `Finished dev profile ... in 11.85s`；
  `wasm-bindgen --target web` 生成 dist，页面复制自 `web/index.html`。
- `dist/index.html` 为 3,988 字节，SHA-256
  `eb72efda4a15c7eee3d585c1b61d65d7f42b27e843a1cd1690e0994537a757c8`，与 `web/index.html`
  逐字节一致（HTML 静态契约未变）。
- 产物（dev，未优化；`dist/` 被 gitignore，未入库）：

| 文件 | 字节 | SHA-256 |
| --- | ---: | --- |
| `chiron_web_bg.wasm` | 158,025,365 | `3a5d47195f7fcae2d717d600c8589f531b03a5068fe5a171a983c90fb27278f4` |
| `chiron_web.js` | 192,051 | `47618abc480fb5ce325d4b95e943930e1a762956a27badcdc0a9688336a38f42` |
| `index.html` | 3,988 | `eb72efda4a15c7eee3d585c1b61d65d7f42b27e843a1cd1690e0994537a757c8` |

## 浏览器 smoke 设置

- 静态服务器：Python 3.14.4 `ThreadingHTTPServer` / `SimpleHTTPRequestHandler`（临时脚本
  `serve.py`，仅绑定 `127.0.0.1` 的端口 9959），`.wasm` → `application/wasm`、
  `.js` → `text/javascript`、全部 `Cache-Control: no-store`；不实现任何 API 路由。
- 浏览器：Chrome **153.0.8010.53**（`%LOCALAPPDATA%\Google\Chrome\Application\chrome.exe`），
  `--headless --remote-debugging-port=<临时端口> --user-data-dir=<临时目录>
  --window-size=1440,900 --force-device-scale-factor=1 --hide-scrollbars --disable-extensions
  --disable-background-networking --disable-component-update --disable-default-apps
  --disable-sync --metrics-recording-only --no-first-run --no-default-browser-check
  --mute-audio --disable-features=Translate,OptimizationHints,MediaRouter about:blank`。
- 驱动：Node v25.2.1 原生 WebSocket 手写 CDP（临时脚本 `smoke.mjs`，无 npm 依赖，未入库）。
  连接页面 target，启用 `Page`/`Runtime`/`Log`/`Network`，注入 `error`/`unhandledrejection`
  钩子后导航到 `http://127.0.0.1:9959/`；等 canvas 出现并静置 5s 后取 Home 截图与状态；
  再用 CDP 鼠标点击侧栏“对话”（(70,107)），等 2s 取 Chat 截图与状态。
- 服务器访问日志确认浏览器只发出：`GET /`、`GET /chiron_web.js`、`GET /chiron_web_bg.wasm`
  与 `POST /v1/auth/session`；没有 favicon/404 请求。

## 实际运行时证据

| 检查项 | 实测结果 |
| --- | --- |
| 页面标题 / URL / `readyState` | `Chiron Web`；`http://127.0.0.1:9959/`；`complete` |
| canvas | 1 个，父节点 `BODY`，`1418×802` 精确铺满视口（窗口 1440×900、DPR 1） |
| 加载状态 | `#chiron-status`：`data-state=loaded`、canvas 出现后 `hidden=true`/`display:none` |
| 图形失败提示 | `body > p` 数量 0；无图形失败日志；日志含 `Browser graphics initialized successfully with BrowserWebGpu` |
| 同源客户端注入日志 | `[INFO] chiron_web::web: [chiron-web] same-origin browser client ready: base_url=http://127.0.0.1:9959/`（UTC 20:59:12.592Z，紧接 boot 日志） |
| 网络 | `GET /` 200 `text/html`；`GET /chiron_web.js` 200 `text/javascript`；`GET /chiron_web_bg.wasm` 200 `application/wasm`；`POST /v1/auth/session` 501 `text/html`；`loadingFailed` 0 |
| 脚本异常 | `Runtime.exceptionThrown` 0；`window.error` 0；`unhandledrejection` 0；console.error 0 |
| 浏览器 Log 条目 | 2 条：Windows `powerPreference` 警告（既有）、`/v1/auth/session` 501 的资源加载错误（静态服务器无 POST 路由，符合预期） |
| 浏览器页内存储 | `localStorage` keys `[]`；`sessionStorage` keys `[]`；`document.cookie` `""` |
| Home 截图 | 可见完整 AppShell：顶栏 `Chiron`/命令面板/主题与语言按钮、16 项侧栏（首页选中）、`首页`/`工作区概览`/三张卡片、底栏；与既有 release smoke 截图 SHA-256 完全相同 |
| Chat 截图（点击“对话”后） | 标题 `对话`；左侧 `会话` 面板与 `新会话` 按钮；右侧红色本地化错误 `加载会话失败` 与 `重试` 按钮；应用未崩溃 |
| 浏览器退出 / 清理 | `browserExitCode=0`，由 `Browser.close` 关闭；临时 profile 已删除；smoke 服务器与浏览器进程均无残留 |

- Home：`web-client-injection-smoke.png`，30,486 字节，SHA-256
  `88617487999f1a278bfd8cd7b33bd709042aa6eee7c3d4bd79ded62e8f9f40b2`
  （与 `wasm-release-smoke.png` 相同）。
- Chat：`web-client-injection-smoke-chat.png`，32,602 字节，SHA-256
  `f902afc881045b8a22382a0d9eb9270368daf1a24051504ac7f1c4eeaa13fe9e`。
- 原始 CDP 证据：`web-client-injection-smoke.json`（23,419 字节，SHA-256
  `ce30dbfd7428594f29322ea51915f3697e6ac7ab552b8f55a31476466c5f0166`），含
  console/log/异常/网络请求与响应、DOM 探针、截图信息与时间线。
- 说明：AppShell 绘制在 canvas 上，Home/Chat 状态依据截图目视检查，不能由 DOM 文本或 AX 树
  断言；Chat 中的错误文案来自截图识别。其余 console 为既有 5 条 mono 字体缺失 warning 与
  开发构建的 `cosmic_text` `[Han]` debug fallback 日志（中文在截图中显示正常）。

## 单元测试与静态校验（最终 UI 稳定后重跑）

原生单测 `cargo test -p chiron-web`：**10 passed, 0 failed**。原有 7 个 web 测试全部保留
（首屏测试增加 `ChatPhase::Static` 断言），新增 3 个：

- `page_origin_becomes_same_origin_api_base`：`http://127.0.0.1:4173` →
  `http://127.0.0.1:4173/`、`https://team.chiron.example` → `https://team.chiron.example/`，
  并校验默认客户端超时/响应上限；
- `unusable_page_origins_are_rejected`：空串、空白、`null`、`about:blank`、`file://...`、
  `ws://...`、带 userinfo、带 query（token）/fragment 的 origin 均以 `ClientError::Config` 拒绝；
- `shell_injection_falls_back_to_static_shell_without_a_client`：用真实原生
  `HttpChironClient::new(config)`（只构造传输、不发请求）验证注入壳为 `ChironDark`/`ZhCn`/
  `NavHome` 且 Chat 处于 `Loading`；`None` 时同一 seed 退回 `ChatPhase::Static`。

必跑校验（均在 `rust/` 下，增量缓存下测得，耗时仅作记录、不是性能基准）：

| 命令 | 结果 | 墙钟 |
| --- | --- | ---: |
| `cargo test -p chiron-web` | 退出 0，**10 passed, 0 failed** | 9.07s |
| `cargo clippy -p chiron-web --all-targets -- -D warnings` | 退出 0，无 warning | 1.24s |
| `cargo fmt -p chiron-web -- --check` | 退出 0 | 0.15s |
| `cargo check -p chiron-web --target wasm32-unknown-unknown` | 退出 0 | 1.13s |
| `cargo clippy -p chiron-web --target wasm32-unknown-unknown --all-targets -- -D warnings` | 退出 0，无 warning | 2.23s |

`cargo check -p chiron-web`（native）也通过（退出 0，0.93s）。未运行全 workspace fmt/test。

## 并发编辑说明

- 执行期间 `chiron-client` 的未提交改动新增了消息读写 API（`list_messages`/`send_message`），
  `chiron-ui` 由 `ui-chat-messages` 并行修改 Chat 页。早先 `cargo test -p chiron-ui --no-run`
  曾因 UI 测试桩未同步新 trait 方法而失败；本任务未修改这些 crate。
- 首次 smoke（约 04:53:51 构建、04:54:33–04:54:42 运行）后，`chiron-ui` 仍有收尾编辑。
  收到 `ui-chat-messages` 的“chiron-ui 已稳定”确认后，本任务在 04:58:32 重新构建
  （cargo 编译期间 UI 源文件 mtime 稳定在 04:50:11–04:57:02）并重跑了全部五项校验与
  headless Chrome smoke（04:59:10–04:59:19）。构建与 smoke 完成后（04:59:41 核对）UI 源文件
  mtime 未再变化。**上表与截图均来自这次最终稳定后的构建**；首次与最终两次 smoke 的 Home、
  Chat 截图逐字节相同。

## 未验证部分与风险

- **没有真实网关**：只验证了同源请求发出、501 错误被 UI 本地化为“加载会话失败”并显示
  “重试”；未验证 bootstrap 成功、登录、会话列表、消息发送、SSE 连接/断线重连、CORS
  （本场景同源）以及真实网关的 401/403 状态。Chat 的其余新功能（发送消息等）不在本任务
  验证范围。
- **降级路径未在浏览器中触发**：window/location 不可得、`ClientConfig` 拒绝、
  `HttpChironClient::new` 失败三条路径由纯函数/壳选择单测覆盖；本次 Chrome 运行中页面有
  合法 http origin 且 fetch 可用，走的是注入成功路径，未在浏览器中强制触发三条失败分支。
- 仅 Chrome 153 headless + 本机 GPU（WebGPU）首屏与一次 Chat 点击；未测 Edge/Firefox、真实
  人工交互、重试按钮点击、重复请求、长时间运行、内存、无 GPU/WebGL 回退。
- 仅 dev 构建（wasm 150.70 MiB）；未重新做 release 构建/体积与性能复测，也未加 `wasm-opt`
  或任何新优化配置。
- 调试日志中的 5 条 mono 字体缺失 warning 与 `cosmic_text` `[Han]` debug fallback 为既有
  现象；本次未修改字体或 i18n。

## 证据文件

- `reports/web-client-injection-smoke.md`（本报告）
- `reports/web-client-injection-smoke.png`（Chrome 153 headless，Home）
- `reports/web-client-injection-smoke-chat.png`（Chrome 153 headless，点击“对话”后的本地化失败态）
- `reports/web-client-injection-smoke.json`（原始 CDP：console/exception/log/network、DOM 探针、时间线）
- `rust/crates/chiron-web/dist/`（本次 dev 构建产物，已 gitignore，未入库）；
  临时服务器/CDP 脚本位于系统临时目录，未入库。
