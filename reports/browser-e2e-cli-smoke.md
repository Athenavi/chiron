# chiron-cli `--web-dir` 同源托管 + run_turn/SSE thinking/text 真实浏览器 E2E 报告

- 日期：2026-12-30（Asia/Shanghai）；CDP 原始 UTC 时间 `2026-12-29T22:52Z–23:07Z`。
- 基线：分支 `gpui-kit`，HEAD `21da9e1`（`feat(app): host web from CLI, stream thinking, and show reasoning cards`）。
- 范围：`rust/crates/chiron-cli/**`、`rust/crates/chiron-web/**`，仅为真实浏览器 bug 保留修改 `rust/crates/chiron-ui/**` 的可能；其余目录不改。**本轮结论：通过，未发现需要修改源码的已确认产品 bug，未改任何源码**；只新增 `reports/browser-e2e-cli-*` 证据。
- **结论摘要**：release wasm 在 HEAD `21da9e1` 上重建成功；真实 `chiron-cli serve --web-dir rust/crates/chiron-web/dist` 用同一源同时提供静态资源与网关 API（无任何临时反代）；Chrome 153 与 Edge 159 均用 headless + CDP 真实点击/输入/按 Enter 完成
  `对话 → 新会话 → 输入 → 发送 → SSE 流式 thinking/text → 最终完成`。截图与网络证据确认：
  1. 流式期间出现独立「思考过程」卡片，内容只存在于生成阶段；最终消息不含 thinking。
  2. 多段正文增量追加并在气泡内自动换行；最终 638 字符消息与 stub 最终文本逐字符相同，长无空格中英文串折成多行、右侧无裁切，composer/底栏未被遮挡。
  3. 浏览器网络记录中 bootstrap/sessions/messages/events/turns 状态符合预期，0 个 `console.error`、0 个异常/未处理 rejection、0 个 404；`/v1/events` 在 `run_turn` 返回后由客户端主动关闭产生的 `net::ERR_ABORTED` 是预期行为（详见 §6）。
  4. 实际网关 bootstrap token 与 CLI→stub API key 均未出现在 localStorage/sessionStorage/cookie/URL/资源请求 URL 中。

## 1. 输入是否干净与并发说明

- 任务开始时 `git status --porcelain` 为空，HEAD `21da9e1`。
- 构建前（22:52:18Z）与构建后、以及最终浏览器验证后，以下范围聚合 SHA-256 **完全一致**；release dist 对应的就是这份代码。聚合口径：每个目录排除 `dist/`、`target/`，按相对路径排序，对 `"<文件 SHA-256>  <相对路径>"` 行串接后取 SHA-256。

| 范围 | SHA-256（构建前 = 构建后 = 最终后） |
| --- | --- |
| `rust/crates/chiron-ui` | `999495f177dd018ec49c27839f2e5e15f18173f7d0d1579839f2de8b1d170f3b` |
| `rust/crates/chiron-web`（排除 dist） | `c20f41ae8f237ffe84214f21c0b61143bac2d68f4527c2b272695f5aeb96afd1` |
| `rust/crates/chiron-client` | `b71dacf8e53082ae39642126b0cbc06d6715de4f3fe174f55e111fb363635299` |
| `rust/crates/chiron-cli` | `404ba11b6607d2807cceece43615340416e394b535de6a95cab9e3d57c7f8db9` |
| `rust/crates/chiron-engine` | `15a255dd75a95a33eca22353168a66802f3670082add761d98eb61aa190c75ed` |
| `rust/crates/chiron-gateway` | `2ffba3f515ade08d7da3b377662130db8c233a53d925524ee1282796a42a8dd2` |
| `rust/Cargo.lock` | `3cf69eaaacb916d612e4c26e5ea8de17e5cdbb8d033338c1b153b02573f62f8c` |
| `rust/crates/chiron-web/scripts/build-wasm.ps1` | `dddcb3f2afeaf63278ceac9cc7aa76c1fcb91918029b24d4c850f8ec69ed1c0b` |

- 最终核对时（测试与浏览器验证之后）`git status` 出现其他 agent 并行修改的**范围外**文件（`Makefile`、`deploy/**`、`desktop-local/**`、`frontend-vue/**`、`internal/**`、`python-engine/**`、`scripts/**`、`local_env_profile.py` 等）；上述所有相关范围的哈希在彼时仍与构建前一致。这些修改非本任务所为，未回退或触碰。
- 未 commit/checkout/stash；`rust/crates/chiron-web/dist/` 保持被 `.gitignore` 忽略；临时 stub、CDP 脚本、原始时间线截图均未入库。
- 说明：UI 侧的新会话按钮实际本地化文案是「**新会话**」（`Msg::NewSession`），不是「新建会话」；本轮点击的是该「新会话」按钮，行为等价。

## 2. 环境与工具

- Windows；`rustc 1.100.1 (20ddd0171 2026-11-25)`、`cargo 1.100.1 (3acc79c0c 2026-11-05)`、`wasm-bindgen 0.2.130`。
- 浏览器：Chrome **153.0.8010.53**、Edge **159.0.4402.78**（均 headless）。
- 驱动：Node **v25.2.1** 原生 WebSocket 手写 CDP（无 npm 依赖）；stub 用 Python **3.14.4** `ThreadingHTTPServer`。
- 图形：两次正式运行的 console 日志都包含 `requested=WebGpu, selected=BrowserWebGpu` 与 `Browser graphics initialized successfully with BrowserWebGpu`；无图形失败 `<p>`。
- 运行环境为窗口 `--window-size=1440,900`、DPR 1，CDP 实际视口 Chrome `1418×802`、Edge `1410×805`；canvas 均为 1 个、由平台追加到 `body`、尺寸精确铺满视口，状态条 `#chiron-status` 为 `loaded/hidden/display:none`。

## 3. Release 构建与 CLI 构建

### 3.1 `chiron-web` release dist

```powershell
# 仓库根 D:\desket\compare\chiron
powershell -NoProfile -ExecutionPolicy Bypass -File rust/crates/chiron-web/scripts/build-wasm.ps1 -BuildProfile release
```

- 退出码 **0**；脚本墙钟 **11.92s**；cargo 输出 `Finished release profile [optimized] target(s) in 8.80s`，编译了 `chiron-ui` 与 `chiron-web`；随后 wasm-bindgen 与页面复制成功，日志末尾 `[chiron-web] done, output directory: ...\dist`。
- 这是**带已有依赖缓存的增量 release 构建**（非冷构建，未改 release profile / 未启用 wasm-opt、LTO、strip）。PowerShell 捕获 stderr 时把 cargo 的 `Compiling ...` 包装显示成 NativeCommandError 提示，但子进程退出码与末尾成功输出均为正常，无编译 warning/error。
- 构建前、后 UI/Web/Client/CLI/Engine/Gateway/Cargo.lock/构建脚本哈希全部一致（见 §1）。

| `dist/` 文件 | 字节 | MiB | SHA-256 |
| --- | ---: | ---: | --- |
| `chiron_web_bg.wasm` | 25,298,065 | 24.1261 | `95040a1012711fca14541279a3a37fa5c0c2f16c1831fff1e40b6a56688e66ee` |
| `chiron_web.js` | 176,091 | 0.1679 | `ad4f353b4e2d6fc9410dcc4b9c46c88c8f0621203c66d6c6e1d859fd9a5569c3` |
| `index.html` | 3,988 | 0.0038 | `eb72efda4a15c7eee3d585c1b61d65d7f42b27e843a1cd1690e0994537a757c8` |
| **合计** | **25,478,144** | **24.2979** | |

- `index.html` 与 `web/index.html` 的哈希与上轮相同（`eb72ef…`）；`chiron_web.js` 大小与上轮相同但哈希不同；wasm 较上一轮 release（`reports/wasm-release-v2-smoke.md`，9db4217）增加 61,983 字节（+0.246%）。
- cargo 直接产物 `rust/target/wasm32-unknown-unknown/release/chiron_web.wasm`：27,092,779 字节，SHA-256 `7c84db06e8da2c4522de3e9b0c8da58a68006184d37bf7c80fc26fb458eb7c30`。
- 参考压缩体积：Python `gzip.compress(wasm, 6, mtime=0)` = **7,061,433 字节（6.7343 MiB）**；CLI 静态托管未做压缩（与设计一致）。

### 3.2 最新 `chiron-cli`

- `cargo build -p chiron-cli --manifest-path rust/Cargo.toml`：退出码 0，墙钟 3.19s，cargo 3.06s；产物 `rust/target/debug/chiron-cli.exe`（15,788,544 字节），`--version` 输出 `chiron-cli 0.1.0`。本轮浏览器验证使用这个 **debug 二进制**（由最新 HEAD 源码构建），不是 release CLI。

## 4. 本地 stub、真实 CLI 同源托管设置

### 4.1 临时 OpenAI-compatible stub（不入库，最终已删除）

- 临时 Python 脚本绑定 `127.0.0.1:0`，仅暴露 `GET /healthz` 与 `POST /v1/chat/completions`；仅访问 `127.0.0.1`，不发任何外网请求。
- 响应为合法 SSE（`Content-Type: text/event-stream; charset=utf-8`、`Cache-Control: no-cache, no-transform`、`Connection: close`、`X-Accel-Buffering: no`），对每个 `data:` JSON 用 Python `json.dumps(ensure_ascii=False)` 转义（包含 `"`、`\`、真实换行等内容）：
  1. 5 段 `delta.reasoning_content`（字符数 51/93/74/43/76，共 337 字符），逐段 flush，每段后延迟 450ms；
  2. 9 段 `delta.content`（字符数 34/64/72/76/80/84/88/92/48，共 638 字符；首段较短以尽快出现正文，后续任意字符边界拆分中英文、引号、反斜杠、换行与长无空格串），逐段 flush，每段后延迟 380ms；
  3. 额外等待 1000ms 后发 `finish_reason:"stop"`，120ms 后发 `usage` 块，80ms 后发 `data: [DONE]`。
- 最终正文含多段中英文/JSON 转义示例，以及一段**连续无空格长文本**：`连续无空格长文本自动换行验证LongMessageWrapWithCjkAndAscii0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz混合输出` 重复 4 次再拼接 `END-OF-LONG-TOKEN-WRAP-CHECK`。完整最终文本长度 638 字符。
- 延迟可由环境变量 `CHIRON_STUB_THINKING_DELAY_MS` / `CHIRON_STUB_TEXT_DELAY_MS` / `CHIRON_STUB_FINAL_DELAY_MS` 调整；本轮正式运行分别为 450/380/1000ms。
- stub 在进程内比较 `Authorization` 与预期 API key，只向日志记录 `authorization_present=true`、`authorization_scheme=Bearer`、`authorization_bearer_ok=true` 等布尔/元数据，不写 key 原文；请求体、chunk 时间线与响应元数据写入临时目录，未入库。
- 正式两轮共 **2 次**（每次刚体 1 次）`POST /v1/chat/completions`，校验结果均为：

| 校验项 | Chrome 运行 | Edge 运行 |
| --- | --- | --- |
| 方法/路径 | `POST /v1/chat/completions` | 同左 |
| `Content-Type` / `Accept` | `application/json` / `text/event-stream` | 同左 |
| User-Agent | `chiron-engine/0.1.0` | 同左 |
| `Authorization` | 存在、scheme `Bearer`、bearer 校验通过 | 同左 |
| 请求 JSON | `model:"chiron-e2e-model"`、`stream:true`、`stream_options:{"include_usage":true}` | 同左 |
| `messages` | 1 条 user，内容为页面输入的中文测试消息 | 同左 |
| `tools` | 未发送（`tools_present=false`） | 同左 |
| 请求体大小 / 含 API key | 209 字节 / 否 | 同左 |
| 流分片统计 | 5 thinking + 9 text + 1 finish_reason + 1 usage + 1 `[DONE]`；从首块到 `[DONE]` 6,891.9ms | 同结构；6,889.2ms |
| stub HTTP 访问时刻（UTC） | `23:05:38.749Z`（请求 1） | `23:06:36.598Z`（请求 2） |

### 4.2 真实 CLI 同源托管（无临时反代）

- 每个浏览器用独立全新临时 data 目录启动独立 CLI 进程，命令模板：

```powershell
$env:CHIRON_OPENAI_API_KEY = '<local-stub-secret>'   # 通过环境变量传入，未写入报告
$env:CHIRON_OPENAI_MODEL = 'chiron-e2e-model'
$env:CHIRON_OPENAI_BASE_URL = 'http://127.0.0.1:53776/v1'   # 本机 stub，含 /v1
rust/target/debug/chiron-cli.exe serve `
  --data-dir <fresh-temp-data-dir> `
  --bind 127.0.0.1:0 `
  --web-dir D:\desket\compare\chiron\rust\crates\chiron-web\dist
```

- Chrome 对应 CLI 监听 `127.0.0.1:50270`，Edge 对应 CLI 监听 `127.0.0.1:26047`（均从 stdout 日志解析实际端口）；本机 stub 监听 `127.0.0.1:53776`。页面与全部 API 使用**同一个 CLI origin**，未启动任何临时反向代理。
- 两次 `chiron-cli health --url http://127.0.0.1:<port>` 均输出 `health check passed: http://127.0.0.1:<port>/healthz returned HTTP 200 with {"status":"ok"}`，退出码 0。
- Chrome CLI 日志启动行确认：`serving static chiron-web assets on the gateway origin`、`OpenAI-compatible agent enabled ... model=chiron-e2e-model`、`chiron gateway listening local_addr=127.0.0.1:50270 ... agent_enabled=true`、`web_dir="\\\\?\\D:\\desket\\compare\\chiron\\rust\\crates\\chiron-web\\dist"`；Edge 同构（port 26047）。
- CLI stdout/stderr 中未出现 stub API key（两次运行 `stdoutContainsKey=false`、`stderrLength=0`）。

#### 同源托管预检（Chrome 对应 CLI；详见 `browser-e2e-cli-hosting.json`）

| 请求 | 状态 | Content-Type | 关键响应头 / 结果 |
| --- | ---: | --- | --- |
| `GET /` | 200 | `text/html` | `Cache-Control: no-cache`、`X-Content-Type-Options: nosniff`、`Referrer-Policy: no-referrer`、`X-Frame-Options: DENY`；3,988 字节，SHA-256 与 `dist/index.html` 相同 |
| `GET /chiron_web.js` | 200 | `text/javascript` | 同上安全/缓存头；176,091 字节，哈希与 dist 相同 |
| `HEAD /chiron_web_bg.wasm` | 200 | `application/wasm` | 同上安全/缓存头；`Content-Length: 25298065` |
| `GET /some/spa/route` | 200 | `text/html` | 回退到 `index.html`（3,988 字节同哈希） |
| `GET /v1/nope` | 404 | `application/json` | 网关 JSON `not_found`，未落静态层、无静态缓存/安全头 |
| `GET /healthz` | 200 | `application/json` | `{"status":"ok"}` |
| `GET /v1/sessions`（无 token） | 401 | `application/json` | 网关鉴权生效 |
| `POST /v1/auth/session` `{"mode":"local"}` | 200 | `application/json` | 返回 `{"success":true,"data":{"token","user"}}`；token 仅在内存中用于扫描，不落文件 |
| `GET /v1/sessions` 带 Bearer | 200 | `application/json` | `data.items` 为空（新数据目录） |

- 该预检有意请求了 `/v1/nope`（得到预期 JSON 404）和无 token 的 `/v1/sessions`（401）；**浏览器页面自身没有发这些请求**，浏览器 E2E 网络见 §5。

## 5. 浏览器自动化与交互流程

- 临时 CDP 脚本基于旧 `smoke.mjs` 扩展（无 npm 依赖、未入库、最终删除）：
  - 启动 headless 浏览器：`--headless --remote-debugging-port=<临时端口> --user-data-dir=<临时 profile> --window-size=1440,900 --force-device-scale-factor=1 --hide-scrollbars --disable-extensions --disable-background-networking --disable-component-update --disable-default-apps --disable-sync --metrics-recording-only --no-first-run --no-default-browser-check --mute-audio --disable-features=Translate,OptimizationHints,MediaRouter about:blank`。
  - 通过 `Page.navigate` 打开 CLI 的 `http://127.0.0.1:<port>/`，等 `body > canvas`；启用 `Page`/`Runtime`/`Log`/`Network`，禁用缓存；`Page.addScriptToEvaluateOnNewDocument` 只安装 `error`/`unhandledrejection` 监听、`input`/`keydown`/`focus` 诊断事件计数（不修改 DOM、不模拟 UI 状态）。
  - 真实指针事件：`Input.dispatchMouseEvent`（mouseMoved/mousePressed/mouseReleased）点击侧栏「对话」 `(70,107)` → 等待空列表 → 点击「新会话」`(492,138)` → 等待 `POST /v1/sessions` 及消息加载完成 → 点击 composer 输入框（Chrome `(780,666)`，Edge `(776,669)`，由视口高度计算）。
  - 用 `Input.insertText` 输入 39 字符测试消息：`请用本地 stub 完成一次流式验证，并展示 thinking 与长消息换行。`；页面 `input` 事件钩子确认隐藏 `<textarea>` 收到 `insertText`、长度 39（`valueLength:39`），截图 `typed` 可见输入内容且发送按钮变亮。
  - 用 `Input.dispatchKeyEvent` `rawKeyDown` + `keyUp`（key/code=`Enter`、VK 13）按 Enter；页面 `keydown` 钩子确认收到 Enter（target `<textarea>`，无 Shift/Ctrl/Meta）。约 8–9ms 后网络出现 `POST /v1/sessions/{id}/messages`。
  - 从按下 Enter 起约每 ~200ms 截一张完整页面 PNG 作为原始时间线（Chrome 46 张、Edge 47 张，仅用于挑选证据，未入库）；在 `POST /turns` 完成后再等约 2s 截最终图并读取最终探针。
  - AppShell 绘制在 canvas 上，**应用 UI 文案/布局/长消息换行全部按截图目视判断，未做任何 DOM/AX 文案断言**；DOM 仅用于检查 canvas 存在/尺寸、加载状态、浏览器存储/URL/资源 URL 等非 canvas 状态。

### 5.1 时间线

| 事件 | Chrome 153（origin `http://127.0.0.1:50270`） | Edge 159（origin `http://127.0.0.1:26047`） |
| --- | --- | --- |
| 导航请求 / 检测到 canvas | `23:05:33.054Z` / `23:05:33.306Z`（+252ms） | `23:06:30.680Z` / `23:06:31.143Z`（+463ms） |
| 点击侧栏「对话」 | `23:05:35.507Z`（(70,107)） | `23:06:33.352Z`（(70,107)） |
| 点击「新会话」 | `23:05:36.453Z`（(492,138)） | `23:06:34.306Z`（(492,138)） |
| 新建/刷新/首消息加载完成 | `23:05:37.760Z` 附近 | `23:06:35.612Z` 附近 |
| 点击 composer / `Input.insertText` | `23:05:37.794Z` / `23:05:38.167Z`（39 字符） | `23:06:35.646Z` / `23:06:36.020Z`（39 字符） |
| 按 Enter | `23:05:38.713Z` | `23:06:36.562Z` |
| `POST /v1/sessions/{id}/messages` 开始 / 响应 | +9ms / +13ms（201） | +10ms / +12ms（201） |
| `GET /v1/events?session_id=...` 开始 / 响应头 | +28ms / +30ms（200，`text/event-stream`） | +15ms / +27ms（200，`text/event-stream`） |
| `POST /v1/sessions/{id}/turns` 开始 / 响应 | +31ms / +6966ms（200） | +31ms / +6966ms（200） |
| `/v1/events` 被客户端中止 | `23:05:45.680Z`，相对 turns 响应 **+1ms**（`ERR_ABORTED`, canceled） | `23:06:43.528Z`，相对 turns 响应 **+0ms** |
| 最终探针/最终截图 | `23:05:49.698Z`（Enter + ~10.99s） | `23:06:47.735Z`（Enter + ~11.17s） |
| 浏览器退出 / 清理 | `browserExitCode=0`、`Browser.close`、profile 已删 | 同左 |

- 以上时间包含固定等待（等待页面 hydration 约 1.8s、会话创建后约 1.2s、输入后 0.5s、回合结束后约 2s），只用于说明顺序与能截到流式状态，**不是性能基准**。

### 5.2 实际看到的 UI 状态（截图目视）

| 阶段 | 证据截图 | 目视确认 |
| --- | --- | --- |
| 思考过程阶段（Chrome，按 Enter 后约 575ms） | `browser-e2e-cli-smoke-thinking.png` | 用户消息蓝条在转录区；下方出现独立「**思考过程**」卡片（含前两段中文思考内容与 `Authorization: Bearer …`、`reasoning_content` 等文字）；再下方为「助手 正在生成回复…」气泡但正文为空；composer 区为「停止」+「正在生成回复…」禁用的发送态；底栏与账号区完整。 |
| 流式思考完成 + 正文首段（Chrome，按 Enter 后约 2454ms） | `browser-e2e-cli-smoke-streaming.png` | 思考过程卡片已显示全部 5 段（约 337 字符，含英文、引号、反斜杠）；下方「助手 正在生成回复…」气泡已出现流式正文开头（`端到端验证回复（本地 stub，无外网请求）。` 与 `第一段：think` 的部分内容）；此时还没有最终持久化 assistant 消息，停止按钮仍在。 |
| 流式长文本（Chrome 时间线中段，按 Enter 后约 5.0–6.9s；未单独入库，判读自原始时间线帧） | 原始 `frame-27..36`（已随临时目录清理） | 长连续串在流式气泡内逐行折行，转录区随内容自动滚动（顶部思考内容部分上移出视口，属正常内部滚动）；账号头、composer、底部状态栏仍然可见且不被正文覆盖。 |
| 最终完成（Chrome，按 Enter 后约 10.99s） | `browser-e2e-cli-smoke.png` | 思考过程卡片已消失；用户消息 + 最终 assistant 气泡并排；assistant 文本完整保留多段排版（首段、`第一段`、`第二段（长连续文本换行检查）`、`第三段`），第一段里的 JSON 引号/反斜杠正常显示；长无空格串在气泡内折成多行，末尾 `END-OF-LONG-TOKEN-WRAP-CHECK` 完整可见；气泡右边框完整，文本在右边框内换行、无单行裁切；composer 白色输入区、灰色「发送」按钮、右侧无遮挡的滚动条、底部 `对话 / Chiron Dark / zh-CN` 状态栏均完整可见；账号区「当前用户 Local · owner」正常显示。 |
| Edge 流式思考 + 正文首段（按 Enter 后约 2443ms） | `browser-e2e-cli-smoke-edge-streaming.png` | 与 Chrome 同构：完整思考过程卡片 +「助手 正在生成回复…」气泡的流式正文开头，停止按钮可见。 |
| Edge 流式长文本（判读自原始时间线帧 `frame-25`，约 4660ms） | 未单独入库 | 同屏可见思考卡片片段、流式正文及多行折行的长串；由于 Edge 视口更窄，长串折行比 Chrome 更多（最终约 8–9 行 vs Chrome 约 6–7 行）。 |
| Edge 最终完成（按 Enter 后约 11.17s） | `browser-e2e-cli-smoke-edge.png` | 最终 assistant 消息完整显示多段文本，长连续串多行折行且 `END-OF-LONG-TOKEN-WRAP-CHECK` 完整；气泡、composer、发送按钮与底部状态栏都有完整边界，互不遮挡，无右侧裁切。 |

- 长文本换行结论：Chrome（内容区约 1418px 视口）**6 行左右**、Edge（1410px 视口）**8–9 行左右**完成长无空格连续中英文串的折行；换行发生在气泡宽度内，右侧无横向滚动/截断，气泡边框与右侧详情面板边界完整。最终截图均没有单行显示或右侧裁切。
- 输入/发送结论：两浏览器中点击 composer 后 `Input.insertText` 确实进入隐藏 textarea（`input` 钩子），按 Enter 触发一次 `POST /messages` 与随后自动 `POST /turns`；最终输入框被清空回到 placeholder「向 Chiron 发送消息…」，发送按钮回到灰色禁用态（无草稿），未出现重复发送/重复回合。
- 思考归约结论：流式阶段思考卡片与正文气泡是分离的；最终响应落地后卡片消失，最终 assistant 持久化内容不包含 thinking 文本（与 stub `reasoning_content` 内容比对为否）。

## 6. 网络、SSE、console 与存储证据

### 6.1 浏览器网络请求（两浏览器各 11 个请求）

下面的请求及状态在 Chrome 与 Edge 均逐项出现（仅运行时端口/会话 id 不同）；Chrome 详情见 `browser-e2e-cli-smoke.json`，Edge 见 `browser-e2e-cli-smoke-edge.json`。

| # | 方法 / 路径（`path?query`） | 状态 | MIME / outcome | 鉴权 / 备注 |
| ---: | --- | ---: | --- | --- |
| 1 | `GET /` | 200 | `text/html` / finished | 3,988 字节；`Cache-Control: no-cache` 等静态头 |
| 2 | `GET /chiron_web.js` | 200 | `text/javascript` / finished | 176,091 字节；同源头 |
| 3 | `GET /chiron_web_bg.wasm` | 200 | `application/wasm` / finished | 25,298,065 字节；Chrome 598 个 data 事件，Edge 727 个 |
| 4 | `POST /v1/auth/session` | 200 | `application/json` / finished | 本机 owner bootstrap；无需/无 Authorization |
| 5 | `GET /v1/sessions?limit=100&offset=0` | 200 | `application/json` / finished | Bearer；空列表（`items:[]`，69 字节） |
| 6 | `POST /v1/sessions`（body `{"title":""}`） | 201 | `application/json` / finished | Bearer；新建「New session」（164 字节） |
| 7 | `GET /v1/sessions?limit=100&offset=0` | 200 | `application/json` / finished | Bearer；刷新 1 条会话（209 字节） |
| 8 | `GET /v1/sessions/{id}/messages` | 200 | `application/json` / finished | Bearer；空消息 46 字节 |
| 9 | `POST /v1/sessions/{id}/messages`（content=输入文本） | 201 | `application/json` / finished | Bearer；响应体 278 字节；请求 content 与输入文本匹配（`checks.messageContentMatchesInsertedText=true`） |
| 10 | `GET /v1/events?session_id={id}` | 200 | `text/event-stream` / **failed-canceled** | Bearer；`Transfer-Encoding: chunked`、`Cache-Control: no-cache`；在 turns 返回后 0–1ms 被客户端主动中止（`net::ERR_ABORTED`, `canceled:true`） |
| 11 | `POST /v1/sessions/{id}/turns` | 200 | `application/json` / finished | Bearer；1,345 字节；返回 `success:true,status:"completed"`；耗时约 6.9s（含 stub 延迟） |

- 两次运行均为 **0 个 HTTP 404、0 个其他 4xx/5xx**（浏览器阶段），没有 favicon/静态资源 404；唯一 `Network.loadingFailed` 是 #10 的事件流在回合完成后由 UI 主动取消（正常完成后的预期关闭），**没有异常网络失败**（`abnormalLoadingFailureCount=0`）。
- 两浏览器正式运行各 7 个受保护 `/v1` 请求全部带 `Authorization: Bearer <同一 token>`：Chrome token 指纹 `f1c6a66630e6b95e`、Edge `8d88344517d02ccb`（均为 CDP 所观察到的 Authorization 值的 SHA-256 前缀，仅用于说明同源客户端整轮使用同一 token；不是 token 本体）。每个浏览器内 `protectedRequestsAllBearerAndSameToken=true`、`protectedRequestTokenFingerprintCount=1`。
- 连接与 header 校验：`/v1/events` 响应无 `Content-Encoding`/静态缓存头，由网关直接流式返回；`/turns` 应用层完成前 SSE 持续到达（见 6.2）。

### 6.2 SSE 流式证据与 CDP 限制

- 两浏览器中 `/v1/events` 的 CDP 结果完全一致：`status=200`、`mimeType=text/event-stream`、响应头 `content-type: text/event-stream`、`cache-control: no-cache`、`transfer-encoding: chunked`；在客户端中止前收到 **16 个 `Network.dataReceived` 事件、3,770 字节**（`encodedBytes≈3,874`）。服务端在其后发 `POST /turns` 200；网络时间线上 SSE 在 `+30ms`（Chrome）/`+27ms`（Edge）已返回响应头，随后 6.9s 内到达数据；turns 返回后 0–1ms 客户端丢弃订阅并 aborts fetch（`net::ERR_ABORTED`, `canceled=true`），所以 CDP 把该 Fetch 请求的最终 outcome 标为 failed；`Network.loadingFinished` 未触发。
- **未能通过 CDP 取得完整浏览器侧 SSE 响应体**：`Network.getResponseBody` 对已中止的 fetch 事件流返回 `No data found for resource with given identifier`；附加的被动 `Network.streamResourceContent` 探索性 tap 在 Chrome 仅拿到初始 `event: ready\ndata: gateway-ready`（34 字节，随后无流句柄），Edge 为 0 字节，均不足以代表全部 SSE 帧。`browser-e2e-cli-smoke.json` 中的 `sseTap` / `sseTapEventCount=1` 或 `null` 因此只是**不完整 CDP tap 的原始记录**，不是完整 SSE 事件计数。
- 完整链路的 SSE 消费证据由三部分组合：
  1. stub 侧分块记录：每次请求 5 段 thinking + 9 段 text + finish_reason + usage + `[DONE]`，Chrome/Edge 两轮耗时与 chunk 时间点；
  2. 浏览器网络层：`/v1/events` 为 200 `text/event-stream`，中止前已有 16 次 data 事件共 3,770 字节；
  3. 截图逐帧可见的内容与顺序：思考片段按 stub chunk 顺序逐步出现（575ms 只有前两段；2454ms 已 5 段完整），随后正文按 chunk 逐步追加（`第一段：think` → 多行长串），turns 返回后临时卡片与流式气泡被最终持久化消息取代。最终 turn 响应中 assistant 内容与 stub 最终文本 638 字符逐字符相同（两浏览器均为 `exactMatchStubFinal=true`），从而证明浏览器确实消费了 SSE 的 thinking 与 text 增量，而非仅显示最终响应。
- `/v1/events` 的 `ERR_ABORTED` 出现在 turns 200 之后（Chrome +1ms、Edge +0ms），且 16 次 data 事件均已到达；它不是 console.error、不是 404、也不是产品错误。把任何 `Network.loadingFailed` 都当失败的外部测试脚本需要把这一预期 close 排除，或等客户端完成后再判定。

### 6.3 最终响应与持久化内容

- 两浏览器 `/turns` 返回均：`success:true`、`status:"completed"`、`error:null`、`input_tokens:137`、`output_tokens:421`、`messages` 1 条；消息 `role:"assistant"`、`seq:2`、`contentChars:638`。
- 将 CDP 捕获的 turns 原始响应体（临时 `raw/` 文件，未入库）与 stub `meta.final_text` 逐字符比较：Chrome `exactMatchStubFinal=true`、Edge `true`；均 `containsReasoningText=false`（既不含 thinking 正文也不含 `reasoning_content` 字段）。Chrome 消息 id `msg_2cb16ff38d9d1d02016726154c083361`、turn id `turn_22f83097d5892c88055c02c497aa676e`；Edge `msg_d7b0ae0cbff5cf946956e6284499c58b`、`turn_abc4aaec26728c713c5be42c9f276cc4`。
- 说明：turns 响应体是应用写入 SQLite 后返回的数据；本轮没有另做浏览器刷新/重启 CLI 的持久化复读（属于未验证项）。

### 6.4 console / 异常 / Log 条目

| 检查项 | Chrome | Edge |
| --- | --- | --- |
| `Runtime.consoleAPICalled` 总数 | 9（4 info + 5 warning） | 9（4 info + 5 warning） |
| `console.error` | **0** | **0** |
| `Runtime.exceptionThrown` | **0** | **0** |
| window `error` / `unhandledrejection`（页面钩子） | **0 / 0** | **0 / 0** |
| Chromium `Log.entryAdded` | 1 条 warning（`powerPreference` 在 Windows 被忽略），0 error | 同左 |
| HTTP 404 / 其他 4xx/5xx | **0 / 0** | **0 / 0** |
| 异常网络 loadingFailed | 0（仅预期 SSE cancel） | 0（仅预期 SSE cancel） |

- 4 条 info：wasm 入口启动日志、`same-origin browser client ready: base_url=http://127.0.0.1:<port>/`、WebGPU context 初始化（`requested=WebGpu, selected=BrowserWebGpu`）、`Browser graphics initialized successfully with BrowserWebGpu`。
- 5 条 warning 为上轮已记录的 mono 字体缺失：`DejaVu Sans Mono`、`gpui-kit-font-that-is-not-installed`、`Noto Sans Mono`、`Liberation Mono`、`Ubuntu Mono`（Web 端未内嵌等宽字体）。不是本轮新增问题，不影响中文/长文本渲染。
- 未出现旧 dev 构建的 `cosmic_text [Han]` debug 日志（release 构建）。

### 6.5 token 与浏览器存储检查

- 检查范围：进入页面后所有探针阶段（`home`、`chat`、`afterNewSession`、`beforeInsert`、`typed`、`final`）。对每个阶段扫描：
  - `localStorage`（key+value）
  - `sessionStorage`（key+value）
  - `document.cookie`
  - 页面 URL、`performance.getEntriesByType('resource')` 的资源 URL
- 扫描对象同时包含：① 从 bootstrap 响应体在 **Node 内存中** 提取的真实 71 字符网关 token（只用于扫描，从未写入结果文件或日志）；② stub 的 API key（仅经环境变量传给 stub/CLI，不传给浏览器子进程，浏览器 spawn 前已从 env 删除相关变量）。
- 结果（两浏览器、所有阶段）：`localStorage` keys 为 `[]`、`sessionStorage` keys 为 `[]`、`document.cookie` 为空字符串、URL 仅为 `http://127.0.0.1:<port>/`、资源 URL 无 query/token；`tokenLeaks=[]`、`gatewayTokenLeaks=[]`、`stubApiKeyLeaks=[]`。
- 最终探针还确认：`title="Chiron Web"`、`url=http://127.0.0.1:<port>/`、`canvasCount=1`、`canvasRect` 等于视口、`status.state="loaded"` 且 `hidden=true/display:none`、无图形失败 `<p>`；隐藏 textarea 最终 `valueLength=39` 是 GPUI web IME mirror 的窗口缓存（不是 token/存储），应用侧 `chat.draft` 已清空（截图输入框回到 placeholder）。
- 证据文件写入前做了递归脱敏并核对：`browser-e2e-cli-smoke.json` / `-edge.json` 不含 stub key 或真实网关 token 值，也无长 `chiron_*` token 模式；`redactionReplacements=0`（即没有发生意外泄露需要替换）；结果 JSON 中只保留 `authorizationTokenFingerprint`（哈希前缀）与存储泄漏布尔值。

## 7. 发现与修复

### 7.1 结论

- **未发现需要修复的已确认产品 bug**：release 构建、CLI 静态+API 同源托管、浏览器 Fetch SSE 流式消费、run_turn、thinking 过程块、正文增量、Enter 发送、长无空格消息换行、composer/底栏布局、Authorization 请求头、token 存储隔离均按预期工作。
- **因此本轮未改任何源码**（`chiron-cli`/`chiron-web`/`chiron-ui` 均未改）；也没有需要回退的临时改动。

### 7.2 观察与说明

1. **`/v1/events` 的 `net::ERR_ABORTED` 是预期收尾**：UI 的 `run_turn_with_events` 在 `run_turn` 最终响应返回时 drop 事件流（关闭浏览器 fetch）；实测中止发生在 turns 200 后 0–1ms，此前 SSE 已收 16 个 data 事件。不是失败，也不产生 console.error。外部自动化若以“所有 loadingFailed 为 0”为门槛需排除这根正常关闭的 SSE 请求。
2. **CDP 全量 SSE 正文捕获受限**：如 §6.2；不是产品 HTTP 流问题，因为浏览器网络层看到 200+chunked 的 `text/event-stream` 及 3,770 字节流式数据，UI 截图也显示逐段内容。若后续需要逐帧 SSE `data:` 断言，可在 `chiron-client`（非本任务允许范围）或浏览器注入层做不改语义的观测，或依赖网关/stub 日志做三方对账。
3. **字体与 GPU 告警依旧**：5 条 mono 字体缺失 warning + 1 条 Windows `powerPreference` warning，与上轮 smoke 相同；不影响本轮功能结论。
4. **探索性观察（未复现，非正式证据）**：在最早一次 Chrome 探索性运行中（CLI 数据目录已有一个探索阶段创建的历史会话，尚未重建最终环境），流式正文增长到约 4s 后曾观察到「当前用户 / Local · owner / email」账号头块在若干连续截图帧中变成空白，turns 完成后的最终帧恢复显示；该次运行没有 console error/异常，网络与最终内容均正常。随后在相同脚本的 Chrome 第二次运行、以及**全新数据目录的正式 Chrome 和 Edge 运行**中逐帧检查账号头区域均正常（`frames_without_header_band=[]`），未复现；也未定位到可归因于 `chiron-ui` 状态/布局代码的根因（不排除 headless WebGPU 画布局部重绘瞬态）。因此本轮未据此改源码，仅留存为后续可选排查线索。

## 8. 测试与静态校验

以下命令在 `rust/` 下执行，全部退出码 0；本轮未改源码，因此均基于当前 HEAD `21da9e1`（相关范围哈希自构建前未变）。

| 命令 | 结果 | 墙钟 |
| --- | --- | ---: |
| `cargo test -p chiron-web` | **10 passed, 0 failed**；doc tests 0 | 12.18s |
| `cargo test -p chiron-cli` | 单元 **22 passed** + `tests/cli.rs` **5 passed** + `tests/serve.rs` **8 passed**，共 **35 passed, 0 failed**；doc tests 0 | 7.28s |
| `cargo check -p chiron-web --target wasm32-unknown-unknown` | 通过 | 0.88s |
| `cargo clippy -p chiron-web --all-targets -- -D warnings` | 通过，无 warning | 1.32s |
| `cargo clippy -p chiron-web --target wasm32-unknown-unknown --all-targets -- -D warnings` | 通过，无 warning | 3.50s |
| `cargo clippy -p chiron-cli --all-targets -- -D warnings` | 通过，无 warning | 1.19s |
| `cargo fmt -p chiron-web -p chiron-cli -- --check` | 通过 | 0.16s |

- 未运行全 workspace 测试/clippy（范围外文件正被其他 agent 并行修改）；未运行 `cargo fmt --all`。

## 9. 清理状态

- 临时 stub（PID 30488）与两个 CLI 实例（Chrome 探索/正式各一、Edge 正式一）均已停止；正式端口 `50270`（Chrome CLI）、`26047`（Edge CLI）、`53776`（stub）及探索阶段端口 `22415`、`58507` 均已释放，无残留监听。
- 所有浏览器均由 CDP `Browser.close` 正常关闭：两正式运行 `browserExitCode=0`、`browserClosedByUs=true`、临时 profile 删除成功（`profileRemoved=true`）；按命令行匹配 `chiron-e2e-browser-profile|chiron-web-client-profile` 无残留 Chrome/Edge 进程，`%TEMP%` 无残留临时 profile 目录。
- 临时脚本、stub、CDP 原始时间线截图、`raw/` 响应体副本与临时 data 目录位于 `%TEMP%\chiron-browser-e2e-cli`，在报告与精选证据复制后已整体删除（未入库）；`reports/browser-e2e-cli-*` 是唯一新增文件；`dist/` 保持忽略。
- 未清理/未触碰其他流程的 `%TEMP%` 目录（如旧的 `chiron-wasm-smoke`）及系统里其他既有 Chrome/Edge/Python 进程。

## 10. 未验证项与风险

- **未验证工具调用/审批/取消/停止/失败重试**：本轮 stub 仅返回 reasoning + text，没有 `tool_calls`/approval；CLI agent 设计为 text-only（不注册桌面工作区工具，server 日志明确 `desktop workspace tools are not registered`）。因此浏览器中 `/approvals` 请求为 0，审批卡片、批准/拒绝/编辑、停止按钮点击、取消、回复失败重试、断流重连、`Last-Event-ID` 重放均未在本轮执行。
- **未验证真实外部 LLM / 网络 / 代理**：CLI 的 `CHIRON_OPENAI_BASE_URL` 指向本机 stub，不触外网；真实 Provider 的 TLS、重试、长连接空闲超时等仅由既有单测覆盖，本轮不做外部验证。
- **未验证持久化复读**：turns 响应与 SQLite 落库一致由应用响应证明，未刷新页面或重启 CLI 后再读消息；未验证多会话切换/重启恢复。
- **SSE 正文捕获限制**：CDP 无法在 fetch 被客户端主动中止后返回完整 SSE body，被动 tap 仅得到 ready/0 字节；本轮 SSE 消费由网络 dataReceived 统计 + stub chunk 时间线 + 截图内容 + 最终响应完全一致共同证明，没有逐事件原始 SSE body 断言。
- **浏览器/平台范围**：仅 Windows headless Chrome 153 与 Edge 159，WebGPU 成功路径；未测 Firefox/Safari/WebKit、macOS/Linux、真实带 GPU 的桌面窗口、WebGL2 软件回退、图形失败态、真实鼠标/键盘硬件、IME 组合输入（使用 `Input.insertText`，未走 IME composition）、RTL、高 DPI/缩放、触摸、窗口 resize、窄移动视口。
- **格式/内容范围**：只测纯文本多段/长无空格串换行；未测 Markdown/HTML/代码块/表格渲染（当前 Chat 按纯文本输出）。窄于 1410px 的窗口未测换行。
- **构建与性能**：release 为热缓存增量构建（11.92s），冷构建耗时、wasm 体积优化（当前 24.13 MiB raw / 6.73 MiB gzip6）未处理；浏览器时间线含固定等待，不是性能/吞吐基准。
- **并发修改风险**：本轮期间其他 agent 修改了大量范围外文件；相关 crate 哈希在最终检查时未变，但后续若有人再改 UI/Web/CLI，需重新构建 dist 并重跑本 smoke；`docs/overhand.md` 报告等文档未由本任务更新。
- **探索性账号头空白**：见 §7.2 第 4 条，正式运行未复现；若后续在真实 GPU/不同驱动上重现，应作为 headless WebGPU 画布局部重绘或 `gpui_kit` web 层问题单独排查，不宜仅凭本轮临时帧在 `chiron-ui` 中盲改。

## 11. 证据文件（本轮新增，未提交）

| 文件 | 大小 | SHA-256 | 内容 |
| --- | ---: | --- | --- |
| `reports/browser-e2e-cli-smoke.md` | 本报告 | — | 总结与复现步骤 |
| `reports/browser-e2e-cli-smoke.png` | 151,170 B | `e0496ea02c8aa7ce25a61cec9098376ec5a797be2c645c9b20bc77cf8d4ff309` | Chrome 153 最终状态（638 字符完整消息、长串多行、composer/底栏可见） |
| `reports/browser-e2e-cli-smoke-thinking.png` | 80,433 B | `1c2c7d503c049cde659a84756470d74c8583f405336c60394ccb075f213c595e` | Chrome 153 Enter 后 575ms：思考过程卡片出现、助手空白生成态、停止按钮 |
| `reports/browser-e2e-cli-smoke-streaming.png` | 114,665 B | `f98c05dd267d0a7858f5f24167c2c23b92c2b3f2356fbc03e8bcec3153e389cd` | Chrome 153 Enter 后 2454ms：完整 5 段思考过程 + 流式正文开头 + 停止按钮 |
| `reports/browser-e2e-cli-smoke.json` | 60,953 B | `2a9f39799c39f790b3e4f2802cbfa039850d1f8a4d8ebd44f645980e67d6796b` | Chrome 完整 CDP 结果（脱敏）：console/log/exception、11 个网络请求、turns 响应摘要、存储/泄漏检查、时间线截图时间、不完整 SSE tap 记录 |
| `reports/browser-e2e-cli-smoke-edge.png` | 151,501 B | `cdb8bea98d39ef6f2a5be133a143c94ba4c5e2486237d715de3f5305fa91b41c` | Edge 159 最终状态（同样完整消息、多行折行、composer/底栏可见） |
| `reports/browser-e2e-cli-smoke-edge-streaming.png` | 114,633 B | `fa53ca1e169a91a568f8d417d883ca8157d0399948cdaa016490c1f0024bc60a` | Edge 159 Enter 后 2443ms：完整思考过程 + 流式正文开头 |
| `reports/browser-e2e-cli-smoke-edge.json` | 60,608 B | `b192d81864a29be2aaeb85d25d25939bffe25b5216a28ea249d48739aec02aa4` | Edge 完整 CDP 结果（脱敏） |
| `reports/browser-e2e-cli-hosting.json` | 4,858 B | `bfabe8ef5e2762598117a99ad55f08544fc384a541060b32661b9752a4538167` | Chrome 对应 CLI 的同源静态/SPA/API 预检（含实际响应头与哈希，不含 token） |

- 说明：原始时间线 46/47 帧、完整 stub 日志与 CLI stdout 日志仅保留在已清理的临时目录中；上表是入库的最小精选证据。`browser-e2e-cli-smoke*.json` 中的 `raw/...` 字段是临时 `raw/` 文件的相对名，该目录未入库；turns 响应摘要、checks、网络与探针数据已内嵌在 JSON 中。
- 复现需要重新编写临时 stub/CDP 脚本（本轮未入库）；关键参数（模型名、消息文本、延迟、端口/数据目录、浏览器与 CLI 参数）已在 §3–§5 完整记录。

## 12. 最终结论

在 HEAD `21da9e1` 的最新源码上，真实 CLI `--web-dir` 同源托管、最新 release wasm、真实浏览器 Chrome 153 与 Edge 159 的完整 Chat 流式回合链路均验证通过：run_turn 与 SSE thinking/text、长无空格消息多行换行、composer Enter 发送、同源静态/API 响应头、鉴权头与 token 存储隔离均符合预期；未发现需在本任务允许范围内修复的已确认产品 bug，未改源码。遗留风险主要是未覆盖的审批/工具/取消/重试路径、CDP 无法抓全量 SSE body、以及单次探索运行出现但未复现的账号头重绘瞬态。
