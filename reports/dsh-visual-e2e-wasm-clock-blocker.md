# DSH 全量视觉重构第三波 + LoginPage 本地 owner 入口：真实 Chrome/Edge E2E 验收报告

- 日期：2026-12-30（Asia/Shanghai）；CDP 原始 UTC 时间约 `2026-12-30T10:53Z–11:17Z`。
- 基线：分支 `gpui-kit`，**HEAD `e98cc1cfb79ba633485a2a08a964012f5a6f190e2327e98a25c60eb7a74ca126`（`e98cc1c`）**
  ，构建时工作树干净；本轮按要求不中途重建/不切换提交。第四波开发在验收期间开始修改工作树，本报告所有正式构建/运行结果均只对应
  `e98cc1c` 的已构建产物。
- 任务：真实 Chrome/Edge headless + 原始 CDP（非 CUA/桌面窗口）覆盖 15 个导航页 + 内建 Chat、真实登录、真实
  API/夹具与交互动作，截图与报告入库。
- **结论：验收阻断（BLOCKED），未通过。** 浏览器成功加载 `e98cc1c` release wasm、WebGPU 初始化、真实本地 owner bootstrap 返回
  200、会话列表 200，但应用首次渲染 Home 页时在 wasm 上 panic（`std::time::SystemTime::now()`，
  `time not implemented on this platform`）。Chrome 153 与 Edge 159 都只剩单色 canvas 背景（`#101014`），**0/16 个页面可见**
  。LoginPage（含新 `login-local-owner` 按钮）也没有渲染，因此无法进行可见性/点击验收。详见 §3–§5。

## 1. 实际构建与源码快照

- 构建前快照（UTC `2026-12-30T11:06:02Z`）时 `git status --porcelain` 为空，HEAD `e98cc1c`；未修改/未重建于第四波之后的源码。
- `release` 命令（仓库根执行）：

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File rust/crates/chiron-web/scripts/build-wasm.ps1 -BuildProfile release
```

- 退出码 **0**；脚本墙钟 **18.18s**；cargo `Finished release profile [optimized] target(s) in 14.41s`（带缓存的增量构建，非冷构建；未改
  build script/profile）；`wasm-bindgen 0.2.130` 与页面复制成功。

| `rust/crates/chiron-web/dist/` |             字节 |         MiB | SHA-256                                                            |
|--------------------------------|---------------:|------------:|--------------------------------------------------------------------|
| `chiron_web_bg.wasm`           |     28,951,375 |     27.6102 | `7956ae70f19844cc329a687c29aeb80df2a5badb52b7a967043abbade5a5082b` |
| `chiron_web.js`                |        176,091 |      0.1679 | `84d7447435c3d48008baf141f87f75435d05998f2d9b5e5a9ca9048983100aa7` |
| `index.html`                   |          3,988 |      0.0038 | `eb72efda4a15c7eee3d585c1b61d65d7f42b27e843a1cd1690e0994537a757c8` |
| **合计**                         | **29,131,454** | **27.7819** |                                                                    |

- `chiron_web_bg.wasm` gzip-6：7,864,771 字节（7.5004 MiB）。两个 `.rs` 构建的产物中 `index.html` 未变，wasm/JS 与旧轮不同。
- `cargo build -p chiron-cli` 退出码 0（CLI 源码自上个提交未变，实际链接 0.44s）；`chiron-cli --version` 为
  `chiron-cli 0.1.0`。验证使用产物 `rust/target/debug/chiron-cli.exe`：18,520,064 字节，SHA-256
  `312f507d49ae56f6f04b26959b5cc035f48300b146a16f9344c2a5648594b0cc`。
- `e98cc1c` 构建时相关范围聚合 SHA-256（排除 `dist/`、`target/`）：UI
  `9bca86cf4167a800080833c7602d7b3fd8fa151a426a1a4bbea4601d5841b968`；Web
  `c20f41ae8f237ffe84214f21c0b61143bac2d68f4527c2b272695f5aeb96afd1`；Client
  `11e65dc8d1e94f021861d8905fb2c2c7f5e58cfb69f954351e6801992efb17c3`；CLI
  `99669588bb0ff96907b4d3e298da8d2e2affdc87013c5e7b0a7f31900a425167`；Gateway
  `9d831238131afb5a52c4b4f7593e6da691eecdcc4acce815f835dff1e668fed0`；Store
  `ca6bd588163833169873ae3aed4fd29ddf73dfc043ca13b2c1fbc69ae0f7949c`；Engine
  `bcddc57a0afdccb4bdffc96c581bff2350d2075a46ad219da2f3db4c99f4fb9c`；Cargo.lock
  `dd6b37439831a1455af9cc734b954dcc99d0ae4ac4524d95939b3c8087419f1a`；build script
  `dddcb3f2afeaf63278ceac9cc7aa76c1fcb91918029b24d4c850f8ec69ed1c0b`。
- 工具：`rustc 1.100.1 (20ddd0171 2026-11-25)`、`cargo 1.100.1 (3acc79c0c 2026-11-05)`、Node v25.2.1、Python 3.14.4；Chrome
  `153.0.8010.53`（实际视口 `1418×802`、DPR1）；Edge `159.0.4402.78`（视口 `1410×805`、DPR1）。
- Lead 提供的 `e98cc1c` 测试状态：workspace 1177 passed / 0 failed / 18 ignored、UI 379 passed、fmt/clippy 通过（**不是本轮重跑结果
  **；本轮仅做构建与真实浏览器验收，未改源码；这些 native 测试没有捕获 wasm 专有的 `SystemTime` panic）。

## 2. 隔离夹具、服务与真实 API 种子

### 2.1 每浏览器独立资源

每个浏览器各自生成并启动一套（无共享 data/workspace/media/market/stub；端口由 `--bind 127.0.0.1:0`/stub `:0` 分配）：

| 项                             | Chrome 正式运行                                                                                                                                                                         | Edge 正式运行                                  |
|-------------------------------|-------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------|--------------------------------------------|
| CLI 数据目录                      | 临时 `chrome/runtime/data/chiron.db`（全新迁移，schema v12）                                                                                                                                 | 临时 `edge/runtime/data/chiron.db`（全新）       |
| `--workspace`                 | 临时 `chrome/workspace`：4 个真实示例文件（`README.md`、`src/main.rs`、`notes/checklist.txt`、`config/sample.toml`）                                                                               | 临时 `edge/workspace`：同结构另一份文件（独立哈希见夹具 meta） |
| `CHIRON_GATEWAY_MEDIA_ROOT`   | 临时 `chrome/media`（空目录供真实上传）                                                                                                                                                         | 临时 `edge/media`（独立）                        |
| `CHIRON_GATEWAY_MARKET_INDEX` | 临时 `chrome/market/index.json`                                                                                                                                                       | 临时 `edge/market/index.json`                |
| 本地 SSE stub                   | 独立 Python 进程，端口 `15938`，假 key 仅 env 传入                                                                                                                                              | 独立进程，端口 `36180`                            |
| 真实 CLI                        | PID 23564，`127.0.0.1:15940`                                                                                                                                                         | PID 28916，`127.0.0.1:36182`                |
| CLI 启动参数                      | `serve --data-dir <temp> --bind 127.0.0.1:0 --web-dir <repo>/dist --workspace <temp>`                                                                                               | 同构                                         |
| 环境变量                          | `CHIRON_GATEWAY_MEDIA_ROOT`、`CHIRON_GATEWAY_MARKET_INDEX`、`CHIRON_OPENAI_API_KEY`（假 key）、`CHIRON_OPENAI_MODEL=chiron-e2e-model`、`CHIRON_OPENAI_BASE_URL=http://127.0.0.1:<stub>/v1` | 同构                                         |

- Market JSON 格式 `formatVersion:1`，含 3 个条目：`code-review`（`skill`，带非空 instructions 与真实 `sha256:<64hex>`
  校验和，可安装）、`release-helper`（`agent`，仅目录展示）、`markdown-lint`（`plugin`，仅目录展示）。未访问任何远程/真实市场。
- Stub 仅绑定 `127.0.0.1`，`POST /v1/chat/completions` 校验本地假 Bearer；普通消息返回两段 `reasoning_content` + 四段
  `content` + finish/usage/`[DONE]`；末尾带 `[fail]` 的消息返回 HTTP 500 JSON 触发真实失败回合与 `turn_failed` 通知。stub
  日志只记布尔鉴权状态，不写 key。
- 两个 CLI 均通过 `chiron-cli health`（`/healthz` 200 `{"status":"ok"}`）；启动日志确认 `agent_enabled=true`、
  `workspace_tools=true`、`tool_count=3`、`web_dir` 指向本轮 dist。
- 真实 CLI 环境变量中没有读取真实 OpenAI key；没有触碰真实资产、DSH profile 或任何外部网络地址。

### 2.2 通过真实网关 API 预置的数据（每浏览器相同数量、ID 不同）

预置目的是让各页一打开就有真实状态；全部通过真实 `127.0.0.1:<cli>` HTTP API 完成（唯一例外：为 Admin 测试插入第二条临时
SQLite 用户记录，再经真实 `PATCH /v1/admin/users/{id}` 改角色产生审计）：

| 页面数据                  | 每浏览器实际结果（来自 `seed-result.json`）                                                                                                                                                                    |
|-----------------------|----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------|
| 认证                    | `POST /v1/auth/session {"mode":"local"}` 200，`owner`：`Local` / `owner@chiron.local` / role `owner` / tenant 1                                                                                      |
| Home / Chat / Billing | 3 个会话：`Q4 Roadmap Review`（已完成回合，assistant 126 字符，input 42 / output 18 tokens）、`Release Notes Draft`（失败回合，`turn_failed`）、`Blank Draft`（空会话）                                                         |
| Notifications         | 1 条 `turn_failed` 通知，未读 1（真实失败回合产生）                                                                                                                                                                |
| Knowledge             | 1 个知识库（`DSH 视觉验收知识库`）+ 2 篇文档（`Release Checklist`、`验收清单`）                                                                                                                                           |
| Memory                | 2 条用户域手动记忆（preference + fact）                                                                                                                                                                      |
| Skills                | 2 个真实技能：`发布检查清单`（enabled=true）、`视觉验收助手`（enabled=false）                                                                                                                                             |
| Agents                | 1 个 Agent Profile：`视觉验收代理`（enabled=true，model=`chiron-e2e-model`）                                                                                                                                  |
| Media                 | 1 个真实上传的 `text/plain` 资产 `e2e-welcome.txt`，58 字节                                                                                                                                                   |
| Admin                 | 2 个用户（`Local` owner + 夹具用户 `QA Analyst`/`qa.analyst@example.local`），通过真实 `PATCH /v1/admin/users/usr_dsh_e2e_analyst {"role":"admin"}` 改角色；`GET /v1/admin/audit` 返回 1 条 `admin.user.role_updated`   |
| Models                | `GET /v1/models`：`configured=true`，Provider `openai_compatible` / 协议 `openai_chat_completions` / `chiron-e2e-model` / credentials configured / endpoint origin = stub origin / probeSupported=true |
| Plugins               | `GET /v1/plugins` 返回 `agentConfigured/tools/provider/reason/capabilities` 真实运行时结构                                                                                                                  |
| Workbench             | 4 个工作区示例文件落盘（`README.md`、`src/main.rs`、`notes/checklist.txt`、`config/sample.toml`）                                                                                                                 |

- 这些 API 数据**证明了夹具和后端真实就绪**，但没有被当作 UI 验收结果：浏览器从未成功发出任何页面级数据请求（见 §4），UI
  是否渲染这些数据**未验证**。

## 3. 真实登录行为与登录页入口

- 正式测试用全新临时 profile 直接打开真实 `http://127.0.0.1:<cli端口>/`，不注入认证/前端状态、不伪造 token。
- 实际登录路径为服务器**本地 owner bootstrap**（loopback）：浏览器加载后真实发出 `POST /v1/auth/session`（`{"mode":"local"}`
  ）得到 **200**，紧接着 `GET /v1/sessions?limit=100&offset=0` 得到 **200**；随后浏览器进入 UI 初始化，但立即触发 Home
  panic。
- 两次页面加载（首次导航 + 无缓存 reload）均重复这一行为：bootstrap 200、sessions 200，然后相同 panic。CLI 日志核对到对应
  `POST /v1/auth/session`、`GET /v1/sessions` 200。
- **LoginPage 的本地 owner 入口未能在浏览器中显示或点击**：因为 hydration 成功后立即渲染默认 Home 并 panic，根本没有可交互界面；无法观察
  `login-local-owner` 按钮。正式运行中没有使用口令登录、没有强制跳过登录、没有注入 DOM/JS/canvas 状态。因此“新入口可见性/点击验证”
  **未完成，结果不是通过也不是失败，而是被启动 panic 阻断**。
- 本轮未验证服务器 local bootstrap 禁用时的行为。HEAD 的 `chiron-cli` 配置只调用了 `with_market_index_from_env` /
  `with_media_root_from_env`，未消费 `CHIRON_GATEWAY_LOCAL_BOOTSTRAP`（源码静态核对）；这使“用环境变量关闭本地 bootstrap 来展示
  LoginPage”的路径在 CLI 上不成立，也未被用于正式运行。

## 4. 阻断证据：首次 Home 渲染即 wasm panic

### 4.1 浏览器表现

- Chrome 153（导航 `11:14:33.206Z`，canvas 在 +333ms 出现；reload `11:14:40.846Z`）与 Edge 159（导航 `11:16:43.663Z`，canvas
  +353ms；reload `11:16:51.351Z`）均能加载页面 HTML、JS、wasm 并初始化 WebGPU（console 有
  `requested=WebGpu, selected=BrowserWebGpu` 与 `Browser graphics initialized successfully with BrowserWebGpu`），
  `#chiron-status` 为 `data-state=loaded`、`hidden=true`，`body > p` 为 0。
- 但实际截图从首帧到 reload 后始终为**单一背景色 `#101014`**（HTML body 的 `background:#101014`，不是 DSH
  主题背景），没有任何文字、侧栏、登录卡片、页面或 composer。两张正式截图：
    - `dsh-visual-e2e-chrome.png`：5,128 字节，SHA-256 `19abb3265de7d898a65b529041492ec8afe9c7504cee603df6cd73be43b1a529`
      ；像素统计：unique colors = **1**，RGB `[16,16,20]` 占 100%。
    - `dsh-visual-e2e-edge.png`：5,148 字节，SHA-256 `337847a75adb40444126aa1364336628c58de1cd0c6417df3fe071ac51b356f1`；同样
      unique colors = 1、RGB `[16,16,20]` 占 100%。
- 在截图之间（canvas 出现后 2.5s）对页面做了真实输入尝试：鼠标点击侧栏坐标 `(40,200)`、随后按 `Ctrl+K`；1.2s 后截图/探针，再到
  3.5s 后截图/探针。所有时点截图均为同一空白图（Chrome 每张 5,128 字节、Edge 每张 5,148 字节，各自哈希完全相同），
  `bodyChildren` 不变，页面钩子未记录到任何 input/keydown/focus 事件。应用已停在中断状态，无交互响应。
- 页面 DOM 中无应用文本可读（canvas UI）；没有伪造任何 DOM 文本或页面截图。

### 4.2 错误/异常与精确定位

- 每浏览器正式运行统计（2 次页面加载：navigation + reload）：

| 检查                                        | Chrome                                        | Edge                               |
|-------------------------------------------|-----------------------------------------------|------------------------------------|
| console 事件总数                              | 34（8 info + 10 warning + 16 error）            | 34（8 info + 10 warning + 16 error） |
| console.error 总计（首次加载 / reload）           | **16（12 / 4）**                                | **16（12 / 4）**                     |
| `Runtime.exceptionThrown`（首次加载 + reload）  | **4**                                         | **4**                              |
| 页面 hook window error / unhandledrejection | 2（每次加载 1）/ 0                                  | 2 / 0                              |
| `Log.entryAdded`                          | 2 条 warning（`powerPreference`，每次加载 1），0 error | 同左                                 |
| 网络失败/404                                  | 0 / 0（10 个请求全部 200）                           | 0 / 0（10 个请求全部 200）                |

- **首个根因错误（每次加载 1 次）**：console.error 文本以如下内容开头：

```text
panicked at .../library/std/src/sys/time/unsupported.rs:35:9:
time not implemented on this platform
...
at chiron_web.wasm.<std::time::SystemTime>::now
```

- **首个异常（每次加载）** `RuntimeError: unreachable` 的调用栈明确包含：

```text
std::time::SystemTime::now
<chiron_ui::pages::home::HomePage>::start_refresh
...
__rustc::__rust_abort
__rust_start_panic
```

- 随后出现第二个 panic：
  `panicked at crates\chiron-ui\src\shell.rs:587:26: called Result::unwrap() on an Err value: RefCell already borrowed...`
  。两加载共 16 条 console.error；按发生阶段与分类（Chrome 与 Edge 完全一致）：

| 分类                                                                  |   首次加载 | reload |  两加载合计 |
|---------------------------------------------------------------------|-------:|-------:|-------:|
| rustc `std::time` unsupported panic                                 |      1 |      1 |      2 |
| GPUI `handling resize ... RefCell already borrowed`                 |      1 |      1 |      2 |
| GPUI `handling visual viewport change ... RefCell already borrowed` |      1 |      1 |      2 |
| `shell.rs:587:26` unwrap panic（级联）                                  |      1 |      1 |      2 |
| GPUI active status borrow error                                     |      1 |      0 |      1 |
| GPUI hover status borrow error                                      |      1 |      0 |      1 |
| GPUI dispatching input borrow errors                                |      6 |      0 |      6 |
| **合计**                                                              | **12** |  **4** | **16** |

（原始错误全文保留在 `dsh-visual-e2e-{chrome,edge}.json` 的 `consoleEvents`/`exceptionEvents` 中；两个异常/每次加载对应两处
panic，共 4 个 `Runtime.exceptionThrown`。）

- 其余 console 事件为正常启动信息（wasm boot、`same-origin browser client ready`、WebGPU 初始化、图形成功）与既有 5 条 mono
  字体缺失 warning；`Log.entryAdded` 仅有 Windows `powerPreference` warning。**没有任何 404、资源加载失败或 loadingFailed
  **。

### 4.3 网络请求（每次加载 5 个，两加载共 10 个）

Chrome 与 Edge 的请求/状态完全一致（每加载）：
`GET /` 200 `text/html` (3,988 B) → `GET /chiron_web.js` 200 `text/javascript` (176,091 B) → `GET /chiron_web_bg.wasm`
200 `application/wasm` (28,951,375 B) → `POST /v1/auth/session` 200 `application/json` (302 B) →
`GET /v1/sessions?limit=100&offset=0` 200 `application/json` (505 B)。之后没有任何请求：`/v1/workspace`、`/v1/media`、
`/v1/market`、`/v1/admin`、`/v1/plugins`、`/v1/models`、`/v1/notifications`、`/v1/knowledge`、`/v1/memories`、`/v1/skills`、
`/v1/agents`、`/v1/usage`、`/v1/preferences`、`/v1/events` 或 turns 均未由页面发出，进一步说明应用在首次 Home
渲染时就已崩溃。浏览器存储（localStorage/sessionStorage keys 为空，cookie 长度 0）未出现 token。

### 4.4 根因（源码静态核对，未修改）

- `rust/crates/chiron-ui/src/pages/home.rs:43` 导入 `std::time::{SystemTime, UNIX_EPOCH}`；`:652-658` 的 `now_ms()` 直接调用
  `SystemTime::now().duration_since(UNIX_EPOCH)...`，**没有 `wasm32` 分支或 `cfg` 守卫**；`:810` 的
  `HomePage::start_refresh()` 调用 `last_seven_days_query(now_ms())`，首次进入 Home 页（也就是 AppShell 的默认页）即触发。
- 对比：`rust/crates/chiron-ui/src/pages/billing.rs:109-121` 已有 wasm-safe 处理（注释明确说 `SystemTime::now()` 在 wasm 会
  trap，其默认 `SystemUsageClock` 在 wasm 返回 `None`）。Home 页漏了等价处理。
- `shell.rs:587:26` 的 `RefCell already borrowed` 以及后续 GPUI `handling resize/visual viewport/...` 报错是在主 panic 把
  wasm 运行时停在中断状态后产生的级联异常，不是第一根因；同样发生在 LoginPage 可见之前，所以 LoginPage 本地 owner 入口也无法显示。
- **结论：这是 `e98cc1c` 在 wasm 浏览器运行时的产品阻断 bug，非测试夹具、网络、CSP、浏览器版本或第四波未提交代码引起**。native
  单元测试使用真实系统时钟，无法发现此 wasm trap；真实浏览器回归是必要门槛。

## 5. 逐页结果（15 个导航页 + Chat）

- 期望入口：全部 16 个（`NAV_ITEMS`
  ：Home、Chat、Workbench、Knowledge、Memory、Skills、Agents、Plugins、Market、Media、Notifications、Billing、Models、Profile、Settings、Admin；在
  UI 侧分组为 Workspace / Capabilities / Account，Chat 为内建页）。
- 实际结果：**Chrome 0/16、Edge 0/16 页面被渲染**。Home 是默认页并在首次渲染处 panic；其他 15
  个页面在同一个启动崩溃后完全不可达，既未渲染也未能通过侧栏点击。下表的“阻断”不是 UI 通过，也不是“空态”；是“无法到达”。

|  # | 导航页           | 预置真实数据（已由 API 种子就绪）                        | Chrome 153             | Edge 159  |
|---:|---------------|--------------------------------------------|------------------------|-----------|
|  1 | Home          | owner 身份、3 个会话、completed 回合 42/18 tokens   | **阻断：Home 首次渲染 panic** | **阻断：同左** |
|  2 | Chat          | 成功/失败会话消息、空会话；SSE stub 就绪                  | 阻断（不可达）                | 阻断（不可达）   |
|  3 | Workbench     | 4 个工作区示例文件（未读取）                            | 阻断（不可达）                | 阻断（不可达）   |
|  4 | Notifications | 1 条未读 `turn_failed`                        | 阻断（不可达）                | 阻断（不可达）   |
|  5 | Knowledge     | 1 个知识库 + 2 篇文档                             | 阻断（不可达）                | 阻断（不可达）   |
|  6 | Memory        | 2 条用户域手动记忆                                 | 阻断（不可达）                | 阻断（不可达）   |
|  7 | Skills        | 2 个技能（1 enabled / 1 disabled）              | 阻断（不可达）                | 阻断（不可达）   |
|  8 | Agents        | 1 个启用的 Agent Profile                       | 阻断（不可达）                | 阻断（不可达）   |
|  9 | Models        | 已配置的真实 Provider 信息（openai_compatible）      | 阻断（不可达）                | 阻断（不可达）   |
| 10 | Market        | 3 条本地索引（1 个可安装 skill、带 checksum）           | 阻断（不可达）                | 阻断（不可达）   |
| 11 | Plugins       | 真实运行时清单（tools/provider/capabilities）       | 阻断（不可达）                | 阻断（不可达）   |
| 12 | Media         | 1 个真实 `text/plain` 资产 58 B                 | 阻断（不可达）                | 阻断（不可达）   |
| 13 | Billing       | real usage（42 input / 18 output tokens）    | 阻断（不可达）                | 阻断（不可达）   |
| 14 | Profile       | owner 身份与所有者账户                             | 阻断（不可达）                | 阻断（不可达）   |
| 15 | Settings      | 默认/可按用户持久化的偏好后端就绪                          | 阻断（不可达）                | 阻断（不可达）   |
| 16 | Admin         | 2 个用户、1 条真实审计事件（`admin.user.role_updated`） | 阻断（不可达）                | 阻断（不可达）   |

- 通过/失败计数：**Chrome 0 通过 / 16 阻断；Edge 0 通过 / 16 阻断；合计 0 通过 / 32 阻断**。没有任何页面被标记为“已验收通过”或“真实空态已观察到”；API
  预置数据不等于 UI 观察。

### 5.1 交互动作核验状态

| 计划动作                                | Chrome       | Edge         | 说明                                                       |
|-------------------------------------|--------------|--------------|----------------------------------------------------------|
| LoginPage `login-local-owner` 可见/点击 | 阻断（未显示）      | 阻断（未显示）      | 未执行成功点击；未伪造认证                                            |
| Settings 切主题/语言并读回持久化               | 阻断           | 阻断           | 页面不可达，未发 `/v1/preferences` 写请求                           |
| Admin Users/Audit 真实加载              | 阻断           | 阻断           | 仅 API 种子/直接 curl 级验证后端可返回；UI 未发 `/v1/admin/*`            |
| Plugins 运行时清单                       | 阻断           | 阻断           | 后端 API 可返回，UI 未加载                                        |
| Workbench 文件树/预览                    | 阻断           | 阻断           | 工作区 API 未由浏览器请求                                          |
| Media 列表/真实文本上传                     | 阻断           | 阻断           | 仅种子 API 上传 1 个文件；UI 未上传/预览                               |
| Market 本地目录/安装                      | 阻断           | 阻断           | 索引文件就绪，UI 未加载/未安装                                        |
| Chat 空态/发送消息                        | 阻断           | 阻断           | 页面未渲染，未触发发送/turns/SSE；seeding 的成功/失败回合只是 API 夹具准备        |
| 鼠标点击侧栏 + Ctrl+K                     | 已发事件、无 UI 响应 | 已发事件、无 UI 响应 | canvas 后 2.5s 点击 `(40,200)` + Ctrl+K；截图仍为单色空白，无 input 事件 |

- **动作通过/失败计数：Chrome 0/8 通过、8/8 阻断；Edge 0/8 通过、8/8 阻断（合计 0/16 通过、16/16 阻断）**。

## 6. 未完成、未覆盖与风险

- **全部 16 页面 × 2 浏览器的视觉/DOM/文案/真实数据/空态/错误态确认均未完成**（0/32）。原因是第 4 节的启动
  panic，不是测试工具故障或网络失败。没有把任何旧 UI 截图或虚构页面内容当成本轮证据。
- 新 LoginPage 的本地 owner 按钮未能在浏览器中看到/点到；唯一确认的是 CLI 默认 loopback 本地 bootstrap 在 API 层返回 200
  且 sessions 200，以及源码存在 `login-local-owner`。
- 未执行/未验证：Settings 主题/语言持久化，Admin 角色 UI 修改与审计渲染，Plugins UI，Workbench 文件树/预览，Media
  上传/预览/删除，Market 搜索/详情/安装，Chat 空态/发送/SSE，以及其余页面的任何点击、输入、加载/错误/空态交互；也未做
  RTL、浅/深色、窄视口、长文本、键盘导航等视觉重构验收项。
- 未验证第四波及之后的源码；本报告严格对应 `e98cc1c` 构建产物。第四波对工作树的改动未参与构建，也未由本任务审查。
- 未重新运行全量 `cargo test`/clippy/fmt；Lead 报告的 `e98cc1c` 状态（1177 passed / 0 failed / 18 ignored；UI 379
  passed；fmt/clippy 通过）仅作背景，且显然未覆盖 wasm 运行时 `SystemTime` trap。
- 建议修复方向（仅建议，未改代码）：在 `home.rs` 为 `now_ms()`/`start_refresh()` 增加 wasm-safe 时钟（参考 `billing.rs` 的
  `SystemUsageClock`，或 `web-time`/`js_sys::Date`，或 wasm 下不请求 7 天范围而由服务端决定范围），并新增真实 wasm 浏览器启动
  smoke 作为门禁；修复后需要重建 release 并重跑本报告的 Chrome/Edge 全量页面计划。`shell.rs:587` 的 RefCell borrow
  级联也应单独核实，但它不是第一阻断。

## 7. 清理与最终状态

- 正式 Chrome/Edge 运行的浏览器均由 CDP `Browser.close` 关闭：`browserExitCode=0`、`browserClosedByUs=true`、每次运行的临时
  profile 删除成功（`profileRemoved=true`，共 2 个）；无残留浏览器进程。
- 正式 CLI（PID 23564 / 28916）与 stub（PID 5940 / 32324）均已停止；相关端口 `15940/15938/36182/36180` 以及探索/临时实例端口
  `33720/14017/14015` 均释放；无 `chiron-cli.exe`、临时 `python.exe` 或带临时 profile 的 Chrome/Edge 进程残留。
- 临时脚本、stub、market/workspace/media 夹具、data 目录、日志、原始截图与 profile 均在 `%TEMP%\chiron-dsh-visual-e2e`
  内，复制本报告/证据到 `reports/` 后已整体删除（未入库）；没有误删旧轮次 `%TEMP%\chiron-wasm-smoke` 或其他任务的目录。
- 未 commit/checkout/stash；未修改任何应用源码；新增文件仅为 `reports/dsh-visual-e2e*`。

## 8. 证据文件（本轮新增，未提交）

| 文件                                   |       大小 | SHA-256                                                            | 内容                                                                                                                    |
|--------------------------------------|---------:|--------------------------------------------------------------------|-----------------------------------------------------------------------------------------------------------------------|
| `reports/dsh-visual-e2e.md`          |      本报告 | —                                                                  | 结论、阻断根因、夹具、逐页/动作计数、清理                                                                                                 |
| `reports/dsh-visual-e2e-chrome.png`  |  5,128 B | `19abb3265de7d898a65b529041492ec8afe9c7504cee603df6cd73be43b1a529` | Chrome 153 正式运行 `startup-final.png`：纯 `#101014` 空白，无任何 UI                                                             |
| `reports/dsh-visual-e2e-edge.png`    |  5,148 B | `337847a75adb40444126aa1364336628c58de1cd0c6417df3fe071ac51b356f1` | Edge 159 正式运行 `startup-final.png`：纯 `#101014` 空白                                                                      |
| `reports/dsh-visual-e2e-chrome.json` | 49,595 B | `16205b38885e8eba51e84366ec62d359cbdecb789fecc4c22433a1b1fb26ae6c` | Chrome 完整 CDP 结果：2 次加载的 console（含完整 panic 栈）、4 个异常、2 条 hook window error、10 个网络请求（全 200）、DOM/storage 探针、截图元数据、cleanup |
| `reports/dsh-visual-e2e-edge.json`   | 50,042 B | `85aff7edc9a96ebb259912d45dcfac5c0508c36880be59b70eb66f749e76455d` | Edge 完整 CDP 结果（同结构）                                                                                                   |
| `reports/dsh-visual-e2e.json`        | 29,566 B | `f22ce276ae8dc3c3816eda1382f95dd5c8753fb6eec17b7b0bcb27e8cf5fb5c2` | 合并摘要：构建哈希、源码快照、两浏览器夹具/种子、浏览器运行摘要、0/16 页面矩阵、0/8 动作矩阵、根因、清理记录                                                           |

- 说明：`result.json` 中 console 错误文本较长（含 wasm 栈），完整原样保存在两个浏览器 JSON；截图来自本轮正式 CDP
  `Page.captureScreenshot`，未重用历史截图。`chrome/edge` 原始 stub/CLI 日志、原始
  seed-result、临时脚本与截图时间线仅保存在临时目录，已清理，未入库；报告与 JSON 保留关键证据和摘要。

## 9. 最终结论

在 `e98cc1c` 最新 release build 上，真实 Chrome 153 / Edge 159 的默认本地 owner 登录在网关层成功（bootstrap 200、sessions
200），但 wasm 应用在首次渲染默认 Home 页时因 `std::time::SystemTime::now()` 不受支持而立即 panic，浏览器只剩 `#101014` 空白
canvas。**所有计划动作均未通过（0/32 页面检查、0/16 动作检查），LoginPage 本地 owner 按钮未显示。** 本轮不能判定视觉重构或各页面接线通过；请先在
`home.rs` 修复 wasm 时钟并重建 release，再以同一 Chrome/Edge 计划重新验收。未修改应用源码，未 commit；正式进程与临时夹具已清理。
